//! What the router and a terminal of the same machine tell each other about one
//! session folder, and where the folder keeps its state.
//!
//! A terminal attached to a saved server sends one
//! [`FollowSessionFolder`](crate::router::RouterRequestKind::FollowSessionFolder)
//! on its own connection. The router answers it with one
//! [`SessionFolderChange`](crate::session_folder::SessionFolderChange) that
//! holds every edit that waits, and with one more after each change of the
//! folder, until either end closes the connection. A later change names only
//! the edits that it changed. Edits that do not fit in one
//! frame go ahead of their change, in
//! [`WaitingEditsPart`](crate::router::RouterResult::WaitingEditsPart) answers.
//!
//! A person's answer to a waiting edit goes out as one
//! [`AnswerWaitingEdit`](crate::router::RouterRequestKind::AnswerWaitingEdit).
//! One answer that sends several edits goes out as one
//! [`SendWaitingEdits`](crate::router::RouterRequestKind::SendWaitingEdits).

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::file_service::WrittenRange;
use crate::transfer::count_json_bytes;

#[cfg(test)]
mod tests;

/// The most changed ranges one [`ShownEdit`] lists.
pub const MAX_SHOWN_RANGE_COUNT: usize = 4;

/// The most JSON bytes of the waiting edits in one frame: 1 MiB. One edit that
/// is larger goes alone.
const MAX_WAITING_EDITS_BYTE_COUNT: usize = 1024 * 1024;

/// How many edits wait in one mounted session folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderWaitingEditCount {
    /// The folder's name under `~/koshi`, such as `desk`.
    pub folder_name: String,
    /// How many edits of the folder's outbox wait for an answer: `1` or more.
    pub waiting_edit_count: u32,
}

/// The state of one session folder, and the event that led to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionFolderChange {
    /// Where the folder is mounted, such as `/home/user/koshi/desk`, or `None`
    /// while it is not mounted.
    #[serde(default, with = "crate::local_path::optional")]
    pub mount_path: Option<PathBuf>,
    /// What changed among the edits that wait in the folder's outbox.
    pub waiting_edits_change: WaitingEditsChange,
    /// `false` once a call to the server ended with no answer, until the
    /// server answers again.
    pub is_server_reachable: bool,
    /// What happened, or `None` for the first change of a connection and for a
    /// change that the other fields state whole.
    pub folder_event: Option<SessionFolderEvent>,
}

impl SessionFolderChange {
    /// Take out the leading edits that do not fit in one frame with the rest,
    /// as lists that each fit in one frame. The last edits stay in the change.
    #[must_use]
    pub fn take_waiting_edits_parts(&mut self) -> Vec<Vec<WaitingEdit>> {
        let Some(waiting_edits) = self.waiting_edits_change.get_waiting_edits_mut() else {
            return Vec::new();
        };
        let mut waiting_edits_parts = Vec::new();
        let mut last_part = Vec::new();
        let mut last_part_byte_count = 0;
        for waiting_edit in std::mem::take(waiting_edits) {
            let edit_byte_count = count_json_bytes(&waiting_edit);
            if !last_part.is_empty()
                && last_part_byte_count + edit_byte_count > MAX_WAITING_EDITS_BYTE_COUNT
            {
                waiting_edits_parts.push(std::mem::take(&mut last_part));
                last_part_byte_count = 0;
            }
            last_part_byte_count += edit_byte_count;
            last_part.push(waiting_edit);
        }
        *waiting_edits = last_part;
        waiting_edits_parts
    }

    /// Put `leading_edits`, the edits of every part that came before this
    /// change, in front of the edits it holds.
    pub fn add_leading_waiting_edits(&mut self, mut leading_edits: Vec<WaitingEdit>) {
        if let Some(waiting_edits) = self.waiting_edits_change.get_waiting_edits_mut() {
            leading_edits.append(waiting_edits);
            *waiting_edits = leading_edits;
        }
    }
}

/// What one [`SessionFolderChange`] changed among the waiting edits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WaitingEditsChange {
    /// These are all the edits that wait, in entry-number order. An edit that
    /// is not here no longer waits. Empty for a folder that is not mounted.
    Every {
        /// The edits.
        waiting_edits: Vec<WaitingEdit>,
    },
    /// These edits are new, or replace the edits with their entry numbers.
    Changed {
        /// The edits.
        waiting_edits: Vec<WaitingEdit>,
    },
    /// This edit no longer waits.
    Removed {
        /// The number of its outbox entry.
        entry_number: u64,
    },
    /// The same edits wait.
    Unchanged,
}

