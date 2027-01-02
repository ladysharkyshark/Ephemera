use std::{
    fs::{self, File},
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    sync::{
        Arc, Barrier,
        atomic::{AtomicU64, Ordering},
    },
};

use ephemera_api::{
    SubscriptionError,
    storage::{Protection, Retention},
};
use ephemerad::recording::{BroadcastId, Journal, Recording, finish_recording};
use jiff::Timestamp;
use tempfile::tempdir;

use super::{Policy, Storage, recording};

const FLOOR: u64 = 5_000_000_000;
const STREAM: u64 = 3_600_000_000;

fn archive(
    root: &Path,
    policy: Policy,
    free: impl Fn() -> u64 + Send + Sync + 'static,
) -> Arc<Storage> {
    let mut storage = Storage::new(root.into(), policy).unwrap();
    Arc::get_mut(&mut storage).unwrap().free = Some(Box::new(free));
    storage
}

fn saved(root: &Path, id: &str, completed: Option<i64>) -> PathBuf {
    let path = root.join("kick").join(id);
    let broadcast = BroadcastId {
        platform: "kick".into(),
        id: id.into(),
    };
    let journal = Journal::create(
        &path,
        Recording {
            broadcast: broadcast.clone(),
            platform_start_utc_us: 0,
            capture_start_utc_us: 1,
        },
    )
    .unwrap();
    journal.observe_channel("example").unwrap();
    drop(journal);
    if let Some(end) = completed {
        finish_recording(&path, &broadcast, end).unwrap();
    }
    path
}

#[test]
fn storage_defaults_forecast_three_streams_and_serialize_racing_admissions() {
    let root = tempdir().unwrap();
    let storage = archive(root.path(), Policy::default(), || FLOOR + 3 * STREAM);
    let first = storage.admit("a", "first").unwrap();
    let _second = storage.admit("b", "second").unwrap();
    let gate = Barrier::new(2);
    let claims = std::thread::scope(|scope| {
        let handles = ["third", "fourth"].map(|id| {
            scope.spawn(|| {
                gate.wait();
                storage.admit(id, id)
            })
        });
        handles.map(|h| h.join().unwrap())
    });
    assert_eq!(claims.iter().filter(|claim| claim.is_ok()).count(), 1);
    assert!(
        claims
            .iter()
            .any(|claim| matches!(claim, Err(SubscriptionError::Space)))
    );
    let report = storage.status().unwrap();
    assert_eq!(report.completed_target_bytes, 500_000_000_000);
    let volume = &report.filesystems[0];
    assert_eq!(volume.minimum_free_bytes, FLOOR);
    assert_eq!(volume.forecast_bytes, 10_800_000_000);
    assert_eq!(volume.shortfall(), 0);
    assert_eq!(report.interruptions.len(), 1);
    assert!(report.interruptions[0].end_utc_us.is_none());
    first.measured_rate(1_500_000);
    assert_eq!(
        storage.status().unwrap().filesystems[0].shortfall(),
        1_800_000_000
    );
    drop(claims);
    assert_eq!(
        storage.status().unwrap().filesystems[0].forecast_bytes,
        9_000_000_000
    );
}

#[test]
fn active_writes_share_the_floor_and_report_real_enospc() {
    let root = tempdir().unwrap();
    let available = Arc::new(AtomicU64::new(FLOOR + 2 * STREAM));
    let free = available.clone();
    let storage = archive(root.path(), Policy::default(), move || {
        free.load(Ordering::Relaxed)
    });
    let a = storage.admit("a", "a").unwrap();
    let b = storage.admit("b", "b").unwrap();
    available.store(FLOOR + 1_000_000, Ordering::Relaxed);
    let write = a.writing(600_000).unwrap();
    assert!(matches!(b.writing(600_000), Err(SubscriptionError::Space)));
    assert!(storage.status().unwrap().filesystems[0].writing_bytes >= 600_000);
    drop(write);
    assert!(b.writing(600_000).is_ok());
    b.resumed();
    let error = std::io::Error::from(rustix::io::Errno::NOSPC);
    assert_eq!(a.error(&error), SubscriptionError::Space);
    assert_eq!(a.error(&error), SubscriptionError::Space);
    let report = storage.status().unwrap();
    assert_eq!(report.filesystems[0].writing_bytes, 0);
    assert_eq!(report.interruptions.len(), 2);
    assert!(report.interruptions[0].end_utc_us.is_some());
    assert!(report.interruptions[1].end_utc_us.is_none());
    assert!(report.warning.unwrap().contains("interrupted"));
}

