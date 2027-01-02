use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::sync::Barrier;
use std::thread;

use ephemerad::recording::{
    AudioTrack, BroadcastId, Fragment, FragmentId, Interval, Journal, PlayableRange, Position,
    Quality, Recording, Recovery, Result, Source, SourceFragment, Video, recording_summary,
    source_snapshot,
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
            needs_preroll: false,
            first_pts: start * 90_000,
            first_dts: Some(start * 90_000 - 3000),
            ticks_per_second: 90_000,
        }),
        recovery: Recovery::Verified,
    }
}

fn save(journal: &mut Journal, start: i64, bytes: &[u8]) -> Result<()> {
    let interval = segment(start, start as u64 / 2);
    journal.save_source(
        interval.broadcast_us,
        SourceFragment::Video(interval.fragment.unwrap()),
        bytes,
    )
}

#[test]
fn terminated_source_writer_recovers_only_complete_bytes() -> Result<()> {
    let bytes = vec![0x47; 512 * 1024];
    if let Some(path) = std::env::var_os("EPHEMERA_TEST_WRITER") {
        let mut journal = Journal::open(path.as_ref(), &recording().broadcast)?;
        return save(&mut journal, 2, &bytes);
    }

    for finish in [None, Some("part"), Some("ts")] {
        let dir = tempdir()?;
        let mut journal = Journal::create(dir.path(), recording())?;
        journal.observe_window("video", None, "main", Some(0..6 * SECOND))?;
        save(&mut journal, 0, b"first")?;
        save(&mut journal, 4, b"last")?;
        drop(journal);

        // SIGXFSZ kills a real writer inside write_all, after its SQLite
        // intent but before rename. The limit exceeds all database writes.
        let child = Command::new("bash")
            .args([
                "-c",
                r#"ulimit -c 0 && ulimit -f 256 && exec "$@""#,
                "writer",
            ])
            .arg(std::env::current_exe()?)
            .args([
                "--exact",
                "terminated_source_writer_recovers_only_complete_bytes",
            ])
            .env("EPHEMERA_TEST_WRITER", dir.path())
            .output()?;
        assert!(child.status.signal().is_some(), "{child:?}");
        let final_path = dir.path().join("source/video-2000000.ts");
        let part = final_path.with_extension("part");
        assert!(!final_path.exists());
        assert_eq!(part.metadata()?.len(), 256 * 1024);
        let playable = source_snapshot(dir.path(), &recording().broadcast, None)?.unwrap();
        assert_eq!(playable.timeline.ranges().len(), 2);
        assert!(!playable.video.contains_key(&(2 * SECOND)));
        let mut journal = Journal::open(dir.path(), &recording().broadcast)?;
        assert!(journal.timeline().is_err());
        assert!(journal.capture_status().is_err());
        let db = rusqlite::Connection::open(dir.path().join("journal.sqlite3"))?;
        assert_eq!(
            db.query_row(
                "SELECT recovery FROM intervals WHERE start_us = 2000000",
                [],
                |row| row.get::<_, String>(0)
            )?,
            "pending"
        );
        drop(db);
        if let Some(ext) = finish {
            // Also replay interruptions after the full write and after rename.
            fs::write(&part, &bytes)?;
            if ext == "ts" {
                fs::rename(&part, &final_path)?;
            }
        }
        journal.reconcile_sources()?;
        assert!(!part.exists());
        if finish.is_none() {
            assert_eq!(
                journal.timeline()?.intervals()[1].recovery,
                Recovery::Corrupt
            );
            assert_eq!(journal.capture_status()?.video_gap_us, 2 * SECOND);
            assert_eq!(journal.timeline()?.ranges().len(), 2);
            assert!(!final_path.exists());
            save(&mut journal, 2, &bytes)?;
            assert_eq!(
                journal.timeline()?.intervals()[1].recovery,
                Recovery::Repaired
            );
        } else {
            assert_eq!(
                journal.timeline()?.intervals()[1].recovery,
                Recovery::Verified
            );
        }
        assert_eq!(journal.timeline()?.ranges()[0].broadcast_us, 0..6 * SECOND);
        assert_eq!(journal.capture_status()?.video_gap_us, 0);
        let playable = source_snapshot(dir.path(), &recording().broadcast, None)?.unwrap();
        assert_eq!(playable.timeline.ranges(), journal.timeline()?.ranges());
        assert_eq!(playable.video[&(2 * SECOND)].read(dir.path())?, bytes);
        assert_eq!(fs::read(final_path)?, bytes);
    }
    Ok(())
}

