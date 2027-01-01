use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::kick;

const FILE: &str = "subscriptions.json";

// Only the user's choices survive a restart. Discover live status and
// signed playback locations afresh, even after an unclean shutdown.
pub(super) fn load(directory: &Path) -> io::Result<BTreeMap<String, bool>> {
    let bytes = match fs::read(directory.join(FILE)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    let settings: BTreeMap<String, bool> = serde_json::from_slice(&bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid subscriptions.json"))?;
    if settings
        .keys()
        .any(|channel| !kick::valid_slug(channel) || channel != &channel.to_ascii_lowercase())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid channel in subscriptions.json",
        ));
    }
    Ok(settings)
}

pub(super) fn save(directory: &Path, settings: &BTreeMap<String, bool>) -> io::Result<()> {
    let parent = File::open(directory)?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let tmp = directory.join(format!(".subscriptions-{nonce}.tmp"));
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let mut publish = || -> io::Result<()> {
        serde_json::to_writer_pretty(&mut file, settings)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&tmp, directory.join(FILE))
    };
    if let Err(error) = publish() {
        let _ = fs::remove_file(tmp);
        return Err(error);
    }
    // The rename has committed. Keep the in-memory view consistent with
    // the visible file even if directory durability cannot be confirmed.
    if parent.sync_all().is_err() {
        eprintln!("ephemerad: could not sync the subscription directory");
    }
    Ok(())
}
