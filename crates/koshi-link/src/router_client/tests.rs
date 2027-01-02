//! Tests for the client side of the router socket, against a stand-in router
//! serving a real socket in a temporary runtime directory.
//!
//! Every test that starts the stand-in finds it already listening at each
//! connect, so no router is ever started. Starting one is covered by the
//! integration tests.

use super::*;
use koshi_ipc::router::ROUTER_PROTOCOL_VERSION;

use std::sync::Arc;
use std::thread::JoinHandle;

use koshi_core::ids::SessionId;
use koshi_ipc::endpoint::ServerProgramFile;
use koshi_ipc::protocol::{ConnectionToken, IpcErrorCode, IpcErrorPayload, ProcessImageId};
use koshi_ipc::router::{
    compute_router_socket_address, resolve_router_endpoint_path, RouterHandshake, RouterResponse,
    SessionAddress, SessionSelector,
};
use koshi_ipc::session_folder::{WaitingEdit, WaitingEditState, WaitingEditsChange};
use koshi_ipc::transport::Listener;
use koshi_test_support::fixtures::{
    build_test_runtime_directory, close_connection_after_peer_hangs_up, hold_update_lock,
    spawn_previous_release_router, write_router_endpoint_file,
    PREVIOUS_RELEASE_MALFORMED_REQUEST_ANSWER_TEXT,
};

/// The deadline a test router restart or remote connection count gets when
/// the stand-in router answers it: 60 seconds from now.
fn build_test_answer_deadline() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

/// Bind the router's address in `runtime_directory`, write the endpoint file
/// advertising it, and accept one caller on a thread of its own. The stand-in
/// answers each Hello with `hello_result` when one is given, answers nothing
/// else, reads every request until the caller closes the connection, and
/// hands back the kind of each request it read. Also hands back the token the
/// endpoint file carries.
fn spawn_router_answering_no_request(
    runtime_directory: &Path,
    hello_result: Option<RouterResult>,
) -> (JoinHandle<Vec<RouterRequestKind>>, ConnectionToken) {
    let router_socket_address = compute_router_socket_address(runtime_directory);
    let router_listener = Listener::bind(&router_socket_address).expect("bind the stand-in router");
    let router_connection_token = ConnectionToken::generate();
    EndpointFile {
        socket_address: router_socket_address,
        connection_token: router_connection_token.clone(),
        process_id: std::process::id(),
    }
    .write_to_path(&resolve_router_endpoint_path(runtime_directory))
    .expect("write the router endpoint file");
    let router_thread = std::thread::spawn(move || {
        let mut router_connection = router_listener.accept().expect("accept the caller");
        let mut request_kinds = Vec::new();
        while let Ok(router_request) = router_connection.recv::<RouterRequest>() {
            if let (RouterRequestKind::Hello { .. }, Some(hello_result)) =
                (&router_request.request_kind, &hello_result)
            {
                router_connection
                    .send(&RouterResponse {
                        request_id: Some(router_request.request_id),
                        answer_result: hello_result.clone(),
                    })
                    .expect("send the hello reply");
            }
            request_kinds.push(router_request.request_kind);
        }
        request_kinds
    });
    (router_thread, router_connection_token)
}

/// How the stand-in router answers the caller.
enum RouterScript {
    /// The endpoint file carries the router's own token, so the Hello opens
    /// the connection and the request behind it is answered with this result.
    AcceptAndAnswer(RouterResult),
    /// The endpoint file carries a token the router does not hold, so the
    /// Hello is refused and the request behind it is refused too.
    RefuseHello,
    /// The Hello is refused with `UnsupportedVersion` and
    /// [`VERSION_REFUSAL_SENTENCE`], and the request behind it gets no answer.
    RefuseVersion,
}

/// Serve one connection per entry of `router_scripts`, in order, as a router
/// would: bind the router's address, write the endpoint file advertising it,
/// accept one caller, answer the Hello, then read the request behind it and
/// answer it per the entry, and close the connection once the caller hung up.
/// An accepted Hello names [`ProcessImageId::get_own`] as the router's process
/// image. Before each connection after the first, the router restarts on the
/// address it already holds: it writes the endpoint file again under a new
/// token. The thread hands back the kind of the request behind the Hello on
/// the last connection.
///
/// The bind and the first endpoint file are both done before this returns.
fn spawn_fake_router(
    runtime_directory: &Path,
    router_scripts: Vec<RouterScript>,
) -> JoinHandle<RouterRequestKind> {
    let router_socket_address = compute_router_socket_address(runtime_directory);
    let router_listener = Listener::bind(&router_socket_address).expect("bind the stand-in router");
    let router_endpoint_path = resolve_router_endpoint_path(runtime_directory);
    let advertise_router = move |router_script: &RouterScript| {
        let router_connection_token = ConnectionToken::generate();
        let advertised_connection_token = match router_script {
            RouterScript::AcceptAndAnswer(_) | RouterScript::RefuseVersion => {
                router_connection_token.clone()
            }
            RouterScript::RefuseHello => ConnectionToken::generate(),
        };
        EndpointFile {
            socket_address: router_socket_address.clone(),
            connection_token: advertised_connection_token,
            process_id: std::process::id(),
        }
        .write_to_path(&router_endpoint_path)
        .expect("write the router endpoint file");
        router_connection_token
    };
    let mut router_scripts = router_scripts.into_iter();
    let first_router_script = router_scripts
        .next()
        .expect("the stand-in router serves at least one connection");
    let first_router_connection_token = advertise_router(&first_router_script);

    std::thread::spawn(move || {
        let mut router_request_kind = answer_router_connection(
            &router_listener,
            first_router_connection_token,
            first_router_script,
            None,
        );
        for router_script in router_scripts {
            let router_connection_token = advertise_router(&router_script);
            router_request_kind = answer_router_connection(
                &router_listener,
                router_connection_token,
                router_script,
                None,
            );
        }
        router_request_kind
    })
}

/// Accept one caller on `router_listener`, answer the Hello, then read the
/// request behind it and answer it per `router_script`, with
/// `router_connection_token` as the router's own token, and close the
/// connection once the caller hung up. With `request_stop`, stops it once the
/// request is read, before the request's answer goes out, and a reply that
/// cannot be written is dropped. Hands back the kind of the request behind the
/// Hello.
fn answer_router_connection(
    router_listener: &Listener,
    router_connection_token: ConnectionToken,
    router_script: RouterScript,
    request_stop: Option<&TransferStop>,
) -> RouterRequestKind {
    let mut router_connection = router_listener.accept().expect("accept the caller");
    let mut router_handshake = RouterHandshake::from_connection_token(router_connection_token);
    let hello_request: RouterRequest = router_connection.recv().expect("read the hello");

    let hello_result = match &router_script {
        RouterScript::RefuseVersion => RouterResult::Error(IpcErrorPayload {
            code: IpcErrorCode::UnsupportedVersion,
            message: VERSION_REFUSAL_SENTENCE.to_string(),
        }),
        RouterScript::AcceptAndAnswer(_) | RouterScript::RefuseHello => {
            match router_handshake.validate_request_kind(&hello_request.request_kind) {
                Ok(()) => build_hello_result("9.9.9"),
                Err(refusal) => RouterResult::Error(refusal),
            }
        }
    };
    router_connection
        .send(&RouterResponse {
            request_id: Some(hello_request.request_id),
            answer_result: hello_result,
        })
        .expect("send the hello reply");
    let router_request: RouterRequest = router_connection.recv().expect("read the request");
    if let Some(request_stop) = request_stop {
        request_stop.stop();
    }

    match (
        router_handshake.validate_request_kind(&router_request.request_kind),
        router_script,
    ) {
        (Ok(()), RouterScript::AcceptAndAnswer(router_result)) => {
            let reply_send = router_connection.send(&RouterResponse {
                request_id: Some(router_request.request_id),
                answer_result: router_result,
            });
            // A stop closes the caller's connection, so the reply may find no
            // reader.
            if request_stop.is_none() {
                reply_send.expect("send the request reply");
            }
        }
        (Ok(()), RouterScript::RefuseHello | RouterScript::RefuseVersion) => {
            panic!("a refused hello leaves the handshake closed")
        }
        (Err(_), RouterScript::RefuseVersion) => {}
        // A caller that stops at the refused Hello has already hung up.
        // This send's result is dropped.
        (Err(refusal), _) => {
            let _ = router_connection.send(&RouterResponse {
                request_id: Some(router_request.request_id),
                answer_result: RouterResult::Error(refusal),
            });
        }
    }
    close_connection_after_peer_hangs_up(router_connection);
    router_request.request_kind
}

/// Bind the router's address in `runtime_directory` and serve one caller as
/// [`answer_router_connection`] does for `router_script`, stopping
/// `request_stop` once the request behind the Hello is read. The endpoint file
/// carries the router's own token for [`RouterScript::AcceptAndAnswer`], and
/// another token for [`RouterScript::RefuseHello`]. The thread hands back the
/// kind of that request, with the router's listener, which still holds the
/// router's address.
fn spawn_router_stopping_at_request(
    runtime_directory: &Path,
    router_script: RouterScript,
    request_stop: Arc<TransferStop>,
) -> JoinHandle<(RouterRequestKind, Listener)> {
    let router_socket_address = compute_router_socket_address(runtime_directory);
    let router_listener = Listener::bind(&router_socket_address).expect("bind the stand-in router");
    let router_connection_token = ConnectionToken::generate();
    let advertised_connection_token = match router_script {
        RouterScript::RefuseHello => ConnectionToken::generate(),
        RouterScript::AcceptAndAnswer(_) | RouterScript::RefuseVersion => {
            router_connection_token.clone()
        }
    };
    EndpointFile {
        socket_address: router_socket_address,
        connection_token: advertised_connection_token,
        process_id: std::process::id(),
    }
    .write_to_path(&resolve_router_endpoint_path(runtime_directory))
    .expect("write the router endpoint file");
    std::thread::spawn(move || {
        let router_request_kind = answer_router_connection(
            &router_listener,
            router_connection_token,
            router_script,
            Some(&request_stop),
        );
        (router_request_kind, router_listener)
    })
}

