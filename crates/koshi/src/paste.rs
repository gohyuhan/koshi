//! `koshi paste`: ask the receiving terminal of the pane's session to read its
//! clipboard, then print the text.

use std::io::Write as _;

use koshi_ipc::protocol::{ClipboardReadOutcome, ClipboardReadRefusal};
use koshi_link::error::CliError;
use koshi_link::in_session::InSessionContext;
use koshi_link::ipc_client::read_in_session_clipboard;

/// Run `koshi paste`.
///
/// # Errors
/// [`CliError::InvalidArgs`] outside a pane, and [`CliError::Runtime`] for a
/// refusal from the session or the receiving terminal, or a failed write to
/// standard output.
pub fn run_paste_command() -> Result<(), CliError> {
    run_paste_command_with_targets("c")
}

/// Run `koshi paste` for the OSC 52 clipboard targets `clipboard_targets`.
pub fn run_paste_command_with_targets(clipboard_targets: &str) -> Result<(), CliError> {
    run_paste_command_with_targets_and_flag(clipboard_targets, false)
}

/// Run a clipboard read stand-in for `clipboard_targets`: the stand-in prints
/// the text the session kept after the last pane copy when the receiving
/// terminal refuses or cannot receive.
pub fn run_stand_in_paste_command_with_targets(clipboard_targets: &str) -> Result<(), CliError> {
    run_paste_command_with_targets_and_flag(clipboard_targets, true)
}

fn run_paste_command_with_targets_and_flag(
    clipboard_targets: &str,
    is_read_stand_in: bool,
) -> Result<(), CliError> {
    let in_session_context = match InSessionContext::from_env()? {
        Some(in_session_context) => in_session_context,
        None => {
            return Err(CliError::InvalidArgs {
                detail: "`koshi paste` needs a koshi pane".to_string(),
            })
        }
    };
    match read_in_session_clipboard(
        &in_session_context,
        in_session_context.pane_id,
        clipboard_targets,
        is_read_stand_in,
    )? {
        ClipboardReadOutcome::Text { clipboard_text } => {
            let mut stdout = std::io::stdout();
            stdout
                .write_all(clipboard_text.as_bytes())
                .and_then(|()| stdout.flush())
                .map_err(|write_error| CliError::Runtime {
                    detail: format!("failed to write clipboard text: {write_error}"),
                })
        }
        ClipboardReadOutcome::Refused { refusal } => Err(CliError::Runtime {
            detail: format_paste_refusal(&refusal),
        }),
    }
}

/// The message for a refused clipboard read.
fn format_paste_refusal(refusal: &ClipboardReadRefusal) -> String {
    match refusal {
        ClipboardReadRefusal::NoReceivingTerminal => {
            "no attached terminal can read its clipboard".to_string()
        }
        ClipboardReadRefusal::ReceivingTerminalDisconnected => {
            "the receiving terminal disconnected before it answered".to_string()
        }
        ClipboardReadRefusal::MissingAccess => {
            "access to the receiving terminal's clipboard is missing".to_string()
        }
        ClipboardReadRefusal::SecretPane => "a secret pane does not read a clipboard".to_string(),
        ClipboardReadRefusal::Denied => "the clipboard read was denied".to_string(),
        ClipboardReadRefusal::TimedOut => "the clipboard read timed out".to_string(),
        ClipboardReadRefusal::ReadFailed => {
            "the receiving terminal could not read its clipboard".to_string()
        }
        ClipboardReadRefusal::UnsupportedSelection => {
            "the receiving terminal cannot read the requested selection".to_string()
        }
        ClipboardReadRefusal::ReadingInProgress => {
            "the receiving terminal is already answering another clipboard read".to_string()
        }
        ClipboardReadRefusal::ReplyTooLarge {
            maximum_reply_byte_count,
        } => format!(
            "the clipboard text is too large to send in one reply (limit {maximum_reply_byte_count} bytes)"
        ),
        ClipboardReadRefusal::QuestionLimitReached => {
            "too many questions wait in the receiving terminal to ask for its clipboard".to_string()
        }
    }
}

#[cfg(test)]
mod tests;
