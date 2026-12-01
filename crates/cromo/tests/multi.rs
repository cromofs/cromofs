//! Multi-card volumes (SPEC §2 R2.13–R2.14, R3.17, R4.8, R6.10, R7.29):
//! several member devices as one pool of zones.

use std::sync::Arc;

use cromo::format::{BLOCK_SIZE, FType, Policy, SegHeader, Superblock, sb_copy_of};
use cromo::sim::{CrashOpts, Faults, SimDev};
use cromo::{
    BlockDev, Error, Frame, MemberState, MkfsOptions, MultiDev, Recorder, Volume, WriterConfig, ZoneTable,
    find_superblocks, mkfs, mkfs_multi, read_log,
};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const SEG: u32 = 64 * 1024;
const ZONE: u32 = 2;
const SEC: i64 = 1_000_000_000;
const T0: i64 = 1_700_000_000 * SEC;
const A: u16 = 0;
const B: u16 = 1;

type Dev = Arc<MultiDev<Arc<SimDev>>>;

fn cfg() -> WriterConfig {
    WriterConfig { chunk: 16 * 1024, dir_every: 4, max_lag_ns: 0 }
}

fn opts() -> MkfsOptions {
    let logs = vec![("a".into(), 1), ("b".into(), 1)];
    MkfsOptions { seg_size: SEG, logs, zone_segs: ZONE, ..MkfsOptions::new([0x4D; 16], 0) }
}

/// Members of `zones[i]` zones each, formatted as one volume.
fn members(zones: &[u64]) -> Vec<Arc<SimDev>> {
    members_of(zones, ZONE)
}

fn members_of(zones: &[u64], zone_segs: u32) -> Vec<Arc<SimDev>> {
    let devs: Vec<Arc<SimDev>> =
        zones.iter().map(|z| Arc::new(SimDev::new((z * zone_segs as u64 + 2) * SEG as u64))).collect();
    mkfs_multi(&devs, &MkfsOptions { zone_segs, ..opts() }).unwrap();
    devs
}

fn assemble(devs: &[Arc<SimDev>]) -> Dev {
    Arc::new(MultiDev::open(devs.to_vec()).unwrap())
}

fn recorder(dev: &Dev) -> Recorder<Dev> {
    Recorder::open(Volume::open(dev.clone()).unwrap(), cfg()).unwrap()
}

/// Frame `n` of `log`: its number is in the payload, pts and wall time.
fn frame(r: &mut Recorder<Dev>, log: u16, n: i64, len: usize) -> cromo::Result<()> {
    frame_at(r, log, n, len, T0)
}

/// As [`frame`], on a clock that reads `t0` at frame 0.
fn frame_at(r: &mut Recorder<Dev>, log: u16, n: i64, len: usize, t0: i64) -> cromo::Result<()> {
    let mut d = vec![log as u8 + 1; len.max(16)];
    d[..8].copy_from_slice(&n.to_le_bytes());
    let f = Frame { track_id: 0, ftype: FType::Key, pts: n, dts: n, wall_ns: t0 + n * SEC / 10, data: &d };
    r.append(log, &f).map(|_| ())
}

/// The frame numbers of `log`, in log order (checked against the payloads).
fn numbers<D: BlockDev>(dev: D, log: u16) -> Vec<i64> {
    let v = Volume::open(dev).unwrap();
    let frames = read_log(&v, log).unwrap().frames;
    frames
        .iter()
        .map(|f| {
            let n = i64::from_le_bytes(f.data[..8].try_into().unwrap());
            assert_eq!(f.pts, n);
            assert!(f.data[8..].iter().all(|b| *b == log as u8 + 1));
            n
        })
        .collect()
}

fn zone_members(dev: &Dev, log: u16) -> Vec<usize> {
    let v = Volume::open(dev.clone()).unwrap();
    let sb = v.superblock().clone();
    let t = ZoneTable::probe(&v).unwrap();
    t.zones_of(log).iter().map(|(z, _)| sb.locate(z * sb.zone_segs).unwrap().0).collect()
}

// spec: R2.13

