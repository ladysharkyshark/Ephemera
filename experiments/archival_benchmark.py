"""Benchmark archival video encoding profiles for Ephemera (#14).

Compares CPU SVT-AV1 (libsvtav1), CPU x265 (libx265), and optional hardware
HEVC/AV1 encoders on ~2-minute random-access-aligned clips with copied audio
(-c:a copy) into streaming Matroska. Measures storage (bitrate, GB/hour),
processing speed (fps, real-time factor), peak memory (RSS via Linux wait4 and
/proc sampling), visual quality (SSIM, PSNR, XPSNR, and VMAF when libvmaf is
available), and multi-stream throughput/daily backlog for 2 and 3 concurrent
captures.

Uses only the Python standard library and FFmpeg/FFprobe.
"""

from __future__ import annotations

import argparse
import contextlib
import dataclasses
import datetime
import json
import math
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

BYTES_PER_DECIMAL_GB = 1_000_000_000
DEFAULT_SOURCE_MBPS = 8.0


@dataclasses.dataclass(frozen=True)
class Profile:
    name: str
    codec: str  # "libsvtav1", "libx265", "hevc_vaapi", "av1_vaapi", etc.
    preset: str
    quality: int  # CRF for CPU codecs, QP/ICQ for HW
    pix_fmt: str = "yuv420p"
    extra_params: str = ""
    hw_device: str = ""
    gop_seconds: int = 2


DEFAULT_PROFILES: dict[str, Profile] = {
    # SVT-AV1 (CPU) calibrated for real 1080p60/1080p30 livestream H.264 sources
    "svtav1-p7-crf44": Profile("svtav1-p7-crf44", "libsvtav1", "7", 44),
    "svtav1-p8-crf42": Profile("svtav1-p8-crf42", "libsvtav1", "8", 42),
    "svtav1-p8-crf46": Profile("svtav1-p8-crf46", "libsvtav1", "8", 46),
    "svtav1-p8-crf48": Profile("svtav1-p8-crf48", "libsvtav1", "8", 48),
    "svtav1-p8-crf46-10bit": Profile(
        "svtav1-p8-crf46-10bit", "libsvtav1", "8", 46, pix_fmt="yuv420p10le"
    ),
    "svtav1-p8-crf46-vq": Profile(
        "svtav1-p8-crf46-vq", "libsvtav1", "8", 46, extra_params="tune=0"
    ),
    "svtav1-p8-crf44-mbr5000": Profile(
        "svtav1-p8-crf44-mbr5000", "libsvtav1", "8", 44, extra_params="mbr=5000"
    ),
    "svtav1-p9-crf46": Profile("svtav1-p9-crf46", "libsvtav1", "9", 46),
    "svtav1-p9-crf48": Profile("svtav1-p9-crf48", "libsvtav1", "9", 48),
    "svtav1-p9-crf46-mbr5000": Profile(
        "svtav1-p9-crf46-mbr5000", "libsvtav1", "9", 46, extra_params="mbr=5000"
    ),
    "svtav1-p10-crf46": Profile("svtav1-p10-crf46", "libsvtav1", "10", 46),
    # x265 (CPU) calibrated for real 1080p60/1080p30 livestream H.264 sources
    "x265-fast-crf26": Profile("x265-fast-crf26", "libx265", "fast", 26),
    "x265-faster-crf26": Profile("x265-faster-crf26", "libx265", "faster", 26),
    "x265-veryfast-crf25": Profile("x265-veryfast-crf25", "libx265", "veryfast", 25),
    "x265-veryfast-crf28": Profile("x265-veryfast-crf28", "libx265", "veryfast", 28),
    "x265-veryfast-crf28-10bit": Profile(
        "x265-veryfast-crf28-10bit", "libx265", "veryfast", 28, pix_fmt="yuv420p10le"
    ),
    "x265-veryfast-crf26-vbv5000": Profile(
        "x265-veryfast-crf26-vbv5000",
        "libx265",
        "veryfast",
        26,
        extra_params="vbv-maxrate=5000:vbv-bufsize=10000",
    ),
    "x265-superfast-crf28": Profile("x265-superfast-crf28", "libx265", "superfast", 28),
}

SMOKE_PROFILE_NAMES = ["svtav1-p9-crf46", "x265-veryfast-crf28"]
STANDARD_PROFILE_NAMES = [
    "svtav1-p7-crf44",
    "svtav1-p8-crf42",
    "svtav1-p8-crf46",
    "svtav1-p8-crf46-10bit",
    "svtav1-p8-crf46-vq",
    "svtav1-p8-crf44-mbr5000",
    "svtav1-p9-crf46",
    "svtav1-p10-crf46",
    "x265-fast-crf26",
    "x265-faster-crf26",
    "x265-veryfast-crf25",
    "x265-veryfast-crf28",
    "x265-veryfast-crf28-10bit",
    "x265-superfast-crf28",
]


def parse_fraction(text: str) -> float:
    if "/" in text:
        num, den = text.split("/", 1)
        d = float(den)
        return float(num) / d if d else 0.0
    return float(text)


def detect_tool(explicit: str | None, name: str) -> str:
    if explicit:
        return explicit
    found = shutil.which(name)
    if not found:
        raise RuntimeError(f"{name} not found on PATH; pass --{name}")
    return found


def ffmpeg_capabilities(ffmpeg: str) -> dict[str, object]:
    ver = subprocess.check_output([ffmpeg, "-version"], text=True).splitlines()
    filters_out = subprocess.check_output(
        [ffmpeg, "-hide_banner", "-filters"], text=True
    )
    encoders_out = subprocess.check_output(
        [ffmpeg, "-hide_banner", "-encoders"], text=True
    )

    def has_filter(name: str) -> bool:
        return bool(re.search(rf"\b{re.escape(name)}\b", filters_out))

    def has_encoder(name: str) -> bool:
        return bool(re.search(rf"\b{re.escape(name)}\b", encoders_out))

    return {
        "version_line": ver[0] if ver else "",
        "encoders": {
            enc: has_encoder(enc)
            for enc in (
                "libsvtav1",
                "libx265",
                "hevc_vaapi",
                "av1_vaapi",
                "hevc_nvenc",
                "av1_nvenc",
                "hevc_qsv",
                "av1_qsv",
            )
        },
        "filters": {
            flt: has_filter(flt) for flt in ("ssim", "psnr", "xpsnr", "libvmaf")
        },
    }


