//! Tests for viewer open, clipboard read, and pane-link request routing.

use super::*;
use koshi_core::clipboard::ClipboardTargets;

use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime};

use koshi_core::text::format_file_url;
use koshi_ipc::file_service::build_path_names;
use koshi_ipc::protocol::{
    ClipboardReadOutcome, ClipboardReadRefusal, PaneLink, PaneLinkLocation, SessionPathKind,
    ViewerOpenOptions, ViewerOpenOutcome, ViewerOpenRefusal, ViewerOpenTarget,
};
use koshi_renderer::snapshot::Delivery;
use koshi_terminal::selection::link_text::list_file_paths_at;

use crate::runtime::command::tests::{
    build_remote_viewer_runtime, build_runtime_with_fake, create_session_with_attached_client,
};
use crate::runtime::delivery_queue::DeliveryReceiver;

/// The caller of a request, on the connection numbered `0`, that takes its
/// answer from `response_sender`.
fn build_test_caller(response_sender: Sender<IpcResult>) -> ViewerRequestCaller {
    ViewerRequestCaller {
        connection_number: 0,
        response_sender,
    }
}

fn target_url(url: &str) -> ViewerOpenTarget {
    ViewerOpenTarget::Url {
        url: url.to_owned(),
    }
}

fn expect_delivery(receiver: &DeliveryReceiver) -> Delivery {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match receiver.try_recv() {
            Ok(delivery) => return delivery,
            Err(mpsc::TryRecvError::Disconnected) => panic!("delivery sender disconnected"),
            Err(mpsc::TryRecvError::Empty) => {
                assert!(Instant::now() < deadline, "no viewer delivery within 1s");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

fn expect_result(receiver: &Receiver<IpcResult>) -> IpcResult {
    receiver
        .recv_timeout(Duration::from_secs(1))
        .expect("a viewer answer")
}

#[test]
fn open_on_viewer_for_a_local_same_user_terminal_refuses_handled_locally() {
    let (mut runtime, _fake_pty_backend, _runtime_event_sender) = build_runtime_with_fake();
    let session_id = SessionId::new();
    let viewport_size = koshi_core::geometry::Size {
        column_count: 80,
        row_count: 24,
    };
    create_session_with_attached_client(
        &mut runtime,
        session_id,
        viewport_size,
        SystemTime::UNIX_EPOCH,
    )
    .expect("bootstrap the session");
    let pane_id = runtime.session_by_id[&session_id]
        .panes
        .list_pane_records()
        .next()
        .expect("the session holds a pane")
        .get_pane_id();
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.open_on_viewer_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        vec![target_url("https://example.com")],
        ViewerOpenOptions::default(),
        build_test_caller(response_sender),
    );
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ViewerOpenResult(ViewerOpenOutcome::Refused {
            failed_target: target_url("https://example.com"),
            refusal: ViewerOpenRefusal::HandledLocally,
        })
    );
}

#[test]
fn open_on_viewer_delivers_to_a_consenting_remote_terminal_and_settles_answers() {
    let (mut runtime, client_id, pane_id, delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.open_on_viewer_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        vec![target_url("https://example.com")],
        ViewerOpenOptions::default(),
        build_test_caller(response_sender),
    );
    let delivery = expect_delivery(&delivery_receiver);
    assert!(
        matches!(
            delivery,
            Delivery::OpenOnViewerRequested {
                open_on_viewer_request_id: 0,
                pane_id: delivered_pane_id,
                ..
            } if delivered_pane_id == pane_id
        ),
        "{delivery:?}"
    );
    runtime.answer_open_on_viewer(client_id, 0, ViewerOpenOutcome::Opened);
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ViewerOpenResult(ViewerOpenOutcome::Opened)
    );

    let (response_sender, response_receiver) = mpsc::channel();
    runtime.open_on_viewer_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        vec![target_url("https://example.org")],
        ViewerOpenOptions::default(),
        build_test_caller(response_sender),
    );
    assert!(matches!(
        expect_delivery(&delivery_receiver),
        Delivery::OpenOnViewerRequested {
            open_on_viewer_request_id: 1,
            ..
        }
    ));
    runtime.note_viewer_request_client_departed(client_id);
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ViewerOpenResult(ViewerOpenOutcome::Refused {
            failed_target: target_url("https://example.org"),
            refusal: ViewerOpenRefusal::ReceivingTerminalDisconnected,
        })
    );
}

#[test]
fn clipboard_read_refuses_without_whole_machine_grant_and_answers_consenting_remote() {
    let (mut runtime, _client_id, pane_id, _delivery_receiver) =
        build_remote_viewer_runtime(false, true);
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        ClipboardTargets::from_target_bytes(b"c"),
        false,
        build_test_caller(response_sender),
    );
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ClipboardRead(ClipboardReadOutcome::Refused {
            refusal: ClipboardReadRefusal::MissingAccess,
        })
    );

    let (mut runtime, client_id, pane_id, delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        ClipboardTargets::from_target_bytes(b"c"),
        false,
        build_test_caller(response_sender),
    );
    let delivery = expect_delivery(&delivery_receiver);
    assert!(
        matches!(
            delivery,
            Delivery::ClipboardReadRequested {
                clipboard_read_request_id: 0,
                pane_id: delivered_pane_id,
            } if delivered_pane_id == pane_id
        ),
        "{delivery:?}"
    );
    runtime.answer_clipboard_read(
        client_id,
        0,
        ClipboardReadOutcome::Text {
            clipboard_text: "sample".to_owned(),
        },
    );
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ClipboardRead(ClipboardReadOutcome::Text {
            clipboard_text: "sample".to_owned(),
        })
    );
}

#[test]
fn answer_viewer_requests_at_session_ending_answers_open_and_clipboard() {
    let (mut runtime, _client_id, pane_id, _delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let (open_response_sender, open_response_receiver) = mpsc::channel();
    runtime.open_on_viewer_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        vec![target_url("https://example.com")],
        ViewerOpenOptions::default(),
        build_test_caller(open_response_sender),
    );
    let (clipboard_response_sender, clipboard_response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        ClipboardTargets::from_target_bytes(b"c"),
        false,
        build_test_caller(clipboard_response_sender),
    );
    runtime.answer_viewer_requests_at_session_ending();
    assert_eq!(
        expect_result(&open_response_receiver),
        IpcResult::ViewerOpenResult(ViewerOpenOutcome::Refused {
            failed_target: target_url("https://example.com"),
            refusal: ViewerOpenRefusal::ReceivingTerminalDisconnected,
        })
    );
    assert_eq!(
        expect_result(&clipboard_response_receiver),
        IpcResult::ClipboardRead(ClipboardReadOutcome::Refused {
            refusal: ClipboardReadRefusal::ReceivingTerminalDisconnected,
        })
    );
}

