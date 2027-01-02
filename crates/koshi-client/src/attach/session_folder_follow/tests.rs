//! Tests of the session folder follow: what each change of the folder posts,
//! what each answer sends and shows, and when the follow thread opens the
//! folder, follows it and ends. The router is a stand-in on a real socket in
//! a temporary runtime directory.

use std::sync::mpsc::{Receiver, SyncSender};
use std::time::Duration;

use koshi_core::action::ClientActionKind;
use koshi_core::notification::NotificationSubject;
use koshi_ipc::endpoint::EndpointFile;
use koshi_ipc::file_service::WrittenRange;
use koshi_ipc::protocol::{ConnectionToken, IpcErrorCode, IpcErrorPayload, ProcessImageId};
use koshi_ipc::router::{
    compute_router_socket_address, RouterRequest, RouterResponse, ROUTER_PROTOCOL_VERSION,
};
use koshi_ipc::session_folder::WaitingEditsChange;
use koshi_ipc::transport::Listener;
use koshi_test_support::fixtures::{
    build_test_runtime_directory, close_connection_after_peer_hangs_up,
};
use tempfile::TempDir;

use super::*;
use crate::attach::build_incoming_channel;
use crate::attach::tests::{
    build_local_home, build_saved_remote_home, build_test_uplink, TestRemoteHome,
};
use crate::tests::build_test_client;

/// The longest a test waits for a report or a request.
const REPORT_WAIT_LIMIT: Duration = Duration::from_secs(60);

/// The client origin of a client whose secret opens the whole machine.
const WHOLE_MACHINE_ORIGIN: ClientOrigin = ClientOrigin::Remote {
    has_whole_machine_grant: true,
};

/// The home of the saved server `desk`, whose certificate fingerprint is `ab`
/// 32 times.
fn build_desk_home() -> TestRemoteHome {
    build_saved_remote_home(Some("desk"), &["desk.invalid:7654"], "ab")
}

/// The handle of the saved server of `remote_home`.
fn clone_server_handle(remote_home: &TestRemoteHome) -> SavedServerHandle {
    match &remote_home.home {
        Home::Remote {
            saved_server_handle,
        } => saved_server_handle.clone(),
        Home::Local { .. } => panic!("the home is a server"),
    }
}

/// A follow of `desk` with no thread, and a client that shows it.
struct TestFollow {
    client: Client,
    uplink: Uplink,
    incoming_receiver: Receiver<Incoming>,
    runtime_directory: TempDir,
    _remote_home: TestRemoteHome,
}

impl TestFollow {
    fn build() -> Self {
        let remote_home = build_desk_home();
        let runtime_directory = build_test_runtime_directory();
        let (incoming_sender, incoming_receiver) = build_incoming_channel();
        let mut uplink = build_test_uplink(mpsc::channel().0);
        uplink.session_folder_follow = Some(SessionFolderFollow::without_thread(
            clone_server_handle(&remote_home),
            runtime_directory.path().to_path_buf(),
            incoming_sender,
        ));
        TestFollow {
            client: build_test_client(),
            uplink,
            incoming_receiver,
            runtime_directory,
            _remote_home: remote_home,
        }
    }

    /// Ask about each saved file on a card of its own, as after the answer
    /// `Look at each`.
    fn look_at_each(&mut self) {
        self.uplink
            .session_folder_follow
            .as_mut()
            .expect("the follow stands")
            .is_looking_at_each = true;
    }

    /// Hand `session_folder_change` to the attach loop's side.
    fn take_change(&mut self, session_folder_change: SessionFolderChange) {
        self.uplink.handle_session_folder_report(
            &mut self.client,
            SessionFolderReport::FolderChanged {
                server_reference: "desk".to_string(),
                session_folder_change,
            },
        );
    }

    /// Take a change whose only waiting edit is in `edit_state`.
    fn take_waiting_edit(&mut self, edit_state: WaitingEditState) {
        self.take_change(build_test_change(vec![build_test_edit(7, edit_state)]));
    }

    /// Answer the newest card with `y` when `is_accepting` and `n` otherwise,
    /// and send the answer.
    fn answer_newest_question(&mut self, is_accepting: bool) {
        self.client
            .notification_history
            .open_notification_center(true);
        let mouse_frame = crate::notification_center::tests::paint_center_frame(&mut self.client);
        self.client.apply_client_action(
            if is_accepting {
                ClientActionKind::AcceptSelectedQuestion
            } else {
                ClientActionKind::DenySelectedQuestion
            },
            Some(&mouse_frame),
        );
        self.uplink.apply_waiting_edit_answers(&mut self.client);
    }

    /// Take the report of the answer thread, and show it.
    fn take_ended_answer(&mut self) {
        let session_folder_report = receive_report(&self.incoming_receiver);
        self.uplink
            .handle_session_folder_report(&mut self.client, session_folder_report);
    }
}

/// The next report of `incoming_receiver`.
fn receive_report(incoming_receiver: &Receiver<Incoming>) -> SessionFolderReport {
    match incoming_receiver.recv_timeout(REPORT_WAIT_LIMIT) {
        Ok(Incoming::SessionFolder(session_folder_report)) => *session_folder_report,
        Ok(_) => panic!("the loop got something else than a session folder report"),
        Err(receive_error) => panic!("no session folder report arrived: {receive_error}"),
    }
}

/// A waiting edit of `docs/report.pdf`.
fn build_test_edit(entry_number: u64, edit_state: WaitingEditState) -> WaitingEdit {
    WaitingEdit {
        entry_number,
        path_names: vec!["docs".to_string(), "report.pdf".to_string()],
        edit_revision: 1,
        edit_state,
    }
}

/// The state of a mounted folder of a reachable server with `waiting_edits`.
fn build_test_change(waiting_edits: Vec<WaitingEdit>) -> SessionFolderChange {
    SessionFolderChange {
        mount_path: Some(PathBuf::from("/home/user/koshi/desk")),
        waiting_edits_change: WaitingEditsChange::Every { waiting_edits },
        is_server_reachable: true,
        folder_event: None,
    }
}

/// The state of an edit whose file changed on the server.
fn build_changed_state() -> WaitingEditState {
    WaitingEditState::ChangedOnServer {
        copy_file_name: "report (laptop).pdf".to_string(),
    }
}

/// The severity and the text of each entry `client` holds, oldest first.
fn list_posted_entries(client: &Client) -> Vec<(NotificationSeverity, String)> {
    client
        .get_notification_history()
        .list_merged_entries()
        .map(|merged_entry| (merged_entry.severity, merged_entry.text.clone()))
        .collect()
}

/// The entry number and the question of each entry of `client` about a waiting
/// edit, oldest first.
fn list_waiting_questions(client: &Client) -> Vec<(u64, WaitingEditQuestion)> {
    client
        .get_notification_history()
        .list_merged_entries()
        .filter_map(|merged_entry| match &merged_entry.subject {
            Some(NotificationSubject::WaitingEdit {
                entry_number,
                waiting_edit_question,
            }) => Some((*entry_number, waiting_edit_question.clone())),
            _ => None,
        })
        .collect()
}

/// What the stand-in router does with one connection after the Hello.
struct RouterScript {
    /// The answers to the request behind the Hello, in order.
    answer_results: Vec<RouterResult>,
    /// Whether the router hangs up after them. Otherwise it waits until the
    /// caller hangs up.
    should_hang_up: bool,
}

/// Write the endpoint file of the router of `runtime_directory` with a new
/// token.
fn advertise_test_router(runtime_directory: &Path) {
    EndpointFile {
        socket_address: compute_router_socket_address(runtime_directory),
        connection_token: ConnectionToken::generate(),
        process_id: std::process::id(),
    }
    .write_to_path(&resolve_router_endpoint_path(runtime_directory))
    .expect("the endpoint file is written");
}

