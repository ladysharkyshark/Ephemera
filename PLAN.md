# Ephemera · design and validation plan

**First usable release** — Subscribe to a Kick channel, start recording automatically, open the broadcast hours later on a Wayland desktop, rewind to the earliest captured point and watch with synchronized chat. Let the viewer choose a pitch-preserving catch-up rate anywhere from 1× to 2×, including 1.5×. Return to 1× near the live edge and remember the chosen rate for rewinding. Keep source fragments playable after a restart. Ship source playback before progressive encoding. Make its temporary storage cost visible.

See [the experiment guide](experiments/README.md) for the pinned Nix shell, commands and measured results.

**Decision pending** — Can an ordinary GStreamer playbin3 pipeline play a daemon-generated adaptive presentation across the encoded/source boundary with no visible or audible interruption? Test this before extending the player. The first release can proceed with source-only media while this is investigated.

## Components and ownership

- Rust Cargo workspace with daemon, Iced desktop client and shared HTTP types. Use Tokio, Axum, SQLite and FFmpeg subprocesses. Keep implementation details in modules until there is actual shared code. No plugin system or Python runtime dependency.
- Keep [curiosa-video](https://github.com/ladysharkyshark/curiosa/tree/e5193c9cd051b235fe63a042f8790fe49d04054b/crates/curiosa-video) independent inside Curiosa. Pin by Git revision. Reuse the renderer, Wayland surfaces, controls and test infrastructure. Extract reusable HTTP profiles and cookie handling inside Curiosa as needed. Preserve the option to publish crates later.
- Only the daemon talks to platforms. It owns logins, token refresh, channel monitoring, media selection, acquisition, retries, chat and emote retrieval. Keep credentials and signed URLs out of playback manifests, logs and archives. Native Rust acquisition using existing Curiosa HTTP patterns. No yt-dlp runtime.
- Single user. HTTP for control, playback and timestamped chat queries, SSE for updates. No shared paths or account system. Default to loopback. Expose the unauthenticated service only through a trusted network or protected proxy.
- Cargo builds and Nix flake for development. Eventually build a Nix OCI image, Wayland Flatpak with tested GStreamer plugins, and signed native Android APK via GitHub releases. No runtime Nix dependency. Remote encoding workers are a later option.

## Recording and time

1. Track broadcasts by platform and broadcast ID. Reconnect on interruptions to the same broadcast. Start a new recording for a new broadcast. Capture live immediately, then backfill earlier material where available. Keep platform start, earliest video, earliest chat and local capture time separate.
2. Select the highest available video resolution on initial discovery and every refresh, then prefer the highest frame rate at that resolution. Apply the same rule with or without a viewer session. Preserve source resolution and frame rate. Collect every distinct accessible audio rendition with its language, role and source. Distinguish alternate mixes from duplicated audio in quality variants. A streamer's separate VOD mix may only appear later. Preserve live sound and add an aligned alternate when possible. Document unavailable or incompatible tracks.
3. Record original timestamps, rendition, discontinuities, source identity, integrity and repair status per interval. Align chat via platform time, media timestamps and measured latency. Use a piecewise mapping to playable time. Skip irrecoverable missing video, mark the jump and retain original chat timestamps. Never dump gap messages into the next frame. Preserve deleted messages with deletion events and offer hide or grey-out.
4. Download out of order, commit chronologically. Hold the archive at unresolved gaps or quality fallbacks while attempting VOD repair. Match content and timing before replacement. Bound the wait by time and disk headroom. Preserve and mark degraded footage if repair fails. Don't silently replace live audio with a muted VOD. Decide track layout before committing the MKV header. Late new tracks may require a companion file if no safe in-place addition is possible.
5. Use stable broadcast-relative identifiers when history arrives. On seek, resolve media and chat from the same timeline revision. Chat follows presented video time during pause, catch-up, jumps and speed changes.

## Playback and fragment lifetime

Serve session-specific manifests and immutable media URLs. For the prototype use fragmented MP4 for both codecs. For real recordings read committed clusters or source fragments and repackage on demand in memory. Start from valid random access points, include initialization data and preserve sample timing. Measure CPU and memory before adding caching. Never require serving a growing MKV directly as a seekable HTTP file.

A session pins the published representation for its current read window. Keep enough lookahead for prefetch and enough overlap for retries. Publish a stable transition point before the client requests it. Refresh pins as playback advances. A seek may start a new presentation at a newer archive revision. Avoid advertising disposable source URLs indefinitely. Test how each client refreshes historical references when seeking back.

Use in-process leases for future segment requests and ordinary open descriptors for active responses. Coordinate opening and retirement under the same ownership rules. Unlink only after durable replacement and release of all URL leases. Linux keeps opened inodes alive until the last descriptor closes. A future HTTP request cannot reopen an unlinked path. Count these outstanding bytes against free space. Expire abandoned sessions, release paused windows after a grace period and re-resolve at resume. No process per viewer or stream is needed for this.

## Archive writer and recovery

- Download original fragments once. Benchmark roughly two-minute encode jobs aligned to random access points. Compare CPU SVT-AV1 with x265 on actual footage and optionally hardware alternatives. Copy compatible audio by default. Measure daily throughput and backlog across two or three subscriptions.
- Pipe FFmpeg stdout to one archive writer. Validate codec private data and track layout. Normalize timestamps, preserve decode order, check independent starts, and avoid duplicate or missing audio samples at cuts. Write bounded clusters to a single Segment. Never concatenate complete MKVs. Store committed byte offsets, keyframe locations and source ranges in the working journal.
- Order operations carefully. Flush archive bytes, commit and sync the recovery record, then retire eligible sources. On restart validate the last checkpoint, truncate only the uncommitted tail, retry from source and prioritize reconnecting live capture. Fault-test each boundary including disk-full writes and interrupted finalization.
- Reserve front space for SeekHead and fixed-size fields. Append Cues, Chapters, Tags and Attachments at the tail, patch pointers and duration, then validate and atomically publish. Journal header mutations separately. Check offsets and count actual bytes written. A normal finish must never copy the video payload.
- [Lewdex tagpatch](https://github.com/ladysharkyshark/lewdex/blob/2f2b94c5c62fd8150ca1e2bd857af3c2c26e611c/crates/tagpatch/src/mkv/mod.rs) can scan EBML, inspect attachments and plan metadata edits. Test its readers against our files. Only apply verified in-place patches that leave clusters untouched. Its ordinary plan can move clusters and writing a complete copy defeats the wear goal. It doesn't mux packets or construct the recording timeline.
- Final artifact is one standard MKV with ordinary tags, chapters, cover, versioned metadata.json, chat.jsonl.zst and emotes.zip. Store only referenced assets, deduplicated by content hash, with an index mapping message asset IDs to original bytes, MIME type, dimensions and animation variants. Use ZIP store mode for compressed images. Read entries on demand with bounded sizes. An opaque MKV attachment can contain another MKV, but players needn't expose its tracks. An atlas would complicate unrelated animation timings and transparency.
- Rebuild library and chat indexes from finished files. Preserve durable personal state in editable config or sidecars and keep active recording state recoverable from files and journal. Verify by removing disposable indexes and scanning a relocated archive.

## Space and retention

Start with a configurable 500 GB completed-library cap plus a separately configurable minimum free space per filesystem. Include active backlog, leases and pending uploads in forecasts. At three simultaneous 8 Mbit/s sources, one hour of incoming video alone needs 10.8 GB. Reserve headroom before a new broadcast and keep monitoring while recording.

Expire eligible completed recordings by configured age and order. Support delete, verified upload then delete, and notification. Automate uploading later. Do not assume a hosting service preserves MKV attachments or the original file. Make the distinction between video-only publishing and full archival backup explicit. Never delete on a failed upload. Protect pinned, active and in-use recordings. When authorized, reclaim eligible archives early to favor new broadcasts. If policy leaves no candidates, warn immediately and report any missed intervals. Never promise uninterrupted capture on a full disk.

## Validation sequence and decision rule

1. **Transport screen in cloud.** Serve identical independent fMP4 fragments over loopback. DASH uses separate Periods. HLS uses EXT-X-DISCONTINUITY and a fresh EXT-X-MAP. Test both codec orders, same-codec controls, 1× and 1.5×. Check frame identities, wall-clock cadence and errors. See the accompanying probe and results.
2. **Realistic server presentation.** Add continuous timestamped audio and multiple tracks, B-frames, 1080p60 and real MKV-to-source repackaging. Grow the presentation, add backfill, seek across the boundary, pause through retirement, retry old URLs, refresh manifests and end the broadcast. Test a long DVR window, a moving encode frontier and reaching live at 1.5×. Validate GStreamer seekability and actual applied speed. Recheck HLS with continuous decode timestamps and the target runtime before ruling it out.
3. **Client acceptance.** Use the pinned Curiosa crate and intended Flatpak plugins, then the Framework under real Wayland. Repeat 20 transitions per rate with audio, under normal network conditions and concurrent encoding. Record decoded frame IDs, sink running times, rendered output, audio sample continuity, latency, chat offsets and resource use. Require no missing/repeated transition frames, stalls, audio gaps or boundary-induced buffering. Compare with same-codec controls. Flag gaps over 1.5 frame intervals for investigation. Validate the desktop separately for software AV1 decoding. If both protocols pass, choose the simpler reliable server implementation. If neither passes, test GStreamer preloading before changing the pipeline.
4. **Independent cloud checks.** Test archive recovery, attachment extraction and rebuild, disk writes and artificial storage pressure. Use authorized Kick sessions for live acquisition, chat, VOD availability and repair checks. Keep real login material local to the daemon.

## Delivery order

Kick source DVR and synchronized chat first. Then progressive archival with the validated transition path, repair, storage automation and portable metadata. Next YouTube, then Twitch. Later consider native Android, verified offloading, remote encoding and optional watch-state sync. Chat participation, analytics, and a plugin system are outside the initial scope.

## Reproducing the first screen

Run `python3 playback-probe.py` on Linux with FFmpeg (libx264 and libaom), Python GI and GStreamer bindings, playbin3, soup HTTP, adaptive demuxers and H.264/AV1 decoders. This disposable measurement script is separate from the Rust application and deployment. It generates temporary media, starts a loopback HTTP server, and removes the fixtures on exit. No account or GPU is needed. Use software decoders for comparable results.

Read each output row as two codec letters (a = AV1, h = H.264), manifest type, requested rate, luma marker deviations, first-to-last frame span in seconds, completion status, frame count, boundary gap and largest gap in milliseconds. A four-second 25 fps fixture should produce 100 frames and a 3.96 s span at 1× or 2.64 s at 1.5×. The 1.5× case issues a flushing accurate seek at zero after preroll. The handoff callback measures a synchronized fakesink, not physical presentation.

The marker increases by two luma levels each frame with tolerance ±3 for lossy decoding. This catches large order errors but cannot rule out a one-frame swap. The initial default x264 encode produced marker deviations even for the control. The saved probe uses CRF 8 to reduce that artifact. For acceptance use robust machine-readable frame IDs and compare against independently decoded references.

### Initial result — advance DASH to the growing playback test

See [raw measurements](playback-results.txt) and [probe](playback-probe.py). Debian 13, GStreamer 1.26.2, FFmpeg 7.1.5, software decode, static 320×180 video without audio. All eight DASH cases delivered 100 frames with zero marker deviations. Both mixed-codec directions crossed at 40 ms (1×) and 27 ms (1.5×). Largest mixed-case intervals elsewhere reached 56 ms. This is promising, not proof of glitch-free playback.

Both mixed-codec HLS directions failed. Even same-codec HLS delivered four seconds in about two at 1× and no frames after the rate seek. Investigate the timestamp reset and playlist handling before attributing that to codec switching. The comparison is specific to these fixtures and this GStreamer runtime.

### Growing DASH and archive append

The [catch-up probe](experiments/README.md#catch-up-and-container-conversion) now plays a synthetic AV1 MKV prefix and H.264 transport stream tail with AAC through DASH on GStreamer 1.26.2 and 1.28.9. It rewinds, crosses the codec switch, changes from 1.5× to 1× near live and reaches EOS with all 720 frames. The working configuration uses constant segment durations and updates the live period duration explicitly. The timeline alternative still ends early. This workaround needs interoperability checks and the measured callback gaps preclude a smoothness claim.

The Rust append experiment recovered an interrupted AV1 and AAC recording with all decoded audio samples matching the AAC reference. Next connect the writer to on-demand fragment delivery and test actual Wayland output. Keep arbitrary segment lengths, multiple audio tracks and interrupted header patching open.
