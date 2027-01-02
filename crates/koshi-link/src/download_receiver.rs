//! The viewer's side of a download: the partial files its bytes are written
//! into, the SHA-256 check of each file ([`receive_transfer_files`]), and the
//! move of each finished top-level entry to its saved name.
//!
//! - [`receive_offered_download`] opens an offer that `koshi download` made to
//!   this terminal (`OpenDownload`), on a transfer connection.
//! - [`receive_requested_download`] names paths of the session machine
//!   (`RequestDownload`), on a connection that a whole-machine grant opened.
//!
//! # Partial files
//!
//! ```text
//! <download folder>/
//!   .koshi-partial-<64 hex of the id>/    an offer's folder, created with create-new
//!     report.pdf                          an offered file
//!   .photos.koshi-partial/                a requested folder: .<name>.koshi-partial
//!     beach.jpg
//! ```
//!
//! An offer deletes only the folder it created. Each file is created with
//! create-new, or, when a requested download resumes an earlier run, opened
//! without following a symbolic link. A file is open only while its bytes
//! arrive, and again while the settle pass checks and syncs it once every
//! file arrived ([`ReceivingFile`]). A requested
//! download holds a lock for each top-level name it saves, in one lock file
//! of this user's ([`NameLockFile`]), until the run ends. A finished
//! top-level entry moves to its saved name ([`SaveRule`]).
//!
//! Each partial entry gets the download mark as it is made, or as it is taken
//! over from an earlier run ([`koshi_paths::download_mark`]). An entry whose
//! file system holds no mark, such as FAT32 on Windows, is saved without it,
//! and a warning names it.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fs::{FileType, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use koshi_core::text::sanitize_reported_text;
use koshi_ipc::protocol::{IncomingResponse, IpcRequest, IpcRequestKind, IpcResult};
use koshi_ipc::transfer::{
    format_copy_name, pick_free_name, start_transfer_keepalives, validate_transfer_entries,
    DownloadRefusal, HeldPrefix, OsFamily, TransferEntry, TransferEntryKind, TransferFailure,
    TransferId, TransferReceiverFrame, TransferSenderFrame,
};
use koshi_ipc::transport::{FrameReader, FrameWriter, WorkProgress};
use koshi_paths::name_lock::NameLockFile;
use koshi_runtime::transfer_receiver::{
    compute_received_relative_paths, receive_transfer_files, send_transfer_failure, ReceivingFile,
    TransferReceiveEnd,
};
use sha2::Digest;

use crate::talk::{self, build_peer_refusal_error};

/// The request id of the `OpenDownload` or `RequestDownload` a connection
/// sends after its Hello: `2`.
const DOWNLOAD_REQUEST_ID: u64 = 2;

/// The end of a requested download's partial name, after `.<name>`.
pub const REQUESTED_PARTIAL_NAME_SUFFIX: &str = ".koshi-partial";

/// The name of an offer's partial folder, before the 64 hex characters of
/// the offer's id.
const OFFER_PARTIAL_FOLDER_NAME_PREFIX: &str = ".koshi-partial-";

/// The end of the name that an entry `--replace` replaces takes while the
/// new entry moves in, after `.<name>`.
const REPLACED_NAME_SUFFIX: &str = ".koshi-replaced";

/// How a finished top-level entry takes its saved name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveRule {
    /// The first free name of `report.pdf`, `report (2).pdf`,
    /// `report (3).pdf`, …
    FirstFreeName,
    /// The entry's own name. An entry already there refuses the download
    /// before any file is written, or is replaced when `should_replace` is
    /// set: a file or a symbolic link by a rename over it, and a folder by a
    /// move aside, the move in, and the deletion of the old folder.
    OwnName {
        /// Whether an entry already there is replaced.
        should_replace: bool,
    },
}

/// Why a download ended before every file was saved.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DownloadReceiveError {
    /// The session refused the request.
    #[error("{download_refusal}")]
    Refused {
        /// Why it refused.
        download_refusal: DownloadRefusal,
    },
    /// The session answered with an error or with a reply another request
    /// gives.
    #[error("{error_detail}")]
    SessionRefused {
        /// The answer, as text.
        error_detail: String,
    },
    /// The saved name of a top-level entry is taken, and `--replace` is not
    /// set.
    #[error("{destination_path} exists. Add --replace to replace it.")]
    DestinationExists {
        /// The taken path, filtered by [`sanitize_reported_text`].
        destination_path: String,
    },
    /// Another `koshi download` saves the same top-level name into the same
    /// folder.
    #[error("{partial_path} is being written by another koshi download")]
    PartialLocked {
        /// The partial file, filtered by [`sanitize_reported_text`].
        partial_path: String,
    },
    /// A top-level entry has the partial name or the replaced name of
    /// another top-level entry of the same run.
    #[error(
        "{entry_name} is the name koshi gives the copy of {owner_name} while it downloads. Download them in two runs."
    )]
    NameOfPartialEntry {
        /// The entry whose name is taken, filtered by
        /// [`sanitize_reported_text`].
        entry_name: String,
        /// The entry the name belongs to, filtered by
        /// [`sanitize_reported_text`].
        owner_name: String,
    },
    /// This side or the session failed the transfer.
    #[error("{transfer_failure}")]
    Failed {
        /// Why it failed.
        transfer_failure: TransferFailure,
    },
    /// The connection ended. The partial files keep their bytes for another
    /// attempt of the same run.
    #[error("the connection to the session ended")]
    LinkEnded,
    /// A partial file or folder of this download, left by an earlier run, belongs
    /// to another account. Nothing is written.
    #[error("{partial_path} belongs to another account. Move it, or download to another folder.")]
    PartialOwnedByOtherAccount {
        /// The partial entry, filtered by [`sanitize_reported_text`].
        partial_path: String,
    },
    /// A partial file of this download, left by an earlier run, has another
    /// name on the same disk: a hard link. Nothing is written.
    #[error(
        "{partial_path} has another name on the disk. Move it, or download to another folder."
    )]
    PartialLinkedElsewhere {
        /// The partial file, filtered by [`sanitize_reported_text`].
        partial_path: String,
    },
    /// A requested path ends in no name of a file or folder, such as `.` or
    /// `docs/..`. Nothing is requested.
    #[error("{remote_path} ends in no file or folder name. Name the file or folder itself, such as docs/report.pdf.")]
    UnnamedPath {
        /// The path, filtered by [`sanitize_reported_text`].
        remote_path: String,
    },
}

/// Where the partial entries of a download sit in its download folder.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PartialPlacement {
    /// Each entry at its received path under the offer's own folder
    /// `folder_name`, `.koshi-partial-<64 hex of the id>`. `is_created` is
    /// set while the folder that this run created exists.
    OfferFolder {
        folder_name: String,
        is_created: bool,
    },
    /// Each top-level entry beside its saved name, as
    /// `.<name>.koshi-partial`.
    BesideSavedName,
}

/// The entries of a file list this run has made no partial file for, as
/// [`DownloadReceiving::check_listing`] checked them.
struct CheckedEntries {
    /// The files and folders, parents before their children.
    transfer_entries: Vec<TransferEntry>,
    /// Each entry's path on this machine, in entry order
    /// ([`compute_received_relative_paths`]).
    received_relative_paths: Vec<String>,
    /// The sum of the byte counts of every file.
    total_byte_count: u64,
}

/// A file list that [`DownloadReceiving::check_listing`] checked for one
/// attempt.
struct CheckedListing {
    /// The folder the download is saved in.
    download_directory: PathBuf,
    /// The checked entries of a list this run has made no partial file for,
    /// or `None` for the list the partial files were made for.
    new_entries: Option<CheckedEntries>,
}

