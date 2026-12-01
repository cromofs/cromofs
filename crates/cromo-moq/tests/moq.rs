//! CromoFS as MoQ tracks (SPEC §13): groups, IDs, fetch, timeline, catalog
//! and the origin's choice of source.

use std::sync::Arc;

use cromo::format::{FType, TrackInfo, TrackKind};
use cromo::sim::SimDev;
use cromo::{
    BlockDev, Frame, LogReader, MkfsOptions, MultiDev, Playhead, Recorder, Volume, WriterConfig, mkfs, mkfs_multi,
    read_log,
};
use cromo_moq::catalog::{Catalog, CatalogTrack, codec_string};
use cromo_moq::origin::{self, Situation, Source};
use cromo_moq::{Cadence, Group, Track, group_at, group_id, split_id};
use cromo_sync::{MemStore, ObjectSource, SegmentSource, SyncConfig, Uploader, VirtualDev};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const SEG: u32 = 64 * 1024;
const UUID: [u8; 16] = [0x30; 16];
const SEC: i64 = 1_000_000_000;
const T0: i64 = 1_700_000_000 * SEC + 400_000_000;
/// Track ids in the one log the tests record.
const VIDEO: u8 = 0;
const AUDIO: u8 = 1;
/// Recorded once a second.
const META: u8 = 2;
const GOP: i64 = 10;

fn info(kind: TrackKind) -> TrackInfo {
    let video = kind == TrackKind::Video;
    TrackInfo {
        kind,
        codec: if video { *b"avc1" } else { *b"mp4a" },
        timebase_num: 1,
        timebase_den: if video { 90_000 } else { 48_000 },
        width: if video { 1280 } else { 0 },
        height: if video { 720 } else { 0 },
        sample_rate: if video { 0 } else { 48_000 },
        channels: if video { 0 } else { 2 },
        extradata: if video { vec![1, 0x64, 0x00, 0x1F, 0xFF] } else { vec![0x11, 0x90] },
    }
}

fn opts(zone_segs: u32) -> MkfsOptions {
    MkfsOptions {
        seg_size: SEG,
        logs: vec![("cam".into(), 1), ("spare".into(), 1)],
        zone_segs,
        ..MkfsOptions::new(UUID, 3)
    }
}

/// A fixed volume whose log `cam` is a ring of `segs` segments.
fn fixed(segs: u32) -> Arc<SimDev> {
    let d = Arc::new(SimDev::new((segs as u64 + 4) * SEG as u64));
    let logs = vec![("cam".into(), segs), ("spare".into(), 2)];
    mkfs(&d, &MkfsOptions { logs, ..opts(0) }).unwrap();
    d
}

fn payload(track: u8, n: i64, len: usize) -> Vec<u8> {
    let mut d: Vec<u8> = (0..len.max(16)).map(|k| (n as usize * 7 + k * 3 + track as usize) as u8).collect();
    d[..8].copy_from_slice(&n.to_le_bytes());
    d
}

/// Records ticks `from..to` of 100 ms: a video frame each (a `KEY` every
/// `GOP`), and two audio frames 50 ms apart. `clock` is added to the wall
/// time (a step back starts a new epoch).
fn record<D: BlockDev>(r: &mut Recorder<D>, from: i64, to: i64, clock: i64) {
    if r.tracks(0).iter().all(Option::is_none) {
        r.set_track(0, VIDEO, info(TrackKind::Video)).unwrap();
        r.set_track(0, AUDIO, info(TrackKind::Audio)).unwrap();
        r.set_track(0, META, info(TrackKind::Meta)).unwrap();
    }
    for n in from..to {
        let wall = T0 + clock + n * SEC / 10;
        let ftype = if n % GOP == 0 { FType::Key } else { FType::Other };
        let d = payload(VIDEO, n, if n % GOP == 0 { 9000 } else { 1200 });
        r.append(0, &Frame { track_id: VIDEO, ftype, pts: n * 9000, dts: n * 9000, wall_ns: wall, data: &d }).unwrap();
        for k in 0..2 {
            let (a, wall) = (2 * n + k, wall + k * SEC / 20);
            let d = payload(AUDIO, a, 200);
            r.append(
                0,
                &Frame { track_id: AUDIO, ftype: FType::Other, pts: a * 2400, dts: a * 2400, wall_ns: wall, data: &d },
            )
            .unwrap();
        }
        if n % 10 == 0 {
            let d = payload(META, n, 64);
            r.append(0, &Frame { track_id: META, ftype: FType::Other, pts: n, dts: n, wall_ns: wall, data: &d })
                .unwrap();
        }
        if n % 5 == 4 {
            r.commit().unwrap();
        }
    }
    r.commit().unwrap();
}