#[test]
fn full_disk_reclaims_only_the_oldest_authorized_whole_recording() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let pinned = saved(root, "pin", Some(5));
    let playing = saved(root, "watch", Some(6));
    let busy = saved(root, "busy", Some(7));
    let unfinished = saved(root, "unfinished", None);
    let first = saved(root, "old", Some(8));
    let next = saved(root, "new", Some(9));
    let writer = File::open(&busy).unwrap();
    writer.try_lock().unwrap();
    let _session = recording(root, "watch").unwrap();
    let sentinel = first.clone();
    let storage = archive(
        root,
        Policy {
            retention: Retention::DeleteOldest,
            pinned: ["pin".into()].into(),
            ..Policy::default()
        },
        move || if sentinel.exists() { 0 } else { FLOOR + STREAM },
    );
    let status = storage.status().unwrap();
    assert!(first.exists(), "inspection must never reclaim");
    assert!(status.active_bytes > 0 && status.backlog_bytes > 0 && status.in_use_bytes > 0);
    let reason = |id| {
        status
            .recordings
            .iter()
            .find(|r| r.broadcast_id == id)
            .unwrap()
            .protection
    };
    assert_eq!(reason("pin"), Some(Protection::Pinned));
    assert_eq!(reason("watch"), Some(Protection::InUse));
    assert_eq!(reason("busy"), Some(Protection::Active));
    assert_eq!(reason("unfinished"), Some(Protection::Unfinished));
    let _live = storage.admit("incoming", "fresh").unwrap();
    assert!(!first.exists());
    for path in [pinned, playing, busy, unfinished, next] {
        assert!(path.join("journal.sqlite3").is_file());
    }
    assert_eq!(storage.status().unwrap().filesystems[0].shortfall(), 0);
}

#[test]
fn expiry_is_separate_from_pressure_and_early_deletion_is_opt_in() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let old = saved(root, "old", Some(2));
    let young = saved(root, "young", Some(Timestamp::now().as_microsecond()));
    let policy = |retention| Policy {
        completed_target_bytes: 0,
        expire_after_days: Some(1),
        retention,
        ..Policy::default()
    };
    let notify = archive(root, policy(Retention::Notify), || u64::MAX);
    notify.maintain().unwrap();
    assert!(old.exists() && young.exists());
    assert!(
        notify
            .status()
            .unwrap()
            .warning
            .unwrap()
            .contains("deletion is off")
    );
    let expiry = archive(root, policy(Retention::DeleteExpired), || u64::MAX);
    expiry.maintain().unwrap();
    assert!(!old.exists() && young.exists());
    assert_eq!(expiry.status().unwrap().filesystems[0].shortfall(), 0);
    let early = archive(root, policy(Retention::DeleteOldest), || u64::MAX);
    early.maintain().unwrap();
    assert!(!young.exists());
}

#[test]
fn retained_blocks_do_not_count_as_free_and_repeated_live_ids_are_safe() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let returning = saved(root, "returning", Some(2));
    let old = saved(root, "old", Some(3));
    let later = saved(root, "later", Some(4));
    let storage = archive(
        root,
        Policy {
            retention: Retention::DeleteOldest,
            ..Policy::default()
        },
        || 0,
    );
    assert!(matches!(
        storage.admit("channel", "returning"),
        Err(SubscriptionError::Space)
    ));
    assert!(!old.exists() && later.exists());
    assert!(returning.exists());
    let status = storage.status().unwrap();
    assert_eq!(status.filesystems[0].available_bytes, 0);
    assert_eq!(
        status
            .recordings
            .iter()
            .find(|r| r.broadcast_id == "returning")
            .unwrap()
            .protection,
        Some(Protection::Active)
    );
}

