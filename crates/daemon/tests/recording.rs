use std::sync::Barrier;
use std::thread;

use ephemerad::recording::{
    AudioTrack, BroadcastId, Fragment, FragmentId, Interval, Journal, PlayableRange, Position,
    Quality, Recording, Recovery, Result, Source, Video,
};
use tempfile::tempdir;

const SECOND: i64 = 1_000_000;
const START: i64 = 1_800_000_000_123_456;

fn recording() -> Recording {
    Recording {
        broadcast: BroadcastId {
            platform: "kick".into(),
            id: "broadcast-1".into(),
        },
        platform_start_utc_us: START,
        capture_start_utc_us: START + 10 * SECOND,
    }
}

fn segment(start: i64, sequence: u64) -> Interval {
    let source = Source::Live("stream-1".into());
    Interval {
        broadcast_us: start * SECOND..(start + 2) * SECOND,
        fragment: Some(Fragment {
            id: FragmentId {
                source: source.clone(),
                rendition: "source".into(),
                discontinuity: 0,
                sequence,
            },
            video: Video {
                codec: "h264".into(),
                width: 1920,
                height: 1080,
                fps_num: 60_000,
                fps_den: 1001,
            },
            audio: vec![AudioTrack {
                source,
                id: "stereo".into(),
                language: Some("en-US".into()),
                role: "main".into(),
                codec: "aac".into(),
                channels: 2,
                sample_rate: 48_000,
            }],
            quality: Quality::Source,
            first_pts: start * 90_000,
            first_dts: Some(start * 90_000 - 3000),
            ticks_per_second: 90_000,
        }),
        recovery: Recovery::Verified,
    }
}

#[test]
fn reopened_journal_preserves_metadata_and_rejects_conflicting_history() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("recording");
    let mut original = segment(0, u64::MAX);
    let fragment = original.fragment.as_mut().unwrap();
    fragment.audio.push(AudioTrack {
        source: Source::Vod("vod-1".into()),
        role: "alternate".into(),
        language: None,
        ..fragment.audio[0].clone()
    });
    let mut journal = Journal::create(&path, recording())?;
    assert!(journal.insert(&original)?);
    assert!(!journal.insert(&original)?);
    drop(journal);

    assert!(path.join("journal.sqlite3").is_file());
    assert!(Journal::create(&path, recording()).is_err());
    let mut other = recording().broadcast;
    other.id = "broadcast-2".into();
    assert!(Journal::open(&path, &other).is_err());
    let mut journal = Journal::open(&path, &recording().broadcast)?;
    assert!(!journal.insert(&original)?);
    let mut different = original.clone();
    different.fragment.as_mut().unwrap().first_pts += 1;
    assert!(journal.insert(&different).is_err());
    assert!(journal.insert(&segment(2, u64::MAX)).is_err());
    assert!(journal.insert(&segment(1, 1)).is_err());
    let snapshot = journal.timeline()?;
    assert_eq!(snapshot.recording, recording());
    assert_eq!(snapshot.revision, 1);
    assert_eq!(snapshot.intervals(), &[original]);
    Ok(())
}

#[test]
fn concurrent_deliveries_publish_one_fragment_and_one_revision() -> Result<()> {
    let dir = tempdir()?;
    let mut live = Journal::create(dir.path(), recording())?;
    let mut history = Journal::open(dir.path(), &recording().broadcast)?;
    let entry = segment(10, 5);
    let ready = Barrier::new(2);
    let (first, second) = thread::scope(|workers| {
        let backfill = workers.spawn(|| {
            ready.wait();
            history.insert(&entry)
        });
        ready.wait();
        (live.insert(&entry), backfill.join().unwrap())
    });
    assert_ne!(first?, second?);
    let view = live.timeline()?;
    assert_eq!(view.revision, 1);
    assert_eq!(view.intervals(), &[entry]);
    Ok(())
}