impl WaitingEditsChange {
    fn get_waiting_edits_mut(&mut self) -> Option<&mut Vec<WaitingEdit>> {
        match self {
            WaitingEditsChange::Every { waiting_edits }
            | WaitingEditsChange::Changed { waiting_edits } => Some(waiting_edits),
            WaitingEditsChange::Removed { .. } | WaitingEditsChange::Unchanged => None,
        }
    }

    /// Apply this change to `waiting_edit_by_entry_number`.
    pub fn apply_to(self, waiting_edit_by_entry_number: &mut BTreeMap<u64, WaitingEdit>) {
        match self {
            WaitingEditsChange::Every { waiting_edits } => {
                *waiting_edit_by_entry_number = waiting_edits
                    .into_iter()
                    .map(|waiting_edit| (waiting_edit.entry_number, waiting_edit))
                    .collect();
            }
            WaitingEditsChange::Changed { waiting_edits } => {
                waiting_edit_by_entry_number.extend(
                    waiting_edits
                        .into_iter()
                        .map(|waiting_edit| (waiting_edit.entry_number, waiting_edit)),
                );
            }
            WaitingEditsChange::Removed { entry_number } => {
                waiting_edit_by_entry_number.remove(&entry_number);
            }
            WaitingEditsChange::Unchanged => {}
        }
    }
}

/// One event of a session folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionFolderEvent {
    /// The server saved the edit of one file.
    EditSaved {
        /// The file's path on the server.
        path_names: Vec<String>,
    },
    /// The server did not delete a file that this machine deleted, and the folder
    /// shows the file again.
    DeletionRefused {
        /// The file's path on the server.
        path_names: Vec<String>,
        /// Why, such as `no write permission`.
        reason_text: String,
    },
    /// A program of this machine listed a folder with entries that this machine
    /// cannot show. A mounted folder names each of its folders once.
    NamesHidden {
        /// The names.
        hidden_names: HiddenNames,
    },
    /// The server refused this machine's grant, and the folder unmounted.
    GrantEnded {
        /// How many edits stay in the outbox.
        waiting_edit_count: usize,
    },
}

/// The entries of one folder of the server that the viewer's machine cannot
/// show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiddenNames {
    /// The path of the folder on the server, such as `/home/user/proj`.
    pub folder_path: String,
    /// How many entries this machine cannot show. At least 1.
    pub hidden_name_count: usize,
    /// The first of those names, at most 3, with U+FFFD for the parts that are
    /// not valid text.
    pub first_hidden_names: Vec<String>,
}

/// One edit that waits in the outbox of a session folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingEdit {
    /// The number of the outbox entry.
    pub entry_number: u64,
    /// The revision of the edit's bytes. Each save of the file by an app gives
    /// another one, and so does each start of the folder.
    pub edit_revision: u64,
    /// The file's path on the server. Empty for an entry whose stored files
    /// hold no path that reads.
    pub path_names: Vec<String>,
    /// What the edit waits for.
    pub edit_state: WaitingEditState,
}

/// What a waiting edit waits for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WaitingEditState {
    /// The router sends the edit by itself.
    WaitingToSend,
    /// The router sends the edit once a person answers
    /// [`Send`](WaitingEditAnswer::Send).
    NeedsChoice,
    /// The file is deleted on this machine. The router deletes the server's file
    /// once a person answers [`Send`](WaitingEditAnswer::Send).
    DeletionNeedsChoice,
    /// The server's file changed since the edit started.
    ChangedOnServer {
        /// The file name [`SaveCopy`](WaitingEditAnswer::SaveCopy) gives this
        /// edit, such as `report (laptop).pdf`.
        copy_file_name: String,
    },
    /// The server's file is gone.
    GoneFromServer,
    /// The server refused to save the edit.
    Refused {
        /// Why, such as `no space left on device`.
        reason_text: String,
        /// Whether [`Send`](WaitingEditAnswer::Send) can succeed.
        can_send_again: bool,
    },
    /// The stored files of the edit do not read.
    Unreadable {
        /// Why.
        reason_text: String,
    },
}

/// One edit of a
/// [`SendWaitingEdits`](crate::router::RouterRequestKind::SendWaitingEdits).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentWaitingEdit {
    /// The number of the edit's outbox entry.
    pub entry_number: u64,
    /// The `edit_revision` of the [`WaitingEdit`] that the person saw.
    pub edit_revision: u64,
}

