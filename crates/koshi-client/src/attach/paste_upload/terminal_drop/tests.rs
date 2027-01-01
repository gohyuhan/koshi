//! Tests for the viewer side of the kitty drag-and-drop protocol: the
//! registration, the answer to a drag, the request for the data of a drop, the
//! chunks of the data, a drop of files that starts a flow and ends with it, a
//! drop of text or of a URL that goes up as a paste, a refused request, data
//! past the cap, and a drop the viewer refuses.

use std::sync::mpsc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use koshi_core::ids::SessionId;
use koshi_core::lock::LockMode;
use koshi_ipc::protocol::{IpcRequest, IpcRequestKind};
use koshi_renderer::prompt_card::PromptCardKind;

use super::*;
use crate::attach::paste_upload::{PasteClass, PasteUploadEvent, RemoteSession, UploadDestination};
use crate::attach::tests::{build_test_server_handle, build_test_uplink};
use crate::attach::{build_incoming_channel, handle_host_drag_and_drop, Incoming};
use crate::input::InputReadStamp;
use crate::tests::{build_input_read_stamp, build_test_client};

/// A test uplink whose paste upload goes to the server `host:7654`, the
/// requests it sends, and the worker events.
struct TestDropUplink {
    /// The uplink.
    uplink: Uplink,
    /// Every request the uplink sent.
    request_receiver: mpsc::Receiver<IpcRequest>,
    /// Every event a worker reported.
    incoming_receiver: mpsc::Receiver<Incoming>,
}

impl TestDropUplink {
    /// The uplink, with its registration taken.
    fn new() -> Self {
        let (request_sender, request_receiver) = mpsc::channel();
        let mut uplink = build_test_uplink(request_sender);
        let (incoming_sender, incoming_receiver) = build_incoming_channel();
        let session_id = SessionId::new();
        uplink.paste_upload = PasteUpload::from_destination(
            Some(UploadDestination::Remote(RemoteSession {
                saved_server_handle: build_test_server_handle("host:7654"),
                session_id,
            })),
            incoming_sender,
        );
        uplink.paste_upload.take_host_reply_bytes();
        TestDropUplink {
            uplink,
            request_receiver,
            incoming_receiver,
        }
    }

    /// Hand `drag_and_drop_message` to the uplink at move count `0`.
    fn handle_message(&mut self, client: &mut Client, drag_and_drop_message: DragAndDropMessage) {
        self.uplink
            .handle_terminal_drop_message(client, drag_and_drop_message, 0, None);
    }

    /// The bytes queued for the outer terminal since the last call.
    fn take_reply_text(&mut self) -> String {
        String::from_utf8(self.uplink.paste_upload.take_host_reply_bytes()).expect("ASCII replies")
    }

    /// Every request sent since the last call, oldest first.
    fn take_sent_request_kinds(&self) -> Vec<IpcRequestKind> {
        self.request_receiver
            .try_iter()
            .map(|ipc_request| ipc_request.request_kind)
            .collect()
    }
}

/// The message of type `message_type` with `metadata_values` and `payload`.
fn build_message(
    message_type: u8,
    metadata_values: &[(u8, i64)],
    payload: &[u8],
) -> DragAndDropMessage {
    DragAndDropMessage {
        message_type,
        metadata_values: metadata_values.to_vec(),
        payload: payload.to_vec(),
    }
}

/// Drop data whose MIME list is `offered_mime_list`, then hand over
/// `drop_text` for the type asked for, at index `mime_index`, in two chunks.
fn drop_text(
    test_drop_uplink: &mut TestDropUplink,
    client: &mut Client,
    offered_mime_list: &str,
    mime_index: i64,
    drop_text: &str,
) {
    test_drop_uplink.handle_message(
        client,
        build_message(b'M', &[(b'x', 3), (b'y', 4)], offered_mime_list.as_bytes()),
    );
    assert_eq!(
        test_drop_uplink.take_reply_text(),
        format!("\x1b]72;t=r:x={mime_index}\x1b\\")
    );
    let encoded_text = STANDARD.encode(drop_text);
    let (first_chunk, second_chunk) = encoded_text.split_at(encoded_text.len() / 4 * 2);
    test_drop_uplink.handle_message(
        client,
        build_message(
            b'r',
            &[(b'x', mime_index), (b'm', 1)],
            first_chunk.as_bytes(),
        ),
    );
    test_drop_uplink.handle_message(
        client,
        build_message(
            b'r',
            &[(b'x', mime_index), (b'm', 1)],
            second_chunk.as_bytes(),
        ),
    );
    test_drop_uplink.handle_message(
        client,
        build_message(b'r', &[(b'x', mime_index), (b'm', 0)], b""),
    );
}