/// The partial files and the saved names of one download, kept across the
/// attempts of one run.
pub struct DownloadReceiving {
    /// The folder the download is saved in, or `None` when the terminal sets
    /// no `download-folder` and its OS names none.
    download_directory: Option<PathBuf>,
    /// Where the partial entries sit in `download_directory`.
    partial_placement: PartialPlacement,
    /// How a finished top-level entry takes its saved name.
    save_rule: SaveRule,
    /// The entries the session named, empty before the first
    /// `DownloadOpened`.
    transfer_entries: Vec<TransferEntry>,
    /// Each entry's path on this machine, in entry order
    /// ([`compute_received_relative_paths`]).
    received_relative_paths: Vec<String>,
    /// The open partial file of each file entry, keyed by entry index.
    receiving_file_by_entry_index: HashMap<u32, ReceivingFile>,
    /// The partial files an earlier run left, opened and hashed by this run,
    /// keyed by path, until the partial files are made.
    prior_file_by_partial_path: HashMap<PathBuf, ReceivingFile>,
    /// The saved name of each top-level entry, in entry order, once every
    /// entry moved to its saved name.
    saved_names: Option<Vec<String>>,
    /// The lock file whose name bytes a requested download holds for each
    /// top-level name it saves, or `None` for an offered download.
    name_lock_file: Option<NameLockFile>,
    /// The name bytes this run holds in `name_lock_file`
    /// ([`compute_name_lock_offset`]).
    locked_name_offsets: HashSet<u64>,
    /// The report of this run's work to the keepalive thread of each
    /// attempt: a step for each block hashed and each partial entry listed,
    /// made or saved.
    work_progress: WorkProgress,
}

impl DownloadReceiving {
    /// The receiving of the offer `download_id` into `download_directory`:
    /// the partial entries sit in the folder
    /// `.koshi-partial-<64 hex of the id>`, and each entry takes its first
    /// free name.
    #[must_use]
    pub fn for_offered_download(
        download_directory: Option<PathBuf>,
        download_id: TransferId,
    ) -> DownloadReceiving {
        DownloadReceiving::from_save_rule(
            download_directory,
            PartialPlacement::OfferFolder {
                folder_name: format!("{OFFER_PARTIAL_FOLDER_NAME_PREFIX}{download_id}"),
                is_created: false,
            },
            SaveRule::FirstFreeName,
            None,
        )
    }

    /// The receiving of a requested download into `download_directory`:
    /// each top-level partial entry is `.<name>` followed by
    /// [`REQUESTED_PARTIAL_NAME_SUFFIX`], and each entry
    /// keeps its own name, replacing an entry already there when
    /// `should_replace` is set. The run holds the byte of each top-level name
    /// it saves in `name_lock_file` until it ends: the byte the SHA-256 of
    /// the folder's path and the name picks. A second run that saves one of
    /// those names into the same folder is refused with
    /// [`DownloadReceiveError::PartialLocked`].
    #[must_use]
    pub fn for_requested_download(
        download_directory: PathBuf,
        should_replace: bool,
        name_lock_file: NameLockFile,
    ) -> DownloadReceiving {
        DownloadReceiving::from_save_rule(
            Some(download_directory),
            PartialPlacement::BesideSavedName,
            SaveRule::OwnName { should_replace },
            Some(name_lock_file),
        )
    }

    /// A receiving that has opened nothing.
    fn from_save_rule(
        download_directory: Option<PathBuf>,
        partial_placement: PartialPlacement,
        save_rule: SaveRule,
        name_lock_file: Option<NameLockFile>,
    ) -> DownloadReceiving {
        DownloadReceiving {
            download_directory,
            partial_placement,
            save_rule,
            transfer_entries: Vec::new(),
            received_relative_paths: Vec::new(),
            receiving_file_by_entry_index: HashMap::new(),
            prior_file_by_partial_path: HashMap::new(),
            saved_names: None,
            name_lock_file,
            locked_name_offsets: HashSet::new(),
            work_progress: WorkProgress::default(),
        }
    }

