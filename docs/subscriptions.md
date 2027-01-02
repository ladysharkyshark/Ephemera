# Kick subscriptions

The daemon monitors public Kick channels while it runs, including when
no client is open. A live session [saves original media](capture.md) at
the highest available resolution and frame rate. It also [archives public
chat](chat.md) independently of media availability. Enabled subscriptions
resume automatically. [Storage checks](storage.md) run before and during capture.

## Control the daemon

[Start Ephemera](../README.md#run-the-daemon) and use the configured HTTP
address, which defaults to `http://127.0.0.1:8787`. Keep it on a trusted
network. Anyone with access can change subscriptions.

Send JSON with `Content-Type: application/json`. For example, subscribe
to xQc with the following request.

```http
POST /subscriptions HTTP/1.1
Host: 127.0.0.1:8787
Content-Type: application/json
Content-Length: 30

{"url":"https://kick.com/xqc"}
```

| Request | Result |
| --- | --- |
| `POST /subscriptions` | Returns 201, the new subscription and its `Location`. Add `"enabled":false` to start disabled. |
| `GET /subscriptions` | Returns all subscriptions sorted by channel. |
| `GET /subscriptions/kick/xqc` | Returns one subscription. |
| `PATCH /subscriptions/kick/xqc` | Send `{"enabled":false}` to stop or `{"enabled":true}` to resume. |
| `DELETE /subscriptions/kick/xqc` | Stops monitoring, removes the subscription and returns 204. Existing recordings remain on disk. |
| `GET /events` | Opens a server-sent event stream with an immediate snapshot and subsequent changes. |
| `GET /storage` | Reports space forecasts, retention, protection reasons and missed capture intervals. |
| `GET /encoding` | Reports [progressive archival encoding](encoding.md) throughput, pending hours, failures and retries. |
| `PATCH /encoding` | Pauses or resumes background encoding and updates worker limits or per-channel profiles. |
| `GET /recordings` | Lists growing and completed recordings, including those from removed subscriptions. |
| `POST /recordings/kick/{broadcast_id}/playback` | Opens a [source playback session](playback.md) with seekable ranges and DASH manifests. |
| `GET /recordings/kick/{broadcast_id}/chat?start_us=0&end_us=60000000` | Reads the first minute of [chat history](chat.md#read-a-time-range), including moderation events and gaps. |

The channel key is the lowercase slug from a single Kick channel URL.
The optional `www.` prefix and trailing slash have no effect. A duplicate
returns 409. Unknown items return 404. Use the item URL from `Location`
for subsequent requests. A channel change requires a new subscription.
Channel URLs cannot contain query strings or credentials. Subscription
edits reject unknown fields and bodies over 4 KiB.

## Follow status

Each `subscriptions` event contains the same complete JSON array as
`GET /subscriptions`. Replace the previous view with each snapshot,
including an empty array when the last subscription is removed.
Slow clients may skip intermediate states. Reconnecting gets the
current view immediately.

```text
event: subscriptions
data: [{"channel":"xqc","enabled":true,"status":"checking","broadcast_id":null,"error":null,"retry_after_seconds":null}]

```

| Status | Meaning |
| --- | --- |
| `disabled` | No polling or active session. |
| `checking` | The first lookup or initial media check is in progress. |
| `offline` | Kick explicitly reported no livestream for the channel. |
| `live` | The journal is open and the selected media playlist has live segments. |
| `retrying` | A lookup, storage operation or media check failed. `error` identifies `platform`, `storage`, `space` or `media`. |

The optional `capture` object reports verified bytes, fragment counts,
unresolved time and audio availability. See [capture status](capture.md#capture-status).
It appears after local recovery, once the session has a media update.

The optional `chat` field reports `connecting`, `live`, `retrying`,
`unavailable` (missing room) or `storage_error`. A broadcast can have
`"chat":"live"` while the media status is `retrying`. Chat text and
moderation details are available only from the history endpoint.

Enabled channels are checked immediately at startup and after enabling.
Successful channel checks are followed by a 15-second wait. A media
failure can prompt a new lookup after five seconds. The recorder keeps
polling usable playlists while waiting for fresh URLs. On lookup failure the
delay starts at 5 seconds, doubles to a maximum of 300 seconds and
resets after a successful check. `retry_after_seconds` gives the scheduled
delay for a failed check. Low space retries every five seconds. A failed lookup keeps any active broadcast ID.
An explicit offline response releases the session.

## Persistence and restart

The daemon writes `subscriptions.json` in `archive_dir` on the first edit.
It stores only canonical channel names and enabled flags, for example
`{"xqc":true}`. Edits are serialized and published by atomic rename.
For manual edits, stop the daemon first. Invalid settings prevent startup
and leave the file intact.

The [Kick discovery code](kick.md) obtains a fresh media URL on each
lookup. The broadcast ID determines the recording directory
`kick/<broadcast-id>/`. A repeated ID renews the current session. A
restart or reconnect to that ID reopens the same [journal](recording.md)
with the original platform and capture times. A new ID gets a separate
journal. Directory locks prevent simultaneous owners. Only public
requests are used. Cookies and signed media URLs stay out of the
subscription file, journals and status responses.

## Verification

Run the full checks from the repository root.

```sh
nix develop --quiet --no-update-lock-file .#ci --command bash tests/check.sh
```

The [Rust tests](../crates/daemon/src/subscriptions/tests.rs) use a
scripted feed and a controllable clock to cover outages, backoff,
duplicates, restart during a live broadcast and changes of broadcast ID.
The [process tests](../tests/subscriptions.py) check HTTP edits, SSE,
restart and write failure against the built daemon. CI needs no Kick
account or live channel.
