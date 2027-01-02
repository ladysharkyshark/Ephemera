# Kick discovery and source selection

Ephemera always selects the highest available video resolution and the
highest frame rate at that resolution. It uses the same rule on every
refresh, with or without a viewer session. A failed media request stops
the probe instead of triggering a quality downgrade.

**The public xqc broadcast delivered 1080p60 without login.** On January 1,
2027, the native probe decoded 120 seconds of 1920×1080 video at 60 fps
with stereo AAC, starting from the channel URL alone. The signed-in run
also passed. Both runs decoded 7,200 frames in 60 consecutive segments
across renewal of the master and rendition URLs.

The [Rust probe](../crates/daemon/src/kick/mod.rs) runs in `ephemerad` and
exits after validation. It opens no server port and writes no recording.
It needs HTTPS and ffprobe. Firefox and Python are only used for
[separate experiments](../experiments/README.md#kick-discovery-3).

## Reproduce the checks

Run from the checkout on x86-64 Linux. Pick a currently live channel and
an offline control. Their status can change between runs.

```sh
nix develop --quiet --no-update-lock-file .#kick
cargo build -q --locked -p ephemerad
daemon="${CARGO_TARGET_DIR:-target}/debug/ephemerad"
"$daemon" --probe-kick https://kick.com/xqc
"$daemon" --probe-kick https://kick.com/xqc --verify-hd
"$daemon" --probe-kick https://kick.com/anythingelse
```

The default check samples the best rendition twice, resolving the channel
again after 75 seconds. An offline channel returns immediately.

`--verify-hd` checks at least 120 seconds of consecutive video with a
minimum of 1920×1080 and 59.9 fps, allowing 59.94 fps sources. It checks
decoded frame counts against each segment duration. Higher resolutions and
frame rates are preserved. A two-minute check can transfer roughly 130 MB
at the measured bitrate. The media checks have a four-minute deadline.

### Optional viewer session

Sign in to Kick in a browser you control. Supply only the value of the
`Cookie` request header from the signed-in `https://kick.com/<channel>`
page to `--cookie-stdin`. Use a private pipe. The probe rejects terminal
input, multiline headers and values larger than 32 KiB. A password,
developer token or complete HAR is unsuitable.

For a manual check, this Bash subshell reads the value with echo disabled
and passes it through a shell builtin. Run it in the shell above. Keep
the value out of command arguments, shell history, files and reports.

```bash
(
  set +ax
  unset kick_cookie
  IFS= read -r -s -p 'Kick cookie value (hidden) ' kick_cookie || exit 1
  builtin printf '\n' >&2
  builtin printf '%s' "$kick_cookie" |
    "$daemon" --probe-kick https://kick.com/xqc --cookie-stdin --verify-hd
)
```

**Viewer renewal is manual.** With `--cookie-stdin`, Ephemera checks the
signed-in marker on the channel page before discovery and again on refresh.
The metadata endpoint also succeeds for guests. If the page shows a guest,
has an unknown login state or rejects the request, the probe stops. Renew
the browser session and supply a fresh value on the next run. The probe
neither persists the session nor applies cookie rotations. A site markup
change can also prevent confirmation.

## Source selection

1. Accept a single channel slug on `kick.com` or `www.kick.com`. Fetch
   `GET kick.com/api/v2/channels/{slug}/info` and require a matching slug.
   An explicit null `livestream` means offline, even with a playback URL.
   Missing fields, malformed data and HTTP failures are errors. For a live
   result require `livestream.is_live`, `livestream.vod_id`, a channel ID
   and a playback URL.
2. Use `livestream.vod_id` as the broadcast ID. Its UUID matched the
   embedded page state, `data.livestream.id` from the web v1 livestream
   endpoint, the ID in the playback POST and `video_session.video_id`.
   The numeric livestream ID differed. The player sometimes already had
   the ID in its initial page and made no observable `/info` request.
3. Read the HLS **master** at `playback_url`. The [media reader](../crates/daemon/src/kick/media.rs)
   ranks full video by height, width, frame rate and bandwidth. The five
   observed H.264 renditions reached 1080p60 at about 8.78 Mbit/s. The
   selected **media playlist** supplies the sequence and segment durations.
   The probe supports standalone unencrypted MPEG-TS segments. It checks
   packet alignment, then sends the bytes to ffprobe over stdin.
4. Resolve the channel again after 75 seconds. Compare both channel and
   broadcast IDs before accepting a replacement master. A changed ID starts
   a new recording during [automatic capture](capture.md). The probe stops at that boundary.
   In continuous mode it skips previously decoded sequences and fails on a
   missing segment or a sequence rollback. A refresh at six seconds once
   returned the same master and a different rendition URL. A URL change
   alone says nothing about broadcast identity or the old link's expiry.
5. Check the first page of `GET web.kick.com/api/v1/channels/{id}/videos`
   for the same UUID. Report a missing entry, a listing with or without
   `recording_url`, or an unavailable listing separately from live status.

## Evidence and limitations

Times are UTC on January 1, 2027. The pinned tools were Rust 1.100.1,
reqwest 0.12.28 with Rustls, m3u8-rs 6.0.1, ffprobe 9.1, Firefox 162.0.2
and Python 3.14.11. The public live control was xqc and the offline
control was anythingelse.

| Time | Session and check | Observed result |
|---|---|---|
| 01:34–01:49 | Anonymous Python | The page failed first with HTTP 403. Channel and livestream lookups also returned 403. One page response identified Cloudflare error 1010. An unsigned DVR request returned 403. |
| 01:54 | Fresh headless Firefox | Web metadata and playback returned 200. The live control decoded 720p. The offline control had a null livestream, no observed playback request and zero frames. |
| 02:14 | Signed-in browser | One live master. 71 HD bodies from 16.54 to 153.80 seconds after capture start yielded 4,013 partial frames at 1080p60. All 71 bodies had trailing zero padding. |
| 02:19 | Native reader with the viewer's issued live link | The master was still accepted about five minutes after capture. Cookie-free media requests decoded 60 consecutive two-second 1080p60 segments. |
| 02:24–02:34 | Early guest experiment | Both channel lookups returned 200. The original probe imposed its own 720p ceiling despite the master offering 1080p60. That ceiling has been removed. The offline control retained a playback URL. |
| 02:35 | Temporary Firefox login | After the visible window closed the headless session could not confirm sign-in. A local control showed that session restore affects session cookies. The exact cause on Kick remains unknown. |
| 02:42–02:48 | Native viewer session | The first continuous run decoded 65 segments in 130 seconds of media. Checking the stop condition after each segment gave exactly 120 seconds on repeat. Both runs renewed both URLs at the same broadcast ID and decoded 1080p60 throughout. |
| 02:45–02:47 | Negative controls | The native viewer check stopped on a real guest page with a synthetic input. Anonymous Python still returned 403 on all four endpoints, including `/info`. |
| 03:09–03:11 | Native client without cookies | Both the default probe and `--verify-hd` selected 1080p60 before and after the 75-second refresh. Continuous verification passed for 120 seconds without a browser, trial or previously captured link. |

A browser playback POST on `web.kick.com/api/v1/stream/{id}/playback`
returned live, DVR and VOD fields. The issued live link matched the
browser's master request. In a capture containing both calls, `/info`
provided the same media host and path with a different query. The
native client could use the link it received directly. Resource Timing
sometimes omitted playback or CDN requests even while frames advanced.
The original yt-dlp discovery failure remains unexplained.

### Automatic quality changes in Kick's browser player

In a cache-disabled 129-second capture starting at 01:42:24, the viewer
accepted the trial and left quality selection automatic. One playback
POST and one live master succeeded. No VOD master appeared.

| Request time from capture start | Decoded height |
|---|---:|
| 8.02 s | 360 |
| 9.47–10.92 s | 720 |
| 11.60–70.71 s | 1080 |
| 71.65–90.88 s | 720 |
| 93.06–129.00 s | 480 |

The first downgrade followed the first 1080p request by 60.05 seconds
without a CDN error or replacement master. The viewer reported that the
offer depended on site state. The signed-out native test sustained 1080p60
beyond this transition. The cause of the later 480p change remains unknown.
The HAR contained zero padding in 30 of 31 HD bodies. Disabling the browser
cache still allows player buffering.

### Audio and earlier footage

The observed live master contained no separate HLS AUDIO declarations.
The samples had one muxed stereo 48 kHz AAC stream. The browser's VOD
samples at 360p, 720p and 1080p contained H.264, stereo AAC and timed ID3.
Across four overlapping 720p and 1080p VOD intervals, **169 of 169**
interior AAC packets at matching program times and presentation timestamps
had identical payloads. All six comparable 360p packets differed from
1080p. Different encodings can explain that difference. Separate mixes,
later VOD audio changes and live/VOD equivalence remain unverified.

In the 01:34:06 guest capture the live playlist held about 28 seconds.
At 51.1 seconds the browser requested the playback response's VOD master.
Its 1080p playlist had ENDLIST and 2,222 segments covering about 6 h 11 min.
It ended roughly ten seconds behind the request. The first requested
interval started about 70 seconds behind the request. Five 1080p and five
720p VOD segment requests returned 200, with four intervals requested at
both qualities. The viewer reported no manual rewind and a possible pause.
Request order cannot establish the displayed position.

The public video list later contained the broadcast without a recording URL.
The browser evidence establishes earlier material in this case. See
[live-to-VOD availability and matching](kick-vod.md) for the `#21` findings
on the single-video `recording_url` endpoint, VOD batching lag, discontinuities,
SCTE-35 midroll cues, `audio_only` deduplication, historical chat pagination,
and content-matching confidence and refusal criteria for
[#22](https://github.com/ladysharkyshark/Ephemera/issues/22).

## Authentication boundaries and reuse

- Kick's [developer Channels API](https://docs.kick.com/apis/channels)
  exposes live status by slug with an app or scoped user token. Its stream
  fields alone do not establish viewer HLS access. The [OAuth flow](https://docs.kick.com/getting-started/generating-tokens-oauth2-flow)
  uses client credentials for app tokens and a separate authorization
  grant with refresh tokens for user access. The probe uses the website
  endpoints with an optional viewer session. No developer application grant
  or OAuth refresh was exercised.
- [Curiosa's HTTP code](https://github.com/ladysharkyshark/curiosa/blob/e5193c9cd051b235fe63a042f8790fe49d04054b/crates/curiosa-core/src/http.rs)
  scopes cookies, handles rotations and redirects, redacts credentials
  and bounds reads. Its [Chromium](https://github.com/ladysharkyshark/curiosa/blob/e5193c9cd051b235fe63a042f8790fe49d04054b/crates/curiosa-core/src/chromium.rs)
  and [Firefox](https://github.com/ladysharkyshark/curiosa/blob/e5193c9cd051b235fe63a042f8790fe49d04054b/crates/curiosa-core/src/firefox.rs)
  profiles remain untested against Kick. A regular Rust client succeeded
  with an Ephemera user agent. Shared browser profiles and a full cookie
  jar would add complexity to this narrow check.
- Only the two HTTPS requests to `kick.com` carry the supplied cookie.
  The listing and media requests are cookie-free. Redirects are disabled.
  Media links must use HTTPS under `live-video.net`. Response sizes and
  timeouts are bounded. Errors omit URLs, credentials and response bodies.
  Signed links stay inside the daemon and never enter player arguments,
  fixtures, log output or recordings.
- [Workspace checks](../tests/check.sh) use synthetic responses, including
  HTTP 401 and 403, a session reverting to guest, new broadcast IDs and
  playlist gaps. The live checks demonstrated renewal before expiry.
  Natural token lifetimes, unattended sign-in renewal, subscriber-only
  access and recovery after a CDN rejection remain untested.
