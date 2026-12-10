//! Tests for the forward away registry and the connect-end validation.

use std::time::{Duration, Instant};

use super::*;
use koshi_ipc::forward_stream::{ForwardStreamEngine, ForwardStreamRole};

/// One away entry with the given hashes and engine.
fn build_away_entry(
    grant_token_hash: &str,
    current_resume_token_hash: &str,
    previous_resume_token_hash: Option<&str>,
    went_away_at: Instant,
) -> AwayForwardConnection {
    AwayForwardConnection {
        grant_token_hash: grant_token_hash.to_string(),
        current_resume_token_hash: current_resume_token_hash.to_string(),
        previous_resume_token_hash: previous_resume_token_hash.map(str::to_string),
        engine: ForwardStreamEngine::new(ForwardStreamRole::Router, None),
        went_away_at,
    }
}

#[test]
fn a_return_takes_the_away_entry_by_its_current_token() {
    let mut registry = ForwardConnectionRegistry::new();
    registry.insert_away_connection(build_away_entry(
        "grant-a",
        "current-a",
        Some("previous-a"),
        Instant::now(),
    ));
    let taken_entry = registry
        .take_away_for_return("grant-a", "current-a")
        .expect("the return takes the entry");
    assert_eq!(taken_entry.current_resume_token_hash, "current-a");
    assert!(registry
        .take_away_for_return("grant-a", "current-a")
        .is_none());
}

#[test]
fn a_return_takes_the_away_entry_by_its_previous_token() {
    let mut registry = ForwardConnectionRegistry::new();
    registry.insert_away_connection(build_away_entry(
        "grant-a",
        "current-a",
        Some("previous-a"),
        Instant::now(),
    ));
    let taken_entry = registry
        .take_away_for_return("grant-a", "previous-a")
        .expect("the return takes the entry");
    assert_eq!(taken_entry.current_resume_token_hash, "current-a");
}

#[test]
fn a_return_with_another_grants_token_takes_nothing() {
    let mut registry = ForwardConnectionRegistry::new();
    registry.insert_away_connection(build_away_entry(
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
    let oldest_entry = build_away_entry("grant-a", "token-0", None, longest_away_at);
    let oldest_engine = oldest_entry.engine.clone();
    registry.insert_away_connection(oldest_entry);
    for entry_index in 1..MAX_AWAY_FORWARD_CONNECTION_COUNT_PER_GRANT {
        registry.insert_away_connection(build_away_entry(
            "grant-a",
            &format!("token-{entry_index}"),
            None,
            Instant::now(),
        ));
    }
    registry.insert_away_connection(build_away_entry("grant-a", "token-8", None, Instant::now()));
    assert!(oldest_engine.is_closed());
    let mut remaining_token_hashes: Vec<String> = registry
        .away_connections
        .iter()
        .map(|entry| entry.current_resume_token_hash.clone())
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
    let expired_entry = build_away_entry(
        "grant-a",
        "expired-token",
        None,
        Instant::now() - Duration::from_millis(100),
    );
    let expired_engine = expired_entry.engine.clone();
    registry.insert_away_connection(expired_entry);
    let fresh_entry = build_away_entry("grant-a", "fresh-token", None, Instant::now());
    let fresh_engine = fresh_entry.engine.clone();
    registry.insert_away_connection(fresh_entry);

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
    let ended_entry = build_away_entry("grant-a", "token-a", None, Instant::now());
    let ended_engine = ended_entry.engine.clone();
    registry.insert_away_connection(ended_entry);
    let kept_entry = build_away_entry("grant-b", "token-b", None, Instant::now());
    let kept_engine = kept_entry.engine.clone();
    registry.insert_away_connection(kept_entry);

    registry.end_away_connections_for_token_hashes(&["grant-a".to_string()]);

    assert!(ended_engine.is_closed());
    assert!(!kept_engine.is_closed());
    assert_eq!(registry.away_connections.len(), 1);
}

#[test]
fn the_next_away_deadline_is_the_earliest_entry_deadline() {
    let mut registry =
        ForwardConnectionRegistry::new_with_away_limit_duration(Duration::from_secs(90));
    assert_eq!(registry.next_away_deadline(), None);
    let went_away_at = Instant::now();
    registry.insert_away_connection(build_away_entry("grant-a", "token-a", None, went_away_at));
    assert_eq!(
        registry.next_away_deadline(),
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
