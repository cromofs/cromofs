//! Pooled zones (SPEC.md §4): the zone table and the zone allocator.
//!
//! In a pool volume the data area is cut into zones of `zone_segs` segments.
//! A zone belongs to one log at a time: the log whose header is in the
//! zone's first segment. There is no allocation map; [`ZoneTable::probe`]
//! reads one header per zone. A log's zones, in order of their base
//! `seg_seq`, are its ring.
//!
//! [`choose`] picks the zone a log moves into when it has filled its own.
//! It is a pure function of the table, the logs' policies and their recorded
//! durations, so nothing about allocation is stored: after a crash the
//! writer probes the table and computes it again.

use cromo_format::{LogHint, Policy, SegHeader};

use crate::dev::{BlockDev, MemberState};
use crate::recover::{Head, LiveMap, Run, VERIFY_WINDOW, zone_head};
use crate::volume::{Result, Volume};

/// One zone's owner, from the first valid header in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Zone {
    pub owner: u16,
    /// The `seg_seq` the zone's first segment has (or would have): the
    /// segment at offset `k` is live only with `seg_seq == base + k`.
    pub base: u64,
    /// The owner's recorded duration when it entered the zone.
    pub rec_cum: u64,
    /// The owner's policy when it entered the zone.
    pub policy: Policy,
    /// Offset of the header this was read from (0 unless the first
    /// segments are unreadable), and that header.
    pub first_k: u32,
    pub hdr: SegHeader,
}

/// Owner of every zone of a pool volume. `None`: free (never written since
/// `mkfs`, or nothing readable at its start).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneTable {
    pub zone_segs: u32,
    pub data_segs: u32,
    pub zones: Vec<Option<Zone>>,
}

impl ZoneTable {
    /// Read the table: the first header of every zone, looking up to `K`
    /// segments further where it is missing or unreadable (§7.2).
    pub fn probe<D: BlockDev>(vol: &Volume<D>) -> Result<Self> {
        let sb = vol.superblock();
        let mut t = ZoneTable { zone_segs: sb.zone_segs, data_segs: sb.data_segs() as u32, zones: Vec::new() };
        for z in 0..sb.nzones() {
            let zone = t.probe_zone(vol, z);
            t.zones.push(zone);
        }
        Ok(t)
    }

    /// Read zone `z`'s owner from the device.
    pub fn probe_zone<D: BlockDev>(&self, vol: &Volume<D>, z: u32) -> Option<Zone> {
        let (start, len) = self.range(z);
        let found = (0..len.min(VERIFY_WINDOW + 1)).find_map(|k| {
            let h = vol.probe_any(start + k)?;
            // A base below 1 can't be: sequence numbers start at 1.
            (h.seg_seq > k as u64).then_some((k, h))
        });
        found.map(|(k, h)| Zone {
            owner: h.log_id,
            base: h.seg_seq - k as u64,
            rec_cum: h.rec_cum_ns,
            policy: h.policy,
            first_k: k,
            hdr: h,
        })
    }

    /// `(first segment index, segments)` of zone `z`. The last zone may be short.
    pub fn range(&self, z: u32) -> (u32, u32) {
        let start = z * self.zone_segs;
        (start, self.zone_segs.min(self.data_segs - start))
    }

    pub fn zone_of(&self, idx: u32) -> u32 {
        idx / self.zone_segs
    }

    /// The log's zones, oldest first (by base).
    pub fn zones_of(&self, log: u16) -> Vec<(u32, &Zone)> {
        let mut v: Vec<(u32, &Zone)> = self
            .zones
            .iter()
            .enumerate()
            .filter_map(|(z, e)| e.as_ref().filter(|e| e.owner == log).map(|e| (z as u32, e)))
            .collect();
        v.sort_by_key(|(z, e)| (e.base, *z));
        v
    }