/// Serve one connection per entry of `router_scripts`, in order. The receiver
/// gives the request behind the Hello of each connection. The listener is
/// bound and advertised before this returns.
fn spawn_test_router(
    runtime_directory: &Path,
    router_scripts: Vec<RouterScript>,
) -> Receiver<RouterRequestKind> {
    let router_listener = Listener::bind(&compute_router_socket_address(runtime_directory))
        .expect("the stand-in router binds");
    advertise_test_router(runtime_directory);
    let (request_sender, request_receiver) = mpsc::channel();
    thread::spawn(move || {
        for router_script in router_scripts {
            let mut router_connection = router_listener.accept().expect("a caller connects");
            let hello_request: RouterRequest = router_connection.recv().expect("the hello arrives");
            router_connection
                .send(&RouterResponse {
                    request_id: Some(hello_request.request_id),
                    answer_result: RouterResult::Hello {
                        protocol_version: ROUTER_PROTOCOL_VERSION,
                        build_version: "9.9.9".to_string(),
                        process_image_id: Some(ProcessImageId::get_own()),
                    },
                })
                .expect("the hello answer goes out");
            let router_request: RouterRequest =
                router_connection.recv().expect("the request arrives");
            let _ = request_sender.send(router_request.request_kind);
            for answer_result in router_script.answer_results {
                router_connection
                    .send(&RouterResponse {
                        request_id: Some(router_request.request_id),
                        answer_result,
                    })
                    .expect("the answer goes out");
            }
            if !router_script.should_hang_up {
                close_connection_after_peer_hangs_up(router_connection);
            }
        }
    });
    request_receiver
}

/// A router refusal with `refusal_text`.
fn build_refusal(refusal_text: &str) -> RouterResult {
    RouterResult::Error(IpcErrorPayload {
        code: IpcErrorCode::RequestFailed,
        message: refusal_text.to_string(),
    })
}

/// The follow request about `desk`.
fn build_desk_follow_request() -> RouterRequestKind {
    RouterRequestKind::FollowSessionFolder {
        server_reference: "desk".to_string(),
    }
}

#[test]
fn each_state_of_a_waiting_edit_posts_its_own_question() {
    for (edit_state, expected_question, expected_text) in [
        (
            WaitingEditState::NeedsChoice,
            WaitingEditQuestion::SendEdit,
            "report.pdf has an edit that desk does not have. Send it, discard it, or show it first.",
        ),
        (
            WaitingEditState::DeletionNeedsChoice,
            WaitingEditQuestion::SendDeletion,
            "report.pdf is deleted on this machine, and desk still has it. Keep the file, or send the deletion.",
        ),
        (
            build_changed_state(),
            WaitingEditQuestion::ReplaceChangedFile {
                server_reference: "desk".to_string(),
                copy_file_name: "report (laptop).pdf".to_string(),
            },
            "desk's report.pdf changed since you opened it. Yours can be saved as report (laptop).pdf, or replace it.",
        ),
        (
            WaitingEditState::GoneFromServer,
            WaitingEditQuestion::RestoreDeletedFile,
            "desk's report.pdf is gone. Yours can create it again, or be kept on this machine.",
        ),
        (
            WaitingEditState::Refused {
                reason_text: "no space left on device".to_string(),
                can_send_again: true,
            },
            WaitingEditQuestion::SendEdit,
            "desk could not save report.pdf: no space left on device. Your edit waits in the session folder's outbox. Send it again, discard it, or show it first.",
        ),
        (
            WaitingEditState::Refused {
                reason_text: "the path is a folder".to_string(),
                can_send_again: false,
            },
            WaitingEditQuestion::KeepRefusedEdit,
            "desk could not save report.pdf: the path is a folder. Your edit waits in the session folder's outbox. Keep it on this machine, discard it, or show it first.",
        ),
        (
            WaitingEditState::Unreadable {
                reason_text: "its record is damaged".to_string(),
            },
            WaitingEditQuestion::KeepUnreadableEdit,
            "The edit of report.pdf that waits for desk does not read: its record is damaged. Keep it in the session folder's outbox, or discard it.",
        ),
    ] {
        let mut test_follow = TestFollow::build();
        test_follow.take_waiting_edit(edit_state);
        assert_eq!(
            list_waiting_questions(&test_follow.client),
            vec![(7, expected_question)]
        );
        assert_eq!(
            list_posted_entries(&test_follow.client),
            vec![(NotificationSeverity::Info, expected_text.to_string())]
        );
    }
}

#[test]
fn an_edit_with_no_path_that_reads_is_named_a_file() {
    let mut test_follow = TestFollow::build();
    test_follow.take_change(build_test_change(vec![WaitingEdit {
        path_names: Vec::new(),
        ..build_test_edit(
            7,
            WaitingEditState::Unreadable {
                reason_text: "its record is damaged".to_string(),
            },
        )
    }]));
    assert_eq!(
        list_posted_entries(&test_follow.client),
        vec![(
            NotificationSeverity::Info,
            "The edit of a file that waits for desk does not read: its record is damaged. Keep it in the session folder's outbox, or discard it."
                .to_string()
        )]
    );
}

#[test]
fn the_answers_of_a_question_carry_no_control_character_of_a_file_name() {
    let mut test_follow = TestFollow::build();
    test_follow.take_waiting_edit(WaitingEditState::ChangedOnServer {
        copy_file_name: "a\u{1b}[2J\u{202e} (laptop).pdf".to_string(),
    });
    let clean_file_name = sanitize_reported_text("a\u{1b}[2J\u{202e} (laptop).pdf");
    assert!(!clean_file_name.contains(['\u{1b}', '\u{202e}']));
    assert_eq!(
        list_waiting_questions(&test_follow.client),
        vec![(
            7,
            WaitingEditQuestion::ReplaceChangedFile {
                server_reference: "desk".to_string(),
                copy_file_name: clean_file_name,
            }
        )]
    );
}

#[test]
fn a_repeated_state_asks_once_a_changed_state_asks_anew_and_a_settled_edit_takes_its_question_away()
{
    let mut test_follow = TestFollow::build();
    test_follow.take_waiting_edit(WaitingEditState::NeedsChoice);
    test_follow.take_waiting_edit(WaitingEditState::NeedsChoice);
    assert_eq!(
        list_waiting_questions(&test_follow.client),
        vec![(7, WaitingEditQuestion::SendEdit)]
    );

    test_follow.take_waiting_edit(WaitingEditState::GoneFromServer);
    assert_eq!(
        list_waiting_questions(&test_follow.client),
        vec![(7, WaitingEditQuestion::RestoreDeletedFile)]
    );

    test_follow.take_waiting_edit(WaitingEditState::WaitingToSend);
    assert_eq!(list_waiting_questions(&test_follow.client), Vec::new());

    test_follow.take_waiting_edit(WaitingEditState::GoneFromServer);
    assert_eq!(
        list_waiting_questions(&test_follow.client),
        vec![(7, WaitingEditQuestion::RestoreDeletedFile)]
    );

    test_follow.take_change(build_test_change(Vec::new()));
    assert_eq!(list_posted_entries(&test_follow.client), Vec::new());
}

/// The change that says `waiting_edit` is new or different.
fn build_edit_change(waiting_edit: WaitingEdit) -> SessionFolderChange {
    SessionFolderChange {
        waiting_edits_change: WaitingEditsChange::Changed {
            waiting_edits: vec![waiting_edit],
        },
        ..build_test_change(Vec::new())
    }
}

