"""Summarize Kick discovery locally. Never print request data or exception messages."""

import argparse
import base64
import collections
import datetime
import itertools
import json
import platform
import re
import subprocess
import urllib.error
import urllib.request
from pathlib import Path
from urllib.parse import parse_qs, urljoin, urlsplit


def audio_packets(data):
    """Compare only complete interior packets of a single captured AAC track."""
    probe = subprocess.run(
        [
            "ffprobe",
            "-v",
            "quiet",
            "-protocol_whitelist",
            "pipe",
            "-f",
            "mpegts",
            "-select_streams",
            "a",
            "-show_data_hash",
            "sha256",
            "-show_entries",
            "stream=codec_name:packet=pts,data_hash",
            "-of",
            "json",
            "pipe:0",
        ],
        check=False,
        input=data,
        capture_output=True,
        timeout=10,
    )
    if probe.returncode:
        return {}
    result = json.loads(probe.stdout)
    if [s.get("codec_name") for s in result.get("streams", [])] != ["aac"]:
        return {}
    return {
        p["pts"]: p["data_hash"]
        for p in result.get("packets", [])[1:-1]
        if "pts" in p and "data_hash" in p
    }


def inspect_capture(path, frames):
    broadcasts = set()
    playback = {}
    segments = {}
    sampled = set()
    samples = {}
    start = None
    variants = {}
    vod_audio = collections.defaultdict(dict)
    for entry in json.loads(path.read_bytes())["log"]["entries"]:
        request = entry["request"]
        if request.get("method") == "OPTIONS":
            continue
        elapsed = None
        if entry.get("startedDateTime"):
            instant = datetime.datetime.fromisoformat(entry["startedDateTime"])
            start = start or instant
            elapsed = round((instant - start).total_seconds(), 2)
        url = urlsplit(request["url"])
        response = entry["response"]
        content = response["content"]
        body = content.get("text", "")
        # Live segments may be generic binary responses with CDN-specific URLs.
        live_binary = content.get("mimeType") == "application/octet-stream" and (
            url.hostname or ""
        ).endswith(".live-video.net")
        if live_binary or content.get("mimeType") == "video/mp2t":
            variant, program_time = segments.get(request["url"], (None, None))
            print("TS", elapsed, variant, int(response["status"]))
            if (
                (frames or (variant and variant not in sampled))
                and response["status"] == 200
                and content.get("encoding") == "base64"
                and body
            ):
                data = base64.b64decode(body)
                if (
                    frames
                    and program_time
                    and variant
                    and variant[0] == "vod"
                    and variant[1]
                ):
                    packets = audio_packets(data)
                    if packets:
                        vod_audio[program_time][variant[1]] = packets
                padded = len(data) - len(data.rstrip(b"\x00")) >= 188
                fields = (
                    "stream=codec_name,width,height,channels,sample_rate,avg_frame_rate"
                )
                if frames:
                    fields += ":frame=height,width"
                probe = subprocess.run(
                    [
                        "ffprobe",
                        "-v",
                        "quiet",
                        "-protocol_whitelist",
                        "pipe",
                        "-f",
                        "mpegts",
                        "-show_entries",
                        fields,
                        "-of",
                        "json",
                        "pipe:0",
                    ],
                    check=False,
                    input=data,
                    capture_output=True,
                    timeout=10,
                )
                if probe.returncode == 0:
                    result = json.loads(probe.stdout)
                    streams = result.get("streams", [])
                    if frames:
                        video = [f for f in result.get("frames", []) if "height" in f]
                        sizes = {(f["width"], f["height"]) for f in video}
                        if len(sizes) == 1:
                            size = sizes.pop()
                            rates = {
                                s.get("avg_frame_rate")
                                for s in streams
                                if "height" in s
                            }
                            rate = rates.pop() if len(rates) == 1 else None
                            sample = samples.setdefault((*size, rate), [])
                            sample.append((elapsed, len(video), padded))
                        else:
                            print("mixed or missing video frames", elapsed)
                    if streams and variant not in sampled:
                        print("streams", streams)
                        sampled.add(variant)
                else:
                    print("ffprobe could not read response", elapsed)
            continue
        if content.get("encoding") == "base64":
            if "mpegurl" not in content.get(
                "mimeType", ""
            ) and "json" not in content.get("mimeType", ""):
                continue
            body = base64.b64decode(body).decode()
        status = int(response["status"])
        if (
            url.hostname == "kick.com"
            and re.fullmatch(r"/[\w-]+", url.path)
            and r"\"livestream\":null" in body
        ):
            print("page contains null livestream", status)
        if url.hostname == "kick.com" and re.fullmatch(
            r"/api/v2/channels/[^/]+/info", url.path
        ):
            print("channel info", status)
            if status == 200 and body:
                info = json.loads(body)
                stream = info.get("livestream")
                if (
                    info.get("slug") != url.path.split("/")[-2]
                    or "livestream" not in info
                ):
                    print("unconfirmed channel")
                elif stream is None:
                    print("offline")
                elif stream.get("is_live") is True and stream.get("vod_id"):
                    broadcasts.add(stream["vod_id"])
                    print(
                        "live with broadcast ID",
                        "playback URL present",
                        bool(info.get("playback_url")),
                    )
                else:
                    print("unconfirmed broadcast")
        elif url.hostname == "web.kick.com" and re.fullmatch(
            r"/api/v1/channels/[^/]+/livestream", url.path
        ):
            print("metadata", status)
            if status == 200 and body:
                stream = json.loads(body)["data"].get("livestream")
                if not stream or not stream.get("id"):
                    print("no livestream metadata")
                else:
                    if broadcasts:
                        print("previously observed ID", str(stream["id"]) in broadcasts)
                    broadcasts.add(str(stream["id"]))
                    print("broadcast present")
        elif url.hostname == "web.kick.com" and re.fullmatch(
            r"/api/v1/stream/[^/]+/playback", url.path
        ):
            auth = any(h["name"].lower() == "authorization" for h in request["headers"])
            print("playback", status, "authorization header", auth)
            if status == 200 and body:
                result = json.loads(body)
                broadcast = url.path.split("/")[-2]
                matches = broadcast in broadcasts and broadcast == str(
                    result["video_session"]["video_id"]
                )
                print("broadcast IDs match", matches)
                links = result["playback_url"]
                print(
                    "available fields",
                    [k for k in ("live", "dvr", "vod") if links.get(k)],
                )
                for kind in ("live", "dvr", "vod"):
                    if links.get(kind):
                        link = urlsplit(links[kind])
                        playback[link.hostname, link.path] = (
                            kind,
                            parse_qs(link.query).get("token"),
                        )
        elif body.startswith("#EXTM3U"):
            if "#EXT-X-STREAM-INF:" in body:
                token = parse_qs(url.query).get("token")
                kind, expected = playback.get(
                    (url.hostname, url.path), ("unknown", None)
                )
                print(
                    "master",
                    elapsed,
                    status,
                    kind,
                    "token match",
                    bool(token and token == expected),
                )
                print("audio declarations", body.count("#EXT-X-MEDIA:TYPE=AUDIO"))
                lines = body.splitlines()
                for index, line in enumerate(lines):
                    if line.startswith("#EXT-X-STREAM-INF:"):
                        fields = dict(
                            re.findall(
                                r"(BANDWIDTH|RESOLUTION|FRAME-RATE)=([0-9.x]+)", line
                            )
                        )
                        variants[urljoin(request["url"], lines[index + 1])] = (
                            kind,
                            fields.get("RESOLUTION"),
                        )
                        print("variant", fields)
            else:
                print(
                    "media",
                    elapsed,
                    status,
                    "resolution",
                    variants.get(request["url"]),
                    "segments",
                    body.count("#EXTINF:"),
                    "seconds",
                    round(sum(map(float, re.findall(r"#EXTINF:([\d.]+)", body)))),
                    "ended",
                    "#EXT-X-ENDLIST" in body,
                )
                program_time = None
                for line in body.splitlines():
                    if line.startswith("#EXT-X-PROGRAM-DATE-TIME:"):
                        program_time = line.split(":", 1)[1]
                    elif line and not line.startswith("#"):
                        segments[urljoin(request["url"], line)] = (
                            variants.get(request["url"]),
                            program_time,
                        )
                        program_time = None

    for (width, height, rate), records in samples.items():
        print(
            f"{width}x{height} at {rate} fps",
            len(records),
            "bodies",
            "first/last request (s)",
            records[0][0],
            records[-1][0],
            "frames decoded",
            sum(count for _, count, _ in records),
            "zero-padded bodies",
            sum(padded for _, _, padded in records),
        )
    for audio in vod_audio.values():
        for a, b in itertools.combinations(sorted(audio), 2):
            common = audio[a].keys() & audio[b].keys()
            if common:
                print(
                    "VOD AAC",
                    a,
                    b,
                    "same program time and PTS",
                    len(common),
                    "identical packets",
                    sum(audio[a][pts] == audio[b][pts] for pts in common),
                )


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def probe(channel):
    if not re.fullmatch(r"[a-zA-Z0-9_-]{1,25}", channel):
        raise ValueError
    opener = urllib.request.build_opener(NoRedirect)
    for stage, endpoint in [
        ("page", f"https://kick.com/{channel}"),
        ("channel info", f"https://kick.com/api/v2/channels/{channel}/info"),
        ("legacy metadata", f"https://kick.com/api/v2/channels/{channel}"),
        (
            "metadata",
            f"https://web.kick.com/api/v1/channels/{channel}/livestream?display_language=en",
        ),
    ]:
        try:
            with opener.open(endpoint, timeout=10) as response:
                print(stage, response.status)
                if stage == "metadata" and response.status == 200:
                    stream = json.loads(response.read(1000000))["data"].get(
                        "livestream"
                    )
                    print(
                        "broadcast present"
                        if stream and stream.get("id")
                        else "no confirmed broadcast"
                    )
        except urllib.error.HTTPError as error:
            print(stage, error.code)
        except (OSError, ValueError, KeyError, TypeError):
            print(stage, "transport or response error")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("captures", nargs="*", type=Path)
    parser.add_argument("--public", metavar="CHANNEL")
    parser.add_argument(
        "--frames",
        action="store_true",
        help="decode captured HTTP 200 TS bodies and report video heights",
    )
    args = parser.parse_args()
    print(
        datetime.datetime.now(datetime.UTC).isoformat(),
        "Python",
        platform.python_version(),
    )
    for number, capture in enumerate(args.captures, 1):
        print("capture", number)
        try:
            inspect_capture(capture, args.frames)
        except (
            OSError,
            ValueError,
            LookupError,
            TypeError,
            AttributeError,
            subprocess.TimeoutExpired,
        ) as error:
            raise SystemExit(
                f"Cannot inspect capture ({type(error).__name__})"
            ) from None
    if args.public:
        probe(args.public)
