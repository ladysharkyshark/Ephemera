"""Check subscription edits and SSE across real daemon restarts, without Kick traffic."""

import concurrent.futures
import contextlib
import http.client
import json
import os
import selectors
import subprocess
import sys
import tempfile
from pathlib import Path

binary = Path(sys.argv[1]).resolve(strict=True)
env = os.environ.copy()
for key in (
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
):
    env.pop(key, None)


@contextlib.contextmanager
def daemon(config):
    with subprocess.Popen(
        [binary, config],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    ) as process:
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(process.stdout, selectors.EVENT_READ)
                assert selector.select(timeout=10), "daemon startup timed out"
            line = process.stdout.readline().strip()
            assert line.startswith("Listening on http://127.0.0.1:"), line
            yield int(line.rsplit(":", 1)[1])
            process.terminate()
            _, stderr = process.communicate(timeout=8)
            assert process.returncode == 0 and not stderr, stderr
        finally:
            if process.poll() is None:
                process.kill()


def request(port, method, path, body=None):
    with contextlib.closing(
        http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    ) as conn:
        payload = json.dumps(body) if body is not None else None
        conn.request(method, path, payload, {"Content-Type": "application/json"})
        response = conn.getresponse()
        content = response.read()
        assert b"private" not in content
        if response.status == 201:
            assert response.getheader("Location") == "/subscriptions/kick/example"
        data = json.loads(content) if content and response.status < 400 else None
        return response.status, data


def snapshot(stream):
    while True:
        line = stream.readline()
        if line.startswith(b":") or line == b"\n":
            continue
        assert line == b"event: subscriptions\n", line
        data = stream.readline()
        assert data.startswith(b"data: ") and stream.readline() == b"\n"
        return json.loads(data.removeprefix(b"data: "))


with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    config = root / "config.toml"
    config.write_text('archive_dir = "archive"\nlisten = "127.0.0.1:0"\n')
    settings = root / "archive" / "subscriptions.json"
    item = "/subscriptions/kick/example"
    with daemon(config) as port:
        other = subprocess.run(
            [binary, config], capture_output=True, timeout=5, check=False
        )
        assert other.returncode == 1 and b"archive already in use" in other.stderr
        assert request(port, "GET", "/subscriptions") == (200, [])
        chat = "/recordings/kick/missing/chat"
        valid = "?start_us=0&end_us=10"
        for query in (
            "",
            "?start_us=0",
            "?start_us=-1&end_us=2",
            "?start_us=5&end_us=5",
            "?start_us=private&end_us=1",
            valid + "&unknown=private",
            valid + "&limit=0",
            valid + "&limit=501",
            valid + "&after_us=0",
            valid + "&after_us=0&after_sequence=3&through_sequence=2",
            valid + "&after_us=10&after_sequence=1&through_sequence=2",
        ):
            assert request(port, "GET", chat + query)[0] == 400
        traversal = chat.replace("missing", "..%2Fprivate")
        assert request(port, "GET", traversal + valid)[0] == 400
        assert request(port, "GET", chat + valid)[0] == 404
        assert not (settings.parent / "kick").exists()
        assert request(port, "GET", item)[0] == 404
        assert request(port, "PATCH", item, {"enabled": False})[0] == 404
        assert request(port, "DELETE", item)[0] == 404
        for payload, status in [
            ({"url": "https://kick.com/foo?private"}, 400),
            ({"url": "https://kick.com/foo", "enabled": None}, 422),
            ({"url": "https://kick.com/foo", "enabled": "private"}, 422),
            ({"url": "https://kick.com/foo", "cookie": "private"}, 422),
            ({"url": "private" * 1024}, 413),
        ]:
            assert request(port, "POST", "/subscriptions", payload)[0] == status
        assert request(port, "PATCH", item, {"enabled": "private"})[0] == 422
        assert not settings.exists()
        events = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        events.request("GET", "/events")
        stream = events.getresponse()
        assert (
            stream.status == 200
            and stream.getheader("Content-Type") == "text/event-stream"
        )
        assert snapshot(stream) == []

        # Two concurrent requests for the same canonical channel get one entry.
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            requests = [
                pool.submit(
                    request,
                    port,
                    "POST",
                    "/subscriptions",
                    {"url": url, "enabled": False},
                )
                for url in ("https://kick.com/example", "https://www.kick.com/Example/")
            ]
            results = sorted(f.result() for f in requests)
        assert [status for status, _ in results] == [201, 409]
        row = results[0][1]
        assert row["channel"] == "example" and row["status"] == "disabled"
        assert row["enabled"] is False and row["broadcast_id"] is None
        assert snapshot(stream) == [row]
        assert request(port, "GET", item) == (200, row)
        assert request(port, "PATCH", item, {"enabled": False}) == (200, row)
        assert json.loads(settings.read_text()) == {"example": False}

        # Force rename to fail. No change should reach HTTP clients or SSE.
        settings.rename(root / "backup")
        settings.mkdir()
        assert request(port, "DELETE", item)[0] == 500
        assert request(port, "GET", item) == (200, row)
        settings.rmdir()
        (root / "backup").rename(settings)
        assert list(settings.parent.iterdir()) == [settings]
        # Keep the event stream open through SIGTERM.
    assert stream.read() == b""
    events.close()

    with daemon(config) as port:
        assert request(port, "GET", "/subscriptions") == (200, [row])
        assert request(port, "DELETE", item) == (204, None)
        assert request(port, "GET", item)[0] == 404
    with daemon(config) as port:
        assert request(port, "GET", "/subscriptions") == (200, [])
        kick = settings.parent / "kick"
        kick.mkdir()
        (root / "journal.sqlite3").write_text("private")
        (kick / "missing").symlink_to(root, target_is_directory=True)
        assert request(port, "GET", chat + valid)[0] == 404

    for bad in ('{"../private":true}', '{"private":', '{"Uppercase":true}'):
        settings.write_text(bad)
        failed = subprocess.run(
            [binary, config], capture_output=True, timeout=5, check=False
        )
        assert failed.returncode == 1 and b"subscriptions.json" in failed.stderr
        assert b"private" not in failed.stderr and settings.read_text() == bad
