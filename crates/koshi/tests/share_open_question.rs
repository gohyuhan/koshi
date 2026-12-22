//! The one question `koshi share open` asks on a machine whose `koshi.kdl`
//! names no remote listen address, answered on a pseudo terminal.
//!
//! The router takes port 7654, or a free one when another program holds it. Each
//! test reads the address it took from the `koshi.kdl` the command saved. The
//! tests run one at a time: each holds [`DEFAULT_PORT_LOCK`].
#![cfg(unix)]

mod common;

use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use koshi_ipc::router::{RouterRequestKind, RouterResult};
use koshi_link::config::load_server_config_file;

use common::terminal_client::{
    start_terminal_koshi_command, RouterStartedByClient, TerminalKoshiCommand,
};
use common::{
    build_short_test_directory, connect_to_router, resolve_config_directory_under_home,
    resolve_runtime_directory_under_home, run_koshi_under_home, send_router_request,
};

/// Held by the one test whose router can take or give up port 7654.
static DEFAULT_PORT_LOCK: Mutex<()> = Mutex::new(());

/// Take [`DEFAULT_PORT_LOCK`], also after a test that held it failed.
fn lock_default_port() -> MutexGuard<'static, ()> {
    DEFAULT_PORT_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// The `koshi.kdl` a koshi run under `home_directory` reads.
fn resolve_config_file_path(home_directory: &Path) -> PathBuf {
    resolve_config_directory_under_home(home_directory).join("koshi.kdl")
}

/// Start `koshi share open` on a terminal and wait for its question.
fn start_share_open_until_question(home_directory: &Path) -> TerminalKoshiCommand {
    let share_open_command = start_terminal_koshi_command(home_directory, &["share", "open"], &[]);
    share_open_command.wait_for_terminal_output("asked the question", |terminal_output_bytes| {
        let terminal_output = String::from_utf8_lossy(terminal_output_bytes);
        terminal_output.starts_with("Let other machines connect to ")
            && terminal_output.ends_with(" on port 7654? [Y/n] ")
    });
    share_open_command
}

/// Everything `share_open_command` wrote to its terminal so far.
fn read_terminal_output(share_open_command: &TerminalKoshiCommand) -> String {
    String::from_utf8_lossy(
        &share_open_command
            .terminal_output_bytes
            .lock()
            .expect("the terminal output lock"),
    )
    .into_owned()
}

/// The address the router serving `runtime_directory` listens on, or `None`
/// while no port is open.
fn read_served_address(runtime_directory: &Path) -> Option<SocketAddr> {
    let mut router_connection = connect_to_router(runtime_directory);
    match send_router_request(&mut router_connection, RouterRequestKind::RemoteStatus) {
        RouterResult::RemoteStatus {
            is_listening: true,
            remote_listen_address,
            ..
        } => remote_listen_address,
        RouterResult::RemoteStatus { .. } => None,
        unexpected_router_result => panic!("a status answer, got {unexpected_router_result:?}"),
    }
}

/// Assert that `remote_listen_address` is on every IPv4 address and that its
/// port answers.
fn assert_port_answers(remote_listen_address: SocketAddr) {
    assert_eq!(remote_listen_address.ip(), Ipv4Addr::UNSPECIFIED);
    TcpStream::connect((Ipv4Addr::LOCALHOST, remote_listen_address.port()))
        .expect("the port answers");
}

#[test]
fn enter_opens_the_port_saves_the_line_and_the_port_answers_after_a_restart() {
    let _default_port_guard = lock_default_port();
    let test_home_directory = build_short_test_directory();
    let home_directory = test_home_directory.path();
    let runtime_directory = resolve_runtime_directory_under_home(home_directory);
    let config_file_path = resolve_config_file_path(home_directory);
    let _router = RouterStartedByClient {
        runtime_directory: runtime_directory.clone(),
    };

    let mut share_open_command = start_share_open_until_question(home_directory);
    share_open_command.type_text("\r");
    let exit_status = share_open_command.wait_for_exit();

    let saved_address = load_server_config_file(&config_file_path)
        .remote_listen_address
        .expect("the address is saved");
    share_open_command.wait_for_terminal_output("named the saved line", |terminal_output_bytes| {
        String::from_utf8_lossy(terminal_output_bytes).ends_with(&format!(
            "saved `remote-listen \"{saved_address}\"` in {}, so the port opens each time koshi \
             starts.\r\n",
            config_file_path.display()
        ))
    });
    assert_eq!(exit_status.code(), Some(0));
    assert_eq!(read_served_address(&runtime_directory), Some(saved_address));
    assert_port_answers(saved_address);

    let restart_output = run_koshi_under_home(home_directory, &["restart-servers"]);
    assert_eq!(
        restart_output.exit_code,
        Some(0),
        "the router restarts: {}",
        restart_output.standard_error
    );
    assert_eq!(read_served_address(&runtime_directory), Some(saved_address));
    assert_port_answers(saved_address);
}