#[test]
fn every_member_carries_superblocks_that_describe_all() {
    let devs = members(&[6, 4, 5]);
    let sbs: Vec<Superblock> = devs.iter().map(|d| Superblock::decode(&d.image()[..BLOCK_SIZE]).unwrap()).collect();
    for (i, sb) in sbs.iter().enumerate() {
        assert_eq!((sb.member_idx as usize, sb.members.len()), (i, 3));
        assert_eq!(sb.dev_bytes, devs[i].size());
        assert_eq!(sb.for_member(0), sbs[0], "the members differ only in index and size");
        // SB1 is in the member's own last segment.
        let sb1 = (devs[i].size() / SEG as u64 - 1) * SEG as u64;
        assert_eq!(Superblock::decode(&devs[i].image()[sb1 as usize..][..BLOCK_SIZE]).unwrap(), *sb);
    }
    // Zones are numbered across the members in order: no table is needed
    // to find a segment.
    let sb = &sbs[0];
    assert_eq!((sb.data_segs(), sb.nzones()), (30, 15));
    assert_eq!(sb.members.iter().map(|m| (m.first_seg, m.nsegs)).collect::<Vec<_>>(), [(0, 12), (12, 8), (20, 10)]);
    assert_eq!(
        [sb.locate(0), sb.locate(11), sb.locate(12), sb.locate(29), sb.locate(30)],
        [Some((0, 1)), Some((0, 12)), Some((1, 1)), Some((2, 10)), None]
    );

    // Given in any order, they assemble the same volume.
    let dev = Arc::new(MultiDev::open(vec![devs[2].clone(), devs[0].clone(), devs[1].clone()]).unwrap());
    let v = Volume::open(dev.clone()).unwrap();
    assert_eq!(v.superblock(), &sbs[0]);
    assert_eq!(v.seg_offset(0, 12).unwrap(), devs[0].size() + SEG as u64);
    // One member alone is not the volume...
    let Err(Error::Geometry(e)) = Volume::open(devs[1].clone()).map(|_| ()) else { panic!("opened one member") };
    assert!(e.contains("member 1 of a 3-card volume"), "{e}");
    // ...but assembles a degraded one.
    let alone = MultiDev::open(vec![devs[1].clone()]).unwrap();
    assert_eq!(
        Volume::open(&alone).unwrap().member_states(),
        [MemberState::Missing, MemberState::Ok, MemberState::Missing]
    );

    // The same member twice, or a card of another volume, is refused.
    assert!(MultiDev::open(vec![devs[0].clone(), devs[0].clone()]).is_err());
    let other = Arc::new(SimDev::new(devs[1].size()));
    mkfs(&other, &MkfsOptions { vol_uuid: [9; 16], ..opts() }).unwrap();
    assert!(MultiDev::open(vec![devs[0].clone(), other]).is_err());
    let foreign = members(&[6, 4]);
    assert!(MultiDev::open(vec![devs[0].clone(), foreign[1].clone()]).is_err());

    // An ordinary volume is a one-member MultiDev and behaves as before.
    let plain = Arc::new(SimDev::new(40 * SEG as u64));
    mkfs(&plain, &opts()).unwrap();
    let one = MultiDev::open(vec![plain.clone()]).unwrap();
    assert!(!Volume::open(&one).unwrap().superblock().is_multi());
}

// spec: R2.13, R3.16, R3.17

