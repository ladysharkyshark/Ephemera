"""Observe public Kick playback in a disposable Firefox profile."""

import argparse
import datetime
import json
import re
import socket
import subprocess
import tempfile
import time
from pathlib import Path

# Only return fixed labels, counts and status codes across the browser boundary.
OBSERVE = r"""
if (location.origin !== "https://kick.com" || location.pathname !== "/" + arguments[0])
    return null;
const video = document.querySelector("video");
const stats = {metadata: [], playback: [], matched: false, offlineHint: false};
const ids = new Set();
for (const script of document.scripts) {
    const text = script.textContent;
    if (!text.includes("livestream")) continue;
    const data = text.replaceAll('\\"', '"');
    stats.offlineHint ||= data.includes('"state":{"data":{"livestream":null');
    for (const match of data.matchAll(/"vod_id":"([a-f0-9-]{36})"/g))
        ids.add(match[1]);
}
for (const entry of performance.getEntriesByType("resource")) {
    const url = new URL(entry.name);
    if (url.hostname !== "web.kick.com") continue;
    if (url.pathname === "/api/v1/channels/" + arguments[0] + "/livestream")
        stats.metadata.push(entry.responseStatus);
    const match = url.pathname.match(/^\/api\/v1\/stream\/([^/]+)\/playback$/);
    if (match) {
        stats.playback.push(entry.responseStatus);
        stats.matched ||= ids.has(match[1]);
    }
}
if (video) {
    stats.height = video.videoHeight;
    stats.frames = video.getVideoPlaybackQuality().totalVideoFrames;
    stats.error = video.error?.code || 0;
    stats.paused = video.paused;
    if (video.paused && !video.ended && !stats.offlineHint && stats.matched) {
        video.muted = true;
        video.play().catch(() => {});
    }
}
return stats;
"""


def receive(stream):
    length = b""
    while (byte := stream.read(1)) != b":":
        if not byte.isdigit() or len(length) >= 8:
            raise SystemExit("Invalid Marionette response")
        length += byte
    return json.loads(stream.read(int(length)))


def observe(connection, channels):
    connection.settimeout(40)
    stream = connection.makefile("rb")
    if receive(stream).get("applicationType") != "gecko":
        raise SystemExit("Unexpected browser")
    sequence = 0

    def command(name, params):
        nonlocal sequence
        sequence += 1
        message = json.dumps([0, sequence, "WebDriver:" + name, params]).encode()
        connection.sendall(str(len(message)).encode() + b":" + message)
        kind, number, error, result = receive(stream)
        if kind != 1 or number != sequence or error:
            raise SystemExit(f"Firefox command failed ({name})")
        return result

    session = command(
        "NewSession", {"capabilities": {"alwaysMatch": {"pageLoadStrategy": "none"}}}
    )
    print(
        datetime.datetime.now(datetime.UTC).isoformat(),
        "Firefox",
        session["capabilities"]["browserVersion"],
        flush=True,
    )
    for channel in channels:
        command("Navigate", {"url": f"https://kick.com/{channel}"})
        start = time.monotonic()
        while time.monotonic() - start < 45:
            time.sleep(4)
            result = command(
                "ExecuteScript",
                {"script": OBSERVE, "args": [channel], "newSandbox": True},
            )["value"]
            if result is None:
                continue
            print(channel, round(time.monotonic() - start), result, flush=True)
            if result["offlineHint"] or (
                result["matched"] and result.get("frames", 0) > 30
            ):
                break


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("channels", nargs="+")
    args = parser.parse_args()
    if not all(re.fullmatch(r"[a-zA-Z0-9_-]{1,25}", slug) for slug in args.channels):
        parser.error("Expected channel slugs")
    with tempfile.TemporaryDirectory() as directory:
        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            address = reservation.getsockname()
        Path(directory, "user.js").write_text(
            f'user_pref("marionette.port", {address[1]});\n'
        )
        with subprocess.Popen(
            [
                "firefox",
                "--headless",
                "--no-remote",
                "--profile",
                directory,
                "--marionette",
                "about:blank",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ) as browser:
            try:
                for _ in range(300):
                    if browser.poll() is not None:
                        raise SystemExit("Firefox exited before startup")
                    try:
                        connection = socket.create_connection(address, timeout=1)
                    except OSError:
                        time.sleep(0.2)
                        continue
                    with connection:
                        observe(connection, args.channels)
                    return
                raise SystemExit("Firefox startup timed out")
            finally:
                browser.terminate()
                try:
                    browser.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    browser.kill()


if __name__ == "__main__":
    main()