    /// Hold the name byte of each of `saved_names` in `download_directory`
    /// that this run does not hold yet ([`compute_name_lock_offset`]). An
    /// offered download holds none.
    ///
    /// # Errors
    /// [`DownloadReceiveError::PartialLocked`], naming the partial path of
    /// the name, when another process holds its byte, and
    /// [`DownloadReceiveError::Failed`] with [`TransferFailure::WriteFailed`]
    /// when the folder has no canonical path or the lock call fails.
    fn lock_saved_names<'name>(
        &mut self,
        download_directory: &Path,
        saved_names: impl IntoIterator<Item = &'name str>,
    ) -> Result<(), DownloadReceiveError> {
        let Some(name_lock_file) = &self.name_lock_file else {
            return Ok(());
        };
        let canonical_directory = download_directory
            .canonicalize()
            .map_err(|canonical_error| build_failed(build_write_failure(&canonical_error)))?;
        for saved_name in saved_names {
            let name_offset = compute_name_lock_offset(&canonical_directory, saved_name);
            if self.locked_name_offsets.contains(&name_offset) {
                continue;
            }
            let is_locked = name_lock_file
                .try_lock_name_byte(name_offset)
                .map_err(|lock_error| build_failed(build_write_failure(&lock_error)))?;
            if !is_locked {
                let partial_path =
                    build_partial_path(download_directory, saved_name, &self.partial_placement);
                return Err(DownloadReceiveError::PartialLocked {
                    partial_path: sanitize_reported_text(&partial_path.display().to_string()),
                });
            }
            self.locked_name_offsets.insert(name_offset);
        }
        Ok(())
    }

    /// The folder the download saves into, or `None` when the receiving
    /// terminal names none.
    #[must_use]
    pub fn get_download_directory(&self) -> Option<&Path> {
        self.download_directory.as_deref()
    }

    /// The saved path of each top-level entry, in entry order, or an empty
    /// list before every entry is saved.
    #[must_use]
    pub fn list_saved_paths(&self) -> Vec<PathBuf> {
        let (Some(download_directory), Some(saved_names)) =
            (&self.download_directory, &self.saved_names)
        else {
            return Vec::new();
        };
        saved_names
            .iter()
            .map(|saved_name| download_directory.join(saved_name))
            .collect()
    }

    /// Close every partial file and delete the partial entries that did not
    /// move to their saved names: an offer's folder when this run created it
    /// and it exists, else each top-level partial entry. An entry that cannot
    /// be deleted stays.
    pub fn delete_partial_files(&mut self) {
        self.receiving_file_by_entry_index.clear();
        self.prior_file_by_partial_path.clear();
        let Some(download_directory) = &self.download_directory else {
            return;
        };
        if let PartialPlacement::OfferFolder {
            folder_name,
            is_created,
        } = &mut self.partial_placement
        {
            if *is_created {
                let offer_folder = download_directory.join(&*folder_name);
                *is_created = match offer_folder.symlink_metadata() {
                    Ok(folder_metadata) => {
                        remove_partial_entry(&offer_folder, folder_metadata.file_type()).is_err()
                    }
                    Err(_) => false,
                };
            }
            return;
        }
        for (transfer_entry, received_relative_path) in self
            .transfer_entries
            .iter()
            .zip(&self.received_relative_paths)
        {
            if transfer_entry.relative_path.contains('/') {
                continue;
            }
            let partial_path = build_partial_path(
                download_directory,
                received_relative_path,
                &self.partial_placement,
            );
            if let Ok(partial_metadata) = partial_path.symlink_metadata() {
                let _ = remove_partial_entry(&partial_path, partial_metadata.file_type());
            }
        }
    }

    /// The bytes this side holds of each entry, in entry order: an empty
    /// list before the first `DownloadOpened`, each file's size once every
    /// entry is saved, and `0` for a folder.
    fn list_held_byte_counts(&self) -> Vec<u64> {
        self.transfer_entries
            .iter()
            .enumerate()
            .map(
                |(entry_index, transfer_entry)| match transfer_entry.entry_kind {
                    TransferEntryKind::Folder => 0,
                    TransferEntryKind::File if self.saved_names.is_some() => {
                        transfer_entry.byte_count
                    }
                    TransferEntryKind::File => self
                        .receiving_file_by_entry_index
                        .get(&(entry_index as u32))
                        .map_or(0, ReceivingFile::get_held_byte_count),
                },
            )
            .collect()
    }

    /// Check the entries a download answer named, for one attempt.
    ///
    /// Every entry's `is_owner_executable` is cleared first: a downloaded file
    /// is `0600` on Unix, whatever the session's copy allows.
    ///
    /// Before the partial files are made:
    ///
    /// 1. The entries pass [`validate_transfer_entries`].
    /// 2. The download folder exists.
    /// 3. The run holds the byte of each top-level name
    ///    ([`Self::lock_saved_names`]).
    /// 4. With [`SaveRule::OwnName`], no top-level name is the partial name
    ///    or the replaced name of another ([`find_name_of_partial_entry`]).
    /// 5. With [`SaveRule::OwnName`] and no replace, no top-level entry's
    ///    saved name is taken.
    ///
    /// Once the partial files are made, the entries must equal the entries
    /// they were made for.
    ///
    /// # Errors
    /// [`DownloadReceiveError::PartialLocked`] for step 3,
    /// [`DownloadReceiveError::NameOfPartialEntry`] for step 4 and
    /// [`DownloadReceiveError::DestinationExists`] for step 5, each with
    /// nothing written. Every other refusal goes to the session as
    /// `TransferFailed` and returns as [`DownloadReceiveError::Failed`]:
    /// [`TransferFailure::NoDownloadFolder`],
    /// [`TransferFailure::MalformedFrame`] for entries that break a rule or
    /// differ from the entries of the partial files, and
    /// [`TransferFailure::DownloadFolderMissing`]
    /// ([`is_present_download_directory`]).
    fn check_listing(
        &mut self,
        frame_writer: &mut FrameWriter,
        transfer_entries: Vec<TransferEntry>,
    ) -> Result<CheckedListing, DownloadReceiveError> {
        let transfer_entries: Vec<TransferEntry> = transfer_entries
            .into_iter()
            .map(|mut transfer_entry| {
                transfer_entry.is_owner_executable = false;
                transfer_entry
            })
            .collect();
        let Some(download_directory) = self.download_directory.clone() else {
            return Err(fail_transfer(
                frame_writer,
                TransferFailure::NoDownloadFolder,
            ));
        };
        if !self.transfer_entries.is_empty() {
            if transfer_entries != self.transfer_entries {
                return Err(fail_transfer(
                    frame_writer,
                    build_malformed_failure("the session sent another file list"),
                ));
            }
            return Ok(CheckedListing {
                download_directory,
                new_entries: None,
            });
        }
        let total_byte_count = match validate_transfer_entries(&transfer_entries) {
            Ok(total_byte_count) => total_byte_count,
            Err(entry_error) => {
                return Err(fail_transfer(
                    frame_writer,
                    build_malformed_failure(&format!(
                        "the session sent a file list that breaks a rule: {entry_error}"
                    )),
                ))
            }
        };
        if !is_present_download_directory(&download_directory) {
            return Err(fail_transfer(
                frame_writer,
                TransferFailure::DownloadFolderMissing {
                    folder_path: sanitize_reported_text(&download_directory.display().to_string()),
                },
            ));
        }
        let received_relative_paths =
            compute_received_relative_paths(&transfer_entries, OsFamily::get_own());
        let top_level_received_names = transfer_entries
            .iter()
            .zip(&received_relative_paths)
            .filter(|(transfer_entry, _)| !transfer_entry.relative_path.contains('/'))
            .map(|(_, received_relative_path)| received_relative_path.as_str());
        let top_level_received_names: Vec<&str> = top_level_received_names.collect();
        match self.lock_saved_names(
            &download_directory,
            top_level_received_names.iter().copied(),
        ) {
            Ok(()) => {}
            Err(DownloadReceiveError::Failed { transfer_failure }) => {
                return Err(fail_transfer(frame_writer, transfer_failure));
            }
            Err(lock_refusal) => return Err(lock_refusal),
        }
        if let SaveRule::OwnName { .. } = self.save_rule {
            if let Some((entry_name, owner_name)) =
                find_name_of_partial_entry(&top_level_received_names)
            {
                return Err(DownloadReceiveError::NameOfPartialEntry {
                    entry_name: sanitize_reported_text(entry_name),
                    owner_name: sanitize_reported_text(owner_name),
                });
            }
        }
        if self.save_rule
            == (SaveRule::OwnName {
                should_replace: false,
            })
        {
            for (transfer_entry, received_relative_path) in
                transfer_entries.iter().zip(&received_relative_paths)
            {
                let destination_path = download_directory.join(received_relative_path);
                self.work_progress.record_step();
                if !transfer_entry.relative_path.contains('/')
                    && destination_path.symlink_metadata().is_ok()
                {
                    return Err(DownloadReceiveError::DestinationExists {
                        destination_path: sanitize_reported_text(
                            &destination_path.display().to_string(),
                        ),
                    });
                }
            }
        }
        Ok(CheckedListing {
            download_directory,
            new_entries: Some(CheckedEntries {
                transfer_entries,
                received_relative_paths,
                total_byte_count,
            }),
        })
    }

    /// What this side holds of each file of `checked_listing`, one row per
    /// file that holds a byte, in entry order.
    ///
    /// For the entries the partial files were made for, each file's held
    /// bytes come from its receiving state. For new entries, each top-level
    /// partial entry is read without following a link. Each regular file at
    /// the partial path of a file entry is opened without following a link
    /// and hashed once per run: the run keeps it until the partial files are
    /// made ([`Self::create_partial_files`]). A top-level partial entry, and
    /// each file under a top-level partial folder, is used only as
    /// [`check_partial_entry`] states.
    ///
    /// # Errors
    /// [`DownloadReceiveError::PartialOwnedByOtherAccount`] and
    /// [`DownloadReceiveError::PartialLinkedElsewhere`] as
    /// [`check_partial_entry`] states, each with nothing written.
    /// [`DownloadReceiveError::Failed`] with [`TransferFailure::WriteFailed`]
    /// for a partial folder that cannot be listed, a partial entry whose owner
    /// cannot be read, and a partial file that cannot be opened or read.
    fn collect_held_prefixes(
        &mut self,
        checked_listing: &CheckedListing,
    ) -> Result<Vec<HeldPrefix>, DownloadReceiveError> {
        let Some(new_entries) = &checked_listing.new_entries else {
            let held_prefixes = (0..self.transfer_entries.len() as u32)
                .filter_map(|entry_index| {
                    let receiving_file = self.receiving_file_by_entry_index.get(&entry_index)?;
                    build_held_prefix(entry_index, receiving_file)
                })
                .collect();
            return Ok(held_prefixes);
        };
        let download_directory = &checked_listing.download_directory;
        let listed_entries = new_entries
            .transfer_entries
            .iter()
            .zip(&new_entries.received_relative_paths);
        let mut partial_file_paths = HashSet::new();
        for (transfer_entry, received_relative_path) in listed_entries.clone() {
            if transfer_entry.relative_path.contains('/') {
                continue;
            }
            let partial_root_path = build_partial_path(
                download_directory,
                received_relative_path,
                &self.partial_placement,
            );
            let Ok(root_metadata) = partial_root_path.symlink_metadata() else {
                continue;
            };
            if !root_metadata.is_file() && !root_metadata.is_dir() {
                continue;
            }
            check_partial_entry(&partial_root_path, &root_metadata)?;
            if root_metadata.is_file() {
                partial_file_paths.insert(partial_root_path);
            } else if root_metadata.is_dir() {
                let partial_tree = list_partial_tree(&partial_root_path, &self.work_progress)
                    .map_err(|walk_error| build_failed(build_write_failure(&walk_error)))?;
                for partial_tree_entry in partial_tree {
                    if !partial_tree_entry.file_type.is_file() {
                        continue;
                    }
                    let file_metadata = partial_tree_entry
                        .path
                        .symlink_metadata()
                        .map_err(|read_error| build_failed(build_write_failure(&read_error)))?;
                    check_partial_entry(&partial_tree_entry.path, &file_metadata)?;
                    partial_file_paths.insert(partial_tree_entry.path);
                }
            }
        }
        let mut held_prefixes = Vec::new();
        for (entry_index, (transfer_entry, received_relative_path)) in listed_entries.enumerate() {
            if transfer_entry.entry_kind != TransferEntryKind::File {
                continue;
            }
            let partial_path = build_partial_path(
                download_directory,
                received_relative_path,
                &self.partial_placement,
            );
            if !partial_file_paths.contains(&partial_path) {
                continue;
            }
            let receiving_file = match self.prior_file_by_partial_path.entry(partial_path) {
                Entry::Occupied(occupied_entry) => occupied_entry.into_mut(),
                Entry::Vacant(vacant_entry) => {
                    let receiving_file =
                        open_prior_partial_file(vacant_entry.key(), &self.work_progress)?;
                    vacant_entry.insert(receiving_file)
                }
            };
            held_prefixes.extend(build_held_prefix(entry_index as u32, receiving_file));
        }
        Ok(held_prefixes)
    }

    /// Ready the partial files of `checked_listing`, each holding the count
    /// in `accepted_byte_count_by_entry`.
    ///
    /// For new entries:
    ///
    /// 1. Each accepted count is at most its file's size and `0` for a
    ///    folder.
    /// 2. The folder's disk holds the bytes the download still needs.
    /// 3. The partial entries are made ([`Self::create_partial_files`]).
    ///
    /// For the entries the partial files were made for, each open file is
    /// readied ([`ReceivingFile::reset_for_resume`]). Once every entry is
    /// saved, each saved file is opened again holding its whole size.
    ///
    /// # Errors
    /// [`DownloadReceiveError::Failed`], with the failure sent to the session
    /// as `TransferFailed`: [`TransferFailure::MalformedFrame`] for counts
    /// that break a rule, [`TransferFailure::NotEnoughSpace`], and
    /// [`TransferFailure::WriteFailed`] for an entry that cannot be made.
    fn open_partial_files(
        &mut self,
        frame_writer: &mut FrameWriter,
        checked_listing: CheckedListing,
        accepted_byte_count_by_entry: &[u64],
    ) -> Result<(), DownloadReceiveError> {
        let CheckedListing {
            download_directory,
            new_entries,
        } = checked_listing;
        let Some(new_entries) = new_entries else {
            return self
                .reopen_partial_files(&download_directory, accepted_byte_count_by_entry)
                .map_err(|transfer_failure| fail_transfer(frame_writer, transfer_failure));
        };
        let is_each_accepted_count_valid = accepted_byte_count_by_entry.len()
            == new_entries.transfer_entries.len()
            && accepted_byte_count_by_entry
                .iter()
                .zip(&new_entries.transfer_entries)
                .all(
                    |(accepted_byte_count, transfer_entry)| match transfer_entry.entry_kind {
                        TransferEntryKind::File => {
                            *accepted_byte_count <= transfer_entry.byte_count
                        }
                        TransferEntryKind::Folder => *accepted_byte_count == 0,
                    },
                );
        if !is_each_accepted_count_valid {
            return Err(fail_transfer(
                frame_writer,
                build_malformed_failure(
                    "the session named held byte counts that do not fit the file list",
                ),
            ));
        }
        let accepted_byte_count: u64 = accepted_byte_count_by_entry.iter().sum();
        let needed_byte_count = new_entries.total_byte_count - accepted_byte_count;
        let free_byte_count = match fs4::available_space(&download_directory) {
            Ok(free_byte_count) => free_byte_count,
            Err(space_error) => {
                return Err(fail_transfer(
                    frame_writer,
                    build_write_failure(&space_error),
                ))
            }
        };
        if free_byte_count < needed_byte_count {
            return Err(fail_transfer(
                frame_writer,
                TransferFailure::NotEnoughSpace {
                    free_byte_count,
                    needed_byte_count,
                },
            ));
        }
        self.transfer_entries = new_entries.transfer_entries;
        self.received_relative_paths = new_entries.received_relative_paths;
        self.create_partial_files(&download_directory, accepted_byte_count_by_entry)
            .map_err(|transfer_failure| fail_transfer(frame_writer, transfer_failure))
    }

    /// Make the partial entry of each entry in `download_directory`, in entry
    /// order.
    ///
    /// 1. An offer's folder is created with create-new.
    /// 2. Under each top-level partial entry, everything that no entry names
    ///    with the same kind is deleted: a symbolic link, a device, a file
    ///    where a folder is named, and the reverse
    ///    ([`remove_unneeded_partial_entries`]).
    /// 3. A folder is created when it is missing.
    /// 4. A file an earlier run left, as [`Self::collect_held_prefixes`]
    ///    opened it, gets the download mark ([`mark_partial_entry`]), then
    ///    keeps its bytes when its accepted count equals them, and is emptied
    ///    when the count is `0`. A missing file is created empty with
    ///    create-new ([`create_partial_file`]) and gets the mark. Each folder
    ///    gets the mark once it exists.
    ///
    /// # Errors
    /// [`TransferFailure::MalformedFrame`] for an accepted count that fits no
    /// partial file, and [`TransferFailure::WriteFailed`] for an offer's
    /// folder that exists and for an entry that cannot be deleted, made or
    /// read.
    fn create_partial_files(
        &mut self,
        download_directory: &Path,
        accepted_byte_count_by_entry: &[u64],
    ) -> Result<(), TransferFailure> {
        let mut prior_file_by_partial_path = std::mem::take(&mut self.prior_file_by_partial_path);
        if let PartialPlacement::OfferFolder {
            folder_name,
            is_created: is_created @ false,
        } = &mut self.partial_placement
        {
            std::fs::create_dir(download_directory.join(&*folder_name))
                .map_err(|create_error| build_write_failure(&create_error))?;
            *is_created = true;
        }
        let partial_paths: Vec<PathBuf> = self
            .received_relative_paths
            .iter()
            .map(|received_relative_path| {
                build_partial_path(
                    download_directory,
                    received_relative_path,
                    &self.partial_placement,
                )
            })
            .collect();
        let needed_kind_by_path: HashMap<&Path, TransferEntryKind> = partial_paths
            .iter()
            .zip(&self.transfer_entries)
            .map(|(partial_path, transfer_entry)| {
                (partial_path.as_path(), transfer_entry.entry_kind)
            })
            .collect();
        for (transfer_entry, partial_path) in self.transfer_entries.iter().zip(&partial_paths) {
            if !transfer_entry.relative_path.contains('/') {
                remove_unneeded_partial_entries(
                    partial_path,
                    &needed_kind_by_path,
                    &mut prior_file_by_partial_path,
                    &self.work_progress,
                )
                .map_err(|remove_error| build_write_failure(&remove_error))?;
            }
        }
        for (entry_index, (transfer_entry, partial_path)) in
            self.transfer_entries.iter().zip(&partial_paths).enumerate()
        {
            let accepted_byte_count = accepted_byte_count_by_entry[entry_index];
            let received_relative_path = &self.received_relative_paths[entry_index];
            self.work_progress.record_step();
            if transfer_entry.entry_kind == TransferEntryKind::Folder {
                if !partial_path
                    .symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_dir())
                {
                    std::fs::create_dir(partial_path)
                        .map_err(|create_error| build_write_failure(&create_error))?;
                }
                mark_partial_entry(partial_path, received_relative_path);
                continue;
            }
            let receiving_file = match prior_file_by_partial_path.remove(partial_path) {
                Some(mut receiving_file) => {
                    mark_partial_entry(partial_path, received_relative_path);
                    receiving_file
                        .reset_for_resume(accepted_byte_count)
                        .map_err(|_| {
                            build_malformed_failure(
                                "the session named held bytes that fit no partial file",
                            )
                        })?;
                    receiving_file
                }
                None if accepted_byte_count != 0 => {
                    return Err(build_malformed_failure(
                        "the session named held bytes of a file this side does not hold",
                    ));
                }
                None => {
                    create_partial_file(partial_path)
                        .map_err(|create_error| build_write_failure(&create_error))?;
                    mark_partial_entry(partial_path, received_relative_path);
                    ReceivingFile::from_path(partial_path.clone(), 0, &self.work_progress)
                        .map_err(|create_error| build_write_failure(&create_error))?
                }
            };
            self.receiving_file_by_entry_index
                .insert(entry_index as u32, receiving_file);
        }
        Ok(())
    }

    /// Ready the files of an attempt after the first in this run, each holding the count
    /// in `accepted_byte_count_by_entry`. Before every entry is saved, each
    /// open file is readied ([`ReceivingFile::reset_for_resume`]). Once every
    /// entry is saved, each saved file is opened again, without following a
    /// link, holding its whole size.
    ///
    /// # Errors
    /// [`TransferFailure::MalformedFrame`] for a count that fits no held
    /// bytes, and [`TransferFailure::WriteFailed`] for a saved file that
    /// cannot be opened or read.
    fn reopen_partial_files(
        &mut self,
        download_directory: &Path,
        accepted_byte_count_by_entry: &[u64],
    ) -> Result<(), TransferFailure> {
        let mismatched_counts_failure =
            || build_malformed_failure("the session named held bytes that fit no partial file");
        if accepted_byte_count_by_entry.len() != self.transfer_entries.len() {
            return Err(mismatched_counts_failure());
        }
        let Some(saved_names) = &self.saved_names else {
            for (entry_index, accepted_byte_count) in
                accepted_byte_count_by_entry.iter().enumerate()
            {
                if let Some(receiving_file) = self
                    .receiving_file_by_entry_index
                    .get_mut(&(entry_index as u32))
                {
                    receiving_file
                        .reset_for_resume(*accepted_byte_count)
                        .map_err(|_| mismatched_counts_failure())?;
                }
            }
            return Ok(());
        };
        let saved_name_by_received_name: HashMap<&str, &str> = self
            .transfer_entries
            .iter()
            .zip(&self.received_relative_paths)
            .filter(|(transfer_entry, _)| !transfer_entry.relative_path.contains('/'))
            .map(|(_, received_relative_path)| received_relative_path.as_str())
            .zip(saved_names.iter().map(String::as_str))
            .collect();
        for (entry_index, ((transfer_entry, received_relative_path), accepted_byte_count)) in self
            .transfer_entries
            .iter()
            .zip(&self.received_relative_paths)
            .zip(accepted_byte_count_by_entry)
            .enumerate()
        {
            if transfer_entry.entry_kind == TransferEntryKind::Folder {
                continue;
            }
            if *accepted_byte_count != transfer_entry.byte_count {
                return Err(mismatched_counts_failure());
            }
            let saved_path = build_saved_path(
                download_directory,
                received_relative_path,
                &saved_name_by_received_name,
            );
            let receiving_file = ReceivingFile::from_path(
                saved_path,
                transfer_entry.byte_count,
                &self.work_progress,
            )
            .map_err(|open_error| build_write_failure(&open_error))?;
            self.receiving_file_by_entry_index
                .insert(entry_index as u32, receiving_file);
        }
        Ok(())
    }

    /// Read the transfer's chunks into the open files until every file
    /// matched ([`receive_transfer_files`]), close them, and move each
    /// top-level entry to its saved name ([`Self::save_entries`]). A download
    /// whose entries were saved by an earlier attempt keeps those names.
    ///
    /// # Errors
    /// [`DownloadReceiveError::Failed`] for a failure of either side, sent
    /// to the session when this side failed, and
    /// [`DownloadReceiveError::LinkEnded`] when the connection ends.
    fn receive_and_save_files(
        &mut self,
        frame_reader: &mut FrameReader,
        frame_writer: &mut FrameWriter,
        report_held_byte_count: impl FnMut(u64),
    ) -> Result<Vec<String>, DownloadReceiveError> {
        receive_transfer_files(
            frame_reader,
            frame_writer,
            &self.transfer_entries,
            &mut self.receiving_file_by_entry_index,
            &self.work_progress,
            report_held_byte_count,
        )
        .map_err(build_receive_error)?;
        self.receiving_file_by_entry_index.clear();
        if let Some(saved_names) = &self.saved_names {
            return Ok(saved_names.clone());
        }
        let saved_names = self
            .save_entries()
            .map_err(|transfer_failure| fail_transfer(frame_writer, transfer_failure))?;
        self.saved_names = Some(saved_names.clone());
        Ok(saved_names)
    }

    /// Move each top-level partial entry to its saved name by
    /// [`Self::save_rule`], in entry order, delete an offer's folder once it
    /// is empty, and hand back the saved names. An offer's folder that cannot
    /// be deleted stays.
    ///
    /// # Errors
    /// [`TransferFailure::WriteFailed`] when a move fails. The entries moved
    /// before it keep their saved names.
    fn save_entries(&mut self) -> Result<Vec<String>, TransferFailure> {
        let Some(download_directory) = &self.download_directory else {
            return Err(TransferFailure::NoDownloadFolder);
        };
        let mut saved_names = Vec::new();
        for (transfer_entry, received_name) in self
            .transfer_entries
            .iter()
            .zip(&self.received_relative_paths)
        {
            if transfer_entry.relative_path.contains('/') {
                continue;
            }
            let partial_path =
                build_partial_path(download_directory, received_name, &self.partial_placement);
            self.work_progress.record_step();
            let saved_name = match self.save_rule {
                SaveRule::FirstFreeName => {
                    move_to_first_free_name(&partial_path, download_directory, received_name)?
                }
                SaveRule::OwnName { should_replace } => {
                    let destination_path = download_directory.join(received_name);
                    let move_result = if should_replace {
                        let replaced_path = download_directory
                            .join(format!(".{received_name}{REPLACED_NAME_SUFFIX}"));
                        replace_entry(&partial_path, &destination_path, &replaced_path)
                    } else {
                        koshi_paths::rename_without_replacing(&partial_path, &destination_path)
                    };
                    move_result.map_err(|move_error| build_write_failure(&move_error))?;
                    received_name.clone()
                }
            };
            saved_names.push(saved_name);
        }
        if let PartialPlacement::OfferFolder {
            folder_name,
            is_created,
        } = &mut self.partial_placement
        {
            let remove_result = std::fs::remove_dir(download_directory.join(&*folder_name));
            *is_created = remove_result
                .is_err_and(|remove_error| remove_error.kind() != io::ErrorKind::NotFound);
        }
        Ok(saved_names)
    }
}

