# Kick DVR hardware check (#12)

**2027-01-01 · Verified live catch-up, restart, and static replay.**
PR #42 merged at `531706e` and closed #11. Read [PLAN.md](../PLAN.md) and the
[acceptance criteria](https://github.com/ladysharkyshark/Ephemera/issues/12).
[Source playback fault #43](https://github.com/ladysharkyshark/Ephemera/issues/43)
was reproduced offline, fixed, covered by an automated growing single-codec
regression, and re-verified on real hardware below.

## Environment

- **Server**: x86-64 NixOS 26.05 running the release `ephemerad` binary with
  FFmpeg 9.1 and SQLite 3.54.1 on a private loopback port forwarded over SSH.
- **Desktop**: Framework 16 (Radeon 780M), Linux 7.3.11-arch1-2, Wayland,
  niri 26.04, 165 Hz panel, release `ephemera-desktop` (`hardware-check`
  feature) using Curiosa `e5193c9`, GStreamer 1.28.9, patched `waylandsink`,
  software `avdec_h264` (selected independently of GPU rendering),
  `scaletempo`, and `pulsesink`.

## Fault #43 root cause and fix

An offline `dashdemux2:6,adaptivedemux2:6` trace of a growing two-second
single-codec source reproduced the exact premature `Ended` sequence observed
at `531706e`:

1. GStreamer 1.28.9 `dashdemux2` defaults `high-watermark-time` and
   `max-buffering-time` to 30 seconds of running time (45 s of media at 1.5×,
   60 s at 2×). Immediately after a 1.5× rewind, the downloader prefetched
   segments all the way to the live edge while playback was still 12+ seconds
   behind.
2. In `gstadaptivedemux-stream.c`, once a non-1× stream's downloader reaches
   either the open `<Period duration>` or `live_seek_range_end`
   (`now - availabilityStartTime - suggestedPresentationDelay`), it treats the
   stream as permanent EOS (`Stream is EOS. Stopping`) instead of waiting for
   manifest updates as it does at 1×.
3. On a real Kick stream, two-second fragments can also arrive in bursts,
   letting committed duration move ahead of `now - availabilityStartTime` and
   pushing the live-hold lag slightly past 8 s.

Fix applied and covered by the `EPHEMERA_DVR_CATCH_UP=1` Wayland desktop
regression in `tests/check.sh` and unit tests in `crates/daemon/src/playback/tests.rs`:

- Omit `duration` on the open growing `<Period>` in dynamic MPDs, lower
  `suggestedPresentationDelay` to 1 s, and clamp `availabilityStartTime` so it
  never lags behind committed media during upstream bursts.
- Bound `dashdemux2` `low-watermark-time`, `high-watermark-time`, and
  `max-buffering-time` to 1 s in `crates/desktop/src/buffering.rs`.
- Raise live-hold hysteresis in `crates/desktop/src/clock.rs` from 8 s to 10 s
  so two-segment bursts do not bounce playback out of 1× live mode.

## Live catch-up and return to 1× (post-fix)

The release daemon recorded a public, signed-out 1080p60 Kick broadcast
(H.264, 1920×1080, 60 fps, muxed stereo AAC at 48 kHz, live chat) on the NixOS
server with the desktop closed. The daemon was restarted mid-stream onto the
updated binary and resumed live capture with zero video/audio gaps and zero
degraded fragments.

The visible Framework run joined over the SSH forward with sound enabled. The
operator reported smooth, functional playback.

| Elapsed in visible run | Observation |
| --- | --- |
| 2.16–6.01 s | Playing live at 1× with 40 chat lines. 233 rendered video frames, 0 dropped. |
| 6.06–7.36 s | Selected 1.5× and rewound 12 s (~0.95 s in Buffering). |
| 7.41–36.11 s | Continuous 1.5× catch-up across live arrivals (~43 s of 1080p60 media). 2,564 rendered, 4 dropped (0.16%), 0 stalls, 0 `Ended`, 40 chat lines. |
| 36.17–36.76 s | Automatically switched to 1× at `behind = 3.96 s` (~0.15 s in Buffering). |
| 36.76–46.21 s | Held steady at 1× live for 9.45 s across ~5 live segment arrivals. 562 rendered, 1 dropped, 40 chat lines. |
| 46.26–51.26 s | Second 12 s rewind automatically resumed at preserved preferred 1.5×. 282 rendered, 1 dropped, 40 chat lines. |

Across all 1,023 sampled ticks: zero `Ended` events, zero session reopens, and
audio-minus-video sink position drift had **median 9 µs (min 0 µs, max 100 µs)**.
Note that these are sampled GstBaseSink counters (reset on seeks) and do not
count physical panel refreshes.

## Restart

In earlier private desktop runs on the same hardware, SIGTERM interrupted live
playback. With a fixed loopback port, Retry kept the same broadcast, resumed
at 2,136,568,512 µs from a saved 2,136,553,750 µs (14.8 ms later) after ~7 s
of loading/buffering, showed 40 chat lines, and advanced 7 s with 425 rendered
video frames and zero drops. The recovered daemon continued recording with
zero reported media gaps.

## Static replay and completion note

Disabling the subscription stopped capture cleanly (`growing: false`, 374 s
recorded, zero gaps). Visible replay from the beginning on the Framework ran
at 1× for 8 s and 1.5× for 6 s with synchronized chat, zero `Ended` events,
459 rendered / 2 dropped frames in the 1.5× interval, and audio-video drift
**median 9 µs (max 51 µs)**.

Because the subscription was disabled rather than waiting hours for the live
channel to go offline, `GET /storage` reported `protection: "unfinished"` and
`completed_utc_us: null` as expected. The live-to-offline `completed_bytes`
transition is covered by the offline `tests/desktop.py` suite.

## Earlier baseline (`531706e`, before #43 fix)

Before the #43 fix, a 45 s visible run on the same hardware hit premature
`Ended` twice at 1.5× (at 25.70 s with 16 s available and 42.07 s with 12 s
available), with 5.64 s of reported position divergence before the first
`Ended` and no return to 1× before the test limit.
