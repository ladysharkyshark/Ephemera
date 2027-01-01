# Recording Kick source fragments

[Enable a subscription](subscriptions.md) to record public broadcasts.
The daemon needs `ffprobe` on `PATH`. The default, CI and Kick shells provide it. No
browser, login or connected player is required.

An 8 Mbit/s stream adds about 3.6 GB per hour. The default
[storage policy](storage.md) requires 15.8 GB free to start three such
streams together. Disable or delete a subscription to stop recording.
Both operations preserve existing files.

## What gets stored

The [Kick selector](kick.md) ranks full video variants by resolution,
then frame rate, then bandwidth on every master refresh. A failed request
triggers a retry at the selected quality. If the maximum offered by a
later master falls below the broadcast's previous best, the recorder
keeps the original footage and marks those intervals `degraded`. A lower
measured frame rate can also flag a fragment. The journal remembers the
peak across restarts. There is no fixed resolution or frame rate limit.

The [capture worker](../crates/daemon/src/kick/capture/mod.rs) requests the
newest complete segment first and uses spare slots for segments about to
expire. It allows three concurrent segment reads per recording. Each
playlist refresh updates queued links. An untried link stays eligible for
up to six seconds after its last appearance. An interrupted transfer gets
one prompt retry within its six-second deadline. Further retries use
current playlist entries. Channel rediscovery
renews signed URLs independently. An explicit offline response ends the
session, and a new broadcast ID opens another directory.

Each recording lives in `archive_dir/kick/<broadcast-id>/`.

| File | Contents |
| --- | --- |
| `journal.sqlite3` | Broadcast clocks, media identity, original PTS and DTS, technical metadata, integrity and recovery state |
| `source/video-<start_us>.ts` | Original video segment, including every muxed audio stream |
| `source/audio-<id>-<start_us>.ts` | Original segment from a separate audio playlist |
| `source/*.part` | Staged bytes awaiting verification and publication |

The start is a microsecond offset from the original platform start.
Each playlist uses its own program time, media sequence and discontinuity
sequence. A sparse `EXT-X-PROGRAM-DATE-TIME` anchors adjacent segments
using their `EXTINF` durations. When the following program timestamp
arrives, it resolves up to one millisecond of duration rounding. Larger
gaps retain their original times. Unanchored windows cannot be placed
reliably and are retried. Independent audio playlists can use different
segment lengths and clocks.

Audio metadata records the live source, language when known, role and
format. The recorder follows external `TYPE=AUDIO` declarations across
groups. A repeated playlist or the same name, language, associated language,
characteristics and channel layout identifies one mix across video
bitrates and URL changes. Different named mixes in one language keep
separate identities. This relies on accurate HLS declarations. An
unreachable mix or one present only in a lower video variant is reported
as unavailable. A separate VOD mix and [later repair](https://github.com/ladysharkyshark/Ephemera/issues/22)
are outside live capture.

## Integrity and restart

The current reader accepts standalone, unencrypted MPEG-TS segments
up to 16 MiB from the supported Kick CDN. It rejects partial HTTP bodies,
broken TS framing and inconsistent media duration. It pipes the bytes
to ffprobe to inspect packets, timestamps, dimensions and audio streams.
The stored transport stream is byte-for-byte the HTTP body.
The journal records whether the first video packet needs earlier samples.
[Source playback](playback.md) starts only from independent fragments.

1. Commit a write intent with the expected length and SHA-256 digest to
   the [journal](recording.md). Keep request URLs and credentials out of it.
2. Write a new staging file, sync it, rename it in the same directory and
   sync that directory.
3. Commit availability and the timeline update together. Only verified
   and repaired files count toward playable footage.

When a recording reopens, the writer verifies file sizes and digests,
starting with the newest files. It can accept new live data between
checks. Publication waits for reconciliation to finish. A complete
staged file can be promoted, and a completed rename can be recovered.
An incomplete staging file is discarded only when the journal owns it.
Missing or damaged fragments leave repairable holes. Footage on either
side keeps its broadcast time. Falling out of the live window never
declares a loss permanent.

## Capture status

`GET /subscriptions` and `GET /events` include a `capture` object for an
active session once recovery is complete and media updates arrive.

| Field | Meaning |
| --- | --- |
| `video_fragments` | Verified or repaired video files |
| `audio_fragments` | Verified separate audio files. Muxed audio is already in the video count. |
| `stored_bytes` | Combined verified media bytes |
| `media_bytes_per_second` | Sum of the measured rates for playlists with at least 30 seconds of verified media |
| `video_gap_us` | Unfilled time between the first and last observed video boundaries |
| `audio_gap_us` | Unfilled time summed over separate audio playlists |
| `degraded_fragments` | Playable video fragments flagged for repair |
| `unavailable_audio` | Known audio renditions currently missing or unavailable |

Gap totals can include downloads still in progress during a stall or
backfill. They decrease as files arrive. Time before the first observed
window is excluded. To inspect a stopped recording, run the following
read-only queries from its directory in a Nix shell.

```sh
sqlite3 -readonly journal.sqlite3 'SELECT * FROM source_gaps ORDER BY start_us, track'
sqlite3 -readonly journal.sqlite3 'SELECT track, language, role, unavailable, fragments, stored_bytes FROM source_windows'
```

## Verification

From the repository root, run the same offline checks as CI.

```sh
nix develop --quiet --no-update-lock-file .#ci --command bash tests/check.sh
```

The [loopback tests](../crates/daemon/src/subscriptions/capture_tests.rs)
generate silent H.264 and AAC fixtures with FFmpeg. Three simultaneous
recordings exercise a dropped response, expired URLs, an aligned but
short body, a reduction in available quality and duplicate, missing and
independently timed audio. A separate test stops a stalled request.
The [journal tests](../crates/daemon/tests/recording.rs) terminate a child
writer halfway through a file and cover crashes on both sides of rename,
same-size corruption, missing files and v1 migration.

On January 1, 2027, a public xQc test without login captured 51 consecutive
two-second 1920×1080 60 fps fragments with muxed audio, including the
initial live window. After a daemon restart the same recording reached
55 fragments and 113,301,772 bytes. All 51 earlier files retained their
digests and modification times. The full observed window had zero gaps.
The last sample from each run decoded to 120 video frames.

A separate startup run missed four seconds at the beginning of the
advertised window. A local test reproduced a four-second gap by advancing
the playlist during a slow transfer. The recorder now keeps queued links
briefly and retries interrupted reads promptly. An expired link can still
leave a gap.

After that change, two public broadcasts (xQc and absi) recorded
concurrently at 1920×1080 60 fps with audio. Stopping during a transfer
left 35 verified fragments and one outstanding two-second interval.
Restart recovered that interval while it was still available. The two
recordings reached 22 and 23 fragments with zero gaps, and the 35 earlier
files kept their digests and modification times.
