//! OSC parsing for shell markers and working-directory updates, and the OSC
//! commands whose whole text the engine's OSC reader keeps.

use std::path::PathBuf;

use percent_encoding::percent_decode;

use crate::state::ReportedWorkingDirectory;

/// An OSC command whose text the engine's OSC reader keeps whole: every byte
/// after the command's first `;`, with each `;` after it kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OscTextCommand {
    /// `OSC 0`, `OSC 1` and `OSC 2`: the window title.
    Title,
    /// `OSC 7`: the working-directory URI.
    WorkingDirectory,
    /// `OSC 8`: the params and the URI of a hyperlink.
    Hyperlink,
    /// `OSC 9`: a notification body.
    Osc9Notification,
    /// `OSC 777`: a subcommand and its fields.
    Osc777Notification,
    /// `OSC 99`: the metadata and the payload of one notification part.
    Osc99Notification,
}

impl OscTextCommand {
    /// The command that `command_number_bytes`, the bytes of an OSC before
    /// its first `;`, names, or `None` for every other command number:
    /// `2` → `Title`, `99` → `Osc99Notification`, `8` → `Hyperlink`, `52` and
    /// `02` → `None`.
    pub(crate) fn from_command_number(command_number_bytes: &[u8]) -> Option<Self> {
        match command_number_bytes {
            b"0" | b"1" | b"2" => Some(Self::Title),
            b"7" => Some(Self::WorkingDirectory),
            b"8" => Some(Self::Hyperlink),
            b"9" => Some(Self::Osc9Notification),
            b"777" => Some(Self::Osc777Notification),
            b"99" => Some(Self::Osc99Notification),
            _ => None,
        }
    }
}

/// The text of one finished OSC whose command is an [`OscTextCommand`].
///
/// `ESC ] 9 ; a ; b BEL` gives `Osc9Notification` with `argument_bytes:
/// Some(b"a;b")`, and `ESC ] 9 BEL` gives `argument_bytes: None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OscText {
    /// The command the OSC names.
    pub(crate) osc_text_command: OscTextCommand,
    /// The bytes after the first `;`, without the control bytes that an OSC
    /// skips, and cut to [`OSC_BUFFER_BYTE_CAPACITY`](crate::engine::OSC_BUFFER_BYTE_CAPACITY)
    /// bytes. `None` when the OSC holds no `;`.
    pub(crate) argument_bytes: Option<Vec<u8>>,
    /// Whether a byte below `0x20` was skipped inside the arguments, or `CAN`
    /// or `SUB` ended the command.
    pub(crate) is_altered: bool,
}

/// A semantic shell marker carried by OSC 133.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Osc133 {
    /// The shell started a prompt.
    Prompt,
    /// The shell started receiving command input.
    Input,
    /// The shell started executing the command.
    CommandStart,
    /// The shell finished the command, with the exit code it reported, or
    /// `None` when it reported none.
    CommandFinished(Option<i32>),
}

/// Parse an OSC 133 payload, split on `;` by `vte`, into its marker.
///
/// Accepts `133;A`, `133;B`, `133;C`, `133;D`, and `133;D;<code>` where
/// `<code>` parses as an `i32` (`0`, `137`, `-1`, `+3`): `133;D;137` gives
/// `CommandFinished(Some(137))`, and `133;D` gives `CommandFinished(None)`.
///
/// Parameters after the marker are options the shell adds (`cl=m`, `aid=1`)
/// and are skipped: `133;A;cl=m;aid=1` is the prompt mark and `133;D;0;aid=1`
/// is a finish. A `D` whose first following parameter is empty carries no
/// code. Anything else — another command number, a marker other than
/// `A`–`D`, a `D` code that is not a decimal `i32` — yields `None`.
pub(super) fn parse_osc133(osc_parameters: &[&[u8]]) -> Option<Osc133> {
    let [osc_command_number, shell_integration_marker, remaining_parameters @ ..] = osc_parameters
    else {
        return None;
    };
    if *osc_command_number != b"133" {
        return None;
    }
    match (*shell_integration_marker, remaining_parameters) {
        (b"A", _) => Some(Osc133::Prompt),
        (b"B", _) => Some(Osc133::Input),
        (b"C", _) => Some(Osc133::CommandStart),
        (b"D", [exit_code_bytes, ..]) if !exit_code_bytes.is_empty() => {
            let exit_code_text = std::str::from_utf8(exit_code_bytes).ok()?;
            match exit_code_text.parse::<i32>() {
                Ok(exit_code) => Some(Osc133::CommandFinished(Some(exit_code))),
                Err(_) => None,
            }
        }
        (b"D", _) => Some(Osc133::CommandFinished(None)),
        _ => None,
    }
}

