# Recording under disk pressure

Open **Recordings → Storage** for free space, the capture forecast, the
completed library, protected recordings and recent interruptions. The
daemon checks capacity even when the desktop is closed. A warning also
appears on the Channels page and in the daemon's standard error.

**The default policy never deletes a recording.** If the disk cannot
accommodate a new broadcast, Ephemera keeps checking the channel and
reports the interruption. Make space on the recording filesystem or
disable a subscription. Existing recordings remain available for playback.

## Set the budget

Edit the daemon's [TOML file](../ephemera.example.toml) and restart it.
All settings below are optional. Values use decimal bytes, so 1 GB is
1,000,000,000 bytes.

```toml
[storage]
completed_target_bytes = 500_000_000_000
minimum_free_bytes = 5_000_000_000
forecast_minutes = 60
retention = "notify"
pinned = ["example-broadcast-id"]
```

- **Completed library** tracks the sizes of finished recordings, including
  their journals. Going over the target alone will not block a new recording.
- **Minimum free space** reserves room on each filesystem. Active captures
  can use their forecast down to this floor. Ephemera checks the available
  blocks for the daemon user before writes, including concurrent writes and
  an allowance for SQLite. Other programs, quotas and filesystem overhead
  can still cause a write to fail.
- **Forecast** reserves one hour per active or incoming stream by default.
  Each starts at 8 Mbit/s. The daemon raises the estimate when the combined
  measured rate of verified video and separate audio is higher. Each
  playlist contributes after 30 seconds of verified media. This estimate
  never limits recording quality.
- **Pins** are exact Kick broadcast IDs from `GET /recordings`. One pin
  protects the entire recording under both deletion policies. Restart the
  daemon after changing the list.

| Concurrent 8 Mbit/s broadcasts | One hour of media | Required free space at admission |
| --- | ---: | ---: |
| 1 | 3.6 GB | 8.6 GB |
| 2 | 7.2 GB | 12.2 GB |
| 3 | 10.8 GB | 15.8 GB |

The daemon measures the filesystems holding `archive_dir` and
`archive_dir/kick`. If they share a device, there is one budget.
For a separate mounted media volume, add the following line under
`[storage]` to give it a different floor.

```toml
minimum_free_by_path = { "kick" = 10_000_000_000 }
```

These paths are relative to `archive_dir` unless absolute. They must
already exist. Set one override at most per device. Mount the recording
volume before startup. Keep each broadcast and its `source` directory
on the Kick filesystem. The daemon refuses a new capture across nested
mounts or directory links. It never deletes media to relieve pressure on
a separate settings filesystem.

## Choose a retention policy

| `retention` | Effect |
| --- | --- |
| `"notify"` | Warn about pressure, the library target or expiry. Leave all files intact. |
| `"delete_expired"` | Remove eligible recordings at the configured age. Set `expire_after_days` to a positive number of 24-hour days. |
| `"delete_oldest"` | Also allow early removal for incoming media, active forecasts or the completed-library target. The age setting is optional. |

**Deletion is permanent** and includes video, all audio, chat and the
recording journal. Setting the target to zero with `"delete_oldest"`
allows every eligible recording to be removed. No upload or backup is
performed. Expiry runs independently of pressure. With `"delete_oldest"`,
a recording younger than its expiry can be removed to make room.

A recording becomes eligible only after Kick confirms the channel went
offline or a new broadcast ID replaced the previous one. The daemon drains
both writers before recording that completion time. Shutdown, a failed
lookup, disabling a channel and removing a subscription leave the current
recording unfinished. Older journals with no confirmed end stay protected.
Reopening a broadcast clears its completion time.

Checks run at startup and every 30 seconds. A new broadcast that needs room
gets a check before its journal is created. A sudden shortage during a write
also gives authorized cleanup an immediate chance. The daemon tries the
earliest completion first, breaking ties by broadcast ID. It skips pins,
writers, playback sessions and outstanding reads, then rechecks the locks
and journal ownership before removal. Unrecognized files, links, incomplete
staging and mismatched records prevent deletion.

The daemon renames each selected directory out of the library before
unlinking its journal-owned files. It remeasures available space after each
removal. If blocks remain allocated, pressure-driven removals for the
free-space reserve pause for that check. A crash during removal can leave
a hidden `.retired-<id>` directory. Stop the daemon and inspect any such
directory before deciding what to keep. It is never blindly deleted on restart.

## Diagnose a missed recording

`GET /storage` reports the current state without running cleanup.

| Field | Meaning |
| --- | --- |
| `filesystems` | Media device first, followed by the settings device when separate. Includes available space, minimum, active forecast and concurrent writes. |
| `completed_bytes`, `active_bytes`, `backlog_bytes` | Journal and media bytes grouped by completion, active recording or unfinished history. Includes staging files owned by the journal. |
| `in_use_bytes` | The portion of those totals held by readers. Files already on disk, including retained blocks, have already reduced available space. |
| `waiting_bytes` | Additional forecast needed for broadcasts waiting to start. |
| `recordings` | Per-ID byte counts, expiry and protection details. Reasons include `active`, `unfinished`, `pinned`, `in_use`, `unrecognized` and `cleanup_failed`. |
| `interrupted_removals` | IDs found under `.retired-` names. Inspect them manually. Their blocks still reduce free space. |
| `warning`, `interruptions` | Current warning and recent capture interruptions with channel, broadcast ID and UTC microsecond boundaries. A null end means the interruption is ongoing. |

[Subscription events](subscriptions.md) use `"error":"space"` when space
blocks admission or media writes. A blocked channel retries after five
seconds. The daemon logs each interruption and keeps the latest 64 in
memory, always retaining open intervals. The list resets on restart.
The timestamps describe when capture was blocked. Some footage may still
be recoverable from the moving playlist. Check the journal's
[observed gaps](capture.md#capture-status) for missing media after retries.

## Reproduce the checks

The tests use temporary archives, simulated free-space readings and
synthetic media. They do not fill the host disk or contact Kick.

```sh
nix develop --quiet --no-update-lock-file .#storage --command cargo test --quiet --locked -p ephemerad storage
nix develop --quiet --no-update-lock-file .#ci --command cargo test --quiet --locked -p ephemerad --bin ephemerad disk_fills_mid_download
nix develop --quiet --no-update-lock-file .#ci --command bash tests/check.sh
```

The first command covers racing admissions, expiry, leases, pins, retained
blocks, interrupted capture and rollover. The second simulates a full disk
between download and publication, then verifies that the six-second gap
closes when space returns. The full checks also query a real filesystem
and exercise the storage panel under a private Wayland compositor.
