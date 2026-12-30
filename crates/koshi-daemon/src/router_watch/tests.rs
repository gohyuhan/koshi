//! Tests of the router watch: when a session starts the next router, when it
//! does not, and what it tells the people in the session.
//!
//! A stand-in router is a listener on the control socket of the runtime
//! directory, and an endpoint file. Its process is this test process while it
//! runs, and a process that does not exist once it ended.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use koshi_ipc::endpoint::resolve_update_lock_path;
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

/// Start a stand-in router that accepts every connection until the test
/// process ends.
fn start_listening_router(runtime_directory: &Path, connection_secret: &str) {
    let router_listener = Listener::bind(&compute_router_socket_address(runtime_directory))
        .expect("the stand-in router binds");
    write_router_endpoint(runtime_directory, connection_secret, std::process::id());
    thread::spawn(move || while router_listener.accept().is_ok() {});
}

/// The number of ends the end log of `runtime_directory` holds.
fn count_logged_ends(runtime_directory: &Path) -> usize {
    std::fs::read_to_string(resolve_router_end_log_path(runtime_directory))
        .expect("the end log reads")
        .lines()
        .count()
        - 1
}

#[test]
fn a_router_whose_process_ended_is_an_end_with_its_token() {
    let runtime_directory = build_test_runtime_directory();
    write_router_endpoint(runtime_directory.path(), "first", ENDED_PROCESS_ID);
    let mut last_router_token = None;

    let ended_router_token = wait_for_router_end(runtime_directory.path(), &mut last_router_token)
        .expect("the end is seen");

    assert_eq!(
        ended_router_token,
        Some(ConnectionToken::from_secret("first"))
    );
    assert_eq!(last_router_token, ended_router_token);
}

