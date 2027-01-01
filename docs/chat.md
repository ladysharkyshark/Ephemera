# Kick chat archive

An enabled [subscription](subscriptions.md) records public chat as soon
as Kick identifies a live broadcast and its chatroom. The daemon listens
as a guest. No browser, account or chat participation is required.
Media and chat have independent connections, retry schedules and journal
writers. Both stop when Kick reports the broadcast offline, its ID changes,
the subscription stops or the daemon shuts down.

**Deleted text is retained.** Anyone with access to the daemon can read
it, even after the subscription is removed. Keep the HTTP listener on a
trusted network. Treat all messages and display names as untrusted text.

## Read a time range

Use the `broadcast_id` from `GET /subscriptions`. With a recording called
`example`, this request reads broadcast seconds 30 through 60, excluding 60.

```http
GET /recordings/kick/example/chat?start_us=30000000&end_us=60000000&limit=100 HTTP/1.1
Host: 127.0.0.1:8787
```

- Both offsets are required. Use nonnegative integer microseconds from
  the platform start, with `end_us > start_us`. The default limit is 100
  events. Valid limits are 1 through 500.
- For seek context, add `before=20` to include the 20 most recent events
  strictly before `start_us`, or fewer if unavailable. These count toward
  the first page's limit. Use a value from zero through `limit - 1`.
  Later pages use the cursor as usual. Gap coverage still refers to the
  requested time range.
- The [response](../crates/api/src/chat.rs) contains `broadcast_id`,
  `platform_start_utc_us`, the [timeline revision](recording.md), `entries`,
  `gaps` and `next`. Every page reads one SQLite snapshot.
- Entries sort by `broadcast_us`, then `sequence`. The latter preserves the
  order of messages with identical platform timestamps across restarts.
  If `next` is present, repeat the range and append its three fields as
  query parameters, for example
  `&after_us=35000000&after_sequence=80&through_sequence=250`.
  The last field freezes which events and deletions are visible across
  pages. Start a fresh query to include subsequent backfill. Gap state
  and the timeline revision reflect the current snapshot on each request.
- Invalid offsets, limits or incomplete cursors return 400. A missing
  recording returns 404. A read never creates a journal, migrates it or
  starts media reconciliation.

Each event keeps its original `platform_utc_us` when supplied and the
daemon's `received_utc_us`. Both are Unix microseconds. For a moderation
event without a platform timestamp, `platform_utc_us` is null and the
broadcast offset uses receipt time. A video gap never changes a chat
offset. Map only the ranges that correspond to presented video.

| Event | Archived fields |
| --- | --- |
| `message` | ID, type, original content, author ID, username, slug, color, badges, reply preview, thread parent ID and emote references. |
| `delete` | Target message ID, moderator and automated moderation flag when supplied. The original message also reports `deleted_at_us`, even if the deletion is outside the requested range. |
| `clear` | A room-wide clear at its own timestamp. |
| `ban`, `unban` | Affected user, moderator when known and available timeout or ban information. |

A reply preview can refer to a message outside the recording. Both
message and preview keep each `[emote:id:name]` occurrence with its ID,
name and half-open UTF-8 byte range in the original text. This stage
archives references. Emote assets and display policy belong to later work.

## Desktop replay

The [player](desktop.md#chat-replay) asks for up to 64 preceding events
and ten seconds of upcoming chat, with a total limit of 320 events.
It centers the next query on the current picture before the page runs
out. Near live it checks again every second of video for late deliveries.
The player ignores stale replies after a seek and compares the journal
revision with its playback session before accepting a page.

The cutoff is the current broadcast position minus the chosen delay.
Both the original event time and the adjusted time must belong to the
continuous video interval containing the current picture. A change of
rendition alone leaves the conversation intact. A jump over missing
footage starts a new interval. The desktop applies deletions and room
clears at their recorded times, even when a page already contains
evidence of a later deletion.

## Coverage and reconnects

The [journal](../crates/daemon/src/recording/chat.sql) indexes events by
broadcast offset and sequence. Unique message and deletion target IDs
keep overlapping deliveries from replacing original text. A deletion can
arrive before its target. A message predating the broadcast is ignored.

A gap marks a period when the daemon cannot guarantee full coverage.
It can still contain recovered messages. `start_us` is inclusive and
`end_us` is exclusive or null while open. The query returns the original
bounds of each intersecting gap.

| Reason | Meaning |
| --- | --- |
| `late_start` | From the broadcast start until the first successful subscription. |
| `disconnect` | From the last confirmed contact until reconnection. Heartbeats count on quiet channels. |
| `restart` | Time between capture sessions for the same broadcast, including downtime after a crash. |
| `unrecorded` | No chat capture has run, including recordings made with older journal versions. |

After a disconnect, retries start at one second and double up to one
minute. A successful subscription requests the most recent history page
while new publications queue on the socket. History is best effort and
does not guarantee coverage of a long outage or recover every deletion.
A message already removed before the first observation may have no text
available to archive.

## Public Kick observations

Verified on 2027-01-01 with signed-out public channels. Kick's channel
info supplies two identifiers that can differ. The channel ID selects
the connection and recent history. The chatroom ID selects the live topic.
On a channel where these differed, the channel ID returned 25 recent
messages and the chatroom ID returned none.

The [guest client](../crates/daemon/src/kick/chat/protocol.rs) uses
`https://web.kick.com/api/v1` for these requests.

| Request | Result |
| --- | --- |
| `POST /realtime/channels/{channel_id}/chat/connection` | Regional Centrifugo WebSocket endpoint. |
| `POST /realtime/auth/connection` | Guest connection token bound to the same temporary client ID. |
| `GET /chat/{channel_id}/history` | Recent messages in newest-first order, sometimes with JSON-encoded reply metadata. |

The client restricts the token to Kick's regional secure sockets and uses
the [Centrifugo JSON protocol](https://centrifugal.dev/docs/transports/client_protocol)
to subscribe to `chatrooms.{chatroom_id}.v2`. The observed session advertised
25-second heartbeats and a 45-minute token lifetime. Renewal on the open
socket succeeded. The client uses negotiated values and reconnects on a
missed deadline. Tokens, raw envelopes, private message references and
temporary badge URLs stay out of the archive and status responses.

A short public run recorded 29 messages alongside 12 video fragments.
Reopening the same recording reached 41 unique messages and 21 fragments,
preserved earlier ordering and reported a restart gap. The automated
loopback tests exercise deletion timing and reconnects deterministically.

## Reproduce the checks

From the repository root, run the storage tests and the local WebSocket
and HTTP fixtures without a public channel.

```sh
nix develop --quiet --no-update-lock-file .#chat --command cargo test --quiet --locked -p ephemerad --test chat
nix develop --quiet --no-update-lock-file .#chat --command cargo test --quiet --locked -p ephemerad --bin ephemerad chat
```

For an optional network check, replace `absi` with a currently live public
channel with active chat. The test waits up to a minute for several batches
and reports counts only. It creates no archive and downloads no video.

```sh
nix develop --quiet --no-update-lock-file .#chat --command env EPHEMERA_KICK_CHANNEL=absi cargo test --quiet --locked -p ephemerad --bin ephemerad public_chat -- --ignored --nocapture
```
