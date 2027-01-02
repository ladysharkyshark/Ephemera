# Multi-period DASH playback and GStreamer 1.28.9 findings (#13)

Investigation of early EOS, variable segment lengths, B-frames, live catch-up,
finalization, and callback gaps for mixed-codec progressive archives
(AV1 MKV prefix -> H.264 MPEG-TS live tail with AAC) on the pinned Nix shell
(GStreamer 1.28.9, FFmpeg 9.1).

Run the automated regression suite from the repository root:

```sh
nix develop --quiet --no-update-lock-file --command python3 -u experiments/dash_regression.py
```

## Root causes identified in GStreamer 1.28.9 (`adaptivedemux2` / `dashdemux2`)

Tracing `GST_DEBUG=dashmpdclient2:6,dashdemux2:5,adaptivedemux2:5` across
`experiments/dvr.py` and targeted MPD probes identified four distinct
behaviors behind the observed failures and stalls:

### 1. Multi-period `Period@duration` carryover (`gstmpdclient.c:1428`)

In `gst_mpd_client2_setup_media_presentation`, `period_duration` is retained
across `<Period>` loop iterations instead of being reset to
`GST_CLOCK_TIME_NONE`. When a dynamic MPD has two or more Periods and the open
final `<Period>` omits `duration`, GStreamer assigns it the preceding Period's
duration (whether Period 0 specified `duration="PT4.8S"` explicitly or omitted
it so GStreamer computed `Period[1].start - Period[0].start = 4.8s`):

```text
 - added Period 1 start=0:00:00.000000000 duration=0:00:04.800000000
 - added Period 2 start=0:00:04.800000000 duration=0:00:04.800000000
```

Consequence: Period 1 stops downloading after `Period[0].duration` (segment 5,
frame 237–239) and stalls until `type="static"` with `mediaPresentationDuration`
arrives. This caused the 521–680 ms stalls at frame 237/238 in 15-segment runs
and a **15,139.8 ms stall** in the 30-segment catch-up run when `--bound` was
omitted.