#[test]
fn late_video_and_chat_preserve_the_saved_content_across_restarts() -> Result<()> {
    let dir = tempdir()?;
    let mut journal = Journal::create(dir.path(), recording())?;
    journal.observe_chat(START + 11 * SECOND)?;
    let empty = journal.timeline()?;
    assert_eq!(empty.earliest_media_utc_us(), None);
    assert_eq!(empty.position_at(0), None);
    assert_eq!(empty.playback_at_utc(START + 11 * SECOND), None);

    journal.insert(&segment(12, 6))?;
    journal.insert(&segment(10, 5))?;
    let live = journal.timeline()?;
    let saved = live.position_at(3 * SECOND).unwrap();
    assert_eq!(saved.offset_us, 13 * SECOND);
    let personal_state = serde_json::to_string(&saved)?;
    assert_eq!(live.earliest_media_utc_us(), Some(START + 10 * SECOND));
    assert_eq!(live.earliest_chat_utc_us, Some(START + 11 * SECOND));
    assert_eq!(live.playback_at_utc(START), None);
    assert_eq!(live.playback_at_utc(START + 11 * SECOND), Some(SECOND));
    drop(journal);

    let mut journal = Journal::open(dir.path(), &recording().broadcast)?;
    journal.insert(&segment(6, 3))?;
    let partial = journal.timeline()?;
    assert_eq!(partial.resume(&saved), Some(7 * SECOND));
    assert_eq!(partial.position_at(2 * SECOND), None);
    assert_eq!(partial.playback_at_utc(START + 9 * SECOND), None);
    journal.insert(&segment(8, 4))?;
    journal.observe_chat(START + 7 * SECOND)?;
    journal.observe_chat(START + 9 * SECOND)?;
    drop(journal);

    let mut journal = Journal::open(dir.path(), &recording().broadcast)?;
    let history = journal.timeline()?;
    let restored: Position = serde_json::from_str(&personal_state)?;
    assert_eq!(history.revision, live.revision + 3);
    assert_eq!(history.earliest_media_utc_us(), Some(START + 6 * SECOND));
    assert_eq!(history.earliest_chat_utc_us, Some(START + 7 * SECOND));
    assert_eq!(
        history.playback_at_utc(history.earliest_chat_utc_us.unwrap()),
        Some(SECOND)
    );
    assert_eq!(
        history.playback_at_utc(history.recording.capture_start_utc_us),
        Some(4 * SECOND)
    );
    assert_eq!(history.resume(&restored), Some(7 * SECOND));
    assert_eq!(history.position_at(7 * SECOND), Some(saved.clone()));
    assert_eq!(live.resume(&saved), Some(3 * SECOND));
    assert_eq!(
        history.ranges(),
        &[PlayableRange {
            broadcast_us: 6 * SECOND..14 * SECOND,
            playback_us: 0..8 * SECOND,
            skipped_before_us: 0,
        }]
    );
    let mut unrelated = saved;
    unrelated.broadcast.platform = "another".into();
    assert_eq!(history.resume(&unrelated), None);
    Ok(())
}

#[test]
fn timestamp_and_sequence_resets_keep_distinct_broadcast_coordinates() -> Result<()> {
    let dir = tempdir()?;
    let mut journal = Journal::create(dir.path(), recording())?;
    let first = segment(0, 0);
    let mut reset = segment(2, 0);
    let fragment = reset.fragment.as_mut().unwrap();
    fragment.id.discontinuity = 1;
    fragment.first_pts = 0;
    fragment.first_dts = None;
    journal.insert(&reset)?;
    journal.insert(&first)?;
    let view = journal.timeline()?;
    let [before, after] = view.intervals() else {
        panic!("expected both fragments")
    };
    assert_eq!(before.broadcast_at_pts(45_000), Some(SECOND / 2));
    assert_eq!(
        after.broadcast_at_pts(45_000),
        Some(2 * SECOND + SECOND / 2)
    );
    assert_eq!(after.broadcast_at_pts(-1), None);
    assert_eq!(after.broadcast_at_pts(180_000), None);
    assert_eq!(after.broadcast_at_pts(1), Some(2 * SECOND + 11));
    assert_eq!(view.ranges().len(), 2);
    assert_eq!(view.ranges()[1].skipped_before_us, 0);
    assert_eq!(view.position_at(2 * SECOND).unwrap().offset_us, 2 * SECOND);
    assert_eq!(view.playback_at_utc(START), Some(0));
    assert_eq!(view.playback_at_utc(START + 4 * SECOND), None);
    Ok(())
}

