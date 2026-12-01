//! AdaptivePlayhead (SPEC.md §9): two resolutions of one scene played as
//! one track. SD (log 0) records all the time; HD (log 1) has gaps and a
//! shorter ring. Every frame carries its alternate and tick, so the output
//! is checked against what was recorded.

use cromo::format::{FType, TrackInfo, TrackKind};
use cromo::sim::SimDev;
use cromo::{
    AdaptiveFrame, AdaptivePlayhead, AdaptivePolicy, Alternate, Frame, Logs, MkfsOptions, Recorder, Volume,
    WriterConfig, mkfs,
};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const SEG: u32 = 64 * 1024;
const SEC: i64 = 1_000_000_000;
/// One frame of each tier per tick.
const TICK: i64 = SEC / 10;
const T0: i64 = 1_700_000_000 * SEC;
/// Alternate indices as given to the playhead.
const HD: usize = 0;
const SD: usize = 1;
const ALTS: [Alternate; 2] = [Alternate { log: 1, track: 0 }, Alternate { log: 0, track: 0 }];

fn setup(sd_segs: u32, hd_segs: u32) -> SimDev {
    let dev = SimDev::new((sd_segs + hd_segs + 2) as u64 * SEG as u64);
    let logs = vec![("sd".into(), sd_segs), ("hd".into(), hd_segs)];
    mkfs(&dev, &MkfsOptions { seg_size: SEG, logs, ..MkfsOptions::new([31; 16], 0) }).unwrap();
    dev
}

fn info(w: u32, h: u32, den: u32) -> TrackInfo {
    TrackInfo {
        kind: TrackKind::Video,
        codec: *b"avc1",
        timebase_num: 1,
        timebase_den: den,
        width: w,
        height: h,
        sample_rate: 0,
        channels: 0,
        extradata: vec![h as u8; 8],
    }
}

/// The recording: SD every tick (KEY every 2 s, SEEK_P every second), HD
/// while `hd(tick)` (a run starts with a KEY; KEY every 3 s, SEEK_P every
/// second of the run). The tiers have different timebases and frame sizes.
struct Scene<'d> {
    r: Recorder<&'d SimDev>,
    tick: i64,
    /// Ticks since the HD run began, if HD is on.
    hd_run: Option<i64>,
    /// Wall-clock offset (a clock step changes it).
    skew: i64,
    /// Wall time of every tick recorded.
    walls: Vec<i64>,
    hd_ticks: Vec<bool>,
}

fn payload(alt: usize, tick: i64, len: usize) -> Vec<u8> {
    let mut d = vec![alt as u8; len];
    d[1..9].copy_from_slice(&tick.to_le_bytes());
    d
}

impl<'d> Scene<'d> {
    fn new(dev: &'d SimDev) -> Self {
        let wc = WriterConfig { chunk: 16 * 1024, dir_every: 4, max_lag_ns: 0 };
        let mut r = Recorder::open(Volume::open(dev).unwrap(), wc).unwrap();
        r.set_track(0, 0, info(640, 360, 90_000)).unwrap();
        r.set_track(1, 0, info(1920, 1080, 1000)).unwrap();
        Scene { r, tick: 0, hd_run: None, skew: 0, walls: Vec::new(), hd_ticks: Vec::new() }
    }

    fn step(&mut self, hd: bool) {
        let (t, wall) = (self.tick, T0 + self.tick * TICK + self.skew);
        let ftype = |n: i64, gop: i64| match n {
            n if n % gop == 0 => FType::Key,
            n if n % 10 == 0 => FType::SeekP,
            _ => FType::Other,
        };
        let d = payload(SD, t, 600);
        let f = Frame { track_id: 0, ftype: ftype(t, 20), pts: t * 9000, dts: t * 9000, wall_ns: wall, data: &d };
        self.r.append(0, &f).unwrap();
        self.hd_run = if hd { Some(self.hd_run.map_or(0, |n| n + 1)) } else { None };
        if let Some(n) = self.hd_run {
            let d = payload(HD, t, 3000);
            let f = Frame { track_id: 0, ftype: ftype(n, 30), pts: t * 100, dts: t * 100, wall_ns: wall, data: &d };
            self.r.append(1, &f).unwrap();
        }
        self.walls.push(wall);
        self.hd_ticks.push(hd);
        self.tick += 1;
        if self.tick % 10 == 0 {
            self.r.commit().unwrap();
        }
    }