/// The text of every notification `client` holds, oldest first.
fn list_notification_texts(client: &Client) -> Vec<String> {
    client
        .get_notification_history()
        .list_merged_entries()
        .map(|notification_entry| notification_entry.text.clone())
        .collect()
}

#[test]
fn a_paste_upload_registers_for_drops_only_with_an_upload_destination() {
    let session_id = SessionId::new();
    let mut remote_paste_upload = PasteUpload::from_destination(
        Some(UploadDestination::Remote(RemoteSession {
            saved_server_handle: build_test_server_handle("host:7654"),
            session_id,
        })),
        build_incoming_channel().0,
    );
    let mut own_paste_upload = PasteUpload::from_destination(None, build_incoming_channel().0);

    assert_eq!(
        remote_paste_upload.take_host_reply_bytes(),
        b"\x1b]72;t=a;text/uri-list text/plain\x1b\\".to_vec()
    );
    assert_eq!(own_paste_upload.take_host_reply_bytes(), Vec::<u8>::new());
}

#[test]
fn a_drag_is_answered_with_the_offered_types_the_viewer_takes() {
    let mut client = build_test_client();
    let mut test_drop_uplink = TestDropUplink::new();

    test_drop_uplink.handle_message(
        &mut client,
        build_message(
            b'm',
            &[(b'x', 1), (b'y', 1)],
            b"image/png text/plain;charset=utf-8 text/uri-list",
        ),
    );
    assert_eq!(
        test_drop_uplink.take_reply_text(),
        "\x1b]72;t=m:o=1;text/uri-list text/plain\x1b\\"
    );

    test_drop_uplink.handle_message(
        &mut client,
        build_message(b'm', &[(b'x', 2), (b'y', 1)], b""),
    );
    assert_eq!(test_drop_uplink.take_reply_text(), "");

    test_drop_uplink.handle_message(
        &mut client,
        build_message(b'm', &[(b'x', 2), (b'y', 1)], b"image/png"),
    );
    assert_eq!(test_drop_uplink.take_reply_text(), "\x1b]72;t=m:o=0\x1b\\");
}

#[test]
fn a_drop_asks_for_the_uri_list_first_and_a_drop_of_no_taken_type_ends_at_once() {
    let mut client = build_test_client();
    let mut test_drop_uplink = TestDropUplink::new();

    test_drop_uplink.handle_message(
        &mut client,
        build_message(b'M', &[], b"text/plain text/uri-list"),
    );
    assert_eq!(test_drop_uplink.take_reply_text(), "\x1b]72;t=r:x=2\x1b\\");

    test_drop_uplink.handle_message(&mut client, build_message(b'M', &[], b"image/png"));
    assert_eq!(test_drop_uplink.take_reply_text(), "\x1b]72;t=r:o=0\x1b\\");
}

#[test]
fn a_drop_of_text_goes_up_as_a_paste_and_ends_the_drop() {
    let mut client = build_test_client();
    let mut test_drop_uplink = TestDropUplink::new();

    drop_text(
        &mut test_drop_uplink,
        &mut client,
        "text/plain",
        1,
        "hello there",
    );

    assert_eq!(
        test_drop_uplink.take_sent_request_kinds(),
        vec![IpcRequestKind::Paste {
            pasted_text: "hello there".to_string(),
            painted_input_pane_moved_by_others_count: 0,
            input_sequence: None,
        }]
    );
    assert_eq!(test_drop_uplink.take_reply_text(), "\x1b]72;t=r:o=1\x1b\\");
    assert!(!test_drop_uplink.uplink.paste_upload.is_holding_input());
}

