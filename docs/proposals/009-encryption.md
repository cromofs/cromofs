# 009: Encryption

Status: **proposed (v2, milestone M5)**. Spec references (SPEC §n) are to [SPEC.md](../../SPEC.md).

Not implemented. Video and audio frames are encrypted one frame at a time with AES-128-GCM, under a random key that changes at least once per segment. Each key is wrapped to the viewers' public keys with HPKE. The camera can seal frames but never open them: someone who steals the card or the whole camera can't read past recordings, and a compromised camera exposes only what it records from then on. No full-disk encryption: its key would have to live on the camera, so it protects only against card theft, and its XTS mode detects no tampering.

#### What is encrypted

| Encrypted | Readable |
|---|---|
| Frame payloads: `KEY`, `SEEK_P`, `OTHER` | Superblock, segment headers, summaries, record headers (timestamps, sizes, frame types), `INFO`, `DIR`, `PAD`, `WRAP` |

Everything the camera needs without a key stays readable: head finding, recovery, the segment index, seeking, ring reclaim, and serving frames with their timestamps for the application's container (`INFO` holds the codec configuration, e.g. for an MP4 header). What this reveals:
- recording times;
- frame sizes, so motion shows as bitrate spikes;
- resolution, codec and profile.

Padding frame sizes would hide activity at a bandwidth cost; it's left out of v2.

#### Format changes

- **Superblock.** A new `incompat` bit, `ENCRYPTED`, so v1 readers refuse the volume. Viewers' public keys are not stored on disk. They are recorder configuration, so adding or revoking a viewer writes nothing to the card.
- **`WRAP` record** (`ftype = 7`). It holds one data key, wrapped once for each viewer: an 8-byte key fingerprint, the 65-byte HPKE `enc`, and the 32-byte wrapped key (16 B key + 16 B tag). That's about 105 B per viewer.
  - It's written first in every segment, after `DIR` and before `INFO`.
  - It's written again as the first record after every resume (SPEC §7.2 step 5).
  - Each frame after a `WRAP` record uses its key, up to the next `WRAP`. The key is drawn fresh from the OS CSPRNG each time (`getrandom`, waiting until the generator is seeded at boot).
- **Encrypted frames.**
  - The unit of encryption is the access unit (AU), not the fragment. An AU split across segments (SPEC §3.4) uses the key in effect at its `FRAG_FIRST`.
  - The 16-byte tag follows the ciphertext, at the end of `FRAG_LAST`; `total_len` includes it.
  - `payload_crc` covers ciphertext, so recovery and scanning work without keys.
- **Nonce** (96 bits): the `rec_idx` of the AU's `FRAG_FIRST` record (u32), followed by zeros.

  It's unique per key because a key lives only between its `WRAP` record and the next one, within one segment and one writer session, and `rec_idx` only grows within a segment.

  The new `WRAP` after a resume is what makes this safe. Recovery resumes at the end of valid data in the head segment, so records lost in a crash are written again with the same `seg_seq` and `rec_idx` but different contents (SPEC §7.2). The nonce `(log_id, seg_seq, rec_idx)` considered earlier would repeat under the old key, which breaks GCM: it exposes both plaintexts and allows forged tags. The valid bytes that a resume writes again are identical ciphertext, so they don't count as reuse.
- **Associated data:**
  - from the volume and log: `vol_uuid`, `log_id`;
  - from the record header: `track_id`, `ftype`, `pts`, `dts_delta`, `t_key`, `total_len`, `CLOCK_DISCONT`.

  A frame can't be moved to another time, track or log, or have its type changed, without the tag failing. Fragment fields (`len`, `flags` other than `CLOCK_DISCONT`, chain CRCs) are excluded, since they differ between an AU's fragments.
- **HPKE** (RFC 9180): base mode, `DHKEM(P-256, HKDF-SHA256)`, `HKDF-SHA256`, `AES-128-GCM`. The HPKE `info` is `"cromofs-v2-wrap"`, then `vol_uuid`, `log_id`, `seg_seq` and the `WRAP` record's `rec_idx`. A wrapped key therefore opens only at its own place on the card.

  P-256 and AES-GCM were chosen because browsers implement them natively in WebCrypto (ECDH P-256, HKDF and AES-GCM in every engine). Camera SoCs with ARMv8 crypto instructions run AES-GCM at far more than the card's write rate.
- **Cost.** 16 B per frame: about 1.7 KB/s for two 30 fps video tracks plus AAC, or 0.1% at 16 Mb/s. Also one `WRAP` record (about 170 B for one viewer) and one ECDH per viewer per segment, every ~2 s at 16 Mb/s.

Audio stays in its own log with its own keys, so it is still stored once and mixed in at playback, whichever resolution is playing.

#### Not covered

- **Origin authenticity.** Anyone can encrypt to a public key. Someone with the card could replace segments with their own, correctly wrapped and tagged. If recordings must serve as evidence, the camera must also sign. One option is a device key in a secure element signing each summary over a hash of the segment's records; that stays a later extension.
- **Deletion and rollback.** Segments can be erased or old ones restored. The `seg_seq` gaps and `vol_uuid` show a reformat or a hole, but nothing proves completeness.

#### Playback

The camera never decrypts. It serves ciphertext, and the viewer decrypts:

1. **Clips.** The application's fMP4 packager emits the encrypted samples in `mdat`, with `trun` sample sizes equal to the plaintext size. Each fragment carries a box listing, for each sample:
   - which wrapped key it uses (the `WRAP` record's contents, sent once per key);
   - its nonce;
   - its tag.

   The box layout is to be decided; CENC's `senc`/`saiz`/`saio` structure is one candidate.
2. **Browser.**
   - WebCrypto unwraps each key with ECDH P-256 and HKDF, then decrypts each sample in place with AES-GCM (ciphertext plus tag).
   - JavaScript strips the box and appends the fragment to Media Source Extensions: Chrome, Edge, Firefox and Safari on macOS, and `ManagedMediaSource` on iOS 17.1+.
   - Seeking works at any RAP, because every frame decrypts on its own.

   Not CENC with EME: Clear Key isn't supported in Safari, and FairPlay or Widevine need licences and a licence server.
3. **Other transports** (Media over QUIC, WebRTC, through the reader API): frames pass through encrypted, with their nonce and key reference, and are decrypted at the viewer. Media over QUIC can carry them as end-to-end encrypted objects as they are. WebRTC uses its own frame encryption (SFrame, RFC 9605), so the camera would have to re-encrypt, unless a later revision makes the on-card format SFrame-compatible.

#### Keys

- **The private key lives with the viewers.** It's created on the user's phone at onboarding; the camera receives only the public key.
- **Local playback needs no cloud.** Apps keep the private key in secure storage, and browsers keep it as a non-extractable WebCrypto key in IndexedDB.
- **New devices** get the key once, by QR pairing with the phone or from a cloud backup encrypted under the user's passkey or password.
- **Several viewers:** the camera wraps each key to every one of them, or to a shared household key.
- **Rotation and revocation:** after the recipient list changes, new segments are wrapped to the new list, and old keys age out of the ring with their video. Revocation is complete once the ring has wrapped. Video recorded earlier, and copies already exported, stay readable to the old viewer.