    /// The log's head (in its newest zone) and live positions.
    pub fn live_map<D: BlockDev>(&self, vol: &Volume<D>, log: u16) -> Result<Option<LiveMap>> {
        let zones = self.zones_of(log);
        let Some(&(hz, h)) = zones.last() else { return Ok(None) };
        let head: Head = zone_head(vol, log, self.range(hz), h.base, (h.first_k, h.hdr.clone()))?;
        let mut runs = Vec::with_capacity(zones.len());
        for (i, &(z, e)) in zones.iter().enumerate() {
            let (start, len) = self.range(z);
            // A zone ends where the next one's sequence numbers begin, and
            // the head zone at the head.
            let len = match zones.get(i + 1) {
                Some((_, next)) => (len as u64).min(next.base - e.base) as u32,
                None => head.idx - start + 1,
            };
            if len > 0 {
                runs.push(Run { seq0: e.base, idx0: start, len });
            }
        }
        Ok(Some(LiveMap { head, runs }))
    }
}

/// The allocator's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    pub zone: u32,
    /// Taking the zone destroys footage this guaranteed log was still owed.
    pub shortfall: Option<u16>,
}

/// Recorded time an unexpired zone still owes (0 = expired): the log's
/// retention minus what it has recorded since it left the zone.
fn owed(retain: u64, now: u64, next_start: u64) -> u64 {
    retain.saturating_sub(now.saturating_sub(next_start))
}

/// The zone `log` moves into next, or `None` if there is none: every zone
/// is in `avoid` (zones whose first segment failed to write), or the log
/// owns nothing and no other log has a zone to spare.
///
/// `policies[l]` and `now[l]` are log `l`'s policy and recorded duration.
/// In order (R4.6):
/// 1. a free zone;
/// 2. the oldest zone of a guaranteed log, if expired: the log has recorded
///    at least its retention since leaving it;
/// 3. the oldest zone of the best-effort log that retains the most recorded
///    time per unit of weight, among those owning more than their
///    `min_zones` (and `log` itself, which gives nothing up by reusing its
///    own zone);
/// 4. `log`'s own oldest zone, if it owns at least two: a shortfall if `log`
///    is guaranteed;
/// 5. a log with fewer than two zones takes the oldest zone of another log
///    that owns at least two (best-effort logs first, then the one owning
///    the most): a shortfall for a guaranteed owner;
/// 6. its only zone.
///
/// Another log's newest zone is never taken.
pub fn choose(table: &ZoneTable, policies: &[Policy], now: &[u64], log: u16, avoid: &[u32]) -> Option<Choice> {
    choose_placed(table, policies, now, log, avoid, None)
}

/// Where zones lie in a multi-card volume, for [`choose_placed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Members {
    /// First zone of each member, in order.
    pub first_zone: Vec<u32>,
    pub state: Vec<MemberState>,
    /// Wear of each member, percent of life used (§10); 0 if unknown.
    pub wear: Vec<u8>,
}

impl Members {
    pub fn member_of(&self, zone: u32) -> usize {
        self.first_zone.partition_point(|&f| f <= zone).saturating_sub(1)
    }
}

