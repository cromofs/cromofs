//! Superblock recovery (SPEC.md §7.7): every segment header carries a copy
//! of the superblock, and an offline repair rebuilds SB0 and SB1 from them.

use cromo::format::{BLOCK_SIZE, FType, SB_COPY_LEN, SB_COPY_OFF, sb_copy_of};
use cromo::sim::{Faults, SimDev};
use cromo::{
    BlockDev, Frame, LogIndex, MkfsOptions, Recorder, Volume, WriterConfig, find_superblocks, live_segments, mkfs,
    read_log, write_superblocks,
};

const SEG: u32 = 64 * 1024;

fn cfg() -> WriterConfig {
    WriterConfig { chunk: 16 * 1024, dir_every: 4, max_lag_ns: 0 }
}

fn opts(uuid: u8, seg: u32, zone_segs: u32) -> MkfsOptions {
    MkfsOptions { seg_size: seg, zone_segs, ..MkfsOptions::new([uuid; 16], 1000 + uuid as u64) }
}

/// Record `n` frames of 3000 bytes into both logs, committing every 10.
fn record(dev: &SimDev, from: i64, n: i64) {
    let mut r = Recorder::open(Volume::open(dev).unwrap(), cfg()).unwrap();
    for i in from..from + n {
        let d: Vec<u8> = (0..3000).map(|k| (i as usize + k) as u8).collect();
        for log in 0..2 {
            let f = Frame { track_id: 0, ftype: FType::Key, pts: i, dts: i, wall_ns: i * 33_000_000, data: &d };
            r.append(log, &f).unwrap();
        }
        if i % 10 == 9 {
            r.commit().unwrap();
        }
    }
    r.close().unwrap();
}

fn block(dev: &SimDev, off: u64) -> Vec<u8> {
    let mut b = vec![0u8; BLOCK_SIZE];
    dev.read_at(&mut b, off).unwrap();
    b
}

/// Lose both superblocks.
fn wipe_superblocks(dev: &SimDev) -> (Vec<u8>, Vec<u8>, u64) {
    let sb = Volume::open(dev).unwrap().superblock().clone();
    let sb1 = sb.sb1_seg() * sb.seg_size as u64;
    let old = (block(dev, 0), block(dev, sb1), sb1);
    let zeros = vec![0u8; BLOCK_SIZE];
    dev.write_at(&zeros, 0).unwrap();
    dev.write_at(&zeros, sb1).unwrap();
    dev.flush().unwrap();
    assert!(Volume::open(dev).is_err());
    old
}

// spec: R3.16
#[test]
fn every_header_carries_the_superblock() {
    for zone_segs in [0, 4] {
        let dev = SimDev::new(66 * SEG as u64);
        mkfs(&dev, &opts(1, SEG, zone_segs)).unwrap();
        // With an abandoned segment, a resume, and several laps.
        let bad = Volume::open(&dev).unwrap().seg_offset(1, 3).unwrap();
        let bad = bad..bad + SEG as u64;
        dev.set_faults(Faults { eio_writes: [bad].into(), ..Default::default() });
        record(&dev, 0, 400);
        record(&dev, 400, 900);
        let vol = Volume::open(&dev).unwrap();
        let sb0 = block(&dev, 0);
        let mut n = 0;
        for log in 0..2 {
            for (idx, _) in live_segments(&vol, log).unwrap() {
                let h = block(&dev, vol.seg_offset(log, idx).unwrap());
                assert_eq!(&h[SB_COPY_OFF..SB_COPY_OFF + SB_COPY_LEN], &sb0[..SB_COPY_LEN], "log {log} segment {idx}");
                let (sb, b) = sb_copy_of(&h).expect("a valid copy");
                assert_eq!((&sb, &b[..]), (vol.superblock(), &sb0[..]));
                n += 1;
            }
        }
        assert!(n > 50, "{n} headers checked");
    }
}