/// The state of a folder with no waiting edit, mounted at `mount_path`.
fn build_test_folder_change(mount_path: &str) -> SessionFolderChange {
    SessionFolderChange {
        mount_path: Some(PathBuf::from(mount_path)),
        waiting_edits_change: WaitingEditsChange::Every {
            waiting_edits: Vec::new(),
        },
        is_server_reachable: true,
        folder_event: None,
    }
}

/// Bind the router's address in `runtime_directory` and serve one follow:
/// answer the Hello, answer the request behind it with each of
/// `follow_results`, then hang up when `should_hang_up`, and wait for the
/// caller to hang up otherwise. Hands back the kind of the request behind the
/// Hello.
fn spawn_followed_router(
    runtime_directory: &Path,
    follow_results: Vec<RouterResult>,
    should_hang_up: bool,
) -> JoinHandle<RouterRequestKind> {
    let router_listener = Listener::bind(&compute_router_socket_address(runtime_directory))
        .expect("bind the stand-in router");
    write_router_endpoint_file(runtime_directory, "secret");
    std::thread::spawn(move || {
        let mut router_connection = router_listener.accept().expect("accept the caller");
        let hello_request: RouterRequest = router_connection.recv().expect("read the hello");
        router_connection
            .send(&RouterResponse {
                request_id: Some(hello_request.request_id),
                answer_result: build_hello_result("9.9.9"),
            })
            .expect("send the hello reply");
        let follow_request: RouterRequest = router_connection.recv().expect("read the follow");
        for answer_result in follow_results {
            router_connection
                .send(&RouterResponse {
                    request_id: Some(follow_request.request_id),
                    answer_result,
                })
                .expect("send the change");
        }
        if !should_hang_up {
            close_connection_after_peer_hangs_up(router_connection);
        }
        follow_request.request_kind
    })
}

/// What following `desk` gives, with the mount path of each change it took.
/// The follow ends itself once it took `max_change_count` changes.
fn follow_test_folder(
    runtime_directory: &Path,
    max_change_count: usize,
) -> (Result<(), String>, Vec<Option<PathBuf>>) {
    let mut taken_mount_paths = Vec::new();
    let follow_result = follow_session_folder(
        runtime_directory,
        "desk",
        |_| true,
        |session_folder_change| {
            taken_mount_paths.push(session_folder_change.mount_path);
            taken_mount_paths.len() < max_change_count
        },
    );
    (
        follow_result.map_err(|follow_error| follow_error.to_string()),
        taken_mount_paths,
    )
}

#[test]
fn a_follow_hands_over_every_change_until_the_router_hangs_up() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_followed_router(
        runtime_directory.path(),
        vec![
            RouterResult::SessionFolderChanged(Box::new(build_test_folder_change("/a"))),
            RouterResult::SessionFolderChanged(Box::new(build_test_folder_change("/b"))),
        ],
        true,
    );

    let (follow_result, taken_mount_paths) = follow_test_folder(runtime_directory.path(), 9);

    assert!(follow_result.is_err());
    assert_eq!(
        taken_mount_paths,
        vec![Some(PathBuf::from("/a")), Some(PathBuf::from("/b"))]
    );
    assert_eq!(
        router_thread.join().expect("the stand-in router exits"),
        RouterRequestKind::FollowSessionFolder {
            server_reference: "desk".to_string()
        }
    );
}

/// A waiting edit `entry_number` of `notes.txt`.
fn build_test_waiting_edit(entry_number: u64) -> WaitingEdit {
    WaitingEdit {
        entry_number,
        path_names: vec!["notes.txt".to_string()],
        edit_revision: 3,
        edit_state: WaitingEditState::NeedsChoice,
    }
}

#[test]
fn a_follow_puts_the_edits_sent_ahead_of_a_change_into_that_change_only() {
    let runtime_directory = build_test_runtime_directory();
    let whole_state = SessionFolderChange {
        waiting_edits_change: WaitingEditsChange::Every {
            waiting_edits: vec![build_test_waiting_edit(3)],
        },
        ..build_test_folder_change("/a")
    };
    let router_thread = spawn_followed_router(
        runtime_directory.path(),
        vec![
            RouterResult::WaitingEditsPart(vec![build_test_waiting_edit(1)]),
            RouterResult::WaitingEditsPart(vec![build_test_waiting_edit(2)]),
            RouterResult::SessionFolderChanged(Box::new(whole_state.clone())),
            RouterResult::SessionFolderChanged(Box::new(whole_state.clone())),
        ],
        true,
    );
    let mut taken_changes = Vec::new();
    let follow_result = follow_session_folder(
        runtime_directory.path(),
        "desk",
        |_| true,
        |session_folder_change| {
            taken_changes.push(session_folder_change);
            true
        },
    );

    assert!(follow_result.is_err());
    assert_eq!(
        taken_changes,
        vec![
            SessionFolderChange {
                waiting_edits_change: WaitingEditsChange::Every {
                    waiting_edits: vec![
                        build_test_waiting_edit(1),
                        build_test_waiting_edit(2),
                        build_test_waiting_edit(3),
                    ],
                },
                ..build_test_folder_change("/a")
            },
            whole_state,
        ]
    );
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn a_follow_ends_and_hangs_up_once_its_caller_takes_no_more_changes() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_followed_router(
        runtime_directory.path(),
        vec![RouterResult::SessionFolderChanged(Box::new(
            build_test_folder_change("/a"),
        ))],
        false,
    );

    assert_eq!(
        follow_test_folder(runtime_directory.path(), 1),
        (Ok(()), vec![Some(PathBuf::from("/a"))])
    );
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn a_refused_follow_and_an_answer_of_another_kind_end_the_follow_with_their_text() {
    for (follow_answer, expected_text) in [
        (
            RouterResult::Error(IpcErrorPayload {
                code: IpcErrorCode::RequestFailed,
                message: "no saved server is named desk".to_string(),
            }),
            "no saved server is named desk",
        ),
        (
            RouterResult::Restarting,
            "the router answered with an unexpected Restarting reply",
        ),
    ] {
        let runtime_directory = build_test_runtime_directory();
        let router_thread =
            spawn_followed_router(runtime_directory.path(), vec![follow_answer], false);
        let (follow_result, taken_mount_paths) = follow_test_folder(runtime_directory.path(), 9);
        let follow_error_text = follow_result.expect_err("the follow ends with an error");
        assert!(
            follow_error_text.contains(expected_text),
            "{follow_error_text}"
        );
        assert_eq!(taken_mount_paths, Vec::new());
        router_thread.join().expect("the stand-in router exits");
    }
}

#[test]
fn a_follow_with_no_router_running_takes_nothing_and_starts_none() {
    let runtime_directory = build_test_runtime_directory();
    assert_eq!(
        follow_test_folder(runtime_directory.path(), 9),
        (Ok(()), Vec::new())
    );
    assert!(!resolve_router_endpoint_path(runtime_directory.path()).exists());
}

#[test]
fn a_closed_connection_ends_a_follow_that_waits_for_a_change() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_followed_router(
        runtime_directory.path(),
        vec![RouterResult::SessionFolderChanged(Box::new(
            build_test_folder_change("/a"),
        ))],
        false,
    );
    let (closer_sender, closer_receiver) = std::sync::mpsc::channel();
    let (change_sender, change_receiver) = std::sync::mpsc::channel();
    let followed_directory = runtime_directory.path().to_path_buf();
    let follow_thread = std::thread::spawn(move || {
        follow_session_folder(
            &followed_directory,
            "desk",
            |connection_closer| closer_sender.send(connection_closer).is_ok(),
            |session_folder_change| change_sender.send(session_folder_change).is_ok(),
        )
        .is_err()
    });
    change_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the follow takes the first change");

    closer_receiver
        .recv()
        .expect("the follow registers its connection")
        .close();

    assert!(follow_thread.join().expect("the follow thread ends"));
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn a_follow_whose_caller_ended_first_sends_nothing() {
    let runtime_directory = build_test_runtime_directory();
    let router_socket_address = compute_router_socket_address(runtime_directory.path());
    let router_listener = Listener::bind(&router_socket_address).expect("bind the stand-in router");
    write_router_endpoint_file(runtime_directory.path(), "secret");
    let router_thread = std::thread::spawn(move || {
        let mut router_connection = router_listener.accept().expect("accept the caller");
        router_connection.recv::<RouterRequest>().is_err()
    });

    let follow_result =
        follow_session_folder(runtime_directory.path(), "desk", |_| false, |_| true);

    assert_eq!(
        follow_result.map_err(|follow_error| follow_error.to_string()),
        Ok(())
    );
    assert!(router_thread.join().expect("the stand-in router exits"));
}

#[test]
fn an_answer_comes_back_exactly_as_the_router_sent_it() {
    let runtime_directory = build_test_runtime_directory();
    let sent_session_address = SessionAddress {
        session_id: SessionId::new(),
        session_name: "S-quiet-lake".to_string(),
        socket_address: "/nowhere.sock".to_string(),
        process_id: 4321,
    };
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![RouterScript::AcceptAndAnswer(RouterResult::Found(
            sent_session_address.clone(),
        ))],
    );

    let router_result = submit_router_request(
        runtime_directory.path(),
        RouterRequestKind::AttachLookup {
            session_selector: SessionSelector::SessionName("S-quiet-lake".to_string()),
        },
    )
    .expect("the exchange succeeds");

    assert_eq!(router_result, RouterResult::Found(sent_session_address));
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn a_router_refusing_the_token_of_two_endpoint_files_in_a_row_reports_the_refusal() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![RouterScript::RefuseHello, RouterScript::RefuseHello],
    );

    let router_request_error =
        submit_router_request(runtime_directory.path(), RouterRequestKind::RemoteStatus)
            .expect_err("both hellos are refused");

    let CliError::ConnectionTokenRefused {
        detail: error_detail,
    } = router_request_error
    else {
        panic!("expected ConnectionTokenRefused, got {router_request_error:?}");
    };
    assert_eq!(
        error_detail,
        "the token presented does not match the router's"
    );
    let (router_exit_sender, router_exit_receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || router_exit_sender.send(router_thread.join()));
    router_exit_receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("the stand-in router served the second connection")
        .expect("the stand-in router exits");
}

