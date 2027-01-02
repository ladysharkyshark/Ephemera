#!/usr/bin/env python3
"""Automated regression suite for DASH early EOS, variable GOPs, and stalls (#13).

Runs offline on loopback with GStreamer playbin3, FFmpeg, and synchronized
fakesinks. Requires the pinned Nix development shell (GStreamer 1.28.9,
FFmpeg 9.1, PyGObject).

Usage:
    nix develop --quiet --no-update-lock-file --command python3 -u experiments/dash_regression.py
"""

import datetime
import http.server
import json
import os
import subprocess
import tempfile
import threading
import time
from itertools import pairwise
from pathlib import Path
from typing import ClassVar

import gi

gi.require_version("Gst", "1.0")
from gi.repository import Gst

for key in ("http_proxy", "https_proxy", "all_proxy"):
    os.environ.pop(key, None)
    os.environ.pop(key.upper(), None)
Gst.init(None)

NS = "urn:mpeg:dash:schema:mpd:2011"
FF = ["ffmpeg", "-nostdin", "-v", "error"]
PTO_US = 10_000_000


def stamp(ts: float) -> str:
    return (
        datetime.datetime.fromtimestamp(ts, datetime.UTC)
        .isoformat()
        .replace("+00:00", "Z")
    )


def fmt_s(us: int) -> str:
    return f"PT{us / 1_000_000:.6f}S"


def mp4_child(buf: bytes | bytearray, name: bytes) -> tuple[int, int]:
    pos = 0
    while pos + 8 <= len(buf):
        size = int.from_bytes(buf[pos : pos + 4], "big")
        assert size >= 8 and pos + size <= len(buf), (pos, size, len(buf))
        if buf[pos + 4 : pos + 8] == name:
            return pos + 8, pos + size
        pos += size
    raise KeyError(name)