#[test]
fn a_log_spans_members_and_every_header_can_rebuild_its_own_card() {
    let devs = members(&[4, 4]);
    let dev = assemble(&devs);
    let mut r = recorder(&dev);
    // 12 segments of data for an 8-zone, 16-segment volume shared by two logs.
    for n in 0..150 {
        frame(&mut r, A, n, 4000).unwrap();
        frame(&mut r, B, n, 1000).unwrap();
        if n % 10 == 9 {
            r.commit().unwrap();
        }
    }
    r.close().unwrap();
    let za = zone_members(&dev, A);
    assert!(za.contains(&0) && za.contains(&1), "log a has zones on both cards: {za:?}");
    let got = numbers(dev.clone(), A);
    assert_eq!(got, (150 - got.len() as i64..150).collect::<Vec<_>>(), "the newest frames, in order");
    assert_eq!(numbers(dev.clone(), B), (0..150).collect::<Vec<_>>());

    // Every header carries the superblock of the card it is on, and where
    // every log was.
    for (m, d) in devs.iter().enumerate() {
        let img = d.image();
        let mut seen = 0;
        for seg in 1..=8usize {
            let b = &img[seg * SEG as usize..][..BLOCK_SIZE];
            let Ok(h) = SegHeader::decode(b) else { continue };
            seen += 1;
            assert_eq!(sb_copy_of(b).unwrap().0.member_idx as usize, m);
            assert_eq!(h.hints[h.log_id as usize].seq, h.seg_seq, "a header knows its own log exactly");
            // And the other log no further than it has got.
            assert!(h.hints.len() <= 2 && h.hints.iter().all(|x| x.seq <= 16));
        }
        assert!(seen > 0);
        // So a card that lost both superblocks gets its own back.
        d.write_at(&[0u8; BLOCK_SIZE], 0).unwrap();
        d.write_at(&[0u8; BLOCK_SIZE], (d.size() / SEG as u64 - 1) * SEG as u64).unwrap();
        let found = find_superblocks(d);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].sb.member_idx as usize, m);
    }
}

// spec: R4.8

#[test]
fn heads_go_to_different_members_and_guaranteed_logs_to_the_least_worn() {
    // Fresh volume: every zone is free, so placement decides.
    let devs = members(&[4, 4]);
    let dev = assemble(&devs);
    let mut r = recorder(&dev);
    frame(&mut r, A, 0, 100).unwrap();
    frame(&mut r, B, 0, 100).unwrap();
    r.commit().unwrap();
    assert_eq!(zone_members(&dev, A), [0]);
    assert_eq!(zone_members(&dev, B), [1], "the second log's head is on the other card");
    // Each log's next zone stays on its own card while there is room there.
    for n in 1..60 {
        frame(&mut r, A, n, 4000).unwrap();
    }
    r.commit().unwrap();
    let za = zone_members(&dev, A);
    assert!(za.len() >= 2 && za.iter().all(|m| *m == 0), "{za:?}");

    // A guaranteed log prefers the least worn card, even next to another head.
    let devs = members(&[4, 4]);
    let dev = assemble(&devs);
    let mut r = recorder(&dev);
    r.set_policy(B, Policy::Guaranteed { retain_ns: 3600 * SEC as u64 }).unwrap();
    r.set_member_wear(&[40, 3]);
    frame(&mut r, A, 0, 100).unwrap();
    frame(&mut r, B, 0, 100).unwrap();
    r.commit().unwrap();
    assert_eq!((zone_members(&dev, A), zone_members(&dev, B)), (vec![0], vec![1]));
    let devs = members(&[4, 4]);
    let dev = assemble(&devs);
    let mut r = recorder(&dev);
    r.set_policy(B, Policy::Guaranteed { retain_ns: 3600 * SEC as u64 }).unwrap();
    r.set_member_wear(&[3, 40]);
    frame(&mut r, A, 0, 100).unwrap();
    frame(&mut r, B, 0, 100).unwrap();
    r.commit().unwrap();
    assert_eq!((zone_members(&dev, A), zone_members(&dev, B)), (vec![0], vec![0]));
}

// spec: R6.10

