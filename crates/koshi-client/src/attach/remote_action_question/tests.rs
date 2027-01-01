//! Tests for the question whether the server may act on this machine: which
//! attachments ask it, what each answer writes to `koshi.kdl`, what a failed
//! write posts, and what the attach loop does with the question while the link
//! changes, while the config files change, and when the attachment ends.

use std::fs;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use koshi_config::types::RemoteServerConfig;
use koshi_core::action::ClientActionKind;
use koshi_core::ids::{ClientId, SessionId};
use koshi_core::notification::NotificationSubject;
use koshi_ipc::event::SessionEvent;
use koshi_ipc::protocol::{
    ConnectionToken, IpcRequest, IpcRequestKind, ViewerConsent, ViewerOpenOutcome,
};
use koshi_link::config::{load_app_config_file, read_viewer_config_files};
use koshi_runtime::runtime::event::RuntimeEvent;
use tempfile::TempDir;

use super::*;
use crate::attach::clipboard_read_request::tests::refuse_every_host_read;
use crate::attach::tests::{
    build_input_incoming, build_joined_answer, build_saved_remote_home,
    build_session_event_incoming, build_test_saved_server, build_test_screen, build_test_uplink,
    TestRemoteHome, TEXT_ONLY_ATTACH_SETTINGS,
};
use crate::attach::viewer_config_watch::{start_viewer_config_watch, ConfigFilesRead};
use crate::attach::{
    build_incoming_channel, run_attachment_with_host_tools, terminal, AttachmentEnding,
};
use crate::tests::build_test_client;
use crate::viewer_opener::ViewerOpenAttempt;

/// The longest a test waits for a request.
const REQUEST_WAIT_LIMIT: Duration = Duration::from_secs(60);

/// The address of the server every test here saves.
const TEST_SERVER_ADDRESS: &str = "desk.invalid:7654";

/// The client origin of a client whose secret opens the whole machine.
const WHOLE_MACHINE_ORIGIN: ClientOrigin = ClientOrigin::Remote {
    has_whole_machine_grant: true,
};

/// What `Allow` writes into a missing `koshi.kdl`.
const ALLOWED_CONFIG_TEXT: &str = "version 3\n\nremote-server \"desk\" {\n    \
                                   allow-remote-actions #true\n    auto-forward-ports #true\n}\n";

/// What `Deny` writes into a missing `koshi.kdl`.
const DENIED_CONFIG_TEXT: &str =
    "version 3\n\nremote-server \"desk\" {\n    allow-remote-actions #false\n}\n";

/// The text of each question `client` holds about the server, oldest first.
fn list_question_texts(client: &Client) -> Vec<String> {
    client
        .get_notification_history()
        .list_merged_entries()
        .filter(|merged_entry| {
            merged_entry.subject == Some(NotificationSubject::RemoteActionRequest)
        })
        .map(|merged_entry| merged_entry.text.clone())
        .collect()
}

/// The text of each `Warning` `client` holds, oldest first.
fn list_warning_texts(client: &Client) -> Vec<String> {
    client
        .get_notification_history()
        .list_merged_entries()
        .filter(|merged_entry| merged_entry.severity == NotificationSeverity::Warning)
        .map(|merged_entry| merged_entry.text.clone())
        .collect()
}

/// The question about `server_reference`.
fn format_question_text(server_reference: &str) -> String {
    format!(
        "Let {server_reference} act on this machine? It can open links and files, forward its \
         ports, and ask for your clipboard and ssh agent. Change it later in koshi.kdl."
    )
}

/// A client that holds the question about `desk`.
fn build_asked_client() -> Client {
    let mut client = build_test_client();
    ask_remote_action_question(
        &mut client,
        Some(&build_test_saved_server(
            Some("desk"),
            &[TEST_SERVER_ADDRESS],
        )),
        WHOLE_MACHINE_ORIGIN,
        true,
        true,
    );
    assert_eq!(
        list_question_texts(&client),
        vec![format_question_text("desk")]
    );
    client
}

