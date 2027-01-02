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
import hashlib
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
SVTAV1_LP_MIN = 1
SVTAV1_LP_MAX = 6
CACHE_HASH_WINDOW_BYTES = 65_536
BENCHMARK_FONT_ENV = "EPHEMERA_BENCHMARK_FONT"


class IncompleteEncodeError(RuntimeError):
    """Raised when an encode finishes with mismatched video frames or audio packets."""

    def __init__(self, message: str, record: dict[str, object]) -> None:
        super().__init__(message)
        self.record = record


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


def resolve_benchmark_font(explicit_font: str | None = None) -> Path:
    """Resolve the pinned font path for the deterministic synthetic text fixture."""
    raw = (
        explicit_font
        if explicit_font is not None
        else os.environ.get(BENCHMARK_FONT_ENV)
    )
    if not raw or not raw.strip():
        raise RuntimeError(
            f"Synthetic text fixture requires a pinned font via {BENCHMARK_FONT_ENV} "
            "(provided by `nix develop .#kick`) or --font /path/to/font.ttf"
        )
    font = Path(raw.strip())
    if not font.is_file():
        raise RuntimeError(f"Pinned benchmark font does not exist: {font}")
    return font


def _escape_drawtext_value(text: str) -> str:
    return text.replace("\\", "\\\\").replace(":", "\\:").replace("'", "\\'")


def validate_clip_label(label: str) -> str:
    """Validate an explicit --input clip label so it cannot carry path components."""
    cleaned = label.strip()
    separators = {"/", "\\", "\x00"}
    if os.sep:
        separators.add(os.sep)
    if os.altsep:
        separators.add(os.altsep)
    if (
        not cleaned
        or cleaned in {".", ".."}
        or any(sep in cleaned for sep in separators)
        or Path(cleaned).is_absolute()
        or Path(cleaned).name != cleaned
    ):
        raise ValueError(
            f"Clip label must be a non-empty plain name without path components, got {label!r}"
        )
    return cleaned


def safe_artifact_stem(label: str) -> str:
    """Derive a collision-resistant single-component filename stem from any label."""
    slug = re.sub(r"[^A-Za-z0-9_-]+", "_", label).strip("_")[:48] or "clip"
    digest = hashlib.sha256(label.encode("utf-8")).hexdigest()[:12]
    return f"{slug}-{digest}"


def artifact_path(directory: Path, stem: str, suffix: str = ".mkv") -> Path:
    """Build a file path guaranteed to stay directly inside `directory`."""
    base = directory.resolve()
    candidate = (base / f"{stem}{suffix}").resolve()
    if candidate.parent != base:
        raise ValueError(f"Refusing artifact path outside {base}: {candidate}")
    return directory / f"{stem}{suffix}"


def _cache_sidecar(path: Path) -> Path:
    return path.with_name(f"{path.name}.cache.json")


def _file_fingerprint(path: Path) -> dict[str, object]:
    resolved = path.resolve()
    st = resolved.stat()
    hasher = hashlib.sha256()
    with resolved.open("rb") as fh:
        hasher.update(fh.read(CACHE_HASH_WINDOW_BYTES))
        if st.st_size > CACHE_HASH_WINDOW_BYTES:
            fh.seek(max(0, st.st_size - CACHE_HASH_WINDOW_BYTES))
            hasher.update(fh.read(CACHE_HASH_WINDOW_BYTES))
    return {
        "resolved_path": str(resolved),
        "size": st.st_size,
        "mtime_ns": st.st_mtime_ns,
        "ino": st.st_ino,
        "edge_sha256": hasher.hexdigest(),
    }


def _cache_matches(path: Path, expected_key: dict[str, object]) -> bool:
    sidecar = _cache_sidecar(path)
    if not path.exists() or not sidecar.exists():
        return False
    try:
        stored = json.loads(sidecar.read_text())
    except (OSError, ValueError):
        return False
    return stored == expected_key


def _write_cache_key(path: Path, key: dict[str, object]) -> None:
    _cache_sidecar(path).write_text(json.dumps(key, sort_keys=True) + "\n")