/// Open the offer `download_id` on a transfer connection whose Hello the
/// session accepted, write its files into partial files, move each
/// top-level entry to its first free name, and hand back the saved names.
///
/// 1. `OpenDownload` names the bytes this side holds of each entry, none on
///    the first attempt, and `link_timeout_ms`. The halves then carry
///    keepalive frames ([`start_transfer_keepalives`]). `DownloadOpened`
///    must accept the held bytes as sent.
/// 2. The entries are checked: the rules of a file list, the download
///    folder, and the names they take there.
/// 3. The partial files open: each is created with the download mark on the
///    first attempt, and reopened with its held bytes on each attempt after
///    it.
/// 4. The chunks arrive ([`receive_transfer_files`]), and
///    `report_held_byte_count` gets the bytes held before the first one and
///    after each one.
/// 5. Each top-level entry moves to its saved name, and `DownloadFinished`
///    names them.
///
/// # Errors
/// [`DownloadReceiveError`]: a refusal, a session error, a failure of either
/// side, and [`DownloadReceiveError::LinkEnded`] when the connection ends,
/// also after the entries are saved and before `DownloadFinished` went out.
pub fn receive_offered_download(
    frame_reader: &mut FrameReader,
    frame_writer: FrameWriter,
    download_id: TransferId,
    download_receiving: &mut DownloadReceiving,
    link_timeout_ms: Option<u32>,
    report_held_byte_count: impl FnMut(u64),
) -> Result<Vec<String>, DownloadReceiveError> {
    let held_byte_count_by_entry = download_receiving.list_held_byte_counts();
    let mut frame_writer = send_download_request(
        frame_reader,
        frame_writer,
        IpcRequestKind::OpenDownload {
            download_id,
            held_byte_count_by_entry: held_byte_count_by_entry.clone(),
            link_timeout_ms,
        },
        link_timeout_ms,
        &download_receiving.work_progress,
    )?;
    let download_answer = read_download_answer(frame_reader)?;
    let IpcResult::DownloadOpened {
        transfer_entries,
        held_byte_count_by_entry: accepted_byte_count_by_entry,
    } = download_answer
    else {
        return Err(build_unexpected_answer_error(&download_answer));
    };
    let is_accepted_as_sent = held_byte_count_by_entry.is_empty()
        || accepted_byte_count_by_entry == held_byte_count_by_entry;
    if !is_accepted_as_sent {
        return Err(fail_transfer(
            &mut frame_writer,
            build_malformed_failure("the session named held byte counts this side did not send"),
        ));
    }
    let checked_listing = download_receiving.check_listing(&mut frame_writer, transfer_entries)?;
    download_receiving.open_partial_files(
        &mut frame_writer,
        checked_listing,
        &accepted_byte_count_by_entry,
    )?;
    let saved_names = download_receiving.receive_and_save_files(
        frame_reader,
        &mut frame_writer,
        report_held_byte_count,
    )?;
    frame_writer
        .send(&TransferReceiverFrame::DownloadFinished {
            saved_names: saved_names.clone(),
        })
        .map_err(|_| DownloadReceiveError::LinkEnded)?;
    Ok(saved_names)
}