#[test]
fn a_question_about_the_server_that_finds_no_place_posts_a_warning() {
    let mut client = build_test_client();
    crate::notification_center::tests::fill_with_questions(&mut client);
    ask_remote_action_question(
        &mut client,
        Some(&build_test_saved_server(
            Some("desk"),
            &[TEST_SERVER_ADDRESS],
        )),
        WHOLE_MACHINE_ORIGIN,
        true,
        true,
    );
    assert_eq!(list_question_texts(&client), Vec::<String>::new());
    assert_eq!(
        list_warning_texts(&client),
        vec![
            "koshi could not ask whether desk may act on this machine, because 255 questions wait in this terminal. koshi asks again at the next join."
        ]
    );
}

/// Open the center of `client` and answer its newest card, `Allow` with
/// `is_accepting` and `Deny` otherwise.
fn answer_newest_question(client: &mut Client, is_accepting: bool) {
    client.notification_history.open_notification_center(true);
    let mouse_frame = crate::notification_center::tests::paint_center_frame(client);
    client.apply_client_action(
        if is_accepting {
            ClientActionKind::AcceptSelectedQuestion
        } else {
            ClientActionKind::DenySelectedQuestion
        },
        Some(&mouse_frame),
    );
}

/// The home of the saved server `desk`.
fn build_desk_home() -> TestRemoteHome {
    build_saved_remote_home(Some("desk"), &[TEST_SERVER_ADDRESS], "ab")
}

/// The `koshi.kdl` of `config_directory`, or `None` when there is none.
fn find_config_text(config_directory: &TempDir) -> Option<String> {
    fs::read_to_string(config_directory.path().join("koshi.kdl")).ok()
}

/// The event of a config watch that read the files of `config_directory`.
fn build_config_files_read_incoming(config_directory: &TempDir) -> Incoming {
    let config_directory = Some(config_directory.path());
    Incoming::ConfigFilesRead(Box::new(ConfigFilesRead {
        viewer_config_reading: read_viewer_config_files(
            config_directory,
            load_app_config_file(config_directory),
            None,
        ),
        new_config_warnings: Vec::new(),
    }))
}

/// Run an attachment of `client` to `desk` with the config folder
/// `config_directory` and its config watch. `feed_loop` runs on a thread of
/// its own with the loop's channel and the requests the loop sends.
fn run_desk_attachment(
    client: &mut Client,
    config_directory: &TempDir,
    feed_loop: impl FnOnce(&mpsc::SyncSender<Incoming>, &Receiver<IpcRequest>) + Send + 'static,
) -> AttachmentEnding {
    let remote_home = build_desk_home();
    let client_id = client.get_client_id();
    let (request_sender, request_receiver) = mpsc::channel();
    let mut uplink = build_test_uplink(request_sender);
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let startup_reading = read_viewer_config_files(
        Some(config_directory.path()),
        load_app_config_file(Some(config_directory.path())),
        None,
    );
    let _config_file_watch = start_viewer_config_watch(
        config_directory.path(),
        startup_reading,
        incoming_sender.clone(),
    )
    .expect("the config watch starts");
    let feeding_sender = incoming_sender.clone();
    let feeding_thread = thread::spawn(move || {
        let _terminal_end_on_panic = TerminalEndOnPanic(feeding_sender.clone());
        feed_loop(&feeding_sender, &request_receiver);
    });
    let attachment_ending = run_attachment_with_host_tools(
        &remote_home.home,
        SessionId::new(),
        client_id,
        ConnectionToken::generate(),
        None,
        client,
        &mut build_test_screen(),
        &mut uplink,
        TEXT_ONLY_ATTACH_SETTINGS,
        &mut terminal::CellSizeQuery::from_current_measurement(None, false, false),
        &mut Vec::new(),
        incoming_sender,
        incoming_receiver,
        Some(config_directory.path()),
        |_, _, _, _| ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened),
        None,
        refuse_every_host_read,
    );
    feeding_thread.join().expect("the feeding thread finished");
    attachment_ending
}

/// Sends the end of the terminal to the loop when its thread panics, so the
/// attachment ends and the panic reaches the test.
struct TerminalEndOnPanic(mpsc::SyncSender<Incoming>);