#[test]
fn a_viewer_request_waiting_when_the_session_tells_clients_it_restarts_keeps_waiting() {
    let (mut runtime, client_id, pane_id, _delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        ClipboardTargets::from_target_bytes(b"c"),
        false,
        build_test_caller(response_sender),
    );
    runtime.announce_restarting();
    assert!(response_receiver.try_recv().is_err());
    runtime.answer_clipboard_read(
        client_id,
        0,
        ClipboardReadOutcome::Text {
            clipboard_text: "sample".to_owned(),
        },
    );
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ClipboardRead(ClipboardReadOutcome::Text {
            clipboard_text: "sample".to_owned(),
        })
    );
}

#[test]
fn a_stand_in_clipboard_read_during_restart_reports_restarting_not_kept_text() {
    let (mut runtime, _client_id, pane_id, _delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let session_id = *runtime
        .session_by_id
        .keys()
        .next()
        .expect("the runtime holds a session");
    runtime
        .kept_clipboard_text_by_session_id
        .insert(session_id, "remembered".to_owned());
    runtime.announce_restarting();
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        ClipboardTargets::from_target_bytes(b"c"),
        true,
        build_test_caller(response_sender),
    );
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::Error(IpcErrorPayload {
            code: IpcErrorCode::Restarting,
            message: SESSION_RESTARTING_MESSAGE.to_owned(),
        })
    );
}

#[test]
fn osc52_read_replies_name_the_refused_target_and_use_c_for_text() {
    let text_outcome = ClipboardReadOutcome::Text {
        clipboard_text: "hi".to_owned(),
    };
    for (clipboard_targets, outcome, reply_bytes) in [
        (
            "p",
            ClipboardReadOutcome::Refused {
                refusal: ClipboardReadRefusal::Denied,
            },
            b"\x1b]52;p;\x1b\\".as_slice(),
        ),
        ("p", text_outcome.clone(), b"\x1b]52;c;aGk=\x1b\\"),
        ("", text_outcome, b"\x1b]52;c;aGk=\x1b\\"),
    ] {
        assert_eq!(
            encode_osc52_read_reply(
                &ClipboardTargets::from_target_bytes(clipboard_targets.as_bytes()),
                &outcome
            ),
            reply_bytes,
            "{clipboard_targets:?}"
        );
    }
}

#[test]
fn kept_clipboard_text_replaces_only_receiving_terminal_refusals() {
    for refusal in [
        ClipboardReadRefusal::NoReceivingTerminal,
        ClipboardReadRefusal::Denied,
        ClipboardReadRefusal::TimedOut,
        ClipboardReadRefusal::ReceivingTerminalDisconnected,
        ClipboardReadRefusal::ReadFailed,
        ClipboardReadRefusal::QuestionLimitReached,
    ] {
        assert!(should_use_kept_clipboard_text(&refusal), "{refusal:?}");
    }
    for refusal in [
        ClipboardReadRefusal::MissingAccess,
        ClipboardReadRefusal::SecretPane,
        ClipboardReadRefusal::UnsupportedSelection,
        ClipboardReadRefusal::ReadingInProgress,
        ClipboardReadRefusal::ReplyTooLarge {
            maximum_reply_byte_count: MAX_FRAME_BYTE_COUNT as usize,
        },
    ] {
        assert!(!should_use_kept_clipboard_text(&refusal), "{refusal:?}");
    }
}

#[test]
fn clipboard_read_reply_refuses_text_longer_than_one_frame() {
    let small_outcome = ClipboardReadOutcome::Text {
        clipboard_text: "hi".to_owned(),
    };
    assert_eq!(
        fit_clipboard_read_outcome_in_reply_frame(small_outcome.clone()),
        small_outcome
    );
    let oversized_text = "\u{1}".repeat(MAX_FRAME_BYTE_COUNT as usize / 6 + 1);
    assert_eq!(
        fit_clipboard_read_outcome_in_reply_frame(ClipboardReadOutcome::Text {
            clipboard_text: oversized_text,
        }),
        ClipboardReadOutcome::Refused {
            refusal: ClipboardReadRefusal::ReplyTooLarge {
                maximum_reply_byte_count: MAX_FRAME_BYTE_COUNT as usize,
            },
        }
    );
}

#[test]
fn clipboard_read_refuses_a_selection_other_than_the_clipboard() {
    for clipboard_targets in ["p", "pc", "s"] {
        let (mut runtime, _client_id, pane_id, delivery_receiver) =
            build_remote_viewer_runtime(true, true);
        let (response_sender, response_receiver) = mpsc::channel();
        runtime.read_clipboard_on_receiving_client(
            ClientOrigin::Local { is_same_user: true },
            pane_id,
            None,
            ClipboardTargets::from_target_bytes(clipboard_targets.as_bytes()),
            false,
            build_test_caller(response_sender),
        );
        assert_eq!(
            expect_result(&response_receiver),
            IpcResult::ClipboardRead(ClipboardReadOutcome::Refused {
                refusal: ClipboardReadRefusal::UnsupportedSelection,
            })
        );
        assert!(delivery_receiver.try_recv().is_err());
    }
}