def probe_hardware_encoders(ffmpeg: str) -> list[dict[str, object]]:
    """Test whether HEVC/AV1/H.264 hardware encoders actually open on this host."""
    render_nodes = sorted(str(p) for p in Path("/dev/dri").glob("renderD*"))
    vaapi_dev = render_nodes[0] if render_nodes else "/dev/dri/renderD128"
    tests = [
        (
            "hevc_vaapi",
            [
                "-vaapi_device",
                vaapi_dev,
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=320x180:d=0.1",
                "-vf",
                "format=nv12,hwupload",
                "-c:v",
                "hevc_vaapi",
            ],
        ),
        (
            "av1_vaapi",
            [
                "-vaapi_device",
                vaapi_dev,
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=320x180:d=0.1",
                "-vf",
                "format=nv12,hwupload",
                "-c:v",
                "av1_vaapi",
            ],
        ),
        (
            "h264_vaapi",
            [
                "-vaapi_device",
                vaapi_dev,
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=320x180:d=0.1",
                "-vf",
                "format=nv12,hwupload",
                "-c:v",
                "h264_vaapi",
            ],
        ),
        (
            "hevc_nvenc",
            [
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=320x180:d=0.1",
                "-c:v",
                "hevc_nvenc",
            ],
        ),
        (
            "av1_nvenc",
            [
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=320x180:d=0.1",
                "-c:v",
                "av1_nvenc",
            ],
        ),
        (
            "hevc_qsv",
            [
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=320x180:d=0.1",
                "-c:v",
                "hevc_qsv",
            ],
        ),
        (
            "av1_qsv",
            [
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=320x180:d=0.1",
                "-c:v",
                "av1_qsv",
            ],
        ),
    ]
    results = []
    for name, args in tests:
        proc = subprocess.run(
            [ffmpeg, "-v", "error", *args, "-f", "null", "-"],
            check=False,
            capture_output=True,
            text=True,
        )
        first_err = ""
        for line in proc.stderr.splitlines():
            if line.strip():
                first_err = line.strip()
                break
        results.append(
            {
                "encoder": name,
                "available": proc.returncode == 0,
                "device": vaapi_dev if "vaapi" in name else "",
                "detail": "ok" if proc.returncode == 0 else first_err,
            }
        )
    return results


def host_info() -> dict[str, object]:
    cpu_model = platform.processor()
    if Path("/proc/cpuinfo").exists():
        for line in Path("/proc/cpuinfo").read_text(errors="replace").splitlines():
            if line.startswith("model name"):
                cpu_model = line.split(":", 1)[1].strip()
                break
    mem_total_gib = None
    if Path("/proc/meminfo").exists():
        for line in Path("/proc/meminfo").read_text(errors="replace").splitlines():
            if line.startswith("MemTotal:"):
                kib = int(line.split()[1])
                mem_total_gib = round(kib / (1024 * 1024), 2)
                break
    drm_devices = []
    for card in sorted(Path("/sys/class/drm").glob("card[0-9]*")):
        uevent = card / "device" / "uevent"
        if uevent.exists():
            kv = {}
            for line in uevent.read_text(errors="replace").splitlines():
                if "=" in line:
                    k, v = line.split("=", 1)
                    kv[k] = v
            drm_devices.append(
                {
                    "card": card.name,
                    "driver": kv.get("DRIVER", ""),
                    "pci_id": kv.get("PCI_ID", ""),
                }
            )
    return {
        "cpu_model": cpu_model,
        "logical_cpus": os.cpu_count() or 1,
        "mem_total_gib": mem_total_gib,
        "kernel": platform.release(),
        "arch": platform.machine(),
        "drm_devices": drm_devices,
        "python": platform.python_version(),
        "timestamp_utc": datetime.datetime.now(datetime.UTC).isoformat(
            timespec="seconds"
        ),
    }


def probe_media(ffprobe: str, path: Path) -> dict[str, object]:
    raw = subprocess.check_output(
        [
            ffprobe,
            "-v",
            "error",
            "-show_entries",
            "format=duration,size,bit_rate:stream=index,codec_type,codec_name,width,height,r_frame_rate,avg_frame_rate,pix_fmt,sample_rate,channels,bit_rate",
            "-of",
            "json",
            str(path),
        ],
        text=True,
    )
    data = json.loads(raw)
    fmt = data.get("format", {})
    streams = data.get("streams", [])
    v = next((s for s in streams if s.get("codec_type") == "video"), {})
    a = next((s for s in streams if s.get("codec_type") == "audio"), None)
    size_bytes = int(fmt.get("size") or path.stat().st_size)
    duration_s = float(fmt.get("duration") or 0.0)
    fps = parse_fraction(v.get("avg_frame_rate") or v.get("r_frame_rate") or "0/1")
    if fps <= 0:
        fps = parse_fraction(v.get("r_frame_rate") or "60/1")

    # Compute exact video & audio packet byte sums so video bitrate is accurate
    # even for containers like MKV/TS that omit stream bit_rate metadata.
    pkt_bytes = {"video": 0, "audio": 0}
    pkt_frames = {"video": 0, "audio": 0}
    pkt_out = subprocess.check_output(
        [
            ffprobe,
            "-v",
            "error",
            "-show_entries",
            "packet=codec_type,size",
            "-of",
            "csv=p=0",
            str(path),
        ],
        text=True,
    )
    for line in pkt_out.splitlines():
        parts = line.strip().split(",")
        if len(parts) == 2 and parts[0] in pkt_bytes and parts[1].isdigit():
            pkt_bytes[parts[0]] += int(parts[1])
            pkt_frames[parts[0]] += 1

    total_kbps = (size_bytes * 8.0 / duration_s / 1000.0) if duration_s > 0 else 0.0
    video_kbps = (
        (pkt_bytes["video"] * 8.0 / duration_s / 1000.0) if duration_s > 0 else 0.0
    )
    audio_kbps = (
        (pkt_bytes["audio"] * 8.0 / duration_s / 1000.0) if duration_s > 0 else 0.0
    )
    gb_per_hour = (
        (size_bytes / duration_s) * 3600.0 / BYTES_PER_DECIMAL_GB
        if duration_s > 0
        else 0.0
    )
    return {
        "path": str(path),
        "size_bytes": size_bytes,
        "duration_s": round(duration_s, 3),
        "width": int(v.get("width") or 0),
        "height": int(v.get("height") or 0),
        "fps": round(fps, 3),
        "pix_fmt": v.get("pix_fmt", ""),
        "video_codec": v.get("codec_name", ""),
        "audio_codec": a.get("codec_name", "") if a else "",
        "audio_sample_rate": int(a.get("sample_rate") or 0) if a else 0,
        "audio_channels": int(a.get("channels") or 0) if a else 0,
        "video_frames": pkt_frames["video"],
        "audio_packets": pkt_frames["audio"],
        "total_kbps": round(total_kbps, 1),
        "video_kbps": round(video_kbps, 1),
        "audio_kbps": round(audio_kbps, 1),
        "gb_per_hour": round(gb_per_hour, 3),
    }