#[test]
fn cleanup_rejects_foreign_files_links_mismatched_ids_and_partial_journals() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let foreign = saved(root, "foreign", Some(10));
    fs::write(foreign.join("notes"), b"keep").unwrap();
    let link = saved(root, "link", Some(11));
    symlink(foreign.join("notes"), link.join("source/video-0.ts")).unwrap();
    let hard = saved(root, "hard", Some(12));
    fs::hard_link(hard.join("journal.sqlite3"), root.join("other.db")).unwrap();
    let renamed = saved(root, "before", Some(13));
    fs::rename(renamed, root.join("kick/after")).unwrap();
    let partial = saved(root, "partial", Some(14));
    fs::write(partial.join("source/video-0.part"), b"partial").unwrap();
    let linked = root.join("kick/linked");
    symlink(&foreign, &linked).unwrap();
    let storage = archive(
        root,
        Policy {
            completed_target_bytes: 0,
            retention: Retention::DeleteOldest,
            ..Policy::default()
        },
        || u64::MAX,
    );
    storage.maintain().unwrap();
    assert_eq!(root.join("kick").read_dir().unwrap().count(), 6);
    assert_eq!(fs::read(foreign.join("notes")).unwrap(), b"keep");
    assert!(link.join("source/video-0.ts").is_symlink());
    assert!(partial.join("source/video-0.part").is_file());
    assert!(linked.is_symlink());
}

#[test]
fn paths_share_one_floor_per_device_and_invalid_policy_is_rejected() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let policy = Policy {
        minimum_free_by_path: [(".".into(), 1234)].into(),
        ..Policy::default()
    };
    let storage = Storage::new(root.into(), policy).unwrap();
    let report = storage.status().unwrap();
    assert_eq!(report.filesystems.len(), 1);
    assert_eq!(report.filesystems[0].minimum_free_bytes, 1234);
    assert!(report.filesystems[0].available_bytes > 0);
    for text in [
        "retention = 'delete_expired'",
        "expire_after_days = 0",
        "forecast_minutes = 0",
        "pinned = ['../wrong']",
        "minimum_free_by_path = { '.' = 5, './.' = 6 }",
    ] {
        let policy: Policy = toml::from_str(text).unwrap();
        assert!(Storage::new(root.into(), policy).is_err(), "{text}");
    }
}

#[test]
fn a_sudden_drop_can_be_reclaimed_before_rejecting_a_write() {
    let dir = tempdir().unwrap();
    let old = saved(dir.path(), "old", Some(2));
    let path = old.clone();
    let free = Arc::new(AtomicU64::new(FLOOR + STREAM));
    let before = free.clone();
    let storage = archive(
        dir.path(),
        Policy {
            retention: Retention::DeleteOldest,
            ..Policy::default()
        },
        move || {
            if path.exists() {
                before.load(Ordering::Relaxed)
            } else {
                FLOOR + STREAM
            }
        },
    );
    let active = storage.admit("live", "current").unwrap();
    free.store(0, Ordering::Relaxed);
    assert!(active.writing(2_000_000).is_ok());
    assert!(!old.exists());
    assert!(storage.status().unwrap().interruptions.is_empty());
}

#[test]
fn interrupted_removals_are_visible_and_never_overwritten_or_resumed_by_name() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let old = saved(root, "test", Some(1));
    let retired = root.join("kick/.retired-test");
    fs::rename(&old, &retired).unwrap();
    fs::write(retired.join("keep"), b"unknown").unwrap();
    let storage = archive(
        root,
        Policy {
            completed_target_bytes: 0,
            retention: Retention::DeleteOldest,
            ..Policy::default()
        },
        || u64::MAX,
    );
    storage.maintain().unwrap();
    let status = storage.status().unwrap();
    assert_eq!(status.interrupted_removals, ["test"]);
    assert!(status.warning.unwrap().contains("interrupted"));
    let path = saved(root, "test", Some(2));
    storage.maintain().unwrap();
    assert_eq!(
        storage.status().unwrap().recordings[0].protection,
        Some(Protection::CleanupFailed)
    );
    assert!(path.join("journal.sqlite3").is_file());
    assert_eq!(fs::read(retired.join("keep")).unwrap(), b"unknown");
}