#[test]
fn a_no_opens_nothing_and_writes_nothing() {
    let _default_port_guard = lock_default_port();
    let test_home_directory = build_short_test_directory();
    let home_directory = test_home_directory.path();
    let runtime_directory = resolve_runtime_directory_under_home(home_directory);
    let _router = RouterStartedByClient {
        runtime_directory: runtime_directory.clone(),
    };

    let mut share_open_command = start_share_open_until_question(home_directory);
    share_open_command.type_text("n\r");
    let exit_status = share_open_command.wait_for_exit();

    share_open_command.wait_for_terminal_output("named the way back", |terminal_output_bytes| {
        String::from_utf8_lossy(terminal_output_bytes)
            .ends_with("koshi: the port stays closed. Run `koshi share open` to open it.\r\n")
    });
    assert_eq!(exit_status.code(), Some(1));
    assert_eq!(read_served_address(&runtime_directory), None);
    assert!(!resolve_config_file_path(home_directory).exists());
}

#[test]
fn two_commands_answered_at_once_share_one_port_and_one_line() {
    let _default_port_guard = lock_default_port();
    let test_home_directory = build_short_test_directory();
    let home_directory = test_home_directory.path();
    let runtime_directory = resolve_runtime_directory_under_home(home_directory);
    let config_file_path = resolve_config_file_path(home_directory);
    let _router = RouterStartedByClient {
        runtime_directory: runtime_directory.clone(),
    };

    let mut first_command = start_share_open_until_question(home_directory);
    let mut second_command = start_share_open_until_question(home_directory);
    first_command.type_text("\r");
    second_command.type_text("\r");
    let first_exit_status = first_command.wait_for_exit();
    let second_exit_status = second_command.wait_for_exit();

    assert_eq!(
        first_exit_status.code(),
        Some(0),
        "{}",
        read_terminal_output(&first_command)
    );
    assert_eq!(
        second_exit_status.code(),
        Some(0),
        "{}",
        read_terminal_output(&second_command)
    );
    let saved_address = load_server_config_file(&config_file_path)
        .remote_listen_address
        .expect("the address is saved");
    assert_eq!(read_served_address(&runtime_directory), Some(saved_address));
    let config_text = std::fs::read_to_string(&config_file_path).expect("the koshi.kdl reads");
    assert_eq!(config_text.matches("remote-listen").count(), 1);
}

#[test]
fn a_koshi_kdl_that_cannot_be_written_leaves_the_port_open_until_the_router_ends() {
    // SAFETY: `geteuid` reads the user id of this process and takes no argument.
    if unsafe { libc::geteuid() } == 0 {
        // The root user writes in every folder.
        return;
    }
    let _default_port_guard = lock_default_port();
    let test_home_directory = build_short_test_directory();
    let home_directory = test_home_directory.path();
    let runtime_directory = resolve_runtime_directory_under_home(home_directory);
    let config_file_path = resolve_config_file_path(home_directory);
    let _router = RouterStartedByClient {
        runtime_directory: runtime_directory.clone(),
    };
    // `koshi.kdl` is a symbolic link into a folder that takes no new file.
    let read_only_directory = build_short_test_directory();
    let linked_config_file_path = read_only_directory.path().join("koshi.kdl");
    std::fs::write(&linked_config_file_path, "version 2\n").expect("the linked file is written");
    std::fs::create_dir_all(resolve_config_directory_under_home(home_directory))
        .expect("the config folder is created");
    std::os::unix::fs::symlink(&linked_config_file_path, &config_file_path)
        .expect("the koshi.kdl link is created");
    std::fs::set_permissions(
        read_only_directory.path(),
        std::fs::Permissions::from_mode(0o500),
    )
    .expect("the linked folder takes no file");

    let mut share_open_command = start_share_open_until_question(home_directory);
    share_open_command.type_text("\r");
    let exit_status = share_open_command.wait_for_exit();
    let served_address = read_served_address(&runtime_directory).expect("the port is open");
    std::fs::set_permissions(
        read_only_directory.path(),
        std::fs::Permissions::from_mode(0o700),
    )
    .expect("the linked folder takes files again");

    share_open_command.wait_for_terminal_output("named the line to add", |terminal_output_bytes| {
        let terminal_output = String::from_utf8_lossy(terminal_output_bytes);
        terminal_output.contains(&format!(
            "the port is open until the router ends, because {} was not changed: ",
            config_file_path.display()
        )) && terminal_output.ends_with(&format!(
            "add `remote-listen \"{served_address}\"` to that file.\r\n"
        ))
    });
    assert_eq!(exit_status.code(), Some(0));
    assert_eq!(
        std::fs::read_to_string(&config_file_path).expect("the koshi.kdl reads"),
        "version 2\n"
    );
    assert_port_answers(served_address);
}