def find_system_font() -> str | None:
    candidates = [
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
    ]
    for c in candidates:
        if Path(c).exists():
            return c
    for pattern in ("*dejavu*/share/fonts/truetype/*.ttf", "*liberation*/share/fonts/truetype/*.ttf"):
        for hit in sorted(Path("/nix/store").glob(pattern)):
            return str(hit)
    return None


def generate_synthetic_corpus(
    ffmpeg: str,
    out_dir: Path,
    duration: int,
    width: int,
    height: int,
    fps: int,
) -> dict[str, Path]:
    """Generate three deterministic H.264 + AAC source clips mimicking Kick streams."""
    out_dir.mkdir(parents=True, exist_ok=True)
    font = find_system_font()
    gop = fps * 2
    clips: dict[str, Path] = {}

    # 1. Talking: smooth organic background + subtle motion + slight sensor grain
    talking = out_dir / f"synthetic_talking_{height}p{fps}.mkv"
    talk_vf = (
        f"color=c=#1c2430:s={width}x{height}:r={fps}:d={duration}[bg];"
        f"testsrc2=s={width // 3}x{height // 2}:r={fps}:d={duration}[cam];"
        f"[bg][cam]overlay=x='(W-w)/2+12*sin(t*1.7)':y='(H-h)/2+6*cos(t*1.1)',"
        f"noise=alls=4:allf=t+u,format=yuv420p"
    )
    # 2. Gameplay: high-motion detailed pattern + moving overlay
    gameplay = out_dir / f"synthetic_gameplay_{height}p{fps}.mkv"
    game_vf = (
        f"testsrc2=s={width}x{height}:r={fps}:d={duration}[base];"
        f"mandelbrot=s={width // 2}x{height // 2}:r={fps}:maxiter=60[mb];"
        f"[base][mb]overlay=x='(W-w)/2+((W-w)/3)*sin(t*2.9)':y='(H-h)/2+((H-h)/3)*cos(t*2.3)',"
        f"hue=h='t*45',format=yuv420p"
    )
    # 3. Small text: dark desktop UI with dense high-contrast text (or crisp grid)
    small_text = out_dir / f"synthetic_small_text_{height}p{fps}.mkv"
    if font:
        lines = [
            f"drawtext=fontfile='{font}':fontsize={max(12, height // 64)}:fontcolor=#d8dee9:"
            f"x=24:y={24 + i * max(16, height // 40)}:"
            f"text='[row-{i:02d} f=%{{n}}] user_{i:02d} -> archival text sharpness 0123456789 ABCDEF abcdef'"
            for i in range(18)
        ]
        bar_h = max(16, height // 40)
        text_vf = (
            f"color=c=#11141a:s={width}x{height}:r={fps}:d={duration}[tbg];"
            f"color=c=#2e3440:s={width - 32}x{bar_h}:r={fps}:d={duration}[bar];"
            f"[tbg][bar]overlay=x=16:y='mod(t*48,H-{bar_h + 16})',"
            + ",".join(lines)
            + ",format=yuv420p"
        )
    else:
        text_vf = (
            f"color=c=#11141a:s={width}x{height}:r={fps}:d={duration},"
            f"drawgrid=w=16:h=16:t=1:c=#d8dee9@0.8[gbg];"
            f"color=c=#88c0d0:s=200x80:r={fps}:d={duration}[box];"
            f"[gbg][box]overlay=x='mod(t*120,W-200)':y=40,format=yuv420p"
        )

    specs = [
        ("talking", talking, talk_vf, "6000k"),
        ("gameplay", gameplay, game_vf, "8000k"),
        ("small_text", small_text, text_vf, "7500k"),
    ]
    for name, path, vf, br in specs:
        if not path.exists():
            cmd = [
                ffmpeg,
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                f"sine=f=440:r=48000:d={duration}",
                "-filter_complex",
                f"{vf}[vout]",
                "-map",
                "[vout]",
                "-map",
                "0:a",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-b:v",
                br,
                "-maxrate",
                br,
                "-bufsize",
                br,
                "-g",
                str(gop),
                "-keyint_min",
                str(gop),
                "-sc_threshold",
                "0",
                "-c:a",
                "aac",
                "-ac",
                "2",
                "-b:a",
                "160k",
                "-shortest",
                str(path),
            ]
            subprocess.run(cmd, check=True)
        clips[name] = path
    return clips


def normalize_input_mkv(ffmpeg: str, src: Path, dst: Path) -> Path:
    """Losslessly remux source video + primary audio to clean 0-based MKV.

    Copies H.264 and AAC packets without re-encoding, stripping non-AV data
    streams (such as Kick timed_id3) so encode jobs and reference quality
    metrics share exact frame indexing.
    """
    if dst.exists():
        return dst
    cmd = [
        ffmpeg,
        "-v",
        "error",
        "-y",
        "-i",
        str(src),
        "-map",
        "0:v:0",
        "-map",
        "0:a:0?",
        "-c",
        "copy",
        "-avoid_negative_ts",
        "make_zero",
        str(dst),
    ]
    subprocess.run(cmd, check=True)
    return dst


def build_encode_cmd(
    ffmpeg: str,
    profile: Profile,
    src: Path,
    dst: Path,
    fps: float,
    threads: int | None = None,
) -> list[str]:
    gop = max(1, round(fps * profile.gop_seconds))
    cmd = [
        ffmpeg,
        "-v",
        "error",
        "-y",
        "-i",
        str(src),
        "-map",
        "0:v:0",
        "-map",
        "0:a:0?",
        "-fps_mode",
        "passthrough",
        "-c:a",
        "copy",
    ]
    if profile.codec == "libsvtav1":
        params = []
        if threads is not None and threads > 0:
            params.append(f"lp={threads}")
        if profile.extra_params:
            params.append(profile.extra_params)
        cmd += [
            "-c:v",
            "libsvtav1",
            "-pix_fmt",
            profile.pix_fmt,
            "-preset",
            profile.preset,
            "-crf",
            str(profile.quality),
            "-g",
            str(gop),
        ]
        if params:
            cmd += ["-svtav1-params", ":".join(params)]
    elif profile.codec == "libx265":
        params = [f"keyint={gop}", "open-gop=0", "log-level=error"]
        if threads is not None and threads > 0:
            params.append(f"pools={threads}")
        if profile.extra_params:
            params.append(profile.extra_params)
        cmd += [
            "-c:v",
            "libx265",
            "-pix_fmt",
            profile.pix_fmt,
            "-preset",
            profile.preset,
            "-crf",
            str(profile.quality),
            "-x265-params",
            ":".join(params),
        ]
    elif profile.codec.endswith("_vaapi"):
        dev = profile.hw_device or "/dev/dri/renderD128"
        cmd = [
            ffmpeg,
            "-v",
            "error",
            "-y",
            "-vaapi_device",
            dev,
            "-i",
            str(src),
            "-map",
            "0:v:0",
            "-map",
            "0:a:0?",
            "-fps_mode",
            "passthrough",
            "-c:a",
            "copy",
            "-vf",
            "format=nv12,hwupload",
            "-c:v",
            profile.codec,
            "-qp",
            str(profile.quality),
            "-g",
            str(gop),
        ]
    else:
        raise ValueError(f"Unsupported codec: {profile.codec}")

    cmd += [
        "-flags",
        "+global_header",
        "-f",
        "matroska",
        "-write_crc32",
        "0",
        str(dst),
    ]
    return cmd


def run_with_rusage(cmd: list[str]) -> tuple[float, float, str]:
    """Run subprocess and return (wall_seconds, peak_rss_mib, stderr_text)."""
    t0 = time.monotonic()
    with tempfile.TemporaryFile(mode="w+t") as err_file:
        proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=err_file)
        _, status, rusage = os.wait4(proc.pid, 0)
        elapsed = time.monotonic() - t0
        err_file.seek(0)
        stderr = err_file.read()
        if not os.WIFEXITED(status) or os.WEXITSTATUS(status) != 0:
            code = os.WEXITSTATUS(status) if os.WIFEXITED(status) else -os.WTERMSIG(status)
            raise RuntimeError(f"Command failed (exit {code}): {' '.join(cmd)}\n{stderr}")
        peak_rss_mib = rusage.ru_maxrss / 1024.0  # Linux ru_maxrss is in KiB
        return elapsed, peak_rss_mib, stderr