#[test]
fn an_edit_saved_again_asks_anew_and_its_answer_names_the_new_revision() {
    let mut test_follow = TestFollow::build();
    let request_receiver = spawn_test_router(
        test_follow.runtime_directory.path(),
        vec![RouterScript {
            answer_results: vec![RouterResult::WaitingEditAnswered(
                WaitingEditOutcome::Applied,
            )],
            should_hang_up: false,
        }],
    );
    test_follow.take_waiting_edit(WaitingEditState::NeedsChoice);
    test_follow.client.remove_waiting_edit_notification(7);

    test_follow.take_change(build_edit_change(WaitingEdit {
        edit_revision: 2,
        ..build_test_edit(7, WaitingEditState::NeedsChoice)
    }));
    assert_eq!(
        list_waiting_questions(&test_follow.client),
        vec![(7, WaitingEditQuestion::SendEdit)]
    );

    test_follow.answer_newest_question(true);
    assert_eq!(
        request_receiver.recv_timeout(REPORT_WAIT_LIMIT),
        Ok(RouterRequestKind::AnswerWaitingEdit {
            server_reference: "desk".to_string(),
            entry_number: 7,
            path_names: vec!["docs".to_string(), "report.pdf".to_string()],
            edit_revision: 2,
            waiting_edit_answer: WaitingEditAnswer::Send,
        })
    );
}

#[test]
fn an_answer_given_before_a_newer_save_arrives_names_the_revision_the_person_saw() {
    let mut test_follow = TestFollow::build();
    let request_receiver = spawn_test_router(
        test_follow.runtime_directory.path(),
        vec![RouterScript {
            answer_results: vec![RouterResult::WaitingEditAnswered(
                WaitingEditOutcome::Applied,
            )],
            should_hang_up: false,
        }],
    );
    test_follow.take_waiting_edit(WaitingEditState::NeedsChoice);
    test_follow
        .client
        .notification_history
        .open_notification_center(true);
    let mouse_frame =
        crate::notification_center::tests::paint_center_frame(&mut test_follow.client);
    test_follow
        .client
        .apply_client_action(ClientActionKind::DenySelectedQuestion, Some(&mouse_frame));

    test_follow.take_change(build_edit_change(WaitingEdit {
        edit_revision: 2,
        ..build_test_edit(7, WaitingEditState::NeedsChoice)
    }));

    assert_eq!(
        request_receiver.recv_timeout(REPORT_WAIT_LIMIT),
        Ok(RouterRequestKind::AnswerWaitingEdit {
            server_reference: "desk".to_string(),
            entry_number: 7,
            path_names: vec!["docs".to_string(), "report.pdf".to_string()],
            edit_revision: 1,
            waiting_edit_answer: WaitingEditAnswer::Show,
        })
    );
    assert_eq!(
        list_waiting_questions(&test_follow.client),
        vec![(7, WaitingEditQuestion::SendEdit)]
    );
}

#[test]
fn a_change_of_one_edit_and_the_end_of_one_edit_leave_every_other_question() {
    let mut test_follow = TestFollow::build();
    test_follow.take_change(build_test_change(vec![
        build_test_edit(7, WaitingEditState::NeedsChoice),
        build_test_edit(8, WaitingEditState::NeedsChoice),
    ]));
    test_follow.take_change(build_edit_change(build_test_edit(
        8,
        WaitingEditState::GoneFromServer,
    )));
    assert_eq!(
        list_waiting_questions(&test_follow.client),
        vec![
            (7, WaitingEditQuestion::SendEdit),
            (8, WaitingEditQuestion::RestoreDeletedFile),
        ]
    );
    test_follow.take_change(SessionFolderChange {
        waiting_edits_change: WaitingEditsChange::Removed { entry_number: 7 },
        ..build_test_change(Vec::new())
    });
    test_follow.take_change(SessionFolderChange {
        waiting_edits_change: WaitingEditsChange::Unchanged,
        ..build_test_change(Vec::new())
    });
    assert_eq!(
        list_waiting_questions(&test_follow.client),
        vec![(8, WaitingEditQuestion::RestoreDeletedFile)]
    );
}

#[test]
fn a_question_that_a_person_dismissed_does_not_come_back_with_the_same_state() {
    let mut test_follow = TestFollow::build();
    test_follow.take_waiting_edit(WaitingEditState::NeedsChoice);
    test_follow.client.remove_waiting_edit_notification(7);
    test_follow.take_waiting_edit(WaitingEditState::NeedsChoice);
    assert_eq!(list_waiting_questions(&test_follow.client), Vec::new());
}

#[test]
fn a_change_of_one_edit_leaves_the_question_about_another() {
    let mut test_follow = TestFollow::build();
    test_follow.take_change(build_test_change(vec![
        build_test_edit(7, WaitingEditState::NeedsChoice),
        build_test_edit(8, WaitingEditState::GoneFromServer),
    ]));
    test_follow.take_change(build_test_change(vec![build_test_edit(
        8,
        WaitingEditState::GoneFromServer,
    )]));
    assert_eq!(
        list_waiting_questions(&test_follow.client),
        vec![(8, WaitingEditQuestion::RestoreDeletedFile)]
    );
}

#[test]
fn a_lost_server_posts_one_notice_and_a_waiting_edit_takes_its_place() {
    let mut test_follow = TestFollow::build();
    let unreachable_change = SessionFolderChange {
        is_server_reachable: false,
        ..build_test_change(Vec::new())
    };
    test_follow.take_change(unreachable_change.clone());
    test_follow.take_change(unreachable_change.clone());
    let unreachable_entry = (
        NotificationSeverity::Info,
        "desk is not reachable. The files you read before still open in `/home/user/koshi/desk`."
            .to_string(),
    );
    assert_eq!(
        list_posted_entries(&test_follow.client),
        vec![unreachable_entry.clone()]
    );

    let waiting_change = SessionFolderChange {
        waiting_edits_change: WaitingEditsChange::Every {
            waiting_edits: vec![build_test_edit(7, WaitingEditState::WaitingToSend)],
        },
        ..unreachable_change
    };
    test_follow.take_change(waiting_change.clone());
    test_follow.take_change(waiting_change);
    assert_eq!(
        list_posted_entries(&test_follow.client),
        vec![(
            NotificationSeverity::Info,
            "An edit of report.pdf waits for desk.".to_string()
        )]
    );
}

#[test]
fn edits_that_wait_and_then_reach_the_server_show_in_one_entry() {
    let mut test_follow = TestFollow::build();
    let read_only_entry_text = |test_follow: &TestFollow| {
        let posted_entries = list_posted_entries(&test_follow.client);
        assert_eq!(posted_entries.len(), 1, "{posted_entries:?}");
        assert_eq!(
            test_follow
                .client
                .get_notification_history()
                .list_merged_entries()
                .map(|merged_entry| merged_entry.repeat_count)
                .collect::<Vec<u32>>(),
            [1]
        );
        assert_eq!(
            test_follow
                .client
                .get_notification_history()
                .get_unread_entry_count(),
            1
        );
        posted_entries[0].1.clone()
    };
    for (waiting_edits, expected_text) in [
        (
            vec![build_test_edit(7, WaitingEditState::WaitingToSend)],
            "An edit of report.pdf waits for desk.",
        ),
        (
            (7..=9)
                .map(|entry_number| build_test_edit(entry_number, WaitingEditState::WaitingToSend))
                .collect(),
            "3 edits wait for desk.",
        ),
    ] {
        test_follow.take_change(SessionFolderChange {
            is_server_reachable: false,
            ..build_test_change(waiting_edits)
        });
        assert_eq!(read_only_entry_text(&test_follow), expected_text);
    }

    for (file_name, expected_text) in [
        ("a.txt", "a.txt → desk · saved."),
        ("a.txt", "a.txt → desk · saved."),
        ("b.txt", "2 files → desk · saved."),
        ("a.txt", "2 files → desk · saved."),
        ("c.txt", "3 files → desk · saved."),
    ] {
        test_follow.take_change(SessionFolderChange {
            folder_event: Some(SessionFolderEvent::EditSaved {
                path_names: vec!["docs".to_string(), file_name.to_string()],
            }),
            ..build_test_change(Vec::new())
        });
        assert_eq!(read_only_entry_text(&test_follow), expected_text);
    }
}

