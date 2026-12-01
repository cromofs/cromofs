# 004: `cromod` daemon

Status: **built**. It is specified in [SPEC.md](../../SPEC.md) §11 (R11.1–R11.13). Why: [RATIONALE](../../RATIONALE.md) §11. Code: `crates/cromod` (`proto`, `sock`, `server`, `client`, the `cromod` binary); `cromo publish` is a test publisher. This file is kept because other proposals refer to it.

What was built differently from the proposal as written:

- **A stream-socket fallback.** macOS has no `SOCK_SEQPACKET` for Unix sockets, so there the socket is a stream socket framed by the length every message header carries. The bytes are the same on both; only the socket type differs. The tests on macOS run the fallback.
- **Every message carries its length**, for that framing and as a check on `SOCK_SEQPACKET`.
- **`OK` and `ERR` say which request they answer** (`re`), so asynchronous errors (`re` = 0) cannot be mistaken for a reply.
- **The reorder buffer does not delay a log with one open track**, and with several it waits only until each has a frame queued; the 1.5 s is a timeout, not a fixed delay as in the test recorder.
- **`SYNC` makes everything durable** (a padding commit), where ordinary commits may let a low-rate log lag (R6.8). `DURABLE` counts objects per track since `PUBLISH` and gives the last one's `pts`.
- **`writers` may be numeric uids**, besides user and group names.
- **A power-fail signal** (SIGUSR1/SIGPWR) is handled: it appends the frames still waiting to be merged, then `power_fail`.

Not built:

- **The udev rule and the systemd unit** are described (R11.1, R11.12) but not shipped.
- **Several members** (strapped cards) wait for [proposal 006](006-multi-card.md); `members` must have one entry.
- **Test 7** (the soak through the daemon): `scripts/soak.sh` still uses `cromo record`.

## Open questions

- **`cromod` readers**: playback opens the volume read-only beside the daemon. If that is too much privilege for a web server, a read API on a second socket (`/run/cromo/NAME.read.sock`) could serve frames instead.