#[test]
fn a_request_refused_for_its_token_is_answered_once_the_router_advertises_its_own() {
    let runtime_directory = build_test_runtime_directory();
    let sent_session_address = SessionAddress {
        session_id: SessionId::new(),
        session_name: "S-quiet-lake".to_string(),
        socket_address: "/nowhere.sock".to_string(),
        process_id: 5000,
    };
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![
            RouterScript::RefuseHello,
            RouterScript::AcceptAndAnswer(RouterResult::Found(sent_session_address.clone())),
        ],
    );

    let router_result = submit_router_request(
        runtime_directory.path(),
        RouterRequestKind::AttachLookup {
            session_selector: SessionSelector::SessionName("S-quiet-lake".to_string()),
        },
    )
    .expect("the second hello presents the router's own token");

    assert_eq!(router_result, RouterResult::Found(sent_session_address));
    assert_eq!(
        router_thread.join().expect("the stand-in router exits"),
        RouterRequestKind::AttachLookup {
            session_selector: SessionSelector::SessionName("S-quiet-lake".to_string()),
        }
    );
}

#[test]
fn a_token_retry_hands_back_the_endpoint_file_its_second_run_used() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![
            RouterScript::RefuseHello,
            RouterScript::AcceptAndAnswer(build_remote_status_result(0)),
        ],
    );

    let (exchanged_router_endpoint, router_result) = run_router_exchange(
        runtime_directory.path(),
        None,
        None,
        |connection, router_endpoint| {
            exchange_router_request_on_connection(
                connection,
                router_endpoint,
                &RouterRequestKind::RemoteStatus,
                None,
            )
        },
    )
    .expect("the endpoint file is read")
    .expect("the stand-in router listens");

    assert_eq!(
        router_result.expect("the second run is answered"),
        build_remote_status_result(0)
    );
    assert_eq!(
        exchanged_router_endpoint,
        EndpointFile::load_from_path(&resolve_router_endpoint_path(runtime_directory.path()))
            .expect("the endpoint file the router wrote last is read")
    );
    assert_eq!(
        router_thread.join().expect("the stand-in router exits"),
        RouterRequestKind::RemoteStatus
    );
}

#[test]
fn a_restart_with_no_router_running_restarts_nothing() {
    let runtime_directory = build_test_runtime_directory();

    let router_restart =
        restart_running_router(runtime_directory.path(), build_test_answer_deadline())
            .expect("an empty runtime directory answers");

    assert_eq!(router_restart, RouterRestart::NotRunning);
    assert!(!resolve_router_endpoint_path(runtime_directory.path()).exists());
}

#[test]
fn a_restarting_reply_carries_the_process_image_the_hello_answer_named() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![RouterScript::AcceptAndAnswer(RouterResult::Restarting)],
    );

    let router_restart =
        restart_running_router(runtime_directory.path(), build_test_answer_deadline())
            .expect("the exchange succeeds");

    assert_eq!(
        router_restart,
        RouterRestart::Restarting {
            asked_process_image_id: Some(ProcessImageId::get_own()),
        }
    );
    assert_eq!(
        router_thread.join().expect("the stand-in router exits"),
        RouterRequestKind::Restart
    );
}

#[test]
fn a_restart_the_router_answers_nothing_to_by_the_deadline_is_unanswered_and_closes_the_connection()
{
    let runtime_directory = build_test_runtime_directory();
    let (router_thread, router_connection_token) = spawn_router_answering_no_request(
        runtime_directory.path(),
        Some(build_hello_result("9.9.9")),
    );

    let router_restart = restart_running_router(
        runtime_directory.path(),
        Instant::now() + Duration::from_millis(300),
    )
    .expect("the router takes the connection");

    assert_eq!(
        router_restart,
        RouterRestart::Unanswered {
            asked_process_image_id: Some(ProcessImageId::get_own()),
        }
    );
    assert_eq!(
        router_thread.join().expect("the stand-in router exits"),
        vec![
            RouterRequestKind::build_hello_request(
                MIN_ROUTER_PROTOCOL_VERSION,
                router_connection_token
            ),
            RouterRequestKind::Restart,
        ]
    );
}

#[test]
fn a_restart_whose_hello_gets_no_answer_by_the_deadline_writes_no_restart() {
    let runtime_directory = build_test_runtime_directory();
    let (router_thread, router_connection_token) =
        spawn_router_answering_no_request(runtime_directory.path(), None);

    let router_restart_error = restart_running_router(
        runtime_directory.path(),
        Instant::now() + Duration::from_millis(300),
    )
    .expect_err("the router answers no Hello");

    let CliError::RouterAnswerTimedOut = router_restart_error else {
        panic!("expected RouterAnswerTimedOut, got {router_restart_error:?}");
    };
    assert_eq!(
        router_thread.join().expect("the stand-in router exits"),
        vec![RouterRequestKind::build_hello_request(
            MIN_ROUTER_PROTOCOL_VERSION,
            router_connection_token
        )]
    );
}

#[test]
fn a_router_version_read_with_no_answer_by_the_deadline_is_a_router_answer_timeout() {
    let runtime_directory = build_test_runtime_directory();
    let (router_thread, router_connection_token) =
        spawn_router_answering_no_request(runtime_directory.path(), None);

    let router_version_error = find_running_router_version(
        runtime_directory.path(),
        Some(Instant::now() + Duration::from_millis(300)),
    )
    .expect_err("the router answers nothing");

    let CliError::RouterAnswerTimedOut = router_version_error else {
        panic!("expected RouterAnswerTimedOut, got {router_version_error:?}");
    };
    assert_eq!(
        router_thread.join().expect("the stand-in router exits"),
        vec![RouterRequestKind::build_hello_request(
            MIN_ROUTER_PROTOCOL_VERSION,
            router_connection_token
        )]
    );
}

#[test]
fn a_reply_that_answers_no_restart_is_reported_as_unexpected() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![RouterScript::AcceptAndAnswer(RouterResult::Tokens(
            Vec::new(),
        ))],
    );

    let router_restart_error =
        restart_running_router(runtime_directory.path(), build_test_answer_deadline())
            .expect_err("the reply answers no restart");

    let CliError::IpcUnavailable {
        detail: error_detail,
    } = router_restart_error
    else {
        panic!("expected IpcUnavailable, got {router_restart_error:?}");
    };
    assert_eq!(
        error_detail,
        "the router answered with an unexpected Tokens reply"
    );
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn a_refused_restart_reports_the_reason_the_router_gave() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![RouterScript::AcceptAndAnswer(RouterResult::Error(
            IpcErrorPayload {
                code: IpcErrorCode::RequestFailed,
                message: "the program file at /opt/koshi/koshi does not run".to_string(),
            },
        ))],
    );

    let router_restart_error =
        restart_running_router(runtime_directory.path(), build_test_answer_deadline())
            .expect_err("the restart is refused");

    let CliError::IpcUnavailable {
        detail: error_detail,
    } = router_restart_error
    else {
        panic!("expected IpcUnavailable, got {router_restart_error:?}");
    };
    assert_eq!(
        error_detail,
        "the program file at /opt/koshi/koshi does not run"
    );
    router_thread.join().expect("the stand-in router exits");
}

// --- Reading the remote access status ---------------------------------------

/// A remote-status answer reporting `remote_connection_count`, with
/// `0.0.0.0:7654` read from `/home/user/.config/koshi/koshi.kdl`, remote
/// access on and listening, and a fixed fingerprint.
fn build_remote_status_result(remote_connection_count: u32) -> RouterResult {
    RouterResult::RemoteStatus {
        remote_listen_address: Some(std::net::SocketAddr::from(([0, 0, 0, 0], 7654))),
        config_file_path: Some(PathBuf::from("/home/user/.config/koshi/koshi.kdl")),
        is_remote_access_enabled: true,
        is_listening: true,
        closed_reason: None,
        address_watch_error: None,
        certificate_fingerprint: Some("aa".repeat(32).into()),
        remote_connection_count,
        waiting_edit_counts: Some(Box::new([])),
    }
}

