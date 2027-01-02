# Progressive archival encoding

The daemon's [encoding scheduler](../crates/daemon/src/encoding/mod.rs)
runs bounded FFmpeg SVT-AV1 jobs alongside live capture and streams
Matroska clusters directly into the [incremental archive writer](archive.md).
Live acquisition and disk headroom always take priority over background
encoding.

## Configure profiles and limits

Edit the `[encoding]` section of the daemon's
[TOML file](../ephemera.example.toml) for persistent defaults, or adjust
settings at runtime through `PATCH /encoding`.

```toml
[encoding]
default_profile = "balanced"
max_workers = 1
target_job_seconds = 120
nice = 10
paused = false
# profiles = { "xqc" = "fast", "radio24x7" = "off" }
```

| Profile | Video flags | Audio | Intended use ([benchmarks](archival-profiles.md)) |
| --- | --- | --- | --- |
| `"balanced"` *(default)* | `libsvtav1 -pix_fmt yuv420p -preset 8 -crf 44 -svtav1-params mbr=5000` | `-c:a copy` | Sustainable default for 2–3 subscriptions up to ~24 stream-h/day (~1.38 GB/h at 1080p60) |
| `"fast"` | `libsvtav1 -pix_fmt yuv420p -preset 9 -crf 46 -svtav1-params mbr=5000` | `-c:a copy` | Heavy schedules (3 × 8–12 h/day 1080p60) or tight temporary source headroom (~1.18 GB/h) |
| `"quality"` | `libsvtav1 -pix_fmt yuv420p -preset 8 -crf 46 -svtav1-params tune=0` | `-c:a copy` | High-motion archival priority without the 5 Mbit/s cap (~1.65 GB/h) |
| `"off"` | None | Source kept | Source-only capture for channels excluded from transcoding |

- **`max_workers`** (`1..=16`, default `1`): Maximum simultaneous FFmpeg
  jobs across recordings. At most one worker operates on a single
  recording at a time; multiple eligible broadcasts drain round-robin.
  When `max_workers >= 2`, `:lp=3` is appended automatically to bound
  per-worker SVT-AV1 memory (~750 MiB/worker).
- **`target_job_seconds`** (`2..=3600`, default `120`): Target chunk
  length grouped at independent random-access video keyframes. Remaining
  tails shorter than the target drain automatically once a broadcast is
  confirmed offline or reaches an irrecoverable discontinuity boundary.
- **`nice`** (`0..=19`, default `10`): Positive scheduling niceness
  applied to spawned FFmpeg worker processes so encoding yields CPU to
  live playlist polling, HTTP segment acquisition, chat, and playback.
- **`paused`** (default `false`): Holds scheduling of new jobs. Setting
  `"paused": true` via `PATCH /encoding` cancels any in-flight uncommitted
  encode immediately without recording a failure and rolls `archive.mkv`
  back to its last durable checkpoint.

## Bounded streaming, backpressure, and source safety

1. **Read-only job planning:** Scans `journal.sqlite3` under a read-only
   snapshot without locking out capture. Holds the archive frontier at
   unresolved gaps (`held_at_gap`) or degraded quality fallbacks
   (`held_degraded`), and advances across explicitly marked
   `irrecoverable` losses.
2. **Zero intermediate copies:** Verified `source/*.ts` files (including
   any external separate-playlist audio tracks) are read one segment at a
   time (`<= 16 MiB`, SHA-256 verified) over OS pipes into FFmpeg and
   consumed directly from FFmpeg stdout in bounded `<= 64 KiB` chunks by
   `ArchiveWriter::stage_job_from_reader`. Kernel pipe backpressure pauses
   FFmpeg and upstream segment reads whenever disk writes slow down. No
   temporary or intermediate media files are written to disk.
3. **Original preservation & disk headroom:** Original `source/*.ts`
   files remain untouched on disk before, during, and after commits.
   Before launching a job, the scheduler checks `Storage::try_encode_writing`
   so encoding never encroaches on `minimum_free_bytes` or any active
   broadcast's capture forecast (`paused_low_space = true`).

## Monitor and control over HTTP

- **`GET /encoding`** returns `EncodingStatus`, including `paused`,
  `paused_low_space`, `active_workers`, `completed_jobs`,
  `encoded_media_us`, `encode_wall_us`, `realtime_factor`,
  `last_job_realtime_factor`, `encoded_bytes_written`,
  `pending_media_us`, `pending_hours`, `ready_jobs`, `failed_jobs`,
  `retried_jobs`, `active_jobs`, and per-recording frontier/failure/retry
  details.
- **`PATCH /encoding`** accepts JSON edits to `paused`, `default_profile`,
  `max_workers`, and `channel_profiles` (use `null` for a channel value to
  remove its override):

```http
PATCH /encoding HTTP/1.1
Host: 127.0.0.1:8787
Content-Type: application/json

{"paused": false, "max_workers": 2, "channel_profiles": {"xqc": "fast", "radio": "off"}}
```

## Failures, retries, and crash recovery

- Transient encoder or I/O failures roll back uncommitted bytes on
  `archive.mkv`, keep all `source/*.ts` originals intact, increment
  `failed_jobs`, and schedule exponential backoff retries (`5 s` up to
  `300 s`, `retried_jobs`) while live capture continues uninterrupted.
  After 5 consecutive failures at the same frontier (or an incompatible
  track change), the recording enters `blocked` until policy is updated
  or the daemon restarts.
- A job that comes up short only marks footage degraded when both FFmpeg
  processes exited cleanly and every source file was read. A killed
  process or an unreadable file is retried like any other failure.
- On startup, the scheduler inspects existing recordings before launching
  workers, truncating any uncommitted tail bytes beyond `committed_bytes`,
  recovering interrupted header mutations, and reconciling abandoned
  pre-checkpoint creation intents.

## Reproduce the checks

```sh
nix develop --quiet --no-update-lock-file .#ci --command \
  cargo test --quiet --locked -p ephemerad encoding::tests
nix develop --quiet --no-update-lock-file .#ci --command \
  bash tests/check.sh
```
