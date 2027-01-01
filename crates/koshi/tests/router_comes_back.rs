//! A router that ends while a session runs comes back with no command: a
//! session starts it. The tests kill a real router, and read which process
//! serves the runtime directory after that.

use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use koshi_host::process_tree::find_process_record;
use koshi_ipc::endpoint::{EndpointFile, ServerProgramFile};
use koshi_ipc::router::{
    resolve_router_end_log_path, resolve_router_endpoint_path, resolve_router_program_file_path,
    RouterRequestKind, RouterResult, SessionAddress, SessionSelector,
};

mod common;

use common::{
    build_short_test_directory, connect_to_router, copy_koshi_binary, create_session,
    resolve_runtime_directory_under_home, run_koshi_under_home, send_attach_lookup,
    start_router_from_binary, start_router_process, terminate_process, wait_for_end_log_release,
    write_test_config, KoshiRunOutput, RouterStartedByClient, RunningSessions,
    POLL_INTERVAL_DURATION,
};

/// How long a killed router has to come back: 5 seconds.
const ROUTER_RETURN_DURATION: Duration = Duration::from_secs(5);

/// How long a test waits to see that no router starts.
const NO_ROUTER_WAIT_DURATION: Duration = Duration::from_secs(2);

/// The endpoint file of the router serving `runtime_directory`.
fn read_router_endpoint(runtime_directory: &Path) -> EndpointFile {
    EndpointFile::load_from_path(&resolve_router_endpoint_path(runtime_directory))
        .expect("a router advertises itself")
}

/// The program path that the router serving `runtime_directory` runs from.
fn read_router_program_path(runtime_directory: &Path) -> String {
    ServerProgramFile::load_from_path(&resolve_router_program_file_path(runtime_directory))
        .expect("the router program file reads")
        .expect("the router wrote its program file")
        .program_path
}

/// Wait at most [`ROUTER_RETURN_DURATION`] for the endpoint file of another
/// router than `ended_endpoint`, and hand it back.
fn wait_for_next_router(runtime_directory: &Path, ended_endpoint: &EndpointFile) -> EndpointFile {
    let wait_deadline = Instant::now() + ROUTER_RETURN_DURATION;
    loop {
        let router_endpoint = read_router_endpoint(runtime_directory);
        if router_endpoint.connection_token != ended_endpoint.connection_token {
            return router_endpoint;
        }
        assert!(
            Instant::now() < wait_deadline,
            "no router came back within {ROUTER_RETURN_DURATION:?}"
        );
        std::thread::sleep(POLL_INTERVAL_DURATION);
    }
}

/// Start `session_count` sessions through the router of `runtime_directory`.
fn create_sessions(runtime_directory: &Path, session_count: usize) -> RunningSessions {
    let mut connection = connect_to_router(runtime_directory);
    RunningSessions {
        runtime_directory: runtime_directory.to_path_buf(),
        session_addresses: (0..session_count)
            .map(|_| create_session(&mut connection))
            .collect(),
    }
}

/// Assert that the router of `runtime_directory` finds the session of
/// `session_address`. A session that restarted on Windows has another process.
fn assert_router_serves(runtime_directory: &Path, session_address: &SessionAddress) {
    let router_result = send_attach_lookup(
        &mut connect_to_router(runtime_directory),
        &SessionSelector::SessionId(session_address.session_id),
    );
    let RouterResult::Found(found_address) = router_result else {
        panic!("the router finds the session, not {router_result:?}");
    };
    assert_eq!(found_address.session_id, session_address.session_id);
    assert_eq!(found_address.socket_address, session_address.socket_address);
}

/// Write `end_count` ends of the router, counted now, into the end log of
/// `runtime_directory`.
fn write_router_ends(runtime_directory: &Path, end_count: usize) {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("a time after the epoch")
        .as_millis();
    std::fs::write(
        resolve_router_end_log_path(runtime_directory),
        format!("1\n{}", format!("{now_ms} -\n").repeat(end_count)),
    )
    .expect("the end log is written");
}

