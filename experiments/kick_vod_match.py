"""Validate Kick live-to-VOD playlist inspection and content matching criteria (#21)."""

import argparse
import array
import datetime
import json
import math
import subprocess
import tempfile
from pathlib import Path
from urllib.parse import urlsplit

# Thresholds derived from live Kick 1080p/720p/480p and audio_only measurements (#21).
EXACT_VIDEO_RATIO = 0.95
EXACT_AUDIO_RATIO = 0.90
VISUAL_MAD_MAX = 8.0          # 0..255 luma scale (observed cross-rendition: 2.4-3.8)
VISUAL_MARGIN_MIN = 4.0       # absolute MAD gap to best non-adjacent candidate
VISUAL_RATIO_MIN = 1.5        # or >=1.5x worse MAD for low-motion scenes
VISUAL_SPATIAL_STD_MIN = 5.0  # refuse static/solid-color anchors without packet proof
AUDIO_SILENCE_RMS = 50.0      # ~-56 dBFS on 16-bit PCM
AUDIO_SIGNAL_RMS = 100.0      # ~-50 dBFS on 16-bit PCM
AUDIO_CORR_MIN = 0.85         # observed cross-rendition: 0.988-1.000
ANCHOR_DRIFT_MAX_S = 0.15     # max disagreement between leading and trailing anchors


def parse_master(text):
    audio_mixes = 0
    audio_only = False
    subtitles = 0
    for line in text.splitlines():
        if line.startswith("#EXT-X-MEDIA:TYPE=AUDIO"):
            if 'GROUP-ID="audio_only"' in line or 'NAME="audio_only"' in line:
                audio_only = True
            else:
                audio_mixes += 1
        elif line.startswith("#EXT-X-MEDIA:TYPE=SUBTITLES"):
            subtitles += 1
    return {
        "alternate_audio_mixes": audio_mixes,
        "audio_only_duplicate": audio_only,
        "subtitle_tracks": subtitles,
    }


def parse_media(text):
    discs = 0
    scte35 = 0
    endlist = False
    segs = []
    pdt = None
    dur = None
    for raw in text.splitlines():
        line = raw.strip()
        if not line:
            continue
        if line == "#EXT-X-DISCONTINUITY":
            discs += 1
        elif line.startswith("#EXT-X-DATERANGE:") and "SCTE35" in line:
            scte35 += 1
        elif line == "#EXT-X-ENDLIST":
            endlist = True
        elif line.startswith("#EXT-X-PROGRAM-DATE-TIME:"):
            pdt = datetime.datetime.fromisoformat(line.split(":", 1)[1])
        elif line.startswith("#EXTINF:"):
            dur = float(line.split(":", 1)[1].split(",")[0])
        elif not line.startswith("#"):
            segs.append((pdt, dur, line))
            pdt, dur = None, None
    max_jump = 0.0
    for i in range(len(segs) - 1):
        p0, d0, _ = segs[i]
        p1, _, _ = segs[i + 1]
        if p0 is not None and p1 is not None and d0 is not None:
            jump = (p1 - p0).total_seconds() - d0
            if abs(jump) > abs(max_jump):
                max_jump = jump
    last_end = None
    if segs and segs[-1][0] is not None and segs[-1][1] is not None:
        last_end = segs[-1][0] + datetime.timedelta(seconds=segs[-1][1])
    return {
        "discontinuities": discs,
        "scte35_cues": scte35,
        "endlist": endlist,
        "segments": len(segs),
        "pdt_jump_seconds": round(max_jump, 3),
        "last_end": last_end,
    }


