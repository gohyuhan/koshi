//! The files and folders that a list of paths holds, in the order a transfer
//! sends them, and where each file's bytes are read from. An upload builds one
//! on the viewer machine, and a download builds one on the session machine.

use std::collections::HashSet;
use std::fs::{File, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use koshi_core::text::sanitize_reported_text;
use koshi_ipc::transfer::{
    compute_transfer_entry_byte_count, convert_file_name_to_wire_text, pick_free_name,
    validate_transfer_entries, RelativePathError, TransferEntry, TransferEntryError,
    TransferEntryKind, MAX_RELATIVE_PATH_COMPONENT_COUNT, MAX_TRANSFER_ENTRY_COUNT,
    MAX_TRANSFER_LIST_BYTE_COUNT,
};
use koshi_ipc::transport::WorkProgress;

/// Where the bytes of one entry are read from.
#[derive(Debug)]
pub(crate) enum EntrySource {
    /// A file named at the top level, opened when the inventory was built.
    /// The handle reads the file even after it is deleted.
    OpenedFile(File),
    /// A file inside a named folder, opened each time its bytes are sent.
    FolderFile(PathBuf),
    /// A folder: no bytes.
    Folder,
    /// Bytes this process holds, such as a clipboard image.
    HeldBytes(Vec<u8>),
}

/// The files and folders of one transfer, in the order the receiver creates
/// them, and where each file's bytes are read from.
#[derive(Debug)]
pub struct TransferInventory {
    /// The entries, each folder before what it holds.
    pub(crate) transfer_entries: Vec<TransferEntry>,
    /// The source of each entry, in entry order.
    pub(crate) entry_sources: Vec<EntrySource>,
    /// The sum of the entries' byte counts.
    total_byte_count: u64,
    /// The symbolic links, devices, FIFOs and sockets inside the named
    /// folders that the inventory left out.
    skipped_entry_count: u64,
    /// The bytes of the JSON that encodes `transfer_entries` as a frame
    /// carries them ([`compute_transfer_entry_byte_count`]).
    list_byte_count: usize,
}

impl TransferInventory {
    /// The entries, each folder before what it holds.
    #[must_use]
    pub fn list_transfer_entries(&self) -> &[TransferEntry] {
        &self.transfer_entries
    }

    /// The sum of the entries' byte counts.
    #[must_use]
    pub fn get_total_byte_count(&self) -> u64 {
        self.total_byte_count
    }

    /// The symbolic links, devices, FIFOs and sockets inside the named
    /// folders that the inventory left out.
    #[must_use]
    pub fn get_skipped_entry_count(&self) -> u64 {
        self.skipped_entry_count
    }
}

/// Why the named paths give no inventory.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransferInventoryError {
    /// A named path, or a folder inside one, cannot be read.
    #[error("{local_path} cannot be read: {error_detail}")]
    Unreadable {
        /// The path, filtered by [`sanitize_reported_text`].
        local_path: String,
        /// The OS error, filtered by [`sanitize_reported_text`].
        error_detail: String,
    },
    /// A named path is neither a regular file nor a folder once symbolic
    /// links are followed.
    #[error("{local_path} is not a file or a folder")]
    NotFileOrFolder {
        /// The path, filtered by [`sanitize_reported_text`].
        local_path: String,
    },
    /// A named path ends in no name: `/`, or a Windows drive root.
    #[error("{local_path} has no name to send it under")]
    NoName {
        /// The path, filtered by [`sanitize_reported_text`].
        local_path: String,
    },
    /// The named paths hold more than [`MAX_TRANSFER_ENTRY_COUNT`] files
    /// and folders.
    #[error("the paths hold more than {MAX_TRANSFER_ENTRY_COUNT} files and folders")]
    TooManyEntries,
    /// A path inside a named folder breaks a rule of
    /// [`koshi_ipc::transfer::validate_relative_path`].
    #[error("{relative_path} has a path that {path_error}")]
    PathRefused {
        /// The entry's path inside the transfer, filtered by
        /// [`sanitize_reported_text`].
        relative_path: String,
        /// The rule the path breaks.
        path_error: RelativePathError,
    },
    /// The entry list breaks another rule of [`validate_transfer_entries`].
    #[error("the file list is refused: {entry_error}")]
    InvalidEntries {
        /// The rule the list breaks.
        entry_error: TransferEntryError,
    },
    /// The entry list takes more than [`MAX_TRANSFER_LIST_BYTE_COUNT`] bytes
    /// on the wire.
    #[error(
        "the list of the files and folders takes more than {MAX_TRANSFER_LIST_BYTE_COUNT} bytes, \
         the most one transfer sends; send fewer files, or files with shorter names"
    )]
    ListTooLarge,
    /// The stop flag was set before the walk ended.
    #[error("the count of the files was stopped")]
    Stopped,
}

