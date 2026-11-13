//! The C API, called from Rust: record through it, then read a clip back.

use std::ffi::{CStr, CString};
use std::ptr;

use vffs::{FileDev, MkfsOptions, mkfs};
use vffs_capi::*;

const SEC: i64 = 1_000_000_000;

fn last_error() -> String {
    unsafe { CStr::from_ptr(vffs_last_error()) }.to_string_lossy().into_owned()
}

fn image(dir: &std::path::Path) -> CString {
    let p = dir.join("t.img");
    let dev = FileDev::create_image(&p, 64 << 20).unwrap();
    let opt = MkfsOptions { seg_size: 1 << 20, ..MkfsOptions::new([3; 16], 0) };
    mkfs(&dev, &opt).unwrap();
    CString::new(p.to_str().unwrap()).unwrap()
}

#[test]
fn record_then_read_a_clip() {
    let dir = std::env::temp_dir().join(format!("vffs-capi-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = image(&dir);
    let t0 = 1_800_000_000 * SEC;
    unsafe {
        let mut r: *mut VffsRecorder = ptr::null_mut();
        assert_eq!(vffs_recorder_open(path.as_ptr(), &mut r), VFFS_OK, "{}", last_error());
        let avcc = [1u8, 0x42, 0, 0x1e, 0xff, 0xe0, 0];
        let vi = VffsStreamInfo {
            kind: VFFS_KIND_VIDEO,
            codec: *b"avc1",
            timebase_num: 1,
            timebase_den: 90_000,
            width: 640,
            height: 360,
            sample_rate: 0,
            channels: 0,
            extradata: avcc.as_ptr(),
            extradata_len: avcc.len(),
        };
        assert_eq!(vffs_recorder_set_stream(r, 1, 0, &vi), VFFS_OK, "{}", last_error());
        for n in 0..300i64 {
            let data = vec![n as u8; if n % 60 == 0 { 20_000 } else { 2_000 }];
            let f = VffsFrame {
                stream_id: 0,
                ftype: if n % 60 == 0 { VFFS_FRAME_KEY } else { VFFS_FRAME_OTHER },
                pts: n * 3000,
                dts: n * 3000,
                wall_ns: t0 + n * SEC / 30,
                data: data.as_ptr(),
                len: data.len(),
            };
            assert_eq!(vffs_recorder_append(r, 1, &f), VFFS_OK, "{}", last_error());
            if n % 30 == 29 {
                assert_eq!(vffs_recorder_commit(r), VFFS_OK);
            }
        }
        // Errors carry a code and a message.
        let bad = VffsFrame { stream_id: 0, ftype: 9, pts: 0, dts: 0, wall_ns: t0, data: ptr::null(), len: 0 };
        assert_eq!(vffs_recorder_append(r, 1, &bad), VFFS_EINVAL);
        assert!(last_error().contains("frame type"), "{}", last_error());
        let mut st = VffsStats::default();
        assert_eq!(vffs_recorder_stats(r, &mut st), VFFS_OK);
        assert_eq!(st.frames, 300);
        assert!(st.host_waf >= 1.0);
        assert_eq!(vffs_recorder_close(r), VFFS_OK, "{}", last_error());

        let mut rd: *mut VffsReader = ptr::null_mut();
        assert_eq!(vffs_reader_open(path.as_ptr(), &mut rd), VFFS_OK, "{}", last_error());
        assert_eq!(vffs_reader_logs(rd), 2);
        let mut ranges = [VffsRange::default(); 4];
        assert_eq!(vffs_reader_ranges(rd, 1, ranges.as_mut_ptr(), 4), 1);
        assert_eq!(ranges[0].t_start, t0);
        assert_eq!(vffs_reader_ranges(rd, 1, ptr::null_mut(), 0), 1);

        let spec = VffsClipSpec {
            log: 1,
            stream: 0,
            epoch: VFFS_EPOCH_LATEST,
            t_from: t0 + 3 * SEC,
            t_to: t0 + 7 * SEC,
            audio_log: VFFS_AUDIO_AUTO,
            audio_stream: 0,
        };
        let mut c: *mut VffsClip = ptr::null_mut();
        assert_eq!(vffs_clip_open(rd, &spec, &mut c), VFFS_OK, "{}", last_error());
        let mut info = VffsClipInfo::default();
        assert_eq!(vffs_clip_info(c, &mut info), VFFS_OK);
        // Starts at the keyframe at 2 s; frames until 7 s.
        assert_eq!(info.t_start, t0 + 2 * SEC);
        assert_eq!(info.video_frames, 150);
        assert_eq!(info.audio_frames, 0);
        let size = vffs_clip_size(c);
        let mut file = vec![0u8; size as usize];
        let mut off = 0usize;
        while off < file.len() {
            let n = vffs_clip_read(c, off as u64, file[off..].as_mut_ptr(), 100_000.min(file.len() - off));
            assert!(n > 0, "{n}: {}", last_error());
            off += n as usize;
        }
        assert_eq!(vffs_clip_read(c, size, file.as_mut_ptr(), 10), 0);
        assert_eq!(&file[4..8], b"ftyp");
        assert!(file.windows(4).any(|w| w == b"sidx"));
        vffs_clip_free(c);

        // Nothing recorded there.
        let none = VffsClipSpec { t_from: t0 + 3600 * SEC, t_to: t0 + 3700 * SEC, ..spec };
        assert_eq!(vffs_clip_open(rd, &none, &mut c), VFFS_ENOTFOUND);
        vffs_reader_close(rd);
    }
    assert_eq!(unsafe { CStr::from_ptr(vffs_version()) }.to_str().unwrap(), env!("CARGO_PKG_VERSION"));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn bad_arguments_are_rejected() {
    unsafe {
        let mut r: *mut VffsRecorder = ptr::null_mut();
        assert_eq!(vffs_recorder_open(ptr::null(), &mut r), VFFS_EINVAL);
        let p = CString::new("/nonexistent/vffs.img").unwrap();
        assert_eq!(vffs_recorder_open(p.as_ptr(), &mut r), VFFS_EIO);
        assert!(last_error().contains("/nonexistent"));
        assert_eq!(vffs_recorder_commit(ptr::null_mut()), VFFS_EINVAL);
        assert_eq!(vffs_recorder_close(ptr::null_mut()), VFFS_OK);
        vffs_reader_close(ptr::null_mut());
        vffs_clip_free(ptr::null_mut());
    }
}

#[test]
fn mkfs_lays_out_the_requested_logs() {
    let dir = std::env::temp_dir().join(format!("vffs-capi-mkfs-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("m.img");
    FileDev::create_image(&p, 32 << 20).unwrap();
    let path = CString::new(p.to_str().unwrap()).unwrap();
    let names = [CString::new("one").unwrap(), CString::new("two").unwrap(), CString::new("three").unwrap()];
    let name_ptrs: Vec<*const std::ffi::c_char> = names.iter().map(|n| n.as_ptr()).collect();
    let weights = [1u32, 1, 2];
    let opt = VffsMkfsOptions {
        seg_size: 256 << 10,
        pad_unit: 0,
        nlogs: 3,
        log_names: name_ptrs.as_ptr(),
        log_weights: weights.as_ptr(),
        vol_uuid: [7; 16],
        created_ns: 5,
        discard: 0,
    };
    unsafe {
        assert_eq!(vffs_mkfs(path.as_ptr(), &opt), VFFS_OK, "{}", last_error());
        let mut rd: *mut VffsReader = ptr::null_mut();
        assert_eq!(vffs_reader_open(path.as_ptr(), &mut rd), VFFS_OK, "{}", last_error());
        assert_eq!(vffs_reader_logs(rd), 3);
        vffs_reader_close(rd);
        // Defaults (null options): two logs, random UUID.
        assert_eq!(vffs_mkfs(path.as_ptr(), ptr::null()), VFFS_OK, "{}", last_error());
        let bad = VffsMkfsOptions { seg_size: 1000, ..opt };
        assert_eq!(vffs_mkfs(path.as_ptr(), &bad), VFFS_EFORMAT);
    }
    let vol = vffs::Volume::open(FileDev::open(&p, false).unwrap()).unwrap();
    let sb = vol.superblock();
    assert_eq!((sb.logs.len(), sb.seg_size, sb.pad_unit), (2, 4 << 20, 4096));
    assert_ne!(sb.vol_uuid, [0; 16]);
    std::fs::remove_dir_all(&dir).ok();
}
