"""Remote, headless playback through the daemon. No direct archive access."""

import http.server
import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import xml.etree.ElementTree as ET
from pathlib import Path
from urllib.parse import urljoin, urlsplit

import gi

gi.require_version("Gst", "1.0")
from gi.repository import Gst

for key in ("https_proxy", "http_proxy", "all_proxy"):
    os.environ.pop(key, None)
    os.environ.pop(key.upper(), None)
Gst.init(None)
base = sys.argv[1]
recording = "/recordings/kick/fixture"
item = "/subscriptions/kick/example"
ff = ["ffmpeg", "-nostdin", "-v", "error"]
initial, total = 8, 14
segment_seconds = 1
catch_up = os.getenv("EPHEMERA_DVR_CATCH_UP") == "1"
if catch_up:
    # Two-second single-codec segments matching Kick live capture for #43.
    # Stay under 1024 frames (40.96 s at 25 fps) so 10-bit frame IDs stay unique.
    segment_seconds, initial, total = 2, 10, 20
hd = os.getenv("EPHEMERA_DVR_HD") == "1"
fps = 60 if hd else 25
width, height = (1920, 1080) if hd else (320, 160)
growth = None
backfilling = True
delayed = None
release = threading.Event()


def report(*args):
    print(*args, file=sys.stderr, flush=True)


def generate(root):
    # Ten luma blocks encode a frame ID independent of compression noise.
    total_seconds = total * segment_seconds
    frames = bytearray()
    for i in range(total_seconds * fps):
        row = b"".join(bytes([224 if i >> bit & 1 else 32]) * 32 for bit in range(10))
        frames.extend(row * 160 + bytes([128]) * (320 * 80))
    subprocess.run(
        ff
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
            "pipe:0",
            "-f",
            "lavfi",
            "-i",
            f"sine=f=440:r=48000:d={total_seconds}",
            "-f",
            "lavfi",
            "-i",
            f"sine=f=880:r=48000:d={total_seconds}",
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "2:a",
            "-vf",
            f"scale={width}:{height}:flags=neighbor",
            "-metadata:s:a:0",
            "language=eng",
            "-metadata:s:a:1",
            "language=fra",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-threads",
            "2",
            "-g",
            str(fps * segment_seconds),
            "-sc_threshold",
            "0",
            "-bf",
            "2",
            "-c:a",
            "aac",
            "-f",
            "segment",
            "-segment_time",
            str(segment_seconds),
            "-segment_format",
            "mpegts",
            str(root / "%d.ts"),
        ],
        input=frames,
        check=True,
    )
    if catch_up:
        return [(root / f"{i}.ts").read_bytes() for i in range(total)], []
    # The commentary rendition has a separate sequence space, clock and
    # segment cadence. Its first packet leads the video by 100 ms.
    subprocess.run(
        ff
        + [
            "-f",
            "lavfi",
            "-i",
            "sine=f=660:r=48000",
            "-c:a",
            "aac",
            "-frames:a",
            "672",
            "-f",
            "segment",
            "-segment_time",
            "0.512",
            "-segment_format",
            "mpegts",
            str(root / "sound-%d.ts"),
        ],
        check=True,
    )
    return (
        [(root / f"{i}.ts").read_bytes() for i in range(total)],
        [(root / f"sound-{i}.ts").read_bytes() for i in range(28)],
    )


def audio_count(count):
    return (1000 * count + 100 + 511) // 512


