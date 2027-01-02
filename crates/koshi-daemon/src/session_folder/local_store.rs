//! The local store: the viewer's own files inside a session folder.
//! These files never go to desk. The store holds at most 100 MiB.
//!
//! Only a macOS viewer keeps files here: `._*`, `.DS_Store` and
//! `.metadata_never_index` ([`is_viewer_own_name`]), and only while desk has
//! no entry of that name.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use koshi_ipc::file_service::{EntryTimes, FileEntryKind, FileServiceAttributes, FileServiceEntry};
use serde::{Deserialize, Serialize};

use super::write_log::compute_unix_nanoseconds;

/// The byte limit of one session folder's local store: 100 MiB.
pub(crate) const MAX_LOCAL_STORE_BYTE_COUNT: u64 = 100 * 1024 * 1024;

/// Why a local store call failed.
#[derive(Debug)]
pub(crate) enum LocalStoreError {
    /// The file already exists.
    AlreadyExists,
    /// The file does not exist.
    NotFound,
    /// The write would pass the store's 100 MiB limit.
    NoSpace,
    /// Reading or writing the store failed.
    Io(io::Error),
}

impl From<io::Error> for LocalStoreError {
    fn from(io_error: io::Error) -> Self {
        LocalStoreError::Io(io_error)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct LocalMeta {
    path_names: Vec<String>,
    unix_mode: u32,
}

struct LocalFileState {
    file: File,
    revision: u64,
    byte_count: u64,
}

struct LocalFile {
    file_number: u64,
    meta: Mutex<LocalMeta>,
    local_file_state: Mutex<LocalFileState>,
    meta_file_path: PathBuf,
    data_file_path: PathBuf,
}

/// The local store of one session folder.
pub(crate) struct LocalStore {
    folder_path: PathBuf,
    files_by_path: Mutex<BTreeMap<Vec<String>, Arc<LocalFile>>>,
    total_byte_count: Mutex<u64>,
    creation_lock: Mutex<()>,
    next_file_number: Mutex<u64>,
}

/// Whether `entry_name` is a name that the viewer's own system makes, which
/// the viewer keeps in the local store while desk has no entry of that name.
/// On macOS: `._*`, `.DS_Store` and `.metadata_never_index`, the last two
/// in any case. On every other system: no name.
pub(crate) fn is_viewer_own_name(entry_name: &str) -> bool {
    cfg!(target_os = "macos")
        && (entry_name.starts_with("._")
            || entry_name.eq_ignore_ascii_case(".ds_store")
            || entry_name.eq_ignore_ascii_case(".metadata_never_index"))
}

impl LocalStore {
    /// Open the local store in `folder_path` and load its files.
    pub(crate) fn open(folder_path: &Path) -> io::Result<LocalStore> {
        koshi_paths::ensure_private_directory(folder_path)?;
        let mut files_by_path = BTreeMap::new();
        let mut highest_file_number = 0u64;
        let mut total_byte_count = 0u64;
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
            let meta = match read_local_meta_file(&meta_file_path) {
                Ok(meta) => meta,
                Err(_) => continue,
            };
            let file = match OpenOptions::new()
                .read(true)
                .write(true)
                .open(&data_file_path)
            {
                Ok(file) => file,
                Err(_) => continue,
            };
            let byte_count = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
            total_byte_count += byte_count;
            files_by_path.insert(
                meta.path_names.clone(),
                Arc::new(LocalFile {
                    file_number,
                    meta: Mutex::new(meta),
                    local_file_state: Mutex::new(LocalFileState {
                        file,
                        revision: 1,
                        byte_count,
                    }),
                    meta_file_path,
                    data_file_path,
                }),
            );
        }
        Ok(LocalStore {
            folder_path: folder_path.to_path_buf(),
            files_by_path: Mutex::new(files_by_path),
            total_byte_count: Mutex::new(total_byte_count),
            creation_lock: Mutex::new(()),
            next_file_number: Mutex::new(highest_file_number + 1),
        })
    }

    fn find_file(&self, path_names: &[String]) -> Option<Arc<LocalFile>> {
        self.files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(path_names)
            .cloned()
    }

    /// Create an empty local file with `unix_mode`.
    pub(crate) fn create(
        &self,
        path_names: &[String],
        unix_mode: u32,
    ) -> Result<FileServiceAttributes, LocalStoreError> {
        let _creation_guard = self
            .creation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if self.find_file(path_names).is_some() {
            return Err(LocalStoreError::AlreadyExists);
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
        let meta = LocalMeta {
            path_names: path_names.to_vec(),
            unix_mode,
        };
        write_local_meta_file(&meta_file_path, &meta)?;
        let file = create_private_file(&data_file_path)?;
        let file_entry = Arc::new(LocalFile {
            file_number,
            meta: Mutex::new(meta.clone()),
            local_file_state: Mutex::new(LocalFileState {
                file,
                revision: 1,
                byte_count: 0,
            }),
            meta_file_path,
            data_file_path,
        });
        self.files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(path_names.to_vec(), file_entry.clone());
        Ok(local_file_attributes(&file_entry))
    }

    /// Remove the local file at `path_names` and its files on disk.
    pub(crate) fn remove(&self, path_names: &[String]) -> Result<(), LocalStoreError> {
        let _creation_guard = self
            .creation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let removed_file = self
            .files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(path_names)
            .cloned()
            .ok_or(LocalStoreError::NotFound)?;
        std::fs::remove_file(&removed_file.data_file_path)?;
        std::fs::remove_file(&removed_file.meta_file_path)?;
        let byte_count = removed_file
            .local_file_state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .byte_count;
        {
            let mut total_byte_count = self
                .total_byte_count
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            *total_byte_count = total_byte_count.saturating_sub(byte_count);
        }
        self.files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(path_names);
        Ok(())
    }

    /// Move every local file under `from_path_names` to `to_path_names`,
    /// rewriting each file's stored path.
    pub(crate) fn rename_subtree(
        &self,
        from_path_names: &[String],
        to_path_names: &[String],
    ) -> Result<(), LocalStoreError> {
        let _creation_guard = self
            .creation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let moved_files: Vec<(Vec<String>, Vec<String>, Arc<LocalFile>)> = {
            let files_by_path = self
                .files_by_path
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            files_by_path
                .iter()
                .filter(|(path_names, _)| path_names.starts_with(from_path_names))
                .map(|(path_names, local_file)| {
                    let new_path_names =
                        super::map_path_under(path_names, from_path_names, to_path_names);
                    (path_names.clone(), new_path_names, Arc::clone(local_file))
                })
                .collect()
        };
        for (_, new_path_names, local_file) in &moved_files {
            let mut meta = local_file
                .meta
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let mut updated_meta = meta.clone();
            updated_meta.path_names = new_path_names.clone();
            write_local_meta_file(&local_file.meta_file_path, &updated_meta)?;
            *meta = updated_meta;
        }
        let mut files_by_path = self
            .files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        for (old_path_names, new_path_names, local_file) in moved_files {
            files_by_path.remove(&old_path_names);
            files_by_path.insert(new_path_names, local_file);
        }
        Ok(())
    }

    /// Whether moving `from_path_names` to `to_path_names` would replace
    /// a local file that is not part of the move.
    pub(crate) fn has_rename_collision(
        &self,
        from_path_names: &[String],
        to_path_names: &[String],
    ) -> bool {
        let files_by_path = self
            .files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        files_by_path.keys().any(|existing_path_names| {
            existing_path_names.starts_with(to_path_names)
                && !existing_path_names.starts_with(from_path_names)
        })
    }

    /// Remove every local file under `path_names` from memory and disk.
    pub(crate) fn remove_subtree(&self, path_names: &[String]) -> Result<(), LocalStoreError> {
        let _creation_guard = self
            .creation_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let removed_files: Vec<(Vec<String>, Arc<LocalFile>)> = {
            let files_by_path = self
                .files_by_path
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            files_by_path
                .iter()
                .filter(|(existing_path_names, _)| existing_path_names.starts_with(path_names))
                .map(|(existing_path_names, local_file)| {
                    (existing_path_names.clone(), Arc::clone(local_file))
                })
                .collect()
        };
        for (_, local_file) in &removed_files {
            std::fs::remove_file(&local_file.data_file_path)?;
            std::fs::remove_file(&local_file.meta_file_path)?;
        }
        let mut files_by_path = self
            .files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut total_removed_byte_count = 0u64;
        for (existing_path_names, local_file) in removed_files {
            total_removed_byte_count = total_removed_byte_count.saturating_add(
                local_file
                    .local_file_state
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .byte_count,
            );
            files_by_path.remove(&existing_path_names);
        }
        drop(files_by_path);
        let mut total_byte_count = self
            .total_byte_count
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *total_byte_count = total_byte_count.saturating_sub(total_removed_byte_count);
        Ok(())
    }

    /// The attributes of the local file at `path_names`, when it exists.
    pub(crate) fn lookup(&self, path_names: &[String]) -> Option<FileServiceAttributes> {
        let local_file = self.find_file(path_names)?;
        Some(local_file_attributes(&local_file))
    }

    /// Read bytes from a local file into `output_bytes`.
    pub(crate) fn read(
        &self,
        path_names: &[String],
        start_offset_byte_count: u64,
        byte_count: u64,
        output_bytes: &mut Vec<u8>,
    ) -> Result<(), LocalStoreError> {
        let local_file = self
            .find_file(path_names)
            .ok_or(LocalStoreError::NotFound)?;
        let local_file_state = local_file
            .local_file_state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let end_offset = start_offset_byte_count
            .saturating_add(byte_count)
            .min(local_file_state.byte_count);
        if start_offset_byte_count >= end_offset {
            return Ok(());
        }
        let read_byte_count = (end_offset - start_offset_byte_count) as usize;
        let mut buffer = vec![0u8; read_byte_count];
        read_exact_at(&local_file_state.file, start_offset_byte_count, &mut buffer)?;
        output_bytes.extend_from_slice(&buffer);
        Ok(())
    }

    /// Write bytes at `start_offset_byte_count`, extending the file with
    /// zeros when the write passes the current length.
    pub(crate) fn write(
        &self,
        path_names: &[String],
        start_offset_byte_count: u64,
        bytes: &[u8],
    ) -> Result<(), LocalStoreError> {
        let local_file = self
            .find_file(path_names)
            .ok_or(LocalStoreError::NotFound)?;
        let mut local_file_state = local_file
            .local_file_state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let end_offset = start_offset_byte_count.saturating_add(bytes.len() as u64);
        let previous_byte_count = local_file_state.byte_count;
        let growth = end_offset.saturating_sub(previous_byte_count);
        self.reserve_growth(growth)?;
        if end_offset > previous_byte_count {
            if let Err(io_error) = local_file_state.file.set_len(end_offset) {
                self.release_growth(growth);
                return Err(LocalStoreError::Io(io_error));
            }
        }
        if let Err(io_error) =
            write_all_at(&mut local_file_state.file, start_offset_byte_count, bytes)
        {
            if end_offset > previous_byte_count {
                match local_file_state.file.set_len(previous_byte_count) {
                    Ok(()) => self.release_growth(growth),
                    Err(_) => {
                        local_file_state.byte_count = end_offset;
                        local_file_state.revision += 1;
                    }
                }
            }
            return Err(LocalStoreError::Io(io_error));
        }
        local_file_state.byte_count = local_file_state.byte_count.max(end_offset);
        local_file_state.revision += 1;
        Ok(())
    }

    /// Give a local file each time that `entry_times` holds.
    pub(crate) fn set_times(
        &self,
        path_names: &[String],
        entry_times: EntryTimes,
    ) -> Result<(), LocalStoreError> {
        let local_file = self
            .find_file(path_names)
            .ok_or(LocalStoreError::NotFound)?;
        let local_file_state = super::lock(&local_file.local_file_state);
        crate::file_service::write::set_times_of_opened_file(&local_file_state.file, entry_times)
            .map_err(LocalStoreError::Io)
    }

    /// Set the mode of a local file to `unix_mode`.
    pub(crate) fn set_unix_mode(
        &self,
        path_names: &[String],
        unix_mode: u32,
    ) -> Result<(), LocalStoreError> {
        let local_file = self
            .find_file(path_names)
            .ok_or(LocalStoreError::NotFound)?;
        let mut meta = local_file
            .meta
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut updated_meta = meta.clone();
        updated_meta.unix_mode = unix_mode & 0o777;
        write_local_meta_file(&local_file.meta_file_path, &updated_meta)?;
        *meta = updated_meta;
        Ok(())
    }

    /// Truncate or extend a local file to `new_length`.
    pub(crate) fn truncate(
        &self,
        path_names: &[String],
        new_length: u64,
    ) -> Result<(), LocalStoreError> {
        let local_file = self
            .find_file(path_names)
            .ok_or(LocalStoreError::NotFound)?;
        let mut local_file_state = local_file
            .local_file_state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let previous_byte_count = local_file_state.byte_count;
        let growth = new_length.saturating_sub(previous_byte_count);
        self.reserve_growth(growth)?;
        if let Err(io_error) = local_file_state.file.set_len(new_length) {
            self.release_growth(growth);
            return Err(LocalStoreError::Io(io_error));
        }
        if previous_byte_count > new_length {
            self.release_growth(previous_byte_count - new_length);
        }
        local_file_state.byte_count = new_length;
        local_file_state.revision += 1;
        Ok(())
    }

    fn reserve_growth(&self, growth: u64) -> Result<(), LocalStoreError> {
        let mut total_byte_count = self
            .total_byte_count
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let new_total = total_byte_count.saturating_add(growth);
        if new_total > MAX_LOCAL_STORE_BYTE_COUNT {
            return Err(LocalStoreError::NoSpace);
        }
        *total_byte_count = new_total;
        Ok(())
    }

    fn release_growth(&self, growth: u64) {
        let mut total_byte_count = self
            .total_byte_count
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *total_byte_count = total_byte_count.saturating_sub(growth);
    }

    /// The path of every local file, in path order.
    pub(crate) fn list_file_paths(&self) -> Vec<Vec<String>> {
        self.files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    /// List the direct children of `parent_path_names`.
    pub(crate) fn list_children(&self, parent_path_names: &[String]) -> Vec<FileServiceEntry> {
        let files: Vec<Arc<LocalFile>> = self
            .files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .cloned()
            .collect();
        files
            .into_iter()
            .filter_map(|local_file| {
                let path_names = local_file
                    .meta
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .path_names
                    .clone();
                if path_names.len() != parent_path_names.len() + 1
                    || !path_names.starts_with(parent_path_names)
                {
                    return None;
                }
                Some(FileServiceEntry {
                    entry_name: path_names.last().cloned().unwrap_or_default(),
                    attributes: local_file_attributes(&local_file),
                })
            })
            .collect()
    }

    /// Delete every local file and empty the store.
    pub(crate) fn clear(&self) {
        let removed_files: Vec<Arc<LocalFile>> = self
            .files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .cloned()
            .collect();
        self.files_by_path
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
        *self
            .total_byte_count
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = 0;
        for local_file in removed_files {
            let _ = std::fs::remove_file(&local_file.meta_file_path);
            let _ = std::fs::remove_file(&local_file.data_file_path);
        }
    }
}

fn local_file_attributes(local_file: &LocalFile) -> FileServiceAttributes {
    let local_file_state = local_file
        .local_file_state
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let modified_time_unix_ns = local_file_state
        .file
        .metadata()
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .map_or(0, compute_unix_nanoseconds);
    FileServiceAttributes {
        entry_kind: FileEntryKind::RegularFile,
        file_length_bytes: local_file_state.byte_count,
        file_version: format!(
            "local-{}-{}",
            local_file.file_number, local_file_state.revision
        ),
        entry_identity_key: format!("local-{}", local_file.file_number),
        unix_mode: local_file
            .meta
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .unix_mode,
        modified_time_unix_ns,
    }
}

fn create_private_file(data_file_path: &Path) -> io::Result<File> {
    let mut open_options = OpenOptions::new();
    open_options
        .create(true)
        .truncate(true)
        .read(true)
        .write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_options.mode(0o600);
    }
    open_options.open(data_file_path)
}

fn write_all_at(file: &mut File, offset: u64, bytes: &[u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(bytes)
}

#[cfg(unix)]
fn read_exact_at(file: &File, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut read_so_far = 0usize;
    while read_so_far < bytes.len() {
        let count = file.read_at(&mut bytes[read_so_far..], offset + read_so_far as u64)?;
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the local file ended early",
            ));
        }
        read_so_far += count;
    }
    Ok(())
}