fn recorder<D: BlockDev>(dev: D) -> Recorder<D> {
    let wc = WriterConfig { chunk: 16 * 1024, dir_every: 8, max_lag_ns: 0 };
    Recorder::open(Volume::open(dev).unwrap(), wc).unwrap()
}

fn groups<D: BlockDev>(vol: &Volume<D>, track: u8) -> Vec<Group> {
    let rd = LogReader::open(vol, 0).unwrap();
    let kind = if track == VIDEO { TrackKind::Video } else { TrackKind::Audio };
    Track::new(&rd, track, &info(kind)).groups().collect()
}

/// The rules every track's groups obey, against the frames as the log reader returns them.
fn check_groups<D: BlockDev>(vol: &Volume<D>, what: &str) -> (usize, usize) {
    let frames = read_log(vol, 0).unwrap().frames;
    let mut counts = (0, 0);
    for track in [VIDEO, AUDIO] {
        let gs = groups(vol, track);
        assert!(gs.len() > 5, "{what} track {track}: {} groups", gs.len());
        assert!(gs.windows(2).all(|w| w[0].id < w[1].id), "{what} track {track}: IDs increase");
        let of_track: Vec<_> = frames.iter().filter(|f| f.track_id == track).collect();
        // The groups are the track's frames from the first group's start,
        // each frame once, in order, payload unchanged; the last, open
        // group is not among them.
        let start = of_track.iter().position(|f| group_id(f.seg_seq, f.rec_idx) == gs[0].id).unwrap();
        let mut it = of_track[start..].iter();
        for g in &gs {
            for (k, o) in g.objects.iter().enumerate() {
                let f = it.next().unwrap();
                assert_eq!((o.id, &o.payload, o.pts, o.t_key, o.ftype), (k as u64, &f.data, f.pts, f.t_key, f.ftype));
                if k == 0 {
                    assert_eq!((g.id, g.epoch, g.t_key), (group_id(f.seg_seq, f.rec_idx), f.epoch, f.t_key));
                    assert_eq!(split_id(g.id), (f.seg_seq, f.rec_idx));
                }
                let (num, den) = if track == VIDEO { (1i64, 90_000) } else { (1, 48_000) };
                assert_eq!(o.pts_us, f.pts * 1_000_000 * num / den);
            }
            if track == VIDEO {
                // A KEY, then everything up to the next KEY.
                assert_eq!(g.objects[0].ftype, FType::Key);
                assert!(g.objects[1..].iter().all(|o| o.ftype != FType::Key));
                assert_eq!(g.objects.len() as i64, GOP, "{what}: a whole GOP");
            } else {
                // One wall-clock second.
                assert!(g.objects.iter().all(|o| o.t_key.div_euclid(SEC) == g.t_key.div_euclid(SEC)));
            }
        }
        // What is left is the open group: less than one group's worth.
        let left = it.count();
        // (A group is whole only once the frame that starts the next exists.)
        assert!(
            left <= if track == VIDEO { GOP as usize } else { 20 },
            "{what} track {track}: {left} frames after the last group"
        );
        if track == AUDIO {
            // Consecutive groups are different seconds, or different epochs.
            assert!(
                gs.windows(2)
                    .all(|w| (w[0].epoch, w[0].t_key.div_euclid(SEC)) != (w[1].epoch, w[1].t_key.div_euclid(SEC)))
            );
        }
        if track == VIDEO { counts.0 = gs.len() } else { counts.1 = gs.len() }
    }
    counts
}

// spec: R13.1, R13.2