/// Download `remote_paths` of the session machine as `download_id` on a
/// connection whose grant reaches the whole machine, write their files into
/// partial files, move each top-level entry to its own name, and hand back
/// the saved names.
///
/// 1. `RequestDownload` names the paths and `link_timeout_ms`, and
///    `DownloadListed` names their entries. The halves carry keepalive frames
///    from the request on ([`start_transfer_keepalives`]).
/// 2. The entries are checked: the rules of a file list, the download
///    folder, and the names they take there.
/// 3. `HeldPrefixes` names the bytes and the SHA-256 that the partial copy
///    of each listed file holds, and `HeldBytesAccepted` names the counts the
///    session accepted.
/// 4. The partial files open with the download mark: each is created when
///    this side holds none of its bytes, and reopened with its held bytes
///    otherwise.
/// 5. The chunks arrive ([`receive_transfer_files`]), and
///    `report_held_byte_count` gets the bytes held before the first one and
///    after each one.
/// 6. Each top-level entry moves to its own name, and `DownloadFinished`
///    names them. A `DownloadFinished` that cannot be written does not undo
///    the save.
///
/// # Errors
/// [`DownloadReceiveError`]: a locked partial file, a refusal, a session
/// error, a taken name, a failure of either side, and
/// [`DownloadReceiveError::LinkEnded`] when the connection ends before the
/// save. A frame other than `HeldBytesAccepted` after `HeldPrefixes` fails
/// with [`TransferFailure::MalformedFrame`].
pub fn receive_requested_download(
    frame_reader: &mut FrameReader,
    frame_writer: FrameWriter,
    download_id: TransferId,
    remote_paths: &[String],
    download_receiving: &mut DownloadReceiving,
    link_timeout_ms: Option<u32>,
    report_held_byte_count: impl FnMut(u64),
) -> Result<Vec<String>, DownloadReceiveError> {
    if let Some(unnamed_path) = remote_paths.iter().find(|remote_path| {
        find_requested_name(remote_path, OsFamily::Posix).is_none()
            && find_requested_name(remote_path, OsFamily::Windows).is_none()
    }) {
        return Err(DownloadReceiveError::UnnamedPath {
            remote_path: sanitize_reported_text(unnamed_path),
        });
    }
    let mut frame_writer = send_download_request(
        frame_reader,
        frame_writer,
        IpcRequestKind::RequestDownload {
            download_id,
            remote_paths: remote_paths.to_vec(),
            link_timeout_ms,
        },
        link_timeout_ms,
        &download_receiving.work_progress,
    )?;
    let download_answer = read_download_answer(frame_reader)?;
    let IpcResult::DownloadListed {
        transfer_entries,
        session_os_family,
    } = download_answer
    else {
        return Err(build_unexpected_answer_error(&download_answer));
    };
    if let Some(unrequested_text) =
        find_unrequested_top_level_entry(remote_paths, session_os_family, &transfer_entries)
    {
        return Err(fail_transfer(
            &mut frame_writer,
            build_malformed_failure(&format!(
                "the session sent files that were not asked for: {unrequested_text}"
            )),
        ));
    }
    let checked_listing = download_receiving.check_listing(&mut frame_writer, transfer_entries)?;
    let held_prefixes = download_receiving.collect_held_prefixes(&checked_listing)?;
    frame_writer
        .send(&TransferReceiverFrame::HeldPrefixes { held_prefixes })
        .map_err(|_| DownloadReceiveError::LinkEnded)?;
    let accepted_byte_count_by_entry = match frame_reader.recv::<TransferSenderFrame>() {
        Ok(TransferSenderFrame::HeldBytesAccepted {
            held_byte_count_by_entry,
        }) => held_byte_count_by_entry,
        Ok(_) => {
            return Err(fail_transfer(
                &mut frame_writer,
                build_malformed_failure(
                    "the session sent another frame before the held bytes it accepts",
                ),
            ))
        }
        Err(_) => return Err(DownloadReceiveError::LinkEnded),
    };
    download_receiving.open_partial_files(
        &mut frame_writer,
        checked_listing,
        &accepted_byte_count_by_entry,
    )?;
    let saved_names = download_receiving.receive_and_save_files(
        frame_reader,
        &mut frame_writer,
        report_held_byte_count,
    )?;
    let _ = frame_writer.send(&TransferReceiverFrame::DownloadFinished {
        saved_names: saved_names.clone(),
    });
    Ok(saved_names)
}

