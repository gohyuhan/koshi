//! Tests of the registered program: when it runs the router, when it waits,
//! and when it ends.
//!
//! A stand-in router is an endpoint file, a listener on the control socket,
//! and a process: this test process, a long process, or a process id that no
//! process has.

use std::cell::Cell;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::router::{compute_router_socket_address, resolve_router_end_log_path};
use koshi_ipc::transport::Listener;
use koshi_test_support::fixtures::build_test_runtime_directory;

use super::*;

/// A process id that no process has: above the highest id each system gives.
const ENDED_PROCESS_ID: u32 = 0x7fff_fffc;

/// How long a test waits to see that nothing happens.
const QUIET_WAIT_DURATION: Duration = Duration::from_millis(500);

/// How long a test waits for what must happen.
const EVENT_WAIT_DURATION: Duration = Duration::from_secs(20);

/// Advertise a router with the token `connection_secret` and the process
/// `process_id` in `runtime_directory`.
fn write_router_endpoint(runtime_directory: &Path, connection_secret: &str, process_id: u32) {
    EndpointFile {
        socket_address: compute_router_socket_address(runtime_directory),
        connection_token: ConnectionToken::from_secret(connection_secret),
        process_id,
    }
    .write_to_path(&resolve_router_endpoint_path(runtime_directory))
    .expect("the endpoint file is written");
}

/// Start a process that runs for 60 seconds, in the place of a router process.
fn start_long_process() -> std::process::Child {
    let mut long_command = if cfg!(windows) {
        let mut ping_command = std::process::Command::new("ping");
        ping_command.args(["-n", "60", "127.0.0.1"]);
        ping_command
    } else {
        let mut sleep_command = std::process::Command::new("sleep");
        sleep_command.arg("60");
        sleep_command
    };
    long_command
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("the process starts")
}

/// The number of ends the end log of `runtime_directory` holds.
fn count_logged_ends(runtime_directory: &Path) -> usize {
    std::fs::read_to_string(resolve_router_end_log_path(runtime_directory))
        .map_or(0, |log_text| log_text.lines().count().saturating_sub(1))
}

/// Run the program with a router that ends at once and on purpose, and give
/// its outcome and how often the router ran.
fn serve_once(
    runtime_directory: &Path,
    registration_file: Option<&Path>,
) -> (Result<AutostartOutcome, String>, usize) {
    let serve_count = Cell::new(0);
    let outcome = serve_autostarted_router(runtime_directory, registration_file, || {
        serve_count.set(serve_count.get() + 1);
        Ok(())
    });
    (outcome, serve_count.get())
}

#[test]
fn with_no_router_the_program_runs_one_and_ends_with_it() {
    let runtime_directory = build_test_runtime_directory();

    let (outcome, serve_count) = serve_once(runtime_directory.path(), None);

    assert_eq!(outcome, Ok(AutostartOutcome::End));
    assert_eq!(serve_count, 1);
    assert_eq!(count_logged_ends(runtime_directory.path()), 0);
}

#[test]
fn a_router_that_left_its_endpoint_file_counts_as_one_end() {
    let runtime_directory = build_test_runtime_directory();
    write_router_endpoint(runtime_directory.path(), "first", ENDED_PROCESS_ID);

    let (outcome, serve_count) = serve_once(runtime_directory.path(), None);

    assert_eq!(outcome, Ok(AutostartOutcome::End));
    assert_eq!(serve_count, 1);
    assert_eq!(count_logged_ends(runtime_directory.path()), 1);
}

#[test]
fn the_third_end_runs_no_router() {
    let runtime_directory = build_test_runtime_directory();
    for (connection_secret, expected_serve_count) in [("first", 1), ("second", 1), ("third", 0)] {
        write_router_endpoint(
            runtime_directory.path(),
            connection_secret,
            ENDED_PROCESS_ID,
        );

        let (outcome, serve_count) = serve_once(runtime_directory.path(), None);

        assert_eq!(outcome, Ok(AutostartOutcome::End));
        assert_eq!(serve_count, expected_serve_count, "{connection_secret}");
    }
    assert_eq!(count_logged_ends(runtime_directory.path()), 3);
}

#[test]
fn a_router_that_fails_to_start_is_an_error_twice_and_then_an_end() {
    let runtime_directory = build_test_runtime_directory();
    let run_failing_router = || {
        serve_autostarted_router(runtime_directory.path(), None, || {
            Err("the socket cannot be bound".to_string())
        })
    };

    assert_eq!(
        run_failing_router(),
        Err("the socket cannot be bound".to_string())
    );
    assert_eq!(
        run_failing_router(),
        Err("the socket cannot be bound".to_string())
    );
    assert_eq!(run_failing_router(), Ok(AutostartOutcome::End));
}

