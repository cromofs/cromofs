//! Cloud mirror (SPEC §12): upload to an in-memory object store, and read
//! the volume back from the bucket, the card, or both.

use std::collections::BTreeMap;
use std::sync::Arc;

use cromo::format::{BLOCK_SIZE, FType, SegHeader, Summary, hdr_crc_of, summary_off};
use cromo::sim::SimDev;
use cromo::{
    BlockDev, Frame, LogIndex, LogReader, MkfsOptions, Playhead, Recorder, ScanStop, Volume, WriterConfig,
    live_segments, mkfs, read_log, scan_segment_padded,
};
use cromo_sync::chunk::{self, CHUNK_SEGS};
use cromo_sync::{
    CardSource, DirStore, MemStore, ObjectSource, ObjectStore, SegmentSource, Step, SyncConfig, Uploader, VirtualDev,
    keys,
};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const SEG: u32 = 64 * 1024;
const UUID: [u8; 16] = [0xC1; 16];
const SEC: i64 = 1_000_000_000;
const T0: i64 = 1_700_000_000 * SEC;
const SUB: u16 = 0;
const MAIN: u16 = 1;

/// A volume with rings of `sub` and `main` segments.
fn card(sub: u32, main: u32) -> Arc<SimDev> {
    let d = Arc::new(SimDev::new((2 + sub + main) as u64 * SEG as u64));
    let logs = vec![("sub".into(), sub), ("main".into(), main)];
    mkfs(&d, &MkfsOptions { seg_size: SEG, logs, ..MkfsOptions::new(UUID, 7) }).unwrap();
    d
}

fn cfg() -> SyncConfig {
    SyncConfig { prefix: "cameras".into(), order: vec!["sub".into(), "main".into()], rate: 0 }
}

fn vol_key() -> String {
    keys::volume("cameras", &UUID)
}

fn payload(log: u16, n: i64, len: usize) -> Vec<u8> {
    let mut d: Vec<u8> = (0..len.max(16)).map(|k| (n as usize * 13 + k * 5 + log as usize) as u8).collect();
    d[..8].copy_from_slice(&n.to_le_bytes());
    d
}

/// Records frames `from..to` of both logs: `sub` gets a small frame each
/// tick, `main` a large one. Commits every 5 ticks, and at the end.
fn record<D: BlockDev>(r: &mut Recorder<D>, from: i64, to: i64) {
    for n in from..to {
        for (log, len) in [(SUB, 1500), (MAIN, 6000)] {
            let d = payload(log, n, len);
            let f = Frame { track_id: 0, ftype: FType::Key, pts: n, dts: n, wall_ns: T0 + n * SEC / 10, data: &d };
            r.append(log, &f).unwrap();
        }
        if n % 5 == 4 {
            r.commit().unwrap();
        }
    }
    r.commit().unwrap();
}

fn recorder(d: &Arc<SimDev>) -> Recorder<Arc<SimDev>> {
    let wc = WriterConfig { chunk: 16 * 1024, dir_every: 8, max_lag_ns: 0 };
    Recorder::open(Volume::open(d.clone()).unwrap(), wc).unwrap()
}

/// Frame numbers of `log` as `vol` reads them, each checked against its payload.
fn numbers<D: BlockDev>(vol: &Volume<D>, log: u16) -> Vec<i64> {
    let len = if log == SUB { 1500 } else { 6000 };
    let frames = read_log(vol, log).unwrap().frames;
    frames
        .iter()
        .map(|f| {
            assert_eq!(f.data, payload(log, f.pts, len), "log {log} frame {}", f.pts);
            assert_eq!(f.t_key, T0 + f.pts * SEC / 10);
            f.pts
        })
        .collect()
}

fn view(sources: Vec<Box<dyn SegmentSource>>) -> Volume<Arc<VirtualDev>> {
    Volume::open_virtual(Arc::new(VirtualDev::new(sources).unwrap())).unwrap()
}