#[test]
fn groups_follow_the_stored_frames_on_every_kind_of_volume() {
    // A ring that has not wrapped, with a clock step back in the middle.
    let d = fixed(60);
    let mut r = recorder(d.clone());
    record(&mut r, 0, 203, 0);
    record(&mut r, 203, 400, -3600 * SEC);
    let v = Volume::open(d.clone()).unwrap();
    let (video, audio) = check_groups(&v, "fixed");
    assert_eq!(video, 39, "400 frames are 40 GOPs; the last is still open");
    let gs = groups(&v, AUDIO);
    // The clock stepped in the middle of a second: the epoch changes, and a
    // new group starts although the second before the step was not over.
    let at = gs.iter().position(|g| g.epoch == 1).unwrap();
    assert!(gs[at - 1].epoch == 0 && gs[at - 1].objects.len() < 20, "{:?}", gs[at - 1].objects.len());
    assert!(gs[at].t_key < gs[at - 1].t_key, "time went back; IDs did not");
    assert!(audio > 35);

    // A ring lapped several times.
    let d = fixed(12);
    record(&mut recorder(d.clone()), 0, 900, 0);
    let v = Volume::open(d.clone()).unwrap();
    check_groups(&v, "lapped");
    assert!(split_id(groups(&v, VIDEO)[0].id).0 > 12, "the oldest group is from a later lap");

    // Pooled zones.
    let d = Arc::new(SimDev::new(30 * SEG as u64));
    mkfs(&d, &opts(4)).unwrap();
    record(&mut recorder(d.clone()), 0, 900, 0);
    check_groups(&Volume::open(d.clone()).unwrap(), "pool");

    // Two member cards.
    let devs: Vec<Arc<SimDev>> = (0..2).map(|_| Arc::new(SimDev::new(14 * SEG as u64))).collect();
    mkfs_multi(&devs, &opts(2)).unwrap();
    let multi = Arc::new(MultiDev::open(devs).unwrap());
    record(&mut recorder(multi.clone()), 0, 900, 0);
    check_groups(&Volume::open(multi).unwrap(), "multi-card");
}

fn mirror(d: &Arc<SimDev>, store: &Arc<MemStore>) {
    let v = Volume::open(d.clone()).unwrap();
    let cfg = SyncConfig { prefix: String::new(), order: vec!["cam".into()], rate: 0 };
    Uploader::new(&v, store.clone(), &cfg).unwrap().drain().unwrap();
}

fn bucket(store: &Arc<MemStore>) -> Volume<Arc<VirtualDev>> {
    let src: Box<dyn SegmentSource> = Box::new(ObjectSource::open(store.clone(), "", &UUID, 4).unwrap());
    Volume::open_virtual(Arc::new(VirtualDev::new(vec![src]).unwrap())).unwrap()
}

// spec: R13.2

#[test]
fn the_card_and_the_bucket_give_the_same_ids_and_payloads() {
    let d = fixed(60);
    record(&mut recorder(d.clone()), 0, 400, 0);
    let store = Arc::new(MemStore::new());
    mirror(&d, &store);
    let (card, cloud) = (Volume::open(d.clone()).unwrap(), bucket(&store));
    for track in [VIDEO, AUDIO] {
        let (a, b) = (groups(&card, track), groups(&cloud, track));
        assert!(b.len() > 25 && b.len() <= a.len(), "track {track}: {} and {}", a.len(), b.len());
        // The bucket lacks the open segment: it has a prefix of the card's groups, identical.
        assert!(a[..b.len()] == b[..], "track {track}");
    }
}

// spec: R13.4, R13.7