/// The status [`build_remote_status_result`] carries for
/// `remote_connection_count`.
fn build_expected_remote_access_status(remote_connection_count: usize) -> RemoteAccessStatus {
    RemoteAccessStatus {
        remote_listen_address: Some(std::net::SocketAddr::from(([0, 0, 0, 0], 7654))),
        config_file_path: Some(PathBuf::from("/home/user/.config/koshi/koshi.kdl")),
        is_remote_access_enabled: true,
        is_listening: true,
        closed_reason: None,
        address_watch_error: None,
        certificate_fingerprint: Some("aa".repeat(32)),
        remote_connection_count,
        waiting_edit_counts: Some(Vec::new()),
    }
}

#[test]
fn the_remote_access_status_comes_back_as_the_router_sent_it() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![RouterScript::AcceptAndAnswer(build_remote_status_result(3))],
    );

    assert_eq!(
        query_running_router_remote_status(runtime_directory.path(), build_test_answer_deadline(),),
        RunningRouterRemoteStatus::Answered(build_expected_remote_access_status(3))
    );
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn a_router_holding_no_such_connection_answers_a_count_of_zero() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![RouterScript::AcceptAndAnswer(build_remote_status_result(0))],
    );

    assert_eq!(
        query_running_router_remote_status(runtime_directory.path(), build_test_answer_deadline(),),
        RunningRouterRemoteStatus::Answered(build_expected_remote_access_status(0))
    );
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn no_running_router_reports_nothing_running_rather_than_a_status() {
    let runtime_directory = build_test_runtime_directory();

    assert_eq!(
        query_running_router_remote_status(runtime_directory.path(), build_test_answer_deadline(),),
        RunningRouterRemoteStatus::NotRunning
    );
    assert!(!resolve_router_endpoint_path(runtime_directory.path()).exists());
}

#[test]
fn a_router_of_koshi_0_4_0_reads_as_a_previous_release() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_previous_release_router(
        runtime_directory.path(),
        "k7QxSecret",
        vec![vec![
            PREVIOUS_RELEASE_MALFORMED_REQUEST_ANSWER_TEXT.to_string()
        ]],
    );

    assert_eq!(
        query_running_router_remote_status(runtime_directory.path(), build_test_answer_deadline(),),
        RunningRouterRemoteStatus::PreviousRelease
    );
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn any_other_refusal_of_the_status_carries_the_sentence_the_router_gave() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![RouterScript::AcceptAndAnswer(RouterResult::Error(
            IpcErrorPayload {
                code: IpcErrorCode::MalformedRequest,
                message: "the bytes received are not a request this build can read".to_string(),
            },
        ))],
    );

    assert_eq!(
        query_running_router_remote_status(runtime_directory.path(), build_test_answer_deadline(),),
        RunningRouterRemoteStatus::NoAnswer {
            error_detail: "the bytes received are not a request this build can read".to_string(),
            router_process_id: Some(std::process::id()),
        }
    );
    router_thread.join().expect("the stand-in router exits");
}

/// A refusal goes straight to the terminal, so the characters a terminal acts
/// on are removed before any caller reports it.
#[test]
fn a_refusal_loses_what_a_terminal_would_act_on() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![RouterScript::AcceptAndAnswer(RouterResult::Error(
            IpcErrorPayload {
                code: IpcErrorCode::MalformedRequest,
                message: "\u{1b}[2Jthe bytes\u{7f} are not a request".to_string(),
            },
        ))],
    );

    assert_eq!(
        query_running_router_remote_status(runtime_directory.path(), build_test_answer_deadline(),),
        RunningRouterRemoteStatus::NoAnswer {
            error_detail: "[2Jthe bytes are not a request".to_string(),
            router_process_id: Some(std::process::id()),
        }
    );
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn a_router_that_answers_nothing_by_the_deadline_reports_no_answer() {
    let runtime_directory = build_test_runtime_directory();
    let (router_thread, router_connection_token) =
        spawn_router_answering_no_request(runtime_directory.path(), None);

    assert_eq!(
        query_running_router_remote_status(
            runtime_directory.path(),
            Instant::now() + Duration::from_millis(300),
        ),
        RunningRouterRemoteStatus::NoAnswer {
            error_detail: "IPC unavailable: the router did not answer in time".to_string(),
            router_process_id: Some(std::process::id()),
        }
    );
    assert_eq!(
        router_thread.join().expect("the stand-in router exits"),
        vec![
            RouterRequestKind::build_hello_request(
                MIN_ROUTER_PROTOCOL_VERSION,
                router_connection_token
            ),
            RouterRequestKind::RemoteStatus,
        ]
    );
}

#[test]
fn a_router_that_answers_the_hello_and_no_count_by_the_deadline_reports_no_answer() {
    let runtime_directory = build_test_runtime_directory();
    let (router_thread, router_connection_token) = spawn_router_answering_no_request(
        runtime_directory.path(),
        Some(build_hello_result(env!("CARGO_PKG_VERSION"))),
    );

    assert_eq!(
        query_running_router_remote_status(
            runtime_directory.path(),
            Instant::now() + Duration::from_millis(300),
        ),
        RunningRouterRemoteStatus::NoAnswer {
            error_detail: "IPC unavailable: the router did not answer in time".to_string(),
            router_process_id: Some(std::process::id()),
        }
    );
    assert_eq!(
        router_thread.join().expect("the stand-in router exits"),
        vec![
            RouterRequestKind::build_hello_request(
                MIN_ROUTER_PROTOCOL_VERSION,
                router_connection_token
            ),
            RouterRequestKind::RemoteStatus,
        ]
    );
}

#[test]
fn a_reply_that_answers_no_count_is_reported_as_unexpected() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![RouterScript::AcceptAndAnswer(RouterResult::Tokens(
            Vec::new(),
        ))],
    );

    assert_eq!(
        query_running_router_remote_status(runtime_directory.path(), build_test_answer_deadline(),),
        RunningRouterRemoteStatus::NoAnswer {
            error_detail: "IPC unavailable: the router answered with an unexpected Tokens reply"
                .to_string(),
            router_process_id: Some(std::process::id()),
        }
    );
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn a_router_that_hangs_up_and_leaves_no_endpoint_file_reports_no_process_id() {
    let runtime_directory = build_test_runtime_directory();
    let router_socket_address = compute_router_socket_address(runtime_directory.path());
    let router_listener = Listener::bind(&router_socket_address).expect("bind the stand-in router");
    let router_endpoint_path = resolve_router_endpoint_path(runtime_directory.path());
    EndpointFile {
        socket_address: router_socket_address,
        connection_token: ConnectionToken::generate(),
        process_id: std::process::id(),
    }
    .write_to_path(&router_endpoint_path)
    .expect("write the router endpoint file");
    let router_thread = std::thread::spawn(move || {
        let mut router_connection = router_listener.accept().expect("accept the caller");
        let hello_request: RouterRequest = router_connection.recv().expect("read the hello");
        router_connection
            .send(&RouterResponse {
                request_id: Some(hello_request.request_id),
                answer_result: build_hello_result("9.9.9"),
            })
            .expect("send the hello reply");
        let _router_request: RouterRequest = router_connection.recv().expect("read the request");
        std::fs::remove_file(&router_endpoint_path).expect("remove the router endpoint file");
    });

    let running_router_remote_status =
        query_running_router_remote_status(runtime_directory.path(), build_test_answer_deadline());

    assert_eq!(
        running_router_remote_status,
        RunningRouterRemoteStatus::NoAnswer {
            error_detail: build_ipc_unavailable_error(IpcError::Disconnected).to_string(),
            router_process_id: None,
        }
    );
    router_thread.join().expect("the stand-in router exits");
}

/// Bind the router's address in `runtime_directory`, write the endpoint file
/// advertising it, and on a thread of its own accept `connection_count`
/// callers one after another, reading each one's Hello and closing its
/// connection with nothing written.
fn spawn_router_closing_before_hello_answer(
    runtime_directory: &Path,
    connection_count: usize,
) -> JoinHandle<()> {
    let router_socket_address = compute_router_socket_address(runtime_directory);
    let router_listener = Listener::bind(&router_socket_address).expect("bind the stand-in router");
    EndpointFile {
        socket_address: router_socket_address,
        connection_token: ConnectionToken::generate(),
        process_id: std::process::id(),
    }
    .write_to_path(&resolve_router_endpoint_path(runtime_directory))
    .expect("write the router endpoint file");
    std::thread::spawn(move || {
        for _ in 0..connection_count {
            let mut router_connection = router_listener.accept().expect("accept the caller");
            let _hello_request: RouterRequest = router_connection.recv().expect("read the hello");
        }
    })
}

#[test]
fn a_router_that_closes_the_connection_before_its_hello_answer_reads_as_no_router() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_router_closing_before_hello_answer(runtime_directory.path(), 4);

    let router_result = exchange_router_request(
        runtime_directory.path(),
        &RouterRequestKind::RemoteStatus,
        None,
    )
    .expect("a closed connection is no failure");
    let router_hello_answer = find_running_router_hello_answer(runtime_directory.path(), None)
        .expect("a closed connection is no failure");
    let router_restart =
        restart_running_router(runtime_directory.path(), build_test_answer_deadline())
            .expect("a closed connection is no failure");
    let running_router_remote_status =
        query_running_router_remote_status(runtime_directory.path(), build_test_answer_deadline());

    assert_eq!(router_result, None);
    assert_eq!(router_hello_answer, None);
    assert_eq!(router_restart, RouterRestart::NotRunning);
    assert_eq!(
        running_router_remote_status,
        RunningRouterRemoteStatus::NotRunning
    );
    router_thread.join().expect("the stand-in router exits");
}

