use super::*;
use proptest::prelude::*;

fn sample_sb() -> Superblock {
    Superblock {
        vol_uuid: [7; 16],
        pad_unit: 4096,
        seg_size: 4 << 20,
        dev_bytes: 1 << 30,
        created_ns: 123,
        compat: 0,
        logs: vec![
            LogDesc { log_id: 0, first_seg: 1, nsegs: 100, name: "sub".into() },
            LogDesc { log_id: 1, first_seg: 101, nsegs: 150, name: "main".into() },
        ],
        zone_segs: 0,
        member_idx: 0,
        members: Vec::new(),
    }
}

fn sample_pool_sb() -> Superblock {
    let mut sb = sample_sb();
    for l in &mut sb.logs {
        (l.first_seg, l.nsegs) = (0, 0);
    }
    sb.zone_segs = 32; // 254 data segments: 7 zones of 32 and one of 30
    sb
}

// spec: R2.11, R2.12

#[test]
fn pool_superblock_roundtrip_and_validation() {
    let sb = sample_pool_sb();
    assert_eq!((sb.data_segs(), sb.nzones()), (254, 8));
    let b = sb.encode().unwrap();
    assert_eq!(u32::from_le_bytes(b[12..16].try_into().unwrap()), incompat::POOL);
    assert_eq!(u32::from_le_bytes(b[576..580].try_into().unwrap()), 32);
    assert_eq!(Superblock::decode(&b[..]).unwrap(), sb);

    // A reader that doesn't know a feature bit must refuse the volume.
    let mut c = b.clone();
    c[12] |= 0x80;
    seal(&mut c);
    assert!(matches!(Superblock::decode(&c[..]), Err(FormatError::Incompat(_))));
    // POOL and zone_segs go together.
    let mut c = b.clone();
    c[12] = 0;
    seal(&mut c);
    assert!(Superblock::decode(&c[..]).is_err());

    let mut bad = sample_pool_sb();
    bad.logs[0].nsegs = 10; // pool logs own no fixed range
    assert!(bad.encode().is_err());
    let mut bad = sample_pool_sb();
    bad.zone_segs = 128; // 2 zones for 2 logs: each needs two
    assert!(bad.encode().is_err());
}

// spec: R2.8

#[test]
fn superblock_roundtrip() {
    let sb = sample_sb();
    let b = sb.encode().unwrap();
    assert_eq!(Superblock::decode(&b[..]).unwrap(), sb);
}

// spec: R2.9

#[test]
fn superblock_detects_corruption() {
    let b = sample_sb().encode().unwrap();
    for i in [0usize, 4, 8, 100, 4095] {
        let mut c = b.clone();
        c[i] ^= 0x40;
        assert!(Superblock::decode(&c[..]).is_err(), "byte {i}");
    }
}

// spec: R2.10

#[test]
fn superblock_validation() {
    let mut sb = sample_sb();
    sb.logs[1].first_seg = 50; // overlaps log 0
    assert!(sb.encode().is_err());
    let mut sb = sample_sb();
    sb.logs[1].nsegs = 200; // runs into SB1 (256 segs total)
    assert!(sb.encode().is_err());
    let mut sb = sample_sb();
    sb.seg_size = 3 << 20;
    assert!(sb.encode().is_err());
}

// spec: R2.8

#[test]
fn seg_header_roundtrip() {
    let p = Ptr { seg_idx: 3, offset: 4096, seg_seq: 42, pts: -5 };
    let h = SegHeader {
        log_id: 1,
        flags: 0,
        vol_uuid: [9; 16],
        seg_seq: 43,
        seg_idx: 4,
        t_first: 1_700_000_000_000_000_000,
        epoch: 2,
        dir_every: 128,
        crc: 0,
        tracks: vec![TrackPtrs { last_kf: Some(p), last_rap: Some(p) }, TrackPtrs::default()],
        rec_cum_ns: 0,
        policy: Policy::default(),
        hints: Vec::new(),
    };
    let b = h.encode().unwrap();
    assert_eq!(SegHeader::decode(&b[..]).unwrap(), SegHeader { crc: hdr_crc_of(&b[..]), ..h.clone() });
    // A header from before these fields existed (zeros) reads as the default policy.
    let mut old = b.clone();
    old[832..856].fill(0);
    seal(&mut old);
    assert_eq!(SegHeader::decode(&old[..]).unwrap().policy, Policy::default());

    for policy in
        [Policy::Guaranteed { retain_ns: 30 * 86_400_000_000_000 }, Policy::BestEffort { weight: 3, min_zones: 5 }]
    {
        let h = SegHeader { rec_cum_ns: 0x0102_0304_0506_0708, policy, ..h.clone() };
        let b = h.encode().unwrap();
        assert_eq!(u64::from_le_bytes(b[832..840].try_into().unwrap()), h.rec_cum_ns);
        assert_eq!(SegHeader::decode(&b[..]).unwrap(), SegHeader { crc: hdr_crc_of(&b[..]), ..h });
    }
}

