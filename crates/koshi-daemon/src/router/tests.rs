//! Tests for the router's session list, its dispatcher loop, and its remote
//! access.
//!
//! Most run in process against a hand-built list. No real router is bound and
//! no real session server is started. The tests cover the name walk, selector
//! resolution, removal, the idle-exit rule, the lock handover, the answer to a
//! restart request, the report a session server prints, and the three remote
//! access token requests. The integration tests start a real router and a
//! real session server.
//!
//! Where the piece under test reads something real, a real thing stands in
//! for it: a bound listener for a session the router probes or asks to
//! describe itself, and a `/bin/sh` child for a process the router waits on
//! or kills.
//!
//! The remote access tests open the real TLS listener on a loopback port,
//! dial it with the real client, and stand one socket in for the session
//! behind the bridge. The connection a revoke ends is a real one, admitted by
//! a real secret.

use super::*;

use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

#[cfg(target_os = "linux")]
use crate::session_folder::SessionFolder;
#[cfg(target_os = "linux")]
use crate::session_folder_fuse::MountedSessionFolder;
use koshi_core::discovery::{SessionDiscovery, SessionOverview};
use koshi_ipc::endpoint::RESTART_WINDOW_DURATION;
use koshi_ipc::protocol::{
    IncomingResponse, IpcRequest, IpcResponse, IpcResult, ProcessImageId, MIN_PROTOCOL_VERSION,
    PROTOCOL_VERSION,
};
use koshi_ipc::remote_tokens::{hash_connection_token, TokenEntry, TokenRecord};
use koshi_ipc::remote_wire::{
    self, RemoteClientFrame, RemoteServerFrame, MIN_REMOTE_PROTOCOL_VERSION,
    REMOTE_PROTOCOL_VERSION, REMOTE_REFUSED,
};
use koshi_ipc::router::{RouterRequest, MIN_ROUTER_PROTOCOL_VERSION};
use koshi_link::ipc_client::ForeignSessionAdvertisement;
use koshi_link::remote_client::{self, DIAL_TIMEOUT_DURATION};
#[cfg(unix)]
use koshi_test_support::child_exit::wait_until_child_has_exited;
use koshi_test_support::fixtures::{
    build_accepted_hello_result, build_test_runtime_directory, count_program_runs,
    spawn_session_listening_before_it_advertises, write_koshi_0_1_0_window_endpoint_file,
    write_printing_program, write_viewer_tool_directory, NO_SUCH_PROCESS_ID,
};
use koshi_test_support::tcp_link::build_tcp_link_halves;
use koshi_test_support::tcp_port::{bind_released_address, find_unassigned_loopback_address};

#[test]
fn unreadable_existing_certificate_is_kept_for_recovery() {
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let certificate_path = CertificateFile::resolve_certificate_file_path(&data_directory);
    std::fs::create_dir_all(certificate_path.parent().expect("certificate parent"))
        .expect("create remote directory");
    std::fs::write(&certificate_path, b"unreadable certificate")
        .expect("write unreadable certificate");

    let certificate_error = load_or_create_certificate(&data_directory)
        .expect_err("the existing certificate must not be replaced");
    match certificate_error {
        IpcError::RemoteFileUnreadable {
            remote_file,
            remote_file_path,
            error_detail,
        } => {
            assert_eq!(remote_file, RemoteFile::Certificate);
            assert_eq!(remote_file_path, certificate_path.display().to_string());
            assert_eq!(error_detail, "expected value at line 1 column 1");
        }
        unexpected_error => panic!("expected an unreadable file, got {unexpected_error:?}"),
    }
    assert_eq!(
        std::fs::read(&certificate_path).expect("read certificate after refusal"),
        b"unreadable certificate"
    );
}

/// Build a session registry from `(session_id, session_name)` pairs. Each
/// session is one this router started: process id `4242`, an exit watcher,
/// and the address [`compute_socket_address`] gives under `/nowhere`. On Unix
/// nothing listens at that path. On Windows the address is the pipe name of
/// the session id alone, so a listener a test binds for the same session id
/// answers at it.
fn build_session_registry(session_entries: &[(SessionId, &str)]) -> SessionRegistry {
    session_entries
        .iter()
        .map(|(session_id, session_name)| {
            (
                *session_id,
                SessionRecord {
                    session_name: (*session_name).to_string(),
                    socket_address: compute_socket_address(Path::new("/nowhere"), *session_id),
                    process_id: 4242,
                    has_exit_watcher: true,
                    session_start: None,
                },
            )
        })
        .collect()
}

#[test]
fn the_name_walk_rejects_a_name_the_list_already_holds() {
    // A name the list holds reads as taken. A prefix of it, a longer name, and
    // another name do not.
    let taken_session_id = SessionId::new();
    let router_sessions = RouterSessions::from_session_registry(build_session_registry(&[(
        taken_session_id,
        "S-quiet-lake",
    )]));

    assert!(is_session_name_taken(&router_sessions, "S-quiet-lake"));
    assert!(!is_session_name_taken(&router_sessions, "S-loud-river"));
    assert!(!is_session_name_taken(&router_sessions, "S-quiet-lak"));
    assert!(!is_session_name_taken(&router_sessions, "S-quiet-lakes"));
}

#[cfg(unix)]
#[test]
fn the_name_walk_rejects_a_name_a_starting_session_server_holds() {
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let (response_sender, _response_receiver) = mpsc::channel();
    router_sessions
        .starting_session_servers
        .push(StartingSessionServer {
            session_id: SessionId::new(),
            session_name: "S-quiet-lake".to_string(),
            child_process: spawn_running_child("sleep 30"),
            ready_deadline: Instant::now() + SESSION_SERVER_READY_TIMEOUT_DURATION,
            is_ready_report_sent: Arc::new(AtomicBool::new(false)),
            session_requester: SessionRequester::LocalProgram(response_sender),
        });

    assert!(is_session_name_taken(&router_sessions, "S-quiet-lake"));
    assert!(!is_session_name_taken(&router_sessions, "S-loud-river"));
    for mut starting_session_server in router_sessions.starting_session_servers {
        terminate_child_process(&mut starting_session_server.child_process);
    }
}

#[test]
fn the_name_walk_over_an_empty_list_takes_the_first_name_it_tries() {
    let router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let session_name = generate_name(NameKind::Session, |candidate_session_name| {
        is_session_name_taken(&router_sessions, candidate_session_name)
    });

    assert_eq!(session_name.split('-').next(), Some("S"));
    assert!(!is_session_name_taken(&router_sessions, &session_name));
}

#[test]
fn the_name_walk_hands_back_a_name_the_list_does_not_hold() {
    // With one name taken, a second walk returns a different name.
    let first_session_id = SessionId::new();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let taken_session_name = generate_name(NameKind::Session, |candidate_session_name| {
        is_session_name_taken(&router_sessions, candidate_session_name)
    });
    router_sessions.session_registry =
        build_session_registry(&[(first_session_id, &taken_session_name)]);

    let second_session_name = generate_name(NameKind::Session, |candidate_session_name| {
        is_session_name_taken(&router_sessions, candidate_session_name)
    });

    assert_ne!(second_session_name, taken_session_name);
    assert!(!is_session_name_taken(
        &router_sessions,
        &second_session_name
    ));
}

#[test]
fn a_selector_resolves_by_id() {
    let requested_session_id = SessionId::new();
    let other_session_id = SessionId::new();
    let foreign_session_id = SessionId::new();
    let absent_session_id = SessionId::new();
    let mut session_registry = build_session_registry(&[
        (requested_session_id, "S-quiet-lake"),
        (other_session_id, "S-loud-river"),
    ]);
    session_registry.insert(
        foreign_session_id,
        build_foreign_session_record(foreign_session_id, "S-quiet-lake"),
    );

    assert_eq!(
        resolve_session_selector(
            &session_registry,
            &SessionSelector::SessionId(requested_session_id)
        ),
        SessionSelection::ThisUser(requested_session_id)
    );
    assert_eq!(
        resolve_session_selector(
            &session_registry,
            &SessionSelector::SessionId(other_session_id)
        ),
        SessionSelection::ThisUser(other_session_id)
    );
    assert_eq!(
        resolve_session_selector(
            &session_registry,
            &SessionSelector::SessionId(foreign_session_id)
        ),
        SessionSelection::OtherUser(foreign_session_id)
    );
    assert_eq!(
        resolve_session_selector(
            &session_registry,
            &SessionSelector::SessionId(absent_session_id)
        ),
        SessionSelection::NotListed
    );
}

#[test]
fn a_selector_resolves_by_the_whole_name_only() {
    // `S-quiet` is a prefix of `S-quiet-lake` and resolves to nothing.
    let requested_session_id = SessionId::new();
    let session_registry = build_session_registry(&[
        (requested_session_id, "S-quiet-lake"),
        (SessionId::new(), "S-loud-river"),
    ]);

    assert_eq!(
        resolve_session_selector(
            &session_registry,
            &SessionSelector::SessionName("S-quiet-lake".to_string())
        ),
        SessionSelection::ThisUser(requested_session_id)
    );
    assert_eq!(
        resolve_session_selector(
            &session_registry,
            &SessionSelector::SessionName("S-quiet".to_string())
        ),
        SessionSelection::NotListed
    );
    assert_eq!(
        resolve_session_selector(
            &session_registry,
            &SessionSelector::SessionName("s-quiet-lake".to_string())
        ),
        SessionSelection::NotListed
    );
    assert_eq!(
        resolve_session_selector(
            &session_registry,
            &SessionSelector::SessionName(String::new())
        ),
        SessionSelection::NotListed
    );
}

/// A record of a session another local user started, named `session_name`:
/// process id `0`, no exit watcher.
fn build_foreign_session_record(session_id: SessionId, session_name: &str) -> SessionRecord {
    SessionRecord {
        session_name: session_name.to_string(),
        socket_address: build_foreign_socket_address(session_id),
        process_id: 0,
        has_exit_watcher: false,
        session_start: None,
    }
}

#[test]
fn a_name_this_users_session_and_other_users_sessions_carry_resolves_to_this_users() {
    // Eight other-user sessions carry the name as well: whatever order the
    // list holds them in, this user's session wins.
    let own_session_id = SessionId::new();
    let mut session_registry = build_session_registry(&[(own_session_id, "S-quiet-lake")]);
    for _ in 0..8 {
        let foreign_session_id = SessionId::new();
        session_registry.insert(
            foreign_session_id,
            build_foreign_session_record(foreign_session_id, "S-quiet-lake"),
        );
    }

    assert_eq!(
        resolve_session_selector(
            &session_registry,
            &SessionSelector::SessionName("S-quiet-lake".to_string())
        ),
        SessionSelection::ThisUser(own_session_id)
    );
}

#[test]
fn a_name_several_sessions_of_this_user_carry_resolves_to_the_lowest_id() {
    // Two other-user sessions carry the name as well.
    let own_session_ids: Vec<SessionId> = (0..8).map(|_| SessionId::new()).collect();
    let mut session_registry: SessionRegistry = build_session_registry(
        &own_session_ids
            .iter()
            .map(|own_session_id| (*own_session_id, "S-quiet-lake"))
            .collect::<Vec<(SessionId, &str)>>(),
    );
    for _ in 0..2 {
        let foreign_session_id = SessionId::new();
        session_registry.insert(
            foreign_session_id,
            build_foreign_session_record(foreign_session_id, "S-quiet-lake"),
        );
    }

    assert_eq!(
        resolve_session_selector(
            &session_registry,
            &SessionSelector::SessionName("S-quiet-lake".to_string())
        ),
        SessionSelection::ThisUser(
            *own_session_ids
                .iter()
                .min()
                .expect("eight session ids are built")
        )
    );
}

#[test]
fn a_name_one_other_users_session_carries_resolves_to_that_session() {
    let foreign_session_id = SessionId::new();
    let mut session_registry = build_session_registry(&[(SessionId::new(), "S-loud-river")]);
    session_registry.insert(
        foreign_session_id,
        build_foreign_session_record(foreign_session_id, "S-quiet-lake"),
    );

    assert_eq!(
        resolve_session_selector(
            &session_registry,
            &SessionSelector::SessionName("S-quiet-lake".to_string())
        ),
        SessionSelection::OtherUser(foreign_session_id)
    );
}

#[test]
fn a_name_several_other_users_sessions_carry_and_no_session_of_this_user_carries_is_ambiguous() {
    let foreign_session_ids: Vec<SessionId> = (0..8).map(|_| SessionId::new()).collect();
    let session_registry: SessionRegistry = foreign_session_ids
        .iter()
        .map(|foreign_session_id| {
            (
                *foreign_session_id,
                build_foreign_session_record(*foreign_session_id, "S-quiet-lake"),
            )
        })
        .collect();
    let mut sorted_foreign_session_ids = foreign_session_ids.clone();
    sorted_foreign_session_ids.sort();

    assert_eq!(
        resolve_session_selector(
            &session_registry,
            &SessionSelector::SessionName("S-quiet-lake".to_string())
        ),
        SessionSelection::AmbiguousName {
            session_ids: sorted_foreign_session_ids
        }
    );
}

#[test]
fn removing_one_session_leaves_every_other_entry_in_place() {
    let removed_session_id = SessionId::new();
    let retained_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut session_registry = build_session_registry(&[
        (removed_session_id, "S-quiet-lake"),
        (retained_session_id, "S-loud-river"),
    ]);

    assert_eq!(
        remove_session_from_registry(
            runtime_directory.path(),
            &mut session_registry,
            removed_session_id,
            read_current_endpoint_file(runtime_directory.path(), removed_session_id).as_ref(),
        ),
        SessionRemoval::Removed
    );

    assert_eq!(
        session_registry,
        build_session_registry(&[(retained_session_id, "S-loud-river")]),
        "only the session that exited leaves the list"
    );
}

#[test]
fn removing_a_session_takes_the_files_it_advertised_with_it() {
    // Removing a session removes its endpoint file and, on Unix, its socket
    // file.
    let removed_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let endpoint_path =
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), removed_session_id);
    EndpointFile {
        socket_address: compute_socket_address(runtime_directory.path(), removed_session_id),
        connection_token: ConnectionToken::from_secret("a".repeat(64)),
        process_id: NO_SUCH_PROCESS_ID,
    }
    .write_to_path(&endpoint_path)
    .expect("the endpoint file is written");
    #[cfg(unix)]
    let socket_path = PathBuf::from(compute_socket_address(
        runtime_directory.path(),
        removed_session_id,
    ));
    #[cfg(unix)]
    std::fs::write(&socket_path, b"").expect("the leftover socket file is created");

    let mut session_registry = build_session_registry(&[(removed_session_id, "S-quiet-lake")]);
    assert_eq!(
        remove_session_from_registry(
            runtime_directory.path(),
            &mut session_registry,
            removed_session_id,
            read_current_endpoint_file(runtime_directory.path(), removed_session_id).as_ref(),
        ),
        SessionRemoval::Removed
    );

    assert_eq!(session_registry, SessionRegistry::new());
    assert!(!endpoint_path.exists(), "the endpoint file is removed");
    #[cfg(unix)]
    assert!(!socket_path.exists(), "the socket file is removed");
}

#[test]
fn removing_a_session_that_is_not_in_the_list_still_clears_its_files() {
    // A session server adopted from an earlier router has files but was
    // dropped from the list by an earlier probe.
    let removed_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let endpoint_path =
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), removed_session_id);
    EndpointFile {
        socket_address: compute_socket_address(runtime_directory.path(), removed_session_id),
        connection_token: ConnectionToken::from_secret("b".repeat(64)),
        process_id: NO_SUCH_PROCESS_ID,
    }
    .write_to_path(&endpoint_path)
    .expect("the endpoint file is written");

    let mut session_registry = SessionRegistry::new();
    assert_eq!(
        remove_session_from_registry(
            runtime_directory.path(),
            &mut session_registry,
            removed_session_id,
            read_current_endpoint_file(runtime_directory.path(), removed_session_id).as_ref(),
        ),
        SessionRemoval::Removed
    );

    assert_eq!(session_registry, SessionRegistry::new());
    assert!(!endpoint_path.exists(), "the endpoint file is removed");
}

#[test]
fn the_startup_over_an_empty_runtime_directory_finds_no_session() {
    let runtime_directory = build_test_runtime_directory();

    let router_sessions = create_settled_router_sessions(runtime_directory.path(), None);

    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
}

#[test]
fn the_startup_drops_an_endpoint_nothing_listens_behind() {
    // The endpoint file outlived its session server. Its description finds
    // nothing listening, and the endpoint file it read is unchanged: the
    // answer removes the file and registers nothing.
    let dead_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let endpoint_path =
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), dead_session_id);
    EndpointFile {
        socket_address: compute_socket_address(runtime_directory.path(), dead_session_id),
        connection_token: ConnectionToken::from_secret("c".repeat(64)),
        process_id: NO_SUCH_PROCESS_ID,
    }
    .write_to_path(&endpoint_path)
    .expect("the endpoint file is written");

    let router_sessions = create_settled_router_sessions(runtime_directory.path(), None);

    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert!(!endpoint_path.exists(), "the endpoint file is removed");
}

/// Write an endpoint file for `session_id` in `runtime_directory` in format 3,
/// which this build does not read.
fn write_unreadable_endpoint_file(runtime_directory: &Path, session_id: SessionId) -> PathBuf {
    let endpoint_path = EndpointFile::resolve_endpoint_file_path(runtime_directory, session_id);
    let endpoint_json = serde_json::json!({
        "file_format": 3,
        "socket_address": compute_socket_address(runtime_directory, session_id),
        "connection_token": "f".repeat(64),
        "process_id": 5000,
    });
    std::fs::write(&endpoint_path, endpoint_json.to_string())
        .expect("the endpoint file is written");
    endpoint_path
}

#[test]
fn the_startup_keeps_every_endpoint_file_it_cannot_read() {
    // Something listens at the private address of one session and nothing at
    // the other's. Neither is asked nor listed, both endpoint files stay, and
    // both carry the read failure as the reason they are left out.
    let live_session_id = SessionId::new();
    let silent_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let live_endpoint_path =
        write_unreadable_endpoint_file(runtime_directory.path(), live_session_id);
    let silent_endpoint_path =
        write_unreadable_endpoint_file(runtime_directory.path(), silent_session_id);
    let listener = bind_test_session_listener(&compute_socket_address(
        runtime_directory.path(),
        live_session_id,
    ));

    let router_sessions = create_settled_router_sessions(runtime_directory.path(), None);

    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert_eq!(
        list_describing_session_ids(&router_sessions),
        BTreeSet::new(),
        "no session with an unreadable endpoint file is asked"
    );
    let mut expected_reasons = vec![
        (
            live_session_id,
            format!(
                "endpoint file {} is unreadable: format 3 is not the 2 this build reads",
                live_endpoint_path.display()
            ),
        ),
        (
            silent_session_id,
            format!(
                "endpoint file {} is unreadable: format 3 is not the 2 this build reads",
                silent_endpoint_path.display()
            ),
        ),
    ];
    expected_reasons.sort();
    assert_eq!(
        router_sessions
            .unanswered_reason_by_session_id
            .iter()
            .map(|(session_id, unanswered_session_reason)| {
                (*session_id, unanswered_session_reason.to_string())
            })
            .collect::<Vec<(SessionId, String)>>(),
        expected_reasons
    );
    assert!(
        live_endpoint_path.exists(),
        "the endpoint file of a session something listens for stays"
    );
    assert!(
        silent_endpoint_path.exists(),
        "the endpoint file of a session nothing listens for stays"
    );
    drop(listener);
}

#[test]
fn the_startup_removes_the_endpoint_file_of_a_closed_koshi_0_1_0_window() {
    // A koshi 0.1.0 window left its endpoint file behind, and nothing listens
    // at its address. The file is removed, and no reason is recorded for it.
    let window_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let window_endpoint_path =
        write_koshi_0_1_0_window_endpoint_file(runtime_directory.path(), window_session_id);

    let router_sessions = create_settled_router_sessions(runtime_directory.path(), None);

    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert_eq!(
        router_sessions
            .unanswered_reason_by_session_id
            .keys()
            .copied()
            .collect::<Vec<SessionId>>(),
        Vec::<SessionId>::new()
    );
    assert!(
        !window_endpoint_path.exists(),
        "the endpoint file of the closed window is removed"
    );
}

#[test]
fn the_startup_keeps_the_endpoint_file_of_an_open_koshi_0_1_0_window_and_names_the_window() {
    let window_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let window_listener = bind_test_session_listener(&compute_socket_address(
        runtime_directory.path(),
        window_session_id,
    ));
    let window_endpoint_path =
        write_koshi_0_1_0_window_endpoint_file(runtime_directory.path(), window_session_id);

    let router_sessions = create_settled_router_sessions(runtime_directory.path(), None);

    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert_eq!(
        find_unanswered_session_reason(&router_sessions, window_session_id),
        Some(format!(
            "endpoint file {} is unreadable: a koshi 0.1.0 window wrote it, and this koshi cannot talk to that window. The window ends when its terminal closes.",
            window_endpoint_path.display()
        ))
    );
    assert!(
        window_endpoint_path.exists(),
        "the endpoint file of the open window stays"
    );
    drop(window_listener);
}

/// Write an empty resume file for `session_id` in `runtime_directory`, stamped
/// `age_duration` old, and hand back its path.
fn build_aged_resume_file(
    runtime_directory: &Path,
    session_id: SessionId,
    age_duration: Duration,
) -> PathBuf {
    let resume_file_path = resolve_resume_file_path(runtime_directory, session_id);
    let resume_file = std::fs::File::create(&resume_file_path).expect("the resume file is written");
    resume_file
        .set_modified(SystemTime::now() - age_duration)
        .expect("the resume file is aged");
    resume_file_path
}

/// The endpoint file of `session_id` in `runtime_directory` as it is on disk
/// now, or `None` when there is none: the file a caller read before it found
/// nothing listening.
fn read_current_endpoint_file(
    runtime_directory: &Path,
    session_id: SessionId,
) -> Option<EndpointFile> {
    load_session_endpoint_file(runtime_directory, session_id).expect("the endpoint file reads")
}

/// One second past [`RESTART_WINDOW_DURATION`]: the swap that wrote a file
/// this old is dead.
const PAST_RESTART_WINDOW_DURATION: Duration =
    Duration::from_secs(RESTART_WINDOW_DURATION.as_secs() + 1);

/// One second, well inside [`RESTART_WINDOW_DURATION`]: the swap that wrote a
/// file this old may still be in flight.
const INSIDE_RESTART_WINDOW_DURATION: Duration = Duration::from_secs(1);

#[test]
fn removing_a_session_takes_its_resume_program_and_clipboard_tool_files_with_it() {
    // A resume file past the window goes with the session's other files.
    let gone_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let endpoint_path =
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), gone_session_id);
    EndpointFile {
        socket_address: compute_socket_address(runtime_directory.path(), gone_session_id),
        connection_token: ConnectionToken::from_secret("d".repeat(64)),
        process_id: NO_SUCH_PROCESS_ID,
    }
    .write_to_path(&endpoint_path)
    .expect("the endpoint file is written");
    let program_file_path = ServerProgramFile::resolve_session_program_file_path(
        runtime_directory.path(),
        gone_session_id,
    );
    ServerProgramFile {
        process_id: NO_SUCH_PROCESS_ID,
        build_version: "0.6.0".to_string(),
        program_path: "/usr/local/bin/koshi".to_string(),
    }
    .write_to_path(&program_file_path)
    .expect("the program file is written");
    let resume_file_path = build_aged_resume_file(
        runtime_directory.path(),
        gone_session_id,
        PAST_RESTART_WINDOW_DURATION,
    );
    let clipboard_tool_directory =
        write_viewer_tool_directory(runtime_directory.path(), gone_session_id);

    let mut session_registry = build_session_registry(&[(gone_session_id, "S-quiet-lake")]);
    assert_eq!(
        remove_session_from_registry(
            runtime_directory.path(),
            &mut session_registry,
            gone_session_id,
            read_current_endpoint_file(runtime_directory.path(), gone_session_id).as_ref(),
        ),
        SessionRemoval::Removed
    );

    assert_eq!(session_registry, SessionRegistry::new());
    assert!(!endpoint_path.exists(), "the endpoint file is removed");
    assert!(!resume_file_path.exists(), "the resume file is removed");
    assert!(!program_file_path.exists(), "the program file is removed");
    assert!(
        !clipboard_tool_directory.exists(),
        "the folder of stand-in clipboard tools is removed"
    );
}

#[test]
fn removing_a_session_that_is_replacing_its_image_leaves_it_and_its_files_alone() {
    // A resume file younger than the window marks a swap in flight. The
    // session keeps its place in the list and every file it advertised with:
    // its new image rebinds the socket and rewrites the endpoint file.
    let replacing_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let endpoint_path =
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), replacing_session_id);
    EndpointFile {
        socket_address: compute_socket_address(runtime_directory.path(), replacing_session_id),
        connection_token: ConnectionToken::from_secret("e".repeat(64)),
        process_id: std::process::id(),
    }
    .write_to_path(&endpoint_path)
    .expect("the endpoint file is written");
    let resume_file_path = build_aged_resume_file(
        runtime_directory.path(),
        replacing_session_id,
        INSIDE_RESTART_WINDOW_DURATION,
    );
    let clipboard_tool_directory =
        write_viewer_tool_directory(runtime_directory.path(), replacing_session_id);

    let mut session_registry = build_session_registry(&[(replacing_session_id, "S-quiet-lake")]);
    assert_eq!(
        remove_session_from_registry(
            runtime_directory.path(),
            &mut session_registry,
            replacing_session_id,
            read_current_endpoint_file(runtime_directory.path(), replacing_session_id).as_ref(),
        ),
        SessionRemoval::ReplacingItsImage
    );

    assert_eq!(
        session_registry,
        build_session_registry(&[(replacing_session_id, "S-quiet-lake")]),
        "the session stays in the list across the swap"
    );
    assert!(endpoint_path.exists(), "the endpoint file is left in place");
    assert!(
        resume_file_path.exists(),
        "the resume file is left in place"
    );
    assert_eq!(
        std::fs::read_dir(&clipboard_tool_directory)
            .expect("the folder of stand-in clipboard tools is left in place")
            .map(|directory_entry| directory_entry.expect("the entry reads").file_name())
            .collect::<Vec<std::ffi::OsString>>(),
        vec![std::ffi::OsString::from("xclip")]
    );
}

#[cfg(target_os = "macos")]
#[test]
fn removing_a_session_whose_process_still_runs_leaves_it_and_its_files_alone() {
    // The endpoint file names this test process, and the resume file is past
    // the window.
    let running_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    write_test_endpoint_file_for_process(
        runtime_directory.path(),
        running_session_id,
        &compute_socket_address(runtime_directory.path(), running_session_id),
        std::process::id(),
    );
    let resume_file_path = build_aged_resume_file(
        runtime_directory.path(),
        running_session_id,
        PAST_RESTART_WINDOW_DURATION,
    );
    let mut session_registry = build_session_registry(&[(running_session_id, "S-quiet-lake")]);

    assert_eq!(
        remove_session_from_registry(
            runtime_directory.path(),
            &mut session_registry,
            running_session_id,
            read_current_endpoint_file(runtime_directory.path(), running_session_id).as_ref(),
        ),
        SessionRemoval::ProcessStillRunning {
            process_id: std::process::id()
        }
    );
    assert_eq!(
        session_registry,
        build_session_registry(&[(running_session_id, "S-quiet-lake")])
    );
    assert!(
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), running_session_id)
            .exists(),
        "the endpoint file is left in place"
    );
    assert!(
        resume_file_path.exists(),
        "the resume file is left in place"
    );
}

#[cfg(not(target_os = "macos"))]
#[test]
fn removing_a_session_whose_process_still_runs_removes_it_where_a_refused_connect_means_nothing_listens(
) {
    // The endpoint file names this test process. On Linux and Windows a
    // refused connect means nothing listens, whatever process the file names.
    let running_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    write_test_endpoint_file_for_process(
        runtime_directory.path(),
        running_session_id,
        &compute_socket_address(runtime_directory.path(), running_session_id),
        std::process::id(),
    );
    let mut session_registry = build_session_registry(&[(running_session_id, "S-quiet-lake")]);

    assert_eq!(
        remove_session_from_registry(
            runtime_directory.path(),
            &mut session_registry,
            running_session_id,
            read_current_endpoint_file(runtime_directory.path(), running_session_id).as_ref(),
        ),
        SessionRemoval::Removed
    );
    assert_eq!(session_registry, SessionRegistry::new());
    assert!(
        !EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), running_session_id)
            .exists(),
        "the endpoint file is removed"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn removing_a_session_whose_process_id_another_process_took_over_removes_it() {
    // The endpoint file names this test process, and was last written before
    // this process started: the session that wrote it is gone.
    let reused_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    write_test_endpoint_file_for_process(
        runtime_directory.path(),
        reused_session_id,
        &compute_socket_address(runtime_directory.path(), reused_session_id),
        std::process::id(),
    );
    let endpoint_path =
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), reused_session_id);
    std::fs::File::options()
        .write(true)
        .open(&endpoint_path)
        .expect("the endpoint file opens")
        .set_modified(UNIX_EPOCH + Duration::from_secs(1))
        .expect("the endpoint file is aged");
    let mut session_registry = build_session_registry(&[(reused_session_id, "S-quiet-lake")]);

    assert_eq!(
        remove_session_from_registry(
            runtime_directory.path(),
            &mut session_registry,
            reused_session_id,
            read_current_endpoint_file(runtime_directory.path(), reused_session_id).as_ref(),
        ),
        SessionRemoval::Removed
    );
    assert_eq!(session_registry, SessionRegistry::new());
    assert!(!endpoint_path.exists(), "the endpoint file is removed");
}

#[cfg(not(target_os = "macos"))]
#[test]
fn a_probe_finding_nothing_listening_removes_the_session_while_its_process_still_runs() {
    let running_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    write_test_endpoint_file_for_process(
        runtime_directory.path(),
        running_session_id,
        &compute_socket_address(runtime_directory.path(), running_session_id),
        std::process::id(),
    );
    let probed_endpoint_file = EndpointFile::load_from_path(
        &EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), running_session_id),
    )
    .expect("the endpoint file is read");
    let mut router_sessions = RouterSessions::from_session_registry(build_session_registry(&[(
        running_session_id,
        "S-quiet-lake",
    )]));

    let session_probe_verdict = apply_session_probe(
        runtime_directory.path(),
        &mut router_sessions,
        running_session_id,
        Some(&probed_endpoint_file),
        SessionProbeOutcome::NoListener,
    );

    assert_eq!(
        session_probe_verdict,
        SessionProbeVerdict::NothingListening(SessionRemoval::Removed)
    );
    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
}

#[test]
fn a_description_whose_session_does_not_answer_ends_at_its_answer_deadline() {
    let silent_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let session_listener = advertise_listening_session(runtime_directory.path(), silent_session_id);
    let description_started_at = Instant::now();

    let session_described = fetch_session_description(
        runtime_directory.path(),
        silent_session_id,
        DescribedSessionOrigin::ThisUser,
        description_started_at + Duration::from_millis(200),
    );

    assert!(
        description_started_at.elapsed() < PROMPT_ANSWER_DURATION,
        "the description ends at its deadline"
    );
    let RouterEvent::SessionDescribed {
        description_answer, ..
    } = session_described
    else {
        panic!("a description reports as SessionDescribed");
    };
    let Err(CliError::SessionAnswerTimedOut) = description_answer else {
        panic!("expected SessionAnswerTimedOut, got {description_answer:?}");
    };
    drop(session_listener);
}

#[test]
fn a_description_refused_for_the_old_token_is_asked_again_once_the_session_advertises_its_own() {
    let session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let session_overview = build_test_session_overview(session_id, "S-quiet-lake", UNIX_EPOCH);
    let answered_session_overview = session_overview.clone();
    let session_thread = spawn_session_listening_before_it_advertises(
        runtime_directory.path(),
        session_id,
        "the token of the session before",
        "the token of this session",
        move |request_kind| {
            assert_eq!(request_kind.get_request_kind_name(), "Discovery");
            IpcResult::Overview(answered_session_overview.clone())
        },
    );

    let session_described = fetch_session_description(
        runtime_directory.path(),
        session_id,
        DescribedSessionOrigin::ThisUser,
        Instant::now() + PROMPT_ANSWER_DURATION,
    );

    let RouterEvent::SessionDescribed {
        described_endpoint_file,
        description_answer,
        ..
    } = session_described
    else {
        panic!("a description reports as SessionDescribed");
    };
    assert_eq!(
        description_answer.expect("the second ask is answered"),
        session_overview
    );
    assert_eq!(
        described_endpoint_file.map(|endpoint_file| endpoint_file.connection_token),
        Some(ConnectionToken::from_secret("the token of this session"))
    );
    session_thread.join().expect("the stand-in session exits");
}

#[cfg(target_os = "macos")]
#[test]
fn a_description_of_a_session_that_keeps_refusing_ends_at_its_answer_deadline() {
    // The endpoint file names this test process, written after it started.
    // The last attempt is refused, or reaches its connect with less than 1 ms
    // left and ends as timed out.
    let refusing_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    write_test_endpoint_file_for_process(
        runtime_directory.path(),
        refusing_session_id,
        &compute_socket_address(runtime_directory.path(), refusing_session_id),
        std::process::id(),
    );
    let description_started_at = Instant::now();

    let session_described = fetch_session_description(
        runtime_directory.path(),
        refusing_session_id,
        DescribedSessionOrigin::ThisUser,
        description_started_at + Duration::from_millis(200),
    );
    let description_duration = description_started_at.elapsed();

    assert!(
        description_duration < koshi_link::discovery::REFUSED_SESSION_RECHECK_WINDOW_DURATION,
        "the recheck ends at the answer deadline, the description took {description_duration:?}"
    );
    let RouterEvent::SessionDescribed {
        description_answer, ..
    } = session_described
    else {
        panic!("a description reports as SessionDescribed");
    };
    match description_answer {
        Err(CliError::SessionNotFound { session_name })
            if session_name == refusing_session_id.to_string() => {}
        Err(CliError::SessionAnswerTimedOut) => {}
        unexpected_answer => panic!("expected the last refusal, got {unexpected_answer:?}"),
    }
}

#[test]
fn a_description_that_ran_out_of_time_records_that_it_did_not_answer_within_5_seconds() {
    let silent_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let session_listener = advertise_listening_session(runtime_directory.path(), silent_session_id);
    let described_endpoint_file = EndpointFile::load_from_path(
        &EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), silent_session_id),
    )
    .expect("the endpoint file is read");
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    apply_session_description(
        runtime_directory.path(),
        &mut router_sessions,
        &build_unread_router_events_sender(),
        silent_session_id,
        &DescribedSessionOrigin::ThisUser,
        Some(&described_endpoint_file),
        Err(CliError::SessionAnswerTimedOut),
    );

    assert_eq!(
        find_unanswered_session_reason(&router_sessions, silent_session_id),
        Some("it did not answer within 5 seconds".to_string())
    );
    assert!(
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), silent_session_id)
            .exists(),
        "the endpoint file is left in place"
    );
    drop(session_listener);
}

#[cfg(unix)]
#[test]
fn a_process_id_converts_to_unix_only_inside_the_positive_pid_range() {
    assert_eq!(convert_to_unix_process_id(5000), Some(5000));
    assert_eq!(
        convert_to_unix_process_id(2_147_483_647),
        Some(2_147_483_647)
    );
    assert_eq!(convert_to_unix_process_id(0), None);
    assert_eq!(convert_to_unix_process_id(2_147_483_648), None);
    assert_eq!(convert_to_unix_process_id(u32::MAX), None);
}

#[cfg(unix)]
#[test]
fn adoption_skips_a_process_id_outside_the_positive_pid_range() {
    // A running child of this process: `waitpid` on process id `-1` would
    // wait for it.
    let mut running_child = spawn_running_child("sleep 30");
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let (router_events_sender, router_events_receiver) = mpsc::channel();

    adopt_inherited_children(
        vec![0, u32::MAX],
        &mut router_sessions,
        &router_events_sender,
    );
    drop(router_events_sender);

    assert_eq!(
        (
            router_sessions.inherited_child_process_ids.clone(),
            router_sessions.unwaited_child_process_ids.clone()
        ),
        (BTreeSet::new(), BTreeSet::new()),
        "neither id is adopted"
    );
    assert_eq!(
        router_events_receiver
            .recv_timeout(NO_FURTHER_EVENT_DURATION)
            .err(),
        Some(RecvTimeoutError::Disconnected),
        "no thread holds a sender"
    );
    terminate_child_process(&mut running_child);
}

#[cfg(target_os = "macos")]
#[test]
fn a_probe_finding_nothing_listening_while_the_process_runs_keeps_the_session_and_its_files() {
    let running_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    write_test_endpoint_file_for_process(
        runtime_directory.path(),
        running_session_id,
        &compute_socket_address(runtime_directory.path(), running_session_id),
        std::process::id(),
    );
    let probed_endpoint_file = EndpointFile::load_from_path(
        &EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), running_session_id),
    )
    .expect("the endpoint file is read");
    let mut router_sessions = RouterSessions::from_session_registry(build_session_registry(&[(
        running_session_id,
        "S-quiet-lake",
    )]));

    let session_probe_verdict = apply_session_probe(
        runtime_directory.path(),
        &mut router_sessions,
        running_session_id,
        Some(&probed_endpoint_file),
        SessionProbeOutcome::NoListener,
    );

    assert_eq!(
        session_probe_verdict,
        SessionProbeVerdict::NothingListening(SessionRemoval::ProcessStillRunning {
            process_id: std::process::id()
        })
    );
    assert_eq!(
        router_sessions.session_registry,
        build_session_registry(&[(running_session_id, "S-quiet-lake")])
    );
    assert!(
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), running_session_id)
            .exists(),
        "the endpoint file is left in place"
    );
}

#[test]
fn a_lookup_waiting_on_a_probe_that_found_the_process_running_says_it_accepts_no_connection() {
    let running_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(build_session_registry(&[(
        running_session_id,
        "S-quiet-lake",
    )]));
    let (response_sender, response_receiver) = mpsc::channel();
    router_sessions
        .waiting_attach_lookups
        .push(build_attach_lookup_waiting_on_probe(
            SessionSelector::SessionName("S-quiet-lake".to_string()),
            running_session_id,
            response_sender,
        ));

    hand_probe_verdict_to_attach_lookups(
        runtime_directory.path(),
        &mut router_sessions,
        &build_unread_router_events_sender(),
        running_session_id,
        &SessionProbeVerdict::NothingListening(SessionRemoval::ProcessStillRunning {
            process_id: 5000,
        }),
    );

    assert_eq!(
        response_receiver.try_recv(),
        Ok(build_expected_refusal(
            "session named `S-quiet-lake` is running but did not answer: process 5000 runs but \
             accepts no connection"
        ))
    );
    assert_eq!(router_sessions.waiting_attach_lookups.len(), 0);
}

#[cfg(target_os = "macos")]
#[test]
fn a_gone_answer_while_the_process_runs_records_why_and_keeps_the_files() {
    let running_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    write_test_endpoint_file_for_process(
        runtime_directory.path(),
        running_session_id,
        &compute_socket_address(runtime_directory.path(), running_session_id),
        std::process::id(),
    );
    let described_endpoint_file = EndpointFile::load_from_path(
        &EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), running_session_id),
    )
    .expect("the endpoint file is read");
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    serve_router_event_and_settle(
        runtime_directory.path(),
        &mut router_sessions,
        RouterEvent::SessionDescribed {
            session_id: running_session_id,
            described_session_origin: DescribedSessionOrigin::ThisUser,
            described_endpoint_file: Some(described_endpoint_file),
            description_answer: Err(CliError::SessionNotFound {
                session_name: running_session_id.to_string(),
            }),
        },
    );

    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert_eq!(
        find_unanswered_session_reason(&router_sessions, running_session_id),
        Some(format!(
            "process {} runs but accepts no connection",
            std::process::id()
        ))
    );
    assert!(
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), running_session_id)
            .exists(),
        "the endpoint file is left in place"
    );
}

#[test]
fn the_description_scan_records_an_unreadable_endpoint_file_without_asking_the_session() {
    let unreadable_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let endpoint_path =
        write_unreadable_endpoint_file(runtime_directory.path(), unreadable_session_id);
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let (router_events_sender, router_events_receiver) = mpsc::channel();

    let surveyed_session_ids = start_unlisted_session_descriptions(
        runtime_directory.path(),
        &mut router_sessions,
        &router_events_sender,
        ipc_client::list_own_sessions(runtime_directory.path())
            .expect("read the runtime directory"),
        ForeignSessionListing::default(),
    );

    assert_eq!(
        surveyed_session_ids,
        BTreeSet::from([unreadable_session_id])
    );
    assert_eq!(
        list_describing_session_ids(&router_sessions),
        BTreeSet::new()
    );
    assert_eq!(
        find_unanswered_session_reason(&router_sessions, unreadable_session_id),
        Some(format!(
            "endpoint file {} is unreadable: format 3 is not the 2 this build reads",
            endpoint_path.display()
        ))
    );
    assert_eq!(
        router_events_receiver
            .recv_timeout(NO_FURTHER_EVENT_DURATION)
            .err(),
        Some(RecvTimeoutError::Timeout),
        "no thread asks the session"
    );
}

#[test]
fn the_startup_removes_a_resume_file_with_no_endpoint_file_beside_it() {
    // A resume file older than the window, with no endpoint file beside it.
    let dead_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let resume_file_path = build_aged_resume_file(
        runtime_directory.path(),
        dead_session_id,
        PAST_RESTART_WINDOW_DURATION,
    );

    let router_sessions = create_settled_router_sessions(runtime_directory.path(), None);

    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert!(
        !resume_file_path.exists(),
        "the orphan resume file is removed"
    );
}

#[test]
fn the_startup_leaves_a_resume_file_a_swap_is_still_writing_its_way_out_of() {
    // The session server has written the file and has not yet bound its new
    // socket. The startup keeps the file.
    let swapping_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let resume_file_path = build_aged_resume_file(
        runtime_directory.path(),
        swapping_session_id,
        INSIDE_RESTART_WINDOW_DURATION,
    );

    let router_sessions = create_settled_router_sessions(runtime_directory.path(), None);

    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert!(
        resume_file_path.exists(),
        "a swap in flight keeps its resume file"
    );
}

#[test]
fn the_orphan_sweep_leaves_an_old_resume_file_beside_any_endpoint_file() {
    // Both resume files are past the window. One sits beside an endpoint file
    // this build reads, and one beside an endpoint file it cannot read: both
    // stay, and so do the endpoint files.
    let readable_session_id = SessionId::new();
    let unreadable_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    write_test_endpoint_file(
        runtime_directory.path(),
        readable_session_id,
        &compute_socket_address(runtime_directory.path(), readable_session_id),
    );
    let unreadable_endpoint_path =
        write_unreadable_endpoint_file(runtime_directory.path(), unreadable_session_id);
    let readable_resume_file_path = build_aged_resume_file(
        runtime_directory.path(),
        readable_session_id,
        PAST_RESTART_WINDOW_DURATION,
    );
    let unreadable_resume_file_path = build_aged_resume_file(
        runtime_directory.path(),
        unreadable_session_id,
        PAST_RESTART_WINDOW_DURATION,
    );

    delete_orphan_resume_files(runtime_directory.path());

    assert!(
        readable_resume_file_path.exists(),
        "the resume file beside a readable endpoint file stays"
    );
    assert!(
        unreadable_resume_file_path.exists(),
        "the resume file beside an unreadable endpoint file stays"
    );
    assert!(unreadable_endpoint_path.exists());
}

/// Advertise `session_id` in `shared_sessions_directory` the way a session another local user
/// started advertises itself, and hand back the control-socket address that
/// names: a path in a subdirectory named after another user's id.
#[cfg(unix)]
fn advertise_foreign_session(
    shared_sessions_directory: &Path,
    runtime_directory: &Path,
    session_id: SessionId,
) -> String {
    use std::os::unix::fs::MetadataExt;

    let own_user_id = std::fs::metadata(runtime_directory)
        .expect("read the runtime directory")
        .uid();
    let other_user_directory = shared_sessions_directory.join((own_user_id + 1).to_string());
    std::fs::create_dir_all(&other_user_directory).expect("create the other user's directory");
    compute_socket_address(&other_user_directory, session_id)
}

/// The overview of a session with no tab, pane or client, named
/// `session_name` and created at `session_created_at`.
fn build_test_session_overview(
    session_id: SessionId,
    session_name: &str,
    session_created_at: SystemTime,
) -> SessionOverview {
    SessionOverview {
        session: SessionDiscovery {
            session_id,
            session_name: session_name.to_string(),
            created_at: session_created_at,
            attached_client_ids: Vec::new(),
            pane_count: 0,
            started_by: None,
        },
        tabs: Vec::new(),
        panes: Vec::new(),
        clients: Vec::new(),
        session_start: None,
    }
}

/// A stand-in session server serving one discovery exchange at
/// `socket_address`: accept one caller, answer the Hello whatever it presents,
/// and describe a session named `session_name` created at
/// `session_created_at`.
///
/// The thread hands back the listener, still bound: a connect probe after the
/// exchange reaches the address until the caller drops it.
fn spawn_session_server_answering_one_connection(
    socket_address: &str,
    session_id: SessionId,
    session_name: &str,
    session_created_at: SystemTime,
) -> JoinHandle<Listener> {
    let (release_sender, release_receiver) = mpsc::channel();
    drop(release_sender);
    spawn_session_server_answering_once_released(
        socket_address,
        session_id,
        session_name,
        session_created_at,
        release_receiver,
    )
}

/// [`spawn_session_server_answering_one_connection`], reading the caller's
/// requests only once `release_receiver` gets a message or its sender drops.
/// Until then the caller's connection is accepted and nothing is answered.
fn spawn_session_server_answering_once_released(
    socket_address: &str,
    session_id: SessionId,
    session_name: &str,
    session_created_at: SystemTime,
    release_receiver: Receiver<()>,
) -> JoinHandle<Listener> {
    let listener = Listener::bind(socket_address).expect("bind the stand-in session");
    let session_overview =
        build_test_session_overview(session_id, session_name, session_created_at);
    std::thread::spawn(move || {
        let mut connection = listener.accept().expect("accept the router");
        let _ = release_receiver.recv();
        let hello_request: IpcRequest = connection.recv().expect("read hello");
        connection
            .send(&IpcResponse {
                request_id: Some(hello_request.request_id),
                answer_result: build_accepted_hello_result(),
            })
            .expect("send the Hello answer");
        let overview_request: IpcRequest = connection.recv().expect("read discovery request");
        connection
            .send(&IpcResponse {
                request_id: Some(overview_request.request_id),
                answer_result: IpcResult::Overview(session_overview),
            })
            .expect("send the Overview answer");
        listener
    })
}

/// A router events sender whose receiver is dropped: every event sent on it
/// is discarded.
fn build_unread_router_events_sender() -> Sender<RouterEvent> {
    mpsc::channel().0
}

/// Write the endpoint file of `session_id` into `runtime_directory`, naming
/// `socket_address` and [`NO_SUCH_PROCESS_ID`].
fn write_test_endpoint_file(runtime_directory: &Path, session_id: SessionId, socket_address: &str) {
    write_test_endpoint_file_for_process(
        runtime_directory,
        session_id,
        socket_address,
        NO_SUCH_PROCESS_ID,
    );
}

/// Write the endpoint file of `session_id` into `runtime_directory`, naming
/// `socket_address` and `process_id`.
fn write_test_endpoint_file_for_process(
    runtime_directory: &Path,
    session_id: SessionId,
    socket_address: &str,
    process_id: u32,
) {
    EndpointFile {
        socket_address: socket_address.to_string(),
        connection_token: ConnectionToken::from_secret("f".repeat(64)),
        process_id,
    }
    .write_to_path(&EndpointFile::resolve_endpoint_file_path(
        runtime_directory,
        session_id,
    ))
    .expect("the endpoint file is written");
}

#[cfg(unix)]
#[test]
fn the_startup_registers_a_session_another_local_user_started() {
    // The router lists the other user's session with its address and process
    // id `0`.
    let runtime_directory = build_test_runtime_directory();
    let shared_sessions_directory = build_test_runtime_directory();
    let foreign_session_id = SessionId::new();
    let session_created_at = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let foreign_socket_address = advertise_foreign_session(
        shared_sessions_directory.path(),
        runtime_directory.path(),
        foreign_session_id,
    );
    let session_server_thread = spawn_session_server_answering_one_connection(
        &foreign_socket_address,
        foreign_session_id,
        "S-quiet-lake",
        session_created_at,
    );

    let router_sessions = create_settled_router_sessions(
        runtime_directory.path(),
        Some(shared_sessions_directory.path()),
    );

    assert_eq!(
        router_sessions.session_registry,
        SessionRegistry::from([(
            foreign_session_id,
            SessionRecord {
                session_name: "S-quiet-lake".to_string(),
                socket_address: foreign_socket_address,
                process_id: 0,
                has_exit_watcher: false,
                session_start: None,
            },
        )]),
    );

    session_server_thread
        .join()
        .expect("the other user's session exits");
}

#[cfg(unix)]
#[test]
fn the_startup_leaves_out_a_shared_advert_nothing_listens_behind() {
    // The other user's session crashed and left its advert behind. The
    // startup skips it and removes none of that user's files.
    let runtime_directory = build_test_runtime_directory();
    let shared_sessions_directory = build_test_runtime_directory();
    let foreign_session_id = SessionId::new();
    let foreign_socket_address = advertise_foreign_session(
        shared_sessions_directory.path(),
        runtime_directory.path(),
        foreign_session_id,
    );
    // The socket file the session bound outlives it.
    std::fs::write(&foreign_socket_address, b"").expect("plant the leftover socket file");
    let leftover_advert_path = PathBuf::from(&foreign_socket_address);

    let router_sessions = create_settled_router_sessions(
        runtime_directory.path(),
        Some(shared_sessions_directory.path()),
    );

    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert!(
        leftover_advert_path.exists(),
        "the other user's advert is left alone"
    );
}

/// The idle window the dispatcher tests run under: 50 ms.
const TEST_IDLE_EXIT_DURATION: Duration = Duration::from_millis(50);

/// The idle window of a test that dials a remote listener: 30 s. The
/// loop thread is dropped, not joined, after the dial.
const TEST_REMOTE_DIAL_IDLE_EXIT_DURATION: Duration = Duration::from_secs(30);

/// The probe interval the dispatcher tests run under: 50 ms.
const TEST_LIVENESS_CHECK_INTERVAL_DURATION: Duration = Duration::from_millis(50);

/// How long a test waits for a dispatcher loop it expects to end: 5 s.
const LOOP_END_TIMEOUT_DURATION: Duration = Duration::from_secs(5);

/// How long [`settle_router_sessions`] waits for one event before it moves
/// the waiting requests on again: 10 ms.
const SETTLE_POLL_INTERVAL_DURATION: Duration = Duration::from_millis(10);

/// How long a request the dispatcher answers without waiting may take in a
/// test: 1 s.
const PROMPT_ANSWER_DURATION: Duration = Duration::from_secs(1);

/// How long a test waits to see that no second event arrives: 500 ms, plus
/// [`CONNECT_WAIT_DURATION`](transport::CONNECT_WAIT_DURATION), the longest a
/// Windows connect to a busy pipe waits.
const NO_FURTHER_EVENT_DURATION: Duration =
    Duration::from_millis(500).saturating_add(transport::CONNECT_WAIT_DURATION);

/// Wait up to [`LOOP_END_TIMEOUT_DURATION`] for `loop_thread` to end, and hand
/// back what it returned. A loop still running after that fails the test.
fn join_dispatch_loop_thread<LoopResult>(loop_thread: JoinHandle<LoopResult>) -> LoopResult {
    let loop_end_deadline = Instant::now() + LOOP_END_TIMEOUT_DURATION;
    while !loop_thread.is_finished() {
        assert!(
            Instant::now() < loop_end_deadline,
            "the dispatcher loop is still running after {LOOP_END_TIMEOUT_DURATION:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    loop_thread
        .join()
        .expect("the loop thread ended without a panic")
}

/// Run the dispatcher on a thread of its own over `session_registry`, with
/// `router_events` queued in order before it starts, the idle window
/// [`TEST_IDLE_EXIT_DURATION`], and `liveness_check_interval` between probes.
/// Hands back how the loop ended and the list it ended with, through
/// [`join_dispatch_loop_thread`].
fn run_queued_dispatch_loop(
    runtime_directory: &Path,
    session_registry: SessionRegistry,
    router_events: Vec<RouterEvent>,
    liveness_check_interval: Duration,
) -> (RouterExit, SessionRegistry) {
    let held_runtime_directory = runtime_directory.to_path_buf();
    let loop_thread = std::thread::spawn(move || {
        let (router_events_sender, router_events_receiver) = mpsc::channel();
        for router_event in router_events {
            router_events_sender
                .send(router_event)
                .expect("the event is queued");
        }
        let mut router_sessions = RouterSessions::from_session_registry(session_registry);
        let router_exit = run_dispatch_loop(
            &held_runtime_directory,
            None,
            &build_test_executable_watch(),
            None,
            &router_events_sender,
            &router_events_receiver,
            &RouterRequestGate::default(),
            TEST_IDLE_EXIT_DURATION,
            liveness_check_interval,
            &mut router_sessions,
            &mut build_no_remote_state(),
        );
        (router_exit, router_sessions.session_registry)
    });
    join_dispatch_loop_thread(loop_thread)
}

/// Run the dispatcher on a thread of its own over `session_registry`, with
/// the idle window [`TEST_IDLE_EXIT_DURATION`] and the probe interval
/// [`TEST_LIVENESS_CHECK_INTERVAL_DURATION`]. Hands back a sender that queues
/// events for it, and the thread, which ends with how the loop ended and the
/// list it ended with.
fn spawn_dispatch_loop(
    runtime_directory: &Path,
    session_registry: SessionRegistry,
) -> (
    Sender<RouterEvent>,
    JoinHandle<(RouterExit, SessionRegistry)>,
) {
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let test_router_events_sender = router_events_sender.clone();
    let held_runtime_directory = runtime_directory.to_path_buf();
    let loop_thread = std::thread::spawn(move || {
        let mut router_sessions = RouterSessions::from_session_registry(session_registry);
        let router_exit = run_dispatch_loop(
            &held_runtime_directory,
            None,
            &build_test_executable_watch(),
            None,
            &router_events_sender,
            &router_events_receiver,
            &RouterRequestGate::default(),
            TEST_IDLE_EXIT_DURATION,
            TEST_LIVENESS_CHECK_INTERVAL_DURATION,
            &mut router_sessions,
            &mut build_no_remote_state(),
        );
        (router_exit, router_sessions.session_registry)
    });
    (test_router_events_sender, loop_thread)
}

/// A watch of this test binary, which a test hands the loop as the program a
/// restart would start. No test here starts it.
fn build_test_executable_watch() -> Arc<ExecutableWatch> {
    Arc::new(ExecutableWatch::from_executable_path(
        std::env::current_exe().expect("this test binary's own path"),
        BUILD_VERSION,
    ))
}

/// A watch of a program file that does not exist: no connection it checks
/// runs a version read.
pub(super) fn build_unread_executable_watch() -> Arc<ExecutableWatch> {
    Arc::new(ExecutableWatch::from_executable_path(
        PathBuf::from("/home/user/absent/koshi"),
        BUILD_VERSION,
    ))
}

/// Remote access as a machine that has none holds it: no listen address, no
/// data directory, no listener, and nothing carried. No test here opens a
/// remote connection.
pub(super) fn build_no_remote_state() -> RemoteState {
    RemoteState {
        remote_port_state: RemotePortState::Off {
            named_address: None,
        },
        address_watch_state: AddressWatchState::Unneeded,
        next_address_watch_number: 0,
        admission_limits: AdmissionLimits::new(),
        data_directory: None,
        ended_grant_token_hashes: Vec::new(),
        admitted_remote_connections: Vec::new(),
        forward_registry: ForwardConnectionRegistry::default(),
        forward_records: ForwardRecordRegistry::default(),
        next_remote_connection_id: 0,
        full_capacity_warning: WarningRateLimiter::new(),
        token_use_writer: None,
        invite_run_clock: InviteRunClock::from_router_start(Instant::now()),
        file_service_watch_registry: crate::file_service::watch::create_watch_registry_with_limit(
            0,
        ),
        file_service_write_context: crate::file_service::write::create_write_context(
            None,
            mpsc::channel().0,
        ),
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        session_folder_service: crate::session_folder_service::SessionFolderService::default(),
    }
}

/// Whether the dispatcher waits on nothing: no description asked and not
/// answered, no probe running, no request waiting, and no session server
/// starting.
fn is_nothing_in_flight(router_sessions: &RouterSessions) -> bool {
    router_sessions
        .description_in_flight_by_session_id
        .is_empty()
        && router_sessions.probing_session_ids.is_empty()
        && router_sessions.waiting_attach_lookups.is_empty()
        && router_sessions.waiting_remote_locates.is_empty()
        && router_sessions.queued_session_creations.is_empty()
        && router_sessions.starting_session_servers.is_empty()
}

/// Do what the dispatcher loop does, on the test thread, until `is_settled`
/// holds for `router_sessions`: move every waiting request on, then serve the
/// next event a started thread reports on `router_events_receiver`. Every
/// event must leave the loop running.
///
/// Fails the test when `is_settled` does not hold within
/// [`SESSION_DISCOVERY_TIMEOUT_DURATION`] plus [`LOOP_END_TIMEOUT_DURATION`].
fn settle_router_sessions(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    remote_state: &mut RemoteState,
    router_events_sender: &Sender<RouterEvent>,
    router_events_receiver: &Receiver<RouterEvent>,
    is_settled: impl Fn(&RouterSessions) -> bool,
) {
    let settle_deadline =
        Instant::now() + SESSION_DISCOVERY_TIMEOUT_DURATION + LOOP_END_TIMEOUT_DURATION;
    loop {
        advance_waiting_requests(
            runtime_directory,
            router_sessions,
            remote_state,
            router_events_sender,
            Instant::now(),
        );
        if is_settled(router_sessions) {
            return;
        }
        assert!(
            Instant::now() < settle_deadline,
            "the router sessions did not settle in time"
        );
        let Ok(router_event) = router_events_receiver.recv_timeout(SETTLE_POLL_INTERVAL_DURATION)
        else {
            continue;
        };
        serve_router_event(
            runtime_directory,
            None,
            &build_test_executable_watch(),
            None,
            router_sessions,
            remote_state,
            router_events_sender,
            router_event,
        );
    }
}

/// The sessions [`create_router_sessions`] starts with, once every
/// description it started has answered and the answer has been applied.
fn create_settled_router_sessions(
    runtime_directory: &Path,
    shared_sessions_base_directory: Option<&Path>,
) -> RouterSessions {
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let mut router_sessions = create_router_sessions(
        runtime_directory,
        shared_sessions_base_directory,
        &router_events_sender,
    );
    settle_router_sessions(
        runtime_directory,
        &mut router_sessions,
        &mut build_no_remote_state(),
        &router_events_sender,
        &router_events_receiver,
        is_nothing_in_flight,
    );
    router_sessions
}

/// Serve `router_event` against `router_sessions`, then settle them through
/// [`settle_router_sessions`] until nothing is in flight.
fn serve_router_event_and_settle(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    router_event: RouterEvent,
) {
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let mut remote_state = build_no_remote_state();
    serve_router_event(
        runtime_directory,
        None,
        &build_test_executable_watch(),
        None,
        router_sessions,
        &mut remote_state,
        &router_events_sender,
        router_event,
    );
    settle_router_sessions(
        runtime_directory,
        router_sessions,
        &mut remote_state,
        &router_events_sender,
        &router_events_receiver,
        is_nothing_in_flight,
    );
}

/// Take one attach lookup for `session_selector` as the dispatcher takes it,
/// settle `router_sessions` until it is answered, and hand back the answer.
fn run_attach_lookup(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    shared_sessions_base_directory: Option<&Path>,
    session_selector: SessionSelector,
) -> RouterResult {
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let (response_sender, response_receiver) = mpsc::channel();
    #[cfg(unix)]
    let foreign_session_listing = match list_foreign_sessions_for_lookup(
        shared_sessions_base_directory,
        runtime_directory,
        &router_sessions.session_registry,
        &session_selector,
    ) {
        Ok(foreign_session_listing) => foreign_session_listing,
        Err(foreign_session_lookup_error) => {
            return build_refused_result(foreign_session_lookup_error.to_string())
        }
    };
    #[cfg(windows)]
    let foreign_session_listing = {
        let _ = shared_sessions_base_directory;
        ForeignSessionListing::default()
    };
    start_attach_lookup(
        runtime_directory,
        router_sessions,
        &router_events_sender,
        foreign_session_listing,
        session_selector,
        response_sender,
    );
    settle_router_sessions(
        runtime_directory,
        router_sessions,
        &mut build_no_remote_state(),
        &router_events_sender,
        &router_events_receiver,
        |router_sessions| router_sessions.waiting_attach_lookups.is_empty(),
    );
    response_receiver
        .try_recv()
        .expect("the lookup is answered")
}

/// Record a description of the session `session_id` asked at `asked_at` whose
/// answer is not sent, with no thread behind it, as one of this user's.
fn insert_description_in_flight(
    router_sessions: &mut RouterSessions,
    session_id: SessionId,
    asked_at: Instant,
) {
    router_sessions.description_in_flight_by_session_id.insert(
        session_id,
        DescriptionInFlight {
            asked_at,
            is_other_user_session: false,
            is_answer_sent: Arc::new(AtomicBool::new(false)),
        },
    );
}

/// The sessions a description is in flight for.
fn list_describing_session_ids(router_sessions: &RouterSessions) -> BTreeSet<SessionId> {
    router_sessions
        .description_in_flight_by_session_id
        .keys()
        .copied()
        .collect()
}

/// The moment [`SESSION_DISCOVERY_TIMEOUT_DURATION`] before now. A
/// description asked then is waited for no more.
fn compute_expired_asked_at() -> Instant {
    Instant::now()
        .checked_sub(SESSION_DISCOVERY_TIMEOUT_DURATION)
        .expect("this clock reaches back 5 seconds")
}

#[test]
fn an_idle_window_that_passes_with_no_session_running_ends_the_loop() {
    let runtime_directory = build_test_runtime_directory();

    let (router_exit, remaining_session_registry) = run_queued_dispatch_loop(
        runtime_directory.path(),
        SessionRegistry::new(),
        Vec::new(),
        TEST_LIVENESS_CHECK_INTERVAL_DURATION,
    );

    assert_eq!(router_exit, RouterExit::Idle);
    assert_eq!(remaining_session_registry, SessionRegistry::new());
}

#[test]
fn a_request_inside_the_idle_window_is_served_and_the_loop_goes_on() {
    // The loop answers a request queued before it starts, then ends on the
    // idle window.
    let runtime_directory = build_test_runtime_directory();
    let (response_sender, response_receiver) = mpsc::channel();
    let missing_session_id = SessionId::new();

    let (router_exit, remaining_session_registry) = run_queued_dispatch_loop(
        runtime_directory.path(),
        SessionRegistry::new(),
        vec![RouterEvent::Request {
            request_kind: RouterRequestKind::AttachLookup {
                session_selector: SessionSelector::SessionId(missing_session_id),
            },
            shared_sessions_base_directory: None,
            response_sender,
        }],
        TEST_LIVENESS_CHECK_INTERVAL_DURATION,
    );

    assert_eq!(
        response_receiver
            .try_recv()
            .expect("the loop answered the request"),
        RouterResult::Error(IpcErrorPayload {
            code: IpcErrorCode::NotFound,
            message: format!("no session {missing_session_id} is running"),
        })
    );
    assert_eq!(router_exit, RouterExit::Idle);
    assert_eq!(remaining_session_registry, SessionRegistry::new());
}

#[test]
fn an_idle_window_that_passes_with_a_connection_open_keeps_the_loop_running() {
    // Ten idle windows pass with the connection open, and the loop is still
    // running. Once the connection ends, the next window ends the loop and
    // the gate admits no connection.
    let runtime_directory = build_test_runtime_directory();
    let router_request_gate = Arc::new(RouterRequestGate::default());
    let admitted_connection = router_request_gate
        .admit_connection()
        .expect("an open gate admits the connection");
    let held_runtime_directory = runtime_directory.path().to_path_buf();
    let loop_request_gate = Arc::clone(&router_request_gate);
    let loop_thread = std::thread::spawn(move || {
        let (router_events_sender, router_events_receiver) = mpsc::channel();
        let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
        run_dispatch_loop(
            &held_runtime_directory,
            None,
            &build_test_executable_watch(),
            None,
            &router_events_sender,
            &router_events_receiver,
            &loop_request_gate,
            TEST_IDLE_EXIT_DURATION,
            TEST_LIVENESS_CHECK_INTERVAL_DURATION,
            &mut router_sessions,
            &mut build_no_remote_state(),
        )
    });

    std::thread::sleep(TEST_IDLE_EXIT_DURATION * 10);
    assert!(!loop_thread.is_finished());

    drop(admitted_connection);

    assert_eq!(join_dispatch_loop_thread(loop_thread), RouterExit::Idle);
    assert!(router_request_gate.admit_connection().is_none());
}

#[test]
fn a_due_restart_answers_each_request_already_queued_and_refuses_the_next_ones() {
    // The restart and then a status request are queued before the loop
    // starts. The loop answers the status request before it ends, and a
    // request read after that is refused by the gate.
    let runtime_directory = build_test_runtime_directory();
    let router_request_gate = Arc::new(RouterRequestGate::default());
    let admitted_connection = router_request_gate
        .admit_connection()
        .expect("an open gate admits the connection");
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let (status_sender, status_receiver) = mpsc::channel();
    router_events_sender
        .send(RouterEvent::RestartDue)
        .expect("the restart is queued");
    router_events_sender
        .send(RouterEvent::Request {
            request_kind: RouterRequestKind::RemoteStatus,
            shared_sessions_base_directory: None,
            response_sender: status_sender,
        })
        .expect("the status request is queued");
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    let router_exit = run_dispatch_loop(
        runtime_directory.path(),
        None,
        &build_test_executable_watch(),
        None,
        &router_events_sender,
        &router_events_receiver,
        &router_request_gate,
        TEST_IDLE_EXIT_DURATION,
        TEST_LIVENESS_CHECK_INTERVAL_DURATION,
        &mut router_sessions,
        &mut build_no_remote_state(),
    );

    assert_eq!(router_exit, RouterExit::Restart);
    assert_eq!(
        status_receiver.try_recv(),
        Ok(RouterResult::RemoteStatus(Box::new(RemoteAccessStatus {
            remote_listen_address: None,
            config_file_path: None,
            is_remote_access_enabled: false,
            is_listening: false,
            closed_reason: None,
            address_watch_error: None,
            certificate_fingerprint: None,
            remote_connection_count: 0,
            waiting_edit_counts: Some(Vec::new()),
        })))
    );
    assert_eq!(
        admitted_connection.ask_dispatcher(
            &router_events_sender,
            RouterRequestKind::RemoteStatus,
            None
        ),
        Some(build_refused_result(ROUTER_RESTARTING_MESSAGE.to_string()))
    );
    assert_eq!(
        router_events_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty)
    );
    assert!(!router_sessions.is_restart_pending);
}

#[test]
fn a_due_restart_ends_the_loop_for_the_swap() {
    // `RestartDue` ends the loop with `RouterExit::Restart`, and the
    // session list keeps every entry.
    let running_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();

    let (router_exit, remaining_session_registry) = run_queued_dispatch_loop(
        runtime_directory.path(),
        build_session_registry(&[(running_session_id, "S-quiet-lake")]),
        vec![RouterEvent::RestartDue],
        TEST_LIVENESS_CHECK_INTERVAL_DURATION,
    );

    assert_eq!(router_exit, RouterExit::Restart);
    assert_eq!(
        remaining_session_registry,
        build_session_registry(&[(running_session_id, "S-quiet-lake")])
    );
}

#[test]
fn a_running_session_keeps_the_loop_alive_past_the_idle_window() {
    // The loop keeps serving past the idle window while the list holds a
    // session.
    let running_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let (test_router_events_sender, loop_thread) = spawn_dispatch_loop(
        runtime_directory.path(),
        build_session_registry(&[(running_session_id, "S-quiet-lake")]),
    );

    std::thread::sleep(TEST_IDLE_EXIT_DURATION * 5);
    assert!(
        !loop_thread.is_finished(),
        "the loop is still serving while a session is running"
    );

    test_router_events_sender
        .send(RouterEvent::ChildExited(running_session_id))
        .expect("the exit is queued");
    let (router_exit, remaining_session_registry) = join_dispatch_loop_thread(loop_thread);

    assert_eq!(router_exit, RouterExit::Idle);
    assert_eq!(
        remaining_session_registry,
        SessionRegistry::new(),
        "the session that exited left the list, and the empty list ended the loop"
    );
}

#[test]
fn a_session_that_exits_while_another_runs_leaves_the_loop_serving() {
    let removed_session_id = SessionId::new();
    let retained_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let (test_router_events_sender, loop_thread) = spawn_dispatch_loop(
        runtime_directory.path(),
        build_session_registry(&[
            (removed_session_id, "S-quiet-lake"),
            (retained_session_id, "S-loud-river"),
        ]),
    );

    test_router_events_sender
        .send(RouterEvent::ChildExited(removed_session_id))
        .expect("the exit is queued");
    std::thread::sleep(TEST_IDLE_EXIT_DURATION * 5);
    assert!(
        !loop_thread.is_finished(),
        "the loop keeps serving while one session is listed"
    );

    test_router_events_sender
        .send(RouterEvent::ChildExited(retained_session_id))
        .expect("the second exit is queued");
    let (router_exit, remaining_session_registry) = join_dispatch_loop_thread(loop_thread);

    assert_eq!(router_exit, RouterExit::Idle);
    assert_eq!(remaining_session_registry, SessionRegistry::new());
}

#[test]
fn a_lookup_waiting_on_a_silent_session_leaves_the_loop_serving_other_requests() {
    // The session takes the description's connection and never answers. The
    // lookup by its id waits for that answer. A status request sent after the
    // lookup is answered at once, the idle window passes without ending the
    // loop, and the lookup is answered once 5 seconds pass.
    let silent_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let session_listener = advertise_listening_session(runtime_directory.path(), silent_session_id);
    let (test_router_events_sender, loop_thread) =
        spawn_dispatch_loop(runtime_directory.path(), SessionRegistry::new());
    let (lookup_sender, lookup_receiver) = mpsc::channel();
    let (status_sender, status_receiver) = mpsc::channel();

    let lookup_sent_at = Instant::now();
    test_router_events_sender
        .send(RouterEvent::Request {
            request_kind: RouterRequestKind::AttachLookup {
                session_selector: SessionSelector::SessionId(silent_session_id),
            },
            shared_sessions_base_directory: None,
            response_sender: lookup_sender,
        })
        .expect("the lookup is queued");
    test_router_events_sender
        .send(RouterEvent::Request {
            request_kind: RouterRequestKind::RemoteStatus,
            shared_sessions_base_directory: None,
            response_sender: status_sender,
        })
        .expect("the status request is queued");

    assert_eq!(
        status_receiver
            .recv_timeout(PROMPT_ANSWER_DURATION)
            .expect("the status is answered while the lookup waits"),
        RouterResult::RemoteStatus(Box::new(RemoteAccessStatus {
            remote_listen_address: None,
            config_file_path: None,
            is_remote_access_enabled: false,
            is_listening: false,
            closed_reason: None,
            address_watch_error: None,
            certificate_fingerprint: None,
            remote_connection_count: 0,
            waiting_edit_counts: Some(Vec::new()),
        }))
    );
    assert_eq!(
        lookup_receiver.try_recv(),
        Err(mpsc::TryRecvError::Empty),
        "the lookup still waits"
    );
    assert_eq!(
        lookup_receiver
            .recv_timeout(SESSION_DISCOVERY_TIMEOUT_DURATION + LOOP_END_TIMEOUT_DURATION)
            .expect("the lookup is answered"),
        build_expected_refusal(&format!(
            "session {silent_session_id} is running but did not answer: it did not answer \
             within 5 seconds"
        ))
    );
    assert!(
        lookup_sent_at.elapsed() >= SESSION_DISCOVERY_TIMEOUT_DURATION,
        "the lookup waited 5 seconds for the description"
    );
    drop(session_listener);
    let (router_exit, remaining_session_registry) = join_dispatch_loop_thread(loop_thread);
    assert_eq!(router_exit, RouterExit::Idle);
    assert_eq!(remaining_session_registry, SessionRegistry::new());
}

#[test]
fn a_lookup_for_a_session_the_list_does_not_hold_is_refused_by_name() {
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    let router_result = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        None,
        SessionSelector::SessionName("S-quiet-lake".to_string()),
    );

    assert_eq!(
        router_result,
        RouterResult::Error(IpcErrorPayload {
            code: IpcErrorCode::NotFound,
            message: "no session named `S-quiet-lake` is running".to_string(),
        })
    );
}

#[test]
fn a_lookup_finding_nothing_listening_drops_the_session_and_its_files() {
    // The lookup probes the listed address. Nothing answers there: the router
    // removes the session from the list and deletes its endpoint file.
    let dead_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let endpoint_path =
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), dead_session_id);
    EndpointFile {
        socket_address: compute_socket_address(runtime_directory.path(), dead_session_id),
        connection_token: ConnectionToken::from_secret("d".repeat(64)),
        process_id: NO_SUCH_PROCESS_ID,
    }
    .write_to_path(&endpoint_path)
    .expect("the endpoint file is written");
    let mut session_registry = build_session_registry(&[(dead_session_id, "S-quiet-lake")]);
    session_registry
        .get_mut(&dead_session_id)
        .expect("the session is listed")
        .socket_address = compute_socket_address(runtime_directory.path(), dead_session_id);
    let mut router_sessions = RouterSessions::from_session_registry(session_registry);

    let router_result = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        None,
        SessionSelector::SessionId(dead_session_id),
    );

    assert_eq!(
        router_result,
        RouterResult::Error(IpcErrorPayload {
            code: IpcErrorCode::NotFound,
            message: format!("no session {dead_session_id} is running"),
        })
    );
    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert!(!endpoint_path.exists(), "the endpoint file is removed");
}

/// A stand-in session server bound at `socket_address`. It accepts one
/// connection and answers the Hello with `PROTOCOL_VERSION + 1`, a version
/// outside the range this build asks for. It then reads the request written
/// right behind the Hello, and holds the connection open until the caller
/// closes it.
fn spawn_version_mismatched_session_server(socket_address: &str) -> JoinHandle<()> {
    let listener = Listener::bind(socket_address).expect("bind the live session");
    std::thread::spawn(move || {
        let mut connection = listener.accept().expect("accept the router");
        let hello_request: IpcRequest = connection.recv().expect("read hello");
        let _ = connection.send(&IpcResponse {
            request_id: Some(hello_request.request_id),
            answer_result: IpcResult::Hello {
                protocol_version: PROTOCOL_VERSION + 1,
                build_version: env!("CARGO_PKG_VERSION").to_string(),
                process_image_id: ProcessImageId::get_own(),
            },
        });
        let _pipelined_request: IpcRequest = connection
            .recv()
            .expect("read the request written behind the hello");
        let caller_close: Result<IpcRequest, IpcError> = connection.recv();
        assert!(matches!(caller_close, Err(IpcError::Disconnected)));
    })
}

#[test]
fn the_startup_keeps_the_files_of_a_session_it_cannot_read_a_version_from() {
    let live_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let socket_address = compute_socket_address(runtime_directory.path(), live_session_id);
    let endpoint_path =
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), live_session_id);
    EndpointFile {
        socket_address: socket_address.clone(),
        connection_token: ConnectionToken::from_secret("f".repeat(64)),
        process_id: NO_SUCH_PROCESS_ID,
    }
    .write_to_path(&endpoint_path)
    .expect("the endpoint file is written");
    let session_server_thread = spawn_version_mismatched_session_server(&socket_address);

    let router_sessions = create_settled_router_sessions(runtime_directory.path(), None);
    session_server_thread
        .join()
        .expect("the stand-in session ended");

    assert_eq!(
        router_sessions.session_registry,
        SessionRegistry::new(),
        "a session that could not describe itself is not listed"
    );
    assert_eq!(
        find_unanswered_session_reason(&router_sessions, live_session_id),
        Some(format!(
            "IPC unavailable: the session settled on protocol version {}, which is outside the \
             {MIN_PROTOCOL_VERSION} to {PROTOCOL_VERSION} this koshi asked for",
            PROTOCOL_VERSION + 1
        ))
    );
    assert!(
        endpoint_path.exists(),
        "a session that is still bound keeps its endpoint file"
    );
}

/// A stand-in session server bound at `socket_address`. It never calls
/// `accept`: a probe connects to the bound address and closes at once, and a
/// description waits for an answer that never comes.
///
/// The caller keeps the returned listener bound for as long as the test needs
/// the session.
fn bind_test_session_listener(socket_address: &str) -> Listener {
    Listener::bind(socket_address).expect("bind the stand-in session")
}

#[test]
fn a_lookup_for_a_session_that_answers_hands_back_where_it_listens() {
    // The lookup probes the address before it hands it out. A session bound at
    // that address is answered with the name, address and process id the list
    // holds for it.
    let live_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let socket_address = compute_socket_address(runtime_directory.path(), live_session_id);
    let session_listener = bind_test_session_listener(&socket_address);
    let mut session_registry = build_session_registry(&[(live_session_id, "S-quiet-lake")]);
    session_registry
        .get_mut(&live_session_id)
        .expect("the session is listed")
        .socket_address
        .clone_from(&socket_address);
    let mut router_sessions = RouterSessions::from_session_registry(session_registry);

    let router_result = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        None,
        SessionSelector::SessionName("S-quiet-lake".to_string()),
    );

    assert_eq!(
        router_result,
        RouterResult::Found(SessionAddress {
            session_id: live_session_id,
            session_name: "S-quiet-lake".to_string(),
            socket_address: socket_address.clone(),
            process_id: 4242,
        })
    );
    assert_eq!(
        router_sessions.session_registry,
        SessionRegistry::from([(
            live_session_id,
            SessionRecord {
                session_name: "S-quiet-lake".to_string(),
                socket_address,
                process_id: 4242,
                has_exit_watcher: true,
                session_start: None,
            },
        )]),
        "a session that answered stays in the list"
    );

    drop(session_listener);
}

#[test]
fn a_lookup_registers_a_session_the_list_did_not_hold() {
    let unlisted_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let socket_address = compute_socket_address(runtime_directory.path(), unlisted_session_id);
    let session_created_at = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let session_server_thread = spawn_session_server_answering_one_connection(
        &socket_address,
        unlisted_session_id,
        "S-quiet-lake",
        session_created_at,
    );
    write_test_endpoint_file(
        runtime_directory.path(),
        unlisted_session_id,
        &socket_address,
    );
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    let lookup_result = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        None,
        SessionSelector::SessionName("S-quiet-lake".to_string()),
    );

    assert_eq!(
        lookup_result,
        RouterResult::Found(SessionAddress {
            session_id: unlisted_session_id,
            session_name: "S-quiet-lake".to_string(),
            socket_address: socket_address.clone(),
            process_id: NO_SUCH_PROCESS_ID,
        })
    );
    let listener = session_server_thread
        .join()
        .expect("the stand-in session ended");
    assert_eq!(
        router_sessions.session_registry,
        SessionRegistry::from([(
            unlisted_session_id,
            SessionRecord {
                session_name: "S-quiet-lake".to_string(),
                socket_address,
                process_id: NO_SUCH_PROCESS_ID,
                has_exit_watcher: false,
                session_start: None,
            },
        )]),
        "no watcher takes a process id no running process holds"
    );
    drop(listener);
}

#[test]
fn a_lookup_by_a_name_another_users_session_carries_waits_for_this_users_session_to_describe_itself(
) {
    // This user's unlisted session answers with the same name: the lookup
    // finds it, and the other user's session is never probed.
    let unlisted_session_id = SessionId::new();
    let foreign_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let socket_address = compute_socket_address(runtime_directory.path(), unlisted_session_id);
    let session_server_thread = spawn_session_server_answering_one_connection(
        &socket_address,
        unlisted_session_id,
        "S-quiet-lake",
        UNIX_EPOCH + Duration::from_secs(1_700_000_000),
    );
    write_test_endpoint_file(
        runtime_directory.path(),
        unlisted_session_id,
        &socket_address,
    );
    let mut session_registry = SessionRegistry::new();
    session_registry.insert(
        foreign_session_id,
        build_foreign_session_record(foreign_session_id, "S-quiet-lake"),
    );
    let mut router_sessions = RouterSessions::from_session_registry(session_registry);

    let lookup_result = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        None,
        SessionSelector::SessionName("S-quiet-lake".to_string()),
    );

    assert_eq!(
        lookup_result,
        RouterResult::Found(SessionAddress {
            session_id: unlisted_session_id,
            session_name: "S-quiet-lake".to_string(),
            socket_address: socket_address.clone(),
            process_id: NO_SUCH_PROCESS_ID,
        })
    );
    assert_eq!(
        router_sessions.session_registry.get(&foreign_session_id),
        Some(&build_foreign_session_record(
            foreign_session_id,
            "S-quiet-lake"
        )),
        "the other user's session stays listed"
    );
    drop(
        session_server_thread
            .join()
            .expect("the stand-in session ended"),
    );
}

#[test]
fn a_lookup_by_a_name_several_other_users_sessions_carry_asks_for_the_session_id() {
    let first_foreign_session_id = SessionId::new();
    let second_foreign_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut session_registry = SessionRegistry::new();
    for foreign_session_id in [first_foreign_session_id, second_foreign_session_id] {
        session_registry.insert(
            foreign_session_id,
            build_foreign_session_record(foreign_session_id, "S-quiet-lake"),
        );
    }
    let mut router_sessions = RouterSessions::from_session_registry(session_registry.clone());
    let lower_session_id = first_foreign_session_id.min(second_foreign_session_id);
    let higher_session_id = first_foreign_session_id.max(second_foreign_session_id);

    let lookup_result = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        None,
        SessionSelector::SessionName("S-quiet-lake".to_string()),
    );

    assert_eq!(
        lookup_result,
        build_expected_refusal(&format!(
            "2 sessions other local users started carry this name: {lower_session_id}, {higher_session_id}. Attach by session id."
        ))
    );
    assert_eq!(router_sessions.session_registry, session_registry);
    assert!(is_nothing_in_flight(&router_sessions));
}

#[test]
fn the_startup_asks_every_session_without_waiting_for_an_answer() {
    // The session takes the description's connection and never answers. The
    // startup hands back the empty list at once, with the session asked.
    let silent_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let session_listener = advertise_listening_session(runtime_directory.path(), silent_session_id);

    let (startup_sender, startup_receiver) = mpsc::channel();
    let startup_runtime_directory = runtime_directory.path().to_path_buf();
    std::thread::spawn(move || {
        let _ = startup_sender.send(create_router_sessions(
            &startup_runtime_directory,
            None,
            &build_unread_router_events_sender(),
        ));
    });

    let router_sessions = startup_receiver
        .recv_timeout(PROMPT_ANSWER_DURATION)
        .expect("the startup does not wait for the description");
    assert_eq!(
        router_sessions
            .description_in_flight_by_session_id
            .keys()
            .copied()
            .collect::<Vec<SessionId>>(),
        vec![silent_session_id]
    );
    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    drop(session_listener);
}

#[test]
fn a_session_asked_5_seconds_ago_reads_as_not_answering_and_is_not_asked_again() {
    let silent_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let session_listener = advertise_listening_session(runtime_directory.path(), silent_session_id);
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let expired_asked_at = compute_expired_asked_at();
    insert_description_in_flight(&mut router_sessions, silent_session_id, expired_asked_at);
    let (router_events_sender, router_events_receiver) = mpsc::channel();

    let surveyed_session_ids = start_unlisted_session_descriptions(
        runtime_directory.path(),
        &mut router_sessions,
        &router_events_sender,
        ipc_client::list_own_sessions(runtime_directory.path())
            .expect("read the runtime directory"),
        ForeignSessionListing::default(),
    );

    assert_eq!(surveyed_session_ids, BTreeSet::from([silent_session_id]));
    assert_eq!(
        list_describing_session_ids(&router_sessions),
        BTreeSet::from([silent_session_id]),
        "the session is not asked again"
    );
    assert_eq!(
        router_sessions.description_in_flight_by_session_id[&silent_session_id].asked_at,
        expired_asked_at
    );
    assert_eq!(
        router_events_receiver
            .recv_timeout(NO_FURTHER_EVENT_DURATION)
            .err(),
        Some(RecvTimeoutError::Timeout),
        "no thread asks the session"
    );
    assert_eq!(
        find_unanswered_session_reason(&router_sessions, silent_session_id),
        Some("it did not answer within 5 seconds".to_string())
    );
    assert!(
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), silent_session_id)
            .exists(),
        "a session that is still bound keeps its endpoint file"
    );
    drop(session_listener);
}

#[test]
fn a_session_still_being_described_is_not_asked_again_until_its_answer_is_applied() {
    // The stand-in takes one connection and answers once released. A second
    // ask while the first runs opens no second connection: once the stand-in's
    // listener is dropped, no second answer arrives.
    let described_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let socket_address = compute_socket_address(runtime_directory.path(), described_session_id);
    let (release_sender, release_receiver) = mpsc::channel();
    let session_server_thread = spawn_session_server_answering_once_released(
        &socket_address,
        described_session_id,
        "S-quiet-lake",
        UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        release_receiver,
    );
    write_test_endpoint_file(
        runtime_directory.path(),
        described_session_id,
        &socket_address,
    );
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let ask_session = |router_sessions: &mut RouterSessions| {
        start_session_description(
            runtime_directory.path(),
            router_sessions,
            &router_events_sender,
            described_session_id,
            DescribedSessionOrigin::ThisUser,
        );
    };

    ask_session(&mut router_sessions);
    let first_asked_at =
        router_sessions.description_in_flight_by_session_id[&described_session_id].asked_at;
    ask_session(&mut router_sessions);

    assert_eq!(
        list_describing_session_ids(&router_sessions),
        BTreeSet::from([described_session_id])
    );
    assert_eq!(
        router_sessions.description_in_flight_by_session_id[&described_session_id].asked_at,
        first_asked_at
    );
    drop(release_sender);
    let described_event = router_events_receiver
        .recv_timeout(LOOP_END_TIMEOUT_DURATION)
        .expect("the answer is reported");
    drop(
        session_server_thread
            .join()
            .expect("the stand-in session ended"),
    );
    assert_eq!(
        router_events_receiver
            .recv_timeout(NO_FURTHER_EVENT_DURATION)
            .err(),
        Some(RecvTimeoutError::Timeout),
        "one description ran"
    );
    serve_router_event(
        runtime_directory.path(),
        None,
        &build_test_executable_watch(),
        None,
        &mut router_sessions,
        &mut build_no_remote_state(),
        &router_events_sender,
        described_event,
    );
    assert_eq!(
        list_describing_session_ids(&router_sessions),
        BTreeSet::new()
    );
    assert_eq!(
        router_sessions.session_registry,
        SessionRegistry::from([(
            described_session_id,
            SessionRecord {
                session_name: "S-quiet-lake".to_string(),
                socket_address,
                process_id: NO_SUCH_PROCESS_ID,
                has_exit_watcher: false,
                session_start: None,
            },
        )])
    );

    ask_session(&mut router_sessions);

    assert_eq!(
        router_sessions
            .description_in_flight_by_session_id
            .keys()
            .copied()
            .collect::<Vec<SessionId>>(),
        vec![described_session_id],
        "an applied answer lets the session be asked again"
    );
}

/// Advertise `session_id` in `runtime_directory` with an endpoint file and a
/// listener bound at its address, and hand back that listener.
pub(super) fn advertise_listening_session(
    runtime_directory: &Path,
    session_id: SessionId,
) -> Listener {
    let socket_address = compute_socket_address(runtime_directory, session_id);
    let session_listener = bind_test_session_listener(&socket_address);
    write_test_endpoint_file(runtime_directory, session_id, &socket_address);
    session_listener
}

/// The refusal [`build_refused_result`] gives for `refusal_message`: an
/// [`IpcErrorCode::RequestFailed`] error carrying it.
fn build_expected_refusal(refusal_message: &str) -> RouterResult {
    RouterResult::Error(IpcErrorPayload {
        code: IpcErrorCode::RequestFailed,
        message: refusal_message.to_string(),
    })
}

#[test]
fn a_lookup_by_id_for_a_listening_session_that_does_not_answer_says_so() {
    let silent_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let session_listener = advertise_listening_session(runtime_directory.path(), silent_session_id);
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    insert_description_in_flight(
        &mut router_sessions,
        silent_session_id,
        compute_expired_asked_at(),
    );

    let lookup_started_at = Instant::now();
    let router_result = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        None,
        SessionSelector::SessionId(silent_session_id),
    );

    assert!(
        lookup_started_at.elapsed() < PROMPT_ANSWER_DURATION,
        "a session asked 5 seconds ago is not waited for again"
    );
    assert_eq!(
        router_result,
        build_expected_refusal(&format!(
            "session {silent_session_id} is running but did not answer: it did not answer \
             within 5 seconds"
        ))
    );
    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    drop(session_listener);
}

#[test]
fn a_gone_answer_after_the_endpoint_file_was_rewritten_asks_the_session_again() {
    // The description read one endpoint file and found nothing listening. The
    // session has since bound again and written a new endpoint file: it is
    // asked again, and that answer registers it.
    let rebound_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let socket_address = compute_socket_address(runtime_directory.path(), rebound_session_id);
    let session_server_thread = spawn_session_server_answering_one_connection(
        &socket_address,
        rebound_session_id,
        "S-quiet-lake",
        UNIX_EPOCH + Duration::from_secs(1_700_000_000),
    );
    write_test_endpoint_file(
        runtime_directory.path(),
        rebound_session_id,
        &socket_address,
    );
    let described_endpoint_file = EndpointFile {
        socket_address: socket_address.clone(),
        connection_token: ConnectionToken::from_secret("a".repeat(64)),
        process_id: NO_SUCH_PROCESS_ID,
    };
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    serve_router_event_and_settle(
        runtime_directory.path(),
        &mut router_sessions,
        RouterEvent::SessionDescribed {
            session_id: rebound_session_id,
            described_session_origin: DescribedSessionOrigin::ThisUser,
            described_endpoint_file: Some(described_endpoint_file),
            description_answer: Err(CliError::SessionNotFound {
                session_name: rebound_session_id.to_string(),
            }),
        },
    );

    assert_eq!(
        router_sessions.session_registry,
        SessionRegistry::from([(
            rebound_session_id,
            SessionRecord {
                session_name: "S-quiet-lake".to_string(),
                socket_address,
                process_id: NO_SUCH_PROCESS_ID,
                has_exit_watcher: false,
                session_start: None,
            },
        )])
    );
    assert!(
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), rebound_session_id)
            .exists(),
        "the endpoint file of the session that bound again is left in place"
    );
    drop(
        session_server_thread
            .join()
            .expect("the stand-in session ended"),
    );
}

#[test]
fn a_gone_answer_with_the_endpoint_file_unchanged_removes_every_file_the_session_left() {
    let gone_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let endpoint_path =
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), gone_session_id);
    let gone_endpoint_file = EndpointFile {
        socket_address: compute_socket_address(runtime_directory.path(), gone_session_id),
        connection_token: ConnectionToken::from_secret("a".repeat(64)),
        process_id: NO_SUCH_PROCESS_ID,
    };
    gone_endpoint_file
        .write_to_path(&endpoint_path)
        .expect("the endpoint file is written");
    let resume_file_path = build_aged_resume_file(
        runtime_directory.path(),
        gone_session_id,
        PAST_RESTART_WINDOW_DURATION,
    );
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    serve_router_event_and_settle(
        runtime_directory.path(),
        &mut router_sessions,
        RouterEvent::SessionDescribed {
            session_id: gone_session_id,
            described_session_origin: DescribedSessionOrigin::ThisUser,
            described_endpoint_file: Some(gone_endpoint_file),
            description_answer: Err(CliError::SessionNotFound {
                session_name: gone_session_id.to_string(),
            }),
        },
    );

    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert_eq!(
        find_unanswered_session_reason(&router_sessions, gone_session_id),
        None
    );
    assert!(!endpoint_path.exists(), "the endpoint file is removed");
    assert!(!resume_file_path.exists(), "the resume file is removed");
}

#[test]
fn an_answer_applied_after_the_endpoint_file_was_removed_mid_swap_says_it_is_restarting() {
    // The old image removed its endpoint file on its way out, and its resume
    // file is inside the window: the new image has not bound yet.
    let replacing_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let resume_file_path = build_aged_resume_file(
        runtime_directory.path(),
        replacing_session_id,
        INSIDE_RESTART_WINDOW_DURATION,
    );
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    serve_router_event_and_settle(
        runtime_directory.path(),
        &mut router_sessions,
        RouterEvent::SessionDescribed {
            session_id: replacing_session_id,
            described_session_origin: DescribedSessionOrigin::ThisUser,
            described_endpoint_file: None,
            description_answer: Err(CliError::SessionNotFound {
                session_name: replacing_session_id.to_string(),
            }),
        },
    );

    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert_eq!(
        find_unanswered_session_reason(&router_sessions, replacing_session_id),
        Some("it is restarting".to_string())
    );
    assert!(
        resume_file_path.exists(),
        "the resume file of the swap in flight is left in place"
    );
}

#[test]
fn an_answer_applied_after_the_endpoint_file_was_removed_clears_what_the_session_left() {
    // The session answered and then ended: its endpoint file is gone, and an
    // old resume file is left.
    let ended_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let resume_file_path = build_aged_resume_file(
        runtime_directory.path(),
        ended_session_id,
        PAST_RESTART_WINDOW_DURATION,
    );
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    serve_router_event_and_settle(
        runtime_directory.path(),
        &mut router_sessions,
        RouterEvent::SessionDescribed {
            session_id: ended_session_id,
            described_session_origin: DescribedSessionOrigin::ThisUser,
            described_endpoint_file: None,
            description_answer: Ok(build_test_session_overview(
                ended_session_id,
                "S-quiet-lake",
                UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            )),
        },
    );

    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert_eq!(
        find_unanswered_session_reason(&router_sessions, ended_session_id),
        None
    );
    assert!(!resume_file_path.exists(), "the old resume file is removed");
}

#[test]
fn a_lookup_by_id_for_an_unknown_session_is_not_found_at_once_while_another_does_not_answer() {
    // One advertised session was asked just now and has not answered. A lookup
    // naming another id does not wait for it, and gets the plain refusal.
    let silent_session_id = SessionId::new();
    let unknown_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let session_listener = advertise_listening_session(runtime_directory.path(), silent_session_id);
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    insert_description_in_flight(&mut router_sessions, silent_session_id, Instant::now());

    let lookup_started_at = Instant::now();
    let router_result = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        None,
        SessionSelector::SessionId(unknown_session_id),
    );

    assert!(
        lookup_started_at.elapsed() < PROMPT_ANSWER_DURATION,
        "the lookup does not wait for another session's description"
    );
    assert_eq!(
        router_result,
        RouterResult::Error(IpcErrorPayload {
            code: IpcErrorCode::NotFound,
            message: format!("no session {unknown_session_id} is running"),
        })
    );
    drop(session_listener);
}

#[test]
fn a_lookup_by_name_while_sessions_do_not_answer_counts_them() {
    let first_silent_session_id = SessionId::new();
    let second_silent_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let first_session_listener =
        advertise_listening_session(runtime_directory.path(), first_silent_session_id);
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    insert_description_in_flight(
        &mut router_sessions,
        first_silent_session_id,
        compute_expired_asked_at(),
    );
    let lookup_quiet_lake = |router_sessions: &mut RouterSessions| {
        run_attach_lookup(
            runtime_directory.path(),
            router_sessions,
            None,
            SessionSelector::SessionName("S-quiet-lake".to_string()),
        )
    };

    assert_eq!(
        lookup_quiet_lake(&mut router_sessions),
        build_expected_refusal(
            "No session named `S-quiet-lake` answered. 1 running session did not answer, so its name is unknown."
        )
    );

    let second_session_listener =
        advertise_listening_session(runtime_directory.path(), second_silent_session_id);
    insert_description_in_flight(
        &mut router_sessions,
        second_silent_session_id,
        compute_expired_asked_at(),
    );

    assert_eq!(
        lookup_quiet_lake(&mut router_sessions),
        build_expected_refusal(
            "No session named `S-quiet-lake` answered. 2 running sessions did not answer, so their names are unknown."
        )
    );
    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    drop(first_session_listener);
    drop(second_session_listener);
}

#[test]
fn a_lookup_by_id_for_a_session_on_another_protocol_version_names_the_failure() {
    let mismatched_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let socket_address = compute_socket_address(runtime_directory.path(), mismatched_session_id);
    let session_server_thread = spawn_version_mismatched_session_server(&socket_address);
    write_test_endpoint_file(
        runtime_directory.path(),
        mismatched_session_id,
        &socket_address,
    );
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    let router_result = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        None,
        SessionSelector::SessionId(mismatched_session_id),
    );
    session_server_thread
        .join()
        .expect("the stand-in session ended");

    assert_eq!(
        router_result,
        build_expected_refusal(&format!(
            "session {mismatched_session_id} is running but did not answer: IPC unavailable: the \
             session settled on protocol version {}, which is outside the {MIN_PROTOCOL_VERSION} \
             to {PROTOCOL_VERSION} this koshi asked for",
            PROTOCOL_VERSION + 1
        ))
    );
    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
}

#[test]
fn a_lookup_by_id_for_a_listening_session_with_an_unreadable_endpoint_file_names_the_failure() {
    let unreadable_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let endpoint_path =
        write_unreadable_endpoint_file(runtime_directory.path(), unreadable_session_id);
    let session_listener = bind_test_session_listener(&compute_socket_address(
        runtime_directory.path(),
        unreadable_session_id,
    ));
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    let router_result = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        None,
        SessionSelector::SessionId(unreadable_session_id),
    );

    assert_eq!(
        router_result,
        build_expected_refusal(&format!(
            "session {unreadable_session_id} is running but did not answer: endpoint file {} is \
             unreadable: format 3 is not the 2 this build reads",
            endpoint_path.display()
        ))
    );
    assert_eq!(
        list_describing_session_ids(&router_sessions),
        BTreeSet::new(),
        "a session with an unreadable endpoint file is not asked"
    );
    assert!(endpoint_path.exists(), "the endpoint file is left in place");
    drop(session_listener);
}

#[test]
fn a_lookup_by_id_for_an_advertised_session_replacing_its_image_says_it_is_restarting() {
    let replacing_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    write_test_endpoint_file(
        runtime_directory.path(),
        replacing_session_id,
        &compute_socket_address(runtime_directory.path(), replacing_session_id),
    );
    build_aged_resume_file(
        runtime_directory.path(),
        replacing_session_id,
        INSIDE_RESTART_WINDOW_DURATION,
    );
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    let router_result = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        None,
        SessionSelector::SessionId(replacing_session_id),
    );

    assert_eq!(
        router_result,
        build_expected_refusal(&format!(
            "session {replacing_session_id} is running but did not answer: it is restarting"
        ))
    );
    assert!(
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), replacing_session_id)
            .exists(),
        "the endpoint file is left in place"
    );
}

#[test]
fn a_lookup_by_name_for_a_listed_session_replacing_its_image_says_it_is_restarting() {
    let replacing_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    build_aged_resume_file(
        runtime_directory.path(),
        replacing_session_id,
        INSIDE_RESTART_WINDOW_DURATION,
    );
    let mut router_sessions = RouterSessions::from_session_registry(build_session_registry(&[(
        replacing_session_id,
        "S-quiet-lake",
    )]));

    let router_result = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        None,
        SessionSelector::SessionName("S-quiet-lake".to_string()),
    );

    assert_eq!(
        router_result,
        build_expected_refusal(
            "session named `S-quiet-lake` is running but did not answer: it is restarting"
        )
    );
    assert_eq!(
        router_sessions.session_registry,
        build_session_registry(&[(replacing_session_id, "S-quiet-lake")]),
        "the session stays in the list across the swap"
    );
}

/// A session record this router holds no exit watcher for, at `socket_address`.
fn build_unwatched_session_record(socket_address: String) -> SessionRecord {
    SessionRecord {
        session_name: "S-quiet-lake".to_string(),
        socket_address,
        process_id: 4242,
        has_exit_watcher: false,
        session_start: None,
    }
}

#[test]
fn the_liveness_probe_removes_only_unwatched_sessions_nothing_listens_for() {
    let gone_session_id = SessionId::new();
    let live_session_id = SessionId::new();
    let watched_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let gone_socket_address = compute_socket_address(runtime_directory.path(), gone_session_id);
    write_test_endpoint_file(
        runtime_directory.path(),
        gone_session_id,
        &gone_socket_address,
    );
    let live_socket_address = compute_socket_address(runtime_directory.path(), live_session_id);
    let live_session_listener = bind_test_session_listener(&live_socket_address);
    let mut session_registry = build_session_registry(&[(watched_session_id, "S-loud-river")]);
    session_registry.insert(
        gone_session_id,
        build_unwatched_session_record(gone_socket_address),
    );
    session_registry.insert(
        live_session_id,
        build_unwatched_session_record(live_socket_address.clone()),
    );
    let mut router_sessions = RouterSessions::from_session_registry(session_registry);
    let (router_events_sender, router_events_receiver) = mpsc::channel();

    start_unwatched_session_probes(
        runtime_directory.path(),
        &mut router_sessions,
        &router_events_sender,
    );

    assert_eq!(
        router_sessions.probing_session_ids,
        BTreeSet::from([gone_session_id, live_session_id]),
        "the watched session is not probed"
    );
    settle_router_sessions(
        runtime_directory.path(),
        &mut router_sessions,
        &mut build_no_remote_state(),
        &router_events_sender,
        &router_events_receiver,
        is_nothing_in_flight,
    );
    let mut expected_session_registry =
        build_session_registry(&[(watched_session_id, "S-loud-river")]);
    expected_session_registry.insert(
        live_session_id,
        build_unwatched_session_record(live_socket_address),
    );
    assert_eq!(router_sessions.session_registry, expected_session_registry);
    assert!(
        !EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), gone_session_id)
            .exists(),
        "the gone session's endpoint file is removed"
    );
    drop(live_session_listener);
}

#[test]
fn an_unwatched_session_that_is_gone_leaves_the_list_and_the_loop_ends_idle() {
    let gone_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();

    let (router_exit, remaining_session_registry) = run_queued_dispatch_loop(
        runtime_directory.path(),
        SessionRegistry::from([(
            gone_session_id,
            build_unwatched_session_record(compute_socket_address(
                runtime_directory.path(),
                gone_session_id,
            )),
        )]),
        Vec::new(),
        TEST_LIVENESS_CHECK_INTERVAL_DURATION,
    );

    assert_eq!(router_exit, RouterExit::Idle);
    assert_eq!(remaining_session_registry, SessionRegistry::new());
}

#[test]
fn a_full_event_queue_does_not_hold_off_a_probe_that_is_due() {
    // The probe interval is zero, so a probe is due on the first turn. The
    // restart and then 1 000 row requests are queued before the loop starts.
    // The loop starts the probe and serves the restart on its first turn. On
    // its second it answers every row request still queued and ends: the
    // probe reaches the session's listener, and all 1 000 row requests are
    // answered.
    const QUEUED_ROW_REQUEST_COUNT: usize = 1_000;
    let probed_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let socket_address = compute_socket_address(runtime_directory.path(), probed_session_id);
    let session_listener = bind_test_session_listener(&socket_address);
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    router_events_sender
        .send(RouterEvent::RestartDue)
        .expect("the restart is queued");
    let rows_receivers: Vec<Receiver<RemoteSessionListing>> = (0..QUEUED_ROW_REQUEST_COUNT)
        .map(|_| {
            let (rows_sender, rows_receiver) = mpsc::channel();
            router_events_sender
                .send(RouterEvent::Admission(AdmissionAsk::ListRows {
                    scope: TokenScope::HostWide,
                    response_sender: rows_sender,
                }))
                .expect("the row request is queued");
            rows_receiver
        })
        .collect();
    let held_runtime_directory = runtime_directory.path().to_path_buf();
    let session_registry = SessionRegistry::from([(
        probed_session_id,
        build_unwatched_session_record(socket_address),
    )]);
    let expected_rows = RemoteSessionListing {
        session_rows: list_remote_session_rows(&session_registry, &TokenScope::HostWide),
        has_whole_machine_grant: true,
        unanswered_session_count: 0,
    };
    let loop_thread = std::thread::spawn(move || {
        let mut router_sessions = RouterSessions::from_session_registry(session_registry);
        run_dispatch_loop(
            &held_runtime_directory,
            None,
            &build_test_executable_watch(),
            None,
            &router_events_sender,
            &router_events_receiver,
            &RouterRequestGate::default(),
            TEST_IDLE_EXIT_DURATION,
            Duration::ZERO,
            &mut router_sessions,
            &mut build_no_remote_state(),
        )
    });

    let (probe_accepted_sender, probe_accepted_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let probe_connection = session_listener.accept();
        let _ = probe_accepted_sender.send(());
        drop(probe_connection);
    });

    probe_accepted_receiver
        .recv_timeout(LOOP_END_TIMEOUT_DURATION)
        .expect("the probe reaches the session");
    assert_eq!(join_dispatch_loop_thread(loop_thread), RouterExit::Restart);
    let answered_row_request_count = rows_receivers
        .iter()
        .filter(|rows_receiver| rows_receiver.try_recv().as_ref() == Ok(&expected_rows))
        .count();
    assert_eq!(answered_row_request_count, QUEUED_ROW_REQUEST_COUNT);
}

#[test]
fn a_probe_reports_on_the_events_channel_and_a_second_start_while_it_runs_starts_nothing() {
    // Nothing listens at the listed address. The list changes only once the
    // probe's report is applied.
    let probed_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(build_session_registry(&[(
        probed_session_id,
        "S-quiet-lake",
    )]));
    let (router_events_sender, router_events_receiver) = mpsc::channel();

    start_session_probe(
        runtime_directory.path(),
        &mut router_sessions,
        probed_session_id,
        &router_events_sender,
    )
    .expect("the probe starts");
    start_session_probe(
        runtime_directory.path(),
        &mut router_sessions,
        probed_session_id,
        &router_events_sender,
    )
    .expect("a second start while the probe runs is no failure");

    assert_eq!(
        router_sessions.probing_session_ids,
        BTreeSet::from([probed_session_id])
    );
    assert_eq!(
        router_sessions.session_registry,
        build_session_registry(&[(probed_session_id, "S-quiet-lake")]),
        "nothing changes before the probe's report is applied"
    );
    let probe_event = router_events_receiver
        .recv_timeout(LOOP_END_TIMEOUT_DURATION)
        .expect("the probe reports");
    assert_eq!(
        router_events_receiver
            .recv_timeout(NO_FURTHER_EVENT_DURATION)
            .err(),
        Some(RecvTimeoutError::Timeout),
        "one probe ran"
    );
    match probe_event {
        RouterEvent::SessionProbed {
            session_id,
            probed_endpoint_file,
            session_probe_outcome: SessionProbeOutcome::NoListener,
        } => {
            assert_eq!(session_id, probed_session_id);
            assert_eq!(probed_endpoint_file, None);
        }
        _ => panic!("the probe reported something other than finding nothing listening"),
    }
}

#[cfg(unix)]
#[test]
fn a_probe_starts_without_waiting_for_the_endpoint_file_it_reads() {
    // The endpoint file is a FIFO: opening it waits until a writer opens it.
    // The probe's thread waits there, and the start returns at once. The test
    // then writes `x`, which the probe reads as an unreadable endpoint file.
    let probed_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let endpoint_path =
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), probed_session_id);
    let endpoint_path_text = std::ffi::CString::new(endpoint_path.as_os_str().as_encoded_bytes())
        .expect("the path holds no NUL byte");
    assert_eq!(
        // SAFETY: `endpoint_path_text` is a NUL-terminated path that lives for
        // the call.
        unsafe { libc::mkfifo(endpoint_path_text.as_ptr(), 0o600) },
        0,
        "the FIFO is made"
    );
    let mut router_sessions = RouterSessions::from_session_registry(build_session_registry(&[(
        probed_session_id,
        "S-quiet-lake",
    )]));
    let (router_events_sender, router_events_receiver) = mpsc::channel();

    let (probe_start_sender, probe_start_receiver) = mpsc::channel();
    let probe_runtime_directory = runtime_directory.path().to_path_buf();
    let probe_events_sender = router_events_sender.clone();
    std::thread::spawn(move || {
        let probe_start = start_session_probe(
            &probe_runtime_directory,
            &mut router_sessions,
            probed_session_id,
            &probe_events_sender,
        );
        let _ = probe_start_sender.send((probe_start.is_ok(), router_sessions.probing_session_ids));
    });

    assert_eq!(
        probe_start_receiver
            .recv_timeout(PROMPT_ANSWER_DURATION)
            .expect("the probe does not wait on the calling thread"),
        (true, BTreeSet::from([probed_session_id]))
    );
    std::fs::write(&endpoint_path, b"x").expect("the FIFO takes a writer");
    match router_events_receiver.recv_timeout(LOOP_END_TIMEOUT_DURATION) {
        Ok(RouterEvent::SessionProbed {
            session_id,
            probed_endpoint_file,
            session_probe_outcome:
                SessionProbeOutcome::EndpointFileUnreadable {
                    endpoint_file_error,
                },
        }) => {
            assert_eq!(session_id, probed_session_id);
            assert_eq!(probed_endpoint_file, None);
            assert_eq!(
                endpoint_file_error.to_string(),
                format!(
                    "endpoint file {} is unreadable: expected value at line 1 column 1",
                    endpoint_path.display()
                )
            );
        }
        Ok(_) => panic!("the probe reported something other than the unreadable file"),
        Err(receive_error) => panic!("the probe did not report: {receive_error:?}"),
    }
}

#[test]
fn a_probe_that_finds_nothing_while_the_endpoint_file_turned_unreadable_removes_nothing() {
    // The probe read a good endpoint file and found nothing listening. The
    // file cannot be read when the report is applied: it reads as rebound.
    let unreadable_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let probed_endpoint_file = EndpointFile {
        socket_address: compute_socket_address(runtime_directory.path(), unreadable_session_id),
        connection_token: ConnectionToken::from_secret("a".repeat(64)),
        process_id: NO_SUCH_PROCESS_ID,
    };
    let endpoint_path =
        write_unreadable_endpoint_file(runtime_directory.path(), unreadable_session_id);
    let mut router_sessions = RouterSessions::from_session_registry(build_session_registry(&[(
        unreadable_session_id,
        "S-quiet-lake",
    )]));

    let session_probe_verdict = apply_session_probe(
        runtime_directory.path(),
        &mut router_sessions,
        unreadable_session_id,
        Some(&probed_endpoint_file),
        SessionProbeOutcome::NoListener,
    );

    assert_eq!(
        session_probe_verdict,
        SessionProbeVerdict::NothingListening(SessionRemoval::Rebound)
    );
    assert_eq!(
        router_sessions.session_registry,
        build_session_registry(&[(unreadable_session_id, "S-quiet-lake")])
    );
    assert!(endpoint_path.exists(), "the endpoint file is left in place");
}

#[test]
fn a_gone_answer_while_the_endpoint_file_turned_unreadable_removes_nothing() {
    // The description read a good endpoint file and found nothing listening.
    // The file cannot be read when the answer is applied.
    let unreadable_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let described_endpoint_file = EndpointFile {
        socket_address: compute_socket_address(runtime_directory.path(), unreadable_session_id),
        connection_token: ConnectionToken::from_secret("a".repeat(64)),
        process_id: NO_SUCH_PROCESS_ID,
    };
    let endpoint_path =
        write_unreadable_endpoint_file(runtime_directory.path(), unreadable_session_id);
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    serve_router_event_and_settle(
        runtime_directory.path(),
        &mut router_sessions,
        RouterEvent::SessionDescribed {
            session_id: unreadable_session_id,
            described_session_origin: DescribedSessionOrigin::ThisUser,
            described_endpoint_file: Some(described_endpoint_file),
            description_answer: Err(CliError::SessionNotFound {
                session_name: unreadable_session_id.to_string(),
            }),
        },
    );

    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert_eq!(
        find_unanswered_session_reason(&router_sessions, unreadable_session_id),
        Some(format!(
            "endpoint file {} is unreadable: format 3 is not the 2 this build reads",
            endpoint_path.display()
        ))
    );
    assert!(endpoint_path.exists(), "the endpoint file is left in place");
}

#[test]
fn a_probe_that_finds_nothing_after_the_endpoint_file_was_rewritten_removes_nothing() {
    // The probe read one endpoint file and found nothing at its address. The
    // session has since bound again and written a new endpoint file.
    let rebound_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let socket_address = compute_socket_address(runtime_directory.path(), rebound_session_id);
    write_test_endpoint_file(
        runtime_directory.path(),
        rebound_session_id,
        &socket_address,
    );
    let probed_endpoint_file = EndpointFile {
        socket_address,
        connection_token: ConnectionToken::from_secret("a".repeat(64)),
        process_id: NO_SUCH_PROCESS_ID,
    };
    let mut router_sessions = RouterSessions::from_session_registry(build_session_registry(&[(
        rebound_session_id,
        "S-quiet-lake",
    )]));
    router_sessions
        .probing_session_ids
        .insert(rebound_session_id);

    let session_probe_verdict = apply_session_probe(
        runtime_directory.path(),
        &mut router_sessions,
        rebound_session_id,
        Some(&probed_endpoint_file),
        SessionProbeOutcome::NoListener,
    );

    assert_eq!(
        session_probe_verdict,
        SessionProbeVerdict::NothingListening(SessionRemoval::Rebound)
    );
    assert_eq!(
        router_sessions.session_registry,
        build_session_registry(&[(rebound_session_id, "S-quiet-lake")])
    );
    assert_eq!(router_sessions.probing_session_ids, BTreeSet::new());
    assert!(
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), rebound_session_id)
            .exists(),
        "the endpoint file is left in place"
    );
}

#[test]
fn a_probe_report_for_a_session_no_longer_listed_changes_nothing() {
    let removed_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    write_test_endpoint_file(
        runtime_directory.path(),
        removed_session_id,
        &compute_socket_address(runtime_directory.path(), removed_session_id),
    );
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    router_sessions
        .probing_session_ids
        .insert(removed_session_id);

    let session_probe_verdict = apply_session_probe(
        runtime_directory.path(),
        &mut router_sessions,
        removed_session_id,
        None,
        SessionProbeOutcome::NoListener,
    );

    assert_eq!(session_probe_verdict, SessionProbeVerdict::NotListed);
    assert_eq!(router_sessions.probing_session_ids, BTreeSet::new());
    assert!(
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), removed_session_id)
            .exists(),
        "the endpoint file is left in place"
    );
}

/// An attach lookup for `session_selector` waiting on the probe of
/// `probed_session_id`, awaiting no description, answering on
/// `response_sender`.
fn build_attach_lookup_waiting_on_probe(
    session_selector: SessionSelector,
    probed_session_id: SessionId,
    response_sender: Sender<RouterResult>,
) -> WaitingAttachLookup {
    WaitingAttachLookup {
        session_selector,
        awaited_session_ids: BTreeSet::new(),
        unlisted_session_count: 0,
        unread_paths: Vec::new(),
        answer_deadline: Instant::now() + SESSION_DISCOVERY_TIMEOUT_DURATION,
        probed_session_id: Some(probed_session_id),
        response_sender,
    }
}

#[test]
fn a_lookup_waiting_on_a_probe_that_found_the_session_rebound_waits_for_a_new_probe() {
    // The new probe finds nothing listening and no endpoint file: the session
    // is removed and the lookup answered.
    let rebound_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(build_session_registry(&[(
        rebound_session_id,
        "S-quiet-lake",
    )]));
    let (response_sender, response_receiver) = mpsc::channel();
    router_sessions
        .waiting_attach_lookups
        .push(build_attach_lookup_waiting_on_probe(
            SessionSelector::SessionId(rebound_session_id),
            rebound_session_id,
            response_sender,
        ));
    let (router_events_sender, router_events_receiver) = mpsc::channel();

    hand_probe_verdict_to_attach_lookups(
        runtime_directory.path(),
        &mut router_sessions,
        &router_events_sender,
        rebound_session_id,
        &SessionProbeVerdict::NothingListening(SessionRemoval::Rebound),
    );

    assert_eq!(
        router_sessions.probing_session_ids,
        BTreeSet::from([rebound_session_id])
    );
    assert_eq!(router_sessions.waiting_attach_lookups.len(), 1);
    assert_eq!(response_receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
    settle_router_sessions(
        runtime_directory.path(),
        &mut router_sessions,
        &mut build_no_remote_state(),
        &router_events_sender,
        &router_events_receiver,
        is_nothing_in_flight,
    );
    assert_eq!(
        response_receiver.try_recv(),
        Ok(RouterResult::Error(IpcErrorPayload {
            code: IpcErrorCode::NotFound,
            message: format!("no session {rebound_session_id} is running"),
        }))
    );
    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
}

#[test]
fn a_lookup_waiting_on_a_probe_of_a_session_since_removed_resolves_its_selector_again() {
    let removed_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let (response_sender, response_receiver) = mpsc::channel();
    router_sessions
        .waiting_attach_lookups
        .push(build_attach_lookup_waiting_on_probe(
            SessionSelector::SessionId(removed_session_id),
            removed_session_id,
            response_sender,
        ));
    let router_events_sender = build_unread_router_events_sender();

    hand_probe_verdict_to_attach_lookups(
        runtime_directory.path(),
        &mut router_sessions,
        &router_events_sender,
        removed_session_id,
        &SessionProbeVerdict::NotListed,
    );

    assert_eq!(
        router_sessions
            .waiting_attach_lookups
            .iter()
            .map(|attach_lookup| attach_lookup.probed_session_id)
            .collect::<Vec<Option<SessionId>>>(),
        vec![None]
    );
    assert_eq!(response_receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
    advance_waiting_requests(
        runtime_directory.path(),
        &mut router_sessions,
        &mut build_no_remote_state(),
        &router_events_sender,
        Instant::now(),
    );
    assert_eq!(
        response_receiver.try_recv(),
        Ok(RouterResult::Error(IpcErrorPayload {
            code: IpcErrorCode::NotFound,
            message: format!("no session {removed_session_id} is running"),
        }))
    );
}

#[test]
fn only_the_lookups_waiting_on_a_probe_that_could_not_connect_are_refused_naming_the_failure() {
    // Two lookups wait on the probe of one session, and a third on another
    // session's probe.
    let unreachable_session_id = SessionId::new();
    let other_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(build_session_registry(&[
        (unreachable_session_id, "S-quiet-lake"),
        (other_session_id, "S-loud-river"),
    ]));
    let (by_id_sender, by_id_receiver) = mpsc::channel();
    let (by_name_sender, by_name_receiver) = mpsc::channel();
    let (other_sender, other_receiver) = mpsc::channel();
    router_sessions.waiting_attach_lookups = vec![
        build_attach_lookup_waiting_on_probe(
            SessionSelector::SessionId(unreachable_session_id),
            unreachable_session_id,
            by_id_sender,
        ),
        build_attach_lookup_waiting_on_probe(
            SessionSelector::SessionName("S-quiet-lake".to_string()),
            unreachable_session_id,
            by_name_sender,
        ),
        build_attach_lookup_waiting_on_probe(
            SessionSelector::SessionId(other_session_id),
            other_session_id,
            other_sender,
        ),
    ];

    hand_probe_verdict_to_attach_lookups(
        runtime_directory.path(),
        &mut router_sessions,
        &build_unread_router_events_sender(),
        unreachable_session_id,
        &SessionProbeVerdict::Unreachable {
            connect_error_text: "all pipe instances are busy".to_string(),
        },
    );

    let expected_refusal =
        build_expected_refusal("the session could not be reached: all pipe instances are busy");
    assert_eq!(by_id_receiver.try_recv(), Ok(expected_refusal.clone()));
    assert_eq!(by_name_receiver.try_recv(), Ok(expected_refusal));
    assert_eq!(other_receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(
        router_sessions
            .waiting_attach_lookups
            .iter()
            .map(|attach_lookup| attach_lookup.probed_session_id)
            .collect::<Vec<Option<SessionId>>>(),
        vec![Some(other_session_id)]
    );
    assert_eq!(
        router_sessions.session_registry,
        build_session_registry(&[
            (unreachable_session_id, "S-quiet-lake"),
            (other_session_id, "S-loud-river"),
        ]),
        "a session something is at stays listed"
    );
}

#[test]
fn a_sent_answer_keeps_its_wait_open_past_the_deadline_and_wakes_the_dispatcher_now() {
    let answered_session_id = SessionId::new();
    let now = Instant::now();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    insert_description_in_flight(
        &mut router_sessions,
        answered_session_id,
        compute_expired_asked_at(),
    );
    router_sessions.description_in_flight_by_session_id[&answered_session_id]
        .is_answer_sent
        .store(true, Ordering::SeqCst);
    let (response_sender, _response_receiver) = mpsc::channel();
    router_sessions
        .waiting_attach_lookups
        .push(WaitingAttachLookup {
            session_selector: SessionSelector::SessionId(answered_session_id),
            awaited_session_ids: BTreeSet::from([answered_session_id]),
            unlisted_session_count: 0,
            unread_paths: Vec::new(),
            answer_deadline: now,
            probed_session_id: None,
            response_sender,
        });

    assert_eq!(
        find_description_wait_end(
            &router_sessions,
            &BTreeSet::from([answered_session_id]),
            now,
            now
        ),
        Some(now)
    );
    assert_eq!(
        find_earliest_description_due_at(&router_sessions, now),
        Some(now)
    );
    assert_eq!(
        find_next_waiting_request_wake_at(&router_sessions, now),
        Some(now)
    );
}

#[test]
fn a_description_answer_sent_before_the_wait_ended_is_applied_before_the_lookup_is_answered() {
    // The answer sits in the queue when the description's 5 seconds run out.
    let described_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let session_listener =
        advertise_listening_session(runtime_directory.path(), described_session_id);
    let described_endpoint_file = EndpointFile::load_from_path(
        &EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), described_session_id),
    )
    .expect("the endpoint file is read");
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    insert_description_in_flight(
        &mut router_sessions,
        described_session_id,
        compute_expired_asked_at(),
    );
    router_sessions.description_in_flight_by_session_id[&described_session_id]
        .is_answer_sent
        .store(true, Ordering::SeqCst);
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    router_events_sender
        .send(RouterEvent::SessionDescribed {
            session_id: described_session_id,
            described_session_origin: DescribedSessionOrigin::ThisUser,
            described_endpoint_file: Some(described_endpoint_file.clone()),
            description_answer: Ok(build_test_session_overview(
                described_session_id,
                "S-quiet-lake",
                UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            )),
        })
        .expect("the answer is queued");
    let (response_sender, response_receiver) = mpsc::channel();
    router_sessions
        .waiting_attach_lookups
        .push(WaitingAttachLookup {
            session_selector: SessionSelector::SessionId(described_session_id),
            awaited_session_ids: BTreeSet::from([described_session_id]),
            unlisted_session_count: 0,
            unread_paths: Vec::new(),
            answer_deadline: Instant::now(),
            probed_session_id: None,
            response_sender,
        });

    advance_waiting_requests(
        runtime_directory.path(),
        &mut router_sessions,
        &mut build_no_remote_state(),
        &router_events_sender,
        Instant::now(),
    );

    assert_eq!(response_receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
    settle_router_sessions(
        runtime_directory.path(),
        &mut router_sessions,
        &mut build_no_remote_state(),
        &router_events_sender,
        &router_events_receiver,
        |router_sessions| router_sessions.waiting_attach_lookups.is_empty(),
    );
    assert_eq!(
        response_receiver.try_recv(),
        Ok(RouterResult::Found(SessionAddress {
            session_id: described_session_id,
            session_name: "S-quiet-lake".to_string(),
            socket_address: described_endpoint_file.socket_address,
            process_id: NO_SUCH_PROCESS_ID,
        }))
    );
    drop(session_listener);
}

#[test]
fn the_description_wait_ends_at_the_first_answer_due_or_the_deadline() {
    let first_session_id = SessionId::new();
    let second_session_id = SessionId::new();
    let unawaited_session_id = SessionId::new();
    let now = Instant::now();
    let first_asked_at = now
        .checked_sub(Duration::from_secs(1))
        .expect("this clock reaches back 1 second");
    let second_asked_at = now
        .checked_sub(Duration::from_secs(3))
        .expect("this clock reaches back 3 seconds");
    let first_due_at = first_asked_at + SESSION_DISCOVERY_TIMEOUT_DURATION;
    let second_due_at = second_asked_at + SESSION_DISCOVERY_TIMEOUT_DURATION;
    let answer_deadline = now + SESSION_DISCOVERY_TIMEOUT_DURATION;
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    insert_description_in_flight(&mut router_sessions, first_session_id, first_asked_at);
    insert_description_in_flight(&mut router_sessions, second_session_id, second_asked_at);
    insert_description_in_flight(&mut router_sessions, unawaited_session_id, now);
    let both_awaited = BTreeSet::from([first_session_id, second_session_id]);

    assert_eq!(
        find_description_wait_end(
            &router_sessions,
            &BTreeSet::from([first_session_id]),
            answer_deadline,
            now
        ),
        Some(first_due_at),
        "one awaited description is waited for until it stops being due"
    );
    assert_eq!(
        find_description_wait_end(&router_sessions, &both_awaited, answer_deadline, now),
        Some(second_due_at),
        "several are waited for until the first stops being due"
    );
    assert_eq!(
        find_description_wait_end(
            &router_sessions,
            &both_awaited,
            now + Duration::from_secs(1),
            now
        ),
        Some(now + Duration::from_secs(1)),
        "a deadline before every due time ends the wait at the deadline"
    );
    assert_eq!(
        find_description_wait_end(&router_sessions, &BTreeSet::new(), answer_deadline, now),
        None,
        "a request awaiting nothing waits for nothing"
    );
    assert_eq!(
        find_description_wait_end(
            &router_sessions,
            &both_awaited,
            answer_deadline,
            second_due_at
        ),
        Some(first_due_at),
        "a description asked 5 seconds ago is waited for no more"
    );
    assert_eq!(
        find_description_wait_end(
            &router_sessions,
            &both_awaited,
            answer_deadline,
            first_due_at
        ),
        None
    );
    assert_eq!(
        find_description_wait_end(
            &router_sessions,
            &both_awaited,
            answer_deadline,
            answer_deadline
        ),
        None,
        "nothing is waited for at the deadline"
    );

    router_sessions
        .description_in_flight_by_session_id
        .remove(&second_session_id);

    assert_eq!(
        find_description_wait_end(&router_sessions, &both_awaited, answer_deadline, now),
        Some(first_due_at),
        "a description that answered is waited for no more"
    );
}

#[test]
fn a_lookup_by_id_awaits_that_session_alone_and_a_lookup_by_name_awaits_every_unlisted_one() {
    // Neither endpoint file can be read: the scan records both and starts no
    // thread.
    let first_session_id = SessionId::new();
    let second_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    write_unreadable_endpoint_file(runtime_directory.path(), first_session_id);
    write_unreadable_endpoint_file(runtime_directory.path(), second_session_id);
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let session_selectors = [
        SessionSelector::SessionId(first_session_id),
        SessionSelector::SessionId(SessionId::new()),
        SessionSelector::SessionName("S-quiet-lake".to_string()),
    ];

    for session_selector in session_selectors {
        start_attach_lookup(
            runtime_directory.path(),
            &mut router_sessions,
            &build_unread_router_events_sender(),
            ForeignSessionListing::default(),
            session_selector,
            mpsc::channel().0,
        );
    }

    let awaited_session_ids: Vec<BTreeSet<SessionId>> = router_sessions
        .waiting_attach_lookups
        .iter()
        .map(|attach_lookup| attach_lookup.awaited_session_ids.clone())
        .collect();
    assert_eq!(
        awaited_session_ids,
        vec![
            BTreeSet::from([first_session_id]),
            BTreeSet::new(),
            BTreeSet::from([first_session_id, second_session_id]),
        ]
    );
}

#[test]
fn a_reported_exit_for_a_session_that_still_listens_keeps_it_listed_and_unwatched() {
    // A Windows session that replaced its image serves on from a new process
    // at the same address. The exit of the old process is reported.
    let swapped_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let session_listener =
        advertise_listening_session(runtime_directory.path(), swapped_session_id);
    let socket_address = compute_socket_address(runtime_directory.path(), swapped_session_id);
    let mut session_registry = build_session_registry(&[(swapped_session_id, "S-quiet-lake")]);
    session_registry
        .get_mut(&swapped_session_id)
        .expect("the session is listed")
        .socket_address
        .clone_from(&socket_address);
    let mut router_sessions = RouterSessions::from_session_registry(session_registry);

    serve_router_event_and_settle(
        runtime_directory.path(),
        &mut router_sessions,
        RouterEvent::ChildExited(swapped_session_id),
    );

    assert_eq!(
        router_sessions.session_registry,
        SessionRegistry::from([(
            swapped_session_id,
            SessionRecord {
                session_name: "S-quiet-lake".to_string(),
                socket_address,
                process_id: NO_SUCH_PROCESS_ID,
                has_exit_watcher: false,
                session_start: None,
            },
        )]),
        "the record takes the process id the endpoint file names"
    );
    assert!(
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), swapped_session_id)
            .exists(),
        "the endpoint file of the image that serves is left in place"
    );
    drop(session_listener);
}

/// List `session_id` as `S-quiet-lake` at an address nothing listens at,
/// while its endpoint file in `runtime_directory` names the address a bound
/// listener serves. Hands back the list, that served address, and the
/// listener.
///
/// This is a session that restarted at a new address: on Unix, turning
/// `allow-other-users` on moves its socket into the shared directory.
fn build_session_registry_listing_a_moved_session(
    runtime_directory: &Path,
    session_id: SessionId,
) -> (SessionRegistry, String, Listener) {
    let session_listener = advertise_listening_session(runtime_directory, session_id);
    let served_socket_address = compute_socket_address(runtime_directory, session_id);
    let mut session_registry = build_session_registry(&[(session_id, "S-quiet-lake")]);
    session_registry
        .get_mut(&session_id)
        .expect("the session is listed")
        .socket_address = compute_socket_address(runtime_directory, SessionId::new());
    (session_registry, served_socket_address, session_listener)
}

#[test]
fn a_reported_exit_probes_the_address_the_endpoint_file_names_now() {
    let moved_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let (session_registry, served_socket_address, session_listener) =
        build_session_registry_listing_a_moved_session(runtime_directory.path(), moved_session_id);
    let mut router_sessions = RouterSessions::from_session_registry(session_registry);

    serve_router_event_and_settle(
        runtime_directory.path(),
        &mut router_sessions,
        RouterEvent::ChildExited(moved_session_id),
    );

    assert_eq!(
        router_sessions.session_registry,
        SessionRegistry::from([(
            moved_session_id,
            SessionRecord {
                session_name: "S-quiet-lake".to_string(),
                socket_address: served_socket_address,
                process_id: NO_SUCH_PROCESS_ID,
                has_exit_watcher: false,
                session_start: None,
            },
        )])
    );
    assert!(
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), moved_session_id)
            .exists(),
        "the endpoint file of the session that serves is left in place"
    );
    drop(session_listener);
}

#[test]
fn a_lookup_hands_out_the_address_the_endpoint_file_names_now() {
    let moved_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let (session_registry, served_socket_address, session_listener) =
        build_session_registry_listing_a_moved_session(runtime_directory.path(), moved_session_id);
    let mut router_sessions = RouterSessions::from_session_registry(session_registry);

    let router_result = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        None,
        SessionSelector::SessionId(moved_session_id),
    );

    assert_eq!(
        router_result,
        RouterResult::Found(SessionAddress {
            session_id: moved_session_id,
            session_name: "S-quiet-lake".to_string(),
            socket_address: served_socket_address.clone(),
            process_id: NO_SUCH_PROCESS_ID,
        })
    );
    assert_eq!(
        router_sessions.session_registry[&moved_session_id].socket_address,
        served_socket_address
    );
    drop(session_listener);
}

#[test]
fn a_reported_exit_for_a_session_whose_endpoint_file_cannot_be_read_removes_nothing() {
    // Nothing listens at the listed address, and the endpoint file, which
    // would name where the session listens now, cannot be read.
    let unreadable_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let endpoint_path =
        write_unreadable_endpoint_file(runtime_directory.path(), unreadable_session_id);
    let mut router_sessions = RouterSessions::from_session_registry(build_session_registry(&[(
        unreadable_session_id,
        "S-quiet-lake",
    )]));

    serve_router_event_and_settle(
        runtime_directory.path(),
        &mut router_sessions,
        RouterEvent::ChildExited(unreadable_session_id),
    );

    let mut expected_session_registry =
        build_session_registry(&[(unreadable_session_id, "S-quiet-lake")]);
    expected_session_registry
        .get_mut(&unreadable_session_id)
        .expect("the session is listed")
        .has_exit_watcher = false;
    assert_eq!(router_sessions.session_registry, expected_session_registry);
    assert!(endpoint_path.exists(), "the endpoint file is left in place");
}

#[test]
fn a_lookup_for_a_listed_session_whose_endpoint_file_cannot_be_read_names_the_failure() {
    let unreadable_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let endpoint_path =
        write_unreadable_endpoint_file(runtime_directory.path(), unreadable_session_id);
    let mut router_sessions = RouterSessions::from_session_registry(build_session_registry(&[(
        unreadable_session_id,
        "S-quiet-lake",
    )]));

    let router_result = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        None,
        SessionSelector::SessionId(unreadable_session_id),
    );

    assert_eq!(
        router_result,
        build_expected_refusal(&format!(
            "session {unreadable_session_id} is running but did not answer: endpoint file {} is \
             unreadable: format 3 is not the 2 this build reads",
            endpoint_path.display()
        ))
    );
    assert_eq!(
        router_sessions.session_registry,
        build_session_registry(&[(unreadable_session_id, "S-quiet-lake")]),
        "the session stays listed as it was"
    );
    assert!(endpoint_path.exists(), "the endpoint file is left in place");
}

#[test]
fn a_reported_exit_while_a_session_replaces_its_image_keeps_it_listed_and_unwatched() {
    // Nothing listens at the address, and the resume file is inside the
    // window: the session stays, and the liveness probe takes it over.
    let replacing_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    build_aged_resume_file(
        runtime_directory.path(),
        replacing_session_id,
        INSIDE_RESTART_WINDOW_DURATION,
    );
    let mut router_sessions = RouterSessions::from_session_registry(build_session_registry(&[(
        replacing_session_id,
        "S-quiet-lake",
    )]));

    serve_router_event_and_settle(
        runtime_directory.path(),
        &mut router_sessions,
        RouterEvent::ChildExited(replacing_session_id),
    );

    let mut expected_session_registry =
        build_session_registry(&[(replacing_session_id, "S-quiet-lake")]);
    expected_session_registry
        .get_mut(&replacing_session_id)
        .expect("the session is listed")
        .has_exit_watcher = false;
    assert_eq!(router_sessions.session_registry, expected_session_registry);
}

#[test]
fn a_reported_exit_removes_a_session_nothing_listens_for_at_once() {
    // The probe interval is one hour: only the exit report itself can empty
    // the list before the 5 second wait below runs out.
    const NEVER_DUE_LIVENESS_CHECK_INTERVAL_DURATION: Duration = Duration::from_secs(3600);
    let exited_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();

    let (router_exit, remaining_session_registry) = run_queued_dispatch_loop(
        runtime_directory.path(),
        build_session_registry(&[(exited_session_id, "S-quiet-lake")]),
        vec![RouterEvent::ChildExited(exited_session_id)],
        NEVER_DUE_LIVENESS_CHECK_INTERVAL_DURATION,
    );

    assert_eq!(router_exit, RouterExit::Idle);
    assert_eq!(remaining_session_registry, SessionRegistry::new());
}

#[test]
fn a_reported_exit_for_a_session_the_list_does_not_hold_removes_no_file() {
    // The endpoint file names a session the list does not hold: the report
    // starts no probe and leaves the file on the disk.
    let unlisted_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    write_test_endpoint_file(
        runtime_directory.path(),
        unlisted_session_id,
        &compute_socket_address(runtime_directory.path(), unlisted_session_id),
    );
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    serve_router_event_and_settle(
        runtime_directory.path(),
        &mut router_sessions,
        RouterEvent::ChildExited(unlisted_session_id),
    );

    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert!(
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), unlisted_session_id)
            .exists(),
        "the endpoint file is left in place"
    );
}

#[test]
fn a_remote_row_request_answers_at_once_and_lists_a_session_once_its_answer_arrives() {
    // The stand-in takes the description and answers it only once released.
    // The first rows are answered without it. Its answer then reaches the
    // dispatcher as `SessionDescribed`, and the next rows list it.
    let unlisted_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let socket_address = compute_socket_address(runtime_directory.path(), unlisted_session_id);
    let (release_sender, release_receiver) = mpsc::channel();
    let session_server_thread = spawn_session_server_answering_once_released(
        &socket_address,
        unlisted_session_id,
        "S-quiet-lake",
        UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        release_receiver,
    );
    write_test_endpoint_file(
        runtime_directory.path(),
        unlisted_session_id,
        &socket_address,
    );
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let list_session_rows = |router_sessions: &mut RouterSessions| {
        let (rows_sender, rows_receiver) = mpsc::channel();
        serve_remote_admission(
            runtime_directory.path(),
            None,
            router_sessions,
            &mut build_no_remote_state(),
            &router_events_sender,
            AdmissionAsk::ListRows {
                scope: TokenScope::HostWide,
                response_sender: rows_sender,
            },
        );
        rows_receiver.recv().expect("the rows are answered")
    };

    let first_rows_started_at = Instant::now();
    assert_eq!(
        list_session_rows(&mut router_sessions),
        RemoteSessionListing {
            session_rows: Vec::new(),
            has_whole_machine_grant: true,
            unanswered_session_count: 1,
        }
    );
    assert!(
        first_rows_started_at.elapsed() < PROMPT_ANSWER_DURATION,
        "the rows do not wait for the unanswered description"
    );
    drop(release_sender);
    let described_event = router_events_receiver
        .recv_timeout(LOOP_END_TIMEOUT_DURATION)
        .expect("the answer is reported");
    serve_router_event(
        runtime_directory.path(),
        None,
        &build_test_executable_watch(),
        None,
        &mut router_sessions,
        &mut build_no_remote_state(),
        &router_events_sender,
        described_event,
    );
    assert_eq!(
        list_session_rows(&mut router_sessions),
        RemoteSessionListing {
            session_rows: vec![RemoteSessionRow {
                session_id: unlisted_session_id,
                session_name: "S-quiet-lake".to_string(),
                started_by: None,
            }],
            has_whole_machine_grant: true,
            unanswered_session_count: 0,
        }
    );
    let listener = session_server_thread
        .join()
        .expect("the stand-in session ended");
    drop(listener);
}

#[test]
fn a_late_answer_that_reaches_the_dispatcher_registers_the_session() {
    // The session was asked 5 seconds ago. Its answer arrives after every
    // lookup waiting for it was answered.
    let described_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let socket_address = compute_socket_address(runtime_directory.path(), described_session_id);
    write_test_endpoint_file(
        runtime_directory.path(),
        described_session_id,
        &socket_address,
    );
    let described_endpoint_file = EndpointFile::load_from_path(
        &EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), described_session_id),
    )
    .expect("the endpoint file reads back");
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    insert_description_in_flight(
        &mut router_sessions,
        described_session_id,
        compute_expired_asked_at(),
    );

    serve_router_event_and_settle(
        runtime_directory.path(),
        &mut router_sessions,
        RouterEvent::SessionDescribed {
            session_id: described_session_id,
            described_session_origin: DescribedSessionOrigin::ThisUser,
            described_endpoint_file: Some(described_endpoint_file),
            description_answer: Ok(build_test_session_overview(
                described_session_id,
                "S-quiet-lake",
                UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            )),
        },
    );

    assert_eq!(
        router_sessions.session_registry,
        SessionRegistry::from([(
            described_session_id,
            SessionRecord {
                session_name: "S-quiet-lake".to_string(),
                socket_address,
                process_id: NO_SUCH_PROCESS_ID,
                has_exit_watcher: false,
                session_start: None,
            },
        )])
    );
    assert_eq!(
        list_describing_session_ids(&router_sessions),
        BTreeSet::new()
    );
}

#[test]
fn an_answer_for_a_session_already_listed_changes_nothing() {
    let listed_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(build_session_registry(&[(
        listed_session_id,
        "S-quiet-lake",
    )]));
    insert_description_in_flight(&mut router_sessions, listed_session_id, Instant::now());

    serve_router_event_and_settle(
        runtime_directory.path(),
        &mut router_sessions,
        RouterEvent::SessionDescribed {
            session_id: listed_session_id,
            described_session_origin: DescribedSessionOrigin::ThisUser,
            described_endpoint_file: None,
            description_answer: Ok(build_test_session_overview(
                listed_session_id,
                "S-loud-river",
                UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            )),
        },
    );

    assert_eq!(
        router_sessions.session_registry,
        build_session_registry(&[(listed_session_id, "S-quiet-lake")])
    );
    assert_eq!(
        list_describing_session_ids(&router_sessions),
        BTreeSet::new()
    );
}

/// The control-socket address of `session_id` another local user started,
/// under the placeholder shared directory `/srv/koshi-shared/5000`. Nothing
/// listens there.
fn build_foreign_socket_address(session_id: SessionId) -> String {
    compute_socket_address(Path::new("/srv/koshi-shared/5000"), session_id)
}

#[cfg(unix)]
#[test]
fn a_lookup_by_id_asks_only_the_other_users_session_it_names() {
    let first_foreign_session_id = SessionId::new();
    let second_foreign_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let shared_sessions_base_directory = build_test_runtime_directory();
    let mut planted_listeners = Vec::new();
    for foreign_session_id in [first_foreign_session_id, second_foreign_session_id] {
        planted_listeners.push(bind_test_session_listener(&advertise_foreign_session(
            shared_sessions_base_directory.path(),
            runtime_directory.path(),
            foreign_session_id,
        )));
    }
    let mut by_id_router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let mut by_name_router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    for (router_sessions, session_selector) in [
        (
            &mut by_id_router_sessions,
            SessionSelector::SessionId(first_foreign_session_id),
        ),
        (
            &mut by_name_router_sessions,
            SessionSelector::SessionName("S-quiet-lake".to_string()),
        ),
    ] {
        let foreign_session_listing = list_foreign_sessions_for_lookup(
            Some(shared_sessions_base_directory.path()),
            runtime_directory.path(),
            &router_sessions.session_registry,
            &session_selector,
        )
        .expect("the shared directory is read");
        start_attach_lookup(
            runtime_directory.path(),
            router_sessions,
            &build_unread_router_events_sender(),
            foreign_session_listing,
            session_selector,
            mpsc::channel().0,
        );
    }

    assert_eq!(
        list_describing_session_ids(&by_id_router_sessions),
        BTreeSet::from([first_foreign_session_id])
    );
    assert_eq!(
        list_describing_session_ids(&by_name_router_sessions),
        BTreeSet::from([first_foreign_session_id, second_foreign_session_id])
    );
    assert!(by_name_router_sessions
        .description_in_flight_by_session_id
        .values()
        .all(|description_in_flight| description_in_flight.is_other_user_session));
}

#[test]
fn a_listing_that_could_not_read_a_path_asks_no_other_users_session() {
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let listed_foreign_session_id = SessionId::new();
    let duplicated_foreign_session_id = SessionId::new();
    let duplicated_session = DuplicatedForeignSession {
        session_id: duplicated_foreign_session_id,
        advertisement_count: 2,
        owner_user_ids: vec![1001, 1002],
        reachable_owner_user_id: None,
    };

    let surveyed_session_ids = start_unlisted_session_descriptions(
        runtime_directory.path(),
        &mut router_sessions,
        &build_unread_router_events_sender(),
        Vec::new(),
        ForeignSessionListing {
            foreign_sessions: vec![(
                listed_foreign_session_id,
                ForeignSessionAdvertisement {
                    owner_user_id: 1001,
                    socket_address: build_foreign_socket_address(listed_foreign_session_id),
                },
            )],
            duplicated_sessions: vec![duplicated_session],
            unlisted_session_count: 0,
            unread_path: Some(UnreadPath {
                looked_up_path: PathBuf::from("/srv/koshi-shared"),
                read_error_text: "it holds more than 256 user folders".to_string(),
            }),
        },
    );

    assert_eq!(
        surveyed_session_ids,
        BTreeSet::from([duplicated_foreign_session_id])
    );
    assert_eq!(
        list_describing_session_ids(&router_sessions),
        BTreeSet::new()
    );
    assert_eq!(
        find_unanswered_session_reason(&router_sessions, listed_foreign_session_id),
        None
    );
    assert_eq!(
        find_unanswered_session_reason(&router_sessions, duplicated_foreign_session_id),
        Some(format!(
            "Session {duplicated_foreign_session_id} is advertised 2 times in the shared directory, by user ids 1001, 1002. koshi reaches none of them"
        ))
    );
}

#[test]
fn an_other_users_session_found_past_the_description_limit_is_not_asked() {
    // 16 descriptions of other users' sessions already run, with no thread
    // behind them.
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let running_foreign_session_ids: Vec<SessionId> = (0..MAX_OTHER_USER_DESCRIPTIONS_IN_FLIGHT)
        .map(|_| SessionId::new())
        .collect();
    for running_foreign_session_id in &running_foreign_session_ids {
        insert_description_in_flight(
            &mut router_sessions,
            *running_foreign_session_id,
            Instant::now(),
        );
        router_sessions
            .description_in_flight_by_session_id
            .get_mut(running_foreign_session_id)
            .expect("the description was inserted")
            .is_other_user_session = true;
    }
    let unasked_foreign_session_id = SessionId::new();
    let running_foreign_session_id = running_foreign_session_ids[0];

    let surveyed_session_ids = start_unlisted_session_descriptions(
        runtime_directory.path(),
        &mut router_sessions,
        &build_unread_router_events_sender(),
        ipc_client::list_own_sessions(runtime_directory.path())
            .expect("read the runtime directory"),
        ForeignSessionListing {
            foreign_sessions: vec![
                (
                    unasked_foreign_session_id,
                    ForeignSessionAdvertisement {
                        owner_user_id: 1001,
                        socket_address: build_foreign_socket_address(unasked_foreign_session_id),
                    },
                ),
                (
                    running_foreign_session_id,
                    ForeignSessionAdvertisement {
                        owner_user_id: 1001,
                        socket_address: build_foreign_socket_address(running_foreign_session_id),
                    },
                ),
            ],
            ..ForeignSessionListing::default()
        },
    );

    assert_eq!(
        surveyed_session_ids,
        BTreeSet::from([unasked_foreign_session_id, running_foreign_session_id])
    );
    assert_eq!(
        list_describing_session_ids(&router_sessions),
        running_foreign_session_ids
            .iter()
            .copied()
            .collect::<BTreeSet<SessionId>>()
    );
    assert_eq!(
        find_unanswered_session_reason(&router_sessions, unasked_foreign_session_id),
        Some(
            "16 sessions other local users started are already being asked. Run the command again."
                .to_string()
        )
    );
    assert!(
        !router_sessions
            .unanswered_reason_by_session_id
            .contains_key(&running_foreign_session_id),
        "a session already being asked records no reason"
    );
}

#[test]
fn a_late_answer_from_a_session_another_local_user_started_registers_it() {
    let foreign_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let foreign_socket_address = build_foreign_socket_address(foreign_session_id);
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    insert_description_in_flight(
        &mut router_sessions,
        foreign_session_id,
        compute_expired_asked_at(),
    );

    serve_router_event_and_settle(
        runtime_directory.path(),
        &mut router_sessions,
        RouterEvent::SessionDescribed {
            session_id: foreign_session_id,
            described_session_origin: DescribedSessionOrigin::OtherUser {
                socket_address: foreign_socket_address.clone(),
            },
            described_endpoint_file: None,
            description_answer: Ok(build_test_session_overview(
                foreign_session_id,
                "S-quiet-lake",
                UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            )),
        },
    );

    assert_eq!(
        router_sessions.session_registry,
        SessionRegistry::from([(
            foreign_session_id,
            SessionRecord {
                session_name: "S-quiet-lake".to_string(),
                socket_address: foreign_socket_address,
                process_id: 0,
                has_exit_watcher: false,
                session_start: None,
            },
        )])
    );
}

#[test]
fn an_answer_from_another_users_session_holding_an_id_this_user_advertises_registers_nothing() {
    // This user's endpoint file names the id: this user's session holds it.
    let shared_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    write_test_endpoint_file(
        runtime_directory.path(),
        shared_session_id,
        &compute_socket_address(runtime_directory.path(), shared_session_id),
    );
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    serve_router_event_and_settle(
        runtime_directory.path(),
        &mut router_sessions,
        RouterEvent::SessionDescribed {
            session_id: shared_session_id,
            described_session_origin: DescribedSessionOrigin::OtherUser {
                socket_address: build_foreign_socket_address(shared_session_id),
            },
            described_endpoint_file: None,
            description_answer: Ok(build_test_session_overview(
                shared_session_id,
                "S-quiet-lake",
                UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            )),
        },
    );

    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert_eq!(
        find_unanswered_session_reason(&router_sessions, shared_session_id),
        None
    );
}

#[test]
fn a_failed_description_of_another_users_session_records_the_failure() {
    let foreign_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    serve_router_event_and_settle(
        runtime_directory.path(),
        &mut router_sessions,
        RouterEvent::SessionDescribed {
            session_id: foreign_session_id,
            described_session_origin: DescribedSessionOrigin::OtherUser {
                socket_address: build_foreign_socket_address(foreign_session_id),
            },
            described_endpoint_file: None,
            description_answer: Err(CliError::IpcUnavailable {
                detail: "the session refused the empty token".to_string(),
            }),
        },
    );

    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert_eq!(
        find_unanswered_session_reason(&router_sessions, foreign_session_id),
        Some("IPC unavailable: the session refused the empty token".to_string())
    );
}

#[cfg(unix)]
#[test]
fn a_gone_answer_from_another_users_session_removes_nothing_of_that_user() {
    let runtime_directory = build_test_runtime_directory();
    let shared_sessions_directory = build_test_runtime_directory();
    let foreign_session_id = SessionId::new();
    let foreign_socket_address = advertise_foreign_session(
        shared_sessions_directory.path(),
        runtime_directory.path(),
        foreign_session_id,
    );
    std::fs::write(&foreign_socket_address, b"").expect("plant the leftover socket file");
    let leftover_advert_path = PathBuf::from(&foreign_socket_address);
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    serve_router_event_and_settle(
        runtime_directory.path(),
        &mut router_sessions,
        RouterEvent::SessionDescribed {
            session_id: foreign_session_id,
            described_session_origin: DescribedSessionOrigin::OtherUser {
                socket_address: foreign_socket_address,
            },
            described_endpoint_file: None,
            description_answer: Err(CliError::SessionNotFound {
                session_name: foreign_session_id.to_string(),
            }),
        },
    );

    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert_eq!(
        find_unanswered_session_reason(&router_sessions, foreign_session_id),
        None
    );
    assert!(
        leftover_advert_path.exists(),
        "the other user's advert is left alone"
    );
}

#[cfg(unix)]
#[test]
fn a_lookup_finds_a_session_another_local_user_started_after_the_router_started() {
    let runtime_directory = build_test_runtime_directory();
    let shared_sessions_directory = build_test_runtime_directory();
    let mut router_sessions = create_settled_router_sessions(
        runtime_directory.path(),
        Some(shared_sessions_directory.path()),
    );
    let foreign_session_id = SessionId::new();
    let foreign_socket_address = advertise_foreign_session(
        shared_sessions_directory.path(),
        runtime_directory.path(),
        foreign_session_id,
    );
    let session_server_thread = spawn_session_server_answering_one_connection(
        &foreign_socket_address,
        foreign_session_id,
        "S-quiet-lake",
        UNIX_EPOCH + Duration::from_secs(1_700_000_000),
    );

    let router_result = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        Some(shared_sessions_directory.path()),
        SessionSelector::SessionName("S-quiet-lake".to_string()),
    );

    assert_eq!(
        router_result,
        RouterResult::Found(SessionAddress {
            session_id: foreign_session_id,
            session_name: "S-quiet-lake".to_string(),
            socket_address: foreign_socket_address,
            process_id: 0,
        })
    );
    drop(
        session_server_thread
            .join()
            .expect("the other user's session ended"),
    );
}

#[cfg(unix)]
#[test]
fn the_description_scan_skips_a_session_a_starting_session_server_holds() {
    // The session server bound and wrote its endpoint file, and has not
    // printed its ready line. It is not asked, and an answer that arrives for
    // it changes nothing: its ready line registers it.
    let starting_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    write_test_endpoint_file(
        runtime_directory.path(),
        starting_session_id,
        &compute_socket_address(runtime_directory.path(), starting_session_id),
    );
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let (response_sender, response_receiver) = mpsc::channel();
    router_sessions
        .starting_session_servers
        .push(StartingSessionServer {
            session_id: starting_session_id,
            session_name: "S-quiet-lake".to_string(),
            child_process: spawn_running_child("sleep 30"),
            ready_deadline: Instant::now() + SESSION_SERVER_READY_TIMEOUT_DURATION,
            is_ready_report_sent: Arc::new(AtomicBool::new(false)),
            session_requester: SessionRequester::LocalProgram(response_sender),
        });

    let surveyed_session_ids = start_unlisted_session_descriptions(
        runtime_directory.path(),
        &mut router_sessions,
        &build_unread_router_events_sender(),
        ipc_client::list_own_sessions(runtime_directory.path())
            .expect("read the runtime directory"),
        ForeignSessionListing::default(),
    );
    apply_session_description(
        runtime_directory.path(),
        &mut router_sessions,
        &build_unread_router_events_sender(),
        starting_session_id,
        &DescribedSessionOrigin::ThisUser,
        None,
        Ok(build_test_session_overview(
            starting_session_id,
            "S-loud-river",
            UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        )),
    );

    assert_eq!(surveyed_session_ids, BTreeSet::new());
    assert_eq!(
        list_describing_session_ids(&router_sessions),
        BTreeSet::new()
    );
    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert_eq!(response_receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
    for mut starting_session_server in router_sessions.starting_session_servers {
        terminate_child_process(&mut starting_session_server.child_process);
    }
}

#[test]
fn a_remote_locate_request_registers_a_session_the_list_did_not_hold() {
    let unlisted_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let socket_address = compute_socket_address(runtime_directory.path(), unlisted_session_id);
    let session_created_at = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let session_server_thread = spawn_session_server_answering_one_connection(
        &socket_address,
        unlisted_session_id,
        "S-quiet-lake",
        session_created_at,
    );
    write_test_endpoint_file(
        runtime_directory.path(),
        unlisted_session_id,
        &socket_address,
    );
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let mut remote_state = build_remote_state_admitting_one_connection();
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let (endpoint_sender, endpoint_receiver) = mpsc::channel();

    serve_remote_admission(
        runtime_directory.path(),
        None,
        &mut router_sessions,
        &mut remote_state,
        &router_events_sender,
        AdmissionAsk::Locate {
            scope: TokenScope::HostWide,
            remote_connection_id: 0,
            session_selector: SessionSelector::SessionName("S-quiet-lake".to_string()),
            locate_purpose: RemoteLocatePurpose::Attach,
            link_timeout_ms: None,
            response_sender: endpoint_sender,
        },
    );
    settle_router_sessions(
        runtime_directory.path(),
        &mut router_sessions,
        &mut remote_state,
        &router_events_sender,
        &router_events_receiver,
        |router_sessions| router_sessions.waiting_remote_locates.is_empty(),
    );

    assert_eq!(
        receive_located_session(&endpoint_receiver),
        Ok(Ok(LocatedSession {
            runtime_directory: runtime_directory.path().to_path_buf(),
            session_id: unlisted_session_id,
        }))
    );
    let listener = session_server_thread
        .join()
        .expect("the stand-in session ended");
    drop(listener);
}

/// The session the next answer on `endpoint_receiver` located, without the
/// caller and transfer place wait of its opening.
fn receive_located_session(
    endpoint_receiver: &Receiver<Result<RemoteSessionOpening, LocateRefusal>>,
) -> Result<Result<LocatedSession, LocateRefusal>, mpsc::TryRecvError> {
    endpoint_receiver.try_recv().map(|locate_answer| {
        locate_answer.map(|remote_session_opening| remote_session_opening.located_session)
    })
}

/// Remote access holding one admitted connection, registered under number
/// `0`, from a loopback socket pair whose caller end is dropped.
fn build_remote_state_admitting_one_connection() -> RemoteState {
    let mut remote_state = build_no_remote_state();
    let (admitted_stream, _caller_stream) = build_loopback_connection_pair();
    remote_state
        .admitted_remote_connections
        .push(AdmittedRemoteConnection {
            token_hash: "g".repeat(64),
            tcp_stream: admitted_stream,
            remote_connection_id: 0,
            granted_identity: "ada".to_string(),
            has_whole_machine_grant: true,
            grant_period: GrantPeriod {
                issued_at: SystemTime::UNIX_EPOCH,
                expires_at: None,
            },
            connection_role: RemoteConnectionRole::Admitted,
        });
    remote_state
}

#[test]
fn a_remote_locate_request_for_a_silent_session_waits_without_holding_the_dispatcher() {
    let silent_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let session_listener = advertise_listening_session(runtime_directory.path(), silent_session_id);
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let mut remote_state = build_remote_state_admitting_one_connection();
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let (endpoint_sender, endpoint_receiver) = mpsc::channel();

    let locate_started_at = Instant::now();
    serve_remote_admission(
        runtime_directory.path(),
        None,
        &mut router_sessions,
        &mut remote_state,
        &router_events_sender,
        AdmissionAsk::Locate {
            scope: TokenScope::HostWide,
            remote_connection_id: 0,
            session_selector: SessionSelector::SessionId(silent_session_id),
            locate_purpose: RemoteLocatePurpose::Attach,
            link_timeout_ms: None,
            response_sender: endpoint_sender,
        },
    );

    assert!(
        locate_started_at.elapsed() < PROMPT_ANSWER_DURATION,
        "the request joins the waiting list without waiting"
    );
    assert_eq!(
        receive_located_session(&endpoint_receiver),
        Err(mpsc::TryRecvError::Empty)
    );
    assert_eq!(router_sessions.waiting_remote_locates.len(), 1);

    insert_description_in_flight(
        &mut router_sessions,
        silent_session_id,
        compute_expired_asked_at(),
    );
    settle_router_sessions(
        runtime_directory.path(),
        &mut router_sessions,
        &mut remote_state,
        &router_events_sender,
        &router_events_receiver,
        |router_sessions| router_sessions.waiting_remote_locates.is_empty(),
    );

    assert_eq!(
        receive_located_session(&endpoint_receiver),
        Ok(Err(LocateRefusal::SessionNotReached(
            RemoteSessionListing {
                session_rows: Vec::new(),
                has_whole_machine_grant: true,
                unanswered_session_count: 1,
            }
        )))
    );
    drop(session_listener);
}

#[test]
fn a_remote_locate_request_for_a_listed_name_waits_for_every_unlisted_session_to_describe_itself() {
    // The name is listed, and a session of this user's is still being asked:
    // the request waits all the same.
    let listed_session_id = SessionId::new();
    let silent_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let session_listener = advertise_listening_session(runtime_directory.path(), silent_session_id);
    let mut router_sessions = RouterSessions::from_session_registry(build_session_registry(&[(
        listed_session_id,
        "S-quiet-lake",
    )]));
    let mut remote_state = build_remote_state_admitting_one_connection();
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let (endpoint_sender, endpoint_receiver) = mpsc::channel();

    serve_remote_admission(
        runtime_directory.path(),
        None,
        &mut router_sessions,
        &mut remote_state,
        &router_events_sender,
        AdmissionAsk::Locate {
            scope: TokenScope::HostWide,
            remote_connection_id: 0,
            session_selector: SessionSelector::SessionName("S-quiet-lake".to_string()),
            locate_purpose: RemoteLocatePurpose::Attach,
            link_timeout_ms: None,
            response_sender: endpoint_sender,
        },
    );
    advance_waiting_requests(
        runtime_directory.path(),
        &mut router_sessions,
        &mut remote_state,
        &router_events_sender,
        Instant::now(),
    );

    assert_eq!(
        receive_located_session(&endpoint_receiver),
        Err(mpsc::TryRecvError::Empty)
    );
    assert_eq!(router_sessions.waiting_remote_locates.len(), 1);

    insert_description_in_flight(
        &mut router_sessions,
        silent_session_id,
        compute_expired_asked_at(),
    );
    settle_router_sessions(
        runtime_directory.path(),
        &mut router_sessions,
        &mut remote_state,
        &router_events_sender,
        &router_events_receiver,
        |router_sessions| router_sessions.waiting_remote_locates.is_empty(),
    );

    assert_eq!(
        receive_located_session(&endpoint_receiver),
        Ok(Ok(LocatedSession {
            runtime_directory: runtime_directory.path().to_path_buf(),
            session_id: listed_session_id,
        }))
    );
    drop(session_listener);
}

#[test]
fn a_session_creation_waits_while_a_description_asked_less_than_5_seconds_ago_is_unanswered() {
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let asked_at = Instant::now();
    insert_description_in_flight(&mut router_sessions, SessionId::new(), asked_at);
    let (response_sender, response_receiver) = mpsc::channel();
    router_sessions
        .queued_session_creations
        .push(QueuedSessionCreation {
            profile: None,
            working_directory: None,
            is_other_user_access_allowed: None,
            environment: SessionEnvironment::Router,
            session_requester: SessionRequester::LocalProgram(response_sender),
        });

    advance_session_creations(
        runtime_directory.path(),
        &mut router_sessions,
        &build_unread_router_events_sender(),
        asked_at,
    );

    assert_eq!(router_sessions.queued_session_creations.len(), 1);
    assert_eq!(router_sessions.starting_session_servers.len(), 0);
    assert_eq!(response_receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(
        find_next_waiting_request_wake_at(&router_sessions, asked_at),
        Some(asked_at + SESSION_DISCOVERY_TIMEOUT_DURATION),
        "the dispatcher looks again once the description stops being due"
    );
}

#[test]
fn a_session_creation_does_not_wait_for_a_description_asked_5_seconds_ago() {
    // The silent session was asked 5 seconds ago and never answered. The
    // creation starts its session server: this test binary, which exits at
    // once.
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    insert_description_in_flight(
        &mut router_sessions,
        SessionId::new(),
        compute_expired_asked_at(),
    );
    let (response_sender, response_receiver) = mpsc::channel();
    router_sessions
        .queued_session_creations
        .push(QueuedSessionCreation {
            profile: None,
            working_directory: None,
            is_other_user_access_allowed: None,
            environment: SessionEnvironment::Router,
            session_requester: SessionRequester::LocalProgram(response_sender),
        });
    let now = Instant::now();

    advance_session_creations(
        runtime_directory.path(),
        &mut router_sessions,
        &build_unread_router_events_sender(),
        now,
    );

    assert_eq!(router_sessions.queued_session_creations.len(), 0);
    assert_eq!(router_sessions.starting_session_servers.len(), 1);
    assert_eq!(response_receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(
        find_next_waiting_request_wake_at(&router_sessions, now),
        Some(router_sessions.starting_session_servers[0].ready_deadline),
        "the dispatcher looks again at the ready deadline, not at the old description"
    );
    for mut starting_session_server in router_sessions.starting_session_servers {
        terminate_child_process(&mut starting_session_server.child_process);
    }
}

#[test]
fn a_session_server_that_prints_no_ready_line_is_refused_and_leaves_nothing_behind() {
    // The session server started is this test binary. It reads the session
    // server arguments as an option it does not know, and exits without
    // printing a ready line.
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let (response_sender, response_receiver) = mpsc::channel();
    router_sessions
        .queued_session_creations
        .push(QueuedSessionCreation {
            profile: None,
            working_directory: None,
            is_other_user_access_allowed: None,
            environment: SessionEnvironment::Router,
            session_requester: SessionRequester::LocalProgram(response_sender),
        });
    let (router_events_sender, router_events_receiver) = mpsc::channel();

    settle_router_sessions(
        runtime_directory.path(),
        &mut router_sessions,
        &mut build_no_remote_state(),
        &router_events_sender,
        &router_events_receiver,
        is_nothing_in_flight,
    );

    assert_eq!(
        response_receiver.try_recv(),
        Ok(build_expected_refusal(
            "the session did not report a bound socket"
        ))
    );
    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert_eq!(
        ipc_client::list_advertised_sessions(runtime_directory.path()),
        Ok(Vec::new())
    );
}

/// Whether the process `process_id` is gone and collected: a signal `0` sent
/// to it fails.
#[cfg(unix)]
fn is_process_collected(process_id: u32) -> bool {
    // SAFETY: signal `0` checks that the process exists and sends nothing.
    unsafe { libc::kill(process_id as libc::pid_t, 0) == -1 }
}

/// A session server this router started under `session_id` and
/// `S-quiet-lake`, running `sleep 30`, whose ready line has not arrived by
/// `ready_deadline`. Hands back the starting server and the receiver its
/// creation is answered on.
#[cfg(unix)]
fn build_starting_session_server(
    session_id: SessionId,
    ready_deadline: Instant,
) -> (StartingSessionServer, Receiver<RouterResult>) {
    let (response_sender, response_receiver) = mpsc::channel();
    (
        StartingSessionServer {
            session_id,
            session_name: "S-quiet-lake".to_string(),
            child_process: spawn_running_child("sleep 30"),
            ready_deadline,
            is_ready_report_sent: Arc::new(AtomicBool::new(false)),
            session_requester: SessionRequester::LocalProgram(response_sender),
        },
        response_receiver,
    )
}

#[cfg(unix)]
#[test]
fn a_starting_session_server_past_its_ready_deadline_is_killed_and_refused() {
    // The session server bound and wrote its endpoint file, and never printed
    // its ready line.
    let starting_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let (starting_session_server, response_receiver) =
        build_starting_session_server(starting_session_id, Instant::now());
    let child_process_id = starting_session_server.child_process.id();
    write_test_endpoint_file_for_process(
        runtime_directory.path(),
        starting_session_id,
        &compute_socket_address(runtime_directory.path(), starting_session_id),
        child_process_id,
    );
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    router_sessions
        .starting_session_servers
        .push(starting_session_server);

    advance_session_creations(
        runtime_directory.path(),
        &mut router_sessions,
        &build_unread_router_events_sender(),
        Instant::now(),
    );

    assert_eq!(
        response_receiver.try_recv(),
        Ok(build_expected_refusal(
            "the session did not report a bound socket"
        ))
    );
    assert_eq!(router_sessions.starting_session_servers.len(), 0);
    assert!(is_process_collected(child_process_id));
    assert!(
        !EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), starting_session_id)
            .exists(),
        "the endpoint file the session server wrote is removed"
    );
}

#[cfg(unix)]
#[test]
fn a_ready_report_registers_the_session_and_answers_its_creation() {
    let starting_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let (starting_session_server, response_receiver) = build_starting_session_server(
        starting_session_id,
        Instant::now() + SESSION_SERVER_READY_TIMEOUT_DURATION,
    );
    let child_process_id = starting_session_server.child_process.id();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    router_sessions
        .starting_session_servers
        .push(starting_session_server);
    let socket_address = compute_socket_address(runtime_directory.path(), starting_session_id);
    let (router_events_sender, router_events_receiver) = mpsc::channel();

    finish_session_creation(
        runtime_directory.path(),
        &mut router_sessions,
        &router_events_sender,
        starting_session_id,
        Some(SessionServerReady {
            protocol_version: ROUTER_PROTOCOL_VERSION,
            socket_address: socket_address.clone(),
        }),
    );

    assert_eq!(
        response_receiver.try_recv(),
        Ok(RouterResult::Created(SessionAddress {
            session_id: starting_session_id,
            session_name: "S-quiet-lake".to_string(),
            socket_address: socket_address.clone(),
            process_id: child_process_id,
        }))
    );
    assert_eq!(
        router_sessions.session_registry,
        SessionRegistry::from([(
            starting_session_id,
            SessionRecord {
                session_name: "S-quiet-lake".to_string(),
                socket_address,
                process_id: child_process_id,
                has_exit_watcher: true,
                session_start: None,
            },
        )])
    );
    assert_eq!(router_sessions.starting_session_servers.len(), 0);
    // SAFETY: the signal goes to the child this test started.
    unsafe {
        libc::kill(child_process_id as libc::pid_t, libc::SIGKILL);
    }
    match router_events_receiver.recv_timeout(LOOP_END_TIMEOUT_DURATION) {
        Ok(RouterEvent::ChildExited(exited_session_id)) => {
            assert_eq!(exited_session_id, starting_session_id)
        }
        Ok(_) => panic!("the reaper reported something other than the exit"),
        Err(receive_error) => panic!("the exit was not reported: {receive_error:?}"),
    }
}

#[cfg(unix)]
#[test]
fn a_ready_report_from_another_build_kills_the_session_server_and_refuses_the_creation() {
    let starting_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let (starting_session_server, response_receiver) = build_starting_session_server(
        starting_session_id,
        Instant::now() + SESSION_SERVER_READY_TIMEOUT_DURATION,
    );
    let child_process_id = starting_session_server.child_process.id();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    router_sessions
        .starting_session_servers
        .push(starting_session_server);

    finish_session_creation(
        runtime_directory.path(),
        &mut router_sessions,
        &build_unread_router_events_sender(),
        starting_session_id,
        Some(SessionServerReady {
            protocol_version: ROUTER_PROTOCOL_VERSION + 1,
            socket_address: compute_socket_address(runtime_directory.path(), starting_session_id),
        }),
    );

    assert_eq!(
        response_receiver.try_recv(),
        Ok(build_expected_refusal(&format!(
            "The koshi binary on disk speaks control-plane protocol version {} and this running router speaks {ROUTER_PROTOCOL_VERSION}, so they are different builds. Run: koshi restart-servers",
            ROUTER_PROTOCOL_VERSION + 1
        )))
    );
    assert_eq!(router_sessions.session_registry, SessionRegistry::new());
    assert_eq!(router_sessions.starting_session_servers.len(), 0);
    assert!(is_process_collected(child_process_id));
}

#[cfg(unix)]
#[test]
fn a_due_restart_keeps_every_waiting_request_and_its_starting_session_server() {
    let starting_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let (lookup_sender, lookup_receiver) = mpsc::channel();
    router_sessions
        .waiting_attach_lookups
        .push(WaitingAttachLookup {
            session_selector: SessionSelector::SessionName("S-quiet-lake".to_string()),
            awaited_session_ids: BTreeSet::new(),
            unlisted_session_count: 0,
            unread_paths: Vec::new(),
            answer_deadline: Instant::now() + SESSION_DISCOVERY_TIMEOUT_DURATION,
            probed_session_id: None,
            response_sender: lookup_sender,
        });
    let (creation_sender, creation_receiver) = mpsc::channel();
    router_sessions
        .queued_session_creations
        .push(QueuedSessionCreation {
            profile: None,
            working_directory: None,
            is_other_user_access_allowed: None,
            environment: SessionEnvironment::Router,
            session_requester: SessionRequester::LocalProgram(creation_sender),
        });
    let (starting_session_server, starting_receiver) = build_starting_session_server(
        starting_session_id,
        Instant::now() + SESSION_SERVER_READY_TIMEOUT_DURATION,
    );
    let child_process_id = starting_session_server.child_process.id();
    router_sessions
        .starting_session_servers
        .push(starting_session_server);

    serve_router_event(
        runtime_directory.path(),
        None,
        &build_test_executable_watch(),
        None,
        &mut router_sessions,
        &mut build_no_remote_state(),
        &build_unread_router_events_sender(),
        RouterEvent::RestartDue,
    );

    assert!(router_sessions.is_restart_pending);
    assert_eq!(lookup_receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(creation_receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(starting_receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(router_sessions.waiting_attach_lookups.len(), 1);
    assert_eq!(router_sessions.queued_session_creations.len(), 1);
    assert!(!is_process_collected(child_process_id));
    let mut drained_session_server = router_sessions.starting_session_servers.remove(0);
    drained_session_server
        .child_process
        .kill()
        .expect("the child is killed");
    drained_session_server
        .child_process
        .wait()
        .expect("the child is reaped");
}

#[test]
fn a_request_that_would_wait_is_refused_while_a_restart_is_pending() {
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    router_sessions.is_restart_pending = true;
    let mut remote_state = build_remote_state_admitting_one_connection();
    let serve_request = |router_sessions: &mut RouterSessions,
                         remote_state: &mut RemoteState,
                         request_kind: RouterRequestKind| {
        let (response_sender, response_receiver) = mpsc::channel();
        serve_router_request(
            runtime_directory.path(),
            None,
            &build_test_executable_watch(),
            None,
            router_sessions,
            remote_state,
            &build_unread_router_events_sender(),
            request_kind,
            None,
            response_sender,
        );
        response_receiver.try_recv()
    };
    let restarting_refusal = build_expected_refusal(ROUTER_RESTARTING_MESSAGE);

    assert_eq!(
        serve_request(
            &mut router_sessions,
            &mut remote_state,
            RouterRequestKind::AttachLookup {
                session_selector: SessionSelector::SessionName("S-quiet-lake".to_string()),
            }
        ),
        Ok(restarting_refusal.clone())
    );
    assert_eq!(
        serve_request(
            &mut router_sessions,
            &mut remote_state,
            RouterRequestKind::CreateSession {
                profile: None,
                working_directory: None,
                is_other_user_access_allowed: None,
                environment: None,
                is_claim_required: None,
            }
        ),
        Ok(restarting_refusal)
    );
    assert_eq!(
        serve_request(
            &mut router_sessions,
            &mut remote_state,
            RouterRequestKind::RemoteStatus
        ),
        Ok(build_remote_status_result(&remote_state, None)),
        "a request that needs no wait is answered"
    );
    let (endpoint_sender, endpoint_receiver) = mpsc::channel();
    serve_remote_admission(
        runtime_directory.path(),
        None,
        &mut router_sessions,
        &mut remote_state,
        &build_unread_router_events_sender(),
        AdmissionAsk::Locate {
            scope: TokenScope::HostWide,
            remote_connection_id: 0,
            session_selector: SessionSelector::SessionName("S-quiet-lake".to_string()),
            locate_purpose: RemoteLocatePurpose::Attach,
            link_timeout_ms: None,
            response_sender: endpoint_sender,
        },
    );
    assert_eq!(
        receive_located_session(&endpoint_receiver),
        Ok(Err(LocateRefusal::RouterRestarting))
    );
    assert!(is_nothing_in_flight(&router_sessions));
}

#[test]
fn the_dispatcher_restarts_once_the_waiting_lookup_is_answered_after_a_due_restart() {
    // The lookup waits for a description due 300 ms after the loop starts.
    let silent_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let (lookup_sender, lookup_receiver) = mpsc::channel();
    let held_runtime_directory = runtime_directory.path().to_path_buf();
    let loop_started_at = Instant::now();
    let loop_thread = std::thread::spawn(move || {
        let (router_events_sender, router_events_receiver) = mpsc::channel();
        router_events_sender
            .send(RouterEvent::RestartDue)
            .expect("the restart is queued");
        let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
        insert_description_in_flight(
            &mut router_sessions,
            silent_session_id,
            Instant::now() + Duration::from_millis(300) - SESSION_DISCOVERY_TIMEOUT_DURATION,
        );
        router_sessions
            .waiting_attach_lookups
            .push(WaitingAttachLookup {
                session_selector: SessionSelector::SessionId(silent_session_id),
                awaited_session_ids: BTreeSet::from([silent_session_id]),
                unlisted_session_count: 0,
                unread_paths: Vec::new(),
                answer_deadline: Instant::now() + SESSION_DISCOVERY_TIMEOUT_DURATION,
                probed_session_id: None,
                response_sender: lookup_sender,
            });
        run_dispatch_loop(
            &held_runtime_directory,
            None,
            &build_test_executable_watch(),
            None,
            &router_events_sender,
            &router_events_receiver,
            &RouterRequestGate::default(),
            TEST_IDLE_EXIT_DURATION,
            TEST_LIVENESS_CHECK_INTERVAL_DURATION,
            &mut router_sessions,
            &mut build_no_remote_state(),
        )
    });

    assert_eq!(join_dispatch_loop_thread(loop_thread), RouterExit::Restart);
    assert!(
        loop_started_at.elapsed() >= Duration::from_millis(300),
        "the restart waits for the lookup"
    );
    assert_eq!(
        lookup_receiver.try_recv(),
        Ok(build_expected_refusal(&format!(
            "session {silent_session_id} is running but did not answer: it did not answer \
             within 5 seconds"
        )))
    );
}

#[cfg(unix)]
#[test]
fn the_dispatcher_restarts_once_the_starting_session_server_is_settled_after_a_due_restart() {
    // The session server never reports; its ready deadline is 300 ms after
    // the loop starts.
    let starting_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let (starting_session_server, starting_receiver) = build_starting_session_server(
        starting_session_id,
        Instant::now() + Duration::from_millis(300),
    );
    let child_process_id = starting_session_server.child_process.id();
    let held_runtime_directory = runtime_directory.path().to_path_buf();
    let loop_thread = std::thread::spawn(move || {
        let (router_events_sender, router_events_receiver) = mpsc::channel();
        router_events_sender
            .send(RouterEvent::RestartDue)
            .expect("the restart is queued");
        let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
        router_sessions
            .starting_session_servers
            .push(starting_session_server);
        run_dispatch_loop(
            &held_runtime_directory,
            None,
            &build_test_executable_watch(),
            None,
            &router_events_sender,
            &router_events_receiver,
            &RouterRequestGate::default(),
            TEST_IDLE_EXIT_DURATION,
            TEST_LIVENESS_CHECK_INTERVAL_DURATION,
            &mut router_sessions,
            &mut build_no_remote_state(),
        )
    });

    assert_eq!(join_dispatch_loop_thread(loop_thread), RouterExit::Restart);
    assert_eq!(
        starting_receiver.try_recv(),
        Ok(build_expected_refusal(
            "the session did not report a bound socket"
        ))
    );
    assert!(is_process_collected(child_process_id));
}

#[cfg(unix)]
#[test]
fn a_starting_session_server_whose_ready_report_is_sent_is_kept_past_its_deadline() {
    let starting_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let (starting_session_server, starting_receiver) =
        build_starting_session_server(starting_session_id, Instant::now());
    starting_session_server
        .is_ready_report_sent
        .store(true, Ordering::SeqCst);
    let child_process_id = starting_session_server.child_process.id();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    router_sessions
        .starting_session_servers
        .push(starting_session_server);
    let now = Instant::now();

    advance_session_creations(
        runtime_directory.path(),
        &mut router_sessions,
        &build_unread_router_events_sender(),
        now,
    );

    assert_eq!(starting_receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(router_sessions.starting_session_servers.len(), 1);
    assert_eq!(
        find_next_waiting_request_wake_at(&router_sessions, now),
        Some(now)
    );
    assert!(!is_process_collected(child_process_id));
    let mut kept_session_server = router_sessions.starting_session_servers.remove(0);
    kept_session_server
        .child_process
        .kill()
        .expect("the child is killed");
    kept_session_server
        .child_process
        .wait()
        .expect("the child is reaped");
}

#[cfg(unix)]
#[test]
fn removing_a_session_removes_the_shared_socket_its_endpoint_file_names() {
    // The session bound under the shared directory while `allow-other-users`
    // was on, and its endpoint file names that socket.
    let gone_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let shared_user_directory = build_test_runtime_directory();
    let shared_socket_address =
        compute_socket_address(shared_user_directory.path(), gone_session_id);
    std::fs::write(&shared_socket_address, b"").expect("plant the leftover shared socket file");
    write_test_endpoint_file(
        runtime_directory.path(),
        gone_session_id,
        &shared_socket_address,
    );

    assert_eq!(
        remove_session_from_registry(
            runtime_directory.path(),
            &mut SessionRegistry::new(),
            gone_session_id,
            read_current_endpoint_file(runtime_directory.path(), gone_session_id).as_ref(),
        ),
        SessionRemoval::Removed
    );

    assert!(
        !Path::new(&shared_socket_address).exists(),
        "the shared socket file is removed"
    );
}

#[cfg(unix)]
#[test]
fn removing_a_session_leaves_a_shared_file_named_for_another_session_alone() {
    // The endpoint file names a socket whose file name is another session's.
    let gone_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let shared_user_directory = build_test_runtime_directory();
    let other_socket_address =
        compute_socket_address(shared_user_directory.path(), SessionId::new());
    std::fs::write(&other_socket_address, b"").expect("plant the other session's socket file");
    write_test_endpoint_file(
        runtime_directory.path(),
        gone_session_id,
        &other_socket_address,
    );

    assert_eq!(
        remove_session_from_registry(
            runtime_directory.path(),
            &mut SessionRegistry::new(),
            gone_session_id,
            read_current_endpoint_file(runtime_directory.path(), gone_session_id).as_ref(),
        ),
        SessionRemoval::Removed
    );

    assert!(
        Path::new(&other_socket_address).exists(),
        "a file named for another session is left alone"
    );
    assert!(
        !EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), gone_session_id)
            .exists(),
        "the endpoint file is removed"
    );
}

#[test]
fn the_session_server_starts_in_the_directory_the_request_named() {
    // The session server command runs in the working directory the create
    // request named.
    let runtime_directory = build_test_runtime_directory();
    let working_directory = build_test_runtime_directory();

    let session_server_command = build_session_server_command(
        runtime_directory.path(),
        SessionId::new(),
        "S-quiet-lake",
        None,
        Some(working_directory.path()),
        None,
        SessionEnvironment::Router,
    )
    .expect("the command is built");

    assert_eq!(
        session_server_command.get_current_dir(),
        Some(working_directory.path())
    );
}

/// The arguments a session server is started with, in order, as plain strings.
fn list_command_arguments(session_server_command: &std::process::Command) -> Vec<String> {
    session_server_command
        .get_args()
        .map(|command_argument| command_argument.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn a_create_that_asked_for_no_other_users_starts_the_session_without_the_flag() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();

    let session_server_command = build_session_server_command(
        runtime_directory.path(),
        session_id,
        "S-quiet-lake",
        None,
        None,
        None,
        SessionEnvironment::Router,
    )
    .expect("the command is built");

    assert_eq!(
        list_command_arguments(&session_server_command),
        vec![
            "serve-session".to_string(),
            session_id.to_string(),
            "S-quiet-lake".to_string(),
            "--runtime-dir".to_string(),
            runtime_directory.path().to_string_lossy().into_owned(),
        ]
    );
}

#[test]
fn a_create_that_asked_for_the_other_users_starts_the_session_under_the_flag() {
    // `Some(true)` adds `--allow-other-users` after the profile arguments.
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();

    let session_server_command = build_session_server_command(
        runtime_directory.path(),
        session_id,
        "S-quiet-lake",
        Some("dev"),
        None,
        Some(true),
        SessionEnvironment::Router,
    )
    .expect("the command is built");

    assert_eq!(
        list_command_arguments(&session_server_command),
        vec![
            "serve-session".to_string(),
            session_id.to_string(),
            "S-quiet-lake".to_string(),
            "--runtime-dir".to_string(),
            runtime_directory.path().to_string_lossy().into_owned(),
            "--profile=dev".to_string(),
            "--allow-other-users".to_string(),
        ]
    );
}

#[test]
fn a_create_that_refused_the_other_users_starts_the_session_without_the_flag() {
    // `Some(false)` builds the same arguments as `None`: the session reads the
    // setting from its own `koshi.kdl`.
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();

    let session_server_command = build_session_server_command(
        runtime_directory.path(),
        session_id,
        "S-quiet-lake",
        None,
        None,
        Some(false),
        SessionEnvironment::Router,
    )
    .expect("the command is built");

    assert_eq!(
        list_command_arguments(&session_server_command),
        vec![
            "serve-session".to_string(),
            session_id.to_string(),
            "S-quiet-lake".to_string(),
            "--runtime-dir".to_string(),
            runtime_directory.path().to_string_lossy().into_owned(),
        ]
    );
}

/// `CREATE_NO_WINDOW` holds the Win32 value `0x0800_0000`. The router starts
/// every session server with this creation flag: the session server runs with
/// no console window.
#[cfg(windows)]
#[test]
fn the_no_window_flag_carries_the_win32_value() {
    assert_eq!(
        CREATE_NO_WINDOW, 0x0800_0000,
        "CREATE_NO_WINDOW is 134217728; another value is another flag"
    );
}

#[test]
fn a_create_that_names_no_directory_leaves_the_child_where_the_router_is() {
    let runtime_directory = build_test_runtime_directory();

    let session_server_command = build_session_server_command(
        runtime_directory.path(),
        SessionId::new(),
        "S-quiet-lake",
        None,
        None,
        None,
        SessionEnvironment::Router,
    )
    .expect("the command is built");

    assert_eq!(session_server_command.get_current_dir(), None);
}

/// How long a lock-handover test holds the lock before it releases it: 200 ms,
/// inside [`LOCK_HANDOVER_TIMEOUT_DURATION`].
const TEST_LOCK_HOLD_DURATION: Duration = Duration::from_millis(200);

/// One handle on the router lock file in `runtime_directory`, opened with the
/// options [`run_router`] uses.
fn open_router_lock_file(runtime_directory: &Path) -> File {
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(resolve_router_lock_path(runtime_directory))
        .expect("the router lock file opens")
}

#[test]
fn a_router_that_does_not_wait_yields_to_the_router_holding_the_lock() {
    let runtime_directory = build_test_runtime_directory();
    let holding_lock_file = open_router_lock_file(runtime_directory.path());
    let arriving_lock_file = open_router_lock_file(runtime_directory.path());

    assert!(
        take_router_lock(&holding_lock_file, false).expect("the first router takes the lock"),
        "an unlocked router lock is taken on the first attempt"
    );
    assert!(
        !take_router_lock(&arriving_lock_file, false).expect("the second router reads the lock"),
        "a held lock sends the arriving router to the one holding it"
    );
}

#[test]
fn a_router_that_waits_takes_the_lock_the_previous_router_releases() {
    // The replacement router asks for the lock while the previous router holds
    // it, and takes it once the previous router drops its handle.
    let runtime_directory = build_test_runtime_directory();
    let previous_lock_file = open_router_lock_file(runtime_directory.path());
    let replacement_lock_file = open_router_lock_file(runtime_directory.path());
    assert!(
        take_router_lock(&previous_lock_file, false).expect("the previous router takes the lock")
    );

    let release_thread = std::thread::spawn(move || {
        std::thread::sleep(TEST_LOCK_HOLD_DURATION);
        drop(previous_lock_file);
    });
    let is_lock_taken =
        take_router_lock(&replacement_lock_file, true).expect("the replacement waits for the lock");
    release_thread
        .join()
        .expect("the previous router shut down");

    assert!(
        is_lock_taken,
        "the replacement takes the lock that was released"
    );
}

/// Answer one request the dispatcher answers at once, against an empty
/// session list, with `executable_watch` watching the binary a restart would
/// start, `token_store_path` as the remote access token store, and an events
/// channel nothing reads.
fn answer_router_request(
    runtime_directory: &Path,
    executable_watch: &Arc<ExecutableWatch>,
    token_store_path: Option<&Path>,
    request_kind: RouterRequestKind,
) -> RouterResult {
    let (response_sender, response_receiver) = mpsc::channel();
    serve_router_request(
        runtime_directory,
        None,
        executable_watch,
        token_store_path,
        &mut RouterSessions::from_session_registry(SessionRegistry::new()),
        &mut build_no_remote_state(),
        &build_unread_router_events_sender(),
        request_kind,
        None,
        response_sender,
    );
    response_receiver
        .try_recv()
        .expect("the request is answered at once")
}

#[test]
fn a_restart_request_is_answered_from_the_binary_on_disk() {
    let runtime_directory = build_test_runtime_directory();
    let executable_path = runtime_directory.path().join("koshi");
    std::fs::write(&executable_path, b"").expect("the stand-in binary is written");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&executable_path, std::fs::Permissions::from_mode(0o755))
            .expect("the stand-in binary is executable");
    }

    let router_result = answer_router_request(
        runtime_directory.path(),
        &Arc::new(ExecutableWatch::from_executable_path(
            executable_path.clone(),
            BUILD_VERSION,
        )),
        None,
        RouterRequestKind::Restart,
    );

    assert_eq!(router_result, RouterResult::Restarting);
}

#[test]
fn a_restart_request_naming_a_binary_that_cannot_be_read_is_refused() {
    // A path with nothing at it is refused before the router answers
    // `Restarting`.
    let runtime_directory = build_test_runtime_directory();
    let executable_path = runtime_directory.path().join("koshi");
    let metadata_error = std::fs::metadata(&executable_path).expect_err("nothing is at that path");

    let router_result = answer_router_request(
        runtime_directory.path(),
        &Arc::new(ExecutableWatch::from_executable_path(
            executable_path.clone(),
            BUILD_VERSION,
        )),
        None,
        RouterRequestKind::Restart,
    );

    assert_eq!(
        router_result,
        build_expected_refusal(&format!(
            "the binary at {} could not be read: {metadata_error}",
            executable_path.display()
        ))
    );
}

// A binary with no execute permission is refused before the router answers
// `Restarting`.
#[cfg(unix)]
#[test]
fn a_restart_request_naming_a_non_executable_binary_is_refused() {
    use std::os::unix::fs::PermissionsExt as _;

    let runtime_directory = build_test_runtime_directory();
    let executable_path = runtime_directory.path().join("koshi");
    std::fs::write(&executable_path, b"").expect("the stand-in binary is written");
    std::fs::set_permissions(&executable_path, std::fs::Permissions::from_mode(0o644))
        .expect("the execute permission is dropped");

    let router_result = answer_router_request(
        runtime_directory.path(),
        &Arc::new(ExecutableWatch::from_executable_path(
            executable_path.clone(),
            BUILD_VERSION,
        )),
        None,
        RouterRequestKind::Restart,
    );

    assert_eq!(
        router_result,
        build_expected_refusal(&format!(
            "the binary at {} is not executable",
            executable_path.display()
        ))
    );
}

/// A process this test is the parent of, running `shell_script` under
/// `/bin/sh` with its three standard streams set to null. Dropping the handle
/// does not wait on the process; the caller collects the exit.
#[cfg(unix)]
fn spawn_running_child(shell_script: &str) -> Child {
    std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(shell_script)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the shell runs")
}

/// A process this test is the parent of, which ends at once.
#[cfg(unix)]
fn spawn_short_lived_child() -> Child {
    spawn_running_child("exit 0")
}

/// The reaper waits on the session server the router started and sends
/// `ChildExited` with the session id once it exits. The reaper thread holds the
/// only other sender: an event or a closed channel ends the wait.
#[cfg(unix)]
#[test]
fn the_reaper_reports_the_exit_of_the_session_server_it_started() {
    let session_id = SessionId::new();
    let (router_events_sender, router_events_receiver) = mpsc::channel();

    let has_exit_watcher =
        start_session_reaper_thread(spawn_short_lived_child(), session_id, router_events_sender);

    assert!(has_exit_watcher, "the reaper thread started");
    match router_events_receiver.recv() {
        Ok(RouterEvent::ChildExited(reported_session_id)) => {
            assert_eq!(reported_session_id, session_id)
        }
        Ok(_) => panic!("the reaper reported something other than the session's exit"),
        Err(mpsc::RecvError) => panic!("the reaper ended without reporting the exit"),
    }
}

/// `terminate_child_process` kills the child with `SIGKILL` and waits on it:
/// the child's exit status is collected.
#[cfg(unix)]
#[test]
fn a_child_that_never_became_a_session_is_killed_and_collected() {
    use std::os::unix::process::ExitStatusExt as _;

    let mut child_process = spawn_running_child("sleep 30");

    terminate_child_process(&mut child_process);

    let child_exit_status = child_process
        .try_wait()
        .expect("the child's status reads back")
        .expect("the child's exit status is collected");
    assert_eq!(
        child_exit_status.signal(),
        Some(libc::SIGKILL),
        "the child ends on SIGKILL"
    );
}

/// Register the session `session_id` from its description, as the dispatcher
/// does at startup: a stand-in session server answers at the session's socket
/// in `runtime_directory`, its endpoint file names `session_process_id`, and
/// the answer is served on `router_sessions`. Hands back the socket address.
#[cfg(unix)]
fn register_described_session(
    runtime_directory: &Path,
    session_id: SessionId,
    session_process_id: u32,
    router_sessions: &mut RouterSessions,
    router_events_sender: &Sender<RouterEvent>,
    router_events_receiver: &Receiver<RouterEvent>,
) -> String {
    let socket_address = compute_socket_address(runtime_directory, session_id);
    let session_server_thread = spawn_session_server_answering_one_connection(
        &socket_address,
        session_id,
        "S-quiet-lake",
        UNIX_EPOCH + Duration::from_secs(1_700_000_000),
    );
    write_test_endpoint_file_for_process(
        runtime_directory,
        session_id,
        &socket_address,
        session_process_id,
    );
    start_session_description(
        runtime_directory,
        router_sessions,
        router_events_sender,
        session_id,
        DescribedSessionOrigin::ThisUser,
    );
    let described_event = router_events_receiver
        .recv_timeout(LOOP_END_TIMEOUT_DURATION)
        .expect("the answer is reported");
    serve_router_event(
        runtime_directory,
        None,
        &build_test_executable_watch(),
        None,
        router_sessions,
        &mut build_no_remote_state(),
        router_events_sender,
        described_event,
    );
    drop(
        session_server_thread
            .join()
            .expect("the stand-in session ended"),
    );
    socket_address
}

/// A session registered from its description, whose process an earlier image
/// of this router started, is watched from its registration. The thread that
/// adopted the process reaps it and reports its exit, and the dispatcher then
/// probes the session.
#[cfg(unix)]
#[test]
fn a_session_described_with_an_inherited_process_reports_its_exit() {
    let inherited_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut session_process = spawn_running_child("sleep 30");
    let session_process_id = session_process.id();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    adopt_inherited_children(
        vec![session_process_id],
        &mut router_sessions,
        &router_events_sender,
    );

    let socket_address = register_described_session(
        runtime_directory.path(),
        inherited_session_id,
        session_process_id,
        &mut router_sessions,
        &router_events_sender,
        &router_events_receiver,
    );

    assert_eq!(
        router_sessions.session_registry,
        SessionRegistry::from([(
            inherited_session_id,
            SessionRecord {
                session_name: "S-quiet-lake".to_string(),
                socket_address,
                process_id: session_process_id,
                has_exit_watcher: true,
                session_start: None,
            },
        )]),
        "a session whose process is an adopted child is watched"
    );
    session_process
        .kill()
        .expect("the session process is ended");
    let exit_event = router_events_receiver
        .recv_timeout(LOOP_END_TIMEOUT_DURATION)
        .expect("the exit is reported");
    match &exit_event {
        RouterEvent::ChildProcessReaped { process_id } => {
            assert_eq!(*process_id, session_process_id)
        }
        _ => panic!("the adopting thread reported something other than the exit"),
    }
    serve_router_event(
        runtime_directory.path(),
        None,
        &build_test_executable_watch(),
        None,
        &mut router_sessions,
        &mut build_no_remote_state(),
        &router_events_sender,
        exit_event,
    );

    assert_eq!(
        (
            router_sessions.session_registry[&inherited_session_id].has_exit_watcher,
            router_sessions
                .probing_session_ids
                .contains(&inherited_session_id),
            router_sessions.inherited_child_process_ids.clone(),
        ),
        (false, true, BTreeSet::new()),
        "the exit leaves the session unwatched and probed"
    );
    assert_eq!(
        session_process
            .try_wait()
            .err()
            .map(|wait_error| wait_error.raw_os_error()),
        Some(Some(libc::ECHILD)),
        "the adopting thread reaped the process"
    );
}

/// A session registered from its description, whose process no thread of
/// this router waits on, has no exit watcher: the liveness checks probe it.
#[cfg(unix)]
#[test]
fn a_session_described_with_a_process_no_thread_waits_on_has_no_exit_watcher() {
    let described_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut session_process = spawn_running_child("sleep 30");
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let (router_events_sender, router_events_receiver) = mpsc::channel();

    let socket_address = register_described_session(
        runtime_directory.path(),
        described_session_id,
        session_process.id(),
        &mut router_sessions,
        &router_events_sender,
        &router_events_receiver,
    );

    assert_eq!(
        router_sessions.session_registry,
        SessionRegistry::from([(
            described_session_id,
            SessionRecord {
                session_name: "S-quiet-lake".to_string(),
                socket_address,
                process_id: session_process.id(),
                has_exit_watcher: false,
                session_start: None,
            },
        )]),
        "a session whose process no thread waits on is not watched"
    );
    terminate_child_process(&mut session_process);
}

/// A child an earlier image started that serves no listed session, such as a
/// session that ended while this image started, is reaped once it exits. Its
/// exit changes no session.
#[cfg(unix)]
#[test]
fn an_inherited_child_that_serves_no_session_is_reaped_once_it_exits() {
    let mut ended_session_process = spawn_short_lived_child();
    let ended_process_id = ended_session_process.id();
    let runtime_directory = build_test_runtime_directory();
    let listed_session_id = SessionId::new();
    let mut router_sessions = RouterSessions::from_session_registry(build_session_registry(&[(
        listed_session_id,
        "S-quiet-lake",
    )]));
    let listed_registry = router_sessions.session_registry.clone();
    let (router_events_sender, router_events_receiver) = mpsc::channel();

    adopt_inherited_children(
        vec![ended_process_id],
        &mut router_sessions,
        &router_events_sender,
    );
    assert_eq!(
        router_sessions.inherited_child_process_ids,
        BTreeSet::from([ended_process_id]),
        "the child is adopted"
    );
    let exit_event = router_events_receiver
        .recv_timeout(LOOP_END_TIMEOUT_DURATION)
        .expect("the exit is reported");
    serve_router_event(
        runtime_directory.path(),
        None,
        &build_test_executable_watch(),
        None,
        &mut router_sessions,
        &mut build_no_remote_state(),
        &router_events_sender,
        exit_event,
    );

    assert_eq!(
        (
            router_sessions.session_registry.clone(),
            router_sessions.probing_session_ids.clone(),
            router_sessions.inherited_child_process_ids.clone(),
        ),
        (listed_registry, BTreeSet::new(), BTreeSet::new()),
        "no session changes and nothing is probed"
    );
    assert_eq!(
        ended_session_process
            .try_wait()
            .err()
            .map(|wait_error| wait_error.raw_os_error()),
        Some(Some(libc::ECHILD)),
        "the adopting thread reaped the child"
    );
}

/// The reap drops each exited child and each id that names no child of this
/// process, and keeps each child that still runs.
#[cfg(unix)]
#[test]
fn reaping_unwaited_children_drops_each_exited_child_and_keeps_each_running_one() {
    let mut exited_child = spawn_short_lived_child();
    wait_until_child_has_exited(exited_child.id());
    let mut running_child = spawn_running_child("sleep 30");
    let parent_process_id = std::os::unix::process::parent_id();
    let mut unwaited_child_process_ids =
        BTreeSet::from([0, exited_child.id(), running_child.id(), parent_process_id]);

    reap_unwaited_children(&mut unwaited_child_process_ids)
        .expect("unwaited children can be reaped");

    assert_eq!(
        unwaited_child_process_ids,
        BTreeSet::from([running_child.id()]),
        "only the running child stays"
    );
    assert_eq!(
        exited_child
            .try_wait()
            .err()
            .map(|wait_error| wait_error.raw_os_error()),
        Some(Some(libc::ECHILD)),
        "the reap collected the exited child"
    );
    terminate_child_process(&mut running_child);
}

/// An empty list ends the loop at its idle window while a child that no
/// thread waits on still runs: a child process keeps no loop running. The
/// child stays in the set.
#[cfg(unix)]
#[test]
fn a_running_unwaited_child_does_not_keep_an_empty_loop_past_the_idle_window() {
    let mut running_child = spawn_running_child("sleep 30");
    let running_process_id = running_child.id();
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    router_sessions
        .unwaited_child_process_ids
        .insert(running_process_id);
    let (router_events_sender, router_events_receiver) = mpsc::channel();

    let router_exit = run_dispatch_loop(
        runtime_directory.path(),
        None,
        &build_test_executable_watch(),
        None,
        &router_events_sender,
        &router_events_receiver,
        &RouterRequestGate::default(),
        TEST_IDLE_EXIT_DURATION,
        TEST_LIVENESS_CHECK_INTERVAL_DURATION,
        &mut router_sessions,
        &mut build_no_remote_state(),
    );
    let remaining_unwaited_child_process_ids = router_sessions.unwaited_child_process_ids.clone();
    terminate_child_process(&mut running_child);

    assert_eq!(
        (router_exit, remaining_unwaited_child_process_ids),
        (RouterExit::Idle, BTreeSet::from([running_process_id])),
        "the empty loop ends idle and the running child stays in the set"
    );
}

/// An empty list ends the loop at its idle window while an adopted child of
/// an earlier image still runs: the thread that waits on that child keeps no
/// loop running. The child stays in the set.
#[cfg(unix)]
#[test]
fn a_running_inherited_child_does_not_keep_an_empty_loop_past_the_idle_window() {
    let mut running_child = spawn_running_child("sleep 30");
    let running_process_id = running_child.id();
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    adopt_inherited_children(
        vec![running_process_id],
        &mut router_sessions,
        &router_events_sender,
    );

    let router_exit = run_dispatch_loop(
        runtime_directory.path(),
        None,
        &build_test_executable_watch(),
        None,
        &router_events_sender,
        &router_events_receiver,
        &RouterRequestGate::default(),
        TEST_IDLE_EXIT_DURATION,
        TEST_LIVENESS_CHECK_INTERVAL_DURATION,
        &mut router_sessions,
        &mut build_no_remote_state(),
    );
    let remaining_inherited_child_process_ids = router_sessions.inherited_child_process_ids.clone();
    running_child.kill().expect("the running child is ended");
    let exit_event = router_events_receiver
        .recv_timeout(LOOP_END_TIMEOUT_DURATION)
        .expect("the waiting thread reports the exit");

    assert_eq!(
        (router_exit, remaining_inherited_child_process_ids),
        (RouterExit::Idle, BTreeSet::from([running_process_id])),
        "the empty loop ends idle and the running child stays adopted"
    );
    match exit_event {
        RouterEvent::ChildProcessReaped { process_id } => {
            assert_eq!(process_id, running_process_id)
        }
        _ => panic!("the waiting thread reported something other than the exit"),
    }
    assert_eq!(
        running_child
            .try_wait()
            .err()
            .map(|wait_error| wait_error.raw_os_error()),
        Some(Some(libc::ECHILD)),
        "the waiting thread reaped the child"
    );
}

/// A liveness round reaps an exited child that no thread waits on while a
/// session is listed. The round reaps before it probes, so the child is reaped
/// before the probe drops the gone session and the loop ends idle.
#[cfg(unix)]
#[test]
fn a_liveness_round_reaps_an_exited_unwaited_child_while_a_session_is_listed() {
    let mut exited_child = spawn_short_lived_child();
    wait_until_child_has_exited(exited_child.id());
    let exited_process_id = exited_child.id();
    let gone_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::from([(
        gone_session_id,
        build_unwatched_session_record(compute_socket_address(
            runtime_directory.path(),
            gone_session_id,
        )),
    )]));
    router_sessions
        .unwaited_child_process_ids
        .insert(exited_process_id);
    let (router_events_sender, router_events_receiver) = mpsc::channel();

    let router_exit = run_dispatch_loop(
        runtime_directory.path(),
        None,
        &build_test_executable_watch(),
        None,
        &router_events_sender,
        &router_events_receiver,
        &RouterRequestGate::default(),
        TEST_IDLE_EXIT_DURATION,
        TEST_LIVENESS_CHECK_INTERVAL_DURATION,
        &mut router_sessions,
        &mut build_no_remote_state(),
    );

    assert_eq!(
        (
            router_exit,
            router_sessions.session_registry.clone(),
            router_sessions.unwaited_child_process_ids.clone()
        ),
        (RouterExit::Idle, SessionRegistry::new(), BTreeSet::new()),
        "the round reaped the child, and the probe dropped the gone session"
    );
    assert_eq!(
        exited_child
            .try_wait()
            .err()
            .map(|wait_error| wait_error.raw_os_error()),
        Some(Some(libc::ECHILD)),
        "the liveness round collected the exited child"
    );
}

/// A restart whose `execvp` fails leaves SIGPIPE at `SIG_IGN`.
///
/// The file the restart names is readable and not executable: `fs::metadata`
/// succeeds and `execvp` fails with `EACCES`. The assertion reads the
/// disposition by installing `SIG_IGN`, the value it expects.
#[cfg(unix)]
#[test]
fn a_restart_that_cannot_exec_leaves_the_write_to_a_hung_up_client_ignored() {
    use std::os::unix::fs::PermissionsExt;

    use koshi_test_support::signal_disposition::lock_sigpipe_disposition;

    let _sigpipe_disposition_guard = lock_sigpipe_disposition();

    let runtime_directory = build_test_runtime_directory();
    let executable_path = runtime_directory.path().join("koshi");
    std::fs::write(&executable_path, b"").expect("the stand-in binary is written");
    std::fs::set_permissions(&executable_path, std::fs::Permissions::from_mode(0o644))
        .expect("the stand-in binary is readable and not executable");

    let restart_error = restart_by_exec(&executable_path, runtime_directory.path());

    assert_eq!(restart_error.kind(), std::io::ErrorKind::PermissionDenied);
    // SAFETY: `SIG_IGN` installs no handler code, and `SIGPIPE` is a signal
    // that can be ignored.
    let prior_sigpipe_disposition = unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    assert_eq!(prior_sigpipe_disposition, libc::SIG_IGN);
}

#[test]
fn a_connection_to_a_router_whose_program_file_holds_another_version_makes_the_restart_due() {
    let runtime_directory = build_test_runtime_directory();
    let program_path = write_printing_program(
        runtime_directory.path(),
        "koshi",
        &runtime_directory.path().join("started_runs"),
        "koshi 1.0.0",
    );
    let executable_watch = Arc::new(ExecutableWatch::from_executable_path(
        program_path.clone(),
        "1.0.0",
    ));
    let replacement_path = write_printing_program(
        runtime_directory.path(),
        "replacement",
        &runtime_directory.path().join("runs"),
        "koshi 9.9.9",
    );
    std::fs::rename(&replacement_path, &program_path).expect("the program file is replaced");
    let router_socket_address = compute_router_socket_address(runtime_directory.path());
    let router_listener =
        Listener::bind(&router_socket_address).expect("the router socket is bound");
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let is_shutting_down = Arc::new(AtomicBool::new(false));
    let accept_loop_shutdown_flag = Arc::clone(&is_shutting_down);
    let accept_thread = std::thread::spawn(move || {
        run_router_accept_loop(
            &router_listener,
            &ConnectionToken::generate(),
            &router_events_sender,
            &accept_loop_shutdown_flag,
            &executable_watch,
            &Arc::new(RouterRequestGate::default()),
            &Arc::new(RouterConfigAccess::from_config_directory(None)),
        );
    });

    let caller_connection =
        Connection::connect(&router_socket_address).expect("the caller reaches the router");

    let router_event = router_events_receiver.recv_timeout(Duration::from_secs(10));
    let Ok(RouterEvent::RestartDue) = router_event else {
        panic!("the dispatcher was not told the restart is due");
    };
    is_shutting_down.store(true, Ordering::SeqCst);
    drop(caller_connection);
    let _ = Connection::connect(&router_socket_address);
    accept_thread.join().expect("the accept loop ends");
}

#[test]
fn a_hello_refused_for_its_version_makes_the_restart_due_when_the_program_file_holds_another_version(
) {
    let runtime_directory = build_test_runtime_directory();
    let run_log_path = runtime_directory.path().join("runs");
    let program_path = write_printing_program(
        runtime_directory.path(),
        "koshi",
        &run_log_path,
        "koshi 9.9.9",
    );
    let executable_watch = Arc::new(ExecutableWatch::from_executable_path(program_path, "1.0.0"));
    let router_socket_address = compute_router_socket_address(runtime_directory.path());
    let router_listener =
        Listener::bind(&router_socket_address).expect("the router socket is bound");
    let router_connection_token = ConnectionToken::generate();
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let is_shutting_down = Arc::new(AtomicBool::new(false));
    let accept_loop_shutdown_flag = Arc::clone(&is_shutting_down);
    let accepted_connection_token = router_connection_token.clone();
    let accept_thread = std::thread::spawn(move || {
        run_router_accept_loop(
            &router_listener,
            &accepted_connection_token,
            &router_events_sender,
            &accept_loop_shutdown_flag,
            &executable_watch,
            &Arc::new(RouterRequestGate::default()),
            &Arc::new(RouterConfigAccess::from_config_directory(None)),
        );
    });
    let mut caller_connection =
        Connection::connect(&router_socket_address).expect("the caller reaches the router");
    assert_eq!(
        router_events_receiver
            .recv_timeout(Duration::from_millis(500))
            .err(),
        Some(mpsc::RecvTimeoutError::Timeout)
    );
    assert_eq!(count_program_runs(&run_log_path), 0);

    caller_connection
        .send(&RouterRequest {
            request_id: 1,
            request_kind: RouterRequestKind::Hello {
                minimum_protocol_version: ROUTER_PROTOCOL_VERSION + 1,
                maximum_protocol_version: ROUTER_PROTOCOL_VERSION + 2,
                connection_token: router_connection_token,
            },
        })
        .expect("the hello is written");
    let hello_response: RouterResponse = caller_connection.recv().expect("the hello is answered");

    let RouterResult::Error(IpcErrorPayload {
        code: IpcErrorCode::UnsupportedVersion,
        ..
    }) = hello_response.answer_result
    else {
        panic!("expected a version refusal, got {hello_response:?}");
    };
    let router_event = router_events_receiver.recv_timeout(Duration::from_secs(10));
    let Ok(RouterEvent::RestartDue) = router_event else {
        panic!("the dispatcher was not told the restart is due");
    };
    assert_eq!(count_program_runs(&run_log_path), 1);
    is_shutting_down.store(true, Ordering::SeqCst);
    drop(caller_connection);
    let _ = Connection::connect(&router_socket_address);
    accept_thread.join().expect("the accept loop ends");
}

/// The accept loop checks the user the OS reports for each connection and
/// serves a connection the router's own user opened. The caller here runs in
/// the test process, under that same user.
#[test]
fn the_accept_loop_serves_a_connection_this_user_opened() {
    let runtime_directory = build_test_runtime_directory();
    let router_socket_address = compute_router_socket_address(runtime_directory.path());
    let router_listener =
        Listener::bind(&router_socket_address).expect("the router socket is bound");
    let router_connection_token = ConnectionToken::generate();
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let is_shutting_down = Arc::new(AtomicBool::new(false));
    let accept_loop_shutdown_flag = Arc::clone(&is_shutting_down);
    let accepted_connection_token = router_connection_token.clone();
    let accept_thread = std::thread::spawn(move || {
        run_router_accept_loop(
            &router_listener,
            &accepted_connection_token,
            &router_events_sender,
            &accept_loop_shutdown_flag,
            &build_unread_executable_watch(),
            &Arc::new(RouterRequestGate::default()),
            &Arc::new(RouterConfigAccess::from_config_directory(None)),
        );
    });

    let mut caller_connection =
        Connection::connect(&router_socket_address).expect("the caller reaches the router");
    caller_connection
        .send(&RouterRequest {
            request_id: 1,
            request_kind: RouterRequestKind::build_hello_request(
                MIN_ROUTER_PROTOCOL_VERSION,
                router_connection_token,
            ),
        })
        .expect("the hello is written");
    let hello_response: RouterResponse = caller_connection.recv().expect("the hello is answered");
    assert_eq!(
        hello_response,
        RouterResponse {
            request_id: Some(1),
            answer_result: RouterResult::Hello {
                protocol_version: ROUTER_PROTOCOL_VERSION,
                build_version: BUILD_VERSION.to_string(),
                process_image_id: Some(ProcessImageId::get_own()),
            },
        }
    );
    caller_connection
        .send(&RouterRequest {
            request_id: 2,
            request_kind: RouterRequestKind::RemoteStatus,
        })
        .expect("the status request is written");
    let received_event = router_events_receiver
        .recv_timeout(Duration::from_secs(5))
        .expect("the request reaches the dispatcher");
    let RouterEvent::Request {
        request_kind,
        shared_sessions_base_directory: _,
        response_sender: _,
    } = received_event
    else {
        panic!("the accept loop passed on something other than a request");
    };
    assert_eq!(request_kind, RouterRequestKind::RemoteStatus);

    is_shutting_down.store(true, Ordering::SeqCst);
    drop(caller_connection);
    let _ = Connection::connect(&router_socket_address);
    accept_thread.join().expect("the accept loop ends");
}

/// Answer one token request against `token_store_path`, with an empty session
/// list, a fresh temporary runtime directory, and an events channel nothing
/// reads. `token_store_path` is `None` for a machine with no data directory.
fn answer_token_request(
    token_store_path: Option<&Path>,
    request_kind: RouterRequestKind,
) -> RouterResult {
    let runtime_directory = build_test_runtime_directory();
    answer_router_request(
        runtime_directory.path(),
        &build_test_executable_watch(),
        token_store_path,
        request_kind,
    )
}

/// Add a grant for `identity` on `scope` to `token_store`, and hand back its
/// secret. The store is not written.
pub(super) fn add_test_grant(
    token_store: &mut TokenStore,
    identity: &str,
    scope: TokenScope,
    issued_at: SystemTime,
    expires_at: Option<SystemTime>,
) -> ConnectionToken {
    let connection_token = ConnectionToken::generate();
    token_store.token_records.push(TokenRecord {
        identity: identity.to_string(),
        token_hash: hash_connection_token(&connection_token),
        scope,
        issued_at,
        expires_at,
        last_used_at: None,
        revoked_at: None,
    });
    connection_token
}

/// An invite request named `invited_identity` for the whole machine, whose
/// grant never expires.
fn build_invite_request(invited_identity: &str) -> RouterRequestKind {
    RouterRequestKind::CreateInvite {
        invited_identity: Some(invited_identity.to_string()),
        scope: TokenScope::HostWide,
        expires_in: None,
        tailscale_node_id: None,
    }
}

/// Write a grant for `identity` on `scope` with no expiry to the store at
/// `token_store_path`, and hand back its secret.
fn grant_token_for_test(
    token_store_path: &Path,
    identity: &str,
    scope: TokenScope,
) -> ConnectionToken {
    let mut token_store =
        TokenStore::load_token_store_from_path(token_store_path).expect("the store reads");
    let connection_token =
        add_test_grant(&mut token_store, identity, scope, SystemTime::now(), None);
    token_store
        .write_token_store_to_path(token_store_path)
        .expect("the store is written");
    connection_token
}

/// Rewrite the token store at `token_store_path` with line breaks and indents,
/// and hand back the bytes now on disk.
///
/// The reader accepts the spaced bytes, and the store writer writes compact
/// JSON: a byte comparison against the returned bytes fails after any
/// write to the store, even a write of the same records.
fn rewrite_token_store_with_spacing(token_store_path: &Path) -> Vec<u8> {
    let token_store =
        TokenStore::load_token_store_from_path(token_store_path).expect("the store reads back");
    let spaced_token_store_bytes =
        serde_json::to_vec_pretty(&token_store).expect("the store encodes with indents");
    std::fs::write(token_store_path, &spaced_token_store_bytes)
        .expect("the spaced store is written");
    spaced_token_store_bytes
}

/// One request of each token kind: an invite, a revoke and a listing.
fn list_token_request_kinds(session_id: SessionId) -> [RouterRequestKind; 3] {
    [
        build_invite_request("ada"),
        RouterRequestKind::RevokeToken {
            identity: "ada".to_string(),
            scope: None,
        },
        RouterRequestKind::ListTokens {
            scope: Some(TokenScope::Session(session_id)),
        },
    ]
}

/// The latest whole second this platform's clock counts: `i64::MAX` seconds
/// after 1970 on Unix, where the clock counts seconds in an `i64`, and
/// 910692730085 seconds after 1970 on Windows, where the clock counts
/// 100-nanosecond ticks from 1601 in an `i64`.
pub(super) fn build_latest_clock_second() -> SystemTime {
    #[cfg(unix)]
    let latest_second_count = i64::MAX.unsigned_abs();
    #[cfg(windows)]
    let latest_second_count: u64 = 910_692_730_085;
    UNIX_EPOCH + Duration::from_secs(latest_second_count)
}

#[test]
fn a_bare_revoke_stops_every_grant_the_identity_holds_in_the_stores_order() {
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(runtime_directory.path());
    let granted_session_id = SessionId::new();
    let _ = grant_token_for_test(&token_store_path, "ada", TokenScope::HostWide);
    let _ = grant_token_for_test(
        &token_store_path,
        "ada",
        TokenScope::Session(granted_session_id),
    );

    let revoke_started_at = SystemTime::now();
    let revoke_result = answer_token_request(
        Some(&token_store_path),
        RouterRequestKind::RevokeToken {
            identity: "ada".to_string(),
            scope: None,
        },
    );
    let revoke_finished_at = SystemTime::now();

    assert_eq!(
        revoke_result,
        RouterResult::Revoked(vec![
            TokenScope::HostWide,
            TokenScope::Session(granted_session_id)
        ])
    );
    let written_token_store =
        TokenStore::load_token_store_from_path(&token_store_path).expect("the store reads back");
    assert_eq!(written_token_store.token_records.len(), 2);
    for token_record in &written_token_store.token_records {
        let revoked_at = token_record
            .revoked_at
            .expect("the revoke stamped this token record");
        assert!(
            revoked_at >= revoke_started_at && revoked_at <= revoke_finished_at,
            "the stamp is the clock reading the revoke took"
        );
    }
}

#[test]
fn a_grant_revoked_while_the_clock_was_ahead_stays_revoked_when_the_clock_is_corrected() {
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(runtime_directory.path());
    let sixty_days_back = SystemTime::now() - Duration::from_secs(60 * 86_400);
    let mut token_store = TokenStore::new();
    for identity in ["ada", "grace"] {
        let _ = add_test_grant(
            &mut token_store,
            identity,
            TokenScope::HostWide,
            sixty_days_back,
            Some(sixty_days_back + Duration::from_secs(86_400)),
        );
    }
    token_store
        .write_token_store_to_path(&token_store_path)
        .expect("the store is written");

    let revoke_result = answer_token_request(
        Some(&token_store_path),
        RouterRequestKind::RevokeToken {
            identity: "ada".to_string(),
            scope: None,
        },
    );

    assert_eq!(
        revoke_result,
        RouterResult::Revoked(vec![TokenScope::HostWide])
    );
    assert_eq!(
        TokenStore::load_token_store_from_path(&token_store_path).expect("the store reads back"),
        TokenStore::new(),
        "the file holds neither the revoked grant nor the other one that ran out 59 days ago"
    );
}

#[test]
fn a_scoped_revoke_stops_that_one_grant_and_leaves_the_other_standing() {
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(runtime_directory.path());
    let granted_session_id = SessionId::new();
    let _ = grant_token_for_test(&token_store_path, "ada", TokenScope::HostWide);
    let _ = grant_token_for_test(
        &token_store_path,
        "ada",
        TokenScope::Session(granted_session_id),
    );

    let revoke_started_at = SystemTime::now();
    let revoke_result = answer_token_request(
        Some(&token_store_path),
        RouterRequestKind::RevokeToken {
            identity: "ada".to_string(),
            scope: Some(TokenScope::Session(granted_session_id)),
        },
    );
    let revoke_finished_at = SystemTime::now();

    assert_eq!(
        revoke_result,
        RouterResult::Revoked(vec![TokenScope::Session(granted_session_id)])
    );
    let written_token_store =
        TokenStore::load_token_store_from_path(&token_store_path).expect("the store reads back");
    assert_eq!(written_token_store.token_records.len(), 2);
    assert_eq!(
        written_token_store.token_records[0].scope,
        TokenScope::HostWide
    );
    assert_eq!(
        written_token_store.token_records[0].revoked_at, None,
        "the host-wide grant still stands"
    );
    assert_eq!(
        written_token_store.token_records[1].scope,
        TokenScope::Session(granted_session_id)
    );
    let revoked_at = written_token_store.token_records[1]
        .revoked_at
        .expect("the revoke stamped the session grant");
    assert!(
        revoked_at >= revoke_started_at && revoked_at <= revoke_finished_at,
        "the stamp is the clock reading the revoke took"
    );
}

#[test]
fn revoking_an_identity_that_holds_nothing_stops_nothing_and_writes_nothing() {
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(runtime_directory.path());
    let _ = grant_token_for_test(&token_store_path, "ada", TokenScope::HostWide);
    let token_store_bytes_before_empty_revoke = rewrite_token_store_with_spacing(&token_store_path);

    let revoke_result = answer_token_request(
        Some(&token_store_path),
        RouterRequestKind::RevokeToken {
            identity: "grace".to_string(),
            scope: None,
        },
    );

    assert_eq!(revoke_result, RouterResult::Revoked(Vec::new()));
    assert_eq!(
        std::fs::read(&token_store_path).expect("the store file is still there"),
        token_store_bytes_before_empty_revoke,
        "a revoke that stopped nothing wrote nothing"
    );
}

#[test]
fn a_listing_leaves_out_grants_that_stopped_working_thirty_or_more_days_ago() {
    // bob's grant was revoked at second 1_000 after the Unix epoch, decades
    // ago. grace's grant was revoked one second ago. The listing answers ada's
    // working grant and grace's grant, and not bob's.
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(&runtime_directory.path().join("data"));
    let mut token_store = TokenStore::new();
    for identity in ["ada", "bob", "grace"] {
        let _ = add_test_grant(
            &mut token_store,
            identity,
            TokenScope::HostWide,
            UNIX_EPOCH + Duration::from_secs(500),
            None,
        );
    }
    let _ = token_store.revoke_token_grants("bob", None, UNIX_EPOCH + Duration::from_secs(1_000));
    let grace_revoked_at = SystemTime::now() - Duration::from_secs(1);
    let _ = token_store.revoke_token_grants("grace", None, grace_revoked_at);
    token_store
        .write_token_store_to_path(&token_store_path)
        .expect("the token store is written");

    let listing_result = answer_token_request(
        Some(&token_store_path),
        RouterRequestKind::ListTokens { scope: None },
    );

    assert_eq!(
        listing_result,
        RouterResult::Tokens(vec![
            TokenEntry {
                identity: "ada".to_string(),
                scope: TokenScope::HostWide,
                issued_at: UNIX_EPOCH + Duration::from_secs(500),
                expires_at: None,
                last_used_at: None,
                revoked_at: None,
            },
            TokenEntry {
                identity: "grace".to_string(),
                scope: TokenScope::HostWide,
                issued_at: UNIX_EPOCH + Duration::from_secs(500),
                expires_at: None,
                last_used_at: None,
                revoked_at: Some(grace_revoked_at),
            },
        ])
    );
}

#[test]
fn listing_answers_every_grant_without_its_hash_and_narrows_to_one_scope() {
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(runtime_directory.path());
    let granted_session_id = SessionId::new();
    let other_session_id = SessionId::new();
    let _ = grant_token_for_test(&token_store_path, "ada", TokenScope::HostWide);
    let _ = grant_token_for_test(
        &token_store_path,
        "ada",
        TokenScope::Session(granted_session_id),
    );
    let _ = grant_token_for_test(
        &token_store_path,
        "grace",
        TokenScope::Session(other_session_id),
    );
    let written_token_store =
        TokenStore::load_token_store_from_path(&token_store_path).expect("the store reads back");
    let build_token_entry = |identity: &str, scope: &TokenScope| {
        let token_record = written_token_store
            .token_records
            .iter()
            .find(|token_record| token_record.identity == identity && token_record.scope == *scope)
            .expect("the store holds this grant");
        TokenEntry {
            identity: token_record.identity.clone(),
            scope: token_record.scope.clone(),
            issued_at: token_record.issued_at,
            expires_at: token_record.expires_at,
            last_used_at: token_record.last_used_at,
            revoked_at: token_record.revoked_at,
        }
    };

    let full_listing_result = answer_token_request(
        Some(&token_store_path),
        RouterRequestKind::ListTokens { scope: None },
    );

    assert_eq!(
        full_listing_result,
        RouterResult::Tokens(vec![
            build_token_entry("ada", &TokenScope::HostWide),
            build_token_entry("ada", &TokenScope::Session(granted_session_id)),
            build_token_entry("grace", &TokenScope::Session(other_session_id)),
        ])
    );
    let encoded_json = serde_json::to_string(&full_listing_result).expect("the listing encodes");
    for token_record in &written_token_store.token_records {
        assert!(
            !encoded_json.contains(&token_record.token_hash),
            "a listed grant carries no hash"
        );
    }

    let narrowed_listing_result = answer_token_request(
        Some(&token_store_path),
        RouterRequestKind::ListTokens {
            scope: Some(TokenScope::Session(granted_session_id)),
        },
    );

    assert_eq!(
        narrowed_listing_result,
        RouterResult::Tokens(vec![
            build_token_entry("ada", &TokenScope::HostWide),
            build_token_entry("ada", &TokenScope::Session(granted_session_id)),
        ]),
        "a session scope lists every grant that reaches that session: ada's host-wide grant \
         and ada's grant on that session, and not grace's grant on another session"
    );
}

#[test]
fn a_store_holding_junk_refuses_every_token_request_and_changes_nothing() {
    // A store file that does not decode refuses the invite, the revoke and the
    // listing, and no request writes the file.
    const INVALID_TOKEN_STORE_BYTES: &[u8] = b"not a token store";
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(runtime_directory.path());
    std::fs::create_dir_all(
        token_store_path
            .parent()
            .expect("the store sits in a directory"),
    )
    .expect("the store's directory is made");
    std::fs::write(&token_store_path, INVALID_TOKEN_STORE_BYTES).expect("the junk is written");
    let token_store_error = TokenStore::load_token_store_from_path(&token_store_path)
        .expect_err("junk is not a readable store");
    let refusal_result = build_expected_refusal(&token_store_error.to_string());

    for request_kind in list_token_request_kinds(SessionId::new()) {
        let request_kind_name = request_kind.get_request_kind_name();
        assert_eq!(
            answer_token_request(Some(&token_store_path), request_kind),
            refusal_result,
            "{request_kind_name} is refused"
        );
        assert_eq!(
            std::fs::read(&token_store_path).expect("the store file is still there"),
            INVALID_TOKEN_STORE_BYTES,
            "{request_kind_name} changed no byte of the store"
        );
    }
}

#[test]
fn a_machine_with_no_data_directory_refuses_every_token_request() {
    let refusal_result = build_expected_refusal(
        "this machine has no data directory, so no remote access token can be stored",
    );

    for request_kind in list_token_request_kinds(SessionId::new()) {
        let request_kind_name = request_kind.get_request_kind_name();
        assert_eq!(
            answer_token_request(None, request_kind),
            refusal_result,
            "{request_kind_name} is refused"
        );
    }
}

/// What [`read_session_server_ready_line`] reads from a child that printed
/// `printed_line` on its standard output. The bytes cross a real pipe.
#[cfg(unix)]
fn read_ready_line_from_process(printed_line: &str) -> Option<SessionServerReady> {
    let runtime_directory = build_test_runtime_directory();
    let printed_file_path = runtime_directory.path().join("printed");
    std::fs::write(&printed_file_path, printed_line).expect("the output is written");
    let mut child_process = std::process::Command::new("/bin/cat")
        .arg(&printed_file_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("cat runs");
    let child_stdout = child_process
        .stdout
        .take()
        .expect("the child's output is piped");
    let ready_report = read_session_server_ready_line(child_stdout);
    let _ = child_process.wait();
    ready_report
}

#[cfg(unix)]
#[test]
fn the_line_a_session_server_prints_reads_back_as_its_report() {
    let ready_report = SessionServerReady {
        protocol_version: ROUTER_PROTOCOL_VERSION,
        socket_address: "/tmp/koshi-test.sock".to_string(),
    };
    let ready_report_json = serde_json::to_string(&ready_report).expect("the report encodes");

    assert_eq!(
        read_ready_line_from_process(&format!("{ready_report_json}\n")),
        Some(ready_report)
    );
}

/// Every way the one line the router reads off a child's output fails to be a
/// report.
#[cfg(unix)]
#[test]
fn output_that_is_not_a_ready_report_reads_as_nothing() {
    assert_eq!(
        read_ready_line_from_process(""),
        None,
        "a child that printed nothing"
    );
    assert_eq!(
        read_ready_line_from_process("not json\n"),
        None,
        "a line that is not a report"
    );
    assert_eq!(
        read_ready_line_from_process("{\"protocol_version\":1}\n"),
        None,
        "a report naming no socket"
    );
    assert_eq!(
        read_ready_line_from_process(
            "{\"protocol_version\":\"one\",\"socket_address\":\"/tmp/s\"}\n"
        ),
        None,
        "a report whose version is not a number"
    );
}

#[test]
fn a_session_server_on_this_build_is_served() {
    let ready_report = SessionServerReady {
        protocol_version: ROUTER_PROTOCOL_VERSION,
        socket_address: "/tmp/koshi-test.sock".to_string(),
    };

    let accepted_ready_report = validate_session_server_ready(Some(ready_report.clone()))
        .expect("this build's report is served");

    assert_eq!(accepted_ready_report, ready_report);
}

#[test]
fn a_session_server_that_printed_nothing_is_refused_as_no_bound_socket() {
    let refusal = validate_session_server_ready(None).expect_err("nothing readable is refused");

    assert_eq!(refusal, "the session did not report a bound socket");
}

#[test]
fn a_session_server_from_another_build_is_refused_naming_both_versions() {
    // A ready report on another control-plane version is refused with both
    // version numbers.
    let refusal = validate_session_server_ready(Some(SessionServerReady {
        protocol_version: ROUTER_PROTOCOL_VERSION + 1,
        socket_address: "/tmp/koshi-test.sock".to_string(),
    }))
    .expect_err("another build is refused");

    assert_eq!(
        refusal,
        format!(
            "The koshi binary on disk speaks control-plane protocol version {} and this running router speaks {ROUTER_PROTOCOL_VERSION}, so they are different builds. Run: koshi restart-servers",
            ROUTER_PROTOCOL_VERSION + 1
        )
    );
}

/// How long a test waits for a connection a revoke ends: 5 s.
const CONNECTION_END_TIMEOUT_DURATION: Duration = Duration::from_secs(5);

/// How many loopback ports a test tries before it gives up opening the real
/// remote listener.
const MAX_ADDRESS_ATTEMPT_COUNT: usize = 8;

/// Open the real remote listener on a loopback port, trying up to
/// [`MAX_ADDRESS_ATTEMPT_COUNT`] ports, and hand it back.
pub(super) fn open_test_remote_listener(
    certificate_file: &CertificateFile,
    router_events_sender: &Sender<RouterEvent>,
) -> ServingRemoteListener {
    let certificate_fingerprint = tls::compute_certificate_fingerprint(&certificate_file.cert_der);
    let identity =
        RemoteListenerIdentity::from_certificate_file(certificate_file, certificate_fingerprint)
            .expect("the certificate serves");
    for _ in 0..MAX_ADDRESS_ATTEMPT_COUNT {
        let loopback_address = find_unassigned_loopback_address();
        let bound_listener_result =
            remote_listener::bind_remote_listener(loopback_address, identity.clone());
        if let Ok(bound_listener) = bound_listener_result {
            return bound_listener.start_serving(
                router_events_sender.clone(),
                build_unread_executable_watch(),
                AdmissionLimits::new(),
            );
        }
    }
    panic!("no loopback port could be bound in {MAX_ADDRESS_ATTEMPT_COUNT} tries");
}

/// Open the remote port on a free loopback port, trying up to
/// [`MAX_ADDRESS_ATTEMPT_COUNT`] ports.
pub(super) fn open_remote_port_on_a_free_port(
    remote_state: &mut RemoteState,
    router_events_sender: &Sender<RouterEvent>,
) -> RemotePort {
    for _ in 0..MAX_ADDRESS_ATTEMPT_COUNT {
        let open_result = open_remote_port(
            remote_state,
            Some(find_unassigned_loopback_address()),
            &build_unread_executable_watch(),
            router_events_sender,
        );
        if let Ok((remote_port, RemotePortChange::Opened)) = open_result {
            return remote_port;
        }
    }
    panic!("no loopback port could be opened in {MAX_ADDRESS_ATTEMPT_COUNT} tries");
}

/// A stand-in session server behind the bridge, bound at `socket_address`. It
/// accepts the connection the router opens, answers the Hello the router
/// presents for the remote client, and holds the connection open until the
/// sender of `stop_receiver` drops.
fn spawn_bridged_session_server(
    socket_address: &str,
    stop_receiver: Receiver<()>,
) -> JoinHandle<()> {
    let listener = Listener::bind(socket_address).expect("bind the session behind the bridge");
    std::thread::spawn(move || {
        let mut connection = listener.accept().expect("accept the router's bridge");
        let hello_request: IpcRequest = connection
            .recv()
            .expect("read the hello the router presents");
        connection
            .send(&IpcResponse {
                request_id: Some(hello_request.request_id),
                answer_result: build_accepted_hello_result(),
            })
            .expect("answer the hello");
        let _ = stop_receiver.recv();
    })
}

/// Write a token store at `token_store_path` holding one host-wide grant for
/// alice with no expiry, and hand back the secret it made.
fn build_token_store_with_alice_grant(token_store_path: &Path) -> ConnectionToken {
    let mut token_store = TokenStore::new();
    let connection_token = add_test_grant(
        &mut token_store,
        "alice",
        TokenScope::HostWide,
        SystemTime::now(),
        None,
    );
    token_store
        .write_token_store_to_path(token_store_path)
        .expect("the token store is written");
    connection_token
}

/// The two ends of one loopback TCP connection: the caller end, then the
/// served end.
pub(super) fn build_loopback_connection_pair() -> (TcpStream, TcpStream) {
    let loopback_listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let loopback_address = loopback_listener
        .local_addr()
        .expect("the address that was bound");
    let caller_stream = TcpStream::connect(loopback_address).expect("the caller connects");
    let (served_stream, _) = loopback_listener
        .accept()
        .expect("the connection is accepted");
    (caller_stream, served_stream)
}

#[test]
fn a_revoke_ends_the_connection_it_admitted_attached_or_not() {
    // A revoke ends every connection its grant admitted: one that attached to a
    // session, and one that only listed the sessions.
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let token_store_path = resolve_token_store_path(&data_directory);
    let session_id = SessionId::new();

    let connection_token = build_token_store_with_alice_grant(&token_store_path);
    let (certificate_file, certificate_fingerprint) =
        load_or_create_certificate(&data_directory).expect("this machine's certificate");

    let socket_address = compute_socket_address(runtime_directory.path(), session_id);
    let (stop_sender, stop_receiver) = mpsc::channel();
    let session_server_thread = spawn_bridged_session_server(&socket_address, stop_receiver);
    let listed_socket_address = socket_address.clone();
    EndpointFile {
        socket_address,
        connection_token: ConnectionToken::generate(),
        process_id: NO_SUCH_PROCESS_ID,
    }
    .write_to_path(&EndpointFile::resolve_endpoint_file_path(
        runtime_directory.path(),
        session_id,
    ))
    .expect("the endpoint file is written");

    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let serving_listener = open_test_remote_listener(&certificate_file, &router_events_sender);
    let remote_listen_address = serving_listener.listen_address;
    let test_router_event_sender = router_events_sender.clone();
    let held_runtime_directory = runtime_directory.path().to_path_buf();
    let held_token_store_path = token_store_path.clone();
    let held_data_directory = data_directory.clone();
    let loop_thread = std::thread::spawn(move || {
        // The session is listed at the address its stand-in serves.
        let mut session_registry = build_session_registry(&[(session_id, "S-quiet-lake")]);
        session_registry
            .get_mut(&session_id)
            .expect("the session is listed")
            .socket_address = listed_socket_address;
        let mut remote_state = RemoteState {
            remote_port_state: RemotePortState::Open(serving_listener),
            address_watch_state: AddressWatchState::Unneeded,
            next_address_watch_number: 0,
            admission_limits: AdmissionLimits::new(),
            data_directory: Some(held_data_directory),
            ended_grant_token_hashes: Vec::new(),
            admitted_remote_connections: Vec::new(),
            forward_registry: ForwardConnectionRegistry::default(),
            forward_records: ForwardRecordRegistry::default(),
            next_remote_connection_id: 0,
            full_capacity_warning: WarningRateLimiter::new(),
            token_use_writer: None,
            invite_run_clock: InviteRunClock::from_router_start(Instant::now()),
            file_service_watch_registry:
                crate::file_service::watch::create_watch_registry_with_limit(0),
            file_service_write_context: crate::file_service::write::create_write_context(
                None,
                mpsc::channel().0,
            ),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            session_folder_service: crate::session_folder_service::SessionFolderService::default(),
        };
        run_dispatch_loop(
            &held_runtime_directory,
            None,
            &build_test_executable_watch(),
            Some(&held_token_store_path),
            &router_events_sender,
            &router_events_receiver,
            &RouterRequestGate::default(),
            TEST_IDLE_EXIT_DURATION,
            TEST_LIVENESS_CHECK_INTERVAL_DURATION,
            &mut RouterSessions::from_session_registry(session_registry),
            &mut remote_state,
        )
    });

    // The first connection attaches to the session through the router's
    // bridge.
    let attaching_connection = remote_client::connect_remote_server(
        &[remote_listen_address.to_string()],
        &connection_token,
        "desk",
        &certificate_fingerprint,
        None,
        DIAL_TIMEOUT_DURATION,
        None,
        None,
        || {},
    )
    .expect("the secret is admitted");
    let (mut bridged_connection, _bridged_writer) = remote_client::attach_remote_session(
        attaching_connection,
        SessionSelector::SessionId(session_id),
        Duration::from_secs(30),
    )
    .expect("the attach is sent");
    let forwarded_hello_answer = remote_client::read_forwarded_hello_answer(
        &mut bridged_connection,
        &remote_listen_address.to_string(),
        &SessionSelector::SessionId(session_id),
    )
    .expect("the session answers the hello");
    assert_eq!(
        forwarded_hello_answer.hello_response.request_id,
        Some(1),
        "the bridge stands"
    );

    // The second connection lists the sessions and keeps the connection open.
    let mut listing_connection = remote_client::connect_remote_server(
        &[remote_listen_address.to_string()],
        &connection_token,
        "desk",
        &certificate_fingerprint,
        None,
        DIAL_TIMEOUT_DURATION,
        None,
        None,
        || {},
    )
    .expect("the secret is admitted");
    let remote_session_listing = remote_client::list_remote_sessions(&mut listing_connection)
        .expect("the sessions are listed");
    assert_eq!(
        remote_session_listing
            .session_rows
            .iter()
            .map(|remote_session_row| remote_session_row.session_id)
            .collect::<Vec<_>>(),
        vec![session_id],
        "the host-wide grant reaches this machine's one session"
    );

    // Both connections block on their next read.
    let (bridged_end_sender, bridged_end_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = bridged_end_sender.send(bridged_connection.recv::<IncomingResponse>().is_err());
    });
    let mut listing_reader = listing_connection.frame_reader;
    let (listing_end_sender, listing_end_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = listing_end_sender.send(listing_reader.recv::<RemoteServerFrame>().is_err());
    });

    let (response_sender, revoke_result_receiver) = mpsc::channel();
    test_router_event_sender
        .send(RouterEvent::Request {
            request_kind: RouterRequestKind::RevokeToken {
                identity: "alice".to_string(),
                scope: None,
            },
            shared_sessions_base_directory: None,
            response_sender,
        })
        .expect("the revoke is queued");
    assert_eq!(
        revoke_result_receiver
            .recv()
            .expect("the revoke is answered"),
        RouterResult::Revoked(vec![TokenScope::HostWide])
    );

    assert!(
        listing_end_receiver
            .recv_timeout(CONNECTION_END_TIMEOUT_DURATION)
            .unwrap_or_else(|_| panic!(
                "the connection that only listed is still reading {CONNECTION_END_TIMEOUT_DURATION:?} after the revoke"
            )),
        "the connection that only listed ended at the revoke"
    );
    assert!(
        bridged_end_receiver
            .recv_timeout(CONNECTION_END_TIMEOUT_DURATION)
            .unwrap_or_else(|_| panic!(
                "the connection carrying a session is still reading {CONNECTION_END_TIMEOUT_DURATION:?} after the revoke"
            )),
        "the connection carrying a session ended at the revoke"
    );

    drop(stop_sender);
    session_server_thread
        .join()
        .expect("the stand-in session ended");
    // The port is open, so the loop has no idle exit. A restart ends it.
    test_router_event_sender
        .send(RouterEvent::RestartDue)
        .expect("the restart is queued");
    assert_eq!(join_dispatch_loop_thread(loop_thread), RouterExit::Restart);
}

/// A remote attach of the connection numbered `remote_connection_id`, whose wait
/// for the sessions in `awaited_session_ids` has ended.
fn build_waiting_remote_locate(
    scope: TokenScope,
    remote_connection_id: u64,
    session_selector: SessionSelector,
    awaited_session_ids: &[SessionId],
) -> WaitingRemoteLocate {
    WaitingRemoteLocate {
        scope,
        remote_connection_id,
        session_selector,
        locate_purpose: RemoteLocatePurpose::Attach,
        link_timeout_ms: None,
        awaited_session_ids: awaited_session_ids.iter().copied().collect(),
        answer_deadline: Instant::now(),
        response_sender: mpsc::channel().0,
    }
}

#[test]
fn an_attach_that_reaches_no_session_names_the_sessions_the_scope_reaches() {
    // `S-quiet-lake` and `S-loud-river` are listed. Two sessions gave no
    // answer. A one-session scope sees its own session alone, listed or silent.
    let reached_session_id = SessionId::new();
    let other_session_id = SessionId::new();
    let first_silent_session_id = SessionId::new();
    let second_silent_session_id = SessionId::new();
    let gone_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(build_session_registry(&[
        (reached_session_id, "S-quiet-lake"),
        (other_session_id, "S-loud-river"),
    ]));
    for silent_session_id in [first_silent_session_id, second_silent_session_id] {
        insert_description_in_flight(
            &mut router_sessions,
            silent_session_id,
            compute_expired_asked_at(),
        );
    }
    let mut remote_state = build_remote_state_admitting_one_connection();
    let reached_row = RemoteSessionRow {
        session_id: reached_session_id,
        session_name: "S-quiet-lake".to_string(),
        started_by: None,
    };
    let other_row = RemoteSessionRow {
        session_id: other_session_id,
        session_name: "S-loud-river".to_string(),
        started_by: None,
    };
    let unknown_name = || SessionSelector::SessionName("nosuch".to_string());

    for (scope, session_selector, expected_rows, expected_unanswered_session_count) in [
        (
            TokenScope::HostWide,
            unknown_name(),
            vec![other_row.clone(), reached_row.clone()],
            2,
        ),
        (
            TokenScope::HostWide,
            SessionSelector::SessionId(gone_session_id),
            vec![other_row.clone(), reached_row.clone()],
            0,
        ),
        (
            TokenScope::HostWide,
            SessionSelector::SessionId(first_silent_session_id),
            vec![other_row, reached_row.clone()],
            1,
        ),
        (
            TokenScope::Session(reached_session_id),
            SessionSelector::SessionName("S-loud-river".to_string()),
            vec![reached_row],
            0,
        ),
        (
            TokenScope::Session(second_silent_session_id),
            unknown_name(),
            Vec::new(),
            1,
        ),
        (
            TokenScope::Session(gone_session_id),
            SessionSelector::SessionId(gone_session_id),
            Vec::new(),
            0,
        ),
    ] {
        let has_whole_machine_grant = scope == TokenScope::HostWide;
        let locate_answer = open_located_remote_session(
            runtime_directory.path(),
            &router_sessions,
            &mut remote_state,
            &build_waiting_remote_locate(
                scope,
                0,
                session_selector.clone(),
                &[first_silent_session_id, second_silent_session_id],
            ),
        )
        .map(|remote_session_opening| remote_session_opening.located_session);
        assert_eq!(
            locate_answer,
            Err(LocateRefusal::SessionNotReached(RemoteSessionListing {
                session_rows: expected_rows,
                has_whole_machine_grant,
                unanswered_session_count: expected_unanswered_session_count,
            })),
            "{session_selector:?}"
        );
    }
}

#[test]
fn an_attach_that_arrives_after_the_cut_is_refused_rather_than_bridged() {
    // The locate for an attach checks the connection's registration before it
    // resolves the session. Closing the connections for the token hash removes
    // that registration: the same locate is then refused, and names no session.
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let router_sessions = RouterSessions::from_session_registry(build_session_registry(&[(
        session_id,
        "S-quiet-lake",
    )]));
    let token_hash = "b".repeat(64);
    let mut remote_state = build_no_remote_state();
    let (_caller_stream, served_stream) = build_loopback_connection_pair();
    remote_state
        .admitted_remote_connections
        .push(AdmittedRemoteConnection {
            token_hash: token_hash.clone(),
            tcp_stream: served_stream,
            remote_connection_id: 7,
            granted_identity: "ada".to_string(),
            has_whole_machine_grant: true,
            grant_period: GrantPeriod {
                issued_at: SystemTime::UNIX_EPOCH,
                expires_at: None,
            },
            connection_role: RemoteConnectionRole::Admitted,
        });
    let remote_locate = build_waiting_remote_locate(
        TokenScope::HostWide,
        7,
        SessionSelector::SessionId(session_id),
        &[],
    );

    let remote_session_before_close = open_located_remote_session(
        runtime_directory.path(),
        &router_sessions,
        &mut remote_state,
        &remote_locate,
    )
    .map(|remote_session_opening| remote_session_opening.located_session);
    remote_state.close_connections_for_token_hashes(&[token_hash]);
    let remote_session_after_close = open_located_remote_session(
        runtime_directory.path(),
        &router_sessions,
        &mut remote_state,
        &remote_locate,
    )
    .map(|remote_session_opening| remote_session_opening.located_session);

    assert_eq!(
        remote_session_before_close,
        Ok(LocatedSession {
            runtime_directory: runtime_directory.path().to_path_buf(),
            session_id,
        }),
        "the same attach reached the session while the connection stood"
    );
    assert_eq!(
        remote_session_after_close,
        Err(LocateRefusal::ConnectionDropped),
        "the cut connection reaches nothing"
    );
    assert_eq!(
        remote_state.admitted_remote_connections.len(),
        0,
        "the closed connection left the list"
    );
}

#[test]
fn a_secret_on_one_session_is_shown_that_session_and_no_other() {
    // A grant on one session lists that session and no other.
    let reached_session_id = SessionId::new();
    let other_session_id = SessionId::new();
    let session_registry = build_session_registry(&[
        (reached_session_id, "S-quiet-lake"),
        (other_session_id, "S-loud-river"),
    ]);

    assert_eq!(
        list_remote_session_rows(&session_registry, &TokenScope::Session(reached_session_id)),
        vec![RemoteSessionRow {
            session_id: reached_session_id,
            session_name: "S-quiet-lake".to_string(),
            started_by: None,
        }]
    );
    assert_eq!(
        list_remote_session_rows(&session_registry, &TokenScope::Session(SessionId::new())),
        Vec::<RemoteSessionRow>::new(),
        "a grant on a session this machine does not run is shown nothing"
    );
    assert_eq!(
        list_remote_session_rows(&session_registry, &TokenScope::HostWide),
        vec![
            RemoteSessionRow {
                session_id: other_session_id,
                session_name: "S-loud-river".to_string(),
                started_by: None,
            },
            RemoteSessionRow {
                session_id: reached_session_id,
                session_name: "S-quiet-lake".to_string(),
                started_by: None,
            },
        ],
        "a host-wide grant is shown every session, in name order"
    );
    assert_eq!(
        list_remote_session_rows(&SessionRegistry::new(), &TokenScope::HostWide),
        Vec::<RemoteSessionRow>::new(),
        "and a machine running nothing is shown nothing"
    );
}

#[test]
fn two_sessions_carrying_one_name_are_listed_in_id_order() {
    // Two sessions with one name are listed in session id order.
    let mut ordered_session_ids = [SessionId::new(), SessionId::new()];
    ordered_session_ids.sort();
    let [first_session_id, second_session_id] = ordered_session_ids;
    let session_registry = build_session_registry(&[
        (second_session_id, "S-quiet-lake"),
        (first_session_id, "S-quiet-lake"),
    ]);

    assert_eq!(
        list_remote_session_rows(&session_registry, &TokenScope::HostWide),
        vec![
            RemoteSessionRow {
                session_id: first_session_id,
                session_name: "S-quiet-lake".to_string(),
                started_by: None,
            },
            RemoteSessionRow {
                session_id: second_session_id,
                session_name: "S-quiet-lake".to_string(),
                started_by: None,
            },
        ]
    );
}

#[test]
fn an_attach_to_a_session_the_secret_does_not_reach_is_refused() {
    // The connection stands and the session is running: the scope alone
    // refuses the attach.
    let reached_session_id = SessionId::new();
    let other_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let session_registry = build_session_registry(&[
        (reached_session_id, "S-quiet-lake"),
        (other_session_id, "S-loud-river"),
    ]);
    let locate_session = |scope: &TokenScope, session_selector: &SessionSelector| {
        locate_remote_session(
            runtime_directory.path(),
            &session_registry,
            scope,
            session_selector,
        )
    };

    assert_eq!(
        locate_session(
            &TokenScope::Session(reached_session_id),
            &SessionSelector::SessionId(reached_session_id)
        ),
        Some(LocatedSession {
            runtime_directory: runtime_directory.path().to_path_buf(),
            session_id: reached_session_id,
        }),
        "the session the grant names is reached"
    );
    assert_eq!(
        locate_session(
            &TokenScope::Session(reached_session_id),
            &SessionSelector::SessionId(other_session_id)
        ),
        None,
        "the session beside it is outside the grant"
    );
    assert_eq!(
        locate_session(
            &TokenScope::Session(reached_session_id),
            &SessionSelector::SessionName("S-loud-river".to_string())
        ),
        None,
        "and naming that session instead reaches nothing either"
    );
    assert_eq!(
        locate_session(
            &TokenScope::HostWide,
            &SessionSelector::SessionId(other_session_id)
        ),
        Some(LocatedSession {
            runtime_directory: runtime_directory.path().to_path_buf(),
            session_id: other_session_id,
        }),
        "a host-wide grant reaches both"
    );
}

#[test]
fn an_attach_naming_a_session_this_machine_does_not_run_reaches_nothing() {
    // The connection stands and a host-wide grant reaches every session: the
    // session selector alone refuses the attach.
    let running_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let session_registry = build_session_registry(&[(running_session_id, "S-quiet-lake")]);
    let locate_session = |session_selector: &SessionSelector| {
        locate_remote_session(
            runtime_directory.path(),
            &session_registry,
            &TokenScope::HostWide,
            session_selector,
        )
    };

    assert_eq!(
        locate_session(&SessionSelector::SessionName("S-loud-river".to_string())),
        None,
        "a name the list does not hold"
    );
    assert_eq!(
        locate_session(&SessionSelector::SessionName("S-quiet".to_string())),
        None,
        "a name that is only the start of one the list holds"
    );
    assert_eq!(
        locate_session(&SessionSelector::SessionId(SessionId::new())),
        None,
        "an id the list does not hold"
    );
    assert_eq!(
        locate_session(&SessionSelector::SessionId(running_session_id)),
        Some(LocatedSession {
            runtime_directory: runtime_directory.path().to_path_buf(),
            session_id: running_session_id,
        }),
        "and the session that is running is still reached"
    );
}

#[test]
fn a_session_another_local_user_started_is_neither_listed_nor_reached_from_a_remote_connection() {
    // The rebuild registers another local user's session with process id `0`.
    // A remote connection neither lists nor reaches a session with process id
    // `0`.
    let own_session_id = SessionId::new();
    let foreign_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut session_registry = build_session_registry(&[(own_session_id, "S-quiet-lake")]);
    session_registry.insert(
        foreign_session_id,
        SessionRecord {
            session_name: "S-loud-river".to_string(),
            socket_address: compute_socket_address(Path::new("/nowhere"), foreign_session_id),
            process_id: 0,
            has_exit_watcher: false,
            session_start: None,
        },
    );
    let locate_session = |session_selector: &SessionSelector| {
        locate_remote_session(
            runtime_directory.path(),
            &session_registry,
            &TokenScope::HostWide,
            session_selector,
        )
    };

    assert_eq!(
        list_remote_session_rows(&session_registry, &TokenScope::HostWide),
        vec![RemoteSessionRow {
            session_id: own_session_id,
            session_name: "S-quiet-lake".to_string(),
            started_by: None,
        }],
        "a host-wide grant is shown the session this router started and no other"
    );
    assert_eq!(
        list_remote_session_rows(&session_registry, &TokenScope::Session(foreign_session_id)),
        Vec::<RemoteSessionRow>::new(),
        "and a grant naming that session outright is shown nothing"
    );
    assert_eq!(
        locate_session(&SessionSelector::SessionId(foreign_session_id)),
        None,
        "an attach naming it by id reaches nothing"
    );
    assert_eq!(
        locate_session(&SessionSelector::SessionName("S-loud-river".to_string())),
        None,
        "and naming it reaches nothing either"
    );
    assert_eq!(
        locate_session(&SessionSelector::SessionId(own_session_id)),
        Some(LocatedSession {
            runtime_directory: runtime_directory.path().to_path_buf(),
            session_id: own_session_id,
        }),
        "while the session this router started is still reached"
    );
}

#[test]
fn the_report_that_one_connection_ended_drops_that_registration_and_no_other() {
    // The listener sends `RemoveConnection` when a remote connection closes.
    // The router removes that one registration and keeps the others with their
    // ids.
    let runtime_directory = build_test_runtime_directory();
    let mut remote_state = build_no_remote_state();
    let mut held_connection_streams = Vec::new();
    for remote_connection_id in 0..3u64 {
        let (caller_stream, served_stream) = build_loopback_connection_pair();
        held_connection_streams.push(caller_stream);
        remote_state
            .admitted_remote_connections
            .push(AdmittedRemoteConnection {
                token_hash: "g".repeat(64),
                tcp_stream: served_stream,
                remote_connection_id,
                granted_identity: "ada".to_string(),
                has_whole_machine_grant: true,
                grant_period: GrantPeriod {
                    issued_at: SystemTime::UNIX_EPOCH,
                    expires_at: None,
                },
                connection_role: RemoteConnectionRole::Admitted,
            });
    }

    serve_remote_admission(
        runtime_directory.path(),
        None,
        &mut RouterSessions::from_session_registry(SessionRegistry::new()),
        &mut remote_state,
        &build_unread_router_events_sender(),
        AdmissionAsk::RemoveConnection {
            remote_connection_id: 1,
        },
    );

    assert_eq!(
        remote_state
            .admitted_remote_connections
            .iter()
            .map(|admitted_connection| admitted_connection.remote_connection_id)
            .collect::<Vec<u64>>(),
        vec![0, 2]
    );
}

#[test]
fn a_caller_speaking_no_remote_protocol_version_this_build_has_is_told_both_ranges() {
    // The listener checks the version before it admits the secret: the
    // dispatcher answers only whether the secret reaches a grant. The refusal
    // names both version ranges and differs from `REMOTE_REFUSED`.
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let (certificate_file, certificate_fingerprint) =
        load_or_create_certificate(&data_directory).expect("this machine's certificate");

    let (router_events_sender, router_events_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for router_event in router_events_receiver {
            if let RouterEvent::Admission(AdmissionAsk::CheckSecret {
                response_sender, ..
            }) = router_event
            {
                let _ = response_sender.send(false);
            }
        }
    });
    let serving_listener = open_test_remote_listener(&certificate_file, &router_events_sender);
    let remote_listen_address = serving_listener.listen_address;

    let offered_remote_protocol_version = REMOTE_PROTOCOL_VERSION + 1;
    let hello_frame = RemoteClientFrame::Hello {
        minimum_remote_version: offered_remote_protocol_version,
        maximum_remote_version: offered_remote_protocol_version + 1,
        minimum_protocol_version: MIN_PROTOCOL_VERSION,
        maximum_protocol_version: PROTOCOL_VERSION,
        connection_token: ConnectionToken::generate(),
    };
    let remote_wire::OpenedRemoteConnection {
        frame_reader: _frame_reader,
        frame_writer: _frame_writer,
        opening_answer: remote_server_response,
        ..
    } = remote_wire::open_remote_connection(
        &[remote_listen_address.to_string()],
        &certificate_fingerprint,
        &hello_frame,
        DIAL_TIMEOUT_DURATION,
        None,
        None,
        || {},
    )
    .expect("the server answers the opening frame");

    let RemoteServerFrame::Refused {
        message,
        remote_protocol_version,
        server_remote_protocol_versions,
    } = remote_server_response
    else {
        panic!(
            "a remote protocol range with no overlap is refused, and got {remote_server_response:?}"
        );
    };
    assert_eq!(
        message,
        format!(
            "this server speaks remote protocol versions {MIN_REMOTE_PROTOCOL_VERSION} to \
             {REMOTE_PROTOCOL_VERSION} and your koshi speaks {offered_remote_protocol_version} to \
             {}. Install the same koshi version on both machines.",
            offered_remote_protocol_version + 1
        )
    );
    assert_eq!(
        server_remote_protocol_versions,
        Some((MIN_REMOTE_PROTOCOL_VERSION, REMOTE_PROTOCOL_VERSION))
    );
    assert_ne!(
        message, REMOTE_REFUSED,
        "a version refusal is not the sentence a wrong secret gets"
    );
    assert_eq!(
        remote_protocol_version, None,
        "a version refusal names no settled version"
    );
}

#[test]
fn a_caller_whose_remote_protocol_range_covers_this_build_settles_on_what_both_speak() {
    // The Welcome names the highest version both ends speak.
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let token_store_path = resolve_token_store_path(&data_directory);

    let connection_token = build_token_store_with_alice_grant(&token_store_path);
    let (certificate_file, certificate_fingerprint) =
        load_or_create_certificate(&data_directory).expect("this machine's certificate");

    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let serving_listener = open_test_remote_listener(&certificate_file, &router_events_sender);
    let remote_listen_address = serving_listener.listen_address;
    let held_runtime_directory = runtime_directory.path().to_path_buf();
    let held_token_store_path = token_store_path.clone();
    let held_data_directory = data_directory.clone();
    let loop_thread = std::thread::spawn(move || {
        let session_registry = build_session_registry(&[]);
        let mut remote_state = RemoteState {
            remote_port_state: RemotePortState::Open(serving_listener),
            address_watch_state: AddressWatchState::Unneeded,
            next_address_watch_number: 0,
            admission_limits: AdmissionLimits::new(),
            data_directory: Some(held_data_directory),
            ended_grant_token_hashes: Vec::new(),
            admitted_remote_connections: Vec::new(),
            forward_registry: ForwardConnectionRegistry::default(),
            forward_records: ForwardRecordRegistry::default(),
            next_remote_connection_id: 0,
            full_capacity_warning: WarningRateLimiter::new(),
            token_use_writer: None,
            invite_run_clock: InviteRunClock::from_router_start(Instant::now()),
            file_service_watch_registry:
                crate::file_service::watch::create_watch_registry_with_limit(0),
            file_service_write_context: crate::file_service::write::create_write_context(
                None,
                mpsc::channel().0,
            ),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            session_folder_service: crate::session_folder_service::SessionFolderService::default(),
        };
        run_dispatch_loop(
            &held_runtime_directory,
            None,
            &build_test_executable_watch(),
            Some(&held_token_store_path),
            &router_events_sender,
            &router_events_receiver,
            &RouterRequestGate::default(),
            TEST_REMOTE_DIAL_IDLE_EXIT_DURATION,
            TEST_LIVENESS_CHECK_INTERVAL_DURATION,
            &mut RouterSessions::from_session_registry(session_registry),
            &mut remote_state,
        )
    });

    // A caller that speaks this build's version and one above it.
    let hello_frame = RemoteClientFrame::Hello {
        minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
        maximum_remote_version: REMOTE_PROTOCOL_VERSION + 1,
        minimum_protocol_version: MIN_PROTOCOL_VERSION,
        maximum_protocol_version: PROTOCOL_VERSION,
        connection_token: connection_token.clone(),
    };
    let remote_wire::OpenedRemoteConnection {
        frame_reader: _frame_reader,
        frame_writer: _frame_writer,
        opening_answer: remote_server_response,
        ..
    } = remote_wire::open_remote_connection(
        &[remote_listen_address.to_string()],
        &certificate_fingerprint,
        &hello_frame,
        DIAL_TIMEOUT_DURATION,
        None,
        None,
        || {},
    )
    .expect("the server answers the opening frame");

    assert_eq!(
        remote_server_response,
        RemoteServerFrame::Welcome {
            remote_protocol_version: REMOTE_PROTOCOL_VERSION,
            access_term: None,
        },
        "the settled version is the highest both ends speak, not the caller's highest"
    );

    drop(loop_thread);
}

#[test]
fn a_checked_secret_finds_its_grant_and_leaves_the_store_as_it_was() {
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(&runtime_directory.path().join("data"));
    let connection_token = build_token_store_with_alice_grant(&token_store_path);
    let store_bytes_before = std::fs::read(&token_store_path).expect("the store reads");

    let granted_secret = find_secret_grant(
        Some(&token_store_path),
        &connection_token,
        SystemTime::now(),
    );
    let unknown_secret = find_secret_grant(
        Some(&token_store_path),
        &ConnectionToken::from_secret("unknownSecret"),
        SystemTime::now(),
    );
    let missing_store = find_secret_grant(None, &connection_token, SystemTime::now());

    assert_eq!(
        granted_secret.map(|admitted_grant| admitted_grant.granted_identity),
        Ok("alice".to_string())
    );
    assert_eq!(
        unknown_secret.map(|_| ()),
        Err(AdmissionRefusal::NotAdmitted)
    );
    assert_eq!(missing_store.map(|_| ()), Err(AdmissionRefusal::NotChecked));
    assert_eq!(
        std::fs::read(&token_store_path).expect("the store reads again"),
        store_bytes_before
    );
}

#[test]
fn an_admitted_secret_is_registered_with_its_scope_and_stamped_in_the_store() {
    // The admit registers the connection with its scope and the hash of its
    // secret. The token use writer stamps `last_used_at` on the token record
    // with the clock reading the admit took.
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(&runtime_directory.path().join("data"));
    let connection_token = build_token_store_with_alice_grant(&token_store_path);
    let mut remote_state = build_no_remote_state();
    remote_state.token_use_writer = TokenUseWriter::start(token_store_path.clone());
    let (caller_stream, _served_stream) = build_loopback_connection_pair();

    let admit_started_at = SystemTime::now();
    let connection_admission = admit_remote_token(
        Some(&token_store_path),
        &mut remote_state,
        &connection_token,
        caller_stream,
    );
    let admit_finished_at = SystemTime::now();

    assert_eq!(
        connection_admission,
        Ok(RemoteConnectionAdmission {
            scope: TokenScope::HostWide,
            granted_identity: "alice".to_string(),
            remote_connection_id: 0,
            access_term: None,
        })
    );
    assert_eq!(
        remote_state.next_remote_connection_id, 1,
        "the next connection takes the number 1"
    );
    assert_eq!(remote_state.admitted_remote_connections.len(), 1);
    assert_eq!(
        remote_state.admitted_remote_connections[0].remote_connection_id,
        0
    );
    assert_eq!(
        remote_state.admitted_remote_connections[0].token_hash,
        hash_connection_token(&connection_token),
        "the connection is registered against the hash of the secret that opened it"
    );
    remote_state
        .token_use_writer
        .take()
        .expect("the token use writer started")
        .finish();
    let written_token_store =
        TokenStore::load_token_store_from_path(&token_store_path).expect("the store reads back");
    assert_eq!(written_token_store.token_records.len(), 1);
    let last_used_at = written_token_store.token_records[0]
        .last_used_at
        .expect("the token use writer stamped the token record");
    assert!(
        last_used_at >= admit_started_at && last_used_at <= admit_finished_at,
        "the stamp is the clock reading the admit took"
    );
}

#[test]
fn an_admission_carries_the_grant_identity_as_label_text() {
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(&runtime_directory.path().join("data"));
    let mut token_store = TokenStore::new();
    let connection_token = add_test_grant(
        &mut token_store,
        "Bob\tSmith\u{1b}[2J\n",
        TokenScope::HostWide,
        SystemTime::now(),
        None,
    );
    token_store
        .write_token_store_to_path(&token_store_path)
        .expect("the token store is written");
    let mut remote_state = build_no_remote_state();
    let (caller_stream, _served_stream) = build_loopback_connection_pair();

    assert_eq!(
        admit_remote_token(
            Some(&token_store_path),
            &mut remote_state,
            &connection_token,
            caller_stream
        ),
        Ok(RemoteConnectionAdmission {
            scope: TokenScope::HostWide,
            granted_identity: "Bob Smith[2J".to_string(),
            remote_connection_id: 0,
            access_term: None,
        })
    );
}

#[test]
fn an_admission_carries_the_grant_expiry_into_the_remote_caller_of_its_attach() {
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(&runtime_directory.path().join("data"));
    let mut token_store = TokenStore::new();
    let grant_expires_at = SystemTime::now() + Duration::from_secs(60 * 60);
    let connection_token = add_test_grant(
        &mut token_store,
        "ada",
        TokenScope::HostWide,
        SystemTime::now(),
        Some(grant_expires_at),
    );
    token_store
        .write_token_store_to_path(&token_store_path)
        .expect("the token store is written");
    let mut remote_state = build_no_remote_state();
    let (caller_stream, _served_stream) = build_loopback_connection_pair();
    admit_remote_token(
        Some(&token_store_path),
        &mut remote_state,
        &connection_token,
        caller_stream,
    )
    .expect("the secret is admitted");

    let attach_opening = remote_state
        .open_remote_session(
            0,
            build_transfer_test_located_session(),
            RemoteLocatePurpose::Attach,
            Some(30_000),
        )
        .expect("connection 0 is registered");

    assert_eq!(
        attach_opening.remote_caller.grant_expires_at,
        Some(grant_expires_at)
    );
}

#[test]
fn an_admission_reads_the_store_and_does_not_write_it() {
    // With no token use writer, an admitted secret leaves the store file's
    // bytes as they were.
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(&runtime_directory.path().join("data"));
    let connection_token = build_token_store_with_alice_grant(&token_store_path);
    let token_store_bytes_before_admission = rewrite_token_store_with_spacing(&token_store_path);
    let mut remote_state = build_no_remote_state();
    let (caller_stream, _served_stream) = build_loopback_connection_pair();

    assert_eq!(
        admit_remote_token(
            Some(&token_store_path),
            &mut remote_state,
            &connection_token,
            caller_stream
        ),
        Ok(RemoteConnectionAdmission {
            scope: TokenScope::HostWide,
            granted_identity: "alice".to_string(),
            remote_connection_id: 0,
            access_term: None,
        })
    );

    assert_eq!(
        std::fs::read(&token_store_path).expect("the store file is still there"),
        token_store_bytes_before_admission,
        "the admission wrote nothing"
    );
}

#[test]
fn invites_and_revokes_that_run_at_the_same_time_keep_every_change() {
    // Eight revokes of grants made before and eight invites run at the same
    // time against one store. The store ends with every revoke and every
    // invite.
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(&runtime_directory.path().join("data"));
    for identity_index in 0..8 {
        let _ = grant_token_for_test(
            &token_store_path,
            &format!("revoked-{identity_index}"),
            TokenScope::HostWide,
        );
    }
    let mut token_request_kinds = Vec::new();
    for identity_index in 0..8 {
        token_request_kinds.push(build_invite_request(&format!("invited-{identity_index}")));
        token_request_kinds.push(RouterRequestKind::RevokeToken {
            identity: format!("revoked-{identity_index}"),
            scope: None,
        });
    }

    let request_threads: Vec<_> = token_request_kinds
        .into_iter()
        .map(|token_request_kind| {
            let request_thread_store_path = token_store_path.clone();
            std::thread::spawn(move || {
                answer_token_request(Some(&request_thread_store_path), token_request_kind)
            })
        })
        .collect();
    for request_thread in request_threads {
        match request_thread.join().expect("the request thread ends") {
            RouterResult::InviteCreated { .. } => {}
            RouterResult::Revoked(revoked_scopes) => {
                assert_eq!(revoked_scopes, vec![TokenScope::HostWide]);
            }
            unexpected_router_result => panic!("a request got {unexpected_router_result:?}"),
        }
    }

    let token_store =
        TokenStore::load_token_store_from_path(&token_store_path).expect("the store reads back");
    let mut invited_identities: Vec<&str> = token_store
        .invite_records
        .iter()
        .filter_map(|invite_record| invite_record.invited_identity.as_deref())
        .collect();
    invited_identities.sort_unstable();
    let mut revoked_identities: Vec<&str> = token_store
        .token_records
        .iter()
        .filter(|token_record| token_record.revoked_at.is_some())
        .map(|token_record| token_record.identity.as_str())
        .collect();
    revoked_identities.sort_unstable();
    let expected_invited_identities: Vec<String> = (0..8)
        .map(|identity_index| format!("invited-{identity_index}"))
        .collect();
    let expected_revoked_identities: Vec<String> = (0..8)
        .map(|identity_index| format!("revoked-{identity_index}"))
        .collect();
    assert_eq!(invited_identities, expected_invited_identities);
    assert_eq!(revoked_identities, expected_revoked_identities);
}

#[test]
fn an_invite_and_a_revoke_wait_while_another_koshi_holds_the_store_lock() {
    // While the lock beside the store is held, neither request changes the
    // store. Once the lock is let go, each request takes it and is answered.
    for (token_request_kind, request_label) in [
        (build_invite_request("ada"), "invite"),
        (
            RouterRequestKind::RevokeToken {
                identity: "alice".to_string(),
                scope: None,
            },
            "revoke",
        ),
    ] {
        let runtime_directory = build_test_runtime_directory();
        let token_store_path = resolve_token_store_path(&runtime_directory.path().join("data"));
        let _ = build_token_store_with_alice_grant(&token_store_path);
        let token_store_bytes_before_request = rewrite_token_store_with_spacing(&token_store_path);
        let held_store_lock_file = acquire_store_lock(
            &resolve_token_store_lock_path(&token_store_path),
            Duration::ZERO,
            "the test holds the lock",
        )
        .expect("the test takes the store lock");
        let request_thread_store_path = token_store_path.clone();
        let request_thread = std::thread::spawn(move || {
            answer_token_request(Some(&request_thread_store_path), token_request_kind)
        });
        std::thread::sleep(Duration::from_millis(200));

        assert_eq!(
            std::fs::read(&token_store_path).expect("the store file is still there"),
            token_store_bytes_before_request,
            "the {request_label} changed nothing while the lock was held"
        );
        drop(held_store_lock_file);
        let token_request_result = request_thread.join().expect("the request thread ends");
        match (request_label, token_request_result) {
            ("invite", RouterResult::InviteCreated { .. }) => {}
            ("revoke", RouterResult::Revoked(revoked_scopes)) => {
                assert_eq!(revoked_scopes, vec![TokenScope::HostWide]);
            }
            (_, unexpected_router_result) => {
                panic!("the {request_label} got {unexpected_router_result:?}")
            }
        }
    }
}

#[test]
fn a_secret_the_store_does_not_hold_admits_nothing_and_writes_nothing() {
    // An unknown secret registers no connection and writes nothing to the
    // store.
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(&runtime_directory.path().join("data"));
    let _ = build_token_store_with_alice_grant(&token_store_path);
    let token_store_bytes_before_unknown_secret =
        rewrite_token_store_with_spacing(&token_store_path);
    let mut remote_state = build_no_remote_state();
    let (caller_stream, _served_stream) = build_loopback_connection_pair();

    assert_eq!(
        admit_remote_token(
            Some(&token_store_path),
            &mut remote_state,
            &ConnectionToken::generate(),
            caller_stream
        ),
        Err(AdmissionRefusal::NotAdmitted),
        "a secret no token record holds reaches nothing"
    );

    assert_eq!(
        remote_state.admitted_remote_connections.len(),
        0,
        "nothing was registered for it"
    );
    assert_eq!(
        remote_state.next_remote_connection_id, 0,
        "and it took no number"
    );
    assert_eq!(
        std::fs::read(&token_store_path).expect("the store file is still there"),
        token_store_bytes_before_unknown_secret,
        "the refused secret wrote nothing"
    );
}

#[test]
fn an_expired_secret_admits_nothing_and_writes_nothing() {
    // A secret whose grant expired one second ago registers no connection and
    // writes nothing to the store.
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(&runtime_directory.path().join("data"));
    let current_time = SystemTime::now();
    let mut token_store = TokenStore::new();
    let connection_token = add_test_grant(
        &mut token_store,
        "alice",
        TokenScope::HostWide,
        current_time - Duration::from_secs(3600),
        Some(current_time - Duration::from_secs(1)),
    );
    token_store
        .write_token_store_to_path(&token_store_path)
        .expect("the token store is written");
    let token_store_bytes_before_expired_secret =
        rewrite_token_store_with_spacing(&token_store_path);
    let mut remote_state = build_no_remote_state();
    let (caller_stream, _served_stream) = build_loopback_connection_pair();

    assert_eq!(
        admit_remote_token(
            Some(&token_store_path),
            &mut remote_state,
            &connection_token,
            caller_stream
        ),
        Err(AdmissionRefusal::NotAdmitted),
        "a secret whose grant expired reaches nothing"
    );

    assert_eq!(
        remote_state.admitted_remote_connections.len(),
        0,
        "nothing was registered for it"
    );
    assert_eq!(
        remote_state.next_remote_connection_id, 0,
        "and it took no number"
    );
    assert_eq!(
        std::fs::read(&token_store_path).expect("the store file is still there"),
        token_store_bytes_before_expired_secret,
        "the refused secret wrote nothing"
    );
}

#[test]
fn a_machine_with_no_token_store_admits_no_remote_connection() {
    // A machine with no data directory has no token store: every remote
    // caller is refused.
    let mut remote_state = build_no_remote_state();
    let (caller_stream, _served_stream) = build_loopback_connection_pair();

    assert_eq!(
        admit_remote_token(
            None,
            &mut remote_state,
            &ConnectionToken::generate(),
            caller_stream,
        ),
        Err(AdmissionRefusal::NotChecked)
    );

    assert_eq!(
        remote_state.admitted_remote_connections.len(),
        0,
        "nothing was registered for it"
    );
    assert_eq!(
        remote_state.next_remote_connection_id, 0,
        "and it took no number"
    );
}

/// Register admitted connections in `remote_state`, each under a grant of its
/// own, until it holds `connection_count`. Hands back the caller ends.
fn fill_admitted_connections_under_other_grants(
    remote_state: &mut RemoteState,
    connection_count: usize,
) -> Vec<TcpStream> {
    let mut caller_streams = Vec::new();
    while remote_state.admitted_remote_connections.len() < connection_count {
        let (caller_stream, served_stream) = build_loopback_connection_pair();
        let remote_connection_id = remote_state.next_remote_connection_id;
        remote_state.next_remote_connection_id += 1;
        remote_state
            .admitted_remote_connections
            .push(AdmittedRemoteConnection {
                token_hash: format!("{remote_connection_id:064x}"),
                tcp_stream: served_stream,
                remote_connection_id,
                granted_identity: "bob".to_string(),
                has_whole_machine_grant: true,
                grant_period: GrantPeriod {
                    issued_at: SystemTime::UNIX_EPOCH,
                    expires_at: None,
                },
                connection_role: RemoteConnectionRole::Admitted,
            });
        caller_streams.push(caller_stream);
    }
    caller_streams
}

#[test]
fn a_full_list_of_admitted_connections_admits_nothing_more() {
    koshi_host::open_file_limit::raise_open_file_limit(None);
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let token_store_path = resolve_token_store_path(&data_directory);
    let connection_token = build_token_store_with_alice_grant(&token_store_path);
    let mut remote_state = build_no_remote_state();
    let _filler_caller_streams = fill_admitted_connections_under_other_grants(
        &mut remote_state,
        MAX_LIVE_REMOTE_CONNECTION_COUNT - 1,
    );

    let (caller_stream, _served_stream) = build_loopback_connection_pair();
    assert_eq!(
        admit_remote_token(
            Some(&token_store_path),
            &mut remote_state,
            &connection_token,
            caller_stream,
        ),
        Ok(RemoteConnectionAdmission {
            scope: TokenScope::HostWide,
            granted_identity: "alice".to_string(),
            remote_connection_id: (MAX_LIVE_REMOTE_CONNECTION_COUNT - 1) as u64,
            access_term: None,
        }),
        "the last place takes the next number"
    );

    let (caller_stream, _served_stream) = build_loopback_connection_pair();
    assert_eq!(
        admit_remote_token(
            Some(&token_store_path),
            &mut remote_state,
            &connection_token,
            caller_stream,
        ),
        Err(AdmissionRefusal::ConnectionLimitReached),
        "a good secret arriving at a full list is refused"
    );
    assert_eq!(
        remote_state.admitted_remote_connections.len(),
        MAX_LIVE_REMOTE_CONNECTION_COUNT,
        "and nothing was registered for it"
    );
    assert_eq!(
        remote_state.next_remote_connection_id, MAX_LIVE_REMOTE_CONNECTION_COUNT as u64,
        "and the refused connection took no number"
    );
}

#[test]
fn a_grant_holding_its_connection_limit_is_refused_and_another_grant_is_admitted() {
    koshi_host::open_file_limit::raise_open_file_limit(None);
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let token_store_path = resolve_token_store_path(&data_directory);
    let alice_token = build_token_store_with_alice_grant(&token_store_path);
    let bob_token = grant_token_for_test(&token_store_path, "bob", TokenScope::HostWide);
    let mut remote_state = build_no_remote_state();
    let mut held_served_streams = Vec::new();
    for admission_index in 0..MAX_LIVE_REMOTE_CONNECTION_COUNT_PER_GRANT {
        let (caller_stream, served_stream) = build_loopback_connection_pair();
        assert_eq!(
            admit_remote_token(
                Some(&token_store_path),
                &mut remote_state,
                &alice_token,
                caller_stream,
            )
            .map(|connection_admission| connection_admission.remote_connection_id),
            Ok(admission_index as u64)
        );
        held_served_streams.push(served_stream);
    }

    let (caller_stream, _served_stream) = build_loopback_connection_pair();
    assert_eq!(
        admit_remote_token(
            Some(&token_store_path),
            &mut remote_state,
            &alice_token,
            caller_stream,
        ),
        Err(AdmissionRefusal::GrantConnectionLimitReached)
    );
    assert_eq!(
        forward_admission_refusal(
            &mut remote_state,
            Some(&token_store_path),
            ForwardCredential::GrantSecret(alice_token.clone()),
        ),
        AdmissionRefusal::GrantConnectionLimitReached
    );
    assert_eq!(
        remote_state
            .admit_file_service_connection(
                false,
                Some(&token_store_path),
                alice_token,
                build_loopback_connection_pair().0,
            )
            .map(|file_service_admission| file_service_admission.remote_connection_id),
        Err(AdmissionRefusal::GrantConnectionLimitReached)
    );
    assert_eq!(
        remote_state.admitted_remote_connections.len(),
        MAX_LIVE_REMOTE_CONNECTION_COUNT_PER_GRANT
    );

    let (caller_stream, _served_stream) = build_loopback_connection_pair();
    assert_eq!(
        admit_remote_token(
            Some(&token_store_path),
            &mut remote_state,
            &bob_token,
            caller_stream,
        ),
        Ok(RemoteConnectionAdmission {
            scope: TokenScope::HostWide,
            granted_identity: "bob".to_string(),
            remote_connection_id: MAX_LIVE_REMOTE_CONNECTION_COUNT_PER_GRANT as u64,
            access_term: None,
        })
    );
}

#[test]
fn a_connection_that_ends_makes_room_for_the_next_one() {
    // A `RemoveConnection` question drops a registration and frees its place.
    koshi_host::open_file_limit::raise_open_file_limit(None);
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let token_store_path = resolve_token_store_path(&data_directory);
    let connection_token = build_token_store_with_alice_grant(&token_store_path);
    let mut remote_state = build_no_remote_state();
    let _filler_caller_streams = fill_admitted_connections_under_other_grants(
        &mut remote_state,
        MAX_LIVE_REMOTE_CONNECTION_COUNT,
    );
    let (caller_stream, _served_stream) = build_loopback_connection_pair();
    assert_eq!(
        admit_remote_token(
            Some(&token_store_path),
            &mut remote_state,
            &connection_token,
            caller_stream,
        ),
        Err(AdmissionRefusal::ConnectionLimitReached)
    );

    serve_remote_admission(
        runtime_directory.path(),
        Some(&token_store_path),
        &mut RouterSessions::from_session_registry(SessionRegistry::new()),
        &mut remote_state,
        &build_unread_router_events_sender(),
        AdmissionAsk::RemoveConnection {
            remote_connection_id: 0,
        },
    );
    assert_eq!(
        remote_state.admitted_remote_connections.len(),
        MAX_LIVE_REMOTE_CONNECTION_COUNT - 1
    );

    let (caller_stream, _served_stream) = build_loopback_connection_pair();
    assert_eq!(
        admit_remote_token(
            Some(&token_store_path),
            &mut remote_state,
            &connection_token,
            caller_stream,
        ),
        Ok(RemoteConnectionAdmission {
            scope: TokenScope::HostWide,
            granted_identity: "alice".to_string(),
            remote_connection_id: MAX_LIVE_REMOTE_CONNECTION_COUNT as u64,
            access_term: None,
        }),
        "the connection taking that place takes the next number, not the freed one"
    );
}

/// The remote state of a router whose `koshi.kdl` named `named_address` when it
/// started, which keeps its remote access files in `data_directory`, and whose
/// remote port is off.
pub(super) fn build_off_remote_state(
    named_address: Option<SocketAddr>,
    data_directory: &Path,
) -> RemoteState {
    let mut remote_state = build_no_remote_state();
    remote_state.remote_port_state = RemotePortState::Off { named_address };
    remote_state.data_directory = Some(data_directory.to_path_buf());
    remote_state
}

/// The fingerprint of the certificate the open listener of `remote_state`
/// presents, or `None` while none is open.
fn get_served_fingerprint(remote_state: &RemoteState) -> Option<String> {
    remote_state
        .remote_port_state
        .get_open_listener()
        .map(|serving_listener| serving_listener.identity.certificate_fingerprint.clone())
}

/// Write the remote access record in `data_directory`.
pub(super) fn write_remote_access_record(data_directory: &Path) {
    write_remote_access_record_if_absent(data_directory)
        .expect("the remote access record is written");
}

/// Assert that `remote_state` serves nowhere, or on `remote_port`, and that the
/// port answers.
pub(super) fn assert_serves(remote_state: &RemoteState, remote_port: Option<&RemotePort>) {
    assert_eq!(
        remote_state
            .remote_port_state
            .get_open_listener()
            .map(build_remote_port)
            .as_ref(),
        remote_port
    );
    if let Some(remote_port) = remote_port {
        let listen_address = remote_port.remote_listen_address;
        let dial_address = if listen_address.ip().is_unspecified() {
            SocketAddr::from((Ipv4Addr::LOCALHOST, listen_address.port()))
        } else {
            listen_address
        };
        TcpStream::connect(dial_address).expect("the open port answers");
    }
}

#[test]
fn opening_the_port_with_no_data_directory_is_refused() {
    // The certificate and the remote access record both live in the data
    // directory. A machine with no data directory is refused.
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let mut remote_state = build_no_remote_state();

    let open_result = open_remote_port(
        &mut remote_state,
        Some(SocketAddr::from(([127, 0, 0, 1], 7654))),
        &build_unread_executable_watch(),
        &router_events_sender,
    );

    assert_eq!(
        open_result,
        Err(
            "this machine has no data directory, so remote access cannot be switched on"
                .to_string()
        )
    );
    assert_serves(&remote_state, None);
}

#[test]
fn opening_the_port_where_it_is_open_keeps_the_listener_and_writes_a_missing_record() {
    // The listener presents a certificate that the data directory does not
    // hold: a new bind would make one there and answer with its fingerprint.
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let (certificate_file, certificate_fingerprint) =
        load_or_create_certificate(&runtime_directory.path().join("other"))
            .expect("the listener's certificate");
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let serving_listener = open_test_remote_listener(&certificate_file, &router_events_sender);
    let listen_address = serving_listener.listen_address;
    let mut remote_state = build_off_remote_state(None, &data_directory);
    remote_state.remote_port_state = RemotePortState::Open(serving_listener);

    for requested_address in [
        None,
        Some(listen_address),
        Some(SocketAddr::new(listen_address.ip(), 0)),
    ] {
        assert_eq!(
            open_remote_port(
                &mut remote_state,
                requested_address,
                &build_unread_executable_watch(),
                &router_events_sender,
            ),
            Ok((
                RemotePort {
                    remote_listen_address: listen_address,
                    certificate_fingerprint: certificate_fingerprint.clone(),
                },
                RemotePortChange::Kept
            )),
            "requested {requested_address:?}"
        );
    }

    assert!(
        !CertificateFile::resolve_certificate_file_path(&data_directory).exists(),
        "the certificate file was neither read nor made"
    );
    assert!(is_remote_access_enabled(&data_directory));
}

#[test]
fn opening_another_address_moves_the_listener_and_keeps_an_accepted_connection() {
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let mut remote_state = build_off_remote_state(None, &data_directory);
    let first_port = open_remote_port_on_a_free_port(&mut remote_state, &router_events_sender);
    let first_address = first_port.remote_listen_address;
    // A handshake that ends proves that the router accepted the connection.
    let accepted_tls_stream = tls::connect_first_tls_stream(
        &[first_address.to_string()],
        &first_port.certificate_fingerprint,
        DIAL_TIMEOUT_DURATION,
    )
    .expect("the first port serves");
    let mut accepted_stream = accepted_tls_stream
        .tls_reader
        .try_clone_socket()
        .expect("the socket is duplicated");

    let second_port = open_remote_port_on_a_free_port(&mut remote_state, &router_events_sender);

    assert_ne!(second_port.remote_listen_address, first_address);
    assert_eq!(
        second_port.certificate_fingerprint,
        first_port.certificate_fingerprint
    );
    assert_serves(&remote_state, Some(&second_port));
    bind_released_address(first_address);
    // A closed connection reads its end at once.
    accepted_stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("the read limit is set");
    let read_error = loop {
        // The first reads can hold what the server sent after its handshake.
        match std::io::Read::read(&mut accepted_stream, &mut [0u8; 1024]) {
            Ok(0) => panic!("the accepted connection was closed"),
            Ok(_) => {}
            Err(read_error) => break read_error,
        }
    };
    assert!(
        matches!(
            read_error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ),
        "the read ran into its limit, got {read_error:?}"
    );
}

#[test]
fn opening_an_overlapping_address_on_the_same_port_moves_the_listener() {
    // Linux refuses a second listener on one port while the first one's
    // address covers it, so the first one closes before the second opens.
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let mut remote_state = build_off_remote_state(None, &data_directory);
    let loopback_port = open_remote_port_on_a_free_port(&mut remote_state, &router_events_sender);
    let loopback_address = loopback_port.remote_listen_address;
    let every_address = SocketAddr::from((Ipv4Addr::UNSPECIFIED, loopback_address.port()));

    for requested_address in [every_address, loopback_address] {
        let expected_port = RemotePort {
            remote_listen_address: requested_address,
            certificate_fingerprint: loopback_port.certificate_fingerprint.clone(),
        };
        assert_eq!(
            open_remote_port(
                &mut remote_state,
                Some(requested_address),
                &build_unread_executable_watch(),
                &router_events_sender,
            ),
            Ok((expected_port.clone(), RemotePortChange::Opened))
        );
        assert_serves(&remote_state, Some(&expected_port));
    }
}

#[test]
fn a_move_reads_no_certificate_file() {
    // The certificate on disk is not readable by the time the port moves, to a
    // free port and to an address that overlaps on the same port.
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let mut remote_state = build_off_remote_state(None, &data_directory);
    let first_port = open_remote_port_on_a_free_port(&mut remote_state, &router_events_sender);
    std::fs::write(
        CertificateFile::resolve_certificate_file_path(&data_directory),
        b"unreadable certificate",
    )
    .expect("the certificate file is overwritten");

    let every_address = SocketAddr::from((
        Ipv4Addr::UNSPECIFIED,
        first_port.remote_listen_address.port(),
    ));
    let (moved_port, port_change) = open_remote_port(
        &mut remote_state,
        Some(every_address),
        &build_unread_executable_watch(),
        &router_events_sender,
    )
    .expect("the port moves");

    assert_eq!(
        moved_port,
        RemotePort {
            remote_listen_address: every_address,
            certificate_fingerprint: first_port.certificate_fingerprint,
        }
    );
    assert_eq!(port_change, RemotePortChange::Opened);
    assert_serves(&remote_state, Some(&moved_port));
}

#[test]
fn an_address_that_does_not_open_leaves_the_open_listener_where_it_was() {
    // `192.0.2.1` is a documentation address that no interface holds. The
    // third request names a port that another socket holds.
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let mut remote_state = build_off_remote_state(None, &data_directory);
    let open_port = open_remote_port_on_a_free_port(&mut remote_state, &router_events_sender);
    let listen_port = open_port.remote_listen_address.port();
    let occupied_listener = TcpListener::bind("127.0.0.1:0").expect("hold a loopback address");
    let occupied_address = occupied_listener
        .local_addr()
        .expect("read the held address");

    let absent_refusal =
        "192.0.2.1 is not an address of this machine now. Turn on the network that has it.";
    let occupied_error = TcpListener::bind(occupied_address).expect_err("the bind is refused");
    for (refused_address, expected_refusal) in [
        (
            SocketAddr::from((
                [192, 0, 2, 1],
                if listen_port == 7654 { 7655 } else { 7654 },
            )),
            absent_refusal.to_string(),
        ),
        (
            SocketAddr::from(([192, 0, 2, 1], listen_port)),
            absent_refusal.to_string(),
        ),
        (
            occupied_address,
            format!("the remote listener could not open {occupied_address}: {occupied_error}"),
        ),
    ] {
        assert_eq!(
            open_remote_port(
                &mut remote_state,
                Some(refused_address),
                &build_unread_executable_watch(),
                &router_events_sender,
            ),
            Err(expected_refusal)
        );
        assert_serves(&remote_state, Some(&open_port));
    }
}

#[test]
fn only_an_address_in_use_on_a_port_the_open_listener_covers_closes_it_first() {
    let in_use_error = || std::io::Error::from(std::io::ErrorKind::AddrInUse);
    for (requested_text, open_text, can_block) in [
        ("192.0.2.20:7654", "0.0.0.0:7654", true),
        ("0.0.0.0:7654", "192.0.2.20:7654", true),
        ("[::]:7654", "0.0.0.0:7654", true),
        ("0.0.0.0:7654", "[::]:7654", true),
        ("[::ffff:192.0.2.20]:7654", "192.0.2.20:7654", true),
        ("[fe80::1%3]:7654", "[fe80::1%2]:7654", true),
        ("192.0.2.21:7654", "192.0.2.20:7654", false),
        ("0.0.0.0:7655", "0.0.0.0:7654", false),
        ("192.0.2.20:7655", "0.0.0.0:7654", false),
    ] {
        let requested_address = requested_text.parse().expect("an address literal");
        let open_address = open_text.parse().expect("an address literal");
        assert_eq!(
            can_listener_block_bind(&in_use_error(), requested_address, open_address),
            can_block,
            "{requested_text} requested, {open_text} open"
        );
        assert!(!can_listener_block_bind(
            &std::io::Error::from(std::io::ErrorKind::AddrNotAvailable),
            requested_address,
            open_address
        ));
    }
}

#[test]
fn the_default_port_opens_or_a_free_port_does_while_another_socket_holds_it() {
    let runtime_directory = build_test_runtime_directory();
    let identity = load_remote_listener_identity(&runtime_directory.path().join("data"))
        .expect("this machine's certificate");
    let default_port_holder = TcpListener::bind("127.0.0.1:0").expect("hold a loopback address");
    let default_address = default_port_holder
        .local_addr()
        .expect("read the held address");

    let (bound_listener, port_change) =
        bind_default_remote_listener(default_address, identity.clone())
            .unwrap_or_else(|open_refusal| panic!("a free port opens, got {open_refusal}"));

    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let serving_listener = bound_listener.start_serving(
        router_events_sender,
        build_unread_executable_watch(),
        AdmissionLimits::new(),
    );
    assert_eq!(port_change, RemotePortChange::OpenedOnFreePort);
    assert_eq!(serving_listener.listen_address.ip(), default_address.ip());
    assert!(
        ![0, default_address.port()].contains(&serving_listener.listen_address.port()),
        "the listener names the port that was taken, got {}",
        serving_listener.listen_address
    );
    TcpStream::connect(serving_listener.listen_address).expect("the free port answers");
    let free_address = serving_listener.listen_address;
    drop(serving_listener);
    bind_released_address(free_address);
}

/// Write `config_text` as the `koshi.kdl` in `config_directory`, and hand back
/// its path.
pub(super) fn write_koshi_config(config_directory: &Path, config_text: &str) -> PathBuf {
    std::fs::create_dir_all(config_directory).expect("the config directory is made");
    let config_file_path = config_directory.join(APP_CONFIG_FILE_NAME);
    std::fs::write(&config_file_path, config_text).expect("the koshi.kdl is written");
    config_file_path
}

/// A router's state and its config directory, for the tests of one whole open
/// request.
struct OpenRequestScene {
    /// Holds every folder of the scene.
    _runtime_directory: tempfile::TempDir,
    /// The router's config directory. It exists once a file is written there.
    config_directory: PathBuf,
    /// The access to that directory the connection threads share.
    router_config_access: RouterConfigAccess,
    /// The router's `koshi.kdl`.
    config_file_path: PathBuf,
    remote_state: RemoteState,
    router_events_sender: Sender<RouterEvent>,
}

impl OpenRequestScene {
    /// A router with no port open and no `koshi.kdl`.
    fn with_no_port_open() -> OpenRequestScene {
        let runtime_directory = build_test_runtime_directory();
        let config_directory = runtime_directory.path().join("router-config");
        OpenRequestScene {
            config_file_path: config_directory.join(APP_CONFIG_FILE_NAME),
            router_config_access: RouterConfigAccess::from_config_directory(Some(
                &config_directory,
            )),
            config_directory,
            remote_state: build_off_remote_state(None, &runtime_directory.path().join("data")),
            router_events_sender: mpsc::channel().0,
            _runtime_directory: runtime_directory,
        }
    }

    /// Open the port on a free loopback address, with no `koshi.kdl`.
    fn open_port(&mut self) -> RemotePort {
        open_remote_port_on_a_free_port(&mut self.remote_state, &self.router_events_sender)
    }

    /// Serve one open request.
    fn serve(&mut self, is_default_port_approved: bool) -> RouterResult {
        self.router_config_access
            .serve_open_remote_port(|named_address| {
                Some(open_remote_port_from_config(
                    &mut self.remote_state,
                    self.router_config_access.config_directory.as_deref(),
                    named_address,
                    is_default_port_approved,
                    &build_unread_executable_watch(),
                    &self.router_events_sender,
                ))
            })
            .expect("the request is answered")
    }

    /// The answer for a kept or opened `remote_port`.
    fn build_open_result(
        &self,
        remote_port: &RemotePort,
        address_save: RemoteAddressSave,
    ) -> RouterResult {
        RouterResult::RemotePortOpen {
            remote_port: remote_port.clone(),
            has_default_port_failed: false,
            config_file: Some(Box::new(RouterConfigFile {
                config_file_path: self.config_file_path.clone(),
                address_save,
            })),
        }
    }

    /// The port that is open now.
    fn get_open_port(&self) -> RemotePort {
        build_remote_port(
            self.remote_state
                .remote_port_state
                .get_open_listener()
                .expect("a port is open"),
        )
    }
}

#[test]
fn an_open_request_with_no_line_and_no_port_asks_first_and_changes_nothing() {
    let mut scene = OpenRequestScene::with_no_port_open();

    assert_eq!(
        scene.serve(false),
        RouterResult::RemotePortQuestion {
            config_file_path: Some(scene.config_file_path.clone()),
        }
    );
    assert_serves(&scene.remote_state, None);
    assert!(!scene.config_file_path.exists());
}

#[test]
fn an_approved_open_request_opens_every_ipv4_address_and_saves_the_line() {
    let mut scene = OpenRequestScene::with_no_port_open();

    let open_result = scene.serve(true);

    let remote_port = scene.get_open_port();
    assert_eq!(
        remote_port.remote_listen_address.ip(),
        Ipv4Addr::UNSPECIFIED
    );
    // Another program can hold port 7654 while the test runs.
    assert_eq!(
        open_result,
        RouterResult::RemotePortOpen {
            remote_port: remote_port.clone(),
            has_default_port_failed: remote_port.remote_listen_address.port()
                != DEFAULT_REMOTE_LISTEN_PORT,
            config_file: Some(Box::new(RouterConfigFile {
                config_file_path: scene.config_file_path.clone(),
                address_save: RemoteAddressSave::Saved,
            })),
        }
    );
    assert_eq!(
        load_remote_listen_setting(&scene.config_file_path),
        RemoteListenSetting::Address(remote_port.remote_listen_address)
    );

    assert_eq!(
        scene.serve(true),
        scene.build_open_result(
            &remote_port,
            RemoteAddressSave::Unneeded(RemoteListenSetting::Address(
                remote_port.remote_listen_address
            ))
        ),
        "a second command gets the port of the first"
    );
}

#[test]
fn an_approval_opens_the_address_a_line_names_by_then() {
    // The line was added while the question waited for its answer.
    let mut scene = OpenRequestScene::with_no_port_open();
    let config_text = "version 2\nremote-listen \" 127.0.0.1:0 \"\n";
    write_koshi_config(&scene.config_directory, config_text);

    let open_result = scene.serve(true);

    let remote_port = scene.get_open_port();
    assert_eq!(remote_port.remote_listen_address.ip(), Ipv4Addr::LOCALHOST);
    assert_ne!(remote_port.remote_listen_address.port(), 0);
    assert_eq!(
        open_result,
        scene.build_open_result(
            &remote_port,
            RemoteAddressSave::Unneeded(RemoteListenSetting::Address(SocketAddr::from((
                [127, 0, 0, 1],
                0
            ))))
        )
    );
    assert_eq!(
        std::fs::read_to_string(&scene.config_file_path).expect("the koshi.kdl reads"),
        config_text
    );
}

#[test]
fn a_line_that_was_deleted_keeps_the_port_and_stays_deleted() {
    let mut scene = OpenRequestScene::with_no_port_open();
    let remote_port = scene.open_port();
    write_koshi_config(&scene.config_directory, "version 2\n");

    for is_default_port_approved in [false, true] {
        assert_eq!(
            scene.serve(is_default_port_approved),
            scene.build_open_result(
                &remote_port,
                RemoteAddressSave::Unneeded(RemoteListenSetting::Unset)
            )
        );
    }
    assert_eq!(
        std::fs::read_to_string(&scene.config_file_path).expect("the koshi.kdl reads"),
        "version 2\n"
    );
}

#[test]
fn a_setting_that_is_not_valid_opens_nothing_and_moves_nothing() {
    for (config_text, expected_error_start) in [
        ("version 2\npane {\n", "it is not valid: "),
        (
            "version 2\nremote-listen \"desk:7654\"\n",
            "Its `remote-listen` line is not valid: ",
        ),
    ] {
        let mut scene = OpenRequestScene::with_no_port_open();
        write_koshi_config(&scene.config_directory, config_text);
        let remote_listen_setting = load_remote_listen_setting(&scene.config_file_path);
        let RemoteListenSetting::Invalid { config_error } = &remote_listen_setting else {
            panic!("the setting is not valid, got {remote_listen_setting:?}");
        };
        assert!(
            config_error.starts_with(expected_error_start),
            "{config_error}"
        );

        let open_refusal = format!(
            "{} gives no remote listen address that can be used: {config_error}",
            scene.config_file_path.display()
        );

        assert_eq!(
            scene.serve(true),
            RouterResult::RemotePortRefused {
                open_refusal: open_refusal.clone().into(),
                is_remote_access_enabled: false,
                remote_port: None,
                config_file_path: Some(scene.config_file_path.clone()),
            }
        );
        assert_serves(&scene.remote_state, None);

        let remote_port = scene.open_port();
        assert_eq!(
            scene.serve(true),
            RouterResult::RemotePortRefused {
                open_refusal: open_refusal.into(),
                is_remote_access_enabled: true,
                remote_port: Some(remote_port.clone()),
                config_file_path: Some(scene.config_file_path.clone()),
            }
        );
        assert_serves(&scene.remote_state, Some(&remote_port));
        assert_eq!(
            std::fs::read_to_string(&scene.config_file_path).expect("the koshi.kdl reads"),
            config_text
        );
    }
}

#[test]
fn a_line_that_cannot_be_written_leaves_the_port_open_and_says_why() {
    // A folder stands where the config lock file goes.
    let mut scene = OpenRequestScene::with_no_port_open();
    std::fs::create_dir_all(scene.config_directory.join(".migration.lock"))
        .expect("the folder in the lock file's place is made");

    let open_result = scene.serve(true);

    let remote_port = scene.get_open_port();
    let RouterResult::RemotePortOpen {
        config_file: Some(config_file),
        ..
    } = &open_result
    else {
        panic!("the port opens, got {open_result:?}");
    };
    let RemoteAddressSave::Failed { save_error } = &config_file.address_save else {
        panic!("the save fails, got {open_result:?}");
    };
    assert!(
        save_error.contains(".migration.lock"),
        "the reason names the lock file, got {save_error}"
    );
    assert_eq!(config_file.config_file_path, scene.config_file_path);
    assert!(!scene.config_file_path.exists());
    assert_serves(&scene.remote_state, Some(&remote_port));
}

#[test]
fn a_line_that_is_there_needs_no_write_in_a_folder_that_takes_none() {
    // A folder stands where the config lock file goes.
    let mut scene = OpenRequestScene::with_no_port_open();
    std::fs::create_dir_all(scene.config_directory.join(".migration.lock"))
        .expect("the folder in the lock file's place is made");
    write_koshi_config(
        &scene.config_directory,
        "version 2\nremote-listen \"127.0.0.1:0\"\n",
    );

    let open_result = scene.serve(false);

    let remote_port = scene.get_open_port();
    assert_eq!(
        open_result,
        scene.build_open_result(
            &remote_port,
            RemoteAddressSave::Unneeded(RemoteListenSetting::Address(SocketAddr::from((
                Ipv4Addr::LOCALHOST,
                0
            ))))
        )
    );
}

#[test]
fn a_named_address_that_does_not_open_names_the_port_that_is_still_open() {
    let mut scene = OpenRequestScene::with_no_port_open();
    let remote_port = scene.open_port();
    let occupied_listener = TcpListener::bind("127.0.0.1:0").expect("hold a loopback address");
    let occupied_address = occupied_listener
        .local_addr()
        .expect("read the held address");
    let bind_error = TcpListener::bind(occupied_address).expect_err("the address is held");
    write_koshi_config(
        &scene.config_directory,
        &format!("version 2\nremote-listen \"{occupied_address}\"\n"),
    );

    assert_eq!(
        scene.serve(false),
        RouterResult::RemotePortRefused {
            open_refusal: format!(
                "the remote listener could not open {occupied_address}: {bind_error}"
            )
            .into(),
            is_remote_access_enabled: true,
            remote_port: Some(remote_port.clone()),
            config_file_path: Some(scene.config_file_path.clone()),
        }
    );
    assert_serves(&scene.remote_state, Some(&remote_port));
}

#[test]
fn a_router_with_no_config_directory_asks_first_and_saves_nothing() {
    let mut scene = OpenRequestScene::with_no_port_open();
    scene.router_config_access = RouterConfigAccess::from_config_directory(None);

    assert_eq!(
        scene.serve(false),
        RouterResult::RemotePortQuestion {
            config_file_path: None,
        }
    );
    assert_serves(&scene.remote_state, None);

    let open_result = scene.serve(true);

    let remote_port = scene.get_open_port();
    assert_eq!(
        open_result,
        RouterResult::RemotePortOpen {
            has_default_port_failed: remote_port.remote_listen_address.port()
                != DEFAULT_REMOTE_LISTEN_PORT,
            remote_port,
            config_file: None,
        }
    );
    assert!(!scene.config_file_path.exists());
}

/// A `remote-listen` line that names `listen_address_text`.
fn build_address_setting(listen_address_text: &str) -> RemoteListenSetting {
    RemoteListenSetting::Address(
        listen_address_text
            .parse()
            .expect("the text is an IP address and a port"),
    )
}

#[test]
fn a_named_address_opens_and_moves_the_port_with_no_question() {
    let mut scene = OpenRequestScene::with_no_port_open();
    for (config_text, router_setting, expected_ip_address) in [
        (
            "version 2\nremote-listen \"127.0.0.1:0\"\n",
            build_address_setting("127.0.0.1:0"),
            Ipv4Addr::LOCALHOST,
        ),
        (
            "version 2\nremote-listen \"0.0.0.0:0\"\n",
            build_address_setting("0.0.0.0:0"),
            Ipv4Addr::UNSPECIFIED,
        ),
    ] {
        write_koshi_config(&scene.config_directory, config_text);

        let open_result = scene.serve(false);

        let remote_port = scene.get_open_port();
        assert_eq!(remote_port.remote_listen_address.ip(), expected_ip_address);
        assert_eq!(
            open_result,
            scene.build_open_result(&remote_port, RemoteAddressSave::Unneeded(router_setting))
        );
        assert_eq!(
            std::fs::read_to_string(&scene.config_file_path).expect("the koshi.kdl reads"),
            config_text
        );
    }
}

#[test]
fn a_second_open_request_waits_for_the_first_and_reads_the_line_it_saved() {
    let mut scene = OpenRequestScene::with_no_port_open();
    let remote_port = scene.open_port();
    let router_config_access = &scene.router_config_access;
    let build_answer = |port_change| {
        let write_context =
            crate::file_service::write::create_write_context(None, mpsc::channel().0);
        Some(Ok(OpenedRemotePort {
            remote_port: remote_port.clone(),
            port_change,
            _restart_hold: write_context
                .commit_gate
                .start_commit(&[])
                .expect("an open gate gives a permit"),
        }))
    };
    let build_answer = &build_answer;
    let (second_address_sender, second_address_receiver) = mpsc::channel();

    let (first_result, second_result) = std::thread::scope(|scope| {
        let mut second_request = None;
        let first_result = router_config_access.serve_open_remote_port(|named_address| {
            assert_eq!(named_address, Ok(None));
            second_request = Some(scope.spawn(move || {
                router_config_access.serve_open_remote_port(|named_address| {
                    second_address_sender
                        .send(named_address)
                        .expect("the test reads the address");
                    build_answer(RemotePortChange::Kept)
                })
            }));
            assert_eq!(
                second_address_receiver.recv_timeout(Duration::from_millis(200)),
                Err(RecvTimeoutError::Timeout),
                "the second request waits"
            );
            build_answer(RemotePortChange::Opened)
        });
        let second_request = second_request.expect("the second request started");
        (
            first_result,
            second_request.join().expect("the second request ends"),
        )
    });

    assert_eq!(
        first_result,
        Some(scene.build_open_result(&remote_port, RemoteAddressSave::Saved))
    );
    assert_eq!(
        second_address_receiver.try_recv(),
        Ok(Ok(Some(remote_port.remote_listen_address)))
    );
    assert_eq!(
        second_result,
        Some(scene.build_open_result(
            &remote_port,
            RemoteAddressSave::Unneeded(RemoteListenSetting::Address(
                remote_port.remote_listen_address
            ))
        ))
    );
}

#[test]
fn a_line_deleted_while_the_request_waits_names_no_address() {
    let scene = OpenRequestScene::with_no_port_open();
    write_koshi_config(
        &scene.config_directory,
        "version 2\nremote-listen \"127.0.0.1:7654\"\n",
    );
    let router_config_access = &scene.router_config_access;
    let (named_address_sender, named_address_receiver) = mpsc::channel();

    let open_result = std::thread::scope(|scope| {
        let remote_port_open_turn = router_config_access
            .remote_port_open_turn
            .lock()
            .expect("no request is served");
        let open_request = scope.spawn(move || {
            router_config_access.serve_open_remote_port(|named_address| {
                named_address_sender
                    .send(named_address)
                    .expect("the test reads the address");
                None
            })
        });
        std::thread::sleep(Duration::from_millis(100));
        write_koshi_config(&scene.config_directory, "version 2\n");
        drop(remote_port_open_turn);
        open_request.join().expect("the request ends")
    });

    assert_eq!(open_result, None);
    assert_eq!(named_address_receiver.try_recv(), Ok(Ok(None)));
}

#[test]
fn an_open_request_while_a_restart_is_due_opens_nothing() {
    let mut scene = OpenRequestScene::with_no_port_open();
    scene
        .remote_state
        .file_service_write_context
        .commit_gate
        .close_to_new_commits();

    assert_eq!(
        scene.serve(true),
        build_refused_result(ROUTER_RESTARTING_MESSAGE.to_string())
    );
    assert_serves(&scene.remote_state, None);
    assert!(!scene.config_file_path.exists());
}

#[test]
fn a_save_that_waits_for_the_config_lock_holds_up_a_restart_and_no_other_request() {
    let runtime_directory = build_test_runtime_directory();
    let config_directory = runtime_directory.path().join("router-config");
    let config_file_path = write_koshi_config(&config_directory, "version 2\n");
    let config_lock_file =
        File::create(config_directory.join(".migration.lock")).expect("the lock file is made");
    FileExt::lock(&config_lock_file).expect("the lock is free");

    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let mut remote_state = build_off_remote_state(None, &runtime_directory.path().join("data"));
    // The end of the last commit wakes the loop.
    remote_state.file_service_write_context =
        crate::file_service::write::create_write_context(None, router_events_sender.clone());
    let router_request_gate = Arc::new(RouterRequestGate::default());
    let loop_request_gate = Arc::clone(&router_request_gate);
    let loop_events_sender = router_events_sender.clone();
    let loop_runtime_directory = runtime_directory.path().to_path_buf();
    let loop_config_directory = config_directory.clone();
    let loop_thread = std::thread::spawn(move || {
        run_dispatch_loop(
            &loop_runtime_directory,
            Some(&loop_config_directory),
            &build_unread_executable_watch(),
            None,
            &loop_events_sender,
            &router_events_receiver,
            &loop_request_gate,
            TEST_IDLE_EXIT_DURATION,
            TEST_LIVENESS_CHECK_INTERVAL_DURATION,
            &mut RouterSessions::from_session_registry(SessionRegistry::new()),
            &mut remote_state,
        )
    });

    let open_connection = router_request_gate
        .admit_connection()
        .expect("an open gate admits the connection");
    let open_events_sender = router_events_sender.clone();
    let open_thread = std::thread::spawn(move || {
        answer_connection_request(
            &open_events_sender,
            &open_connection,
            &RouterConfigAccess::from_config_directory(Some(&config_directory)),
            RouterRequestKind::OpenConfiguredRemotePort {
                is_default_port_approved: true,
            },
        )
    });

    // The status is answered while the save waits for the lock.
    let status_connection = router_request_gate
        .admit_connection()
        .expect("an open gate admits the connection");
    let status_deadline = Instant::now() + PROMPT_ANSWER_DURATION;
    let open_address = loop {
        let status_result = status_connection.ask_dispatcher(
            &router_events_sender,
            RouterRequestKind::RemoteStatus,
            None,
        );
        if let Some(RouterResult::RemoteStatus(remote_access_status)) = &status_result {
            if let RemoteAccessStatus {
                is_listening: true,
                closed_reason: None,
                address_watch_error: None,
                remote_listen_address: Some(open_address),
                ..
            } = **remote_access_status
            {
                break open_address;
            }
        }
        assert!(Instant::now() < status_deadline, "{status_result:?}");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(!open_thread.is_finished());

    // A due restart waits for the save.
    router_events_sender
        .send(RouterEvent::RestartDue)
        .expect("the loop runs");
    std::thread::sleep(TEST_IDLE_EXIT_DURATION * 5);
    assert!(!loop_thread.is_finished());

    drop(config_lock_file);
    let open_result = open_thread.join().expect("the open request ends");
    let Some(RouterResult::RemotePortOpen {
        remote_port,
        config_file: Some(router_config_file),
        ..
    }) = open_result
    else {
        panic!("the port opens, got {open_result:?}");
    };
    assert_eq!(remote_port.remote_listen_address, open_address);
    assert_eq!(router_config_file.address_save, RemoteAddressSave::Saved);
    assert_eq!(
        load_remote_listen_setting(&config_file_path),
        RemoteListenSetting::Address(open_address)
    );
    assert_eq!(join_dispatch_loop_thread(loop_thread), RouterExit::Restart);
}

#[test]
fn a_search_for_a_tailscale_device_holds_up_a_restart_until_it_is_answered() {
    let runtime_directory = build_test_runtime_directory();
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let mut remote_state = build_no_remote_state();
    // The end of the last commit wakes the loop.
    remote_state.file_service_write_context =
        crate::file_service::write::create_write_context(None, router_events_sender.clone());
    let router_request_gate = Arc::new(RouterRequestGate::default());
    let admitted_connection = router_request_gate
        .admit_connection()
        .expect("an open gate admits the connection");
    let loop_events_sender = router_events_sender.clone();
    let loop_thread = std::thread::spawn(move || {
        run_dispatch_loop(
            runtime_directory.path(),
            None,
            &build_unread_executable_watch(),
            None,
            &loop_events_sender,
            &router_events_receiver,
            &router_request_gate,
            TEST_IDLE_EXIT_DURATION,
            TEST_LIVENESS_CHECK_INTERVAL_DURATION,
            &mut RouterSessions::from_session_registry(SessionRegistry::new()),
            &mut remote_state,
        )
    });

    let search_result = serve_find_tailscale_device(
        &router_events_sender,
        &admitted_connection,
        "laptop",
        || {
            router_events_sender
                .send(RouterEvent::RestartDue)
                .expect("the loop runs");
            std::thread::sleep(TEST_IDLE_EXIT_DURATION * 5);
            assert!(!loop_thread.is_finished(), "the restart waits");
            // A second search meets the due restart, and does not ask Tailscale.
            assert_eq!(
                serve_find_tailscale_device(
                    &router_events_sender,
                    &admitted_connection,
                    "laptop",
                    || panic!("a due restart asks no Tailscale"),
                ),
                Some(build_refused_result(ROUTER_RESTARTING_MESSAGE.to_string()))
            );
            Err(TailscaleStatusError::NotInstalled)
        },
    );

    assert_eq!(
        search_result,
        Some(build_refused_result(format!(
            "{}. To let the device in with a code instead, run `koshi invite`",
            TailscaleStatusError::NotInstalled
        )))
    );
    assert_eq!(join_dispatch_loop_thread(loop_thread), RouterExit::Restart);
}

#[test]
fn a_search_for_a_tailscale_device_meets_the_request_gate_before_tailscale() {
    let router_request_gate = Arc::new(RouterRequestGate::default());
    let admitted_connection = router_request_gate
        .admit_connection()
        .expect("an open gate admits the connection");
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let search_for_device = || {
        serve_find_tailscale_device(
            &router_events_sender,
            &admitted_connection,
            "laptop",
            || panic!("a refused search asks no Tailscale"),
        )
    };

    router_request_gate.start_refusing_requests();
    assert_eq!(
        search_for_device(),
        Some(build_refused_result(ROUTER_RESTARTING_MESSAGE.to_string()))
    );
    router_request_gate.close_once_connections_end(Instant::now());
    assert_eq!(search_for_device(), None);
    assert!(router_events_receiver.try_recv().is_err());
}

#[test]
fn only_an_attach_lookup_carries_the_shared_directory_koshi_kdl_names() {
    let runtime_directory = build_test_runtime_directory();
    let config_directory = runtime_directory.path().join("router-config");
    write_koshi_config(
        &config_directory,
        "version 2\nallow-other-users #true\nshared-sessions-dir \"/srv/koshi\"\n",
    );
    let router_config_access = RouterConfigAccess::from_config_directory(Some(&config_directory));
    let admitted_connection = Arc::new(RouterRequestGate::default())
        .admit_connection()
        .expect("an open gate admits the connection");
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let answering_thread = std::thread::spawn(move || {
        let mut carried_directories = Vec::new();
        for router_event in router_events_receiver {
            let RouterEvent::Request {
                shared_sessions_base_directory,
                response_sender,
                ..
            } = router_event
            else {
                panic!("the connection sends requests only");
            };
            carried_directories.push(shared_sessions_base_directory);
            let _ = response_sender.send(RouterResult::Restarting);
        }
        carried_directories
    });

    for request_kind in [
        RouterRequestKind::AttachLookup {
            session_selector: SessionSelector::SessionName("S-quiet-lake".to_string()),
        },
        RouterRequestKind::RemoteStatus,
    ] {
        answer_connection_request(
            &router_events_sender,
            &admitted_connection,
            &router_config_access,
            request_kind,
        )
        .expect("the request is answered");
    }
    drop(router_events_sender);

    let expected_directory = cfg!(unix).then(|| PathBuf::from("/srv/koshi"));
    assert_eq!(
        answering_thread.join().expect("the answering thread ends"),
        vec![expected_directory, None]
    );
}

#[test]
fn the_loop_does_not_end_idle_while_a_remote_port_is_open() {
    let runtime_directory = build_test_runtime_directory();
    let held_runtime_directory = runtime_directory.path().to_path_buf();
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let mut remote_state = build_off_remote_state(None, &runtime_directory.path().join("data"));
    open_remote_port_on_a_free_port(&mut remote_state, &router_events_sender);
    let loop_events_sender = router_events_sender.clone();
    let loop_thread = std::thread::spawn(move || {
        run_dispatch_loop(
            &held_runtime_directory,
            None,
            &build_test_executable_watch(),
            None,
            &loop_events_sender,
            &router_events_receiver,
            &RouterRequestGate::default(),
            TEST_IDLE_EXIT_DURATION,
            TEST_LIVENESS_CHECK_INTERVAL_DURATION,
            &mut RouterSessions::from_session_registry(SessionRegistry::new()),
            &mut remote_state,
        )
    });

    let assert_answers_status = || {
        let (response_sender, response_receiver) = mpsc::channel();
        router_events_sender
            .send(RouterEvent::Request {
                request_kind: RouterRequestKind::RemoteStatus,
                shared_sessions_base_directory: None,
                response_sender,
            })
            .expect("the loop runs");
        let status_result = response_receiver
            .recv_timeout(Duration::from_secs(20))
            .expect("the loop answers");
        assert!(
            matches!(
                &status_result,
                RouterResult::RemoteStatus(remote_access_status) if remote_access_status.is_listening
            ),
            "{status_result:?}"
        );
    };
    // The first answer comes from the running loop. Many idle windows pass
    // from then on, and the loop still answers.
    assert_answers_status();
    std::thread::sleep(TEST_IDLE_EXIT_DURATION * 5);
    assert_answers_status();
    router_events_sender
        .send(RouterEvent::RestartDue)
        .expect("the loop runs");
    assert_eq!(
        loop_thread.join().expect("the loop ends"),
        RouterExit::Restart
    );
}

#[test]
fn the_start_up_open_with_no_listen_address_takes_no_port() {
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let mut remote_state = build_no_remote_state();

    start_remote_port(
        &mut remote_state,
        &build_unread_executable_watch(),
        &router_events_sender,
    );

    assert_serves(&remote_state, None);
}

#[test]
fn the_start_up_open_takes_no_port_until_the_operator_has_said_yes() {
    // An address alone opens nothing: the start opens the port only when the
    // remote access record sits in the data directory.
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let mut remote_state =
        build_off_remote_state(Some(find_unassigned_loopback_address()), &data_directory);

    start_remote_port(
        &mut remote_state,
        &build_unread_executable_watch(),
        &router_events_sender,
    );

    assert_serves(&remote_state, None);
    assert!(
        !CertificateFile::resolve_certificate_file_path(&data_directory).exists(),
        "the open stopped before it made this machine's certificate"
    );
}

#[test]
fn the_start_up_open_on_an_absent_address_waits_for_it() {
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    write_remote_access_record(&data_directory);
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let absent_address = SocketAddr::from(([192, 0, 2, 1], 7654));
    let mut remote_state = build_off_remote_state(Some(absent_address), &data_directory);

    start_remote_port(
        &mut remote_state,
        &build_unread_executable_watch(),
        &router_events_sender,
    );

    assert_eq!(
        build_remote_status_result(&remote_state, None),
        RouterResult::RemoteStatus(Box::new(RemoteAccessStatus {
            remote_listen_address: Some(absent_address),
            config_file_path: None,
            is_remote_access_enabled: true,
            is_listening: false,
            closed_reason: Some(RemotePortClosedReason::AddressAbsent),
            address_watch_error: None,
            certificate_fingerprint: None,
            remote_connection_count: 0,
            waiting_edit_counts: Some(Vec::new()),
        }))
    );
    assert!(remote_state.should_remote_port_keep_router_running());
    assert!(
        !CertificateFile::resolve_certificate_file_path(&data_directory).exists(),
        "an absent address makes no certificate"
    );
}

#[test]
fn the_start_up_open_takes_the_port_again_once_the_answer_is_written_down() {
    // The remote access record beside the certificate opens the port on every
    // start after the one that wrote it, with nobody asked again.
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    write_remote_access_record(&data_directory);
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let mut remote_state = build_off_remote_state(None, &data_directory);

    for _ in 0..MAX_ADDRESS_ATTEMPT_COUNT {
        remote_state.remote_port_state = RemotePortState::Off {
            named_address: Some(find_unassigned_loopback_address()),
        };
        start_remote_port(
            &mut remote_state,
            &build_unread_executable_watch(),
            &router_events_sender,
        );
        if remote_state.remote_port_state.get_open_listener().is_some() {
            break;
        }
    }

    let (_certificate_file, disk_certificate_fingerprint) =
        load_or_create_certificate(&data_directory).expect("this machine's certificate");
    assert_eq!(
        get_served_fingerprint(&remote_state),
        Some(disk_certificate_fingerprint),
        "the listener serves the certificate this machine holds; `None` means no loopback port \
         opened in {MAX_ADDRESS_ATTEMPT_COUNT} tries"
    );
    let open_address = remote_state
        .remote_port_state
        .get_listen_address()
        .expect("the address it took");
    assert_eq!(
        TcpListener::bind(open_address)
            .expect_err("the router is holding the address")
            .kind(),
        std::io::ErrorKind::AddrInUse
    );
}

#[test]
fn an_address_that_cannot_be_taken_writes_no_record_of_the_answer() {
    // `open_remote_port` binds the port before it writes the remote access
    // record. An address another socket holds is refused, and no remote access
    // record is written.
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let occupied_listener = TcpListener::bind("127.0.0.1:0").expect("hold a loopback address");
    let occupied_socket_address = occupied_listener
        .local_addr()
        .expect("read the held address");
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let mut remote_state = build_off_remote_state(None, &data_directory);
    let bind_error =
        TcpListener::bind(occupied_socket_address).expect_err("the address is already held");

    let open_result = open_remote_port(
        &mut remote_state,
        Some(occupied_socket_address),
        &build_unread_executable_watch(),
        &router_events_sender,
    );

    assert_eq!(
        open_result,
        Err(format!(
            "the remote listener could not open {occupied_socket_address}: {bind_error}"
        ))
    );
    assert_serves(&remote_state, None);
    assert!(
        !RemoteAccessRecord::resolve_remote_access_record_path(&data_directory).exists(),
        "the remote access record was never written"
    );
    drop(occupied_listener);
}

#[test]
fn a_certificate_that_cannot_be_read_refuses_the_open_and_names_the_address() {
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let certificate_path = CertificateFile::resolve_certificate_file_path(&data_directory);
    std::fs::create_dir_all(certificate_path.parent().expect("certificate parent"))
        .expect("create remote directory");
    std::fs::write(&certificate_path, b"unreadable certificate")
        .expect("write unreadable certificate");
    let certificate_error =
        load_or_create_certificate(&data_directory).expect_err("the certificate cannot be read");
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let mut remote_state = build_off_remote_state(None, &data_directory);

    for (requested_address, refused_address) in [
        (Some(SocketAddr::from(([127, 0, 0, 1], 0))), "127.0.0.1:0"),
        (None, "0.0.0.0:7654"),
    ] {
        let open_result = open_remote_port(
            &mut remote_state,
            requested_address,
            &build_unread_executable_watch(),
            &router_events_sender,
        );

        assert_eq!(
            open_result,
            Err(format!(
                "the remote listener could not open {refused_address}: {certificate_error}"
            ))
        );
    }
    assert_serves(&remote_state, None);
    assert!(
        !RemoteAccessRecord::resolve_remote_access_record_path(&data_directory).exists(),
        "the remote access record was never written"
    );
    assert_eq!(
        std::fs::read(&certificate_path).expect("read the certificate after the refusal"),
        b"unreadable certificate"
    );
}

#[test]
fn a_record_that_cannot_be_written_gives_the_port_back() {
    // A folder stands where the remote access record goes. It is empty: the write
    // takes the right to enter it away, so nothing could be deleted in it.
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let remote_access_record_path =
        RemoteAccessRecord::resolve_remote_access_record_path(&data_directory);
    std::fs::create_dir_all(&remote_access_record_path)
        .expect("the folder in the record's place is made");
    let record_write_error = write_remote_access_record_if_absent(&data_directory)
        .expect_err("the record cannot be written");
    let requested_address = find_unassigned_loopback_address();
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let mut remote_state = build_off_remote_state(None, &data_directory);

    let open_result = open_remote_port(
        &mut remote_state,
        Some(requested_address),
        &build_unread_executable_watch(),
        &router_events_sender,
    );

    assert_eq!(open_result, Err(record_write_error.to_string()));
    assert_serves(&remote_state, None);
}

#[test]
fn taking_the_address_writes_the_record_and_serves_on_it() {
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let mut remote_state = build_off_remote_state(None, &data_directory);

    let remote_port = open_remote_port_on_a_free_port(&mut remote_state, &router_events_sender);

    let (_certificate_file, disk_certificate_fingerprint) =
        load_or_create_certificate(&data_directory).expect("this machine's certificate");
    assert_eq!(
        remote_port.certificate_fingerprint,
        disk_certificate_fingerprint
    );
    assert_serves(&remote_state, Some(&remote_port));
    assert!(
        is_remote_access_enabled(&data_directory),
        "the remote access record is written in the data directory"
    );
}

#[test]
fn the_status_separates_the_answer_given_from_the_port_being_open() {
    // The remote access record exists and no port is open: the status names
    // the address the router read when it started.
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    write_remote_access_record(&data_directory);
    let startup_listen_address = SocketAddr::from(([127, 0, 0, 1], 7654));
    let remote_state = build_off_remote_state(Some(startup_listen_address), &data_directory);

    assert_eq!(
        build_remote_status_result(&remote_state, None),
        RouterResult::RemoteStatus(Box::new(RemoteAccessStatus {
            remote_listen_address: Some(startup_listen_address),
            config_file_path: None,
            is_remote_access_enabled: true,
            is_listening: false,
            closed_reason: None,
            address_watch_error: None,
            certificate_fingerprint: None,
            remote_connection_count: 0,
            waiting_edit_counts: Some(Vec::new()),
        }))
    );
}

#[test]
fn the_status_names_the_open_address_the_connection_count_and_the_config_file() {
    // The router read another address when it started than the one its
    // listener is open on. No remote access record reports
    // `is_remote_access_enabled` as `false`.
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let (certificate_file, certificate_fingerprint) =
        load_or_create_certificate(&runtime_directory.path().join("other"))
            .expect("the listener's certificate");
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let serving_listener = open_test_remote_listener(&certificate_file, &router_events_sender);
    let listen_address = serving_listener.listen_address;
    let mut remote_state = build_off_remote_state(
        Some(SocketAddr::from(([192, 0, 2, 20], 7654))),
        &data_directory,
    );
    remote_state.remote_port_state = RemotePortState::Open(serving_listener);
    let _served_streams: Vec<TcpStream> = (0..3u64)
        .map(|remote_connection_id| {
            let (caller_stream, served_stream) = build_loopback_connection_pair();
            remote_state
                .admitted_remote_connections
                .push(AdmittedRemoteConnection {
                    token_hash: "d".repeat(64),
                    tcp_stream: caller_stream,
                    remote_connection_id,
                    granted_identity: "ada".to_string(),
                    has_whole_machine_grant: true,
                    grant_period: GrantPeriod {
                        issued_at: SystemTime::UNIX_EPOCH,
                        expires_at: None,
                    },
                    connection_role: RemoteConnectionRole::Admitted,
                });
            served_stream
        })
        .collect();

    assert_eq!(
        build_remote_status_result(&remote_state, Some(Path::new("/home/user/.config/koshi"))),
        RouterResult::RemoteStatus(Box::new(RemoteAccessStatus {
            remote_listen_address: Some(listen_address),
            config_file_path: Some(PathBuf::from("/home/user/.config/koshi/koshi.kdl")),
            is_remote_access_enabled: false,
            is_listening: true,
            closed_reason: None,
            address_watch_error: None,
            certificate_fingerprint: Some(certificate_fingerprint),
            remote_connection_count: 3,
            waiting_edit_counts: Some(Vec::new()),
        }))
    );
    assert!(
        !CertificateFile::resolve_certificate_file_path(&data_directory).exists(),
        "the status made no certificate file"
    );
}

#[test]
fn a_bound_port_that_is_never_served_is_given_back() {
    // `open_remote_port` binds the port, writes the remote access record, then
    // starts serving. A failed write drops the bound listener: the same address
    // binds again after the drop.
    let runtime_directory = build_test_runtime_directory();
    let data_directory = runtime_directory.path().join("data");
    let identity =
        load_remote_listener_identity(&data_directory).expect("this machine's certificate");
    let remote_listen_address = find_unassigned_loopback_address();

    let bound_listener = remote_listener::bind_remote_listener(remote_listen_address, identity)
        .expect("the port is taken");
    drop(bound_listener);

    // The accept thread the bind started ends once its sender drops, and
    // releases the port.
    let mut is_port_free = false;
    for _ in 0..50 {
        if TcpListener::bind(remote_listen_address).is_ok() {
            is_port_free = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(is_port_free, "a port that was never served is free again");
}

#[test]
fn a_removal_finds_the_endpoint_file_rewritten_since_the_caller_read_it_and_keeps_the_session() {
    // The caller read a file holding one connection token, and the file on
    // disk now holds another. A caller that read no file finds one there now.
    let rebound_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    write_test_endpoint_file(
        runtime_directory.path(),
        rebound_session_id,
        &compute_socket_address(runtime_directory.path(), rebound_session_id),
    );
    let read_before_rebind_endpoint_file = EndpointFile {
        socket_address: compute_socket_address(runtime_directory.path(), rebound_session_id),
        connection_token: ConnectionToken::from_secret("a".repeat(64)),
        process_id: NO_SUCH_PROCESS_ID,
    };
    let mut session_registry = build_session_registry(&[(rebound_session_id, "S-quiet-lake")]);

    let session_removals = [
        remove_session_from_registry(
            runtime_directory.path(),
            &mut session_registry,
            rebound_session_id,
            Some(&read_before_rebind_endpoint_file),
        ),
        remove_session_from_registry(
            runtime_directory.path(),
            &mut session_registry,
            rebound_session_id,
            None,
        ),
    ];

    assert_eq!(
        session_removals,
        [SessionRemoval::Rebound, SessionRemoval::Rebound]
    );
    assert_eq!(
        session_registry,
        build_session_registry(&[(rebound_session_id, "S-quiet-lake")])
    );
    assert!(
        EndpointFile::resolve_endpoint_file_path(runtime_directory.path(), rebound_session_id)
            .exists(),
        "the endpoint file is left in place"
    );
}

#[test]
fn the_description_scan_records_a_session_between_its_two_images_without_asking_it() {
    // A resume file written a second ago, and no endpoint file.
    let restarting_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    build_aged_resume_file(
        runtime_directory.path(),
        restarting_session_id,
        INSIDE_RESTART_WINDOW_DURATION,
    );
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    let surveyed_session_ids = start_unlisted_session_descriptions(
        runtime_directory.path(),
        &mut router_sessions,
        &build_unread_router_events_sender(),
        ipc_client::list_own_sessions(runtime_directory.path())
            .expect("read the runtime directory"),
        ForeignSessionListing::default(),
    );

    assert_eq!(
        surveyed_session_ids,
        BTreeSet::from([restarting_session_id])
    );
    assert_eq!(
        list_describing_session_ids(&router_sessions),
        BTreeSet::new()
    );
    assert_eq!(
        find_unanswered_session_reason(&router_sessions, restarting_session_id),
        Some("it is restarting".to_string())
    );
}

#[test]
fn the_description_scan_records_an_id_two_sockets_advertise_without_asking_either() {
    let duplicated_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    let surveyed_session_ids = start_unlisted_session_descriptions(
        runtime_directory.path(),
        &mut router_sessions,
        &build_unread_router_events_sender(),
        ipc_client::list_own_sessions(runtime_directory.path())
            .expect("read the runtime directory"),
        ForeignSessionListing {
            duplicated_sessions: vec![DuplicatedForeignSession {
                session_id: duplicated_session_id,
                advertisement_count: 2,
                owner_user_ids: vec![1001, 1002],
                reachable_owner_user_id: None,
            }],
            ..ForeignSessionListing::default()
        },
    );

    assert_eq!(
        surveyed_session_ids,
        BTreeSet::from([duplicated_session_id])
    );
    assert_eq!(
        list_describing_session_ids(&router_sessions),
        BTreeSet::new()
    );
    assert_eq!(
        find_unanswered_session_reason(&router_sessions, duplicated_session_id),
        Some(format!(
            "Session {duplicated_session_id} is advertised 2 times in the shared directory, by user ids 1001, 1002. koshi reaches none of them"
        ))
    );
}

#[test]
fn a_reason_a_waiting_lookup_awaits_outlives_a_scan_that_lists_no_other_user() {
    // A remote listing scans with no shared directory. The reason of the
    // session a waiting lookup awaits stays, and the other reason goes.
    let awaited_session_id = SessionId::new();
    let forgotten_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    for recorded_session_id in [awaited_session_id, forgotten_session_id] {
        router_sessions.unanswered_reason_by_session_id.insert(
            recorded_session_id,
            UnansweredSessionReason::TooManyOtherUserDescriptions,
        );
    }
    router_sessions
        .waiting_attach_lookups
        .push(WaitingAttachLookup {
            session_selector: SessionSelector::SessionName("S-quiet-lake".to_string()),
            awaited_session_ids: BTreeSet::from([awaited_session_id]),
            unlisted_session_count: 0,
            unread_paths: Vec::new(),
            answer_deadline: Instant::now() + SESSION_DISCOVERY_TIMEOUT_DURATION,
            probed_session_id: None,
            response_sender: mpsc::channel().0,
        });

    start_unlisted_session_descriptions(
        runtime_directory.path(),
        &mut router_sessions,
        &build_unread_router_events_sender(),
        ipc_client::list_own_sessions(runtime_directory.path())
            .expect("read the runtime directory"),
        ForeignSessionListing::default(),
    );

    assert_eq!(
        router_sessions
            .unanswered_reason_by_session_id
            .keys()
            .copied()
            .collect::<BTreeSet<SessionId>>(),
        BTreeSet::from([awaited_session_id])
    );
}

/// Move a lookup of `session_selector` on once, over `router_sessions`,
/// awaiting `awaited_session_ids` with `unlisted_session_count` unlisted
/// sessions and `unread_paths` unread, and hand back its answer.
fn advance_lookup_once(
    runtime_directory: &Path,
    router_sessions: &mut RouterSessions,
    session_selector: SessionSelector,
    awaited_session_ids: BTreeSet<SessionId>,
    unlisted_session_count: usize,
    unread_paths: Vec<UnreadPath>,
) -> RouterResult {
    let (response_sender, response_receiver) = mpsc::channel();
    let now = Instant::now();
    let still_waiting_lookup = advance_attach_lookup(
        runtime_directory,
        router_sessions,
        &build_unread_router_events_sender(),
        WaitingAttachLookup {
            session_selector,
            awaited_session_ids,
            unlisted_session_count,
            unread_paths,
            answer_deadline: now,
            probed_session_id: None,
            response_sender,
        },
        now,
    );
    assert!(still_waiting_lookup.is_none(), "the lookup is answered");
    response_receiver
        .try_recv()
        .expect("the lookup sent its answer")
}

#[test]
fn a_name_one_other_users_session_carries_is_refused_while_another_session_did_not_answer() {
    let foreign_session_id = SessionId::new();
    let silent_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::from([(
        foreign_session_id,
        build_foreign_session_record(foreign_session_id, "S-quiet-lake"),
    )]));
    router_sessions
        .unanswered_reason_by_session_id
        .insert(silent_session_id, UnansweredSessionReason::NoAnswerInTime);

    let answer_with_a_silent_session = advance_lookup_once(
        runtime_directory.path(),
        &mut router_sessions,
        SessionSelector::SessionName("S-quiet-lake".to_string()),
        BTreeSet::from([silent_session_id]),
        0,
        Vec::new(),
    );
    let answer_with_unlisted_sessions = advance_lookup_once(
        runtime_directory.path(),
        &mut router_sessions,
        SessionSelector::SessionName("S-quiet-lake".to_string()),
        BTreeSet::new(),
        2,
        Vec::new(),
    );
    let answer_with_an_unread_path = advance_lookup_once(
        runtime_directory.path(),
        &mut router_sessions,
        SessionSelector::SessionName("S-quiet-lake".to_string()),
        BTreeSet::new(),
        0,
        vec![build_unread_shared_folder()],
    );

    assert_eq!(
        answer_with_a_silent_session,
        build_expected_refusal(
            "cannot tell whether `S-quiet-lake` is unique (1 running session did not answer)"
        )
    );
    assert_eq!(
        answer_with_unlisted_sessions,
        build_expected_refusal(
            "cannot tell whether `S-quiet-lake` is unique (2 running sessions did not answer)"
        )
    );
    assert_eq!(
        answer_with_an_unread_path,
        build_expected_refusal(
            "cannot tell whether `S-quiet-lake` is unique (/home/user/koshi-shared/1002 could \
             not be read: Input/output error (os error 5))"
        )
    );
    assert_eq!(router_sessions.probing_session_ids, BTreeSet::new());
}

/// An unread folder of the shared directory: `/home/user/koshi-shared/1002`,
/// whose read failed with `Input/output error (os error 5)`.
fn build_unread_shared_folder() -> UnreadPath {
    UnreadPath {
        looked_up_path: PathBuf::from("/home/user/koshi-shared/1002"),
        read_error_text: "Input/output error (os error 5)".to_string(),
    }
}

#[test]
fn a_name_no_listed_session_carries_counts_the_unlisted_sessions_as_unanswered() {
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    let lookup_answer = advance_lookup_once(
        runtime_directory.path(),
        &mut router_sessions,
        SessionSelector::SessionName("S-quiet-lake".to_string()),
        BTreeSet::new(),
        3,
        Vec::new(),
    );

    assert_eq!(
        lookup_answer,
        build_expected_refusal(
            "No session named `S-quiet-lake` answered. 3 running sessions did not answer, so their names are unknown."
        )
    );
}

#[test]
fn a_lookup_no_listed_session_answers_is_refused_while_a_path_could_not_be_read() {
    let unlisted_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    let name_lookup_answer = advance_lookup_once(
        runtime_directory.path(),
        &mut router_sessions,
        SessionSelector::SessionName("S-quiet-lake".to_string()),
        BTreeSet::new(),
        1,
        vec![build_unread_shared_folder()],
    );
    let id_lookup_answer = advance_lookup_once(
        runtime_directory.path(),
        &mut router_sessions,
        SessionSelector::SessionId(unlisted_session_id),
        BTreeSet::new(),
        0,
        vec![build_unread_shared_folder()],
    );

    assert_eq!(
        name_lookup_answer,
        build_expected_refusal(
            "no session named `S-quiet-lake` answered, and the names of some sessions are \
             unknown (1 running session did not answer; /home/user/koshi-shared/1002 could not \
             be read: Input/output error (os error 5))"
        )
    );
    assert_eq!(
        id_lookup_answer,
        build_expected_refusal(&format!(
            "cannot tell whether session {unlisted_session_id} is running \
             (/home/user/koshi-shared/1002 could not be read: Input/output error (os error 5))"
        ))
    );
}

#[cfg(unix)]
#[test]
fn a_lookup_while_this_users_sessions_cannot_be_listed_is_refused_naming_the_runtime_directory() {
    use std::os::unix::fs::PermissionsExt;

    let unlisted_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    std::fs::set_permissions(
        runtime_directory.path(),
        std::fs::Permissions::from_mode(0o300),
    )
    .expect("make the runtime directory unlistable");
    let Err(runtime_read_error) = std::fs::read_dir(runtime_directory.path()) else {
        eprintln!(
            "skipped `a_lookup_while_this_users_sessions_cannot_be_listed_is_refused_naming_the_runtime_directory`: \
             this user lists a mode-300 directory"
        );
        let _ = std::fs::set_permissions(
            runtime_directory.path(),
            std::fs::Permissions::from_mode(0o700),
        );
        return;
    };

    let lookup_answer = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        None,
        SessionSelector::SessionId(unlisted_session_id),
    );

    let _ = std::fs::set_permissions(
        runtime_directory.path(),
        std::fs::Permissions::from_mode(0o700),
    );
    assert_eq!(
        lookup_answer,
        build_expected_refusal(&format!(
            "cannot tell whether session {unlisted_session_id} is running ({})",
            UnreadPath::from_read_error(runtime_directory.path(), &runtime_read_error)
        ))
    );
}

#[cfg(unix)]
#[test]
fn a_name_lookup_while_the_shared_directory_cannot_be_read_is_refused_naming_it() {
    // A link to itself fails every read with `ELOOP`.
    let runtime_directory = build_test_runtime_directory();
    let looping_shared_directory = runtime_directory.path().join("looping");
    std::os::unix::fs::symlink("looping", &looping_shared_directory)
        .expect("link the shared directory to itself");
    let shared_read_error =
        std::fs::read_dir(&looping_shared_directory).expect_err("a link to itself cannot be read");
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    let lookup_answer = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        Some(&looping_shared_directory),
        SessionSelector::SessionName("S-quiet-lake".to_string()),
    );

    assert_eq!(
        lookup_answer,
        build_expected_refusal(&format!(
            "no session named `S-quiet-lake` answered, and the names of some sessions are \
             unknown ({})",
            UnreadPath::from_read_error(&looping_shared_directory, &shared_read_error)
        ))
    );
}

/// Plant one socket nothing listens on for `session_id` in each of two
/// folders of `shared_sessions_base_directory`, named after user ids above the
/// owner of `runtime_directory`, and hand back that owner's user id.
#[cfg(unix)]
fn plant_duplicated_foreign_session(
    shared_sessions_base_directory: &Path,
    runtime_directory: &Path,
    session_id: SessionId,
) -> u32 {
    use std::os::unix::fs::MetadataExt;

    let own_user_id = std::fs::metadata(runtime_directory)
        .expect("read the runtime directory")
        .uid();
    for folder_offset in [1, 2] {
        let user_directory =
            shared_sessions_base_directory.join((own_user_id + folder_offset).to_string());
        std::fs::create_dir_all(&user_directory).expect("create a user's folder");
        drop(
            std::os::unix::net::UnixListener::bind(compute_socket_address(
                &user_directory,
                session_id,
            ))
            .expect("plant a socket"),
        );
    }
    own_user_id
}

#[cfg(unix)]
#[test]
fn a_lookup_by_an_id_two_folders_advertise_is_refused_naming_their_owner() {
    let duplicated_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let shared_sessions_base_directory = build_test_runtime_directory();
    let own_user_id = plant_duplicated_foreign_session(
        shared_sessions_base_directory.path(),
        runtime_directory.path(),
        duplicated_session_id,
    );
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());

    let lookup_answer = run_attach_lookup(
        runtime_directory.path(),
        &mut router_sessions,
        Some(shared_sessions_base_directory.path()),
        SessionSelector::SessionId(duplicated_session_id),
    );

    assert_eq!(
        lookup_answer,
        build_expected_refusal(&format!(
            "Session {duplicated_session_id} is advertised 2 times in the shared directory, by user id {own_user_id}. koshi reaches none of them"
        ))
    );
}

#[cfg(unix)]
#[test]
fn a_lookup_the_list_already_answers_reads_no_folder_of_the_shared_directory() {
    // The shared directory holds an id two folders advertise, which any read
    // of it reports. A listed id, and a name a listed session of this user's
    // carries, read nothing.
    let listed_foreign_session_id = SessionId::new();
    let own_session_id = SessionId::new();
    let runtime_directory = build_test_runtime_directory();
    let shared_sessions_base_directory = build_test_runtime_directory();
    plant_duplicated_foreign_session(
        shared_sessions_base_directory.path(),
        runtime_directory.path(),
        listed_foreign_session_id,
    );
    let mut session_registry = build_session_registry(&[(own_session_id, "S-quiet-lake")]);
    session_registry.insert(
        listed_foreign_session_id,
        build_foreign_session_record(listed_foreign_session_id, "S-loud-river"),
    );

    let listings: Vec<ForeignSessionListing> = [
        SessionSelector::SessionId(listed_foreign_session_id),
        SessionSelector::SessionName("S-quiet-lake".to_string()),
    ]
    .iter()
    .map(|session_selector| {
        list_foreign_sessions_for_lookup(
            Some(shared_sessions_base_directory.path()),
            runtime_directory.path(),
            &session_registry,
            session_selector,
        )
        .expect("nothing is read")
    })
    .collect();
    let name_listing = list_foreign_sessions_for_lookup(
        Some(shared_sessions_base_directory.path()),
        runtime_directory.path(),
        &session_registry,
        &SessionSelector::SessionName("S-amber-fox".to_string()),
    )
    .expect("the shared directory is read");

    assert_eq!(
        listings,
        vec![
            ForeignSessionListing::default(),
            ForeignSessionListing::default()
        ]
    );
    assert_eq!(
        name_listing,
        ipc_client::list_foreign_sessions(
            shared_sessions_base_directory.path(),
            runtime_directory.path()
        )
    );
    assert_eq!(name_listing.duplicated_sessions.len(), 1);
}

#[test]
fn a_description_refused_while_the_session_restarts_records_it_as_restarting() {
    let description_failure_reasons = [
        build_description_failure_reason(CliError::SessionRestarting {
            detail: "The session is restarting. Ask again in a moment.".to_string(),
        }),
        build_description_failure_reason(CliError::SessionAnswerTimedOut),
        build_description_failure_reason(CliError::IpcUnavailable {
            detail: "the token presented does not match this Koshi's".to_string(),
        }),
    ]
    .map(|description_failure_reason| description_failure_reason.to_string());

    assert_eq!(
        description_failure_reasons,
        [
            "it is restarting".to_string(),
            "it did not answer within 5 seconds".to_string(),
            "IPC unavailable: the token presented does not match this Koshi's".to_string(),
        ]
    );
}

/// When the grant handed to `ada` stops working: second 4 000 000 000 of the
/// clock, in 2096.
fn build_ada_grant_expires_at() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(4_000_000_000)
}

/// Remote access holding one connection, registered under `0`, that the
/// secret hashing to 64 `g` admitted, handed to `ada`, reaching the whole
/// machine and expiring at [`build_ada_grant_expires_at`]. Hands back the
/// state and the caller end of that connection.
fn build_remote_state_with_one_admitted_caller() -> (RemoteState, TcpStream) {
    let mut remote_state = build_no_remote_state();
    let (caller_stream, served_stream) = build_loopback_connection_pair();
    remote_state
        .admitted_remote_connections
        .push(AdmittedRemoteConnection {
            token_hash: "g".repeat(64),
            tcp_stream: served_stream,
            remote_connection_id: 0,
            granted_identity: "ada".to_string(),
            has_whole_machine_grant: true,
            grant_period: GrantPeriod {
                issued_at: SystemTime::UNIX_EPOCH,
                expires_at: Some(build_ada_grant_expires_at()),
            },
            connection_role: RemoteConnectionRole::Admitted,
        });
    remote_state.next_remote_connection_id = 1;
    (remote_state, caller_stream)
}

/// The session every test attach below reaches: one session id for the whole
/// test process.
fn build_transfer_test_located_session() -> LocatedSession {
    static TRANSFER_TEST_SESSION_ID: std::sync::OnceLock<SessionId> = std::sync::OnceLock::new();
    LocatedSession {
        runtime_directory: PathBuf::from("/home/user/.koshi"),
        session_id: *TRANSFER_TEST_SESSION_ID.get_or_init(SessionId::new),
    }
}

/// Attach connection `0` of `remote_state` to
/// [`build_transfer_test_located_session`] with a link timeout of 30 s, and
/// hand back the ticket the attach minted.
fn attach_transfer_test_caller(remote_state: &mut RemoteState) -> ConnectionToken {
    let remote_session_opening = remote_state
        .open_remote_session(
            0,
            build_transfer_test_located_session(),
            RemoteLocatePurpose::Attach,
            Some(30_000),
        )
        .expect("connection 0 is registered");
    remote_session_opening
        .remote_caller
        .transfer_ticket
        .expect("an attach mints a ticket")
}

/// Admit a fresh loopback connection presenting `transfer_ticket`. Hands back
/// the admission and the caller end of the connection.
fn admit_transfer_test_connection(
    remote_state: &mut RemoteState,
    transfer_ticket: &ConnectionToken,
) -> (TransferAdmission, TcpStream) {
    let (caller_stream, served_stream) = build_loopback_connection_pair();
    let transfer_admission = remote_state
        .admit_transfer_ticket(false, transfer_ticket, served_stream)
        .expect("the ticket is admitted");
    (transfer_admission, caller_stream)
}

/// Whether the router side of `caller_stream` was shut: a read returns no
/// byte, end of stream, inside 5 s.
fn is_caller_stream_shut(caller_stream: &mut TcpStream) -> bool {
    use std::io::Read;

    caller_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set the read timeout");
    let mut read_bytes = [0u8; 1];
    matches!(caller_stream.read(&mut read_bytes), Ok(0))
}

#[test]
fn an_attach_mints_a_ticket_that_admits_a_transfer_connection_under_its_grant() {
    let (mut remote_state, _attach_caller_stream) = build_remote_state_with_one_admitted_caller();

    let attach_opening = remote_state
        .open_remote_session(
            0,
            build_transfer_test_located_session(),
            RemoteLocatePurpose::Attach,
            Some(30_000),
        )
        .expect("connection 0 is registered");
    let transfer_ticket = attach_opening
        .remote_caller
        .transfer_ticket
        .clone()
        .expect("an attach mints a ticket");
    assert_eq!(
        attach_opening.located_session,
        build_transfer_test_located_session()
    );
    assert_eq!(
        attach_opening.remote_caller,
        RemoteCaller {
            granted_identity: "ada".to_string(),
            grant_token_hash: "g".repeat(64),
            has_whole_machine_grant: true,
            transfer_ticket: Some(transfer_ticket.clone()),
            grant_expires_at: Some(build_ada_grant_expires_at()),
        }
    );
    assert!(attach_opening.transfer_place_wait.is_none());

    let (transfer_admission, _transfer_caller_stream) =
        admit_transfer_test_connection(&mut remote_state, &transfer_ticket);

    assert_eq!(transfer_admission.remote_connection_id, 1);
    assert_eq!(transfer_admission.link_timeout_ms, Some(30_000));
    assert_eq!(
        transfer_admission.remote_session_opening.located_session,
        build_transfer_test_located_session()
    );
    assert_eq!(
        transfer_admission.remote_session_opening.remote_caller,
        RemoteCaller {
            granted_identity: "ada".to_string(),
            grant_token_hash: "g".repeat(64),
            has_whole_machine_grant: true,
            transfer_ticket: Some(transfer_ticket),
            grant_expires_at: Some(build_ada_grant_expires_at()),
        }
    );
    assert!(transfer_admission
        .remote_session_opening
        .transfer_place_wait
        .is_none());
    assert_eq!(remote_state.count_held_transfer_places(&"g".repeat(64)), 1);
    assert_eq!(remote_state.next_remote_connection_id, 2);
}

/// [`build_remote_state_with_one_admitted_caller`] whose grant reached its end
/// time, attached to [`build_transfer_test_located_session`]. Hands back the
/// state, the caller end of the attach, and the ticket the attach minted.
fn build_remote_state_with_an_ended_grant_attach() -> (RemoteState, TcpStream, ConnectionToken) {
    let (mut remote_state, attach_caller_stream) = build_remote_state_with_one_admitted_caller();
    let transfer_ticket = attach_transfer_test_caller(&mut remote_state);
    remote_state.admitted_remote_connections[0]
        .grant_period
        .expires_at = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(5_000));
    (remote_state, attach_caller_stream, transfer_ticket)
}

#[test]
fn the_ticket_of_an_attach_whose_grant_ended_opens_no_transfer_and_no_forward_connection() {
    let (mut remote_state, _attach_caller_stream, transfer_ticket) =
        build_remote_state_with_an_ended_grant_attach();
    let (_caller_stream, served_stream) = build_loopback_connection_pair();

    let transfer_result =
        remote_state.admit_transfer_ticket(false, &transfer_ticket, served_stream);
    let forward_refusal = forward_admission_refusal(
        &mut remote_state,
        None,
        ForwardCredential::TransferTicket(transfer_ticket),
    );

    assert_eq!(
        transfer_result.map(|transfer_admission| transfer_admission.remote_connection_id),
        Err(AdmissionRefusal::NotAdmitted)
    );
    assert_eq!(forward_refusal, AdmissionRefusal::NotAdmitted);
    assert_eq!(remote_state.admitted_remote_connections.len(), 1);
    assert_eq!(remote_state.next_remote_connection_id, 1);
}

#[test]
fn a_forward_registered_after_the_end_of_its_grant_is_refused_and_records_nothing() {
    let (mut remote_state, _attach_caller_stream, _transfer_ticket) =
        build_remote_state_with_an_ended_grant_attach();
    let carrier_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
            .expect("the engine wake sockets create");

    let register_answer = remote_state.register_forward(
        &"g".repeat(64),
        &carrier_engine,
        true,
        koshi_ipc::forward_stream::ForwardControlAskRequest::Register {
            direction: koshi_ipc::forward_stream::ForwardDirection::ViewerListen,
            listen_end: koshi_ipc::forward_stream::ForwardListenEnd::Tcp {
                bind_address: None,
                port: 0,
            },
            connect_end: koshi_ipc::forward_stream::ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: 5432,
            },
        },
    );

    assert_eq!(
        register_answer,
        koshi_ipc::forward_stream::ForwardControlAnswer::RegisterRefused(
            koshi_ipc::forward_stream::ForwardRegisterRefusal::AccessEnded
        )
    );
    assert_eq!(
        remote_state.forward_records.list_forward_rows(
            &ForwardRecordVisibility::Grant("g".repeat(64)),
            Some(&carrier_engine),
        ),
        Vec::new()
    );
}

#[test]
fn a_ticket_no_live_attach_holds_is_refused_and_registers_nothing() {
    let (mut remote_state, _attach_caller_stream) = build_remote_state_with_one_admitted_caller();
    let _transfer_ticket = attach_transfer_test_caller(&mut remote_state);
    let (_caller_stream, served_stream) = build_loopback_connection_pair();

    let admission_result =
        remote_state.admit_transfer_ticket(false, &ConnectionToken::generate(), served_stream);

    assert_eq!(
        admission_result.map(|transfer_admission| transfer_admission.remote_connection_id),
        Err(AdmissionRefusal::NotAdmitted)
    );
    assert_eq!(remote_state.admitted_remote_connections.len(), 1);
    assert_eq!(remote_state.next_remote_connection_id, 1);
}

#[test]
fn a_ticket_presented_while_the_router_holds_its_connection_limit_is_refused() {
    koshi_host::open_file_limit::raise_open_file_limit(None);
    let (mut remote_state, _attach_caller_stream) = build_remote_state_with_one_admitted_caller();
    let transfer_ticket = attach_transfer_test_caller(&mut remote_state);
    let _filler_caller_streams = fill_admitted_connections_under_other_grants(
        &mut remote_state,
        MAX_LIVE_REMOTE_CONNECTION_COUNT,
    );
    let (_caller_stream, served_stream) = build_loopback_connection_pair();

    let admission_result =
        remote_state.admit_transfer_ticket(false, &transfer_ticket, served_stream);

    assert_eq!(
        admission_result.map(|transfer_admission| transfer_admission.remote_connection_id),
        Err(AdmissionRefusal::ConnectionLimitReached)
    );
    assert_eq!(
        remote_state.admitted_remote_connections.len(),
        MAX_LIVE_REMOTE_CONNECTION_COUNT
    );
}

#[test]
fn a_ticket_presented_while_its_grant_holds_its_connection_limit_is_refused() {
    koshi_host::open_file_limit::raise_open_file_limit(None);
    let (mut remote_state, _attach_caller_stream) = build_remote_state_with_one_admitted_caller();
    let transfer_ticket = attach_transfer_test_caller(&mut remote_state);
    let mut held_caller_streams = Vec::new();
    while remote_state.admitted_remote_connections.len()
        < MAX_LIVE_REMOTE_CONNECTION_COUNT_PER_GRANT
    {
        let (_transfer_admission, caller_stream) =
            admit_transfer_test_connection(&mut remote_state, &transfer_ticket);
        held_caller_streams.push(caller_stream);
    }
    let next_remote_connection_id = remote_state.next_remote_connection_id;

    assert_eq!(
        remote_state
            .admit_transfer_ticket(false, &transfer_ticket, build_loopback_connection_pair().0)
            .map(|transfer_admission| transfer_admission.remote_connection_id),
        Err(AdmissionRefusal::GrantConnectionLimitReached)
    );
    assert_eq!(
        forward_admission_refusal(
            &mut remote_state,
            None,
            ForwardCredential::TransferTicket(transfer_ticket),
        ),
        AdmissionRefusal::GrantConnectionLimitReached
    );
    assert_eq!(
        remote_state.admitted_remote_connections.len(),
        MAX_LIVE_REMOTE_CONNECTION_COUNT_PER_GRANT
    );
    assert_eq!(
        remote_state.next_remote_connection_id,
        next_remote_connection_id
    );
}

#[test]
fn a_full_router_names_its_limit_only_to_a_caller_that_it_would_admit() {
    koshi_host::open_file_limit::raise_open_file_limit(None);
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(runtime_directory.path());
    let granted_token = grant_token_for_test(&token_store_path, "ada", TokenScope::HostWide);
    let session_scoped_token = grant_token_for_test(
        &token_store_path,
        "bob",
        TokenScope::Session(SessionId::new()),
    );
    let (mut remote_state, _attach_caller_stream) = build_remote_state_with_one_admitted_caller();
    let transfer_ticket = attach_transfer_test_caller(&mut remote_state);
    let _filler_caller_streams = fill_admitted_connections_under_other_grants(
        &mut remote_state,
        MAX_LIVE_REMOTE_CONNECTION_COUNT,
    );
    let next_remote_connection_id = remote_state.next_remote_connection_id;

    for (connection_token, listing_refusal, whole_machine_refusal) in [
        (
            granted_token,
            AdmissionRefusal::ConnectionLimitReached,
            AdmissionRefusal::ConnectionLimitReached,
        ),
        (
            session_scoped_token,
            AdmissionRefusal::ConnectionLimitReached,
            AdmissionRefusal::NotAdmitted,
        ),
        (
            ConnectionToken::generate(),
            AdmissionRefusal::NotAdmitted,
            AdmissionRefusal::NotAdmitted,
        ),
    ] {
        assert_eq!(
            admit_remote_token(
                Some(&token_store_path),
                &mut remote_state,
                &connection_token,
                build_loopback_connection_pair().0,
            ),
            Err(listing_refusal)
        );
        assert_eq!(
            forward_admission_refusal(
                &mut remote_state,
                Some(&token_store_path),
                ForwardCredential::GrantSecret(connection_token.clone()),
            ),
            whole_machine_refusal
        );
        assert_eq!(
            remote_state
                .admit_file_service_connection(
                    false,
                    Some(&token_store_path),
                    connection_token,
                    build_loopback_connection_pair().0,
                )
                .map(|file_service_admission| file_service_admission.remote_connection_id),
            Err(whole_machine_refusal)
        );
    }
    for (presented_ticket, ticket_refusal) in [
        (transfer_ticket, AdmissionRefusal::ConnectionLimitReached),
        (ConnectionToken::generate(), AdmissionRefusal::NotAdmitted),
    ] {
        assert_eq!(
            forward_admission_refusal(
                &mut remote_state,
                None,
                ForwardCredential::TransferTicket(presented_ticket.clone()),
            ),
            ticket_refusal
        );
        assert_eq!(
            remote_state
                .admit_transfer_ticket(false, &presented_ticket, build_loopback_connection_pair().0)
                .map(|transfer_admission| transfer_admission.remote_connection_id),
            Err(ticket_refusal)
        );
    }
    assert_eq!(
        remote_state.admitted_remote_connections.len(),
        MAX_LIVE_REMOTE_CONNECTION_COUNT
    );
    assert_eq!(
        remote_state.next_remote_connection_id,
        next_remote_connection_id
    );
}

#[test]
fn a_secret_is_not_called_refused_while_the_token_store_cannot_be_read() {
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(runtime_directory.path());
    let granted_token = grant_token_for_test(&token_store_path, "ada", TokenScope::HostWide);
    std::fs::write(&token_store_path, "not a token store").expect("the store is broken");
    let mut remote_state = build_no_remote_state();

    assert_eq!(
        admit_remote_token(
            Some(&token_store_path),
            &mut remote_state,
            &granted_token,
            build_loopback_connection_pair().0,
        ),
        Err(AdmissionRefusal::NotChecked)
    );
    assert_eq!(
        forward_admission_refusal(
            &mut remote_state,
            Some(&token_store_path),
            ForwardCredential::GrantSecret(granted_token.clone()),
        ),
        AdmissionRefusal::NotChecked
    );
    assert_eq!(
        remote_state
            .admit_file_service_connection(
                false,
                Some(&token_store_path),
                granted_token,
                build_loopback_connection_pair().0,
            )
            .map(|file_service_admission| file_service_admission.remote_connection_id),
        Err(AdmissionRefusal::NotChecked)
    );
    assert!(remote_state.admitted_remote_connections.is_empty());
}

#[test]
fn a_pending_restart_is_named_only_to_a_caller_that_would_be_admitted() {
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(runtime_directory.path());
    let granted_token = grant_token_for_test(&token_store_path, "ada", TokenScope::HostWide);
    let (mut remote_state, _attach_caller_stream) = build_remote_state_with_one_admitted_caller();
    let transfer_ticket = attach_transfer_test_caller(&mut remote_state);
    let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
    router_sessions.is_restart_pending = true;
    let mut serve_admission = |admission_question: AdmissionAsk| {
        serve_remote_admission(
            runtime_directory.path(),
            Some(&token_store_path),
            &mut router_sessions,
            &mut remote_state,
            &build_unread_router_events_sender(),
            admission_question,
        );
    };

    for (presented_secret, presented_ticket, expected_refusal) in [
        (
            granted_token,
            transfer_ticket,
            AdmissionRefusal::RouterRestarting,
        ),
        (
            ConnectionToken::generate(),
            ConnectionToken::generate(),
            AdmissionRefusal::NotAdmitted,
        ),
    ] {
        let (transfer_sender, transfer_receiver) = mpsc::channel();
        serve_admission(AdmissionAsk::AdmitTransfer {
            transfer_ticket: presented_ticket.clone(),
            remote_connection_stream: build_loopback_connection_pair().0,
            response_sender: transfer_sender,
        });
        assert_eq!(
            transfer_receiver
                .try_recv()
                .expect("the transfer is answered")
                .map(|transfer_admission| transfer_admission.remote_connection_id),
            Err(expected_refusal)
        );
        for forward_credential in [
            ForwardCredential::GrantSecret(presented_secret.clone()),
            ForwardCredential::TransferTicket(presented_ticket),
        ] {
            let (forward_sender, forward_receiver) = mpsc::channel();
            serve_admission(AdmissionAsk::AdmitForward {
                forward_credential,
                forward_return: None,
                remote_connection_stream: build_loopback_connection_pair().0,
                response_sender: forward_sender,
            });
            assert_eq!(
                forward_receiver
                    .try_recv()
                    .expect("the forward is answered")
                    .map(|forward_admission| forward_admission.remote_connection_id),
                Err(expected_refusal)
            );
        }
        let (file_service_sender, file_service_receiver) = mpsc::channel();
        serve_admission(AdmissionAsk::AdmitFileService {
            connection_token: presented_secret,
            remote_connection_stream: build_loopback_connection_pair().0,
            response_sender: file_service_sender,
        });
        assert_eq!(
            file_service_receiver
                .try_recv()
                .expect("the file service connection is answered")
                .map(|file_service_admission| file_service_admission.remote_connection_id),
            Err(expected_refusal)
        );
    }
    assert_eq!(remote_state.admitted_remote_connections.len(), 1);
    assert_eq!(remote_state.next_remote_connection_id, 1);
}

#[test]
fn a_transfer_connection_past_its_grants_place_limit_waits_until_a_place_is_freed() {
    let (mut remote_state, _attach_caller_stream) = build_remote_state_with_one_admitted_caller();
    let transfer_ticket = attach_transfer_test_caller(&mut remote_state);
    let mut placed_connection_ids = Vec::new();
    let mut held_caller_streams = Vec::new();
    for _ in 0..MAX_LIVE_TRANSFER_CONNECTION_COUNT {
        let (transfer_admission, caller_stream) =
            admit_transfer_test_connection(&mut remote_state, &transfer_ticket);
        assert!(transfer_admission
            .remote_session_opening
            .transfer_place_wait
            .is_none());
        placed_connection_ids.push(transfer_admission.remote_connection_id);
        held_caller_streams.push(caller_stream);
    }

    let (first_waiting_admission, _first_waiting_stream) =
        admit_transfer_test_connection(&mut remote_state, &transfer_ticket);
    let (second_waiting_admission, _second_waiting_stream) =
        admit_transfer_test_connection(&mut remote_state, &transfer_ticket);
    let first_place_wait = first_waiting_admission
        .remote_session_opening
        .transfer_place_wait
        .expect("the grant holds every place");
    let second_place_wait = second_waiting_admission
        .remote_session_opening
        .transfer_place_wait
        .expect("the grant holds every place");
    assert_eq!(first_place_wait.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(
        remote_state.count_held_transfer_places(&"g".repeat(64)),
        MAX_LIVE_TRANSFER_CONNECTION_COUNT as usize
    );

    remote_state.remove_remote_connection(placed_connection_ids[0]);

    assert_eq!(
        first_place_wait.try_recv(),
        Ok(()),
        "the oldest waiter goes first"
    );
    assert_eq!(second_place_wait.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(
        remote_state.count_held_transfer_places(&"g".repeat(64)),
        MAX_LIVE_TRANSFER_CONNECTION_COUNT as usize
    );
}

#[test]
fn an_attach_that_ends_shuts_every_transfer_connection_its_ticket_opened() {
    let (mut remote_state, _attach_caller_stream) = build_remote_state_with_one_admitted_caller();
    let transfer_ticket = attach_transfer_test_caller(&mut remote_state);
    let mut placed_caller_streams = Vec::new();
    for _ in 0..MAX_LIVE_TRANSFER_CONNECTION_COUNT {
        let (_transfer_admission, caller_stream) =
            admit_transfer_test_connection(&mut remote_state, &transfer_ticket);
        placed_caller_streams.push(caller_stream);
    }
    let (waiting_admission, mut waiting_caller_stream) =
        admit_transfer_test_connection(&mut remote_state, &transfer_ticket);
    let place_wait = waiting_admission
        .remote_session_opening
        .transfer_place_wait
        .expect("the grant holds every place");

    remote_state.remove_remote_connection(0);

    assert_eq!(remote_state.admitted_remote_connections.len(), 0);
    assert_eq!(
        place_wait.try_recv(),
        Err(mpsc::TryRecvError::Disconnected),
        "a waiting connection gets no place"
    );
    for caller_stream in &mut placed_caller_streams {
        assert!(is_caller_stream_shut(caller_stream));
    }
    assert!(is_caller_stream_shut(&mut waiting_caller_stream));
    let (_caller_stream, served_stream) = build_loopback_connection_pair();
    assert_eq!(
        remote_state
            .admit_transfer_ticket(false, &transfer_ticket, served_stream)
            .map(|transfer_admission| transfer_admission.remote_connection_id),
        Err(AdmissionRefusal::NotAdmitted),
        "the ended attach's ticket admits nothing more"
    );
}

#[test]
fn a_transfer_connection_that_ends_leaves_its_attach_and_the_other_transfers_open() {
    let (mut remote_state, mut attach_caller_stream) =
        build_remote_state_with_one_admitted_caller();
    let transfer_ticket = attach_transfer_test_caller(&mut remote_state);
    let (first_admission, _first_caller_stream) =
        admit_transfer_test_connection(&mut remote_state, &transfer_ticket);
    let (second_admission, _second_caller_stream) =
        admit_transfer_test_connection(&mut remote_state, &transfer_ticket);

    remote_state.remove_remote_connection(first_admission.remote_connection_id);

    assert_eq!(
        remote_state
            .admitted_remote_connections
            .iter()
            .map(|remote_connection| remote_connection.remote_connection_id)
            .collect::<Vec<u64>>(),
        vec![0, second_admission.remote_connection_id]
    );
    use std::io::Read;

    attach_caller_stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("set the read timeout");
    let mut read_bytes = [0u8; 1];
    // A read past its timeout gives `WouldBlock` on Unix and `TimedOut` on
    // Windows.
    let read_timeout_kind = if cfg!(windows) {
        std::io::ErrorKind::TimedOut
    } else {
        std::io::ErrorKind::WouldBlock
    };
    assert_eq!(
        attach_caller_stream
            .read(&mut read_bytes)
            .map_err(|read_error| read_error.kind())
            .err(),
        Some(read_timeout_kind),
        "the attach stays open"
    );
}

#[test]
fn an_open_transfer_holds_a_place_of_its_grant_and_carries_no_ticket() {
    let (mut remote_state, _caller_stream) = build_remote_state_with_one_admitted_caller();

    let transfer_opening = remote_state
        .open_remote_session(
            0,
            build_transfer_test_located_session(),
            RemoteLocatePurpose::OpenTransfer,
            None,
        )
        .expect("connection 0 is registered");

    assert_eq!(
        transfer_opening.remote_caller,
        RemoteCaller {
            granted_identity: "ada".to_string(),
            grant_token_hash: "g".repeat(64),
            has_whole_machine_grant: true,
            transfer_ticket: None,
            grant_expires_at: Some(build_ada_grant_expires_at()),
        }
    );
    assert!(transfer_opening.transfer_place_wait.is_none());
    assert_eq!(remote_state.count_held_transfer_places(&"g".repeat(64)), 1);
}

#[test]
fn an_open_transfer_of_a_connection_a_revoke_dropped_opens_nothing() {
    let (mut remote_state, _caller_stream) = build_remote_state_with_one_admitted_caller();
    remote_state.close_connections_for_token_hashes(&["g".repeat(64)]);

    let transfer_opening = remote_state.open_remote_session(
        0,
        build_transfer_test_located_session(),
        RemoteLocatePurpose::OpenTransfer,
        None,
    );

    assert!(transfer_opening.is_none());
}

#[test]
fn a_revoke_shuts_the_transfer_connections_its_grant_admitted() {
    let (mut remote_state, mut attach_caller_stream) =
        build_remote_state_with_one_admitted_caller();
    let transfer_ticket = attach_transfer_test_caller(&mut remote_state);
    let (_transfer_admission, mut transfer_caller_stream) =
        admit_transfer_test_connection(&mut remote_state, &transfer_ticket);

    remote_state.close_connections_for_token_hashes(&["g".repeat(64)]);

    assert_eq!(remote_state.admitted_remote_connections.len(), 0);
    assert!(is_caller_stream_shut(&mut attach_caller_stream));
    assert!(is_caller_stream_shut(&mut transfer_caller_stream));
}

/// One loopback stream for a forward admission under test.
fn build_forward_admission_stream() -> TcpStream {
    build_loopback_connection_pair().0
}

/// The refusal `admit_forward_connection` answers, or a panic on admission.
fn forward_admission_refusal(
    remote_state: &mut RemoteState,
    token_store_path: Option<&Path>,
    forward_credential: ForwardCredential,
) -> AdmissionRefusal {
    match remote_state.admit_forward_connection(
        false,
        token_store_path,
        forward_credential,
        None,
        build_forward_admission_stream(),
    ) {
        Ok(_) => panic!("the forward connection was admitted where a refusal was expected"),
        Err(forward_refusal) => forward_refusal,
    }
}

#[test]
fn a_forward_admission_refuses_an_unknown_secret_and_a_session_scoped_one() {
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(runtime_directory.path());
    let session_scoped_token = grant_token_for_test(
        &token_store_path,
        "ada",
        TokenScope::Session(SessionId::new()),
    );
    let mut remote_state = build_no_remote_state();

    assert_eq!(
        forward_admission_refusal(
            &mut remote_state,
            Some(&token_store_path),
            ForwardCredential::GrantSecret(ConnectionToken::from_secret("unknownSecret")),
        ),
        AdmissionRefusal::NotAdmitted
    );
    assert_eq!(
        forward_admission_refusal(
            &mut remote_state,
            Some(&token_store_path),
            ForwardCredential::GrantSecret(session_scoped_token),
        ),
        AdmissionRefusal::NotAdmitted
    );
    assert!(remote_state.admitted_remote_connections.is_empty());
}

#[test]
fn a_forward_admission_with_a_whole_machine_secret_registers_a_forward_connection() {
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(runtime_directory.path());
    let granted_token = grant_token_for_test(&token_store_path, "ada", TokenScope::HostWide);
    let mut remote_state = build_no_remote_state();

    let forward_admission = remote_state
        .admit_forward_connection(
            false,
            Some(&token_store_path),
            ForwardCredential::GrantSecret(granted_token.clone()),
            None,
            build_forward_admission_stream(),
        )
        .expect("the whole-machine secret admits a forward connection");

    assert!(!forward_admission.has_matching_resume_entry);
    assert_eq!(remote_state.admitted_remote_connections.len(), 1);
    let registered_connection = &remote_state.admitted_remote_connections[0];
    assert_eq!(
        registered_connection.token_hash,
        hash_connection_token(&granted_token)
    );
    assert!(matches!(
        registered_connection.connection_role,
        RemoteConnectionRole::Forward { .. }
    ));
}

#[test]
fn a_return_with_a_token_no_entry_holds_is_a_first_dial() {
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(runtime_directory.path());
    let granted_token = grant_token_for_test(&token_store_path, "ada", TokenScope::HostWide);
    let mut remote_state = build_no_remote_state();
    let unmatched_token = ConnectionToken::generate();
    remote_state
        .forward_registry
        .insert_away_connection(AwayForwardConnection {
            grant_token_hash: "another-grant-hash".to_string(),
            current_resume_token_hash: hash_connection_token(&unmatched_token),
            previous_resume_token_hash: None,
            engine: ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
                .expect("the engine wake sockets create"),
            went_away_at: Instant::now(),
        });

    let forward_admission = remote_state
        .admit_forward_connection(
            false,
            Some(&token_store_path),
            ForwardCredential::GrantSecret(granted_token),
            Some(ForwardReturn {
                forward_resume_token: unmatched_token,
                stream_resume: koshi_ipc::remote_wire::StreamResume::default(),
            }),
            build_forward_admission_stream(),
        )
        .expect("the secret admits the return as a first dial");

    assert!(!forward_admission.has_matching_resume_entry);
}

#[test]
fn a_return_with_an_away_token_takes_that_engine_back() {
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(runtime_directory.path());
    let granted_token = grant_token_for_test(&token_store_path, "ada", TokenScope::HostWide);
    let grant_token_hash = hash_connection_token(&granted_token);
    let resume_token = ConnectionToken::generate();
    let resume_token_hash = hash_connection_token(&resume_token);
    let away_engine = ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
        .expect("the engine wake sockets create");
    let mut remote_state = build_no_remote_state();
    remote_state
        .forward_registry
        .insert_away_connection(AwayForwardConnection {
            grant_token_hash: grant_token_hash.clone(),
            current_resume_token_hash: resume_token_hash.clone(),
            previous_resume_token_hash: None,
            engine: away_engine.clone(),
            went_away_at: Instant::now(),
        });

    let forward_admission = remote_state
        .admit_forward_connection(
            false,
            Some(&token_store_path),
            ForwardCredential::GrantSecret(granted_token),
            Some(ForwardReturn {
                forward_resume_token: resume_token,
                stream_resume: koshi_ipc::remote_wire::StreamResume::default(),
            }),
            build_forward_admission_stream(),
        )
        .expect("the return admits");

    assert!(forward_admission.has_matching_resume_entry);
    assert!(forward_admission.forward_engine == away_engine);
    let registered_connection = &remote_state.admitted_remote_connections[0];
    assert!(matches!(
        &registered_connection.connection_role,
        RemoteConnectionRole::Forward {
            previous_resume_token_hash: Some(previous_hash),
            ..
        } if *previous_hash == resume_token_hash
    ));
}

#[test]
fn a_ticket_of_an_ended_attach_is_refused_and_a_forward_survives_its_attach() {
    let mut remote_state = build_remote_state_admitting_one_connection();
    let session_opening = remote_state
        .open_remote_session(
            0,
            LocatedSession {
                runtime_directory: PathBuf::from("/home/user/runtime"),
                session_id: SessionId::new(),
            },
            RemoteLocatePurpose::Attach,
            None,
        )
        .expect("the attach opens its session");
    let transfer_ticket = session_opening
        .remote_caller
        .transfer_ticket
        .expect("the attach mints its ticket");

    let forward_admission = remote_state
        .admit_forward_connection(
            false,
            None,
            ForwardCredential::TransferTicket(transfer_ticket.clone()),
            None,
            build_forward_admission_stream(),
        )
        .expect("the live ticket admits a forward connection");
    assert!(!forward_admission.has_matching_resume_entry);

    remote_state.remove_remote_connection(0);
    let forward_registration_still_stands =
        remote_state
            .admitted_remote_connections
            .iter()
            .any(|remote_connection| {
                matches!(
                    remote_connection.connection_role,
                    RemoteConnectionRole::Forward { .. }
                )
            });
    assert!(forward_registration_still_stands);

    assert_eq!(
        forward_admission_refusal(
            &mut remote_state,
            None,
            ForwardCredential::TransferTicket(transfer_ticket),
        ),
        AdmissionRefusal::NotAdmitted
    );
}

#[test]
fn a_ticket_of_a_one_session_attach_opens_no_forward_connection() {
    let mut remote_state = build_remote_state_admitting_one_connection();
    remote_state.admitted_remote_connections[0].has_whole_machine_grant = false;
    let session_opening = remote_state
        .open_remote_session(
            0,
            LocatedSession {
                runtime_directory: PathBuf::from("/home/user/runtime"),
                session_id: SessionId::new(),
            },
            RemoteLocatePurpose::Attach,
            None,
        )
        .expect("the attach opens its session");
    let transfer_ticket = session_opening
        .remote_caller
        .transfer_ticket
        .expect("the attach mints its ticket");

    assert_eq!(
        forward_admission_refusal(
            &mut remote_state,
            None,
            ForwardCredential::TransferTicket(transfer_ticket),
        ),
        AdmissionRefusal::NotAdmitted
    );
    assert_eq!(remote_state.admitted_remote_connections.len(), 1);
}

#[test]
fn a_revoke_ends_a_live_and_an_away_forward_connection() {
    let revoked_token_hash = "h".repeat(64);
    let live_engine = ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
        .expect("the engine wake sockets create");
    let away_engine = ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
        .expect("the engine wake sockets create");
    let mut remote_state = build_no_remote_state();
    remote_state
        .admitted_remote_connections
        .push(AdmittedRemoteConnection {
            token_hash: revoked_token_hash.clone(),
            tcp_stream: build_forward_admission_stream(),
            remote_connection_id: 41,
            granted_identity: "ada".to_string(),
            has_whole_machine_grant: true,
            grant_period: GrantPeriod {
                issued_at: SystemTime::UNIX_EPOCH,
                expires_at: None,
            },
            connection_role: RemoteConnectionRole::Forward {
                forward_engine: live_engine.clone(),
                current_resume_token_hash: "current-live".to_string(),
                previous_resume_token_hash: None,
            },
        });
    remote_state
        .forward_registry
        .insert_away_connection(AwayForwardConnection {
            grant_token_hash: revoked_token_hash.clone(),
            current_resume_token_hash: "current-away".to_string(),
            previous_resume_token_hash: None,
            engine: away_engine.clone(),
            went_away_at: Instant::now(),
        });

    remote_state.close_connections_for_token_hashes(&[revoked_token_hash]);
    assert!(away_engine.is_closed());

    remote_state.handle_forward_connection_ended(
        41,
        live_engine.clone(),
        "current-live".to_string(),
        true,
    );
    assert!(live_engine.is_closed());
    assert!(remote_state.admitted_remote_connections.is_empty());
}

#[test]
fn a_goodbye_ended_forward_connection_closes_its_engine() {
    let forward_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
            .expect("the engine wake sockets create");
    let mut remote_state = build_no_remote_state();
    remote_state
        .admitted_remote_connections
        .push(AdmittedRemoteConnection {
            token_hash: "h".repeat(64),
            tcp_stream: build_forward_admission_stream(),
            remote_connection_id: 42,
            granted_identity: "ada".to_string(),
            has_whole_machine_grant: true,
            grant_period: GrantPeriod {
                issued_at: SystemTime::UNIX_EPOCH,
                expires_at: None,
            },
            connection_role: RemoteConnectionRole::Forward {
                forward_engine: forward_engine.clone(),
                current_resume_token_hash: "current-live".to_string(),
                previous_resume_token_hash: None,
            },
        });

    remote_state.handle_forward_connection_ended(
        42,
        forward_engine.clone(),
        "current-live".to_string(),
        false,
    );

    assert!(forward_engine.is_closed());
    assert!(remote_state.admitted_remote_connections.is_empty());
}

/// Admit one forward connection with a whole-machine grant secret and an
/// optional presented resume token.
fn admit_forward_with_return(
    remote_state: &mut RemoteState,
    token_store_path: &Path,
    granted_token: &ConnectionToken,
    presented_resume_token: Option<ConnectionToken>,
) -> ForwardAdmission {
    remote_state
        .admit_forward_connection(
            false,
            Some(token_store_path),
            ForwardCredential::GrantSecret(granted_token.clone()),
            presented_resume_token.map(|forward_resume_token| ForwardReturn {
                forward_resume_token,
                stream_resume: koshi_ipc::remote_wire::StreamResume::default(),
            }),
            build_forward_admission_stream(),
        )
        .expect("the whole-machine secret admits the forward connection")
}

#[test]
fn a_resume_token_presented_twice_with_lost_answers_still_takes_the_engine_back() {
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(runtime_directory.path());
    let granted_token = grant_token_for_test(&token_store_path, "ada", TokenScope::HostWide);
    let mut remote_state = build_no_remote_state();

    let first_admission =
        admit_forward_with_return(&mut remote_state, &token_store_path, &granted_token, None);
    let first_resume_token = first_admission.forward_resume_token.clone();
    let engine = first_admission.forward_engine.clone();
    remote_state.handle_forward_connection_ended(
        first_admission.remote_connection_id,
        first_admission.forward_engine.clone(),
        first_admission.current_resume_token_hash.clone(),
        true,
    );

    let second_admission = admit_forward_with_return(
        &mut remote_state,
        &token_store_path,
        &granted_token,
        Some(first_resume_token.clone()),
    );
    assert!(second_admission.has_matching_resume_entry);
    assert!(second_admission.forward_engine == engine);
    remote_state.handle_forward_connection_ended(
        second_admission.remote_connection_id,
        second_admission.forward_engine.clone(),
        second_admission.current_resume_token_hash.clone(),
        true,
    );

    let third_admission = admit_forward_with_return(
        &mut remote_state,
        &token_store_path,
        &granted_token,
        Some(first_resume_token.clone()),
    );
    assert!(third_admission.has_matching_resume_entry);
    assert!(third_admission.forward_engine == engine);
    remote_state.handle_forward_connection_ended(
        third_admission.remote_connection_id,
        third_admission.forward_engine.clone(),
        third_admission.current_resume_token_hash.clone(),
        true,
    );

    let fourth_admission = admit_forward_with_return(
        &mut remote_state,
        &token_store_path,
        &granted_token,
        Some(first_resume_token),
    );
    assert!(fourth_admission.has_matching_resume_entry);
    assert!(fourth_admission.forward_engine == engine);
}

#[test]
fn an_idle_window_that_passes_with_a_live_forward_connection_keeps_the_loop_running() {
    let runtime_directory = build_test_runtime_directory();
    let mut remote_state = build_no_remote_state();
    remote_state
        .admitted_remote_connections
        .push(AdmittedRemoteConnection {
            token_hash: "h".repeat(64),
            tcp_stream: build_forward_admission_stream(),
            remote_connection_id: 41,
            granted_identity: "ada".to_string(),
            has_whole_machine_grant: true,
            grant_period: GrantPeriod {
                issued_at: SystemTime::UNIX_EPOCH,
                expires_at: None,
            },
            connection_role: RemoteConnectionRole::Forward {
                forward_engine: ForwardStreamEngine::try_new(
                    ForwardStreamRole::Router,
                    connect_forward_end,
                )
                .expect("the engine wake sockets create"),
                current_resume_token_hash: "current-live".to_string(),
                previous_resume_token_hash: None,
            },
        });
    assert!(remote_state.has_live_forward_connection());
    assert!(!build_no_remote_state().has_live_forward_connection());

    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let held_runtime_directory = runtime_directory.path().to_path_buf();
    let loop_events_sender = router_events_sender.clone();
    let loop_thread = std::thread::spawn(move || {
        let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
        run_dispatch_loop(
            &held_runtime_directory,
            None,
            &build_test_executable_watch(),
            None,
            &loop_events_sender,
            &router_events_receiver,
            &Arc::new(RouterRequestGate::default()),
            TEST_IDLE_EXIT_DURATION,
            TEST_LIVENESS_CHECK_INTERVAL_DURATION,
            &mut router_sessions,
            &mut remote_state,
        )
    });

    std::thread::sleep(TEST_IDLE_EXIT_DURATION * 10);
    assert!(!loop_thread.is_finished());

    let _ = router_events_sender.send(RouterEvent::Admission(AdmissionAsk::RemoveConnection {
        remote_connection_id: 41,
    }));
    assert_eq!(join_dispatch_loop_thread(loop_thread), RouterExit::Idle);
}

#[test]
fn a_closed_matched_away_engine_admits_with_a_fresh_engine_as_a_first_dial() {
    let runtime_directory = build_test_runtime_directory();
    let token_store_path = resolve_token_store_path(runtime_directory.path());
    let granted_token = grant_token_for_test(&token_store_path, "ada", TokenScope::HostWide);
    let grant_token_hash = hash_connection_token(&granted_token);
    let resume_token = ConnectionToken::generate();
    let closed_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
            .expect("the engine wake sockets create");
    closed_engine.close_all();
    let mut remote_state = build_no_remote_state();
    remote_state
        .forward_registry
        .insert_away_connection(AwayForwardConnection {
            grant_token_hash,
            current_resume_token_hash: hash_connection_token(&resume_token),
            previous_resume_token_hash: None,
            engine: closed_engine.clone(),
            went_away_at: Instant::now(),
        });

    let forward_admission = admit_forward_with_return(
        &mut remote_state,
        &token_store_path,
        &granted_token,
        Some(resume_token),
    );

    assert!(!forward_admission.has_matching_resume_entry);
    assert!(forward_admission.forward_engine != closed_engine);
    let registered_connection = &remote_state.admitted_remote_connections[0];
    assert!(matches!(
        &registered_connection.connection_role,
        RemoteConnectionRole::Forward {
            previous_resume_token_hash: None,
            ..
        }
    ));
}

/// One recorded connection input with no streams, for the record tests.
fn build_record_test_connection_input() -> resume_record::RouterResumeConnectionInput {
    resume_record::RouterResumeConnectionInput {
        grant_token_hash: "a-grant-hash".to_string(),
        current_resume_token_hash: "aa-current-hash".to_string(),
        previous_resume_token_hash: Some("aa-previous-hash".to_string()),
        away_elapsed_ms: 5_000,
        carried: koshi_ipc::forward_stream::CarriedForwardConnection {
            role: koshi_ipc::forward_stream::ForwardStreamRole::Router,
            link_generation: 5,
            next_viewer_stream_id: 3,
            next_router_stream_id: 2,
            highest_viewer_open_stream_id: 1,
            highest_router_open_stream_id: 0,
            held_forwards: vec![(
                7,
                koshi_ipc::forward_stream::CarriedHeldForward::Connects {
                    connect_end: koshi_ipc::forward_stream::ForwardConnectEnd::Tcp {
                        host: "127.0.0.1".to_string(),
                        port: 5432,
                    },
                },
            )],
            streams: Vec::new(),
            dropped_stream_ids: Vec::new(),
        },
    }
}

#[test]
fn the_record_round_trips_registries() {
    let runtime_directory = build_test_runtime_directory();
    let record_path = resolve_router_resume_record_path(runtime_directory.path());
    let records = vec![resume_record::RecordedForwardRecord {
        forward_id: 7,
        direction: koshi_ipc::forward_stream::ForwardDirection::ViewerListen,
        bound_listen_end: koshi_ipc::forward_stream::ForwardListenEnd::Tcp {
            bind_address: None,
            port: 0,
        },
        connect_end: koshi_ipc::forward_stream::ForwardConnectEnd::Tcp {
            host: "127.0.0.1".to_string(),
            port: 5432,
        },
        grant_token_hash: "a-grant-hash".to_string(),
        away_elapsed_ms: 5_000,
        connection_index: 0,
    }];
    let file = resume_record::build_router_resume_file(
        resume_record::RouterProcessIdentity::find(std::process::id())
            .expect("this process's start time reads"),
        resume_record::RouterProcessIdentity::find(std::process::id())
            .expect("this process's start time reads"),
        10,
        records,
        vec![build_record_test_connection_input()],
        crate::forward_service::CarriedRouterListeners::default(),
        Vec::new(),
    );
    resume_record::write_router_resume_file(&record_path, &file).expect("the record writes");
    let outcome = resume_record::read_router_resume_record(&record_path).outcome;
    assert!(!record_path.exists(), "the record is deleted on read");
    let resume_record::RouterResumeReadOutcome::Parsed(parsed) = outcome else {
        panic!("the written record reads back parsed");
    };
    let token_store_path = write_active_grant_store(runtime_directory.path(), "a-grant-hash");
    let now = Instant::now();
    let (forward_registry, forward_records) =
        resume_record::rebuild_registries_from_resume(*parsed, now, Some(&token_store_path));

    let away_connections = forward_registry.list_away_connections();
    assert_eq!(away_connections.len(), 1);
    assert_eq!(away_connections[0].grant_token_hash, "a-grant-hash");
    assert_eq!(
        away_connections[0].current_resume_token_hash,
        "aa-current-hash"
    );
    assert_eq!(
        away_connections[0].previous_resume_token_hash.as_deref(),
        Some("aa-previous-hash")
    );
    assert_eq!(
        now.duration_since(away_connections[0].went_away_at),
        Duration::from_secs(5)
    );

    let record_rows = forward_records.list_records_for_carrying(now);
    assert_eq!(record_rows.len(), 1);
    assert_eq!(record_rows[0].forward_id, 7);
    assert_eq!(record_rows[0].away_elapsed_ms, 5_000);
    assert!(record_rows[0].carrier_engine == away_connections[0].engine);
    assert_eq!(forward_records.get_next_forward_id(), 10);
}

#[test]
fn a_router_listen_record_that_carries_no_listener_is_dropped() {
    let runtime_directory = build_test_runtime_directory();
    let record_path = resolve_router_resume_record_path(runtime_directory.path());
    let records = vec![resume_record::RecordedForwardRecord {
        forward_id: 7,
        direction: koshi_ipc::forward_stream::ForwardDirection::RouterListen,
        bound_listen_end: koshi_ipc::forward_stream::ForwardListenEnd::Tcp {
            bind_address: None,
            port: 8080,
        },
        connect_end: koshi_ipc::forward_stream::ForwardConnectEnd::Tcp {
            host: "127.0.0.1".to_string(),
            port: 5432,
        },
        grant_token_hash: "a-grant-hash".to_string(),
        away_elapsed_ms: 0,
        connection_index: 0,
    }];
    let file = resume_record::build_router_resume_file(
        resume_record::RouterProcessIdentity::find(std::process::id())
            .expect("this process's start time reads"),
        resume_record::RouterProcessIdentity::find(std::process::id())
            .expect("this process's start time reads"),
        10,
        records,
        vec![build_record_test_connection_input()],
        crate::forward_service::CarriedRouterListeners::default(),
        Vec::new(),
    );
    resume_record::write_router_resume_file(&record_path, &file).expect("the record writes");
    let resume_record::RouterResumeReadOutcome::Parsed(parsed) =
        resume_record::read_router_resume_record(&record_path).outcome
    else {
        panic!("the written record reads back parsed");
    };
    let token_store_path = write_active_grant_store(runtime_directory.path(), "a-grant-hash");
    let now = Instant::now();
    let (forward_registry, forward_records) =
        resume_record::rebuild_registries_from_resume(*parsed, now, Some(&token_store_path));

    let away_connections = forward_registry.list_away_connections();
    assert_eq!(away_connections.len(), 1);
    assert_eq!(forward_records.list_records_for_carrying(now).len(), 0);
    assert!(!away_connections[0].engine.is_holding_forward(7));
}

#[test]
fn no_record_starts_with_no_forward() {
    let runtime_directory = build_test_runtime_directory();
    let record_path = resolve_router_resume_record_path(runtime_directory.path());
    let outcome = resume_record::read_router_resume_record(&record_path).outcome;
    assert!(matches!(
        outcome,
        resume_record::RouterResumeReadOutcome::Absent
    ));
}

#[test]
fn a_restart_with_nothing_to_carry_builds_a_record_with_an_empty_body() {
    let remote_state = build_no_remote_state();
    let built = build_router_resume_for_restart(&remote_state, std::process::id());
    let resume_file = built.resume_file.expect("the carry builds a record");
    let own_start_millis =
        resume_record::process_start_unix_millis(std::process::id()).expect("own start time");
    assert_eq!(resume_file.reader_process_id, std::process::id());
    assert_eq!(
        resume_file.reader_process_start_time_unix_millis,
        own_start_millis
    );
    assert_eq!(resume_file.writer_process_id, std::process::id());
    assert_eq!(
        resume_file.writer_process_start_time_unix_millis,
        own_start_millis
    );
    assert_eq!(resume_file.carried_sockets, Vec::new());
    assert_eq!(
        resume_file.body,
        resume_record::RouterResumeBody {
            next_forward_id: remote_state.forward_records.get_next_forward_id(),
            records: Vec::new(),
            connections: Vec::new(),
            listeners: Vec::new(),
            session_folders: Vec::new(),
        }
    );
    assert!(built.kept_engines.is_empty());
}

#[cfg(unix)]
#[test]
fn a_record_of_another_process_is_deleted_and_touches_no_descriptor() {
    use std::os::fd::AsRawFd;
    let runtime_directory = build_test_runtime_directory();
    let record_path = resolve_router_resume_record_path(runtime_directory.path());
    let (mut sentinel_stream, mut peer_stream) =
        std::os::unix::net::UnixStream::pair().expect("the sentinel pair");
    let sentinel_descriptor = sentinel_stream.as_raw_fd();

    let mut connection_input = build_record_test_connection_input();
    connection_input
        .carried
        .streams
        .push(koshi_ipc::forward_stream::CarriedForwardStream {
            stream_id: 1,
            forward_id: 7,
            kept_bytes_base64: String::new(),
            granted_byte_count: 0,
            read_byte_count: 0,
            has_seen_end_of_input: false,
            queued_bytes_base64: String::new(),
            written_byte_count: 0,
            last_granted_byte_count: 0,
            peer_end_byte_count: None,
            has_delivered_end: false,
            open_state: koshi_ipc::forward_stream::CarriedStreamOpenState::Open {
                socket: koshi_ipc::forward_stream::CarriedSocket::UnixStream {
                    descriptor: sentinel_descriptor,
                    socket_kind: koshi_ipc::forward_stream::CarriedSocketKind::Unix,
                },
            },
        });
    let other_process_id = std::process::id().wrapping_add(1);
    let file = resume_record::build_router_resume_file(
        resume_record::RouterProcessIdentity {
            process_id: other_process_id,
            start_time_unix_millis: resume_record::process_start_unix_millis(std::process::id())
                .expect("this process's start time reads"),
        },
        resume_record::RouterProcessIdentity::find(std::process::id())
            .expect("this process's start time reads"),
        10,
        Vec::new(),
        vec![connection_input],
        crate::forward_service::CarriedRouterListeners::default(),
        Vec::new(),
    );
    resume_record::write_router_resume_file(&record_path, &file).expect("the record writes");

    let outcome = resume_record::read_router_resume_record(&record_path).outcome;
    assert!(matches!(
        outcome,
        resume_record::RouterResumeReadOutcome::Rejected
    ));
    assert!(!record_path.exists(), "the stale record is deleted");
    assert_stream_still_open(&mut sentinel_stream, &mut peer_stream);
}

#[cfg(unix)]
#[test]
fn a_record_whose_body_cannot_be_read_closes_every_carried_socket() {
    use std::os::fd::IntoRawFd;
    let runtime_directory = build_test_runtime_directory();
    let record_path = resolve_router_resume_record_path(runtime_directory.path());
    let (carried_stream, mut peer_stream) =
        std::os::unix::net::UnixStream::pair().expect("the carried pair");
    peer_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set the read timeout");
    let carried_descriptor = carried_stream.into_raw_fd();
    let own_start_millis =
        resume_record::process_start_unix_millis(std::process::id()).expect("own start time");
    let record_text = format!(
        "{{\"format\":1,\"reader_process_id\":{},\"reader_process_start_time_unix_millis\":{own_start_millis},\"carried_sockets\":[{{\"UnixStream\":{{\"descriptor\":{carried_descriptor},\"socket_kind\":\"Unix\"}}}}],\"body\":{{\"nope\":1}}}}",
        std::process::id()
    );
    std::fs::write(&record_path, record_text).expect("the bad record writes");

    let outcome = resume_record::read_router_resume_record(&record_path).outcome;
    assert!(matches!(
        outcome,
        resume_record::RouterResumeReadOutcome::Rejected
    ));
    assert!(!record_path.exists(), "the unreadable record is deleted");
    assert_peer_end_closed(&mut peer_stream);
}

#[cfg(unix)]
#[test]
fn a_restart_that_does_not_complete_rolls_the_carry_back_and_accepting_resumes() {
    let engine = koshi_ipc::forward_stream::ForwardStreamEngine::try_new(
        koshi_ipc::forward_stream::ForwardStreamRole::Router,
        koshi_ipc::forward_stream::connect_forward_end,
    )
    .expect("the engine creates");
    let listen_end = koshi_ipc::forward_stream::ForwardListenEnd::Tcp {
        bind_address: Some("127.0.0.1".to_string()),
        port: 0,
    };
    let bound_listener = koshi_ipc::forward_listen::bind_forward_listen_end(&listen_end)
        .expect("bind the router listener");
    let filled_listen_end =
        koshi_ipc::forward_listen::fill_bound_listen_port(&listen_end, &bound_listener);
    let koshi_ipc::forward_stream::ForwardListenEnd::Tcp {
        port: listener_port,
        ..
    } = filled_listen_end
    else {
        panic!("a tcp listen end fills its port");
    };
    let shared_listener = std::sync::Arc::new(std::sync::Mutex::new(
        crate::forward_service::RouterListenerShared {
            forward_id: 1,
            engine: engine.clone(),
            signal: koshi_ipc::forward_listen::ForwardListenerSignal::new(),
            paused_listener_sources: Vec::new(),
            paused_pending_sockets: Vec::new(),
        },
    ));
    crate::forward_service::spawn_router_accept_threads(&shared_listener, bound_listener);
    let mut forward_records = ForwardRecordRegistry::new();
    forward_records.insert_carried_record(crate::forward_service::ForwardRecord {
        forward_id: 1,
        direction: koshi_ipc::forward_stream::ForwardDirection::RouterListen,
        bound_listen_end: filled_listen_end,
        connect_end: koshi_ipc::forward_stream::ForwardConnectEnd::Tcp {
            host: "127.0.0.1".to_string(),
            port: 9,
        },
        grant_token_hash: "a-grant-hash".to_string(),
        carrier_engine: engine.clone(),
        away_since: Some(Instant::now()),
        router_listener: Some(std::sync::Arc::clone(&shared_listener)),
    });
    forward_records.set_next_forward_id(2);
    let mut forward_registry = ForwardConnectionRegistry::new();
    forward_registry.insert_away_connection(AwayForwardConnection {
        grant_token_hash: "a-grant-hash".to_string(),
        current_resume_token_hash: "aa-current".to_string(),
        previous_resume_token_hash: None,
        engine: engine.clone(),
        went_away_at: Instant::now(),
    });
    let mut remote_state = build_no_remote_state();
    remote_state.forward_records = forward_records;
    remote_state.forward_registry = forward_registry;
    let _first_client =
        std::net::TcpStream::connect(("127.0.0.1", listener_port)).expect("connect first client");

    let runtime_directory = build_test_runtime_directory();
    let record_path = resolve_router_resume_record_path(runtime_directory.path());
    let BuiltRouterResumeForRestart {
        resume_file,
        kept_engines,
    } = build_router_resume_for_restart(&remote_state, std::process::id());
    let Some(resume_file) = resume_file else {
        panic!("the carry builds a record");
    };
    resume_record::write_router_resume_file(&record_path, &resume_file).expect("record writes");
    let carried_descriptors: Vec<i32> = resume_file
        .carried_sockets
        .iter()
        .flat_map(|carried_socket| carried_socket.list_unix_descriptors())
        .collect();
    assert_ne!(carried_descriptors.len(), 0);
    for descriptor in &carried_descriptors {
        // SAFETY: `F_GETFD` reads no memory.
        let descriptor_flags = unsafe { libc::fcntl(*descriptor, libc::F_GETFD) };
        assert_eq!(
            descriptor_flags & libc::FD_CLOEXEC,
            0,
            "the carry clears it"
        );
    }

    roll_back_router_carry(&resume_file.carried_sockets, &record_path, &kept_engines);
    remote_state.forward_records.resume_all_router_accepting();
    for descriptor in &carried_descriptors {
        // SAFETY: `F_GETFD` reads no memory.
        let descriptor_flags = unsafe { libc::fcntl(*descriptor, libc::F_GETFD) };
        assert_eq!(
            descriptor_flags & libc::FD_CLOEXEC,
            libc::FD_CLOEXEC,
            "the roll-back puts close-on-exec back"
        );
    }
    assert!(!record_path.exists(), "the roll-back deletes the record");

    // The resumed accept thread runs again: it takes the client, holds it
    // while the record's connection is away, and hands it and its source
    // back at the next pause.
    let held_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        remote_state.forward_records.pause_all_router_accepting();
        remote_state
            .forward_records
            .wait_until_router_accepting_paused();
        let (held_connection_count, handed_back_source_count) = {
            let shared = shared_listener.lock().expect("the shared listener");
            (
                shared.paused_pending_sockets.len(),
                shared.paused_listener_sources.len(),
            )
        };
        if held_connection_count == 1 && handed_back_source_count == 1 {
            break;
        }
        assert!(
            Instant::now() < held_deadline,
            "the resumed listener holds the client"
        );
        remote_state.forward_records.resume_all_router_accepting();
    }
    let signal = shared_listener
        .lock()
        .expect("the shared listener")
        .signal
        .clone();
    signal.request_stop();
}

#[cfg(unix)]
#[test]
fn a_record_that_does_not_parse_closes_no_descriptor() {
    use std::io::Read as _;
    use std::os::fd::AsRawFd;
    let runtime_directory = build_test_runtime_directory();
    let record_path = resolve_router_resume_record_path(runtime_directory.path());
    let (held_end, mut peer_end) = std::os::unix::net::UnixStream::pair().expect("the held pair");
    peer_end
        .set_nonblocking(true)
        .expect("the peer end reads without waiting");
    let carried_socket = koshi_ipc::forward_stream::CarriedSocket::UnixStream {
        descriptor: held_end.as_raw_fd(),
        socket_kind: koshi_ipc::forward_stream::CarriedSocketKind::Unix,
    };
    let record_text = serde_json::json!({
        "format": 1,
        "reader_process_id": 5000,
        "reader_process_start_time_unix_millis": 0,
        "carried_sockets": [carried_socket],
    })
    .to_string();
    std::fs::write(&record_path, record_text).expect("the damaged record writes");

    let outcome = resume_record::read_router_resume_record(&record_path).outcome;
    assert!(matches!(
        outcome,
        resume_record::RouterResumeReadOutcome::Rejected
    ));
    assert!(!record_path.exists(), "the damaged record is deleted");
    let mut peer_buffer = [0u8; 1];
    assert_eq!(
        peer_end
            .read(&mut peer_buffer)
            .expect_err("the held end stays open")
            .kind(),
        std::io::ErrorKind::WouldBlock
    );
    drop(held_end);
}

#[test]
fn a_restart_keeps_every_carried_connection_of_one_grant() {
    let runtime_directory = build_test_runtime_directory();
    let record_path = resolve_router_resume_record_path(runtime_directory.path());
    let carried_connection_count =
        crate::forward_service::MAX_AWAY_FORWARD_CONNECTION_COUNT_PER_GRANT + 1;
    let file = resume_record::build_router_resume_file(
        resume_record::RouterProcessIdentity::find(std::process::id())
            .expect("this process's start time reads"),
        resume_record::RouterProcessIdentity::find(std::process::id())
            .expect("this process's start time reads"),
        1,
        Vec::new(),
        (0..carried_connection_count)
            .map(|_| build_record_test_connection_input())
            .collect(),
        crate::forward_service::CarriedRouterListeners::default(),
        Vec::new(),
    );
    resume_record::write_router_resume_file(&record_path, &file).expect("the record writes");
    let resume_record::RouterResumeReadOutcome::Parsed(parsed) =
        resume_record::read_router_resume_record(&record_path).outcome
    else {
        panic!("the written record reads back parsed");
    };
    let token_store_path = write_active_grant_store(runtime_directory.path(), "a-grant-hash");
    let (forward_registry, _forward_records) = resume_record::rebuild_registries_from_resume(
        *parsed,
        Instant::now(),
        Some(&token_store_path),
    );
    assert_eq!(
        forward_registry.list_away_connections().len(),
        carried_connection_count
    );
}

/// Write a token store holding one standing host-wide grant whose token
/// hash is `grant_token_hash`. Returns the store path.
fn write_active_grant_store(directory: &std::path::Path, grant_token_hash: &str) -> PathBuf {
    let token_store = koshi_ipc::remote_tokens::TokenStore {
        store_format: koshi_ipc::remote_tokens::TOKEN_STORE_FORMAT,
        token_records: vec![koshi_ipc::remote_tokens::TokenRecord {
            identity: "viewer".to_string(),
            token_hash: grant_token_hash.to_string(),
            scope: koshi_ipc::remote_tokens::TokenScope::HostWide,
            issued_at: std::time::SystemTime::now(),
            expires_at: None,
            last_used_at: None,
            revoked_at: None,
        }],
        invite_records: Vec::new(),
    };
    let store_path = directory.join("tokens");
    std::fs::write(
        &store_path,
        serde_json::to_string(&token_store).expect("the store serializes"),
    )
    .expect("the store writes");
    store_path
}

/// Write one simple record (one connection, one viewer-listen record) and
/// read it back parsed.
fn write_and_read_simple_record(
    runtime_directory: &std::path::Path,
) -> resume_record::ParsedRouterResume {
    let record_path = resolve_router_resume_record_path(runtime_directory);
    let file = resume_record::build_router_resume_file(
        resume_record::RouterProcessIdentity::find(std::process::id())
            .expect("this process's start time reads"),
        resume_record::RouterProcessIdentity::find(std::process::id())
            .expect("this process's start time reads"),
        8,
        vec![resume_record::RecordedForwardRecord {
            forward_id: 7,
            direction: koshi_ipc::forward_stream::ForwardDirection::ViewerListen,
            bound_listen_end: koshi_ipc::forward_stream::ForwardListenEnd::Tcp {
                bind_address: None,
                port: 0,
            },
            connect_end: koshi_ipc::forward_stream::ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: 5432,
            },
            grant_token_hash: "a-grant-hash".to_string(),
            away_elapsed_ms: 0,
            connection_index: 0,
        }],
        vec![build_record_test_connection_input()],
        crate::forward_service::CarriedRouterListeners::default(),
        Vec::new(),
    );
    resume_record::write_router_resume_file(&record_path, &file).expect("the record writes");
    let outcome = resume_record::read_router_resume_record(&record_path).outcome;
    let resume_record::RouterResumeReadOutcome::Parsed(parsed) = outcome else {
        panic!("the simple record reads back parsed");
    };
    *parsed
}

#[test]
fn a_carried_connection_without_a_store_path_is_dropped() {
    let runtime_directory = build_test_runtime_directory();
    let parsed = write_and_read_simple_record(runtime_directory.path());
    let (forward_registry, forward_records) =
        resume_record::rebuild_registries_from_resume(parsed, Instant::now(), None);
    assert_eq!(forward_registry.list_away_connections().len(), 0);
    assert_eq!(
        forward_records
            .list_records_for_carrying(Instant::now())
            .len(),
        0
    );
}

#[test]
fn a_carried_connection_under_an_unreadable_store_is_dropped() {
    let runtime_directory = build_test_runtime_directory();
    let parsed = write_and_read_simple_record(runtime_directory.path());
    let unreadable_store_path = runtime_directory.path().join("tokens");
    let (forward_registry, forward_records) = resume_record::rebuild_registries_from_resume(
        parsed,
        Instant::now(),
        Some(&unreadable_store_path),
    );
    assert_eq!(forward_registry.list_away_connections().len(), 0);
    assert_eq!(
        forward_records
            .list_records_for_carrying(Instant::now())
            .len(),
        0
    );
}

#[cfg(unix)]
#[test]
fn a_record_whose_start_time_differs_is_deleted_and_touches_no_descriptor() {
    use std::os::fd::AsRawFd;
    let runtime_directory = build_test_runtime_directory();
    let record_path = resolve_router_resume_record_path(runtime_directory.path());
    let (mut sentinel_stream, mut peer_stream) =
        std::os::unix::net::UnixStream::pair().expect("the sentinel pair");
    let sentinel_descriptor = sentinel_stream.as_raw_fd();
    let own_start_millis =
        resume_record::process_start_unix_millis(std::process::id()).expect("own start time");
    let mut connection_input = build_record_test_connection_input();
    connection_input
        .carried
        .streams
        .push(koshi_ipc::forward_stream::CarriedForwardStream {
            stream_id: 1,
            forward_id: 7,
            kept_bytes_base64: String::new(),
            granted_byte_count: 0,
            read_byte_count: 0,
            has_seen_end_of_input: false,
            queued_bytes_base64: String::new(),
            written_byte_count: 0,
            last_granted_byte_count: 0,
            peer_end_byte_count: None,
            has_delivered_end: false,
            open_state: koshi_ipc::forward_stream::CarriedStreamOpenState::Open {
                socket: koshi_ipc::forward_stream::CarriedSocket::UnixStream {
                    descriptor: sentinel_descriptor,
                    socket_kind: koshi_ipc::forward_stream::CarriedSocketKind::Unix,
                },
            },
        });
    let file = resume_record::build_router_resume_file(
        resume_record::RouterProcessIdentity {
            process_id: std::process::id(),
            start_time_unix_millis: own_start_millis + 1000,
        },
        resume_record::RouterProcessIdentity::find(std::process::id())
            .expect("this process's start time reads"),
        10,
        Vec::new(),
        vec![connection_input],
        crate::forward_service::CarriedRouterListeners::default(),
        Vec::new(),
    );
    resume_record::write_router_resume_file(&record_path, &file).expect("the record writes");
    let outcome = resume_record::read_router_resume_record(&record_path).outcome;
    assert!(matches!(
        outcome,
        resume_record::RouterResumeReadOutcome::Rejected
    ));
    assert!(!record_path.exists(), "the stale-start record is deleted");
    assert_stream_still_open(&mut sentinel_stream, &mut peer_stream);
}

#[cfg(unix)]
#[test]
fn a_record_naming_a_regular_file_leaves_it_open() {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    let runtime_directory = build_test_runtime_directory();
    let record_path = resolve_router_resume_record_path(runtime_directory.path());
    let regular_file = std::fs::File::create(runtime_directory.path().join("regular-file"))
        .expect("the regular file");
    let regular_descriptor = regular_file.as_raw_fd();
    let own_start_millis =
        resume_record::process_start_unix_millis(std::process::id()).expect("own start time");
    let record_text = serde_json::json!({
        "format": 1,
        "reader_process_id": std::process::id(),
        "reader_process_start_time_unix_millis": own_start_millis,
        "carried_sockets": [
            {"UnixStream": {"descriptor": regular_descriptor, "socket_kind": "Unix"}}
        ],
        "body": {
            "next_forward_id": 8,
            "records": [],
            "connections": [{
                "grant_token_hash": "a-grant-hash",
                "current_resume_token_hash": "aa-current-hash",
                "previous_resume_token_hash": null,
                "away_elapsed_ms": 0,
                "role": "Router",
                "link_generation": 1,
                "next_viewer_stream_id": 3,
                "next_router_stream_id": 2,
                "highest_viewer_open_stream_id": 1,
                "highest_router_open_stream_id": 0,
                "held_forwards": [],
                "streams": [{
                    "stream_id": 1,
                    "forward_id": 7,
                    "open_state": {"Open": {"socket_index": 0}},
                    "kept_bytes_base64": "",
                    "granted_byte_count": 0,
                    "read_byte_count": 0,
                    "has_seen_end_of_input": false,
                    "queued_bytes_base64": "",
                    "written_byte_count": 0,
                    "last_granted_byte_count": 0,
                    "peer_end_byte_count": null,
                    "has_delivered_end": false
                }]
            }],
            "listeners": [],
            "session_folders": []
        }
    })
    .to_string();
    std::fs::write(&record_path, record_text).expect("the record writes");
    let outcome = resume_record::read_router_resume_record(&record_path).outcome;
    let resume_record::RouterResumeReadOutcome::Parsed(parsed) = outcome else {
        panic!("the crafted record reads back parsed");
    };
    let token_store_path = write_active_grant_store(runtime_directory.path(), "a-grant-hash");
    let (forward_registry, _forward_records) = resume_record::rebuild_registries_from_resume(
        *parsed,
        Instant::now(),
        Some(&token_store_path),
    );
    assert_eq!(forward_registry.list_away_connections().len(), 1);
    let open_file_metadata = regular_file
        .metadata()
        .expect("the regular file stays open");
    let path_metadata = std::fs::metadata(runtime_directory.path().join("regular-file"))
        .expect("the regular file exists");
    assert_eq!(
        (open_file_metadata.dev(), open_file_metadata.ino()),
        (path_metadata.dev(), path_metadata.ino()),
        "a descriptor that fails validation is not closed"
    );
}

#[cfg(unix)]
#[test]
fn a_newer_format_record_closes_every_socket_it_lists() {
    use std::os::fd::IntoRawFd;
    let runtime_directory = build_test_runtime_directory();
    let record_path = resolve_router_resume_record_path(runtime_directory.path());
    let (carried_stream, mut peer_stream) =
        std::os::unix::net::UnixStream::pair().expect("the carried pair");
    peer_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set the read timeout");
    let carried_descriptor = carried_stream.into_raw_fd();
    let own_start_millis =
        resume_record::process_start_unix_millis(std::process::id()).expect("own start time");
    let record_text = serde_json::json!({
        "format": 2,
        "reader_process_id": std::process::id(),
        "reader_process_start_time_unix_millis": own_start_millis,
        "future_field": true,
        "carried_sockets": [
            {"UnixStream": {"descriptor": carried_descriptor, "socket_kind": "Unix"}}
        ],
        "body": {}
    })
    .to_string();
    std::fs::write(&record_path, record_text).expect("the newer record writes");
    let outcome = resume_record::read_router_resume_record(&record_path).outcome;
    assert!(matches!(
        outcome,
        resume_record::RouterResumeReadOutcome::Rejected
    ));
    assert!(!record_path.exists(), "the newer record is deleted");
    assert_peer_end_closed(&mut peer_stream);
}

#[cfg(unix)]
#[test]
fn an_abandoned_listener_socket_is_listed_last_and_closed_by_the_reader() {
    use std::os::fd::IntoRawFd;
    let runtime_directory = build_test_runtime_directory();
    let record_path = resolve_router_resume_record_path(runtime_directory.path());
    let (abandoned_stream, mut peer_stream) =
        std::os::unix::net::UnixStream::pair().expect("the abandoned pair");
    peer_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set the read timeout");
    let abandoned_descriptor = abandoned_stream.into_raw_fd();
    let abandoned_socket = koshi_ipc::forward_stream::CarriedSocket::UnixStream {
        descriptor: abandoned_descriptor,
        socket_kind: koshi_ipc::forward_stream::CarriedSocketKind::Unix,
    };
    let file = resume_record::build_router_resume_file(
        resume_record::RouterProcessIdentity::find(std::process::id())
            .expect("this process's start time reads"),
        resume_record::RouterProcessIdentity::find(std::process::id())
            .expect("this process's start time reads"),
        1,
        Vec::new(),
        vec![build_record_test_connection_input()],
        crate::forward_service::CarriedRouterListeners {
            listeners: Vec::new(),
            abandoned_sockets: vec![abandoned_socket.clone()],
        },
        Vec::new(),
    );
    assert_eq!(file.carried_sockets.last(), Some(&abandoned_socket));
    resume_record::write_router_resume_file(&record_path, &file).expect("the record writes");
    let outcome = resume_record::read_router_resume_record(&record_path).outcome;
    let resume_record::RouterResumeReadOutcome::Parsed(parsed) = outcome else {
        panic!("the written record reads back parsed");
    };
    let token_store_path = write_active_grant_store(runtime_directory.path(), "a-grant-hash");
    let (forward_registry, _forward_records) = resume_record::rebuild_registries_from_resume(
        *parsed,
        Instant::now(),
        Some(&token_store_path),
    );
    assert_eq!(forward_registry.list_away_connections().len(), 1);
    assert_peer_end_closed(&mut peer_stream);
}

/// Assert that the other end of `peer_stream` is closed: a read sees end of
/// input. The caller sets the read timeout of `peer_stream` while both ends
/// stand open.
#[cfg(unix)]
fn assert_peer_end_closed(peer_stream: &mut std::os::unix::net::UnixStream) {
    use std::io::Read as _;
    let mut read_buffer = [0u8; 1];
    let read_byte_count = peer_stream
        .read(&mut read_buffer)
        .expect("the peer end reads");
    assert_eq!(read_byte_count, 0, "the other end is closed");
}

/// Assert that `sentinel_stream` still names its open socket: one byte
/// written to it arrives at `peer_stream`.
#[cfg(unix)]
fn assert_stream_still_open(
    sentinel_stream: &mut std::os::unix::net::UnixStream,
    peer_stream: &mut std::os::unix::net::UnixStream,
) {
    use std::io::{Read as _, Write as _};
    sentinel_stream
        .write_all(b"s")
        .expect("the sentinel stream writes");
    peer_stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set the read timeout");
    let mut read_buffer = [0u8; 1];
    peer_stream
        .read_exact(&mut read_buffer)
        .expect("the byte arrives");
    assert_eq!(&read_buffer, b"s");
}

/// Duplicate every carried Unix descriptor in the record at `record_path`
/// and rewrite its numbers to the duplicates. A one-process carry test
/// imports numbers the old image still owns; duplicates give the rebuild
/// numbers of its own to close.
#[cfg(unix)]
fn duplicate_carried_descriptors_in_record_file(record_path: &std::path::Path) {
    let record_text = std::fs::read_to_string(record_path).expect("read the record");
    let mut record_value: serde_json::Value =
        serde_json::from_str(&record_text).expect("the record parses");
    let carried_sockets = record_value
        .get_mut("carried_sockets")
        .and_then(|sockets| sockets.as_array_mut())
        .expect("the carried sockets list");
    for carried_socket in carried_sockets.iter_mut() {
        for variant_name in ["UnixStream", "UnixListener"] {
            if let Some(variant) = carried_socket.get_mut(variant_name) {
                let descriptor = variant
                    .get("descriptor")
                    .and_then(|descriptor| descriptor.as_i64())
                    .expect("the descriptor number")
                    as libc::c_int;
                // SAFETY: `dup` returns a new descriptor for the same open
                // file, or -1 on failure.
                let duplicated_descriptor = unsafe { libc::dup(descriptor) };
                assert!(
                    duplicated_descriptor >= 0,
                    "the carried descriptor duplicates"
                );
                variant["descriptor"] = serde_json::json!(duplicated_descriptor);
            }
        }
    }
    std::fs::write(
        record_path,
        serde_json::to_string(&record_value).expect("the rewritten record serializes"),
    )
    .expect("the rewritten record writes");
}

#[test]
fn a_connection_accepted_while_away_and_one_arriving_during_the_pause_survive_a_carry() {
    use koshi_ipc::forward_stream::{
        decode_forward_data_frame, ForwardControlFrame, ForwardStreamEngine, ForwardStreamRole,
    };
    use koshi_ipc::transport::ReceivedFrame;
    use std::io::Write as _;

    // The router engine, holding forward 1 as its listener, on a raw link
    // to a peer speaking register frames.
    let engine = ForwardStreamEngine::try_new(
        ForwardStreamRole::Router,
        koshi_ipc::forward_stream::connect_forward_end,
    )
    .expect("the engine creates");
    engine.set_forward_control_handler(std::sync::Arc::new(|_engine, ask| match ask {
        koshi_ipc::forward_stream::ForwardControlAskRequest::Register { listen_end, .. } => {
            koshi_ipc::forward_stream::ForwardControlAnswer::Registered {
                forward_id: 1,
                bound_listen_end: listen_end,
            }
        }
        koshi_ipc::forward_stream::ForwardControlAskRequest::List => {
            koshi_ipc::forward_stream::ForwardControlAnswer::Listed(Vec::new())
        }
        koshi_ipc::forward_stream::ForwardControlAskRequest::Close(_) => {
            koshi_ipc::forward_stream::ForwardControlAnswer::Closed(Vec::new())
        }
    }));
    let build_tcp_pair = || {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the pair listener");
        let address = listener.local_addr().expect("the pair address");
        let client_stream = std::net::TcpStream::connect(address).expect("connect the pair");
        let (accepted_stream, _) = listener.accept().expect("accept the pair");
        (client_stream, accepted_stream)
    };
    let (engine_link_stream, peer_link_stream) = build_tcp_pair();
    let claimed_generation = engine.claim_link_generation().expect("claim");
    let (engine_reader, engine_writer) = build_tcp_link_halves(&engine_link_stream);
    engine
        .attach_link(claimed_generation, engine_reader, engine_writer)
        .expect("the engine link attaches");
    let (mut peer_reader, mut peer_writer) = build_tcp_link_halves(&peer_link_stream);
    let listen_end = koshi_ipc::forward_stream::ForwardListenEnd::Tcp {
        bind_address: Some("127.0.0.1".to_string()),
        port: 0,
    };
    peer_writer
        .send(&ForwardControlFrame::RegisterForward {
            registration_id: 1,
            direction: koshi_ipc::forward_stream::ForwardDirection::RouterListen,
            listen_end: listen_end.clone(),
            connect_end: koshi_ipc::forward_stream::ForwardConnectEnd::Tcp {
                host: "127.0.0.1".to_string(),
                port: 9,
            },
        })
        .expect("send the register ask");
    let answer_frame = loop {
        match peer_reader
            .recv_message_or_binary::<ForwardControlFrame>()
            .expect("read the register answer")
        {
            ReceivedFrame::Message(frame) => break frame,
            ReceivedFrame::Binary(_) => continue,
        }
    };
    assert_eq!(
        answer_frame,
        ForwardControlFrame::ForwardRegistered {
            registration_id: 1,
            forward_id: 1,
            bound_listen_end: listen_end.clone(),
        }
    );
    assert!(engine.is_holding_forward(1));

    // The router listener record for forward 1, with live accept threads.
    let bound_listener = koshi_ipc::forward_listen::bind_forward_listen_end(&listen_end)
        .expect("bind the router listener");
    let filled_listen_end =
        koshi_ipc::forward_listen::fill_bound_listen_port(&listen_end, &bound_listener);
    let koshi_ipc::forward_stream::ForwardListenEnd::Tcp {
        port: listener_port,
        ..
    } = filled_listen_end
    else {
        panic!("a tcp listen end fills its port");
    };
    let shared_listener = std::sync::Arc::new(std::sync::Mutex::new(
        crate::forward_service::RouterListenerShared {
            forward_id: 1,
            engine: engine.clone(),
            signal: koshi_ipc::forward_listen::ForwardListenerSignal::new(),
            paused_listener_sources: Vec::new(),
            paused_pending_sockets: Vec::new(),
        },
    ));
    // The link drops. The first connection arrives while no link stands:
    // its accept thread holds it unopened, with its bytes.
    peer_link_stream
        .shutdown(std::net::Shutdown::Both)
        .expect("cut the first link");
    engine.wait_for_link_drop(claimed_generation);
    let (mut first_client, first_accepted_stream) = build_tcp_pair();
    first_client
        .write_all(b"pending-through-carry")
        .expect("write from the first client");
    crate::forward_service::spawn_router_accept_threads_from_sources(
        &shared_listener,
        bound_listener.into_accept_sources(),
        vec![koshi_ipc::forward_listen::PendingAcceptedSocket::Accepted(
            koshi_ipc::forward_listen::AcceptedForwardSocket::Tcp(first_accepted_stream),
        )],
    );
    let held_listener = std::sync::Arc::clone(&shared_listener);
    let mut forward_records = ForwardRecordRegistry::new();
    forward_records.insert_carried_record(crate::forward_service::ForwardRecord {
        forward_id: 1,
        direction: koshi_ipc::forward_stream::ForwardDirection::RouterListen,
        bound_listen_end: filled_listen_end,
        connect_end: koshi_ipc::forward_stream::ForwardConnectEnd::Tcp {
            host: "127.0.0.1".to_string(),
            port: 9,
        },
        grant_token_hash: "a-grant-hash".to_string(),
        carrier_engine: engine.clone(),
        away_since: None,
        router_listener: Some(shared_listener),
    });
    forward_records.set_next_forward_id(2);
    let mut forward_registry = ForwardConnectionRegistry::new();
    forward_registry.insert_away_connection(AwayForwardConnection {
        grant_token_hash: "a-grant-hash".to_string(),
        current_resume_token_hash: "aa-current".to_string(),
        previous_resume_token_hash: None,
        engine: engine.clone(),
        went_away_at: Instant::now(),
    });
    let mut remote_state = build_no_remote_state();
    remote_state.forward_records = forward_records;
    remote_state.forward_registry = forward_registry;

    // Pause accepting: the accept thread hands back the held first
    // connection. Then connect a second connection, which waits in the
    // kernel accept queue of the paused listener source.
    remote_state.forward_records.pause_all_router_accepting();
    remote_state
        .forward_records
        .wait_until_router_accepting_paused();
    assert_eq!(
        held_listener
            .lock()
            .expect("the listener state locks")
            .paused_pending_sockets
            .len(),
        1
    );
    let mut second_client =
        std::net::TcpStream::connect(("127.0.0.1", listener_port)).expect("connect second client");
    second_client
        .write_all(b"queued-through-carry")
        .expect("write from the second client");

    let runtime_directory = build_test_runtime_directory();
    let record_path = resolve_router_resume_record_path(runtime_directory.path());
    let built_resume = build_router_resume_for_restart(&remote_state, std::process::id());
    let Some(resume_file) = built_resume.resume_file else {
        panic!("the carry builds a record");
    };
    resume_record::write_router_resume_file(&record_path, &resume_file).expect("record writes");
    #[cfg(unix)]
    duplicate_carried_descriptors_in_record_file(&record_path);
    let outcome = resume_record::read_router_resume_record(&record_path).outcome;
    let resume_record::RouterResumeReadOutcome::Parsed(parsed) = outcome else {
        panic!("the carry record reads back parsed");
    };
    let token_store_path = write_active_grant_store(runtime_directory.path(), "a-grant-hash");
    let (forward_registry, forward_records) = resume_record::rebuild_registries_from_resume(
        *parsed,
        Instant::now(),
        Some(&token_store_path),
    );
    assert_eq!(forward_registry.list_away_connections().len(), 1);
    assert_eq!(
        forward_records
            .list_records_for_carrying(Instant::now())
            .len(),
        1
    );
    let imported_engine = forward_registry.list_away_connections()[0].engine.clone();

    // Return: a fresh link to the imported engine. It offers both pending
    // connections as streams; each carries its client's bytes.
    let (imported_link_stream, peer_link_stream) = build_tcp_pair();
    let claimed_generation = imported_engine
        .claim_link_generation()
        .expect("claim the imported engine");
    let (engine_reader, engine_writer) = build_tcp_link_halves(&imported_link_stream);
    imported_engine
        .attach_link(claimed_generation, engine_reader, engine_writer)
        .expect("the imported link attaches");
    let (mut peer_reader, mut peer_writer) = build_tcp_link_halves(&peer_link_stream);
    peer_reader.set_deadline(Some(Instant::now() + Duration::from_secs(15)));
    peer_writer.set_deadline(Some(Instant::now() + Duration::from_secs(15)));
    let mut opened_stream_ids: Vec<u32> = Vec::new();
    let mut received_payloads: Vec<Vec<u8>> = Vec::new();
    let receive_deadline = Instant::now() + Duration::from_secs(15);
    while received_payloads.len() < 2 {
        assert!(
            Instant::now() < receive_deadline,
            "both pending connections never arrived: streams {opened_stream_ids:?}, payloads {received_payloads:?}"
        );
        match peer_reader
            .recv_message_or_binary::<ForwardControlFrame>()
            .expect("read the imported link")
        {
            ReceivedFrame::Message(ForwardControlFrame::OpenStream {
                stream_id,
                forward_id,
            }) => {
                assert_eq!(forward_id, 1);
                opened_stream_ids.push(stream_id);
                peer_writer
                    .send(&ForwardControlFrame::StreamOpened { stream_id })
                    .expect("answer the open");
            }
            ReceivedFrame::Message(_) => {}
            ReceivedFrame::Binary(frame_payload) => {
                if frame_payload.is_empty() {
                    continue;
                }
                let data_frame = decode_forward_data_frame(frame_payload).expect("a data frame");
                received_payloads.push(data_frame.get_data_bytes().to_vec());
            }
        }
    }
    received_payloads.sort();
    assert_eq!(
        received_payloads,
        vec![
            b"pending-through-carry".to_vec(),
            b"queued-through-carry".to_vec(),
        ]
    );
    assert_eq!(opened_stream_ids.len(), 2);
    opened_stream_ids.sort_unstable();
    assert_eq!(opened_stream_ids, vec![2, 4]);
    imported_engine.close_all();
    engine.close_all();
}

#[cfg(windows)]
#[test]
fn a_record_another_router_wrote_names_that_router_as_the_previous_router() {
    let runtime_directory = build_test_runtime_directory();
    let record_path = resolve_router_resume_record_path(runtime_directory.path());
    let file = resume_record::build_router_resume_file(
        resume_record::RouterProcessIdentity::find(std::process::id())
            .expect("this process's start time reads"),
        resume_record::RouterProcessIdentity {
            process_id: 5000,
            start_time_unix_millis: 0,
        },
        1,
        Vec::new(),
        Vec::new(),
        crate::forward_service::CarriedRouterListeners::default(),
        Vec::new(),
    );
    resume_record::write_router_resume_file(&record_path, &file).expect("the record writes");
    let router_resume_read = resume_record::read_router_resume_record(&record_path);
    assert_eq!(
        router_resume_read.previous_router_process,
        Some(resume_record::RouterProcessIdentity {
            process_id: 5000,
            start_time_unix_millis: 0,
        })
    );
    assert!(matches!(
        router_resume_read.outcome,
        resume_record::RouterResumeReadOutcome::Parsed(_)
    ));
}

#[cfg(windows)]
#[test]
fn a_record_this_process_wrote_names_no_previous_router() {
    let runtime_directory = build_test_runtime_directory();
    let record_path = resolve_router_resume_record_path(runtime_directory.path());
    let own_start_millis =
        resume_record::process_start_unix_millis(std::process::id()).expect("own start time");
    let file = resume_record::build_router_resume_file(
        resume_record::RouterProcessIdentity {
            process_id: std::process::id(),
            start_time_unix_millis: own_start_millis,
        },
        resume_record::RouterProcessIdentity {
            process_id: std::process::id(),
            start_time_unix_millis: own_start_millis,
        },
        1,
        Vec::new(),
        Vec::new(),
        crate::forward_service::CarriedRouterListeners::default(),
        Vec::new(),
    );
    resume_record::write_router_resume_file(&record_path, &file).expect("the record writes");
    let router_resume_read = resume_record::read_router_resume_record(&record_path);
    assert_eq!(router_resume_read.previous_router_process, None);
}

#[cfg(windows)]
#[test]
fn a_record_of_a_newer_format_still_names_its_previous_router() {
    let runtime_directory = build_test_runtime_directory();
    let record_path = resolve_router_resume_record_path(runtime_directory.path());
    let own_start_millis =
        resume_record::process_start_unix_millis(std::process::id()).expect("own start time");
    let record_text = serde_json::json!({
        "format": 2,
        "reader_process_id": std::process::id(),
        "reader_process_start_time_unix_millis": own_start_millis,
        "writer_process_id": 5000,
        "writer_process_start_time_unix_millis": 0,
        "carried_sockets": [],
        "body": {}
    })
    .to_string();
    std::fs::write(&record_path, record_text).expect("the newer record writes");
    let router_resume_read = resume_record::read_router_resume_record(&record_path);
    assert!(matches!(
        router_resume_read.outcome,
        resume_record::RouterResumeReadOutcome::Rejected
    ));
    assert_eq!(
        router_resume_read.previous_router_process,
        Some(resume_record::RouterProcessIdentity {
            process_id: 5000,
            start_time_unix_millis: 0,
        })
    );
}

#[cfg(windows)]
#[test]
fn a_record_of_another_reader_names_no_previous_router() {
    let runtime_directory = build_test_runtime_directory();
    let record_path = resolve_router_resume_record_path(runtime_directory.path());
    let file = resume_record::build_router_resume_file(
        resume_record::RouterProcessIdentity {
            process_id: std::process::id().wrapping_add(1),
            start_time_unix_millis: 0,
        },
        resume_record::RouterProcessIdentity {
            process_id: 5000,
            start_time_unix_millis: 0,
        },
        1,
        Vec::new(),
        Vec::new(),
        crate::forward_service::CarriedRouterListeners::default(),
        Vec::new(),
    );
    resume_record::write_router_resume_file(&record_path, &file).expect("the record writes");
    let router_resume_read = resume_record::read_router_resume_record(&record_path);
    assert!(matches!(
        router_resume_read.outcome,
        resume_record::RouterResumeReadOutcome::Rejected
    ));
    assert_eq!(router_resume_read.previous_router_process, None);
}

#[cfg(windows)]
#[test]
fn the_previous_router_opens_only_while_its_start_time_matches() {
    let own_start_millis =
        resume_record::process_start_unix_millis(std::process::id()).expect("own start time");
    assert!(
        open_previous_router_process(resume_record::RouterProcessIdentity {
            process_id: std::process::id(),
            start_time_unix_millis: own_start_millis,
        })
        .is_some()
    );
    assert!(
        open_previous_router_process(resume_record::RouterProcessIdentity {
            process_id: std::process::id(),
            start_time_unix_millis: own_start_millis + 1000,
        })
        .is_none()
    );
}

#[test]
fn the_commit_gate_closes_on_a_due_restart_and_opens_again_after_a_failed_one() {
    let (commits_ended_sender, commits_ended_receiver) = mpsc::channel();
    let write_context =
        crate::file_service::write::create_write_context(None, commits_ended_sender);
    let first_permit = write_context
        .commit_gate
        .start_commit(&["1:2".to_string()])
        .expect("the first permit takes");
    write_context.commit_gate.close_to_new_commits();
    assert!(write_context
        .commit_gate
        .start_commit(&["3:4".to_string()])
        .is_none());
    drop(first_permit);
    assert!(matches!(
        commits_ended_receiver.try_recv(),
        Ok(RouterEvent::FileServiceCommitsEnded)
    ));
    write_context.commit_gate.open_to_new_commits();
    let second_permit = write_context
        .commit_gate
        .start_commit(&["3:4".to_string()])
        .expect("the permit takes after the gate opens again");
    drop(second_permit);
}

#[test]
fn the_dispatch_loop_waits_for_commits_before_restart() {
    check_dispatch_exit_with_running_commit(RouterExit::Restart);
}

#[test]
fn the_dispatch_loop_waits_for_commits_before_idle_exit() {
    check_dispatch_exit_with_running_commit(RouterExit::Idle);
}

fn check_dispatch_exit_with_running_commit(expected_exit: RouterExit) {
    let runtime_directory = build_test_runtime_directory();
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let held_runtime_directory = runtime_directory.path().to_path_buf();
    let loop_sender = router_events_sender.clone();
    let write_context = crate::file_service::write::create_write_context(None, loop_sender.clone());
    let held_write_context = Arc::clone(&write_context);
    let held_permit = held_write_context
        .commit_gate
        .start_commit(&["1:2".to_string()])
        .expect("the held permit takes");
    if expected_exit == RouterExit::Restart {
        router_events_sender
            .send(RouterEvent::RestartDue)
            .expect("the restart queues");
    }
    let loop_thread = std::thread::spawn(move || {
        let mut remote_state = build_no_remote_state();
        remote_state.file_service_write_context = Arc::clone(&write_context);
        let mut router_sessions = RouterSessions::from_session_registry(SessionRegistry::new());
        run_dispatch_loop(
            &held_runtime_directory,
            None,
            &build_test_executable_watch(),
            None,
            &loop_sender,
            &router_events_receiver,
            &RouterRequestGate::default(),
            Duration::ZERO,
            TEST_LIVENESS_CHECK_INTERVAL_DURATION,
            &mut router_sessions,
            &mut remote_state,
        )
    });
    let close_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let probe_permit = held_write_context
            .commit_gate
            .start_commit(&["9:9".to_string()]);
        match probe_permit {
            None => break,
            Some(probe_permit) => {
                drop(probe_permit);
                assert!(Instant::now() < close_deadline, "the gate never closed");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    assert!(
        !loop_thread.is_finished(),
        "the loop exited with a commit running"
    );
    drop(held_permit);
    assert_eq!(join_dispatch_loop_thread(loop_thread), expected_exit);
}

#[cfg(target_os = "linux")]
#[test]
fn session_folder_open_refusal_answers_every_open_waiter() {
    let mut remote_state = build_no_remote_state();
    let (first_sender, first_receiver) = mpsc::channel::<RouterResult>();
    let (second_sender, second_receiver) = mpsc::channel::<RouterResult>();
    let (close_sender, close_receiver) = mpsc::channel::<RouterResult>();
    remote_state
        .session_folder_service
        .add_open_waiter("desk", first_sender);
    remote_state
        .session_folder_service
        .add_open_waiter("desk", second_sender);
    remote_state
        .session_folder_service
        .add_close_waiter("desk", close_sender);
    finish_session_folder_open(
        &mut remote_state,
        "desk",
        Err("the server refused".to_string()),
    );
    let expected = build_refused_result("the server refused".to_string());
    assert_eq!(
        first_receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("the first waiter answers"),
        expected
    );
    assert_eq!(
        second_receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("the second waiter answers"),
        expected
    );
    assert_eq!(
        close_receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("the close waiter answers"),
        RouterResult::SessionFolderClosed
    );
}

#[cfg(target_os = "linux")]
#[test]
fn session_folder_open_completion_answers_every_open_waiter() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = koshi_ipc::remote_servers::SavedServer {
        server_name: Some("desk".to_string()),
        server_addresses: koshi_ipc::remote_servers::ServerAddresses::from_single_address(
            "127.0.0.1:1".to_string(),
        ),
        last_reached_address: None,
        connection_token: ConnectionToken::generate(),
        certificate_fingerprint: Some("aa".repeat(32)),
        added_at: UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: None,
    };
    let session_folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    let mount_path = state_directory.path().join("desk-mount");
    let mounted_folder =
        MountedSessionFolder::from_test_folder(Arc::new(session_folder), mount_path.clone());
    let mut remote_state = build_no_remote_state();
    let (first_sender, first_receiver) = mpsc::channel::<RouterResult>();
    let (second_sender, second_receiver) = mpsc::channel::<RouterResult>();
    remote_state
        .session_folder_service
        .add_open_waiter("desk", first_sender);
    remote_state
        .session_folder_service
        .add_open_waiter("desk", second_sender);
    finish_session_folder_open(&mut remote_state, "desk", Ok(mounted_folder));
    let expected = RouterResult::SessionFolderOpened {
        mount_path: mount_path.clone(),
        waiting_edit_count: 0,
    };
    assert_eq!(
        first_receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("the first waiter answers"),
        expected
    );
    assert_eq!(
        second_receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("the second waiter answers"),
        expected
    );
    assert!(!remote_state
        .session_folder_service
        .has_open_in_progress("desk"));
}

#[cfg(target_os = "linux")]
#[test]
fn session_folder_open_completion_answers_close_during_open() {
    let state_directory = tempfile::tempdir().expect("the temp folder makes");
    let saved_server = koshi_ipc::remote_servers::SavedServer {
        server_name: Some("desk".to_string()),
        server_addresses: koshi_ipc::remote_servers::ServerAddresses::from_single_address(
            "127.0.0.1:1".to_string(),
        ),
        last_reached_address: None,
        connection_token: ConnectionToken::generate(),
        certificate_fingerprint: Some("aa".repeat(32)),
        added_at: UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: None,
    };
    let session_folder =
        SessionFolder::open(state_directory.path(), &saved_server).expect("the folder opens");
    let mount_path = state_directory.path().join("desk-mount");
    let mounted_folder =
        MountedSessionFolder::from_test_folder(Arc::new(session_folder), mount_path);
    let mut remote_state = build_no_remote_state();
    let (open_sender, open_receiver) = mpsc::channel::<RouterResult>();
    let (close_sender, close_receiver) = mpsc::channel::<RouterResult>();
    remote_state
        .session_folder_service
        .add_open_waiter("desk", open_sender);
    remote_state
        .session_folder_service
        .add_close_waiter("desk", close_sender);
    finish_session_folder_open(&mut remote_state, "desk", Ok(mounted_folder));
    assert_eq!(
        open_receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("the open waiter answers"),
        build_refused_result("the folder desk was closed while it opened".to_string())
    );
    assert_eq!(
        close_receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("the close waiter answers"),
        RouterResult::SessionFolderClosed
    );
    assert!(!remote_state
        .session_folder_service
        .has_open_in_progress("desk"));
}

#[test]
fn a_follow_sends_the_edits_that_do_not_fit_one_frame_first_and_ends_when_its_connection_closes() {
    use koshi_ipc::session_folder::{WaitingEdit, WaitingEditState, WaitingEditsChange};

    let runtime_directory = build_test_runtime_directory();
    let socket_address = compute_router_socket_address(runtime_directory.path());
    let listener = Listener::bind(&socket_address).expect("the socket is bound");
    let mut terminal_connection =
        Connection::connect(&socket_address).expect("the terminal connects");
    let router_connection = listener.accept().expect("the router takes the terminal");
    let connection_closer = router_connection
        .create_connection_closer()
        .expect("the closer is made");
    let (change_sender, change_receiver) = mpsc::sync_channel(1);
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let session_folder_follow = SessionFolderFollow {
        connection: router_connection,
        connection_closer: connection_closer.clone(),
        request_id: 7,
        follower_number: 3,
        change_receiver,
    };
    let follow_thread = std::thread::spawn(move || {
        serve_session_folder_follow(session_folder_follow, &router_events_sender);
    });
    let build_long_edit = |entry_number| WaitingEdit {
        entry_number,
        path_names: vec!["n".repeat(600 * 1024)],
        edit_revision: 1,
        edit_state: WaitingEditState::NeedsChoice,
    };
    let build_change = |waiting_edits| SessionFolderChange {
        mount_path: None,
        waiting_edits_change: WaitingEditsChange::Every { waiting_edits },
        is_server_reachable: true,
        folder_event: None,
    };

    change_sender
        .send(build_change((1..=3).map(build_long_edit).collect()))
        .expect("the follow takes the change");

    for expected_result in [
        RouterResult::WaitingEditsPart(vec![build_long_edit(1)]),
        RouterResult::WaitingEditsPart(vec![build_long_edit(2)]),
        RouterResult::SessionFolderChanged(Box::new(build_change(vec![build_long_edit(3)]))),
    ] {
        let router_response: RouterResponse =
            terminal_connection.recv().expect("an answer arrives");
        assert_eq!(router_response.request_id, Some(7));
        assert!(router_response.answer_result == expected_result);
    }

    connection_closer.close();
    assert!(matches!(
        router_events_receiver.recv_timeout(Duration::from_secs(10)),
        Ok(RouterEvent::SessionFolderFollowEnded { follower_number: 3 })
    ));
    drop(change_sender);
    follow_thread.join().expect("the follow ends");
}

/// The sessions and the remote state of a router that admitted connection 7 on
/// a grant of `token_scope`, with its token store. The connection's other end is
/// held open.
struct StartScene {
    runtime_directory: tempfile::TempDir,
    token_store_path: PathBuf,
    router_sessions: RouterSessions,
    remote_state: RemoteState,
    token_hash: String,
    _caller_stream: TcpStream,
}

impl StartScene {
    fn new(token_scope: TokenScope, expires_at: Option<SystemTime>) -> StartScene {
        let runtime_directory = build_test_runtime_directory();
        let token_store_path = resolve_token_store_path(runtime_directory.path());
        let mut token_store = TokenStore::new();
        let connection_token = add_test_grant(
            &mut token_store,
            "ada",
            token_scope,
            SystemTime::now() - Duration::from_secs(60),
            expires_at,
        );
        token_store
            .write_token_store_to_path(&token_store_path)
            .expect("the token store is written");
        let token_hash = hash_connection_token(&connection_token);
        let mut remote_state = build_no_remote_state();
        let (caller_stream, served_stream) = build_loopback_connection_pair();
        remote_state
            .admitted_remote_connections
            .push(AdmittedRemoteConnection {
                token_hash: token_hash.clone(),
                tcp_stream: served_stream,
                remote_connection_id: 7,
                granted_identity: "ada".to_string(),
                has_whole_machine_grant: true,
                grant_period: GrantPeriod {
                    issued_at: SystemTime::UNIX_EPOCH,
                    expires_at: None,
                },
                connection_role: RemoteConnectionRole::Admitted,
            });
        StartScene {
            runtime_directory,
            token_store_path,
            router_sessions: RouterSessions::from_session_registry(SessionRegistry::new()),
            remote_state,
            token_hash,
            _caller_stream: caller_stream,
        }
    }

    /// Ask for the start `session_start_id` as connection
    /// `remote_connection_id`, and hand back where its answer arrives.
    fn take_start(
        &mut self,
        remote_connection_id: u64,
        session_start_id: SessionStartId,
    ) -> Receiver<Result<RemoteStartOutcome, LocateRefusal>> {
        let (start_waiter, start_answers) = mpsc::channel();
        take_remote_start(
            self.runtime_directory.path(),
            Some(&self.token_store_path),
            &mut self.router_sessions,
            &self.remote_state,
            &build_unread_router_events_sender(),
            remote_connection_id,
            session_start_id,
            None,
            false,
            start_waiter,
        );
        start_answers
    }

    fn build_session_start(&self, session_start_id: SessionStartId) -> SessionStartRecord {
        SessionStartRecord {
            session_start_id,
            granted_identity: "ada".to_string(),
            grant_token_hash: self.token_hash.clone(),
        }
    }
}

fn build_session_start_id(number: u128) -> SessionStartId {
    serde_json::from_str(&format!("\"00000000-0000-0000-0000-{number:012}\"")).expect("a UUID text")
}

#[test]
fn a_start_is_taken_from_a_grant_that_reaches_the_whole_machine_alone() {
    let ended_at = SystemTime::now() - Duration::from_secs(1);
    let mut whole_machine = StartScene::new(TokenScope::HostWide, None);
    let start_answers = whole_machine.take_start(7, build_session_start_id(1));
    assert_eq!(start_answers.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(
        whole_machine.router_sessions.preparing_remote_starts.len(),
        1
    );
    assert_eq!(
        whole_machine.router_sessions.preparing_remote_starts[0].session_start,
        whole_machine.build_session_start(build_session_start_id(1))
    );

    for (mut scene, remote_connection_id, expected_answer) in [
        (
            StartScene::new(TokenScope::Session(SessionId::new()), None),
            7,
            Ok(Err(SessionStartRefusal::OneSessionGrant)),
        ),
        (
            StartScene::new(TokenScope::HostWide, Some(ended_at)),
            7,
            Err(LocateRefusal::ConnectionDropped),
        ),
        (
            StartScene::new(TokenScope::HostWide, None),
            8,
            Err(LocateRefusal::ConnectionDropped),
        ),
    ] {
        let start_answers = scene.take_start(remote_connection_id, build_session_start_id(1));
        assert_eq!(start_answers.try_recv(), Ok(expected_answer));
        assert_eq!(scene.router_sessions.preparing_remote_starts.len(), 0);
    }
}

#[test]
fn a_start_is_refused_when_the_grant_cannot_be_checked_or_a_restart_is_due() {
    let mut unreadable_store = StartScene::new(TokenScope::HostWide, None);
    std::fs::write(&unreadable_store.token_store_path, b"not a token store")
        .expect("the store is overwritten");
    assert_eq!(
        unreadable_store
            .take_start(7, build_session_start_id(1))
            .try_recv(),
        Ok(Err(LocateRefusal::GrantNotChecked))
    );

    let mut restarting = StartScene::new(TokenScope::HostWide, None);
    restarting.router_sessions.is_restart_pending = true;
    assert_eq!(
        restarting
            .take_start(7, build_session_start_id(1))
            .try_recv(),
        Ok(Err(LocateRefusal::RouterRestarting))
    );
}

#[test]
fn a_start_sent_again_joins_the_one_under_way_and_answers_with_the_session_it_made() {
    let mut scene = StartScene::new(TokenScope::HostWide, None);
    let session_start_id = build_session_start_id(1);
    let _first_answers = scene.take_start(7, session_start_id);
    let _second_answers = scene.take_start(7, session_start_id);
    let _other_answers = scene.take_start(7, build_session_start_id(2));
    assert_eq!(
        scene
            .router_sessions
            .preparing_remote_starts
            .iter()
            .map(|preparing_start| preparing_start.start_waiters.len())
            .collect::<Vec<_>>(),
        [2, 1]
    );

    let mut started = StartScene::new(TokenScope::HostWide, None);
    let session_id = SessionId::new();
    started.router_sessions.session_registry =
        build_session_registry(&[(session_id, "S-quiet-lake")]);
    let session_start = started.build_session_start(session_start_id);
    started
        .router_sessions
        .session_registry
        .get_mut(&session_id)
        .expect("the session is listed")
        .session_start = Some(session_start);
    assert_eq!(
        started.take_start(7, session_start_id).try_recv(),
        Ok(Ok(Ok(StartedSession {
            session_id,
            session_name: "S-quiet-lake".to_string(),
        })))
    );

    // The same id under another grant is another start.
    let mut other_grant = StartScene::new(TokenScope::HostWide, None);
    other_grant.router_sessions.session_registry =
        std::mem::take(&mut started.router_sessions.session_registry);
    assert_eq!(
        other_grant.take_start(7, session_start_id).try_recv(),
        Err(mpsc::TryRecvError::Empty)
    );
    assert_eq!(other_grant.router_sessions.preparing_remote_starts.len(), 1);
}

#[cfg(unix)]
#[test]
fn a_revoke_ends_every_start_of_the_grant_that_is_not_ready_and_no_other() {
    let mut scene = StartScene::new(TokenScope::HostWide, None);
    let preparing_answers = scene.take_start(7, build_session_start_id(1));
    let mut other_session_start = scene.build_session_start(build_session_start_id(2));
    other_session_start.grant_token_hash = "c".repeat(64);
    let build_requester = |session_start: SessionStartRecord| {
        let (start_waiter, start_answers) = mpsc::channel();
        (
            SessionRequester::RemoteDevice {
                session_start,
                start_waiters: vec![start_waiter],
            },
            start_answers,
        )
    };
    let (queued_requester, queued_answers) =
        build_requester(scene.build_session_start(build_session_start_id(3)));
    let (other_requester, other_answers) = build_requester(other_session_start);
    for session_requester in [queued_requester, other_requester] {
        scene
            .router_sessions
            .queued_session_creations
            .push(QueuedSessionCreation {
                profile: None,
                working_directory: None,
                is_other_user_access_allowed: None,
                environment: SessionEnvironment::Router,
                session_requester,
            });
    }
    let (starting_requester, starting_answers) =
        build_requester(scene.build_session_start(build_session_start_id(4)));
    let (mut starting_server, _local_receiver) = build_starting_session_server(
        SessionId::new(),
        Instant::now() + SESSION_SERVER_READY_TIMEOUT_DURATION,
    );
    starting_server.session_requester = starting_requester;
    let child_process_id = starting_server.child_process.id();
    scene
        .router_sessions
        .starting_session_servers
        .push(starting_server);

    let token_hash = scene.token_hash.clone();
    scene
        .remote_state
        .close_connections_for_token_hashes(&[token_hash]);
    assert_eq!(
        scene.remote_state.ended_grant_token_hashes,
        [scene.token_hash.clone()]
    );
    // A description not yet answered holds the other grant's creation queued.
    let now = Instant::now();
    insert_description_in_flight(&mut scene.router_sessions, SessionId::new(), now);
    advance_waiting_requests(
        scene.runtime_directory.path(),
        &mut scene.router_sessions,
        &mut scene.remote_state,
        &build_unread_router_events_sender(),
        now,
    );

    let ended_refusal = Ok(Ok(Err(SessionStartRefusal::NotStarted {
        reason: "the access that asked for this session ended".to_string(),
    })));
    assert_eq!(
        preparing_answers.try_recv(),
        Ok(Err(LocateRefusal::ConnectionDropped))
    );
    assert_eq!(queued_answers.try_recv(), ended_refusal);
    assert_eq!(starting_answers.try_recv(), ended_refusal);
    assert_eq!(other_answers.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert_eq!(scene.router_sessions.preparing_remote_starts.len(), 0);
    assert_eq!(scene.router_sessions.queued_session_creations.len(), 1);
    assert_eq!(scene.router_sessions.starting_session_servers.len(), 0);
    assert!(is_process_collected(child_process_id));
}

#[cfg(unix)]
#[test]
fn a_remote_start_whose_session_is_not_ready_in_time_is_refused_and_killed() {
    let mut scene = StartScene::new(TokenScope::HostWide, None);
    let (start_waiter, start_answers) = mpsc::channel();
    let (mut starting_server, _local_receiver) =
        build_starting_session_server(SessionId::new(), Instant::now());
    starting_server.session_requester = SessionRequester::RemoteDevice {
        session_start: scene.build_session_start(build_session_start_id(1)),
        start_waiters: vec![start_waiter],
    };
    let child_process_id = starting_server.child_process.id();
    scene
        .router_sessions
        .starting_session_servers
        .push(starting_server);

    advance_session_creations(
        scene.runtime_directory.path(),
        &mut scene.router_sessions,
        &build_unread_router_events_sender(),
        Instant::now(),
    );

    assert_eq!(
        start_answers.try_recv(),
        Ok(Ok(Err(SessionStartRefusal::NotStarted {
            reason: "the session did not report a bound socket".to_string(),
        })))
    );
    assert_eq!(scene.router_sessions.starting_session_servers.len(), 0);
    assert!(is_process_collected(child_process_id));
}

#[test]
fn a_start_sent_again_is_refused_while_a_session_does_not_answer() {
    let mut scene = StartScene::new(TokenScope::HostWide, None);
    let silent_session_id = SessionId::new();
    let asked_at = compute_expired_asked_at();
    insert_description_in_flight(&mut scene.router_sessions, silent_session_id, asked_at);
    let (start_waiter, start_answers) = mpsc::channel();
    let session_start = scene.build_session_start(build_session_start_id(1));
    scene
        .router_sessions
        .preparing_remote_starts
        .push(PreparingRemoteStart {
            session_start,
            profile: None,
            start_waiters: vec![start_waiter],
            awaited_descriptions: Some((BTreeSet::from([silent_session_id]), asked_at)),
        });

    advance_remote_starts(
        &mut scene.router_sessions,
        &build_unread_router_events_sender(),
        Instant::now(),
    );

    assert_eq!(
        start_answers.try_recv(),
        Ok(Ok(Err(SessionStartRefusal::NotStarted {
            reason: "A session on this machine does not answer, so koshi cannot tell whether it is the one this request started. Try again in a moment."
                .to_string(),
        })))
    );
    assert_eq!(scene.router_sessions.preparing_remote_starts.len(), 0);
}

#[test]
fn a_start_with_no_home_folder_to_open_is_refused_naming_it() {
    assert_eq!(
        prepare_session_start(None).err(),
        Some("this account has no home folder".to_string())
    );

    let parent_directory = build_test_runtime_directory();
    let missing_home = parent_directory.path().join("gone");
    let refusal_message = prepare_session_start(Some(missing_home.clone()))
        .err()
        .expect("a missing folder is refused");
    assert_eq!(
        refusal_message.split(": ").next(),
        Some(
            format!(
                "the home folder {} cannot be opened",
                missing_home.display()
            )
            .as_str()
        )
    );
}

#[test]
fn a_remote_listing_names_who_started_a_session_to_a_whole_machine_grant_alone() {
    let session_id = SessionId::new();
    let mut session_registry = build_session_registry(&[(session_id, "S-quiet-lake")]);
    session_registry
        .get_mut(&session_id)
        .expect("the session is listed")
        .session_start = Some(SessionStartRecord {
        session_start_id: build_session_start_id(1),
        granted_identity: "ada".to_string(),
        grant_token_hash: "a".repeat(64),
    });

    for (token_scope, started_by) in [
        (TokenScope::HostWide, Some("ada".to_string())),
        (TokenScope::Session(session_id), None),
    ] {
        assert_eq!(
            list_remote_session_rows(&session_registry, &token_scope),
            [RemoteSessionRow {
                session_id,
                session_name: "S-quiet-lake".to_string(),
                started_by,
            }],
            "{token_scope:?}"
        );
    }
}

#[test]
fn a_start_sent_again_after_a_router_restart_answers_with_the_session_that_describes_it() {
    let mut scene = StartScene::new(TokenScope::HostWide, None);
    let session_id = SessionId::new();
    let socket_address = compute_socket_address(scene.runtime_directory.path(), session_id);
    write_test_endpoint_file(scene.runtime_directory.path(), session_id, &socket_address);
    let described_endpoint_file =
        read_current_endpoint_file(scene.runtime_directory.path(), session_id);
    let mut session_overview = build_test_session_overview(session_id, "S-quiet-lake", UNIX_EPOCH);
    session_overview.session_start = Some(scene.build_session_start(build_session_start_id(1)));

    apply_session_description(
        scene.runtime_directory.path(),
        &mut scene.router_sessions,
        &build_unread_router_events_sender(),
        session_id,
        &DescribedSessionOrigin::ThisUser,
        described_endpoint_file.as_ref(),
        Ok(session_overview),
    );

    assert_eq!(
        scene.take_start(7, build_session_start_id(1)).try_recv(),
        Ok(Ok(Ok(StartedSession {
            session_id,
            session_name: "S-quiet-lake".to_string(),
        })))
    );
}

/// The router socket of a claim test, served by the accept loop, with a
/// stand-in dispatcher.
struct ClaimTestRouter {
    /// Where callers connect.
    router_socket_address: String,
    /// The token a Hello presents.
    router_connection_token: ConnectionToken,
    /// Set to end the accept loop.
    is_shutting_down: Arc<AtomicBool>,
    /// The accept loop.
    accept_thread: JoinHandle<()>,
    /// The stand-in dispatcher. Hands back, once every connection ended, the
    /// id of each `EndUnclaimedSession` with whether its restart hold still
    /// held the restart, and whether a commit still holds the restart at the
    /// end.
    dispatcher_thread: JoinHandle<(Vec<(SessionId, bool)>, bool)>,
}

impl ClaimTestRouter {
    /// End the accept loop, wait for every connection to end, and hand back
    /// what the stand-in dispatcher saw.
    fn stop(self) -> (Vec<(SessionId, bool)>, bool) {
        self.is_shutting_down.store(true, Ordering::SeqCst);
        let _ = Connection::connect(&self.router_socket_address);
        self.accept_thread.join().expect("the accept loop ends");
        self.dispatcher_thread
            .join()
            .expect("the stand-in dispatcher ends")
    }
}

/// Serve the router socket of `runtime_directory` with the accept loop. The
/// stand-in dispatcher answers a `HoldRestart` with a permit of its own
/// remote state, refused when `is_restart_due`, and a `CreateSession` with
/// `Created` naming `created_session_id`.
fn spawn_claim_test_router(
    runtime_directory: &Path,
    created_session_id: SessionId,
    is_restart_due: bool,
) -> ClaimTestRouter {
    let router_socket_address = compute_router_socket_address(runtime_directory);
    let router_listener =
        Listener::bind(&router_socket_address).expect("the router socket is bound");
    let router_connection_token = ConnectionToken::generate();
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let is_shutting_down = Arc::new(AtomicBool::new(false));
    let accept_loop_shutdown_flag = Arc::clone(&is_shutting_down);
    let accepted_connection_token = router_connection_token.clone();
    let accept_thread = std::thread::spawn(move || {
        run_router_accept_loop(
            &router_listener,
            &accepted_connection_token,
            &router_events_sender,
            &accept_loop_shutdown_flag,
            &build_unread_executable_watch(),
            &Arc::new(RouterRequestGate::default()),
            &Arc::new(RouterConfigAccess::from_config_directory(None)),
        );
    });
    let dispatcher_thread = std::thread::spawn(move || {
        let remote_state = build_no_remote_state();
        let commit_gate = &remote_state.file_service_write_context.commit_gate;
        if is_restart_due {
            commit_gate.close_to_new_commits();
        }
        let mut ended_sessions = Vec::new();
        for router_event in router_events_receiver {
            match router_event {
                RouterEvent::HoldRestart { response_sender } => {
                    let _ = response_sender.send(hold_restart(&remote_state).ok_or_else(|| {
                        build_refused_result(ROUTER_RESTARTING_MESSAGE.to_string())
                    }));
                }
                RouterEvent::Request {
                    request_kind: RouterRequestKind::CreateSession { .. },
                    response_sender,
                    ..
                } => {
                    let _ = response_sender.send(RouterResult::Created(SessionAddress {
                        session_id: created_session_id,
                        session_name: "S-quiet-lake".to_string(),
                        socket_address: "/home/user/session.sock".to_string(),
                        process_id: 5000,
                    }));
                }
                RouterEvent::EndUnclaimedSession {
                    session_id,
                    restart_hold,
                } => {
                    ended_sessions.push((session_id, commit_gate.has_running_commit()));
                    drop(restart_hold);
                }
                _ => panic!("the connection sends only a hold, a create and an end"),
            }
        }
        (ended_sessions, commit_gate.has_running_commit())
    });
    ClaimTestRouter {
        router_socket_address,
        router_connection_token,
        is_shutting_down,
        accept_thread,
        dispatcher_thread,
    }
}

/// Open a connection to `claim_test_router`, write the Hello and a
/// `CreateSession` with `is_claim_required` `Some(true)`, and hand back the
/// connection with the create's answer.
fn send_claimed_create(claim_test_router: &ClaimTestRouter) -> (Connection, RouterResult) {
    let mut caller_connection = Connection::connect(&claim_test_router.router_socket_address)
        .expect("the caller reaches the router");
    caller_connection
        .send(&RouterRequest {
            request_id: 1,
            request_kind: RouterRequestKind::build_hello_request(
                MIN_ROUTER_PROTOCOL_VERSION,
                claim_test_router.router_connection_token.clone(),
            ),
        })
        .expect("the hello is written");
    let _: RouterResponse = caller_connection.recv().expect("the hello is answered");
    caller_connection
        .send(&RouterRequest {
            request_id: 2,
            request_kind: RouterRequestKind::CreateSession {
                profile: None,
                working_directory: None,
                is_other_user_access_allowed: None,
                environment: None,
                is_claim_required: Some(true),
            },
        })
        .expect("the create is written");
    let create_response: RouterResponse = caller_connection.recv().expect("the create is answered");
    (caller_connection, create_response.answer_result)
}

/// Write `ClaimSession` for `session_id` on `caller_connection`, and hand
/// back its answer.
fn send_claim(caller_connection: &mut Connection, session_id: SessionId) -> RouterResult {
    caller_connection
        .send(&RouterRequest {
            request_id: 3,
            request_kind: RouterRequestKind::ClaimSession { session_id },
        })
        .expect("the claim is written");
    let claim_response: RouterResponse = caller_connection.recv().expect("the claim is answered");
    claim_response.answer_result
}

#[test]
fn a_session_whose_connection_closes_before_its_claim_is_ended_with_the_restart_held() {
    let runtime_directory = build_test_runtime_directory();
    let created_session_id = SessionId::new();
    let claim_test_router =
        spawn_claim_test_router(runtime_directory.path(), created_session_id, false);

    let (caller_connection, create_answer) = send_claimed_create(&claim_test_router);
    drop(caller_connection);

    let RouterResult::Created(session_address) = create_answer else {
        panic!("expected Created, got {create_answer:?}");
    };
    assert_eq!(session_address.session_id, created_session_id);
    assert_eq!(
        claim_test_router.stop(),
        (vec![(created_session_id, true)], false)
    );
}

#[test]
fn a_claimed_session_keeps_running_when_its_connection_closes() {
    let runtime_directory = build_test_runtime_directory();
    let created_session_id = SessionId::new();
    let claim_test_router =
        spawn_claim_test_router(runtime_directory.path(), created_session_id, false);

    let (mut caller_connection, _) = send_claimed_create(&claim_test_router);
    let claim_answer = send_claim(&mut caller_connection, created_session_id);
    drop(caller_connection);

    assert_eq!(claim_answer, RouterResult::SessionClaimed);
    assert_eq!(claim_test_router.stop(), (Vec::new(), false));
}

#[test]
fn a_claim_naming_another_session_is_refused_and_the_started_session_still_ends() {
    let runtime_directory = build_test_runtime_directory();
    let created_session_id = SessionId::new();
    let other_session_id = SessionId::new();
    let claim_test_router =
        spawn_claim_test_router(runtime_directory.path(), created_session_id, false);

    let (mut caller_connection, _) = send_claimed_create(&claim_test_router);
    let claim_answer = send_claim(&mut caller_connection, other_session_id);
    drop(caller_connection);

    assert_eq!(
        claim_answer,
        build_refused_result(format!(
            "no session {other_session_id} waits for a claim on this connection"
        ))
    );
    assert_eq!(
        claim_test_router.stop(),
        (vec![(created_session_id, true)], false)
    );
}

#[test]
fn a_claimed_create_while_a_restart_is_due_is_refused_and_starts_nothing() {
    let runtime_directory = build_test_runtime_directory();
    let claim_test_router =
        spawn_claim_test_router(runtime_directory.path(), SessionId::new(), true);

    let (caller_connection, create_answer) = send_claimed_create(&claim_test_router);
    drop(caller_connection);

    assert_eq!(
        create_answer,
        build_refused_result(ROUTER_RESTARTING_MESSAGE.to_string())
    );
    assert_eq!(claim_test_router.stop(), (Vec::new(), false));
}

#[test]
fn an_unclaimed_session_end_sends_kill_session_and_holds_the_restart_until_it_returns() {
    let runtime_directory = build_test_runtime_directory();
    let session_id = SessionId::new();
    let (command_sender, command_receiver) = mpsc::channel();
    koshi_test_support::fixtures::spawn_stand_in_session(
        runtime_directory.path(),
        session_id,
        move |_, request_kind| {
            let koshi_ipc::protocol::IpcRequestKind::SubmitCommand {
                command_envelope, ..
            } = request_kind
            else {
                return None;
            };
            let _ = command_sender.send(command_envelope.command.clone());
            Some(IpcResult::CommandResult(
                koshi_core::command::CommandResult::Ok {
                    command_id: command_envelope.command_id,
                    emitted_events: Vec::new(),
                },
            ))
        },
    );
    let remote_state = build_no_remote_state();
    let restart_hold = hold_restart(&remote_state).expect("no restart is due");

    start_unclaimed_session_end(runtime_directory.path(), session_id, restart_hold);
    remote_state
        .file_service_write_context
        .commit_gate
        .close_and_wait_for_commits();

    assert_eq!(
        command_receiver.try_recv(),
        Ok(koshi_core::command::Command::KillSession)
    );
    assert_eq!(command_receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
}
