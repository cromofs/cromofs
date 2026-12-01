# Implementation and testing

How [SPEC.md](../SPEC.md) is built and verified.

## Rust workspace

```
crates/
  cromo-format   on-disk structs (zerocopy), CRC32C, encode/decode; no I/O
  cromo          BlockDev trait, Volume, LogWriter, Recorder (commit), mount/recovery, index, readers;
                `cromo::sim` (feature `sim`): SimDev, in-memory device with a crash/fault model
  cromo-media    H.264/H.265 Annex B and AAC ADTS, parsing and writing; avcC/hvcC; MPEG-TS demux; no I/O
  cromo-cli      mkfs, info, dump, synth, ls (index), ingest, export (raw streams), record, health; verify (fsck) later.
                Multi-call: run as `mkfs.<type>` (a link), it acts as `mkfs`, so `mkfs -t <type>` works
  cromo-health   CMD56 health query (Linux MMC_IOC_CMD) and portable parsing
  cromo-sync     the cloud mirror (SPEC §12): `store` (object store interface; directory and in-memory stores),
                `upload` (the uploader), `chunk` (index chunks), `source` (a read-only device over card and bucket)
  cromo-moq      the Media over QUIC mapping (SPEC §13): groups and IDs from a LogReader, fetch, timeline,
                catalog, the origin's source policy; a library, no transport
  cromod         the recorder daemon (SPEC §11): `proto` (wire format, no I/O), `sock` (Unix socket messages with
                fd passing), `server` (generic over BlockDev), `client` (a publisher), and the `cromod` binary
```

`cromod` threads: an acceptor, one thread per connection, and one writer thread that owns the `Recorder`. A connection thread decodes messages, checks access, reads fd payloads and pushes frames into a bounded `sync_channel`; when it is full the thread blocks and so stops reading its socket, which is the backpressure (R11.9). The writer thread merges each log's tracks by capture time, appends, and commits on a timer. It never blocks on a socket: replies are sent with `MSG_DONTWAIT`, and a publisher that does not read them is disconnected. The server is generic over `BlockDev`, so `crates/cromod/tests/daemon.rs` runs it in-process on a `SimDev` over a real socket, with power cuts taken as device snapshots.

Pool volumes (SPEC §4) live in `cromo::pool`: `ZoneTable` (who owns each zone, read from one header per zone), `choose` (the allocator, a pure function) and `Pool` (what a `Recorder` keeps between allocations). Readers and the writer see a log's geometry only through `recover::LiveMap`: runs of consecutive positions and sequence numbers, one or two for a ring and one per zone in a pool, so the index, directories and refresh are the same code for both.

## BlockDev trait

```rust
trait BlockDev {
    fn size(&self) -> u64;
    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<()>;
    fn write_at(&self, buf: &[u8], off: u64) -> io::Result<()>;   // P-aligned
    fn flush(&self) -> io::Result<()>;
    fn discard(&self, off: u64, len: u64) -> io::Result<()>;      // best-effort hint
}
```

Implementations:
- **`FileDev`**: an image file (`fsync`; `F_FULLFSYNC` on macOS).
- **Raw devices** (`FileDev`): on Linux, block devices open `O_DIRECT`; buffers not 4 KiB-aligned go through an aligned bounce buffer (offsets and lengths are already 4 KiB units), and flush is `fdatasync`, which the block layer turns into a cache flush only if the device reports a volatile write cache (`/sys/block/X/queue/write_cache`). Through a USB SD reader (`usb-storage`) the test card reports `write through`: no flush command is sent (measured flush latency ~0), so durability rests on the reader and card writing through, which only a power-cut rig can confirm. On macOS, `/dev/rdiskN`: size via `DKIOCGETBLOCKCOUNT`, `F_NOCACHE`, and flush via `DKIOCSYNCHRONIZE`, because `fsync`/`F_FULLFSYNC` return ENOTTY on raw nodes.
- **`SimDev`**: the simulated device for tests.

## SimDev crash model

The central test tool. Writes since the last `flush()` are held as pending. At an injected crash, the persisted state is:
- all flushed data;
- plus an **arbitrary subset** of pending writes, in **any order**, each possibly **torn** at 512 B granularity.

Optional fault modes:
- flip bits in previously flushed data (media corruption);
- return `EIO` on chosen ranges;
- write-protect after N bytes;
- **power cut after N writes**: from that write on, nothing more becomes pending or durable, while the host carries on unaware. It is followed by a crash. This injects crashes *inside* an operation, for example between a segment's data and its summary, or between a header and its barrier flush. Crashes between API calls can't reach those windows.

Multi-card volumes (SPEC R2.13) are `cromo::MultiDev`: the members end to end in one address space, each at the offset its predecessors' sizes add up to whether or not it is present. `Volume::open` asks the device for its members (`BlockDev::members`; one for an ordinary device, and wrappers forward it) and reads the superblock from the first one present. The writer holds each member's encoded superblock for the header copies, and the allocator (`pool::choose_placed`) gets the members' states from the device before each append. Tests: `crates/cromo/tests/multi.rs`.

## Test strategy

