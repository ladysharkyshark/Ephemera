# Kick live-to-VOD availability and matching (#21)

**2027-01-02 · Empirical findings and matching specification.**
This document records how Kick exposes live, VOD, chat, subtitle, and audio
windows in practice, and defines the content-matching confidence and refusal
criteria for [backfill and repair (#22)](https://github.com/ladysharkyshark/Ephemera/issues/22).
No runtime features are added here; see [PLAN.md](../PLAN.md) and
[Kick discovery](kick.md).

## 1. VOD discovery and availability states

All observations were collected on 2027-01-02 UTC against signed-out public
Kick broadcasts using `curl`, `ffprobe` 9.1, `ffmpeg` 9.1, Python 3.14.11,
and a disposable headless Firefox profile in `nix develop .#kick`.

### Endpoints

| Endpoint | Behavior observed |
| --- | --- |
| `GET https://kick.com/api/v2/channels/{slug}` | Exposes `vod_enabled` (boolean). Unreliable alone: returned `true` on all 247 sampled channels (199 live + 48 mixed), including channels with zero listed VODs and a live broadcast whose VOD returned HTTP 404. |
| `GET https://kick.com/api/v2/channels/{slug}/info` | Supplies `id` (channel ID), `chatroom.id`, `livestream.vod_id` (broadcast UUID), `livestream.start_time` (UTC), and `playback_url` (live HLS master on `*.live-video.net`). |
| `GET https://web.kick.com/api/v1/channels/{channel_id}/videos` | Lists live and past broadcasts by UUID (`id`, `is_live`, `status`, `start_time`, `end_time`, `duration`, `original_expires_at`, `caption_language_codes`). Always returned `"recording_url": ""` even for completed public VODs. |
| `GET https://web.kick.com/api/v1/channels/{channel_id}/videos/{vod_id}` | Single-video endpoint. Populates `recording_url` on `https://stream.kick.com/.../ivs/v1/.../media/hls/master.m3u8` without query tokens or login, even while `is_live: true`. Returns HTTP 404 `{"data":{"type":"VIDEO_NOT_FOUND"}}` when absent. |
| `POST https://web.kick.com/api/v1/stream/{vod_id}/playback` | Browser-only playback bootstrap requiring player/session metadata; unnecessary for guest VOD retrieval because `recording_url` from the single-video endpoint is directly fetchable. |
| `GET https://web.kick.com/api/v1/chat/{channel_id}/history` | Historical chat endpoint (public, no login). Supports `?start_time=<ISO-8601 UTC>` (5-second forward window, capped at 25 messages) and `?cursor=<unix_us>` (contiguous backwards 25-message pagination). |

### Observed VOD states

Across 341 live channels polled via `GET /api/v1/channels/{id}/videos/{vod_id}`
plus targeted scans of newly started and offline channels:

1. **VOD enabled (available while live)** — 340 of 341 live channels returned
   HTTP 200 with `status: "public"`, `is_live: true`, `duration: 0`,
   `original_expires_at` set 30 days after `start_time`, and a fetchable
   `stream.kick.com` master playlist (HTTP 200 without cookies).
2. **VOD delayed (startup & ongoing batching lag)** —
   - Newly started streams had `single_vid` HTTP 200 and master HTTP 200 by
     3 s after `start_time`, with 1 VOD segment by 12 s and 3–4 segments by
     26–29 s.
   - Ongoing live VOD playlists update in **~30-second batches** (adding 3
     ten-second segments at once on a 1080p60 test broadcast), causing the VOD
     tail to lag **10–36 seconds** behind the live playlist edge.
   - **Critical quirk**: AWS IVS writes `#EXT-X-ENDLIST` into the VOD media
     playlist on every snapshot **even while `is_live: true`**. Backfill and
     repair must treat `#EXT-X-ENDLIST` on a live VOD as a snapshot boundary
     and re-poll while the broadcast remains live.
3. **VOD absent / restricted** —
   - One live broadcast (age 264 s, `vod_enabled: true`, 21 past videos)
     returned HTTP 404 (`VIDEO_NOT_FOUND`) on the single-video endpoint and
     was absent from `/videos`. Eight sampled offline channels had zero listed
     videos despite `vod_enabled: true`.
   - Kick's frontend also defines `status` values `"private"`, `"sub_only"`,
     and `"subscriber_only"` in addition to `"public"`. Any non-200 status,
     missing `recording_url`, or inaccessible master must be treated as VOD
     absent/unavailable without failing live capture.

## 2. Video, audio, subtitle, and chat windows

| Surface | Live window | VOD / historical window |
| --- | --- | --- |
| **Video** | Sliding window (~28 s, 14 × 2.0 s or 4.17 s MPEG-TS segments) on `*.live-video.net`, no `ENDLIST`. Up to 1080p60 H.264. | Full broadcast from start on `stream.kick.com`, retained ~30 days (`original_expires_at`). Segments are 10.0 s (5 × 2.0 s), 12.5 s (3 × 4.17 s), or variable 10.1–13.2 s depending on encoder GOPs. Every segment carries `#EXT-X-PROGRAM-DATE-TIME`. |
| **Audio** | Single muxed stereo AAC track (44.1 or 48 kHz) inside video TS segments. Zero `TYPE=AUDIO` declarations observed on live masters. | Same single muxed stereo AAC track. Across 39 VOD playlists from 25 channels, **zero** separate alternate-language or separate-mix audio renditions were observed. Seven VOD masters declared `GROUP-ID="audio_only"` (`VIDEO="audio_only"`): PCM analysis against the video-muxed AAC showed `Pearson r = 0.9883` at 0.00 ms lag with half the packet size (~180 B vs ~349 B) — a lower-bitrate duplicate re-encode, **not** an alternate mix. |
| **Subtitles** | Not exposed on live masters. | Many VOD masters declare up to 10 `#EXT-X-MEDIA:TYPE=SUBTITLES` WebVTT playlists (`de, en, es, fr, ja, pl, pt, th, zh`), using `#EXT-X-PLAYLIST-TYPE:EVENT` + `#EXT-X-ENDLIST` and `X-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:...`. |
| **Timed ID3** | Embedded data stream (`timed_id3`, 1 packet per live segment). | Preserved bit-for-bit (`4/4` SHA-256 identical on Channel B). Carries IVS `segmentmetadata` (`index-XXXXXXXXXX.ts`, `ingest_r` ms timestamp, `stream_offset`, loudness). Useful as a secondary hint, never sufficient without media matching. |
| **Chat** | Live Centrifugo WebSocket (`chatrooms.{chatroom_id}.v2`). | `GET /api/v1/chat/{channel_id}/history` works publicly for both active-stream backfill and archived broadcasts at least **180 days** old (outliving 30-day VOD retention). On a high-traffic channel (~12.5 msg/s), `?start_time=` caps at 25 messages per 5 s window (losing overflow messages), whereas `?cursor=<unix_us>` walks backwards in contiguous 25-message pages with zero gaps (`25/25` new per page). History returns messages and replies only; moderation deletions are not replayed as separate events. |

## 3. Empirical live-vs-VOD media behavior

### Same-rendition bit-for-bit parity

Capturing overlapping live and VOD 1080p60 segments on two distinct live Kick
broadcasts showed that IVS repacks live segments into longer VOD segments
**without re-encoding**:

| Broadcast | Live segments | VOD segments | Video packet match (PTS + SHA-256) | Audio packet match (PTS + SHA-256) | PTS delta |
| --- | --- | --- | --- | --- | --- |
| Channel A (1080p60, 44.1 kHz AAC) | 12 × 2.0 s | 4 × 10.0 s | **1,440 / 1,440 (100%)** | **1,033 / 1,033 (100%)** | `0` |
| Channel B (1080p60, 48 kHz AAC) | 4 × 4.17 s | 2 × 12.5 s | **1,000 / 1,000 (100%)** | **782 / 782 (100%)** | `0` |

Decoded 16×9 area-averaged luma on Channel A matched `120/120` frames with
`MAD = 0.0000`. Raw `.ts` files differ only because VOD concatenates 3–5 live
segments per `.ts` file; `EXT-X-PROGRAM-DATE-TIME` aligned to the exact
millisecond (`.316Z` on Channel A).

### Cross-rendition comparison (degraded live -> HD VOD repair)

Comparing the same 10-second VOD interval across renditions on Channel A:

| Comparison | Video SHA-256 match | Audio SHA-256 match | Audio PCM `Pearson r` | 16×9 luma MAD (0..255) |
| --- | --- | --- | --- | --- |
| 1080p60 vs 720p60 | `0 / 600` | `430 / 431` (99.8%) | — | **2.426** (reversed control: 25.556) |
| 1080p60 vs 480p30 | `0 / 600` | `405 / 431` (94.0%) | **1.000000** | **3.843** (2:1 frame subsampling) |

### Why elapsed time alone is unsafe on Kick

1. **Interruptions and PTS resets (`#EXT-X-DISCONTINUITY`)** — Two of 39
   inspected VODs contained `#EXT-X-DISCONTINUITY` + `#EXT-X-TWITCH-DISCONTINUITY`
   pairs. At each outage, the preceding segment was truncated (`6.234 s`,
   `2.701 s`), a segment number was skipped (`6395.ts -> 6397.ts`,
   `2.ts -> 4.ts`), `EXT-X-PROGRAM-DATE-TIME` jumped by the outage duration
   (`+27.028 s`, `+8.171 s`), and the 90 kHz MPEG-TS PTS epoch **reset
   backwards** (`5,766,332,940 -> 5,763,060`; `8,732,970 -> 6,647,940`).
   Elapsed media duration (`sum(EXTINF)`) permanently diverges from wall time
   across any interruption, and raw PTS deltas break across discontinuities.
2. **SCTE-35 midroll cues (`IVS1:midroll`)** — Five of 39 VODs contained
   periodic (every 30 min) `#EXT-X-DATERANGE` tags with `SCTE35-OUT` /
   `SCTE35-IN` payloads encoding `IVS1:midroll` (`PLANNED-DURATION=30.000`).
   Probing segments before, inside, and after the cue confirmed **continuous
   90 kHz PTS and normal broadcast audio/video throughout** (client-side ad
   splice markers, not burned-in ads). However, the cues split adjacent VOD
   segments (e.g., `4.167 s` before `SCTE35-OUT`, `8.333 s` before `SCTE35-IN`),
   invalidating fixed-index segment arithmetic.
3. **Live-to-offline transition and finalization tail** — Passively polling
   54 long-running live public broadcasts caught a natural live-to-offline
   transition (Channel C, 412 segments / 4,291.25 s of media):
   - The first VOD segment's `EXT-X-PROGRAM-DATE-TIME` preceded
     `start_time` by **2.378 s** (`00:03:02.622Z` vs `00:03:05Z`), reinforcing
     that `platform_start_utc_us` and earliest video PDT must stay separate.
   - The last VOD segment ended **95.127 s** before `end_time`
     (`01:14:33.873Z` vs `01:16:09Z`), matching the consistent 90–96 s
     `end_time - start_time` excess observed across completed VODs (IVS's
     stream-end grace timeout so short disconnects stay in one broadcast).
   - At the exact poll where `/api/v2/channels/{slug}/info` flipped
     `livestream` to `null`, `GET /api/v1/channels/{cid}/videos/{vod_id}` had
     **already** transitioned seamlessly with zero 404 window: HTTP 200,
     `is_live: false`, `duration: 4292`, `end_time` populated, and the
     **exact same `recording_url`** on `stream.kick.com` remaining valid and
     unchanged across polls at `+0.0 s`, `+10.6 s`, `+21.4 s`, and `+38.4 s`
     (412 segments / 4,291.25 s stable throughout).
   - Practically for #22: once Kick reports `livestream: null`, a single final
     VOD check against the same `recording_url` (confirming `is_live: false`)
     can immediately collect any remaining tail segments without waiting for a
     separate post-processing job or URL swap.

## 4. Matching confidence and refusal criteria

Backfill and repair (#22) must evaluate **identity, timing, video, and audio
independently** before replacing or stitching any VOD footage.

### Hard pre-check refusals

Refuse the VOD candidate immediately if any of the following fail:

- `video.id != broadcast_id` or `video.channel.id != channel_id`.
- Single-video HTTP status != 200, `recording_url` empty, or host is not HTTPS
  on `stream.kick.com` (excluding loopback test fixtures).
- `status` is neither `"public"` nor an authorized viewer-accessible state.
- Candidate window cannot be localized via `EXT-X-PROGRAM-DATE-TIME` within a
  bounded search window around the target live anchor (never index by naive
  elapsed `sum(EXTINF)` across discontinuities).

### Video matching tiers

Anchor on ≥ 2–4 s of verified live video immediately **before** and (for
in-stream gap/degradation repair) immediately **after** the target interval:

1. **`VIDEO_EXACT` (highest confidence)** — ≥ 95% of live compressed video
   packet SHA-256 hashes match in the VOD candidate window with consistent
   packet order and constant per-epoch PTS delta. Compute span using
   **cumulative decoded/packet media duration**, not raw `PTS_end - PTS_start`,
   so a PTS reset or inserted ad epoch cannot disguise a duration shift.
2. **`VIDEO_VISUAL` (for degraded quality repair / re-encodes)** — Downsample
   both streams to 16×9 area-averaged grayscale luma at a common rate (e.g.
   5 fps). Accept only when:
   - Anchor spatial standard deviation ≥ `5.0` (refuse static/solid-color
     screens as `VIDEO_REFUSE_STATIC` unless `VIDEO_EXACT` succeeds);
   - Best-offset mean absolute difference `MAD <= 8.0 / 255`;
   - Uniqueness margin against the best non-adjacent offset (`|Δt| >= 0.5 s`):
     `second_MAD - best_MAD >= 4.0` or `second_MAD >= max(best_MAD, 0.5) * 1.5`.
3. **Boundary span check (edits and server-side ads)** — When repairing a gap
   or degraded span between leading and trailing live anchors, require
   `|vod_anchor_span - live_anchor_span| <= 0.15 s`. Any larger discrepancy
   (trimmed edit or server-side spliced advertisement) is refused as
   `edit_or_ad_span_mismatch`.

### Audio matching tiers (independent of video)

Never silently replace live audio with muted or altered VOD audio:

1. **`AUDIO_EXACT`** — ≥ 90% of interior live AAC packet SHA-256 hashes match
   at the video-aligned interval -> safe to use VOD audio (`ACCEPT_AV`).
2. **`AUDIO_PCM_MATCH`** — Decode both to 16 kHz mono PCM at the video-aligned
   offset (±80 ms lag search for codec priming). Accept only if both have
   signal (`RMS >= 100`) and normalized cross-correlation `Pearson r >= 0.85`
   -> `ACCEPT_AV`.
3. **`AUDIO_MUTED`** — Live audio has signal (`RMS >= 100`) while VOD audio is
   silent (`RMS < 50` or `< 0.1 × RMS_live`) -> **refuse VOD audio**
   (`ACCEPT_VIDEO_ONLY_KEEP_LIVE_AUDIO` if live audio exists; keep live audio
   intact).
4. **`AUDIO_REPLACED`** — Both have signal (`RMS >= 100`) but `Pearson r < 0.85`
   -> **refuse silent replacement** (`ACCEPT_VIDEO_ONLY_KEEP_LIVE_AUDIO`; retain
   live audio and only attach VOD audio separately if explicitly recorded as an
   alternate track).
5. **`AUDIO_AMBIGUOUS_SILENT`** — Both live and VOD anchors are silent without
   exact AAC packet matches -> prefer preserving original live audio.

## 5. Reproducible offline verification

Sanitized API/playlist fixtures live in
[experiments/fixtures/kick_vod.json](../experiments/fixtures/kick_vod.json)
and the offline matcher + 9-scenario FFmpeg test suite live in
[experiments/kick_vod_match.py](../experiments/kick_vod_match.py). They cover:

- VOD enabled, delayed (batching lag + live `ENDLIST`), absent (404 despite
  `vod_enabled: true`), discontinuity with 27 s PDT jump, and `SCTE35` midroll
  with `audio_only` duplicate filtering.
- Synthetic FFmpeg matching cases: exact match, PTS reset after discontinuity,
  degraded live -> HD VOD repair, SCTE-35 split boundaries, server-side ad
  splice (refused), muted VOD audio (video-only / keep live audio), replaced
  VOD audio (video-only / keep live audio), trimmed VOD edit (refused),
  unrelated VOD (refused), and static black visual-only guard (refused).

```sh
nix develop --quiet --no-update-lock-file .#kick --command \
  python3 experiments/kick_vod_match.py experiments/fixtures/kick_vod.json --self-test
nix develop --quiet --no-update-lock-file .#kick --command \
  ruff check experiments/kick_vod_match.py
```
