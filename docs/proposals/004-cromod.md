# 004: `cromod` daemon

Status: **designed, not implemented**. Spec references (SPEC §n) are to [SPEC.md](../../SPEC.md).

Decision: `cromod`: one daemon and socket per volume, one message per frame, per-track access control. No TS

The production write interface. One process owns a volume; any number of publishers (encoder, audio capture, CV) send it frames over a socket. No TS, no files: one message is one frame.

**One daemon per volume.** A volume is one card or several strapped together ([proposal 006](006-multi-card.md)). Each runs as its own instance, `cromod@NAME` (a systemd template unit), with its own socket `/run/cromo/NAME.sock` and config `/etc/cromo/NAME.toml`. Separate cards are separate volumes with separate daemons, so a failure or restart of one never touches another. `NAME` is the administrator's (`cromo0`, `cromo1`, …), never the kernel's probe order.

```toml
# /etc/cromo/cromo0.toml
vol_uuid = "3f6c…"                                 # refuse any other card
members  = ["/dev/disk/by-id/mmc-MTSD256AKC7MS_0x1a2b3c4d"]   # one entry per strapped card
commit_ms = 1000

[tracks]                                           # MoQ track name → log and track id there, who may publish it
hd     = { log = "main",  id = 0, writers = ["encoder"] }
sd     = { log = "sub",   id = 0, writers = ["encoder"] }
audio  = { log = "audio", id = 0, writers = ["audiod"] }
cvmeta = { log = "sub",   id = 1, writers = ["cv"] }
```

**Card ownership.** Protection comes from who can open the card, not from the interface:
- A udev rule gives member devices to user `cromo`, group `cromo-read`, mode 0640. Only `cromod` (and root) can write; playback processes in `cromo-read` open the volume read-only through the library (`LogReader`, `Playhead`), which never writes (I6).
- `cromod` opens each member `O_EXCL` (and `O_DIRECT`), so mounts, auto-mounters and `mkfs` tools that also claim exclusively get "busy".
- At start it checks every member's superblock against `vol_uuid` and refuses to run on anything else, so a swapped card is never written. It never formats: `mkfs` stays a separate, explicit tool.
- Writes that still get through (root) are detected, not prevented: CRCs and `vol_uuid` checks make readers skip what they damaged.

**Socket.** `/run/cromo/NAME.sock`, `SOCK_SEQPACKET` (the kernel keeps message boundaries), mode 0660, group `cromo-write`. The connecting process's uid/gid (`SO_PEERCRED`) is checked against each track's `writers`.

**Protocol (v1).** Little-endian, each message a fixed header plus body. The protocol is the interface: publishers in any language implement it directly, without linking CromoFS.

| Message | Body | Reply |
|---|---|---|
| `HELLO` | protocol version | `OK` with version, `max_inline` |
| `PUBLISH` | track name, TRACK_INFO (codec, timebase, extradata) | `OK` with a track handle, or `ERR` (`unknown`, `denied`, `busy`: one writer per track) |
| `INFO` | handle, new TRACK_INFO (parameter-set change) | none |
| `OBJECT` | handle, `ftype`, flags (`CLOCK_DISCONT`), `pts`, `dts`, `wall_ns` (0: stamped on arrival), length; payload inline up to `max_inline`, else an `SCM_RIGHTS` memfd with offset (4K keyframes are megabytes) | none |
| `SYNC` | none | `DURABLE` with each open track's last durable frame, after the next commit |
| `PUBLISH_DONE` | handle | none |

- **No silent drops** (SPEC §5): when the writer's queue is full, `cromod` stops reading the socket and the publisher's `send` blocks (or returns `EAGAIN`). Blocked time is counted.
- **Isolation:** a publisher that exits closes only its own tracks; the others keep recording. A track's handle dies with its connection.
- **Errors** after `PUBLISH` (a malformed frame, a write-protected card) arrive as asynchronous `ERR` messages; a read-only volume (SPEC §10) fails every track.
- **Time and order:** `wall_ns` goes through the clock handling of SPEC §8. Tracks sharing a log are merged in wall-time order through a per-log reorder buffer (as in the test recorder, 1.5 s).
- **Reading** does not go through the socket: playback opens the volume read-only alongside the daemon (SPEC §9, concurrency).

**Tests** (to write before implementing):
1. Protocol round trip: a test client replays ffmpeg-made H.264/H.265 + AAC elementary streams (and a synthetic meta track) as tracks; export is bit-exact with the encoder's timestamps (replaces `e2e-record.sh`).
2. Access: `PUBLISH` of a track not in the config, by a uid not in `writers`, or a second writer on an open track, fails with the right `ERR`; nothing is written.
3. Isolation: kill one publisher mid-track (including with a memfd frame in flight); other tracks continue without gaps; the killed track's frames up to its last complete message are stored.
4. Backpressure: a slow device (SimDev with latency) makes publishers block; no frame is lost or reordered.
5. `SYNC`: after `DURABLE`, a power cut (SimDev) keeps every frame up to the reported ones.
6. Wrong card: a member with another `vol_uuid` makes `cromod` refuse to start, with nothing written.
7. Soak: the client drives `soak.sh` (replaces the TS feed).

## Open questions

- **`cromod` readers**: playback opens the volume read-only beside the daemon. If that is too much privilege for a web server, a read API on a second socket (`/run/cromo/NAME.read.sock`) could serve frames instead.