#[test]
fn only_the_first_waiting_edit_and_the_first_save_of_a_burst_raise_a_toast() {
    let build_waiting_change = |last_entry_number: u64| SessionFolderChange {
        is_server_reachable: false,
        ..build_test_change(
            (7..=last_entry_number)
                .map(|entry_number| build_test_edit(entry_number, WaitingEditState::WaitingToSend))
                .collect(),
        )
    };
    let build_save_change = |file_name: &str| SessionFolderChange {
        folder_event: Some(SessionFolderEvent::EditSaved {
            path_names: vec!["docs".to_string(), file_name.to_string()],
        }),
        ..build_test_change(Vec::new())
    };
    for (first_change, later_change) in [
        (build_waiting_change(7), build_waiting_change(8)),
        (build_save_change("a.txt"), build_save_change("b.txt")),
    ] {
        let mut test_follow = TestFollow::build();
        test_follow.take_change(first_change);
        let first_toast_number = test_follow
            .client
            .get_notification_history()
            .find_shown_toast_number()
            .expect("the first change raises a toast");
        test_follow
            .client
            .notification_history
            .request_toast_withdraw(first_toast_number);

        test_follow.take_change(later_change);
        assert_eq!(
            test_follow
                .client
                .get_notification_history()
                .find_shown_toast_number(),
            Some(first_toast_number),
            "the toast that slides out does not come back"
        );
    }
}

#[test]
fn a_save_more_than_ten_seconds_after_the_last_one_starts_a_new_burst() {
    let mut save_burst = SaveBurst::default();
    let first_saved_at = Instant::now();
    let build_path = |file_name: &str| vec!["docs".to_string(), file_name.to_string()];

    assert!(save_burst.note_save(&build_path("a.txt"), first_saved_at));
    let second_saved_at = first_saved_at + SAVE_BURST_GAP_DURATION;
    assert!(!save_burst.note_save(&build_path("b.txt"), second_saved_at));
    assert_eq!(
        save_burst.format_text(&build_path("b.txt"), "desk"),
        "2 files → desk · saved."
    );

    let late_saved_at = second_saved_at + SAVE_BURST_GAP_DURATION + Duration::from_millis(1);
    assert!(save_burst.note_save(&build_path("c.txt"), late_saved_at));
    assert_eq!(
        save_burst.format_text(&build_path("c.txt"), "desk"),
        "c.txt → desk · saved."
    );
}

#[test]
fn a_burst_counts_a_thousand_files_at_most() {
    let mut save_burst = SaveBurst::default();
    let saved_at = Instant::now();
    for file_number in 1..=1001 {
        save_burst.note_save(&[format!("{file_number}.txt")], saved_at);
        let expected_text = match file_number {
            999 => "999 files → desk · saved.",
            1000 | 1001 => "1000+ files → desk · saved.",
            _ => continue,
        };
        assert_eq!(
            save_burst.format_text(&[format!("{file_number}.txt")], "desk"),
            expected_text
        );
    }
    assert_eq!(save_burst.saved_paths.len(), 1000);
}

#[test]
fn an_edit_on_its_way_to_a_reachable_server_posts_nothing() {
    let mut test_follow = TestFollow::build();
    test_follow.take_waiting_edit(WaitingEditState::WaitingToSend);
    assert_eq!(list_posted_entries(&test_follow.client), Vec::new());
}

#[test]
fn a_saved_edit_and_an_ended_grant_post_what_happened() {
    for (folder_event, expected_entry) in [
        (
            SessionFolderEvent::EditSaved {
                path_names: vec!["docs".to_string(), "report.pdf".to_string()],
            },
            (NotificationSeverity::Info, "report.pdf → desk · saved."),
        ),
        (
            SessionFolderEvent::DeletionRefused {
                path_names: vec!["docs".to_string(), "report.pdf".to_string()],
                reason_text: "it changed there".to_string(),
            },
            (
                NotificationSeverity::Warning,
                "desk kept report.pdf, which you deleted: it changed there.",
            ),
        ),
        (
            SessionFolderEvent::NamesHidden {
                hidden_names: HiddenNames {
                    folder_path: "/home/user/proj".to_string(),
                    hidden_name_count: 1,
                    first_hidden_names: vec!["a\\b".to_string()],
                },
            },
            (
                NotificationSeverity::Warning,
                "desk's /home/user/proj holds 1 name that this machine cannot show: a\\b.",
            ),
        ),
        (
            SessionFolderEvent::NamesHidden {
                hidden_names: HiddenNames {
                    folder_path: "/home/user/proj".to_string(),
                    hidden_name_count: 5,
                    first_hidden_names: ["a\\b", "c\\d", "e\\f"].map(str::to_string).to_vec(),
                },
            },
            (
                NotificationSeverity::Warning,
                "desk's /home/user/proj holds 5 names that this machine cannot show: a\\b, c\\d, e\\f and 2 more.",
            ),
        ),
        (
            SessionFolderEvent::GrantEnded {
                waiting_edit_count: 0,
            },
            (
                NotificationSeverity::Warning,
                "desk no longer accepts this terminal. Its files no longer show here.",
            ),
        ),
        (
            SessionFolderEvent::GrantEnded {
                waiting_edit_count: 1,
            },
            (
                NotificationSeverity::Warning,
                "desk no longer accepts this terminal. Your edit waits in the session folder's outbox. To save a copy, run `koshi folder desk --keep <folder>`.",
            ),
        ),
        (
            SessionFolderEvent::GrantEnded {
                waiting_edit_count: 3,
            },
            (
                NotificationSeverity::Warning,
                "desk no longer accepts this terminal. Your 3 edits wait in the session folder's outbox. To save copies, run `koshi folder desk --keep <folder>`.",
            ),
        ),
    ] {
        let mut test_follow = TestFollow::build();
        test_follow.take_change(SessionFolderChange {
            folder_event: Some(folder_event),
            ..build_test_change(Vec::new())
        });
        assert_eq!(
            list_posted_entries(&test_follow.client),
            vec![(expected_entry.0, expected_entry.1.to_string())]
        );
    }
}

#[test]
fn each_answer_reaches_the_router_with_the_edit_it_is_about() {
    for (edit_state, is_accepting, expected_answer) in [
        (WaitingEditState::NeedsChoice, true, WaitingEditAnswer::Send),
        (
            WaitingEditState::NeedsChoice,
            false,
            WaitingEditAnswer::Show,
        ),
        (
            WaitingEditState::DeletionNeedsChoice,
            true,
            WaitingEditAnswer::Discard,
        ),
        (
            WaitingEditState::DeletionNeedsChoice,
            false,
            WaitingEditAnswer::Discard,
        ),
        (build_changed_state(), true, WaitingEditAnswer::SaveCopy),
        (build_changed_state(), false, WaitingEditAnswer::SaveCopy),
        (
            WaitingEditState::GoneFromServer,
            true,
            WaitingEditAnswer::CreateAgain,
        ),
        (
            WaitingEditState::Refused {
                reason_text: "the edit is too large".to_string(),
                can_send_again: false,
            },
            false,
            WaitingEditAnswer::Show,
        ),
    ] {
        let mut test_follow = TestFollow::build();
        let request_receiver = spawn_test_router(
            test_follow.runtime_directory.path(),
            vec![RouterScript {
                answer_results: vec![RouterResult::WaitingEditAnswered(
                    WaitingEditOutcome::Applied,
                )],
                should_hang_up: false,
            }],
        );
        test_follow.take_waiting_edit(edit_state);
        test_follow.answer_newest_question(is_accepting);

        assert_eq!(
            request_receiver.recv_timeout(REPORT_WAIT_LIMIT),
            Ok(RouterRequestKind::AnswerWaitingEdit {
                server_reference: "desk".to_string(),
                entry_number: 7,
                path_names: vec!["docs".to_string(), "report.pdf".to_string()],
                edit_revision: 1,
                waiting_edit_answer: expected_answer,
            })
        );
        test_follow.take_ended_answer();
        assert_eq!(list_posted_entries(&test_follow.client), Vec::new());
    }
}