fn bucket(store: &Arc<MemStore>) -> Box<dyn SegmentSource> {
    Box::new(ObjectSource::open(store.clone(), "cameras", &UUID, 4).unwrap())
}

fn card_source(d: &Arc<SimDev>) -> Box<dyn SegmentSource> {
    Box::new(CardSource::new(Volume::open(d.clone()).unwrap()).unwrap())
}

/// The closed segments of `log` on the card: `(seq, idx)`.
fn closed(d: &Arc<SimDev>, log: u16) -> Vec<(u64, u32)> {
    let v = Volume::open(d.clone()).unwrap();
    let segs = live_segments(&v, log).unwrap();
    let has_sum = |idx: u32, h: &SegHeader| v.read_summary(log, idx, h.seg_seq, h.crc).unwrap().is_some();
    segs.iter().filter(|(idx, h)| has_sum(*idx, h)).map(|(idx, h)| (h.seg_seq, *idx)).collect()
}

// spec: R12.1, R12.2, R12.8

#[test]
fn everything_uploaded_reads_back_from_the_bucket_alone() {
    let d = card(40, 200);
    let mut r = recorder(&d);
    record(&mut r, 0, 1500); // sub: about 35 segments; main: about 140
    drop(r);
    let v = Volume::open(d.clone()).unwrap();
    let store = Arc::new(MemStore::new());
    let mut up = Uploader::new(&v, store.clone(), &cfg()).unwrap();
    let n = up.drain().unwrap();
    let st = up.stats().clone();
    assert!(st.bad.is_empty() && st.logs.iter().all(|l| l.lost_before_upload == 0 && l.backlog == 0), "{st:?}");

    // One object per closed segment, the segment's bytes unchanged, under a
    // key that sorts by sequence number; and the superblock.
    let objects = store.snapshot();
    let mut segs = 0;
    for (log, name) in [(SUB, "sub"), (MAIN, "main")] {
        let c = closed(&d, log);
        assert!(c.len() > 30);
        for &(seq, idx) in &c {
            let key = format!("cameras/{}/{name}/seg/{seq:016x}", "c1".repeat(16));
            assert_eq!(objects[&key], v.read_segment(log, idx).unwrap(), "{key}");
            segs += 1;
        }
        let listed = store.list_all(&keys::seg_prefix(&vol_key(), name)).unwrap();
        assert_eq!(
            listed.iter().map(|k| keys::seq_of(k).unwrap()).collect::<Vec<_>>(),
            c.iter().map(|x| x.0).collect::<Vec<_>>()
        );
        // The open segment stays on the card.
        assert_eq!(c.last().unwrap().0 + 1, live_segments(&v, log).unwrap().last().unwrap().1.seg_seq);
    }
    assert_eq!((n, st.logs[0].uploaded + st.logs[1].uploaded), (segs, segs));
    assert_eq!(objects[&keys::superblock(&vol_key())], d.image()[..BLOCK_SIZE]);

    // Index chunks: main has passed 128 segments, so its first chunk is
    // written; it says of each segment what the header and summary do.
    assert!(closed(&d, MAIN).len() as u64 > CHUNK_SEGS);
    let (log_id, entries) = chunk::decode(&objects[&keys::idx(&vol_key(), "main", 1)]).unwrap();
    assert_eq!((log_id, entries.len() as u64), (MAIN, CHUNK_SEGS));
    for (e, &(seq, idx)) in entries.iter().zip(&closed(&d, MAIN)) {
        let seg = v.read_segment(MAIN, idx).unwrap();
        let h = SegHeader::decode(&seg[..BLOCK_SIZE]).unwrap();
        let sum = Summary::decode(&seg[summary_off(SEG) as usize..][..BLOCK_SIZE]).unwrap();
        assert_eq!(
            (e.seg_seq, e.hdr_crc, e.epoch, e.t_first),
            (seq, hdr_crc_of(&seg[..BLOCK_SIZE]), h.epoch, h.t_first)
        );
        assert_eq!((e.t_last, e.epoch_last, e.flags, &e.raps), (sum.t_last, sum.epoch_last, sum.flags, &sum.raps));
    }
    assert_eq!(st.logs[MAIN as usize].chunks, 1);
    assert!(!objects.contains_key(&keys::idx(&vol_key(), "sub", 1)), "sub's first chunk is not full yet");
    assert_eq!(objects.len() as u64, segs + 2);

    // The bucket alone is the volume: same index, same frames, bit-exact,
    // up to where the open segment begins.
    let cloud = view(vec![bucket(&store)]);
    for log in [SUB, MAIN] {
        let (card_ix, cloud_ix) = (LogIndex::build(&v, log).unwrap(), LogIndex::build(&cloud, log).unwrap());
        let key = |e: &cromo::SegEntry| (e.seq, e.epoch, e.epoch_last, e.t_first, e.t_last, e.has_summary, e.hdr_crc);
        let want: Vec<_> = card_ix.entries.iter().filter(|e| e.has_summary).map(key).collect();
        assert_eq!(cloud_ix.entries.iter().map(key).collect::<Vec<_>>(), want);
        let (on_card, in_cloud) = (numbers(&v, log), numbers(&cloud, log));
        assert_eq!(in_cloud[..], on_card[..in_cloud.len()], "log {log}");
        assert!(on_card.len() - in_cloud.len() < 60, "only the open segment's frames are missing");
    }
    // And it seeks by time like a card.
    let rd = LogReader::open(&cloud, SUB).unwrap();
    let mut ph = Playhead::new(0);
    assert!(ph.seek_time(&rd, None, T0 + 700 * SEC / 10));
    assert_eq!(ph.frames(&rd).take(5).map(|f| f.frame.pts).collect::<Vec<_>>(), [700, 701, 702, 703, 704]);
}

