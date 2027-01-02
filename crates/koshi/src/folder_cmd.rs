//! The `koshi folder` command.

use std::path::Path;

use koshi_core::text::sanitize_text_to_byte_count;
use koshi_daemon::session_folder::SessionFolder;
use koshi_ipc::remote_servers::SavedServerLookup;
use koshi_ipc::router::{RouterRequestKind, RouterResult};
use koshi_link::error::CliError;
use koshi_link::ipc_client;
use koshi_link::router_client::submit_router_request;

/// Mount or unmount the session folder of the saved server `server_reference`.
pub fn run_folder_command(server_reference: &str, should_close: bool) -> Result<(), CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    let server_name = format_printed_text(server_reference);
    let request_kind = if should_close {
        RouterRequestKind::CloseSessionFolder {
            server_reference: server_reference.to_string(),
        }
    } else {
        RouterRequestKind::OpenSessionFolder {
            server_reference: server_reference.to_string(),
        }
    };
    match submit_router_request(&runtime_directory, request_kind)? {
        RouterResult::SessionFolderOpened {
            mount_path,
            waiting_edit_count,
        } => {
            println!("{}", mount_path.display());
            match waiting_edit_count {
                0 => {}
                1 => eprintln!(
                    "1 edit waits for {server_name}. Each terminal attached to {server_name} shows a card for it."
                ),
                _ => eprintln!(
                    "{waiting_edit_count} edits wait for {server_name}. Each terminal attached to {server_name} shows a card for them."
                ),
            }
            Ok(())
        }
        RouterResult::SessionFolderClosed => Ok(()),
        RouterResult::Error(refusal) => Err(CliError::Runtime {
            detail: refusal.message,
        }),
        unexpected_result => Err(CliError::Runtime {
            detail: format!("unexpected router answer: {unexpected_result:?}"),
        }),
    }
}

/// Save a copy of each file that waits for the saved server `server_reference`
/// into `keep_directory`, and print the path of each copy. The files keep
/// waiting. The folder of the server has to be closed.
///
/// # Errors
/// [`CliError::Runtime`] for a server that is not saved, for a state folder
/// that does not open, and when a file has no copy.
pub fn run_keep_copies_command(
    server_reference: &str,
    keep_directory: &Path,
) -> Result<(), CliError> {
    let build_runtime_error = |detail: String| CliError::Runtime { detail };
    let data_directory = koshi_paths::resolve_data_directory()
        .ok_or_else(|| build_runtime_error("this machine has no data directory".to_string()))?;
    let server_store =
        koshi_link::remote_client::load_saved_server_store_from_directory(&data_directory)
            .map_err(|load_error| build_runtime_error(load_error.to_string()))?;
    let SavedServerLookup::Saved(saved_server) = server_store.find_saved_server(server_reference)
    else {
        return Err(build_runtime_error(format!(
            "no one saved server is named {server_reference}"
        )));
    };
    let session_folder = SessionFolder::open_to_keep_copies(&data_directory, saved_server)
        .map_err(|open_error| {
            build_runtime_error(format!(
                "the session folder did not open: {open_error}. While it is mounted, its files \
                 open under ~/koshi/{server_reference}"
            ))
        })?;
    let mut missing_copy_count = 0;
    for kept_copy in session_folder.keep_waiting_copies(keep_directory) {
        match kept_copy.copy_result {
            Ok(kept_path) => println!("{}", format_printed_text(&kept_path.display().to_string())),
            Err(failure_text) => {
                eprintln!(
                    "{}: {}",
                    format_printed_text(&kept_copy.path_names.join("/")),
                    format_printed_text(&failure_text)
                );
                missing_copy_count += 1;
            }
        }
    }
    session_folder.close();
    match missing_copy_count {
        0 => Ok(()),
        _ => Err(build_runtime_error(format!(
            "{missing_copy_count} waiting files have no copy"
        ))),
    }
}

/// `text`, which holds names of a server, with every character that
/// [`sanitize_text_to_byte_count`] removes removed.
fn format_printed_text(text: &str) -> String {
    sanitize_text_to_byte_count(text, usize::MAX)
}