#[test]
fn a_commit_flushes_only_the_members_written() {
    let devs = members(&[4, 4]);
    let dev = assemble(&devs);
    let mut r = recorder(&dev);
    let fresh = [devs[0].stats(), devs[1].stats()];
    frame(&mut r, A, 0, 100).unwrap();
    r.commit().unwrap();
    let (f0, f1) = (devs[0].stats().flushes, devs[1].stats().flushes);
    assert!(f0 > fresh[0].flushes);
    assert_eq!(devs[1].stats(), fresh[1], "nothing was written to the second card, so it is not flushed");
    frame(&mut r, B, 0, 100).unwrap();
    frame(&mut r, A, 1, 100).unwrap();
    r.commit().unwrap();
    assert!(devs[0].stats().flushes > f0 && devs[1].stats().flushes > f1, "both cards had pending writes");
    // After the commit both cards hold their frames across a power cut.
    let cut: Vec<Arc<SimDev>> = devs
        .iter()
        .map(|d| Arc::new(d.crash(&mut StdRng::seed_from_u64(1), CrashOpts { p_keep: 0.0, p_tear: 0.0 })))
        .collect();
    let cut = assemble(&cut);
    assert_eq!((numbers(cut.clone(), A), numbers(cut, B)), (vec![0, 1], vec![0]));
}

// spec: R2.14

#[test]
fn a_pulled_member_leaves_a_gap_and_its_zones_rejoin_when_it_returns() {
    let devs = members(&[6, 6]);
    let dev = assemble(&devs);
    let mut r = recorder(&dev);
    let mut n = 0;
    let mut run = |r: &mut Recorder<Dev>, count: i64| {
        for _ in 0..count {
            frame(r, A, n, 4000).unwrap();
            frame(r, B, n, 4000).unwrap();
            n += 1;
            if n % 5 == 0 {
                r.commit().unwrap();
            }
        }
        r.commit().unwrap();
    };
    run(&mut r, 40);
    let before = (numbers(dev.clone(), A), numbers(dev.clone(), B));
    assert_eq!(before.0, (0..40).collect::<Vec<_>>());
    assert!(zone_members(&dev, B).contains(&1));

    // The second card is pulled. Recording goes on, on the first.
    let card = dev.detach(1).unwrap();
    run(&mut r, 30);
    assert!(!r.is_read_only());
    assert_eq!(Volume::open(dev.clone()).unwrap().member_states(), [MemberState::Ok, MemberState::Missing]);
    let during = (numbers(dev.clone(), A), numbers(dev.clone(), B));
    for (log, got) in [(A, &during.0), (B, &during.1)] {
        assert!(got.windows(2).all(|w| w[0] < w[1]), "log {log} in order: {got:?}");
        assert_eq!(*got.last().unwrap(), 69, "log {log} kept recording");
        assert!(zone_members(&dev, log).iter().all(|m| *m == 0));
    }
    // What was on the pulled card is a gap, exactly: log b had zones there.
    let lost: Vec<i64> = before.1.iter().copied().filter(|x| !during.1.contains(x)).collect();
    assert!(!lost.is_empty());
    // Every frame recorded after the pull is there (40..70), bar those in
    // the segment that was open on the pulled card.
    assert!((45..70).all(|x| during.1.contains(&x)), "{:?}", during.1);

    // The card returns: same volume, same member index.
    assert_eq!(MultiDev::check_member(Volume::open(dev.clone()).unwrap().superblock(), &*card), Some(1));
    dev.attach(1, (*card).clone()).unwrap();
    let after = numbers(dev.clone(), B);
    assert!(after.windows(2).all(|w| w[0] < w[1]), "in order: {after:?}");
    assert!(lost.iter().all(|x| after.contains(x)), "the pulled card's footage is back");
    assert!(during.1.iter().all(|x| after.contains(x)));
    // The writer sees its zones again and does not take them for free ones.
    // (There is room for this without reclaiming anything: 95 frames of 4 KB
    // per log in 12 zones of 128 KiB.)
    run(&mut r, 25);
    let end = numbers(dev.clone(), B);
    assert!(lost.iter().all(|x| end.contains(x)), "returned zones were overwritten as if free: {end:?}");
    assert_eq!(*end.last().unwrap(), 94);
    assert!(zone_members(&dev, A).contains(&1) || zone_members(&dev, B).contains(&1), "the card is in use again");
    r.close().unwrap();
}

// spec: R7.29

