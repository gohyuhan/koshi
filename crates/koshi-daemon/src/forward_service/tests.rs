//! Tests for the forward away registry and the connect-end validation.

use std::time::{Duration, Instant};

use super::*;
use koshi_ipc::forward_stream::{
    ForwardConnectEnd, ForwardStreamEngine, ForwardStreamRole, StreamRefusal,
};

/// One away connection with the given hashes and engine.
fn build_away_connection(
    grant_token_hash: &str,
    current_resume_token_hash: &str,
    previous_resume_token_hash: Option<&str>,
    went_away_at: Instant,
) -> AwayForwardConnection {
    AwayForwardConnection {
        grant_token_hash: grant_token_hash.to_string(),
        current_resume_token_hash: current_resume_token_hash.to_string(),
        previous_resume_token_hash: previous_resume_token_hash.map(str::to_string),
        engine: ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
            .expect("the engine wake sockets create"),
        went_away_at,
    }
}

#[test]
fn a_return_takes_the_away_entry_by_its_current_token() {
    let mut registry = ForwardConnectionRegistry::new();
    registry.insert_away_connection(build_away_connection(
        "grant-a",
        "current-a",
        Some("previous-a"),
        Instant::now(),
    ));
    let taken_away_connection = registry
        .take_away_for_return("grant-a", "current-a")
        .expect("the return takes the away connection");
    assert_eq!(taken_away_connection.current_resume_token_hash, "current-a");
    assert!(registry
        .take_away_for_return("grant-a", "current-a")
        .is_none());
}

#[test]
fn a_return_takes_the_away_entry_by_its_previous_token() {
    let mut registry = ForwardConnectionRegistry::new();
    registry.insert_away_connection(build_away_connection(
        "grant-a",
        "current-a",
        Some("previous-a"),
        Instant::now(),
    ));
    let taken_away_connection = registry
        .take_away_for_return("grant-a", "previous-a")
        .expect("the return takes the away connection");
    assert_eq!(taken_away_connection.current_resume_token_hash, "current-a");
}

#[test]
fn a_return_with_another_grants_token_takes_nothing() {
    let mut registry = ForwardConnectionRegistry::new();
    registry.insert_away_connection(build_away_connection(
        "grant-a",
        "current-a",
        None,
        Instant::now(),
    ));
    assert!(registry
        .take_away_for_return("grant-b", "current-a")
        .is_none());
    assert!(registry
        .take_away_for_return("grant-a", "other-token")
        .is_none());
}

#[test]
fn a_ninth_away_connection_ends_the_one_away_longest() {
    let mut registry = ForwardConnectionRegistry::new();
    let longest_away_at = Instant::now() - Duration::from_secs(60);
    let oldest_away_connection = build_away_connection("grant-a", "token-0", None, longest_away_at);
    let oldest_engine = oldest_away_connection.engine.clone();
    registry.insert_away_connection(oldest_away_connection);
    for entry_index in 1..MAX_AWAY_FORWARD_CONNECTION_COUNT_PER_GRANT {
        registry.insert_away_connection(build_away_connection(
            "grant-a",
            &format!("token-{entry_index}"),
            None,
            Instant::now(),
        ));
    }
    registry.insert_away_connection(build_away_connection(
        "grant-a",
        "token-8",
        None,
        Instant::now(),
    ));
    assert!(oldest_engine.is_closed());
    let mut remaining_token_hashes: Vec<String> = registry
        .away_connections
        .iter()
        .map(|away_connection| away_connection.current_resume_token_hash.clone())
        .collect();
    remaining_token_hashes.sort();
    assert_eq!(
        remaining_token_hashes,
        (1..=8)
            .map(|entry_index| format!("token-{entry_index}"))
            .collect::<Vec<_>>()
    );
}

#[test]
fn an_away_connection_ends_at_the_away_limit() {
    let mut registry =
        ForwardConnectionRegistry::new_with_away_limit_duration(Duration::from_millis(50));
    let expired_away_connection = build_away_connection(
        "grant-a",
        "expired-token",
        None,
        Instant::now() - Duration::from_millis(100),
    );
    let expired_engine = expired_away_connection.engine.clone();
    registry.insert_away_connection(expired_away_connection);
    let fresh_away_connection =
        build_away_connection("grant-a", "fresh-token", None, Instant::now());
    let fresh_engine = fresh_away_connection.engine.clone();
    registry.insert_away_connection(fresh_away_connection);

    registry.expire_away_connections(Instant::now());

    assert!(expired_engine.is_closed());
    assert!(!fresh_engine.is_closed());
    assert_eq!(registry.away_connections.len(), 1);
    assert_eq!(
        registry.away_connections[0].current_resume_token_hash,
        "fresh-token"
    );
}