/// The name that a session on a `session_os_family` system gives the
/// top-level entry of `remote_path`: its last name after the last `/`, and on
/// Windows after the last `/` or `\`. Trailing separators and trailing `.`
/// names are dropped first. `None` for a path that ends in no name, or in
/// `..`.
///
/// Example: `docs/report.pdf/` gives `report.pdf` on both systems,
/// `/srv/backup\.bash_profile` gives `backup\.bash_profile` on POSIX and
/// `.bash_profile` on Windows, and `.` gives `None`.
fn find_requested_name(remote_path: &str, session_os_family: OsFamily) -> Option<&str> {
    let separators: &[char] = match session_os_family {
        OsFamily::Posix => &['/'],
        OsFamily::Windows => &['/', '\\'],
    };
    let mut named_path = remote_path;
    loop {
        let trimmed_path = named_path.trim_end_matches(separators);
        match trimmed_path.strip_suffix('.') {
            Some(shorter_path) if shorter_path.ends_with(separators) => named_path = shorter_path,
            _ => {
                named_path = trimmed_path;
                break;
            }
        }
    }
    let last_name = match named_path.rfind(separators) {
        Some(separator_index) => &named_path[separator_index + 1..],
        None => named_path,
    };
    if last_name.is_empty() || last_name == "." || last_name == ".." {
        return None;
    }
    Some(last_name)
}

/// A text that names what the top-level entries of `transfer_entries` hold
/// and `remote_paths` did not ask for, or `None` when they match. The entries
/// match when the `n`-th top-level entry carries the name that a session on a
/// `session_os_family` system gives the `n`-th path
/// ([`find_requested_name`]), or the free name ([`pick_free_name`]) of that
/// name after the top-level names before it, and there are as many top-level
/// entries as paths.
///
/// Example: `["report.pdf"]` with the top-level entry `.bash_profile` gives
/// `Some(".bash_profile")`.
fn find_unrequested_top_level_entry(
    remote_paths: &[String],
    session_os_family: OsFamily,
    transfer_entries: &[TransferEntry],
) -> Option<String> {
    let top_level_names: Vec<&str> = transfer_entries
        .iter()
        .map(|transfer_entry| transfer_entry.relative_path.as_str())
        .filter(|relative_path| !relative_path.contains('/'))
        .collect();
    if top_level_names.len() != remote_paths.len() {
        return Some(format!(
            "{} top-level entries for {} paths",
            top_level_names.len(),
            remote_paths.len()
        ));
    }
    let mut taken_lowercase_names: HashSet<String> = HashSet::new();
    for (top_level_name, remote_path) in top_level_names.iter().zip(remote_paths) {
        let is_requested =
            find_requested_name(remote_path, session_os_family).is_some_and(|requested_name| {
                pick_free_name(requested_name, &taken_lowercase_names) == *top_level_name
            });
        if !is_requested {
            return Some(sanitize_reported_text(top_level_name));
        }
        taken_lowercase_names.insert(top_level_name.to_lowercase());
    }
    None
}

/// Send `request_kind`, which names `link_timeout_ms`, and hand back the
/// writer with the halves set up for keepalive frames that `work_progress`
/// gates ([`start_transfer_keepalives`]).
///
/// # Errors
/// [`DownloadReceiveError::LinkEnded`] when the request cannot be written or
/// the keepalive thread cannot start.
fn send_download_request(
    frame_reader: &mut FrameReader,
    mut frame_writer: FrameWriter,
    request_kind: IpcRequestKind,
    link_timeout_ms: Option<u32>,
    work_progress: &WorkProgress,
) -> Result<FrameWriter, DownloadReceiveError> {
    frame_writer
        .send(&IpcRequest {
            request_id: DOWNLOAD_REQUEST_ID,
            request_kind,
        })
        .map_err(|_| DownloadReceiveError::LinkEnded)?;
    start_transfer_keepalives(frame_reader, frame_writer, link_timeout_ms, work_progress)
        .map_err(|_| DownloadReceiveError::LinkEnded)
}

/// Read the answer to the download request.
///
/// # Errors
/// [`DownloadReceiveError::Refused`] for `DownloadRefused`,
/// [`DownloadReceiveError::SessionRefused`] for an error, and
/// [`DownloadReceiveError::LinkEnded`] when the connection ends.
fn read_download_answer(frame_reader: &mut FrameReader) -> Result<IpcResult, DownloadReceiveError> {
    let incoming_response: IncomingResponse = frame_reader
        .recv_answer()
        .map_err(|_| DownloadReceiveError::LinkEnded)?;
    let download_answer = talk::SESSION_PEER_WORDS
        .take_response_result(incoming_response)
        .map_err(|session_error| DownloadReceiveError::SessionRefused {
            error_detail: session_error.to_string(),
        })?;
    match download_answer {
        IpcResult::DownloadRefused { download_refusal } => {
            Err(DownloadReceiveError::Refused { download_refusal })
        }
        IpcResult::Error(refusal) => Err(DownloadReceiveError::SessionRefused {
            error_detail: build_peer_refusal_error(&refusal).to_string(),
        }),
        download_answer => Ok(download_answer),
    }
}

