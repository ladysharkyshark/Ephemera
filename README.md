# Ephemera

Ephemera is a Linux livestream DVR in development. The daemon [monitors subscribed Kick channels](docs/subscriptions.md), [records original video and audio fragments](docs/capture.md) and [archives chat and moderation events](docs/chat.md). You can [rewind over HTTP](docs/playback.md) while capture continues. A [journal](docs/recording.md) keeps interrupted recordings recoverable. The Wayland player is still planned. See the [design](PLAN.md), [Kick discovery probe](docs/kick.md) and [playback experiments](experiments/README.md).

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

**Enabled subscriptions now write media automatically, including on restart.** Budget about 3.6 GB per hour per 8 Mbit/s source. Monitor free space and disable subscriptions when finished. [Disk pressure protection](https://github.com/ladysharkyshark/Ephemera/issues/11) is still pending.

**The HTTP API has no authentication or transport encryption.** Keep the loopback default when using a local authenticated reverse proxy. For direct VPN access, bind to a specific VPN address and restrict the port to trusted peers with a firewall. Do not expose the listener to the Internet.

## Development

The default shell includes Codex and the media experiments. The CI shell includes FFmpeg, GStreamer and Python GI for headless playback checks. All shells supply SQLite and `pkg-config`. The `chat` shell omits FFmpeg for chat-only checks.

```sh
nix develop --quiet --no-update-lock-file .#ci --command bash tests/check.sh
```

This checks formatting, builds the locked workspace, runs Clippy and the Rust tests, and exercises real daemon processes with display variables removed. The tests include concurrent recordings, interrupted writes, subscription edits, SSE, shutdown and a remote player seeking through a growing recording. Outside Nix the daemon needs its linked system libraries, `ffprobe` for recording and both `ffmpeg` and `ffprobe` on `PATH` for playback. Python and GStreamer are used by the tests and experiments only.

- `ephemerad` owns configuration, storage, the HTTP listener, platform discovery, capture and source playback.
- `ephemera-api` defines wire types for the daemon and clients.
- `ephemera-desktop` reserves the client workspace member for the player.