def read_proc_rss_kib(pid: int) -> int:
    try:
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
    except OSError:
        return 0
    return 0


def evaluate_quality(
    ffmpeg: str,
    distorted: Path,
    reference: Path,
    has_xpsnr: bool,
    run_vmaf: bool,
    vmaf_subsample: int = 1,
    vmaf_threads: int = 0,
) -> dict[str, float | None]:
    """Compute SSIM, PSNR, XPSNR, and optionally VMAF between distorted and reference."""
    # Single decode pass for SSIM + PSNR (plus optional slow single-threaded XPSNR).
    # Align strictly by decoded frame index (setpts=N) so slight VFR/MKV ms rounding
    # never shifts frame comparisons.
    if has_xpsnr:
        fg = (
            "[0:v]setpts=N,split=3[d1][d2][d3];"
            "[1:v]setpts=N,split=3[r1][r2][r3];"
            "[d1][r1]ssim[s];[d2][r2]psnr[p];[d3][r3]xpsnr[x]"
        )
        maps = ["-map", "[s]", "-map", "[p]", "-map", "[x]"]
    else:
        fg = (
            "[0:v]setpts=N,split=2[d1][d2];"
            "[1:v]setpts=N,split=2[r1][r2];"
            "[d1][r1]ssim[s];[d2][r2]psnr[p]"
        )
        maps = ["-map", "[s]", "-map", "[p]"]

    cmd = [
        ffmpeg,
        "-hide_banner",
        "-i",
        str(distorted),
        "-i",
        str(reference),
        "-filter_complex",
        fg,
        *maps,
        "-f",
        "null",
        "-",
    ]
    proc = subprocess.run(cmd, capture_output=True, text=True, check=True)
    text = proc.stderr

    metrics: dict[str, float | None] = {
        "ssim_all": None,
        "ssim_db": None,
        "psnr_avg": None,
        "psnr_y": None,
        "xpsnr_y": None,
        "xpsnr_min": None,
        "vmaf": None,
    }

    m_ssim = re.search(r"SSIM .*All:([0-9.]+)\s*\(([0-9.inf]+)\)", text)
    if m_ssim:
        metrics["ssim_all"] = round(float(m_ssim.group(1)), 6)
        db = m_ssim.group(2)
        metrics["ssim_db"] = 99.99 if db == "inf" else round(float(db), 3)

    m_psnr = re.search(r"PSNR y:([0-9.inf]+).*average:([0-9.inf]+)", text)
    if m_psnr:
        y_val = m_psnr.group(1)
        avg_val = m_psnr.group(2)
        metrics["psnr_y"] = 99.99 if y_val == "inf" else round(float(y_val), 3)
        metrics["psnr_avg"] = 99.99 if avg_val == "inf" else round(float(avg_val), 3)

    m_xpsnr = re.search(
        r"XPSNR\s+y:\s*([0-9.inf]+)\s+u:\s*([0-9.inf]+)\s+v:\s*([0-9.inf]+).*minimum:\s*([0-9.inf]+)",
        text,
    )
    if m_xpsnr:
        xy = m_xpsnr.group(1)
        xm = m_xpsnr.group(4)
        metrics["xpsnr_y"] = 99.99 if xy == "inf" else round(float(xy), 3)
        metrics["xpsnr_min"] = 99.99 if xm == "inf" else round(float(xm), 3)

    if run_vmaf:
        n_thr = vmaf_threads if vmaf_threads > 0 else (os.cpu_count() or 4)
        vmaf_opts = f"n_threads={n_thr}:n_subsample={max(1, vmaf_subsample)}"
        vcmd = [
            ffmpeg,
            "-hide_banner",
            "-i",
            str(distorted),
            "-i",
            str(reference),
            "-filter_complex",
            f"[0:v]setpts=N[d];[1:v]setpts=N[r];[d][r]libvmaf={vmaf_opts}",
            "-f",
            "null",
            "-",
        ]
        vproc = subprocess.run(vcmd, capture_output=True, text=True, check=True)
        m_vmaf = re.search(r"VMAF score:\s*([0-9.]+)", vproc.stderr)
        if m_vmaf:
            metrics["vmaf"] = round(float(m_vmaf.group(1)), 3)

    return metrics