#[test]
fn a_killed_router_process_is_seen_at_once() {
    let runtime_directory = build_test_runtime_directory();
    let mut router_process = start_long_process();
    let router_listener = Listener::bind(&compute_router_socket_address(runtime_directory.path()))
        .expect("the stand-in router binds");
    write_router_endpoint(runtime_directory.path(), "first", router_process.id());
    let (end_sender, end_receiver) = mpsc::channel();
    let watched_directory = runtime_directory.path().to_path_buf();
    thread::spawn(move || {
        let _ = end_sender.send(wait_for_router_end(&watched_directory, &mut None).ok());
    });

    assert_eq!(
        end_receiver.recv_timeout(QUIET_WAIT_DURATION),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    drop(router_listener);
    router_process.kill().expect("the process is killed");
    router_process.wait().expect("the process is collected");

    assert_eq!(
        end_receiver.recv_timeout(EVENT_WAIT_DURATION),
        Ok(Some(Some(ConnectionToken::from_secret("first"))))
    );
}

#[test]
fn a_router_seen_while_it_ends_is_an_end_once_its_process_is_gone() {
    // The socket is closed and the process still runs, as in the moment
    // between the two parts of a process end.
    let runtime_directory = build_test_runtime_directory();
    let mut router_process = start_long_process();
    write_router_endpoint(runtime_directory.path(), "first", router_process.id());
    let (end_sender, end_receiver) = mpsc::channel();
    let watched_directory = runtime_directory.path().to_path_buf();
    thread::spawn(move || {
        let _ = end_sender.send(wait_for_router_end(&watched_directory, &mut None).ok());
    });

    assert_eq!(
        end_receiver.recv_timeout(QUIET_WAIT_DURATION),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    router_process.kill().expect("the process is killed");
    router_process.wait().expect("the process is collected");

    assert_eq!(
        end_receiver.recv_timeout(EVENT_WAIT_DURATION),
        Ok(Some(Some(ConnectionToken::from_secret("first"))))
    );
}

#[test]
fn twenty_sessions_that_see_one_end_start_one_router() {
    let runtime_directory = build_test_runtime_directory();
    write_router_endpoint(runtime_directory.path(), "first", ENDED_PROCESS_ID);
    let start_count = Arc::new(AtomicUsize::new(0));
    let session_threads: Vec<_> = (0..20)
        .map(|_| {
            let session_directory = runtime_directory.path().to_path_buf();
            let start_count = Arc::clone(&start_count);
            thread::spawn(move || {
                start_router_after_end(
                    &session_directory,
                    Some(&ConnectionToken::from_secret("first")),
                    &mut || {
                        start_count.fetch_add(1, Ordering::SeqCst);
                        start_listening_router(&session_directory, "second");
                        Ok(())
                    },
                )
                .expect("the end log is used")
            })
        })
        .collect();

    let has_router_answers: Vec<bool> = session_threads
        .into_iter()
        .map(|session_thread| session_thread.join().expect("the session thread ends"))
        .collect();

    assert_eq!(has_router_answers, vec![true; 20]);
    assert_eq!(start_count.load(Ordering::SeqCst), 1);
    assert_eq!(count_logged_ends(runtime_directory.path()), 1);
}

#[test]
fn a_router_that_never_starts_is_tried_twice() {
    let runtime_directory = build_test_runtime_directory();
    write_router_endpoint(runtime_directory.path(), "first", ENDED_PROCESS_ID);
    let start_count = Cell::new(0);

    let has_router = start_router_after_end(
        runtime_directory.path(),
        Some(&ConnectionToken::from_secret("first")),
        &mut || {
            start_count.set(start_count.get() + 1);
            Err(io::Error::other("the router did not start"))
        },
    )
    .expect("the end log is used");

    assert!(!has_router);
    assert_eq!(start_count.get(), 2);
    assert_eq!(count_logged_ends(runtime_directory.path()), 3);
}

#[test]
fn the_third_end_posts_one_warning_and_the_next_router_is_watched_again() {
    // Each router the watch starts has ended when the watch reads it. After
    // the warning, the test advertises a router that ended too. The watch
    // sees it and posts a second warning.
    let runtime_directory = build_test_runtime_directory();
    write_router_endpoint(runtime_directory.path(), "router-0", ENDED_PROCESS_ID);
    let watched_directory = runtime_directory.path().to_path_buf();
    let start_count = Arc::new(AtomicUsize::new(0));
    let watch_start_count = Arc::clone(&start_count);
    let (warning_sender, warning_receiver) = mpsc::channel();
    thread::spawn(move || {
        let _ = run_router_watch(
            &watched_directory,
            || {
                let router_number = watch_start_count.fetch_add(1, Ordering::SeqCst) + 1;
                write_router_endpoint(
                    &watched_directory,
                    &format!("router-{router_number}"),
                    ENDED_PROCESS_ID,
                );
                Ok(())
            },
            |warning_text| {
                let _ = warning_sender.send(warning_text.to_string());
            },
        );
    });

    assert_eq!(
        warning_receiver.recv_timeout(EVENT_WAIT_DURATION),
        Ok(ROUTER_STOPPED_TEXT.to_string())
    );
    assert_eq!(start_count.load(Ordering::SeqCst), 2);
    assert_eq!(
        warning_receiver.recv_timeout(QUIET_WAIT_DURATION),
        Err(mpsc::RecvTimeoutError::Timeout)
    );

    write_router_endpoint(runtime_directory.path(), "from-a-command", ENDED_PROCESS_ID);
    assert_eq!(
        warning_receiver.recv_timeout(EVENT_WAIT_DURATION),
        Ok(ROUTER_STOPPED_TEXT.to_string())
    );
    assert_eq!(start_count.load(Ordering::SeqCst), 2);
}

#[test]
fn no_router_starts_while_an_update_restarts_the_servers() {
    let runtime_directory = build_test_runtime_directory();
    write_router_endpoint(runtime_directory.path(), "first", ENDED_PROCESS_ID);
    let update_lock_file =
        std::fs::File::create(resolve_update_lock_path(runtime_directory.path()))
            .expect("the update lock file is made");
    update_lock_file.lock().expect("the update lock is taken");
    let (end_sender, end_receiver) = mpsc::channel();
    let watched_directory = runtime_directory.path().to_path_buf();
    thread::spawn(move || {
        let _ = end_sender.send(wait_for_router_end(&watched_directory, &mut None).ok());
    });

    assert_eq!(
        end_receiver.recv_timeout(QUIET_WAIT_DURATION),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    drop(update_lock_file);

    assert_eq!(
        end_receiver.recv_timeout(EVENT_WAIT_DURATION),
        Ok(Some(Some(ConnectionToken::from_secret("first"))))
    );
}

#[test]
fn a_session_that_never_saw_a_router_waits_for_one() {
    let runtime_directory = build_test_runtime_directory();
    let (end_sender, end_receiver) = mpsc::channel();
    let watched_directory = runtime_directory.path().to_path_buf();
    thread::spawn(move || {
        let _ = end_sender.send(wait_for_router_end(&watched_directory, &mut None).ok());
    });

    assert_eq!(
        end_receiver.recv_timeout(QUIET_WAIT_DURATION),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    write_router_endpoint(runtime_directory.path(), "first", ENDED_PROCESS_ID);

    assert_eq!(
        end_receiver.recv_timeout(EVENT_WAIT_DURATION),
        Ok(Some(Some(ConnectionToken::from_secret("first"))))
    );
}

#[test]
fn an_end_log_that_cannot_be_opened_starts_no_router_and_says_so() {
    let runtime_directory = build_test_runtime_directory();
    write_router_endpoint(runtime_directory.path(), "first", ENDED_PROCESS_ID);
    std::fs::create_dir(resolve_router_end_log_path(runtime_directory.path()))
        .expect("a folder takes the place of the end log");
    let watched_directory = runtime_directory.path().to_path_buf();
    let (warning_sender, warning_receiver) = mpsc::channel();
    let start_count = Arc::new(AtomicUsize::new(0));
    let watch_start_count = Arc::clone(&start_count);
    thread::spawn(move || {
        let _ = run_router_watch(
            &watched_directory,
            || {
                watch_start_count.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
            |warning_text| {
                let _ = warning_sender.send(warning_text.to_string());
            },
        );
    });

    let open_error = RouterEndLog::lock(runtime_directory.path()).expect_err("a folder is there");
    assert_eq!(
        warning_receiver.recv_timeout(EVENT_WAIT_DURATION),
        Ok(format!(
            "the koshi router ended, and koshi cannot start it again: {open_error}. Other \
             machines cannot connect. Run `koshi list-sessions` to start it"
        ))
    );
    assert_eq!(start_count.load(Ordering::SeqCst), 0);
}

#[test]
fn a_router_file_with_another_token_ends_the_wait_and_the_known_one_does_not() {
    let runtime_directory = build_test_runtime_directory();
    let (router_sender, router_receiver) = mpsc::channel();
    let mut router_endpoint_watch = RouterEndpointWatch {
        router_endpoint_path: resolve_router_endpoint_path(runtime_directory.path()),
        known_router_token: Some(ConnectionToken::from_secret("first")),
        router_sender,
    };

    assert!(router_endpoint_watch.reload_config_files(Vec::new()));
    write_router_endpoint(runtime_directory.path(), "first", ENDED_PROCESS_ID);
    assert!(router_endpoint_watch.reload_config_files(Vec::new()));
    assert_eq!(router_receiver.try_recv(), Err(mpsc::TryRecvError::Empty));

    write_router_endpoint(runtime_directory.path(), "second", ENDED_PROCESS_ID);
    assert!(!router_endpoint_watch.reload_config_files(Vec::new()));
    assert_eq!(router_receiver.try_recv(), Ok(()));
}