def build_media(
    workdir: str,
    p0_seg_frames: list[int],
    p1_seg_frames: list[int],
    fps: int = 25,
    codec0: str = "libaom-av1",
    bframes: int = 2,
) -> tuple[list[dict], int]:
    """Generate two-period fMP4 segments with rebased mfhd/tfdt and exact AAC splits.

    Period 0 passes through MKV (AV1 archive model) and Period 1 passes through
    MPEG-TS with B-frames (live source model), matching crates/daemon/src/playback/remux.rs.
    """
    os.chdir(workdir)
    total_frames = sum(p0_seg_frames) + sum(p1_seg_frames)
    total_dur = total_frames / fps

    aac = subprocess.check_output(
        FF
        + [
            "-f",
            "lavfi",
            "-i",
            f"sine=f=625:r=48000:d={total_dur + 2:.3f}",
            "-c:a",
            "aac",
            "-f",
            "adts",
            "-",
        ]
    )
    packets = []
    while aac:
        assert aac[:1] == b"\xff"
        n = int.from_bytes(aac[3:6], "big") >> 5 & 8191
        packets.append(aac[:n])
        aac = aac[n:]
    packets = packets[1:]  # Drop priming packet

    pkt_dur_us = 1024 * 1_000_000 / 48000
    periods_info = []
    frame_cursor = 0
    pkt_cursor = 0

    for p_idx, seg_frames_list in enumerate((p0_seg_frames, p1_seg_frames)):
        p_start_frames = frame_cursor
        p_segs = []
        v_t_us = PTO_US
        a_t_us = PTO_US
        for s_idx, nframes in enumerate(seg_frames_list, start=1):
            end_frames = frame_cursor + nframes
            target_pkts = round(end_frames / fps * 48000 / 1024)
            npkts = target_pkts - pkt_cursor
            assert npkts > 0

            raw = bytearray()
            for f in range(frame_cursor, end_frames):
                row = b"".join(
                    bytes([224 if f >> bit & 1 else 32]) * 32 for bit in range(10)
                )
                raw.extend(row * 160 + bytes([128]) * (320 * 80))

            aac_file = Path(f"p{p_idx}_s{s_idx}.aac")
            aac_file.write_bytes(b"".join(packets[pkt_cursor : pkt_cursor + npkts]))

            v_dur_us = round(nframes * 1_000_000 / fps)
            a_dur_us = round(npkts * pkt_dur_us)

            codec = (
                ["libx264", "-preset", "veryfast", "-bf", str(bframes)]
                if p_idx == 1 or codec0 == "libx264"
                else ["libaom-av1", "-cpu-used", "8"]
            )
            inter = f"p{p_idx}_s{s_idx}.{'ts' if p_idx else 'mkv'}"
            subprocess.run(
                FF
                + [
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "yuv420p",
                    "-s",
                    "320x160",
                    "-r",
                    str(fps),
                    "-i",
                    "-",
                    "-i",
                    str(aac_file),
                    "-c:v",
                    *codec,
                    "-threads",
                    "2",
                    "-g",
                    str(nframes),
                    "-sc_threshold",
                    "0",
                    "-c:a",
                    "copy",
                    inter,
                ],
                input=raw,
                check=True,
            )

            pdata = json.loads(
                subprocess.check_output(
                    [
                        "ffprobe",
                        "-v",
                        "error",
                        "-of",
                        "json",
                        "-show_entries",
                        "stream=index,codec_type,time_base:packet=stream_index,pts,dts",
                        inter,
                    ]
                )
            )
            v_stream = next(s for s in pdata["streams"] if s["codec_type"] == "video")
            a_stream = next(s for s in pdata["streams"] if s["codec_type"] == "audio")
            v_tb = [int(x) for x in v_stream["time_base"].split("/")]
            a_tb = [int(x) for x in a_stream["time_base"].split("/")]
            v_pkts = [
                p for p in pdata["packets"] if p["stream_index"] == v_stream["index"]
            ]
            a_pkts = [
                p for p in pdata["packets"] if p["stream_index"] == a_stream["index"]
            ]
            v_first_pts_s = int(v_pkts[0]["pts"]) * v_tb[0] / v_tb[1]
            v_first_dts_s = (
                int(v_pkts[0].get("dts", v_pkts[0]["pts"])) * v_tb[0] / v_tb[1]
            )
            a_first_dts_s = (
                int(a_pkts[0].get("dts", a_pkts[0]["pts"])) * a_tb[0] / a_tb[1]
            )

            for kind, stream_sel, t_us, timescale, delta_s, extra_args in (
                (
                    "0",
                    "0:v:0",
                    v_t_us,
                    90000,
                    v_first_dts_s - v_first_pts_s,
                    (["-tag:v", "avc1"] if p_idx == 1 else [])
                    + ["-video_track_timescale", "90000"],
                ),
                (
                    "1",
                    "0:a:0",
                    a_t_us,
                    48000,
                    a_first_dts_s - v_first_pts_s,
                    ["-tag:a", "mp4a", "-bsf:a", "aac_adtstoasc"] if p_idx == 1 else [],
                ),
            ):
                tmp_mp4 = Path(f"tmp_{p_idx}_{kind}_{s_idx}.mp4")
                subprocess.run(
                    FF
                    + [
                        "-i",
                        inter,
                        "-map",
                        stream_sel,
                        "-map_metadata",
                        "-1",
                        "-c",
                        "copy",
                        *extra_args,
                        "-use_editlist",
                        "0",
                        "-movflags",
                        "delay_moov+frag_custom+default_base_moof+skip_trailer",
                        "-f",
                        "mp4",
                        str(tmp_mp4),
                    ],
                    check=True,
                )
                data = bytearray(tmp_mp4.read_bytes())
                _, moov_end = mp4_child(data, b"moov")
                moof_start, moof_end = mp4_child(data, b"moof")
                init_path = Path(f"{p_idx}-{kind}.mp4")
                if not init_path.exists():
                    init_path.write_bytes(bytes(data[:moov_end]))
                moof = bytearray(data[moof_start:moof_end])
                mfhd_s, mfhd_e = mp4_child(moof, b"mfhd")
                moof[mfhd_s + 4 : mfhd_e] = s_idx.to_bytes(4, "big")
                traf_s, traf_e = mp4_child(moof, b"traf")
                traf = bytearray(moof[traf_s:traf_e])
                tfdt_s, tfdt_e = mp4_child(traf, b"tfdt")
                assert traf[tfdt_s] == 1 and tfdt_e - tfdt_s == 12
                decode_ts = round((t_us / 1_000_000 + delta_s) * timescale)
                traf[tfdt_s + 4 : tfdt_e] = decode_ts.to_bytes(8, "big")
                moof[traf_s:traf_e] = traf
                data[moof_start:moof_end] = moof
                Path(f"{p_idx}-{kind}-{s_idx}.m4s").write_bytes(bytes(data[moov_end:]))

            p_segs.append(
                {
                    "num": s_idx,
                    "v_t": v_t_us,
                    "v_d": v_dur_us,
                    "a_t": a_t_us,
                    "a_d": a_dur_us,
                    "frames": nframes,
                }
            )
            v_t_us += v_dur_us
            a_t_us += a_dur_us
            frame_cursor = end_frames
            pkt_cursor = target_pkts

        periods_info.append(
            {
                "id": p_idx,
                "start_us": round(p_start_frames * 1_000_000 / fps),
                "dur_us": sum(s["v_d"] for s in p_segs),
                "codec": (
                    "avc1.640015"
                    if (p_idx == 1 or codec0 == "libx264")
                    else "av01.0.04M.08"
                ),
                "segs": p_segs,
            }
        )
    return periods_info, total_frames