/// A person's answer to a waiting edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WaitingEditAnswer {
    /// Send the edit. Applies to `NeedsChoice`, to `DeletionNeedsChoice`, and to a
    /// `Refused` that can be sent again.
    Send,
    /// Delete the edit. Applies to every state.
    Discard,
    /// Give the edit's details, and change nothing. Applies to every state but
    /// `Unreadable`, whose stored files hold no details that read.
    Show,
    /// Replace the server's file with this edit's whole file. Applies to
    /// `ChangedOnServer`.
    Overwrite,
    /// Save this edit's whole file beside the server's file, under
    /// `copy_file_name`. Applies to `ChangedOnServer`.
    SaveCopy,
    /// Create the file on the server again, with this edit's whole file.
    /// Applies to `GoneFromServer`.
    CreateAgain,
    /// Save this edit's whole file in `download_directory`, a folder of this
    /// machine, and delete the edit. Applies to `GoneFromServer` and
    /// `Refused`.
    KeepOnViewer {
        /// The absolute path of the folder, such as `/home/user/Downloads`.
        #[serde(with = "crate::local_path")]
        download_directory: PathBuf,
    },
}

/// What an answer to a waiting edit did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WaitingEditOutcome {
    /// The edit waits to be sent, or is deleted.
    Applied,
    /// Another answer ended the question, or holds the edit. Nothing changed.
    AnsweredElsewhere,
    /// The details [`Show`](WaitingEditAnswer::Show) asked for.
    Shown(ShownEdit),
    /// The file [`KeepOnViewer`](WaitingEditAnswer::KeepOnViewer) saved on this
    /// machine.
    KeptOnViewer {
        /// Where it is, such as `/home/user/Downloads/report.pdf`.
        #[serde(with = "crate::local_path")]
        kept_path: PathBuf,
    },
}

/// The details of one waiting edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShownEdit {
    /// The file's path on the server.
    pub path_names: Vec<String>,
    /// The file's length once the edit is saved.
    pub file_length_bytes: u64,
    /// The first changed ranges in offset order, at most
    /// [`MAX_SHOWN_RANGE_COUNT`].
    pub first_written_ranges: Vec<WrittenRange>,
    /// How many changed ranges the edit holds.
    pub written_range_count: usize,
}

/// The 64-bit FNV-1a hash of `input_bytes`, as 16 lowercase hex
/// characters.
#[must_use]
pub fn compute_fnv1a_64_hex(input_bytes: &[u8]) -> String {
    let mut input_hash: u64 = 0xcbf2_9ce4_8422_2325;
    for input_byte in input_bytes {
        input_hash ^= u64::from(*input_byte);
        input_hash = input_hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{input_hash:016x}")
}

/// The folder that holds the state of every session folder:
/// `<data directory>/session-folders`.
#[must_use]
pub fn resolve_session_folder_states_path(data_directory: &Path) -> PathBuf {
    data_directory.join("session-folders")
}

/// The folder that holds the state of the session folder of the server with
/// `certificate_fingerprint`:
/// `<data directory>/session-folders/<hash of the fingerprint>`.
#[must_use]
pub fn resolve_session_folder_state_path(
    data_directory: &Path,
    certificate_fingerprint: &str,
) -> PathBuf {
    resolve_session_folder_states_path(data_directory)
        .join(compute_fnv1a_64_hex(certificate_fingerprint.as_bytes()))
}

/// Whether the session folder state of `saved_server` under `data_directory`
/// holds an edit that the server does not have ([`has_stored_edits`]). A saved
/// server with no certificate fingerprint has no session folder state, and gives
/// `false`.
#[must_use]
pub fn has_saved_server_stored_edits(
    data_directory: &Path,
    saved_server: &crate::remote_servers::SavedServer,
) -> bool {
    saved_server
        .certificate_fingerprint
        .as_deref()
        .is_some_and(|certificate_fingerprint| {
            has_stored_edits(&resolve_session_folder_state_path(
                data_directory,
                certificate_fingerprint,
            ))
        })
}

/// Whether `state_folder_path`, the state folder of one session folder, holds
/// an edit that the server does not have: a `.meta` file in `outbox` or
/// `spool`. A folder that cannot be read gives `true`. A missing one gives
/// `false`.
#[must_use]
pub fn has_stored_edits(state_folder_path: &Path) -> bool {
    ["outbox", "spool"].iter().any(|folder_name| {
        match std::fs::read_dir(state_folder_path.join(folder_name)) {
            Ok(mut folder_entries) => folder_entries.any(|folder_entry| match folder_entry {
                Ok(folder_entry) => folder_entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "meta"),
                Err(_) => true,
            }),
            Err(read_error) => read_error.kind() != io::ErrorKind::NotFound,
        }
    })
}
