//! Reads of this machine's clipboard: its text, which tells a drop of paths
//! from a paste of copied paths and answers a clipboard read of a pane, and its
//! PNG image, which a clipboard image upload sends.
//!
//! | Platform | Text | Image |
//! |---|---|---|
//! | macOS | `pbpaste`; `osascript` for the exact text | `osascript` with `«class PNGf»` |
//! | Wayland | `wl-paste --no-newline` | `wl-paste --type image/png` |
//! | X11 | `xclip -selection clipboard -o` | `xclip -selection clipboard -t image/png -o` |
//! | Windows | `CF_UNICODETEXT` | the registered `PNG` format, else `CF_DIB` encoded to PNG |

use std::fmt;
use std::time::Instant;

/// Why the clipboard could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardReadError {
    /// No clipboard reader runs here: the tool is not installed, or neither
    /// `WAYLAND_DISPLAY` nor `DISPLAY` is set on Linux.
    #[cfg(unix)]
    NoReader,
    /// The reader did not finish by the deadline, and was stopped.
    #[cfg(unix)]
    TimedOut,
    /// The reader failed, or what it gave is not what it names.
    ReadFailed {
        /// What failed.
        error_detail: String,
    },
}

impl fmt::Display for ClipboardReadError {
    /// `no clipboard reader runs on this machine`, `the clipboard did not
    /// answer in time`, or `the clipboard cannot be read: <detail>`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(unix)]
            ClipboardReadError::NoReader => {
                formatter.write_str("no clipboard reader runs on this machine")
            }
            #[cfg(unix)]
            ClipboardReadError::TimedOut => {
                formatter.write_str("the clipboard did not answer in time")
            }
            ClipboardReadError::ReadFailed { error_detail } => {
                write!(formatter, "the clipboard cannot be read: {error_detail}")
            }
        }
    }
}

/// The text this machine's clipboard holds. Bytes that are not UTF-8 become
/// U+FFFD. On macOS a text that starts with U+FEFF comes without that first
/// U+FEFF. An empty clipboard gives the empty text on macOS and Windows. On
/// Linux and macOS a reader tool still running at `deadline` is stopped; on
/// Windows the clipboard is read in place and `deadline` is not used.
///
/// # Errors
/// [`ClipboardReadError`] when no reader runs, the reader does not finish by
/// `deadline`, or it fails.
pub fn read_clipboard_text(deadline: Instant) -> Result<String, ClipboardReadError> {
    platform::read_clipboard_text(deadline)
}

/// The text this machine's clipboard holds, as [`read_clipboard_text`] gives it,
/// with every U+FEFF it starts with.
///
/// On macOS `osascript` reads the plain UTF-8 text of the clipboard.
/// `pbpaste` reads a clipboard that holds none. Example: the clipboard text
/// `U+FEFF hello` gives `U+FEFF hello`, and [`read_clipboard_text`] gives
/// `hello`.
///
/// # Errors
/// As [`read_clipboard_text`].
pub fn read_exact_clipboard_text(deadline: Instant) -> Result<String, ClipboardReadError> {
    #[cfg(target_os = "macos")]
    {
        let text_bytes = read_pasteboard_text("general", deadline)?;
        if !text_bytes.is_empty() {
            return Ok(String::from_utf8_lossy(&text_bytes).into_owned());
        }
    }
    platform::read_clipboard_text(deadline)
}

/// The JavaScript that `osascript` runs to print the plain UTF-8 text on the
/// pasteboard its first argument names, byte for byte. A pasteboard with no
/// such text prints nothing.
#[cfg(target_os = "macos")]
const READ_PLAIN_TEXT_SCRIPT: &str = r#"
ObjC.import("AppKit");
function run(script_arguments) {
    const pasteboard = $.NSPasteboard.pasteboardWithName("Apple CFPasteboard " + script_arguments[0]);
    const text_data = pasteboard.dataForType("public.utf8-plain-text");
    if (!text_data.isNil()) {
        $.NSFileHandle.fileHandleWithStandardOutput.writeData(text_data);
    }
}
"#;

/// The plain UTF-8 text on the pasteboard `pasteboard_name`, byte for byte, or
/// no bytes when it holds none. The names are those of `pbpaste -pboard`.
///
/// # Errors
/// [`ClipboardToolError`](crate::clipboard_tool::ClipboardToolError) when
/// `osascript` is not found, does not finish by `deadline`, or fails.
#[cfg(target_os = "macos")]
pub(crate) fn read_pasteboard_text(
    pasteboard_name: &str,
    deadline: Instant,
) -> Result<Vec<u8>, crate::clipboard_tool::ClipboardToolError> {
    crate::clipboard_tool::run_clipboard_tool(
        "osascript",
        &[
            "-l",
            "JavaScript",
            "-e",
            READ_PLAIN_TEXT_SCRIPT,
            pasteboard_name,
        ],
        None,
        deadline,
    )
}

