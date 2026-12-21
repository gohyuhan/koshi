//! Tests for clipboard read request tracking and session clipboard copies.

use super::super::tests::build_test_uplink;
use super::*;
use crate::tests::build_test_client;

fn build_clipboard_read_requests() -> (ClipboardReadRequests, mpsc::Receiver<Incoming>) {
    let (incoming_sender, incoming_receiver) = mpsc::sync_channel(1);
    (
        ClipboardReadRequests::new(incoming_sender),
        incoming_receiver,
    )
}

#[test]
fn osc52_copies_record_only_clipboard_text_and_queries_keep_it() {
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();

    record_osc52_clipboard_copies(b"\x1b]52;c;aGk=\x1b\\", &mut clipboard_read_requests);
    assert_eq!(
        clipboard_read_requests.last_session_clipboard_hash,
        Some(hash_clipboard_text("hi"))
    );

    record_osc52_clipboard_copies(b"\x1b]52;c;?\x1b\\", &mut clipboard_read_requests);
    assert_eq!(
        clipboard_read_requests.last_session_clipboard_hash,
        Some(hash_clipboard_text("hi"))
    );

    record_osc52_clipboard_copies(b"\x1b]52;p;aGk=\x07", &mut clipboard_read_requests);
    assert_eq!(
        clipboard_read_requests.last_session_clipboard_hash,
        Some(hash_clipboard_text("hi"))
    );

    record_osc52_clipboard_copies(b"\x1b]52;c;@@@\x1b\\", &mut clipboard_read_requests);
    assert_eq!(clipboard_read_requests.last_session_clipboard_hash, None);

    record_osc52_clipboard_copies(b"\x1b]52;;/w==\x1b\\", &mut clipboard_read_requests);
    assert_eq!(clipboard_read_requests.last_session_clipboard_hash, None);

    record_osc52_clipboard_copies(b"\x1b]52;;aGk=\x1b\\", &mut clipboard_read_requests);
    assert_eq!(
        clipboard_read_requests.last_session_clipboard_hash,
        Some(hash_clipboard_text("hi"))
    );
}

#[test]
fn connection_change_forgets_the_last_session_clipboard_copy() {
    let (request_sender, _request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let mut client = build_test_client();
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    clipboard_read_requests.record_session_clipboard_copy(Some("hi"));

    clipboard_read_requests.update_viewer_access(&mut uplink, &mut client, 1, true);
    assert_eq!(
        clipboard_read_requests.last_session_clipboard_hash,
        Some(hash_clipboard_text("hi"))
    );
    clipboard_read_requests.update_viewer_access(&mut uplink, &mut client, 1, false);
    assert_eq!(
        clipboard_read_requests.last_session_clipboard_hash,
        Some(hash_clipboard_text("hi"))
    );
    clipboard_read_requests.update_viewer_access(&mut uplink, &mut client, 2, true);
    assert_eq!(clipboard_read_requests.last_session_clipboard_hash, None);
}

#[test]
fn reset_keeps_the_last_session_clipboard_copy_and_drop_forgets_it() {
    let mut client = build_test_client();
    let (mut clipboard_read_requests, _incoming_receiver) = build_clipboard_read_requests();
    clipboard_read_requests.record_session_clipboard_copy(Some("hi"));

    clipboard_read_requests.reset_clipboard_reads(&mut client);
    assert_eq!(
        clipboard_read_requests.last_session_clipboard_hash,
        Some(hash_clipboard_text("hi"))
    );
    clipboard_read_requests.drop_clipboard_reads(&mut client);
    assert_eq!(clipboard_read_requests.last_session_clipboard_hash, None);
}