def available():
    return (
        initial
        if growth is None
        else min(total, initial + int((time.monotonic() - growth) // segment_seconds))
    )


def start_growth():
    global growth
    growth = time.monotonic()


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        name = urlsplit(self.path).path[1:]
        count = available()
        status = 200
        if name == "status":
            status = 204 if count == total else 200
            body = b""
        elif name == "master.m3u8":
            extra_audio = (
                ""
                if catch_up
                else '#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="sound",NAME="French",LANGUAGE="fr",DEFAULT=NO\n'
                '#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="sound",NAME="Commentary",LANGUAGE="es",DEFAULT=NO,URI="sound.m3u8?private"\n'
            )
            body = (
                "#EXTM3U\n"
                '#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="sound",NAME="main",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES\n'
                + extra_audio
                + f'#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION={width}x{height},FRAME-RATE={fps},AUDIO="sound"\nvideo.m3u8?private\n'
            ).encode()
        elif name == "sound.m3u8":
            body = (
                "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:3200\n"
                "#EXT-X-PROGRAM-DATE-TIME:2027-01-01T00:00:29.900Z\n"
                + "".join(
                    f"#EXTINF:0.512,\nsound-{i}.ts?private\n"
                    for i in range(audio_count(count))
                )
                + ("#EXT-X-ENDLIST\n" if count == total else "")
            ).encode()
        elif name.startswith("sound-"):
            number = int(name[6:-3])
            assert 0 <= number < audio_count(count)
            body = sound[number]
        elif name == "video.m3u8":

            def reference(i):
                gap = "#EXT-X-GAP\n" if backfilling and 4 <= i < 7 else ""
                return f"#EXTINF:{segment_seconds}.0,\n{gap}{i}.ts?private\n"

            body = (
                f"#EXTM3U\n#EXT-X-TARGETDURATION:{segment_seconds}\n#EXT-X-MEDIA-SEQUENCE:100\n"
                "#EXT-X-PROGRAM-DATE-TIME:2027-01-01T00:00:30Z\n"
                + "".join(reference(i) for i in range(count))
                + ("#EXT-X-ENDLIST\n" if count == total else "")
            ).encode()
        else:
            number = int(name.removesuffix(".ts"))
            assert 0 <= number < count
            if number == delayed:
                assert release.wait(5)
            body = segments[number]
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def request(path, method="GET", data=None, headers=None):
    payload = None if data is None else json.dumps(data).encode()
    req = urllib.request.Request(
        urljoin(base, path),
        method=method,
        data=payload,
        headers=headers or {"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=8) as response:
        return response.read()


def api(*args):
    body = request(*args)
    assert b"private" not in body and b".ts" not in body
    return json.loads(body)


def fails(expected, *args, **kwargs):
    try:
        request(*args, **kwargs)
    except urllib.error.HTTPError as error:
        assert error.code == expected, error
        assert not error.read()
    else:
        raise AssertionError(f"expected HTTP {expected}")


def wait_for(test, seconds=12):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if test():
            return
        time.sleep(0.05)
    raise AssertionError(api(item))


def play(url, completed=False, preview_start=None):
    player = Gst.ElementFactory.make("playbin3")
    player.props.uri = url
    video, audio = [], []

    def handoff(sink, buf, pad, kind):
        if kind == "video":
            row = buf.extract_dup(0, width)
            video.append(
                sum(
                    (row[(2 * bit + 1) * width // 20] > 128) << bit for bit in range(10)
                )
            )
        else:
            audio.append(buf.duration)

    for kind in ("video", "audio"):
        sink = Gst.ElementFactory.make("fakesink")
        sink.props.sync = True
        sink.props.signal_handoffs = True
        sink.connect("handoff", handoff, kind)
        player.set_property(kind + "-sink", sink)
    bus = player.get_bus()
    choices = {}
    selected = set()

    def check():
        types = Gst.MessageType
        while msg := bus.pop_filtered(
            types.ERROR | types.EOS | types.STREAM_COLLECTION | types.STREAMS_SELECTED
        ):
            if msg.type == types.ERROR:
                raise AssertionError(msg.parse_error())
            if msg.type == types.EOS:
                return True
            if msg.type == types.STREAM_COLLECTION:
                collection = msg.parse_stream_collection()
                choices.clear()
                for i in range(collection.get_size()):
                    stream = collection.get_stream(i)
                    if stream.get_stream_type() & Gst.StreamType.VIDEO:
                        choices["video"] = stream.get_stream_id()
                    elif stream.get_stream_type() & Gst.StreamType.AUDIO:
                        tags = stream.get_tags()
                        language = (
                            tags.get_string(Gst.TAG_LANGUAGE_CODE)[1] if tags else None
                        )
                        choices[language] = stream.get_stream_id()
            else:
                selected.clear()
                selected.update(
                    msg.streams_selected_get_stream(i).get_stream_id()
                    for i in range(msg.streams_selected_get_size())
                )
        return False

    def pause():
        player.set_state(Gst.State.PAUSED)
        assert player.get_state(6 * Gst.SECOND)[1] == Gst.State.PAUSED
        assert not check()

    def seek(frame):
        video.clear()
        audio.clear()
        target = frame * Gst.SECOND // fps
        assert player.seek_simple(
            Gst.Format.TIME, Gst.SeekFlags.FLUSH | Gst.SeekFlags.ACCURATE, target
        )
        assert player.get_state(6 * Gst.SECOND)[1] == Gst.State.PAUSED
        assert not check()
        player.set_state(Gst.State.PLAYING)
        wait_for(lambda: len(video) >= 5, 5)
        report("seek", frame, video[:5])
        assert video[:5] == list(range(frame, frame + 5))

    try:
        pause()
        query = Gst.Query.new_seeking(Gst.Format.TIME)
        assert player.query(query)
        report(
            "initial",
            player.query_position(Gst.Format.TIME),
            "seekable",
            query.parse_seeking(),
        )
        assert query.parse_seeking().seekable
        if preview_start is not None:
            player.set_state(Gst.State.PLAYING)
            wait_for(lambda: len(video) >= 5, 5)
            assert video[:5] == list(range(preview_start, preview_start + 5)), video[:5]
            return
        if completed:
            report("streams", list(choices))
            assert {"video", "en", "fr", "es"} <= choices.keys()
            streams = [choices["video"], choices["es"]]
            assert player.send_event(Gst.Event.new_select_streams(streams))
            start = (total - 2) * fps
            seek(start)
            wait_for(check, 8)
            assert selected == set(streams), selected
            assert video == list(range(start, total * fps)), (video[:5], video[-5:])
            # The commentary starts 100 ms early and its final complete AAC
            # fragment runs past the video. playbin3 drains the entire tail.
            remaining = len(sound) * 0.512 - 0.1 - start / fps
            assert abs(sum(audio) / Gst.SECOND - remaining) < 0.001, (
                sum(audio) / Gst.SECOND
            )
            return
        start_growth()
        player.set_state(Gst.State.PLAYING)
        wait_for(lambda: len(video) >= 5, 5)
        assert video[0] > 0, video
        pause()
        seek(0)
        pause()
        frozen = len(video)
        position = player.query_position(Gst.Format.TIME)
        time.sleep(0.35)
        assert (
            len(video) == frozen and player.query_position(Gst.Format.TIME) == position
        )
        player.set_state(Gst.State.PLAYING)
        wait_for(lambda: len(video) > frozen + 3, 5)
        pause()
        assert video == list(range(len(video))), video
        seek(84)
        pause()
        seek(0)
        end = time.monotonic() + 25
        while time.monotonic() < end:
            if check():
                break
            time.sleep(0.025)
        else:
            raise AssertionError("no EOS")
        report("complete", len(video), video[:4], video[-4:], sum(audio) / Gst.SECOND)
        assert video == list(range(total * fps))
        assert abs(sum(audio) / Gst.SECOND - total) <= 1024 / 48000
    finally:
        player.set_state(Gst.State.NULL)


def elementary(data, stream, video):
    # Normalize H.264 length prefixes and AAC transport headers before
    # comparing the compressed bytes. This must never decode or re-encode.
    fmt = "h264" if video else "adts"
    raw = subprocess.check_output(
        ff + ["-i", "pipe:0", "-map", f"0:{stream}", "-c", "copy", "-f", fmt, "pipe:1"],
        input=data,
    )
    return re.split(b"\x00\x00+\x01", raw)[1:] if video else raw


def probe(data):
    return json.loads(
        subprocess.check_output(
            [
                "ffprobe",
                "-v",
                "error",
                "-of",
                "json",
                "-show_entries",
                "stream=index,time_base:stream_tags=language:packet=stream_index,dts,pts,duration,flags",
                "pipe:0",
            ],
            input=data,
        )
    )


def validate_packets(url, manifest):
    tracks = manifest.findall(".//{*}AdaptationSet")
    assert [t.get("lang") for t in tracks] == [None, "en", "fr", "es"]
    for i, track in enumerate(tracks):
        template = track.find(".//{*}SegmentTemplate")
        offset = int(template.get("presentationTimeOffset")) / int(
            template.get("timescale")
        )
        init = request(urljoin(url, template.get("initialization")))
        assert b"moov" in init and b"mdat" not in init
        originals = sound if i == 3 else segments
        stream = 0 if i == 3 else i
        for n in (0, 1, len(originals) - 1):
            media = template.get("media").replace("$Number$", str(n + 1))
            fragment = request(urljoin(url, media))
            assert b"moof" in fragment and b"mdat" in fragment
            source = originals[n]
            copied = init + fragment
            assert elementary(copied, 0, i == 0) == elementary(
                source, stream, i == 0
            ), (i, n)
            a, b = probe(source), probe(copied)
            if i:
                assert (
                    b["streams"][0]["tags"]["language"] == ("eng", "fra", "spa")[i - 1]
                )
            # Map all samples from the source anchor into the same period.
            anchor = next(p["pts"] for p in a["packets"] if p["stream_index"] == 0)
            start = n * 0.512 - 0.1 if i == 3 else n
            src = [p for p in a["packets"] if p["stream_index"] == stream]
            out = b["packets"]
            timescale = int(b["streams"][0]["time_base"].split("/")[1])
            assert len(src) == len(out) and "K" in out[0]["flags"]
            for before, after in zip(src, out, strict=True):
                for k in ("pts", "dts"):
                    expected = (before[k] - anchor) / 90000 + start
                    actual = after[k] / timescale - offset
                    assert abs(expected - actual) < 1.01 / timescale, (
                        i,
                        n,
                        k,
                        expected,
                        actual,
                    )
    report("Compressed video and three AAC tracks match input packets and clocks")


def run():
    global backfilling, initial, delayed
    assert api("/recordings") == []
    api("/subscriptions", "POST", {"url": "https://kick.com/example"})

    def ready():
        status = api(item).get("capture", {})
        return status.get("video_fragments") == initial and status.get(
            "audio_fragments"
        ) == audio_count(initial)

    # The writer prioritizes the live edge. The player must also open the
    # recording while the middle of the visible window is still missing.
    wait_for(lambda: api(item).get("capture", {}).get("video_fragments") == initial - 3)
    sparse = api(recording + "/playback", "POST")
    assert len(sparse["ranges"]) == 2
    history, edge = sparse["windows"]
    assert edge["playback_us"] == {"start": 7_000_000, "end": 8_000_000}
    assert sparse["manifest_url"] == edge["manifest_url"]
    edge_url = urljoin(base, edge["manifest_url"])
    play(edge_url, preview_start=7 * fps)
    play(urljoin(base, history["manifest_url"]), preview_start=0)
    last = urljoin(edge_url, "1/0/1.m4s")
    before = request(last)
    backfilling = False
    wait_for(ready)
    assert api("/playback/" + sparse["id"])["windows"] == sparse["windows"]
    assert request(last) == before
    request("/playback/" + sparse["id"], "DELETE")
    detail = api(recording)
    assert detail["growing"] and detail["channel"] == "example", detail
    assert api("/recordings") == [
        {k: v for k, v in detail.items() if k not in ("ranges", "video", "audio")}
    ]
    assert [a["language"] for a in detail["audio"]] == ["en", "fr", "es"], detail[
        "audio"
    ]
    assert detail["ranges"][0]["broadcast_us"] == {
        "start": 30_000_000,
        "end": 38_000_000,
    }
    fails(409, recording + "/playback?revision=0", "POST")
    session = api(recording + f"/playback?revision={detail['revision']}", "POST")
    assert len(session["windows"]) == 1
    assert api("/playback/" + session["id"]) == session
    url = urljoin(base, session["manifest_url"])
    body = request(url)
    assert b"private" not in body
    assert ET.fromstring(body).get("type") == "dynamic"
    first = urljoin(url, "0/0/1.m4s")
    pinned = request(first)
    assert request(first, headers={"Range": "bytes=12-57"}) == pinned[12:58]
    assert request(first, headers={"Range": "bytes=-13"}) == pinned[-13:]
    fails(416, first, headers={"Range": f"bytes={len(pinned)}-"})
    fails(404, urljoin(url, "0/0/0.m4s"))
    fails(404, urljoin(url, "0/0/9.m4s"))
    # Complete the second of two new video requests first. Refresh the
    # original manifest while the earlier request is still in flight.
    delayed = initial
    initial += 2
    try:
        wait_for(lambda: len(api(recording)["ranges"]) == 2, 4)
        during = ET.fromstring(request(url)).get("type")
    finally:
        release.set()
    wait_for(ready)
    repaired = api("/playback/" + session["id"])
    assert during == "dynamic"
    assert repaired["ranges"] == api(recording)["ranges"]
    assert len(repaired["windows"]) == 1
    assert repaired["windows"][0]["playback_us"]["end"] == initial * 1_000_000
    play(url)
    wait_for(lambda: api(item)["status"] == "offline")
    manifest = ET.fromstring(request(url))
    assert manifest.get("type") == "static"
    detail = api(recording)
    assert not detail["growing"]
    assert detail["stored_bytes"] == sum(map(len, segments + sound))
    assert detail["ranges"][0]["broadcast_us"]["end"] == 44_000_000
    final = api("/playback/" + session["id"])
    assert all(final[k] == v for k, v in detail.items())
    assert request(first) == pinned
    validate_packets(url, manifest)
    request("/playback/" + session["id"], "DELETE")
    fails(410, url)
    fails(410, first)
    finished = api(recording + "/playback", "POST")
    play(urljoin(base, finished["manifest_url"]), completed=True)


with tempfile.TemporaryDirectory() as tmp:
    segments, sound = generate(Path(tmp))
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as platform:
        threading.Thread(target=platform.serve_forever, daemon=True).start()
        print(platform.server_port, flush=True)
        assert sys.stdin.readline().strip() == "ready"
        try:
            if binary := os.environ.get("EPHEMERA_TEST_DESKTOP"):
                import desktop

                # Leave a long enough runway to distinguish normal and
                # accelerated playback before the live edge takes over.
                backfilling = False
                if not catch_up:
                    initial = 12
                desktop.run(binary, base, api, start_growth, fps)
            else:
                run()
        finally:
            platform.shutdown()