#[test]
fn a_drop_of_text_with_no_link_goes_up_on_the_next_link() {
    let mut client = build_test_client();
    let mut test_drop_uplink = TestDropUplink::new();
    test_drop_uplink.uplink.note_link_lost(&mut client);

    drop_text(
        &mut test_drop_uplink,
        &mut client,
        "text/plain",
        1,
        "hello there",
    );
    assert_eq!(test_drop_uplink.take_sent_request_kinds(), Vec::new());

    test_drop_uplink
        .uplink
        .note_link_restored(&mut client, None);
    test_drop_uplink.uplink.send_offline_hold(&mut client);

    assert_eq!(
        test_drop_uplink.take_sent_request_kinds(),
        vec![IpcRequestKind::Paste {
            pasted_text: "hello there".to_string(),
            painted_input_pane_moved_by_others_count: 0,
            input_sequence: None,
        }]
    );
}

#[test]
fn a_drop_of_a_web_url_pastes_the_url_and_fetches_nothing() {
    let mut client = build_test_client();
    let mut test_drop_uplink = TestDropUplink::new();

    drop_text(
        &mut test_drop_uplink,
        &mut client,
        "text/uri-list",
        1,
        "# a comment\r\nhttps://example.com/a.png\r\nhttps://example.com/b.png\r\n",
    );

    assert_eq!(
        test_drop_uplink.take_sent_request_kinds(),
        vec![IpcRequestKind::Paste {
            pasted_text: "https://example.com/a.png https://example.com/b.png".to_string(),
            painted_input_pane_moved_by_others_count: 0,
            input_sequence: None,
        }]
    );
    assert_eq!(test_drop_uplink.take_reply_text(), "\x1b]72;t=r:o=1\x1b\\");
}

#[test]
fn a_drop_of_files_starts_a_flow_that_ends_the_drop_when_it_ends() {
    let test_directory = tempfile::tempdir().expect("a temporary folder");
    let dropped_path = test_directory.path().join("shot.png");
    std::fs::write(&dropped_path, b"png").expect("a file");
    let dropped_url = format_quoted_path(
        &dropped_path.to_string_lossy(),
        WordQuoting::FileUrl,
        OsFamily::get_own(),
    );
    let mut client = build_test_client();
    let mut test_drop_uplink = TestDropUplink::new();

    drop_text(
        &mut test_drop_uplink,
        &mut client,
        "text/uri-list",
        1,
        &format!("{dropped_url}\r\n"),
    );

    let expected_pasted_text = format_quoted_path(
        &dropped_path.to_string_lossy(),
        WordQuoting::Bare,
        OsFamily::get_own(),
    );
    let Some(upload_flow) = test_drop_uplink.uplink.paste_upload.upload_flow.as_ref() else {
        panic!("the drop starts a flow");
    };
    assert_eq!(
        upload_flow.paste_source.find_unchanged_paste_text(),
        Some(expected_pasted_text.as_str())
    );
    assert_eq!(upload_flow.upload_subject, "shot.png");
    assert_eq!(test_drop_uplink.take_reply_text(), "");
    let Ok(Incoming::PasteUpload(PasteUploadEvent::Classified {
        upload_serial,
        paste_class,
    })) = test_drop_uplink
        .incoming_receiver
        .recv_timeout(Duration::from_secs(5))
    else {
        panic!("the classify reports");
    };
    assert_eq!((upload_serial, &paste_class), (0, &PasteClass::Drop));
    test_drop_uplink.uplink.handle_paste_upload_event(
        &mut client,
        PasteUploadEvent::Classified {
            upload_serial,
            paste_class,
        },
    );
    assert_eq!(
        client.find_prompt_card_mode(),
        Some(LockMode::FileUploadProgress)
    );

    test_drop_uplink.uplink.run_file_upload_action(
        &mut client,
        crate::FileUploadAction::StopFileUpload,
        0,
        None,
    );

    assert_eq!(test_drop_uplink.take_reply_text(), "\x1b]72;t=r:o=0\x1b\\");
    assert_eq!(test_drop_uplink.take_sent_request_kinds(), Vec::new());
}