#[test]
fn ending_away_connections_by_token_hash_closes_only_theirs() {
    let mut registry = ForwardConnectionRegistry::new();
    let ended_away_connection = build_away_connection("grant-a", "token-a", None, Instant::now());
    let ended_engine = ended_away_connection.engine.clone();
    registry.insert_away_connection(ended_away_connection);
    let kept_away_connection = build_away_connection("grant-b", "token-b", None, Instant::now());
    let kept_engine = kept_away_connection.engine.clone();
    registry.insert_away_connection(kept_away_connection);

    registry.end_away_connections_for_token_hashes(&["grant-a".to_string()]);

    assert!(ended_engine.is_closed());
    assert!(!kept_engine.is_closed());
    assert_eq!(registry.away_connections.len(), 1);
}

#[test]
fn the_next_away_deadline_is_the_earliest_away_connection_deadline() {
    let mut registry =
        ForwardConnectionRegistry::new_with_away_limit_duration(Duration::from_secs(90));
    assert_eq!(registry.find_next_away_deadline(), None);
    let went_away_at = Instant::now();
    registry.insert_away_connection(build_away_connection(
        "grant-a",
        "token-a",
        None,
        went_away_at,
    ));
    assert_eq!(
        registry.find_next_away_deadline(),
        Some(went_away_at + Duration::from_secs(90))
    );
}

/// The refusal `connect_forward_end` answers for `connect_end`.
fn connect_refusal(connect_end: &ForwardConnectEnd) -> StreamRefusal {
    match connect_forward_end(connect_end) {
        Ok(_) => panic!("the connect succeeds where a refusal was expected"),
        Err(stream_refusal) => stream_refusal,
    }
}

#[test]
fn a_named_pipe_end_on_unix_is_not_supported() {
    #[cfg(not(windows))]
    assert_eq!(
        connect_refusal(&ForwardConnectEnd::NamedPipe {
            pipe_name: "some-pipe".to_string(),
        }),
        StreamRefusal::EndKindNotSupported
    );
}

#[test]
fn a_tcp_end_with_an_empty_host_is_an_invalid_end_name() {
    assert_eq!(
        connect_refusal(&ForwardConnectEnd::Tcp {
            host: String::new(),
            port: 5173,
        }),
        StreamRefusal::InvalidEndName
    );
}

#[cfg(unix)]
#[test]
fn a_unix_socket_end_with_a_breaking_name_is_an_invalid_end_name() {
    for socket_path_names in [
        vec![],
        vec![String::new()],
        vec![".".to_string()],
        vec!["..".to_string()],
        vec!["run".to_string(), "a/b".to_string()],
        vec!["run\0".to_string()],
    ] {
        assert_eq!(
            connect_refusal(&ForwardConnectEnd::UnixSocket { socket_path_names }),
            StreamRefusal::InvalidEndName
        );
    }
}

#[cfg(unix)]
#[test]
fn a_unix_socket_end_at_a_missing_path_is_not_found() {
    assert_eq!(
        connect_refusal(&ForwardConnectEnd::UnixSocket {
            socket_path_names: vec![
                "koshi-forward-nonexistent-dir".to_string(),
                "app.sock".to_string(),
            ],
        }),
        StreamRefusal::NotFound
    );
}

use koshi_ipc::forward_stream::{
    ForwardControlAnswer, ForwardControlAskRequest, ForwardDirection, ForwardListenEnd,
    ForwardRecordState,
};

/// One register ask for a viewer listener on `port` to `connect_port`.
fn build_register_ask(
    direction: ForwardDirection,
    listen_end: ForwardListenEnd,
    connect_port: u16,
) -> ForwardControlAskRequest {
    ForwardControlAskRequest::Register {
        direction,
        listen_end,
        connect_end: ForwardConnectEnd::Tcp {
            host: "localhost".to_string(),
            port: connect_port,
        },
    }
}