def check_fixture(path: Path):
    doc = json.loads(path.read_text())
    for case in doc["cases"]:
        name = case["name"]
        exp = case["expected"]
        if case["single_video_http"] != 200:
            state = "absent"
            assert exp["vod_state"] == state, (name, state, exp)
            print(f"fixture {name}: PASS ({state})")
            continue
        entry = case["single_video_entry"]
        assert entry["id"] == case["broadcast_id"], name
        url = urlsplit(entry["recording_url"])
        assert url.scheme == "https" and url.hostname == "stream.kick.com", name
        media = parse_media(case["vod_media_m3u8"])
        if "vod_master_m3u8" in case:
            master = parse_master(case["vod_master_m3u8"])
            for k in ("alternate_audio_mixes", "subtitle_tracks", "audio_only_duplicate"):
                if k in exp:
                    assert master[k] == exp[k], (name, k, master[k], exp[k])
        if "live_edge_utc" in case:
            edge = datetime.datetime.fromisoformat(case["live_edge_utc"])
            lag = round((edge - media["last_end"]).total_seconds(), 3)
            assert abs(lag - exp["lag_seconds"]) < 0.01, (name, lag, exp)
            state = "delayed" if lag > 0 else "available"
        else:
            state = "available"
        assert state == exp["vod_state"], (name, state, exp)
        if "has_endlist_while_live" in exp:
            assert (entry["is_live"] and media["endlist"]) == exp["has_endlist_while_live"], name
        if "same_recording_url" in exp:
            assert (entry["recording_url"] == case["live_recording_url"]) == exp["same_recording_url"], name
        if "end_grace_seconds" in exp:
            end_time = datetime.datetime.fromisoformat(entry["end_time"])
            grace = round((end_time - media["last_end"]).total_seconds(), 3)
            assert abs(grace - exp["end_grace_seconds"]) < 0.01, (name, grace, exp)
        for k in ("discontinuities", "scte35_cues", "pdt_jump_seconds"):
            if k in exp:
                assert abs(media[k] - exp[k]) < 0.01, (name, k, media[k], exp[k])
        print(f"fixture {name}: PASS ({state})")


def probe_packets(ts_bytes: bytes):
    out = subprocess.check_output(
        [
            "ffprobe",
            "-v", "error",
            "-protocol_whitelist", "pipe",
            "-f", "mpegts",
            "-show_data_hash", "sha256",
            "-show_entries", "packet=codec_type,pts,duration,data_hash",
            "-of", "json",
            "pipe:0",
        ],
        input=ts_bytes,
        timeout=20,
    )
    pkts = json.loads(out)["packets"]
    v = []
    cum_v = 0
    for p in pkts:
        if p.get("codec_type") == "video" and "pts" in p:
            dur = p.get("duration") or 0
            v.append((p["pts"], cum_v / 90000.0, p["data_hash"]))
            cum_v += dur
    a = [(p["pts"], p["data_hash"]) for p in pkts if p.get("codec_type") == "audio" and "pts" in p]
    return v, a


def decode_luma(ts_bytes: bytes, fps=5):
    raw = subprocess.check_output(
        [
            "ffmpeg", "-nostdin", "-v", "error",
            "-f", "mpegts", "-i", "pipe:0",
            "-vf", f"fps={fps},scale=16:9:flags=area,format=gray",
            "-f", "rawvideo", "pipe:1",
        ],
        input=ts_bytes,
        timeout=20,
    )
    size = 16 * 9
    return [raw[i : i + size] for i in range(0, len(raw) - (len(raw) % size), size)]


def decode_pcm_16k(ts_bytes: bytes):
    raw = subprocess.check_output(
        [
            "ffmpeg", "-nostdin", "-v", "error",
            "-f", "mpegts", "-i", "pipe:0",
            "-vn", "-ac", "1", "-ar", "16000", "-f", "s16le", "pipe:1",
        ],
        input=ts_bytes,
        timeout=20,
    )
    arr = array.array("h")
    arr.frombytes(raw)
    return arr


def frame_spatial_std(frames):
    stds = []
    for f in frames:
        mean = sum(f) / len(f)
        stds.append(math.sqrt(sum((x - mean) ** 2 for x in f) / len(f)))
    return sum(stds) / len(stds) if stds else 0.0