#[cfg(windows)]
fn read_exact_at(file: &File, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut read_so_far = 0usize;
    while read_so_far < bytes.len() {
        let count = file.seek_read(&mut bytes[read_so_far..], offset + read_so_far as u64)?;
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the local file ended early",
            ));
        }
        read_so_far += count;
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn read_exact_at(file: &File, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
    let mut clone = file.try_clone()?;
    clone.seek(SeekFrom::Start(offset))?;
    clone.read_exact(bytes)
}

fn read_local_meta_file(meta_file_path: &Path) -> io::Result<LocalMeta> {
    let meta_bytes = std::fs::read(meta_file_path)?;
    serde_json::from_slice(&meta_bytes).map_err(|json_error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the local store meta did not decode: {json_error}"),
        )
    })
}

fn write_local_meta_file(meta_file_path: &Path, meta: &LocalMeta) -> io::Result<()> {
    let meta_bytes = serde_json::to_vec(meta).map_err(|json_error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the local store meta did not encode: {json_error}"),
        )
    })?;
    let new_meta_path = meta_file_path.with_extension("meta.new");
    let mut open_options = OpenOptions::new();
    open_options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_options.mode(0o600);
    }
    let mut meta_file = open_options.open(&new_meta_path)?;
    meta_file.write_all(&meta_bytes)?;
    meta_file.sync_all()?;
    std::fs::rename(&new_meta_path, meta_file_path)
}

#[cfg(test)]
mod tests;
