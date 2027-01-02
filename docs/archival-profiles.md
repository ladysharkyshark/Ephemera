# Archival encoding profiles and capacity (#14)

**2027-01-02 · Target-hardware measurements and sustainable defaults for progressive archival (#15).**
Read [PLAN.md](../PLAN.md) and [the experiment guide](../experiments/README.md#archival-encoding-benchmarks-14)
for the benchmark script, reproduction commands, and pinned Nix shell.

## Executive recommendation for #15

Use **CPU SVT-AV1 (`libsvtav1`, 8-bit `yuv420p`)** with **copied audio (`-c:a copy`)**,
`-fps_mode passthrough`, 2-second closed GOP (`-g <2*fps>`), and streaming
Matroska (`-flags +global_header -f matroska -write_crc32 0`). On the target
Ryzen 5 2600 (6C/12T), SVT-AV1 v4.3.1 outperformed x265 4.3 simultaneously on
throughput (1.7–2.8× faster), visual quality (+3 to +12 VMAF at matched
bitrate), and small-text preservation (+3 to +4.5 dB PSNR).

| Profile role | Encoder & flags | 1080p60 mixed throughput | Avg storage (1080p60) | 500 GB library capacity | Quality (VMAF / SSIM) | Best fit |
| --- | --- | ---: | ---: | ---: | --- | --- |
| **Default (`balanced`)** | `libsvtav1 -pix_fmt yuv420p -preset 8 -crf 44 -svtav1-params mbr=5000` | **1.25×** (1w) / **1.27×** (3w `lp=3`) | **1.38 GB/h** (45% of src) | **~362 h** | **91.8** avg (86.4–96.2) / 0.9732 | Default for 2–3 subscriptions up to ~24 stream-h/day; keeps Screen Content Coding enabled and prevents gameplay bloat |
| **High-throughput (`fast`)** | `libsvtav1 -pix_fmt yuv420p -preset 9 -crf 46 -svtav1-params mbr=5000` | **1.92×** (1w) / **1.86×** (3w `lp=3`) | **1.18 GB/h** (39% of src) | **~424 h** | **89.4** avg (83.7–95.4) / 0.9692 | Heavy schedules (3 × 8–12 h/day 1080p60) or tight temporary disk headroom |
| **Quality (`quality`, uncapped)** | `libsvtav1 -pix_fmt yuv420p -preset 8 -crf 46 -svtav1-params tune=0` | **1.26×** (1w) | **1.65 GB/h** (54% of src) | **~303 h** | **93.6** avg (92.2–96.1) / 0.9762 | Archival priority on fast 3D gameplay when accepting ~1.0× source size on worst-case high-motion chunks |

**Scheduler & memory guidance for #15**:

- **Default to 1 active encode worker (`workers = 1`, SVT-AV1 default `lp`)**
  draining ~2-minute chunks round-robin across active broadcasts. Single-worker
  execution matched 3-worker aggregate throughput (`1.25×` vs `1.27×` on
  `balanced`, `1.92×` vs `1.86×` on `fast`) while cutting peak RAM in half
  (`~1.05 GiB` vs `~2.27 GiB`) and minimizing per-chunk latency.
- **If running 2 or 3 parallel workers** (for example, to advance multiple
  live archive frontiers concurrently), explicitly pass **`lp=3`** (~700–790 MiB
  per worker: ~1.48 GiB for 2 workers, ~2.27 GiB for 3 workers). **Never pass
  `lp=6`** on a 6C/12T host: in SVT-AV1, `lp` is a discrete parallelism tier
  (`1..6`), not a raw thread count, and `lp=6` allocated **1.73 GiB per worker**
  (`3.47 GiB` for 2 workers) with negligible speed gain.
- **Never use low movie CRFs (SVT-AV1 CRF ≤ 38 or x265 CRF ≤ 26 uncapped)** on
  already-compressed livestream H.264: on bitrate-starved 1080p60 3D gameplay
  (~6.85 Mbit/s source), uncapped `svtav1-p8-crf42` inflated files to **134% of
  source** (`9.27 Mbit/s`), and `crf=32` inflated to **>300% of source**. Using
  `mbr=5000` (capped CRF) leaves talking and small-text streams completely
  untouched while bounding worst-case gameplay to ~5 Mbit/s (~2.4 GB/h) and
  keeping a single AV1 codec across the entire MKV.

---

## 1. Target hardware & encoder availability

All encoding speed, memory, storage, SSIM, and PSNR measurements were collected
on the target NixOS server under idle baseline load (`vmstat` 99–100% idle).

| Property | Measured server hardware |
| --- | --- |
| CPU | AMD Ryzen 5 2600 (6 cores / 12 threads, Zen+, 3.4–3.9 GHz, AVX2, no AVX-512) |
| RAM | 15.56 GiB |
| Kernel | Linux 7.3.5 (`x86_64`) |
| GPU / DRM | AMD Radeon HD 5450 (Cedar / TeraScale 2, `radeon` driver, PCI `1002:68F9`, `/dev/dri/renderD128`) |
| FFmpeg | FFmpeg 9.1 (GCC 16.2.0), SVT-AV1 v4.3.1, x265 4.3 (8+10+12-bit, AVX2) |
| Quality metrics | SSIM & PSNR via server FFmpeg 9.1 (`--disable-libvmaf`); VMAF via `ffmpeg-full` 9.1 `libvmaf` (`n_subsample=4`, default `vmaf_v0.6.1`) on the exact Ryzen-encoded MKVs |

### Hardware encoder probe (`--probe-hw`)

The server's Radeon HD 5450 predates hardware video encoding, and no NVIDIA or
Intel GPU is installed. Running `experiments/archival_benchmark.py --probe-hw`
confirmed zero usable hardware encoders:

| Encoder | Available | Observed FFmpeg 9.1 probe result |
| --- | --- | --- |
| `hevc_vaapi` | No | `No usable encoding profile found.` (`/dev/dri/renderD128`) |
| `av1_vaapi` | No | `No usable encoding profile found.` (`/dev/dri/renderD128`) |
| `h264_vaapi` | No | `No usable encoding entrypoint found for profile VAProfileH264High (7).` |
| `hevc_nvenc` / `av1_nvenc` | No | `Cannot load libcuda.so.1` |
| `hevc_qsv` / `av1_qsv` | No | `Unknown encoder` |

Because the target server is CPU-only, archival defaults must be sustainable on
software encoding alone. Hosts with newer GPUs (RDNA 2+/3+, Arc, Ada/Blackwell)
can re-run `archival_benchmark.py --probe-hw` to evaluate hardware encoders
against the same methodology.

---

## 2. Footage corpus & methodology

To avoid synthetic bias, four ~2-minute clips aligned cleanly to HLS VOD segment
random access points were captured transiently from public Kick broadcasts,
benchmarked on the server, and deleted after measurement (no raw media or
channel identities are stored in Git).

| Clip | Scene characteristics | Resolution & FPS | Duration | Source video | Source audio (copied) | Source GB/h |
| --- | --- | --- | ---: | ---: | ---: | ---: |
| `talking_1080p60` | Full-frame indoor camera talking, natural sensor noise, moderate motion | 1920×1080 @ 60 fps (`yuv420p` H.264) | 125.05 s (7,500 fr) | 5,994 kbps | 160 kbps 48 kHz stereo AAC | 2.77 GB/h |
| `gameplay_1080p60` | Fast 3D vehicular sports + facecam, full-screen camera sweeps & fine field texture | 1920×1080 @ 60 fps (`yuv420p` H.264) | 125.08 s (7,500 fr) | 6,851 kbps | 161 kbps 48 kHz stereo AAC | 3.16 GB/h |
| `small_text_1080p60` | Full-screen desktop chat/UI with dense 10–14 px text, scrolling messages & webcam | 1920×1080 @ 60 fps (`yuv420p` H.264) | 120.05 s (7,200 fr) | 7,119 kbps | 160 kbps 48 kHz stereo AAC | 3.28 GB/h |
| `mixed_1080p30` | Static board graphics + scrolling small chat text | 1920×1080 @ 30 fps (`yuv420p` H.264) | 120.08 s (3,600 fr) | 2,344 kbps | 161 kbps 48 kHz stereo AAC | 1.13 GB/h |

### Job pipeline & integrity checks

- Inputs were losslessly remuxed (`-c copy -map 0:v:0 -map 0:a:0`) to strip
  `timed_id3` metadata and establish 0-based reference MKVs without altering a
  single H.264 or AAC packet.
- Every encode used `-fps_mode passthrough` (critical: live Kick sources exhibit
  minor VFR drops; FFmpeg's default CFR mode silently duplicated/shifted frames
  during initial calibration), `-c:a copy`, `-g <2*fps>` (`120` at 60 fps, `60`
  at 30 fps, `open-gop=0` on x265), `-flags +global_header`, and
  `-f matroska -write_crc32 0` (matching [experiments/archive.rs](../experiments/archive.rs)).
- Every one of the **47** single-job encodes passed exact video frame count
  parity (`video_frames_match = true`) and exact copied AAC packet count parity
  (`audio_packets_match = true`).
- Quality filters aligned distorted and reference streams on a common time base
  and frame index (`settb=AVTB,setpts=N`) to eliminate cross-container time-base
  mismatches and Matroska millisecond rounding drift.
- Peak memory was recorded per child process via Linux `os.wait4(..., 0).ru_maxrss`
  (converted from KiB to MiB), plus 250 ms live `/proc/<pid>/status` `VmRSS`
  summing during concurrent batches. Storage figures use decimal GB
  (`1 GB = 10⁹ bytes`) to match [docs/storage.md](storage.md).

---

## 3. Single-job benchmark results (Ryzen 5 2600)

### 3-clip 1080p60 aggregate summary (`talking` + `gameplay` + `small_text`)

Source average across the three 1080p60 clips: **3.07 GB/h** (6.65 Mbit/s video
+ 160 kbps AAC). Throughput is reported as the **harmonic mean** of real-time
factors (which equals true sequential queue throughput over equal-duration
broadcasts).

| Profile | Harmonic RT | Avg GB/h | % of source | Max Peak RSS | Avg SSIM | Avg VMAF | Min VMAF |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `svtav1-p8-crf42` | 1.19× | 2.05 | 66.9% | 1,118 MiB | 0.9812 | 94.87 | 93.49 |
| `svtav1-p8-crf46-vq` (`tune=0`) | 1.26× | 1.65 | 53.9% | 1,128 MiB | 0.9762 | 93.63 | 92.15 |
| `svtav1-p8-crf46` | 1.19× | 1.57 | 51.0% | 1,122 MiB | 0.9777 | 93.08 | 91.28 |
| `svtav1-p8-crf46-10bit` | 0.88× | 1.54 | 50.1% | 1,546 MiB | 0.9786 | 92.49 | 90.54 |
| **`svtav1-p8-crf44-mbr5000`** *(default)* | **1.25×** | **1.38** | **45.0%** | **1,082 MiB** | **0.9732** | **91.78** | **86.41** |
| `svtav1-p9-crf46` | 1.81× | 1.47 | 47.7% | 950 MiB | 0.9748 | 91.21 | 89.09 |
| **`svtav1-p9-crf46-mbr5000`** *(fast)* | **1.92×** | **1.18** | **38.5%** | **992 MiB** | **0.9692** | **89.41** | **83.73** |
| `svtav1-p10-crf46` *(M10+ warning)* | 2.58× | 1.50 | 48.8% | 1,059 MiB | 0.9721 | 90.47 | 87.58 |
| `x265-fast-crf26` | 0.51× | 2.04 | 66.3% | 729 MiB | 0.9783 | 90.44 | 87.12 |
| `x265-faster-crf26` | 0.66× | 1.96 | 63.9% | 728 MiB | 0.9775 | 89.40 | 86.34 |
| `x265-veryfast-crf28` | 0.71× | 1.51 | 49.2% | 723 MiB | 0.9726 | 86.09 | 81.02 |
| `x265-veryfast-crf26-vbv5000` | 0.72× | 1.35 | 44.1% | 766 MiB | 0.9708 | 85.32 | 74.06 |
| `x265-superfast-crf28` | 1.04× | 1.35 | 44.0% | 610 MiB | 0.9682 | 88.15 | 85.25 |

### Per-clip breakdown: `talking_1080p60` (source: 5,994 kbps video, 2.77 GB/h)

| Profile | Speed (fps) | RT | Video kbps | Total GB/h | % Src | Peak RSS | SSIM | PSNR (dB) | VMAF |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `svtav1-p8-crf42` | 75.4 | 1.26× | 2,941 | 1.40 | 50.4% | 1,026 MiB | 0.9861 | 42.79 | 93.49 |
| `svtav1-p8-crf44-mbr5000` | 74.2 | 1.24× | 2,617 | 1.25 | 45.2% | 1,028 MiB | 0.9853 | 42.42 | 92.72 |
| `svtav1-p8-crf46-vq` | 78.5 | 1.31× | 2,518 | 1.21 | 43.5% | 1,038 MiB | 0.9838 | 42.01 | 92.15 |
| `svtav1-p8-crf46` | 73.1 | 1.22× | 2,347 | 1.13 | 40.8% | 1,028 MiB | 0.9844 | 42.07 | 91.93 |
| `svtav1-p8-crf46-10bit` | 53.2 | 0.89× | 2,313 | 1.12 | 40.2% | 1,467 MiB | 0.9861 | 42.27 | 90.54 |
| `svtav1-p9-crf46` | 110.3 | 1.84× | 1,976 | 0.96 | 34.8% | 950 MiB | 0.9817 | 41.26 | 89.09 |
| `svtav1-p9-crf46-mbr5000` | 112.3 | 1.87× | 1,976 | 0.96 | 34.8% | 992 MiB | 0.9817 | 41.26 | 89.09 |
| `svtav1-p10-crf46` | 155.6 | 2.59× | 1,990 | 0.97 | 35.0% | 1,018 MiB | 0.9800 | 40.53 | 87.58 |
| `x265-fast-crf26` | 30.2 | 0.50× | 2,848 | 1.36 | 48.9% | 721 MiB | 0.9839 | 42.21 | 90.02 |
| `x265-faster-crf26` | 45.4 | 0.76× | 2,590 | 1.24 | 44.7% | 722 MiB | 0.9827 | 41.52 | 87.93 |
| `x265-veryfast-crf26-vbv5000` | 45.7 | 0.76× | 2,609 | 1.25 | 45.0% | 715 MiB | 0.9827 | 41.53 | 87.95 |
| `x265-veryfast-crf28` | 48.8 | 0.81× | 1,990 | 0.97 | 35.0% | 721 MiB | 0.9794 | 40.42 | 84.61 |
| `x265-superfast-crf28` | 69.6 | 1.16× | 1,858 | 0.91 | 32.9% | 585 MiB | 0.9748 | 39.73 | 87.40 |

### Per-clip breakdown: `gameplay_1080p60` (source: 6,851 kbps video, 3.16 GB/h)

| Profile | Speed (fps) | RT | Video kbps | Total GB/h | % Src | Peak RSS | SSIM | PSNR (dB) | VMAF |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `svtav1-p8-crf42` | 54.9 | 0.92× | 9,271 | 4.25 | **134.4%** | 1,046 MiB | 0.9609 | 38.54 | 94.72 |
| `svtav1-p8-crf46-vq` | 62.2 | 1.04× | 7,164 | 3.30 | **104.4%** | 1,073 MiB | 0.9486 | 37.17 | 92.61 |
| `svtav1-p8-crf46` | 56.6 | 0.94× | 6,779 | 3.13 | 98.9% | 1,050 MiB | 0.9526 | 37.41 | 91.28 |
| `svtav1-p8-crf46-10bit` | 43.1 | 0.72× | 6,625 | 3.06 | 96.7% | 1,546 MiB | 0.9534 | 37.41 | 90.94 |
| `svtav1-p8-crf44-mbr5000` | 63.6 | 1.06× | 5,204 | 2.42 | 76.5% | 1,044 MiB | 0.9378 | 35.18 | 86.41 |
| `svtav1-p9-crf46` | 75.7 | 1.26× | 6,456 | 2.98 | 94.3% | 943 MiB | 0.9476 | 36.89 | 89.12 |
| `svtav1-p9-crf46-mbr5000` | 84.5 | 1.41× | 4,569 | 2.13 | 67.4% | 959 MiB | 0.9307 | 34.60 | 83.73 |
| `svtav1-p10-crf46` | 116.8 | 1.95× | 6,586 | 3.04 | 96.2% | 1,059 MiB | 0.9419 | 36.25 | 88.78 |
| `x265-fast-crf26` | 21.1 | 0.35× | 9,234 | 4.23 | **133.9%** | 729 MiB | 0.9579 | 38.02 | 87.12 |
| `x265-faster-crf26` | 24.9 | 0.41× | 9,045 | 4.15 | **131.2%** | 728 MiB | 0.9568 | 37.83 | 86.34 |
| `x265-veryfast-crf28` | 26.9 | 0.45× | 6,792 | 3.13 | 99.1% | 723 MiB | 0.9477 | 36.70 | 81.02 |
| `x265-veryfast-crf26-vbv5000` | 29.3 | 0.49× | 4,970 | 2.31 | 73.2% | 766 MiB | 0.9368 | 35.46 | 74.06 |
| `x265-superfast-crf28` | 40.2 | 0.67× | 5,896 | 2.73 | 86.4% | 585 MiB | 0.9425 | 36.37 | 85.25 |

### Per-clip breakdown: `small_text_1080p60` (source: 7,119 kbps video, 3.28 GB/h)

| Profile | Speed (fps) | RT | Video kbps | Total GB/h | % Src | Peak RSS | SSIM | PSNR (dB) | VMAF |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `svtav1-p8-crf42` | 93.8 | 1.56× | 974 | 0.51 | 15.6% | 1,118 MiB | 0.9967 | 48.56 | 96.39 |
| `svtav1-p8-crf44-mbr5000` | 93.7 | 1.56× | 885 | 0.47 | 14.4% | 1,082 MiB | 0.9964 | 48.04 | 96.21 |
| `svtav1-p8-crf46-vq` | 93.0 | 1.55× | 847 | 0.46 | 13.9% | 1,128 MiB | 0.9961 | 47.66 | 96.13 |
| `svtav1-p8-crf46` | 93.2 | 1.55× | 812 | 0.44 | 13.4% | 1,122 MiB | 0.9960 | 47.54 | 96.03 |
| `svtav1-p8-crf46-10bit` | 65.8 | 1.10× | 821 | 0.44 | 13.5% | 1,508 MiB | 0.9963 | 47.70 | 95.98 |
| `svtav1-p9-crf46` | 189.2 | 3.15× | 835 | 0.45 | 13.7% | 927 MiB | 0.9950 | 46.18 | 95.41 |
| `svtav1-p9-crf46-mbr5000` | 189.8 | 3.17× | 835 | 0.45 | 13.7% | 944 MiB | 0.9950 | 46.18 | 95.41 |
| `svtav1-p10-crf46` | 228.1 | 3.80× | 912 | 0.48 | 14.8% | 946 MiB | 0.9943 | 45.33 | 95.04 |
| `x265-fast-crf26` | 59.6 | 0.99× | 989 | 0.52 | 15.9% | 718 MiB | 0.9931 | 44.72 | 94.17 |
| `x265-faster-crf26` | 76.0 | 1.27× | 943 | 0.50 | 15.2% | 712 MiB | 0.9929 | 44.49 | 93.92 |
| `x265-veryfast-crf26-vbv5000` | 75.8 | 1.26× | 950 | 0.50 | 15.3% | 709 MiB | 0.9930 | 44.55 | 93.95 |
| `x265-veryfast-crf28` | 77.9 | 1.30× | 781 | 0.43 | 13.0% | 716 MiB | 0.9907 | 43.06 | 92.65 |
| `x265-superfast-crf28` | 113.3 | 1.89× | 753 | 0.41 | 12.6% | 610 MiB | 0.9872 | 41.53 | 91.79 |

### Per-clip breakdown: `mixed_1080p30` (source: 2,344 kbps video, 1.13 GB/h)

| Profile | Speed (fps) | RT | Video kbps | Total GB/h | % Src | Peak RSS | SSIM | PSNR (dB) | VMAF |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `svtav1-p8-crf42` | 131.0 | 4.37× | 762 | 0.42 | 36.9% | 976 MiB | 0.9955 | 50.08 | 96.97 |
| `svtav1-p8-crf46` | 124.0 | 4.14× | 649 | 0.37 | 32.4% | 1,002 MiB | 0.9944 | 48.84 | 96.79 |
| `svtav1-p9-crf46` | 156.7 | 5.22× | 606 | 0.35 | 30.7% | 919 MiB | 0.9936 | 48.01 | 96.67 |
| `svtav1-p10-crf46` | 186.6 | 6.22× | 620 | 0.35 | 31.3% | 1,046 MiB | 0.9935 | 47.92 | 96.62 |
| `x265-fast-crf26` | 57.5 | 1.92× | 557 | 0.33 | 28.8% | 691 MiB | 0.9932 | 46.75 | 95.68 |
| `x265-faster-crf26` | 70.3 | 2.34× | 548 | 0.32 | 28.4% | 685 MiB | 0.9932 | 46.72 | 95.69 |
| `x265-veryfast-crf28` | 71.9 | 2.40× | 470 | 0.29 | 25.3% | 685 MiB | 0.9912 | 45.31 | 95.21 |
| `x265-superfast-crf28` | 103.2 | 3.44× | 433 | 0.27 | 23.9% | 588 MiB | 0.9884 | 44.17 | 95.10 |

---

## 4. Key empirical findings

1. **SVT-AV1 4.3.1 beats x265 4.3 across every content class.** At equal bitrate
   on `talking_1080p60` (~1,980 kbps), `svtav1-p9-crf46` ran **2.26× faster**
   (`110.3` vs `48.8 fps`) with **+4.48 VMAF** (`89.09` vs `84.61`) over
   `x265-veryfast-crf28`. On `gameplay_1080p60` capped to ~5 Mbit/s,
   `svtav1-p8-crf44-mbr5000` ran **2.17× faster** (`63.6` vs `29.3 fps`) and
   scored **+12.35 VMAF higher** (`86.41` vs `74.06`) than
   `x265-veryfast-crf26-vbv5000`. On `small_text_1080p60`, `svtav1-p8-crf46`
   achieved **86.6% storage reduction** (`0.44 GB/h`) at **96.03 VMAF / 47.54 dB
   PSNR**, beating `x265-fast-crf26` by +1.86 VMAF and +2.82 dB PSNR while
   running 1.56× faster.
2. **SVT-AV1 v4.3.1 preset boundaries matter for archival quality:**
   - **Presets ≤ 8** keep Screen Content Coding (SCC) enabled (palette mode and
     IntraBC) and use `mini-gop = 16` (`Number of PPCS = 76`, ~1.05 GiB RSS at
     default `lp=5`). Presets 6–7 double lookahead buffers (`mini-gop = 32`,
     `PPCS = 140`, ~1.6 GiB RSS) and drop below 0.5× realtime on 1080p60
     gameplay.
   - **Preset 9** disables SCC (`Screen-content detection and tools are disabled
     for RA mode coding at M9 and above`), roughly doubling `small_text` speed
     (`189 fps` vs `93 fps`) at a modest cost of `-0.62 VMAF` / `-1.36 dB PSNR`
     on small text and `-2.16` to `-2.84 VMAF` on gameplay/talking — making it
     a strong high-throughput option.
   - **Presets ≥ 10** trigger SVT-AV1's explicit warning (`Non-RTC M10+ are
     meant for automation tooling usage. Visual artifacts may occur otherwise`),
     and preset 12 is aliased to preset 11. Do not use presets ≥ 10 for archival
     defaults.
3. **Why capped CRF (`mbr=5000`) is necessary for livestream archives.**
   Kick's 1080p60 H.264 streams arrive at ~6–8.8 Mbit/s CBR regardless of scene
   complexity. Talking and desktop/chat streams are massively over-provisioned
   and compress 55–87% cleanly at CRF 44–46. High-motion 60 fps 3D gameplay
   (`gameplay_1080p60`, 6.85 Mbit/s) is already bitrate-starved, so re-encoding
   at low uncapped CRF faithfully spends 9–23 Mbit/s reproducing H.264
   compression noise (`svtav1-p8-crf42`: 134% of source; `crf=32` during
   calibration: >300% of source). Adding `mbr=5000` leaves `talking_1080p60` and
   `small_text_1080p60` completely unaffected (exact same bitrate and VMAF)
   while capping worst-case gameplay to ~5.2 Mbit/s (`2.42 GB/h`, 76.5% of
   source) and speeding up the gameplay encode from `0.94×` to `1.06×`.
4. **8-bit (`yuv420p`) beats 10-bit (`yuv420p10le`) on Zen+ for 8-bit sources.**
   `svtav1-p8-crf46-10bit` reduced throughput by **26%** (`0.88×` vs `1.19×`),
   increased Peak RSS by **+424 MiB** (`1,546` vs `1,122 MiB`), saved only
   0.9% bitrate, and scored slightly lower VMAF (`92.49` vs `93.08`). Keep 8-bit
   `yuv420p` as the default for 8-bit H.264 sources.
5. **1080p30 broadcasts encode 3.5–4.5× faster than 1080p60** (`4.14×` at
   `svtav1-p8-crf46`, `5.22×` at `svtav1-p9-crf46`), easily supporting 3
   simultaneous 1080p30 captures in real time with zero backlog.

---

## 5. Concurrent capture throughput, memory, and daily backlog

Two-worker batches encoded `talking_1080p60` + `gameplay_1080p60` concurrently
(250.1 s total media); three-worker batches encoded `talking_1080p60` +
`gameplay_1080p60` + `small_text_1080p60` concurrently (370.2 s total media).

### Measured concurrent worker runs (Ryzen 5 2600, 6C/12T, 15.6 GiB RAM)

| Profile | Workers | Thread cap | Batch wall | Aggregate RT | Per-stream RT | Sum Peak RSS | Live RSS peak |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: |
| `svtav1-p8-crf44-mbr5000` | 2 | `lp=6` *(avoid)* | 212.0 s | 1.18× | 0.59× | **3,466 MiB** | **3,467 MiB** |
| `svtav1-p8-crf44-mbr5000` | 2 | `lp=3` | 238.7 s | 1.05× | 0.52× | 1,482 MiB | 1,484 MiB |
| `svtav1-p8-crf44-mbr5000` | 3 | `lp=3` | 291.6 s | **1.27×** | 0.42× | 2,292 MiB | 2,265 MiB |
| `svtav1-p8-crf46` | 2 | `lp=3` | 257.5 s | 0.97× | 0.49× | 1,498 MiB | 1,499 MiB |
| `svtav1-p8-crf46` | 3 | `lp=3` | 305.4 s | **1.21×** | 0.40× | 2,299 MiB | 2,294 MiB |
| `svtav1-p9-crf46-mbr5000` | 2 | `lp=3` | 170.2 s | **1.47×** | 0.73× | 1,415 MiB | 1,416 MiB |
| `svtav1-p9-crf46-mbr5000` | 3 | `lp=3` | 198.9 s | **1.86×** | 0.62× | 2,096 MiB | 2,086 MiB |
| `x265-veryfast-crf28` | 2 | `pools=6` | 418.2 s | 0.60× | 0.30× | 1,218 MiB | 1,217 MiB |
| `x265-veryfast-crf28` | 3 | `pools=4` | 555.3 s | 0.67× | 0.22× | 1,731 MiB | 1,726 MiB |
| `x265-superfast-crf28` | 2 | `pools=6` | 296.6 s | 0.84× | 0.42× | 1,009 MiB | 1,009 MiB |
| `x265-superfast-crf28` | 3 | `pools=4` | 399.6 s | 0.93× | 0.31× | 1,466 MiB | 1,463 MiB |

Note: In a finite 2-clip barrier batch (`talking` + `gameplay`), the faster
`talking` job exits early, leaving the `lp=3` `gameplay` job briefly alone; in a
continuous 2-minute chunk queue, steady-state aggregate throughput matches the
single-worker harmonic mean (`1.25×` for `balanced`, `1.92×` for `fast`) and
the 3-worker mixed batch (`1.27×` for `balanced`, `1.86×` for `fast`).

### Daily backlog and transient source disk guidance (1080p60 @ 8 Mbit/s = 3.6 GB/h source)

Using the conservative 8 Mbit/s (3.6 GB/h) source forecast from
[PLAN.md](../PLAN.md#space-and-retention) and [docs/storage.md](storage.md),
and the measured 3-stream aggregate throughput on the Ryzen 5 2600:

| Profile (measured agg RT / 24h cap / 80% cap) | Simultaneous live schedule | Incoming / day | Daily sustainable? | Peak unencoded backlog | Drain time after offline | Peak temp source disk |
| --- | --- | ---: | --- | ---: | ---: | ---: |
| **`svtav1-p8-crf44-mbr5000`** *(default)*<br>1.27× (30.5 h/day, 24.4 h @ 80%) | 2 ch × 6 h/day | 12 h | Yes (40% duty) | 4.4 h | 3.5 h | **15.8 GB** |
| | 2 ch × 8 h/day | 16 h | Yes (53% duty) | 5.8 h | 4.6 h | **21.0 GB** |
| | 3 ch × 6 h/day | 18 h | Yes (59% duty) | 10.4 h | 8.2 h | **37.4 GB** |
| | 3 ch × 8 h/day | 24 h | Yes (79% duty) | 13.8 h | 10.9 h | **49.8 GB** |
| | 3 ch × 12 h/day | 36 h | **No** (grows +5.5 h/d) | 20.8 h+ | Never drains | Unbounded |
| **`svtav1-p9-crf46-mbr5000`** *(fast)*<br>1.86× (44.6 h/day, 35.7 h @ 80%) | 2 ch × 8 h/day | 16 h | Yes (36% duty) | 1.1 h | 0.6 h | **4.0 GB** |
| | 3 ch × 6 h/day | 18 h | Yes (40% duty) | 6.8 h | 3.7 h | **24.6 GB** |
| | 3 ch × 8 h/day | 24 h | Yes (54% duty) | 9.1 h | 4.9 h | **32.8 GB** |
| | 3 ch × 12 h/day | 36 h | Yes (81% duty) | 13.7 h | 7.3 h | **49.2 GB** |
| `x265-veryfast-crf28`<br>0.67× (16.0 h/day, 12.8 h @ 80%) | 2 ch × 8 h/day | 16 h | Marginal (100% duty) | 10.6 h | 15.9 h | 38.3 GB |
| | 3 ch × 6 h/day | 18 h | **No** (grows +2.0 h/d) | 14.0 h+ | Never drains | Unbounded |
| `x265-superfast-crf28`<br>0.93× (22.2 h/day, 17.8 h @ 80%) | 3 ch × 8 h/day | 24 h | **No** (grows +1.8 h/d) | 16.6 h+ | Never drains | Unbounded |

**Operational capacity rules for Ryzen 5 2600 operators**:

- **2 concurrent 1080p60 subscriptions (up to 8 h/day each, 16 stream-h/day):**
  Use the **default `balanced` profile** (`svtav1-p8-crf44-mbr5000`). Keep at
  least **25–30 GB** of free headroom above `minimum_free_bytes` for transient
  unencoded source fragments during simultaneous live windows.
- **3 concurrent 1080p60 subscriptions (6–8 h/day each, 18–24 stream-h/day):**
  `balanced` sustains up to 3 × 8 h/day (~79% CPU duty cycle, ~50 GB peak
  source buffer); switch to **`fast`** (`svtav1-p9-crf46-mbr5000`) if channels
  exceed 8 h/day, if 3 streams run simultaneously on a tight disk (~33 GB peak
  buffer), or if lower CPU duty cycle (~54%) is desired.
- **Continuous 24/7 capture of 2+ 1080p60 channels:** Exceeds a 6-core Zen+
  CPU's software AV1 budget (`1.27×`–`1.86×` < `2.0×`). Keep source-only
  archival, move to a faster CPU / hardware AV1 encoder, or offload encoding
  later per [PLAN.md](../PLAN.md#components-and-ownership).
- **500 GB completed-library target ([docs/storage.md](storage.md)):** Holds
  **~163 hours** of raw 1080p60 source (at 3.07 GB/h) vs **~362 hours** with
  `balanced` (2.2× gain) and **~424 hours** with `fast` (2.6× gain).

---

## 6. Exact repeatable FFmpeg arguments for #15

For each ~2-minute random-access-aligned source window already carrying
`AudioSpecificConfig` (for example a remuxed reference MKV/MP4, with
`GOP = round(2 * fps)`):

```sh
# Default ("balanced") — SVT-AV1 preset 8, CRF 44, 5 Mbit/s cap, SCC enabled, audio copy
ffmpeg -v error -i "$INPUT" \
  -map 0:v:0 -map 0:a? -fps_mode passthrough -c:a copy \
  -c:v libsvtav1 -pix_fmt yuv420p -preset 8 -crf 44 -g "$GOP" \
  -svtav1-params "mbr=5000" \
  -flags +global_header -f matroska -avoid_negative_ts disabled -live 1 -write_crc32 0 -

# High-throughput ("fast") — SVT-AV1 preset 9, CRF 46, 5 Mbit/s cap, audio copy
ffmpeg -v error -i "$INPUT" \
  -map 0:v:0 -map 0:a? -fps_mode passthrough -c:a copy \
  -c:v libsvtav1 -pix_fmt yuv420p -preset 9 -crf 46 -g "$GOP" \
  -svtav1-params "mbr=5000" \
  -flags +global_header -f matroska -avoid_negative_ts disabled -live 1 -write_crc32 0 -

# Quality ("quality") — SVT-AV1 preset 8, CRF 46, VQ tuning (uncapped), audio copy
ffmpeg -v error -i "$INPUT" \
  -map 0:v:0 -map 0:a? -fps_mode passthrough -c:a copy \
  -c:v libsvtav1 -pix_fmt yuv420p -preset 8 -crf 46 -g "$GOP" \
  -svtav1-params "tune=0" \
  -flags +global_header -f matroska -avoid_negative_ts disabled -live 1 -write_crc32 0 -
```

### Streaming directly from raw MPEG-TS (`source/*.ts`) without temp files

In MPEG-TS, AAC is framed as ADTS without stream-level extradata. Writing
directly to a non-seekable Matroska stdout pipe (`-f matroska -`) fails with
`Error parsing AAC extradata` even with `-bsf:a aac_adtstoasc`, because
`matroska` emits `Tracks` (`CodecPrivate`) before packet 0's `aac_adtstoasc`
side data arrives. In [pipeline.rs](../crates/daemon/src/encoding/pipeline.rs),
`ephemerad` pipes a zero-disk `delay_moov` fragmented MP4 stage (which waits
one GOP in memory for `AudioSpecificConfig` and slices compressed packets to
the half-open 90 kHz video cut window `[T0, T1)` so pre-video audio packets
before `CodecDelay` are dropped cleanly) directly into the SVT-AV1 encoder:

```sh
cat video-*.ts | ffmpeg -v error -nostdin -f mpegts -i pipe:0 \
  -map 0:v:0 -map 0:a? -c copy -copyts -avoid_negative_ts disabled \
  -bsf:v "noise=drop=lt(pts\,$T0)+gte(pts\,$T1)" \
  -bsf:a "noise=drop=lt(pts\,$T0)+gte(pts\,$T1),aac_adtstoasc" \
  -f mp4 -movflags delay_moov+frag_keyframe+default_base_moof+skip_trailer pipe:1 \
| ffmpeg -v error -nostdin -f mp4 -i pipe:0 \
  -map 0:v:0 -map 0:a? -copyts -fps_mode passthrough -c:a copy \
  -c:v libsvtav1 -pix_fmt yuv420p -preset 8 -crf 44 -g "$GOP" \
  -svtav1-params "mbr=5000" \
  -flags +global_header -f matroska -avoid_negative_ts disabled -live 1 -write_crc32 0 -
```

When spawning more than one simultaneous SVT-AV1 worker on a 6C/12T host, append
`:lp=3` to `-svtav1-params` (for example `mbr=5000:lp=3`). Keep `workers = 1`
(default `lp`) unless multi-stream frontier latency requires parallel workers.

## 7. Reproducing the benchmarks

The self-contained benchmark harness
[experiments/archival_benchmark.py](../experiments/archival_benchmark.py) uses
only the Python standard library and FFmpeg/FFprobe. Run from the repository
root in the pinned Nix shell:

```sh
# Standalone hardware encoder probe (VAAPI/NVENC/QSV)
nix develop --quiet --no-update-lock-file .#kick --command \
  python3 experiments/archival_benchmark.py --probe-hw

# Offline regression tests (cache invalidation, SVT-AV1 tiers, parity, backlog, font pinning, cleanup)
nix develop --quiet --no-update-lock-file .#kick --command \
  python3 experiments/archival_benchmark.py --self-test

# Fast offline verification (2 s 640x360@30fps synthetic corpus, 2 profiles, concurrency=2, HW probe + VMAF)
nix develop --quiet --no-update-lock-file .#kick --command \
  python3 experiments/archival_benchmark.py --smoke --vmaf

# Lint check
nix develop --quiet --no-update-lock-file .#kick --command \
  ruff check experiments/archival_benchmark.py

# Full offline 1080p60 synthetic reproduction (no external media needed)
nix develop --quiet --no-update-lock-file .#kick --command \
  python3 experiments/archival_benchmark.py \
    --generate-synthetic --duration 120 --width 1920 --height 1080 --fps 60 \
    --probe-hw --concurrency 2,3 --threads-per-worker 3 --vmaf \
    --json-out /tmp/archival-bench.json

# Run against your own ~2-minute random-access-aligned recordings
nix develop --quiet --no-update-lock-file .#kick --command \
  python3 experiments/archival_benchmark.py \
    --probe-hw \
    --input talking=/path/to/talking_2m.ts \
    --input gameplay=/path/to/gameplay_2m.ts \
    --input small_text=/path/to/small_text_2m.ts \
    --profiles svtav1-p8-crf44-mbr5000,svtav1-p8-crf46,svtav1-p9-crf46-mbr5000,x265-veryfast-crf28 \
    --concurrency 2,3 --threads-per-worker 3 --vmaf \
    --json-out /tmp/archival-real.json
```