// spec: R12.3

#[test]
fn an_uploader_killed_anywhere_converges_to_the_same_bucket() {
    // What an uploader that is never interrupted leaves.
    let reference = {
        let d = card(60, 200);
        let mut r = recorder(&d);
        for phase in 0..3 {
            record(&mut r, phase * 500, (phase + 1) * 500);
        }
        let v = Volume::open(d.clone()).unwrap();
        let store = MemStore::new();
        Uploader::new(&v, &store, &cfg()).unwrap().drain().unwrap();
        store.snapshot()
    };
    assert!(reference.keys().any(|k| k.contains("/idx/")));

    for seed in 0..12u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let d = card(60, 200);
        let mut r = recorder(&d);
        let store = MemStore::new();
        let mut kills = 0;
        for phase in 0..3 {
            record(&mut r, phase * 500, (phase + 1) * 500);
            let v = Volume::open(d.clone()).unwrap();
            // The uploader runs while the recorder does, and dies a few
            // times: mid-object, or between an object and its index chunk.
            for _ in 0..rng.random_range(1..4) {
                store.fail_puts_after(rng.random_range(0..40));
                let died = Uploader::new(&v, &store, &cfg()).and_then(|mut u| u.drain()).is_err();
                kills += died as u32;
            }
        }
        store.fail_puts_after(u64::MAX);
        let v = Volume::open(d.clone()).unwrap();
        let mut up = Uploader::new(&v, &store, &cfg()).unwrap();
        up.drain().unwrap();
        assert!(up.stats().bad.is_empty() && up.stats().logs.iter().all(|l| l.lost_before_upload == 0));
        assert!(kills > 0, "seed {seed}");
        let got = store.snapshot();
        let only = |a: &Objects, b: &Objects| a.keys().filter(|k| !b.contains_key(*k)).cloned().collect::<Vec<_>>();
        assert_eq!((only(&got, &reference), only(&reference, &got)), (vec![], vec![]), "seed {seed}: extra, missing");
        assert!(got == reference, "seed {seed}: same keys, different bytes");
        // No state is kept on the card: the uploader never wrote to it.
        assert_eq!(Uploader::new(&v, &store, &cfg()).unwrap().drain().unwrap(), 0);
    }
}