#[test]
fn a_separate_settings_volume_cannot_trigger_media_reclamation() {
    let dir = tempdir().unwrap();
    let path = saved(dir.path(), "test", Some(1));
    let mut storage = archive(
        dir.path(),
        Policy {
            retention: Retention::DeleteOldest,
            ..Policy::default()
        },
        || FLOOR + STREAM,
    );
    // Model a second mount without mounting a filesystem in CI. It has an
    // impossible floor while the media volume has exactly enough space.
    let separate = super::capacity::Volume {
        path: dir.path().into(),
        device: storage.media.device + 1,
        minimum: u64::MAX,
    };
    Arc::get_mut(&mut storage).unwrap().control = Some(separate);
    let _live = storage.admit("incoming", "new").unwrap();
    storage.maintain().unwrap();
    let status = storage.status().unwrap();
    assert_eq!(status.filesystems[0].shortfall(), 0);
    assert!(status.filesystems[1].shortfall() > 0);
    assert!(status.warning.is_some());
    assert!(path.is_dir());
}

#[test]
fn completed_v5_recordings_remain_eligible_for_retention_without_migration() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let v5_dir = root.join("kick/old-v5");
    fs::create_dir_all(v5_dir.join("source")).unwrap();
    let db = rusqlite::Connection::open(v5_dir.join("journal.sqlite3")).unwrap();
    db.execute_batch(include_str!("../recording/schema.sql"))
        .unwrap();
    db.execute_batch(include_str!("../recording/sources.sql"))
        .unwrap();
    db.execute_batch(include_str!("../recording/chat.sql"))
        .unwrap();
    db.execute_batch(include_str!("../recording/playback.sql"))
        .unwrap();
    db.execute_batch(include_str!("../recording/retention.sql"))
        .unwrap();
    db.execute(
        "INSERT INTO recording(singleton,platform,broadcast_id,platform_start_utc_us,
                               capture_start_utc_us,channel,completed_utc_us)
         VALUES(1,'kick','old-v5',0,1,'example',2)",
        [],
    )
    .unwrap();
    drop(db);

    let storage = archive(
        root,
        Policy {
            completed_target_bytes: 0,
            expire_after_days: Some(1),
            retention: Retention::DeleteExpired,
            ..Policy::default()
        },
        || u64::MAX,
    );
    let before = storage.status().unwrap();
    assert_eq!(before.recordings.len(), 1);
    assert_eq!(before.recordings[0].protection, None);
    assert!(before.recordings[0].expired);

    storage.maintain().unwrap();
    assert!(!v5_dir.exists());
    assert!(storage.status().unwrap().recordings.is_empty());
}