/// A loopback TCP listen end on `port`.
fn loopback_listen_end(port: u16) -> ForwardListenEnd {
    ForwardListenEnd::Tcp {
        bind_address: None,
        port,
    }
}

#[test]
fn a_registered_forward_lists_in_its_grant_only() {
    let mut registry = ForwardRecordRegistry::new();
    let engine = ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
        .expect("the engine wake sockets create");
    let answer = registry.register_forward(
        "grant-a",
        &engine,
        true,
        build_register_ask(
            ForwardDirection::ViewerListen,
            loopback_listen_end(5173),
            5173,
        ),
    );
    assert_eq!(
        answer,
        ForwardControlAnswer::Registered {
            forward_id: 1,
            bound_listen_end: loopback_listen_end(5173),
        }
    );
    let grant_a_rows =
        registry.list_forward_rows(&ForwardRecordVisibility::Grant("grant-a".to_string()), None);
    assert_eq!(grant_a_rows.len(), 1);
    assert_eq!(grant_a_rows[0].forward_id, 1);
    assert_eq!(grant_a_rows[0].state, ForwardRecordState::Active);
    assert!(!grant_a_rows[0].is_open_to_other_machines);
    assert!(registry
        .list_forward_rows(&ForwardRecordVisibility::Grant("grant-b".to_string()), None)
        .is_empty());
    assert_eq!(
        registry
            .list_forward_rows(&ForwardRecordVisibility::All, None)
            .len(),
        1
    );
}

#[test]
fn registering_the_same_listen_end_takes_the_own_record_over() {
    let mut registry = ForwardRecordRegistry::new();
    let engine = ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
        .expect("the engine wake sockets create");
    registry.register_forward(
        "grant-a",
        &engine,
        true,
        build_register_ask(
            ForwardDirection::ViewerListen,
            loopback_listen_end(5173),
            5173,
        ),
    );
    let answer = registry.register_forward(
        "grant-a",
        &engine,
        true,
        build_register_ask(
            ForwardDirection::ViewerListen,
            loopback_listen_end(5173),
            3000,
        ),
    );
    assert_eq!(
        answer,
        ForwardControlAnswer::Registered {
            forward_id: 1,
            bound_listen_end: loopback_listen_end(5173),
        }
    );
    let rows = registry.list_forward_rows(&ForwardRecordVisibility::All, None);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].connect_end,
        ForwardConnectEnd::Tcp {
            host: "localhost".to_string(),
            port: 3000,
        }
    );
}

#[test]
fn an_away_record_is_taken_over_by_the_same_grant_newest_first() {
    let mut registry = ForwardRecordRegistry::new();
    let first_engine = ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
        .expect("the engine wake sockets create");
    let second_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
            .expect("the engine wake sockets create");
    registry.register_forward(
        "grant-a",
        &first_engine,
        true,
        build_register_ask(
            ForwardDirection::ViewerListen,
            loopback_listen_end(3000),
            3000,
        ),
    );
    // A second live viewer record with the same listen-end text stands
    // beside it: a different machine holds that place.
    registry.register_forward(
        "grant-a",
        &second_engine,
        true,
        build_register_ask(
            ForwardDirection::ViewerListen,
            loopback_listen_end(3000),
            3000,
        ),
    );
    let went_away_at = Instant::now();
    registry.mark_engine_away(&first_engine, went_away_at);
    registry.mark_engine_away(&second_engine, went_away_at + Duration::from_secs(60));
    let third_engine = ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
        .expect("the engine wake sockets create");
    let answer = registry.register_forward(
        "grant-a",
        &third_engine,
        true,
        build_register_ask(
            ForwardDirection::ViewerListen,
            loopback_listen_end(3000),
            3000,
        ),
    );
    assert_eq!(
        answer,
        ForwardControlAnswer::Registered {
            forward_id: 2,
            bound_listen_end: loopback_listen_end(3000),
        }
    );
    let rows = registry.list_forward_rows(&ForwardRecordVisibility::All, None);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].state, ForwardRecordState::Away);
    assert_eq!(rows[1].state, ForwardRecordState::Active);
}