/// The inventory of one file named `file_name` whose bytes are
/// `file_bytes`, held in memory: no execute bit, and no modification time.
/// Example: `clipboard-20261127T100000Z.png` and the PNG bytes of a clipboard
/// image.
///
/// # Errors
/// - [`TransferInventoryError::PathRefused`] when `file_name` breaks a rule of
///   [`koshi_ipc::transfer::validate_relative_path`], such as `..`.
/// - [`TransferInventoryError::InvalidEntries`] when `file_name` names a
///   folder that the inventory does not list, such as `a/b`.
pub fn build_held_bytes_inventory(
    file_name: &str,
    file_bytes: Vec<u8>,
) -> Result<TransferInventory, TransferInventoryError> {
    let byte_count = file_bytes.len() as u64;
    let transfer_entries = vec![TransferEntry {
        relative_path: file_name.to_string(),
        entry_kind: TransferEntryKind::File,
        byte_count,
        is_owner_executable: false,
        modified_unix_ms: None,
    }];
    let list_byte_count = compute_transfer_entry_byte_count(&transfer_entries[0]) + 2;
    match validate_transfer_entries(&transfer_entries) {
        Ok(total_byte_count) => Ok(TransferInventory {
            transfer_entries,
            entry_sources: vec![EntrySource::HeldBytes(file_bytes)],
            total_byte_count,
            skipped_entry_count: 0,
            list_byte_count,
        }),
        Err(TransferEntryError::InvalidPath { path_error, .. }) => {
            Err(TransferInventoryError::PathRefused {
                relative_path: sanitize_reported_text(file_name),
                path_error,
            })
        }
        Err(entry_error) => Err(TransferInventoryError::InvalidEntries { entry_error }),
    }
}

/// The inventory of the named `local_paths`, each an absolute path to a
/// file or a folder.
///
/// - A named path that is a symbolic link is followed. A named file is
///   opened here, and the handle reads its bytes.
/// - A folder is walked depth first, its entries in name order. Inside it, a
///   symbolic link, a device, a FIFO and a socket are left out and counted.
/// - Each name is the file system's name as [`convert_file_name_to_wire_text`]
///   writes it, made unique among its siblings by [`pick_free_name`]:
///   named `/a/x.png` and `/b/x.png` become `x.png` and `x (2).png`.
/// - The owner's execute bit and the modification time come from each file's
///   metadata.
/// - `should_stop` is read before each named path and before each entry
///   inside a folder, and `work_progress` gets a step at each of those
///   reads.
///
/// # Errors
/// [`TransferInventoryError`]: a named path that cannot be read, is neither a
/// file nor a folder, or ends in no name; a folder that cannot be listed;
/// more than [`MAX_TRANSFER_ENTRY_COUNT`] entries; an entry list past
/// [`MAX_TRANSFER_LIST_BYTE_COUNT`] bytes, refused at the entry that passes it; an
/// entry list that [`validate_transfer_entries`] refuses; and
/// [`TransferInventoryError::Stopped`] once `should_stop` reads `true`.
pub fn build_transfer_inventory(
    local_paths: &[PathBuf],
    should_stop: &AtomicBool,
    work_progress: &WorkProgress,
) -> Result<TransferInventory, TransferInventoryError> {
    let mut transfer_inventory = TransferInventory {
        transfer_entries: Vec::new(),
        entry_sources: Vec::new(),
        total_byte_count: 0,
        skipped_entry_count: 0,
        list_byte_count: 1,
    };
    let mut taken_lowercase_names = HashSet::new();
    for local_path in local_paths {
        if should_stop.load(Ordering::SeqCst) {
            return Err(TransferInventoryError::Stopped);
        }
        work_progress.record_step();
        let Some(file_name) = local_path.file_name() else {
            return Err(TransferInventoryError::NoName {
                local_path: format_local_path(local_path),
            });
        };
        let relative_path = pick_free_name(
            &convert_file_name_to_wire_text(file_name),
            &taken_lowercase_names,
        );
        taken_lowercase_names.insert(relative_path.to_lowercase());
        let path_metadata = std::fs::metadata(local_path)
            .map_err(|io_error| build_unreadable(local_path, &io_error))?;
        if path_metadata.is_dir() {
            push_folder_entry(&mut transfer_inventory, relative_path.clone())?;
            add_folder_contents(
                &mut transfer_inventory,
                local_path,
                &relative_path,
                1,
                should_stop,
                work_progress,
            )?;
            continue;
        }
        if !path_metadata.is_file() {
            return Err(TransferInventoryError::NotFileOrFolder {
                local_path: format_local_path(local_path),
            });
        }
        let opened_file =
            File::open(local_path).map_err(|io_error| build_unreadable(local_path, &io_error))?;
        let file_metadata = opened_file
            .metadata()
            .map_err(|io_error| build_unreadable(local_path, &io_error))?;
        push_file_entry(
            &mut transfer_inventory,
            relative_path,
            &file_metadata,
            EntrySource::OpenedFile(opened_file),
        )?;
    }
    match validate_transfer_entries(&transfer_inventory.transfer_entries) {
        Ok(total_byte_count) => {
            transfer_inventory.total_byte_count = total_byte_count;
            Ok(transfer_inventory)
        }
        Err(TransferEntryError::InvalidPath {
            entry_index,
            path_error,
        }) => Err(TransferInventoryError::PathRefused {
            relative_path: sanitize_reported_text(
                &transfer_inventory.transfer_entries[entry_index].relative_path,
            ),
            path_error,
        }),
        Err(entry_error) => Err(TransferInventoryError::InvalidEntries { entry_error }),
    }
}