/// [`choose`] for a multi-card volume (R4.8). Zones on members that are
/// not writable (missing, failed or worn out) are left alone: they are
/// neither free nor anyone's to give up. Among free zones, a log prefers a
/// member that holds no other log's newest zone, and a guaranteed log
/// prefers the least worn member before that.
pub fn choose_placed(
    table: &ZoneTable,
    policies: &[Policy],
    now: &[u64],
    log: u16,
    avoid: &[u32],
    members: Option<&Members>,
) -> Option<Choice> {
    let masked: ZoneTable;
    let mut avoid = avoid;
    let all_avoid: Vec<u32>;
    let mut table = table;
    if let Some(m) = members.filter(|m| m.state.iter().any(|s| *s != MemberState::Ok)) {
        let dead = |z: u32| m.state[m.member_of(z)] != MemberState::Ok;
        let mut t = table.clone();
        let mut a = avoid.to_vec();
        for z in (0..t.zones.len() as u32).filter(|z| dead(*z)) {
            t.zones[z as usize] = None;
            a.push(z);
        }
        (masked, all_avoid) = (t, a);
        (table, avoid) = (&masked, &all_avoid);
    }
    let ok = |z: u32| !avoid.contains(&z);
    let nlogs = policies.len() as u16;
    let policy = |l: u16| policies[l as usize];
    let now = |l: u16| now[l as usize];

    let owned: Vec<Vec<(u32, &Zone)>> = (0..nlogs).map(|l| table.zones_of(l)).collect();
    let zones = |l: u16| &owned[l as usize];

    // 1. Free: the lowest, or in a multi-card volume the best placed.
    let free = (0..table.zones.len() as u32).filter(|&z| table.zones[z as usize].is_none() && ok(z));
    let cost = |z: u32| {
        let Some(m) = members else { return (0, 0) };
        let on = m.member_of(z);
        let heads = (0..nlogs).filter(|&l| l != log && zones(l).last().is_some_and(|(hz, _)| m.member_of(*hz) == on));
        let wear = if matches!(policy(log), Policy::Guaranteed { .. }) { m.wear[on] } else { 0 };
        (wear, heads.count())
    };
    if let Some(z) = free.min_by_key(|&z| (cost(z), z)) {
        return Some(Choice { zone: z, shortfall: None });
    }

    // 2. Expired, the longest-expired first.
    let expired = (0..nlogs)
        .filter_map(|l| {
            let Policy::Guaranteed { retain_ns } = policy(l) else { return None };
            let (zs, t) = (zones(l), now(l));
            let (oldest, next) = (zs.first()?, zs.get(1)?);
            let since = t.saturating_sub(next.1.rec_cum);
            (since >= retain_ns && ok(oldest.0)).then(|| (since - retain_ns, std::cmp::Reverse(l), oldest.0))
        })
        .max();
    if let Some((_, _, z)) = expired {
        return Some(Choice { zone: z, shortfall: None });
    }

    // 3. Best effort: the most retained time per weight.
    let best = (0..nlogs)
        .filter_map(|l| {
            let Policy::BestEffort { weight, min_zones } = policy(l) else { return None };
            let zs = zones(l);
            let spare = if l == log { zs.len() >= 2 } else { zs.len() > (min_zones as usize).max(1) };
            let oldest = zs.first()?;
            (spare && ok(oldest.0)).then(|| {
                let retained = now(l).saturating_sub(oldest.1.rec_cum);
                (Ratio(retained, weight.max(1)), zs.len(), std::cmp::Reverse(l), oldest.0)
            })
        })
        .max();
    if let Some((_, _, _, z)) = best {
        return Some(Choice { zone: z, shortfall: None });
    }

    // 4. Own oldest, keeping the zone just filled.
    let mine = zones(log);
    let own = || {
        let &(z, _) = mine.first().filter(|(z, _)| ok(*z))?;
        Some(Choice { zone: z, shortfall: matches!(policy(log), Policy::Guaranteed { .. }).then_some(log) })
    };
    if mine.len() >= 2 {
        return own();
    }
    // 5. A log needs a zone to write and one more to move into: take from
    // another log, best effort first, then whoever owns the most.
    let other = (0..nlogs)
        .filter(|&l| l != log && zones(l).len() >= 2 && ok(zones(l)[0].0))
        .max_by_key(|&l| (matches!(policy(l), Policy::BestEffort { .. }), zones(l).len(), std::cmp::Reverse(l)))
        .map(|l| {
            let zs = zones(l);
            let short =
                matches!(policy(l), Policy::Guaranteed { retain_ns } if owed(retain_ns, now(l), zs[1].1.rec_cum) > 0);
            Choice { zone: zs[0].0, shortfall: short.then_some(l) }
        });
    // 6. Its only zone.
    other.or_else(own)
}

