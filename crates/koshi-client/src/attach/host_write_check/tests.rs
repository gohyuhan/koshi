//! Tests for the check of the bytes a session asks this terminal to write.

use super::*;

const RELAY_ID: &str =
    "koshi-00000000-0000-0000-0000-000000000001-pane-00000000-0000-0000-0000-000000000002-u5000";

#[test]
fn each_shape_of_a_relayed_notification_is_a_notification() {
    let notification_texts = [
        "\u{1b}]9;build done\u{1b}\\".to_string(),
        "\u{1b}]9;a;b\u{1b}\\".to_string(),
        "\u{1b}]777;notify;cargo;build · failed\u{1b}\\".to_string(),
        format!("\u{1b}]99;i={RELAY_ID};title\u{1b}\\"),
        format!("\u{1b}]99;i={RELAY_ID};\u{1b}\\"),
        format!("\u{1b}]99;i={RELAY_ID}:p=body;body\u{1b}\\"),
        format!(
            "\u{1b}]99;i={RELAY_ID}:d=0;title\u{1b}\\\u{1b}]99;i={RELAY_ID}:p=body;body\u{1b}\\"
        ),
    ];
    for notification_text in notification_texts {
        assert_eq!(
            find_host_write_kind(notification_text.as_bytes()),
            Some(HostWriteKind::Notification),
            "{notification_text:?}"
        );
    }
}

#[test]
fn a_relayed_withdrawal_is_a_withdrawal() {
    let withdrawal_text = format!("\u{1b}]99;i={RELAY_ID}:p=close;\u{1b}\\");

    assert_eq!(
        find_host_write_kind(withdrawal_text.as_bytes()),
        Some(HostWriteKind::Withdrawal)
    );
}

#[test]
fn bytes_of_any_other_shape_are_no_relayed_notification() {
    let other_texts = [
        // The clipboard, the window title, and a plain text.
        "\u{1b}]52;c;aGk=\u{1b}\\".to_string(),
        "\u{1b}]0;title\u{1b}\\".to_string(),
        "hello".to_string(),
        String::new(),
        // A ConEmu subcommand: a progress report and a working folder.
        "\u{1b}]9;4;1;40\u{1b}\\".to_string(),
        "\u{1b}]9;9;C:\\\u{1b}\\".to_string(),
        // A notification with a BEL end, with bytes after it, or with a
        // second sequence inside it.
        "\u{1b}]9;done\u{7}".to_string(),
        "\u{1b}]9;done\u{1b}\\\u{1b}[2J".to_string(),
        "\u{1b}]9;a\u{1b}]52;c;aGk=\u{1b}\\".to_string(),
        // A control or a bidi character in a body.
        "\u{1b}]9;a\u{7}b\u{1b}\\".to_string(),
        "\u{1b}]9;a\u{9b}2J\u{1b}\\".to_string(),
        "\u{1b}]9;a\u{202e}b\u{1b}\\".to_string(),
        // An OSC 99 with another key, an id of other characters, no id, a
        // withdrawal with a text, and a pair with two ids.
        format!("\u{1b}]99;i={RELAY_ID}:a=focus;title\u{1b}\\"),
        "\u{1b}]99;i=a b;title\u{1b}\\".to_string(),
        "\u{1b}]99;i=;title\u{1b}\\".to_string(),
        "\u{1b}]99;;title\u{1b}\\".to_string(),
        format!("\u{1b}]99;i={RELAY_ID}:p=close;text\u{1b}\\"),
        format!(
            "\u{1b}]99;i={RELAY_ID}:d=0;title\u{1b}\\\u{1b}]99;i=koshi-other:p=body;body\u{1b}\\"
        ),
        // Three sequences.
        "\u{1b}]9;a\u{1b}\\\u{1b}]9;b\u{1b}\\\u{1b}]9;c\u{1b}\\".to_string(),
    ];
    for other_text in other_texts {
        assert_eq!(
            find_host_write_kind(other_text.as_bytes()),
            None,
            "{other_text:?}"
        );
    }
    assert_eq!(find_host_write_kind(b"\x1b]9;\xff\x1b\\"), None);
}