/// The [`DownloadReceiveError::SessionRefused`] for `unexpected_answer`, an
/// answer the request does not take.
fn build_unexpected_answer_error(unexpected_answer: &IpcResult) -> DownloadReceiveError {
    DownloadReceiveError::SessionRefused {
        error_detail: talk::SESSION_PEER_WORDS
            .build_unexpected_reply_error(unexpected_answer)
            .to_string(),
    }
}

/// What the file entry `entry_index`, holding `receiving_file`'s bytes,
/// names to the session, or `None` when it holds no byte.
fn build_held_prefix(entry_index: u32, receiving_file: &ReceivingFile) -> Option<HeldPrefix> {
    let held_byte_count = receiving_file.get_held_byte_count();
    (held_byte_count > 0).then(|| HeldPrefix {
        entry_index,
        held_byte_count,
        prefix_sha256: receiving_file.compute_held_sha256(),
    })
}

/// The partial path of the entry at `received_relative_path` in
/// `download_directory` by `partial_placement`.
///
/// `"photos/beach.jpg"` under an offer's folder →
/// `<download folder>/.koshi-partial-<64 hex of the id>/photos/beach.jpg`,
/// and beside its saved name → `<download folder>/.photos.koshi-partial/beach.jpg`
fn build_partial_path(
    download_directory: &Path,
    received_relative_path: &str,
    partial_placement: &PartialPlacement,
) -> PathBuf {
    let mut path_components = received_relative_path.split('/');
    let mut partial_path = match partial_placement {
        PartialPlacement::OfferFolder { folder_name, .. } => download_directory.join(folder_name),
        PartialPlacement::BesideSavedName => {
            let top_level_name = path_components.next().unwrap_or_default();
            download_directory.join(format!(".{top_level_name}{REQUESTED_PARTIAL_NAME_SUFFIX}"))
        }
    };
    partial_path.extend(path_components);
    partial_path
}

/// The saved path of the entry at `received_relative_path` in
/// `download_directory`: its top-level component becomes the saved name
/// `saved_name_by_received_name` gives it.
fn build_saved_path(
    download_directory: &Path,
    received_relative_path: &str,
    saved_name_by_received_name: &HashMap<&str, &str>,
) -> PathBuf {
    let mut path_components = received_relative_path.split('/');
    let top_level_name = path_components.next().unwrap_or_default();
    let saved_name = saved_name_by_received_name
        .get(top_level_name)
        .copied()
        .unwrap_or(top_level_name);
    let mut saved_path = download_directory.join(saved_name);
    saved_path.extend(path_components);
    saved_path
}

/// Refuse the partial entry at `partial_path`, whose metadata read without
/// following a link is `entry_metadata`, unless this process's user owns it
/// and, on Unix, a partial file has no other name on the disk.
///
/// Example: a partial file `notes.txt` that is a hard link of `kept.txt` gives
/// `PartialLinkedElsewhere` naming `notes.txt`.
///
/// # Errors
/// [`DownloadReceiveError::PartialOwnedByOtherAccount`] for an entry of
/// another account, [`DownloadReceiveError::PartialLinkedElsewhere`] for a file
/// with more than one link, and [`DownloadReceiveError::Failed`] with
/// [`TransferFailure::WriteFailed`] for an owner that cannot be read.
fn check_partial_entry(
    partial_path: &Path,
    entry_metadata: &std::fs::Metadata,
) -> Result<(), DownloadReceiveError> {
    let is_own_partial_entry = koshi_ipc::transport::is_entry_owned_by_own_user(partial_path)
        .map_err(|owner_error| build_failed(build_write_failure(&owner_error)))?;
    if !is_own_partial_entry {
        return Err(DownloadReceiveError::PartialOwnedByOtherAccount {
            partial_path: sanitize_reported_text(&partial_path.display().to_string()),
        });
    }
    #[cfg(unix)]
    if entry_metadata.is_file() && std::os::unix::fs::MetadataExt::nlink(entry_metadata) != 1 {
        return Err(DownloadReceiveError::PartialLinkedElsewhere {
            partial_path: sanitize_reported_text(&partial_path.display().to_string()),
        });
    }
    #[cfg(not(unix))]
    let _ = entry_metadata;
    Ok(())
}

/// One entry under a top-level partial folder.
struct PartialTreeEntry {
    /// The entry's path.
    path: PathBuf,
    /// What the entry is, without following a symbolic link.
    file_type: FileType,
}

/// Every entry under the folder `root_path`, each folder before what it
/// holds. A symbolic link is listed, never followed. `work_progress` gets a
/// step for each entry listed.
fn list_partial_tree(
    root_path: &Path,
    work_progress: &WorkProgress,
) -> io::Result<Vec<PartialTreeEntry>> {
    let mut partial_tree = Vec::new();
    let mut pending_folders = vec![root_path.to_path_buf()];
    while let Some(folder_path) = pending_folders.pop() {
        for directory_entry in std::fs::read_dir(&folder_path)? {
            let directory_entry = directory_entry?;
            work_progress.record_step();
            let file_type = directory_entry.file_type()?;
            if file_type.is_dir() {
                pending_folders.push(directory_entry.path());
            }
            partial_tree.push(PartialTreeEntry {
                path: directory_entry.path(),
                file_type,
            });
        }
    }
    Ok(partial_tree)
}

/// Delete what sits under the top-level partial entry `root_path` and that
/// `needed_kind_by_path` does not name with the same kind, and drop the open
/// files of `prior_file_by_partial_path` under each deleted path first. A
/// root of the wrong kind is deleted whole. `work_progress` gets a step for
/// each entry listed ([`list_partial_tree`]).
fn remove_unneeded_partial_entries(
    root_path: &Path,
    needed_kind_by_path: &HashMap<&Path, TransferEntryKind>,
    prior_file_by_partial_path: &mut HashMap<PathBuf, ReceivingFile>,
    work_progress: &WorkProgress,
) -> io::Result<()> {
    let Ok(root_metadata) = root_path.symlink_metadata() else {
        return Ok(());
    };
    let is_needed =
        |entry_path: &Path, file_type: FileType| match needed_kind_by_path.get(entry_path) {
            Some(TransferEntryKind::File) => file_type.is_file(),
            Some(TransferEntryKind::Folder) => file_type.is_dir(),
            None => false,
        };
    let mut remove_entry = |entry_path: &Path, file_type: FileType| {
        prior_file_by_partial_path.retain(|partial_path, _| !partial_path.starts_with(entry_path));
        remove_partial_entry(entry_path, file_type)
    };
    if !is_needed(root_path, root_metadata.file_type()) {
        return remove_entry(root_path, root_metadata.file_type());
    }
    if !root_metadata.is_dir() {
        return Ok(());
    }
    for partial_tree_entry in list_partial_tree(root_path, work_progress)?.iter().rev() {
        if !is_needed(&partial_tree_entry.path, partial_tree_entry.file_type) {
            remove_entry(&partial_tree_entry.path, partial_tree_entry.file_type)?;
        }
    }
    Ok(())
}

/// Delete the entry at `entry_path` of kind `file_type`: a folder with what
/// it holds, and a symbolic link itself, never its target.
fn remove_partial_entry(entry_path: &Path, file_type: FileType) -> io::Result<()> {
    if file_type.is_dir() {
        return std::fs::remove_dir_all(entry_path);
    }
    #[cfg(windows)]
    if std::os::windows::fs::FileTypeExt::is_symlink_dir(&file_type) {
        return std::fs::remove_dir(entry_path);
    }
    std::fs::remove_file(entry_path)
}