#[test]
fn a_refused_request_posts_the_terminals_error_and_a_late_chunk_changes_nothing() {
    let mut client = build_test_client();
    let mut test_drop_uplink = TestDropUplink::new();
    test_drop_uplink.handle_message(&mut client, build_message(b'M', &[], b"text/uri-list"));
    test_drop_uplink.take_reply_text();

    test_drop_uplink.handle_message(&mut client, build_message(b'R', &[(b'x', 2)], b"EIO"));
    assert_eq!(
        test_drop_uplink.uplink.paste_upload.terminal_drop_step,
        TerminalDropStep::Reading {
            mime_index: 1,
            is_uri_list: true,
            drop_base64_bytes: Vec::new(),
            painted_input_pane_moved_by_others_count: 0,
        }
    );
    test_drop_uplink.handle_message(
        &mut client,
        build_message(b'R', &[(b'x', 1)], b"EPERM:not allowed"),
    );
    test_drop_uplink.handle_message(&mut client, build_message(b'r', &[(b'x', 1)], b"aGk="));

    assert_eq!(
        test_drop_uplink.uplink.paste_upload.terminal_drop_step,
        TerminalDropStep::Idle
    );
    assert_eq!(test_drop_uplink.take_sent_request_kinds(), Vec::new());
    assert_eq!(
        list_notification_texts(&client),
        vec!["Your terminal could not hand over the drop: EPERM:not allowed.".to_string()]
    );
}

#[test]
fn data_past_the_cap_ends_the_drop_and_pastes_nothing() {
    let mut client = build_test_client();
    let mut test_drop_uplink = TestDropUplink::new();
    test_drop_uplink.handle_message(&mut client, build_message(b'M', &[], b"text/plain"));
    test_drop_uplink.take_reply_text();
    let base64_chunk = vec![b'A'; 4096];

    for _ in 0..=MAX_DROP_BASE64_BYTE_COUNT / 4096 {
        test_drop_uplink.handle_message(
            &mut client,
            build_message(b'r', &[(b'x', 1), (b'm', 1)], &base64_chunk),
        );
    }

    assert_eq!(test_drop_uplink.take_reply_text(), "\x1b]72;t=r:o=0\x1b\\");
    assert_eq!(test_drop_uplink.take_sent_request_kinds(), Vec::new());
    assert_eq!(
        test_drop_uplink.uplink.paste_upload.terminal_drop_step,
        TerminalDropStep::Idle
    );
    assert_eq!(
        list_notification_texts(&client),
        vec![
            "Nothing was pasted. The drop holds more than 1 MiB of names or text. Drop fewer files."
                .to_string()
        ]
    );
}

#[test]
fn data_that_is_not_base64_ends_the_drop_and_pastes_nothing() {
    let mut client = build_test_client();
    let mut test_drop_uplink = TestDropUplink::new();
    test_drop_uplink.handle_message(&mut client, build_message(b'M', &[], b"text/plain"));
    test_drop_uplink.take_reply_text();

    test_drop_uplink.handle_message(
        &mut client,
        build_message(b'r', &[(b'x', 1), (b'm', 1)], b"a!b="),
    );
    test_drop_uplink.handle_message(&mut client, build_message(b'r', &[(b'x', 1)], b""));

    assert_eq!(test_drop_uplink.take_reply_text(), "\x1b]72;t=r:o=0\x1b\\");
    assert_eq!(test_drop_uplink.take_sent_request_kinds(), Vec::new());
    assert_eq!(
        list_notification_texts(&client),
        vec!["Nothing was pasted. Your terminal handed over a drop that is not base64. Paste the path instead.".to_string()]
    );
}

#[test]
fn a_drop_while_a_local_mode_owns_the_keyboard_is_refused() {
    let mut client = build_test_client();
    let mut test_drop_uplink = TestDropUplink::new();
    client.set_prompt_card(
        PromptCardKind::FileUploadQuestion,
        "Upload a.png?".to_string(),
    );
    let read_stamp: InputReadStamp = build_input_read_stamp(std::time::Instant::now());

    handle_host_drag_and_drop(
        &mut client,
        &mut test_drop_uplink.uplink,
        build_message(b'M', &[], b"text/plain"),
        read_stamp,
        None,
    );

    assert_eq!(test_drop_uplink.take_reply_text(), "\x1b]72;t=r:o=0\x1b\\");
}