#[test]
fn switching_rendition_or_source_can_reuse_a_sequence_without_skipping_time() -> Result<()> {
    let dir = tempdir()?;
    let mut journal = Journal::create(dir.path(), recording())?;
    let mut backfill = segment(0, 0);
    backfill.fragment.as_mut().unwrap().id.source = Source::Vod("stream-1".into());
    let mut next = segment(4, 0);
    let fragment = next.fragment.as_mut().unwrap();
    fragment.id.rendition = "uhd".into();
    fragment.video.width = 3840;
    fragment.video.height = 2160;
    journal.insert(&segment(2, 0))?;
    journal.insert(&next)?;
    journal.insert(&backfill)?;
    let view = journal.timeline()?;
    assert_eq!(view.ranges().len(), 3);
    for range in view.ranges() {
        assert_eq!(range.broadcast_us, range.playback_us);
        assert_eq!(range.skipped_before_us, 0);
    }
    assert_eq!(view.intervals()[2], next);
    Ok(())
}

#[test]
fn only_permanent_gaps_skip_time_and_their_chat_never_moves_to_the_next_frame() -> Result<()> {
    let dir = tempdir()?;
    let mut journal = Journal::create(dir.path(), recording())?;
    let mut missing = segment(12, 6);
    missing.recovery = Recovery::Pending;
    let id = &missing.fragment.as_ref().unwrap().id;
    journal.insert(&segment(10, 5))?;
    journal.insert(&missing)?;
    journal.insert(&segment(16, 8))?;
    journal.observe_chat(START + 13 * SECOND)?;
    let waiting = journal.timeline()?;
    assert_eq!(waiting.playback_at_broadcast(12 * SECOND), None);
    assert_eq!(waiting.position_at(2 * SECOND), None);
    let saved = waiting.position_at(6 * SECOND).unwrap();
    assert_eq!(saved.offset_us, 16 * SECOND);

    journal.set_recovery(id, Recovery::Pending, Recovery::Irrecoverable)?;
    assert_eq!(journal.timeline()?.resume(&saved), Some(4 * SECOND));
    for start in [8, 14, 18] {
        let loss = Interval {
            broadcast_us: start * SECOND..(start + 2) * SECOND,
            fragment: None,
            recovery: Recovery::Irrecoverable,
        };
        assert!(journal.insert(&loss)?);
        assert!(!journal.insert(&loss)?);
    }
    drop(journal);
    let mut journal = Journal::open(dir.path(), &recording().broadcast)?;
    let view = journal.timeline()?;
    assert_eq!(view.earliest_media_utc_us(), Some(START + 10 * SECOND));
    assert_eq!(view.earliest_chat_utc_us, Some(START + 13 * SECOND));
    assert_eq!(view.intervals()[2].fragment, missing.fragment);
    assert_eq!(view.intervals()[2].recovery, Recovery::Irrecoverable);
    assert_eq!(
        view.ranges(),
        &[
            PlayableRange {
                broadcast_us: 10 * SECOND..12 * SECOND,
                playback_us: 0..2 * SECOND,
                skipped_before_us: 0,
            },
            PlayableRange {
                broadcast_us: 16 * SECOND..18 * SECOND,
                playback_us: 2 * SECOND..4 * SECOND,
                skipped_before_us: 4 * SECOND,
            },
        ]
    );
    for time in [12 * SECOND, 13 * SECOND, 16 * SECOND - 1] {
        assert_eq!(view.playback_at_utc(START + time), None);
    }
    assert_eq!(
        view.position_at(2 * SECOND - 1).unwrap().offset_us,
        12 * SECOND - 1
    );
    assert_eq!(view.playback_at_utc(START + 16 * SECOND), Some(2 * SECOND));
    assert_eq!(view.resume(&saved), Some(2 * SECOND));
    assert_eq!(view.position_at(2 * SECOND), Some(saved));
    assert_eq!(view.position_at(4 * SECOND), None);
    Ok(())
}