def resolve_worker_parallelism(
    codec: str,
    logical_cpus: int,
    workers: int,
    requested: int | None,
) -> int | None:
    """Resolve codec-appropriate parallelism for single or concurrent workers.

    For SVT-AV1, `lp` is a discrete parallelism tier in 1..6 (not a raw CPU
    count). Automatic partitioning (`requested == 0`) maps per-worker logical
    CPUs onto conservative tiers 1..5, avoiding tier 6 (high-RAM 64+-core tier)
    and invalid values above 6. For x265, `pools` takes a direct thread count.
    """
    if requested is None:
        return None
    if requested < 0:
        raise ValueError(f"Parallelism value must be >= 0, got {requested}")

    if codec == "libsvtav1":
        if requested == 0:
            cpus_per_worker = max(1, logical_cpus // max(1, workers))
            if cpus_per_worker <= 2:
                return 1
            if cpus_per_worker <= 4:
                return 2
            if cpus_per_worker <= 8:
                return 3
            if cpus_per_worker <= 16:
                return 4
            return 5
        if not (SVTAV1_LP_MIN <= requested <= SVTAV1_LP_MAX):
            raise ValueError(
                f"SVT-AV1 lp tier must be in {SVTAV1_LP_MIN}..{SVTAV1_LP_MAX}, got {requested}"
            )
        return requested

    if codec == "libx265":
        if requested == 0:
            return max(1, logical_cpus // max(1, workers))
        return requested

    return None


def parse_svtav1_lp(stderr: str) -> int | None:
    m = re.search(r"Level of Parallelism:\s*(\d+)", stderr)
    return int(m.group(1)) if m else None


def format_parallelism_label(
    codec: str,
    configured: int | None,
    observed_lp: int | None = None,
) -> str:
    if codec == "libsvtav1":
        if configured is not None:
            return f"lp={configured}"
        if observed_lp is not None:
            return f"lp={observed_lp}(auto)"
        return "lp=auto"
    if codec == "libx265":
        return f"pools={configured}" if configured is not None else "pools=auto"
    return "hw"


def generate_synthetic_corpus(
    ffmpeg: str,
    out_dir: Path,
    duration: int,
    width: int,
    height: int,
    fps: int,
    font_path: str | None = None,
) -> dict[str, Path]:
    """Generate three deterministic H.264 + AAC source clips mimicking Kick streams."""
    font = resolve_benchmark_font(font_path)
    escaped_font = _escape_drawtext_value(str(font))
    font_fingerprint = _file_fingerprint(font)
    out_dir.mkdir(parents=True, exist_ok=True)
    gop = fps * 2
    clips: dict[str, Path] = {}

    # 1. Talking: smooth organic background + subtle motion + slight sensor grain
    talking = out_dir / f"synthetic_talking_{width}x{height}p{fps}_{duration}s.mkv"
    talk_vf = (
        f"color=c=#1c2430:s={width}x{height}:r={fps}:d={duration}[bg];"
        f"testsrc2=s={width // 3}x{height // 2}:r={fps}:d={duration}[cam];"
        f"[bg][cam]overlay=x='(W-w)/2+12*sin(t*1.7)':y='(H-h)/2+6*cos(t*1.1)',"
        f"noise=alls=4:allf=t+u,format=yuv420p"
    )
    # 2. Gameplay: high-motion detailed pattern + moving overlay
    gameplay = out_dir / f"synthetic_gameplay_{width}x{height}p{fps}_{duration}s.mkv"
    game_vf = (
        f"testsrc2=s={width}x{height}:r={fps}:d={duration}[base];"
        f"mandelbrot=s={width // 2}x{height // 2}:r={fps}:maxiter=60[mb];"
        f"[base][mb]overlay=x='(W-w)/2+((W-w)/3)*sin(t*2.9)':y='(H-h)/2+((H-h)/3)*cos(t*2.3)',"
        f"hue=h='t*45',format=yuv420p"
    )
    # 3. Small text: dark desktop UI with dense high-contrast text rendered with pinned font
    small_text = out_dir / f"synthetic_small_text_{width}x{height}p{fps}_{duration}s.mkv"
    lines = [
        f"drawtext=fontfile='{escaped_font}':fontsize={max(12, height // 64)}:fontcolor=#d8dee9:"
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

    specs = [
        ("talking", talking, talk_vf, "6000k"),
        ("gameplay", gameplay, game_vf, "8000k"),
        ("small_text", small_text, text_vf, "7500k"),
    ]
    for name, path, vf, br in specs:
        cache_key: dict[str, object] = {
            "kind": "synthetic",
            "name": name,
            "duration": duration,
            "width": width,
            "height": height,
            "fps": fps,
            "gop": gop,
            "bitrate": br,
            "font": font_fingerprint if name == "small_text" else None,
            "vf": vf,
        }
        if not _cache_matches(path, cache_key):
            _cache_sidecar(path).unlink(missing_ok=True)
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
            _write_cache_key(path, cache_key)
        clips[name] = path
    return clips


def normalize_input_mkv(ffmpeg: str, src: Path, dst: Path) -> Path:
    """Losslessly remux source video + primary audio to clean 0-based MKV.

    Copies H.264 and AAC packets without re-encoding, stripping non-AV data
    streams (such as Kick timed_id3) so encode jobs and reference quality
    metrics share exact frame indexing. Validates a sidecar cache key against
    the source file's identity so reusing --work-dir never serves stale media.
    """
    cache_key: dict[str, object] = {
        "kind": "normalized_mkv",
        "source": _file_fingerprint(src),
    }
    if _cache_matches(dst, cache_key):
        return dst
    _cache_sidecar(dst).unlink(missing_ok=True)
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
    _write_cache_key(dst, cache_key)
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
        if threads is not None:
            if not (SVTAV1_LP_MIN <= threads <= SVTAV1_LP_MAX):
                raise ValueError(
                    f"SVT-AV1 lp tier must be in {SVTAV1_LP_MIN}..{SVTAV1_LP_MAX}, got {threads}"
                )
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
    # Normalize both inputs to a common time base (AVTB) before assigning frame-index
    # timestamps (setpts=N) so framesync pairs identical frame indices across containers
    # with different native time bases (e.g. MP4 1/12800 vs MKV 1/1000).
    if has_xpsnr:
        fg = (
            "[0:v]settb=AVTB,setpts=N,split=3[d1][d2][d3];"
            "[1:v]settb=AVTB,setpts=N,split=3[r1][r2][r3];"
            "[d1][r1]ssim[s];[d2][r2]psnr[p];[d3][r3]xpsnr[x]"
        )
        maps = ["-map", "[s]", "-map", "[p]", "-map", "[x]"]
    else:
        fg = (
            "[0:v]settb=AVTB,setpts=N,split=2[d1][d2];"
            "[1:v]settb=AVTB,setpts=N,split=2[r1][r2];"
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
            f"[0:v]settb=AVTB,setpts=N[d];[1:v]settb=AVTB,setpts=N[r];[d][r]libvmaf={vmaf_opts}",
            "-f",
            "null",
            "-",
        ]
        vproc = subprocess.run(vcmd, capture_output=True, text=True, check=True)
        m_vmaf = re.search(r"VMAF score:\s*([0-9.]+)", vproc.stderr)
        if m_vmaf:
            metrics["vmaf"] = round(float(m_vmaf.group(1)), 3)
        if metrics["vmaf"] is None:
            raise RuntimeError("Failed to parse VMAF score from FFmpeg output")

    if metrics["ssim_all"] is None or metrics["psnr_avg"] is None:
        raise RuntimeError("Failed to parse SSIM/PSNR quality metrics from FFmpeg output")

    return metrics


def _check_encode_parity(
    out_info: dict[str, object],
    src_info: dict[str, object],
) -> tuple[bool, bool, str]:
    exp_v = int(src_info["video_frames"])
    act_v = int(out_info["video_frames"])
    exp_a = int(src_info["audio_packets"])
    act_a = int(out_info["audio_packets"])
    video_ok = exp_v > 0 and act_v == exp_v
    audio_ok = act_a == exp_a
    detail = (
        f"incomplete encode: video frames {act_v}/{exp_v}, "
        f"audio packets {act_a}/{exp_a}"
    )
    return video_ok, audio_ok, detail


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
    out_path = artifact_path(
        out_dir,
        f"{safe_artifact_stem(clip_name)}__{safe_artifact_stem(profile.name)}",
        ".mkv",
    )
    cmd = build_encode_cmd(
        ffmpeg, profile, src_path, out_path, float(src_info["fps"]), threads=threads
    )
    elapsed_s, peak_rss_mib, encode_stderr = run_with_rusage(cmd)
    out_info = probe_media(ffprobe, out_path)
    video_frames_match, audio_packets_match, parity_detail = _check_encode_parity(
        out_info, src_info
    )
    if not (video_frames_match and audio_packets_match):
        out_path.unlink(missing_ok=True)
        raise IncompleteEncodeError(
            f"{clip_name} ({profile.name}): {parity_detail}",
            record={
                "kind": "single",
                "valid": False,
                "clip": clip_name,
                "profile": profile.name,
                "codec": profile.codec,
                "video_frames": int(out_info["video_frames"]),
                "expected_video_frames": int(src_info["video_frames"]),
                "audio_packets": int(out_info["audio_packets"]),
                "expected_audio_packets": int(src_info["audio_packets"]),
                "video_frames_match": video_frames_match,
                "audio_packets_match": audio_packets_match,
                "error": parity_detail,
            },
        )

    try:
        quality = evaluate_quality(
            ffmpeg,
            out_path,
            src_path,
            has_xpsnr=has_xpsnr,
            run_vmaf=run_vmaf,
            vmaf_subsample=vmaf_subsample,
        )
    except Exception:
        out_path.unlink(missing_ok=True)
        raise

    duration_s = float(src_info["duration_s"])
    frames = int(out_info["video_frames"])
    encode_fps = frames / elapsed_s if elapsed_s > 0 else 0.0
    realtime_x = duration_s / elapsed_s if elapsed_s > 0 else 0.0
    src_size = int(src_info["size_bytes"])
    out_size = int(out_info["size_bytes"])
    size_ratio = out_size / src_size if src_size > 0 else 0.0
    observed_lp = (
        parse_svtav1_lp(encode_stderr) if profile.codec == "libsvtav1" else None
    )
    effective_lp = (
        observed_lp if observed_lp is not None else threads
    ) if profile.codec == "libsvtav1" else None
    parallelism = format_parallelism_label(profile.codec, threads, observed_lp)

    if not keep_outputs:
        out_path.unlink(missing_ok=True)

    return {
        "valid": True,
        "clip": clip_name,
        "profile": profile.name,
        "codec": profile.codec,
        "preset": profile.preset,
        "crf": profile.quality,
        "pix_fmt": profile.pix_fmt,
        "threads": threads,
        "svtav1_lp_tier": effective_lp,
        "parallelism": parallelism,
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
        "audio_packets": int(out_info["audio_packets"]),
        "video_frames_match": True,
        "audio_packets_match": True,
        **quality,
    }


def _terminate_and_reap(
    remaining: dict[int, tuple[int, subprocess.Popen[bytes]]],
    grace_seconds: float = 2.0,
) -> None:
    """Terminate and reap all remaining child processes before cleanup."""
    if not remaining:
        return
    for _i, proc in remaining.values():
        with contextlib.suppress(ProcessLookupError, OSError):
            proc.terminate()

    deadline = time.monotonic() + grace_seconds
    while remaining and time.monotonic() < deadline:
        for pid in list(remaining):
            try:
                waited_pid, _status, _rusage = os.wait4(pid, os.WNOHANG)
            except ChildProcessError:
                remaining.pop(pid, None)
                continue
            if waited_pid == pid:
                remaining.pop(pid, None)
        if remaining:
            time.sleep(0.02)

    for _i, proc in remaining.values():
        with contextlib.suppress(ProcessLookupError, OSError):
            proc.kill()
    for pid in list(remaining):
        with contextlib.suppress(ChildProcessError):
            os.wait4(pid, 0)
        remaining.pop(pid, None)


def _run_concurrent_commands(
    cmds: list[list[str]],
    out_paths: list[Path],
    grace_seconds: float = 2.0,
    spawned_pids_out: list[int] | None = None,
    keep_outputs: bool = False,
) -> tuple[float, int, list[tuple[float, float, str]]]:
    """Launch commands concurrently, sample live RSS, and reap all workers on failure.

    Returns (batch_wall_s, peak_live_rss_kib, [(finish_s, peak_rss_mib, stderr), ...]).
    """
    workers = len(cmds)
    remaining: dict[int, tuple[int, subprocess.Popen[bytes]]] = {}
    peak_live_rss_kib = 0
    stop_sampling = threading.Event()
    active_pids_lock = threading.Lock()
    active_pids: set[int] = set()
    sampler_thread: threading.Thread | None = None
    results: list[tuple[float, float, str] | None] = [None] * workers

    def sampler() -> None:
        nonlocal peak_live_rss_kib
        while not stop_sampling.is_set():
            with active_pids_lock:
                pids = list(active_pids)
            total_kib = sum(read_proc_rss_kib(pid) for pid in pids)
            peak_live_rss_kib = max(peak_live_rss_kib, total_kib)
            stop_sampling.wait(0.25)

    with contextlib.ExitStack() as stack:
        err_files = [
            stack.enter_context(tempfile.TemporaryFile(mode="w+t"))
            for _ in range(workers)
        ]
        t0 = time.monotonic()
        succeeded = False
        try:
            for i, (cmd, ef) in enumerate(zip(cmds, err_files)):
                proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=ef)
                remaining[proc.pid] = (i, proc)
                if spawned_pids_out is not None:
                    spawned_pids_out.append(proc.pid)
                with active_pids_lock:
                    active_pids.add(proc.pid)

            sampler_thread = threading.Thread(target=sampler, daemon=True)
            sampler_thread.start()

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
                results[i] = (worker_elapsed, rusage.ru_maxrss / 1024.0, stderr)
            succeeded = True
        finally:
            stop_sampling.set()
            if sampler_thread is not None:
                sampler_thread.join(timeout=2.0)
            _terminate_and_reap(remaining, grace_seconds=grace_seconds)
            with active_pids_lock:
                active_pids.clear()
            if not (succeeded and keep_outputs):
                for p in out_paths:
                    p.unlink(missing_ok=True)

    batch_wall_s = time.monotonic() - t0
    return batch_wall_s, peak_live_rss_kib, [r for r in results if r is not None]


def benchmark_concurrent(
    ffmpeg: str,
    ffprobe: str,
    profile: Profile,
    clip_items: list[tuple[str, Path, dict[str, object]]],
    workers: int,
    threads_per_worker: int | None,
    out_dir: Path,
    keep_outputs: bool = False,
) -> dict[str, object]:
    """Run `workers` simultaneous encode jobs, verify parity, and measure throughput & RSS."""
    if workers <= 0:
        raise ValueError(f"workers must be >= 1, got {workers}")
    selected = [clip_items[i % len(clip_items)] for i in range(workers)]
    out_paths = [
        artifact_path(
            out_dir,
            f"conc{workers}_w{i}_{safe_artifact_stem(name)}__{safe_artifact_stem(profile.name)}",
            ".mkv",
        )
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

    # Retain outputs until every worker's frame and audio packet parity is verified.
    batch_wall_s, peak_live_rss_kib, worker_runs = _run_concurrent_commands(
        cmds, out_paths, keep_outputs=True
    )
    parity_verified = False
    try:
        per_worker: list[dict[str, object]] = []
        observed_lps: list[int] = []
        parity_errors: list[str] = []
        for i, (worker_elapsed, peak_rss_mib, stderr) in enumerate(worker_runs):
            clip_name, _, src_info = selected[i]
            dur = float(src_info["duration_s"])
            out_info = probe_media(ffprobe, out_paths[i])
            v_ok, a_ok, parity_detail = _check_encode_parity(out_info, src_info)
            if not (v_ok and a_ok):
                parity_errors.append(f"worker {i} ({clip_name}): {parity_detail}")
            if profile.codec == "libsvtav1":
                obs = parse_svtav1_lp(stderr)
                if obs is not None:
                    observed_lps.append(obs)
            per_worker.append(
                {
                    "worker": i,
                    "clip": clip_name,
                    "duration_s": dur,
                    "finish_s": round(worker_elapsed, 2),
                    "realtime_x": (
                        round(dur / worker_elapsed, 3) if worker_elapsed > 0 else 0.0
                    ),
                    "peak_rss_mib": round(peak_rss_mib, 1),
                    "video_frames": int(out_info["video_frames"]),
                    "expected_video_frames": int(src_info["video_frames"]),
                    "audio_packets": int(out_info["audio_packets"]),
                    "expected_audio_packets": int(src_info["audio_packets"]),
                    "video_frames_match": v_ok,
                    "audio_packets_match": a_ok,
                }
            )
        if parity_errors:
            joined = "; ".join(parity_errors)
            raise IncompleteEncodeError(
                f"{profile.name} (workers={workers}): {joined}",
                record={
                    "kind": "concurrent",
                    "valid": False,
                    "profile": profile.name,
                    "codec": profile.codec,
                    "workers": workers,
                    "clips": [c[0] for c in selected],
                    "per_worker": per_worker,
                    "video_frames_match": all(
                        bool(w["video_frames_match"]) for w in per_worker
                    ),
                    "audio_packets_match": all(
                        bool(w["audio_packets_match"]) for w in per_worker
                    ),
                    "error": joined,
                },
            )
        parity_verified = True
    finally:
        if not (parity_verified and keep_outputs):
            for p in out_paths:
                p.unlink(missing_ok=True)

    observed_lp = observed_lps[0] if observed_lps else None
    effective_lp = (
        observed_lp if observed_lp is not None else threads_per_worker
    ) if profile.codec == "libsvtav1" else None
    parallelism = format_parallelism_label(
        profile.codec, threads_per_worker, observed_lp
    )

    total_media_s = sum(float(w["duration_s"]) for w in per_worker)
    agg_realtime_x = total_media_s / batch_wall_s if batch_wall_s > 0 else 0.0
    sum_peak_rss_mib = sum(float(w["peak_rss_mib"]) for w in per_worker)

    return {
        "valid": True,
        "profile": profile.name,
        "codec": profile.codec,
        "workers": workers,
        "threads_per_worker": threads_per_worker,
        "svtav1_lp_tier": effective_lp,
        "parallelism": parallelism,
        "clips": [c[0] for c in selected],
        "batch_wall_s": round(batch_wall_s, 2),
        "total_media_s": round(total_media_s, 2),
        "aggregate_realtime_x": round(agg_realtime_x, 3),
        "per_stream_realtime_x": round(agg_realtime_x / workers, 3),
        "sum_worker_peak_rss_mib": round(sum_peak_rss_mib, 1),
        "sampled_concurrent_rss_mib": round(peak_live_rss_kib / 1024.0, 1),
        "video_frames_match": True,
        "audio_packets_match": True,
        "per_worker": per_worker,
    }


def daily_backlog_projection(
    aggregate_realtime_x: float,
    concurrent_channels: int,
    hours_per_channel_per_day: float,
    source_mbps: float = DEFAULT_SOURCE_MBPS,
) -> dict[str, object]:
    """Compute daily backlog and transient source disk peak for N concurrent channels."""
    if concurrent_channels <= 0:
        raise ValueError(
            f"concurrent_channels must be >= 1, got {concurrent_channels}"
        )
    if not (0.0 <= hours_per_channel_per_day <= 24.0):
        raise ValueError(
            f"hours_per_channel_per_day must be in 0..24, got {hours_per_channel_per_day}"
        )
    if aggregate_realtime_x < 0.0:
        raise ValueError(
            f"aggregate_realtime_x must be >= 0, got {aggregate_realtime_x}"
        )

    incoming_stream_hours = concurrent_channels * hours_per_channel_per_day
    daily_capacity_stream_hours = 24.0 * aggregate_realtime_x
    offline_hours = max(0.0, 24.0 - hours_per_channel_per_day)
    sustainable_daily = incoming_stream_hours <= daily_capacity_stream_hours + 1e-9
    realtime_capable = aggregate_realtime_x >= concurrent_channels

    if realtime_capable:
        first_day_peak_backlog_stream_hours = 0.0
        first_day_drain_hours = 0.0
    else:
        first_day_peak_backlog_stream_hours = hours_per_channel_per_day * (
            concurrent_channels - aggregate_realtime_x
        )
        first_day_drain_hours = (
            first_day_peak_backlog_stream_hours / aggregate_realtime_x
            if aggregate_realtime_x > 0
            else math.inf
        )

    gb_per_source_hour = source_mbps * 1_000_000 / 8.0 * 3600.0 / BYTES_PER_DECIMAL_GB
    # Even when keeping up in real time, ~2 active 2-minute job windows per channel sit on disk
    min_window_gb = concurrent_channels * (4.0 / 60.0) * gb_per_source_hour
    first_day_peak_source_buffer_gb = max(
        min_window_gb, first_day_peak_backlog_stream_hours * gb_per_source_hour
    )

    daily_growth_stream_hours = (
        0.0
        if sustainable_daily
        else max(0.0, incoming_stream_hours - daily_capacity_stream_hours)
    )
    daily_growth_gb = daily_growth_stream_hours * gb_per_source_hour
    unbounded_backlog = not sustainable_daily

    return {
        "concurrent_channels": concurrent_channels,
        "hours_per_channel": hours_per_channel_per_day,
        "offline_hours_per_day": round(offline_hours, 2),
        "incoming_stream_hours": round(incoming_stream_hours, 2),
        "daily_capacity_stream_hours": round(daily_capacity_stream_hours, 2),
        "realtime_capable": realtime_capable,
        "sustainable_daily": sustainable_daily,
        "unbounded_backlog": unbounded_backlog,
        "daily_backlog_growth_stream_hours": round(daily_growth_stream_hours, 2),
        "daily_backlog_growth_gb": round(daily_growth_gb, 2),
        "first_day_peak_backlog_stream_hours": round(
            first_day_peak_backlog_stream_hours, 2
        ),
        "first_day_drain_hours_if_no_next_day": (
            round(first_day_drain_hours, 2)
            if math.isfinite(first_day_drain_hours)
            else None
        ),
        "first_day_peak_source_buffer_gb": round(first_day_peak_source_buffer_gb, 2),
        "peak_backlog_stream_hours": (
            round(first_day_peak_backlog_stream_hours, 2)
            if sustainable_daily
            else None
        ),
        "drain_hours_after_offline": (
            round(first_day_drain_hours, 2)
            if sustainable_daily and math.isfinite(first_day_drain_hours)
            else None
        ),
        "peak_source_buffer_gb": (
            round(first_day_peak_source_buffer_gb, 2) if sustainable_daily else None
        ),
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

    if report.get("hw_probe"):
        lines.append("## Hardware encoder probe")
        lines.append("")
        lines.append("| Encoder | Available | Device | Detail |")
        lines.append("| --- | --- | --- | --- |")
        for probe in report["hw_probe"]:
            avail = "yes" if probe.get("available") else "no"
            dev = f"`{probe['device']}`" if probe.get("device") else "—"
            detail = str(probe.get("detail") or "").replace("|", "\\|")
            lines.append(f"| `{probe['encoder']}` | {avail} | {dev} | {detail} |")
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

    valid_single = [
        r
        for r in report.get("single_runs", [])
        if r.get("valid", True)
        and r.get("video_frames_match", True)
        and r.get("audio_packets_match", True)
    ]
    invalid_from_lists = [
        r
        for r in report.get("single_runs", [])
        if r not in valid_single
    ] + [
        c
        for c in report.get("concurrent_runs", [])
        if not (
            c.get("valid", True)
            and c.get("video_frames_match", True)
            and c.get("audio_packets_match", True)
        )
    ]
    valid_concurrent = [
        c
        for c in report.get("concurrent_runs", [])
        if c.get("valid", True)
        and c.get("video_frames_match", True)
        and c.get("audio_packets_match", True)
    ]

    if valid_single:
        lines.append("## Single-job results")
        lines.append("")
        lines.append(
            "| Clip | Profile | Speed (fps) | RT (x) | Video kbps | Total GB/h | % Src | Peak RSS (MiB) | SSIM | PSNR (dB) | XPSNR-Y (dB) | VMAF |"
        )
        lines.append(
            "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
        )
        for r in valid_single:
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

    if valid_concurrent:
        lines.append("## Concurrent runs")
        lines.append("")
        lines.append(
            "| Profile | Workers | Parallelism | Batch wall | Agg RT | Per-stream RT | Sum Peak RSS | Live RSS Peak |"
        )
        lines.append(
            "| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: |"
        )
        for c in valid_concurrent:
            par = str(c.get("parallelism") or c["threads_per_worker"] or "auto")
            lines.append(
                f"| {c['profile']} | {c['workers']} | {par} | {c['batch_wall_s']:.1f} s | "
                f"{c['aggregate_realtime_x']:.2f}x | {c['per_stream_realtime_x']:.2f}x | "
                f"{c['sum_worker_peak_rss_mib']:.0f} MiB | {c['sampled_concurrent_rss_mib']:.0f} MiB |"
            )
        lines.append("")

    if report.get("backlog_projections"):
        lines.append("## Daily backlog projections")
        lines.append("")
        lines.append(
            "| Profile | Schedule | Incoming / day | Sustainable? | Steady-state peak backlog | Drain after offline | Steady-state peak source disk | First-day peak / growth |"
        )
        lines.append("| --- | --- | ---: | --- | --- | --- | --- | --- |")
        for proj in report["backlog_projections"]:
            sched = f"{proj['concurrent_channels']} ch × {proj['hours_per_channel']:g} h/day"
            if proj["sustainable_daily"]:
                sust_str = "yes"
                peak_bl = f"{proj['peak_backlog_stream_hours']:.2f} h"
                drain_str = (
                    f"{proj['drain_hours_after_offline']:.2f} h"
                    if proj["drain_hours_after_offline"] is not None
                    else "—"
                )
                peak_gb = f"{proj['peak_source_buffer_gb']:.2f} GB"
                day1_str = f"{proj['first_day_peak_source_buffer_gb']:.2f} GB (+0.00 GB/d)"
            else:
                growth_h = proj.get("daily_backlog_growth_stream_hours", 0.0)
                growth_gb = proj.get("daily_backlog_growth_gb", 0.0)
                sust_str = f"**no** (+{growth_h:.2f} h/d)"
                peak_bl = "unbounded"
                drain_str = "never drains"
                peak_gb = "unbounded"
                day1_str = (
                    f"{proj['first_day_peak_backlog_stream_hours']:.2f} h / "
                    f"{proj['first_day_peak_source_buffer_gb']:.2f} GB day 1 "
                    f"(+{growth_gb:.2f} GB/d)"
                )
            lines.append(
                f"| {proj.get('profile', '—')} | {sched} | {proj['incoming_stream_hours']:.2f} h | "
                f"{sust_str} | {peak_bl} | {drain_str} | {peak_gb} | {day1_str} |"
            )
        lines.append("")

    failed_all = list(report.get("failed_runs", [])) + invalid_from_lists
    if failed_all:
        lines.append("## Failed / incomplete encodes")
        lines.append("")
        lines.append("| Mode | Target | Profile | Detail |")
        lines.append("| --- | --- | --- | --- |")
        for f in failed_all:
            mode = str(f.get("kind") or ("concurrent" if "workers" in f else "single"))
            target = str(
                f.get("clip")
                or f"{f.get('workers', '?')} workers ({', '.join(f.get('clips', []))})"
            )
            detail = str(f.get("error") or "incomplete encode").replace("|", "\\|")
            lines.append(f"| {mode} | {target} | {f.get('profile', '—')} | INVALID: {detail} |")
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
        "--font",
        default=None,
        help=(
            f"Pinned TTF font path for synthetic small_text fixture "
            f"(default: ${BENCHMARK_FONT_ENV} from `nix develop .#kick`)"
        ),
    )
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
        help=(
            "Optional parallelism per worker in concurrent runs: "
            "explicit lp tier (1..6) for SVT-AV1 or pools for x265; "
            "0 selects codec-specific automatic partitioning (SVT-AV1 tiers 1..5, x265 logical_cpus//workers)"
        ),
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
        help="Keep encoded MKVs in WORK_DIR/encoded or print a separate output directory if --work-dir is omitted",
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
    p.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline regression tests for caching, SVT-AV1 parallelism tiers, and worker cleanup",
    )
    return p.parse_args(argv)


def _assert_pid_reaped(pid: int) -> None:
    try:
        os.waitpid(pid, os.WNOHANG)
    except ChildProcessError:
        pass
    else:
        raise AssertionError(f"PID {pid} was still waitable (not reaped)")
    if Path(f"/proc/{pid}").exists():
        raise AssertionError(f"PID {pid} still exists in /proc")


def run_self_tests(
    ffmpeg: str,
    ffprobe: str,
    font_path: str | None = None,
) -> None:
    """Offline regression suite covering work-dir caching, SVT-AV1 tiers, and failure cleanup."""
    # 1. SVT-AV1 parallelism tier selection vs x265 pools
    assert resolve_worker_parallelism("libsvtav1", 12, 2, 0) == 3
    assert resolve_worker_parallelism("libsvtav1", 12, 3, 0) == 2
    assert resolve_worker_parallelism("libsvtav1", 16, 2, 0) == 3
    assert resolve_worker_parallelism("libsvtav1", 16, 3, 0) == 3
    assert resolve_worker_parallelism("libsvtav1", 32, 2, 0) == 4
    assert resolve_worker_parallelism("libsvtav1", 64, 2, 0) == 5
    assert resolve_worker_parallelism("libsvtav1", 4, 2, 0) == 1
    assert resolve_worker_parallelism("libsvtav1", 12, 2, 4) == 4
    assert resolve_worker_parallelism("libsvtav1", 12, 2, None) is None
    for bad in (7, 8, -1):
        try:
            resolve_worker_parallelism("libsvtav1", 16, 2, bad)
        except ValueError:
            pass
        else:
            raise AssertionError(f"Expected ValueError for SVT-AV1 lp={bad}")
    assert resolve_worker_parallelism("libx265", 12, 2, 0) == 6
    assert resolve_worker_parallelism("libx265", 12, 3, 0) == 4
    assert resolve_worker_parallelism("libx265", 16, 2, 0) == 8
    assert parse_svtav1_lp("Svt[info]: Level of Parallelism: 5\n") == 5
    assert format_parallelism_label("libsvtav1", None, 5) == "lp=5(auto)"
    assert format_parallelism_label("libsvtav1", 3, 3) == "lp=3"
    assert format_parallelism_label("libx265", 6) == "pools=6"
    svt_cmd = build_encode_cmd(
        ffmpeg, DEFAULT_PROFILES["svtav1-p8-crf46"], Path("in.mkv"), Path("out.mkv"), 60.0, threads=3
    )
    assert "-svtav1-params" in svt_cmd and "lp=3" in svt_cmd[svt_cmd.index("-svtav1-params") + 1]
    x265_cmd = build_encode_cmd(
        ffmpeg, DEFAULT_PROFILES["x265-veryfast-crf28"], Path("in.mkv"), Path("out.mkv"), 60.0, threads=6
    )
    assert "pools=6" in x265_cmd[x265_cmd.index("-x265-params") + 1]
    print("self-test parallelism-tiers: PASS")

    with tempfile.TemporaryDirectory(prefix="ephemera-archival-selftest-") as tmp:
        root = Path(tmp)

        # 2. Stale cache prevention for both normalized inputs and synthetic corpus
        src_a = root / "src_a.mkv"
        src_b = root / "src_b.mkv"
        for dur, dst in ((1, src_a), (2, src_b)):
            subprocess.run(
                [
                    ffmpeg,
                    "-v",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    f"testsrc2=s=160x90:r=15:d={dur}",
                    "-f",
                    "lavfi",
                    "-i",
                    f"sine=f=440:r=48000:d={dur}",
                    "-c:v",
                    "libx264",
                    "-preset",
                    "ultrafast",
                    "-c:a",
                    "aac",
                    "-shortest",
                    str(dst),
                ],
                check=True,
            )

        norm_dst = root / "normalized" / "gameplay.mkv"
        norm_dst.parent.mkdir(parents=True, exist_ok=True)
        normalize_input_mkv(ffmpeg, src_a, norm_dst)
        info_a = probe_media(ffprobe, norm_dst)
        assert 0.8 <= float(info_a["duration_s"]) <= 1.3, info_a
        mtime_first = norm_dst.stat().st_mtime_ns
        # Identical source reuses cache
        normalize_input_mkv(ffmpeg, src_a, norm_dst)
        assert norm_dst.stat().st_mtime_ns == mtime_first
        # Changing source path under the same clip name must regenerate, not serve stale cache
        normalize_input_mkv(ffmpeg, src_b, norm_dst)
        info_b = probe_media(ffprobe, norm_dst)
        assert 1.8 <= float(info_b["duration_s"]) <= 2.3, info_b
        # Overwriting src_a in place with src_b bytes must also invalidate cache
        normalize_input_mkv(ffmpeg, src_a, norm_dst)
        assert float(probe_media(ffprobe, norm_dst)["duration_s"]) <= 1.3
        shutil.copyfile(src_b, src_a)
        normalize_input_mkv(ffmpeg, src_a, norm_dst)
        assert float(probe_media(ffprobe, norm_dst)["duration_s"]) >= 1.8

        syn_dir = root / "synthetic"
        clips_1 = generate_synthetic_corpus(
            ffmpeg,
            syn_dir,
            duration=1,
            width=160,
            height=90,
            fps=15,
            font_path=font_path,
        )
        t_mtime = clips_1["talking"].stat().st_mtime_ns
        clips_1_repeat = generate_synthetic_corpus(
            ffmpeg,
            syn_dir,
            duration=1,
            width=160,
            height=90,
            fps=15,
            font_path=font_path,
        )
        assert clips_1_repeat["talking"].stat().st_mtime_ns == t_mtime
        # Changing duration (or width) with same height/fps must produce fresh media
        clips_2 = generate_synthetic_corpus(
            ffmpeg,
            syn_dir,
            duration=2,
            width=160,
            height=90,
            fps=15,
            font_path=font_path,
        )
        syn_dur = float(probe_media(ffprobe, clips_2["talking"])["duration_s"])
        assert 1.8 <= syn_dur <= 2.3, syn_dur
        print("self-test workdir-cache-invalidation: PASS")

        # 3a. Mid-run failure terminates (and escalates to SIGKILL if needed) & reaps
        # surviving worker before removing outputs
        out0 = root / "out0.mkv"
        out1 = root / "out1.mkv"
        out0.write_bytes(b"partial0")
        out1.write_bytes(b"partial1")
        sleeper_code = "import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); time.sleep(30)"
        fail_code = "import sys, time; time.sleep(0.15); sys.exit(2)"
        spawned_mid: list[int] = []
        t0 = time.monotonic()
        try:
            _run_concurrent_commands(
                [[sys.executable, "-c", fail_code], [sys.executable, "-c", sleeper_code]],
                [out0, out1],
                grace_seconds=0.15,
                spawned_pids_out=spawned_mid,
                keep_outputs=True,
            )
        except RuntimeError:
            pass
        else:
            raise AssertionError("Expected RuntimeError when worker 0 fails")
        assert time.monotonic() - t0 < 5.0
        assert len(spawned_mid) == 2
        for pid in spawned_mid:
            _assert_pid_reaped(pid)
        assert not out0.exists() and not out1.exists()
        print("self-test concurrent-midrun-cleanup: PASS")

        # 3b. Partial startup failure terminates & reaps already-launched workers
        out2 = root / "out2.mkv"
        out3 = root / "out3.mkv"
        out2.write_bytes(b"partial2")
        spawned_partial: list[int] = []
        t0 = time.monotonic()
        try:
            _run_concurrent_commands(
                [
                    [sys.executable, "-c", "import time; time.sleep(30)"],
                    ["/nonexistent/ephemera-missing-encoder-binary"],
                ],
                [out2, out3],
                grace_seconds=0.5,
                spawned_pids_out=spawned_partial,
            )
        except OSError:
            pass
        else:
            raise AssertionError("Expected OSError on missing binary launch")
        assert time.monotonic() - t0 < 5.0
        assert len(spawned_partial) == 1
        _assert_pid_reaped(spawned_partial[0])
        assert not out2.exists() and not out3.exists()
        print("self-test concurrent-partial-startup-cleanup: PASS")

        # 4. Cross-container quality scoring (25 fps MP4 vs losslessly remuxed MKV)
        # MP4 uses 1/12800 time base while MKV uses 1/1000; without a common time base
        # before setpts=N, framesync pairs different frame indices.
        mp4_ref = root / "ref_25fps.mp4"
        mkv_copy = root / "remux_25fps.mkv"
        subprocess.run(
            [
                ffmpeg,
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=320x180:r=25:d=1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                str(mp4_ref),
            ],
            check=True,
        )
        subprocess.run(
            [ffmpeg, "-v", "error", "-y", "-i", str(mp4_ref), "-c", "copy", str(mkv_copy)],
            check=True,
        )
        caps = ffmpeg_capabilities(ffmpeg)
        has_xpsnr = bool(caps["filters"]["xpsnr"])
        has_vmaf = bool(caps["filters"]["libvmaf"])
        scores = evaluate_quality(
            ffmpeg,
            mkv_copy,
            mp4_ref,
            has_xpsnr=has_xpsnr,
            run_vmaf=has_vmaf,
        )
        assert scores["ssim_all"] == 1.0, f"Expected SSIM 1.0 across MP4/MKV, got {scores}"
        assert scores["psnr_avg"] == 99.99, f"Expected PSNR inf (99.99) across MP4/MKV, got {scores}"
        if has_xpsnr:
            assert scores["xpsnr_y"] == 99.99, f"Expected XPSNR inf (99.99) across MP4/MKV, got {scores}"
        if has_vmaf:
            assert scores["vmaf"] is not None and scores["vmaf"] >= 99.0, (
                f"Expected VMAF >= 99.0 across MP4/MKV, got {scores}"
            )
        print("self-test cross-container-timebase-quality: PASS")

        # 5. Clip labels must never escape work_dir or overwrite files outside it
        outside_dir = root / "outside"
        outside_dir.mkdir(parents=True, exist_ok=True)
        sentinel = outside_dir / "unrelated.mkv"
        sentinel.write_bytes(b"DO_NOT_OVERWRITE")
        evil_work = root / "evil_work"
        for bad_label in (
            str(sentinel.with_suffix("")),
            "../outside/unrelated",
            "sub/dir",
            "..",
            "",
        ):
            try:
                main(
                    [
                        "--ffmpeg",
                        ffmpeg,
                        "--ffprobe",
                        ffprobe,
                        "--work-dir",
                        str(evil_work),
                        "--input",
                        f"{bad_label}={mp4_ref}",
                        "--profiles",
                        "x265-veryfast-crf28",
                    ]
                )
            except SystemExit:
                pass
            else:
                raise AssertionError(
                    f"Expected unsafe --input label {bad_label!r} to be rejected"
                )
            assert sentinel.read_bytes() == b"DO_NOT_OVERWRITE", (
                f"Unsafe --input label {bad_label!r} overwrote {sentinel}"
            )
        # Programmatic artifact paths also confine arbitrary display labels inside out_dir
        # and prevent collisions across labels that sanitize to the same slug.
        stem_a = safe_artifact_stem("clip:a")
        stem_b = safe_artifact_stem("clip_a")
        assert stem_a != stem_b
        safe_out_dir = evil_work / "encoded"
        safe_out_dir.mkdir(parents=True, exist_ok=True)
        escaped_cand = artifact_path(
            safe_out_dir,
            safe_artifact_stem(str(sentinel.with_suffix(""))),
            ".mkv",
        )
        assert escaped_cand.resolve().parent == safe_out_dir.resolve()
        # Direct benchmark_single call with an absolute label never touches outside files
        mp4_info = probe_media(ffprobe, mp4_ref)
        direct_res = benchmark_single(
            ffmpeg,
            ffprobe,
            DEFAULT_PROFILES["x265-veryfast-crf28"],
            str(sentinel.with_suffix("")),
            mp4_ref,
            mp4_info,
            safe_out_dir,
            threads=None,
            has_xpsnr=False,
            run_vmaf=False,
            vmaf_subsample=1,
            keep_outputs=True,
        )
        assert direct_res["clip"] == str(sentinel.with_suffix(""))
        assert sentinel.read_bytes() == b"DO_NOT_OVERWRITE"
        assert len(list(safe_out_dir.glob("*.mkv"))) == 1
        print("self-test clip-label-path-safety: PASS")

        concurrent_dir = root / "concurrent"
        concurrent_dir.mkdir()
        for keep in (True, False):
            benchmark_concurrent(
                ffmpeg,
                ffprobe,
                DEFAULT_PROFILES["x265-veryfast-crf28"],
                [("clip", mp4_ref, mp4_info)],
                workers=1,
                threads_per_worker=1,
                out_dir=concurrent_dir,
                keep_outputs=keep,
            )
            outputs = list(concurrent_dir.glob("*.mkv"))
            assert len(outputs) == int(keep)
            if keep:
                assert outputs[0].stat().st_size > 0
        print("self-test concurrent-output-retention: PASS")

        # 6. Daily backlog projection distinguishes first-day backlog from unbounded growth
        unsust = daily_backlog_projection(
            1.27, concurrent_channels=3, hours_per_channel_per_day=12.0
        )
        assert unsust["sustainable_daily"] is False
        assert unsust.get("unbounded_backlog") is True, unsust
        assert unsust.get("daily_backlog_growth_stream_hours") == 5.52, unsust
        assert unsust.get("daily_backlog_growth_gb") == 19.87, unsust
        assert unsust.get("first_day_peak_backlog_stream_hours") == 20.76, unsust
        assert unsust.get("first_day_peak_source_buffer_gb") == 74.74, unsust
        assert unsust.get("first_day_drain_hours_if_no_next_day") == 16.35, unsust
        assert unsust["peak_backlog_stream_hours"] is None, unsust
        assert unsust["drain_hours_after_offline"] is None, unsust
        assert unsust["peak_source_buffer_gb"] is None, unsust

        sust = daily_backlog_projection(
            1.27, concurrent_channels=3, hours_per_channel_per_day=8.0
        )
        assert sust["sustainable_daily"] is True
        assert sust.get("unbounded_backlog") is False, sust
        assert sust.get("daily_backlog_growth_stream_hours") == 0.0, sust
        assert sust["peak_backlog_stream_hours"] == 13.84, sust
        assert sust["drain_hours_after_offline"] == 10.9, sust
        assert sust["peak_source_buffer_gb"] == 49.82, sust
        print("self-test daily-backlog-sustainability: PASS")

        # 7. Standalone --probe-hw returns 0 and includes hw_probe in JSON and Markdown
        probe_json = root / "probe_only.json"
        probe_md = root / "probe_only.md"
        probe_rc = main(
            [
                "--ffmpeg",
                ffmpeg,
                "--ffprobe",
                ffprobe,
                "--probe-hw",
                "--json-out",
                str(probe_json),
                "--md-out",
                str(probe_md),
            ]
        )
        assert probe_rc == 0, f"Expected --probe-hw standalone exit 0, got {probe_rc}"
        probe_data = json.loads(probe_json.read_text())
        assert len(probe_data["hw_probe"]) >= 5, probe_data
        probe_md_text = probe_md.read_text()
        assert "## Hardware encoder probe" in probe_md_text, probe_md_text
        assert "hevc_vaapi" in probe_md_text and "av1_vaapi" in probe_md_text
        for bad_cli in (
            ["--input", f"ok={mp4_ref}", "--concurrency", "0"],
            ["--input", f"ok={mp4_ref}", "--concurrency", "1", "--concurrency-profiles", "no-such-prof"],
            ["--input", f"ok={mp4_ref}", "--concurrency-only"],
        ):
            try:
                main(["--ffmpeg", ffmpeg, "--ffprobe", ffprobe, *bad_cli])
            except SystemExit:
                pass
            else:
                raise AssertionError(f"Expected SystemExit for invalid CLI {bad_cli}")
        print("self-test standalone-hw-probe: PASS")

        # 8. Pinned synthetic text font (no silent host/store scanning or grid fallback)
        resolved_font = resolve_benchmark_font(font_path)
        assert resolved_font.is_file(), f"Pinned font missing: {resolved_font}"
        saved_font_env = os.environ.pop(BENCHMARK_FONT_ENV, None)
        try:
            for bad_font in (None, str(root / "missing-font.ttf")):
                try:
                    generate_synthetic_corpus(
                        ffmpeg,
                        root / "no_font_syn",
                        duration=1,
                        width=160,
                        height=90,
                        fps=15,
                        font_path=bad_font,
                    )
                except RuntimeError:
                    pass
                else:
                    raise AssertionError(
                        f"Expected generate_synthetic_corpus(font_path={bad_font!r}) to raise RuntimeError"
                    )
        finally:
            if saved_font_env is not None:
                os.environ[BENCHMARK_FONT_ENV] = saved_font_env
        pinned_syn = generate_synthetic_corpus(
            ffmpeg,
            root / "pinned_font_syn",
            duration=1,
            width=160,
            height=90,
            fps=15,
            font_path=str(resolved_font),
        )
        assert pinned_syn["small_text"].is_file()
        print("self-test pinned-synthetic-font: PASS")

        # 9. Incomplete encodes (e.g. 49/50 frames from damaged H.264 packet) fail single,
        #    concurrent, --score-pair, and CLI runs without polluting measurements or projections
        clean_50 = root / "clean_50.mp4"
        subprocess.run(
            [
                ffmpeg,
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=160x90:r=25:d=2",
                "-f",
                "lavfi",
                "-i",
                "sine=f=440:r=48000:d=2",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-bf",
                "0",
                "-g",
                "50",
                "-c:a",
                "aac",
                "-shortest",
                str(clean_50),
            ],
            check=True,
        )
        v_pkts = json.loads(
            subprocess.check_output(
                [
                    ffprobe,
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "packet=pos,size",
                    "-of",
                    "json",
                    str(clean_50),
                ],
                text=True,
            )
        )["packets"]
        assert len(v_pkts) == 50, len(v_pkts)
        damaged_bytes = bytearray(clean_50.read_bytes())
        p10_pos, p10_sz = int(v_pkts[10]["pos"]), int(v_pkts[10]["size"])
        for idx in range(p10_pos, p10_pos + p10_sz):
            damaged_bytes[idx] = 0xFF
        damaged_50 = root / "damaged_50.mp4"
        damaged_50.write_bytes(damaged_bytes)

        bad_json = root / "damaged_report.json"
        bad_md = root / "damaged_report.md"
        bad_rc = main(
            [
                "--ffmpeg",
                ffmpeg,
                "--ffprobe",
                ffprobe,
                "--work-dir",
                str(root / "damaged_work"),
                "--input",
                f"damaged={damaged_50}",
                "--profiles",
                "x265-superfast-crf28",
                "--concurrency",
                "1",
                "--threads-per-worker",
                "1",
                "--json-out",
                str(bad_json),
                "--md-out",
                str(bad_md),
            ]
        )
        assert bad_rc != 0, "Expected non-zero exit code on incomplete encode"
        bad_rep = json.loads(bad_json.read_text())
        assert bad_rep["single_runs"] == [], bad_rep["single_runs"]
        assert bad_rep["concurrent_runs"] == [], bad_rep["concurrent_runs"]
        assert bad_rep["backlog_projections"] == [], bad_rep["backlog_projections"]
        assert len(bad_rep.get("failed_runs", [])) == 2, bad_rep.get("failed_runs")
        bad_md_text = bad_md.read_text()
        assert "Failed / incomplete encodes" in bad_md_text, bad_md_text
        assert "## Single-job results" not in bad_md_text, bad_md_text

        short_49 = root / "short_49.mkv"
        subprocess.run(
            [
                ffmpeg,
                "-v",
                "error",
                "-y",
                "-i",
                str(damaged_50),
                "-fps_mode",
                "passthrough",
                "-c:v",
                "libx265",
                "-preset",
                "superfast",
                "-x265-params",
                "log-level=error",
                "-c:a",
                "copy",
                str(short_49),
            ],
            check=True,
        )
        try:
            main(
                [
                    "--ffmpeg",
                    ffmpeg,
                    "--ffprobe",
                    ffprobe,
                    "--score-pair",
                    str(short_49),
                    str(clean_50),
                ]
            )
        except SystemExit:
            pass
        else:
            raise AssertionError("Expected --score-pair to reject mismatched frame counts")

        # Smoke mode must also fail (non-zero) if an encode drops audio packets or frames.
        fake_ffmpeg = root / "ffmpeg_drop_audio.py"
        fake_ffmpeg.write_text(
            "#!/usr/bin/env python3\n"
            "import os, subprocess, sys\n"
            f"real = {ffmpeg!r}\n"
            "args = sys.argv[1:]\n"
            "if '-c:a' in args and ('libsvtav1' in args or 'libx265' in args):\n"
            "    idx = args.index('-c:a')\n"
            "    args = args[:idx] + ['-an'] + args[idx+2:]\n"
            "raise SystemExit(subprocess.call([real, *args]))\n"
        )
        fake_ffmpeg.chmod(0o755)
        smoke_bad_rc = main(
            [
                "--ffmpeg",
                str(fake_ffmpeg),
                "--ffprobe",
                ffprobe,
                "--smoke",
                "--font",
                str(resolved_font),
                "--profiles",
                "x265-veryfast-crf28",
                "--concurrency",
                "1",
                "--threads-per-worker",
                "1",
            ]
        )
        assert smoke_bad_rc != 0, "Expected --smoke to fail when audio packets are missing"
        print("self-test incomplete-encode-rejection: PASS")


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    if args.list_profiles:
        for name, prof in DEFAULT_PROFILES.items():
            print(f"{name:26s} {prof.codec:10s} preset={prof.preset:9s} crf={prof.quality} pix_fmt={prof.pix_fmt}")
        return 0

    ffmpeg = detect_tool(args.ffmpeg, "ffmpeg")
    ffprobe = detect_tool(args.ffprobe, "ffprobe")

    if args.self_test:
        run_self_tests(ffmpeg, ffprobe, font_path=args.font)
        return 0
    caps = ffmpeg_capabilities(ffmpeg)
    has_xpsnr = bool(caps["filters"]["xpsnr"]) and args.xpsnr
    has_vmaf = bool(caps["filters"]["libvmaf"])

    if args.score_pair:
        dist, ref = Path(args.score_pair[0]), Path(args.score_pair[1])
        dist_info = probe_media(ffprobe, dist)
        ref_info = probe_media(ffprobe, ref)
        if (
            int(dist_info["video_frames"]) <= 0
            or dist_info["video_frames"] != ref_info["video_frames"]
        ):
            raise SystemExit(
                f"--score-pair requires matching non-zero video frame counts, "
                f"got distorted={dist_info['video_frames']} vs reference={ref_info['video_frames']}"
            )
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
    for workers in conc_counts:
        if workers <= 0:
            raise SystemExit(f"--concurrency worker counts must be >= 1, got {workers}")
    if args.concurrency_only and not conc_counts:
        raise SystemExit("--concurrency-only requires --concurrency")
    conc_profile_names = (
        [x.strip() for x in args.concurrency_profiles.split(",") if x.strip()]
        if args.concurrency_profiles
        else profile_names
    )
    for name in conc_profile_names:
        if name not in DEFAULT_PROFILES:
            raise SystemExit(f"Unknown profile: {name}")

    tmp_ctx = (
        tempfile.TemporaryDirectory(prefix="ephemera-archival-bench-")
        if not args.work_dir
        else None
    )
    work_dir = Path(args.work_dir) if args.work_dir else Path(tmp_ctx.name)
    work_dir.mkdir(parents=True, exist_ok=True)
    separate_out_dir: Path | None = None

    try:
        report: dict[str, object] = {
            "host": host_info(),
            "ffmpeg": caps,
            "hw_probe": probe_hardware_encoders(ffmpeg) if args.probe_hw else [],
            "clips": {},
            "single_runs": [],
            "concurrent_runs": [],
            "backlog_projections": [],
            "failed_runs": [],
        }

        raw_clips: dict[str, Path] = {}
        if args.generate_synthetic:
            try:
                raw_clips.update(
                    generate_synthetic_corpus(
                        ffmpeg,
                        work_dir / "synthetic",
                        duration=args.duration,
                        width=args.width,
                        height=args.height,
                        fps=args.fps,
                        font_path=args.font,
                    )
                )
            except RuntimeError as exc:
                raise SystemExit(str(exc)) from exc
        for spec in args.input:
            if "=" not in spec:
                raise SystemExit(f"--input must be name=path, got {spec!r}")
            raw_name, path_str = spec.split("=", 1)
            try:
                name = validate_clip_label(raw_name)
            except ValueError as exc:
                raise SystemExit(str(exc)) from exc
            raw_clips[name] = Path(path_str.strip())

        if not raw_clips:
            if args.probe_hw:
                md = format_markdown_summary(report)
                if args.json_out:
                    Path(args.json_out).write_text(json.dumps(report, indent=2) + "\n")
                if args.md_out:
                    Path(args.md_out).write_text(md + "\n")
                if not args.md_out:
                    print(md)
                return 0
            raise SystemExit(
                "Provide --input name=path, --generate-synthetic, --smoke, or --probe-hw"
            )

        norm_dir = work_dir / "normalized"
        norm_dir.mkdir(parents=True, exist_ok=True)
        if args.keep_outputs and tmp_ctx is not None:
            # Keep only the requested encodes when the scratch directory expires.
            separate_out_dir = Path(tempfile.mkdtemp(prefix="ephemera-encoded-"))
            out_dir = separate_out_dir
            print(f"Keeping encoded MKVs in {out_dir}", file=sys.stderr)
        else:
            out_dir = work_dir / "encoded"
            out_dir.mkdir(parents=True, exist_ok=True)

        clip_items: list[tuple[str, Path, dict[str, object]]] = []
        for name, raw_path in raw_clips.items():
            norm_dst = artifact_path(norm_dir, safe_artifact_stem(name), ".mkv")
            norm_path = normalize_input_mkv(ffmpeg, raw_path, norm_dst)
            info = probe_media(ffprobe, norm_path)
            report["clips"][name] = info
            clip_items.append((name, norm_path, info))

        run_vmaf = args.vmaf and has_vmaf
        if args.vmaf and not has_vmaf:
            print(
                "Note: FFmpeg binary has no libvmaf filter; computing SSIM/PSNR/XPSNR only.",
                file=sys.stderr,
            )

        logical_cpus = int(report["host"]["logical_cpus"])
        if not args.concurrency_only:
            for clip_name, clip_path, clip_info in clip_items:
                for pname in profile_names:
                    prof = DEFAULT_PROFILES[pname]
                    single_par = resolve_worker_parallelism(
                        prof.codec, logical_cpus, 1, args.threads
                    )
                    try:
                        res = benchmark_single(
                            ffmpeg,
                            ffprobe,
                            prof,
                            clip_name,
                            clip_path,
                            clip_info,
                            out_dir,
                            threads=single_par,
                            has_xpsnr=has_xpsnr,
                            run_vmaf=run_vmaf,
                            vmaf_subsample=args.vmaf_subsample,
                            keep_outputs=args.keep_outputs,
                        )
                    except IncompleteEncodeError as exc:
                        report["failed_runs"].append(exc.record)
                        print(f"[INVALID single] {exc}", file=sys.stderr, flush=True)
                        continue
                    report["single_runs"].append(res)
                    print(
                        f"[single] {clip_name:18s} {pname:24s} {res['parallelism']:10s} "
                        f"{res['encode_fps']:6.1f} fps ({res['realtime_x']:4.2f}x) "
                        f"{res['video_kbps']:6.0f} kbps ({res['gb_per_hour']:4.2f} GB/h) "
                        f"RSS={res['peak_rss_mib']:5.0f} MiB SSIM={res['ssim_all']} "
                        f"XPSNR={res['xpsnr_y']}",
                        flush=True,
                    )

        for pname in conc_profile_names:
            prof = DEFAULT_PROFILES[pname]
            for workers in conc_counts:
                tpw = resolve_worker_parallelism(
                    prof.codec, logical_cpus, workers, args.threads_per_worker
                )
                try:
                    cres = benchmark_concurrent(
                        ffmpeg,
                        ffprobe,
                        prof,
                        clip_items,
                        workers=workers,
                        threads_per_worker=tpw,
                        out_dir=out_dir,
                        keep_outputs=args.keep_outputs,
                    )
                except IncompleteEncodeError as exc:
                    report["failed_runs"].append(exc.record)
                    print(
                        f"[INVALID conc={workers}] {exc}", file=sys.stderr, flush=True
                    )
                    continue
                report["concurrent_runs"].append(cres)
                print(
                    f"[conc={workers}] {pname:24s} {cres['parallelism']:>11s} "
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
                    proj["parallelism"] = cres["parallelism"]
                    report["backlog_projections"].append(proj)

        md = format_markdown_summary(report)
        if args.json_out:
            Path(args.json_out).write_text(json.dumps(report, indent=2) + "\n")
        if args.md_out:
            Path(args.md_out).write_text(md + "\n")
        if not args.md_out:
            print("\n" + md)
        return 1 if report["failed_runs"] else 0
    finally:
        if separate_out_dir is not None and not any(separate_out_dir.iterdir()):
            with contextlib.suppress(OSError):
                separate_out_dir.rmdir()
        if tmp_ctx is not None:
            tmp_ctx.cleanup()


if __name__ == "__main__":
    raise SystemExit(main())
