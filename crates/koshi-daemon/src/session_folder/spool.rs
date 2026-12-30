//! The write spool: bytes an app wrote through a session folder to a
//! file it has not closed or synced. One spool file per desk path,
//! held on the viewer's disk until a sync moves it to the outbox. Each
//! spool pair stores metadata in `<n>.meta` and log bytes in `<n>.data`.
//! Open deletes a data file with no meta file. Open deletes a meta file
//! with no data file. A pair whose meta does not decode or whose log
//! does not open stays on disk and lists as unreadable.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use koshi_ipc::file_service::EntryTimes;
use koshi_storage::disk_sync::{sync_file, SyncStrength};
use serde::{Deserialize, Serialize};

use super::write_log::{LogCommit, LogSnapshot, WriteLog, WriteLogError};

const PATH_GUARD_SHARD_COUNT: usize = 64;

/// One finished write: the full ranges relative to `base_version` and
/// where their bytes stand in the spooled log file.
#[derive(Debug)]
pub(crate) struct FinishedWrite {
    pub path_names: Vec<String>,
    pub base_version: String,
    pub base_file_length_bytes: u64,
    /// The permission bits of the file the write started from. `None` when
    /// they are not known.
    pub base_unix_mode: Option<u32>,
    pub file_length_bytes: u64,
    pub snapshot: LogSnapshot,
    pub data_file: File,
}

impl FinishedWrite {
    /// Whether the write changes a byte or the length of the file.
    pub(crate) fn has_new_content(&self) -> bool {
        !self.snapshot.ranges.is_empty() || self.file_length_bytes != self.base_file_length_bytes
    }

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
pub(crate) struct SpoolMeta {
    pub(crate) path_names: Vec<String>,
    pub(crate) base_version: String,
    pub(crate) base_file_length_bytes: u64,
    /// The permission bits of the file at the base version. `None` when they
    /// are not known.
    pub(crate) base_unix_mode: Option<u32>,
}

/// A change of one file on desk that gave its bytes another version: a rename
/// or a mode change.
pub(crate) struct BaseReplacement<'a> {
    pub(crate) replaced_version: &'a str,
    pub(crate) new_version: &'a str,
    /// The permission bits of the file after the change.
    pub(crate) new_unix_mode: u32,
}

/// One spool file pair whose meta or data file could not be read.
pub(crate) struct UnreadableSpoolFile {
    /// The path of the spool meta file.
    pub(crate) meta_file_path: PathBuf,
    /// The path of the spool data file.
    pub(crate) data_file_path: PathBuf,
    /// The decoded meta, when the meta file decoded.
    pub(crate) spool_meta: Option<SpoolMeta>,
    /// Why the spool file pair could not be read.
    pub(crate) reason_text: String,
}

/// The description of one spooled path used by reads and attributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpoolDescription {
    pub base_version: String,
    pub base_file_length_bytes: u64,
    pub base_unix_mode: Option<u32>,
    pub logical_length_bytes: u64,
}

struct SpoolFile {
    file_number: u64,
    meta: Mutex<SpoolMeta>,
    log: Mutex<WriteLog>,
    meta_file_path: PathBuf,
    data_file_path: PathBuf,
}

/// The spool of one session folder. The map key is the stored path.
pub(crate) struct Spool {
    folder_path: PathBuf,
    files_by_path: Mutex<BTreeMap<Vec<String>, Arc<SpoolFile>>>,

    next_file_number: Mutex<u64>,
    path_guards: Vec<Mutex<()>>,
    /// How many calls ran that end a spool, or give it another path or another
    /// base version.
    base_change_count: AtomicU64,
}

/// Adds 1 to the count when it drops.
struct BaseChangeEnd<'a> {
    base_change_count: &'a AtomicU64,
}

impl Drop for BaseChangeEnd<'_> {
    fn drop(&mut self) {
        self.base_change_count.fetch_add(1, Ordering::SeqCst);
    }
}