    fn run(&mut self, ticks: i64, hd: impl Fn(i64) -> bool) {
        for _ in 0..ticks {
            self.step(hd(self.tick));
        }
        self.r.commit().unwrap();
    }
}

/// `(alternate, tick, lead_in, switched)` of a frame, checked against what
/// was recorded for that tick.
fn id(f: &AdaptiveFrame, walls: &[i64]) -> (usize, i64, bool, bool) {
    let tick = i64::from_le_bytes(f.frame.data[1..9].try_into().unwrap());
    assert_eq!(f.frame.data[0] as usize, f.alternate, "frame from the alternate it claims");
    assert_eq!(f.frame.t_key, walls[tick as usize], "tick {tick}");
    assert_eq!(f.frame.pts, tick * if f.alternate == HD { 100 } else { 9000 }, "the alternate's own timebase");
    (f.alternate, tick, f.lead_in, f.switched)
}

fn play(dev: &SimDev, walls: &[i64], policy: AdaptivePolicy, from_tick: i64) -> Vec<(usize, i64, bool, bool)> {
    let vol = Volume::open(dev).unwrap();
    let logs = Logs::new(&vol, 8);
    let mut p = AdaptivePlayhead::new(&logs, &ALTS).unwrap();
    p.set_policy(policy);
    assert!(p.seek_time(&logs, walls[from_tick as usize]));
    p.frames(&logs).map(|f| id(&f, walls)).collect()
}

/// Displayed frames only.
fn shown(frames: &[(usize, i64, bool, bool)]) -> Vec<(usize, i64)> {
    frames.iter().filter(|f| !f.2).map(|f| (f.0, f.1)).collect()
}

/// No tick twice, none skipped (SD covers every tick).
fn assert_continuous(frames: &[(usize, i64, bool, bool)], from: i64, to: i64, ctx: &str) {
    let ticks: Vec<i64> = shown(frames).iter().map(|f| f.1).collect();
    let want: Vec<i64> = (from..to).collect();
    if ticks != want {
        let i = ticks.iter().zip(&want).position(|(a, b)| a != b).unwrap_or(ticks.len().min(want.len()));
        let at = frames.iter().position(|f| !f.2 && f.1 == ticks[i.saturating_sub(1)]).unwrap_or(0);
        let around = &frames[at.saturating_sub(3)..(at + 12).min(frames.len())];
        panic!(
            "{ctx}: displayed ticks differ at #{i} ({} of {} shown); around it (alt, tick, lead, switched): {around:?}",
            ticks.len(),
            want.len()
        );
    }
}

/// HD on/off pattern: runs and gaps of 2.5–12 s.
fn pattern(seed: u64, ticks: i64) -> Vec<bool> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut v = Vec::new();
    let mut on = rng.random_bool(0.5);
    while (v.len() as i64) < ticks {
        let n = rng.random_range(25..120);
        v.extend(std::iter::repeat_n(on, n));
        on = !on;
    }
    v.truncate(ticks as usize);
    // End with HD off for 3 s: at the end of the index a playhead cannot
    // tell an alternate that stopped from the live edge, unless another
    // alternate is more than `max_gap` ahead.
    let n = v.len();
    v[n - 30..].fill(false);
    v
}

/// Start of the HD run containing `tick`.
fn run_start(hd: &[bool], tick: i64) -> i64 {
    (0..=tick).rev().find(|&t| !hd[t as usize]).map_or(0, |t| t + 1)
}

