use std::{collections::BTreeMap, path::Path};

use super::{
    BroadcastId, Journal, Result, VERSION, archive::validate_archive_file_name, connect,
    journal_version, reader, sources,
};

/// Exact filenames and byte sizes owned by a completed recording journal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnedRecording {
    pub sources: BTreeMap<String, u64>,
    pub archives: BTreeMap<String, u64>,
}

/// Called under the directory lease after the last media and chat commits.
pub fn finish_recording(directory: &Path, expected: &BroadcastId, utc_us: i64) -> Result<()> {
    let mut db = connect(directory, false)?;
    let version = journal_version(&db)?;
    if version != VERSION {
        return Err("cannot finish an older journal".into());
    }
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    Journal::read_recording(&tx, expected)?;
    if version >= 6 {
        let orphaned: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT stream, file_name FROM archive_intents
                 WHERE stream NOT IN (SELECT stream FROM archive_streams)",
            )?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter()
                .filter_map(|(stream, file_name)| {
                    if validate_archive_file_name(&file_name).is_ok()
                        && matches!(
                            directory.join(&file_name).symlink_metadata(),
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound
                        )
                    {
                        Some(stream)
                    } else {
                        None
                    }
                })
                .collect()
        };
        for stream in orphaned {
            tx.execute("DELETE FROM archive_intents WHERE stream = ?1", [stream])?;
        }
    }
    tx.execute(
        "UPDATE recording SET completed_utc_us = ?1 WHERE singleton = 1",
        [utc_us],
    )?;
    tx.commit()?;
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
        let mut streams = tx.prepare(
            "SELECT file_name FROM archive_streams
             UNION
             SELECT file_name FROM archive_intents",
        )?;
        let mut rows = streams.query([])?;
        while let Some(row) = rows.next()? {
            let name = row.get_ref(0)?.as_str()?;
            if validate_archive_file_name(name).is_ok() {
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

/// List archive filenames registered in `archive_streams` or `archive_intents`
/// without migrating older journals. Used by retention to detect active writers.
pub fn archive_files(directory: &Path, expected: &BroadcastId) -> Result<Vec<String>> {
    let mut db = reader(directory)?;
    let tx = db.transaction()?;
    let version = journal_version(&tx)?;
    Journal::read_recording(&tx, expected)?;
    if version < 6 {
        return Ok(Vec::new());
    }
    let mut stmt = tx.prepare(
        "SELECT file_name FROM archive_streams
         UNION
         SELECT file_name FROM archive_intents",
    )?;
    let mut rows = stmt.query([])?;
    let mut names = Vec::new();
    while let Some(row) = rows.next()? {
        let name = row.get::<_, String>(0)?;
        if validate_archive_file_name(&name).is_ok() {
            names.push(name);
        }
    }
    Ok(names)
}

/// Before retiring a whole recording, verify the decision still applies and
/// obtain the exact source and archive filenames and sizes owned by this
/// journal. Accepts compatible v5 and v6 schemas without migrating on disk.
pub fn owned_recording(
    directory: &Path,
    expected: &BroadcastId,
    completed: i64,
) -> Result<OwnedRecording> {
    let mut db = reader(directory)?;
    let tx = db.transaction()?;
    let recording = Journal::read_recording(&tx, expected)?;
    let version = journal_version(&tx)?;
    if version < 5
        || tx.query_row(
            "SELECT completed_utc_us FROM recording WHERE singleton = 1",
            [],
            |row| row.get::<_, Option<i64>>(0),
        )? != Some(completed)
        || completed < recording.capture_start_utc_us
    {
        return Err("recording is unfinished or changed".into());
    }
    let mut sources_map = BTreeMap::new();
    let mut query = tx.prepare("SELECT track, start_us, bytes, ready FROM source_files")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        if !row.get::<_, bool>(3)? {
            return Err("recording has unreconciled media".into());
        }
        let name = sources::file_name(row.get_ref(0)?.as_str()?, row.get(1)?)?;
        sources_map.insert(name, row.get::<_, i64>(2)?.try_into()?);
    }

    let mut archives_map = BTreeMap::new();
    if version >= 6 {
        let has_intents: bool = tx.prepare("SELECT 1 FROM archive_intents")?.exists([])?;
        if has_intents {
            return Err("recording has unreconciled archive intent".into());
        }
        let interrupted: bool = tx
            .prepare(
                "SELECT 1 FROM archive_header_journal
                 WHERE phase IN ('tail_appended', 'header_patching')",
            )?
            .exists([])?;
        if interrupted {
            return Err("recording has unreconciled archive header".into());
        }
        let mut streams = tx.prepare("SELECT file_name, committed_bytes FROM archive_streams")?;
        let mut srows = streams.query([])?;
        while let Some(row) = srows.next()? {
            let name = row.get::<_, String>(0)?;
            validate_archive_file_name(&name)?;
            let size: u64 = row.get::<_, i64>(1)?.try_into()?;
            archives_map.insert(name, size);
        }
    }
    Ok(OwnedRecording {
        sources: sources_map,
        archives: archives_map,
    })
}

/// Before retiring a whole recording, verify the decision still applies and
/// obtain the exact source filenames and sizes owned by this journal.
pub fn owned_sources(
    directory: &Path,
    expected: &BroadcastId,
    completed: i64,
) -> Result<BTreeMap<String, u64>> {
    Ok(owned_recording(directory, expected, completed)?.sources)
}