/// Add every file and folder inside `folder_path`, whose path in the transfer
/// is `folder_relative_path` with `folder_component_count` components, as
/// [`build_transfer_inventory`] states, reading `should_stop` and giving
/// `work_progress` a step before each entry, also while the folder is read. A symbolic link, a device, a FIFO
/// and a socket count as skipped as the folder is read. The read stops with
/// [`TransferInventoryError::TooManyEntries`] at the first file or folder
/// past [`MAX_TRANSFER_ENTRY_COUNT`], before the folder's entries are
/// sorted. A folder whose entries would hold more than
/// [`MAX_RELATIVE_PATH_COMPONENT_COUNT`] components is listed, and not
/// walked.
fn add_folder_contents(
    transfer_inventory: &mut TransferInventory,
    folder_path: &Path,
    folder_relative_path: &str,
    folder_component_count: usize,
    should_stop: &AtomicBool,
    work_progress: &WorkProgress,
) -> Result<(), TransferInventoryError> {
    let mut child_paths = Vec::new();
    for directory_entry in std::fs::read_dir(folder_path)
        .map_err(|io_error| build_unreadable(folder_path, &io_error))?
    {
        if should_stop.load(Ordering::SeqCst) {
            return Err(TransferInventoryError::Stopped);
        }
        work_progress.record_step();
        let directory_entry =
            directory_entry.map_err(|io_error| build_unreadable(folder_path, &io_error))?;
        let entry_file_type = directory_entry
            .file_type()
            .map_err(|io_error| build_unreadable(&directory_entry.path(), &io_error))?;
        if !entry_file_type.is_dir() && !entry_file_type.is_file() {
            transfer_inventory.skipped_entry_count += 1;
            continue;
        }
        if transfer_inventory.transfer_entries.len() + child_paths.len() == MAX_TRANSFER_ENTRY_COUNT
        {
            return Err(TransferInventoryError::TooManyEntries);
        }
        child_paths.push(directory_entry.path());
    }
    child_paths.sort();
    let mut taken_lowercase_names = HashSet::new();
    for child_path in child_paths {
        if should_stop.load(Ordering::SeqCst) {
            return Err(TransferInventoryError::Stopped);
        }
        work_progress.record_step();
        let child_metadata = std::fs::symlink_metadata(&child_path)
            .map_err(|io_error| build_unreadable(&child_path, &io_error))?;
        if !child_metadata.is_dir() && !child_metadata.is_file() {
            transfer_inventory.skipped_entry_count += 1;
            continue;
        }
        let Some(file_name) = child_path.file_name() else {
            return Err(TransferInventoryError::NoName {
                local_path: format_local_path(&child_path),
            });
        };
        let child_name = pick_free_name(
            &convert_file_name_to_wire_text(file_name),
            &taken_lowercase_names,
        );
        taken_lowercase_names.insert(child_name.to_lowercase());
        let child_relative_path = format!("{folder_relative_path}/{child_name}");
        if child_metadata.is_file() {
            push_file_entry(
                transfer_inventory,
                child_relative_path,
                &child_metadata,
                EntrySource::FolderFile(child_path),
            )?;
            continue;
        }
        push_folder_entry(transfer_inventory, child_relative_path.clone())?;
        if folder_component_count < MAX_RELATIVE_PATH_COMPONENT_COUNT {
            add_folder_contents(
                transfer_inventory,
                &child_path,
                &child_relative_path,
                folder_component_count + 1,
                should_stop,
                work_progress,
            )?;
        }
    }
    Ok(())
}

