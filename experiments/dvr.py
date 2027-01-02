#!/usr/bin/env python3
"""Loopback-only DASH test. 24 frames and 45 AAC packets per 960 ms."""

import argparse
import datetime
import http.server
import os
import subprocess
import tempfile
import threading
import time
from itertools import pairwise
from pathlib import Path
from typing import ClassVar
from xml.etree import ElementTree as ET

import gi

gi.require_version("Gst", "1.0")
from gi.repository import Gst

for key in ("http_proxy", "https_proxy", "all_proxy"):
    os.environ.pop(key, None)
    os.environ.pop(key.upper(), None)
Gst.init(None)
ns = "urn:mpeg:dash:schema:mpd:2011"
ET.register_namespace("", ns)
step = 0.96
ff = ["ffmpeg", "-nostdin", "-v", "error"]
parser = argparse.ArgumentParser()
parser.add_argument("--static", action="store_true")
parser.add_argument(
    "--duration",
    action="store_true",
    help="Use constant segment durations for the tail",
)
parser.add_argument("--rate", type=float, default=1.5)
parser.add_argument(
    "--initial",
    type=int,
    choices=range(7, 15),
    default=8,
    help="Segments available when the viewer joins",
)
parser.add_argument("--control", action="store_true", help="Use H.264 for both periods")
parser.add_argument(
    "--bound",
    action="store_true",
    help="Specify the available duration of the live period",
)
parser.add_argument(
    "--expand", action="store_true", help="One timeline entry per segment"
)
parser.add_argument(
    "--catch-up",
    action="store_true",
    help="Extend to 30 segments and return to 1x near live",
)
parser.add_argument("--trace", action="store_true")
parser.add_argument(
    "--remux",
    action="store_true",
    help="Pass the prefix through MKV and tail through MPEG-TS before DASH packaging",
)
args = parser.parse_args()
if args.catch_up and (args.static or args.rate != 1.5 or args.initial != 8):
    parser.error(
        "Catch-up test requires a growing tail and default rate and initial depth"
    )
if args.duration and args.expand:
    parser.error("Choose one segment addressing mode")
total = 30 if args.catch_up else 15
duration = total * step
expected = list(range(total * 24))
work = tempfile.TemporaryDirectory()
os.chdir(work.name)

# Encode once, then split on AAC packet boundaries to avoid a second encoder delay.
aac = subprocess.check_output(
    ff
    + ["-f", "lavfi", "-i", "sine=f=625:r=48000:d=30", "-c:a", "aac", "-f", "adts", "-"]
)
packets = []
while len(packets) < total * 45 + 1:
    assert aac[:1] == b"\xff"
    n = int.from_bytes(aac[3:6], "big") >> 5 & 8191
    packets.append(aac[:n])
    aac = aac[n:]