/// `a / b` ordered exactly (`b > 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ratio(u64, u32);

impl Ord for Ratio {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (self.0 as u128 * o.1 as u128).cmp(&(o.0 as u128 * self.1 as u128))
    }
}

impl PartialOrd for Ratio {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}

/// Allocation state a [`Recorder`](crate::Recorder) keeps for a pool volume.
#[derive(Debug, Clone)]
pub struct Pool {
    pub table: ZoneTable,
    pub policies: Vec<Policy>,
    /// Each log's recorded duration so far.
    pub now: Vec<u64>,
    /// Zones whose first segment failed to write: not tried again by this
    /// recorder (a failing write can stall for seconds).
    pub avoid: Vec<u32>,
    /// Segment ranges of zones entered since the recorder last looked.
    pub taken: Vec<std::ops::Range<u32>>,
    /// Per log: zones taken while it still owed their footage (R4.7).
    pub shortfalls: Vec<u64>,
    /// Multi-card volumes: the members, and where every log is (R3.17).
    pub members: Option<Members>,
    pub hints: Vec<LogHint>,
}

impl Pool {
    pub fn choose(&self, log: u16) -> Option<Choice> {
        choose_placed(&self.table, &self.policies, &self.now, log, &self.avoid, self.members.as_ref())
    }

    /// Take the members' current states from the device. A member that has
    /// come back has its zones read into the table again (R2.14).
    pub fn sync_members<D: BlockDev>(&mut self, vol: &Volume<D>) {
        let Some(m) = self.members.as_mut() else { return };
        let states = vol.member_states();
        if states == m.state {
            return;
        }
        let back: Vec<usize> = (0..states.len())
            .filter(|&i| m.state[i] == MemberState::Missing && states[i] != MemberState::Missing)
            .collect();
        m.state = states;
        for i in back {
            let end = m.first_zone.get(i + 1).copied().unwrap_or(self.table.zones.len() as u32);
            for z in m.first_zone[i]..end {
                self.table.zones[z as usize] = self.table.probe_zone(vol, z);
            }
        }
    }

    /// `log` has made the header of `zone`'s first segment durable.
    pub fn enter(&mut self, zone: u32, hdr: &SegHeader) {
        self.table.zones[zone as usize] = Some(Zone {
            owner: hdr.log_id,
            base: hdr.seg_seq,
            rec_cum: hdr.rec_cum_ns,
            policy: hdr.policy,
            first_k: 0,
            hdr: hdr.clone(),
        });
    }

