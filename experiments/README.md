# Playback and archive experiments

Run from the repository root on x86-64 Linux. The shell pins the tools, including Codex. Neither experiment needs a GPU, platform credentials, or a recording. Python is only used by the playback probes.

```sh
nix develop
python3 playback-probe.py
python3 experiments/dvr.py --static
python3 experiments/dvr.py --duration --initial 11
python3 experiments/dvr.py --duration
python3 experiments/dvr.py --duration --control
python3 experiments/dvr.py --duration --rate 1
python3 experiments/dvr.py
rustc experiments/archive.rs -o "${TMPDIR:-/tmp}/ephemera-archive"
"${TMPDIR:-/tmp}/ephemera-archive"
```

## Growing DASH with AAC

By default the [probe](dvr.py) generates 15 segments of 960 ms. Each carries 24 numbered frames and 45 AAC packets per track. A continuous 48 kHz test tone is encoded once and split on packet boundaries. Independent fMP4 video periods switch from AV1 to H.264 at frame 120 (4.8 s). The control uses two H.264 periods. Segment availability follows wall time even though the fixture is pregenerated. The server rejects premature tail requests and turns the dynamic manifest into a static one after segment 15.

The viewer joins after eight segments by default, prerolls, seeks to zero at the requested rate, and plays through EOS with scaletempo and synchronized fake sinks. The default growing tail uses SegmentTimeline. The duration variant uses a constant-duration SegmentTemplate for the tail. The probe requires a successful seek, no early requests, a complete manifest, 360 ordered frame IDs, approximate audio duration and EOS. Timing outliers are reported separately. A successful exit alone does not imply smooth playback.

### First measurements

[Debian results](dvr-results.txt) with GStreamer 1.26.2 and FFmpeg 7.1.5. Rows without an initial segment count used eight. Gaps are wall time between sink callbacks. The switch column is the largest video gap within 120 ms of frame 120.

| Tail | Initial segments | Speed | Frames | Max video gap | Switch |
|---|---:|---:|---:|---:|---:|
| Static | 15 | 1.5× | 360 | 58 ms | 51 ms |
| Timeline | 8 | 1.5× | 144 | 29 ms | 28 ms |
| Timeline | 11 | 1.5× | 360 | 56 ms | 28 ms |
| Duration | 8 | 1.5× | 360 | 522 and 544 ms | 27 ms |
| Duration, H.264 only | 8 | 1.5× | 360 | 187 ms | 56 ms |
| Duration | 9 | 1.5× | 360 | 75 ms | 35 ms |
| Duration | 11 | 1.5× | 360 | 64 ms | 28 ms |
| Duration | 8 | 1× | 360 | 80 ms | 45 ms |

The two large duration stalls occurred at frame 238 with corresponding audio delays. The same-codec control also stalled, at frame 192. Increasing initial headroom helped in these trials. No early HTTP requests were observed. The results warrant investigating manifest refresh and scheduling independently of decoder reconfiguration. These few runs cannot establish a safe minimum delay.

## Catch-up and container conversion

From the repository root, run the following in `nix develop`. The full test pre-generates media and then takes about 25 seconds of playback. The timeout is a guard against a hung pipeline.

```sh
timeout 90 python3 experiments/dvr.py --duration --bound --catch-up --remux --trace
```

The 28.8-second broadcast has 30 segments. Join at segment eight and rewind. The first 120 frames come from an AV1 MKV, followed by 600 from an H.264 transport stream. FFmpeg copies both into fMP4 with AAC. The probe preserves the actual archive timeline because millisecond MKV rounding can affect audio segment durations. It sets MP4 track tags for the TS input. The two files model the storage formats, but this test still pregenerates DASH fragments. It does not read from the Rust writer or package responses on demand.

The probe decodes a ten-bit ID from every frame. At roughly four seconds behind the simulated broadcast clock it seeks to the next numbered frame at 1× using FLUSH and ACCURATE. One playbin3 instance follows the growing presentation through finalization. Production should use the playback clock and actual frame timestamps. The probe checks ordered IDs, a successful seek, EOS, total audio buffer duration within 100 ms of the rate-adjusted target, and no premature tail requests. Compare callback gaps separately. The fake sinks cannot establish audible continuity or display smoothness.

### What changed

