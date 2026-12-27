//! What the router and a terminal of the same machine tell each other about one
//! session folder, and where the folder keeps its state.
//!
//! A terminal attached to a saved server sends one
//! [`FollowSessionFolder`](crate::router::RouterRequestKind::FollowSessionFolder)
//! on its own connection. The router answers it with one
//! [`SessionFolderChange`](crate::session_folder::SessionFolderChange), and with one more after each change of the folder,
//! until either end closes the connection. Each change holds every edit that
//! waits, so a terminal needs no earlier change to read a later one.
//!
//! A person's answer to a waiting edit goes out as one
//! [`AnswerWaitingEdit`](crate::router::RouterRequestKind::AnswerWaitingEdit).

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::file_service::WrittenRange;

#[cfg(test)]
mod tests;

/// The most changed ranges one [`ShownEdit`] lists.
pub const MAX_SHOWN_RANGE_COUNT: usize = 4;

/// The state of one session folder, and the event that led to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionFolderChange {
    /// Where the folder is mounted, such as `/home/user/koshi/desk`, or `None`
    /// while it is not mounted.
    #[serde(default, with = "crate::local_path::optional")]
    pub mount_path: Option<PathBuf>,
    /// Every edit that waits in the folder's outbox, in entry-number order.
    /// Empty while the folder is not mounted.
    pub waiting_edits: Vec<WaitingEdit>,
    /// `false` once a call to the server ended with no answer, until the
    /// server answers again.
    pub is_server_reachable: bool,
    /// What happened, or `None` for the first change of a connection and for a
    /// change that `waiting_edits` and `is_server_reachable` state whole.
    pub folder_event: Option<SessionFolderEvent>,
}

/// One event of a session folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionFolderEvent {
    /// The server saved the edit of one file.
    EditSaved {
        /// The file's path on the server.
        path_names: Vec<String>,
    },
    /// The server refused this machine's grant, and the folder unmounted.
    GrantEnded {
        /// How many edits stay in the outbox.
        waiting_edit_count: usize,
    },
}

/// One edit that waits in the outbox of a session folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingEdit {
    /// The number of the outbox entry.
    pub entry_number: u64,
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

/// A person's answer to a waiting edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WaitingEditAnswer {
    /// Send the edit. Applies to `NeedsChoice`, and to a `Refused` that can be
    /// sent again.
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