fn sample_rec() -> RecordHeader {
    RecordHeader {
        seg_seq: 5,
        rec_idx: 0,
        len: 0,
        prev_len: 0,
        track_id: 1,
        ftype: FType::Key,
        flags: 0,
        pts: 9000,
        dts: 9000,
        prev_crc: 0,
        t_key: 1,
        payload_crc: 0,
        total_len: 0,
    }
}

// spec: R2.8, R2.9

#[test]
fn record_roundtrip_and_payload() {
    let mut h = sample_rec();
    let payload = b"hello, frame";
    let mut out = Vec::new();
    let (size, _) = encode_record(&mut h, payload, &mut out).unwrap();
    assert_eq!(size as usize, out.len());
    assert_eq!(out.len() % 8, 0);
    let d = RecordHeader::decode(&out).unwrap();
    assert_eq!(d, h);
    assert!(d.verify_payload(&out[REC_HDR_SIZE..REC_HDR_SIZE + payload.len()]));
    let mut bad = out.clone();
    bad[REC_HDR_SIZE] ^= 1;
    assert!(!d.verify_payload(&bad[REC_HDR_SIZE..REC_HDR_SIZE + payload.len()]));
}

// spec: R2.9

#[test]
fn record_header_corruption_detected() {
    let mut h = sample_rec();
    let mut out = Vec::new();
    encode_record(&mut h, b"x", &mut out).unwrap();
    for i in 0..REC_HDR_SIZE {
        let mut c = out.clone();
        c[i] ^= 0x01;
        assert!(RecordHeader::decode(&c).is_err(), "byte {i}");
    }
}

// spec: R3.8

#[test]
fn pad_record() {
    let mut out = Vec::new();
    encode_pad(5, 3, 128, 0, 0, 4000, &mut out).unwrap();
    assert_eq!(out.len(), 4000);
    let d = RecordHeader::decode(&out).unwrap();
    assert_eq!(d.ftype, FType::Pad);
    assert_eq!(d.size_on_disk(), 4000);
    assert!(encode_pad(5, 3, 0, 0, 0, 60, &mut Vec::new()).is_err());
}

// spec: R3.12

#[test]
fn fragment_flags_validated() {
    let mut h = sample_rec();
    h.flags = rflags::FRAG_FIRST | rflags::FRAG_LAST;
    assert!(encode_record(&mut h, b"ab", &mut Vec::new()).is_err());
    let mut h = sample_rec();
    h.flags = rflags::FRAG_FIRST;
    h.total_len = 10;
    let mut out = Vec::new();
    encode_record(&mut h, b"abcd", &mut out).unwrap();
    let d = RecordHeader::decode(&out).unwrap();
    assert_eq!((d.len, d.total_len), (4, 10));
}

// spec: R3.10

#[test]
fn summary_roundtrip_and_truncation() {
    let rap =
        |i: u32| RapEntry { offset: 4096 + i * 64, track_id: 0, ftype: FType::SeekP, pts: i as i64, t_key: i as i64 };
    let s = Summary {
        seg_seq: 8,
        hdr_crc: 0xdead_beef,
        t_last: 99,
        nrecs: 10,
        flags: 0,
        epoch_last: 0,
        raps: (0..5).map(rap).collect(),
    };
    assert_eq!(Summary::decode(&s.encode().unwrap()[..]).unwrap(), s);

    let big = Summary { raps: (0..(MAX_RAPS as u32 + 10)).map(rap).collect(), ..s };
    let d = Summary::decode(&big.encode().unwrap()[..]).unwrap();
    assert!(d.is_truncated());
    assert_eq!(d.raps.len(), MAX_RAPS);
}

