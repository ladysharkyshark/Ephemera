//! Personal playback state is local to the viewer. The key includes the
//! server origin and broadcast identity, never a session URL or media path.

use std::{
    collections::BTreeMap,
    env,
    fs::{self, File},
    io,
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub broadcast_us: i64,
    pub preferred: f64,
    pub finished: bool,
    #[serde(default)]
    pub chat: crate::chat::Settings,
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            broadcast_us: 0,
            preferred: 1.,
            finished: false,
            chat: Default::default(),
        }
    }
}

#[derive(Default)]
pub struct History {
    path: Option<PathBuf>,
    entries: BTreeMap<String, Progress>,
    dirty: bool,
}

impl History {
    pub fn open() -> io::Result<Self> {
        let base = env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/state")))
            .ok_or_else(|| io::Error::other("missing state directory"))?;
        Self::load(base.join("ephemera/watch.json"))
    }

    fn load(path: PathBuf) -> io::Result<Self> {
        let entries = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(err) => return Err(err),
        };
        Ok(Self {
            path: Some(path),
            entries,
            dirty: false,
        })
    }

    pub fn get(&self, key: &str) -> Progress {
        self.entries.get(key).copied().unwrap_or_default()
    }

    pub fn unavailable(&self) -> bool {
        self.path.is_none() || self.dirty
    }

    pub fn save(&mut self, key: &str, progress: Progress) -> io::Result<()> {
        if !self.dirty && self.entries.get(key) == Some(&progress) {
            return Ok(());
        }
        self.entries.insert(key.into(), progress);
        let Some(path) = &self.path else {
            return Ok(());
        };
        // Keep the in-memory resume point on an I/O error and retry even
        // when the next save has the same position (for example, on close).
        self.dirty = true;
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent)?;
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        let mut file = File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        let result = (|| {
            serde_json::to_writer_pretty(&mut file, &self.entries)?;
            file.sync_all()?;
            fs::rename(&tmp, path)?;
            File::open(parent)?.sync_all()
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        } else {
            self.dirty = false;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_watch_history_gets_default_chat_settings() {
        let saved: Progress =
            serde_json::from_str(r#"{"broadcast_us":2000000,"preferred":1.5,"finished":false}"#)
                .unwrap();
        assert_eq!(saved.chat, Default::default());
        assert_eq!(saved.preferred, 1.5);
    }

    #[test]
    fn retries_the_same_progress_after_a_temporary_failure() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let parent = dir.path().join("state");
        let path = parent.join("watch.json");
        let mut state = History::load(path.clone())?;
        let progress = Progress {
            broadcast_us: 77,
            ..Progress::default()
        };
        fs::write(&parent, b"not a directory")?;
        assert!(state.save("id", progress).is_err());
        assert!(state.unavailable());
        assert_eq!(state.get("id"), progress);
        fs::remove_file(parent)?;
        state.save("id", progress)?;
        assert!(!state.unavailable());
        assert_eq!(History::load(path)?.get("id"), progress);
        Ok(())
    }

    #[test]
    fn reopens_content_positions_and_keeps_servers_separate() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state/watch.json");
        let mut state = History::load(path.clone())?;
        let key = "https://first.example/recordings/kick/id";
        let point = Progress {
            broadcast_us: 37_500_000,
            preferred: 1.37,
            finished: false,
            chat: crate::chat::Settings {
                visible: Some(false),
                delay_ms: -1500,
                hide_deleted: true,
            },
        };
        state.save(key, point)?;
        let state = History::load(path.clone())?;
        assert_eq!(state.get(key), point);
        assert_eq!(
            state.get("https://second.example/recordings/kick/id"),
            Progress::default()
        );
        fs::write(&path, b"damaged")?;
        assert!(History::load(path.clone()).is_err());
        assert_eq!(fs::read(&path)?, b"damaged");
        Ok(())
    }
}