#[test]
fn a_volume_mounted_without_a_member_resumes_past_what_that_member_may_hold() {
    // With a clock that is set, the time alone puts new sequence numbers
    // past the old ones. Without one (here it reads before 1970), what the
    // headers on the present card know of each log has to.
    const UNSET: i64 = -1000 * SEC;
    for (absent, t0) in [(0usize, T0), (1, T0), (0, UNSET), (1, UNSET)] {
        let frame = |r: &mut Recorder<Dev>, log: u16, n: i64, len: usize| frame_at(r, log, n, len, t0);
        let devs = members(&[6, 6]);
        let dev = assemble(&devs);
        let mut r = recorder(&dev);
        for n in 0..40 {
            frame(&mut r, A, n, 4000).unwrap();
            frame(&mut r, B, n, 300).unwrap();
        }
        r.close().unwrap();
        let full = (numbers(dev.clone(), A), numbers(dev.clone(), B));

        // Mount with one card: degraded, readable, and writable.
        let present = devs[1 - absent].clone();
        let part: Dev = Arc::new(MultiDev::open(vec![present]).unwrap());
        let seen = (numbers(part.clone(), A), numbers(part.clone(), B));
        assert!(seen.0.len() < full.0.len() || seen.1.len() < full.1.len(), "something was on the absent card");
        let mut r = recorder(&part);
        for n in 40..70 {
            frame(&mut r, A, n, 4000).unwrap();
            frame(&mut r, B, n, 300).unwrap();
        }
        if t0 == T0 {
            // No log opens 2^20 segments a second, so the time is a floor
            // for every sequence number ever used before now.
            let floor = ((T0 / SEC) as u64) << 20;
            assert!(r.position(A).unwrap().next_seq > floor && r.position(B).unwrap().next_seq > floor);
        }
        r.close().unwrap();
        // Nothing it could see was overwritten: there was room.
        for (log, old) in [(A, &seen.0), (B, &seen.1)] {
            let now = numbers(part.clone(), log);
            assert!(old.iter().all(|x| now.contains(x)));
            assert!((40..70).all(|x| now.contains(&x)), "log {log}: {now:?}");
        }

        // Both cards again: one log, in order, with everything from both.
        let both = assemble(&devs);
        for (log, old) in [(A, &full.0), (B, &full.1)] {
            let now = numbers(both.clone(), log);
            assert!(now.windows(2).all(|w| w[0] < w[1]), "absent {absent} t0 {t0} log {log} out of order: {now:?}");
            assert!(old.iter().all(|x| now.contains(x)), "absent {absent} t0 {t0} log {log} lost old frames: {now:?}");
            assert!((40..70).all(|x| now.contains(&x)));
        }
        // And it records on from there.
        let mut r = recorder(&both);
        for n in 70..80 {
            frame(&mut r, A, n, 4000).unwrap();
            frame(&mut r, B, n, 300).unwrap();
        }
        r.close().unwrap();
        for log in [A, B] {
            let now = numbers(both.clone(), log);
            assert!(now.windows(2).all(|w| w[0] < w[1]));
            assert_eq!(*now.last().unwrap(), 79);
        }
    }
}

// spec: R3.17, R7.29

#[test]
fn a_log_wholly_on_the_absent_member_resumes_from_what_other_headers_remember() {
    // No clock, and log a ends up cycling through two zones of the first
    // card while the guaranteed log b takes everything else: nothing of a
    // is on the second card, and its sequence numbers are far beyond the
    // number of segments the first card has.
    const UNSET: i64 = -100_000 * SEC;
    let devs = members(&[6, 6]);
    let dev = assemble(&devs);
    let mut r = recorder(&dev);
    r.set_policy(B, Policy::Guaranteed { retain_ns: 1_000_000 * SEC as u64 }).unwrap();
    for n in 0..600 {
        frame_at(&mut r, A, n, 4000, UNSET).unwrap();
        frame_at(&mut r, B, n, 4000, UNSET).unwrap();
    }
    r.close().unwrap();
    let before = numbers(dev.clone(), A);
    let seq_a = Recorder::open(Volume::open(dev.clone()).unwrap(), cfg()).unwrap().position(A).unwrap().next_seq;
    assert!(seq_a > 12 + 1, "log a lapped: next seq {seq_a}");
    assert!(zone_members(&dev, A).iter().all(|m| *m == 0) && zone_members(&dev, B).contains(&1));

    let part: Dev = Arc::new(MultiDev::open(vec![devs[1].clone()]).unwrap());
    assert!(numbers(part.clone(), A).is_empty(), "nothing of log a is on the present card");
    let mut r = recorder(&part);
    for n in 600..610 {
        frame_at(&mut r, A, n, 4000, UNSET).unwrap();
    }
    assert!(r.position(A).unwrap().next_seq > seq_a, "resumed at {:?}, was at {seq_a}", r.position(A));
    r.close().unwrap();

    let both = assemble(&devs);
    let now = numbers(both.clone(), A);
    assert!(now.windows(2).all(|w| w[0] < w[1]), "{now:?}");
    assert!(before.iter().all(|x| now.contains(x)) && (600..610).all(|x| now.contains(&x)), "{before:?} then {now:?}");
}

