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

## Kick discovery (#3)

Run from the repository root. The first two commands inspect files offline. The
last one makes three anonymous GET requests without following redirects. The
probe uses Python's standard library and the existing ffprobe in the development shell.

```sh
nix develop --quiet --no-update-lock-file --command python3 experiments/kick.py experiments/fixtures/kick.json
nix develop --quiet --no-update-lock-file --command python3 experiments/kick.py logs/*.har
nix develop --quiet --no-update-lock-file --command python3 experiments/kick.py --public xqc
```

Keep HARs local under ignored `logs/`. They may include account access and
signed media URLs. The synthetic HAR subset should show matching IDs, a
matching master and one 1080p media playlist with one segment. The inspector
assumes requests in chronological order and follows relative variant URLs. A missing
match can mean an incomplete capture. Header presence alone cannot establish
viewer entitlement or whether the browser was signed in.

### Initial observations

- On December 31, 2026 the xQc browser capture showed HTTP 200 for
  `GET web.kick.com/api/v1/channels/{slug}/livestream`. The value of
  `data.livestream.id` matched both the identifier in
  `POST /api/v1/stream/{id}/playback` and the response's `video_session.video_id`.
  The POST carried authorization. Check ID stability across reconnects.
- The host, path and token in `playback_url.live` matched the HLS master
  request. The master and three media playlist requests returned 200.
  Five H.264 variants advertised AAC, topping out at 1920×1080 at 60 fps
  and about 8.78 Mbit/s. There were no separate AUDIO declarations.
  Two media requests matched the 640×360 variant. Count actual tracks
  from media samples before concluding that the audio mixes are identical.
- At 01:34 UTC on January 1, 2027, anonymous Python 3.14.11 requests for
  xqc and kick each returned 403 on the channel page, legacy v2 channel
  metadata and web v1 livestream lookup. Neither channel's current status
  was established. Treat access failures separately from offline responses.
  A separate anonymous request for the unsigned DVR playlist returned 403.
  The playback response included live, DVR and VOD fields. Availability of
  earlier footage remains unknown.
- Compare signed-out live and offline browser sessions next. Verify a short
  media read, reconnect and URL refresh within one broadcast. Test viewer
  session expiry separately from developer OAuth refresh. Never replay HAR
  credentials. Curiosa's scoped cookie jar and token redaction are candidates
  for Rust acquisition once the required session behavior is known.

### Signed-out browser comparison, December 31, 2026

Times below are seconds since the first HAR entry. The xQc capture started
at 20:34:06 UTC−05:00. Metadata and playback returned 200 without an
Authorization header. The broadcast ID and start time matched the earlier
capture. The offline control (anythingelse) returned a channel page with a
null livestream and made no separate livestream or playback request.
Treat an embedded null as an observation pending confirmation of its scope.

- The live master at 4.1 s advertised five renditions. Media playlists
  progressed from 360p through 720p to 1080p at 9.3 s. The last observed
  live playlist at 17.3 s contained 28 seconds of media.
- At 51.1 s the browser requested the VOD master identified by the playback
  response. Its 1080p playlist had ENDLIST and 2,222 segments totalling
  approximately 6 h 11 min. This establishes access to earlier material.
  Whether this snapshot advances during the same broadcast needs another read.
- Five 1080p VOD segment requests returned 200 between 52.5 and 60.5 s.
  Five 720p requests returned 200 from 69.3 to 72.9 s. No rejected 1080p
  request was observed. The trace cannot distinguish a client quality change
  from server enforcement of the reported guest trial.
- FFprobe read one captured MPEG-TS sample per matched VOD resolution
  (360p, 720p, 1080p) over stdin. Each contained H.264, one stereo 48 kHz AAC
  stream and timed ID3. Audio mix equivalence and live segment contents remain
  unverified. No credentials or media requests were replayed.

The viewer reported no manual rewind and a possible pause. The first VOD
segment requested was sixth from the end (01:33:47 UTC), about 70 seconds
behind request time. The 720p requests repeated four intervals already fetched
at 1080p. Request order therefore cannot establish the displayed position.
The last live playlist lacked ENDLIST. The VOD snapshot ended about ten seconds
behind its request time. Neither a broadcast end nor a pause is confirmed.

The viewer also reported that the guest HD trial requires an explicit choice
and becomes available again after clearing site cookies. This suggests browser
state affects the offer. It does not identify where quality limits are enforced.
Compare uninterrupted signed-out playback with and without accepting the offer,
keeping the live player in view and recording the selection time.

### Uninterrupted guest playback with HD trial

Run `nix develop --quiet --no-update-lock-file --command python3 experiments/kick.py --frames logs/*uninterrupted*.har`
to decode the saved HTTP 200 transport stream responses locally. Live CDN
responses used application/octet-stream. The media request URLs did not
always match playlist entries exactly, so use decoded heights for this test.
HTTP 206 responses are excluded from the frame count analysis.

The 129-second capture started December 31, 2026 at 20:42:24 UTC−05:00
with browser caching disabled. One playback POST and one live master
succeeded. No VOD master appeared. The live master advertised five variants.
Request start times from the HAR and decoded heights were as follows.

| Seconds from capture start | Video height |
|---|---:|
| 8.02 | 360 |
| 9.47–10.92 | 720 |
| 11.60–70.71 | 1080 |
| 71.65–90.88 | 720 |
| 93.06–129.00 | 480 |

The first 720p request after the trial began 60.05 seconds after the first
1080p segment request. No CDN HTTP error or replacement master preceded the
switch. This is consistent with a player timer. The trace cannot establish
whether the server would authorize a later 1080p request. The popup click
and screen presentation times are unknown. The later 480p switch has no
confirmed cause. Disabling browser caching still allows player buffering.

The viewer confirmed both downgrades were automatic. Their timing alone
cannot identify the reason for the second change.

### Public playback in headless Firefox

```sh
nix develop --quiet --no-update-lock-file .#kick --command python3 experiments/kick_browser.py xqc anythingelse
```

Use current live and offline channel slugs. This opens public pages in a
temporary signed-out profile with Firefox's built-in Marionette interface.
The browser loads the ordinary web player. The probe requests muted playback
if paused on a matched stream and reports aggregate observations. It never
selects a trial or quality. A navigation can take longer than the observation
loop, whose times start after Firefox acknowledges navigation.

On January 1, 2027 at 01:49 UTC the default Python client received HTTP 403
with Cloudflare error 1010 on the xQc page. In the browser captures, the
numeric channel livestream ID differed from the UUID used for playback.
The embedded livestream's vod_id matched the web livestream metadata ID
and playback path across three xQc page loads. Check the relationship on
more channels before relying on it.

The probe compares UUIDs locally and reports whether any embedded vod_id
matches a playback request. A null livestream in page state is an offline
hint. Verify it alongside playback activity. A video element alone appeared
on both channels. Frame counts include dropped frames and cannot establish
smoothness. A browser playback result does not establish whether a separate
daemon HTTP client can refresh or retrieve media.

At 01:54 UTC on January 1, 2027 the pinned Firefox 162.0.2 run showed
HTTP 200 metadata and playback, a matching UUID and 579 frames at 720p for
xqc. The anythingelse control showed metadata 200, a null livestream, no
playback entry and zero frames. In another run the frame count rose from
545 to 3,189 at 720p while the Resource Timing list lacked the playback
request. An absent entry cannot establish a failed request or offline state.