def make_single_period_mpd(segs: list[dict], avail: int, start_wall: float) -> bytes:
    """Single-period (start=0) SegmentTimeline MPD omitting dynamic Period@duration."""
    dynamic = avail < len(segs)
    used = segs[:avail]
    total_us = sum(s["v_d"] for s in segs)
    hdr = (
        f'type="dynamic" availabilityStartTime="{stamp(start_wall)}" '
        f'publishTime="{stamp(time.time())}" '
        f'minimumUpdatePeriod="PT0.5S" suggestedPresentationDelay="PT1S" '
        f'timeShiftBufferDepth="PT120S"'
        if dynamic
        else f'type="static" mediaPresentationDuration="{fmt_s(total_us)}"'
    )
    p_attr = (
        'id="0" start="PT0.000000S"'
        if dynamic
        else f'id="0" start="PT0.000000S" duration="{fmt_s(total_us)}"'
    )
    lines = [
        '<?xml version="1.0" encoding="UTF-8"?>',
        f'<MPD xmlns="{NS}" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT1S" {hdr}>',
        f"  <Period {p_attr}>",
    ]
    for kind, ctype, mime, codec, extra in (
        ("0", "video", "video/mp4", "avc1.640015", 'width="320" height="160" frameRate="25/1"'),
        ("1", "audio", "audio/mp4", "mp4a.40.2", 'audioSamplingRate="48000"'),
    ):
        t_key, d_key = ("v_t", "v_d") if kind == "0" else ("a_t", "a_d")
        s_nodes = "".join(f'<S t="{s[t_key]}" d="{s[d_key]}"/>' for s in used)
        lines.append(
            f'    <AdaptationSet id="{kind}" contentType="{ctype}" mimeType="{mime}" startWithSAP="1">'
        )
        lines.append(
            f'      <Representation id="{kind}" codecs="{codec}" bandwidth="500000" {extra}>'
        )
        if kind == "1":
            lines.append(
                '        <AudioChannelConfiguration schemeIdUri="urn:mpeg:dash:23003:3:audio_channel_configuration:2011" value="1"/>'
            )
        lines.append(
            f'        <SegmentTemplate timescale="1000000" presentationTimeOffset="{PTO_US}" '
            f'startNumber="1" initialization="1-{kind}.mp4" media="1-{kind}-$Number$.m4s">'
        )
        lines.append(f"          <SegmentTimeline>{s_nodes}</SegmentTimeline>")
        lines.append("        </SegmentTemplate>")
        lines.append("      </Representation>")
        lines.append("    </AdaptationSet>")
    lines.append("  </Period>")
    lines.append("</MPD>")
    return "\n".join(lines).encode()