/// The Hello answer a stand-in router sends: this build's control-plane
/// version, `reported_version` as the build it reports, and
/// [`ProcessImageId::get_own`] as its process image.
fn build_hello_result(reported_version: &str) -> RouterResult {
    RouterResult::Hello {
        protocol_version: ROUTER_PROTOCOL_VERSION,
        build_version: reported_version.to_string(),
        process_image_id: Some(ProcessImageId::get_own()),
    }
}

/// Serve one Hello-only connection as a router would: bind the router's
/// address, write the endpoint file advertising it, accept one caller, and
/// answer its Hello with `hello_result`. A Hello carrying the wrong token is
/// answered with the handshake's own refusal instead. The thread ends when the
/// caller hangs up.
fn spawn_fake_router_for_hello(
    runtime_directory: &Path,
    hello_result: RouterResult,
) -> JoinHandle<()> {
    let router_connection_token = ConnectionToken::generate();
    let router_socket_address = compute_router_socket_address(runtime_directory);
    let router_listener = Listener::bind(&router_socket_address).expect("bind the stand-in router");
    EndpointFile {
        socket_address: router_socket_address,
        connection_token: router_connection_token.clone(),
        process_id: std::process::id(),
    }
    .write_to_path(&resolve_router_endpoint_path(runtime_directory))
    .expect("write the router endpoint file");

    std::thread::spawn(move || {
        answer_router_hello(&router_listener, router_connection_token, hello_result);
    })
}

/// Accept one caller on `router_listener` and answer its Hello with
/// `hello_result`. A Hello that does not carry `router_connection_token` is
/// answered with the handshake's own refusal instead. Returns when the caller
/// hangs up.
fn answer_router_hello(
    router_listener: &Listener,
    router_connection_token: ConnectionToken,
    hello_result: RouterResult,
) {
    let mut router_connection = router_listener.accept().expect("accept the caller");
    let mut router_handshake = RouterHandshake::from_connection_token(router_connection_token);
    let hello_request: RouterRequest = router_connection.recv().expect("read the hello");
    let hello_answer_result =
        match router_handshake.validate_request_kind(&hello_request.request_kind) {
            Ok(()) => hello_result,
            Err(refusal) => RouterResult::Error(refusal),
        };
    router_connection
        .send(&RouterResponse {
            request_id: Some(hello_request.request_id),
            answer_result: hello_answer_result,
        })
        .expect("send the hello reply");
    close_connection_after_peer_hangs_up(router_connection);
}

#[test]
fn the_running_routers_version_is_read_from_its_hello() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread =
        spawn_fake_router_for_hello(runtime_directory.path(), build_hello_result("9.9.9"));

    let router_version =
        find_running_router_version(runtime_directory.path(), None).expect("the exchange succeeds");

    assert_eq!(router_version, Some("9.9.9".to_string()));
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn start_router_gives_the_version_of_a_router_that_already_answers() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread =
        spawn_fake_router_for_hello(runtime_directory.path(), build_hello_result("9.9.9"));

    let router_version = start_router(runtime_directory.path()).expect("the router answers");

    assert_eq!(router_version, "9.9.9");
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn start_router_gives_the_version_of_a_router_that_listens_before_it_writes_its_endpoint_file() {
    // The first Hello carries the token of the endpoint file the router before
    // this one wrote. This router refuses that token, writes its own endpoint
    // file 200 ms later, and answers the next Hello.
    let runtime_directory = build_test_runtime_directory();
    write_router_endpoint_file(runtime_directory.path(), OLD_CONNECTION_TOKEN);
    let router_listener = Listener::bind(&compute_router_socket_address(runtime_directory.path()))
        .expect("bind the stand-in router");
    let advertising_router_directory = runtime_directory.path().to_path_buf();
    let router_thread = std::thread::spawn(move || {
        let router_connection_token = ConnectionToken::from_secret(NEW_CONNECTION_TOKEN);
        answer_router_hello(
            &router_listener,
            router_connection_token.clone(),
            build_hello_result("9.9.9"),
        );
        std::thread::sleep(Duration::from_millis(200));
        write_router_endpoint_file(&advertising_router_directory, NEW_CONNECTION_TOKEN);
        answer_router_hello(
            &router_listener,
            router_connection_token,
            build_hello_result("9.9.9"),
        );
    });

    let router_version =
        start_router(runtime_directory.path()).expect("the second hello is answered");

    assert_eq!(router_version, "9.9.9");
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn a_router_hello_with_an_empty_build_version_reports_an_empty_version() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread =
        spawn_fake_router_for_hello(runtime_directory.path(), build_hello_result(""));

    let router_version =
        find_running_router_version(runtime_directory.path(), None).expect("the exchange succeeds");

    assert_eq!(router_version, Some(String::new()));
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn a_router_settling_outside_the_control_plane_range_stops_the_exchange() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_fake_router_for_hello(
        runtime_directory.path(),
        RouterResult::Hello {
            protocol_version: 5,
            build_version: "9.9.9".to_string(),
            process_image_id: Some(ProcessImageId::get_own()),
        },
    );

    let router_version_error = find_running_router_version(runtime_directory.path(), None)
        .expect_err("5 is outside the 3 to 4");

    let CliError::IpcUnavailable {
        detail: error_detail,
    } = router_version_error
    else {
        panic!("expected IpcUnavailable, got {router_version_error:?}");
    };
    assert_eq!(
        error_detail,
        "the router settled on control-plane protocol version 5, which is outside the 3 to 4 \
         this koshi asked for"
    );
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn a_router_refusing_the_hello_reports_the_sentence_it_sent() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_fake_router_for_hello(
        runtime_directory.path(),
        RouterResult::Error(IpcErrorPayload {
            code: IpcErrorCode::MalformedRequest,
            message: "the bytes received are not a request".to_string(),
        }),
    );

    let router_version_error = find_running_router_version(runtime_directory.path(), None)
        .expect_err("a refused hello opens nothing");

    let CliError::IpcUnavailable {
        detail: error_detail,
    } = router_version_error
    else {
        panic!("expected IpcUnavailable, got {router_version_error:?}");
    };
    assert_eq!(error_detail, "the bytes received are not a request");
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn a_router_answering_no_hello_at_all_reports_the_reply_that_arrived() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread =
        spawn_fake_router_for_hello(runtime_directory.path(), RouterResult::Restarting);

    let router_version_error = find_running_router_version(runtime_directory.path(), None)
        .expect_err("a Restarting is not a Hello");

    let CliError::IpcUnavailable {
        detail: error_detail,
    } = router_version_error
    else {
        panic!("expected IpcUnavailable, got {router_version_error:?}");
    };
    assert_eq!(
        error_detail,
        "the router answered with an unexpected Restarting reply"
    );
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn no_running_router_yields_no_version() {
    let runtime_directory = build_test_runtime_directory();
    assert_eq!(
        find_running_router_version(runtime_directory.path(), None)
            .expect("a missing router is not an error"),
        None
    );
}

// --- Making a session -------------------------------------------------------

#[test]
fn session_variables_over_the_limit_are_refused_and_at_the_limit_pass() {
    let variables_of = |value_byte_count: usize| {
        vec![(
            OsString::from("A"),
            OsString::from("x".repeat(value_byte_count)),
        )]
    };
    let runtime_directory = Path::new("/tmp/koshi-1000");

    let at_limit = build_session_variables(
        variables_of(MAX_SESSION_ENVIRONMENT_BYTE_COUNT - 1),
        runtime_directory,
    );
    let over_limit = build_session_variables(
        variables_of(MAX_SESSION_ENVIRONMENT_BYTE_COUNT),
        runtime_directory,
    );

    assert_eq!(at_limit.map(|variables| variables.0.len()).ok(), Some(1));
    let CliError::IpcUnavailable { detail } = over_limit.expect_err("over the limit") else {
        panic!("expected IpcUnavailable");
    };
    assert_eq!(
        detail,
        "no session was started: the environment of this command holds 3145729 bytes, and a \
         session takes at most 3145728. Unset the large variables, then run the command again"
    );
}

/// The create request [`request_new_session`] sends for `profile_name` and
/// `is_other_user_access_allowed`, from this test process's directory and
/// environment, with `is_claim_required`.
fn build_expected_create_session_request(
    runtime_directory: &Path,
    profile_name: Option<&str>,
    is_other_user_access_allowed: Option<bool>,
    is_claim_required: Option<bool>,
) -> RouterRequestKind {
    RouterRequestKind::CreateSession {
        profile: profile_name.map(str::to_string),
        working_directory: Some(
            std::env::current_dir().expect("this test process has a directory"),
        ),
        is_other_user_access_allowed,
        environment: Some(SessionVariables(remove_pane_variables(
            std::env::vars_os(),
            runtime_directory,
        ))),
        is_claim_required,
    }
}

#[test]
fn a_create_sends_this_directory_and_hands_back_the_id_the_router_made() {
    let runtime_directory = build_test_runtime_directory();
    let created_session_id = SessionId::new();
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![RouterScript::AcceptAndAnswer(RouterResult::Created(
            SessionAddress {
                session_id: created_session_id,
                session_name: "S-quiet-lake".to_string(),
                socket_address: "/nowhere.sock".to_string(),
                process_id: 4321,
            },
        ))],
    );

    let returned_session_id =
        request_new_session(runtime_directory.path(), None, None).expect("the create succeeds");

    assert_eq!(returned_session_id, created_session_id);
    assert_eq!(
        router_thread.join().expect("the stand-in router exits"),
        build_expected_create_session_request(runtime_directory.path(), None, None, None)
    );
}

