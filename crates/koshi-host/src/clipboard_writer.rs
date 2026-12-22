//! Writes text to the clipboard of a Mac.

use std::time::Instant;

use crate::clipboard_tool::{run_clipboard_tool, ClipboardToolError};

/// The JavaScript that `osascript` runs to put its standard input on the
/// pasteboard its first argument names, as plain UTF-8 text, byte for byte.
const WRITE_PLAIN_TEXT_SCRIPT: &str = r#"
ObjC.import("AppKit");
function run(script_arguments) {
    const text_data = $.NSFileHandle.fileHandleWithStandardInput.readDataToEndOfFile;
    const pasteboard = $.NSPasteboard.pasteboardWithName("Apple CFPasteboard " + script_arguments[0]);
    pasteboard.clearContents;
    if (!pasteboard.setDataForType(text_data, "public.utf8-plain-text")) {
        throw new Error("the clipboard refused the text");
    }
}
"#;

/// Put `clipboard_text` on this Mac's clipboard as plain text, byte for byte.
/// The program that writes it is stopped at `deadline`.
///
/// `pbcopy` writes the text. `osascript` writes a text that `pbcopy` changes:
/// one that starts with `{\rtf`, `%!PS` or U+FEFF.
///
/// # Errors
/// [`ClipboardToolError`] when the program is not found, does not finish by
/// `deadline`, or fails.
pub fn write_clipboard_text(
    clipboard_text: &str,
    deadline: Instant,
) -> Result<(), ClipboardToolError> {
    write_pasteboard_text("general", clipboard_text, deadline)
}

/// Put `clipboard_text` on the pasteboard `pasteboard_name`, as
/// [`write_clipboard_text`] states. The names are those of `pbcopy -pboard`:
/// `general`, the clipboard, `ruler`, `find` and `font`.
///
/// # Errors
/// As [`write_clipboard_text`].
fn write_pasteboard_text(
    pasteboard_name: &str,
    clipboard_text: &str,
    deadline: Instant,
) -> Result<(), ClipboardToolError> {
    let (tool_name, tool_arguments): (&'static str, &[&str]) =
        if is_changed_by_pbcopy(clipboard_text) {
            (
                "osascript",
                &[
                    "-l",
                    "JavaScript",
                    "-e",
                    WRITE_PLAIN_TEXT_SCRIPT,
                    pasteboard_name,
                ],
            )
        } else {
            ("pbcopy", &["-pboard", pasteboard_name])
        };
    let tool_input = clipboard_text.as_bytes().to_vec();
    run_clipboard_tool(tool_name, tool_arguments, Some(tool_input), deadline)?;
    Ok(())
}

/// Whether `pbcopy` puts something other than `clipboard_text` on the
/// clipboard. `pbcopy` keeps text that starts with `{\rtf` as rich text, keeps
/// text that starts with an Encapsulated PostScript header, such as
/// `%!PS-Adobe-2.0 EPSF-1.2`, as a picture, and removes a leading U+FEFF. Every
/// text that starts with `%!PS` gives `true`.
fn is_changed_by_pbcopy(clipboard_text: &str) -> bool {
    clipboard_text.starts_with("{\\rtf")
        || clipboard_text.starts_with("%!PS")
        || clipboard_text.starts_with('\u{feff}')
}

#[cfg(test)]
mod tests;