// spec: R7.26, R7.27
#[test]
fn lost_superblocks_are_rebuilt_byte_for_byte() {
    for zone_segs in [0, 4] {
        let dev = SimDev::new(66 * SEG as u64);
        mkfs(&dev, &opts(2, SEG, zone_segs)).unwrap();
        record(&dev, 0, 700);
        let vol = Volume::open(&dev).unwrap();
        let before: Vec<_> = (0..2).map(|l| LogIndex::build(&vol, l).unwrap()).collect();
        let frames: Vec<_> = (0..2).map(|l| read_log(&vol, l).unwrap().frames).collect();
        drop(vol);
        let (sb0, sb1, sb1_off) = wipe_superblocks(&dev);

        let found = find_superblocks(&dev);
        assert_eq!(found.len(), 1);
        assert!(found[0].found > 10, "many headers agree");
        write_superblocks(&dev, &found[0]).unwrap();
        assert_eq!((block(&dev, 0), block(&dev, sb1_off)), (sb0, sb1));
        let vol = Volume::open(&dev).unwrap();
        for l in 0..2u16 {
            let ix = LogIndex::build(&vol, l).unwrap();
            assert_eq!((&ix.entries, &ix.spans), (&before[l as usize].entries, &before[l as usize].spans));
            assert_eq!(read_log(&vol, l).unwrap().frames, frames[l as usize]);
        }
    }
}

// spec: R7.26, R2.6
#[test]
fn repair_prefers_the_newest_volume_over_an_older_format() {
    let dev = SimDev::new(128 * SEG as u64);
    mkfs(&dev, &opts(3, SEG, 0)).unwrap();
    record(&dev, 0, 2000);
    // Reformat with another segment size and uuid, and write only a little:
    // most of the card still holds the old volume's headers and copies.
    mkfs(&dev, &opts(4, 2 * SEG, 0)).unwrap();
    record(&dev, 0, 60);
    let want = Volume::open(&dev).unwrap().superblock().clone();
    wipe_superblocks(&dev);

    let found = find_superblocks(&dev);
    assert_eq!(found.len(), 2, "the old volume is found too, and reported");
    assert_eq!(found[0].sb, want, "the newest wins");
    assert_eq!(found[1].sb.vol_uuid, [3; 16]);
    write_superblocks(&dev, &found[0]).unwrap();
    let vol = Volume::open(&dev).unwrap();
    assert_eq!(vol.superblock(), &want);
    assert_eq!(read_log(&vol, 0).unwrap().frames.len(), 60);
}

// spec: R7.28
#[test]
fn a_volume_never_written_cannot_be_rebuilt() {
    let dev = SimDev::new(66 * SEG as u64);
    mkfs(&dev, &opts(5, SEG, 0)).unwrap();
    wipe_superblocks(&dev);
    let writes = dev.stats().writes;
    assert!(find_superblocks(&dev).is_empty());
    assert_eq!(dev.stats().writes, writes, "the search writes nothing");
}

// spec: R7.26
#[test]
fn damaged_copies_are_skipped() {
    let dev = SimDev::new(66 * SEG as u64);
    mkfs(&dev, &opts(6, SEG, 0)).unwrap();
    record(&dev, 0, 700);
    let vol = Volume::open(&dev).unwrap();
    let want = vol.superblock().clone();
    // Damage the copy in the first 20 segments of each log.
    for log in 0..2 {
        for idx in 0..20 {
            let off = vol.seg_offset(log, idx).unwrap() + SB_COPY_OFF as u64;
            dev.write_at(&[0x5Au8; 512], off).unwrap();
        }
    }
    drop(vol);
    wipe_superblocks(&dev);
    let found = find_superblocks(&dev);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].sb, want);
}

// spec: R7.28, I6
#[test]
fn mount_does_not_depend_on_the_copies() {
    // Headers written without a copy (as before the copy existed) mount and
    // read the same; only repair has nothing to find.
    let dev = SimDev::new(22 * SEG as u64);
    mkfs(&dev, &opts(7, SEG, 0)).unwrap();
    record(&dev, 0, 100);
    let vol = Volume::open(&dev).unwrap();
    let frames = read_log(&vol, 0).unwrap().frames;
    for log in 0..2 {
        for (idx, h) in live_segments(&vol, log).unwrap() {
            let plain = h.encode().unwrap();
            assert!(sb_copy_of(&plain[..]).is_none());
            // The header's CRC changes, so its records' chain no longer
            // matches: check the header alone still classifies as current.
            let off = vol.seg_offset(log, idx).unwrap();
            let keep = block(&dev, off);
            dev.write_at(&plain[..], off).unwrap();
            assert!(matches!(vol.probe(log, idx).unwrap(), cromo::SegProbe::Cur(g) if g.seg_seq == h.seg_seq));
            dev.write_at(&keep, off).unwrap();
        }
    }
    assert_eq!(read_log(&vol, 0).unwrap().frames, frames);
    let reads_before = dev.stats().writes;
    let _ = Recorder::open(Volume::open(&dev).unwrap(), cfg()).unwrap();
    assert_eq!(dev.stats().writes, reads_before);
}