def benchmark_single(
    ffmpeg: str,
    ffprobe: str,
    profile: Profile,
    clip_name: str,
    src_path: Path,
    src_info: dict[str, object],
    out_dir: Path,
    threads: int | None,
    has_xpsnr: bool,
    run_vmaf: bool,
    vmaf_subsample: int,
    keep_outputs: bool,
) -> dict[str, object]:
    out_path = out_dir / f"{clip_name}__{profile.name}.mkv"
    cmd = build_encode_cmd(
        ffmpeg, profile, src_path, out_path, float(src_info["fps"]), threads=threads
    )
    elapsed_s, peak_rss_mib, _ = run_with_rusage(cmd)
    out_info = probe_media(ffprobe, out_path)
    quality = evaluate_quality(
        ffmpeg,
        out_path,
        src_path,
        has_xpsnr=has_xpsnr,
        run_vmaf=run_vmaf,
        vmaf_subsample=vmaf_subsample,
    )
    duration_s = float(src_info["duration_s"])
    frames = int(out_info["video_frames"] or src_info["video_frames"])
    encode_fps = frames / elapsed_s if elapsed_s > 0 else 0.0
    realtime_x = duration_s / elapsed_s if elapsed_s > 0 else 0.0
    src_size = int(src_info["size_bytes"])
    out_size = int(out_info["size_bytes"])
    size_ratio = out_size / src_size if src_size > 0 else 0.0

    # Frame-count and audio copy sanity checks
    video_frames_match = out_info["video_frames"] == src_info["video_frames"]
    audio_packets_match = out_info["audio_packets"] == src_info["audio_packets"]

    if not keep_outputs:
        out_path.unlink(missing_ok=True)

    return {
        "clip": clip_name,
        "profile": profile.name,
        "codec": profile.codec,
        "preset": profile.preset,
        "crf": profile.quality,
        "pix_fmt": profile.pix_fmt,
        "threads": threads,
        "wall_s": round(elapsed_s, 2),
        "encode_fps": round(encode_fps, 2),
        "realtime_x": round(realtime_x, 3),
        "peak_rss_mib": round(peak_rss_mib, 1),
        "out_size_bytes": out_size,
        "total_kbps": out_info["total_kbps"],
        "video_kbps": out_info["video_kbps"],
        "audio_kbps": out_info["audio_kbps"],
        "gb_per_hour": out_info["gb_per_hour"],
        "size_pct_of_source": round(size_ratio * 100.0, 1),
        "video_frames": frames,
        "video_frames_match": video_frames_match,
        "audio_packets_match": audio_packets_match,
        **quality,
    }


