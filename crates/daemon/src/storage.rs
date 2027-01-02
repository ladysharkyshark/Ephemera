mod capacity;
mod retention;
#[cfg(test)]
mod tests;

pub(crate) use capacity::{EncodeWriting, Policy, Reservation, Storage};

use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::StatusCode;

use crate::kick;

/// Readers share the source directory lock for the entire lifetime of a
/// session, including outstanding requests after the URL lease expires.
/// The writer uses the parent directory, so it can keep appending.
pub(crate) struct ReadLease {
    pub directory: PathBuf,
    _lock: Option<File>,
}

/// Look up a recording without creating files or following a directory link.
pub(crate) fn recording(root: &Path, id: &str) -> Result<ReadLease, StatusCode> {
    if !kick::valid_broadcast_id(id) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let platform = root.join("kick");
    let directory = platform.join(id);
    if !platform.symlink_metadata().is_ok_and(|m| m.is_dir())
        || !directory.symlink_metadata().is_ok_and(|m| m.is_dir())
        || !directory
            .join("journal.sqlite3")
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
    {
        return Err(StatusCode::NOT_FOUND);
    }
    let source = directory.join("source");
    let lock = match source.symlink_metadata() {
        Ok(meta) if meta.is_dir() => {
            let file = File::open(&source).map_err(|_| StatusCode::NOT_FOUND)?;
            file.try_lock_shared().map_err(|_| StatusCode::GONE)?;
            let current = source.symlink_metadata().map_err(|_| StatusCode::GONE)?;
            let held = file.metadata().map_err(|_| StatusCode::GONE)?;
            if (current.dev(), current.ino()) != (held.dev(), held.ino()) {
                return Err(StatusCode::GONE);
            }
            Some(file)
        }
        // Journals from before source capture cannot be reclaimed.
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        _ => return Err(StatusCode::NOT_FOUND),
    };
    Ok(ReadLease {
        directory,
        _lock: lock,
    })
}

/// Hold the directory lock for the lifetime of the daemon. Two listeners
/// sharing an archive must not overwrite each other's subscriptions.
pub(crate) fn prepare(directory: &Path) -> io::Result<File> {
    fs::create_dir_all(directory)?;
    let archive = File::open(directory)?;
    archive.try_lock().map_err(|e| match e {
        fs::TryLockError::WouldBlock => io::Error::other("archive already in use"),
        fs::TryLockError::Error(error) => error,
    })?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let probe = directory.join(format!(
        ".ephemera-write-test-{}-{nonce}",
        std::process::id()
    ));
    let check = || -> io::Result<()> {
        let mut file = File::create_new(&probe)?;
        fs::remove_file(probe)?;
        file.write_all(b"ok")?;
        file.sync_data()
    };
    if let Err(error) = check() {
        if !matches!(
            error.kind(),
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
        ) {
            return Err(error);
        }
        // Keep the status API and authorized cleanup available on restart.
        eprintln!("ephemerad: archive write probe ran out of space");
    }
    Ok(archive)
}