#[test]
fn an_edit_kept_on_this_machine_goes_to_the_download_folder_and_its_path_shows() {
    for (edit_state, is_accepting) in [
        (WaitingEditState::GoneFromServer, false),
        (
            WaitingEditState::Refused {
                reason_text: "the edit is too large".to_string(),
                can_send_again: false,
            },
            true,
        ),
    ] {
        let mut test_follow = TestFollow::build();
        test_follow
            .client
            .client_config
            .file_transfer
            .download_directory = Some(PathBuf::from("/home/user/received"));
        let request_receiver = spawn_test_router(
            test_follow.runtime_directory.path(),
            vec![RouterScript {
                answer_results: vec![RouterResult::WaitingEditAnswered(
                    WaitingEditOutcome::KeptOnViewer {
                        kept_path: PathBuf::from("/home/user/received/report.pdf"),
                    },
                )],
                should_hang_up: false,
            }],
        );
        test_follow.take_waiting_edit(edit_state);
        test_follow.answer_newest_question(is_accepting);

        assert_eq!(
            request_receiver.recv_timeout(REPORT_WAIT_LIMIT),
            Ok(RouterRequestKind::AnswerWaitingEdit {
                server_reference: "desk".to_string(),
                entry_number: 7,
                path_names: vec!["docs".to_string(), "report.pdf".to_string()],
                edit_revision: 1,
                waiting_edit_answer: WaitingEditAnswer::KeepOnViewer {
                    download_directory: PathBuf::from("/home/user/received"),
                },
            })
        );
        test_follow.take_ended_answer();
        assert_eq!(
            list_posted_entries(&test_follow.client),
            vec![(
                NotificationSeverity::Info,
                "report.pdf is kept at `/home/user/received/report.pdf`.".to_string()
            )]
        );
    }
}

#[test]
fn neither_key_sends_anything_about_an_unreadable_edit_or_asks_again() {
    for is_accepting in [true, false] {
        let mut test_follow = TestFollow::build();
        let unreadable_state = WaitingEditState::Unreadable {
            reason_text: "damaged".to_string(),
        };
        test_follow.take_waiting_edit(unreadable_state.clone());
        test_follow.answer_newest_question(is_accepting);
        test_follow.take_waiting_edit(unreadable_state);
        assert_eq!(list_posted_entries(&test_follow.client), Vec::new());
        assert!(test_follow.incoming_receiver.try_recv().is_err());
    }
}

#[test]
fn an_answer_to_an_edit_that_no_longer_waits_sends_nothing() {
    let mut test_follow = TestFollow::build();
    test_follow.take_waiting_edit(WaitingEditState::NeedsChoice);
    let session_folder_follow = test_follow
        .uplink
        .session_folder_follow
        .as_mut()
        .expect("the follow stands");
    session_folder_follow.waiting_edit_by_entry_number.clear();
    session_folder_follow.send_answer(&mut test_follow.client, 7, WaitingEditChoice::Send);
    assert!(test_follow
        .incoming_receiver
        .recv_timeout(Duration::from_millis(200))
        .is_err());
}

#[test]
fn shown_details_and_a_failed_answer_bring_the_question_back() {
    for (router_answer, expected_entry) in [
        (
            RouterResult::WaitingEditAnswered(WaitingEditOutcome::Shown(ShownEdit {
                path_names: vec!["docs".to_string(), "report.pdf".to_string()],
                file_length_bytes: 4,
                first_written_ranges: vec![WrittenRange {
                    start_offset_byte_count: 2,
                    byte_count: 1,
                }],
                written_range_count: 1,
            })),
            (
                NotificationSeverity::Info,
                "docs/report.pdf: 4 B with your edit. Changed: 1 B from byte 2",
            ),
        ),
        (
            build_refusal("desk is not reachable"),
            (
                NotificationSeverity::Warning,
                "report.pdf: desk is not reachable",
            ),
        ),
        (
            RouterResult::Restarting,
            (
                NotificationSeverity::Warning,
                "report.pdf: IPC unavailable: the router answered with an unexpected Restarting reply",
            ),
        ),
    ] {
        let mut test_follow = TestFollow::build();
        let _request_receiver = spawn_test_router(
            test_follow.runtime_directory.path(),
            vec![RouterScript {
                answer_results: vec![router_answer],
                should_hang_up: false,
            }],
        );
        test_follow.take_waiting_edit(WaitingEditState::NeedsChoice);
        test_follow.answer_newest_question(false);
        assert_eq!(list_waiting_questions(&test_follow.client), Vec::new());
        test_follow.take_ended_answer();

        let posted_entries = list_posted_entries(&test_follow.client);
        assert_eq!(posted_entries.len(), 2, "{posted_entries:?}");
        assert_eq!(posted_entries[0].0, expected_entry.0);
        assert!(
            posted_entries[0].1.contains(expected_entry.1),
            "{posted_entries:?}"
        );
        assert_eq!(
            list_waiting_questions(&test_follow.client),
            vec![(7, WaitingEditQuestion::SendEdit)]
        );
    }
}

#[test]
fn a_failed_answer_asks_nothing_about_an_edit_that_settled_meanwhile() {
    let mut test_follow = TestFollow::build();
    test_follow.take_waiting_edit(WaitingEditState::NeedsChoice);
    test_follow.take_change(build_test_change(Vec::new()));
    test_follow.uplink.handle_session_folder_report(
        &mut test_follow.client,
        SessionFolderReport::AnswerEnded {
            waiting_edit: build_test_edit(7, WaitingEditState::NeedsChoice),
            answer_result: Err("another answer runs".to_string()),
        },
    );
    assert_eq!(
        list_posted_entries(&test_follow.client),
        vec![(
            NotificationSeverity::Warning,
            "report.pdf: another answer runs".to_string()
        )]
    );
}

#[test]
fn the_details_of_an_edit_name_its_length_and_its_first_changed_parts() {
    let build_shown_edit = |range_count: u64, written_range_count| ShownEdit {
        path_names: vec!["docs".to_string(), "report.pdf".to_string()],
        file_length_bytes: 2_400_000,
        first_written_ranges: (0..range_count)
            .map(|range_index| WrittenRange {
                start_offset_byte_count: range_index * 4096,
                byte_count: 512,
            })
            .collect(),
        written_range_count,
    };
    for (shown_edit, expected_text) in [
        (
            build_shown_edit(0, 0),
            "docs/report.pdf: 2.4 MB with your edit. Only the length changed.",
        ),
        (
            build_shown_edit(2, 2),
            "docs/report.pdf: 2.4 MB with your edit. Changed: 512 B from byte 0, 512 B from byte 4096.",
        ),
        (
            build_shown_edit(1, 2),
            "docs/report.pdf: 2.4 MB with your edit. Changed: 512 B from byte 0, and 1 more part.",
        ),
        (
            build_shown_edit(1, 4),
            "docs/report.pdf: 2.4 MB with your edit. Changed: 512 B from byte 0, and 3 more parts.",
        ),
    ] {
        assert_eq!(format_shown_edit_text(&shown_edit), expected_text);
    }
}

