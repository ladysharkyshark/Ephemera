# Incremental Matroska archive writer

The daemon's [archive module](../crates/daemon/src/archive/mod.rs) builds
one growing Matroska Segment per broadcast directly from bounded FFmpeg
stdout pipes. It never writes intermediate MKVs, never concatenates full
container files, and never copies committed video payloads on finalization.

## Container layout and zero-copy finalization

Each stream (`archive.mkv` for `main`, or `companion-*.mkv` for isolated
late tracks) uses a fixed-prefix layout:

```text
Offset 0:
  [EBML header]
  [Segment header: 12 bytes]        (unknown size while growing; 8-byte known size on finalize)
segment_data_offset:
  [SeekHead]                        (fixed 8-byte SeekPositions)
  [Void]                            (absorbs SeekHead/Info growth inside the 4 KiB reserved front)
  [Info]                            (TimestampScale, MuxingApp, WritingApp, finalized Duration/Title)
  [Tracks]                          (locked at segment_data_offset + reserved_bytes on job 0)
  [Cluster 0] [Cluster 1] ...       (known-size Clusters appended once, never moved)
committed_bytes:
  [Cues]                            (fixed 8-byte CueClusterPosition + CueRelativePosition)
  [Attachments]                     (optional: metadata, cover, chat, assets)
  [Tags]                            (optional: global TargetTypeValue=50 tags, placed last)
```

Even before finalization, the preliminary `SeekHead`, `Void`, and `Info`
inside the 4 KiB reserved front region make the growing `.mkv` a valid
Matroska file. Finalization appends `Cues`, `Attachments`, and `Tags` at
`committed_bytes`, journals the header mutation phases (`tail_appended` ->
`header_patching` -> `finalized`), and patches only the 12-byte Segment
header and 4 KiB reserved front region in place. Cluster offsets never
change.

## Bounded streaming and two-phase commits

`EbmlStreamReader` parses `EBML`, `Segment`, `Info`, `Tracks`, and
`Cluster` elements incrementally from any `Read` pipe (including FFmpeg
`ChildStdout`). Both finite-size and unknown-size Clusters are bounded by
`ArchiveConfig::max_cluster_bytes` (default 32 MiB) using a single reusable
buffer.

Writes follow the crash-safe order from [PLAN.md](../PLAN.md):

1. Before claiming a stream, the writer shares the source directory lease
   with readers. Retirement needs this lock exclusively. The writer locks
   an unnamed inode, marks it with a `user.ephemera.archive` extended
   attribute bound to the recording, stream, filename and inode, and syncs
   it. After persisting the SQLite creation intent, it links the inode
   into the recording directory without replacing any existing file and
   syncs the directory. This requires Linux `O_TMPFILE` and user extended
   attributes on the recording filesystem. Recovery rejects unmarked,
   replaced and multiply linked files before truncation. A crash before
   publication leaves no named file to clean up.
2. `stage_job_from_reader`, `commit_staged`, and `finalize` verify that
   the passed `Journal` matches the recording identity and directory
   `(dev, ino)` that opened the writer (`ArchiveError::JournalMismatch`).
   `stage_job_from_reader` allows at most one active staged job per writer,
   refuses appends if an unrecovered finalization state exists in
   `archive_header_journal`, validates tracks, full independent starts and
   interior/boundary coverage for every declared video track (requiring
   every frame to start strictly before the job's exclusive end, for both
   main and companion constant- and variable-rate video) and every declared
   audio track (bounding leading start offset, deriving PCM sample counts,
   rejecting unestablishable packet durations, and rejecting missing
   interior intervals as well as cut gaps), appends Clusters while holding
   armed companion rollback guards through `sync_all()` and exclusive
   locks, calls `sync_all()` on every written media file, and syncs the
   containing directory before allowing any newly created file's first
   checkpoint to commit.
3. `commit_job_from_command` waits for FFmpeg to exit cleanly (`0`) while
   draining stderr concurrently so verbose encoder banners (such as SVT-AV1)
   cannot deadlock the pipe.