#[test]
fn missing_and_same_size_corrupt_sources_reopen_as_repairable_gaps() -> Result<()> {
    let dir = tempdir()?;
    let mut journal = Journal::create(dir.path(), recording())?;
    journal.observe_window("video", None, "main", Some(0..6 * SECOND))?;
    for start in [4, 0, 2] {
        save(&mut journal, start, b"good")?;
    }
    drop(journal);
    let sources = dir.path().join("source");
    fs::write(sources.join("video-0.ts"), b"oops")?;
    fs::remove_file(sources.join("video-4000000.ts"))?;
    fs::write(sources.join("unrelated.part"), b"keep")?;
    let mut journal = Journal::open(dir.path(), &recording().broadcast)?;
    journal.check_next_source()?;
    assert!(!journal.has_source("video", 4 * SECOND)?);
    assert!(journal.timeline().is_err());
    assert!(journal.capture_status().is_err());
    journal.reconcile_sources()?;
    let status = journal.capture_status()?;
    assert_eq!((status.video_gap_us, status.stored_bytes), (4 * SECOND, 4));
    let db = rusqlite::Connection::open(dir.path().join("journal.sqlite3"))?;
    let gaps = db
        .prepare(
            "SELECT start_us, end_us FROM source_gaps WHERE track = 'video' ORDER BY start_us",
        )?
        .query_map([], |row| Ok(row.get::<_, i64>(0)?..row.get::<_, i64>(1)?))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(gaps, [0..2 * SECOND, 4 * SECOND..6 * SECOND]);
    assert_eq!(
        journal.timeline()?.ranges()[0].broadcast_us,
        2 * SECOND..4 * SECOND
    );
    assert!(save(&mut journal, 0, b"other bytes").is_err());
    save(&mut journal, 0, b"good")?;
    save(&mut journal, 4, b"good")?;
    assert!(!db.prepare("SELECT 1 FROM source_gaps")?.exists([])?);
    let revision = journal.timeline()?.revision;
    drop(journal);
    let mut journal = Journal::open(dir.path(), &recording().broadcast)?;
    journal.reconcile_sources()?;
    assert_eq!(journal.timeline()?.revision, revision);
    assert_eq!(journal.capture_status()?.video_fragments, 3);
    assert_eq!(fs::read(sources.join("unrelated.part"))?, b"keep");
    Ok(())
}

#[test]
fn later_program_time_resolves_rounding_in_either_download_order() -> Result<()> {
    for order in [[0, 1], [1, 0]] {
        let dir = tempdir()?;
        let mut journal = Journal::create(dir.path(), recording())?;
        journal.observe_window("video", None, "main", Some(0..3_967_000))?;
        for i in order {
            let span = if i == 0 {
                0..1_967_333
            } else {
                1_967_000..3_967_000
            };
            let fragment = segment(i * 2, i as u64).fragment.unwrap();
            journal.save_source(span, SourceFragment::Video(fragment), b"video")?;
        }
        let timeline = journal.timeline()?;
        assert_eq!(timeline.intervals()[0].broadcast_us.end, 1_967_000);
        assert_eq!(timeline.intervals()[1].broadcast_us.start, 1_967_000);
        assert_eq!(timeline.ranges()[0].broadcast_us, 0..3_967_000);
        assert_eq!(journal.capture_status()?.video_gap_us, 0);
        assert!(save(&mut journal, 1, b"overlap").is_err());
        assert_eq!(journal.timeline()?.revision, timeline.revision);
    }
    Ok(())
}

#[test]
fn unowned_destination_and_staging_files_are_preserved() -> Result<()> {
    let dir = tempdir()?;
    let mut journal = Journal::create(dir.path(), recording())?;
    journal.observe_window("video", None, "main", Some(0..4 * SECOND))?;
    for (start, extension) in [(0, "part"), (2, "ts")] {
        let path = dir
            .path()
            .join(format!("source/video-{}.{}", start * SECOND, extension));
        fs::write(&path, b"existing data")?;
        assert!(save(&mut journal, start, b"new bytes").is_err());
        assert_eq!(fs::read(&path)?, b"existing data");
    }
    assert!(journal.timeline()?.intervals().is_empty());
    assert_eq!(journal.capture_status()?.stored_bytes, 0);
    Ok(())
}

#[test]
fn new_live_media_can_arrive_while_verifying_older_history() -> Result<()> {
    let dir = tempdir()?;
    let mut journal = Journal::create(dir.path(), recording())?;
    journal.observe_window("video", None, "main", Some(0..4 * SECOND))?;
    assert_eq!(
        journal.observe_quality(2160, 3840, 60_000)?,
        Quality::Source
    );
    save(&mut journal, 0, b"first")?;
    save(&mut journal, 2, b"second")?;
    drop(journal);
    let mut journal = Journal::open(dir.path(), &recording().broadcast)?;
    assert_eq!(
        journal.observe_quality(2160, 3840, 30_000)?,
        Quality::Degraded
    );
    assert_eq!(
        journal.observe_quality(1080, 1920, 120_000)?,
        Quality::Degraded
    );
    assert_eq!(
        journal.observe_quality(2160, 3840, 60_000)?,
        Quality::Source
    );
    journal.check_next_source()?;
    journal.observe_window("video", None, "main", Some(2 * SECOND..6 * SECOND))?;
    save(&mut journal, 4, b"new live data")?;
    assert!(journal.timeline().is_err());
    journal.check_next_source()?;
    assert_eq!(journal.capture_status()?.video_gap_us, 0);
    assert_eq!(journal.timeline()?.ranges()[0].broadcast_us, 0..6 * SECOND);
    Ok(())
}

