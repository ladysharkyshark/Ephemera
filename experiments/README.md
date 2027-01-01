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

The [probe](dvr.py) generates 15 segments of 960 ms. Each carries 24 numbered frames and 45 AAC packets per track. A continuous 48 kHz test tone is encoded once and split on packet boundaries. Independent fMP4 video periods switch from AV1 to H.264 at frame 120 (4.8 s). The control uses two H.264 periods. Segment availability follows wall time even though the fixture is pregenerated. The server rejects premature tail requests and turns the dynamic manifest into a static one after segment 15.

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

Use duration templates as the next baseline for regularly spaced fragments. Real broadcasts may have variable GOP lengths. Record request times, queue depth, decoder output and running time around refreshes before choosing a production format. Test a longer tail that remains live when the viewer catches up and reduce speed to 1×. Then repeat with actual source and archive repackaging, multiple tracks, seeks, Wayland rendering and hardware decoding. Buffer durations alone do not prove sample continuity, pitch quality or lip sync.

## Interrupted archive append

The [Rust fixture](archive.rs) captures one second of FFmpeg output at a time in memory. Each independent SVT-AV1 job must emit a compatible single video track and one finite cluster starting at zero. It checks the track configuration apart from the generated UID, replaces the cluster timestamp, and writes the cluster once to the output. Each durable commit advances a synced checkpoint via rename.

The first child exits halfway through the second cluster. A new child truncates to the journal position and resumes. It appends cues and a JSON attachment, patches the reserved header with SeekHead and Info, then runs FFprobe and FFmpeg. The parent verifies the full PTS sequence, successful seek command and byte-exact attachment extraction.

[Measured output](archive-results.txt) records logical bytes sent to the file. The 512-byte header patch and 306-byte tail exclude filesystem overhead and checkpoint writes. The probe exercises process interruption only. It does not implement arbitrary MKV input, multi-cluster jobs, audio muxing, power loss, or recovery from interruption during header patching. Before production use, verify cues against actual random-access decoding and fault-test each commit and finalization step.

## Pinned shell check

The [Nix measurements](nix-results.txt) used GStreamer 1.28.9, FFmpeg 9.1 and Rust 1.100.1. Codex CLI 0.180.0 launched with `codex --version`. The cloud had no system Nix store. We used a temporary relocated store with PRoot and passed its physical Rust sysroot to rustc because the virtual path failed standard-library discovery. This workaround is specific to the test host. Use the ordinary commands above on NixOS. PRoot introduces timing overhead, so compare frame counts and completion before interpreting latency differences across hosts.

On both GStreamer versions the explicit timeline case with eight initial segments ended at 144 of 360 frames. The final command in the playback list intentionally reproduces this failure and exits 1 on incomplete output. The constant-duration cases completed on both versions, with timing outliers. The archive check passed on both FFmpeg versions.