// spec: R12.3

#[test]
fn the_uploader_never_writes_to_the_card() {
    let d = card(40, 200);
    record(&mut recorder(&d), 0, 300);
    let before = (d.stats(), d.image());
    let v = Volume::open(d.clone()).unwrap();
    let store = MemStore::new();
    assert!(Uploader::new(&v, &store, &cfg()).unwrap().drain().unwrap() > 10);
    assert_eq!(d.stats(), before.0);
    assert!(d.image() == before.1);
}

/// Every segment object is whole and the segment its key names.
fn check_objects(store: &MemStore) {
    for (key, data) in store.snapshot() {
        let Some(seq) = keys::seq_of(&key).filter(|_| key.contains("/seg/")) else { continue };
        let h = SegHeader::decode(&data[..BLOCK_SIZE]).unwrap();
        assert_eq!(h.seg_seq, seq, "{key} holds another lap's segment");
        assert_eq!(scan_segment_padded(&data, seq, 4096).stop, ScanStop::Full, "{key}");
        let sum = Summary::decode(&data[summary_off(SEG) as usize..][..BLOCK_SIZE]).unwrap();
        assert_eq!((sum.seg_seq, sum.hdr_crc), (seq, hdr_crc_of(&data[..BLOCK_SIZE])), "{key}");
    }
}

// spec: R12.5, R12.6

#[test]
fn when_the_ring_overtakes_the_upload_the_urgent_log_is_complete_and_losses_are_counted() {
    // Small rings, and an uplink that carries one segment per 12 frames:
    // about twice what sub produces, a fifth of what main does.
    let d = card(8, 12);
    let mut r = recorder(&d);
    let store = Arc::new(MemStore::new());
    let mut st = Default::default();
    for step in 0..125 {
        record(&mut r, step * 12, (step + 1) * 12);
        let v = Volume::open(d.clone()).unwrap();
        let mut up = Uploader::new(&v, store.clone(), &cfg()).unwrap();
        up.step(0).unwrap();
        merge(&mut st, up.stats());
    }
    let (sub, main): (&cromo_sync::upload::LogStats, _) = (&st.logs[0], &st.logs[1]);
    // sub: every segment, none lost, in an unbroken run from the first.
    let subs: Vec<u64> =
        store.list_all(&keys::seg_prefix(&vol_key(), "sub")).unwrap().iter().filter_map(|k| keys::seq_of(k)).collect();
    assert_eq!(sub.lost_before_upload, 0);
    assert_eq!(subs, (1..=subs.len() as u64).collect::<Vec<_>>());
    assert!(subs.len() as u64 + 2 >= closed(&d, SUB).last().unwrap().0, "sub is up to date: {subs:?}");
    // main: what the uplink had left over, and every segment it missed is counted.
    let mains: Vec<u64> =
        store.list_all(&keys::seg_prefix(&vol_key(), "main")).unwrap().iter().filter_map(|k| keys::seq_of(k)).collect();
    assert!(main.uploaded > 5 && main.lost_before_upload > 20, "{main:?}");
    assert_eq!(main.uploaded, mains.len() as u64);
    let reached = *mains.last().unwrap();
    assert_eq!(
        main.uploaded + main.lost_before_upload,
        reached - mains[0] + 1,
        "uploaded or counted lost, nothing skipped silently"
    );
    assert!(mains.windows(2).all(|w| w[0] < w[1]));
    check_objects(&store);
    assert!(st.bad.is_empty());
}

fn merge(total: &mut cromo_sync::SyncStats, s: &cromo_sync::SyncStats) {
    if total.logs.is_empty() {
        total.logs = vec![Default::default(); s.logs.len()];
    }
    for (t, s) in total.logs.iter_mut().zip(&s.logs) {
        t.uploaded += s.uploaded;
        t.lost_before_upload += s.lost_before_upload;
        t.bad_segments += s.bad_segments;
    }
    total.bad.extend(s.bad.iter().copied());
}