def benchmark_concurrent(
    ffmpeg: str,
    ffprobe: str,
    profile: Profile,
    clip_items: list[tuple[str, Path, dict[str, object]]],
    workers: int,
    threads_per_worker: int | None,
    out_dir: Path,
) -> dict[str, object]:
    """Run `workers` simultaneous encode jobs and measure aggregate throughput & RSS."""
    selected = [clip_items[i % len(clip_items)] for i in range(workers)]
    out_paths = [
        out_dir / f"conc{workers}_w{i}_{name}__{profile.name}.mkv"
        for i, (name, _, _) in enumerate(selected)
    ]
    cmds = [
        build_encode_cmd(
            ffmpeg,
            profile,
            src_path,
            out_paths[i],
            float(info["fps"]),
            threads=threads_per_worker,
        )
        for i, (_, src_path, info) in enumerate(selected)
    ]

    procs: dict[int, tuple[int, subprocess.Popen[bytes]]] = {}
    peak_live_rss_kib = 0
    stop_sampling = threading.Event()
    active_pids_lock = threading.Lock()
    active_pids: set[int] = set()

    def sampler() -> None:
        nonlocal peak_live_rss_kib
        while not stop_sampling.is_set():
            with active_pids_lock:
                pids = list(active_pids)
            total_kib = sum(read_proc_rss_kib(pid) for pid in pids)
            peak_live_rss_kib = max(peak_live_rss_kib, total_kib)
            stop_sampling.wait(0.25)

    per_worker: list[dict[str, object] | None] = [None] * workers
    with contextlib.ExitStack() as stack:
        err_files = [
            stack.enter_context(tempfile.TemporaryFile(mode="w+t"))
            for _ in range(workers)
        ]
        t0 = time.monotonic()
        for i, (cmd, ef) in enumerate(zip(cmds, err_files)):
            proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=ef)
            procs[proc.pid] = (i, proc)
            with active_pids_lock:
                active_pids.add(proc.pid)

        sampler_thread = threading.Thread(target=sampler, daemon=True)
        sampler_thread.start()

        try:
            remaining = dict(procs)
            while remaining:
                pid, status, rusage = os.wait4(-1, 0)
                if pid not in remaining:
                    continue
                i, _proc = remaining.pop(pid)
                with active_pids_lock:
                    active_pids.discard(pid)
                worker_elapsed = time.monotonic() - t0
                err_files[i].seek(0)
                stderr = err_files[i].read()
                if not os.WIFEXITED(status) or os.WEXITSTATUS(status) != 0:
                    raise RuntimeError(f"Concurrent worker {i} failed:\n{stderr}")
                clip_name, _, src_info = selected[i]
                dur = float(src_info["duration_s"])
                per_worker[i] = {
                    "worker": i,
                    "clip": clip_name,
                    "duration_s": dur,
                    "finish_s": round(worker_elapsed, 2),
                    "realtime_x": (
                        round(dur / worker_elapsed, 3) if worker_elapsed > 0 else 0.0
                    ),
                    "peak_rss_mib": round(rusage.ru_maxrss / 1024.0, 1),
                }
        finally:
            stop_sampling.set()
            sampler_thread.join(timeout=2.0)
            for p in out_paths:
                p.unlink(missing_ok=True)

    batch_wall_s = time.monotonic() - t0
    total_media_s = sum(float(w["duration_s"]) for w in per_worker)
    agg_realtime_x = total_media_s / batch_wall_s if batch_wall_s > 0 else 0.0
    sum_peak_rss_mib = sum(float(w["peak_rss_mib"]) for w in per_worker)

    return {
        "profile": profile.name,
        "workers": workers,
        "threads_per_worker": threads_per_worker,
        "clips": [c[0] for c in selected],
        "batch_wall_s": round(batch_wall_s, 2),
        "total_media_s": round(total_media_s, 2),
        "aggregate_realtime_x": round(agg_realtime_x, 3),
        "per_stream_realtime_x": round(agg_realtime_x / workers, 3),
        "sum_worker_peak_rss_mib": round(sum_peak_rss_mib, 1),
        "sampled_concurrent_rss_mib": round(peak_live_rss_kib / 1024.0, 1),
        "per_worker": per_worker,
    }


def daily_backlog_projection(
    aggregate_realtime_x: float,
    concurrent_channels: int,
    hours_per_channel_per_day: float,
    source_mbps: float = DEFAULT_SOURCE_MBPS,
) -> dict[str, object]:
    """Compute daily backlog and transient source disk peak for N concurrent channels."""
    incoming_stream_hours = concurrent_channels * hours_per_channel_per_day
    daily_capacity_stream_hours = 24.0 * aggregate_realtime_x
    sustainable_daily = incoming_stream_hours <= daily_capacity_stream_hours
    realtime_capable = aggregate_realtime_x >= concurrent_channels

    if realtime_capable:
        peak_backlog_stream_hours = 0.0
        drain_hours = 0.0
    else:
        peak_backlog_stream_hours = hours_per_channel_per_day * (
            concurrent_channels - aggregate_realtime_x
        )
        drain_hours = (
            peak_backlog_stream_hours / aggregate_realtime_x
            if aggregate_realtime_x > 0
            else math.inf
        )

    gb_per_source_hour = source_mbps * 1_000_000 / 8.0 * 3600.0 / BYTES_PER_DECIMAL_GB
    # Even when keeping up in real time, ~2 active 2-minute job windows per channel sit on disk
    min_window_gb = concurrent_channels * (4.0 / 60.0) * gb_per_source_hour
    peak_source_buffer_gb = max(
        min_window_gb, peak_backlog_stream_hours * gb_per_source_hour
    )

    return {
        "concurrent_channels": concurrent_channels,
        "hours_per_channel": hours_per_channel_per_day,
        "incoming_stream_hours": round(incoming_stream_hours, 2),
        "daily_capacity_stream_hours": round(daily_capacity_stream_hours, 2),
        "realtime_capable": realtime_capable,
        "sustainable_daily": sustainable_daily,
        "peak_backlog_stream_hours": round(peak_backlog_stream_hours, 2),
        "drain_hours_after_offline": (
            round(drain_hours, 2) if math.isfinite(drain_hours) else None
        ),
        "peak_source_buffer_gb": round(peak_source_buffer_gb, 2),
    }


