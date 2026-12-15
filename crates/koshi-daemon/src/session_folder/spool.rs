//! The write spool: bytes an app wrote through a session folder to a
//! file it has not closed or synced. One spool file per desk path,
//! held on the viewer's disk until a sync moves it to the outbox.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use super::write_log::{LogSnapshot, WriteLog, WriteLogError};

const PATH_GUARD_SHARD_COUNT: usize = 64;

/// One finished write: the full ranges relative to `base_version` and
/// where their bytes stand in the spooled log file.
#[derive(Debug)]
pub(crate) struct FinishedWrite {
    pub path_names: Vec<String>,
    pub base_version: String,
    pub base_file_length_bytes: u64,
    pub file_length_bytes: u64,
    pub snapshot: LogSnapshot,
    pub data_file: File,
}

impl FinishedWrite {
    #[cfg(test)]
    pub(crate) fn range_bytes(&self) -> io::Result<Vec<u8>> {
        self.snapshot.materialize_range_bytes(&self.data_file)
    }
}

/// Why finishing one spooled path failed.
#[derive(Debug)]
pub(crate) enum SpoolFinishError<FinishError> {
    /// The snapshot could not read the write log.
    Snapshot(io::Error),
    /// The callback could not store the finished write.
    Finish(FinishError),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SpoolMeta {
    path_names: Vec<String>,
    base_version: String,
    base_file_length_bytes: u64,
}

/// The description of one spooled path used by reads and attributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpoolDescription {
    pub base_version: String,
    pub base_file_length_bytes: u64,
    pub logical_length_bytes: u64,
}

struct SpoolFile {
    meta: Mutex<SpoolMeta>,
    log: Mutex<WriteLog>,
    meta_file_path: PathBuf,
    data_file_path: PathBuf,
}

/// The spool of one session folder. The map key is the stored path.
pub(crate) struct Spool {
    folder_path: PathBuf,
    files_by_path: Mutex<BTreeMap<Vec<String>, Arc<SpoolFile>>>,
    creation_lock: Mutex<()>,
    next_file_number: Mutex<u64>,
    path_guards: Vec<Mutex<()>>,
}

