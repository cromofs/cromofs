use cromo::format::{
    BLOCK_SIZE, DATA_OFF, FType, RecordHeader, SegHeader, TrackPtrs, encode_pad, encode_record, hdr_crc_of,
};
use cromo::sim::{CrashOpts, SimDev};
use cromo::{BlockDev, MkfsOptions, SbSource, ScanStop, SegProbe, Volume, mkfs, scan_segment};
use rand::SeedableRng;
use rand::rngs::StdRng;

const SEG: u32 = 64 * 1024;

fn opts() -> MkfsOptions {
    MkfsOptions { seg_size: SEG, ..MkfsOptions::new([0xAB; 16], 1) }
}

fn small_dev() -> SimDev {
    SimDev::new(64 * SEG as u64)
}

// spec: R2.1, R2.2

#[test]
fn mkfs_then_open() {
    let d = small_dev();
    let sb = mkfs(&d, &opts()).unwrap();
    assert_eq!(sb.logs.len(), 3);
    assert_eq!(sb.logs.iter().map(|l| l.nsegs).sum::<u32>(), 62);
    // 3% of 62 segments is one: no log gets fewer than two.
    assert_eq!(sb.logs.iter().map(|l| l.nsegs).collect::<Vec<_>>(), [24, 36, 2]);
    let v = Volume::open(&d).unwrap();
    assert_eq!(v.superblock(), &sb);
    assert_eq!(v.sb_source(), SbSource::Primary);
}

// spec: R2.2

#[test]
fn backup_superblock_used_when_primary_corrupt() {
    let d = small_dev();
    let sb = mkfs(&d, &opts()).unwrap();
    d.write_at(&[0u8; BLOCK_SIZE], 0).unwrap();
    let v = Volume::open(&d).unwrap();
    assert_eq!(v.superblock(), &sb);
    assert_eq!(v.sb_source(), SbSource::Backup);
}

// spec: R2.2, R2.6

#[test]
fn mkfs_is_durable_and_unformatted_fails() {
    assert!(Volume::open(small_dev()).is_err());
    let d = small_dev();
    mkfs(&d, &opts()).unwrap();
    let c = d.crash(&mut StdRng::seed_from_u64(1), CrashOpts::default());
    assert!(Volume::open(&c).is_ok());
}

fn seg_header(seq: u64, idx: u32, uuid: [u8; 16]) -> SegHeader {
    SegHeader {
        log_id: 0,
        flags: 0,
        vol_uuid: uuid,
        seg_seq: seq,
        seg_idx: idx,
        t_first: 0,
        epoch: 0,
        dir_every: 0,
        crc: 0,
        tracks: vec![TrackPtrs::default()],
        rec_cum_ns: 0,
        policy: Default::default(),
        hints: Vec::new(),
    }
}

fn rec(seq: u64, idx: u32, prev_len: u32, prev_crc: u32) -> RecordHeader {
    RecordHeader {
        seg_seq: seq,
        rec_idx: idx,
        len: 0,
        prev_len,
        track_id: 0,
        ftype: if idx == 0 { FType::Key } else { FType::Other },
        flags: 0,
        pts: idx as i64,
        dts: idx as i64,
        prev_crc,
        t_key: idx as i64,
        payload_crc: 0,
        total_len: 0,
    }
}

// spec: R7.2, R2.7

#[test]
fn probe_classifies_segments() {
    let d = small_dev();
    mkfs(&d, &opts()).unwrap();
    let v = Volume::open(&d).unwrap();
    assert!(matches!(v.probe(0, 0).unwrap(), SegProbe::None));

    let off = v.seg_offset(0, 0).unwrap();
    d.write_at(&seg_header(1, 0, [0xAB; 16]).encode().unwrap()[..], off).unwrap();
    assert!(matches!(v.probe(0, 0).unwrap(), SegProbe::Cur(h) if h.seg_seq == 1));

    // Wrong position, wrong volume -> None.
    let off1 = v.seg_offset(0, 1).unwrap();
    d.write_at(&seg_header(2, 0, [0xAB; 16]).encode().unwrap()[..], off1).unwrap();
    assert!(matches!(v.probe(0, 1).unwrap(), SegProbe::None));
    d.write_at(&seg_header(2, 1, [0xCD; 16]).encode().unwrap()[..], off1).unwrap();
    assert!(matches!(v.probe(0, 1).unwrap(), SegProbe::None));
}

