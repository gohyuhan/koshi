//! Tests for `ClipboardTargets`: building, pushing, writing and reading.

use super::*;

#[test]
fn from_target_bytes_keeps_every_target_byte_in_order() {
    assert_eq!(
        ClipboardTargets::from_target_bytes(b"cpqs01234567").as_str(),
        "cpqs01234567"
    );
    assert_eq!(ClipboardTargets::from_target_bytes(b"pc").as_str(), "pc");
}

#[test]
fn from_target_bytes_removes_every_byte_outside_the_target_set() {
    assert_eq!(ClipboardTargets::from_target_bytes(b"pXc").as_str(), "pc");
    assert_eq!(
        ClipboardTargets::from_target_bytes(b"c8 C;\x07\x1b").as_str(),
        "c"
    );
    assert_eq!(ClipboardTargets::from_target_bytes(b"x").as_str(), "");
}

#[test]
fn from_target_bytes_keeps_an_empty_field_empty() {
    assert_eq!(ClipboardTargets::from_target_bytes(b"").as_str(), "");
}

#[test]
fn from_target_bytes_keeps_each_target_once_at_its_first_use() {
    assert_eq!(ClipboardTargets::from_target_bytes(b"pcpc").as_str(), "pc");
    let long_field = b"cpqs01234567".repeat(1000);
    assert_eq!(
        ClipboardTargets::from_target_bytes(&long_field).as_str(),
        "cpqs01234567"
    );
}

#[test]
fn push_target_byte_adds_only_a_new_target_byte() {
    let mut clipboard_targets = ClipboardTargets::default();
    for target_byte in [b'p', b'X', b'c', b'p', 0xFF] {
        clipboard_targets.push_target_byte(target_byte);
    }
    assert_eq!(clipboard_targets.as_str(), "pc");
}

#[test]
fn clipboard_targets_are_written_as_their_text() {
    assert_eq!(
        serde_json::to_string(&ClipboardTargets::from_target_bytes(b"pc"))
            .expect("the targets write"),
        r#""pc""#
    );
}

#[test]
fn received_clipboard_targets_keep_only_their_target_bytes() {
    let received_targets: ClipboardTargets =
        serde_json::from_str(r#""c;\u0007\u001b[2J""#).expect("the targets read");
    assert_eq!(received_targets.as_str(), "c2");
    let received_targets: ClipboardTargets =
        serde_json::from_str(r#""pcp7x""#).expect("the targets read");
    assert_eq!(received_targets.as_str(), "pc7");
}