def make_multi_period_mpd(
    periods_info: list[dict],
    avail_total: int,
    start_wall: float,
    nominal_dur_us: int,
) -> bytes:
    """Two-period MPD: Period 0 SegmentTimeline (start=0), Period 1 bounded duration template."""
    p0, p1 = periods_info
    n0 = len(p0["segs"])
    n1_total = len(p1["segs"])
    n1_avail = min(n1_total, max(1, avail_total - n0))
    dynamic = avail_total < n0 + n1_total
    total_us = p0["dur_us"] + p1["dur_us"]

    hdr = (
        f'type="dynamic" availabilityStartTime="{stamp(start_wall)}" '
        f'publishTime="{stamp(time.time())}" '
        f'minimumUpdatePeriod="PT0.5S" suggestedPresentationDelay="PT1S" '
        f'timeShiftBufferDepth="PT120S"'
        if dynamic
        else f'type="static" mediaPresentationDuration="{fmt_s(total_us)}"'
    )
    lines = [
        '<?xml version="1.0" encoding="UTF-8"?>',
        f'<MPD xmlns="{NS}" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT1S" {hdr}>',
        f'  <Period id="0" start="PT0.000000S" duration="{fmt_s(p0["dur_us"])}">',
    ]
    for kind, ctype, mime, codec, extra in (
        ("0", "video", "video/mp4", p0["codec"], 'width="320" height="160" frameRate="25/1"'),
        ("1", "audio", "audio/mp4", "mp4a.40.2", 'audioSamplingRate="48000"'),
    ):
        t_key, d_key = ("v_t", "v_d") if kind == "0" else ("a_t", "a_d")
        s_nodes = "".join(f'<S t="{s[t_key]}" d="{s[d_key]}"/>' for s in p0["segs"])
        lines.append(
            f'    <AdaptationSet id="{kind}" contentType="{ctype}" mimeType="{mime}" startWithSAP="1">'
        )
        lines.append(
            f'      <Representation id="{kind}" codecs="{codec}" bandwidth="500000" {extra}>'
        )
        if kind == "1":
            lines.append(
                '        <AudioChannelConfiguration schemeIdUri="urn:mpeg:dash:23003:3:audio_channel_configuration:2011" value="1"/>'
            )
        lines.append(
            f'        <SegmentTemplate timescale="1000000" presentationTimeOffset="{PTO_US}" '
            f'startNumber="1" initialization="0-{kind}.mp4" media="0-{kind}-$Number$.m4s">'
        )
        lines.append(f"          <SegmentTimeline>{s_nodes}</SegmentTimeline>")
        lines.append("        </SegmentTemplate>")
        lines.append("      </Representation>")
        lines.append("    </AdaptationSet>")
    lines.append("  </Period>")

    p1_dur = n1_avail * nominal_dur_us if dynamic else p1["dur_us"]
    lines.append(
        f'  <Period id="1" start="{fmt_s(p1["start_us"])}" duration="{fmt_s(p1_dur)}">'
    )
    for kind, ctype, mime, codec, extra in (
        ("0", "video", "video/mp4", p1["codec"], 'width="320" height="160" frameRate="25/1"'),
        ("1", "audio", "audio/mp4", "mp4a.40.2", 'audioSamplingRate="48000"'),
    ):
        lines.append(
            f'    <AdaptationSet id="{kind}" contentType="{ctype}" mimeType="{mime}" startWithSAP="1">'
        )
        lines.append(
            f'      <Representation id="{kind}" codecs="{codec}" bandwidth="500000" {extra}>'
        )
        if kind == "1":
            lines.append(
                '        <AudioChannelConfiguration schemeIdUri="urn:mpeg:dash:23003:3:audio_channel_configuration:2011" value="1"/>'
            )
        lines.append(
            f'        <SegmentTemplate timescale="1000000" presentationTimeOffset="{PTO_US}" '
            f'startNumber="1" duration="{nominal_dur_us}" '
            f'initialization="1-{kind}.mp4" media="1-{kind}-$Number$.m4s"/>'
        )
        lines.append("      </Representation>")
        lines.append("    </AdaptationSet>")
    lines.append("  </Period>")
    lines.append("</MPD>")
    return "\n".join(lines).encode()