#[test]
fn a_killed_router_comes_back_and_is_no_child_of_a_session() {
    let test_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(test_home_directory.path());
    std::fs::create_dir_all(&runtime_directory).expect("the runtime directory is made");
    let _next_router = RouterStartedByClient {
        runtime_directory: runtime_directory.clone(),
    };
    let router_process = start_router_process(test_home_directory.path(), &runtime_directory);
    let running_sessions = create_sessions(&runtime_directory, 3);
    let ended_endpoint = read_router_endpoint(&runtime_directory);

    drop(router_process);
    let next_endpoint = wait_for_next_router(&runtime_directory, &ended_endpoint);

    let session_process_ids: Vec<u32> = running_sessions
        .session_addresses
        .iter()
        .map(|session_address| session_address.process_id)
        .collect();
    for session_address in &running_sessions.session_addresses {
        assert_router_serves(&runtime_directory, session_address);
    }
    let router_record =
        find_process_record(next_endpoint.process_id).expect("the next router runs");
    assert!(!session_process_ids.contains(&router_record.parent_process_id));
    wait_for_end_log_release(&runtime_directory);
    assert_eq!(
        std::fs::read_to_string(resolve_router_end_log_path(&runtime_directory))
            .expect("the end log reads")
            .lines()
            .count(),
        2
    );
}

#[test]
fn a_router_that_comes_back_opens_the_remote_port_again() {
    let test_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(test_home_directory.path());
    std::fs::create_dir_all(&runtime_directory).expect("the runtime directory is made");
    let free_port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|port_listener| port_listener.local_addr())
        .expect("a free port")
        .port();
    write_test_config(
        test_home_directory.path(),
        &format!("version 2\nremote-listen \"127.0.0.1:{free_port}\"\n"),
    );
    let _next_router = RouterStartedByClient {
        runtime_directory: runtime_directory.clone(),
    };
    let router_process = start_router_process(test_home_directory.path(), &runtime_directory);
    let _running_sessions = create_sessions(&runtime_directory, 1);
    // The invite is refused for its loopback address, and switches remote
    // access on.
    run_koshi_under_home(test_home_directory.path(), &["invite"]);
    let ended_endpoint = read_router_endpoint(&runtime_directory);

    drop(router_process);
    wait_for_next_router(&runtime_directory, &ended_endpoint);
    wait_for_end_log_release(&runtime_directory);

    let RouterResult::RemoteStatus {
        remote_listen_address,
        closed_reason,
        ..
    } = common::send_router_request(
        &mut connect_to_router(&runtime_directory),
        RouterRequestKind::RemoteStatus,
    )
    else {
        panic!("the router tells its remote status");
    };
    assert_eq!(
        remote_listen_address,
        Some(([127, 0, 0, 1], free_port).into())
    );
    assert_eq!(closed_reason, None);
    std::net::TcpStream::connect(("127.0.0.1", free_port)).expect("the remote port answers");
}

#[test]
fn after_the_third_end_the_next_command_starts_the_router() {
    let test_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(test_home_directory.path());
    std::fs::create_dir_all(&runtime_directory).expect("the runtime directory is made");
    let _next_router = RouterStartedByClient {
        runtime_directory: runtime_directory.clone(),
    };
    let router_process = start_router_process(test_home_directory.path(), &runtime_directory);
    let running_sessions = create_sessions(&runtime_directory, 1);
    let ended_endpoint = read_router_endpoint(&runtime_directory);
    write_router_ends(&runtime_directory, 2);

    drop(router_process);
    std::thread::sleep(NO_ROUTER_WAIT_DURATION);
    assert_eq!(read_router_endpoint(&runtime_directory), ended_endpoint);

    let doctor_output = run_koshi_under_home(test_home_directory.path(), &["doctor"]);
    assert_eq!(doctor_output.exit_code, Some(1));
    let router_row = doctor_output
        .standard_output
        .lines()
        .find(|doctor_row| doctor_row.starts_with("router  "))
        .expect("doctor prints the router row");
    assert!(router_row.contains(
        "fail     no router runs beside 1 running session, so no other machine can connect"
    ));
    assert!(router_row
        .trim_end()
        .ends_with("run `koshi list-sessions`."));

    let listing_output = run_koshi_under_home(test_home_directory.path(), &["list-sessions"]);
    assert_eq!(listing_output.exit_code, Some(0));
    assert_eq!(
        listing_output.standard_error,
        "koshi: no router was running, so koshi started one.\n"
    );
    assert_router_serves(&runtime_directory, &running_sessions.session_addresses[0]);
}

