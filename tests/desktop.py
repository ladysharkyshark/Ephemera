"""Exercise the actual Iced client against the loopback DVR from dvr.py.

As in Curiosa's app tests, niri receives input inside a headless Weston.
The client has a separate state directory and no desktop or speaker access.
"""

import json
import os
import re
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path
from urllib.error import HTTPError

WIDTH, HEIGHT = 1160, 760
ITEM = "/subscriptions/kick/example"
RECORDING = "/recordings/kick/fixture"


def wait(predicate, description, seconds=12):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if result := predicate():
            return result
        time.sleep(0.06)
    raise AssertionError(f"Timed out waiting for {description}")


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=3)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def run(binary, base, api, start_growth, fps):
    long_pause = os.getenv("EPHEMERA_DVR_LONG_PAUSE") == "1"
    with tempfile.TemporaryDirectory() as tmp, ExitStack() as children:
        root = Path(tmp)
        log = children.enter_context((root / "desktop.log").open("wb"))
        env = os.environ.copy()
        for name in ("WAYLAND_SOCKET", "DISPLAY", "NIRI_SOCKET", "XDG_CONFIG_HOME"):
            env.pop(name, None)
        env.update(
            HOME=tmp,
            XDG_RUNTIME_DIR=tmp,
            XDG_STATE_HOME=tmp,
            XDG_CACHE_HOME=tmp,
            WAYLAND_DISPLAY="wayland-test",
            DBUS_SESSION_BUS_ADDRESS="unix:path=/nowhere",
            DBUS_SYSTEM_BUS_ADDRESS="unix:path=/nowhere",
            LIBGL_ALWAYS_SOFTWARE="1",
            VK_LOADER_DRIVERS_SELECT="*lvp*",
            LIBVA_DRIVER_NAME="none",
            GST_REGISTRY=str(root / "registry.bin"),
            GST_DEBUG="scaletempo:5" + (",souphttpsrc:5" if long_pause else ""),
            GST_DEBUG_NO_COLOR="1",
            GST_PLUGIN_FEATURE_RANK="pulsesink:NONE,pipewiresink:NONE,alsasink:NONE,openalsink:NONE,jackaudiosink:NONE,osssink:NONE,oss4sink:NONE",
        )

        def launch(*command):
            child = subprocess.Popen(
                command,
                cwd=root,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=log,
                stderr=log,
            )
            children.callback(stop, child)
            return child

        def command(*args, display=None):
            return subprocess.run(
                args,
                cwd=root,
                env=env if display is None else dict(env, WAYLAND_DISPLAY=display),
                stdin=subprocess.DEVNULL,
                capture_output=True,
                check=True,
                timeout=5,
            ).stdout

        def click(x, y):
            command("wlrctl", "pointer", "move", "-9999", "-9999")
            command("wlrctl", "pointer", "move", str(x), str(y))
            command("wlrctl", "pointer", "click", "left")

        def key(name):
            command("wtype", "-k", name)

        def picture(name):
            assert player.poll() is None, "desktop stopped"
            command("weston-screenshooter", display="wayland-test")
            source = next(root.glob("*.png"))
            data = source.read_bytes()
            source.unlink()
            if out := os.environ.get("EPHEMERA_SCREENSHOTS"):
                (Path(out) / f"{name}.png").write_bytes(data)
            return subprocess.run(
                [
                    "ffmpeg",
                    "-v",
                    "error",
                    "-i",
                    "pipe:0",
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "rgb24",
                    "pipe:1",
                ],
                input=data,
                capture_output=True,
                check=True,
                timeout=5,
            ).stdout

        def color(name, x, y):
            return picture(name)[3 * (y * WIDTH + x)]

        def button(name, x, y):
            # The accent background of a primary action.
            wait(lambda: color(name, x, y) > 210, name)

        def frame():
            # Sample the ten luma blocks away from the controls and cursor.
            pixels = picture("video")
            row = 200 * WIDTH
            return sum(
                (pixels[3 * (row + (2 * i + 1) * WIDTH // 20)] > 128) << i
                for i in range(10)
            )

        def progress():
            path = root / "ephemera/watch.json"
            return (
                json.loads(path.read_text())[base + RECORDING] if path.exists() else {}
            )

        def rate(start, end, expected):
            # Read the *presented* frame numbers. This also detects a
            # pipeline that changes the UI to 1x and then stalls at live.
            def sample(target):
                before = time.monotonic()
                number = frame()
                if number >= fps * target:
                    return number, (before + time.monotonic()) / 2

            first, begin = wait(lambda: sample(start), f"frame at {start}s")
            last, finish = wait(lambda: sample(end), f"frame at {end}s")
            measured = (last - first) / fps / (finish - begin)
            print(f"frames {first}..{last}, playback {measured:.2f}x", file=sys.stderr)
            assert abs(measured - expected) < 0.22, (expected, measured)

        def close():
            command("wtype", "-M", "ctrl", "-k", "q", "-m", "ctrl")
            assert player.wait(timeout=6) == 0

        try:
            (root / "weston.ini").write_text("[core]\ncolor-management=false\n")
            launch(
                "weston",
                "--backend=headless",
                "--renderer=gl",
                "--socket=wayland-test",
                "--idle-time=0",
                "--debug",
                "--shell=kiosk",
                f"--width={WIDTH}",
                f"--height={HEIGHT}",
                f"--config={root}/weston.ini",
            )
            wait((root / "wayland-test").is_socket, "Weston")
            (root / "niri.kdl").write_text(
                "hotkey-overlay { skip-at-startup; }\nanimations { off; }\n"
                "window-rule { open-fullscreen true; }\n"
                "gestures { hot-corners { off; }; }\n"
            )
            launch("niri", f"--config={root}/niri.kdl")
            wait((root / "wayland-1").is_socket, "niri")
            env["WAYLAND_DISPLAY"] = "wayland-1"
            player = launch(binary, base)
            button("home", 1110, 120)
            click(424, 36)
            wait(lambda: color("channels", 1010, 210) > 30, "channel form")
            click(201, 222)
            command("wtype", "example", "-k", "Return")
            wait(
                lambda: (
                    api("/subscriptions")
                    and (api(ITEM).get("capture") or {}).get("video_fragments") == 12
                ),
                "12 recorded seconds",
            )
            click(290, 36)
            button("recordings", 1096, 290)
            click(892, 302)
            wait(lambda: 0 < frame() < 2 * fps, "beginning")
            key("space")
            wait(lambda: progress().get("broadcast_us", 0) > 30_000_000, "pause")
            time.sleep(0.25)
            frozen = frame()
            time.sleep(0.3)
            assert frame() == frozen

            # Seek to four seconds while paused, then choose a fine-grained
            # rate and a preset with the mouse.
            click(393, 688)
            wait(lambda: abs(frame() - 4 * fps) <= 1, "paused seek")
            click(1062, 725)
            wait(lambda: color("speed", 1111, 540) > 40, "speed menu")
            click(930, 540)
            wait(lambda: progress().get("preferred") == 1.37, "slider precision")
            if long_pause:
                # Use the MPD request to identify the player's lease. It
                # should disappear well before the server's idle timeout.
                logtext = (root / "desktop.log").read_text(errors="replace")
                lease = re.search(r"/playback/([a-fA-F0-9-]+)/manifest", logtext)
                assert lease, logtext[-400:]
                path = "/playback/" + lease[1]
                assert api(path)["idle_timeout_seconds"] == 120
                start_growth()
                time.sleep(61)
                try:
                    api(path)
                except HTTPError as error:
                    assert error.code == 410
                else:
                    raise AssertionError("lease not released")
                key("space")
                wait(lambda: 4 * fps - 1 <= frame() < 5 * fps, "resume after grace")
                rate(5, 7.6, 1.37)
                assert progress()["preferred"] == 1.37
                close()
                return
            for shortcut, expected in [
                ("Up", 1.38),
                ("Down", 1.37),
                ("bracketright", 1.42),
                ("bracketleft", 1.37),
                ("2", 2.0),
                ("1", 1.0),
            ]:
                key(shortcut)
                wait(
                    lambda value=expected: progress().get("preferred") == value,
                    shortcut,
                )
            click(970, 581)
            wait(lambda: progress().get("preferred") == 1.5, "speed preset")
            key("Escape")
            key("Home")
            wait(lambda: 0 < frame() < fps * 1.5, "restart")
            rate(0.7, 6.5, 1.5)
            rate(8.6, 9.8, 1.0)
            assert progress()["preferred"] == 1.5

            # Rewind, save and restart the process. A correct resume includes
            # the initial 30 seconds missing from the recording.
            key("Left")
            wait(lambda: 0 < frame() < fps * 1.5, "rewind")
            rate(0.8, 3.3, 1.5)
            key("space")
            time.sleep(0.35)
            frozen = frame()
            close()
            saved = progress()
            assert saved["preferred"] == 1.5 and not saved["finished"], saved
            assert abs((saved["broadcast_us"] / 1e6 - 30) * fps - frozen) < 3, (
                frozen,
                saved,
            )
            assert b"1.500 scale" in (root / "desktop.log").read_bytes(), (
                "scaletempo did not receive the rate change"
            )
            player = launch(binary, base)
            button("resume", 1096, 290)
            click(1045, 304)
            wait(lambda: frozen - 2 <= frame() < frozen + fps, "resumed frame")
            key("End")
            wait(lambda: 9 * fps <= frame() < 11 * fps, "go live")
            start_growth()
            wait(lambda: frame() >= 12 * fps, "new media")
            wait(lambda: api(ITEM)["status"] == "offline", "completed recording", 20)
            wait(lambda: progress().get("finished"), "end of recording")
            assert frame() == 14 * fps - 1
            key("Escape")
            button("finished", 1096, 290)
            click(1061, 304)
            wait(lambda: 0 < frame() < 2 * fps, "replay")
            key("Escape")
            button("library", 1096, 290)
            click(424, 36)
            wait(lambda: color("offline", 1010, 210) > 30, "channel management")
            click(977, 344)
            wait(lambda: not api(ITEM)["enabled"], "disable")
            click(977, 344)
            wait(lambda: api(ITEM)["enabled"], "enable")
            click(1060, 344)
            button("confirm", 1100, 335)
            click(1060, 344)
            wait(lambda: not api("/subscriptions"), "remove")
            assert not api(RECORDING)["growing"]
            close()
        except Exception:
            print(
                (root / "desktop.log").read_text(errors="replace")[-1250:],
                file=sys.stderr,
            )
            raise