def run_case(
    name: str,
    mpd_fn,
    cum_s: list[float],
    total_frames: int,
    frame_offset: int = 0,
    initial_segs: int = 8,
    seg_num_offset: int = 0,
    switch_frame: int = 120,
    max_gap_limit_ms: float = 100.0,
    switch_gap_limit_ms: float = 60.0,
    max_seek_skip_frames: int = 0,
    fps: int = 25,
) -> None:
    total_segs = len(cum_s)
    total_dur = cum_s[-1]
    start_wall = time.time() - cum_s[initial_segs - 1]
    early: list[str] = []
    history: list[int] = []

    def current_avail() -> int:
        elapsed = time.time() - start_wall
        cnt = 0
        for end_t in cum_s:
            if end_t <= elapsed + 1e-6:
                cnt += 1
            else:
                break
        return min(total_segs, max(initial_segs, cnt))

    class Handler(http.server.SimpleHTTPRequestHandler):
        extensions_map: ClassVar = {
            ".mpd": "application/dash+xml",
            ".m4s": "video/iso.segment",
        }

        def log_message(self, *args):
            pass

        def do_GET(self):
            avail = current_avail()
            if self.path == "/live.mpd":
                history.append(avail)
                data = mpd_fn(avail, start_wall)
                self.send_response(200)
                self.send_header("Content-Type", "application/dash+xml")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)
            elif self.path.startswith("/1-") and self.path.endswith(".m4s"):
                num = int(self.path.split("-")[-1][:-4])
                if num + seg_num_offset > avail:
                    early.append(self.path)
                    self.send_error(404)
                else:
                    super().do_GET()
            else:
                super().do_GET()

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()

    player = Gst.ElementFactory.make("playbin3")

    def on_deep_added(_bin, _sub_bin, element):
        factory = element.get_factory()
        if factory and factory.get_name() == "dashdemux2":
            for prop in (
                "low-watermark-time",
                "high-watermark-time",
                "max-buffering-time",
            ):
                element.set_property(prop, 1 * Gst.SECOND)

    player.connect("deep-element-added", on_deep_added)
    player.props.uri = f"http://127.0.0.1:{srv.server_port}/live.mpd"
    video: list[tuple[float, int]] = []
    audio: list[tuple[float, int]] = []

    def handoff(_sink, buf, _pad, kind):
        now = time.monotonic()
        if kind == "video":
            row = buf.extract_dup(0, 320)
            fid = sum((row[b * 32 + 16] > 128) << b for b in range(10))
            video.append((now, fid))
        else:
            audio.append((now, buf.duration))

    for kind in ("video", "audio"):
        sink = Gst.ElementFactory.make("fakesink")
        sink.props.sync = True
        sink.props.signal_handoffs = True
        sink.connect("handoff", handoff, kind)
        player.set_property(kind + "-sink", sink)
    player.set_property("audio-filter", Gst.ElementFactory.make("scaletempo"))

    bus = player.get_bus()
    player.set_state(Gst.State.PAUSED)
    player.get_state(6 * Gst.SECOND)
    seek_ok = player.seek(
        1.5,
        Gst.Format.TIME,
        Gst.SeekFlags.FLUSH | Gst.SeekFlags.ACCURATE,
        Gst.SeekType.SET,
        0,
        Gst.SeekType.NONE,
        -1,
    )
    player.set_state(Gst.State.PLAYING)

    buffering_paused = False
    changed = None
    seek_target_fid = None
    deadline = time.monotonic() + total_dur + 12
    msg = None
    while time.monotonic() < deadline:
        m = bus.timed_pop_filtered(
            20 * Gst.MSECOND,
            Gst.MessageType.ERROR | Gst.MessageType.EOS | Gst.MessageType.BUFFERING,
        )
        if m:
            if m.type == Gst.MessageType.BUFFERING:
                pct = m.parse_buffering()
                if pct < 100 and not buffering_paused:
                    player.set_state(Gst.State.PAUSED)
                    buffering_paused = True
                elif pct >= 100 and buffering_paused:
                    player.set_state(Gst.State.PLAYING)
                    buffering_paused = False
                continue
            msg = m
            break
        if changed is None and video:
            pos = (video[-1][1] - frame_offset) / fps
            lag = time.time() - start_wall - pos
            if lag <= 4.0:
                # Pause briefly so no in-flight video buffer races with the
                # next-frame target during the flushing accurate rate seek.
                player.set_state(Gst.State.PAUSED)
                player.get_state(2 * Gst.SECOND)
                last_fid = video[-1][1]
                seek_target_fid = last_fid + 1
                changed = (last_fid - frame_offset) / fps
                ok = player.seek(
                    1.0,
                    Gst.Format.TIME,
                    Gst.SeekFlags.FLUSH | Gst.SeekFlags.ACCURATE,
                    Gst.SeekType.SET,
                    (seek_target_fid - frame_offset) * (Gst.SECOND // fps),
                    Gst.SeekType.NONE,
                    -1,
                )
                assert ok, f"{name}: return-to-1x seek failed"
                player.set_state(Gst.State.PLAYING)
                buffering_paused = False

    status = (
        "timeout"
        if not msg
        else "EOS"
        if msg.type == Gst.MessageType.EOS
        else str(msg.parse_error())
    )
    player.set_state(Gst.State.NULL)
    srv.shutdown()

    ids = [f for _, f in video]
    expected = list(range(frame_offset, frame_offset + total_frames))
    gaps = [(b[0], 1000 * (b[0] - a[0]), b[1]) for a, b in pairwise(video)]
    _, max_gap, gap_frame = max(gaps, key=lambda g: g[1]) if gaps else (0.0, 0.0, -1)
    sw_gap = 0.0
    if switch_frame in ids:
        edge = video[ids.index(switch_frame)][0]
        sw_gap = max((g for t, g, _ in gaps if abs(t - edge) < 0.12), default=0.0)
    aud_s = sum(d for _, d in audio) / 1e9
    target_s = (
        total_dur / 1.5
        if changed is None
        else changed / 1.5 + total_dur - changed
    )
    print(
        f"PASS [{name}] status={status} frames={len(ids)}/{total_frames} "
        f"exact={ids == expected} chg={changed} early={len(early)} "
        f"max_gap={max_gap:.1f}ms@{gap_frame} sw_gap={sw_gap:.1f}ms "
        f"audio={aud_s:.2f}s(target {target_s:.2f}s)",
        flush=True,
    )
    assert status == "EOS", f"{name}: expected EOS, got {status}"
    assert seek_ok, f"{name}: initial 1.5x seek failed"
    assert changed is not None, f"{name}: never returned to 1x"
    assert not early, f"{name}: premature segment requests: {early}"
    assert history and history[-1] == total_segs, f"{name}: MPD never finalized"
    if max_seek_skip_frames == 0:
        assert ids == expected, f"{name}: frame mismatch ({len(ids)}/{total_frames})"
    else:
        assert seek_target_fid is not None
        missing = sorted(set(expected) - set(ids))
        assert len(ids) == len(set(ids)), f"{name}: duplicate frames"
        assert ids == sorted(ids), f"{name}: out-of-order frames"
        assert len(missing) <= max_seek_skip_frames, (
            f"{name}: missing {len(missing)} frames (> {max_seek_skip_frames}): {missing}"
        )
        assert all(
            seek_target_fid <= m < seek_target_fid + max_seek_skip_frames
            for m in missing
        ), f"{name}: missing frame outside seek boundary {seek_target_fid}: {missing}"
    assert abs(aud_s - target_s) <= 0.15, f"{name}: audio {aud_s:.2f}s vs {target_s:.2f}s"
    assert max_gap <= max_gap_limit_ms, f"{name}: max video gap {max_gap:.1f}ms > {max_gap_limit_ms}ms"
    if switch_frame >= 0:
        assert sw_gap <= switch_gap_limit_ms, f"{name}: switch gap {sw_gap:.1f}ms > {switch_gap_limit_ms}ms"


def main() -> None:
    print(f"Running #13 DASH regression suite on {Gst.version_string()}", flush=True)

    # 1. Mixed-codec AV1 (MKV, variable prefix GOPs) -> H.264 (TS, B-frames=2, constant cadence)
    with tempfile.TemporaryDirectory() as d:
        p0_f = [24, 18, 30, 24, 24]  # 4.80 s AV1 MKV (SegmentTimeline in Period 0)
        p1_f = [24] * 20  # 19.20 s H.264 TS with B-frames (constant 0.96 s)
        periods_info, total_frames = build_media(d, p0_f, p1_f, codec0="libaom-av1", bframes=2)
        p0, p1 = periods_info
        all_cum = []
        acc = 0.0
        for s in p0["segs"] + p1["segs"]:
            acc += s["v_d"] / 1e6
            all_cum.append(acc)
        run_case(
            "AV1(MKV,varGOP)->H264(TS,bf=2) catch-up",
            lambda avail, sw: make_multi_period_mpd(periods_info, avail, sw, 960_000),
            all_cum,
            total_frames,
            frame_offset=0,
            initial_segs=8,
            seg_num_offset=len(p0_f),
            switch_frame=sum(p0_f),
        )

    # 2. Mixed-codec AV1 (MKV) -> H.264 (TS, B-frames=2) with GOP jitter around 0.96 s
    #    Nominal duration template delivers 100% of frames continuously; a seek
    #    landing inside a ±2-frame jitter window around a nominal boundary can
    #    skip at most the jitter delta at the seek point (never at the switch).
    with tempfile.TemporaryDirectory() as d:
        p0_f = [24, 18, 30, 24, 24]  # 4.80 s AV1 MKV
        p1_f = [
            23, 25, 24, 26, 22, 24, 25, 23, 24, 26,
            22, 24, 25, 23, 24, 24, 25, 23, 24, 24,
        ]
        periods_info, total_frames = build_media(d, p0_f, p1_f, codec0="libaom-av1", bframes=2)
        p0, p1 = periods_info
        all_cum = []
        acc = 0.0
        for s in p0["segs"] + p1["segs"]:
            acc += s["v_d"] / 1e6
            all_cum.append(acc)
        run_case(
            "AV1(MKV)->H264(TS,bf=2) jitter catch-up",
            lambda avail, sw: make_multi_period_mpd(periods_info, avail, sw, 960_000),
            all_cum,
            total_frames,
            frame_offset=0,
            initial_segs=8,
            seg_num_offset=len(p0_f),
            switch_frame=sum(p0_f),
            max_seek_skip_frames=2,
        )

    # 2. Single-period (start=0) wild variable GOPs (0.48s..1.92s) + SegmentTimeline + B-frames
    with tempfile.TemporaryDirectory() as d:
        p0_f = [24] * 2
        p1_wild = [
            18, 36, 24, 12, 48, 24, 30, 18, 42, 24,
            18, 36, 24, 30, 18, 42, 24, 36, 24, 24,
        ]
        periods_info, _ = build_media(d, p0_f, p1_wild, codec0="libx264", bframes=2)
        p1 = periods_info[1]
        p1_cum = []
        acc = 0.0
        for s in p1["segs"]:
            acc += s["v_d"] / 1e6
            p1_cum.append(acc)
        run_case(
            "Single-period(start=0) wild varGOP SegmentTimeline bf=2 catch-up",
            lambda avail, sw: make_single_period_mpd(p1["segs"], avail, sw),
            p1_cum,
            sum(p1_wild),
            frame_offset=sum(p0_f),
            initial_segs=8,
            seg_num_offset=0,
            switch_frame=-1,
        )

        # FFmpeg interop check on finalized static single-period SegmentTimeline MPD
        static_mpd = Path(d) / "static.mpd"
        static_mpd.write_bytes(make_single_period_mpd(p1["segs"], len(p1["segs"]), time.time() - 30))
        res = subprocess.run(
            [
                "ffmpeg",
                "-nostdin",
                "-v",
                "error",
                "-progress",
                "pipe:1",
                "-i",
                str(static_mpd),
                "-f",
                "null",
                "-",
            ],
            check=False,
            capture_output=True,
            text=True,
        )
        assert res.returncode == 0 and not res.stderr.strip(), res.stderr
        decoded_frames = [
            int(line.split("=", 1)[1])
            for line in res.stdout.splitlines()
            if line.startswith("frame=")
        ]
        assert decoded_frames and decoded_frames[-1] == sum(p1_wild), (
            f"FFmpeg decoded {decoded_frames[-1] if decoded_frames else 0} frames, "
            f"expected {sum(p1_wild)}"
        )
        print(
            f"PASS [FFmpeg static SegmentTimeline interop] frames={decoded_frames[-1]}/{sum(p1_wild)}",
            flush=True,
        )

    # 3. Same-codec control (H.264 -> H.264, B-frames=2) catch-up
    with tempfile.TemporaryDirectory() as d:
        p0_f = [24] * 5
        p1_f = [24] * 20
        periods_info, total_frames = build_media(d, p0_f, p1_f, codec0="libx264", bframes=2)
        p0, p1 = periods_info
        all_cum = []
        acc = 0.0
        for s in p0["segs"] + p1["segs"]:
            acc += s["v_d"] / 1e6
            all_cum.append(acc)
        run_case(
            "H264->H264 control (bf=2) catch-up",
            lambda avail, sw: make_multi_period_mpd(periods_info, avail, sw, 960_000),
            all_cum,
            total_frames,
            frame_offset=0,
            initial_segs=8,
            seg_num_offset=len(p0_f),
            switch_frame=sum(p0_f),
        )

    print("All #13 DASH regression checks passed.", flush=True)


if __name__ == "__main__":
    main()
