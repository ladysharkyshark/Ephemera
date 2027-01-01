use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Verify the service can create, unlink and write files on this filesystem.
pub(crate) fn prepare(directory: &Path) -> io::Result<()> {
    fs::create_dir_all(directory)?;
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
    file.sync_data()
}