#[test]
fn a_claimed_create_stopped_after_it_was_written_closes_its_connection_and_fails() {
    let runtime_directory = build_test_runtime_directory();
    let request_stop = Arc::new(TransferStop::default());
    let router_thread = spawn_router_stopping_at_request(
        runtime_directory.path(),
        RouterScript::AcceptAndAnswer(RouterResult::Created(SessionAddress {
            session_id: SessionId::new(),
            session_name: "S-quiet-lake".to_string(),
            socket_address: "/nowhere.sock".to_string(),
            process_id: 4321,
        })),
        Arc::clone(&request_stop),
    );

    let stopped_create = request_claimed_session(runtime_directory.path(), &request_stop);

    let Err(CliError::IpcUnavailable { .. }) = stopped_create else {
        panic!("a create stopped after it was written reads no answer");
    };
    let (router_request_kind, _router_listener) =
        router_thread.join().expect("the stand-in router exits");
    assert_eq!(
        router_request_kind,
        build_expected_create_session_request(runtime_directory.path(), None, None, Some(true))
    );
}

#[test]
fn a_claimed_create_the_router_refused_is_not_sent_again_after_a_stop() {
    let runtime_directory = build_test_runtime_directory();
    let request_stop = Arc::new(TransferStop::default());
    let router_thread = spawn_router_stopping_at_request(
        runtime_directory.path(),
        RouterScript::RefuseHello,
        Arc::clone(&request_stop),
    );
    let caller_runtime_directory = runtime_directory.path().to_path_buf();
    let caller_request_stop = Arc::clone(&request_stop);
    let caller_thread = std::thread::spawn(move || {
        request_claimed_session(&caller_runtime_directory, &caller_request_stop)
            .map(|(session_id, _session_claim)| session_id)
    });

    let (router_request_kind, _router_listener) =
        router_thread.join().expect("the stand-in router exits");
    let stopped_at = Instant::now();
    assert_eq!(
        router_request_kind,
        build_expected_create_session_request(runtime_directory.path(), None, None, Some(true))
    );
    // The endpoint file keeps the refused token, so only the stop ends the
    // caller's wait for another one.
    let Err(CliError::Runtime { detail }) = caller_thread.join().expect("the caller ends") else {
        panic!("a stopped create is not sent again");
    };
    assert_eq!(detail, "the request was stopped before it was sent");
    assert!(stopped_at.elapsed() < REFUSED_TOKEN_ADVERTISE_WAIT_DURATION / 2);
}

/// Bind the router's address in `runtime_directory`, write the endpoint file
/// advertising it, and serve one caller on a thread of its own: answer its
/// Hello with `hello_result`, answer a `CreateSession` with `Created` naming
/// `created_session_id`, answer nothing else, and read every request until the
/// caller closes the connection or an answer cannot be written to it. Hands
/// back the kind of each request read.
fn spawn_router_answering_create(
    runtime_directory: &Path,
    hello_result: RouterResult,
    created_session_id: SessionId,
) -> JoinHandle<Vec<RouterRequestKind>> {
    let router_listener = Listener::bind(&compute_router_socket_address(runtime_directory))
        .expect("bind the stand-in router");
    write_router_endpoint_file(runtime_directory, "secret");
    std::thread::spawn(move || {
        let mut router_connection = router_listener.accept().expect("accept the caller");
        let mut request_kinds = Vec::new();
        while let Ok(router_request) = router_connection.recv::<RouterRequest>() {
            let answer_result = match &router_request.request_kind {
                RouterRequestKind::Hello { .. } => Some(hello_result.clone()),
                RouterRequestKind::CreateSession { .. } => {
                    Some(RouterResult::Created(SessionAddress {
                        session_id: created_session_id,
                        session_name: "S-quiet-lake".to_string(),
                        socket_address: "/nowhere.sock".to_string(),
                        process_id: 4321,
                    }))
                }
                _ => None,
            };
            request_kinds.push(router_request.request_kind);
            let Some(answer_result) = answer_result else {
                continue;
            };
            let send_result = router_connection.send(&RouterResponse {
                request_id: Some(router_request.request_id),
                answer_result,
            });
            if send_result.is_err() {
                break;
            }
        }
        request_kinds
    })
}

/// The kinds of requests a caller writes for a claimed create of
/// `created_session_id`, then `trailing_request_kinds`: the Hello, with the
/// token the stand-in router advertises, and the create.
fn build_expected_claimed_create_requests(
    runtime_directory: &Path,
    trailing_request_kinds: Vec<RouterRequestKind>,
) -> Vec<RouterRequestKind> {
    let mut request_kinds = vec![
        RouterRequestKind::build_hello_request(
            CLAIMED_SESSION_PROTOCOL_VERSION,
            ConnectionToken::from_secret("secret"),
        ),
        build_expected_create_session_request(runtime_directory, None, None, Some(true)),
    ];
    request_kinds.extend(trailing_request_kinds);
    request_kinds
}

#[test]
fn a_claimed_create_hands_back_the_id_and_the_claim_writes_claim_session_before_the_close() {
    let runtime_directory = build_test_runtime_directory();
    let created_session_id = SessionId::new();
    let router_thread = spawn_router_answering_create(
        runtime_directory.path(),
        build_hello_result("9.9.9"),
        created_session_id,
    );

    let (returned_session_id, session_claim) =
        request_claimed_session(runtime_directory.path(), &TransferStop::default())
            .expect("the create succeeds");
    session_claim.claim().expect("the claim is written");

    assert_eq!(returned_session_id, created_session_id);
    assert_eq!(
        router_thread.join().expect("the stand-in router exits"),
        build_expected_claimed_create_requests(
            runtime_directory.path(),
            vec![RouterRequestKind::ClaimSession {
                session_id: created_session_id
            }]
        )
    );
}

#[test]
fn a_claimed_create_dropped_unclaimed_closes_its_connection_with_no_claim() {
    let runtime_directory = build_test_runtime_directory();
    let created_session_id = SessionId::new();
    let router_thread = spawn_router_answering_create(
        runtime_directory.path(),
        build_hello_result("9.9.9"),
        created_session_id,
    );

    let (_, session_claim) =
        request_claimed_session(runtime_directory.path(), &TransferStop::default())
            .expect("the create succeeds");
    drop(session_claim);

    assert_eq!(
        router_thread.join().expect("the stand-in router exits"),
        build_expected_claimed_create_requests(runtime_directory.path(), Vec::new())
    );
}

#[test]
fn a_claimed_create_to_a_router_speaking_only_3_asks_for_4_and_names_restart_servers() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_router_answering_create(
        runtime_directory.path(),
        RouterResult::Error(IpcErrorPayload {
            code: IpcErrorCode::UnsupportedVersion,
            message: VERSION_REFUSAL_SENTENCE.to_string(),
        }),
        SessionId::new(),
    );

    let Err(claim_error) =
        request_claimed_session(runtime_directory.path(), &TransferStop::default())
    else {
        panic!("the router refuses the Hello");
    };

    let CliError::ProtocolVersionRefused { detail } = claim_error else {
        panic!("expected ProtocolVersionRefused, got {claim_error:?}");
    };
    assert_eq!(
        detail,
        format!(
            "{VERSION_REFUSAL_SENTENCE}. It runs a koshi older than {} that cannot restart into it. To recover, run: koshi restart-servers",
            env!("CARGO_PKG_VERSION")
        )
    );
    assert_eq!(
        router_thread.join().expect("the stand-in router exits"),
        build_expected_claimed_create_requests(runtime_directory.path(), Vec::new())
    );
}

#[test]
fn a_refused_create_sends_its_profile_and_other_users_answer_and_reports_the_reason() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![RouterScript::AcceptAndAnswer(RouterResult::Error(
            IpcErrorPayload {
                code: IpcErrorCode::RequestFailed,
                message: "the profile named is not one this koshi.kdl declares".to_string(),
            },
        ))],
    );

    let session_creation_error =
        request_new_session(runtime_directory.path(), Some("desk"), Some(true))
            .expect_err("the create is refused");

    let CliError::IpcUnavailable {
        detail: error_detail,
    } = session_creation_error
    else {
        panic!("expected IpcUnavailable, got {session_creation_error:?}");
    };
    assert_eq!(
        error_detail,
        "the profile named is not one this koshi.kdl declares"
    );
    assert_eq!(
        router_thread.join().expect("the stand-in router exits"),
        build_expected_create_session_request(
            runtime_directory.path(),
            Some("desk"),
            Some(true),
            None
        )
    );
}

#[test]
fn a_reply_that_creates_nothing_names_what_the_router_answered() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![RouterScript::AcceptAndAnswer(RouterResult::Tokens(
            Vec::new(),
        ))],
    );

    let session_creation_error = request_new_session(runtime_directory.path(), None, None)
        .expect_err("the reply creates no session");

    let CliError::IpcUnavailable {
        detail: error_detail,
    } = session_creation_error
    else {
        panic!("expected IpcUnavailable, got {session_creation_error:?}");
    };
    assert_eq!(
        error_detail,
        "the router answered with an unexpected Tokens reply"
    );
    assert_eq!(
        router_thread.join().expect("the stand-in router exits"),
        build_expected_create_session_request(runtime_directory.path(), None, None, None)
    );
}

/// The token a test's caller connected under, which the wait watches for a
/// change.
const OLD_CONNECTION_TOKEN: &str = "the token this caller connected under";

/// The token the image replacing the server mints when it binds again.
const NEW_CONNECTION_TOKEN: &str = "the token the new image minted";

