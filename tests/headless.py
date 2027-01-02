"""Exercise the built service on a real loopback socket with no graphical session."""

import http.client
import json
import os
import selectors
import signal
import socket
import subprocess
import sys
import tempfile
from pathlib import Path

binary = Path(sys.argv[1]).resolve(strict=True)
env = os.environ.copy()
for key in ("DISPLAY", "WAYLAND_DISPLAY", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"):
    env.pop(key, None)

with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    # Reject invalid discovery inputs before attempting any platform request.
    channel = "https://kick.com/example"
    for args, value, expected in [
        ([channel + "?private"], "", "channel slug"),
        ([channel, "--verify-hd", "--verify-hd"], "", "expected --probe-kick"),
        ([channel, "--verify-hd", "--cookie-stdin"], "", "cookie value"),
        ([channel, "--cookie-stdin", "--verify-hd"], "", "cookie value"),
        ([channel, "--cookie-stdin"], "", "cookie value"),
        ([channel, "--cookie-stdin"], "example=private\nsecond=value", "cookie value"),
    ]:
        result = subprocess.run(
            [binary, "--probe-kick", *args], cwd=root, env=env, input=value,
            capture_output=True, text=True, timeout=5, check=False,
        )
        assert result.returncode == 1 and expected in result.stderr, result
        assert not result.stdout and "private" not in result.stderr, result
    assert not list(root.iterdir()), "failed probe left files"

    config = root / "config" / "ephemera.toml"
    config.parent.mkdir()
    archive = config.parent / "recordings"
    port = 0
    for stop in (signal.SIGTERM, signal.SIGINT):
        # Let the OS choose a port, then restart on that same address.
        config.write_text(f'listen = "127.0.0.1:{port}"\narchive_dir = "recordings"\n')
        with subprocess.Popen(
            [binary, config], cwd=root, env=env, stdout=subprocess.PIPE, text=True
        ) as service:
            try:
                with selectors.DefaultSelector() as selector:
                    selector.register(service.stdout, selectors.EVENT_READ)
                    if not selector.select(timeout=10):
                        raise TimeoutError("daemon did not report its listening address")
                line = service.stdout.readline().strip()
                assert line.startswith("Listening on http://127.0.0.1:"), line
                bound = int(line.rsplit(":", 1)[1])
                assert not port or port == bound
                port = bound
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
                conn.request("GET", "/health")
                response = conn.getresponse()
                assert response.status == 200
                assert json.load(response) == {"status": "ok"}
                conn.request("GET", "/storage")
                response = conn.getresponse()
                assert response.status == 200
                status = json.load(response)
                assert status["retention"] == "notify"
                assert status["completed_target_bytes"] == 500_000_000_000
                assert status["recordings"] == status["interruptions"] == []
                (volume,) = status["filesystems"]
                assert volume["device"] == archive.stat().st_dev
                assert volume["minimum_free_bytes"] == 5_000_000_000
                assert volume["forecast_bytes"] == volume["writing_bytes"] == 0
                filesystem = os.statvfs(archive)
                assert volume["available_bytes"] <= filesystem.f_blocks * filesystem.f_frsize
                conn.request("GET", "/encoding")
                response = conn.getresponse()
                assert response.status == 200
                enc = json.load(response)
                assert enc["default_profile"] == "balanced" and not enc["paused"]
                assert enc["max_workers"] == 1 and enc["target_job_seconds"] == 120
                assert enc["nice"] == 10 and enc["pending_hours"] == 0.0
                conn.request(
                    "PATCH",
                    "/encoding",
                    json.dumps({"paused": True, "channel_profiles": {"example": "fast"}}),
                    {"Content-Type": "application/json"},
                )
                response = conn.getresponse()
                assert response.status == 200
                edited = json.load(response)
                assert edited["paused"] is True and edited["channel_profiles"] == {"example": "fast"}
                conn.close()
                assert archive.is_dir() and not (root / "recordings").exists()
                assert not list(archive.iterdir())
                with socket.create_connection(("127.0.0.1", port), timeout=5) as stalled:
                    # Hold the first request open while the daemon drains its connections.
                    stalled.sendall(b"GET /health HTTP/1.1\r\nHost: localhost\r\n")
                    with selectors.DefaultSelector() as selector:
                        selector.register(stalled, selectors.EVENT_READ)
                        assert not selector.select(timeout=0.2), "partial request was closed or answered"
                    service.send_signal(stop)
                    assert service.wait(timeout=10) == 0
            finally:
                if service.poll() is None:
                    service.kill()

    # Invalid configurations should identify the problem.
    for contents, expected in [
        (None, "config"),
        ("[broken", "config"),
        ('archive_dir = ""', "archive_dir"),
        ('archive_dir = "recordings"\nlisten = "bogus"', "listen"),
        ('archive_dir = "recordings"\nlistne = "0.0.0.0:80"', "listne"),
        ('archive_dir = "recordings"\n[storage]\nretention = "delete_expired"', "expiry"),
        ('archive_dir = "recordings"\n[storage]\nretention = "delete_all"', "retention"),
        ('archive_dir = "recordings"\n[encoding]\nmax_workers = 0', "max_workers"),
        ('archive_dir = "recordings"\n[encoding]\ntarget_job_seconds = 1', "target_job_seconds"),
        ('archive_dir = "recordings"\n[encoding]\nnice = 25', "nice"),
        ('archive_dir = "recordings"\n[encoding]\ndefault_profile = "ultra"', "default_profile"),
        ('archive_dir = "recordings"\n[encoding]\nprofiles = { "Upper" = "fast" }', "channel"),
    ]:
        if contents is None:
            config.unlink()
        else:
            config.write_text(contents)
        result = subprocess.run(
            [binary, config], cwd=root, env=env, capture_output=True, text=True, timeout=5, check=False
        )
        assert result.returncode == 1 and expected in result.stderr, result

    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        address = listener.getsockname()
        endpoint = f"{address[0]}:{address[1]}"
        config.write_text(f'listen = "{endpoint}"\narchive_dir = "unused"\n')
        result = subprocess.run(
            [binary, config], cwd=root, env=env, capture_output=True, text=True, timeout=5, check=False
        )
        assert result.returncode == 1 and f"bind {endpoint}" in result.stderr, result
        assert not result.stdout, result
        assert not (config.parent / "unused").exists(), "bind failure created archive directory"

    # A storage error should preserve the file and release the listener.
    occupied = config.parent / "occupied"
    occupied.write_text("preserve me")
    config.write_text(f'listen = "{endpoint}"\narchive_dir = "occupied"\n')
    result = subprocess.run(
        [binary, config], cwd=root, env=env, capture_output=True, text=True, timeout=5, check=False
    )
    assert result.returncode == 1 and "archive_dir" in result.stderr, result
    assert not result.stdout, result
    assert occupied.read_text() == "preserve me"
    with socket.socket() as listener:
        listener.bind(address)