#[test]
fn only_a_whole_machine_attachment_to_a_server_follows_the_folder() {
    let (incoming_sender, _incoming_receiver) = build_incoming_channel();
    let remote_home = build_desk_home();
    for (home, client_origin) in [
        (&build_local_home(), WHOLE_MACHINE_ORIGIN),
        (
            &remote_home.home,
            ClientOrigin::Remote {
                has_whole_machine_grant: false,
            },
        ),
        (
            &remote_home.home,
            ClientOrigin::Local { is_same_user: true },
        ),
    ] {
        assert!(start_session_folder_follow(home, client_origin, &incoming_sender).is_none());
    }
}

/// Start the follow thread of `desk` on `runtime_directory`, with stored
/// edits looked up under `data_directory`.
fn start_test_follow(
    remote_home: &TestRemoteHome,
    runtime_directory: &Path,
    data_directory: Option<&Path>,
    incoming_sender: SyncSender<Incoming>,
) -> SessionFolderFollow {
    SessionFolderFollow::start(
        clone_server_handle(remote_home),
        runtime_directory.to_path_buf(),
        data_directory.map(Path::to_path_buf),
        incoming_sender,
    )
    .expect("the follow starts")
}

#[test]
fn a_follow_that_ends_starts_again_and_a_refused_one_waits_for_the_next_router() {
    let remote_home = build_desk_home();
    let runtime_directory = build_test_runtime_directory();
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let first_change = build_test_change(Vec::new());
    let second_change = build_test_change(vec![build_test_edit(7, WaitingEditState::NeedsChoice)]);
    let request_receiver = spawn_test_router(
        runtime_directory.path(),
        vec![
            RouterScript {
                answer_results: vec![RouterResult::SessionFolderChanged(Box::new(
                    first_change.clone(),
                ))],
                should_hang_up: true,
            },
            RouterScript {
                answer_results: vec![build_refusal("the router restarts")],
                should_hang_up: false,
            },
            RouterScript {
                answer_results: vec![RouterResult::SessionFolderChanged(Box::new(
                    second_change.clone(),
                ))],
                should_hang_up: false,
            },
        ],
    );
    let _session_folder_follow = start_test_follow(
        &remote_home,
        runtime_directory.path(),
        None,
        incoming_sender,
    );

    assert_eq!(
        receive_report(&incoming_receiver),
        SessionFolderReport::FolderChanged {
            server_reference: "desk".to_string(),
            session_folder_change: first_change,
        }
    );
    for _ in 0..2 {
        assert_eq!(
            request_receiver.recv_timeout(REPORT_WAIT_LIMIT),
            Ok(build_desk_follow_request())
        );
    }

    advertise_test_router(runtime_directory.path());

    assert_eq!(
        receive_report(&incoming_receiver),
        SessionFolderReport::FolderChanged {
            server_reference: "desk".to_string(),
            session_folder_change: second_change,
        }
    );
}

#[test]
fn endpoint_file_readings_leave_one_wake_up_until_the_follow_thread_is_gone() {
    let runtime_directory = build_test_runtime_directory();
    let (mut watched_endpoint_file, endpoint_change_receiver) =
        WatchedRouterEndpointFile::from_runtime_directory(runtime_directory.path());

    for _ in 0..2 {
        for _ in 0..3 {
            assert!(watched_endpoint_file.reload_config_files(Vec::new()));
        }
        assert_eq!(endpoint_change_receiver.try_iter().count(), 1);
    }

    drop(endpoint_change_receiver);
    assert!(!watched_endpoint_file.reload_config_files(Vec::new()));
}

#[test]
fn dropping_the_follow_closes_its_router_connection() {
    let remote_home = build_desk_home();
    let runtime_directory = build_test_runtime_directory();
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let router_listener = Listener::bind(&compute_router_socket_address(runtime_directory.path()))
        .expect("the stand-in router binds");
    advertise_test_router(runtime_directory.path());
    let router_thread = thread::spawn(move || {
        let mut router_connection = router_listener.accept().expect("a caller connects");
        let hello_request: RouterRequest = router_connection.recv().expect("the hello arrives");
        for (request_id, answer_result) in [
            (
                hello_request.request_id,
                RouterResult::Hello {
                    protocol_version: ROUTER_PROTOCOL_VERSION,
                    build_version: "9.9.9".to_string(),
                    process_image_id: Some(ProcessImageId::get_own()),
                },
            ),
            (
                2,
                RouterResult::SessionFolderChanged(Box::new(build_test_change(Vec::new()))),
            ),
        ] {
            router_connection
                .send(&RouterResponse {
                    request_id: Some(request_id),
                    answer_result,
                })
                .expect("the answer goes out");
        }
        close_connection_after_peer_hangs_up(router_connection);
    });
    let session_folder_follow = start_test_follow(
        &remote_home,
        runtime_directory.path(),
        None,
        incoming_sender,
    );
    receive_report(&incoming_receiver);

    drop(session_folder_follow);

    router_thread
        .join()
        .expect("the router sees the closed connection");
}

/// A data directory whose state folder of `desk` holds one entry in
/// `folder_name`.
fn build_data_directory_with_edit(folder_name: &str) -> TempDir {
    let data_directory = tempfile::tempdir().expect("a data directory");
    let entry_folder = resolve_session_folder_state_path(data_directory.path(), &"ab".repeat(32))
        .join(folder_name);
    std::fs::create_dir_all(&entry_folder).expect("the entry folder is made");
    std::fs::write(entry_folder.join("1.meta"), b"{}").expect("the entry is written");
    data_directory
}

#[test]
fn stored_edits_open_the_folder_first_and_a_folder_that_does_not_open_is_reported() {
    for (folder_name, open_answer, expected_failure_text) in [
        (
            "outbox",
            RouterResult::SessionFolderOpened {
                mount_path: PathBuf::from("/home/user/koshi/desk"),
                waiting_edit_count: 0,
            },
            None,
        ),
        (
            "spool",
            build_refusal("desk is not reachable"),
            Some("desk is not reachable"),
        ),
    ] {
        let remote_home = build_desk_home();
        let runtime_directory = build_test_runtime_directory();
        let data_directory = build_data_directory_with_edit(folder_name);
        let (incoming_sender, incoming_receiver) = build_incoming_channel();
        let folder_change = build_test_change(Vec::new());
        let request_receiver = spawn_test_router(
            runtime_directory.path(),
            vec![
                RouterScript {
                    answer_results: vec![open_answer],
                    should_hang_up: false,
                },
                RouterScript {
                    answer_results: vec![RouterResult::SessionFolderChanged(Box::new(
                        folder_change.clone(),
                    ))],
                    should_hang_up: false,
                },
            ],
        );
        let _session_folder_follow = start_test_follow(
            &remote_home,
            runtime_directory.path(),
            Some(data_directory.path()),
            incoming_sender,
        );

        assert_eq!(
            request_receiver.recv_timeout(REPORT_WAIT_LIMIT),
            Ok(RouterRequestKind::OpenSessionFolder {
                server_reference: "desk".to_string()
            })
        );
        if let Some(expected_failure_text) = expected_failure_text {
            assert_eq!(
                receive_report(&incoming_receiver),
                SessionFolderReport::StoredEditsNotOpened {
                    server_reference: "desk".to_string(),
                    failure_text: expected_failure_text.to_string(),
                }
            );
        }
        assert_eq!(
            receive_report(&incoming_receiver),
            SessionFolderReport::FolderChanged {
                server_reference: "desk".to_string(),
                session_folder_change: folder_change,
            }
        );
    }
}

#[test]
fn a_folder_with_stored_edits_that_did_not_open_posts_a_warning() {
    let mut test_follow = TestFollow::build();
    test_follow.uplink.handle_session_folder_report(
        &mut test_follow.client,
        SessionFolderReport::StoredEditsNotOpened {
            server_reference: "desk".to_string(),
            failure_text: "desk is not reachable".to_string(),
        },
    );
    assert_eq!(
        list_posted_entries(&test_follow.client),
        vec![(
            NotificationSeverity::Warning,
            "desk does not have all your edits, and its folder did not open: desk is not reachable. They wait in the session folder's outbox."
                .to_string()
        )]
    );
}