/// Build a segment image: header + `n` records with `payload` bytes each.
/// Returns (bytes, record offsets, last header CRC).
fn build_segment(seq: u64, n: u32, payload: usize) -> (Vec<u8>, Vec<u32>, u32) {
    let mut buf = seg_header(seq, 0, [0xAB; 16]).encode().unwrap().to_vec();
    let mut offs = Vec::new();
    let mut prev = 0u32;
    let mut crc = hdr_crc_of(&buf);
    for i in 0..n {
        offs.push(buf.len() as u32);
        let mut h = rec(seq, i, prev, crc);
        let (size, c) = encode_record(&mut h, &vec![i as u8; payload], &mut buf).unwrap();
        prev = size as u32;
        crc = c;
    }
    (buf, offs, crc)
}

// spec: R7.5

#[test]
fn scan_accepts_valid_prefix() {
    let (body, offs, _) = build_segment(5, 10, 300);
    let mut seg = vec![0u8; SEG as usize];
    seg[..body.len()].copy_from_slice(&body);
    let s = scan_segment(&seg, 5);
    assert_eq!(s.records.len(), 10);
    assert_eq!(s.stop, ScanStop::BadHeader);
    assert_eq!(s.end as usize, body.len());
    assert_eq!(s.records.iter().map(|r| r.offset).collect::<Vec<_>>(), offs);

    // Wrong seq (stale lap) -> nothing accepted.
    assert_eq!(scan_segment(&seg, 6).records.len(), 0);

    // Corrupt payload of record 4 -> prefix of 4.
    let mut c = seg.clone();
    c[offs[4] as usize + 64 + 10] ^= 1;
    let s = scan_segment(&c, 5);
    assert_eq!((s.records.len(), s.stop), (4, ScanStop::BadPayload));
    assert_eq!(s.end, offs[4]);
}

// spec: R7.5, R3.4

#[test]
fn scan_stops_at_stale_records_from_previous_lap() {
    // Previous lap filled the segment with seq 3; current lap (seq 9) wrote 2 records.
    let (old, _, _) = build_segment(3, 40, 1000);
    let (new, offs, _) = build_segment(9, 2, 1000);
    let mut seg = vec![0u8; SEG as usize];
    seg[..old.len()].copy_from_slice(&old);
    seg[..new.len()].copy_from_slice(&new);
    let s = scan_segment(&seg, 9);
    assert_eq!(s.records.len(), 2);
    assert_eq!(s.end as usize, new.len());
    assert_eq!(offs.len(), 2);
}

// spec: R3.8, R7.5

#[test]
fn scan_full_segment_with_pad() {
    let (mut body, _, crc) = build_segment(7, 3, 500);
    let data_end = SEG as usize - BLOCK_SIZE;
    let gap = (data_end - body.len()) as u64;
    encode_pad(7, 3, 0, crc, 0, gap, &mut body).unwrap();
    let mut seg = vec![0u8; SEG as usize];
    seg[..body.len()].copy_from_slice(&body);
    let s = scan_segment(&seg, 7);
    assert_eq!((s.records.len(), s.stop), (4, ScanStop::Full));
    assert_eq!(s.end as usize, data_end);
    assert_eq!(s.records[0].offset, DATA_OFF);
}

// spec: R2.6

#[test]
fn mkfs_wipes_foreign_signatures() {
    // 0xFF everywhere, plus a tail past the last whole segment (backup GPT area).
    let size = 64 * SEG as u64 + 8192;
    let d = SimDev::from_image(vec![0xFF; size as usize]);
    mkfs(&d, &opts()).unwrap();
    let img = d.image();
    assert!(img[BLOCK_SIZE..64 * 1024].iter().all(|&b| b == 0));
    assert!(img[64 * SEG as usize..].iter().all(|&b| b == 0));
    // Log segments untouched.
    assert_eq!(img[SEG as usize], 0xFF);
    assert!(Volume::open(&d).is_ok());
}

// spec: R7.5

#[test]
fn scan_rejects_stale_record_with_matching_size() {
    // Records 0..4 written; then (after a "crash") record 1 is rewritten with
    // different content but the same size. Old record 2 sits exactly where
    // the new record 2 would be, with matching seq, rec_idx and prev_len —
    // only the CRC chain exposes it as stale.
    let (body, offs, _) = build_segment(5, 4, 300);
    let mut seg = vec![0u8; SEG as usize];
    seg[..body.len()].copy_from_slice(&body);
    let prev_crc = hdr_crc_of(&seg[offs[0] as usize..]);
    let mut h = rec(5, 1, offs[1] - offs[0], prev_crc);
    h.pts = 999;
    let mut new1 = Vec::new();
    encode_record(&mut h, &[0xEE; 300], &mut new1).unwrap();
    seg[offs[1] as usize..offs[1] as usize + new1.len()].copy_from_slice(&new1);
    let s = scan_segment(&seg, 5);
    assert_eq!(s.records.len(), 2);
    assert_eq!(s.stop, ScanStop::ChainMismatch);
    assert_eq!(s.end, offs[2]);
}
