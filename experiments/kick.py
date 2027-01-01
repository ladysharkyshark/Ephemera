"""Summarize Kick discovery locally. Never print request data or exception messages."""

import argparse
import base64
import datetime
import json
import platform
import re
import urllib.error
import urllib.request
from pathlib import Path
from urllib.parse import parse_qs, urlsplit


def inspect_capture(path):
    broadcasts = set()
    live_urls = {}
    variants = {}
    for entry in json.loads(path.read_bytes())["log"]["entries"]:
        request = entry["request"]
        url = urlsplit(request["url"])
        response = entry["response"]
        content = response["content"]
        body = content.get("text", "")
        if content.get("encoding") == "base64":
            if "mpegurl" not in content.get(
                "mimeType", ""
            ) and "json" not in content.get("mimeType", ""):
                continue
            body = base64.b64decode(body).decode()
        status = int(response["status"])
        if url.hostname == "web.kick.com" and re.fullmatch(
            r"/api/v1/channels/[^/]+/livestream", url.path
        ):
            print("metadata", status)
            if status == 200 and body:
                stream = json.loads(body)["data"]["livestream"]
                if stream is None:
                    print("no livestream")
                else:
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
                if links.get("live"):
                    live = urlsplit(links["live"])
                    live_urls[live.hostname, live.path] = parse_qs(live.query).get(
                        "token"
                    )
        elif body.startswith("#EXTM3U"):
            if "#EXT-X-STREAM-INF:" in body:
                token = parse_qs(url.query).get("token")
                print(
                    "master",
                    status,
                    "matches playback path and token",
                    bool(token and token == live_urls.get((url.hostname, url.path))),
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
                        variants[lines[index + 1]] = fields.get("RESOLUTION")
                        print("variant", fields)
            else:
                print(
                    "media",
                    status,
                    "resolution",
                    variants.get(request["url"]),
                    "segments",
                    body.count("#EXTINF:"),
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
                    stream = json.loads(response.read(1000000))["data"]["livestream"]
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
    args = parser.parse_args()
    print(
        datetime.datetime.now(datetime.UTC).isoformat(),
        "Python",
        platform.python_version(),
    )
    for number, capture in enumerate(args.captures, 1):
        print("capture", number)
        try:
            inspect_capture(capture)
        except (OSError, ValueError, LookupError, TypeError, AttributeError) as error:
            raise SystemExit(
                f"Cannot inspect capture ({type(error).__name__})"
            ) from None
    if args.public:
        probe(args.public)
