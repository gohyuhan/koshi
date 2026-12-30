//! Routing tests: which command stays in the session of its pane, which one goes
//! to another session, and which flags of a verb reach the session lookup.

use std::path::PathBuf;
use std::thread::JoinHandle;

use clap::Parser;
use koshi_core::command_target::TabReference;
use koshi_core::discovery::SessionOverview;
use koshi_core::event::RejectReason;
use koshi_core::ids::{ClientId, OwnedSessionId, TabId};
use koshi_ipc::endpoint::EndpointFile;
use koshi_ipc::protocol::{ConnectionToken, IpcRequest, IpcRequestKind, IpcResult};
use koshi_ipc::transport::Listener;
use koshi_test_support::fixtures::{
    build_accepted_hello_result, build_floating_pane_discovery, build_session_overview,
    send_ipc_reply,
};

use super::*;
use crate::cli::Cli;

/// The rejection reason inside a `CommandRejected`, or a panic naming what
/// came back instead.
fn read_rejection_reason(selection_error: &CliError) -> RejectReason {
    match selection_error {
        CliError::CommandRejected { reason, .. } => *reason,
        unexpected_error => panic!("expected a rejection, got {unexpected_error:?}"),
    }
}

/// The hint inside a `CommandRejected`, or a panic naming what came back
/// instead.
fn read_rejection_help(selection_error: &CliError) -> String {
    match selection_error {
        CliError::CommandRejected {
            help: Some(help), ..
        } => help.clone(),
        unexpected_error => {
            panic!("expected a rejection carrying a hint, got {unexpected_error:?}")
        }
    }
}