/// `edit_count` edits of `docs/report.pdf` that each ask a question, numbered
/// from 0.
fn build_asking_edits(edit_count: u64) -> Vec<WaitingEdit> {
    (0..edit_count)
        .map(|entry_number| build_test_edit(entry_number, WaitingEditState::NeedsChoice))
        .collect()
}

/// The entry number of each question that `client` holds, oldest first.
fn list_asked_entry_numbers(client: &Client) -> Vec<u64> {
    list_waiting_questions(client)
        .into_iter()
        .map(|(entry_number, _)| entry_number)
        .collect()
}

/// The text of each `Warning` that `client` holds, oldest first.
fn list_warning_texts(client: &Client) -> Vec<String> {
    list_posted_entries(client)
        .into_iter()
        .filter(|(severity, _)| *severity == NotificationSeverity::Warning)
        .map(|(_, warning_text)| warning_text)
        .collect()
}

#[test]
fn a_question_that_finds_no_place_is_asked_once_a_place_is_free() {
    let mut test_follow = TestFollow::build();
    test_follow.look_at_each();
    for _ in 0..2 {
        test_follow.take_change(build_test_change(build_asking_edits(257)));
        test_follow
            .uplink
            .apply_waiting_edit_answers(&mut test_follow.client);
        assert_eq!(
            list_asked_entry_numbers(&test_follow.client),
            (0..255).collect::<Vec<u64>>()
        );
    }
    assert_eq!(
        list_warning_texts(&test_follow.client),
        [
            "report.pdf has an edit that desk does not have. Send it, discard it, or show it first. koshi could not ask you, because 255 questions wait in this terminal."
        ]
    );

    let mut waiting_edits = build_asking_edits(257);
    waiting_edits.remove(0);
    test_follow.take_change(build_test_change(waiting_edits));
    test_follow
        .uplink
        .apply_waiting_edit_answers(&mut test_follow.client);
    assert_eq!(
        list_asked_entry_numbers(&test_follow.client),
        (1..256).collect::<Vec<u64>>()
    );

    let mut waiting_edits = build_asking_edits(256);
    waiting_edits.drain(..2);
    test_follow.take_change(build_test_change(waiting_edits));
    test_follow
        .uplink
        .apply_waiting_edit_answers(&mut test_follow.client);
    assert_eq!(
        list_asked_entry_numbers(&test_follow.client),
        (2..256).collect::<Vec<u64>>()
    );
}

#[test]
fn questions_without_a_place_are_tried_again_only_after_the_history_changes() {
    let mut test_follow = TestFollow::build();
    test_follow.look_at_each();
    test_follow.take_change(build_test_change(build_asking_edits(256)));
    test_follow
        .uplink
        .apply_waiting_edit_answers(&mut test_follow.client);
    let full_revision = test_follow.client.get_notification_history().get_revision();
    let read_noted_revision = |test_follow: &TestFollow| {
        test_follow
            .uplink
            .session_folder_follow
            .as_ref()
            .expect("the follow stands")
            .full_notification_revision
    };
    assert_eq!(read_noted_revision(&test_follow), Some(full_revision));

    test_follow.client.remove_waiting_edit_notification(0);
    let free_revision = test_follow.client.get_notification_history().get_revision();
    test_follow
        .uplink
        .session_folder_follow
        .as_mut()
        .expect("the follow stands")
        .full_notification_revision = Some(free_revision);
    test_follow
        .uplink
        .apply_waiting_edit_answers(&mut test_follow.client);
    assert_eq!(
        list_asked_entry_numbers(&test_follow.client),
        (1..255).collect::<Vec<u64>>()
    );

    test_follow.client.remove_waiting_edit_notification(1);
    test_follow
        .uplink
        .apply_waiting_edit_answers(&mut test_follow.client);
    assert_eq!(
        list_asked_entry_numbers(&test_follow.client),
        (2..256).collect::<Vec<u64>>()
    );
}

#[test]
fn a_question_that_comes_back_to_a_full_terminal_waits_for_a_place() {
    let mut test_follow = TestFollow::build();
    test_follow.look_at_each();
    test_follow.take_change(build_test_change(build_asking_edits(256)));
    test_follow.client.remove_waiting_edit_notification(0);
    test_follow
        .uplink
        .apply_waiting_edit_answers(&mut test_follow.client);
    test_follow.uplink.handle_session_folder_report(
        &mut test_follow.client,
        SessionFolderReport::AnswerEnded {
            waiting_edit: build_test_edit(0, WaitingEditState::NeedsChoice),
            answer_result: Err("desk is not reachable".to_string()),
        },
    );
    assert_eq!(
        list_asked_entry_numbers(&test_follow.client),
        (1..256).collect::<Vec<u64>>()
    );

    test_follow.client.remove_waiting_edit_notification(1);
    test_follow
        .uplink
        .apply_waiting_edit_answers(&mut test_follow.client);
    assert_eq!(
        list_asked_entry_numbers(&test_follow.client),
        (2..256).chain([0]).collect::<Vec<u64>>()
    );
}

#[test]
fn an_edit_whose_file_moved_is_asked_about_under_its_new_name() {
    let mut test_follow = TestFollow::build();
    test_follow.take_waiting_edit(WaitingEditState::NeedsChoice);
    let mut moved_edit = build_test_edit(7, WaitingEditState::NeedsChoice);
    moved_edit.path_names[1] = "summary.pdf".to_string();
    test_follow.take_change(build_test_change(vec![moved_edit]));
    assert_eq!(
        list_waiting_questions(&test_follow.client),
        vec![(7, WaitingEditQuestion::SendEdit)]
    );
    assert_eq!(
        list_posted_entries(&test_follow.client),
        vec![(
            NotificationSeverity::Info,
            "summary.pdf has an edit that desk does not have. Send it, discard it, or show it first."
                .to_string()
        )]
    );
}

/// A change with one edit of each entry number of `entry_numbers`, each in the
/// state `NeedsChoice`.
fn build_saved_change(entry_numbers: std::ops::RangeInclusive<u64>) -> SessionFolderChange {
    build_test_change(
        entry_numbers
            .map(|entry_number| build_test_edit(entry_number, WaitingEditState::NeedsChoice))
            .collect(),
    )
}

/// The text of the entry about all the saved files.
fn build_summary_text(saved_file_count: u64) -> String {
    format!("{saved_file_count} saved files are not on desk yet.")
}

/// The texts of the entries of `client` about all the saved files.
fn list_summary_texts(client: &Client) -> Vec<String> {
    client
        .get_notification_history()
        .list_merged_entries()
        .filter(|merged_entry| {
            merged_entry.subject == Some(NotificationSubject::WaitingEditSummary)
        })
        .map(|merged_entry| merged_entry.text.clone())
        .collect()
}

#[test]
fn several_saved_files_are_asked_about_on_one_card_with_their_count() {
    for saved_file_count in [2, 30, 255, 300] {
        let mut test_follow = TestFollow::build();

        test_follow.take_change(build_saved_change(1..=saved_file_count));

        assert_eq!(
            list_summary_texts(&test_follow.client),
            [build_summary_text(saved_file_count)],
            "{saved_file_count}"
        );
        assert_eq!(list_waiting_questions(&test_follow.client), []);
    }
}

#[test]
fn one_saved_file_is_asked_about_on_its_own_card() {
    let mut test_follow = TestFollow::build();

    test_follow.take_change(build_saved_change(7..=7));

    assert_eq!(
        list_summary_texts(&test_follow.client),
        Vec::<String>::new()
    );
    assert_eq!(
        list_waiting_questions(&test_follow.client),
        [(7, WaitingEditQuestion::SendEdit)]
    );
}