#[test]
fn wait_for_router_restart_ends_on_a_router_advertising_another_token() {
    let runtime_directory = build_test_runtime_directory();
    write_router_endpoint_file(runtime_directory.path(), NEW_CONNECTION_TOKEN);

    assert!(wait_for_router_restart(
        runtime_directory.path(),
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        Instant::now(),
        None,
    ));
}

#[test]
fn wait_for_router_restart_ends_on_a_router_file_this_build_cannot_read() {
    let runtime_directory = build_test_runtime_directory();
    let router_endpoint_path = resolve_router_endpoint_path(runtime_directory.path());
    std::fs::write(&router_endpoint_path, b"{\"router_socket\": 7}")
        .expect("write a router file of another build");

    assert!(wait_for_router_restart(
        runtime_directory.path(),
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        Instant::now(),
        None,
    ));
}

#[test]
fn wait_for_router_restart_gives_up_at_the_deadline_on_the_same_token_or_no_file() {
    let runtime_directory = build_test_runtime_directory();

    assert!(!wait_for_router_restart(
        runtime_directory.path(),
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        Instant::now(),
        None,
    ));
    write_router_endpoint_file(runtime_directory.path(), OLD_CONNECTION_TOKEN);
    assert!(!wait_for_router_restart(
        runtime_directory.path(),
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        Instant::now(),
        None,
    ));
}

#[test]
fn wait_for_router_restart_outlasts_its_deadline_while_an_update_holds_the_lock() {
    // The update lock is held and the deadline has passed. The router comes
    // back under a new token 200 ms after the wait starts.
    let runtime_directory = build_test_runtime_directory();
    write_router_endpoint_file(runtime_directory.path(), OLD_CONNECTION_TOKEN);
    let update_lock_file = hold_update_lock(runtime_directory.path());
    let wait_started_at = Instant::now();
    let restarting_router_directory = runtime_directory.path().to_path_buf();
    let restarting_router = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        write_router_endpoint_file(&restarting_router_directory, NEW_CONNECTION_TOKEN);
    });

    let has_router_restarted = wait_for_router_restart(
        runtime_directory.path(),
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        Instant::now(),
        None,
    );
    let wait_duration = wait_started_at.elapsed();

    restarting_router
        .join()
        .expect("the router restart thread ends");
    drop(update_lock_file);
    assert!(has_router_restarted);
    assert!(wait_duration >= Duration::from_millis(200));
}

#[test]
fn wait_for_router_restart_gives_up_past_its_deadline_once_the_update_releases_the_lock() {
    // The deadline has passed and the router keeps its token. The update lock
    // is released 200 ms after the wait starts.
    let runtime_directory = build_test_runtime_directory();
    write_router_endpoint_file(runtime_directory.path(), OLD_CONNECTION_TOKEN);
    let update_lock_file = hold_update_lock(runtime_directory.path());
    let wait_started_at = Instant::now();
    let finishing_update = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        drop(update_lock_file);
    });

    let has_router_restarted = wait_for_router_restart(
        runtime_directory.path(),
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        Instant::now(),
        None,
    );
    let wait_duration = wait_started_at.elapsed();

    finishing_update.join().expect("the update thread ends");
    assert!(!has_router_restarted);
    assert!(wait_duration >= Duration::from_millis(200));
}

#[test]
fn wait_for_router_restart_ends_at_once_on_a_set_stop_flag_before_its_deadline() {
    let runtime_directory = build_test_runtime_directory();
    write_router_endpoint_file(runtime_directory.path(), OLD_CONNECTION_TOKEN);
    let stop_flag = AtomicBool::new(true);
    let wait_started_at = Instant::now();

    let has_router_restarted = wait_for_router_restart(
        runtime_directory.path(),
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        wait_started_at + RESTART_WINDOW_DURATION,
        Some(&stop_flag),
    );

    assert!(!has_router_restarted);
    assert!(wait_started_at.elapsed() < Duration::from_secs(1));
}

#[test]
fn wait_for_router_restart_ends_at_once_on_a_set_stop_flag_while_an_update_holds_the_lock() {
    // The deadline has passed and the router keeps its token. The update lock
    // is released 2 s after the wait starts.
    let runtime_directory = build_test_runtime_directory();
    write_router_endpoint_file(runtime_directory.path(), OLD_CONNECTION_TOKEN);
    let update_lock_file = hold_update_lock(runtime_directory.path());
    let stop_flag = AtomicBool::new(true);
    let wait_started_at = Instant::now();
    let finishing_update = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        drop(update_lock_file);
    });

    let has_router_restarted = wait_for_router_restart(
        runtime_directory.path(),
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        wait_started_at,
        Some(&stop_flag),
    );
    let wait_duration = wait_started_at.elapsed();

    finishing_update.join().expect("the update thread ends");
    assert!(!has_router_restarted);
    assert!(wait_duration < Duration::from_secs(1));
}

#[test]
fn a_router_refusing_as_restarting_is_not_waited_for_once_the_stop_flag_is_set() {
    let runtime_directory = build_test_runtime_directory();
    write_router_endpoint_file(runtime_directory.path(), OLD_CONNECTION_TOKEN);
    let router_endpoint =
        EndpointFile::load_from_path(&resolve_router_endpoint_path(runtime_directory.path()))
            .expect("read the router endpoint file");
    let restarting_refusal = Ok(RouterResult::Error(IpcErrorPayload {
        code: IpcErrorCode::RequestFailed,
        message: ROUTER_RESTARTING_MESSAGE.to_string(),
    }));
    let stop_flag = AtomicBool::new(true);
    let wait_started_at = Instant::now();

    let should_ask_again = wait_for_refusing_router(
        runtime_directory.path(),
        &router_endpoint,
        &restarting_refusal,
        Some(&stop_flag),
    );

    assert!(should_ask_again);
    assert!(wait_started_at.elapsed() < Duration::from_secs(1));
}

/// The sentence a stand-in router refuses this build's protocol version with.
const VERSION_REFUSAL_SENTENCE: &str =
    "this router speaks protocol 3 to 4; the caller asked for 5 to 6";

#[test]
fn a_router_refusing_this_builds_protocol_version_is_asked_again_once_it_restarts() {
    let runtime_directory = build_test_runtime_directory();
    let sent_session_address = SessionAddress {
        session_id: SessionId::new(),
        session_name: "S-quiet-lake".to_string(),
        socket_address: "/nowhere.sock".to_string(),
        process_id: 4321,
    };
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![
            RouterScript::RefuseVersion,
            RouterScript::AcceptAndAnswer(RouterResult::Found(sent_session_address.clone())),
        ],
    );

    let router_result = submit_router_request(
        runtime_directory.path(),
        RouterRequestKind::AttachLookup {
            session_selector: SessionSelector::SessionName("S-quiet-lake".to_string()),
        },
    )
    .expect("the restarted router answers");

    assert_eq!(router_result, RouterResult::Found(sent_session_address));
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn a_lookup_refused_while_the_router_restarts_is_asked_again_of_the_restarted_router() {
    let runtime_directory = build_test_runtime_directory();
    let sent_session_address = SessionAddress {
        session_id: SessionId::new(),
        session_name: "S-quiet-lake".to_string(),
        socket_address: "/nowhere.sock".to_string(),
        process_id: 5000,
    };
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![
            RouterScript::AcceptAndAnswer(RouterResult::Error(IpcErrorPayload {
                code: IpcErrorCode::RequestFailed,
                message: ROUTER_RESTARTING_MESSAGE.to_string(),
            })),
            RouterScript::AcceptAndAnswer(RouterResult::Found(sent_session_address.clone())),
        ],
    );

    let router_result = submit_router_request(
        runtime_directory.path(),
        RouterRequestKind::AttachLookup {
            session_selector: SessionSelector::SessionName("S-quiet-lake".to_string()),
        },
    )
    .expect("the restarted router answers");

    assert_eq!(router_result, RouterResult::Found(sent_session_address));
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn a_router_refusing_this_builds_protocol_version_that_wrote_no_program_file_names_restart_servers()
{
    let runtime_directory = build_test_runtime_directory();
    let refusing_router_thread =
        spawn_fake_router(runtime_directory.path(), vec![RouterScript::RefuseVersion]);

    let router_answer =
        submit_router_request(runtime_directory.path(), RouterRequestKind::RemoteStatus);

    let Err(CliError::ProtocolVersionRefused { detail }) = router_answer else {
        panic!("expected ProtocolVersionRefused, got {router_answer:?}");
    };
    assert_eq!(
        detail,
        format!(
            "{VERSION_REFUSAL_SENTENCE}. It runs a koshi older than {} that cannot restart into it. To recover, run: koshi restart-servers",
            env!("CARGO_PKG_VERSION")
        )
    );
    refusing_router_thread
        .join()
        .expect("the refusing router exits");
}

#[test]
fn a_newer_router_refusing_this_builds_protocol_version_is_named_at_once() {
    let runtime_directory = build_test_runtime_directory();
    let refusing_router_thread =
        spawn_fake_router(runtime_directory.path(), vec![RouterScript::RefuseVersion]);
    ServerProgramFile {
        process_id: std::process::id(),
        build_version: "999.0.0".to_string(),
        program_path: "/opt/koshi/999.0.0/koshi".to_string(),
    }
    .write_to_path(&resolve_router_program_file_path(runtime_directory.path()))
    .expect("the program file is written");
    let request_started_at = Instant::now();

    let router_answer =
        submit_router_request(runtime_directory.path(), RouterRequestKind::RemoteStatus);

    let Err(CliError::ProtocolVersionRefused { detail }) = router_answer else {
        panic!("expected ProtocolVersionRefused, got {router_answer:?}");
    };
    assert_eq!(
        detail,
        format!(
            "{VERSION_REFUSAL_SENTENCE}. It runs koshi 999.0.0 from /opt/koshi/999.0.0/koshi, which is newer than this koshi {}. Use /opt/koshi/999.0.0/koshi for it.",
            env!("CARGO_PKG_VERSION")
        )
    );
    assert!(request_started_at.elapsed() < Duration::from_secs(1));
    refusing_router_thread
        .join()
        .expect("the refusing router exits");
}