/// The longest OSC 7 URI [`parse_osc7_working_directory`] accepts. A longer one yields
/// `None` and leaves the last reported working directory in place.
pub(super) const MAX_OSC7_URI_BYTE_COUNT: usize = 4 * 1024;

// A URI of exactly `MAX_OSC7_URI_BYTE_COUNT` bytes is an `OscText` whole. A URI
// the OSC reader cut short is longer than the limit and yields `None`.
const _: () = assert!(MAX_OSC7_URI_BYTE_COUNT < crate::engine::OSC_BUFFER_BYTE_CAPACITY);

/// Parse an OSC 7 working-directory URI (`file://host/path`) into a
/// [`ReportedWorkingDirectory`], or
/// `None` when it is not a `file://` URI, carries no `/` after the authority,
/// is longer than [`MAX_OSC7_URI_BYTE_COUNT`], or decodes to a path holding a NUL
/// byte.
///
/// The scheme `file` compares case-insensitively (RFC 3986 §3.1); `://`
/// compares exactly. The `host` is the authority between `//` and the
/// first `/`, decoded lossily (a non-UTF-8 byte becomes U+FFFD) and filtered
/// by [`sanitize_reported_text`](koshi_core::text::sanitize_reported_text);
/// an empty authority (`file:///path`) gives `host: None`. The path keeps its
/// leading `/`, is percent-decoded (`%20` → space, `%C3%A9` → `é`; a `%` not
/// followed by two hex digits stays literal), and becomes a [`PathBuf`] via
/// [`decode_working_directory_path`]. `?` and `#` are ordinary path bytes.
pub(super) fn parse_osc7_working_directory(
    working_directory_uri: &[u8],
) -> Option<ReportedWorkingDirectory> {
    if working_directory_uri.len() < 7 || working_directory_uri.len() > MAX_OSC7_URI_BYTE_COUNT {
        return None;
    }
    if !working_directory_uri[..4].eq_ignore_ascii_case(b"file")
        || &working_directory_uri[4..7] != b"://"
    {
        return None;
    }
    let working_directory_uri_tail = &working_directory_uri[7..];
    let path_separator_byte_index = working_directory_uri_tail
        .iter()
        .position(|&uri_byte| uri_byte == b'/')?;
    let working_directory_host = match &working_directory_uri_tail[..path_separator_byte_index] {
        [] => None,
        host_bytes => Some(koshi_core::text::sanitize_reported_text(
            &String::from_utf8_lossy(host_bytes),
        )),
    };
    let decoded_path_bytes =
        percent_decode(&working_directory_uri_tail[path_separator_byte_index..])
            .collect::<Vec<u8>>();
    if decoded_path_bytes.contains(&0) {
        return None;
    }
    let working_directory_path = decode_working_directory_path(decoded_path_bytes)?;
    Some(ReportedWorkingDirectory {
        host: working_directory_host,
        working_directory_path,
    })
}

/// Turn percent-decoded working-directory path bytes into a [`PathBuf`]. The bytes become an
/// `OsString` unchanged; a path that is not valid UTF-8 survives intact.
#[cfg(unix)]
fn decode_working_directory_path(decoded_path_bytes: Vec<u8>) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Some(PathBuf::from(std::ffi::OsString::from_vec(
        decoded_path_bytes,
    )))
}

/// Turn percent-decoded path bytes into a [`PathBuf`], or `None` when they are
/// not valid UTF-8. A leading `/` before a drive letter is dropped:
/// `/C:/Users` → `C:/Users`.
#[cfg(windows)]
fn decode_working_directory_path(mut decoded_path_bytes: Vec<u8>) -> Option<PathBuf> {
    let is_drive_prefixed = matches!(decoded_path_bytes.as_slice(), [b'/', drive, b':', ..] if drive.is_ascii_alphabetic());
    if is_drive_prefixed {
        decoded_path_bytes.remove(0);
    }
    String::from_utf8(decoded_path_bytes)
        .ok()
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests;