/// Add the folder entry `relative_path`.
///
/// # Errors
/// [`TransferInventoryError::TooManyEntries`] when the inventory already holds
/// [`MAX_TRANSFER_ENTRY_COUNT`] entries.
fn push_folder_entry(
    transfer_inventory: &mut TransferInventory,
    relative_path: String,
) -> Result<(), TransferInventoryError> {
    push_entry(
        transfer_inventory,
        TransferEntry {
            relative_path,
            entry_kind: TransferEntryKind::Folder,
            byte_count: 0,
            is_owner_executable: false,
            modified_unix_ms: None,
        },
        EntrySource::Folder,
    )
}

/// Add the file entry `relative_path`, sized and timed by `file_metadata`,
/// read from `entry_source`.
///
/// # Errors
/// [`TransferInventoryError::TooManyEntries`] when the inventory already holds
/// [`MAX_TRANSFER_ENTRY_COUNT`] entries.
fn push_file_entry(
    transfer_inventory: &mut TransferInventory,
    relative_path: String,
    file_metadata: &Metadata,
    entry_source: EntrySource,
) -> Result<(), TransferInventoryError> {
    push_entry(
        transfer_inventory,
        TransferEntry {
            relative_path,
            entry_kind: TransferEntryKind::File,
            byte_count: file_metadata.len(),
            is_owner_executable: is_owner_executable(file_metadata),
            modified_unix_ms: file_metadata
                .modified()
                .ok()
                .and_then(compute_unix_milliseconds),
        },
        entry_source,
    )
}

/// Add `transfer_entry` read from `entry_source`, and add its encoded bytes
/// to the list's byte count.
///
/// # Errors
/// [`TransferInventoryError::TooManyEntries`] when the inventory already holds
/// [`MAX_TRANSFER_ENTRY_COUNT`] entries, and
/// [`TransferInventoryError::ListTooLarge`] when the list would take more
/// than [`MAX_TRANSFER_LIST_BYTE_COUNT`] bytes.
fn push_entry(
    transfer_inventory: &mut TransferInventory,
    transfer_entry: TransferEntry,
    entry_source: EntrySource,
) -> Result<(), TransferInventoryError> {
    if transfer_inventory.transfer_entries.len() == MAX_TRANSFER_ENTRY_COUNT {
        return Err(TransferInventoryError::TooManyEntries);
    }
    let list_byte_count =
        transfer_inventory.list_byte_count + compute_transfer_entry_byte_count(&transfer_entry) + 1;
    if list_byte_count > MAX_TRANSFER_LIST_BYTE_COUNT {
        return Err(TransferInventoryError::ListTooLarge);
    }
    transfer_inventory.list_byte_count = list_byte_count;
    transfer_inventory.transfer_entries.push(transfer_entry);
    transfer_inventory.entry_sources.push(entry_source);
    Ok(())
}

/// Whether `file_metadata` gives the file's owner the execute bit: mode
/// `0o100` on Unix, never on Windows.
fn is_owner_executable(file_metadata: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        file_metadata.permissions().mode() & 0o100 != 0
    }
    #[cfg(windows)]
    {
        let _ = file_metadata;
        false
    }
}

/// `modified_at` in milliseconds since the Unix epoch, negative before it.
/// `None` past the range of `i64`.
fn compute_unix_milliseconds(modified_at: SystemTime) -> Option<i64> {
    match modified_at.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after_epoch) => i64::try_from(after_epoch.as_millis()).ok(),
        Err(before_epoch) => i64::try_from(before_epoch.duration().as_millis())
            .ok()
            .map(|milliseconds| -milliseconds),
    }
}

/// `local_path` as a message shows it, filtered by [`sanitize_reported_text`].
fn format_local_path(local_path: &Path) -> String {
    sanitize_reported_text(&local_path.display().to_string())
}

/// The [`TransferInventoryError::Unreadable`] of `local_path` for `io_error`.
fn build_unreadable(local_path: &Path, io_error: &io::Error) -> TransferInventoryError {
    TransferInventoryError::Unreadable {
        local_path: format_local_path(local_path),
        error_detail: sanitize_reported_text(&io_error.to_string()),
    }
}

#[cfg(test)]
mod tests;