#[test]
fn another_grants_registration_never_takes_a_record_over() {
    let mut registry = ForwardRecordRegistry::new();
    let first_engine = ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
        .expect("the engine wake sockets create");
    let first_answer = registry.register_forward(
        "grant-a",
        &first_engine,
        true,
        build_register_ask(ForwardDirection::RouterListen, loopback_listen_end(0), 3000),
    );
    let ForwardControlAnswer::Registered {
        bound_listen_end, ..
    } = first_answer
    else {
        panic!("the first registration stands");
    };
    registry.mark_engine_away(&first_engine, Instant::now());
    let second_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
            .expect("the engine wake sockets create");
    let second_answer = registry.register_forward(
        "grant-b",
        &second_engine,
        true,
        build_register_ask(ForwardDirection::RouterListen, bound_listen_end, 3000),
    );
    assert!(
        matches!(
            second_answer,
            ForwardControlAnswer::RegisterRefused(
                koshi_ipc::forward_stream::ForwardRegisterRefusal::ListenPortTaken { .. }
            )
        ),
        "expected a taken-port refusal, got {second_answer:?}"
    );
    let rows_b =
        registry.list_forward_rows(&ForwardRecordVisibility::Grant("grant-b".to_string()), None);
    assert!(rows_b.is_empty());
}

#[test]
fn an_explicit_bind_without_a_whole_machine_grant_is_refused() {
    let mut registry = ForwardRecordRegistry::new();
    let engine = ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
        .expect("the engine wake sockets create");
    let answer = registry.register_forward(
        "grant-a",
        &engine,
        false,
        build_register_ask(
            ForwardDirection::ViewerListen,
            ForwardListenEnd::Tcp {
                bind_address: Some("*".to_string()),
                port: 3000,
            },
            3000,
        ),
    );
    assert_eq!(
        answer,
        ForwardControlAnswer::RegisterRefused(
            koshi_ipc::forward_stream::ForwardRegisterRefusal::BindAddressNotAllowed
        )
    );
}

#[test]
fn an_away_record_ends_at_the_away_limit() {
    let mut registry = ForwardRecordRegistry::new_with_away_limit_duration(Duration::from_secs(10));
    let engine = ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
        .expect("the engine wake sockets create");
    registry.register_forward(
        "grant-a",
        &engine,
        true,
        build_register_ask(
            ForwardDirection::ViewerListen,
            loopback_listen_end(5173),
            5173,
        ),
    );
    let went_away_at = Instant::now();
    registry.mark_engine_away(&engine, went_away_at);
    assert!(registry
        .expire_away_records(went_away_at + Duration::from_secs(9))
        .is_empty());
    assert_eq!(
        registry
            .list_forward_rows(&ForwardRecordVisibility::All, None)
            .len(),
        1
    );
    assert_eq!(
        registry.expire_away_records(went_away_at + Duration::from_secs(10)),
        vec![1]
    );
    assert!(registry
        .list_forward_rows(&ForwardRecordVisibility::All, None)
        .is_empty());
}

#[test]
fn closing_forwards_ends_only_visible_records() {
    let mut registry = ForwardRecordRegistry::new();
    let first_engine = ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
        .expect("the engine wake sockets create");
    let second_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
            .expect("the engine wake sockets create");
    registry.register_forward(
        "grant-a",
        &first_engine,
        true,
        build_register_ask(
            ForwardDirection::ViewerListen,
            loopback_listen_end(5173),
            5173,
        ),
    );
    registry.register_forward(
        "grant-b",
        &second_engine,
        true,
        build_register_ask(
            ForwardDirection::ViewerListen,
            loopback_listen_end(3000),
            3000,
        ),
    );
    assert!(registry
        .close_forwards(
            &ForwardRecordVisibility::Grant("grant-a".to_string()),
            Some(2)
        )
        .is_empty());
    assert_eq!(
        registry.close_forwards(
            &ForwardRecordVisibility::Grant("grant-a".to_string()),
            Some(1)
        ),
        vec![1]
    );
    assert_eq!(
        registry.close_forwards(&ForwardRecordVisibility::Grant("grant-b".to_string()), None),
        vec![2]
    );
    assert!(registry
        .list_forward_rows(&ForwardRecordVisibility::All, None)
        .is_empty());
}