// spec: R12.8, R12.9

#[test]
fn playback_runs_from_the_bucket_into_the_card() {
    // sub's ring holds 8 segments; the uploader keeps up, so the bucket has
    // its whole history and the card the recent past.
    let d = card(8, 12);
    let mut r = recorder(&d);
    let store = Arc::new(MemStore::new());
    for step in 0..60 {
        record(&mut r, step * 25, (step + 1) * 25);
        let v = Volume::open(d.clone()).unwrap();
        let mut cfg = cfg();
        cfg.order.truncate(1);
        Uploader::new(&v, store.clone(), &cfg).unwrap().drain().unwrap();
    }
    let all: Vec<i64> = (0..1500).collect();
    let v = Volume::open(d.clone()).unwrap();
    let on_card = numbers(&v, SUB);
    let in_cloud = numbers(&view(vec![bucket(&store)]), SUB);
    assert!(on_card.len() < 500 && on_card.last() == Some(&1499), "the card has only the recent past");
    assert!(
        in_cloud[0] == 0 && in_cloud.len() > 1400 && in_cloud.last() < Some(&1499),
        "the bucket lacks the open segment"
    );

    // Card first, bucket behind it: one log, every frame once, in order.
    let tiered = view(vec![card_source(&d), bucket(&store)]);
    assert_eq!(numbers(&tiered, SUB), all);
    // A playhead crosses from bucket-only history into card-only footage.
    let rd = LogReader::open(&tiered, SUB).unwrap();
    let mut ph = Playhead::new(0);
    assert!(ph.seek_oldest(&rd));
    assert_eq!(ph.frames(&rd).map(|f| f.frame.pts).collect::<Vec<_>>(), all);
    assert!(ph.seek_time(&rd, None, T0 + 100 * SEC / 10));
    assert_eq!(ph.next(&rd).unwrap().frame.pts, 100);

    // The same view serves what the card holds from the card.
    let rd = LogReader::open(&tiered, SUB).unwrap();
    let gets = store.gets.load(std::sync::atomic::Ordering::Relaxed);
    let mut ph = Playhead::new(0);
    assert!(ph.seek_time(&rd, None, T0 + 1400 * SEC / 10));
    assert_eq!(ph.frames(&rd).map(|f| f.frame.pts).collect::<Vec<_>>(), (1400..1500).collect::<Vec<_>>());
    // (The playhead looks up the track's description at the start of the
    // log, which is in the bucket: one segment, not the footage played.)
    let asked = store.gets.load(std::sync::atomic::Ordering::Relaxed) - gets;
    assert!(asked <= 2, "recent footage came from the bucket: {asked} requests");

    // The card alone, as a view, is the card.
    assert_eq!(numbers(&view(vec![card_source(&d)]), SUB), on_card);
    // The bucket unreachable: what the card holds still plays.
    store.set_unreachable(true);
    assert_eq!(numbers(&tiered, SUB), on_card);
    store.set_unreachable(false);

    // The card records on and reclaims segments the view thought it had:
    // each read checks the segment is still that one, and falls through
    // to the bucket.
    for (from, to) in [(1500, 1600), (1600, 1700), (1700, 1800)] {
        record(&mut r, from, to);
        let v = Volume::open(d.clone()).unwrap();
        let mut up = Uploader::new(&v, store.clone(), &SyncConfig { order: vec!["sub".into()], ..cfg() }).unwrap();
        up.drain().unwrap();
        assert_eq!(up.stats().logs[0].lost_before_upload, 0);
    }
    let now_on_card = numbers(&Volume::open(d.clone()).unwrap(), SUB);
    assert!(now_on_card[0] > 1499, "everything the view saw on the card has been reclaimed");
    let stale = numbers(&tiered, SUB);
    assert!(stale.windows(2).all(|w| w[0] < w[1]) && stale[0] == 0, "{:?}", &stale[..5]);
    let missing: Vec<i64> = (0..1500).filter(|x| stale.binary_search(x).is_err()).collect();
    assert!(missing.is_empty(), "a reclaimed segment was read as the old one: {missing:?} of {}", stale.len());
}

