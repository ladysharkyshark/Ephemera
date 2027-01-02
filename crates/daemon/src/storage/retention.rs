//! Whole-recording retention, independent of future source-to-MKV retirement.
//! A candidate has to pass both the policy and a fresh ownership check under
//! the same locks used by writers and readers.

use std::{fs::File, io, os::unix::fs::MetadataExt, path::Path};

use ephemera_api::storage::{Filesystem, Protection, Retention, StorageStatus, Usage};
use ephemerad::recording::{BroadcastId, archive_files, owned_recording, recording_usage};
use jiff::Timestamp;

use super::Storage;
use crate::kick;

impl Storage {
    pub(super) fn inventory(
        &self,
        media: &mut Filesystem,
        incoming: Option<&str>,
        reclaim: bool,
    ) -> io::Result<StorageStatus> {
        let mut report = StorageStatus {
            retention: self.policy.retention,
            completed_target_bytes: self.policy.completed_target_bytes,
            forecast_minutes: self.policy.forecast_minutes,
            expire_after_days: self.policy.expire_after_days,
            ..StorageStatus::default()
        };
        let platform = self.root.join("kick");
        match platform.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(report),
            Ok(m) if m.is_dir() && m.dev() == media.device => {}
            _ => return Err(io::Error::other("unexpected recording filesystem")),
        }
        let now = Timestamp::now().as_microsecond();
        let cutoff = self
            .policy
            .expire_after_days
            .map(|days| now.saturating_sub(i64::from(days).saturating_mul(86_400_000_000)));
        for entry in platform.read_dir()? {
            let entry = entry?;
            let Ok(id) = entry.file_name().into_string() else {
                continue;
            };
            // The rename is the point of no return. After a crash, report
            // the residual directory without inferring permission to erase
            // anything from its name.
            if let Some(old) = id.strip_prefix(".retired-")
                && kick::valid_broadcast_id(old)
            {
                report.interrupted_removals.push(old.to_owned());
                continue;
            }
            if !kick::valid_broadcast_id(&id) {
                continue;
            }
            let directory = entry.path();
            let mut item = Usage {
                device: media.device,
                broadcast_id: id.clone(),
                completed_utc_us: None,
                bytes: 0,
                protection: Some(Protection::Unrecognized),
                in_use: false,
                expired: false,
            };
            let active = incoming == Some(&id) || self.active(&id);
            let expected = BroadcastId {
                platform: "kick".into(),
                id: id.clone(),
            };
            let source = directory.join("source");
            if directory
                .symlink_metadata()
                .is_ok_and(|m| m.is_dir() && m.dev() == media.device)
                && directory
                    .join("journal.sqlite3")
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.dev() == media.device)
                && source
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_dir() && m.dev() == media.device)
                && let Ok((completed, bytes)) = recording_usage(&directory, &expected)
            {
                item.bytes = bytes;
                item.completed_utc_us = completed;
                item.expired = completed
                    .zip(cutoff)
                    .is_some_and(|(end, limit)| end <= limit);
                item.in_use = !try_probe_unlocked(&source);
                let archive_busy = archive_files(&directory, &expected)
                    .ok()
                    .is_some_and(|names| {
                        names
                            .iter()
                            .any(|name| is_file_locked(&directory.join(name)))
                    });
                item.protection = if active || !try_probe_unlocked(&directory) || archive_busy {
                    Some(Protection::Active)
                } else if completed.is_none() {
                    Some(Protection::Unfinished)
                } else if self.policy.pinned.contains(&id) {
                    Some(Protection::Pinned)
                } else if item.in_use {
                    Some(Protection::InUse)
                } else {
                    None
                };
            }
            if item.in_use {
                report.in_use_bytes = report.in_use_bytes.saturating_add(item.bytes);
            }
            if item.protection == Some(Protection::Active) {
                report.active_bytes = report.active_bytes.saturating_add(item.bytes);
            } else if item.completed_utc_us.is_some() {
                report.completed_bytes = report.completed_bytes.saturating_add(item.bytes);
            } else {
                report.backlog_bytes = report.backlog_bytes.saturating_add(item.bytes);
            }
            report.recordings.push(item);
        }
        report.recordings.sort_by(|a, b| {
            a.completed_utc_us
                .cmp(&b.completed_utc_us)
                .then_with(|| a.broadcast_id.cmp(&b.broadcast_id))
        });
        if !reclaim || self.policy.retention == Retention::Notify {
            return Ok(report);
        }

        // The library scan may have taken time. Recheck available space
        // before the first pressure-driven removal.
        media.available_bytes = self.available()?;
        let mut kept = Vec::new();
        let mut gaining_space = true;
        for mut item in report.recordings {
            let pressure = report.completed_bytes > report.completed_target_bytes
                || (gaining_space && media.shortfall() > 0);
            if item.protection.is_none()
                && (item.expired || (self.policy.retention == Retention::DeleteOldest && pressure))
            {
                match retire(&platform, &item) {
                    Ok(()) => {
                        eprintln!(
                            "ephemerad: removed kick/{} ({} bytes)",
                            item.broadcast_id, item.bytes
                        );
                        report.completed_bytes = report.completed_bytes.saturating_sub(item.bytes);
                        // Unlinked files, snapshots and open descriptors can
                        // retain blocks. Never credit their nominal sizes.
                        let available = self.available()?;
                        gaining_space = available > media.available_bytes;
                        media.available_bytes = available;
                        continue;
                    }
                    Err(reason) => {
                        eprintln!(
                            "ephemerad: retaining kick/{} ({reason:?})",
                            item.broadcast_id
                        );
                        item.protection = Some(reason);
                    }
                }
            }
            kept.push(item);
        }
        report.recordings = kept;
        Ok(report)
    }
}