/// Set the download mark on the partial entry `partial_path`
/// ([`koshi_paths::download_mark::set_download_mark`]). A mark that cannot be
/// set leaves the entry unmarked and logs a warning that names the entry by
/// `received_relative_path` and gives the reason, such as
/// `photos/a.txt` and `Access is denied. (os error 5)`.
fn mark_partial_entry(partial_path: &Path, received_relative_path: &str) {
    if let Err(mark_error) = koshi_paths::download_mark::set_download_mark(partial_path) {
        tracing::warn!(
            entry_path = %sanitize_reported_text(received_relative_path),
            %mark_error,
            "a downloaded entry is saved without the download mark"
        );
    }
}

/// The receiving state of the partial file `partial_path` an earlier run
/// left, holding every byte it has ([`ReceivingFile::from_held_file`]).
/// `work_progress` gets a step for each block hashed.
///
/// # Errors
/// [`DownloadReceiveError::Failed`] with [`TransferFailure::WriteFailed`]
/// when it cannot be opened or read.
fn open_prior_partial_file(
    partial_path: &Path,
    work_progress: &WorkProgress,
) -> Result<ReceivingFile, DownloadReceiveError> {
    ReceivingFile::from_held_file(partial_path.to_path_buf(), work_progress)
        .map_err(|open_error| build_failed(build_write_failure(&open_error)))
}

/// The first of `top_level_names` that equals, without regard to case, the
/// partial name (`.<name>.koshi-partial`) or the replaced name
/// (`.<name>.koshi-replaced`) of another of them, with that other name.
///
/// Example: `[".a.koshi-partial", "a"]` gives `(".a.koshi-partial", "a")`,
/// and `["a", "b"]` gives `None`.
fn find_name_of_partial_entry<'name>(
    top_level_names: &[&'name str],
) -> Option<(&'name str, &'name str)> {
    let owner_name_by_copy_name: HashMap<String, &str> = top_level_names
        .iter()
        .flat_map(|owner_name| {
            [
                format!(".{owner_name}{REQUESTED_PARTIAL_NAME_SUFFIX}"),
                format!(".{owner_name}{REPLACED_NAME_SUFFIX}"),
            ]
            .map(|copy_name| (copy_name.to_lowercase(), *owner_name))
        })
        .collect();
    top_level_names.iter().find_map(|entry_name| {
        owner_name_by_copy_name
            .get(&entry_name.to_lowercase())
            .map(|owner_name| (*entry_name, *owner_name))
    })
}

/// The byte of the download lock file that stands for `saved_name` in the
/// folder `canonical_directory`: the first 8 bytes of the SHA-256 of the
/// folder's path, a NUL byte and the name, read as a big-endian number and
/// shifted right by one bit, so it stays below `2^63`. On macOS and Windows
/// the path and the name are lowercased first.
fn compute_name_lock_offset(canonical_directory: &Path, saved_name: &str) -> u64 {
    let lock_key = format!("{}\0{saved_name}", canonical_directory.display());
    #[cfg(any(target_os = "macos", windows))]
    let lock_key = lock_key.to_lowercase();
    let key_sha256 = sha2::Sha256::digest(lock_key.as_bytes());
    let mut offset_bytes = [0u8; 8];
    offset_bytes.copy_from_slice(&key_sha256[..8]);
    u64::from_be_bytes(offset_bytes) >> 1
}

/// Create the empty partial file `partial_path` with create-new. On Unix the
/// file starts with mode `0600`.
fn create_partial_file(partial_path: &Path) -> io::Result<()> {
    let mut file_options = OpenOptions::new();
    file_options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut file_options, 0o600);
    file_options.open(partial_path)?;
    Ok(())
}

/// Move `partial_path` to the first free name of `received_name` in
/// `download_directory`: `report.pdf`, then `report (2).pdf`,
/// `report (3).pdf`, … ([`format_copy_name`],
/// [`koshi_paths::rename_without_replacing`]), and hand back the name it took.
///
/// # Errors
/// [`TransferFailure::WriteFailed`] for a move that fails for any reason
/// other than a taken name.
fn move_to_first_free_name(
    partial_path: &Path,
    download_directory: &Path,
    received_name: &str,
) -> Result<String, TransferFailure> {
    let mut copy_number = 1u64;
    loop {
        let candidate_name = format_copy_name(received_name, copy_number);
        match koshi_paths::rename_without_replacing(
            partial_path,
            &download_directory.join(&candidate_name),
        ) {
            Ok(()) => return Ok(candidate_name),
            Err(move_error) if move_error.kind() == io::ErrorKind::AlreadyExists => {
                copy_number += 1;
            }
            Err(move_error) => return Err(build_write_failure(&move_error)),
        }
    }
}

/// Move `partial_path` to `destination_path`, replacing what is there.
///
/// - Nothing there: a move that replaces nothing.
/// - A file or a symbolic link there, and a file to move: a rename over it,
///   which replaces a link itself, never its target.
/// - Otherwise: the old entry moves to `replaced_path`, the new one moves in,
///   and the old one is deleted. A move in that fails moves the old entry
///   back.
///
/// # Errors
/// The error of a move. An old entry that cannot be deleted stays at
/// `replaced_path` with a warning.
fn replace_entry(
    partial_path: &Path,
    destination_path: &Path,
    replaced_path: &Path,
) -> io::Result<()> {
    let destination_type = match destination_path.symlink_metadata() {
        Ok(destination_metadata) => destination_metadata.file_type(),
        Err(metadata_error) if metadata_error.kind() == io::ErrorKind::NotFound => {
            return koshi_paths::rename_without_replacing(partial_path, destination_path);
        }
        Err(metadata_error) => return Err(metadata_error),
    };
    let is_destination_folder = destination_type.is_dir();
    #[cfg(windows)]
    let is_destination_folder = is_destination_folder
        || std::os::windows::fs::FileTypeExt::is_symlink_dir(&destination_type);
    if partial_path.symlink_metadata()?.is_file() && !is_destination_folder {
        return std::fs::rename(partial_path, destination_path);
    }
    koshi_paths::rename_without_replacing(destination_path, replaced_path)?;
    if let Err(move_error) = koshi_paths::rename_without_replacing(partial_path, destination_path) {
        let _ = std::fs::rename(replaced_path, destination_path);
        return Err(move_error);
    }
    if let Err(remove_error) = remove_partial_entry(replaced_path, destination_type) {
        tracing::warn!(
            %remove_error,
            "a replaced download entry stays beside the new one"
        );
    }
    Ok(())
}

/// Whether `download_directory` is a folder. The download folder of the OS
/// ([`koshi_paths::resolve_download_directory`]) is made when it is missing.
fn is_present_download_directory(download_directory: &Path) -> bool {
    if download_directory.is_dir() {
        return true;
    }
    let is_download_directory_of_os =
        koshi_paths::resolve_download_directory().as_deref() == Some(download_directory);
    is_download_directory_of_os && std::fs::create_dir_all(download_directory).is_ok()
}

/// Write `transfer_failure` to the session as `TransferFailed` and return it
/// as [`DownloadReceiveError::Failed`].
fn fail_transfer(
    frame_writer: &mut FrameWriter,
    transfer_failure: TransferFailure,
) -> DownloadReceiveError {
    send_transfer_failure(frame_writer, transfer_failure.clone());
    build_failed(transfer_failure)
}

/// [`DownloadReceiveError::Failed`] with `transfer_failure`.
fn build_failed(transfer_failure: TransferFailure) -> DownloadReceiveError {
    DownloadReceiveError::Failed { transfer_failure }
}

/// The error `transfer_receive_end` gives: a failure of either side is
/// [`DownloadReceiveError::Failed`], and an ended connection is
/// [`DownloadReceiveError::LinkEnded`].
fn build_receive_error(transfer_receive_end: TransferReceiveEnd) -> DownloadReceiveError {
    match transfer_receive_end {
        TransferReceiveEnd::Failed(transfer_failure)
        | TransferReceiveEnd::SenderFailed(transfer_failure) => build_failed(transfer_failure),
        TransferReceiveEnd::Disconnected => DownloadReceiveError::LinkEnded,
    }
}

/// [`TransferFailure::WriteFailed`] for `io_error`, filtered by
/// [`sanitize_reported_text`].
fn build_write_failure(io_error: &io::Error) -> TransferFailure {
    TransferFailure::WriteFailed {
        error_detail: sanitize_reported_text(&io_error.to_string()),
    }
}

/// [`TransferFailure::MalformedFrame`] naming `error_detail`.
fn build_malformed_failure(error_detail: &str) -> TransferFailure {
    TransferFailure::MalformedFrame {
        error_detail: error_detail.to_string(),
    }
}

#[cfg(test)]
mod tests;