root = None
for i, count in enumerate((5, total - 5)):
    offset = i * 5
    Path("tone.aac").write_bytes(
        b"".join(packets[1 + 45 * offset : 1 + 45 * (offset + count)])
    )
    # Encode a ten-bit frame ID into large luma blocks.
    frames = bytearray()
    for frame in range(offset * 24, (offset + count) * 24):
        row = b"".join(
            bytes([224 if frame >> bit & 1 else 32]) * 32 for bit in range(10)
        )
        frames.extend(row * 160 + bytes([128]) * (320 * 80))
    codec = (
        ["libx264", "-bf", "0"]
        if i or args.control
        else ["libaom-av1", "-cpu-used", "8"]
    )
    encode = ff + [
        "-f",
        "rawvideo",
        "-pix_fmt",
        "yuv420p",
        "-s",
        "320x160",
        "-r",
        "25",
        "-i",
        "-",
        "-i",
        "tone.aac",
        "-c:v",
        *codec,
        "-threads",
        "2",
        "-force_key_frames",
        "expr:gte(n,n_forced*24)",
        "-g",
        "24",
        "-sc_threshold",
        "0",
        "-c:a",
        "copy",
    ]
    if args.remux:
        source = "live.ts" if i else "archive.mkv"
        subprocess.run(encode + [source], input=frames, check=True)
        encode = ff + ["-i", source, "-map", "0:v", "-map", "0:a", "-c", "copy"]
        if i:
            encode.extend(["-tag:v", "avc1", "-tag:a", "mp4a"])
    subprocess.run(
        encode
        + [
            "-bsf:a",
            "aac_adtstoasc",
            "-f",
            "dash",
            "-seg_duration",
            "0.96",
            "-init_seg_name",
            f"{i}-$RepresentationID$.mp4",
            "-media_seg_name",
            f"{i}-$RepresentationID$-$Number$.m4s",
            f"{i}.mpd",
        ],
        input=None if args.remux else frames,
        check=True,
    )
    doc = ET.parse(f"{i}.mpd").getroot()
    period = doc.find("{*}Period")
    period.attrib.update(id=str(i), start=f"PT{offset * step}S")
    if not i:
        root = doc
        period.set("duration", "PT4.8S")
    else:
        root.append(period)
    for timeline in period.findall(".//{*}SegmentTimeline"):
        if not i:
            # MKV timebase rounding can change AAC durations. Keep the actual prefix timeline.
            assert sum(int(entry.get("r", "0")) + 1 for entry in timeline) == count
            continue
        assert len(timeline) == 1 and int(timeline[0].get("r")) == count - 1, (
            ET.tostring(timeline)
        )


def stamp(t):
    return (
        datetime.datetime.fromtimestamp(t, datetime.UTC)
        .isoformat()
        .replace("+00:00", "Z")
    )


root.set("mediaPresentationDuration", f"PT{duration:.2f}S")
history = []
early = []
lock = threading.Lock()


class Handler(http.server.SimpleHTTPRequestHandler):
    extensions_map: ClassVar = {
        ".mpd": "application/dash+xml",
        ".m4s": "video/iso.segment",
    }

    def log_message(self, *args):
        pass

    def do_GET(self):
        available = (
            total if args.static else min(total, int((time.time() - start) / step))
        )
        if args.trace and self.path.startswith("/1-0-"):
            print(
                "request",
                self.path,
                "available",
                available,
                "elapsed",
                round(time.monotonic() - began, 3),
            )
        if self.path == "/live.mpd":
            with lock:
                history.append(available)
                manifest = ET.fromstring(ET.tostring(root))
                if available < total:
                    del manifest.attrib["mediaPresentationDuration"]
                    manifest.attrib.update(
                        type="dynamic",
                        availabilityStartTime=stamp(start),
                        publishTime=stamp(time.time()),
                        minimumUpdatePeriod="PT0.5S",
                        suggestedPresentationDelay="PT2S",
                        timeShiftBufferDepth="PT30S",
                    )
                    for timeline in manifest.findall("{*}Period")[1].findall(
                        ".//{*}SegmentTimeline"
                    ):
                        timeline[0].set("r", str(available - 6))
                    if args.bound:
                        manifest.findall("{*}Period")[1].set(
                            "duration", f"PT{(available - 5) * step:.2f}S"
                        )
                if args.expand:
                    for timeline in manifest.findall("{*}Period")[1].findall(
                        ".//{*}SegmentTimeline"
                    ):
                        d = timeline[0].get("d")
                        timeline.clear()
                        for _ in range(available - 5):
                            ET.SubElement(timeline, f"{{{ns}}}S", d=d)
                if args.duration:
                    for template in manifest.findall("{*}Period")[1].findall(
                        ".//{*}SegmentTemplate"
                    ):
                        timeline = template.find("{*}SegmentTimeline")
                        template.set("duration", timeline[0].get("d"))
                        template.remove(timeline)
                data = ET.tostring(manifest)
            self.send_response(200)
            self.send_header("Content-Type", "application/dash+xml")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        elif (
            self.path.startswith("/1-")
            and self.path.endswith(".m4s")
            and int(self.path.split("-")[-1][:-4]) + 5 > available
        ):
            early.append(self.path)
            self.send_error(404)
        else:
            super().do_GET()


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
began = time.monotonic()
start = time.time() - args.initial * step
threading.Thread(target=server.serve_forever, daemon=True).start()
p = Gst.ElementFactory.make("playbin3")
p.props.uri = f"http://127.0.0.1:{server.server_port}/live.mpd"
video, audio = [], []