/// The PNG image this machine's clipboard holds, or `None` when it holds no
/// image. `deadline` bounds the read as in [`read_clipboard_text`].
///
/// # Errors
/// [`ClipboardReadError`] when no reader runs, the reader does not finish by
/// `deadline`, or it fails.
pub fn read_clipboard_png(deadline: Instant) -> Result<Option<Vec<u8>>, ClipboardReadError> {
    platform::read_clipboard_png(deadline)
}

/// The bytes of `hex_text`, pairs of hex digits of either case, or `None` for
/// an odd length or another character. `"89504e47"` gives
/// `[0x89, 0x50, 0x4e, 0x47]`.
#[cfg(any(target_os = "macos", test))]
fn decode_hex_text(hex_text: &str) -> Option<Vec<u8>> {
    if !hex_text.len().is_multiple_of(2) {
        return None;
    }
    hex_text
        .as_bytes()
        .chunks(2)
        .map(|digit_pair| {
            let pair_text = std::str::from_utf8(digit_pair).ok()?;
            u8::from_str_radix(pair_text, 16).ok()
        })
        .collect()
}

/// The PNG bytes in what `osascript -e 'the clipboard as «class PNGf»'`
/// prints: `«data PNGf<hex>»`, with or without a line end after it.
#[cfg(any(target_os = "macos", test))]
fn parse_osascript_png_data(osascript_output: &str) -> Option<Vec<u8>> {
    let hex_text = osascript_output
        .trim_end()
        .strip_prefix("«data PNGf")?
        .strip_suffix('»')?;
    decode_hex_text(hex_text)
}

#[cfg(unix)]
mod platform {
    use std::time::Instant;

    use super::ClipboardReadError;
    use crate::clipboard_tool::{run_clipboard_tool, ClipboardToolError};

    impl From<ClipboardToolError> for ClipboardReadError {
        /// `NotFound` is [`ClipboardReadError::NoReader`]. `TimedOut` and
        /// `Failed` keep their meaning.
        fn from(tool_error: ClipboardToolError) -> ClipboardReadError {
            match tool_error {
                ClipboardToolError::NotFound { .. } => ClipboardReadError::NoReader,
                ClipboardToolError::TimedOut => ClipboardReadError::TimedOut,
                ClipboardToolError::Failed { error_detail } => {
                    ClipboardReadError::ReadFailed { error_detail }
                }
            }
        }
    }

    /// Whether the variable `variable_name` holds something other than the
    /// empty text.
    #[cfg(not(target_os = "macos"))]
    fn is_variable_set(variable_name: &str) -> bool {
        std::env::var_os(variable_name).is_some_and(|variable_value| !variable_value.is_empty())
    }

    #[cfg(target_os = "macos")]
    pub(super) fn read_clipboard_text(deadline: Instant) -> Result<String, ClipboardReadError> {
        let text_bytes = run_clipboard_tool("pbpaste", &[], None, deadline)?;
        Ok(String::from_utf8_lossy(&text_bytes).into_owned())
    }

