# Watch recordings on Wayland

[Start the daemon](../README.md#run-the-daemon), then run the client from
the checkout in a Wayland session. The default server is
`http://127.0.0.1:8787`. For another server, pass its HTTP or HTTPS origin
after `--`.

```sh
nix develop --quiet --no-update-lock-file --command cargo run --quiet --locked -p ephemera-desktop
nix develop --quiet --no-update-lock-file --command cargo run --quiet --locked -p ephemera-desktop -- https://dvr.example.org
```

Use a trusted server. Anyone who can reach the daemon's HTTP listener can
manage subscriptions. The client only needs network access to that server.
It reads the library, subscription updates and [DASH sessions](playback.md)
over HTTP. The daemon handles Kick access and owns the archive.

## Find something to watch

- **Channels** accepts a Kick name or channel URL. Subscribe starts monitoring
  immediately. Disable stops monitoring, Enable restarts it and Remove asks
  for confirmation. Existing recordings survive removal. Leaving the player
  or closing the app keeps enabled subscriptions running on the daemon.
- **Recordings** shows live and finished broadcasts, the amount stored and
  each recording's UTC start. Filter by status or search for a channel or
  broadcast ID. Check Channels for capture errors, retries and gaps.
- **Storage** beside **Add channel** shows available space, active and
  completed bytes, the forecast, protection reasons and recent interruptions.
  Set the [retention policy and pins](storage.md) in the daemon config.
- **From start** opens the earliest available video in a new session, including
  any newly captured history. **Watch live** and **Go live** aim three seconds
  behind the latest stored frame, or the beginning of the newest continuous
  window when less is available. This measures the recording's live edge.
  The original broadcast may be further ahead.
- **Resume** opens the saved broadcast position. If a live fragment arrives
  late, the daemon gives it up to 15 seconds to fill the gap. Playback may
  buffer during that wait. If the player shows **Gap in recording**, press
  Play to skip to the next window or leave the player and choose **Resume**
  to check for newly recovered footage. A seek into missing time lands on
  the next available video. Permanent losses are already removed from
  playback time by the daemon.

## Controls

Click the picture or use the play button to pause and resume. Drag the
timeline and release to seek. Double-click the picture to toggle fullscreen.
The speed button shows the active rate. Open it for presets or drag its
slider from **1× to 2× in 0.01× steps**. Release to apply the change.
With the pointer over a slider, use Up and Down or Ctrl+scroll to
adjust it one step at a time.

| Key | Action |
| --- | --- |
| Space or K | Play or pause |
| Left / Right or J / L | Seek back or forward ten seconds |
| Home / End | Start from the beginning or go live |
| `[` / `]` or `-` / `+` | Decrease or increase the preferred rate by 0.05× |
| 1 / 2 | Choose 1× or 2× |
| M | Toggle mute |
| C | Show or hide chat replay |
| Up / Down | Adjust volume when the pointer is away from the sliders |
| F or F11 | Toggle fullscreen |
| Escape | Close the speed menu, leave fullscreen or go back |
| Ctrl+Q | Save and quit |

The player compares the video sink's media position with the end of the
current session. At four seconds or less behind live it switches to 1×.
It stays there until more than ten seconds behind so that bursts of new
segments don't repeatedly change the rate. Seeking evaluates the new position
immediately. Rewind outside the four-second zone to use the preferred rate
again. The override only applies to the newest window of a growing recording.
The player uses GStreamer's `scaletempo` filter to preserve pitch.

## Chat replay

When a recording has chat, the panel opens beside the video. Use **Chat**
or **C** to toggle it, including in fullscreen. The panel shows up to 40
recent messages. A seek loads preceding messages and reads ahead. New
lines follow the video position through pauses, buffering, catch-up and
rewinds. Messages from missing footage stay out of replay.

- **Chat delay** moves messages in half-second steps, up to a minute in
  either direction. Click **+** beside the delay if reactions appear too
  soon or **−** if they appear too late. Click the value to reset it to zero.
- **Grey** keeps the original text and marks it as deleted when playback
  reaches the deletion. **Hide** removes it from view at that point.
  Rewind before the deletion to see the original again. A room clear
  applies the same rule to earlier messages.
- A notice indicates a late start or an interruption in chat capture.
  Recovered messages can still appear in those intervals. If chat is
  unavailable, video playback continues independently.

The panel displays archived emotes by name. The desktop reads the
[chat archive](chat.md) from the daemon and never connects to Kick.

## Resume and recovery

The viewer stores the broadcast offset, preferred speed, completion flag,
chat visibility, delay and deletion preference
in `$XDG_STATE_HOME/ephemera/watch.json`, falling back to
`~/.local/state/ephemera/watch.json`. Entries are separate for each server
origin and broadcast. A broadcast offset stays meaningful when earlier
footage arrives or the archive moves. The client saves about every five
seconds while playing, on pause, when seeking or changing speed, and when
leaving playback. If the file cannot be read, the app warns and keeps
progress in memory for this run.

After a minute paused the player releases its server lease. Resume opens
a new session at the saved offset. If the server restarts or a lease
expires, choose **Retry** once the daemon is available again.

## Runtime and tests

The Nix shell supplies Iced's Wayland and Vulkan libraries and GStreamer
with the playback, DASH, HTTP, codec and Wayland plugins. Both Cargo and
Nix pin [Curiosa](https://github.com/ladysharkyshark/curiosa/tree/e5193c9cd051b235fe63a042f8790fe49d04054b)
at the same revision. The app uses `curiosa-video` for rendering, playback
and audio processing. The controls and [headless tests](../experiments/README.md#wayland-desktop-9)
follow Curiosa's desktop app. The shell builds its patched Wayland sink
for surface clipping and reliable shutdown.

This client plays source video and the default audio mix. The daemon
also stores other available audio mixes.