impl Drop for TerminalEndOnPanic {
    fn drop(&mut self) {
        if thread::panicking() {
            let _ = self
                .0
                .send(build_input_incoming(RuntimeEvent::Quit, Instant::now()));
        }
    }
}

/// Send the end of the terminal to the loop.
fn send_terminal_end(incoming_sender: &mpsc::SyncSender<Incoming>) {
    incoming_sender
        .send(build_input_incoming(RuntimeEvent::Quit, Instant::now()))
        .expect("the loop takes the terminal end");
}

/// The first consent the loop sends that lets the server act on this machine,
/// within [`REQUEST_WAIT_LIMIT`].
fn receive_allowing_consent(request_receiver: &Receiver<IpcRequest>) -> ViewerConsent {
    let deadline = Instant::now() + REQUEST_WAIT_LIMIT;
    loop {
        let ipc_request = request_receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("the loop sends a consent that allows the server");
        if let IpcRequestKind::SetViewerConsent { viewer_consent } = ipc_request.request_kind {
            if viewer_consent.can_server_act_on_viewer {
                return viewer_consent;
            }
        }
    }
}

#[test]
fn the_first_attachment_to_a_server_asks_once_with_the_name_koshi_kdl_gives_it() {
    let unanswered_block = RemoteServerConfig {
        should_auto_forward_ports: true,
        ..RemoteServerConfig::default_for_reference("desk")
    };
    for (server_name, remote_servers, expected_server_reference) in [
        (Some("desk"), Vec::new(), "desk"),
        (Some(" desk "), Vec::new(), "desk"),
        (None, Vec::new(), TEST_SERVER_ADDRESS),
        (Some("desk"), vec![unanswered_block], "desk"),
    ] {
        let mut client = build_test_client();
        client.client_config.remote_servers = remote_servers;

        ask_remote_action_question(
            &mut client,
            Some(&build_test_saved_server(
                server_name,
                &[TEST_SERVER_ADDRESS],
            )),
            WHOLE_MACHINE_ORIGIN,
            true,
            true,
        );

        assert_eq!(
            list_question_texts(&client),
            vec![format_question_text(expected_server_reference)],
            "the server named {server_name:?}"
        );
    }
}

#[test]
fn no_question_is_asked_when_one_condition_fails() {
    let saved_server = build_test_saved_server(Some("desk"), &[TEST_SERVER_ADDRESS]);
    let one_session_origin = ClientOrigin::Remote {
        has_whole_machine_grant: false,
    };
    for (saved_server, client_origin, should_read_input, has_config_directory, condition) in [
        (None, WHOLE_MACHINE_ORIGIN, true, true, "no saved server"),
        (
            Some(&saved_server),
            one_session_origin,
            true,
            true,
            "a secret for one session",
        ),
        (
            Some(&saved_server),
            ClientOrigin::Local { is_same_user: true },
            true,
            true,
            "a local client",
        ),
        (
            Some(&saved_server),
            WHOLE_MACHINE_ORIGIN,
            false,
            true,
            "a terminal that reads no keys",
        ),
        (
            Some(&saved_server),
            WHOLE_MACHINE_ORIGIN,
            true,
            false,
            "no config folder",
        ),
    ] {
        let mut client = build_test_client();

        ask_remote_action_question(
            &mut client,
            saved_server,
            client_origin,
            should_read_input,
            has_config_directory,
        );

        assert_eq!(
            list_question_texts(&client),
            Vec::<String>::new(),
            "{condition}"
        );
    }
}

#[test]
fn a_server_with_an_answer_in_koshi_kdl_is_not_asked_about() {
    for can_server_act_on_viewer in [true, false] {
        let mut client = build_test_client();
        client.client_config.remote_servers = vec![RemoteServerConfig {
            can_server_act_on_viewer: Some(can_server_act_on_viewer),
            ..RemoteServerConfig::default_for_reference("desk")
        }];

        ask_remote_action_question(
            &mut client,
            Some(&build_test_saved_server(
                Some("desk"),
                &[TEST_SERVER_ADDRESS],
            )),
            WHOLE_MACHINE_ORIGIN,
            true,
            true,
        );

        assert_eq!(list_question_texts(&client), Vec::<String>::new());
    }
}