    #[cfg(target_os = "macos")]
    pub(super) fn read_clipboard_png(
        deadline: Instant,
    ) -> Result<Option<Vec<u8>>, ClipboardReadError> {
        let clipboard_info =
            run_clipboard_tool("osascript", &["-e", "clipboard info"], None, deadline)?;
        if !String::from_utf8_lossy(&clipboard_info).contains("«class PNGf»") {
            return Ok(None);
        }
        let png_data = run_clipboard_tool(
            "osascript",
            &["-e", "the clipboard as «class PNGf»"],
            None,
            deadline,
        )?;
        super::parse_osascript_png_data(&String::from_utf8_lossy(&png_data))
            .map(Some)
            .ok_or_else(|| ClipboardReadError::ReadFailed {
                error_detail: "osascript printed no PNG data".to_string(),
            })
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn read_clipboard_text(deadline: Instant) -> Result<String, ClipboardReadError> {
        let text_bytes = if is_variable_set("WAYLAND_DISPLAY") {
            run_clipboard_tool("wl-paste", &["--no-newline"], None, deadline)?
        } else if is_variable_set("DISPLAY") {
            run_clipboard_tool("xclip", &["-selection", "clipboard", "-o"], None, deadline)?
        } else {
            return Err(ClipboardReadError::NoReader);
        };
        Ok(String::from_utf8_lossy(&text_bytes).into_owned())
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn read_clipboard_png(
        deadline: Instant,
    ) -> Result<Option<Vec<u8>>, ClipboardReadError> {
        let (tool_name, list_arguments, read_arguments): (&'static str, &[&str], &[&str]) =
            if is_variable_set("WAYLAND_DISPLAY") {
                ("wl-paste", &["--list-types"], &["--type", "image/png"])
            } else if is_variable_set("DISPLAY") {
                (
                    "xclip",
                    &["-selection", "clipboard", "-t", "TARGETS", "-o"],
                    &["-selection", "clipboard", "-t", "image/png", "-o"],
                )
            } else {
                return Err(ClipboardReadError::NoReader);
            };
        let type_list = run_clipboard_tool(tool_name, list_arguments, None, deadline)?;
        let has_png = String::from_utf8_lossy(&type_list)
            .lines()
            .any(|type_name| type_name.trim() == "image/png");
        if !has_png {
            return Ok(None);
        }
        let png_bytes = run_clipboard_tool(tool_name, read_arguments, None, deadline)?;
        Ok(Some(png_bytes))
    }
}

#[cfg(windows)]
mod platform {
    use std::time::Instant;

    use windows_sys::Win32::Foundation::HGLOBAL;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        RegisterClipboardFormatW,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows_sys::Win32::System::Ole::{CF_DIB, CF_UNICODETEXT};

    use super::ClipboardReadError;

    /// The clipboard, open on this thread until the guard drops.
    struct OpenedClipboard;

    impl OpenedClipboard {
        /// Open the clipboard with no owner window.
        ///
        /// # Errors
        /// [`ClipboardReadError::ReadFailed`] when another program holds it.
        fn open() -> Result<OpenedClipboard, ClipboardReadError> {
            // SAFETY: a null owner window opens the clipboard for this task.
            if unsafe { OpenClipboard(std::ptr::null_mut()) } == 0 {
                return Err(ClipboardReadError::ReadFailed {
                    error_detail: format!(
                        "another program holds the clipboard: {}",
                        std::io::Error::last_os_error()
                    ),
                });
            }
            Ok(OpenedClipboard)
        }

        /// The bytes the clipboard holds in `clipboard_format`, or `None`
        /// when it holds none in that format.
        fn read_format_bytes(&self, clipboard_format: u32) -> Option<Vec<u8>> {
            // SAFETY: the clipboard is open on this thread while the guard lives.
            if unsafe { IsClipboardFormatAvailable(clipboard_format) } == 0 {
                return None;
            }
            // SAFETY: as above; the handle belongs to the clipboard.
            let clipboard_handle: HGLOBAL = unsafe { GetClipboardData(clipboard_format) };
            if clipboard_handle.is_null() {
                return None;
            }
            // SAFETY: the handle is global memory the clipboard owns, valid
            // until the clipboard closes.
            let locked_bytes = unsafe { GlobalLock(clipboard_handle) };
            if locked_bytes.is_null() {
                return None;
            }
            // SAFETY: as above.
            let byte_count = unsafe { GlobalSize(clipboard_handle) };
            // SAFETY: the lock gave this many readable bytes at this address.
            let format_bytes =
                unsafe { std::slice::from_raw_parts(locked_bytes.cast::<u8>(), byte_count) }
                    .to_vec();
            // SAFETY: balances the lock above.
            unsafe { GlobalUnlock(clipboard_handle) };
            Some(format_bytes)
        }
    }

    impl Drop for OpenedClipboard {
        /// Close the clipboard.
        fn drop(&mut self) {
            // SAFETY: the clipboard is open on this thread.
            unsafe { CloseClipboard() };
        }
    }

    pub(super) fn read_clipboard_text(_deadline: Instant) -> Result<String, ClipboardReadError> {
        let opened_clipboard = OpenedClipboard::open()?;
        let Some(text_bytes) = opened_clipboard.read_format_bytes(u32::from(CF_UNICODETEXT)) else {
            return Ok(String::new());
        };
        let text_units: Vec<u16> = text_bytes
            .chunks_exact(2)
            .map(|unit_bytes| u16::from_le_bytes([unit_bytes[0], unit_bytes[1]]))
            .take_while(|text_unit| *text_unit != 0)
            .collect();
        Ok(String::from_utf16_lossy(&text_units))
    }

    pub(super) fn read_clipboard_png(
        _deadline: Instant,
    ) -> Result<Option<Vec<u8>>, ClipboardReadError> {
        let png_format_name: Vec<u16> = "PNG".encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: the name is a NUL-terminated UTF-16 text.
        let png_format = unsafe { RegisterClipboardFormatW(png_format_name.as_ptr()) };
        let opened_clipboard = OpenedClipboard::open()?;
        if png_format != 0 {
            if let Some(png_bytes) = opened_clipboard.read_format_bytes(png_format) {
                return Ok(Some(png_bytes));
            }
        }
        let Some(dib_bytes) = opened_clipboard.read_format_bytes(u32::from(CF_DIB)) else {
            return Ok(None);
        };
        drop(opened_clipboard);
        super::encode_dib_as_png(&dib_bytes).map(Some)
    }
}

/// The PNG encoding of `dib_bytes`, a device-independent bitmap: a
/// `BITMAPINFOHEADER`, its color table and its pixels, as `CF_DIB` holds it.
///
/// # Errors
/// [`ClipboardReadError::ReadFailed`] when the bitmap does not decode.
#[cfg(windows)]
fn encode_dib_as_png(dib_bytes: &[u8]) -> Result<Vec<u8>, ClipboardReadError> {
    let bitmap_file_bytes =
        build_bitmap_file_bytes(dib_bytes).ok_or_else(|| ClipboardReadError::ReadFailed {
            error_detail: "the clipboard bitmap is shorter than its header".to_string(),
        })?;
    let decoded_image =
        image::load_from_memory_with_format(&bitmap_file_bytes, image::ImageFormat::Bmp).map_err(
            |decode_error| ClipboardReadError::ReadFailed {
                error_detail: format!("the clipboard bitmap does not decode: {decode_error}"),
            },
        )?;
    let mut png_bytes = std::io::Cursor::new(Vec::new());
    decoded_image
        .write_to(&mut png_bytes, image::ImageFormat::Png)
        .map_err(|encode_error| ClipboardReadError::ReadFailed {
            error_detail: format!("the clipboard bitmap cannot be written as PNG: {encode_error}"),
        })?;
    Ok(png_bytes.into_inner())
}

/// The bytes of a BMP file holding `dib_bytes`: the 14-byte file header
/// (`BM`, the file size, four reserved zero bytes, the offset of the pixels),
/// then `dib_bytes`. The pixels start after the info header, the three color
/// masks of a 40-byte header with `BI_BITFIELDS` (`3`), and the color table:
/// `biClrUsed` entries of 4 bytes, or `2^biBitCount` entries at 8 bits a pixel
/// or less when `biClrUsed` is `0`. `None` for bytes shorter than a 40-byte
/// header, and for a file past 4 GiB.
#[cfg(any(windows, test))]
fn build_bitmap_file_bytes(dib_bytes: &[u8]) -> Option<Vec<u8>> {
    const BITMAP_FILE_HEADER_BYTE_COUNT: u32 = 14;
    const BITMAP_INFO_HEADER_BYTE_COUNT: u32 = 40;
    const BITFIELDS_COMPRESSION: u32 = 3;
    let read_u32 = |byte_offset: usize| -> Option<u32> {
        let field_bytes = dib_bytes.get(byte_offset..byte_offset + 4)?;
        Some(u32::from_le_bytes(field_bytes.try_into().ok()?))
    };
    let read_u16 = |byte_offset: usize| -> Option<u16> {
        let field_bytes = dib_bytes.get(byte_offset..byte_offset + 2)?;
        Some(u16::from_le_bytes(field_bytes.try_into().ok()?))
    };
    let info_header_byte_count = read_u32(0)?;
    if info_header_byte_count < BITMAP_INFO_HEADER_BYTE_COUNT {
        return None;
    }
    let bit_count = read_u16(14)?;
    let compression = read_u32(16)?;
    let used_color_count = read_u32(32)?;
    let color_mask_byte_count: u32 = if info_header_byte_count == BITMAP_INFO_HEADER_BYTE_COUNT
        && compression == BITFIELDS_COMPRESSION
    {
        12
    } else {
        0
    };
    let color_count = match (used_color_count, bit_count) {
        (0, 1..=8) => 1u32 << bit_count,
        (used_color_count, _) => used_color_count,
    };
    let pixel_offset = BITMAP_FILE_HEADER_BYTE_COUNT
        .checked_add(info_header_byte_count)?
        .checked_add(color_mask_byte_count)?
        .checked_add(color_count.checked_mul(4)?)?;
    let file_byte_count =
        BITMAP_FILE_HEADER_BYTE_COUNT.checked_add(u32::try_from(dib_bytes.len()).ok()?)?;
    let mut bitmap_file_bytes = Vec::with_capacity(dib_bytes.len() + 14);
    bitmap_file_bytes.extend_from_slice(b"BM");
    bitmap_file_bytes.extend_from_slice(&file_byte_count.to_le_bytes());
    bitmap_file_bytes.extend_from_slice(&[0; 4]);
    bitmap_file_bytes.extend_from_slice(&pixel_offset.to_le_bytes());
    bitmap_file_bytes.extend_from_slice(dib_bytes);
    Some(bitmap_file_bytes)
}

#[cfg(test)]
mod tests;
