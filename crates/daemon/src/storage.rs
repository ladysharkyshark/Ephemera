use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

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
    let mut file = File::create_new(&probe)?;
    fs::remove_file(probe)?;
    file.write_all(b"ok")?;
    file.sync_data()?;
    Ok(archive)
}
