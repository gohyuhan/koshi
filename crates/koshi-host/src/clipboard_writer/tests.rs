//! Tests for writing text to a Mac's clipboard. The writes go to the `ruler`
//! pasteboard, which leaves the clipboard of this machine as it is.

use super::*;

use std::time::Duration;

/// The JavaScript that `osascript` runs to print the plain UTF-8 text on the
/// pasteboard its first argument names, byte for byte.
const READ_PLAIN_TEXT_SCRIPT: &str = r#"
ObjC.import("AppKit");
function run(script_arguments) {
    const pasteboard = $.NSPasteboard.pasteboardWithName("Apple CFPasteboard " + script_arguments[0]);
    const text_data = pasteboard.dataForType("public.utf8-plain-text");
    $.NSFileHandle.fileHandleWithStandardOutput.writeData(text_data);
}
"#;

#[test]
fn text_that_pbcopy_changes_is_recognized_by_its_first_characters() {
    for changed_text in [
        "{\\rtf1\\ansi hello}",
        "%!PS-Adobe-2.0 EPSF-1.2\nshowpage\n",
        "%!PS\nshowpage\n",
        "\u{feff}hello",
    ] {
        assert!(is_changed_by_pbcopy(changed_text), "{changed_text:?}");
    }
    for kept_text in [
        "",
        "hello",
        " {\\rtf1\\ansi hello}",
        "{\\RTF1\\ansi hello}",
        "{\\rt",
        "100%!",
        "a\u{feff}b",
    ] {
        assert!(!is_changed_by_pbcopy(kept_text), "{kept_text:?}");
    }
}

#[test]
fn a_written_text_is_on_the_pasteboard_byte_for_byte() {
    let long_text = "héllo 世界\r\n".repeat(100_000);
    for clipboard_text in [
        "hello",
        "héllo 世界 🎉 e\u{301}",
        "one\r\ntwo\rthree\n",
        "",
        "{\\rtf1\\ansi héllo}",
        "%!PS-Adobe-2.0 EPSF-1.2\n%%BoundingBox: 0 0 1 1\nshowpage\n",
        "\u{feff}hello",
        "\u{feff}\u{feff}hello",
        long_text.as_str(),
    ] {
        let deadline = Instant::now() + Duration::from_secs(30);
        assert_eq!(
            write_pasteboard_text("ruler", clipboard_text, deadline),
            Ok(())
        );
        let pasteboard_bytes = run_clipboard_tool(
            "osascript",
            &["-l", "JavaScript", "-e", READ_PLAIN_TEXT_SCRIPT, "ruler"],
            None,
            deadline,
        )
        .expect("osascript");
        let pbpaste_bytes =
            run_clipboard_tool("pbpaste", &["-pboard", "ruler"], None, deadline).expect("pbpaste");
        // `pbpaste` leaves out the U+FEFF a text starts with.
        let expected_pbpaste_text = clipboard_text
            .strip_prefix('\u{feff}')
            .unwrap_or(clipboard_text);
        let text_start = clipboard_text.chars().take(20).collect::<String>();
        assert!(
            pasteboard_bytes == clipboard_text.as_bytes(),
            "{} bytes on the pasteboard from a text that starts with {text_start:?}",
            pasteboard_bytes.len()
        );
        assert!(
            pbpaste_bytes == expected_pbpaste_text.as_bytes(),
            "{} bytes from pbpaste for a text that starts with {text_start:?}",
            pbpaste_bytes.len()
        );
    }
}

#[test]
fn a_write_past_its_deadline_times_out() {
    assert_eq!(
        write_pasteboard_text("ruler", "late", Instant::now()),
        Err(ClipboardToolError::TimedOut)
    );
}