#[test]
fn retention_retires_journal_owned_archives_and_refuses_foreign_mkvs() {
    use ephemerad::archive::ebml::{self, UNKNOWN_SEGMENT_HEADER, element_bytes, id, uint_element};
    use ephemerad::archive::{ArchiveConfig, ArchiveWriter, FinalizeOptions, JobSpec};
    use std::io::Cursor;

    fn write_archive_recording(root: &Path, id_str: &str, completed: i64) -> PathBuf {
        let dir = root.join("kick").join(id_str);
        let broadcast = BroadcastId {
            platform: "kick".into(),
            id: id_str.into(),
        };
        let mut journal = Journal::create(
            &dir,
            Recording {
                broadcast: broadcast.clone(),
                platform_start_utc_us: 0,
                capture_start_utc_us: 1,
            },
        )
        .unwrap();
        journal.observe_channel("example").unwrap();
        let mut vinfo = uint_element(id::PIXEL_WIDTH, 160).unwrap();
        vinfo.extend(uint_element(id::PIXEL_HEIGHT, 96).unwrap());
        let mut entry = uint_element(id::TRACK_NUMBER, 1).unwrap();
        entry.extend(uint_element(id::TRACK_UID, 1).unwrap());
        entry.extend(uint_element(id::TRACK_TYPE, 1).unwrap());
        entry.extend(element_bytes(id::CODEC_ID, b"V_AV1").unwrap());
        entry.extend(uint_element(id::DEFAULT_DURATION, 40_000_000).unwrap());
        entry.extend(element_bytes(id::VIDEO, &vinfo).unwrap());
        let tracks = element_bytes(id::TRACK_ENTRY, &entry).unwrap();

        let ebml_body = element_bytes(id::DOC_TYPE, b"matroska").unwrap();
        let mut stream = element_bytes(id::EBML, &ebml_body).unwrap();
        stream.extend_from_slice(&UNKNOWN_SEGMENT_HEADER);
        stream
            .extend(ephemerad::archive::cluster::encode_info(1_000_000, None, None, None).unwrap());
        stream.extend(element_bytes(id::TRACKS, &tracks).unwrap());
        let mut cbody = uint_element(id::TIMESTAMP, 0).unwrap();
        for (rel, flags) in [(0i16, 0x80u8), (40i16, 0x00u8)] {
            let mut b = Vec::new();
            ebml::push_vint(&mut b, 1).unwrap();
            b.extend_from_slice(&rel.to_be_bytes());
            b.push(flags);
            b.extend_from_slice(&[0xDE, 0xAD]);
            cbody.extend(element_bytes(id::SIMPLE_BLOCK, &b).unwrap());
        }
        stream.extend(element_bytes(id::CLUSTER, &cbody).unwrap());

        let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default()).unwrap();
        writer
            .commit_job_from_reader(
                &mut journal,
                Cursor::new(stream),
                &JobSpec {
                    source_span_us: 0..80_000,
                    source_fragments: vec!["seg-0".into()],
                    allow_gap_before: false,
                },
            )
            .unwrap();
        writer
            .finalize(&mut journal, &FinalizeOptions::default())
            .unwrap();
        drop(writer);
        drop(journal);
        finish_recording(&dir, &broadcast, completed).unwrap();
        dir
    }

    let dir = tempdir().unwrap();
    let root = dir.path();

    // 1. Clean finalized archive recording -> must be retired completely.
    let owned_dir = write_archive_recording(root, "owned-mkv", 2);
    assert!(owned_dir.join("archive.mkv").is_file());

    // 2. Recording with an extra unowned MKV -> must be refused as Unrecognized.
    let foreign_dir = write_archive_recording(root, "foreign-mkv", 3);
    fs::write(foreign_dir.join("stray.mkv"), b"keep-me").unwrap();

    // 3. Recording whose owned archive.mkv size no longer matches committed_bytes -> refused.
    let altered_dir = write_archive_recording(root, "altered-mkv", 4);
    fs::OpenOptions::new()
        .append(true)
        .open(altered_dir.join("archive.mkv"))
        .unwrap()
        .set_len(128)
        .unwrap();

    let storage = archive(
        root,
        Policy {
            completed_target_bytes: 0,
            retention: Retention::DeleteOldest,
            ..Policy::default()
        },
        || u64::MAX,
    );
    storage.maintain().unwrap();

    assert!(!owned_dir.exists());
    assert!(foreign_dir.join("archive.mkv").is_file());
    assert_eq!(fs::read(foreign_dir.join("stray.mkv")).unwrap(), b"keep-me");
    assert!(altered_dir.join("archive.mkv").is_file());

    let remaining = storage.status().unwrap();
    assert_eq!(remaining.recordings.len(), 2);
}