impl Spool {
    /// Open the spool in `folder_path`, creating the folder mode 0700,
    /// and load every spool file already present.
    pub(crate) fn open(folder_path: &Path) -> io::Result<Spool> {
        koshi_paths::ensure_private_directory(folder_path)?;
        let mut files_by_path = BTreeMap::new();
        let mut highest_file_number = 0u64;
        for folder_entry in std::fs::read_dir(folder_path)? {
            let folder_entry = folder_entry?;
            let file_name = folder_entry.file_name();
            let file_name_text = file_name.to_string_lossy();
            let Some(number_text) = file_name_text.strip_suffix(".meta") else {
                continue;
            };
            let Ok(file_number) = number_text.parse::<u64>() else {
                continue;
            };
            highest_file_number = highest_file_number.max(file_number);
            let meta_file_path = folder_path.join(format!("{file_number}.meta"));
            let data_file_path = folder_path.join(format!("{file_number}.data"));
            let meta = match read_meta_file(&meta_file_path) {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            let log = match WriteLog::open(data_file_path.clone()) {
                Ok(log) => log,
                Err(_) => continue,
            };
            files_by_path.insert(
                meta.path_names.clone(),
                Arc::new(SpoolFile {
                    meta: Mutex::new(meta),
                    log: Mutex::new(log),
                    meta_file_path,
                    data_file_path,
                }),
            );
        }
        Ok(Spool {
            folder_path: folder_path.to_path_buf(),
            files_by_path: Mutex::new(files_by_path),
            creation_lock: Mutex::new(()),
            next_file_number: Mutex::new(highest_file_number + 1),
            path_guards: (0..PATH_GUARD_SHARD_COUNT)
                .map(|_| Mutex::new(()))
                .collect(),
        })
    }

    fn path_guard(&self, path_names: &[String]) -> MutexGuard<'_, ()> {
        let mut shard_hash = 0usize;
        for name in path_names {
            for byte in name.as_bytes() {
                shard_hash = shard_hash.wrapping_mul(31).wrapping_add(*byte as usize);
            }
            shard_hash = shard_hash.wrapping_add(1);
        }
        let shard_index = shard_hash % PATH_GUARD_SHARD_COUNT;
        self.path_guards[shard_index]
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn get_or_create_file(
        &self,
        path_names: &[String],
        base_version: &str,
        base_file_length_bytes: u64,
    ) -> Result<Arc<SpoolFile>, io::Error> {
        if let Some(existing) = self.find_file(path_names) {
            return Ok(existing);
        }
        let _creation_guard = self
            .creation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(existing) = self.find_file(path_names) {
            return Ok(existing);
        }
        let file_number = {
            let mut next_file_number = self
                .next_file_number
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let file_number = *next_file_number;
            *next_file_number += 1;
            file_number
        };
        let meta_file_path = self.folder_path.join(format!("{file_number}.meta"));
        let data_file_path = self.folder_path.join(format!("{file_number}.data"));
        let meta = SpoolMeta {
            path_names: path_names.to_vec(),
            base_version: base_version.to_string(),
            base_file_length_bytes,
        };
        write_meta_file(&meta_file_path, &meta)?;
        let log = WriteLog::create(data_file_path.clone())?;
        let spool_file = Arc::new(SpoolFile {
            meta: Mutex::new(meta),
            log: Mutex::new(log),
            meta_file_path,
            data_file_path,
        });
        self.files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(path_names.to_vec(), spool_file.clone());
        Ok(spool_file)
    }

    fn find_file(&self, path_names: &[String]) -> Option<Arc<SpoolFile>> {
        self.files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(path_names)
            .cloned()
    }

    /// Append a write to the spool of `path_names`.
    pub(crate) fn write(
        &self,
        path_names: &[String],
        base_version: &str,
        base_file_length_bytes: u64,
        start_offset_byte_count: u64,
        bytes: &[u8],
    ) -> Result<(), WriteLogError> {
        let _path_guard = self.path_guard(path_names);
        let spool_file = self
            .get_or_create_file(path_names, base_version, base_file_length_bytes)
            .map_err(WriteLogError::Io)?;
        let mut log = spool_file
            .log
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        log.append_write(
            start_offset_byte_count,
            bytes,
            base_file_length_bytes,
            &self.folder_path,
        )
    }

    /// Truncate or extend the spool of `path_names` to `new_length`.
    pub(crate) fn truncate(
        &self,
        path_names: &[String],
        base_version: &str,
        base_file_length_bytes: u64,
        new_length: u64,
    ) -> Result<(), WriteLogError> {
        let _path_guard = self.path_guard(path_names);
        let spool_file = self
            .get_or_create_file(path_names, base_version, base_file_length_bytes)
            .map_err(WriteLogError::Io)?;
        let mut log = spool_file
            .log
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        log.append_truncate(new_length, base_file_length_bytes, &self.folder_path)
    }

    /// Describe the spool for `path_names`, when one exists.
    pub(crate) fn describe(&self, path_names: &[String]) -> Option<SpoolDescription> {
        let _path_guard = self.path_guard(path_names);
        self.describe_unlocked(path_names)
    }

    fn describe_unlocked(&self, path_names: &[String]) -> Option<SpoolDescription> {
        let spool_file = self.find_file(path_names)?;
        let meta = spool_file
            .meta
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let log = spool_file
            .log
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let logical_length_bytes = log.effective_file_length(meta.base_file_length_bytes);
        Some(SpoolDescription {
            base_version: meta.base_version,
            base_file_length_bytes: meta.base_file_length_bytes,
            logical_length_bytes,
        })
    }

    /// The logical file length of the spooled path.
    pub(crate) fn logical_length(&self, path_names: &[String]) -> Option<u64> {
        self.describe(path_names)
            .map(|description| description.logical_length_bytes)
    }

    /// Overlay dirty spool bytes onto `output_slice`, whose first byte
    /// stands at `start_offset_byte_count`. Does nothing when no spool
    /// exists for the path.
    pub(crate) fn overlay_into(
        &self,
        path_names: &[String],
        start_offset_byte_count: u64,
        end_offset_byte_count: u64,
        output_slice: &mut [u8],
    ) -> io::Result<bool> {
        let _path_guard = self.path_guard(path_names);
        let Some(spool_file) = self.find_file(path_names) else {
            return Ok(false);
        };
        let log = spool_file
            .log
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        log.overlay_into(start_offset_byte_count, end_offset_byte_count, output_slice)?;
        Ok(true)
    }

    /// Take the snapshot of one path's spooled write and its log end
    /// offset, without removing the spool.
    #[cfg(test)]
    pub(crate) fn snapshot(
        &self,
        path_names: &[String],
    ) -> Option<Result<(FinishedWrite, u64), io::Error>> {
        let _path_guard = self.path_guard(path_names);
        self.snapshot_unlocked(path_names)
    }

    fn snapshot_unlocked(
        &self,
        path_names: &[String],
    ) -> Option<Result<(FinishedWrite, u64), io::Error>> {
        let spool_file = self.find_file(path_names)?;
        let meta = spool_file
            .meta
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let log = spool_file
            .log
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut snapshot = log.snapshot();
        let file_length_bytes = log.effective_file_length(meta.base_file_length_bytes);
        snapshot.file_length_bytes = file_length_bytes;
        let log_end_offset = snapshot.log_end_offset;
        let data_file = match log.try_clone_data_file() {
            Ok(data_file) => data_file,
            Err(io_error) => return Some(Err(io_error)),
        };
        Some(Ok((
            FinishedWrite {
                path_names: meta.path_names,
                base_version: meta.base_version,
                base_file_length_bytes: meta.base_file_length_bytes,
                file_length_bytes,
                snapshot,
                data_file,
            },
            log_end_offset,
        )))
    }

    /// Finish one spooled path: give its finished write to `finish`,
    /// then clear the spool only when `finish` returned success.
    /// Returns whether a spool existed.
    pub(crate) fn finish_path<Finish, FinishError>(
        &self,
        path_names: &[String],
        finish: Finish,
    ) -> Result<bool, SpoolFinishError<FinishError>>
    where
        Finish: FnOnce(FinishedWrite) -> Result<(), FinishError>,
    {
        let _path_guard = self.path_guard(path_names);
        let snapshot = match self.snapshot_unlocked(path_names) {
            None => return Ok(false),
            Some(Err(io_error)) => return Err(SpoolFinishError::Snapshot(io_error)),
            Some(Ok((finished_write, _))) => finished_write,
        };
        finish(snapshot).map_err(SpoolFinishError::Finish)?;
        self.clear_unlocked(path_names);
        Ok(true)
    }

    /// Finish every spooled path in path order. A failed snapshot or
    /// callback leaves that spool on disk.
    pub(crate) fn drain<Finish, FinishError>(
        &self,
        mut finish: Finish,
    ) -> Result<(), SpoolFinishError<FinishError>>
    where
        Finish: FnMut(FinishedWrite) -> Result<(), FinishError>,
    {
        let path_names_list: Vec<Vec<String>> = self
            .files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .keys()
            .cloned()
            .collect();
        for path_names in path_names_list {
            self.finish_path(&path_names, &mut finish)?;
        }
        Ok(())
    }

    /// Remove the spool of `path_names` and its files.
    fn clear_unlocked(&self, path_names: &[String]) {
        let removed = self
            .files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(path_names);
        if let Some(spool_file) = removed {
            let _ = std::fs::remove_file(&spool_file.meta_file_path);
            let _ = std::fs::remove_file(&spool_file.data_file_path);
        }
    }

    /// Update the base version and base length after a save, keeping
    /// writes that arrived during the send. Removes the spool when
    /// nothing remains.
    pub(crate) fn rebase_after_save(
        &self,
        path_names: &[String],
        sent_log_end_offset: u64,
        sent_file_length_bytes: u64,
        new_version: &str,
    ) -> io::Result<()> {
        let _path_guard = self.path_guard(path_names);
        let Some(spool_file) = self.find_file(path_names) else {
            return Ok(());
        };
        let has_remaining = {
            let mut log = spool_file
                .log
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            log.rebase_after_save(sent_log_end_offset, sent_file_length_bytes)?
        };
        if !has_remaining {
            self.clear_unlocked(path_names);
            return Ok(());
        }
        let updated_meta = {
            let mut meta = spool_file
                .meta
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            meta.base_version = new_version.to_string();
            meta.base_file_length_bytes = sent_file_length_bytes;
            meta.clone()
        };
        write_meta_file(&spool_file.meta_file_path, &updated_meta)
    }
}

fn read_meta_file(meta_file_path: &Path) -> io::Result<SpoolMeta> {
    let meta_bytes = std::fs::read(meta_file_path)?;
    serde_json::from_slice(&meta_bytes).map_err(|json_error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the spool meta did not decode: {json_error}"),
        )
    })
}

fn write_meta_file(meta_file_path: &Path, meta: &SpoolMeta) -> io::Result<()> {
    let meta_bytes = serde_json::to_vec(meta).map_err(|json_error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the spool meta did not encode: {json_error}"),
        )
    })?;
    let new_meta_path = meta_file_path.with_extension("meta.new");
    let mut create_options = OpenOptions::new();
    create_options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        create_options.mode(0o600);
    }
    let mut meta_file = create_options.open(&new_meta_path)?;
    use std::io::Write;
    meta_file.write_all(&meta_bytes)?;
    meta_file.sync_all()?;
    std::fs::rename(&new_meta_path, meta_file_path)?;
    if let Some(parent_path) = meta_file_path.parent() {
        sync_directory(parent_path)?;
    }
    Ok(())
}

fn sync_directory(folder_path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(folder_path)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = folder_path;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
