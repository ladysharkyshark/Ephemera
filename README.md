# Ephemera

Ephemera is a Linux livestream DVR in development. The daemon [monitors subscribed Kick channels](docs/subscriptions.md), [records original video and audio fragments](docs/capture.md), [encodes progressive Matroska archives](docs/encoding.md) and [archives chat and moderation events](docs/chat.md). The [Wayland player](docs/desktop.md) lets you rewind while capture continues, catch up at your preferred speed and resume later. A [journal](docs/recording.md) keeps interrupted recordings recoverable. See the [design](PLAN.md), [Kick discovery probe](docs/kick.md) and [playback experiments](experiments/README.md).

## Run the daemon

From the checkout on x86-64 Linux, enter `nix develop` and run the following commands.

```sh
mkdir -p ~/.config/ephemera
cp -n ephemera.example.toml ~/.config/ephemera/config.toml
# Edit archive_dir before starting.
cargo run -q --locked -p ephemerad -- ~/.config/ephemera/config.toml
```

In server mode the daemon takes one TOML file. Set `archive_dir` to a writable directory. The daemon creates missing directories and checks write access. Relative paths start at the directory containing the supplied config path. Use an absolute path for a dedicated archive volume and ensure it is mounted before startup. Restart after editing.

The optional `listen` address defaults to `127.0.0.1:8787`. Open [GET /health](http://127.0.0.1:8787/health) to check for HTTP 200 and `{"status":"ok"}`. SIGTERM and Ctrl+C stop the listener and give active requests up to three seconds to finish before closing remaining connections.

Create a [subscription](docs/subscriptions.md) with `POST /subscriptions` and read status changes from `GET /events`. Browse `GET /recordings` and use a broadcast ID to [open a DASH session](docs/playback.md#open-a-recording) or [query chat by time](docs/chat.md#read-a-time-range). The archive retains deleted text and remains available after a subscription is removed. Recording continues when the client closes. Run one daemon per archive directory.

**Enabled subscriptions write media automatically, including on restart.** The daemon reserves 5 GB plus an hour per stream by default. An 8 Mbit/s source needs about 3.6 GB per hour. The separate completed-library target is 500 GB. Open **Recordings → Storage** or `GET /storage` to check capacity. [Automatic deletion is opt-in](docs/storage.md).

**The HTTP API has no authentication or transport encryption.** Keep the loopback default when using a local authenticated reverse proxy. For direct VPN access, bind to a specific VPN address and restrict the port to trusted peers with a firewall. Do not expose the listener to the Internet.

## Watch on Wayland

Keep the daemon running. From another terminal in the checkout, launch the desktop client.

```sh
nix develop --quiet --no-update-lock-file --command cargo run --quiet --locked -p ephemera-desktop
```

Open **Channels**, enter a Kick channel name or URL and choose **Subscribe**. In **Recordings**, choose **From start**, **Watch live** or **Resume**. The speed control ranges from 1× to 2×. See the [player guide](docs/desktop.md) for keyboard shortcuts, watch history and remote servers.

[Chat replay](docs/desktop.md#chat-replay) opens alongside the video when messages are available. It follows the picture through pauses, seeks and speed changes. Press **C** to show or hide the panel.

## Development

The default shell includes Codex and the media experiments. Both the default and CI shells include the Wayland player tools, FFmpeg, GStreamer and Python GI. All shells supply SQLite and `pkg-config`. The `chat` and `storage` shells omit FFmpeg for targeted checks.

```sh
nix develop --quiet --no-update-lock-file .#ci --command bash tests/check.sh
```

This checks formatting, builds the locked workspace, runs Clippy and the Rust tests, and exercises real daemon processes with display variables removed. It also [drives the desktop client](experiments/README.md#wayland-desktop-9) inside a private headless compositor. The daemon needs its linked system libraries, `ffprobe` for recording and both `ffmpeg` and `ffprobe` on `PATH` for playback. The desktop uses GStreamer. Only tests and experiments use Python.

- `ephemerad` owns configuration, storage, the HTTP listener, platform discovery, capture and source playback.
- `ephemera-api` defines wire types for the daemon and clients.
- `ephemera-desktop` browses recordings, manages subscriptions and plays [DASH sessions over HTTP](docs/playback.md) with Iced and Curiosa's video renderer.