- In the original constant-duration run, tail requests stopped after five segments (4.8 s) even though the MPD kept growing. GStreamer logged live playlist EOS and waited for updates until the static MPD arrived. The [1.26.2 period parser](https://github.com/GStreamer/gstreamer/blob/1.26.2/subprojects/gst-plugins-good/ext/adaptivedemux2/dash/gstmpdclient.c#L1266-L1426) initializes the duration before the loop and can retain the preceding duration for the open final period. That matches the cutoff. This is a working explanation, not a verified upstream fix.
- `--duration --bound` advertises fixed-length tail segments and explicitly sets the last period's duration to the available length on each refresh. This workaround is specific to our prototype. Validate manifest conformance and other players before adopting changing period durations. Do not extend a period past available media. The explicit timeline variant still stopped after 144 frames even with `--bound --expand` (one S per fragment).
- An instant rate change returned success but produced just 19.17 s of audio buffer duration for about 24.74 s of video playback. The accurate rate seek brought audio duration back in line. This can refetch segments, so keep session leases through the seek.
- Three consecutive Debian catch-up runs without container conversion delivered all 720 IDs. The largest video intervals near the codec transition were 27.6, 46.8 and 27.3 ms. Whole-run gaps reached 165.2 ms. The Debian remux run delivered every ID and had a 26.8 ms switch window maximum and 138.5 ms overall maximum. Inspect [the traces](catch-up-results.txt) for timing and request order. These are functional passes only. Check decoder queues and compositor presentation on real hardware before claiming stall-free playback.

## Interrupted archive append with AAC

The [Rust fixture](archive.rs) now generates three 960 ms source intervals. Each contains 24 video frames and 45 AAC packets. A continuous synthetic 48 kHz mono source is split at packet boundaries after removing its priming packet. The source M4A fixtures carry AAC configuration before FFmpeg emits the streaming MKV header. Frame-index trimming and resetting video PTS avoids the one-frame shift observed with input seeking. Each independent SVT-AV1 job copies audio and sends its MKV through stdout. One job fits in memory. The writer compares both track configurations except generated UIDs, rebases each finite cluster timestamp and cues the first video keyframe per job. FFmpeg 9.1 produced multiple clusters in this test.

The first child exits midway through a cluster on job two. The second child truncates to the synced checkpoint and resumes. It appends cues and a JSON attachment, patches the reserved header, then the parent validates 72 video timestamps, 135 rounded audio timestamps, a seek command and the extracted attachment. All 138,240 decoded PCM samples must match a continuous decode of the same AAC packets byte for byte. This comparison is against the encoded source, not the pre-encode sine wave.

[Updated measurements](av-results.txt) show a 512-byte header patch and 306-byte tail on both FFmpeg versions. These are logical writes excluding checkpoint and filesystem overhead. [Earlier measurements](archive-results.txt) cover video alone. Arbitrary inputs, multiple audio tracks, unaligned boundaries, power loss and interruption during header patching are still untested.

## Pinned shell check

The pinned remux run also delivered all 720 frames, with 26.8 ms near the switch and a 183.1 ms maximum video gap at frame 565.

The [Nix measurements](nix-results.txt) used GStreamer 1.28.9, FFmpeg 9.1 and Rust 1.100.1. Codex CLI 0.180.0 launched with `codex --version`. The cloud had no system Nix store. We used a temporary relocated store with PRoot and passed its physical Rust sysroot to rustc because the virtual path failed standard-library discovery. This workaround is specific to the test host. Use the ordinary commands above on NixOS. PRoot introduces timing overhead, so compare frame counts and completion before interpreting latency differences across hosts.

On both GStreamer versions the explicit timeline case with eight initial segments ended at 144 of 360 frames. The final command in the playback list intentionally reproduces this failure and exits 1 on incomplete output. The constant-duration cases completed on both versions, with timing outliers. The archive check passed on both FFmpeg versions.

## Multi-period DASH early EOS, variable GOPs, and stalls (#13)

See [multi-period DASH playback findings](../docs/dash-playback.md) for the
root-cause analysis of GStreamer 1.28.9's `gstmpdclient.c` bugs (Period
duration carryover, `SegmentTimeline` `S@t == 0` `guint64` underflow at
frame 144, and `S@t > 0` `segment_repeat_index` corruption on
`Period@start > 0`), buffering watermark correlation, and the recommended DASH
strategy for progressive AV1->H.264 archival playback (#18).

Run the automated offline regression suite (covering AV1 MKV -> H.264 TS with
B-frames and GOP jitter, single-period wild variable GOP `SegmentTimeline`,
same-codec H.264->H.264 control, catch-up 1.5× -> 1×, `BUFFERING` handling,
finalization, and FFmpeg interoperability):

```sh
nix develop --quiet --no-update-lock-file --command python3 -u experiments/dash_regression.py
nix develop --quiet --no-update-lock-file --command ruff check experiments/dash_regression.py experiments/dvr.py
```

## Kick discovery (#3)

See [Kick discovery and source selection](../docs/kick.md) for the native
daemon probe, viewer session renewal, observed quality changes and VOD
evidence. The following diagnostics run independently of the daemon.

### Inspect a capture offline

```sh
nix develop --quiet --no-update-lock-file .#kick --command python3 experiments/kick.py experiments/fixtures/kick.json
nix develop --quiet --no-update-lock-file .#kick --command python3 experiments/kick.py --frames logs/*.har
```

The [synthetic fixture](fixtures/kick.json) should show matching broadcast
IDs, one master, a 1080p media playlist with one segment and an offline
channel. The [inspector](kick.py) assumes chronological entries and resolves
relative HLS paths. Incomplete captures can leave entries unmatched. It
never replays a request from a file. Treat HARs as credentials and keep them
local in ignored `logs/`. Never attach a raw capture to a report.

With `--frames`, ffprobe reads the captured HTTP 200 MPEG-TS bodies through
stdin. The report includes decoded frame dimensions, rates and zero padding.
For overlapping VOD variants it compares single-track AAC packets at the same
program date and presentation timestamp, skipping each body's first and last
packets. It prints counts and omits the packet hashes. A partial body can
establish dimensions without establishing playback of a complete segment.

### Compare public clients

```sh
nix develop --quiet --no-update-lock-file .#kick --command python3 experiments/kick.py --public xqc
nix develop --quiet --no-update-lock-file .#kick --command python3 experiments/kick_browser.py xqc anythingelse
```

Choose a currently live channel and an offline control. The first command
makes four anonymous GET requests without following redirects. The
[Firefox probe](kick_browser.py) uses Marionette in a disposable, signed-out
headless profile. It requests muted playback if paused on a matched broadcast
and leaves the quality and trial controls alone. Timings start after Firefox
acknowledges navigation. Counts include dropped frames. A missing Resource
Timing entry or an idle video element cannot establish offline status.

## Kick live-to-VOD matching (#21)

See [live-to-VOD availability and matching](../docs/kick-vod.md) for empirical
findings across public Kick channels and the matching/refusal criteria. Run
the sanitized playlist/API fixture checks and the synthetic FFmpeg matching
suite offline in the pinned Kick shell:

```sh
nix develop --quiet --no-update-lock-file .#kick --command \
  python3 experiments/kick_vod_match.py experiments/fixtures/kick_vod.json --self-test
nix develop --quiet --no-update-lock-file .#kick --command \
  ruff check experiments/kick_vod_match.py
```

## Source DVR over HTTP (#8)

The [daemon test](../crates/daemon/src/playback/tests.rs) starts the real
subscription worker and HTTP router with a local Kick discovery fixture.
[The viewer](../tests/dvr.py) provides a growing MPEG-TS origin and uses
[GStreamer playbin3](https://gstreamer.freedesktop.org/documentation/playback/playbin3.html)
over loopback. The daemon creates fMP4 only when requested. Run from
the repository root without a display, account or GPU.

```sh
nix develop --quiet --no-update-lock-file .#ci --command cargo test --quiet --locked -p ephemerad --bin ephemerad growing_source_dvr -- --nocapture
nix develop --quiet --no-update-lock-file .#ci --command env EPHEMERA_DVR_HD=1 cargo test --quiet --locked -p ephemerad --bin ephemerad growing_source_dvr -- --nocapture
```

The first run is part of the workspace checks. In the pinned shell the
320×160 run delivered all 350 frames at 25 fps. The 1920×1080 run delivered
all 840 at 60 fps. Both opened the two sides of a gap, observed backfill
in a new session, rewound, paused, resumed, sought to frame 84 between
keyframes and played through the live-to-static transition. A completed
session selected Spanish commentary and sought to the final two seconds
at frame 300 or 720.

The fixture also holds one video response until the following fragment
is on disk. It refreshes the original MPD during the gap, then releases
the response and checks that the same session includes both fragments in
order. The original MPD must stay dynamic throughout the retry.

The test compares compressed H.264 and three AAC streams against their
original transport packets at the start, second fragment and end. It checks
presentation and decode timestamps within one output tick, including
B-frames, independent audio boundaries and a 100 ms lead. It also checks
byte-range responses and immutable retries after backfill and completion.
See the [playback guide](../docs/playback.md#playback-findings) for
the sparse-window failure, public retest and limits of these checks.

## Wayland desktop (#9)

[The desktop test](../tests/desktop.py) runs the real Iced client against a
fresh instance of the [loopback DVR](#source-dvr-over-http-8). A private
niri session inside headless Weston receives virtual keyboard and pointer
events. Mesa renders in software. Temporary application state and disabled
audio outputs keep the test independent of the host desktop.

```sh
nix develop --quiet --no-update-lock-file .#ci --command bash -ec '
  cargo build --quiet --locked -p ephemera-desktop
  export EPHEMERA_TEST_DESKTOP="$(realpath "${CARGO_TARGET_DIR:-target}/debug/ephemera-desktop")"
  export PYTHONDONTWRITEBYTECODE=1
  cargo test --quiet --locked -p ephemerad --bin ephemerad growing_source_dvr -- --nocapture
  EPHEMERA_DVR_HD=1 cargo test --quiet --locked -p ephemerad --bin ephemerad growing_source_dvr -- --nocapture
  EPHEMERA_DVR_LONG_PAUSE=1 cargo test --quiet --locked -p ephemerad --bin ephemerad growing_source_dvr -- --nocapture
'
```

CI runs the first case. All three read frame IDs back from Weston's
output. The test subscribes, plays from the beginning, pauses, scrubs,
selects 1.37× with the slider and chooses 1.5× with a preset. It measures
the rate before and after reaching live and again after rewinding. It also
checks that `scaletempo` receives the rate change, reopens the app, resumes
at the saved broadcast offset, goes live, waits for new media, replays
the finished recording and edits the subscription.

The optional long-pause run branches after selecting 1.37×. It checks
that the client releases its 120-second lease after a minute paused,
then resumes at four seconds on a new session. The measured rate after
that pause was 1.37×. Set `EPHEMERA_SCREENSHOTS` to an existing directory
to save the synthetic test screens while debugging.

| Source | Catch-up | Near live | After rewind |
| --- | ---: | ---: | ---: |
| 320×160 at 25 fps | 1.50× | 0.99× | 1.51× |
| 1920×1080 at 60 fps | 1.50× | 1.00× | 1.50× |

The first pass with GStreamer 1.28.9 stalled after a flushing rate change.
The DASH demuxer's automatic buffering threshold was ten seconds while
the recording had only four seconds left. The [desktop hook](../crates/desktop/src/buffering.rs)
sets `dashdemux2`'s `low-watermark-time` to one second before the demuxer
creates tracks. This allowed playback to keep advancing through the
transition. The measurements sample frames at the compositor and verify
the audio filter was active. [Physical display and audio validation](https://github.com/ladysharkyshark/Ephemera/issues/12)
remains separate.

## Synchronized chat (#10)

The [Wayland checks](#wayland-desktop-9) above also exercise chat replay.
A [local fixture](../crates/daemon/src/playback/tests.rs) writes timestamped
messages and a deletion through the chat writer. Chat capture begins one
second after the first video frame. The test samples sender colors and
numbered video frames in the same compositor output.

At the four-second seek, two messages should be visible. Holding the
picture for 1.4 seconds must leave both intact. The deletion belongs at
4.5 seconds and the next sender arrives at 5.25 seconds. The test shifts
the delay in both directions, switches between greying and hiding deleted
text, closes and reopens the panel, then checks the conversation against
the picture at 1.5×, near live and on rewind.

Run the clock and journal cases independently with the following commands.

```sh
nix develop --quiet --no-update-lock-file .#ci --command cargo test --quiet --locked -p ephemera-desktop chat
nix develop --quiet --no-update-lock-file .#ci --command cargo test --quiet --locked -p ephemerad --test chat
```

The clock fixture crosses seven seconds of permanent loss and an unresolved
four-second hole. Neither can contribute messages to the next frame, even
with a delay adjustment. Additional cases cover tied event timestamps,
stale requests, a room clear and reopening older watch state.

## Archival encoding benchmarks (#14)

See [archival encoding profiles and capacity](../docs/archival-profiles.md) for
the target Ryzen 5 2600 hardware measurements comparing CPU SVT-AV1 and x265
across real ~2-minute talking, gameplay, small-text (1080p60), and 1080p30
clips, hardware-encoder probe verification, 2- and 3-worker concurrency
results, daily backlog guidance, and the recommended defaults for progressive
archival (#15).

Run the offline smoke verification and linter in the pinned Kick shell:

```sh
nix develop --quiet --no-update-lock-file .#kick --command \
  python3 experiments/archival_benchmark.py --self-test
nix develop --quiet --no-update-lock-file .#kick --command \
  python3 experiments/archival_benchmark.py --smoke --vmaf
nix develop --quiet --no-update-lock-file .#kick --command \
  ruff check experiments/archival_benchmark.py
```

The [benchmark harness](archival_benchmark.py) uses only the Python standard
library and FFmpeg/FFprobe. Pass `--input name=path` for real ~2-minute
random-access-aligned captures or `--generate-synthetic` for an offline
synthetic corpus, `--probe-hw` to test VAAPI/NVENC/QSV availability, and
`--concurrency 2,3 --threads-per-worker 3` to measure multi-worker throughput
and peak RSS.