Note: Single-period dynamic MPDs (`Period 0` only, as in #43) have no preceding
Period, so omitting `Period@duration` works cleanly there. Multi-period dynamic
MPDs **cannot** omit `Period@duration` on Period ≥ 1 in GStreamer 1.28.9.

### 2. `SegmentTimeline` with `S@t == 0` underflows `guint64` (`gstmpdclient.c:1045->809`)

When Period 1 (`start="PT4.8S"`) uses `<SegmentTimeline>` with `S@t="0"` (or
`t` omitted, as FFmpeg emits), `gst_mpd_client2_setup_representation` skips
adding `period_start` and records `ts = 0:00:00.000000000` instead of
`0:00:04.800000000`.

When playback enters Period 1:

- `gstdashdemux` computes `stream_time = ts - period_start = -4.80s`.
- On finishing segment 1 (`1-0-1.m4s`, frames 120–143), `advance_fragment`
  wraps unsigned `guint64` arithmetic to `5124095:34:29.869551616`
  (`2^64 - 3.84s`).
- `gst_adaptive_demux2_stream_in_live_seek_range` compares that wrapped value
  against `live_seek_range_end` (`+12.8s`), sees it is past the live range, and
  because `segment.rate == 1.5 != 1.0`, marks the stream permanently EOS
  (`Stream is EOS. Stopping.`).

This is why every dynamic `SegmentTimeline` run with `initial=8` and `rate=1.5`
(both AV1->H.264 and H.264->H.264 controls) ended at **144 of 360 frames**.
Static MPDs bypass `in_live_seek_range`; `rate=1.0` waits for manifest updates
instead of stopping permanently.

### 3. `SegmentTimeline` with `S@t > 0` corrupts `segment_repeat_index` on `Period@start > 0` (`gstmpdclient.c:1696`)

Setting `S@t = presentationTimeOffset > 0` (e.g. `10_000_000`, matching
`crates/daemon/src/playback/dash.rs`) fixes `Added new segment` timestamps
(`ts = 4.80s, 5.52s, ...`), **but exposes a third bug** whenever
`Period@start > 0`:

During live-edge setup and every 0.5 s manifest refresh,
`gst_mpd_client2_stream_seek` computes a non-zero `segment_repeat_index`
(`floor((target - (chunk->ts - period_start)) / dur)`) even when `repeat == 0`:

- With `<SegmentTemplate media="1-0-$Number$.m4s">`: adds `repeat_index` to
  `$Number$`, requesting non-existent `1-0-7.m4s` (404) instead of `1-0-2.m4s`.
- With `<SegmentTemplate media="1-0-$Time$.m4s">`: adds `period_start` to
  `$Time$`, requesting `1-0-15520000.m4s` instead of `1-0-10720000.m4s`.
- With `<SegmentList>` + `<SegmentURL>`: loads the right URL (`1-0-2.m4s`), but
  adds `repeat_index * dur` to `Actual position` (`0.72 + 3 * 1.44 = 5.04s` on
  video, `0.725333 + 3 * 1.429333 = 5.013332s` on audio), which
  `prepare_streams` adds to `period_start` again (`9.81s`), pushing the stream
  into the future and stalling until finalization.

When `Period@start == 0` (single-period MPD, or Period 0 of a multi-period
MPD), `period_start == 0` so all three bugs vanish and `<SegmentTimeline>`
handles arbitrary variable segment lengths cleanly.

### 4. Buffering watermarks and away-from-switch callback gaps

- With GStreamer 1.28.9's default `dashdemux2` watermarks (`low=10s`,
  `high=30s`, `max=30s`), honoring `GST_MESSAGE_BUFFERING` (as `curiosa-video`
  and real players do) caused a **7,185.3 ms stall** immediately after the
  1.5× -> 1× catch-up seek at `lag = 4s` (because `low-watermark-time` was
  10 s), and `high-watermark-time = 30s` prefetches straight into the live edge
  during 1.5× playback (#43).
- Bounding `dashdemux2` watermarks (`(1s, 1s, 1s)`, `(1s, 2s, 2s)`, or
  `(0.5s, 2s, 2s)`) eliminated **all** outliers > 55 ms on native Linux
  (maximum video callback gap 40.5–40.9 ms at 25 fps, 26.8–27.0 ms across the
  AV1->H.264 switch at 1.5×, zero buffering pauses during steady-state
  playback).
- The 183.1 ms gap previously recorded at frame 565 in `experiments/catch-up-results.txt`
  occurred under PRoot in the cloud host (and 110–165 ms gaps on Debian
  occurred away from the switch with default 30 s watermarks); native NixOS
  runs of the exact same `experiments/dvr.py --duration --bound --catch-up --remux --trace`
  command measured **41.0 ms** max video gap and **26.8 ms** near the switch.

## Measured results (GStreamer 1.28.9, FFmpeg 9.1, native x86-64 Linux)

| Scenario | Strategy / Flags | Frames | Exact | Max video gap | Switch gap | Early 404 | Result |
| --- | --- | ---: | :---: | ---: | ---: | ---: | --- |
| `dvr.py` baseline catch-up remux | `--duration --bound --catch-up --remux` | 720/720 | Yes | 41.0 ms @642 | 26.8 ms | 0 | Pass |
| `dvr.py` catch-up, no `--bound` | `--duration --catch-up --remux` | 722/720 | No | 15,139.8 ms @237 | 26.7 ms | 0 | Fail (Period carryover) |
| `dvr.py` `SegmentTimeline`, 1.5× | default (AV1->H.264) | 144/360 | No | 27.5 ms | 26.8 ms | 0 | Fail (`guint64` underflow) |
| `dvr.py` `SegmentTimeline`, control | `--control` (H.264->H.264) | 144/360 | No | 33.6 ms | 28.6 ms | 0 | Fail (`guint64` underflow) |
| `dvr.py` `SegmentTimeline`, 1.0× | `--rate 1.0` (AV1->H.264) | 360/360 | Yes | 40.7 ms @75 | 40.1 ms | 0 | Pass (waits on refresh) |
| `dvr.py` duration control, bound | `--duration --bound --control` | 360/360 | Yes | 29.8 ms @54 | 27.7 ms | 0 | Pass |
| `dvr.py` duration control, no bound | `--duration --control` | 360/360 | Yes | 631.0 ms @237 | 27.1 ms | 0 | Stall (Period carryover) |
| Single-period wild varGOP (0.48–1.92 s) | `Period 0` `SegmentTimeline`, `bf=2`, omit dur, wm=1s, catch-up | 552/552 | Yes | 40.9 ms @520 | n/a | 0 | Pass |
| Multi-period AV1(MKV)->H.264(TS) wild varGOP | `P0=SegTL`, `P1=dur(1.10s)` + `bound`, `bf=2`, wm=1s, catch-up | 672/672 | Yes | 40.8 ms @556 | 26.8 ms | 0 | Pass |
| Multi-period AV1(MKV)->H.264(TS) jitter (0.88–1.04 s) | `P0=SegTL`, `P1=dur(0.96s)` + `bound`, `bf=2`, wm=1s, catch-up | 600/600 | Yes | 40.9 ms @512 | 27.0 ms | 0 | Pass |
| Multi-period AV1->H.264 + `BUFFERING` pause/resume | `wm=(1,1,1)` / `(1,2,2)` / `(0.5,2,2)`, `bf=2`, catch-up | 720/720 | Yes | 40.5–40.8 ms | 26.8–26.9 ms | 0 | Pass (0 outliers > 55 ms) |
| Multi-period AV1->H.264 + `BUFFERING` default wm | `wm=(10,30,30)`, `bf=2`, catch-up | 720/720 | Yes | 7,185.3 ms @281 | 26.8 ms | 0 | Stall (10 s low watermark) |
| Multi-period AV1->H.264 + mid-Period-1 seek back | `wm=(0.5,2,2)`, `honor_buf=True`, seek 12 s -> 10 s | 771/720 | n/a | 40.3 ms @319 | 26.8 ms | 0 | Pass (0 outliers) |
| Multi-period systematic drift (0.96 s -> 1.92 s) | `P1=dur(0.96s)` (too small) | 630/696 | No | 41.0 ms | 26.9 ms | 8 | Fail (404 on static end) |
| Multi-period systematic drift (0.96 s -> 1.92 s) | `P1=dur(1.44s)` (too large) | 696/696 | Yes | 827.1 ms @289 | 26.8 ms | 0 | Stall (avail wait) |
| FFmpeg 9.1 interop (`ffmpeg -i static.mpd -f null -`) | Single-period & `SegmentList` static `SegmentTimeline` (rebased `tfdt`) | all | Yes | n/a | n/a | 0 | Pass (rc=0, 0 warnings) |
| FFmpeg 9.1 dynamic interop (`-t 3`) | Multi-period dynamic AV1->H.264 with changing `Period@duration` | live | Yes | n/a | n/a | 0 | Pass (rc=0, 0 warnings) |
| `mpv` static & dynamic interop (`--vo=null --ao=null`) | Multi-period AV1->H.264 with changing `Period@duration` | all / 3 s | Yes | n/a | n/a | 0 | Pass (rc=0, A-V 0.000) |

## Recommended compatible DASH strategy (for #18 and daemon `dash.rs`)

Because all three `SegmentTimeline` / carryover bugs in GStreamer 1.28.9 are
gated on `Period@start > 0` or `periods.len() > 1`, the strategy splits cleanly
by Period count:

1. **Single-period dynamic MPD (`periods.len() == 1`, `Period@start = PT0S`)**:
   - Omit `Period@duration` while `type="dynamic"` (preserves the #43 fix).
   - Use `<SegmentTemplate duration="D">` when segments are constant-length and
     complete, or `<SegmentTemplate><SegmentTimeline>` (with `S@t = offset > 0`
     and `presentationTimeOffset = offset` matching rebased `tfdt`) for
     arbitrary variable segment lengths or shorter/offset audio tracks.
   - Verified cleanly across wild variable GOPs (0.48–1.92 s), B-frames
     (`-bf 2`), 1.5× catch-up, return to 1×, and live-to-static finalization.

2. **Multi-period dynamic MPD (`periods.len() >= 2`, e.g., AV1 archive Period 0 -> H.264 live tail Period 1)**:
   - **Period 0 (`start="PT0S"`, sealed AV1 archive)**: Explicit `duration`
     attribute. May use `<SegmentTimeline>` (safe because `start == 0`) or
     constant `duration` template. Rebase `tfdt` to `time_origin` with matching
     `presentationTimeOffset`.
   - **Open live Period `k >= 1` (`start > 0`, growing H.264/HEVC tail)**:
     - **Do NOT emit `<SegmentTimeline>` on `Period k >= 1` for GStreamer 1.28.9**
       (triggers either the `S@t == 0` underflow EOS or the `S@t > 0`
       `segment_repeat_index` URL/timestamp corruption).
     - Use constant-cadence `<SegmentTemplate duration="D">` with rebased
       `tfdt`/`mfhd` and `presentationTimeOffset`. Minor GOP jitter around `D`
       (e.g., ±10% or zero-mean variance) plays continuously with zero dropped
       frames because ISOBMFF `tfdt`/`trun` provide exact sample timestamps.
       Note: an accurate seek landing inside a nominal-vs-actual jitter window
       `[k*D, actual_end[k])` maps via `floor((T - period_start) / D) + 1` to
       segment `k + 1` and can skip the 1–2 jitter frames at the seek point
       (reproduced at frame 288 / 11.52 s when segment 7 ran 1.00 s vs nominal
       0.96 s); constant-length segments and single-period `SegmentTimeline`
       have exact frame-accurate seeks with zero skipped frames.
     - **Explicitly set `Period@duration`** on Period `k >= 1` to the committed
       nominal duration (`n_avail * D`) on each MPD refresh so GStreamer does
       not inherit Period `k-1`'s duration and stall.
     - **Systematic cadence changes** (e.g., source shifts permanently from 1 s
       to 2 s segments): start a new `<Period>` at the cadence change with its
       new constant `duration="D2"`, sealing the prior Period's `duration` to
       its actual committed length, so cumulative drift never causes 404s or
       availability waits.
   - **Client buffering & catch-up (`crates/desktop/src/buffering.rs` + `clock.rs`)**:
     - Keep `dashdemux2` watermarks bounded (`low=1s, high=1s..2s, max=1s..2s`)
       and return to 1× at `lag <= 4s` so accelerated playback never prefetches
       into the open `Period@duration` or `live_seek_range_end`.
     - Clamp `availabilityStartTime` so upstream bursts never push committed
       media ahead of wall time, and use `suggestedPresentationDelay="PT1S"`.
   - **Finalization (`type="static"`)**:
     - Set `mediaPresentationDuration` to exact total duration and seal each
       Period's `duration` to its exact committed media duration.

### Action item for `crates/daemon/src/playback/dash.rs` in #18

`crates/daemon/src/playback/dash.rs` currently works for single-period source
DVR (#8/#43), but before #18 enables multi-period dynamic MPDs (AV1 prefix +
live H.264 tail, or multi-period live discontinuities), `dash.rs` will need to:

1. Emit explicit committed `duration` on the open last `<Period>` when
   `periods.len() > 1` (while continuing to omit it when `periods.len() == 1`).
2. Avoid `<SegmentTimeline>` on dynamic `Period k >= 1` when targeting
   GStreamer 1.28.9 — use `<SegmentTemplate duration="D">` (splitting a new
   Period if cadence shifts systematically) until GStreamer fixes
   `gstmpdclient.c` (`period_duration` reset + `SegmentTimeline` `period_start`
   / `segment_repeat_index` handling).