#[test]
fn ending_an_engines_records_removes_only_its_records() {
    let mut registry = ForwardRecordRegistry::new();
    let first_engine = ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
        .expect("the engine wake sockets create");
    let second_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
            .expect("the engine wake sockets create");
    registry.register_forward(
        "grant-a",
        &first_engine,
        true,
        build_register_ask(
            ForwardDirection::ViewerListen,
            loopback_listen_end(5173),
            5173,
        ),
    );
    registry.register_forward(
        "grant-a",
        &second_engine,
        true,
        build_register_ask(
            ForwardDirection::ViewerListen,
            loopback_listen_end(3000),
            3000,
        ),
    );
    registry.end_records_of_engine(&first_engine);
    let rows = registry.list_forward_rows(&ForwardRecordVisibility::All, None);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].forward_id, 2);
}

#[test]
fn a_listed_row_is_marked_carried_only_for_the_engine_that_carries_it() {
    let mut registry = ForwardRecordRegistry::new();
    let first_engine = ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
        .expect("the engine wake sockets create");
    let second_engine =
        ForwardStreamEngine::try_new(ForwardStreamRole::Router, connect_forward_end)
            .expect("the engine wake sockets create");
    registry.register_forward(
        "grant-a",
        &first_engine,
        true,
        build_register_ask(
            ForwardDirection::ViewerListen,
            loopback_listen_end(5173),
            5173,
        ),
    );
    registry.register_forward(
        "grant-a",
        &second_engine,
        true,
        build_register_ask(
            ForwardDirection::ViewerListen,
            loopback_listen_end(3000),
            3000,
        ),
    );
    let carried_flags: Vec<(u64, bool)> = registry
        .list_forward_rows(&ForwardRecordVisibility::All, Some(&first_engine))
        .iter()
        .map(|row| (row.forward_id, row.is_carried_by_this_connection))
        .collect();
    assert_eq!(carried_flags, vec![(1, true), (2, false)]);
    let control_plane_flags: Vec<(u64, bool)> = registry
        .list_forward_rows(&ForwardRecordVisibility::All, None)
        .iter()
        .map(|row| (row.forward_id, row.is_carried_by_this_connection))
        .collect();
    assert_eq!(control_plane_flags, vec![(1, false), (2, false)]);
}

#[test]
fn carry_snapshots_report_exact_record_and_away_fields() {
    use super::*;
    use std::time::Instant;

    let mut forward_records = ForwardRecordRegistry::new();
    let away_engine = koshi_ipc::forward_stream::ForwardStreamEngine::try_new(
        koshi_ipc::forward_stream::ForwardStreamRole::Router,
        koshi_ipc::forward_stream::connect_forward_end,
    )
    .expect("the engine wake sockets create");
    let answer = forward_records.register_forward(
        "a-grant-hash",
        &away_engine,
        true,
        ForwardControlAskRequest::Register {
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
        answer,
        ForwardControlAnswer::Registered {
            forward_id: 1,
            bound_listen_end: koshi_ipc::forward_stream::ForwardListenEnd::Tcp {
                bind_address: None,
                port: 0,
            },
        }
    );
    let away_at = Instant::now();
    forward_records.mark_engine_away(&away_engine, away_at);
    let snapshots = forward_records.list_records_for_carrying(away_at + Duration::from_secs(3600));
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].forward_id, 1);
    assert_eq!(snapshots[0].grant_token_hash, "a-grant-hash");
    assert_eq!(snapshots[0].away_elapsed_ms, 3_600_000);
    assert!(snapshots[0].carrier_engine == away_engine);
    assert_eq!(forward_records.get_next_forward_id(), 2);
    let carried_router_listeners = forward_records.list_carried_router_listeners(
        std::process::id(),
        &std::collections::HashSet::from([1_u64]),
    );
    assert!(carried_router_listeners.listeners.is_empty());
    assert!(carried_router_listeners.abandoned_sockets.is_empty());

    let mut forward_registry = ForwardConnectionRegistry::new();
    forward_registry.insert_away_connection(crate::forward_service::AwayForwardConnection {
        grant_token_hash: "a-grant-hash".to_string(),
        current_resume_token_hash: "aa-current".to_string(),
        previous_resume_token_hash: Some("aa-previous".to_string()),
        engine: away_engine.clone(),
        went_away_at: away_at,
    });
    let away_snapshots = forward_registry.list_away_connections();
    assert_eq!(away_snapshots.len(), 1);
    assert_eq!(away_snapshots[0].current_resume_token_hash, "aa-current");
    assert_eq!(
        away_snapshots[0].previous_resume_token_hash.as_deref(),
        Some("aa-previous")
    );
    assert_eq!(away_snapshots[0].went_away_at, away_at);
}