4. `commit_staged` verifies the staged handle matches the writer and
   checkpoint, atomically updates `archive_streams` (requiring exact
   checkpoint agreement and `finalized = 0`), removes completed
   `archive_intents`, and inserts `archive_jobs` and `archive_cues` in
   `journal.sqlite3` (`user_version = 6`, `synchronous = FULL`), disarming
   companion rollback guards only after SQLite commits.
5. `finalize` pre-validates all tail and front-header elements before
   writing to disk, truncates any stale bytes beyond `final_bytes` before
   syncing, and reads back the container layout, job boundaries, SeekHead
   and cue targets before committing the finalized checkpoint. Validation or
   I/O failure rolls back to the growing checkpoint, clearing the header
   recovery marker to `Idle` only if restoration,
   truncation, and `sync_all()` all succeed. On restart after a crash or
   interrupted `HeaderPatching`, `ArchiveWriter` acquires the exclusive
   stream lock, revalidates ownership, intent, and checkpoint under the
   lock before any truncation, preserves the original `reserved_bytes`,
   restores the growing header if needed, and truncates only the
   uncommitted tail. Recording retirement coordinates with the writer's
   lifetime MKV lock and skips recordings while any archive writer owns
   them. Source originals are never modified or deleted on failure.

## Track validation, late tracks, and continuity

- **Track configuration (`tracks.rs`):** Job 0 locks `TimestampScale` and
  every `TrackEntry`'s `TrackType`, `CodecID`, `CodecPrivate`,
  `CodecDelay`, `SeekPreRoll`, video dimensions/interlacing/colour, audio
  sample rate/output sample rate/channels/bit depth, language tags, track
  name, and role/disposition flags while ignoring FFmpeg's random per-run
  `TrackUID`. Later jobs that alter, swap, or drop a locked track fail with
  `ArchiveError::IncompatibleTracks`, leaving both the archive and original
  fragments untouched.
- **Late tracks:** Because `Tracks` precedes `Cluster 0`, inserting a new
  track into an already-committed header would shift every Cluster. When a
  later job matches all locked tracks and adds extra track(s),
  `LateTrackPolicy::Reject` refuses the job with `ArchiveError::LateTracks`
  while `LateTrackPolicy::IsolateCompanion` commits the compatible base
  tracks into `archive.mkv` and writes each late track into its own
  companion Matroska file (`companion-<kind>-<num>-<lang>.mkv`) tracked in
  the journal with its broadcast start offset. If an optional companion
  drops out for one or more jobs and later returns, the missing playable
  interval is preserved in its companion timeline so it remains aligned
  with `archive.mkv`. Aborted or abandoned uncommitted companion creation
  intents are unlinked and reconciled automatically so they cannot block
  recording completion or retention.
- **Independent starts and decode order (`cluster.rs`):** Each job's first
  video block must be a keyframe (`SimpleBlock` flag `0x80` or `BlockGroup`
  without `ReferenceBlock`). Blocks are kept in FFmpeg's decode order
  (preserving B-frame ordering), and any video frame presenting earlier
  than the job's leading keyframe (open GOP) is rejected with
  `ArchiveError::NotIndependentStart`.
- **Timestamp normalization and resets:** Every block in a job is rebased
  from the job's first video keyframe local PTS onto the cumulative
  archive timeline (`archive_origin_ns`), normalizing arbitrary non-zero
  offsets and backward PTS resets across discontinuities. Contiguous
  chronological `source_span_us` order is enforced unless the caller
  explicitly marks an irrecoverable broadcast jump (`allow_gap_before`).
- **Audio continuity and `CodecDelay`:** Per-track `AudioTrackContinuity`
  persists exact sample counts, `CodecDelay`, and last-packet SHA-256
  digests across jobs and restarts (handling AAC, Opus RFC 6716 TOC frame
  durations with `DiscardPadding`, and generic `BlockDuration` /
  `DefaultDuration`). At unaligned video/audio cuts, overlapping duplicate
  packets already covered by committed audio are dropped without
  duplicating samples, partial unaligned overlaps and missing-sample gaps
  are rejected (`ArchiveError::AudioContinuity`), and continuous cuts snap
  to the exact sample-accumulated tick to avoid millisecond rounding drift.

## Evaluation of Lewdex `tagpatch`

