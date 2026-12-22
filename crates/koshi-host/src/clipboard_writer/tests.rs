//! Tests for writing text to a Mac's clipboard. The writes go to the `ruler`
//! pasteboard, which leaves the clipboard of this machine as it is.

use super::*;

use std::time::Duration;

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
fn a_written_text_reads_back_byte_for_byte() {
    let long_text = "héllo 世界\r\n".repeat(100_000);
    for clipboard_text in [
        "hello",
        "héllo 世界 🎉 e\u{301}",
        "one\r\ntwo\rthree\n",
        "",
        "{\\rtf1\\ansi héllo}",
        "%!PS-Adobe-2.0 EPSF-1.2\n%%BoundingBox: 0 0 1 1\nshowpage\n",
        long_text.as_str(),
    ] {
        let deadline = Instant::now() + Duration::from_secs(30);
        assert_eq!(
            write_pasteboard_text("ruler", clipboard_text, deadline),
            Ok(())
        );
        let read_back_bytes =
            run_clipboard_tool("pbpaste", &["-pboard", "ruler"], None, deadline).expect("pbpaste");
        assert!(
            read_back_bytes == clipboard_text.as_bytes(),
            "{} bytes read back from a text that starts with {:?}",
            read_back_bytes.len(),
            clipboard_text.chars().take(20).collect::<String>()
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