#[test]
fn second_clipboard_read_for_the_same_receiving_client_is_refused() {
    let (mut runtime, client_id, pane_id, delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let (first_response_sender, first_response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        ClipboardTargets::from_target_bytes(b"c"),
        false,
        build_test_caller(first_response_sender),
    );
    assert!(matches!(
        expect_delivery(&delivery_receiver),
        Delivery::ClipboardReadRequested {
            clipboard_read_request_id: 0,
            ..
        }
    ));
    let (second_response_sender, second_response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        ClipboardTargets::from_target_bytes(b"c"),
        false,
        build_test_caller(second_response_sender),
    );
    assert_eq!(
        expect_result(&second_response_receiver),
        IpcResult::ClipboardRead(ClipboardReadOutcome::Refused {
            refusal: ClipboardReadRefusal::ReadingInProgress,
        })
    );
    runtime.answer_clipboard_read(
        client_id,
        0,
        ClipboardReadOutcome::Text {
            clipboard_text: "sample".to_owned(),
        },
    );
    assert_eq!(
        expect_result(&first_response_receiver),
        IpcResult::ClipboardRead(ClipboardReadOutcome::Text {
            clipboard_text: "sample".to_owned(),
        })
    );
}

#[test]
fn clipboard_read_refuses_a_pane_output_read_until_the_receiving_terminal_allows_it() {
    let (mut runtime, _client_id, pane_id, delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    assert!(runtime
        .read_clipboard_from_pane_output(pane_id, ClipboardTargets::from_target_bytes(b"c"))
        .is_none());
    assert!(matches!(
        expect_delivery(&delivery_receiver),
        Delivery::ClipboardReadRequested {
            clipboard_read_request_id: 0,
            ..
        }
    ));
}

#[test]
fn local_pane_output_read_waits_for_its_copy_and_the_receiving_terminal() {
    let (mut runtime, fake_pty_backend, _runtime_event_sender) = build_runtime_with_fake();
    let session_id = SessionId::new();
    let viewport_size = koshi_core::geometry::Size {
        column_count: 80,
        row_count: 24,
    };
    let client_id = create_session_with_attached_client(
        &mut runtime,
        session_id,
        viewport_size,
        SystemTime::UNIX_EPOCH,
    )
    .expect("bootstrap the session");
    let pane_id = runtime.session_by_id[&session_id]
        .panes
        .list_pane_records()
        .next()
        .expect("the session holds a pane")
        .get_pane_id();
    runtime
        .last_typist_client_id_by_pane_id
        .insert(pane_id, client_id);
    let (delivery_receiver, _writer_handoff) = runtime.subscribe(client_id, 60, None);
    runtime.handle_attach_answer_received(client_id);
    runtime.copy_to_clipboard(client_id, pane_id, "hi".to_owned(), 0);
    assert!(runtime
        .read_clipboard_from_pane_output(pane_id, ClipboardTargets::from_target_bytes(b"c"))
        .is_none());
    assert!(matches!(
        expect_delivery(&delivery_receiver),
        Delivery::HostWrite
    ));
    assert!(matches!(
        expect_delivery(&delivery_receiver),
        Delivery::ClipboardReadRequested {
            clipboard_read_request_id: 0,
            pane_id: delivered_pane_id,
        } if delivered_pane_id == pane_id
    ));
    assert!(fake_pty_backend
        .list_pane_write_bytes(pane_id)
        .expect("recorded pane writes")
        .is_empty());
    runtime.answer_clipboard_read(
        client_id,
        0,
        ClipboardReadOutcome::Refused {
            refusal: ClipboardReadRefusal::Denied,
        },
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("recorded pane writes"),
        vec![b"\x1b]52;c;\x1b\\".to_vec()]
    );
}

#[test]
fn viewer_receiving_block_classifies_each_origin_and_consent() {
    let (mut runtime, _fake_pty_backend, _runtime_event_sender) = build_runtime_with_fake();
    let session_id = SessionId::new();
    create_session_with_attached_client(
        &mut runtime,
        session_id,
        koshi_core::geometry::Size {
            column_count: 80,
            row_count: 24,
        },
        SystemTime::UNIX_EPOCH,
    )
    .expect("bootstrap the session");
    let local_client_id = runtime.session_by_id[&session_id]
        .clients
        .list_attached_clients()
        .next()
        .expect("the session holds an attached client")
        .get_client_id();
    assert_eq!(
        runtime.find_viewer_receiving_block(
            local_client_id,
            ClientOrigin::Local { is_same_user: true }
        ),
        None
    );
    assert_eq!(
        runtime.find_viewer_receiving_block(
            local_client_id,
            ClientOrigin::Local {
                is_same_user: false,
            }
        ),
        Some(ReceivingRefusal::Denied)
    );

    let (runtime, client_id, _pane_id, _delivery_receiver) =
        build_remote_viewer_runtime(false, true);
    assert_eq!(
        runtime.find_viewer_receiving_block(
            client_id,
            ClientOrigin::Remote {
                has_whole_machine_grant: false,
            }
        ),
        Some(ReceivingRefusal::MissingAccess)
    );
    let (runtime, client_id, _pane_id, _delivery_receiver) =
        build_remote_viewer_runtime(true, false);
    assert_eq!(
        runtime.find_viewer_receiving_block(
            client_id,
            ClientOrigin::Remote {
                has_whole_machine_grant: true,
            }
        ),
        Some(ReceivingRefusal::Denied)
    );
    let (runtime, client_id, _pane_id, _delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    assert_eq!(
        runtime.find_viewer_receiving_block(
            client_id,
            ClientOrigin::Remote {
                has_whole_machine_grant: true,
            }
        ),
        None
    );
}

/// The `request_id` of every link lookup of these tests.
const LINK_REQUEST_ID: u64 = 7;

/// A terminal attached from another machine, a pane to print in, and the inbox
/// that file checks report to.
struct PaneLinkTest {
    runtime: Server,
    client_id: ClientId,
    pane_id: PaneId,
    delivery_receiver: DeliveryReceiver,
    inbox_receiver: Receiver<RuntimeEvent>,
}

impl PaneLinkTest {
    fn with_whole_machine_grant(has_whole_machine_grant: bool) -> Self {
        let (mut runtime, client_id, pane_id, delivery_receiver) =
            build_remote_viewer_runtime(has_whole_machine_grant, false);
        let (inbox_sender, inbox_receiver) = mpsc::channel();
        runtime.attach_runtime_inbox_sender(inbox_sender);
        PaneLinkTest {
            runtime,
            client_id,
            pane_id,
            delivery_receiver,
            inbox_receiver,
        }
    }

    /// Print `printed_text` in the pane.
    fn print(&mut self, printed_text: &str) {
        let _ = self
            .runtime
            .terminal_engine_by_pane_id
            .get_mut(&self.pane_id)
            .expect("the pane has an engine")
            .process_pty_output(printed_text.as_bytes());
    }

    /// Report `directory` of the machine `host_name` as the pane's working
    /// directory.
    fn report_working_directory(&mut self, host_name: &str, directory: &Path) {
        let directory_url = format_file_url(host_name, &format_url_path(directory));
        self.print(&format!("\x1b]7;{directory_url}\x07"));
    }

    /// Look up the cell at `line_index`/`column_index`, with no wait for a file
    /// check.
    fn send_lookup(&mut self, line_index: u64, column_index: u16) {
        self.send_numbered_lookup(LINK_REQUEST_ID, line_index, column_index);
    }

    /// [`send_lookup`](Self::send_lookup) as the request `request_id`.
    fn send_numbered_lookup(&mut self, request_id: u64, line_index: u64, column_index: u16) {
        self.runtime.answer_find_pane_link(
            self.client_id,
            request_id,
            self.pane_id,
            line_index,
            column_index,
        );
    }

    /// Take the report of the file check that ends next.
    fn finish_file_check(&mut self) {
        let file_check_report = self.receive_file_check_report();
        self.take_file_check_report(file_check_report);
    }

    /// Wait for the report of the file check that ends next.
    fn receive_file_check_report(&self) -> RuntimeEvent {
        self.inbox_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("the file check reports")
    }

    /// Give `file_check_report` to the session.
    fn take_file_check_report(&mut self, file_check_report: RuntimeEvent) {
        let RuntimeEvent::PaneLinkFileCheckFinished {
            client_id,
            request_id,
            file_check_number,
            pane_link,
        } = file_check_report
        else {
            panic!("a file check reports with PaneLinkFileCheckFinished");
        };
        self.runtime.answer_finished_file_check(
            client_id,
            request_id,
            file_check_number,
            pane_link,
        );
    }

    /// The link in the answer that waits on the client's queue.
    fn expect_answer(&self) -> PaneLink {
        let (request_id, pane_link) = self.expect_numbered_answer();
        assert_eq!(request_id, LINK_REQUEST_ID);
        pane_link
    }

    /// The `request_id` and the link of the answer that waits on the client's
    /// queue.
    fn expect_numbered_answer(&self) -> (u64, PaneLink) {
        let Delivery::PaneLinkFound {
            request_id,
            pane_link,
        } = expect_delivery(&self.delivery_receiver)
        else {
            panic!("a link lookup is answered with PaneLinkFound");
        };
        (request_id, pane_link)
    }

    /// The answer for the cell at `line_index`/`column_index`, after the file
    /// check that the lookup starts.
    fn find_link_at(&mut self, line_index: u64, column_index: u16) -> PaneLink {
        self.send_lookup(line_index, column_index);
        let is_check_running = self
            .runtime
            .waiting_viewer_requests
            .file_checks_by_client_id
            .contains_key(&self.client_id);
        if is_check_running {
            self.finish_file_check();
        }
        self.expect_answer()
    }
}

/// `path` as the path of a `file://` URL: `/C:/Users/x` on Windows.
fn format_url_path(path: &Path) -> String {
    let path_text = path.to_str().expect("a UTF-8 path");
    if cfg!(windows) {
        let drive_path = path_text.strip_prefix("\\\\?\\").unwrap_or(path_text);
        format!("/{}", drive_path.replace('\\', "/"))
    } else {
        path_text.to_owned()
    }
}

/// The answer that names `file_path` at `location`, a line and a column, for a
/// cell whose text or link names it `link_text`.
fn build_session_path(
    file_path: &Path,
    location: Option<(u32, Option<u32>)>,
    link_text: &str,
) -> PaneLink {
    let real_path = std::fs::canonicalize(file_path).expect("the file exists");
    let host_name = koshi_pty::working_directory::get_local_hostname().unwrap_or_default();
    PaneLink::SessionPath {
        path_names: build_path_names(&real_path).expect("path names"),
        path_kind: if real_path.is_dir() {
            SessionPathKind::Folder
        } else {
            SessionPathKind::File
        },
        file_uri: format_file_url(&host_name, &format_url_path(&real_path)),
        location: location.map(|(line_number, column_number)| PaneLinkLocation {
            line_number: line_number.try_into().expect("a line number"),
            column_number: column_number
                .map(|column_number| column_number.try_into().expect("a column number")),
        }),
        link_text: link_text.to_owned(),
    }
}

/// A temporary folder with the file `src/main.rs`.
fn build_project_folder() -> tempfile::TempDir {
    let project_folder = tempfile::tempdir().expect("a temporary folder");
    std::fs::create_dir(project_folder.path().join("src")).expect("the src folder");
    std::fs::write(project_folder.path().join("src/main.rs"), "fn main() {}\n")
        .expect("the source file");
    project_folder
}

#[test]
fn a_relative_path_names_the_file_in_the_working_directory_with_its_location() {
    let project_folder = build_project_folder();
    let source_path = project_folder.path().join("src/main.rs");
    let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
    pane_link_test.report_working_directory("", project_folder.path());
    pane_link_test.print("src/main.rs:42:7: error\r\nsrc/main.rs\r\n./src/../src/main.rs:3");

    assert_eq!(
        pane_link_test.find_link_at(0, 4),
        build_session_path(&source_path, Some((42, Some(7))), "src/main.rs")
    );
    assert_eq!(
        pane_link_test.find_link_at(1, 4),
        build_session_path(&source_path, None, "src/main.rs")
    );
    assert_eq!(
        pane_link_test.find_link_at(2, 0),
        build_session_path(&source_path, Some((3, None)), "./src/../src/main.rs")
    );
}

#[test]
fn an_absolute_path_names_the_file_with_no_working_directory() {
    let project_folder = build_project_folder();
    let source_path = project_folder.path().join("src").join("main.rs");
    let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
    let source_path_text = source_path.to_str().expect("a UTF-8 path");
    pane_link_test.print(&format!("{source_path_text}:42"));

    assert_eq!(
        pane_link_test.find_link_at(0, 3),
        build_session_path(&source_path, Some((42, None)), source_path_text)
    );
}

#[test]
fn a_path_to_nothing_is_missing_and_a_path_to_a_folder_names_the_folder() {
    let project_folder = build_project_folder();
    let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
    pane_link_test.report_working_directory("", project_folder.path());
    pane_link_test.print("src/gone.rs:42\r\n./src/\r\nplain words\r\n+++ /dev/null");

    assert_eq!(
        pane_link_test.find_link_at(0, 0),
        PaneLink::MissingPath {
            path_text: "src/gone.rs".to_string()
        }
    );
    assert_eq!(
        pane_link_test.find_link_at(1, 0),
        build_session_path(&project_folder.path().join("src"), None, "./src/")
    );
    assert_eq!(pane_link_test.find_link_at(2, 0), PaneLink::NoLink);
    // A blank cell, and a row that holds nothing.
    assert_eq!(pane_link_test.find_link_at(2, 5), PaneLink::NoLink);
    assert_eq!(pane_link_test.find_link_at(3, 6), PaneLink::NoLink);
    assert_eq!(pane_link_test.find_link_at(90, 0), PaneLink::NoLink);
}

#[test]
fn a_diff_path_loses_its_prefix_only_when_the_printed_path_names_nothing() {
    let project_folder = build_project_folder();
    let source_path = project_folder.path().join("src/main.rs");
    std::fs::create_dir(project_folder.path().join(".git")).expect("the repository");
    std::fs::create_dir_all(project_folder.path().join("b/src")).expect("a folder named b");
    let printed_path = project_folder.path().join("b/src/real.rs");
    std::fs::write(&printed_path, "").expect("a file under b");
    std::fs::write(project_folder.path().join("src/real.rs"), "").expect("its twin");
    let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
    pane_link_test.report_working_directory("", &project_folder.path().join("src"));
    pane_link_test.print("--- a/src/main.rs\r\n+++ b/src/gone.rs");

    // The shell stands in `src`, and a diff counts from the top folder.
    assert_eq!(
        pane_link_test.find_link_at(0, 8),
        build_session_path(&source_path, None, "a/src/main.rs")
    );
    assert_eq!(
        pane_link_test.find_link_at(1, 8),
        PaneLink::MissingPath {
            path_text: "b/src/gone.rs".to_string()
        }
    );

    pane_link_test.report_working_directory("", project_folder.path());
    pane_link_test.print("\r\n+++ b/src/real.rs");
    assert_eq!(
        pane_link_test.find_link_at(2, 8),
        build_session_path(&printed_path, None, "b/src/real.rs")
    );
}
#[test]
fn a_url_that_the_terminal_wrapped_is_read_whole() {
    let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
    let url = format!("https://example.com/{}", "a".repeat(100));
    pane_link_test.print(&url);

    for line_index in [0, 1] {
        assert_eq!(
            pane_link_test.find_link_at(line_index, 0),
            PaneLink::Uri { uri: url.clone() }
        );
    }
}

/// A program that broke a URL itself printed two lines.
#[test]
fn a_url_that_a_program_broke_ends_at_the_end_of_its_line() {
    let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
    pane_link_test.print("https://example.com/long\r\ntail");

    assert_eq!(
        pane_link_test.find_link_at(0, 0),
        PaneLink::Uri {
            uri: "https://example.com/long".to_string()
        }
    );
}

#[cfg(windows)]
#[test]
fn a_server_path_and_a_device_name_are_never_read() {
    let project_folder = build_project_folder();
    for printed_path in [
        r"\\host.invalid\share\a.txt",
        r".\src\NUL",
        r"\\.\pipe\a.txt",
    ] {
        assert!(!is_readable_path(&project_folder.path().join(printed_path)));
    }
}

#[cfg(unix)]
#[test]
fn a_symbolic_link_names_the_file_it_leads_to_and_a_colon_in_a_name_is_kept() {
    let project_folder = build_project_folder();
    std::os::unix::fs::symlink("src/main.rs", project_folder.path().join("entry.rs"))
        .expect("the symbolic link");
    let colon_path = project_folder.path().join("src/log:12");
    std::fs::write(&colon_path, "").expect("the file with a colon");
    let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
    pane_link_test.report_working_directory("", project_folder.path());
    pane_link_test.print("entry.rs:5\r\nsrc/log:12");

    assert_eq!(
        pane_link_test.find_link_at(0, 0),
        build_session_path(
            &project_folder.path().join("src/main.rs"),
            Some((5, None)),
            "entry.rs"
        )
    );
    assert_eq!(
        pane_link_test.find_link_at(1, 0),
        build_session_path(&colon_path, None, "src/log:12")
    );
}

#[test]
fn a_url_and_an_osc_8_link_give_the_uri_ahead_of_the_printed_path() {
    let project_folder = build_project_folder();
    let source_path = project_folder.path().join("src/main.rs");
    let source_url_path = format_url_path(&source_path);
    let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
    pane_link_test.report_working_directory("", project_folder.path());
    let uri_link = |uri: &str| PaneLink::Uri {
        uri: uri.to_owned(),
    };
    for (row_index, (uri, expected_link)) in [
        ("https://example.com/a", uri_link("https://example.com/a")),
        (
            format!("file://localhost{source_url_path}").as_str(),
            build_session_path(
                &source_path,
                None,
                &format!("file://localhost{source_url_path}"),
            ),
        ),
        (
            format!("file://other-host.example{source_url_path}").as_str(),
            uri_link(&format!("file://other-host.example{source_url_path}")),
        ),
        (
            format!("file://{source_url_path}.gone").as_str(),
            PaneLink::MissingPath {
                path_text: format!("{}.gone", source_path.display()).replace('\\', "/"),
            },
        ),
    ]
    .into_iter()
    .enumerate()
    {
        pane_link_test.print(&format!("\x1b]8;;{uri}\x1b\\src/main.rs\x1b]8;;\x1b\\\r\n"));
        let line_index = u64::try_from(row_index).expect("a row index");
        assert_eq!(pane_link_test.find_link_at(line_index, 4), expected_link);
    }
    pane_link_test.print("see https://example.com/b.");
    assert_eq!(
        pane_link_test.find_link_at(4, 6),
        uri_link("https://example.com/b")
    );
}

#[test]
fn a_quoted_path_with_a_blank_wins_over_a_file_named_by_a_part_of_it() {
    let project_folder = build_project_folder();
    let report_path = project_folder.path().join("my report.pdf");
    let part_path = project_folder.path().join("report.pdf");
    std::fs::write(&report_path, "").expect("the report");
    std::fs::write(&part_path, "").expect("the file named by a part");
    let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
    pane_link_test.report_working_directory("", project_folder.path());
    pane_link_test.print("\"my report.pdf\"\r\n'./my report.pdf:3'\r\n'no report.pdf'");

    for (line_index, location, link_text) in [
        (0, None, "my report.pdf"),
        (1, Some((3, None)), "./my report.pdf"),
    ] {
        assert_eq!(
            pane_link_test.find_link_at(line_index, 8),
            build_session_path(&report_path, location, link_text)
        );
    }
    // No file has the quoted name, and the word at the click names one.
    assert_eq!(
        pane_link_test.find_link_at(2, 8),
        build_session_path(&part_path, None, "report.pdf")
    );
}

#[cfg(unix)]
#[test]
fn a_path_with_shell_escapes_names_the_file_without_them() {
    let project_folder = build_project_folder();
    let notes_path = project_folder.path().join("my notes(1).md");
    std::fs::write(&notes_path, "").expect("the notes");
    let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
    pane_link_test.report_working_directory("", project_folder.path());
    pane_link_test.print("cat my\\ notes\\(1\\).md");

    assert_eq!(
        pane_link_test.find_link_at(0, 9),
        build_session_path(&notes_path, None, "my\\ notes\\(1\\).md")
    );
}

#[test]
fn a_pane_whose_shell_is_on_another_machine_names_no_file_of_this_one() {
    let project_folder = build_project_folder();
    let source_path = project_folder.path().join("src").join("main.rs");
    let file_url = format!("file://{}", format_url_path(&source_path));
    let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
    pane_link_test.report_working_directory("other-host.example", project_folder.path());
    pane_link_test.print(&format!(
        "src/main.rs\r\n\x1b]8;;{file_url}\x1b\\link\x1b]8;;\x1b\\"
    ));

    assert_eq!(pane_link_test.find_link_at(0, 0), PaneLink::NoLink);
    assert_eq!(
        pane_link_test.find_link_at(1, 0),
        PaneLink::Uri { uri: file_url }
    );
}

#[test]
fn a_one_session_guest_and_a_pane_that_is_gone_get_no_link() {
    let project_folder = build_project_folder();
    let mut guest_test = PaneLinkTest::with_whole_machine_grant(false);
    guest_test.report_working_directory("", project_folder.path());
    guest_test.print("src/main.rs https://example.com");
    assert_eq!(guest_test.find_link_at(0, 0), PaneLink::NoLink);
    assert_eq!(guest_test.find_link_at(0, 20), PaneLink::NoLink);

    let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
    pane_link_test.pane_id = PaneId::new();
    assert_eq!(pane_link_test.find_link_at(0, 0), PaneLink::NoLink);
}

#[test]
fn each_lookup_during_a_running_file_check_finds_its_own_file() {
    let project_folder = build_project_folder();
    let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
    pane_link_test.report_working_directory("", project_folder.path());
    pane_link_test.print("src/main.rs");
    let source_link = build_session_path(
        &project_folder.path().join("src/main.rs"),
        None,
        "src/main.rs",
    );

    for request_id in 1..=2 {
        pane_link_test.send_numbered_lookup(request_id, 0, 0);
    }
    pane_link_test.finish_file_check();
    pane_link_test.finish_file_check();

    let mut answers = [
        pane_link_test.expect_numbered_answer(),
        pane_link_test.expect_numbered_answer(),
    ];
    answers.sort_by_key(|(request_id, _)| *request_id);
    assert_eq!(answers, [(1, source_link.clone()), (2, source_link)]);
}

#[test]
fn the_newest_lookup_waits_while_the_most_file_checks_run() {
    let project_folder = build_project_folder();
    let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
    pane_link_test.report_working_directory("", project_folder.path());
    pane_link_test.print("src/main.rs");
    let source_link = build_session_path(
        &project_folder.path().join("src/main.rs"),
        None,
        "src/main.rs",
    );

    for request_id in 1..=6 {
        pane_link_test.send_numbered_lookup(request_id, 0, 0);
    }
    assert_eq!(
        pane_link_test.expect_numbered_answer(),
        (5, PaneLink::NoLink),
        "the sixth lookup takes the place of the fifth"
    );
    let mut answered_request_ids = Vec::new();
    // Four checks report. The session has taken no report yet, so none started
    // for the sixth lookup.
    let file_check_reports: Vec<RuntimeEvent> = (0..4)
        .map(|_| pane_link_test.receive_file_check_report())
        .collect();
    assert_eq!(
        pane_link_test.inbox_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
    for file_check_report in file_check_reports {
        pane_link_test.take_file_check_report(file_check_report);
        let (request_id, pane_link) = pane_link_test.expect_numbered_answer();
        assert_eq!(pane_link, source_link);
        answered_request_ids.push(request_id);
    }
    pane_link_test.finish_file_check();
    let (request_id, pane_link) = pane_link_test.expect_numbered_answer();
    assert_eq!(pane_link, source_link);
    answered_request_ids.push(request_id);

    answered_request_ids[..4].sort_unstable();
    assert_eq!(answered_request_ids, [1, 2, 3, 4, 6]);
    assert!(pane_link_test
        .runtime
        .waiting_viewer_requests
        .file_checks_by_client_id
        .is_empty());
}

#[test]
fn a_file_check_of_a_client_that_left_answers_nobody() {
    let project_folder = build_project_folder();
    let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
    pane_link_test.report_working_directory("", project_folder.path());
    pane_link_test.print("src/main.rs");

    pane_link_test.send_lookup(0, 0);
    pane_link_test
        .runtime
        .note_viewer_request_client_departed(pane_link_test.client_id);
    pane_link_test.finish_file_check();

    assert_eq!(
        pane_link_test.delivery_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
}

#[test]
fn a_lookup_that_waits_ends_when_its_client_leaves() {
    let project_folder = build_project_folder();
    let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
    pane_link_test.report_working_directory("", project_folder.path());
    pane_link_test.print("src/main.rs");

    for request_id in 1..=5 {
        pane_link_test.send_numbered_lookup(request_id, 0, 0);
    }
    pane_link_test
        .runtime
        .note_viewer_request_client_departed(pane_link_test.client_id);
    for _ in 0..4 {
        pane_link_test.finish_file_check();
    }

    assert_eq!(
        pane_link_test.delivery_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
    assert!(pane_link_test
        .runtime
        .waiting_viewer_requests
        .file_checks_by_client_id
        .is_empty());
    assert_eq!(
        pane_link_test.inbox_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
}

#[test]
fn a_printed_path_starts_at_the_home_folder_the_root_or_the_working_directory() {
    let working_directory = std::env::temp_dir();
    let home_directory = std::env::home_dir().expect("a home folder");
    let resolve_first_path = |line_text: &str, working_directory: Option<&Path>| {
        let printed_paths = list_file_paths_at(line_text, 2, cfg!(windows));
        resolve_printed_path(&printed_paths[0], working_directory)
    };
    assert_eq!(
        resolve_first_path("~/notes/a.md", None),
        Some(home_directory.join("notes/a.md"))
    );
    assert_eq!(
        resolve_first_path("src/main.rs", Some(&working_directory)),
        Some(working_directory.join("src/main.rs"))
    );
    assert_eq!(resolve_first_path("src/main.rs", None), None);
    let absolute_text = working_directory
        .to_str()
        .expect("a UTF-8 path")
        .trim_end_matches(std::path::MAIN_SEPARATOR);
    assert_eq!(
        resolve_first_path(absolute_text, None),
        Some(PathBuf::from(absolute_text))
    );
    if !cfg!(windows) {
        assert_eq!(
            resolve_first_path("~/my\\ notes.md", None),
            Some(home_directory.join("my notes.md"))
        );
        assert_eq!(
            resolve_first_path("\\~/my\\ notes.md", Some(&working_directory)),
            Some(working_directory.join("~/my notes.md")),
            "a `\\` takes the tilde"
        );
    }
}

/// Every file that a wrong reading of the text names exists too.
#[cfg(unix)]
#[test]
fn a_printed_path_names_the_file_that_its_quotes_and_escapes_say() {
    let project_folder = build_project_folder();
    let folder_path = project_folder.path();
    std::fs::create_dir(folder_path.join("my folder")).expect("the folder");
    for file_name in [
        "my folder/report.pdf",
        "report.pdf",
        "report.pdf ",
        "my report.pdf",
        "my notes!",
        "my notes",
    ] {
        std::fs::write(folder_path.join(file_name), "").expect("the file");
    }
    for (printed_text, clicked_text, file_name, location, link_text) in [
        (
            "my\\ folder/report.pdf",
            "report",
            "my folder/report.pdf",
            None,
            "my\\ folder/report.pdf",
        ),
        (
            "'my report.pdf'",
            " report",
            "my report.pdf",
            None,
            "my report.pdf",
        ),
        (
            "\"my report.pdf\":42:7",
            "42",
            "my report.pdf",
            Some((42, Some(7))),
            "my report.pdf",
        ),
        (
            "\"report.pdf \"",
            "report",
            "report.pdf ",
            None,
            "report.pdf ",
        ),
        (
            "old\\\\ report.pdf",
            "report",
            "report.pdf",
            None,
            "report.pdf",
        ),
        ("my\\ notes\\!", "notes", "my notes!", None, "my\\ notes\\!"),
    ] {
        // A text with a `.` or a `/` names a path.
        let printed_text = printed_text.replace("my\\ notes", "./my\\ notes");
        let link_text = link_text.replace("my\\ notes", "./my\\ notes");
        let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
        pane_link_test.report_working_directory("", folder_path);
        pane_link_test.print(&printed_text);
        let clicked_column = printed_text
            .find(clicked_text)
            .expect("the text is printed");
        assert_eq!(
            pane_link_test.find_link_at(0, u16::try_from(clicked_column).expect("a column")),
            build_session_path(&folder_path.join(file_name), location, &link_text),
            "{clicked_text} in {printed_text}"
        );
    }
}

/// The session folder names no file with a `\` in its path. The file that a wrong
/// reading of the text names exists too, and is not the answer.
#[cfg(unix)]
#[test]
fn a_file_with_a_backslash_in_its_path_is_no_link() {
    let project_folder = build_project_folder();
    let folder_path = project_folder.path();
    for folder_name in ["my\\ folder", "folder"] {
        std::fs::create_dir(folder_path.join(folder_name)).expect("the folder");
        std::fs::write(folder_path.join(folder_name).join("report.pdf"), "").expect("the report");
    }
    for file_name in ["old\\ report.pdf", "report.pdf"] {
        std::fs::write(folder_path.join(file_name), "").expect("the file");
    }
    for printed_text in ["'my\\ folder/report.pdf'", "old\\\\\\ report.pdf"] {
        let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
        pane_link_test.report_working_directory("", folder_path);
        pane_link_test.print(printed_text);
        let clicked_column = printed_text.find("report").expect("the text is printed");
        assert_eq!(
            pane_link_test.find_link_at(0, u16::try_from(clicked_column).expect("a column")),
            PaneLink::NoLink,
            "{printed_text}"
        );
    }
}

#[test]
fn a_loopback_url_from_another_machine_names_no_file_of_this_one() {
    let project_folder = build_project_folder();
    let source_path = project_folder.path().join("src").join("main.rs");
    let source_url_path = format_url_path(&source_path);
    let own_hostname =
        koshi_pty::working_directory::get_local_hostname().expect("this machine's hostname");
    for (url_host, pane_host, is_file) in [
        ("", "", true),
        ("localhost", "", true),
        ("127.0.0.1", "", true),
        ("[::1]", "localhost", true),
        (own_hostname.as_str(), "other-host.example", true),
        ("", "other-host.example", false),
        ("localhost", "other-host.example", false),
        ("LOCALHOST", "other-host.example", false),
        ("127.0.0.1", "other-host.example", false),
        ("[::1]", "other-host.example", false),
        ("other-host.example", "other-host.example", false),
        ("other-host.example", "", false),
    ] {
        let uri = format!("file://{url_host}{source_url_path}");
        let mut pane_link_test = PaneLinkTest::with_whole_machine_grant(true);
        pane_link_test.report_working_directory(pane_host, project_folder.path());
        pane_link_test.print(&format!("\x1b]8;;{uri}\x1b\\link\x1b]8;;\x1b\\"));
        let expected_link = if is_file {
            build_session_path(&source_path, None, &uri)
        } else {
            PaneLink::Uri { uri: uri.clone() }
        };
        assert_eq!(
            pane_link_test.find_link_at(0, 0),
            expected_link,
            "{uri} from {pane_host:?}"
        );
    }
}

#[cfg(windows)]
#[test]
fn a_network_path_names_no_session_file() {
    let network_path = PathBuf::from("\\\\server\\share\\a.txt");
    assert!(network_path.is_absolute());
    assert_eq!(find_real_path(&network_path), None);
}

/// Request a viewer open of `https://example.com` and then a clipboard read,
/// each from its own connection: `5` and `6`. Gives the two answer receivers
/// after the terminal took both requests.
fn request_open_and_clipboard_read(
    runtime: &mut Server,
    pane_id: PaneId,
    delivery_receiver: &DeliveryReceiver,
) -> (Receiver<IpcResult>, Receiver<IpcResult>) {
    let (open_response_sender, open_response_receiver) = mpsc::channel();
    runtime.open_on_viewer_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        vec![target_url("https://example.com")],
        ViewerOpenOptions::default(),
        ViewerRequestCaller {
            connection_number: 5,
            response_sender: open_response_sender,
        },
    );
    let (read_response_sender, read_response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        ClipboardTargets::from_target_bytes(b"c"),
        false,
        ViewerRequestCaller {
            connection_number: 6,
            response_sender: read_response_sender,
        },
    );
    for _ in 0..2 {
        let _ = expect_delivery(delivery_receiver);
    }
    (open_response_receiver, read_response_receiver)
}

#[test]
fn a_caller_that_leaves_withdraws_only_its_own_request() {
    let (mut runtime, client_id, pane_id, delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let _response_receivers =
        request_open_and_clipboard_read(&mut runtime, pane_id, &delivery_receiver);
    let open_request = ViewerRequest::OpenOnViewer {
        open_on_viewer_request_id: 0,
    };
    let clipboard_read = ViewerRequest::ClipboardRead {
        clipboard_read_request_id: 0,
    };
    assert_eq!(
        runtime.list_client_waiting_viewer_requests(client_id),
        [open_request, clipboard_read]
    );
    assert_eq!(
        runtime.list_client_waiting_viewer_requests(ClientId::new()),
        []
    );

    runtime.withdraw_viewer_requests_of_connection(7);
    assert!(delivery_receiver.try_recv().is_err());

    for (connection_number, withdrawn_request, waiting_requests) in [
        (5, open_request, vec![clipboard_read]),
        (6, clipboard_read, Vec::new()),
    ] {
        runtime.withdraw_viewer_requests_of_connection(connection_number);
        assert_eq!(
            expect_delivery(&delivery_receiver),
            Delivery::ViewerRequestWithdrawn {
                viewer_request: withdrawn_request
            }
        );
        assert_eq!(
            runtime.list_client_waiting_viewer_requests(client_id),
            waiting_requests
        );
    }
    assert_eq!(runtime.find_earliest_clipboard_read_deadline(), None);
}

#[test]
fn a_pane_that_closes_withdraws_the_clipboard_read_of_its_output() {
    let (mut runtime, client_id, pane_id, delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    assert_eq!(
        runtime.read_clipboard_from_pane_output(pane_id, ClipboardTargets::from_target_bytes(b"c")),
        None
    );
    let _ = expect_delivery(&delivery_receiver);

    runtime.withdraw_clipboard_reads_of_pane(PaneId::new());
    assert!(delivery_receiver.try_recv().is_err());
    let session_id = runtime
        .get_session_for_pane(pane_id)
        .expect("the pane belongs to a session")
        .session_id;
    runtime.release_pane_bookkeeping(session_id, pane_id);

    assert_eq!(
        expect_delivery(&delivery_receiver),
        Delivery::ViewerRequestWithdrawn {
            viewer_request: ViewerRequest::ClipboardRead {
                clipboard_read_request_id: 0,
            }
        }
    );
    assert_eq!(runtime.list_client_waiting_viewer_requests(client_id), []);
}

#[test]
fn clipboard_read_deadline_answers_timed_out_when_overdue() {
    let (mut runtime, client_id, pane_id, delivery_receiver) =
        build_remote_viewer_runtime(true, true);
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        ClientOrigin::Local { is_same_user: true },
        pane_id,
        None,
        ClipboardTargets::from_target_bytes(b"c"),
        false,
        build_test_caller(response_sender),
    );
    let deadline = runtime
        .find_earliest_clipboard_read_deadline()
        .expect("a waiting clipboard read has a deadline");
    assert!(deadline.saturating_duration_since(Instant::now()) > Duration::from_secs(85));
    let _ = expect_delivery(&delivery_receiver);
    runtime.answer_overdue_clipboard_reads(deadline - Duration::from_millis(1));
    assert!(response_receiver.try_recv().is_err());
    assert!(delivery_receiver.try_recv().is_err());
    runtime.answer_overdue_clipboard_reads(deadline);
    assert_eq!(
        expect_delivery(&delivery_receiver),
        Delivery::ViewerRequestWithdrawn {
            viewer_request: ViewerRequest::ClipboardRead {
                clipboard_read_request_id: 0,
            }
        }
    );
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ClipboardRead(ClipboardReadOutcome::Refused {
            refusal: ClipboardReadRefusal::TimedOut,
        })
    );
    runtime.answer_clipboard_read(
        client_id,
        0,
        ClipboardReadOutcome::Text {
            clipboard_text: "late".to_owned(),
        },
    );
    assert_eq!(runtime.find_earliest_clipboard_read_deadline(), None);
}

#[test]
fn viewer_requests_from_another_local_user_are_refused() {
    let (mut runtime, _fake_pty_backend, _runtime_event_sender) = build_runtime_with_fake();
    let session_id = SessionId::new();
    create_session_with_attached_client(
        &mut runtime,
        session_id,
        koshi_core::geometry::Size {
            column_count: 80,
            row_count: 24,
        },
        SystemTime::UNIX_EPOCH,
    )
    .expect("bootstrap the session");
    let pane_id = runtime.session_by_id[&session_id]
        .panes
        .list_pane_records()
        .next()
        .expect("the session holds a pane")
        .get_pane_id();
    let other_local_user = ClientOrigin::Local {
        is_same_user: false,
    };
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.open_on_viewer_on_receiving_client(
        other_local_user,
        pane_id,
        None,
        vec![target_url("https://example.com")],
        ViewerOpenOptions::default(),
        build_test_caller(response_sender),
    );
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ViewerOpenResult(ViewerOpenOutcome::Refused {
            failed_target: target_url("https://example.com"),
            refusal: ViewerOpenRefusal::Denied,
        })
    );
    let (response_sender, response_receiver) = mpsc::channel();
    runtime.read_clipboard_on_receiving_client(
        other_local_user,
        pane_id,
        None,
        ClipboardTargets::from_target_bytes(b"c"),
        false,
        build_test_caller(response_sender),
    );
    assert_eq!(
        expect_result(&response_receiver),
        IpcResult::ClipboardRead(ClipboardReadOutcome::Refused {
            refusal: ClipboardReadRefusal::MissingAccess,
        })
    );
}