#[test]
fn recovery_and_quality_are_independent_and_retries_cannot_undo_a_repair() -> Result<()> {
    use Recovery::*;
    let dir = tempdir()?;
    let mut journal = Journal::create(dir.path(), recording())?;
    let mut retry = Journal::open(dir.path(), &recording().broadcast)?;
    let mut entry = segment(0, u64::MAX);
    entry.recovery = Pending;
    let fragment = entry.fragment.as_mut().unwrap();
    fragment.quality = Quality::Degraded;
    let id = fragment.id.clone();
    journal.insert(&entry)?;
    assert!(journal.timeline()?.ranges().is_empty());
    journal.set_recovery(&id, Pending, Verified)?;
    let saved = journal.timeline()?.position_at(SECOND).unwrap();
    journal.set_recovery(&id, Verified, Corrupt)?;
    assert_eq!(journal.timeline()?.resume(&saved), None);
    journal.set_recovery(&id, Corrupt, Repaired)?;
    assert!(retry.set_recovery(&id, Corrupt, Irrecoverable).is_err());
    assert!(retry.set_recovery(&id, Repaired, Pending).is_err());
    assert!(!retry.insert(&entry)?);
    let now = retry.timeline()?;
    assert_eq!(now.revision, 4);
    assert_eq!(now.resume(&saved), Some(SECOND));
    assert_eq!(now.intervals()[0].recovery, Repaired);
    assert_eq!(now.intervals()[0].fragment, entry.fragment);
    Ok(())
}

#[test]
fn invalid_inputs_leave_the_journal_unchanged() -> Result<()> {
    let dir = tempdir()?;
    let mut journal = Journal::create(dir.path(), recording())?;
    let mut bad = segment(0, 0);
    for span in [-1..1, 0..0, 0..i64::MAX] {
        bad.broadcast_us = span;
        assert!(journal.insert(&bad).is_err());
    }
    bad.broadcast_us = 0..SECOND;
    bad.fragment = None;
    assert!(journal.insert(&bad).is_err());
    let mut bad = segment(0, 0);
    bad.fragment.as_mut().unwrap().ticks_per_second = 0;
    assert_eq!(bad.broadcast_at_pts(0), None);
    assert!(journal.insert(&bad).is_err());
    let mut bad = segment(0, 0);
    let tracks = &mut bad.fragment.as_mut().unwrap().audio;
    tracks.push(tracks[0].clone());
    assert!(journal.insert(&bad).is_err());
    let mut bad = segment(0, 0);
    bad.fragment.as_mut().unwrap().id.source = Source::Live("https://example.org/?secret".into());
    assert!(
        !journal
            .insert(&bad)
            .unwrap_err()
            .to_string()
            .contains("secret")
    );
    assert_eq!(journal.timeline()?.revision, 0);
    Ok(())
}

#[test]
fn missing_and_incompatible_journals_are_never_silently_initialized() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("journal.sqlite3");
    assert!(Journal::open(dir.path(), &recording().broadcast).is_err());
    assert!(!path.exists());
    let db = rusqlite::Connection::open(path)?;
    db.execute_batch("CREATE TABLE other (id INTEGER PRIMARY KEY)")?;
    assert!(Journal::create(dir.path(), recording()).is_err());
    db.pragma_update(None, "user_version", 2)?;
    assert!(Journal::open(dir.path(), &recording().broadcast).is_err());
    assert!(Journal::create(dir.path(), recording()).is_err());
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?,
        2
    );
    Ok(())
}