proptest! {
    // spec: R2.9
    #[test]
    fn decoders_never_panic(data in proptest::collection::vec(any::<u8>(), 0..5000)) {
        let _ = Superblock::decode(&data);
        let _ = SegHeader::decode(&data);
        let _ = RecordHeader::decode(&data);
        let _ = Summary::decode(&data);
    }

    // spec: R2.9

    #[test]
    fn decoders_never_panic_with_valid_magic_and_crc(mut data in proptest::collection::vec(any::<u8>(), BLOCK_SIZE), which in 0u8..4) {
        // Force magic + CRC so decoding gets past the checksum into field parsing.
        let magic = [MAGIC_SB, MAGIC_SEG, MAGIC_SUM, MAGIC_REC][which as usize];
        data[0..4].copy_from_slice(&magic.to_le_bytes());
        let end = if which == 3 { REC_HDR_SIZE } else { BLOCK_SIZE };
        let c = crc32c(&data[8..end]);
        data[4..8].copy_from_slice(&c.to_le_bytes());
        let _ = Superblock::decode(&data);
        let _ = SegHeader::decode(&data);
        let _ = RecordHeader::decode(&data);
        let _ = Summary::decode(&data);
    }

    // spec: R2.8

    #[test]
    fn record_roundtrip(
        payload in proptest::collection::vec(any::<u8>(), 0..2000),
        seg_seq in 1u64.., rec_idx: u32, track_id in 0u8..16, ft in 1u8..5,
        pts in -(1i64 << 60)..(1i64 << 60), delta: i32, t_key: i64, prev_len: u32, prev_crc: u32,
    ) {
        let mut h = RecordHeader {
            seg_seq, rec_idx, len: 0, prev_len, track_id,
            ftype: FType::try_from(ft).unwrap(), flags: 0, pts, dts: pts - delta as i64, prev_crc, t_key,
            payload_crc: 0, total_len: 0,
        };
        let mut out = Vec::new();
        let (size, crc) = encode_record(&mut h, &payload, &mut out).unwrap();
        prop_assert_eq!(crc, hdr_crc_of(&out));
        prop_assert_eq!(size, record_size(payload.len() as u32));
        let d = RecordHeader::decode(&out).unwrap();
        prop_assert_eq!(d, h);
        prop_assert!(d.verify_payload(&out[REC_HDR_SIZE..REC_HDR_SIZE + payload.len()]));
    }
}

// spec: R2.9

#[test]
fn dts_delta_range_enforced() {
    let mut h = sample_rec();
    h.dts = h.pts - (1i64 << 33);
    assert!(h.encode().is_err());
}

// spec: R3.7

#[test]
fn track_info_roundtrip() {
    let si = TrackInfo {
        kind: TrackKind::Video,
        codec: *b"avc1",
        timebase_num: 1,
        timebase_den: 90000,
        width: 1920,
        height: 1080,
        sample_rate: 0,
        channels: 0,
        extradata: vec![1, 2, 3, 4, 5],
    };
    let b = si.encode().unwrap();
    assert_eq!(TrackInfo::decode(&b).unwrap(), si);
    assert!(TrackInfo::decode(&b[..b.len() - 1]).is_err());
}

// spec: R7.17

#[test]
fn dir_roundtrip_and_validation() {
    let e = |seq: u64| DirEntry {
        seg_idx: seq as u32 % 7,
        seg_seq: seq,
        epoch: 1,
        t_first: seq as i64 * 1000,
        t_last: seq as i64 * 1000 + 999,
        epoch_last: 1,
        sum_flags: 0,
        hdr_crc: seq as u32 ^ 0x5555,
    };
    let v: Vec<DirEntry> = (10..140).map(e).collect();
    let b = encode_dir(&v).unwrap();
    assert_eq!(b.len(), dir_payload_len(v.len()));
    assert_eq!(decode_dir(&b).unwrap(), v);
    assert_eq!(decode_dir(&encode_dir(&[]).unwrap()).unwrap(), vec![]);
    // Truncated, padded, out of order, too many.
    assert!(decode_dir(&b[..b.len() - 1]).is_err());
    assert!(decode_dir(&[b.clone(), vec![0]].concat()).is_err());
    assert!(decode_dir(&encode_dir(&[e(5), e(5)]).unwrap()).is_err());
    assert!(encode_dir(&(1..=MAX_DIR_ENTRIES as u64 + 1).map(e).collect::<Vec<_>>()).is_err());
    // Arbitrary bytes never panic.
    for n in 0..64 {
        let _ = decode_dir(&vec![0xA5; n]);
    }
}