def format_markdown_summary(report: dict[str, object]) -> str:
    lines = ["# Archival benchmark summary", ""]
    host = report["host"]
    lines.append(
        f"- CPU: `{host['cpu_model']}` ({host['logical_cpus']} logical CPUs), "
        f"RAM: `{host['mem_total_gib']} GiB`, Kernel: `{host['kernel']}`"
    )
    lines.append(f"- FFmpeg: `{report['ffmpeg']['version_line']}`")
    lines.append("")

    if report.get("clips"):
        lines.append("## Source clips")
        lines.append("")
        lines.append("| Clip | Resolution | FPS | Duration | Total kbps | Video kbps | Audio kbps | Source GB/h |")
        lines.append("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |")
        for name, info in report["clips"].items():
            lines.append(
                f"| {name} | {info['width']}x{info['height']} | {info['fps']} | "
                f"{info['duration_s']} s | {info['total_kbps']} | {info['video_kbps']} | "
                f"{info['audio_kbps']} | {info['gb_per_hour']} |"
            )
        lines.append("")

    if report.get("single_runs"):
        lines.append("## Single-job results")
        lines.append("")
        lines.append(
            "| Clip | Profile | Speed (fps) | RT (x) | Video kbps | Total GB/h | % Src | Peak RSS (MiB) | SSIM | PSNR (dB) | XPSNR-Y (dB) | VMAF |"
        )
        lines.append(
            "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
        )
        for r in report["single_runs"]:
            vmaf = f"{r['vmaf']:.2f}" if r.get("vmaf") is not None else "n/a"
            xpsnr = f"{r['xpsnr_y']:.2f}" if r.get("xpsnr_y") is not None else "n/a"
            ssim = f"{r['ssim_all']:.4f}" if r.get("ssim_all") is not None else "n/a"
            psnr = f"{r['psnr_avg']:.2f}" if r.get("psnr_avg") is not None else "n/a"
            lines.append(
                f"| {r['clip']} | {r['profile']} | {r['encode_fps']:.1f} | "
                f"{r['realtime_x']:.2f}x | {r['video_kbps']:.0f} | {r['gb_per_hour']:.2f} | "
                f"{r['size_pct_of_source']:.1f}% | {r['peak_rss_mib']:.0f} | "
                f"{ssim} | {psnr} | {xpsnr} | {vmaf} |"
            )
        lines.append("")

    if report.get("concurrent_runs"):
        lines.append("## Concurrent runs")
        lines.append("")
        lines.append(
            "| Profile | Workers | Thr/Worker | Batch wall | Agg RT | Per-stream RT | Sum Peak RSS | Live RSS Peak |"
        )
        lines.append(
            "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
        )
        for c in report["concurrent_runs"]:
            thr = str(c["threads_per_worker"]) if c["threads_per_worker"] else "auto"
            lines.append(
                f"| {c['profile']} | {c['workers']} | {thr} | {c['batch_wall_s']:.1f} s | "
                f"{c['aggregate_realtime_x']:.2f}x | {c['per_stream_realtime_x']:.2f}x | "
                f"{c['sum_worker_peak_rss_mib']:.0f} MiB | {c['sampled_concurrent_rss_mib']:.0f} MiB |"
            )
        lines.append("")

    return "\n".join(lines)