/// The sentence a stand-in router refuses a request kind it does not have with.
const UNKNOWN_KIND_REFUSAL_SENTENCE: &str = "this router has no request kind named ListForwards";

/// A stand-in router's answer to a request kind it does not have.
fn build_unknown_kind_refusal() -> RouterScript {
    RouterScript::AcceptAndAnswer(RouterResult::Error(IpcErrorPayload {
        code: IpcErrorCode::UnsupportedKind,
        message: UNKNOWN_KIND_REFUSAL_SENTENCE.to_string(),
    }))
}

/// Write the program file of the stand-in router: this process, on
/// `build_version` from `program_path`.
fn write_router_program_file(runtime_directory: &Path, build_version: &str, program_path: &Path) {
    ServerProgramFile {
        process_id: std::process::id(),
        build_version: build_version.to_string(),
        program_path: program_path.to_string_lossy().into_owned(),
    }
    .write_to_path(&resolve_router_program_file_path(runtime_directory))
    .expect("the program file is written");
}

#[test]
fn an_older_router_with_no_such_request_kind_is_asked_again_once_it_restarts() {
    let runtime_directory = build_test_runtime_directory();
    let listed_forwards = RouterResult::ForwardsListed {
        forward_rows: Vec::new(),
    };
    write_router_program_file(
        runtime_directory.path(),
        "0.0.1",
        &std::env::current_exe().expect("the test binary has a path"),
    );
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![
            build_unknown_kind_refusal(),
            RouterScript::AcceptAndAnswer(listed_forwards.clone()),
        ],
    );

    let router_result =
        submit_router_request(runtime_directory.path(), RouterRequestKind::ListForwards)
            .expect("the restarted router answers");

    assert_eq!(router_result, listed_forwards);
    assert_eq!(
        router_thread.join().expect("the stand-in router exits"),
        RouterRequestKind::ListForwards
    );
}

#[test]
fn a_router_that_does_not_restart_for_an_unknown_request_kind_is_named_with_the_step_that_works() {
    let program_directory = tempfile::TempDir::new().expect("a test directory");
    let other_program_path = program_directory.path().join("other-koshi");
    std::fs::write(&other_program_path, b"").expect("the other program file is written");
    let missing_program_path = program_directory.path().join("removed-koshi");
    let current_program_path = std::env::current_exe().expect("the test binary has a path");
    let this_version = env!("CARGO_PKG_VERSION");
    for (build_version, program_path, expected_hint) in [
        (
            "0.0.1",
            &other_program_path,
            format!(
                "It runs koshi 0.0.1 from {}, a program file this koshi does not replace. Use that koshi for it, or run: koshi restart-servers",
                other_program_path.display()
            ),
        ),
        (
            this_version,
            &other_program_path,
            format!(
                "It runs koshi {this_version} from {}. Use that koshi for it, or run: koshi restart-servers",
                other_program_path.display()
            ),
        ),
        (
            this_version,
            &missing_program_path,
            format!(
                "It runs koshi {this_version} from {}, which no longer exists. To recover, run: koshi restart-servers",
                missing_program_path.display()
            ),
        ),
        (
            this_version,
            &current_program_path,
            format!(
                "It runs another build of koshi {this_version} from {}, the program file of this koshi. To recover, run: koshi restart-servers",
                current_program_path.display()
            ),
        ),
        (
            "999.0.0",
            &other_program_path,
            format!(
                "It runs koshi 999.0.0 from {path}, which is newer than this koshi {this_version}. Use {path} for it.",
                path = other_program_path.display()
            ),
        ),
    ] {
        let runtime_directory = build_test_runtime_directory();
        write_router_program_file(runtime_directory.path(), build_version, program_path);
        let router_thread =
            spawn_fake_router(runtime_directory.path(), vec![build_unknown_kind_refusal()]);
        let request_started_at = Instant::now();

        let router_result =
            submit_router_request(runtime_directory.path(), RouterRequestKind::ListForwards)
                .expect("the refusal is the answer");

        assert_eq!(
            router_result,
            RouterResult::Error(IpcErrorPayload {
                code: IpcErrorCode::UnsupportedKind,
                message: format!("{UNKNOWN_KIND_REFUSAL_SENTENCE}. {expected_hint}"),
            })
        );
        assert!(request_started_at.elapsed() < REFUSED_SERVER_RESTART_START_WAIT_DURATION);
        router_thread.join().expect("the stand-in router exits");
    }
}

#[test]
fn a_router_with_no_program_file_and_no_such_request_kind_is_named_with_restart_servers() {
    let runtime_directory = build_test_runtime_directory();
    let router_thread =
        spawn_fake_router(runtime_directory.path(), vec![build_unknown_kind_refusal()]);

    let router_result =
        submit_router_request(runtime_directory.path(), RouterRequestKind::ListForwards)
            .expect("the refusal is the answer");

    assert_eq!(
        router_result,
        RouterResult::Error(IpcErrorPayload {
            code: IpcErrorCode::UnsupportedKind,
            message: format!(
                "{UNKNOWN_KIND_REFUSAL_SENTENCE}. It runs a koshi older than {} that cannot restart into it. To recover, run: koshi restart-servers",
                env!("CARGO_PKG_VERSION")
            ),
        })
    );
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn a_request_refused_for_another_reason_keeps_the_sentence_of_the_router() {
    let runtime_directory = build_test_runtime_directory();
    let request_refusal = RouterResult::Error(IpcErrorPayload {
        code: IpcErrorCode::RequestFailed,
        message: "the session name is not one this router knows".to_string(),
    });
    let router_thread = spawn_fake_router(
        runtime_directory.path(),
        vec![RouterScript::AcceptAndAnswer(request_refusal.clone())],
    );

    let router_result =
        submit_router_request(runtime_directory.path(), RouterRequestKind::ListForwards)
            .expect("the refusal is the answer");

    assert_eq!(router_result, request_refusal);
    router_thread.join().expect("the stand-in router exits");
}

#[test]
fn the_step_that_ends_a_router_names_a_command_that_ends_no_session() {
    let kill_command = if cfg!(windows) {
        "taskkill /PID 5000 /F"
    } else {
        "kill 5000"
    };

    assert_eq!(format_router_kill_command(5000), kill_command);
    assert_eq!(
        format_router_end_step(Some(5000)),
        format!(
            "end the router with: {kill_command}. Every session keeps running, and a session or the next koshi command starts a router."
        )
    );
    assert_eq!(
        format_router_end_step(None),
        "end the koshi router process. Every session keeps running, and a session or the next koshi command starts a router."
    );
}

#[test]
fn wait_for_router_endpoint_change_gives_up_at_its_deadline_while_an_update_holds_the_lock() {
    // The deadline has passed and the router keeps its token. The update lock
    // is released 1 s after the wait starts.
    let runtime_directory = build_test_runtime_directory();
    write_router_endpoint_file(runtime_directory.path(), OLD_CONNECTION_TOKEN);
    let update_lock_file = hold_update_lock(runtime_directory.path());
    let wait_started_at = Instant::now();
    let finishing_update = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(1));
        drop(update_lock_file);
    });

    let has_endpoint_changed = wait_for_router_endpoint_change(
        runtime_directory.path(),
        &ConnectionToken::from_secret(OLD_CONNECTION_TOKEN),
        Instant::now(),
        None,
    );
    let wait_duration = wait_started_at.elapsed();

    finishing_update.join().expect("the update thread ends");
    assert!(!has_endpoint_changed);
    assert!(wait_duration < Duration::from_secs(1));
}

/// A router hands its place over by starting the new binary with this
/// argument, the one `koshi serve-router` parses into `should_wait_for_lock`.
#[test]
fn the_handover_carries_the_argument_that_waits() {
    assert_eq!(WAIT_FOR_LOCK_FLAG, "--wait-for-lock");
}

#[test]
fn a_started_router_runs_the_router_subcommand_without_the_rejoin_variables() {
    let router_command = build_router_command(
        Path::new("/home/user/bin/koshi"),
        Path::new("/home/user/run"),
        true,
    );

    assert_eq!(
        router_command.get_program(),
        std::ffi::OsStr::new("/home/user/bin/koshi")
    );
    assert_eq!(
        router_command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<String>>(),
        vec![
            String::from("serve-router"),
            String::from("--runtime-dir"),
            String::from("/home/user/run"),
            String::from("--wait-for-lock"),
        ]
    );
    assert_eq!(
        router_command.get_envs().collect::<Vec<_>>(),
        vec![
            (
                std::ffi::OsStr::new("KOSHI_REJOIN_CERTIFICATE_FINGERPRINT"),
                None,
            ),
            (std::ffi::OsStr::new("KOSHI_REJOIN_CLIENT_ID"), None),
            (std::ffi::OsStr::new("KOSHI_REJOIN_TOKEN"), None),
        ],
        "the command removes every rejoin variable and sets none"
    );
}