#[test]
fn retention_skips_completed_recording_while_archive_writer_is_open() {
    use ephemerad::archive::ebml::{self, UNKNOWN_SEGMENT_HEADER, element_bytes, id, uint_element};
    use ephemerad::archive::{ArchiveConfig, ArchiveWriter, JobSpec};
    use std::io::Cursor;

    let dir = tempdir().unwrap();
    let root = dir.path();
    let rec_dir = root.join("kick/active-archiver");
    let broadcast = BroadcastId {
        platform: "kick".into(),
        id: "active-archiver".into(),
    };
    let mut journal = Journal::create(
        &rec_dir,
        Recording {
            broadcast: broadcast.clone(),
            platform_start_utc_us: 0,
            capture_start_utc_us: 1,
        },
    )
    .unwrap();
    journal.observe_channel("example").unwrap();

    let mut vinfo = uint_element(id::PIXEL_WIDTH, 160).unwrap();
    vinfo.extend(uint_element(id::PIXEL_HEIGHT, 96).unwrap());
    let mut entry = uint_element(id::TRACK_NUMBER, 1).unwrap();
    entry.extend(uint_element(id::TRACK_UID, 1).unwrap());
    entry.extend(uint_element(id::TRACK_TYPE, 1).unwrap());
    entry.extend(element_bytes(id::CODEC_ID, b"V_AV1").unwrap());
    entry.extend(uint_element(id::DEFAULT_DURATION, 40_000_000).unwrap());
    entry.extend(element_bytes(id::VIDEO, &vinfo).unwrap());
    let tracks = element_bytes(id::TRACK_ENTRY, &entry).unwrap();

    let ebml_body = element_bytes(id::DOC_TYPE, b"matroska").unwrap();
    let mut stream = element_bytes(id::EBML, &ebml_body).unwrap();
    stream.extend_from_slice(&UNKNOWN_SEGMENT_HEADER);
    stream.extend(ephemerad::archive::cluster::encode_info(1_000_000, None, None, None).unwrap());
    stream.extend(element_bytes(id::TRACKS, &tracks).unwrap());
    let mut cbody = uint_element(id::TIMESTAMP, 0).unwrap();
    for (rel, flags) in [(0i16, 0x80u8), (40i16, 0x00u8)] {
        let mut b = Vec::new();
        ebml::push_vint(&mut b, 1).unwrap();
        b.extend_from_slice(&rel.to_be_bytes());
        b.push(flags);
        b.extend_from_slice(&[0xDE, 0xAD]);
        cbody.extend(element_bytes(id::SIMPLE_BLOCK, &b).unwrap());
    }
    stream.extend(element_bytes(id::CLUSTER, &cbody).unwrap());

    // Commit Job 0 and mark recording completed while keeping ArchiveWriter OPEN (between jobs)!
    let mut writer = ArchiveWriter::open(&mut journal, ArchiveConfig::default()).unwrap();
    writer
        .commit_job_from_reader(
            &mut journal,
            Cursor::new(stream),
            &JobSpec {
                source_span_us: 0..80_000,
                source_fragments: vec!["seg-0".into()],
                allow_gap_before: false,
            },
        )
        .unwrap();
    finish_recording(&rec_dir, &broadcast, 2).unwrap();

    let storage = archive(
        root,
        Policy {
            completed_target_bytes: 0,
            retention: Retention::DeleteOldest,
            ..Policy::default()
        },
        || u64::MAX,
    );

    // While ArchiveWriter holds the stream lock, status must mark it Active and maintain must NOT delete it!
    let status = storage.status().unwrap();
    assert_eq!(status.recordings.len(), 1);
    assert_eq!(status.recordings[0].protection, Some(Protection::Active));
    storage.maintain().unwrap();
    assert!(rec_dir.join("archive.mkv").is_file());
    assert!(rec_dir.join("journal.sqlite3").is_file());

    // Once the ArchiveWriter closes, retention can retire the recording cleanly.
    drop(writer);
    drop(journal);
    storage.maintain().unwrap();
    assert!(!rec_dir.exists());
}
