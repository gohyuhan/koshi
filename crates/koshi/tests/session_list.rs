//! The reads of the session list against real servers: this machine's sessions,
//! and a saved server on the loopback address.

#![cfg(unix)]

mod common;

use std::io::Read;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use koshi_client::session_list::reads::SessionListReads;
use koshi_client::session_list::{MachineReadState, MachineUpdate};
use koshi_core::ids::SessionId;
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::{resolve_server_store_path, SavedServer, ServerStore};
use koshi_ipc::remote_tokens::TokenScope;

use common::saved_desk::SavedDesk;
use common::{
    resolve_data_directory_under_home, resolve_runtime_directory_under_home, WAIT_DURATION,
};

/// Read the machines of `saved_desk`'s home, `saved_servers` after this one,
/// and give the final update of each.
fn read_machines(saved_desk: &SavedDesk, saved_servers: Vec<SavedServer>) -> Vec<MachineUpdate> {
    let machine_count = saved_servers.len() + 1;
    let (report_sender, report_receiver) = mpsc::channel();
    let session_list_reads = SessionListReads::start(
        resolve_runtime_directory_under_home(saved_desk.home_directory.path()),
        None,
        saved_servers,
        move |machine_index, machine_update| {
            let _ = report_sender.send((machine_index, machine_update));
        },
    )
    .expect("the reads start");
    session_list_reads.read_machines((0..machine_count).collect());
    let mut final_updates: Vec<Option<MachineUpdate>> = vec![None; machine_count];
    let wait_deadline = Instant::now() + WAIT_DURATION;
    while final_updates.iter().any(Option::is_none) {
        let (machine_index, machine_update) = report_receiver
            .recv_timeout(wait_deadline.saturating_duration_since(Instant::now()))
            .expect("every machine is read");
        if machine_update.read_state != MachineReadState::Reading {
            final_updates[machine_index] = Some(machine_update);
        }
    }
    final_updates.into_iter().flatten().collect()
}

/// The saved servers of `saved_desk`'s home.
fn load_saved_servers(saved_desk: &SavedDesk) -> Vec<SavedServer> {
    ServerStore::load_server_store_from_path(&resolve_server_store_path(
        &resolve_data_directory_under_home(saved_desk.home_directory.path()),
    ))
    .expect("the saved-server store reads")
    .saved_servers
}

fn list_session_ids(machine_update: &MachineUpdate) -> Vec<SessionId> {
    machine_update
        .sessions
        .iter()
        .map(|session| session.session_id)
        .collect()
}

#[test]
fn a_saved_server_and_this_machine_list_their_sessions_and_tabs() {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    let saved_servers = load_saved_servers(&saved_desk);

    let machine_updates = read_machines(&saved_desk, saved_servers.clone());

    for machine_update in &machine_updates {
        assert_eq!(machine_update.read_state, MachineReadState::Answered);
        assert_eq!(list_session_ids(machine_update), [saved_desk.session_id]);
        assert_eq!(machine_update.sessions[0].tabs.len(), 1);
        assert!(machine_update.can_start_session);
        assert_eq!(machine_update.unanswered_session_count, 0);
    }
    // A read writes nothing to the store.
    assert_eq!(load_saved_servers(&saved_desk), saved_servers);
}

#[test]
fn a_grant_of_one_session_lists_that_session_and_starts_none() {
    let saved_desk = SavedDesk::start(TokenScope::Session);

    let machine_updates = read_machines(&saved_desk, load_saved_servers(&saved_desk));

    assert_eq!(machine_updates[1].read_state, MachineReadState::Answered);
    assert_eq!(
        list_session_ids(&machine_updates[1]),
        [saved_desk.session_id]
    );
    assert!(!machine_updates[1].can_start_session);
}

#[test]
fn the_drop_of_the_reads_closes_the_connection_to_a_server_that_says_nothing() {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    let silent_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let silent_server = common::build_saved_server(
        "silent",
        silent_listener
            .local_addr()
            .expect("the listener has an address")
            .to_string(),
        Some("0".repeat(64)),
    );
    let session_list_reads = SessionListReads::start(
        resolve_runtime_directory_under_home(saved_desk.home_directory.path()),
        None,
        vec![silent_server],
        |_, _| {},
    )
    .expect("the reads start");
    session_list_reads.read_machines(vec![1]);
    let (mut silent_connection, _) = silent_listener.accept().expect("the read dials");
    // Shorter than the time limit of a read, so only the drop can close it.
    silent_connection
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("the read timeout is set");

    drop(session_list_reads);

    silent_connection
        .read_to_end(&mut Vec::new())
        .expect("the connection closes");
}

#[test]
fn a_server_that_cannot_be_listed_says_why_in_its_row() {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    let desk = load_saved_servers(&saved_desk).remove(0);
    let wrong_secret = SavedServer {
        connection_token: ConnectionToken::from_secret("not-the-secret"),
        ..desk.clone()
    };
    let no_fingerprint = SavedServer {
        certificate_fingerprint: None,
        ..desk.clone()
    };
    let wrong_certificate = SavedServer {
        certificate_fingerprint: Some("0".repeat(64)),
        ..desk
    };
    // A port that is bound and then freed, so a connect to it is refused.
    let closed_address = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("a loopback port");
    let away = common::build_saved_server("away", closed_address.to_string(), Some("0".repeat(64)));

    let started_at = Instant::now();
    let machine_updates = read_machines(
        &saved_desk,
        vec![wrong_secret, no_fingerprint, wrong_certificate, away],
    );

    assert!(started_at.elapsed() < Duration::from_secs(10));
    let row_texts: Vec<&MachineReadState> = machine_updates[1..]
        .iter()
        .map(|machine_update| &machine_update.read_state)
        .collect();
    let build_failed = |row_text: &str| MachineReadState::Failed {
        row_text: row_text.to_string(),
    };
    assert_eq!(
        row_texts,
        [
            &build_failed("needs a new invite"),
            &build_failed("needs a new invite"),
            &build_failed("certificate changed"),
            &build_failed("no answer"),
        ]
    );
}
