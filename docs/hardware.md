# Kick DVR hardware check and handoff (#12)

**2027-01-01 · In progress.** PR #42 merged at `531706e` and closed #11.
The workspace check on master passed. Continue on
`issue-12-hardware-validation`. Read [PLAN.md](../PLAN.md) and the
[acceptance criteria](https://github.com/ladysharkyshark/Ephemera/issues/12).
Keep #12 open until the live return and completed replay have been verified.
[Source playback fault #43](https://github.com/ladysharkyshark/Ephemera/issues/43)
tracks the early stops observed here.

## What ran

The release daemon from `531706e` recorded a public, signed-out Kick
stream on an x86-64 NixOS 26.05 server while the desktop was closed.
The Framework connected later over a loopback SSH forward. The server
ran FFmpeg 9.1, SQLite 3.54.1 and the original source capture path. Kick
provided H.264 at 1920×1080, 60 fps, with stereo AAC at 44.1 kHz.
The capture status showed no missing media or degraded fragments.

The visible run used a Framework 16 with a Radeon 780M, Linux
7.3.11-arch1-2, Wayland, niri 26.04 and a 165 Hz panel. The release
Iced client used Curiosa `e5193c9`, GStreamer 1.28.9, its patched
`waylandsink`, software `avdec_h264`, `scaletempo` and `pulsesink`.
The validation build samples the real player's sinks at desktop ticks.
The test selects the software decoder independently of GPU rendering.
The operator reported normal-sounding accelerated playback with buffering
and no return to 1× before the window closed. No separate lip-sync
judgment was recorded.

| Elapsed in the visible run | Observation |
| --- | --- |
| 2.00–6.00 s | Playing at 1× with 40 chat lines. Last sample before rewind showed 239 rendered and zero drops. |
| 6.05–7.90 s | Selected 1.5× and rewound 12 s. Position stayed at the seek target, including about 1.2 s in Buffering. |
| 7.90–25.70 s | Video stopped advancing at 92 s of local media around 22 s wall time. The player reported Ended with 16 s still available. Last counters were 1,245 rendered and 5 dropped. |
| 25.70–28.67 s | The desktop reopened the presentation and resumed automatically. |
| 28.67–42.07 s | At 1.5× the next pipeline rendered 1,200 frames with zero drops. It reached Ended at 112 s with 12 s still available. |
| 42.07–44.80 s | Another reopen. The 45 s test limit closed the client before it reached the 4 s live threshold. |

These are sampled GstBaseSink counters. Seeks and new pipelines reset
them. They cannot count physical panel refreshes. Median audio minus
video sink position was +6 µs in the opening 1× interval and +11 µs and
+10 µs in the two post-seek playing intervals. The first stall had
**5.64 s of reported position divergence** just before Ended. Audio's
rendered buffer count had also stopped. A sink clock can advance after
samples run out, so this does not measure audible lip sync. A separate
muted Weston run also hit early Ended at 1.5× with 12 s left.

## Restart

In a separate private desktop run, SIGTERM interrupted live playback.
The initial restart reused a config with port zero, which picked a
different port. Restoring the original loopback port and choosing Retry
resumed the same broadcast. The saved offset was 2,018,143,503 µs and
the first playing sample was 2,018,150,506 µs, about 7 ms later.
Playback advanced another seven seconds with 40 chat lines. Exclude this
run from restart latency estimates.

A second run used the same fixed port for both launches. Retry kept
the same broadcast, resumed at 2,136,568,512 µs from a saved
2,136,553,750 µs (14.8 ms later), and showed 40 chat lines. Loading
and buffering after Retry took about seven seconds. Playback advanced
another seven seconds with 425 rendered video frames and zero drops.
The recovered daemon continued recording with zero reported media gaps.

## Next checks

1. Trace a 1.5× rewind on a longer, single-codec source. Compare the
   last fragment requested on each track, each MPD refresh, the session
   end, and audio and video queues when the renderer stops. A fresh
   session after the restart showed one range and one dynamic Period
   with two-second duration templates for both tracks. No explicit
   SegmentTimeline was needed. Compare with [#13](https://github.com/ladysharkyshark/Ephemera/issues/13).
2. Reproduce with an offline regression before changing the MPD or
   desktop recovery. Check corrected playback reaches 1× within four
   seconds of live and stays there through several arrivals. Preserve
   the preferred rate and verify chat follows the video.
3. Play the completed recording with chat.
   Disabling a subscription makes playback static but does not prove
   that Kick reported the end. Check completion in `GET /storage`.
4. Run the Nix workspace checks, lint the hardware feature separately,
   and update the evidence here. Keep account material, addresses, chat,
   raw traces and media out of Git and issue reports.