Traceability: tests name the SPEC rules they check with a `// spec: R7.5, I2` comment above the test; `scripts/spec-coverage.py` (in CI) lists each rule's tests and the untested ones, and fails on a tag that names no rule.

1. **Rule-by-rule tests** (`crates/cromo/tests/spec.rs`): deterministic tests of single rules, several through a device that records every write and flush and replays the trace against the write discipline (I4, I5, R1.4, R6.3, R6.4). **Unit and round-trip tests** of every struct, plus fuzzing of the decoders (`cargo-fuzz`). Decoders must never panic on arbitrary bytes.
2. **Property tests** (`proptest`): generate random workloads (tracks, frame sizes, ftypes, clock behavior, commit points), crash at random points with random persistence, mount, and check I1–I6. Also check I7 on clean runs.
   **Pool volumes**: the crash suite runs the same workload on pooled zones (I8, I9), `crates/cromo/tests/pool.rs` holds the deterministic cases, and the allocator (`cromo::pool::choose`) has unit and property tests of its own.
   **Daemon**: `crates/cromod/tests/daemon.rs` covers §11 through the socket (access, isolation of a publisher killed mid-message, backpressure from a slow device, `SYNC` against a power cut, merge order, a read-only card, the wrong card); `scripts/e2e-cromod.sh` runs ffmpeg through `cromo publish` into the `cromod` binary and compares every frame.
3. **Deterministic, seeded simulation**: long runs over many laps (small `S` and small logs), with crashes after every N writes.
4. **Real device**: run the cli against an image file, then against the test card (`/dev/rdisk4` on macOS, `/dev/mmcblkN` on Linux).
5. **Later**: a relay-controlled power-cut rig on Linux to validate the card's sudden-power-off claims.

## Milestones

| | Scope | Done when |
|---|---|---|
| M0 ✅ | Workspace, `cromo-format`, `SimDev`, `FileDev`, `mkfs`/`info`/`dump` | Format round-trips; fuzzers run |
| M1 ✅ | `LogWriter`, `Recorder` commit, fragmentation, mount/recovery, bad-segment abandon | Crash property tests pass for I1–I6 over many laps |
| M2 ✅ | Segment index, epochs, seek, RAP iterators, `ingest` (H.264/H.265 Annex B + AAC; other codecs deferred to Later) and `export` (then fMP4; now raw streams through the playhead) | Ingest an ffmpeg-made file, then export and play at a chosen time (`scripts/e2e-media.sh`: frames and audio packets bit-identical) |
| M3 *(removed)* | `cromo-fuse` with an fMP4 by-time view and optional audio | Done and later dropped: browser playback (MSE, MoQ, WebRTC) needs frames, not files, so playback is the application's (SPEC §9) and the library ends at `Playhead` |
| M4 ✅ | `RawDev` on the real card, `cromo-health`, a minimal recorder daemon | 24 h soak on the card with WAF and flush metrics. Done: `O_DIRECT` on Linux, `cromo record` (bit-exact on the card through a USB reader). 24 h soak passed (`/dev/sde`, USB reader): 1080p 20 Mb/s + 360p 2 Mb/s + AAC, 236.5 GB written at 2.9 MB/s, host WAF 1.0064, 5,184,000 video and 4,050,001 audio frames with 0 resyncs, late frames or drops, `main` wrapped (≈15,700 segments reclaimed), and 123/123 live-volume decodes clean; flush latency is not meaningful through a write-through reader. `cromo-health` works in a native slot (`cromo health`, recorder stats). Directories (SPEC §7.5) cut cold index builds by about 128×. Native slot (ARM camera SoC, write-back cache): flush p50 0.2 ms, max 6 ms; a cold open of 10.7k segments in 0.48 s instead of 17.2 s; on a physical card pull mid-recording, everything committed before the last ~1.5–2 s (commit interval plus reorder hold) survived and recording resumed on reinsert. That test found stale summaries after a reformat, now bound to their header CRC (SPEC §3.3) |
| M5 *(v2)* | Encryption ([proposal 009](proposals/009-encryption.md)): `ENCRYPTED` bit, `WRAP` records, per-AU AES-128-GCM with HPKE-wrapped keys; a browser player (WebCrypto + MSE) | Crash property tests also assert that no (key, nonce) pair repeats, across resumes and laps; flipping a byte of any frame or of its associated header fields fails decryption, while recovery and indexing still work without keys; an encrypted clip plays and seeks in Chrome, Firefox, Safari (macOS) and iOS Safari 17.1+, from the camera on a LAN with no cloud access |
| Later | More codecs in `cromo-media`, `ingest` and `export`: Opus audio (extradata OpusHead, 48 kHz timebase) and VP8/VP9/AV1/AV2 video (extradata `vpcC` / `av1C`, as in MP4; AV2 once its binding is final). Map keyframes to `KEY` and frames that reference only the keyframe (e.g. AV1 with a single reference to it) to `SEEK_P`. No on-disk format change: payloads stay opaque to CromoFS | Each codec round-trips bit-exactly through `scripts/e2e-media.sh` and decodes from the export |