#[test]
fn a_group_is_fetched_from_either_source_or_reported_absent() {
    // The ring holds 12 segments; the bucket has everything closed.
    let d = fixed(12);
    let mut r = recorder(d.clone());
    let store = Arc::new(MemStore::new());
    for step in 0..60 {
        record(&mut r, step * 50, (step + 1) * 50, 0);
        mirror(&d, &store);
    }
    let (card_vol, cloud_vol) = (Volume::open(d.clone()).unwrap(), bucket(&store));
    let (card_rd, cloud_rd) = (LogReader::open(&card_vol, 0).unwrap(), LogReader::open(&cloud_vol, 0).unwrap());
    let mut rng = StdRng::seed_from_u64(8);
    for (track, kind) in [(VIDEO, TrackKind::Video), (AUDIO, TrackKind::Audio), (META, TrackKind::Meta)] {
        let card = Track::new(&card_rd, track, &info(kind));
        let cloud = Track::new(&cloud_rd, track, &info(kind));
        let (on_card, in_cloud): (Vec<Group>, Vec<Group>) = (card.groups().collect(), cloud.groups().collect());
        assert!(in_cloud.len() > 2 * on_card.len() && in_cloud[0].id < on_card[0].id, "the bucket has the history");
        // The card's oldest segment begins in the middle of a group: the card
        // does not serve that part as a group of its own. Every group it
        // has is one of the bucket's, or newer than the bucket's newest.
        let newest = in_cloud.last().unwrap().id;
        assert!(on_card.iter().all(|c| c.id > newest || in_cloud.contains(c)), "track {track}");
        if track == META {
            // One frame a second: every frame is a group, also the first
            // of each segment, where only the segment before can show it.
            assert!(in_cloud.iter().all(|g| g.objects.len() == 1));
            assert!(in_cloud.len() >= 290, "{}", in_cloud.len());
        }
        // FETCH by ID returns the group, from whichever source holds it.
        for g in &in_cloud {
            assert_eq!(cloud.fetch(g.id).as_ref(), Some(g));
            let held = on_card.iter().any(|c| c.id == g.id);
            assert_eq!(
                card.fetch(g.id).as_ref(),
                held.then_some(g),
                "group {:#x}: the card serves it only if it still has it",
                g.id
            );
        }
        // A subscriber served alternately by camera and bucket gets what a
        // single source would have given it.
        let lan = Situation {
            on_camera: true,
            in_bucket: true,
            camera_reachable: true,
            viewer_on_lan: true,
            uplink_free: 1.0,
            egress_cost: 1.0,
            uplink_cost: 1.0,
        };
        let mut from = [0, 0];
        for (i, g) in in_cloud.iter().enumerate() {
            // Odd groups: the origin believes the camera has it and prefers it.
            let s = Situation { viewer_on_lan: i % 2 == 1, ..lan };
            let (src, got) = origin::serve(Some(&card), Some(&cloud), &s, g.id).unwrap();
            assert_eq!(&got, g);
            from[(src == Source::Camera) as usize] += 1;
            // What the camera no longer has comes from the bucket anyway.
            let held = on_card.iter().any(|c| c.id == g.id);
            assert_eq!(src == Source::Camera, i % 2 == 1 && held);
        }
        assert!(from[0] > 0 && from[1] > 0, "{from:?}");
        // The card's newest whole group may not be in the bucket yet: the
        // camera serves it though the origin would rather use the bucket.
        let newest = on_card.last().unwrap();
        if cloud.fetch(newest.id).is_none() {
            let s = Situation { viewer_on_lan: false, ..lan };
            assert_eq!(origin::serve(Some(&card), Some(&cloud), &s, newest.id), Some((Source::Camera, newest.clone())));
        }

        // Absent: IDs that are not a group's start, on any lap, and groups
        // that were never recorded. Never some other group's data.
        let ids: Vec<u64> = in_cloud.iter().map(|g| g.id).collect();
        for _ in 0..300 {
            let seq = rng.random_range(1..=split_id(*ids.last().unwrap()).0 + 3);
            let id = group_id(seq, rng.random_range(0..60));
            let both: [(&dyn origin::Fetch, bool); 2] = [(&card, true), (&cloud, false)];
            for (t, is_card) in both {
                match t.fetch(id) {
                    // (Or the newest group, still open: it is fetched as far as it goes.)
                    Some(g) => assert!(g.id == id && (ids.contains(&id) || id > *ids.last().unwrap())),
                    None => assert!(!ids.contains(&id) || is_card),
                }
            }
        }
        assert_eq!(origin::serve(Some(&card), Some(&cloud), &lan, ids[3] + 1), None);
        // With neither source reachable nothing is served.
        let nowhere = Situation { on_camera: false, in_bucket: false, ..lan };
        assert_eq!(origin::serve(Some(&card), Some(&cloud), &nowhere, ids[3]), None);
    }
}

// spec: R13.6