#[test]
fn no_save_starts_with_no_answer() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let (incoming_sender, _incoming_receiver) = build_incoming_channel();
    let mut client = build_asked_client();

    let save_thread = start_remote_action_save(
        &mut client,
        &build_desk_home().home,
        Some(config_directory.path()),
        &incoming_sender,
    );

    assert!(save_thread.is_none());
    assert_eq!(find_config_text(&config_directory), None);
}

#[test]
fn an_answer_about_a_server_that_is_saved_no_more_posts_why_it_was_not_saved() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let (incoming_sender, _incoming_receiver) = build_incoming_channel();
    let mut client = build_asked_client();
    answer_newest_question(&mut client, true);
    // The store holds another certificate at the server's address.
    let replaced_home = build_saved_remote_home(Some("desk"), &[TEST_SERVER_ADDRESS], "cd");
    let Home::Remote {
        saved_server_handle,
    } = &replaced_home.home
    else {
        panic!("the home is remote");
    };
    let lookup_error = saved_server_handle
        .refresh_saved_server()
        .expect_err("the store holds no such server");

    let save_thread = start_remote_action_save(
        &mut client,
        &replaced_home.home,
        Some(config_directory.path()),
        &incoming_sender,
    );

    assert!(save_thread.is_none());
    assert_eq!(find_config_text(&config_directory), None);
    assert_eq!(
        list_warning_texts(&client),
        vec![format!(
            "allow-remote-actions was not saved: {lookup_error}. koshi asks again at the next join."
        )]
    );
}

#[test]
fn an_answer_that_koshi_kdl_does_not_take_reaches_the_loop_with_the_reason() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let config_path = config_directory.path().join("koshi.kdl");
    fs::write(&config_path, "version 2\npane {\n").expect("the file is written");
    let (incoming_sender, incoming_receiver) = build_incoming_channel();
    let mut client = build_asked_client();
    answer_newest_question(&mut client, true);

    start_remote_action_save(
        &mut client,
        &build_desk_home().home,
        Some(config_directory.path()),
        &incoming_sender,
    )
    .expect("the save starts")
    .join()
    .expect("the save ends");

    let Ok(Incoming::RemoteActionSaveFailed {
        remote_action_save_failure_detail,
    }) = incoming_receiver.try_recv()
    else {
        panic!("the failed save tells the loop");
    };
    assert_eq!(
        remote_action_save_failure_detail,
        koshi_link::error::CliError::Config {
            detail: format!(
                "{} is not KDL. Add allow-remote-actions by hand.",
                config_path.display()
            )
        }
        .to_string()
    );
    assert_eq!(
        find_config_text(&config_directory),
        Some("version 2\npane {\n".to_string())
    );
}

#[test]
fn a_failed_save_that_reaches_the_loop_posts_a_warning() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let mut client = build_test_client();

    let attachment_ending =
        run_desk_attachment(&mut client, &config_directory, |incoming_sender, _| {
            incoming_sender
                .send(Incoming::RemoteActionSaveFailed {
                    remote_action_save_failure_detail: "no space".to_string(),
                })
                .expect("the loop takes the failure");
            send_terminal_end(incoming_sender);
        });

    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    assert_eq!(
        list_warning_texts(&client),
        vec![
            "allow-remote-actions was not saved: no space. koshi asks again at the next join."
                .to_string()
        ]
    );
}

#[test]
fn allow_writes_koshi_kdl_and_the_config_watch_gives_the_session_the_permission() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let mut client = build_asked_client();
    answer_newest_question(&mut client, true);
    let (consent_sender, consent_receiver) = mpsc::channel();

    let attachment_ending = run_desk_attachment(
        &mut client,
        &config_directory,
        move |incoming_sender, request_receiver| {
            consent_sender
                .send(receive_allowing_consent(request_receiver))
                .expect("the test takes the consent");
            send_terminal_end(incoming_sender);
        },
    );

    assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
    let viewer_consent = consent_receiver.recv().expect("the consent was sent");
    assert!(viewer_consent.can_server_act_on_viewer);
    assert!(viewer_consent.should_auto_forward_ports);
    assert_eq!(
        find_config_text(&config_directory),
        Some(ALLOWED_CONFIG_TEXT.to_string())
    );
    assert_eq!(list_question_texts(&client), Vec::<String>::new());

    // The config that the answer wrote answers the next attachment.
    ask_remote_action_question(
        &mut client,
        Some(&build_test_saved_server(
            Some("desk"),
            &[TEST_SERVER_ADDRESS],
        )),
        WHOLE_MACHINE_ORIGIN,
        true,
        true,
    );
    assert_eq!(list_question_texts(&client), Vec::<String>::new());
}