// spec: R9.12, R9.13, R9.14, R9.15
#[test]
fn hd_where_it_exists_sd_in_its_gaps_without_a_break() {
    for seed in 0..12 {
        let dev = setup(60, 300);
        let hd = pattern(seed, 900);
        let mut s = Scene::new(&dev);
        s.run(900, |t| hd[t as usize]);
        let out = play(&dev, &s.walls, AdaptivePolicy::Auto, 0);
        let ctx = format!("seed {seed}");
        // R9.13 continuity: every tick exactly once, whichever tier.
        assert_continuous(&out, 0, 900, &ctx);

        let disp = shown(&out);
        for &(alt, t) in &disp {
            if alt == HD {
                assert!(hd[t as usize], "{ctx}: HD frame at {t} was never recorded");
            } else if hd[t as usize] {
                // R9.12 preference: SD while HD exists only until the up-switch,
                // within an SD RAP interval (the check) plus an HD one (the wait).
                assert!(t - run_start(&hd, t) < 20, "{ctx}: SD at tick {t}, HD on since {}", run_start(&hd, t));
            }
        }
        // Switches, in output order (lead-in frames included).
        for w in out.windows(2) {
            let (a, b) = (w[0], w[1]);
            assert_eq!(b.3, a.0 != b.0, "{ctx}: `switched` marks exactly the first frame of another alternate");
        }
        let mut ups = 0;
        for i in 1..out.len() {
            if out[i].0 == out[i - 1].0 {
                continue;
            }
            let last = out[..i].iter().rev().find(|f| !f.2).unwrap().1;
            let lead: Vec<_> = out[i..].iter().take_while(|f| f.2).collect();
            let first = out[i + lead.len()];
            assert_eq!(first.1, last + 1, "{ctx}: resumes at the next tick");
            if out[i].0 == HD {
                // R9.14 up: at an HD RAP, no lead-in but a SEEK_P's KEY.
                ups += 1;
                let n = first.1 - run_start(&hd, first.1);
                assert!(n % 10 == 0, "{ctx}: up-switch at tick {} is not at an HD RAP", first.1);
                assert_eq!(lead.len() as i64, (n % 30 != 0) as i64, "{ctx}: lead-in at an up-switch");
            } else {
                // R9.15 forced down: at the end of the HD run, SD decoding
                // starts at its RAP at or before the resume tick.
                assert!(!hd[first.1 as usize] && hd[last as usize], "{ctx}: down-switch at {last}");
                let lead_ticks: Vec<i64> = lead.iter().map(|f| f.1).collect();
                let rap = first.1 / 10 * 10;
                let mut want: Vec<i64> = (rap..first.1).collect();
                if rap % 20 != 0 && rap != first.1 {
                    want.insert(0, rap - 10); // the SEEK_P's KEY
                }
                if rap == first.1 && rap % 20 != 0 {
                    want = vec![rap - 10];
                }
                assert_eq!(lead_ticks, want, "{ctx}: SD lead-in before tick {}", first.1);
            }
        }
        assert!(ups >= 2, "{ctx}: {ups} up-switches");
    }
}