#[test]
fn a_live_subscriber_joins_at_the_newest_key_and_follows() {
    let d = fixed(60);
    let mut r = recorder(d.clone());
    record(&mut r, 0, 127, 0);
    let v = Volume::open(d.clone()).unwrap();
    let mut rd = LogReader::open(&v, 0).unwrap();
    let vi = info(TrackKind::Video);
    // The newest KEY is frame 120; seven frames of its GOP exist.
    let joined = Track::new(&rd, VIDEO, &vi).latest().unwrap();
    assert_eq!(joined.objects[0].pts, 120 * 9000);
    assert_eq!((joined.objects[0].ftype, joined.objects.len()), (FType::Key, 7));
    assert!(Track::new(&rd, VIDEO, &vi).groups_after(joined.id).next().is_none(), "nothing newer yet");

    // The recording goes on; the subscriber gets every later group once.
    let mut last = joined.id;
    let mut got: Vec<i64> = Vec::new();
    for step in 0..6 {
        record(&mut r, 127 + step * 13, 140 + step * 13, 0);
        rd.refresh().unwrap();
        let t = Track::new(&rd, VIDEO, &vi);
        // The group it joined in keeps its ID as it fills up.
        let now = t.fetch(joined.id).unwrap();
        assert!(now.objects.len() >= joined.objects.len() && now.objects[..7] == joined.objects[..]);
        for g in t.groups_after(last) {
            assert!(g.id > last);
            last = g.id;
            got.extend(g.objects.iter().map(|o| o.pts / 9000));
        }
    }
    // Frames 130..200: the whole GOPs after the one it joined in.
    assert_eq!(got, (130..200).collect::<Vec<_>>());
    let audio = Track::new(&rd, AUDIO, &info(TrackKind::Audio)).latest().unwrap();
    assert!(
        audio.objects.len() <= 20
            && audio.objects.iter().all(|o| o.t_key.div_euclid(SEC) == audio.t_key.div_euclid(SEC))
    );
}

// spec: R13.5

#[test]
fn the_timeline_maps_a_time_to_the_group_a_seek_would_start_at() {
    let d = fixed(60);
    let mut r = recorder(d.clone());
    record(&mut r, 0, 200, 0);
    record(&mut r, 200, 400, -1800 * SEC);
    let v = Volume::open(d.clone()).unwrap();
    let rd = LogReader::open(&v, 0).unwrap();
    let t = Track::new(&rd, VIDEO, &info(TrackKind::Video));
    let timeline = t.timeline();
    assert_eq!(timeline.len(), 39);
    assert!(timeline.windows(2).all(|w| w[0].group < w[1].group));
    assert_eq!(timeline.iter().filter(|e| e.epoch == 1).count(), 19);
    let mut rng = StdRng::seed_from_u64(5);
    for _ in 0..200 {
        let epoch = rng.random_range(0..2u32);
        let base = T0 + if epoch == 1 { -1800 * SEC + 200 * SEC / 10 } else { 0 };
        let at = base + rng.random_range(0..185) * SEC / 10 + rng.random_range(0..SEC / 10);
        let id = group_at(&timeline, Some(epoch), at).unwrap();
        let g = t.fetch(id).unwrap();
        let mut ph = Playhead::new(VIDEO);
        assert!(ph.seek_time(&rd, Some(epoch), at));
        let first = ph.next(&rd).unwrap().frame;
        assert_eq!(
            (g.objects[0].pts, g.objects[0].t_key, &g.objects[0].payload),
            (first.pts, first.t_key, &first.data)
        );
        assert_eq!(g.epoch, epoch);
    }
    // Before the first group there is nothing to fetch.
    assert_eq!(group_at(&timeline, Some(0), T0 - 1), None);
    assert_eq!(group_at(&timeline, None, T0 - 1800 * SEC + 200 * SEC / 10 + SEC / 2), Some(timeline[20].group));
}

// spec: R13.7