Evaluated at pinned revision
[`2f2b94c5c62fd8150ca1e2bd857af3c2c26e611c`](https://github.com/ladysharkyshark/lewdex/blob/2f2b94c5c62fd8150ca1e2bd857af3c2c26e611c/crates/tagpatch/src/mkv/mod.rs)
(`crates/tagpatch/src/{lib.rs,plan.rs,mkv/{mod.rs,ebml.rs,attach.rs,write.rs}}`).

### What fits Ephemera

- **Header-only EBML scanning (`mkv::scan_file`):** Walks Segment children
  with `seek_relative`, skips Cluster payloads, supports up to
  `MAX_CHILDREN = 4,194,304` elements (sufficient for hundreds of hours of
  2-second clusters), handles unknown-size Segments and unknown-size
  Clusters, enforces `Options::mem_limit`, and forbids `unsafe` and panics.
- **Read-only metadata inspection (`mkv::read_attachments`, `read_file_data`, `TagsRead`):**
  Lists attachments without loading `FileData` into memory and extracts
  bounded attachment payloads and global tags cleanly — well suited for
  library index rebuilding (#19).
- **Verified in-place patching (`Plan::is_in_place` + `Plan::patch_in_place`):**
  Checks that every `Piece::Src` keeps its exact byte offset, refuses
  moving plans with `Error::NotInPlace`, checks file length for external
  changes, and writes only modified 4 KiB `PATCH_BLOCK` windows.

### Limitations and hazards

1. **Not a muxer or timeline builder:** `tagpatch` does not parse `Tracks`,
   `CodecPrivate`, `SimpleBlock`, `BlockGroup`, or timestamps, and cannot
   append clusters or build a recording timeline.
2. **Ordinary `mkv::plan` moves Clusters when `Tags` or `Attachments` are missing:**
   In `mkv/write.rs`, newly created `Tags` or `Attachments` elements are
   inserted *before the first Cluster* (`new_elements`), shifting every
   Cluster and forcing a full-file copy (`!plan.is_in_place()`).
3. **Always rewrites `Cues` with fixed 8-byte `CueClusterPosition`:**
   `remap_cues` re-encodes every `CueClusterPosition` as `F1 88 <8 bytes>`.
   If the original file used variable-width cue offsets, `Cues` grows and
   shifts any following element.
4. **Metadata scope:** `mkv::Edit` edits only global `Tags`, `Attachments`,
   and clearing `Info.Title`. It does not write `Chapters` or update
   `Info.Duration`, and `patch_in_place` is non-atomic on crash unless
   applied to a copy or paired with header-mutation journaling.

### Integration design and recommendation

- **Issue #16 (this implementation):** Keeps zero new crate dependencies.
  The incremental writer emits a layout specifically engineered to remain
  strictly in-place under `tagpatch`:
  - 12-byte Segment header (known 8-byte size on finalization, matching
    `tagpatch`'s `put_size(..., 8)`).
  - `SeekHead` at `segment_data_offset + 0` followed immediately by ~3.5 KiB
    of `Void` padding inside the 4 KiB reserved front region, so
    `tagpatch`'s `fit()` folds the `Void` and never shifts `Info`, `Tracks`,
    or any `Cluster`.
  - Fixed 8-byte `CueClusterPosition` (`F1 88 <8 bytes>`) in `Cues`, so
    `tagpatch`'s `remap_cues` preserves `Cues` length identically.
  - `Cues` -> `Attachments` -> `Tags` appended at the tail after all
    Clusters, so post-finalization edits to global `Tags` extend/overwrite
    only the tail and the front `SeekHead`.
- **Issue #19 (portable finalization & rebuild):** Consider pinning
  `tagpatch` (after dependency approval) for read-only library scanning
  (`scan_file`, `read_attachments`, `TagsRead`) and post-finalization
  metadata edits — strictly guarding every write with
  `assert!(plan.is_in_place())` and rejecting any plan that moves Clusters.

## Reproduce the checks

Run the Matroska archive test suite from the repository root inside the
pinned Nix shell (uses real FFmpeg 9.1 SVT-AV1, x264, AAC, and Opus):

```sh
nix develop --quiet --no-update-lock-file --command cargo test --quiet --locked -p ephemerad --test archive
```
