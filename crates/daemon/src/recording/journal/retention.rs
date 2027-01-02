use std::{collections::BTreeMap, path::Path};

use super::{BroadcastId, Journal, Result, VERSION, connect, journal_version, reader, sources};

/// Called under the directory lease after the last media and chat commits.
pub fn finish_recording(directory: &Path, expected: &BroadcastId, utc_us: i64) -> Result<()> {
    let db = connect(directory, false)?;
    if journal_version(&db)? != VERSION {
        return Err("cannot finish an older journal".into());
    }
    Journal::read_recording(&db, expected)?;
    db.execute(
        "UPDATE recording SET completed_utc_us = ?1 WHERE singleton = 1",
        [utc_us],
    )?;
    Ok(())
}

/// Read-only inspection must never upgrade a journal or recover staged files.
pub fn recording_usage(directory: &Path, expected: &BroadcastId) -> Result<(Option<i64>, u64)> {
    let mut db = reader(directory)?;
    let tx = db.transaction()?;
    let version = journal_version(&tx)?;
    Journal::read_recording(&tx, expected)?;
    let completed = if version < 5 {
        None
    } else {
        tx.query_row(
            "SELECT completed_utc_us FROM recording WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?
    };
    let mut bytes = directory.join("journal.sqlite3").symlink_metadata()?.len();
    if version >= 2 {
        let stored: i64 = tx.query_row(
            "SELECT coalesce(sum(stored_bytes), 0) FROM source_windows",
            [],
            |row| row.get(0),
        )?;
        bytes = bytes.saturating_add(stored.try_into()?);
        let mut pending = tx.prepare("SELECT track, start_us FROM source_files WHERE ready = 0")?;
        let mut rows = pending.query([])?;
        while let Some(row) = rows.next()? {
            let path = directory
                .join("source")
                .join(sources::file_name(row.get_ref(0)?.as_str()?, row.get(1)?)?);
            for file in [path.with_extension("part"), path] {
                if let Ok(meta) = file.symlink_metadata()
                    && meta.is_file()
                {
                    bytes = bytes.saturating_add(meta.len());
                }
            }
        }
    }
    if version >= 6 {
        let mut streams = tx.prepare("SELECT file_name FROM archive_streams")?;
        let mut rows = streams.query([])?;
        while let Some(row) = rows.next()? {
            let name = row.get_ref(0)?.as_str()?;
            if super::validate_label(name).is_ok() {
                let path = directory.join(name);
                if let Ok(meta) = path.symlink_metadata()
                    && meta.is_file()
                {
                    bytes = bytes.saturating_add(meta.len());
                }
            }
        }
    }
    Ok((completed, bytes))
}

/// Before retiring a whole recording, verify the decision still applies and
/// obtain the exact filenames and sizes owned by this journal.
pub fn owned_sources(
    directory: &Path,
    expected: &BroadcastId,
    completed: i64,
) -> Result<BTreeMap<String, u64>> {
    let mut db = reader(directory)?;
    let tx = db.transaction()?;
    let recording = Journal::read_recording(&tx, expected)?;
    if journal_version(&tx)? != VERSION
        || tx.query_row(
            "SELECT completed_utc_us FROM recording WHERE singleton = 1",
            [],
            |row| row.get::<_, Option<i64>>(0),
        )? != Some(completed)
        || completed < recording.capture_start_utc_us
    {
        return Err("recording is unfinished or changed".into());
    }
    let mut files = BTreeMap::new();
    let mut query = tx.prepare("SELECT track, start_us, bytes, ready FROM source_files")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        if !row.get::<_, bool>(3)? {
            return Err("recording has unreconciled media".into());
        }
        let name = sources::file_name(row.get_ref(0)?.as_str()?, row.get(1)?)?;
        files.insert(name, row.get::<_, i64>(2)?.try_into()?);
    }
    Ok(files)
}