// spec: R2.14, R7.29

#[test]
fn a_member_attached_while_recording_brings_its_footage_back() {
    let devs = members(&[6, 6]);
    let dev = assemble(&devs);
    let mut r = recorder(&dev);
    for n in 0..40 {
        frame(&mut r, A, n, 4000).unwrap();
        frame(&mut r, B, n, 4000).unwrap();
    }
    r.close().unwrap();
    let full = numbers(dev.clone(), B);
    assert!(zone_members(&dev, B).contains(&1));

    // The recorder starts with the second card absent, so it has never
    // seen that card's zones.
    let part: Dev = Arc::new(MultiDev::open(vec![devs[0].clone()]).unwrap());
    let mut r = recorder(&part);
    for n in 40..60 {
        frame(&mut r, A, n, 4000).unwrap();
        frame(&mut r, B, n, 4000).unwrap();
    }
    r.commit().unwrap();
    // The card is put back while it records. Its zones hold footage: the
    // recorder must not take them for free ones.
    part.attach(1, devs[1].clone()).unwrap();
    for n in 60..100 {
        frame(&mut r, A, n, 4000).unwrap();
        frame(&mut r, B, n, 4000).unwrap();
    }
    r.close().unwrap();
    for log in [A, B] {
        let now = numbers(part.clone(), log);
        assert!(now.windows(2).all(|w| w[0] < w[1]), "log {log}: {now:?}");
        assert!((40..100).all(|x| now.contains(&x)), "log {log}: {now:?}");
    }
    let now = numbers(part.clone(), B);
    assert!(full.iter().all(|x| now.contains(x)), "footage on the returned card was overwritten: {now:?}");
    assert!(zone_members(&part, A).contains(&1) || zone_members(&part, B).iter().filter(|m| **m == 1).count() > 1);
}

// spec: R2.14

#[test]
fn a_log_leaves_a_dead_member_at_once() {
    // Zones of four segments: a writer that only gave up one segment at a
    // time would try the other three of its zone on the dead card.
    let devs = members_of(&[3, 3], 4);
    let dev = assemble(&devs);
    let mut r = recorder(&dev);
    frame(&mut r, A, 0, 4000).unwrap();
    r.commit().unwrap();
    assert_eq!(zone_members(&dev, A), [0]);
    dev.detach(0);
    for n in 1..40 {
        frame(&mut r, A, n, 4000).unwrap();
    }
    r.commit().unwrap();
    let st = r.stats(A);
    assert_eq!(st.abandoned_segments, 1, "{st:?}");
    assert!(st.dropped_bytes <= 5 * 4096, "only what was buffered for the open segment is lost: {st:?}");
    // Frame 0 is on the dead card; the frames buffered for its open segment
    // are lost; everything after is on the other card.
    let got = numbers(dev.clone(), A);
    assert_eq!(got, (40 - got.len() as i64..40).collect::<Vec<_>>());
    assert!(got.len() >= 33, "{got:?}");
    assert_eq!(zone_members(&dev, A).iter().filter(|m| **m == 1).count(), zone_members(&dev, A).len());
}

