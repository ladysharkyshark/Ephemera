# Recording journal and broadcast time

The daemon's [recording module](../crates/daemon/src/recording/mod.rs)
keeps a SQLite journal beside each working recording. Capture, playback
and chat can use the same timeline even when video arrives out of order.
[Subscription monitoring](subscriptions.md) opens a journal when Kick
reports a live broadcast. The standalone discovery probe leaves the
archive untouched. [Source capture](capture.md) writes the selected
transport streams and their integrity records.

## Saving and resuming

Use `Journal::timeline` once for a seek and its chat lookup. Each snapshot
includes a revision, the original intervals in broadcast order and a list
of playable ranges. Times use integer microseconds. Every range includes
its start and excludes its end.

- **Broadcast time** starts at the platform's start time in UTC. The local
  capture start stays fixed even if earlier video arrives. The first
  playable video and the earliest observed chat message can each move
  earlier independently.
- **Source time** uses the fragment's original presentation and optional
  decode timestamps in ticks. Acquisition supplies the broadcast offset
  of the first presented sample, accounting for latency when measured.
  `Interval::broadcast_at_pts` converts a sample relative to that anchor,
  so a reset in another fragment cannot move it.
- **Playback time** starts at the earliest playable frame in this revision.
  Use `position_at` to save the platform, broadcast ID and broadcast offset
  in personal state. Use `resume` on a later snapshot to find that content
  again. A different broadcast or unavailable frame returns `None`.

For example, the viewer starts watching at broadcast second 10 and saves
at second 13. The saved offset stays at 13 in each case.

| Available video in broadcast seconds | Playback second for the saved frame |
| --- | ---: |
| 10–14 | 3 |
| 6–8 and 10–14, with 8–10 unresolved | 7 |
| 6–14 after backfill | 7 |
| 6–8 and 10–14 if 8–10 is permanently lost instead | 5 |

Verified and repaired video is playable, including footage marked
degraded. Pending, corrupt and unknown intervals leave holes in the
playback clock. Only irrecoverable gaps shorten it. The following
range reports the removed duration in `skipped_before_us`. A change
in source, rendition or discontinuity starts its own range even when
no time was lost.

Pass the original chat timestamp to `playback_at_utc`. A message during a
gap has no playback instant. At a jump, playback resumes with the first
frame after the gap and only messages that belong to that footage.
The [chat writer](chat.md) records each message and updates the earliest
chat timestamp in the same transaction. Chat history returns the timeline
revision it read. Compare revisions before mapping a page to playable time.

## Journal writes

`Journal::create` initializes `journal.sqlite3` in a recording directory.
`Journal::open` requires a matching platform and broadcast ID. The
[original schema](../crates/daemon/src/recording/schema.sql),
[source tables](../crates/daemon/src/recording/sources.sql),
[chat tables](../crates/daemon/src/recording/chat.sql),
[playback migration](../crates/daemon/src/recording/playback.sql),
[retention migration](../crates/daemon/src/recording/retention.sql) and
[archive migration](../crates/daemon/src/recording/archive.sql) use
SQLite `user_version = 6` and full synchronous writes. Opening a matching
v1 through v5 journal for recording adds missing schema elements in one
transaction and preserves its clocks, intervals and revision. Version 4
adds a channel label and an index for live playback refreshes. Existing
recordings can lack a channel label until rediscovered. Browsing, reading
chat and [playing source media](playback.md) leave older schemas intact.
Version 5 adds the nullable completion clock used by [retention](storage.md)
and an index of unpublished files. It leaves previous recordings unfinished.
Version 6 adds the incremental [Matroska archive](archive.md) checkpoint,
committed job byte-range, keyframe cue and header-mutation journal tables.
Unknown versions are refused.

The session holds the recording directory lock while checking stored
files. `Journal::open` queues these checks. Call `check_next_source`
between live requests or `reconcile_sources` to finish them together.
`timeline` and `capture_status` remain unavailable until the checks
finish. A source-backed interval becomes playable only through verified
file publication or recovery.

Use stable identifiers for sources and tracks. Technical labels accept
ASCII letters, digits, hyphens, underscores and periods. Keep request
URLs and credentials out of the journal. Each fragment records the
original video format and frame rate, plus audio tracks identified by
source and track ID with their language, role and format.

`insert` accepts disjoint intervals in any order. The live or VOD source,
rendition, discontinuity and sequence identify a fragment. Repeating
the same fragment at the same interval leaves its state and the revision
unchanged. Conflicting metadata, reused identities at different offsets
and overlapping intervals fail. A permanent gap can be recorded even
when no fragment metadata survived.

Use `set_recovery` with the expected current state to confirm pending
media, flag corruption, record a repair or declare a loss. Permanent
loss preserves any original metadata. Changes to intervals, recovery
or the earliest chat timestamp advance the revision atomically.

## Reproduce the checks

The tests use temporary, on-disk databases and synthetic fragment
metadata. Run from the repository root without a live channel or login.

```sh
nix develop --quiet --no-update-lock-file .#ci --command cargo test --quiet --locked -p ephemerad --test recording
```