#[test]
fn a_file_that_needs_another_answer_keeps_its_own_card_beside_the_count() {
    let mut test_follow = TestFollow::build();
    let mut waiting_edits: Vec<WaitingEdit> = (1..=27)
        .map(|entry_number| build_test_edit(entry_number, WaitingEditState::NeedsChoice))
        .collect();
    waiting_edits
        .extend((28..=29).map(|entry_number| build_test_edit(entry_number, build_changed_state())));
    waiting_edits.push(build_test_edit(30, WaitingEditState::DeletionNeedsChoice));

    test_follow.take_change(build_test_change(waiting_edits));

    assert_eq!(
        list_summary_texts(&test_follow.client),
        [build_summary_text(27)]
    );
    let asked_entry_numbers: Vec<u64> = list_waiting_questions(&test_follow.client)
        .into_iter()
        .map(|(entry_number, _)| entry_number)
        .collect();
    assert_eq!(asked_entry_numbers, [28, 29, 30]);
}

#[test]
fn accepting_the_card_about_all_files_sends_one_request_that_names_each_edit() {
    let mut test_follow = TestFollow::build();
    let request_receiver = spawn_test_router(
        test_follow.runtime_directory.path(),
        vec![RouterScript {
            answer_results: vec![RouterResult::WaitingEditAnswered(
                WaitingEditOutcome::Applied,
            )],
            should_hang_up: false,
        }],
    );
    test_follow.take_change(build_saved_change(1..=30));

    test_follow.answer_newest_question(true);

    assert_eq!(
        request_receiver
            .recv_timeout(REPORT_WAIT_LIMIT)
            .expect("the router gets the request"),
        RouterRequestKind::SendWaitingEdits {
            server_reference: "desk".to_string(),
            sent_edits: (1..=30)
                .map(|entry_number| SentWaitingEdit {
                    entry_number,
                    edit_revision: 1,
                })
                .collect(),
        }
    );
    test_follow.take_ended_answer();
    assert_eq!(
        list_summary_texts(&test_follow.client),
        Vec::<String>::new()
    );
    assert_eq!(list_waiting_questions(&test_follow.client), []);
    assert_eq!(list_posted_entries(&test_follow.client), []);
}

#[test]
fn a_send_of_all_files_that_fails_asks_about_them_again() {
    let mut test_follow = TestFollow::build();
    let _request_receiver = spawn_test_router(
        test_follow.runtime_directory.path(),
        vec![RouterScript {
            answer_results: vec![build_refusal("the folder is closing")],
            should_hang_up: false,
        }],
    );
    test_follow.take_change(build_saved_change(1..=2));

    test_follow.answer_newest_question(true);
    test_follow.take_ended_answer();

    assert_eq!(
        list_summary_texts(&test_follow.client),
        [build_summary_text(2)]
    );
    assert_eq!(
        list_posted_entries(&test_follow.client)[0],
        (
            NotificationSeverity::Warning,
            "the folder is closing".to_string()
        )
    );
}

#[test]
fn declining_the_card_about_all_files_asks_about_each_one_and_sends_nothing() {
    let mut test_follow = TestFollow::build();
    test_follow.take_change(build_saved_change(1..=3));

    test_follow.answer_newest_question(false);
    test_follow.take_change(build_saved_change(1..=3));

    assert_eq!(
        list_summary_texts(&test_follow.client),
        Vec::<String>::new()
    );
    assert_eq!(
        list_waiting_questions(&test_follow.client),
        [
            (1, WaitingEditQuestion::SendEdit),
            (2, WaitingEditQuestion::SendEdit),
            (3, WaitingEditQuestion::SendEdit),
        ]
    );
}

#[test]
fn the_count_follows_the_files_that_still_wait() {
    let mut test_follow = TestFollow::build();
    test_follow.take_change(build_saved_change(1..=4));

    test_follow.take_change(build_saved_change(3..=4));
    assert_eq!(
        list_summary_texts(&test_follow.client),
        [build_summary_text(2)]
    );

    test_follow.take_change(build_saved_change(4..=4));
    assert_eq!(
        list_summary_texts(&test_follow.client),
        Vec::<String>::new()
    );
    assert_eq!(
        list_waiting_questions(&test_follow.client),
        [(4, WaitingEditQuestion::SendEdit)]
    );

    test_follow.take_change(build_test_change(Vec::new()));
    assert_eq!(list_posted_entries(&test_follow.client), []);
}

#[test]
fn an_answer_that_another_terminal_gave_first_is_reported_and_is_no_failure() {
    let mut test_follow = TestFollow::build();
    let _request_receiver = spawn_test_router(
        test_follow.runtime_directory.path(),
        vec![RouterScript {
            answer_results: vec![RouterResult::WaitingEditAnswered(
                WaitingEditOutcome::AnsweredElsewhere,
            )],
            should_hang_up: false,
        }],
    );
    test_follow.take_change(build_saved_change(7..=7));

    test_follow.answer_newest_question(true);
    test_follow.take_ended_answer();

    assert_eq!(
        list_posted_entries(&test_follow.client)[0],
        (
            NotificationSeverity::Info,
            "Another terminal answered the question about report.pdf.".to_string()
        )
    );
}

#[test]
fn the_card_about_all_files_stays_through_a_clear_and_its_undo() {
    let mut test_follow = TestFollow::build();
    test_follow.take_change(build_saved_change(1..=3));
    test_follow
        .client
        .notification_history
        .open_notification_center(true);

    for client_action in [
        ClientActionKind::ClearNotifications,
        ClientActionKind::UndoNotificationClear,
    ] {
        test_follow.client.apply_client_action(client_action, None);

        assert_eq!(
            list_summary_texts(&test_follow.client),
            [build_summary_text(3)],
            "{client_action:?}"
        );
    }
}

#[test]
fn a_center_that_opened_for_the_card_about_all_files_closes_at_send_all_only() {
    for (is_sending_all, is_center_open) in [(true, false), (false, true)] {
        let mut test_follow = TestFollow::build();
        let _request_receiver = spawn_test_router(
            test_follow.runtime_directory.path(),
            vec![RouterScript {
                answer_results: vec![RouterResult::WaitingEditAnswered(
                    WaitingEditOutcome::Applied,
                )],
                should_hang_up: false,
            }],
        );
        test_follow.take_change(build_saved_change(1..=3));

        test_follow.answer_newest_question(is_sending_all);

        assert_eq!(
            test_follow
                .client
                .notification_history
                .is_notification_center_open(),
            is_center_open,
            "{is_sending_all}"
        );
    }
}

#[test]
fn the_card_about_all_files_waits_for_a_place_in_a_full_terminal_and_is_told_once() {
    let mut test_follow = TestFollow::build();
    let deletions: Vec<WaitingEdit> = (100..355)
        .map(|entry_number| build_test_edit(entry_number, WaitingEditState::DeletionNeedsChoice))
        .collect();
    test_follow.take_change(build_test_change(deletions.clone()));
    let mut waiting_edits = deletions;
    waiting_edits.extend(
        (1..=2).map(|entry_number| build_test_edit(entry_number, WaitingEditState::NeedsChoice)),
    );

    test_follow.take_change(build_test_change(waiting_edits.clone()));
    test_follow.take_change(build_test_change(waiting_edits));

    assert_eq!(
        list_summary_texts(&test_follow.client),
        Vec::<String>::new()
    );
    assert_eq!(
        list_warning_texts(&test_follow.client),
        [
            "2 saved files are not on desk yet. koshi could not ask you, because 255 questions \
             wait in this terminal."
        ]
    );

    test_follow.client.remove_waiting_edit_notification(100);
    test_follow
        .uplink
        .apply_waiting_edit_answers(&mut test_follow.client);

    assert_eq!(
        list_summary_texts(&test_follow.client),
        [build_summary_text(2)]
    );
}