// spec: R2.14, R10.5

#[test]
fn a_worn_out_member_stays_readable_and_is_never_written_again() {
    let devs = members(&[6, 6]);
    let dev = assemble(&devs);
    let mut r = recorder(&dev);
    for n in 0..30 {
        frame(&mut r, A, n, 4000).unwrap();
        frame(&mut r, B, n, 4000).unwrap();
    }
    r.commit().unwrap();
    let on_b: Vec<i64> = numbers(dev.clone(), B);
    // The second card reaches its end of life: writes fail as write-protected.
    devs[1].set_faults(Faults { write_protect_after: Some(0), ..Faults::default() });
    let written = devs[1].stats().bytes_written;
    for n in 30..200 {
        frame(&mut r, A, n, 4000).unwrap();
        frame(&mut r, B, n, 4000).unwrap();
        if n % 5 == 0 {
            r.commit().unwrap();
        }
    }
    r.commit().unwrap();
    assert!(!r.is_read_only(), "one worn-out card does not stop the volume");
    assert_eq!(Volume::open(dev.clone()).unwrap().member_states(), [MemberState::Ok, MemberState::ReadOnly]);
    assert_eq!(devs[1].stats().bytes_written, written);
    // Its zones are still read, though the first card has been lapped.
    let now = numbers(dev.clone(), B);
    assert!(now.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(*now.last().unwrap(), 199);
    let frozen: Vec<i64> = on_b.iter().copied().filter(|x| now.contains(x)).collect();
    assert!(!frozen.is_empty(), "the worn card's footage is still there");
    assert!(now.len() < 200 - 30, "the first card wrapped");

    // The last writable card goes too: now the volume is read-only (R7.13).
    devs[0].set_faults(Faults { write_protect_after: Some(0), ..Faults::default() });
    let e = (200..400).find_map(|n| frame(&mut r, A, n, 4000).and_then(|_| r.commit()).err());
    assert!(matches!(e, Some(Error::WriteProtected)), "{e:?}");
    assert!(r.is_read_only());
    assert_eq!(*numbers(dev.clone(), B).last().unwrap(), 199);
}

// spec: R2.13, R2.14, R6.10, I1, I2, I3

#[test]
fn power_cuts_across_members_keep_every_committed_frame() {
    for seed in 0..40u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        // Big enough that nothing wraps: every committed frame must survive.
        let mut devs = members(&[14, 10, 12]);
        let mut next = [0i64; 2];
        // Frames a commit covered, and the first one not yet covered.
        let mut must: [Vec<i64>; 2] = [Vec::new(), Vec::new()];
        let mut pending;
        for round in 0..4 {
            let dev = assemble(&devs);
            for log in [A, B] {
                let got = numbers(dev.clone(), log);
                let l = log as usize;
                assert!(got.windows(2).all(|w| w[0] < w[1]), "seed {seed} round {round} log {log}: {got:?}");
                let have = |x: i64| got.binary_search(&x).is_ok();
                assert!(must[l].iter().all(|x| have(*x)), "seed {seed} round {round} log {log} lost a committed frame");
                assert!(got.last().is_none_or(|x| *x < next[l]));
            }
            // Frames lost in the cut are not sent again: numbers go on.
            pending = next;
            let mut r = recorder(&dev);
            let steps = rng.random_range(5..60);
            for _ in 0..steps {
                let log = rng.random_range(0..2u16);
                let len = [200, 3000, 20_000][rng.random_range(0..3)];
                frame(&mut r, log, next[log as usize], len).unwrap();
                next[log as usize] += 1;
                if rng.random_range(0..4) == 0 {
                    r.commit().unwrap();
                    for l in 0..2 {
                        must[l].extend(pending[l]..next[l]);
                    }
                    pending = next;
                }
            }
            // Power fails on every card at once; each keeps its own random
            // part of what was not flushed.
            let opts = CrashOpts { p_keep: 0.4, p_tear: 0.3 };
            devs = devs.iter().map(|d| Arc::new(d.crash(&mut rng, opts))).collect();
        }
    }
}