def match_video_anchor(live_ts: bytes, vod_ts: bytes, fps=5):
    """Return (status, offset_seconds, details) for one live anchor inside a VOD window."""
    lv, _ = probe_packets(live_ts)
    vv, _ = probe_packets(vod_ts)
    # Tier 1: exact compressed video packet SHA-256 (uses cumulative media time,
    # so PTS resets or inserted ad epochs cannot mask a real duration shift).
    vv_by_hash = {}
    for idx, (pts, cum_s, h) in enumerate(vv):
        vv_by_hash.setdefault(h, []).append((idx, pts, cum_s))
    starts = {}
    matched = 0
    for i, (pts, l_cum_s, h) in enumerate(lv):
        if h in vv_by_hash:
            matched += 1
            for v_idx, vpts, v_cum_s in vv_by_hash[h]:
                key = (v_idx - i, vpts - pts)
                starts[key] = starts.get(key, 0) + 1
    if lv and matched / len(lv) >= EXACT_VIDEO_RATIO and starts:
        (start_idx, pts_delta), count = max(starts.items(), key=lambda x: x[1])
        if count / len(lv) >= EXACT_VIDEO_RATIO and 0 <= start_idx < len(vv):
            return "VIDEO_EXACT", vv[start_idx][1], {"ratio": round(count / len(lv), 4), "pts_delta": pts_delta}

    # Tier 2: decoded 16x9 luma alignment with uniqueness and spatial-variance guards
    lf = decode_luma(live_ts, fps=fps)
    vf = decode_luma(vod_ts, fps=fps)
    if not lf or len(vf) < len(lf):
        return "VIDEO_REFUSE_SHORT", None, {}
    if frame_spatial_std(lf) < VISUAL_SPATIAL_STD_MIN:
        return "VIDEO_REFUSE_STATIC", None, {"spatial_std": round(frame_spatial_std(lf), 2)}

    scores = []
    for pos in range(len(vf) - len(lf) + 1):
        mad = sum(
            sum(abs(a - b) for a, b in zip(lf[j], vf[pos + j])) / len(lf[j])
            for j in range(len(lf))
        ) / len(lf)
        scores.append((mad, pos))
    scores.sort()
    best_mad, best_pos = scores[0]
    non_adj = [m for m, p in scores[1:] if abs(p - best_pos) >= max(2, fps // 2)]
    second_mad = non_adj[0] if non_adj else 999.0
    margin = second_mad - best_mad
    unique = margin >= VISUAL_MARGIN_MIN or second_mad >= max(best_mad, 0.5) * VISUAL_RATIO_MIN
    if best_mad <= VISUAL_MAD_MAX and unique:
        return "VIDEO_VISUAL", best_pos / fps, {"mad": round(best_mad, 3), "margin": round(margin, 3)}
    return "VIDEO_REFUSE_MISMATCH", None, {"best_mad": round(best_mad, 3), "margin": round(margin, 3)}


def match_audio_anchor(live_ts: bytes, vod_ts: bytes, video_offset_s: float):
    """Evaluate audio independently of video at the video-aligned offset."""
    _, la = probe_packets(live_ts)
    _, va = probe_packets(vod_ts)
    # Tier 1: exact interior AAC packet hashes
    va_hashes = {h for _, h in va}
    interior = la[1:-1] if len(la) > 2 else la
    if interior:
        ratio = sum(1 for _, h in interior if h in va_hashes) / len(interior)
        if ratio >= EXACT_AUDIO_RATIO:
            return "AUDIO_EXACT", {"ratio": round(ratio, 4)}

    # Tier 2: decoded 16 kHz PCM RMS + normalized cross-correlation
    lp = decode_pcm_16k(live_ts)
    vp = decode_pcm_16k(vod_ts)
    start = max(0, round(video_offset_s * 16000))
    n = min(len(lp), max(0, len(vp) - start))
    if n < 8000:
        return "AUDIO_REFUSE_SHORT", {}
    l_slice = lp[:n]
    v_slice = vp[start : start + n]
    rms_l = math.sqrt(sum(x * x for x in l_slice) / n)
    rms_v = math.sqrt(sum(x * x for x in v_slice) / n)
    if rms_l >= AUDIO_SIGNAL_RMS and (rms_v < AUDIO_SILENCE_RMS or rms_v < 0.1 * rms_l):
        return "AUDIO_MUTED", {"rms_live": round(rms_l, 1), "rms_vod": round(rms_v, 1)}
    if rms_l < AUDIO_SILENCE_RMS and rms_v < AUDIO_SILENCE_RMS:
        return "AUDIO_AMBIGUOUS_SILENT", {"rms_live": round(rms_l, 1), "rms_vod": round(rms_v, 1)}

    # Small lag search (+/- 80 ms) for codec priming differences
    best_r = -1.0
    step = 8
    ls, vs = l_slice[::step], v_slice[::step]
    max_lag = int(0.08 * 16000 / step)
    m = len(ls) - 2 * max_lag
    if m < 200:
        return "AUDIO_REFUSE_SHORT", {}
    for lag in range(-max_lag, max_lag + 1, 2):
        xa = ls[max_lag : max_lag + m]
        xb = vs[max_lag + lag : max_lag + lag + m]
        ma, mb = sum(xa) / m, sum(xb) / m
        da = math.sqrt(sum((x - ma) ** 2 for x in xa))
        db = math.sqrt(sum((x - mb) ** 2 for x in xb))
        if da > 0 and db > 0:
            r = sum((x - ma) * (y - mb) for x, y in zip(xa, xb)) / (da * db)
            best_r = max(best_r, r)
    if best_r >= AUDIO_CORR_MIN:
        return "AUDIO_PCM_MATCH", {"pearson_r": round(best_r, 4)}
    return "AUDIO_REPLACED", {"pearson_r": round(best_r, 4), "rms_live": round(rms_l, 1), "rms_vod": round(rms_v, 1)}


def decide_repair(live_before, live_after, expected_gap_s, vod_window):
    """Decide whether a VOD window can safely fill/repair the span between two live anchors."""
    vb_st, vb_off, vb_d = match_video_anchor(live_before, vod_window)
    va_st, va_off, va_d = match_video_anchor(live_after, vod_window)
    if not vb_st.startswith(("VIDEO_EXACT", "VIDEO_VISUAL")):
        return "REFUSE", f"leading anchor failed ({vb_st})", {"before": vb_d}
    if not va_st.startswith(("VIDEO_EXACT", "VIDEO_VISUAL")):
        return "REFUSE", f"trailing anchor failed ({va_st})", {"after": va_d}
    actual_span = va_off - vb_off
    if abs(actual_span - expected_gap_s) > ANCHOR_DRIFT_MAX_S:
        return (
            "REFUSE",
            "edit_or_ad_span_mismatch",
            {"expected_span_s": expected_gap_s, "vod_span_s": round(actual_span, 3)},
        )
    ab_st, ab_d = match_audio_anchor(live_before, vod_window, vb_off)
    aa_st, aa_d = match_audio_anchor(live_after, vod_window, va_off)
    if ab_st in ("AUDIO_EXACT", "AUDIO_PCM_MATCH") and aa_st in ("AUDIO_EXACT", "AUDIO_PCM_MATCH"):
        return "ACCEPT_AV", f"{vb_st}+{ab_st}", {"vod_span_s": round(actual_span, 3), "audio": (ab_d, aa_d)}
    return "ACCEPT_VIDEO_ONLY_KEEP_LIVE_AUDIO", f"{vb_st}+{ab_st}/{aa_st}", {"audio": (ab_d, aa_d)}


def generate_ts(path: Path, duration: int, w: int, h: int, fps: int, audio_expr: str, video_filter: str, pts_offset_s=0):
    cmd = [
        "ffmpeg", "-nostdin", "-v", "error", "-y",
        "-f", "lavfi", "-i", video_filter.format(w=w, h=h, fps=fps, d=duration),
        "-f", "lavfi", "-i", audio_expr.format(d=duration),
        "-c:v", "libx264", "-preset", "ultrafast", "-g", str(fps * 2), "-keyint_min", str(fps * 2), "-sc_threshold", "0",
        "-c:a", "aac", "-ac", "2", "-ar", "48000", "-b:a", "128k",
        "-output_ts_offset", str(pts_offset_s),
        "-f", "mpegts", str(path),
    ]
    subprocess.run(cmd, check=True, timeout=30)


def slice_ts(src: Path, dst: Path, start: float, dur: float, reencode_vf=None, audio_override=None, pts_offset_s=None):
    cmd = ["ffmpeg", "-nostdin", "-v", "error", "-y", "-ss", str(start), "-t", str(dur), "-i", str(src)]
    if audio_override:
        cmd += ["-f", "lavfi", "-i", audio_override, "-map", "0:v:0", "-map", "1:a:0", "-shortest"]
    else:
        cmd += ["-map", "0:v:0", "-map", "0:a:0"]
    if reencode_vf:
        cmd += ["-vf", reencode_vf, "-c:v", "libx264", "-preset", "ultrafast", "-g", "30", "-sc_threshold", "0"]
    else:
        cmd += ["-c:v", "copy"]
    if audio_override:
        cmd += ["-c:a", "aac", "-ac", "2", "-ar", "48000", "-b:a", "128k"]
    else:
        cmd += ["-c:a", "copy"]
    if pts_offset_s is not None:
        cmd += ["-output_ts_offset", str(pts_offset_s)]
    cmd += ["-copyts" if (not reencode_vf and not audio_override and pts_offset_s is None) else "-avoid_negative_ts", "make_zero" if (reencode_vf or audio_override or pts_offset_s is not None) else "disabled"]
    # Clean up copyts flag handling
    cmd = cmd[:-2]
    if not reencode_vf and not audio_override and pts_offset_s is None:
        cmd += ["-copyts"]
    cmd += ["-f", "mpegts", str(dst)]
    subprocess.run(cmd, check=True, timeout=30)


def concat_ts(parts, dst: Path):
    with dst.open("wb") as out:
        for p in parts:
            out.write(p.read_bytes())


def self_test():
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        # Base 16-second broadcast: evolving visual pattern + non-periodic swept audio
        base = root / "base.ts"
        generate_ts(
            base, 16, 640, 360, 30,
            "aevalsrc=0.4*sin(2*PI*(220+180*t)*t)+0.25*sin(2*PI*(500+90*t*t)*t):s=48000:d={d}",
            "testsrc2=size={w}x{h}:rate={fps}:duration={d},geq=lum='mod(lum(X,Y)+T*18+X/8,256)':cb=128:cr=128",
            pts_offset_s=100,
        )
        # Live anchors: [0..4s] (before gap) and [10..14s] (after 6s gap/degraded span -> span=10s between starts)
        live_before = root / "live_before.ts"
        live_after = root / "live_after.ts"
        slice_ts(base, live_before, 0, 4)
        slice_ts(base, live_after, 10, 4)
        lb_bytes, la_bytes = live_before.read_bytes(), live_after.read_bytes()
        vod_exact = base.read_bytes()

        # 1. Exact same-rendition match (10s/16s VOD vs 4s live anchors, zero PTS delta)
        verdict, reason, detail = decide_repair(lb_bytes, la_bytes, 10.0, vod_exact)
        assert verdict == "ACCEPT_AV" and "VIDEO_EXACT+AUDIO_EXACT" == reason, (verdict, reason, detail)
        print("case 1 (exact live-to-VOD):", verdict, reason, detail)

        # 2. Discontinuity / PTS reset (VOD epoch restarted at PTS=5s after outage)
        vod_reset = root / "vod_reset.ts"
        slice_ts(base, vod_reset, 0, 16, pts_offset_s=5)
        verdict, reason, detail = decide_repair(lb_bytes, la_bytes, 10.0, vod_reset.read_bytes())
        assert verdict == "ACCEPT_AV" and "VIDEO_EXACT" in reason, (verdict, reason, detail)
        print("case 2 (PTS reset after discontinuity):", verdict, reason, detail)

        # 3. Quality fallback repair (degraded 320x180@15fps live -> 640x360@30fps VOD)
        deg_before = root / "deg_before.ts"
        deg_after = root / "deg_after.ts"
        slice_ts(base, deg_before, 0, 4, reencode_vf="scale=320:180,fps=15")
        slice_ts(base, deg_after, 10, 4, reencode_vf="scale=320:180,fps=15")
        verdict, reason, detail = decide_repair(deg_before.read_bytes(), deg_after.read_bytes(), 10.0, vod_exact)
        assert verdict == "ACCEPT_AV" and "VIDEO_VISUAL" in reason, (verdict, reason, detail)
        print("case 3 (degraded live -> HD VOD repair):", verdict, reason, detail)

        # 4. Client-side SCTE-35 ad cue (segment split at 2s+6s+6s, continuous underlying media)
        p1, p2, p3 = root / "s1.ts", root / "s2.ts", root / "s3.ts"
        slice_ts(base, p1, 0, 4)
        slice_ts(base, p2, 4, 6)
        slice_ts(base, p3, 10, 6)
        vod_split = root / "vod_split.ts"
        concat_ts([p1, p2, p3], vod_split)
        verdict, reason, detail = decide_repair(lb_bytes, la_bytes, 10.0, vod_split.read_bytes())
        assert verdict == "ACCEPT_AV" and "VIDEO_EXACT" in reason, (verdict, reason, detail)
        print("case 4 (SCTE-35 split boundaries, continuous media):", verdict, reason, detail)

        # 5. Server-side ad insertion (4s unrelated ad spliced between 4s and 10s -> shifts trailing anchor by +4s)
        ad = root / "ad.ts"
        generate_ts(ad, 4, 640, 360, 30, "sine=f=1000:r=48000:d={d}", "smptebars=size={w}x{h}:rate={fps}:duration={d}")
        vod_ad = root / "vod_ad.ts"
        concat_ts([p1, ad, p2, p3], vod_ad)
        verdict, reason, detail = decide_repair(lb_bytes, la_bytes, 10.0, vod_ad.read_bytes())
        assert verdict == "REFUSE" and reason == "edit_or_ad_span_mismatch", (verdict, reason, detail)
        print("case 5 (server-side ad splice):", verdict, reason, detail)

        # 6. Muted VOD audio (copyright mute: exact video, silent audio)
        vod_muted = root / "vod_muted.ts"
        slice_ts(base, vod_muted, 0, 16, audio_override="anullsrc=r=48000:cl=stereo:d=16")
        verdict, reason, detail = decide_repair(lb_bytes, la_bytes, 10.0, vod_muted.read_bytes())
        assert verdict == "ACCEPT_VIDEO_ONLY_KEEP_LIVE_AUDIO" and "AUDIO_MUTED" in reason, (verdict, reason, detail)
        print("case 6 (muted VOD audio):", verdict, reason, detail)

        # 7. Replaced VOD audio (exact video, unrelated audio track)
        vod_repaud = root / "vod_repaud.ts"
        slice_ts(base, vod_repaud, 0, 16, audio_override="aevalsrc=0.4*sin(2*PI*933*t):s=48000:d=16")
        verdict, reason, detail = decide_repair(lb_bytes, la_bytes, 10.0, vod_repaud.read_bytes())
        assert verdict == "ACCEPT_VIDEO_ONLY_KEEP_LIVE_AUDIO" and "AUDIO_REPLACED" in reason, (verdict, reason, detail)
        print("case 7 (replaced VOD audio):", verdict, reason, detail)

        # 8. Edited / trimmed VOD (2s removed from middle -> trailing anchor shifted -2s)
        p2_short = root / "s2_short.ts"
        slice_ts(base, p2_short, 4, 4)
        vod_trimmed = root / "vod_trimmed.ts"
        concat_ts([p1, p2_short, p3], vod_trimmed)
        verdict, reason, detail = decide_repair(lb_bytes, la_bytes, 10.0, vod_trimmed.read_bytes())
        assert verdict == "REFUSE" and reason == "edit_or_ad_span_mismatch", (verdict, reason, detail)
        print("case 8 (trimmed/edited VOD):", verdict, reason, detail)

        # 9. Unrelated VOD & static/black screen ambiguity guard
        other = root / "other.ts"
        generate_ts(other, 16, 640, 360, 30, "sine=f=777:r=48000:d={d}", "mandelbrot=size={w}x{h}:rate={fps},trim=duration={d}")
        verdict, reason, detail = decide_repair(lb_bytes, la_bytes, 10.0, other.read_bytes())
        assert verdict == "REFUSE", (verdict, reason, detail)
        print("case 9a (unrelated VOD):", verdict, reason, detail)

        black = root / "black.ts"
        generate_ts(black, 16, 640, 360, 30, "anullsrc=r=48000:cl=stereo:d={d}", "color=c=black:size={w}x{h}:rate={fps}:duration={d}")
        black_deg = root / "black_deg.ts"
        slice_ts(black, black_deg, 0, 4, reencode_vf="scale=320:180,fps=15")
        st, _, d = match_video_anchor(black_deg.read_bytes(), black.read_bytes())
        assert st == "VIDEO_REFUSE_STATIC", (st, d)
        print("case 9b (static black visual-only guard):", st, d)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixtures", nargs="*", type=Path)
    parser.add_argument("--self-test", action="store_true", help="run synthetic FFmpeg matching cases")
    args = parser.parse_args()
    for fixture in args.fixtures:
        check_fixture(fixture)
    if args.self_test:
        self_test()
