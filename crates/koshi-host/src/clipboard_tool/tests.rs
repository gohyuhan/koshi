//! Tests for finding a clipboard program and for the text of each error.

use super::*;

use std::time::Duration;

#[test]
fn a_tool_that_is_not_installed_is_not_found() {
    assert_eq!(
        run_clipboard_tool(
            "koshi-no-such-clipboard-tool",
            &[],
            None,
            Instant::now() + Duration::from_secs(5)
        ),
        Err(ClipboardToolError::NotFound {
            tool_name: "koshi-no-such-clipboard-tool"
        })
    );
}

#[test]
fn each_tool_error_names_what_happened() {
    assert_eq!(
        ClipboardToolError::NotFound {
            tool_name: "pbcopy"
        }
        .to_string(),
        "pbcopy is not installed"
    );
    assert_eq!(
        ClipboardToolError::TimedOut.to_string(),
        "the clipboard did not answer in time"
    );
    assert_eq!(
        ClipboardToolError::Failed {
            error_detail: "pbcopy ended with exit status: 1".to_string()
        }
        .to_string(),
        "pbcopy ended with exit status: 1"
    );
}

#[test]
fn a_clipboard_run_keeps_the_timeout_and_the_text_of_every_other_error() {
    assert_eq!(
        ClipboardToolError::from(ToolRunError::TimedOut),
        ClipboardToolError::TimedOut
    );
    assert_eq!(
        ClipboardToolError::from(ToolRunError::NotStarted {
            error_kind: std::io::ErrorKind::PermissionDenied,
            error_detail: "xclip cannot start: denied".to_string()
        }),
        ClipboardToolError::Failed {
            error_detail: "xclip cannot start: denied".to_string()
        }
    );
    assert_eq!(
        ClipboardToolError::from(ToolRunError::Failed {
            error_detail: "xclip ended with exit status: 1".to_string()
        }),
        ClipboardToolError::Failed {
            error_detail: "xclip ended with exit status: 1".to_string()
        }
    );
}