#[test]
fn list_sessions_starts_no_router_on_a_machine_that_needs_none() {
    let test_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(test_home_directory.path());

    let KoshiRunOutput {
        standard_error,
        exit_code,
        ..
    } = run_koshi_under_home(test_home_directory.path(), &["list-sessions"]);

    assert_eq!((standard_error.as_str(), exit_code), ("", Some(0)));
    assert!(!resolve_router_endpoint_path(&runtime_directory).exists());
}

#[test]
fn restart_servers_replaces_a_router_of_another_program_file() {
    // The session runs from the other program file too. Its watch sees the
    // router end, and the router of the command stays.
    let test_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(test_home_directory.path());
    std::fs::create_dir_all(&runtime_directory).expect("the runtime directory is made");
    let other_program_path = copy_koshi_binary(test_home_directory.path());
    let _next_router = RouterStartedByClient {
        runtime_directory: runtime_directory.clone(),
    };
    let mut router_process = start_router_from_binary(
        &other_program_path,
        test_home_directory.path(),
        &runtime_directory,
    );
    let running_sessions = create_sessions(&runtime_directory, 1);
    let ended_endpoint = read_router_endpoint(&runtime_directory);
    let ended_program_path = read_router_program_path(&runtime_directory);

    let restart_output = run_koshi_under_home(test_home_directory.path(), &["restart-servers"]);

    let router_line = format!(
        "koshi ended the running router (process {}), which ran koshi {build_version} from {ended_program_path}, and started a router on koshi {build_version}. Every session keeps running.",
        ended_endpoint.process_id,
        build_version = env!("CARGO_PKG_VERSION"),
    );
    assert_eq!(
        restart_output.standard_output.lines().last(),
        Some(router_line.as_str())
    );
    assert!(router_process.has_router_exited());
    std::thread::sleep(NO_ROUTER_WAIT_DURATION);
    assert_ne!(
        read_router_program_path(&runtime_directory),
        ended_program_path
    );
    assert!(
        !resolve_router_end_log_path(&runtime_directory).exists(),
        "no session counted the end that the command made"
    );
    assert_router_serves(&runtime_directory, &running_sessions.session_addresses[0]);
}

#[test]
fn a_router_killed_three_times_stays_ended() {
    let test_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(test_home_directory.path());
    std::fs::create_dir_all(&runtime_directory).expect("the runtime directory is made");
    let _next_router = RouterStartedByClient {
        runtime_directory: runtime_directory.clone(),
    };
    let router_process = start_router_process(test_home_directory.path(), &runtime_directory);
    let _running_sessions = create_sessions(&runtime_directory, 2);
    let mut ended_endpoint = read_router_endpoint(&runtime_directory);

    drop(router_process);
    for _ in 0..2 {
        let next_endpoint = wait_for_next_router(&runtime_directory, &ended_endpoint);
        wait_for_end_log_release(&runtime_directory);
        terminate_process(next_endpoint.process_id);
        ended_endpoint = next_endpoint;
    }
    std::thread::sleep(NO_ROUTER_WAIT_DURATION);

    assert_eq!(read_router_endpoint(&runtime_directory), ended_endpoint);
}
