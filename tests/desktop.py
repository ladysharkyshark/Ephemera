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
VIDEO_WIDTH = WIDTH - 320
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
    catch_up = os.getenv("EPHEMERA_DVR_CATCH_UP") == "1"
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
            GST_DEBUG="scaletempo:5"
            + (",souphttpsrc:5" if long_pause or catch_up else ""),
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

        def frame(pixels=None, video_width=VIDEO_WIDTH):
            # Sample the ten luma blocks away from the controls and cursor.
            if pixels is None:
                pixels = picture("video")
            row = 200 * WIDTH
            return sum(
                (pixels[3 * (row + (2 * i + 1) * video_width // 20)] > 128) << i
                for i in range(10)
            )

        def chat(pixels):
            # Read the actual sender glyphs beside the numbered frame.
            # Exclude the panel header and the controls below the messages.
            area = b"".join(
                pixels[3 * (y * WIDTH + VIDEO_WIDTH) : 3 * (y + 1) * WIDTH]
                for y in range(120, 565)
            )
            return {
                name
                for name, rgb in [
                    ("Neptune", "49efff"),
                    ("Solstice", "ffe600"),
                    ("Orchid", "ff77ee"),
                    ("Juniper", "adff44"),
                    ("deleted", "a5bebb"),
                ]
                if area.count(bytes.fromhex(rgb)) > 10
            }

        def expect_chat(name, *senders):
            wait(lambda: chat(picture(name)) == set(senders), name)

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
                pixels = picture("playing")
                number = frame(pixels)
                if number >= fps * target:
                    timestamp = (before + time.monotonic()) / 2
                    seconds = number / fps
                    visible = chat(pixels)
                    # Allow for the time between a position sample and the
                    # next compositor frame. No future chat on a rewind.
                    for sender, at in [
                        ("Neptune", 1.25),
                        ("Orchid", 5.25),
                        ("Juniper", 7.5),
                    ]:
                        if seconds < at - 0.2:
                            assert sender not in visible, (seconds, visible)
                        elif seconds > at + 0.5:
                            assert sender in visible, (seconds, visible)
                    return number, timestamp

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
                    and (api(ITEM).get("capture") or {}).get("video_fragments")
                    == (10 if catch_up else 12)
                ),
                "initial recorded fragments",
            )
            click(290, 36)
            button("recordings", 1096, 290)
            if catch_up:
                # Regression for #43: join live on a growing 2 s single-codec
                # source, select 1.5x, rewind, catch up across live arrivals,
                # return to 1x within 4 s of live without premature Ended.
                click(1045, 304)
                wait(lambda: 15 * fps <= frame() < 20 * fps, "live edge")
                start_growth()
                click(1062, 725)
                wait(lambda: color("speed", 1111, 540) > 40, "speed menu")
                click(970, 581)
                wait(lambda: progress().get("preferred") == 1.5, "speed preset")
                key("Escape")
                key("Left")
                wait(lambda: 6 * fps <= frame() < 12 * fps, "rewind")
                rate(12, 26, 1.5)
                rate(33.5, 37.5, 1.0)
                assert progress()["preferred"] == 1.5
                expect_chat("catch-up-chat", "Neptune", "deleted", "Orchid", "Juniper")
                logtext = (root / "desktop.log").read_text(errors="replace")
                sessions = set(re.findall(r"/playback/([a-fA-F0-9-]+)/manifest", logtext))
                assert len(sessions) == 1, f"reopened session during catch-up: {sessions}"
                assert b"1.500 scale" in logtext.encode(), "scaletempo missed 1.5x"
                close()
                return
            click(914, 120)
            # Expansion moves the primary play button below the storage panel.
            button("storage", 1096, 486)
            storage = api("/storage")
            assert storage["active_bytes"] >= api(ITEM)["capture"]["stored_bytes"]
            assert storage["filesystems"][0]["forecast_bytes"] == 3_600_000_000
            assert storage["recordings"][0]["protection"] == "active"
            click(914, 120)
            button("library", 1096, 290)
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
            expect_chat("chat-seek", "Neptune", "Solstice")
            # The deletion at 4.5 s and a message at 5.25 s stay in
            # the future for as long as the picture is paused at 4 s.
            time.sleep(1.4)
            assert chat(picture("chat-paused")) == {"Neptune", "Solstice"}
            click(1131, 598)
            expect_chat("chat-delayed", "Neptune")
            click(1070, 598)
            expect_chat("chat-reset", "Neptune", "Solstice")
            click(1014, 598)
            wait(lambda: progress()["chat"]["delay_ms"] == -500, "early chat")
            click(1014, 598)
            wait(lambda: progress()["chat"]["delay_ms"] == -1000, "one second early")
            expect_chat("chat-grey", "Neptune", "deleted")
            click(1122, 637)
            expect_chat("chat-hidden", "Neptune")
            click(1065, 637)
            click(1070, 598)
            expect_chat("chat-restored", "Neptune", "Solstice")
            key("c")
            wait(lambda: abs(frame(video_width=WIDTH) - 4 * fps) <= 1, "hide chat")
            click(1096, 30)
            expect_chat("chat-reopened", "Neptune", "Solstice")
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
            storage = api("/storage")
            assert storage["completed_bytes"] > 0 and storage["active_bytes"] == 0
            assert storage["filesystems"][0]["forecast_bytes"] == 0
            wait(lambda: progress().get("finished"), "end of recording")
            wait(lambda: frame() == 14 * fps - 1, "final frame", 2)
            # scaletempo logs `<scaletempoN> Our latency: 0:00:00.050000000`
            # only when pitch-preserving scaling (rate != 1.0) is active.
            live_tail_log = [
                line
                for line in (root / "desktop.log")
                .read_text(errors="replace")
                .splitlines()
                if f" {player.pid} " in line and "<scaletempo1>" in line
            ]
            assert live_tail_log and all(
                "0:00:00.050000000" not in line for line in live_tail_log
            ), f"live edge unexpectedly flushed to catch-up rate when broadcast ended: {live_tail_log}"
            key("Escape")
            button("finished", 1096, 290)
            click(1061, 304)
            wait(lambda: 0 < frame() < 2 * fps, "replay")
            replay_log = [
                line
                for line in (root / "desktop.log")
                .read_text(errors="replace")
                .splitlines()
                if f" {player.pid} " in line and "<scaletempo2>" in line
            ]
            assert any("0:00:00.050000000" in line for line in replay_log), (
                f"replay did not restore remembered preferred rate: {replay_log}"
            )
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