#[test]
fn the_origin_picks_a_source_by_availability_then_cost() {
    let base = Situation {
        on_camera: true,
        in_bucket: true,
        camera_reachable: true,
        viewer_on_lan: false,
        uplink_free: 0.9,
        egress_cost: 0.0,
        uplink_cost: 1.0,
    };
    let pick = |f: &dyn Fn(&mut Situation)| {
        let mut s = base;
        f(&mut s);
        origin::choose(&s)
    };
    // In the bucket: from the bucket, which costs the camera nothing.
    assert_eq!(origin::choose(&base), Some(Source::Bucket));
    // The live edge, or HD not uploaded yet: only the camera has it.
    assert_eq!(pick(&|s| s.in_bucket = false), Some(Source::Camera));
    // The camera is offline: the bucket still serves what it has, and
    // what is only on the card is absent.
    assert_eq!(pick(&|s| s.camera_reachable = false), Some(Source::Bucket));
    assert_eq!(pick(&|s| (s.camera_reachable, s.in_bucket) = (false, false)), None);
    // Reclaimed by the ring and never uploaded: nowhere.
    assert_eq!(pick(&|s| (s.on_camera, s.in_bucket) = (false, false)), None);
    assert_eq!(pick(&|s| s.on_camera = false), Some(Source::Bucket));
    // A viewer on the camera's network never touches the cloud.
    assert_eq!(pick(&|s| s.viewer_on_lan = true), Some(Source::Camera));
    assert_eq!(pick(&|s| (s.viewer_on_lan, s.on_camera) = (true, false)), Some(Source::Bucket));
    // Egress dearer than the uplink: the camera, while it has uplink to spare.
    assert_eq!(pick(&|s| s.egress_cost = 5.0), Some(Source::Camera));
    assert_eq!(pick(&|s| (s.egress_cost, s.uplink_free) = (5.0, 0.1)), Some(Source::Bucket));
    assert_eq!(pick(&|s| (s.egress_cost, s.uplink_free) = (5.0, origin::UPLINK_RESERVE)), Some(Source::Camera));
    assert_eq!(pick(&|s| s.egress_cost = 1.0), Some(Source::Bucket), "a tie goes to the bucket");
}

// spec: R13.3

#[test]
fn the_catalog_describes_tracks_from_their_track_info() {
    let hevc = TrackInfo {
        codec: *b"hvc1",
        extradata: vec![1, 0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 93, 0xF0],
        ..info(TrackKind::Video)
    };
    assert_eq!(codec_string(&info(TrackKind::Video)), "avc1.64001F");
    assert_eq!(codec_string(&info(TrackKind::Audio)), "mp4a.40.2");
    assert_eq!(codec_string(&hevc), "hvc1.1.6.L93.90");
    assert_eq!(
        codec_string(&TrackInfo { extradata: vec![1, 0x22, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 120], ..hevc.clone() }),
        "hvc1.2.6.H120"
    );
    assert_eq!(codec_string(&TrackInfo { codec: *b"Opus", ..info(TrackKind::Audio) }), "opus");
    assert_eq!(Cadence::of(&hevc), Cadence::Key);
    assert_eq!(Cadence::of(&info(TrackKind::Audio)), Cadence::Second);
    assert_eq!(Cadence::of(&TrackInfo { kind: TrackKind::Meta, ..info(TrackKind::Audio) }), Cadence::Second);

    let cat = Catalog {
        namespace: ("cam-7f3a".into(), "cromo0".into()),
        tracks: vec![
            CatalogTrack::new("hd", &info(TrackKind::Video), Some(1)),
            CatalogTrack::new("sd", &TrackInfo { width: 640, height: 360, ..info(TrackKind::Video) }, Some(1)),
            CatalogTrack::new("audio", &info(TrackKind::Audio), None),
        ],
    };
    assert_eq!(
        cat.to_json(),
        concat!(
            r#"{"version":1,"namespace":["cam-7f3a","cromo0"],"packaging":"loc","tracks":["#,
            r#"{"name":"hd","codec":"avc1.64001F","width":1280,"height":720,"timebase":[1,90000],"initData":"AWQAH/8=","altGroup":1},"#,
            r#"{"name":"sd","codec":"avc1.64001F","width":640,"height":360,"timebase":[1,90000],"initData":"AWQAH/8=","altGroup":1},"#,
            r#"{"name":"audio","codec":"mp4a.40.2","samplerate":48000,"channels":2,"timebase":[1,48000],"initData":"EZA="}]}"#
        )
    );
    // The catalog of a recorded volume comes from what the log stores.
    let d = fixed(60);
    record(&mut recorder(d.clone()), 0, 30, 0);
    let v = Volume::open(d.clone()).unwrap();
    let rd = LogReader::open(&v, 0).unwrap();
    let stored = rd.latest_tracks();
    assert_eq!(
        stored.iter().map(|(id, i)| (*id, codec_string(i))).collect::<Vec<_>>(),
        [(VIDEO, "avc1.64001F".into()), (AUDIO, "mp4a.40.2".into()), (META, "mp4a.40.2".into())]
    );
}