impl Spool {
    /// Open the spool in `folder_path`, creating the folder mode 0700.
    /// Open scans file numbers from both `.meta` and `.data` names. Open
    /// deletes a `.data` file with no `.meta` file. Open deletes a
    /// `.meta` file with no `.data` file. A pair whose meta or data file
    /// cannot be read stays on disk and returns in the second value.
    pub(crate) fn open(folder_path: &Path) -> io::Result<(Spool, Vec<UnreadableSpoolFile>)> {
        koshi_paths::ensure_private_directory(folder_path)?;
        let mut files_by_path = BTreeMap::new();
        let mut unreadable_spool_files = Vec::new();
        let mut highest_file_number = 0u64;
        for file_number in list_pair_file_numbers(folder_path)? {
            highest_file_number = highest_file_number.max(file_number);
            let meta_file_path = folder_path.join(format!("{file_number}.meta"));
            let data_file_path = folder_path.join(format!("{file_number}.data"));
            let has_meta = meta_file_path.try_exists()?;
            let has_data = data_file_path.try_exists()?;
            if !has_meta && !has_data {
                continue;
            }
            if has_data && !has_meta {
                std::fs::remove_file(&data_file_path)?;
                tracing::warn!(
                    "the spool deleted a data file with no meta file: file number {file_number}"
                );
                continue;
            }
            if has_meta && !has_data {
                std::fs::remove_file(&meta_file_path)?;
                tracing::warn!(
                    "the spool deleted a meta file with no data file: file number {file_number}"
                );
                continue;
            }
            let meta = match read_meta_file(&meta_file_path) {
                Ok(meta) => meta,
                Err(read_error) => {
                    unreadable_spool_files.push(UnreadableSpoolFile {
                        meta_file_path,
                        data_file_path,
                        spool_meta: None,
                        reason_text: format!("the spool meta could not be read: {read_error}"),
                    });
                    continue;
                }
            };
            let log = match WriteLog::open(data_file_path.clone()) {
                Ok(log) => log,
                Err(read_error) => {
                    unreadable_spool_files.push(UnreadableSpoolFile {
                        meta_file_path,
                        data_file_path,
                        spool_meta: Some(meta),
                        reason_text: format!("the spool data could not be read: {read_error}"),
                    });
                    continue;
                }
            };
            if files_by_path.contains_key(&meta.path_names) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "two spool files name the same path",
                ));
            }
            files_by_path.insert(
                meta.path_names.clone(),
                Arc::new(SpoolFile {
                    file_number,
                    meta: Mutex::new(meta),
                    log: Mutex::new(log),
                    meta_file_path,
                    data_file_path,
                }),
            );
        }
        Ok((
            Spool {
                folder_path: folder_path.to_path_buf(),
                files_by_path: Mutex::new(files_by_path),

                next_file_number: Mutex::new(highest_file_number + 1),
                path_guards: (0..PATH_GUARD_SHARD_COUNT)
                    .map(|_| Mutex::new(()))
                    .collect(),
                base_change_count: AtomicU64::new(0),
            },
            unreadable_spool_files,
        ))
    }

    /// A number that is higher after each call that ended a spool, or gave it
    /// another path or another base version, also after a call that failed.
    pub(crate) fn read_base_change_count(&self) -> u64 {
        self.base_change_count.load(Ordering::SeqCst)
    }

    /// Count one base change at the end of the caller, on each way out.
    fn count_base_change_at_end(&self) -> BaseChangeEnd<'_> {
        BaseChangeEnd {
            base_change_count: &self.base_change_count,
        }
    }

    /// Lock every path shard. The caller holds the guards until the
    /// subtree state change ends.
    pub(super) fn lock_all_path_guards(&self) -> Vec<MutexGuard<'_, ()>> {
        self.path_guards
            .iter()
            .map(|path_guard| {
                path_guard
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
            })
            .collect()
    }

    pub(super) fn path_guard(&self, path_names: &[String]) -> MutexGuard<'_, ()> {
        super::lock(&self.path_guards[find_path_guard_index(path_names)])
    }

    /// Lock the shards of both paths, in the order of
    /// [`lock_all_path_guards`](Self::lock_all_path_guards). Two paths of one
    /// shard give one guard.
    pub(super) fn lock_two_path_guards(
        &self,
        first_path_names: &[String],
        second_path_names: &[String],
    ) -> Vec<MutexGuard<'_, ()>> {
        BTreeSet::from([first_path_names, second_path_names].map(find_path_guard_index))
            .into_iter()
            .map(|guard_index| super::lock(&self.path_guards[guard_index]))
            .collect()
    }

    fn append(
        &self,
        path_names: &[String],
        base_version: &str,
        base_file_length_bytes: u64,
        base_unix_mode: Option<u32>,
        append_edit: impl FnOnce(&mut LogCommit<'_>) -> Result<(), WriteLogError>,
    ) -> Result<(), WriteLogError> {
        if let Some(existing) = self.find_file(path_names) {
            return super::lock(&existing.log).commit_append(append_edit, || Ok(()));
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
            base_unix_mode,
        };
        let mut log = WriteLog::create(data_file_path.clone())?;
        if let Err(append_error) = log.commit_append(append_edit, || {
            write_meta_file(&meta_file_path, &meta)?;
            if let Err(sync_error) = sync_directory(&self.folder_path, SyncStrength::Ordered) {
                std::fs::remove_file(&meta_file_path)?;
                return Err(sync_error);
            }
            Ok(())
        }) {
            std::fs::remove_file(&data_file_path)?;
            return Err(append_error);
        }
        let spool_file = Arc::new(SpoolFile {
            file_number,
            meta: Mutex::new(meta),
            log: Mutex::new(log),
            meta_file_path,
            data_file_path,
        });
        self.files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(path_names.to_vec(), spool_file);

        Ok(())
    }

    fn find_file(&self, path_names: &[String]) -> Option<Arc<SpoolFile>> {
        self.files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(path_names)
            .cloned()
    }

    /// Append and sync a write while the caller holds the path guard.
    pub(crate) fn write(
        &self,
        path_names: &[String],
        base_version: &str,
        base_file_length_bytes: u64,
        base_unix_mode: Option<u32>,
        start_offset_byte_count: u64,
        bytes: &[u8],
    ) -> Result<(), WriteLogError> {
        self.append(
            path_names,
            base_version,
            base_file_length_bytes,
            base_unix_mode,
            |log| {
                log.append_write(
                    start_offset_byte_count,
                    bytes,
                    base_file_length_bytes,
                    &self.folder_path,
                )
            },
        )
    }

    /// Set and sync the length while the caller holds the path guard.
    pub(crate) fn truncate(
        &self,
        path_names: &[String],
        base_version: &str,
        base_file_length_bytes: u64,
        base_unix_mode: Option<u32>,
        new_length: u64,
    ) -> Result<(), WriteLogError> {
        self.append(
            path_names,
            base_version,
            base_file_length_bytes,
            base_unix_mode,
            |log| log.append_truncate(new_length, base_file_length_bytes, &self.folder_path),
        )
    }

    /// Append and sync times while the caller holds the path guard.
    pub(crate) fn set_times(
        &self,
        path_names: &[String],
        base_version: &str,
        base_file_length_bytes: u64,
        base_unix_mode: Option<u32>,
        entry_times: EntryTimes,
    ) -> Result<(), WriteLogError> {
        self.append(
            path_names,
            base_version,
            base_file_length_bytes,
            base_unix_mode,
            |log| log.append_times(entry_times, &self.folder_path),
        )
    }

    /// The modification time that the spool for `path_names` gives its file
    /// ([`WriteLog::find_modified_time`]).
    pub(crate) fn find_modified_time(&self, path_names: &[String]) -> Option<i64> {
        let spool_file = self.find_file(path_names)?;
        let modified_time = super::lock(&spool_file.log).find_modified_time();
        modified_time
    }

    /// Describe the spool for `path_names`, when one exists.
    pub(crate) fn describe(&self, path_names: &[String]) -> Option<SpoolDescription> {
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
            base_unix_mode: meta.base_unix_mode,
            logical_length_bytes,
        })
    }

    /// Whether the unfinished write to `path_names` started from
    /// `file_version`.
    pub(crate) fn is_base_version(&self, path_names: &[String], file_version: &str) -> bool {
        self.find_file(path_names)
            .is_some_and(|spool_file| super::lock(&spool_file.meta).base_version == file_version)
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
    ) -> io::Result<()> {
        let Some(spool_file) = self.find_file(path_names) else {
            return Ok(());
        };
        let log = spool_file
            .log
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        log.overlay_into(start_offset_byte_count, end_offset_byte_count, output_slice)
    }

    /// Push the covered ranges of the spool log for `path_names` within
    /// `[start_offset_byte_count, end_offset_byte_count)`. Does nothing
    /// when no spool exists for the path.
    pub(crate) fn append_covered_ranges(
        &self,
        path_names: &[String],
        start_offset_byte_count: u64,
        end_offset_byte_count: u64,
        covered_ranges: &mut Vec<std::ops::Range<u64>>,
    ) {
        let Some(spool_file) = self.find_file(path_names) else {
            return;
        };
        let log = spool_file
            .log
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        log.append_covered_ranges(
            start_offset_byte_count,
            end_offset_byte_count,
            covered_ranges,
        );
    }

    /// Snapshot the write while the caller holds the path guard.
    fn snapshot(&self, path_names: &[String]) -> Option<Result<FinishedWrite, io::Error>> {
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
        let data_file = match log.try_clone_data_file() {
            Ok(data_file) => data_file,
            Err(io_error) => return Some(Err(io_error)),
        };
        Some(Ok(FinishedWrite {
            path_names: meta.path_names,
            base_version: meta.base_version,
            base_file_length_bytes: meta.base_file_length_bytes,
            base_unix_mode: meta.base_unix_mode,
            file_length_bytes: log.effective_file_length(meta.base_file_length_bytes),
            snapshot: log.snapshot(),
            data_file,
        }))
    }

    /// Finish one spooled path: give its finished write to `finish`,
    /// then clear the spool only when `finish` returned success.
    /// Returns whether a spool existed. The caller holds the path guard.
    pub(crate) fn finish_path<Finish, FinishError>(
        &self,
        path_names: &[String],
        finish: Finish,
    ) -> Result<bool, SpoolFinishError<FinishError>>
    where
        Finish: FnOnce(FinishedWrite) -> Result<(), FinishError>,
    {
        let snapshot = match self.snapshot(path_names) {
            None => return Ok(false),
            Some(Err(io_error)) => return Err(SpoolFinishError::Snapshot(io_error)),
            Some(Ok(finished_write)) => finished_write,
        };
        finish(snapshot).map_err(SpoolFinishError::Finish)?;
        self.clear_unlocked(path_names)
            .map_err(SpoolFinishError::Snapshot)?;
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
            let _path_guard = self.path_guard(&path_names);
            self.finish_path(&path_names, &mut finish)?;
        }
        Ok(())
    }

    /// The file numbers of spool entries under `to_path_names` that
    /// do not also lie under `from_path_names`.
    pub(crate) fn destination_file_numbers(
        &self,
        from_path_names: &[String],
        to_path_names: &[String],
    ) -> Vec<u64> {
        let files_by_path = self
            .files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        files_by_path
            .iter()
            .filter(|(path_names, _)| {
                path_names.starts_with(to_path_names) && !path_names.starts_with(from_path_names)
            })
            .map(|(_, spool_file)| spool_file.file_number)
            .collect()
    }

    /// The path of each spool entry under `path_names`.
    pub(crate) fn list_paths_under(&self, path_names: &[String]) -> Vec<Vec<String>> {
        super::lock(&self.files_by_path)
            .keys()
            .filter(|spooled_path_names| spooled_path_names.starts_with(path_names))
            .cloned()
            .collect()
    }

    /// Move every spool entry under `from_path_names` to `to_path_names`
    /// and remove the destination spool entries named by
    /// `replaced_file_numbers`. The entry of `from_path_names` itself takes
    /// `base_replacement` when it started from its replaced version, and
    /// keeps its base otherwise.
    pub(crate) fn rename_subtree(
        &self,
        from_path_names: &[String],
        to_path_names: &[String],
        base_replacement: &BaseReplacement<'_>,
        replaced_file_numbers: &[u64],
    ) -> io::Result<()> {
        let _base_change_end = self.count_base_change_at_end();
        let (moved_files, replaced_files) = {
            let files_by_path = self
                .files_by_path
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let moved_files: Vec<_> = files_by_path
                .iter()
                .filter(|(path_names, _)| path_names.starts_with(from_path_names))
                .map(|(path_names, spool_file)| {
                    let new_path_names =
                        super::map_path_under(path_names, from_path_names, to_path_names);
                    (path_names.clone(), new_path_names, Arc::clone(spool_file))
                })
                .collect();
            let replaced_files: Vec<_> = files_by_path
                .iter()
                .filter(|(path_names, spool_file)| {
                    path_names.starts_with(to_path_names)
                        && !path_names.starts_with(from_path_names)
                        && replaced_file_numbers.contains(&spool_file.file_number)
                })
                .map(|(path_names, spool_file)| (path_names.clone(), Arc::clone(spool_file)))
                .collect();
            (moved_files, replaced_files)
        };
        if moved_files.is_empty() && replaced_files.is_empty() {
            return Ok(());
        }
        for (_, spool_file) in &replaced_files {
            for file_path in [&spool_file.meta_file_path, &spool_file.data_file_path] {
                if let Err(remove_error) = std::fs::remove_file(file_path) {
                    if remove_error.kind() != io::ErrorKind::NotFound {
                        return Err(remove_error);
                    }
                }
            }
        }
        for (old_path_names, new_path_names, spool_file) in &moved_files {
            let mut meta = spool_file
                .meta
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let mut updated_meta = meta.clone();
            updated_meta.path_names = new_path_names.clone();
            if old_path_names.as_slice() == from_path_names
                && updated_meta.base_version == base_replacement.replaced_version
            {
                updated_meta.base_version = base_replacement.new_version.to_string();
                updated_meta.base_unix_mode = Some(base_replacement.new_unix_mode);
            }
            write_meta_file(&spool_file.meta_file_path, &updated_meta)?;
            *meta = updated_meta;
        }
        let mut files_by_path = self
            .files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        for (replaced_path_names, _) in replaced_files {
            files_by_path.remove(&replaced_path_names);
        }
        for (old_path_names, new_path_names, spool_file) in moved_files {
            files_by_path.remove(&old_path_names);
            files_by_path.insert(new_path_names, spool_file);
        }
        drop(files_by_path);
        sync_directory(&self.folder_path, SyncStrength::Durable)
    }

    /// Remove every spool entry under `path_names` from memory and disk.
    pub(crate) fn remove_subtree(&self, path_names: &[String]) -> io::Result<()> {
        let _base_change_end = self.count_base_change_at_end();
        let removed_files: Vec<(Vec<String>, Arc<SpoolFile>)> = {
            let files_by_path = self
                .files_by_path
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            files_by_path
                .iter()
                .filter(|(existing_path_names, _)| existing_path_names.starts_with(path_names))
                .map(|(existing_path_names, spool_file)| {
                    (existing_path_names.clone(), Arc::clone(spool_file))
                })
                .collect()
        };
        if removed_files.is_empty() {
            return Ok(());
        }
        for (_, spool_file) in &removed_files {
            std::fs::remove_file(&spool_file.meta_file_path)?;
            std::fs::remove_file(&spool_file.data_file_path)?;
        }
        let mut files_by_path = self
            .files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        for (existing_path_names, _) in removed_files {
            files_by_path.remove(&existing_path_names);
        }
        drop(files_by_path);
        sync_directory(&self.folder_path, SyncStrength::Durable)
    }

    /// Remove the spool after the outbox has committed its copy.
    fn clear_unlocked(&self, path_names: &[String]) -> io::Result<()> {
        let _base_change_end = self.count_base_change_at_end();
        let Some(spool_file) = self.find_file(path_names) else {
            return Ok(());
        };
        std::fs::remove_file(&spool_file.meta_file_path)?;
        super::lock(&self.files_by_path).remove(path_names);
        std::fs::remove_file(&spool_file.data_file_path)?;
        sync_directory(&self.folder_path, SyncStrength::Ordered)
    }

    /// Give the edit of `path_names` the new version and mode of
    /// `base_replacement` when it started from its replaced version. The caller
    /// holds the path guard.
    pub(super) fn replace_base_version(
        &self,
        path_names: &[String],
        base_replacement: &BaseReplacement<'_>,
    ) -> io::Result<()> {
        if !self.is_base_version(path_names, base_replacement.replaced_version) {
            return Ok(());
        }
        self.update_meta(path_names, |spool_meta| {
            spool_meta.base_version = base_replacement.new_version.to_string();
            spool_meta.base_unix_mode = Some(base_replacement.new_unix_mode);
        })
    }

    /// The outbox owns the saved bytes. The spool holds only newer
    /// edits and keeps the length they started from.
    pub(super) fn rebase_after_save(
        &self,
        path_names: &[String],
        new_version: &str,
    ) -> io::Result<()> {
        self.update_meta(path_names, |spool_meta| {
            spool_meta.base_version = new_version.to_string();
        })
    }

    /// Run `change_meta` on the meta of `path_names`, and store the meta. Does
    /// nothing without a spool of the path.
    fn update_meta(
        &self,
        path_names: &[String],
        change_meta: impl FnOnce(&mut SpoolMeta),
    ) -> io::Result<()> {
        let _base_change_end = self.count_base_change_at_end();
        let Some(spool_file) = self.find_file(path_names) else {
            return Ok(());
        };
        let mut meta = super::lock(&spool_file.meta);
        let mut updated_meta = meta.clone();
        change_meta(&mut updated_meta);
        write_meta_file(&spool_file.meta_file_path, &updated_meta)?;
        *meta = updated_meta;
        sync_directory(&self.folder_path, SyncStrength::Durable)
    }
}