    /// Recorded time log `l` retains: since it entered its oldest zone.
    pub fn retained(&self, l: u16) -> u64 {
        let zs = self.table.zones_of(l);
        zs.first().map_or(0, |(_, z)| self.now[l as usize].saturating_sub(z.rec_cum))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const G: fn(u64) -> Policy = |t| Policy::Guaranteed { retain_ns: t };
    const B: fn(u32, u16) -> Policy = |weight, min_zones| Policy::BestEffort { weight, min_zones };

    fn hdr(owner: u16, base: u64, rec_cum: u64) -> SegHeader {
        SegHeader {
            log_id: owner,
            flags: 0,
            vol_uuid: [0; 16],
            seg_seq: base,
            seg_idx: 0,
            t_first: 0,
            epoch: 0,
            dir_every: 0,
            crc: 0,
            tracks: Vec::new(),
            rec_cum_ns: rec_cum,
            policy: Policy::default(),
            hints: Vec::new(),
        }
    }

    /// A table from `(owner, base, rec_cum at entry)` per zone; `None` = free.
    fn table(zones: &[Option<(u16, u64, u64)>]) -> ZoneTable {
        let mut t = ZoneTable { zone_segs: 4, data_segs: 4 * zones.len() as u32, zones: vec![None; zones.len()] };
        for (z, e) in zones.iter().enumerate() {
            if let Some((owner, base, cum)) = *e {
                t.zones[z] = Some(Zone {
                    owner,
                    base,
                    rec_cum: cum,
                    policy: Policy::default(),
                    first_k: 0,
                    hdr: hdr(owner, base, cum),
                });
            }
        }
        t
    }

    fn pick(t: &ZoneTable, p: &[Policy], now: &[u64], log: u16) -> Option<(u32, bool)> {
        choose(t, p, now, log, &[]).map(|c| (c.zone, c.shortfall.is_some()))
    }

    // spec: R4.6
    #[test]
    fn free_zones_go_first() {
        let t = table(&[Some((0, 1, 0)), None, Some((1, 1, 0)), None]);
        let p = [G(100), B(1, 2)];
        assert_eq!(pick(&t, &p, &[500, 500], 0), Some((1, false)));
        assert_eq!(pick(&t, &p, &[500, 500], 1), Some((1, false)));
        // A zone whose first segment failed is passed over.
        assert_eq!(choose(&t, &p, &[500, 500], 0, &[1]).map(|c| c.zone), Some(3));
    }

    // spec: R4.6, I8
    #[test]
    fn an_expired_zone_of_a_guaranteed_log_goes_before_best_effort_footage() {
        // Log 0 entered its zones at 0, 40, 80 and has recorded 150.
        let t = table(&[
            Some((0, 1, 0)),
            Some((0, 5, 40)),
            Some((0, 9, 80)),
            Some((1, 1, 0)),
            Some((1, 5, 10)),
            Some((1, 9, 20)),
        ]);
        // Retention 100: zone 0 is expired once 100 was recorded after zone 1
        // began (at 40), i.e. from 140 on.
        let p = [G(100), B(1, 2)];
        for log in [0, 1] {
            assert_eq!(pick(&t, &p, &[150, 30], log), Some((0, false)), "log {log} takes the expired zone");
        }
        // At 139 nothing is expired: both take best-effort footage instead.
        assert_eq!(pick(&t, &p, &[139, 30], 0), Some((3, false)), "log 0 grows into log 1's oldest zone");
        assert_eq!(pick(&t, &p, &[139, 30], 1), Some((3, false)), "log 1 reuses its own oldest zone");
    }

    // spec: R4.6, R4.7
    #[test]
    fn a_guaranteed_log_overwrites_owed_footage_only_as_a_shortfall() {
        let t = table(&[Some((0, 1, 0)), Some((0, 5, 40)), Some((1, 1, 0)), Some((1, 5, 10))]);
        // Log 1 is at its min_zones (2), and log 0's oldest zone isn't expired.
        let p = [G(1000), B(1, 2)];
        assert_eq!(pick(&t, &p, &[150, 30], 0), Some((0, true)));
        // With a zone to spare in log 1 there is no shortfall.
        assert_eq!(pick(&t, &[G(1000), B(1, 1)], &[150, 30], 0), Some((2, false)));
        // A best-effort log never takes it, and reusing its own zone is no shortfall.
        assert_eq!(pick(&t, &p, &[150, 30], 1), Some((2, false)));
        // Two guaranteed logs: neither takes the other's unexpired zone.
        let p = [G(1000), G(1000)];
        assert_eq!(pick(&t, &p, &[150, 30], 0), Some((0, true)));
        assert_eq!(pick(&t, &p, &[150, 30], 1), Some((2, true)));
    }

    // spec: R4.6
    #[test]
    fn best_effort_logs_share_by_retained_time_per_weight() {
        // Logs 1 and 2 are best effort with three zones each; log 1 retains
        // 90 (since 10), log 2 retains 50 (since 50).
        let z = [
            Some((0, 1, 0)),
            Some((1, 1, 10)),
            Some((1, 5, 40)),
            Some((1, 9, 70)),
            Some((2, 1, 50)),
            Some((2, 5, 60)),
            Some((2, 9, 80)),
        ];
        let t = table(&z);
        let now = [0, 100, 100];
        assert_eq!(
            pick(&t, &[G(1000), B(1, 2), B(1, 2)], &now, 0),
            Some((1, false)),
            "equal weights: the longer one gives"
        );
        assert_eq!(pick(&t, &[G(1000), B(2, 2), B(1, 2)], &now, 0), Some((4, false)), "90/2 < 50/1");
        assert_eq!(pick(&t, &[G(1000), B(1, 3), B(1, 2)], &now, 0), Some((4, false)), "log 1 is at its min_zones");
        // Log 2 needs a zone: log 1 still retains more, so it gives.
        assert_eq!(pick(&t, &[G(1000), B(1, 2), B(1, 2)], &now, 2), Some((1, false)));
        // Log 1 needs a zone: it reuses its own oldest, even at min_zones.
        assert_eq!(pick(&t, &[G(1000), B(1, 3), B(1, 2)], &now, 1), Some((1, false)));
    }

    // spec: R4.6
    #[test]
    fn a_log_without_a_zone_gets_one_and_head_zones_are_never_taken() {
        // Log 0 has nothing; log 1 is best effort at min_zones, log 2 guaranteed.
        let t = table(&[Some((1, 1, 0)), Some((1, 5, 10)), Some((2, 1, 0)), Some((2, 5, 10)), Some((2, 9, 20))]);
        let p = [B(1, 2), B(1, 2), G(1000)];
        assert_eq!(pick(&t, &p, &[0, 30, 30], 0), Some((0, false)), "best-effort footage first");
        // Only single-zone logs left: nothing to take.
        let t = table(&[Some((1, 1, 0)), Some((2, 1, 0))]);
        assert_eq!(pick(&t, &p, &[0, 30, 30], 0), None);
        // A log's only zone is its head: it may reuse it itself, as a last resort.
        assert_eq!(pick(&t, &p, &[0, 30, 30], 1), Some((0, false)));
    }

    /// Zone-level model of two recorders: log 0 guaranteed, log 1 best
    /// effort, each filling zones at its own (changing) rate.
    fn simulate(nzones: usize, retain: u64, min_zones: u16, rates: &[(u64, u64)]) -> (u64, bool) {
        let policies = [G(retain), B(1, min_zones)];
        let mut t = table(&vec![None; nzones]);
        let (mut now, mut fill, mut seq, mut shortfalls) = ([0u64; 2], [0u64; 2], [1u64; 2], 0u64);
        const ZONE: u64 = 1000; // bytes per zone
        let mut ok = true;
        for &(r0, r1) in rates {
            // One second: each log records a second and writes its rate.
            for (l, rate) in [(0usize, r0), (1, r1)] {
                if rate == 0 {
                    continue;
                }
                now[l] += 1;
                fill[l] += rate;
                while fill[l] > 0 && (t.zones_of(l as u16).is_empty() || fill[l] >= ZONE) {
                    if !t.zones_of(l as u16).is_empty() {
                        fill[l] -= ZONE;
                    }
                    let c = choose(&t, &policies, &now, l as u16, &[]).expect("a zone");
                    // From the other log: never its head zone; best-effort
                    // footage only above min_zones, guaranteed only expired
                    // (unless this log has nowhere to write at all).
                    if let Some(z) = t.zones[c.zone as usize].as_ref().filter(|z| z.owner as usize != l) {
                        let theirs = t.zones_of(z.owner);
                        ok &= theirs.len() >= 2 && theirs[0].0 == c.zone;
                        let spare = if z.owner == 1 {
                            theirs.len() > (min_zones as usize).max(1)
                        } else {
                            now[0].saturating_sub(theirs[1].1.rec_cum) >= retain
                        };
                        ok &= spare || t.zones_of(l as u16).len() < 2;
                    }
                    shortfalls += c.shortfall.is_some() as u64;
                    t.zones[c.zone as usize] = Some(Zone {
                        owner: l as u16,
                        base: seq[l],
                        rec_cum: now[l],
                        policy: policies[l],
                        first_k: 0,
                        hdr: hdr(l as u16, seq[l], now[l]),
                    });
                    seq[l] += 4;
                }
            }
            // I8: the guaranteed log retains min(T, all it recorded) unless
            // a shortfall was reported.
            let kept = t.zones_of(0).first().map_or(0, |(_, z)| now[0] - z.rec_cum);
            ok &= shortfalls > 0 || kept >= retain.min(now[0]).saturating_sub(1);
        }
        (shortfalls, ok)
    }

    // spec: I8, R4.6, R4.7
    #[test]
    fn simulated_rates_keep_the_guarantee_or_report_a_shortfall() {
        // 20 zones; log 0 needs 100 s at 20 bytes/s = 2 zones (+2): fits.
        let (short, ok) = simulate(20, 100, 2, &vec![(20, 300); 2000]);
        assert!(ok && short == 0);
        // At 400 bytes/s it needs 40 zones: shortfalls, and recording goes on.
        let (short, ok) = simulate(20, 100, 2, &vec![(400, 300); 2000]);
        assert!(ok && short > 0);
    }

    proptest! {
        // spec: I8, R4.6
        #[test]
        fn allocator_never_breaks_a_guarantee_silently(
            nzones in 4usize..40,
            retain in 1u64..400,
            min_zones in 1u16..4,
            phases in prop::collection::vec((0u64..600, 0u64..600, 1usize..200), 1..12),
        ) {
            let rates: Vec<(u64, u64)> = phases.iter().flat_map(|&(a, b, n)| std::iter::repeat_n((a, b), n)).collect();
            let (_, ok) = simulate(nzones, retain, min_zones, &rates);
            prop_assert!(ok);
        }

        // spec: R4.6
        #[test]
        fn chosen_zone_respects_the_rules(
            zones in prop::collection::vec(prop::option::of((0u16..3, 1u64..50, 0u64..1000)), 2..24),
            pol in prop::collection::vec(prop_oneof![(1u64..800).prop_map(G), (1u32..4, 0u16..4).prop_map(|(w, m)| B(w, m))], 3),
            now in prop::collection::vec(0u64..2000, 3),
            log in 0u16..3,
        ) {
            // Distinct bases per log, as a real table has.
            let mut zones = zones;
            for (i, z) in zones.iter_mut().enumerate() {
                if let Some(z) = z {
                    z.1 = z.1 * 64 + i as u64;
                }
            }
            let t = table(&zones);
            let Some(c) = choose(&t, &pol, &now, log, &[]) else {
                // Only when the log owns nothing and nobody has a zone to spare.
                prop_assert!(t.zones_of(log).is_empty());
                prop_assert!((0..3).all(|l| l == log || t.zones_of(l).len() < 2));
                prop_assert!(t.zones.iter().all(|z| z.is_some()));
                return Ok(());
            };
            let free = t.zones.iter().any(|z| z.is_none());
            match &t.zones[c.zone as usize] {
                None => prop_assert!(c.shortfall.is_none()),
                Some(z) => {
                    prop_assert!(!free, "a free zone was available");
                    let zs = t.zones_of(z.owner);
                    prop_assert_eq!(zs[0].0, c.zone, "always a log's oldest zone");
                    if z.owner != log {
                        prop_assert!(zs.len() >= 2, "never another log's head zone");
                    }
                    if let Policy::Guaranteed { retain_ns } = pol[z.owner as usize] {
                        let expired = zs.len() >= 2 && now[z.owner as usize].saturating_sub(zs[1].1.rec_cum) >= retain_ns;
                        prop_assert_eq!(c.shortfall, (!expired).then_some(z.owner), "owed footage is taken only as a shortfall");
                        if !expired {
                            prop_assert!(z.owner == log || t.zones_of(log).len() < 2);
                        }
                    } else {
                        prop_assert!(c.shortfall.is_none());
                    }
                }
            }
        }
    }
}
