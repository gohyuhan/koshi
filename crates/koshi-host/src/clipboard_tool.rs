//! Runs a clipboard program of this machine, such as `pbpaste` or `wl-paste`,
//! and stops it at a deadline.

use std::fmt;
use std::process::Command;
use std::time::Instant;

use crate::tool_run::{run_tool_by_deadline, ToolRunError};
use crate::viewer_tools::find_real_viewer_tool;

/// Why a clipboard program did not do its work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardToolError {
    /// The program is not on this process's `PATH`.
    NotFound {
        /// The name of the program, such as `pbcopy`.
        tool_name: &'static str,
    },
    /// The program did not finish by the deadline, and was stopped.
    TimedOut,
    /// The program did not start, or it failed.
    Failed {
        /// What failed.
        error_detail: String,
    },
}

impl fmt::Display for ClipboardToolError {
    /// `pbcopy is not installed`, `the clipboard did not answer in time`, or
    /// the detail of the failure.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClipboardToolError::NotFound { tool_name } => {
                write!(formatter, "{tool_name} is not installed")
            }
            ClipboardToolError::TimedOut => {
                formatter.write_str("the clipboard did not answer in time")
            }
            ClipboardToolError::Failed { error_detail } => formatter.write_str(error_detail),
        }
    }
}

impl From<ToolRunError> for ClipboardToolError {
    /// `TimedOut` stays `TimedOut`. Every other error is `Failed` with its
    /// text.
    fn from(run_error: ToolRunError) -> Self {
        match run_error {
            ToolRunError::TimedOut => ClipboardToolError::TimedOut,
            _ => ClipboardToolError::Failed {
                error_detail: run_error.to_string(),
            },
        }
    }
}

/// Run `tool_name`, found by [`find_real_viewer_tool`] on this process's
/// `PATH`, with `tool_arguments` and `tool_input` ([`run_tool_by_deadline`]).
/// On macOS the program runs with `LC_ALL=en_US.UTF-8`: `pbcopy` and
/// `pbpaste` then read and write UTF-8.
///
/// # Errors
/// [`ClipboardToolError::NotFound`] when the program is not found, and what
/// [`run_tool_by_deadline`] gives.
pub(crate) fn run_clipboard_tool(
    tool_name: &'static str,
    tool_arguments: &[&str],
    tool_input: Option<Vec<u8>>,
    deadline: Instant,
) -> Result<Vec<u8>, ClipboardToolError> {
    let path_entries = std::env::var_os("PATH");
    let tool_path = find_real_viewer_tool(tool_name, path_entries.as_deref())
        .ok_or(ClipboardToolError::NotFound { tool_name })?;
    let mut tool_command = Command::new(tool_path);
    tool_command.args(tool_arguments);
    if cfg!(target_os = "macos") {
        tool_command.env("LC_ALL", "en_US.UTF-8");
    }
    Ok(run_tool_by_deadline(
        tool_command,
        tool_name,
        tool_input,
        u64::MAX,
        deadline,
    )?)
}

#[cfg(test)]
mod tests;