def handoff(sink, buf, pad, kind):
    now = time.monotonic()
    if kind == "video":
        row = buf.extract_dup(0, 320)
        video.append((now, sum((row[b * 32 + 16] > 128) << b for b in range(10))))
    else:
        audio.append((now, buf.duration))


for kind in ("video", "audio"):
    sink = Gst.ElementFactory.make("fakesink")
    sink.props.sync = True
    sink.props.signal_handoffs = True
    sink.connect("handoff", handoff, kind)
    p.set_property(kind + "-sink", sink)
p.set_property("audio-filter", Gst.ElementFactory.make("scaletempo"))
bus = p.get_bus()
p.set_state(Gst.State.PAUSED)
preroll = p.get_state(6 * Gst.SECOND)[1]
initial = p.query_position(Gst.Format.TIME)[1]
seek = p.seek(
    args.rate,
    Gst.Format.TIME,
    Gst.SeekFlags.FLUSH | Gst.SeekFlags.ACCURATE,
    Gst.SeekType.SET,
    0,
    Gst.SeekType.NONE,
    -1,
)
p.set_state(Gst.State.PLAYING)
changed = None
deadline = time.monotonic() + duration + 10
msg = None
while time.monotonic() < deadline:
    msg = bus.timed_pop_filtered(
        20 * Gst.MSECOND, Gst.MessageType.ERROR | Gst.MessageType.EOS
    )
    if msg:
        break
    if args.catch_up and changed is None and video:
        position = video[-1][1] / 25
        lag = time.time() - start - position
        if lag <= 4:
            changed = position
            ok = p.seek(
                1.0,
                Gst.Format.TIME,
                Gst.SeekFlags.FLUSH | Gst.SeekFlags.ACCURATE,
                Gst.SeekType.SET,
                (video[-1][1] + 1) * 40000000,
                Gst.SeekType.NONE,
                -1,
            )
            print("return to 1x", ok, "at", changed, "lag", round(lag, 3))
            if not ok:
                break
target = (
    duration / args.rate
    if changed is None
    else changed / args.rate + duration - changed
)
status = (
    "timeout"
    if not msg
    else "EOS"
    if msg.type == Gst.MessageType.EOS
    else str(msg.parse_error())
)
p.set_state(Gst.State.NULL)
server.shutdown()
ids = [f for _, f in video]
print(
    Gst.version_string(),
    args,
    "initial",
    round(initial / 1e9, 3),
    "seek",
    seek,
    "MPDs",
    history,
    "early",
    early,
)
print(status, "frames", len(ids), ids[:3], ids[-3:], "exact", ids == expected)
for label, rows in [("video", video), ("audio", audio)]:
    if len(rows) > 1 and 120 in ids:
        edge = video[ids.index(120)][0]
        gaps = [(b[0], 1000 * (b[0] - a[0])) for a, b in pairwise(rows)]
        latest, gap = max(gaps, key=lambda g: g[1])
        print(
            label,
            "span",
            round(rows[-1][0] - rows[0][0], 3),
            "max gap ms",
            round(gap, 1),
            "at frame",
            min(video, key=lambda v: abs(v[0] - latest))[1],
            "near switch",
            round(max((g for t, g in gaps if abs(t - edge) < 0.12), default=0), 1),
        )
print("audio seconds", round(sum(d for _, d in audio) / 1e9, 4))
if (
    status != "EOS"
    or (args.catch_up and changed is None)
    or not seek
    or early
    or ids != expected
    or abs(sum(d for _, d in audio) / 1e9 - target) > 0.1
    or not history
    or history[-1] != total
):
    raise SystemExit("incomplete presentation")