#[test]
fn a_router_that_panics_counts_as_one_end() {
    let runtime_directory = build_test_runtime_directory();

    let outcome = serve_autostarted_router(runtime_directory.path(), None, || {
        panic!("a defect in the router")
    });

    assert_eq!(outcome, Err("the router panicked".to_string()));
    assert_eq!(count_logged_ends(runtime_directory.path()), 1);
}

#[test]
fn a_registration_file_that_is_gone_runs_no_router() {
    let runtime_directory = build_test_runtime_directory();
    let registration_file = runtime_directory.path().join("unit");

    let (outcome, serve_count) = serve_once(runtime_directory.path(), Some(&registration_file));

    assert_eq!(outcome, Ok(AutostartOutcome::End));
    assert_eq!(serve_count, 0);
}

/// The program waits for a router that another process runs. When that process
/// ends, the program asks to be started again, with one end counted. It runs no
/// router of its own.
#[test]
fn the_program_waits_for_a_running_router_and_starts_again_at_its_end() {
    let runtime_directory = build_test_runtime_directory();
    let mut router_process = start_long_process();
    let router_listener = Listener::bind(&compute_router_socket_address(runtime_directory.path()))
        .expect("the stand-in router binds");
    write_router_endpoint(runtime_directory.path(), "first", router_process.id());
    let (outcome_sender, outcome_receiver) = mpsc::channel();
    let watched_directory = runtime_directory.path().to_path_buf();
    thread::spawn(move || {
        let _ = outcome_sender.send(serve_once(&watched_directory, None));
    });

    assert_eq!(
        outcome_receiver.recv_timeout(QUIET_WAIT_DURATION),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    drop(router_listener);
    router_process.kill().expect("the process is killed");
    router_process.wait().expect("the process is collected");

    assert_eq!(
        outcome_receiver.recv_timeout(EVENT_WAIT_DURATION),
        Ok((Ok(AutostartOutcome::StartProgramAgain), 0))
    );
    assert_eq!(count_logged_ends(runtime_directory.path()), 1);
}

/// A program that loses the router lock to a router that starts at the same
/// moment waits for that router.
#[test]
fn a_program_that_loses_the_router_lock_waits_for_the_router_that_holds_it() {
    let runtime_directory = build_test_runtime_directory();
    let mut router_process = start_long_process();
    let router_process_id = router_process.id();
    let (outcome_sender, outcome_receiver) = mpsc::channel();
    let watched_directory = runtime_directory.path().to_path_buf();
    thread::spawn(move || {
        let outcome = serve_autostarted_router(&watched_directory, None, || {
            // The other router: it listens, and this one serves nothing.
            let router_listener =
                Listener::bind(&compute_router_socket_address(&watched_directory))
                    .expect("the stand-in router binds");
            write_router_endpoint(&watched_directory, "other", router_process_id);
            thread::spawn(move || while router_listener.accept().is_ok() {});
            Ok(())
        });
        let _ = outcome_sender.send(outcome);
    });

    assert_eq!(
        outcome_receiver.recv_timeout(QUIET_WAIT_DURATION),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    router_process.kill().expect("the process is killed");
    router_process.wait().expect("the process is collected");
}

#[test]
fn the_supervisor_starts_a_router_when_none_runs() {
    let runtime_directory = build_test_runtime_directory();
    let start_count = Cell::new(0);

    // The router it starts ends at once: the third end stops the program.
    let supervised = supervise_router(runtime_directory.path(), None, || {
        start_count.set(start_count.get() + 1);
        write_router_endpoint(
            runtime_directory.path(),
            &format!("router-{}", start_count.get()),
            ENDED_PROCESS_ID,
        );
        Ok(())
    });

    assert!(supervised.is_ok(), "{supervised:?}");
    assert_eq!(start_count.get(), 3);
    assert_eq!(count_logged_ends(runtime_directory.path()), 3);
}

#[test]
fn the_supervisor_gives_up_on_a_router_that_never_starts() {
    let runtime_directory = build_test_runtime_directory();
    let start_count = Cell::new(0);

    let supervised = supervise_router(runtime_directory.path(), None, || {
        start_count.set(start_count.get() + 1);
        Err(io::Error::other("no router"))
    });

    assert!(supervised.is_ok(), "{supervised:?}");
    // The first try is not an end; three ends follow it.
    assert_eq!(start_count.get(), 3);
}

#[test]
fn the_supervisor_with_no_registration_file_starts_nothing() {
    let runtime_directory = build_test_runtime_directory();
    let registration_file = runtime_directory.path().join("task.xml");

    let supervised = supervise_router(runtime_directory.path(), Some(&registration_file), || {
        panic!("no router starts")
    });

    assert!(supervised.is_ok(), "{supervised:?}");
}
