# Source DVR over HTTP

[Start the daemon](../README.md#run-the-daemon) with `ffmpeg` and `ffprobe`
on its path. [Subscribe](subscriptions.md) to record a channel or open an
existing recording. The player only needs the HTTP origin of a trusted
daemon and DASH support. The daemon alone contacts Kick. Playback works
after unsubscribing or moving the archive and restarting the daemon.

## Open a recording

| Request | Result |
| --- | --- |
| `GET /recordings` | Recordings ordered by platform start, newest first. Each row includes the broadcast ID, channel if known, revision, growth status, clocks and verified source bytes. |
| `GET /recordings/kick/{broadcast_id}` | The same fields plus playable ranges, video formats and audio renditions. |
| `POST /recordings/kick/{broadcast_id}/playback` | Open a session. Returns 201 with the session ID, recording detail, all windows, idle timeout and default manifest URL. The same URL is in `Location`. |
| `GET /playback/{id}` | Refresh this session's view of the live edge and its lease. |
| `GET /playback/{id}/manifest.mpd?window={index}` | A DASH manifest for the specified window. Follow the URLs from the session. |
| `GET /playback/{id}/{period}/{track}/{file}` | The track initialization segment or a numbered media fragment. Resolve the MPD templates against the manifest URL. |
| `DELETE /playback/{id}` | Release the session. Returns 204. Recording continues. |

All JSON types are in [ephemera-api](../crates/api/src/playback.rs).
The following example uses the newest recording with playable video. It
prints the URL to pass to a DASH client. Run it inside the development
shell with the daemon already running.

```python
import json
from urllib.parse import urljoin
from urllib.request import Request, urlopen

origin = "http://127.0.0.1:8787"
for row in json.load(urlopen(origin + "/recordings")):
    path = origin + "/recordings/kick/" + row["broadcast_id"]
    if json.load(urlopen(path))["ranges"]:
        session = json.load(urlopen(Request(path + "/playback", method="POST")))
        print(urljoin(origin, session["manifest_url"]))
        break
```

A growing session defaults to the latest window. A completed recording
defaults to the first window. The live MPD refreshes every half second.
When the worker stops, the same URL returns a static MPD with a final
duration. A network retry keeps the worker active. Opening a session
after a restart uses the verified source rows already in the journal.

## Seek on the broadcast clock

Use integer microseconds and half-open intervals. The four UTC timestamps
describe the platform start, local capture start, earliest stored video and
earliest observed chat. `end_us` is the broadcast offset of the last
stored video boundary. Use `ranges` to find actual playable footage.

1. Save the platform, broadcast ID and broadcast offset. For a new seek,
   find the range containing that offset. Add its distance from
   `broadcast_us.start` to `playback_us.start`.
2. Find the session window containing that playback position. Subtract
   `window.playback_us.start` to get the seek time within its MPD.
3. Reverse those steps for the position reported by the player. Use
   [chat history](chat.md) from the same timeline revision. Pass
   `?revision=R` when opening a session to require a particular revision.
   On a mismatch, refresh and resolve the broadcast position again.

For example, video at broadcast seconds 30–34 and 37–38 gives two
windows at playback seconds 0–4 and 7–8. At 37.5 seconds, seek to 0.5
seconds in the second MPD. The three missing seconds remain unresolved.
If the loss becomes permanent, the [journal](recording.md) removes
those seconds and reports `skipped_before_us`. Consecutive periods can
then share a window. Gap messages never belong to the next frame.

A session appends at the live edge. Earlier backfill cannot move an
existing segment URL or shift a playing window. To use newly filled
history, open a fresh session and seek with the saved broadcast offset.
Refresh the session after a window ends to discover any later windows.
The session's ranges are authoritative for its own player clock.

If a later video fragment arrives first, a growing session keeps its
current MPD dynamic for up to 15 seconds from the first refresh that sees
the hole. It publishes continuous footage as it arrives. The recording's
`end_us` can temporarily be ahead of the last playable range in the session.
Opening a new session still shows all available windows immediately.
The first refresh after the deadline or the end of capture publishes any
remaining windows separately. Only confirmed permanent losses shorten
the playback clock.

## Track selection and lifetime

The MPD offers the captured source video and an adaptation set per
compatible audio mix. The current remuxer accepts independent H.264 or
HEVC video and AAC from standalone MPEG-TS fragments. Capture keeps the
original resolution and frame rate. Video that needs preroll from a
previous file stays in storage. The daemon checks the first packet again
before delivery, including for older journals without a keyframe hint.

Audio entries include their source, ID, language, role, format, muxed
status and available broadcast spans. An unsupported audio codec has
`playable: false`. A separate rendition can have a different clock,
cadence and first sample. The MPD keeps the playlist language and MP4
uses its three-letter ISO 639-2 equivalent when available.

- Each request verifies the pinned file length and SHA-256 before passing
  the bytes through pipes. FFmpeg copies one compressed stream into
  [fragmented MP4](https://ffmpeg.org/ffmpeg-formats.html#Fragmentation).
  The daemon sets the fragment sequence and decode time using the
  [source anchor](recording.md#saving-and-resuming). The MPD's
  presentation time offset leaves room for decode preroll and early
  audio. No second video or media cache is written.
- Four workers at most package fragments concurrently. Input is bounded
  at 16 MiB, output at 20 MiB, and each child at 15 seconds. Session
  state holds metadata and source identities. Up to 32 sessions can
  coexist. Idle sessions expire after 120 seconds. After a long pause
  or daemon restart, open a new session and resume by broadcast offset.
- [Retention](storage.md) protects the whole recording for the session
  lifetime. A request already reading a source keeps protection until its
  read finishes, even if the session expires or closes in the meantime.
- Manifest responses use `no-store`. Media URLs are immutable within a
  session and support one byte range per request. No source path, signed
  media URL, credential or platform header is needed by the player.

| HTTP status | Client action |
| --- | --- |
| 404 | Refresh the library or use a window and segment advertised by the session. |
| 409 | Wait for playable video or retry the seek with a fresh revision. |
| 410 | The lease expired, was released or the pinned source is missing or changed. Reopen from the broadcast position. |
| 416 | Request a valid single byte range. |
| 422 | The source could not be packaged. Check the media tools and source format. |
| 429 | Close unneeded sessions or wait for idle ones to expire. |
| 503 | The worker is still checking previously recorded sources. Retry after capture status appears. |

## Playback findings

A public 1080p60 stream exposed a race during manifest refresh.
One two-second fragment arrived about seven seconds after a later fragment.
The old session had already made its first MPD static. At the same journal
revision, a fresh session had continuous video, but the original session
still reported a gap. At the end of a static MPD the desktop waits for
Play to cross the gap. In a three-minute retest with the bounded wait, it
passed temporary holes of two and six seconds in one growing window without
user input. Playback can still buffer if the player catches up to capture.

A signed-out public 1080p60 test exposed a problem with out-of-order
capture. GStreamer 1.28.9 could crash during preroll if the initial live
position fell between two periods separated by a hole. A local fixture
with three missing seconds reproduced it. Separate, continuous MPDs
follow the [DASH-IF timing guidance](https://dashif.org/Guidelines-TimingModel/)
and let the same player open both sides of the hole. The public retest
played and rewound while capture was sparse, then reopened a continuous
36-second window after backfill. A restart preserved the recorded ranges.

The [headless checks](../experiments/README.md#source-dvr-over-http-8)
compare frame IDs, compressed packet bytes and sample timestamps. The
test's commentary starts 100 ms before the video and ends 236 ms later.
The pinned player drains the whole final audio fragment. Stop at the
video boundary when the UI must end on the last frame.

Equal-length tracks use a duration template with the period explicitly
bounded by committed media. Unequal lengths, offsets and shorter audio
tracks use an explicit timeline. The tests cover source DVR behavior on
the pinned runtime. [Variable-length live tails](https://github.com/ladysharkyshark/Ephemera/issues/13)
and [physical presentation](https://github.com/ladysharkyshark/Ephemera/issues/12)
still need separate validation.