// spec: R12.4

#[test]
fn a_segment_that_fails_its_checks_is_reported_and_not_uploaded() {
    let d = card(40, 200);
    record(&mut recorder(&d), 0, 600);
    let v = Volume::open(d.clone()).unwrap();
    // The card goes bad under three closed segments: a payload byte, a
    // record header, a summary.
    let c = closed(&d, MAIN);
    let off = |i: usize| v.seg_offset(MAIN, c[i].1).unwrap();
    let mut rng = StdRng::seed_from_u64(3);
    d.flip_bits(&mut rng, off(5) + 20_000..off(5) + 20_001, 1);
    d.flip_bits(&mut rng, off(9) + 4096 + 8..off(9) + 4096 + 9, 1);
    d.flip_bits(&mut rng, off(14) + summary_off(SEG) as u64 + 16..off(14) + summary_off(SEG) as u64 + 17, 1);
    let bad: Vec<(u16, u64)> = [5, 9, 14].iter().map(|&i| (MAIN, c[i].0)).collect();

    let store = Arc::new(MemStore::new());
    let mut up = Uploader::new(&v, store.clone(), &cfg()).unwrap();
    up.drain().unwrap();
    assert_eq!(up.stats().bad, bad);
    assert_eq!(up.stats().logs[MAIN as usize].bad_segments, 3);
    let mains: Vec<u64> =
        store.list_all(&keys::seg_prefix(&vol_key(), "main")).unwrap().iter().filter_map(|k| keys::seq_of(k)).collect();
    let want: Vec<u64> = c.iter().map(|x| x.0).filter(|s| !bad.contains(&(MAIN, *s))).collect();
    assert_eq!(mains, want, "the segments around the bad ones are uploaded");
    check_objects(&store);
}

// spec: R12.7

#[test]
fn uploads_keep_to_the_rate_and_stop_while_paused() {
    let d = card(40, 200);
    record(&mut recorder(&d), 0, 600);
    let v = Volume::open(d.clone()).unwrap();
    let store = MemStore::new();
    // 32 KiB/s: one 64 KiB segment every two seconds, after the first.
    let mut up = Uploader::new(&v, &store, &SyncConfig { rate: 32 * 1024, ..cfg() }).unwrap();
    let mut uploaded = 0;
    for ms in (0..20_000u64).step_by(100) {
        match up.step(ms * 1_000_000).unwrap() {
            Step::Uploaded { bytes, .. } => uploaded += bytes,
            Step::Wait(ns) => assert!(ns > 0 && ns <= 2 * SEC as u64),
            s => panic!("{s:?}"),
        }
        assert!(uploaded <= SEG as u64 + 32 * 1024 * ms / 1000, "ahead of the rate at {ms} ms");
    }
    assert!(uploaded >= 9 * SEG as u64, "{uploaded}");
    up.set_paused(true);
    assert_eq!(up.step(3600 * SEC as u64).unwrap(), Step::Paused);
    up.set_paused(false);
    assert!(matches!(up.step(3600 * SEC as u64).unwrap(), Step::Uploaded { .. }));
}

// spec: R12.10