/// Explicitly unlock before close so a concurrent `fork()`/`exec()` in another
/// thread cannot keep a probed or retirement `flock` alive past drop.
struct HeldLock(File);

impl Drop for HeldLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn try_probe_unlocked(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    if file.try_lock().is_ok() {
        let _ = file.unlock();
        true
    } else {
        false
    }
}

fn is_file_locked(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    if file.try_lock().is_ok() {
        let _ = file.unlock();
        false
    } else {
        true
    }
}

fn retire(platform: &Path, item: &Usage) -> Result<(), Protection> {
    let id = &item.broadcast_id;
    let directory = platform.join(id);
    let source = directory.join("source");
    let foreign = Protection::Unrecognized;
    let failed = Protection::CleanupFailed;
    let writer = File::open(&directory).map_err(|_| foreign)?;
    writer.try_lock().map_err(|_| Protection::Active)?;
    let writer = HeldLock(writer);
    let readers = File::open(&source).map_err(|_| foreign)?;
    readers.try_lock().map_err(|_| Protection::InUse)?;
    let readers = HeldLock(readers);
    // Refuse links, nested mounts, staged writes, unknown files and any
    // change of identity since the scan. Never recursively erase a tree.
    for (path, lease) in [(&directory, &writer.0), (&source, &readers.0)] {
        let meta = path.symlink_metadata().map_err(|_| foreign)?;
        if !meta.is_dir()
            || meta.dev() != item.device
            || meta.ino() != lease.metadata().map_err(|_| foreign)?.ino()
        {
            return Err(foreign);
        }
    }
    let regular = |path: &Path| {
        path.symlink_metadata()
            .ok()
            .filter(|m| m.is_file() && m.nlink() == 1 && m.dev() == item.device)
    };
    if regular(&directory.join("journal.sqlite3")).is_none() {
        return Err(foreign);
    }
    let identity = BroadcastId {
        platform: "kick".into(),
        id: id.clone(),
    };
    let owned = owned_recording(&directory, &identity, item.completed_utc_us.ok_or(foreign)?)
        .map_err(|_| foreign)?;
    let mut archive_locks: Vec<HeldLock> = Vec::with_capacity(owned.archives.len());
    for entry in directory.read_dir().map_err(|_| foreign)? {
        let entry = entry.map_err(|_| foreign)?;
        let name = entry.file_name();
        if name == "journal.sqlite3" || name == "source" {
            continue;
        }
        let path = entry.path();
        let meta = regular(&path).ok_or(foreign)?;
        let expected_size = *owned
            .archives
            .get(name.to_str().ok_or(foreign)?)
            .ok_or(foreign)?;
        // Coordinate directly with ArchiveWriter's lifetime MKV lock and hold
        // every owned archive lock through removal.
        let file = File::open(&path).map_err(|_| foreign)?;
        file.try_lock().map_err(|_| Protection::Active)?;
        let held = HeldLock(file);
        let fmeta = held.0.metadata().map_err(|_| foreign)?;
        if fmeta.dev() != item.device || fmeta.ino() != meta.ino() || fmeta.len() != expected_size {
            return Err(foreign);
        }
        archive_locks.push(held);
    }
    if archive_locks.len() != owned.archives.len() {
        return Err(foreign);
    }
    let mut count = 0;
    for entry in source.read_dir().map_err(|_| foreign)? {
        let entry = entry.map_err(|_| foreign)?;
        let name = entry.file_name();
        let size = regular(&entry.path()).ok_or(foreign)?.len();
        if owned.sources.get(name.to_str().ok_or(foreign)?) != Some(&size) {
            return Err(foreign);
        }
        count += 1;
    }
    if count != owned.sources.len() {
        return Err(foreign);
    }

    // Make the entire recording unavailable in one operation. A crash
    // cannot leave a half-erased recording advertised in the library.
    use rustix::fs::{AtFlags, RenameFlags, renameat_with, unlinkat};
    let retired = format!(".retired-{id}");
    let parent = File::open(platform).map_err(|_| failed)?;
    renameat_with(
        &parent,
        id.as_str(),
        &parent,
        retired.as_str(),
        RenameFlags::NOREPLACE,
    )
    .map_err(|_| failed)?;
    parent.sync_all().map_err(|_| failed)?;
    for name in owned.sources.keys() {
        unlinkat(&readers.0, name.as_str(), AtFlags::empty()).map_err(|_| failed)?;
    }
    unlinkat(&writer.0, "source", AtFlags::REMOVEDIR).map_err(|_| failed)?;
    for name in owned.archives.keys() {
        unlinkat(&writer.0, name.as_str(), AtFlags::empty()).map_err(|_| failed)?;
    }
    unlinkat(&writer.0, "journal.sqlite3", AtFlags::empty()).map_err(|_| failed)?;
    unlinkat(&parent, retired.as_str(), AtFlags::REMOVEDIR).map_err(|_| failed)?;
    parent.sync_all().map_err(|_| failed)?;
    drop(archive_locks);
    Ok(())
}

pub(super) fn warning(status: &StorageStatus) -> Option<String> {
    let problem = if status.interruptions.iter().any(|i| i.end_utc_us.is_none()) {
        "Capture interrupted by low disk space."
    } else if status.filesystems.iter().any(|v| v.shortfall() > 0) {
        "Free space is below the capture reserve."
    } else if status.completed_bytes > status.completed_target_bytes {
        "Completed recordings exceed the library target."
    } else if !status.interrupted_removals.is_empty() {
        return Some("Recording cleanup was interrupted. Inspect the archive before removing leftover files.".into());
    } else if status.recordings.iter().any(|r| r.expired) {
        "One or more recordings have expired."
    } else {
        return None;
    };
    let reason = match status.retention {
        Retention::Notify => "Automatic deletion is off.",
        Retention::DeleteExpired => "Only expired, unprotected recordings can be removed.",
        Retention::DeleteOldest => "Only completed, unprotected recordings can be removed.",
    };
    Some(format!("{problem} {reason}"))
}