/// The index of the path guard of `path_names`.
fn find_path_guard_index(path_names: &[String]) -> usize {
    let mut shard_hash = 0usize;
    for name in path_names {
        for byte in name.as_bytes() {
            shard_hash = shard_hash.wrapping_mul(31).wrapping_add(*byte as usize);
        }
        shard_hash = shard_hash.wrapping_add(1);
    }
    shard_hash % PATH_GUARD_SHARD_COUNT
}

/// The sorted numeric numbers of `<n>.meta` and `<n>.data` names in `folder_path`.
pub(super) fn list_pair_file_numbers(folder_path: &Path) -> io::Result<Vec<u64>> {
    let mut file_numbers = BTreeSet::new();
    for folder_entry in std::fs::read_dir(folder_path)? {
        let folder_entry = folder_entry?;
        let file_name = folder_entry.file_name();
        let file_name_text = file_name.to_string_lossy();
        let number_text = file_name_text
            .strip_suffix(".meta")
            .or_else(|| file_name_text.strip_suffix(".data"));
        let Some(number_text) = number_text else {
            continue;
        };
        let Ok(file_number) = number_text.parse::<u64>() else {
            continue;
        };
        file_numbers.insert(file_number);
    }
    Ok(file_numbers.into_iter().collect())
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

/// Replace the meta file at `meta_file_path` with `meta`. The file is synced as
/// [`SyncStrength::Ordered`] says. The caller syncs its folder after it.
pub(super) fn write_meta_file(meta_file_path: &Path, meta: &impl Serialize) -> io::Result<()> {
    let meta_bytes = serde_json::to_vec(meta).map_err(|json_error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the edit metadata did not encode: {json_error}"),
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
    sync_file(&meta_file, SyncStrength::Ordered)?;
    drop(meta_file);
    #[cfg(not(windows))]
    std::fs::rename(&new_meta_path, meta_file_path)?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let source: Vec<u16> = new_meta_path.as_os_str().encode_wide().chain([0]).collect();
        let destination: Vec<u16> = meta_file_path
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        // SAFETY: Both paths are NUL-terminated and live through the call.
        if unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Sync the names of the folder at `folder_path` on Unix. Does nothing on another
/// system.
pub(super) fn sync_directory(folder_path: &Path, sync_strength: SyncStrength) -> io::Result<()> {
    #[cfg(unix)]
    {
        sync_file(&File::open(folder_path)?, sync_strength)
    }
    #[cfg(not(unix))]
    {
        let _ = (folder_path, sync_strength);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