// spec: R9.16
#[test]
fn policy_limits_the_alternates() {
    let dev = setup(60, 300);
    let hd = pattern(3, 600);
    let mut s = Scene::new(&dev);
    s.run(600, |t| hd[t as usize]);

    // Max: nothing taller than 480 lines. SD only, every tick.
    let out = play(&dev, &s.walls, AdaptivePolicy::Max { height: 480 }, 0);
    assert_continuous(&out, 0, 600, "max 480");
    assert!(out.iter().all(|f| f.0 == SD && !f.3));
    // Max below every alternate: the smallest one.
    let out = play(&dev, &s.walls, AdaptivePolicy::Max { height: 100 }, 0);
    assert!(out.iter().all(|f| f.0 == SD));

    // Fixed: HD only, never falling back; its gaps are skipped.
    let out = play(&dev, &s.walls, AdaptivePolicy::Fixed(HD), 0);
    assert!(out.iter().all(|f| f.0 == HD && !f.3));
    let first = (0..600).find(|&t| hd[t as usize]).unwrap();
    let want: Vec<i64> = (first..600).filter(|&t| hd[t as usize]).collect();
    assert_eq!(shown(&out).iter().map(|f| f.1).collect::<Vec<_>>(), want);

    // A change while playing takes effect at the target's next RAP, with
    // nothing shown twice and nothing skipped.
    let vol = Volume::open(&dev).unwrap();
    let logs = Logs::new(&vol, 8);
    let mut p = AdaptivePlayhead::new(&logs, &ALTS).unwrap();
    let run = (0..550).find(|&t| (t..t + 50).all(|u| hd[u as usize])).expect("a 5 s HD run");
    assert!(p.seek_time(&logs, s.walls[run as usize]));
    let mut out = Vec::new();
    while out.len() < 13 {
        out.push(id(&p.next(&logs).unwrap(), &s.walls));
    }
    assert!(out.iter().all(|f| f.0 == HD));
    let at = out.last().unwrap().1;
    p.set_policy(AdaptivePolicy::Max { height: 480 });
    out.extend(p.frames(&logs).map(|f| id(&f, &s.walls)));
    assert_continuous(&out, run, 600, "policy change");
    let down = shown(&out).iter().find(|f| f.0 == SD).unwrap().1;
    assert!(down > at && down <= at + 10 && down % 10 == 0, "down-switch at SD RAP {down}, policy set at {at}");
    assert!(shown(&out).iter().all(|f| (f.0 == SD) == (f.1 >= down)), "SD from there on");
}

// spec: R9.12, R9.17
#[test]
fn only_sd_reaches_back_past_the_hd_ring() {
    // HD's ring holds about 25 s; SD's holds everything.
    let dev = setup(60, 14);
    let mut s = Scene::new(&dev);
    s.run(900, |_| true);
    let out = play(&dev, &s.walls, AdaptivePolicy::Auto, 100);
    assert_continuous(&out, 100, 900, "ring tail");
    let disp = shown(&out);
    let up = disp.iter().position(|f| f.0 == HD).expect("HD is reached");
    assert!(disp[..up].iter().all(|f| f.0 == SD) && disp[up..].iter().all(|f| f.0 == HD));
    assert!((500..800).contains(&disp[up].1), "HD's oldest footage starts around tick {}", disp[up].1);

    // The ends: the oldest of any alternate is SD's; the newest is in HD.
    let vol = Volume::open(&dev).unwrap();
    let logs = Logs::new(&vol, 8);
    let mut p = AdaptivePlayhead::new(&logs, &ALTS).unwrap();
    assert!(p.seek_oldest(&logs));
    assert_eq!(id(&p.next(&logs).unwrap(), &s.walls), (SD, 0, false, false));
    assert!(p.seek_newest(&logs));
    let f = p.frames(&logs).map(|f| id(&f, &s.walls)).find(|f| !f.2).unwrap();
    assert_eq!((f.0, f.1), (HD, 890), "the newest RAP, in HD");
    // `auto` finds the same two video tracks.
    let auto = AdaptivePlayhead::auto(&logs).unwrap();
    let mut alts = auto.alternates();
    alts.sort_by_key(|a| a.log);
    assert_eq!(alts, [ALTS[1], ALTS[0]]);
}