#[test]
fn a_directory_is_an_object_store() {
    let dir = std::env::temp_dir().join(format!("cromo-sync-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let stores: [Box<dyn ObjectStore>; 2] = [Box::new(DirStore::new(&dir).unwrap()), Box::new(MemStore::new())];
    for s in &stores {
        assert_eq!(s.get("a/b/seg/0000000000000002").unwrap(), None);
        for n in [3u64, 1, 2, 10] {
            s.put(&format!("a/b/seg/{n:016x}"), &n.to_le_bytes().repeat(100)).unwrap();
        }
        s.put("a/b/idx/0000000000000001", b"chunk").unwrap();
        s.put("a/superblock", b"sb").unwrap();
        // Keys list in order, from after a given key, a page at a time.
        let all = s.list_all("a/b/seg/").unwrap();
        assert_eq!(all.iter().map(|k| keys::seq_of(k).unwrap()).collect::<Vec<_>>(), [1, 2, 3, 10]);
        assert_eq!(s.list("a/b/seg/", &all[1], 1).unwrap(), [all[2].clone()]);
        assert_eq!(s.last("a/b/seg/").unwrap().as_deref().and_then(keys::seq_of), Some(10));
        assert_eq!(s.list_all("a/").unwrap().len(), 6);
        assert!(s.list_all("a/c/").unwrap().is_empty());
        // Ranges, short at the end of the object.
        assert_eq!(s.get_range(&all[2], 8, 8).unwrap().unwrap(), 3u64.to_le_bytes());
        assert_eq!(s.get_range(&all[2], 796, 100).unwrap().unwrap().len(), 4);
        assert_eq!(s.get(&all[0]).unwrap().unwrap().len(), 800);
        // Putting the same bytes again is harmless.
        s.put("a/superblock", b"sb").unwrap();
    }
    assert!(DirStore::new(&dir).unwrap().put("a/../../escape", b"x").is_err());
    std::fs::remove_dir_all(&dir).unwrap();

    // The mirror works the same on files: upload, then read back.
    let d = card(40, 200);
    record(&mut recorder(&d), 0, 300);
    let v = Volume::open(d.clone()).unwrap();
    let files = Arc::new(DirStore::new(&dir).unwrap());
    Uploader::new(&v, files.clone(), &cfg()).unwrap().drain().unwrap();
    let cloud = view(vec![Box::new(ObjectSource::open(files, "cameras", &UUID, 2).unwrap())]);
    let (got, want) = (numbers(&cloud, MAIN), numbers(&v, MAIN));
    assert!(got.len() > 200 && got[..] == want[..got.len()]);
    std::fs::remove_dir_all(&dir).unwrap();
}

// spec: R12.2

#[test]
fn index_chunks_round_trip_and_reject_damage() {
    let raps = |n: u32| {
        (0..n)
            .map(|i| cromo::format::RapEntry {
                offset: 4096 + i * 100,
                track_id: (i % 3) as u8,
                ftype: if i % 2 == 0 { FType::Key } else { FType::SeekP },
                pts: -5 + i as i64,
                t_key: T0 + i as i64,
            })
            .collect()
    };
    let entries: Vec<chunk::Entry> = (0..5u64)
        .map(|i| chunk::Entry {
            seg_seq: 129 + i,
            hdr_crc: 0xDEAD_0000 + i as u32,
            epoch: 2,
            t_first: T0,
            t_last: T0 + SEC,
            epoch_last: 3,
            flags: (i % 2) as u16,
            raps: raps(i as u32 * 7),
        })
        .collect();
    let b = chunk::encode(1, &entries);
    assert_eq!(chunk::decode(&b), Some((1, entries.clone())));
    assert_eq!(chunk::decode(&chunk::encode(0, &[])), Some((0, Vec::new())));
    for i in [0, 5, 9, 20, b.len() - 1] {
        let mut c = b.clone();
        c[i] ^= 1;
        assert_eq!(chunk::decode(&c), None, "byte {i}");
    }
    assert_eq!(chunk::decode(&b[..b.len() - 1]), None);
    // Chunk g covers sequence numbers g × 128 + 1 ..= (g + 1) × 128.
    assert_eq!(
        [chunk::first_of(1), chunk::first_of(128), chunk::first_of(129), chunk::first_of(300)],
        [1, 1, 129, 257]
    );
}

/// The whole bucket for a volume, by key, to compare runs.
type Objects = BTreeMap<String, Vec<u8>>;