def parse_args(argv: list[str]) -> argparse.Namespace:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--ffmpeg", help="Path to ffmpeg binary (default: PATH)")
    p.add_argument("--ffprobe", help="Path to ffprobe binary (default: PATH)")
    p.add_argument(
        "--input",
        action="append",
        default=[],
        help="Input clip as name=path (repeatable)",
    )
    p.add_argument(
        "--generate-synthetic",
        action="store_true",
        help="Generate synthetic talking/gameplay/small_text H.264+AAC clips",
    )
    p.add_argument("--duration", type=int, default=120, help="Synthetic clip duration (s)")
    p.add_argument("--width", type=int, default=1920, help="Synthetic clip width")
    p.add_argument("--height", type=int, default=1080, help="Synthetic clip height")
    p.add_argument("--fps", type=int, default=60, help="Synthetic clip FPS")
    p.add_argument(
        "--smoke",
        action="store_true",
        help="Fast offline verification (2 s 640x360@30fps, 2 profiles, concurrency 2)",
    )
    p.add_argument(
        "--profiles",
        help="Comma-separated profile names (default: standard matrix, or 2 profiles in --smoke)",
    )
    p.add_argument(
        "--threads",
        type=int,
        default=None,
        help="Optional per-job thread cap (lp= for SVT-AV1, pools= for x265) for single runs",
    )
    p.add_argument(
        "--concurrency",
        default="",
        help="Comma-separated worker counts to test, e.g. '2,3'",
    )
    p.add_argument(
        "--concurrency-profiles",
        help="Comma-separated profile names for concurrent runs (default: all selected profiles)",
    )
    p.add_argument(
        "--concurrency-only",
        action="store_true",
        help="Skip single-job encodes and run only the --concurrency matrix",
    )
    p.add_argument(
        "--threads-per-worker",
        type=int,
        default=None,
        help="Optional thread cap per worker in concurrent runs (0 = auto-divide logical CPUs)",
    )
    p.add_argument(
        "--probe-hw",
        action="store_true",
        help="Probe hardware HEVC/AV1/H.264 encoders (VAAPI/NVENC/QSV)",
    )
    p.add_argument(
        "--xpsnr",
        action="store_true",
        help="Also compute single-threaded XPSNR (slow on long 1080p60 clips)",
    )
    p.add_argument(
        "--vmaf",
        action="store_true",
        help="Run libvmaf quality evaluation when supported by FFmpeg",
    )
    p.add_argument(
        "--vmaf-subsample",
        type=int,
        default=1,
        help="libvmaf n_subsample value (default: 1 = every frame)",
    )
    p.add_argument(
        "--keep-outputs",
        action="store_true",
        help="Keep encoded MKVs in --work-dir (useful for external VMAF evaluation)",
    )
    p.add_argument(
        "--score-pair",
        nargs=2,
        metavar=("DISTORTED", "REFERENCE"),
        help="Only score quality (SSIM/PSNR/XPSNR/+VMAF) of one distorted MKV against reference",
    )
    p.add_argument("--work-dir", help="Working directory (default: temporary directory)")
    p.add_argument("--json-out", help="Write full JSON report to this path")
    p.add_argument("--md-out", help="Write Markdown summary table to this path")
    p.add_argument("--list-profiles", action="store_true", help="List built-in profiles and exit")
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    if args.list_profiles:
        for name, prof in DEFAULT_PROFILES.items():
            print(f"{name:26s} {prof.codec:10s} preset={prof.preset:9s} crf={prof.quality} pix_fmt={prof.pix_fmt}")
        return 0

    ffmpeg = detect_tool(args.ffmpeg, "ffmpeg")
    ffprobe = detect_tool(args.ffprobe, "ffprobe")
    caps = ffmpeg_capabilities(ffmpeg)
    has_xpsnr = bool(caps["filters"]["xpsnr"]) and args.xpsnr
    has_vmaf = bool(caps["filters"]["libvmaf"])

    if args.score_pair:
        dist, ref = Path(args.score_pair[0]), Path(args.score_pair[1])
        scores = evaluate_quality(
            ffmpeg,
            dist,
            ref,
            has_xpsnr=has_xpsnr,
            run_vmaf=args.vmaf and has_vmaf,
            vmaf_subsample=args.vmaf_subsample,
        )
        print(json.dumps(scores, indent=2))
        return 0

    if args.smoke:
        args.generate_synthetic = True
        args.duration = 2
        args.width = 640
        args.height = 360
        args.fps = 30
        if not args.profiles:
            args.profiles = ",".join(SMOKE_PROFILE_NAMES)
        if not args.concurrency:
            args.concurrency = "2"
        args.probe_hw = True

    profile_names = (
        [x.strip() for x in args.profiles.split(",") if x.strip()]
        if args.profiles
        else STANDARD_PROFILE_NAMES
    )
    for name in profile_names:
        if name not in DEFAULT_PROFILES:
            raise SystemExit(f"Unknown profile: {name}")

    conc_counts = [int(x.strip()) for x in args.concurrency.split(",") if x.strip()]
    conc_profile_names = (
        [x.strip() for x in args.concurrency_profiles.split(",") if x.strip()]
        if args.concurrency_profiles
        else profile_names
    )

    tmp_ctx = (
        tempfile.TemporaryDirectory(prefix="ephemera-archival-bench-")
        if not args.work_dir
        else None
    )
    work_dir = Path(args.work_dir) if args.work_dir else Path(tmp_ctx.name)
    work_dir.mkdir(parents=True, exist_ok=True)

    try:
        report: dict[str, object] = {
            "host": host_info(),
            "ffmpeg": caps,
            "hw_probe": probe_hardware_encoders(ffmpeg) if args.probe_hw else [],
            "clips": {},
            "single_runs": [],
            "concurrent_runs": [],
            "backlog_projections": [],
        }

        raw_clips: dict[str, Path] = {}
        if args.generate_synthetic:
            raw_clips.update(
                generate_synthetic_corpus(
                    ffmpeg,
                    work_dir / "synthetic",
                    duration=args.duration,
                    width=args.width,
                    height=args.height,
                    fps=args.fps,
                )
            )
        for spec in args.input:
            if "=" not in spec:
                raise SystemExit(f"--input must be name=path, got {spec!r}")
            name, path_str = spec.split("=", 1)
            raw_clips[name.strip()] = Path(path_str.strip())

        if not raw_clips:
            raise SystemExit("Provide --input name=path, --generate-synthetic, or --smoke")

        norm_dir = work_dir / "normalized"
        norm_dir.mkdir(parents=True, exist_ok=True)
        out_dir = work_dir / "encoded"
        out_dir.mkdir(parents=True, exist_ok=True)

        clip_items: list[tuple[str, Path, dict[str, object]]] = []
        for name, raw_path in raw_clips.items():
            norm_path = normalize_input_mkv(ffmpeg, raw_path, norm_dir / f"{name}.mkv")
            info = probe_media(ffprobe, norm_path)
            report["clips"][name] = info
            clip_items.append((name, norm_path, info))

        run_vmaf = args.vmaf and has_vmaf
        if args.vmaf and not has_vmaf:
            print(
                "Note: FFmpeg binary has no libvmaf filter; computing SSIM/PSNR/XPSNR only.",
                file=sys.stderr,
            )

        if not args.concurrency_only:
            for clip_name, clip_path, clip_info in clip_items:
                for pname in profile_names:
                    prof = DEFAULT_PROFILES[pname]
                    res = benchmark_single(
                        ffmpeg,
                        ffprobe,
                        prof,
                        clip_name,
                        clip_path,
                        clip_info,
                        out_dir,
                        threads=args.threads,
                        has_xpsnr=has_xpsnr,
                        run_vmaf=run_vmaf,
                        vmaf_subsample=args.vmaf_subsample,
                        keep_outputs=args.keep_outputs,
                    )
                    report["single_runs"].append(res)
                    print(
                        f"[single] {clip_name:18s} {pname:24s} "
                        f"{res['encode_fps']:6.1f} fps ({res['realtime_x']:4.2f}x) "
                        f"{res['video_kbps']:6.0f} kbps ({res['gb_per_hour']:4.2f} GB/h) "
                        f"RSS={res['peak_rss_mib']:5.0f} MiB SSIM={res['ssim_all']} "
                        f"XPSNR={res['xpsnr_y']}",
                        flush=True,
                    )

        logical_cpus = int(report["host"]["logical_cpus"])
        for pname in conc_profile_names:
            prof = DEFAULT_PROFILES[pname]
            for workers in conc_counts:
                tpw = args.threads_per_worker
                if tpw == 0:
                    tpw = max(1, logical_cpus // workers)
                cres = benchmark_concurrent(
                    ffmpeg,
                    ffprobe,
                    prof,
                    clip_items,
                    workers=workers,
                    threads_per_worker=tpw,
                    out_dir=out_dir,
                )
                report["concurrent_runs"].append(cres)
                print(
                    f"[conc={workers}] {pname:24s} thr={tpw or 'auto':>4} "
                    f"agg={cres['aggregate_realtime_x']:4.2f}x "
                    f"per_stream={cres['per_stream_realtime_x']:4.2f}x "
                    f"sum_RSS={cres['sum_worker_peak_rss_mib']:6.0f} MiB "
                    f"live_RSS={cres['sampled_concurrent_rss_mib']:6.0f} MiB",
                    flush=True,
                )
                for hours in (4.0, 6.0, 8.0, 12.0, 24.0):
                    proj = daily_backlog_projection(
                        float(cres["aggregate_realtime_x"]),
                        concurrent_channels=workers,
                        hours_per_channel_per_day=hours,
                    )
                    proj["profile"] = pname
                    proj["threads_per_worker"] = tpw
                    report["backlog_projections"].append(proj)

        md = format_markdown_summary(report)
        if args.json_out:
            Path(args.json_out).write_text(json.dumps(report, indent=2) + "\n")
        if args.md_out:
            Path(args.md_out).write_text(md + "\n")
        if not args.md_out:
            print("\n" + md)
        return 0
    finally:
        if tmp_ctx is not None:
            tmp_ctx.cleanup()


if __name__ == "__main__":
    raise SystemExit(main())