#[test]
fn an_answer_right_before_the_terminal_goes_is_in_koshi_kdl_when_the_attachment_ends() {
    for (is_accepting, expected_config_text) in
        [(true, ALLOWED_CONFIG_TEXT), (false, DENIED_CONFIG_TEXT)]
    {
        let config_directory = tempfile::tempdir().expect("a test directory");
        let mut client = build_asked_client();
        answer_newest_question(&mut client, is_accepting);

        let attachment_ending =
            run_desk_attachment(&mut client, &config_directory, |incoming_sender, _| {
                send_terminal_end(incoming_sender);
            });

        assert_eq!(attachment_ending, AttachmentEnding::TerminalGone);
        assert_eq!(
            find_config_text(&config_directory),
            Some(expected_config_text.to_string())
        );
    }
}

#[test]
fn a_question_with_no_answer_writes_nothing_and_stays_until_the_attachment_ends() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let mut client = build_asked_client();

    run_desk_attachment(&mut client, &config_directory, |incoming_sender, _| {
        send_terminal_end(incoming_sender);
    });

    assert_eq!(find_config_text(&config_directory), None);
    assert_eq!(
        list_question_texts(&client),
        vec![format_question_text("desk")]
    );
}

#[test]
fn an_answer_that_koshi_kdl_gains_another_way_removes_the_question() {
    for (config_text, expected_question_count) in [
        (ALLOWED_CONFIG_TEXT, 0),
        (DENIED_CONFIG_TEXT, 0),
        ("version 2\nremote-server \"desk\" {\n}\n", 1),
        (
            "version 2\nremote-server \"lab\" {\n    allow-remote-actions #true\n}\n",
            1,
        ),
    ] {
        let config_directory = tempfile::tempdir().expect("a test directory");
        fs::write(config_directory.path().join("koshi.kdl"), config_text)
            .expect("the file is written");
        let config_files_read = build_config_files_read_incoming(&config_directory);
        let mut client = build_asked_client();

        run_desk_attachment(&mut client, &config_directory, |incoming_sender, _| {
            incoming_sender
                .send(config_files_read)
                .expect("the loop takes the reading");
            send_terminal_end(incoming_sender);
        });

        assert_eq!(
            list_question_texts(&client).len(),
            expected_question_count,
            "{config_text:?}"
        );
        assert_eq!(
            find_config_text(&config_directory),
            Some(config_text.to_string())
        );
    }
}

#[test]
fn a_new_connection_of_the_attachment_keeps_the_one_question_and_its_answer_is_saved() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let mut client = build_asked_client();
    let (joined_answer, mut session_connection) = build_joined_answer(ClientId::new());
    session_connection
        .send(&SessionEvent::Detached)
        .expect("the new connection holds the event");

    let attachment_ending =
        run_desk_attachment(&mut client, &config_directory, |incoming_sender, _| {
            for incoming_event in [
                build_session_event_incoming(SessionEvent::Restarting),
                joined_answer,
            ] {
                incoming_sender
                    .send(incoming_event)
                    .expect("the loop takes the event");
            }
        });

    assert_eq!(attachment_ending, AttachmentEnding::Detached);
    assert_eq!(
        list_question_texts(&client),
        vec![format_question_text("desk")]
    );

    answer_newest_question(&mut client, false);
    run_desk_attachment(&mut client, &config_directory, |incoming_sender, _| {
        send_terminal_end(incoming_sender);
    });
    assert_eq!(
        find_config_text(&config_directory),
        Some(DENIED_CONFIG_TEXT.to_string())
    );
}
