//! The `koshi folder` command.

use koshi_ipc::router::{RouterRequestKind, RouterResult};
use koshi_link::error::CliError;
use koshi_link::ipc_client;
use koshi_link::router_client::submit_router_request;

/// Mount or unmount the session folder of the saved server `server_reference`.
pub fn run_folder_command(server_reference: &str, should_close: bool) -> Result<(), CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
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
        RouterResult::SessionFolderOpened { mount_path } => {
            println!("{}", mount_path.display());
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