#[test]
fn version_one_upgrades_only_after_matching_the_broadcast() -> Result<()> {
    let dir = tempdir()?;
    let db = rusqlite::Connection::open(dir.path().join("journal.sqlite3"))?;
    db.execute_batch(include_str!("../src/recording/schema.sql"))?;
    db.execute(
        "INSERT INTO recording VALUES(1,'kick','broadcast-1',100,200,NULL,7)",
        [],
    )?;
    let mut wrong = recording().broadcast;
    wrong.id = "another".into();
    assert!(Journal::open(dir.path(), &wrong).is_err());
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?,
        1
    );
    let mut journal = Journal::open(dir.path(), &recording().broadcast)?;
    assert_eq!(journal.recording().platform_start_utc_us, 100);
    assert_eq!(journal.timeline()?.revision, 7);
    assert_eq!(journal.capture_status()?.stored_bytes, 0);
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?,
        6
    );
    Ok(())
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
    db.pragma_update(None, "user_version", 7)?;
    assert!(Journal::open(dir.path(), &recording().broadcast).is_err());
    assert!(Journal::create(dir.path(), recording()).is_err());
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?,
        7
    );
    Ok(())
}

#[test]
fn playback_of_an_old_recording_is_read_only_until_writer_reconnects() -> Result<()> {
    let dir = tempdir()?;
    let identity = recording().broadcast;
    let path = dir.path().join("journal.sqlite3");
    let db = rusqlite::Connection::open(&path)?;
    db.execute_batch(include_str!("../src/recording/schema.sql"))?;
    db.execute_batch(include_str!("../src/recording/sources.sql"))?;
    db.execute_batch(include_str!("../src/recording/chat.sql"))?;
    db.execute(
        "INSERT INTO recording(singleton,platform,broadcast_id,platform_start_utc_us,capture_start_utc_us,revision)
         VALUES(1,'kick','broadcast-1',100,200,7)",
        [],
    )?;
    let metadata = serde_json::to_string(&segment(0, 0).fragment.unwrap())?;
    assert!(!metadata.contains("needs_preroll"));
    db.execute(
        "INSERT INTO intervals VALUES(0,2000000,'verified',?1)",
        [metadata],
    )?;
    db.execute(
        "INSERT INTO source_windows(track,role,unavailable) VALUES('video','main',0)",
        [],
    )?;
    db.execute(
        "INSERT INTO source_files VALUES('video',0,2000000,4,zeroblob(32),NULL,1)",
        [],
    )?;
    let original = fs::read(&path)?;
    let summary = recording_summary(dir.path(), &identity)?;
    assert_eq!(summary.channel, None);
    assert_eq!(summary.earliest_video_utc_us, Some(100));
    let snapshot = source_snapshot(dir.path(), &identity, None)?.unwrap();
    assert_eq!(snapshot.summary, summary);
    assert_eq!(snapshot.timeline.ranges()[0].broadcast_us, 0..2 * SECOND);
    assert_eq!(fs::read(&path)?, original);
    let writer = Journal::open(dir.path(), &identity)?;
    writer.observe_channel("example")?;
    let current = recording_summary(dir.path(), &identity)?;
    assert_eq!(current.channel.as_deref(), Some("example"));
    assert_eq!(current.revision, summary.revision);
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?,
        6
    );
    Ok(())
}

#[test]
fn storage_forecast_uses_verified_duration_and_counts_staging_bytes_separately() -> Result<()> {
    use ephemerad::recording::recording_usage;
    let root = tempdir()?;
    let identity = recording().broadcast;
    let mut journal = Journal::create(root.path(), recording())?;
    journal.observe_window("video", None, "main", Some(0..30 * SECOND))?;
    for start in (0..28).step_by(2) {
        save(&mut journal, start, &[0x47; 100])?;
    }
    assert_eq!(journal.capture_status()?.media_bytes_per_second, 0);
    save(&mut journal, 28, &[0x47; 100])?;
    assert_eq!(journal.capture_status()?.media_bytes_per_second, 50);
    drop(journal);
    let path = root.path().join("journal.sqlite3");
    let db = rusqlite::Connection::open(&path)?;
    db.execute("UPDATE source_files SET ready = 0 WHERE start_us = 0", [])?;
    let old = root.path().join("source/video-0.ts");
    let staging = old.with_extension("part");
    fs::rename(old, &staging)?;
    fs::write(staging, [0x47; 31])?;
    let (end, bytes) = recording_usage(root.path(), &identity)?;
    assert!(end.is_none());
    assert_eq!(bytes, path.metadata()?.len() + 14 * 100 + 31);
    Ok(())
}