/// A private runtime directory of this test's own, emptied first so a
/// leftover endpoint file from an earlier run is never read.
fn build_test_runtime_directory(test_label: &str) -> PathBuf {
    #[cfg(unix)]
    let runtime_base_directory = PathBuf::from("/tmp");
    #[cfg(windows)]
    let runtime_base_directory = std::env::temp_dir();
    let runtime_directory =
        runtime_base_directory.join(format!("koshi-scope-{}-{test_label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&runtime_directory);
    std::fs::create_dir_all(&runtime_directory).expect("create runtime dir");
    runtime_directory
}

/// A stand-in session: it advertises an endpoint file in `runtime_directory` and
/// answers exactly one discovery exchange with `session_overview`.
fn serve_discovery(runtime_directory: &Path, session_overview: SessionOverview) -> JoinHandle<()> {
    let session_id = session_overview.session.session_id;
    let socket_address = koshi_ipc::endpoint::compute_socket_address(runtime_directory, session_id);
    let connection_token = ConnectionToken::generate();
    let listener = Listener::bind(&socket_address).expect("stand-in session binds");
    EndpointFile {
        socket_address,
        connection_token: connection_token.clone(),
        process_id: std::process::id(),
    }
    .write_to_path(&EndpointFile::resolve_endpoint_file_path(
        runtime_directory,
        session_id,
    ))
    .expect("endpoint file written");

    std::thread::spawn(move || {
        let mut discovery_connection = listener.accept().expect("accept discovery");
        let hello_request: IpcRequest = discovery_connection.recv().expect("read discovery hello");
        assert_eq!(
            hello_request.request_kind,
            IpcRequestKind::build_hello_request(connection_token)
        );
        send_ipc_reply(
            &mut discovery_connection,
            hello_request.request_id,
            build_accepted_hello_result(),
        );
        let discovery_request: IpcRequest =
            discovery_connection.recv().expect("read discovery request");
        assert_eq!(discovery_request.request_kind, IpcRequestKind::Discovery);
        send_ipc_reply(
            &mut discovery_connection,
            discovery_request.request_id,
            IpcResult::Overview(session_overview),
        );
    })
}

#[test]
fn in_session_command_with_no_flags_routes_home_without_probing() {
    let runtime_directory = koshi_test_support::fixtures::build_test_runtime_directory();
    let in_session_context = InSessionContext {
        session_id: SessionId::new(),
        client_id: None,
        pane_id: PaneId::new(),
    };
    let command = CliCommand::ClosePane {
        pane_id: None,
        should_force_close: false,
        should_close_floating_pane: false,
    };
    let command_route = resolve_command_route_in_runtime_directory(
        runtime_directory.path(),
        None,
        &command,
        Some(&in_session_context),
    )
    .expect("home route needs no probe");
    assert_eq!(command_route, Route::InSession);
}

#[test]
fn in_session_command_naming_its_own_session_id_under_another_user_does_not_route_home() {
    let runtime_directory = koshi_test_support::fixtures::build_test_runtime_directory();
    #[cfg(unix)]
    let other_user_id = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(runtime_directory.path())
            .expect("read the runtime directory")
            .uid()
            + 1
    };
    #[cfg(windows)]
    let other_user_id = 1001;
    let in_session_context = InSessionContext {
        session_id: SessionId::new(),
        client_id: None,
        pane_id: PaneId::new(),
    };
    let command = CliCommand::CloseTab {
        tab_reference: None,
        session_reference: Some(SessionReference::OwnedSessionId(OwnedSessionId {
            owner_user_id: other_user_id,
            session_id: in_session_context.session_id,
        })),
        should_force_close: false,
    };

    let command_route = resolve_command_route_in_runtime_directory(
        runtime_directory.path(),
        None,
        &command,
        Some(&in_session_context),
    );

    let Err(CliError::SessionNotFound { session_name }) = command_route else {
        panic!("expected SessionNotFound, got {command_route:?}");
    };
    assert_eq!(
        session_name,
        format!("{other_user_id}/{}", in_session_context.session_id)
    );
}

#[cfg(unix)]
#[test]
fn in_session_command_naming_its_own_session_id_in_another_users_folder_routes_there() {
    use std::os::unix::fs::MetadataExt;

    // Every folder a test makes belongs to the user running it. With no
    // runtime directory, that user's id names another user.
    let shared_sessions_base_directory = build_test_runtime_directory("owned-same-id");
    let runtime_directory = shared_sessions_base_directory.join("missing-runtime");
    let folder_owner_user_id = std::fs::metadata(&shared_sessions_base_directory)
        .expect("read the shared directory")
        .uid();
    let user_directory =
        shared_sessions_base_directory.join((folder_owner_user_id + 1).to_string());
    std::fs::create_dir(&user_directory).expect("create a user's folder");
    let in_session_context = InSessionContext {
        session_id: SessionId::new(),
        client_id: None,
        pane_id: PaneId::new(),
    };
    let listener = Listener::bind(&koshi_ipc::endpoint::compute_socket_address(
        &user_directory,
        in_session_context.session_id,
    ))
    .expect("the other user's session binds");
    let session_overview =
        build_session_overview("amber-fox", in_session_context.session_id, &[], &[], &[]);
    let discovery_server_thread = std::thread::spawn(move || {
        let mut discovery_connection = listener.accept().expect("accept discovery");
        let hello_request: IpcRequest = discovery_connection.recv().expect("read discovery hello");
        let IpcRequestKind::Hello {
            connection_token: presented_connection_token,
            ..
        } = &hello_request.request_kind
        else {
            panic!("expected a Hello first");
        };
        assert_eq!(presented_connection_token.expose_secret(), "");
        send_ipc_reply(
            &mut discovery_connection,
            hello_request.request_id,
            build_accepted_hello_result(),
        );
        let discovery_request: IpcRequest =
            discovery_connection.recv().expect("read discovery request");
        send_ipc_reply(
            &mut discovery_connection,
            discovery_request.request_id,
            IpcResult::Overview(session_overview),
        );
    });
    let command = CliCommand::CloseTab {
        tab_reference: None,
        session_reference: Some(SessionReference::OwnedSessionId(OwnedSessionId {
            owner_user_id: folder_owner_user_id,
            session_id: in_session_context.session_id,
        })),
        should_force_close: false,
    };

    let command_route = resolve_command_route_in_runtime_directory(
        &runtime_directory,
        Some(&shared_sessions_base_directory),
        &command,
        Some(&in_session_context),
    )
    .expect("the other user's session answers");

    discovery_server_thread
        .join()
        .expect("stand-in session exits");
    assert_eq!(
        command_route,
        Route::External {
            session_id: in_session_context.session_id,
            owner_user_id: Some(folder_owner_user_id),
            issuing_pane_id: None,
        }
    );
    let _ = std::fs::remove_dir_all(&shared_sessions_base_directory);
}

#[test]
fn in_session_tab_id_routes_home_and_rides_into_the_command() {
    let runtime_directory = koshi_test_support::fixtures::build_test_runtime_directory();
    let in_session_context = InSessionContext {
        session_id: SessionId::new(),
        client_id: None,
        pane_id: PaneId::new(),
    };
    let tab_id = TabId::new();
    let command = CliCommand::CloseTab {
        tab_reference: Some(TabReference::TabId(tab_id)),
        session_reference: None,
        should_force_close: false,
    };
    // An id needs no lookup: the route resolves nothing and `build_action_command`
    // carries the id into the command directly.
    let command_route = resolve_command_route_in_runtime_directory(
        runtime_directory.path(),
        None,
        &command,
        Some(&in_session_context),
    )
    .expect("id needs no lookup");
    assert_eq!(command_route, Route::InSession);
    let (_, mapped_command) = command
        .build_action_command(None, koshi_core::geometry::Direction::Right)
        .expect("close-tab is an action");
    assert_eq!(
        mapped_command,
        koshi_core::command::Command::CloseTab(koshi_core::command::CloseTabArgs {
            tab_reference: Some(TabReference::TabId(tab_id)),
            should_force_close: false,
            should_kill_process_tree: false,
        })
    );
}

#[test]
fn an_in_session_tab_name_routes_home_and_rides_into_the_command() {
    let runtime_directory = koshi_test_support::fixtures::build_test_runtime_directory();
    let in_session_context = InSessionContext {
        session_id: SessionId::new(),
        client_id: None,
        pane_id: PaneId::new(),
    };
    let command = CliCommand::CloseTab {
        tab_reference: Some(TabReference::TabName("logs".to_string())),
        session_reference: None,
        should_force_close: false,
    };
    // The runtime directory holds no session, so a lookup would fail.
    let command_route = resolve_command_route_in_runtime_directory(
        runtime_directory.path(),
        None,
        &command,
        Some(&in_session_context),
    )
    .expect("the session resolves the name itself");
    assert_eq!(command_route, Route::InSession);
    let (_, mapped_command) = command
        .build_action_command(None, koshi_core::geometry::Direction::Right)
        .expect("close-tab is an action");
    assert_eq!(
        mapped_command,
        koshi_core::command::Command::CloseTab(koshi_core::command::CloseTabArgs {
            tab_reference: Some(TabReference::TabName("logs".to_string())),
            should_force_close: false,
            should_kill_process_tree: false,
        })
    );
}

#[test]
fn in_session_move_tab_by_id_routes_home_and_rides_into_the_command() {
    let runtime_directory = koshi_test_support::fixtures::build_test_runtime_directory();
    let in_session_context = InSessionContext {
        session_id: SessionId::new(),
        client_id: None,
        pane_id: PaneId::new(),
    };
    let tab_id = TabId::new();
    let command = CliCommand::MoveTab {
        tab_index: 2,
        tab_reference: Some(TabReference::TabId(tab_id)),
    };
    // The runtime directory under test holds no session, so answering at all
    // proves no session was probed.
    let command_route = resolve_command_route_in_runtime_directory(
        runtime_directory.path(),
        None,
        &command,
        Some(&in_session_context),
    )
    .expect("id needs no lookup");
    assert_eq!(command_route, Route::InSession);
    let (_, mapped_command) = command
        .build_action_command(None, koshi_core::geometry::Direction::Right)
        .expect("move-tab is an action");
    assert_eq!(
        mapped_command,
        koshi_core::command::Command::MoveTab(koshi_core::command::MoveTabArgs {
            tab_reference: Some(TabReference::TabId(tab_id)),
            target_tab_index: 2,
        })
    );
}

#[test]
fn in_session_focus_tab_by_id_routes_home_and_rides_into_the_command() {
    let runtime_directory = koshi_test_support::fixtures::build_test_runtime_directory();
    let in_session_context = InSessionContext {
        session_id: SessionId::new(),
        client_id: None,
        pane_id: PaneId::new(),
    };
    let tab_id = TabId::new();
    let command = CliCommand::FocusTab {
        tab_index: None,
        tab_reference: Some(TabReference::TabId(tab_id)),
        client_id: None,
    };
    let command_route = resolve_command_route_in_runtime_directory(
        runtime_directory.path(),
        None,
        &command,
        Some(&in_session_context),
    )
    .expect("id needs no lookup");
    assert_eq!(command_route, Route::InSession);
    let (_, mapped_command) = command
        .build_action_command(None, koshi_core::geometry::Direction::Right)
        .expect("focus-tab is an action");
    assert_eq!(
        mapped_command,
        koshi_core::command::Command::FocusTab(koshi_core::command::FocusTabArgs {
            focus_target: koshi_core::command::TabTarget::Tab(TabReference::TabId(tab_id)),
            client_id: None,
        })
    );
}

#[test]
fn a_named_client_leaves_the_home_route() {
    let runtime_directory = koshi_test_support::fixtures::build_test_runtime_directory();
    let in_session_context = InSessionContext {
        session_id: SessionId::new(),
        client_id: None,
        pane_id: PaneId::new(),
    };
    let bare_command = CliCommand::TogglePaneFullscreen { client_id: None };
    let home_route = resolve_command_route_in_runtime_directory(
        runtime_directory.path(),
        None,
        &bare_command,
        Some(&in_session_context),
    )
    .expect("no flag needs no lookup");
    assert_eq!(home_route, Route::InSession);

    // The named client leaves home and is looked up across the running
    // sessions, of which the empty runtime directory has none.
    let named_client_id = ClientId::new();
    let client_named_command = CliCommand::TogglePaneFullscreen {
        client_id: Some(named_client_id),
    };
    let client_route = resolve_command_route_in_runtime_directory(
        runtime_directory.path(),
        None,
        &client_named_command,
        Some(&in_session_context),
    );
    let Err(CliError::CommandRejected { reason, help }) = client_route else {
        panic!("expected the client lookup to be refused, got {client_route:?}");
    };
    assert_eq!(reason, RejectReason::TargetNotFound);
    assert_eq!(
        help,
        Some(format!("no running session has client {named_client_id}"))
    );
}

#[test]
fn in_session_new_tab_with_a_client_stays_home() {
    let runtime_directory = koshi_test_support::fixtures::build_test_runtime_directory();
    let in_session_context = InSessionContext {
        session_id: SessionId::new(),
        client_id: None,
        pane_id: PaneId::new(),
    };
    let client_id = ClientId::new();
    let command = CliCommand::NewTab {
        session_reference: None,
        client_id: Some(client_id),
    };
    let command_route = resolve_command_route_in_runtime_directory(
        runtime_directory.path(),
        None,
        &command,
        Some(&in_session_context),
    )
    .expect("a client needs no lookup");
    assert_eq!(command_route, Route::InSession);
    let (_, mapped_command) = command
        .build_action_command(None, koshi_core::geometry::Direction::Right)
        .expect("new-tab is an action");
    assert_eq!(
        mapped_command,
        koshi_core::command::Command::NewTab(koshi_core::command::NewTabArgs {
            working_directory: None,
            client_id: Some(client_id),
        })
    );
}

#[test]
fn a_session_id_scopes_to_that_session_alone() {
    let runtime_directory = build_test_runtime_directory("by-session-id");
    let target_session_overview =
        build_session_overview("amber-fox", SessionId::new(), &[], &[], &[]);
    let target_session_id = target_session_overview.session.session_id;
    let discovery_server_thread =
        serve_discovery(&runtime_directory, target_session_overview.clone());
    // A second advertised session whose endpoint file cannot be read. A sweep
    // of every session counts it unanswered; asking the named session alone
    // leaves `unasked_session_count` at `0`.
    std::fs::write(
        EndpointFile::resolve_endpoint_file_path(&runtime_directory, SessionId::new()),
        b"not an endpoint file",
    )
    .expect("second endpoint file written");

    let discovered_sessions = resolve_session_scope(
        &runtime_directory,
        None,
        Some(&SessionReference::SessionId(target_session_id)),
    )
    .expect("id scope answers");

    assert_eq!(discovered_sessions.sessions, vec![target_session_overview]);
    assert_eq!(discovered_sessions.unasked_session_count, 0);
    discovery_server_thread
        .join()
        .expect("stand-in session exits");
    let _ = std::fs::remove_dir_all(&runtime_directory);
}

#[test]
fn every_flag_that_names_an_id_reaches_the_session_lookup() {
    let (session_id, tab_id) = (SessionId::new(), TabId::new());
    let (pane_id, client_id) = (PaneId::new(), ClientId::new());
    let discovered_sessions = Discovered {
        sessions: vec![
            build_session_overview("amber-fox", SessionId::new(), &[], &[], &[]),
            build_session_overview(
                "blue-owl",
                session_id,
                &[(tab_id, "one")],
                &[(pane_id, tab_id)],
                &[client_id],
            ),
        ],
        ..Discovered::default()
    };
    let (pane_text, tab_text, client_text) = (
        pane_id.to_string(),
        tab_id.to_string(),
        client_id.to_string(),
    );
    for verb_arguments in [
        &["new-tab", "--client", &client_text][..],
        &["new-tab", "--session", "blue-owl"],
        &["toggle-pane-fullscreen", "--client", &client_text],
        &["close-tab", "--tab", &tab_text],
        &["close-tab", "--tab", "one"],
        &["dock-pane", "--stack-onto", &pane_text],
    ] {
        let command =
            Cli::try_parse_from(std::iter::once("koshi").chain(verb_arguments.iter().copied()))
                .expect("the argv parses")
                .command
                .expect("the argv carries a subcommand");
        let session_overview =
            select_target_session(&command.build_session_target(), &discovered_sessions)
                .expect("the flag names its session");
        assert_eq!(
            session_overview.session.session_id,
            session_id,
            "koshi {}",
            verb_arguments.join(" ")
        );
    }
}

#[test]
fn an_in_session_dock_pane_with_no_tab_asks_no_session() {
    let runtime_directory = build_test_runtime_directory("dock-pane-tab");
    let in_session_context = InSessionContext {
        session_id: SessionId::new(),
        client_id: None,
        pane_id: PaneId::new(),
    };
    // No session serves the runtime directory: a lookup would fail.
    let command_route = resolve_command_route_in_runtime_directory(
        &runtime_directory,
        None,
        &CliCommand::DockPane {
            pane_id: None,
            tab_reference: None,
            direction: None,
            stack_onto_pane_id: None,
            should_dock_floating_pane: false,
            client_id: None,
        },
        Some(&in_session_context),
    )
    .expect("the route needs no lookup");
    assert_eq!(command_route, Route::InSession);
    let _ = std::fs::remove_dir_all(&runtime_directory);
}

#[test]
fn a_client_flag_typed_in_a_pane_goes_external_with_that_pane_as_the_default_pane() {
    let runtime_directory = build_test_runtime_directory("client-flag-default-pane");
    let named_client_id = ClientId::new();
    let in_session_context = InSessionContext {
        session_id: SessionId::new(),
        client_id: None,
        pane_id: PaneId::new(),
    };
    let tab_id = TabId::new();
    let discovery_server_thread = serve_discovery(
        &runtime_directory,
        build_session_overview(
            "amber-fox",
            in_session_context.session_id,
            &[(tab_id, "one")],
            &[(in_session_context.pane_id, tab_id)],
            &[named_client_id],
        ),
    );
    let command = CliCommand::PinPane {
        pane_id: None,
        client_id: Some(named_client_id),
    };

    let command_route = resolve_command_route_in_runtime_directory(
        &runtime_directory,
        None,
        &command,
        Some(&in_session_context),
    )
    .expect("the session answers");

    discovery_server_thread
        .join()
        .expect("stand-in session exits");
    assert_eq!(
        command_route,
        Route::External {
            session_id: in_session_context.session_id,
            owner_user_id: None,
            issuing_pane_id: Some(in_session_context.pane_id),
        }
    );
    let _ = std::fs::remove_dir_all(&runtime_directory);
}

#[test]
fn a_client_flag_naming_another_sessions_client_carries_no_default_pane() {
    let runtime_directory = build_test_runtime_directory("client-flag-other-session");
    let named_client_id = ClientId::new();
    let in_session_context = InSessionContext {
        session_id: SessionId::new(),
        client_id: None,
        pane_id: PaneId::new(),
    };
    let (home_tab_id, other_tab_id) = (TabId::new(), TabId::new());
    let other_session_id = SessionId::new();
    let home_discovery_server_thread = serve_discovery(
        &runtime_directory,
        build_session_overview(
            "amber-fox",
            in_session_context.session_id,
            &[(home_tab_id, "one")],
            &[(in_session_context.pane_id, home_tab_id)],
            &[],
        ),
    );
    let other_discovery_server_thread = serve_discovery(
        &runtime_directory,
        build_session_overview(
            "blue-owl",
            other_session_id,
            &[(other_tab_id, "one")],
            &[(PaneId::new(), other_tab_id)],
            &[named_client_id],
        ),
    );
    let command = CliCommand::PinPane {
        pane_id: None,
        client_id: Some(named_client_id),
    };

    let command_route = resolve_command_route_in_runtime_directory(
        &runtime_directory,
        None,
        &command,
        Some(&in_session_context),
    )
    .expect("both sessions answer");

    for discovery_server_thread in [home_discovery_server_thread, other_discovery_server_thread] {
        discovery_server_thread
            .join()
            .expect("stand-in session exits");
    }
    assert_eq!(
        command_route,
        Route::External {
            session_id: other_session_id,
            owner_user_id: None,
            issuing_pane_id: None,
        }
    );
    let _ = std::fs::remove_dir_all(&runtime_directory);
}

#[test]
fn every_pane_verb_naming_a_floating_pane_goes_to_the_session_holding_it() {
    let owner_session_id = SessionId::new();
    let owner_tab_id = TabId::new();
    let htop_pane_id = PaneId::new();
    let floating_pane_text = htop_pane_id.to_string();
    let owner_tab_text = owner_tab_id.to_string();
    let floating_pane_argument = floating_pane_text.as_str();
    let owner_tab_argument = owner_tab_text.as_str();
    // Each row: the verb's arguments after `koshi`.
    let verb_rows: [&[&str]; 18] = [
        &["close-pane", "--pane", floating_pane_argument],
        &[
            "resize-pane",
            "--direction",
            "right",
            "--pane",
            floating_pane_argument,
        ],
        &[
            "move-pane",
            "--direction",
            "left",
            "--pane",
            floating_pane_argument,
        ],
        &[
            "move-pane",
            "--pane",
            floating_pane_argument,
            "--x",
            "2",
            "--y",
            "1",
        ],
        &[
            "place-pane",
            "--pane",
            floating_pane_argument,
            "--tab",
            owner_tab_argument,
            "--direction",
            "right",
        ],
        &["place-pane", "--stack-onto", floating_pane_argument],
        &["undock-pane", "--pane", floating_pane_argument],
        &["dock-pane", "--pane", floating_pane_argument],
        &["dock-pane", "--stack-onto", floating_pane_argument],
        &["pin-pane", "--pane", floating_pane_argument],
        &["unpin-pane", "--pane", floating_pane_argument],
        &["minimize-pane", "--pane", floating_pane_argument],
        &["restore-pane", "--pane", floating_pane_argument],
        &[
            "scroll-pane",
            "--lines",
            "1",
            "--pane",
            floating_pane_argument,
        ],
        &["input", "--pane", floating_pane_argument, "ls"],
        &["focus-pane", "--pane", floating_pane_argument],
        &["new-pane", "--pane", floating_pane_argument],
        &["run", "--pane", floating_pane_argument, "--", "htop"],
    ];

    for (verb_index, verb_arguments) in verb_rows.into_iter().enumerate() {
        let runtime_directory =
            build_test_runtime_directory(&format!("floating-pane-verb-{verb_index}"));
        let mut owner_session_overview = build_session_overview(
            "blue-owl",
            owner_session_id,
            &[(owner_tab_id, "one")],
            &[(PaneId::new(), owner_tab_id)],
            &[],
        );
        owner_session_overview
            .panes
            .push(build_floating_pane_discovery(
                htop_pane_id,
                owner_session_id,
            ));
        let other_tab_id = TabId::new();
        let owner_discovery_server_thread =
            serve_discovery(&runtime_directory, owner_session_overview);
        let other_discovery_server_thread = serve_discovery(
            &runtime_directory,
            build_session_overview(
                "amber-fox",
                SessionId::new(),
                &[(other_tab_id, "one")],
                &[(PaneId::new(), other_tab_id)],
                &[],
            ),
        );
        let parsed_cli =
            Cli::try_parse_from(std::iter::once("koshi").chain(verb_arguments.iter().copied()))
                .expect("the argv parses");
        let command = parsed_cli.command.expect("the argv carries a subcommand");

        let command_route =
            resolve_command_route_in_runtime_directory(&runtime_directory, None, &command, None)
                .expect("both sessions answer");

        for discovery_server_thread in
            [owner_discovery_server_thread, other_discovery_server_thread]
        {
            discovery_server_thread
                .join()
                .expect("stand-in session exits");
        }
        assert_eq!(
            command_route,
            Route::External {
                session_id: owner_session_id,
                owner_user_id: None,
                issuing_pane_id: None,
            },
            "koshi {}",
            verb_arguments.join(" ")
        );
        let _ = std::fs::remove_dir_all(&runtime_directory);
    }
}

#[test]
fn several_sessions_and_no_session_flag_name_the_verbs_own_flags() {
    let discovered_sessions = Discovered {
        sessions: vec![
            build_session_overview("amber-fox", SessionId::new(), &[], &[], &[]),
            build_session_overview("blue-owl", SessionId::new(), &[], &[], &[]),
        ],
        ..Discovered::default()
    };
    for (verb_arguments, expected_help) in [
        (
            &["lock"][..],
            "several sessions are running; name one with --client <client-id>",
        ),
        (
            &["actions", "run", "toggle-notification-center"][..],
            "several sessions are running; name one with --client <client-id>",
        ),
        (
            &["close-pane"][..],
            "several sessions are running; name one with --pane <pane-id>",
        ),
        (
            &["new-tab"][..],
            "several sessions are running; name one with --session <name-or-id> or --client \
             <client-id>",
        ),
    ] {
        let command =
            Cli::try_parse_from(std::iter::once("koshi").chain(verb_arguments.iter().copied()))
                .expect("the argv parses")
                .command
                .expect("the argv carries a subcommand");
        let selection_error =
            select_target_session(&command.build_session_target(), &discovered_sessions)
                .expect_err("two sessions run");
        assert_eq!(
            read_rejection_reason(&selection_error),
            RejectReason::TargetAmbiguous
        );
        assert_eq!(
            read_rejection_help(&selection_error),
            expected_help,
            "koshi {}",
            verb_arguments.join(" ")
        );
    }
}