// spec: R9.17
#[test]
fn following_a_live_recording_equals_reading_it_afterwards() {
    for seed in 0..4 {
        let dev = setup(40, 30);
        let hd = pattern(100 + seed, 1500);
        let mut s = Scene::new(&dev);
        s.run(50, |t| hd[t as usize]);
        let vol = Volume::open(&dev).unwrap();
        let mut logs = Logs::new(&vol, 8);
        let mut p = AdaptivePlayhead::new(&logs, &ALTS).unwrap();
        assert!(p.seek_time(&logs, s.walls[0]));
        let mut live = Vec::new();
        // Record a second or so, refresh, read to the live edge; the rings
        // lap several times meanwhile.
        while s.tick < 1500 {
            let n = 7 + s.tick % 9;
            s.run(n.min(1500 - s.tick), |t| hd[t as usize]);
            logs.refresh().unwrap();
            while let Some(f) = p.next(&logs) {
                live.push(id(&f, &s.walls));
            }
        }
        assert_continuous(&live, 0, 1500, &format!("live, seed {seed}"));
        for &(alt, t) in &shown(&live) {
            assert!(alt == SD || hd[t as usize]);
            // HD is picked up live as it is offline, give or take the
            // second of recording not yet visible when the choice was made.
            if !(alt == HD || !hd[t as usize] || t - run_start(&hd, t) < 45) {
                let rs = run_start(&hd, t);
                let i = live.iter().position(|f| f.1 == rs - 3).unwrap_or(0);
                panic!("seed {seed}: SD at {t}, HD on since {rs}: {:?}", &live[i..(i + 70).min(live.len())]);
            }
        }
    }
}

// spec: R9.18
#[test]
fn a_clock_step_only_one_log_saw_is_not_switched_across() {
    let dev = setup(80, 300);
    let mut s = Scene::new(&dev);
    // HD on for 30 s, then off for 20 s while SD goes on. Then the clock
    // steps back 15 s and HD comes on again: SD starts a new epoch, HD
    // (still later than its last frame) does not. Wall times 35–50 s now
    // exist twice in SD (HD off the first time, on the second) and once in
    // HD, whose epoch numbers say nothing about which pass its frames
    // belong to.
    s.run(300, |_| true);
    s.run(200, |_| false);
    s.skew = -15 * SEC;
    s.run(300, |_| true);
    let out = play(&dev, &s.walls, AdaptivePolicy::Auto, 0);
    // Log order throughout: the first pass must not jump to HD's frames
    // from the second (150 ticks ahead), and nothing is shown twice.
    assert_continuous(&out, 0, 800, "clock step");
    let disp = shown(&out);
    assert!(disp.iter().filter(|f| f.1 < 300).all(|f| f.0 == HD));
    // HD is not joined while its wall time is ambiguous, in either pass.
    let ambiguous_until = s.walls[499];
    for &(alt, t) in &disp {
        if t >= 300 && alt == HD {
            assert!(s.walls[t as usize] > ambiguous_until, "HD joined at tick {t}, inside the ambiguous time");
        }
    }
    let up = disp.iter().find(|f| f.1 >= 300 && f.0 == HD).expect("HD is joined once the time is unambiguous").1;
    assert!((650..680).contains(&up), "joined at tick {up}");
}

// spec: R9.19
#[test]
fn playheads_with_different_policies_share_one_logs() {
    let dev = setup(60, 300);
    let hd = pattern(7, 600);
    let mut s = Scene::new(&dev);
    s.run(600, |t| hd[t as usize]);
    let policies = [
        AdaptivePolicy::Auto,
        AdaptivePolicy::Max { height: 480 },
        AdaptivePolicy::Fixed(HD),
        AdaptivePolicy::Fixed(SD),
    ];
    let alone: Vec<_> = policies.iter().map(|&p| play(&dev, &s.walls, p, 30)).collect();
    let vol = Volume::open(&dev).unwrap();
    let logs = Logs::new(&vol, 4);
    let walls = &s.walls;
    std::thread::scope(|sc| {
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let (logs, policy) = (&logs, policies[i % 4]);
                sc.spawn(move || {
                    let mut p = AdaptivePlayhead::new(logs, &ALTS).unwrap();
                    p.set_policy(policy);
                    assert!(p.seek_time(logs, walls[30]));
                    p.frames(logs).map(|f| id(&f, walls)).collect::<Vec<_>>()
                })
            })
            .collect();
        for (i, h) in handles.into_iter().enumerate() {
            assert_eq!(h.join().unwrap(), alone[i % 4], "thread {i}");
        }
    });
}
