//! The one question `koshi invite` asks on a machine whose `koshi.kdl`
//! names no remote listen address, answered on a pseudo terminal.
//!
//! The router takes port 7654, or a free one when another program holds it. Each
//! test reads the address it took from the `koshi.kdl` the router saved. The
//! tests run one at a time: each holds [`DEFAULT_PORT_LOCK`].
//!
//! Each test starts its router with a command that has no terminal. On Windows
//! the end of the console ends every process a command started in it.

mod common;

use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use koshi_ipc::router::{RemoteAccessStatus, RemoteListenSetting, RouterRequestKind, RouterResult};
use koshi_link::config::load_remote_listen_setting;
use tempfile::TempDir;

use common::terminal_client::{start_terminal_koshi_command, TerminalKoshiCommand};
use common::{
    build_short_test_directory, connect_to_router, resolve_config_directory_under_home,
    resolve_runtime_directory_under_home, run_koshi_under_home, send_router_request,
    start_router_process, write_test_config, RouterStartedByClient,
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

/// A test home whose router runs, with no port open and no `koshi.kdl`. The
/// router ends before the home is removed.
struct QuestionScene {
    /// Ends the router when it drops.
    _router: RouterStartedByClient,
    test_home_directory: TempDir,
    runtime_directory: PathBuf,
    config_file_path: PathBuf,
}

impl QuestionScene {
    /// Start the router of a fresh test home.
    fn with_router_running() -> QuestionScene {
        let test_home_directory = build_short_test_directory();
        let runtime_directory = resolve_runtime_directory_under_home(test_home_directory.path());
        let router = RouterStartedByClient {
            runtime_directory: runtime_directory.clone(),
        };
        let list_output = run_koshi_under_home(test_home_directory.path(), &["invite", "--list"]);
        assert_eq!(list_output.exit_code, Some(0), "{list_output:?}");
        QuestionScene {
            _router: router,
            config_file_path: resolve_config_file_path(test_home_directory.path()),
            runtime_directory,
            test_home_directory,
        }
    }

    /// Start `koshi invite` on a terminal and wait for its question.
    fn start_invite_until_question(&self) -> TerminalKoshiCommand {
        let invite_command =
            start_terminal_koshi_command(self.test_home_directory.path(), &["invite"], &[]);
        invite_command.wait_for_terminal_text(" on port 7654? [Y/n]");
        assert!(invite_command
            .read_terminal_text()
            .contains("Let other machines connect to "));
        invite_command
    }

    /// The address the `koshi.kdl` names.
    fn read_saved_address(&self) -> SocketAddr {
        let remote_listen_setting = load_remote_listen_setting(&self.config_file_path);
        let RemoteListenSetting::Address(saved_address) = remote_listen_setting else {
            panic!("the address is saved, got {remote_listen_setting:?}");
        };
        saved_address
    }
}

/// The address the router serving `runtime_directory` listens on, or `None`
/// while no port is open.
fn read_served_address(runtime_directory: &Path) -> Option<SocketAddr> {
    let mut router_connection = connect_to_router(runtime_directory);
    match send_router_request(&mut router_connection, RouterRequestKind::RemoteStatus) {
        RouterResult::RemoteStatus(remote_access_status) => match *remote_access_status {
            RemoteAccessStatus {
                is_listening: true,
                remote_listen_address: Some(remote_listen_address),
                ..
            } => Some(remote_listen_address),
            RemoteAccessStatus {
                is_listening: false,
                ..
            } => None,
            unexpected_remote_access_status => {
                panic!("a listen address, got {unexpected_remote_access_status:?}")
            }
        },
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
    let scene = QuestionScene::with_router_running();

    let mut invite_command = scene.start_invite_until_question();
    invite_command.type_text("\r");
    let exit_status = invite_command.wait_for_exit();

    let saved_address = scene.read_saved_address();
    invite_command.wait_for_terminal_text(&format!(
        "saved `remote-listen \"{saved_address}\"` in {}, so the port opens each time koshi \
             starts.",
        scene.config_file_path.display()
    ));
    assert_eq!(exit_status.code(), Some(0));
    assert_eq!(
        read_served_address(&scene.runtime_directory),
        Some(saved_address)
    );
    assert_port_answers(saved_address);

    let restart_output =
        run_koshi_under_home(scene.test_home_directory.path(), &["restart-servers"]);
    assert_eq!(
        restart_output.exit_code,
        Some(0),
        "the router restarts: {}",
        restart_output.standard_error
    );
    assert_eq!(
        read_served_address(&scene.runtime_directory),
        Some(saved_address)
    );
    assert_port_answers(saved_address);
}

#[test]
fn a_no_and_a_line_of_spaces_open_nothing_and_write_nothing() {
    let _default_port_guard = lock_default_port();
    let scene = QuestionScene::with_router_running();

    for typed_answer in ["n\r", "  \r"] {
        let mut invite_command = scene.start_invite_until_question();
        invite_command.type_text(typed_answer);
        let exit_status = invite_command.wait_for_exit();

        invite_command.wait_for_terminal_text(
            "koshi: the port stays closed. Run `koshi invite` to open it. No invite was made.",
        );
        assert_eq!(exit_status.code(), Some(1), "after {typed_answer:?}");
        assert_eq!(read_served_address(&scene.runtime_directory), None);
        assert!(!scene.config_file_path.exists());
    }
}

#[test]
fn a_line_added_while_the_question_waits_decides_the_address() {
    let _default_port_guard = lock_default_port();
    let scene = QuestionScene::with_router_running();
    let config_text = "version 2\nremote-listen \"127.0.0.1:0\"\n";

    let mut invite_command = scene.start_invite_until_question();
    write_test_config(scene.test_home_directory.path(), config_text);
    invite_command.type_text("\r");
    let exit_status = invite_command.wait_for_exit();

    let served_address =
        read_served_address(&scene.runtime_directory).expect("the named address is open");
    invite_command.wait_for_terminal_text(&format!(
        "koshi: the router listens on {served_address}, a loopback address, so no other machine \
         can use a code."
    ));
    assert_eq!(exit_status.code(), Some(1));
    assert_eq!(served_address.ip(), Ipv4Addr::LOCALHOST);
    assert_eq!(
        std::fs::read_to_string(&scene.config_file_path).expect("the koshi.kdl reads"),
        config_text
    );
}

#[test]
fn a_router_that_starts_after_the_yes_is_named_with_the_file_it_reads() {
    let _default_port_guard = lock_default_port();
    let router_home_directory = build_short_test_directory();
    let command_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(command_home_directory.path());
    let router_config_file_path = resolve_config_file_path(router_home_directory.path());
    let command_config_file_path = resolve_config_file_path(command_home_directory.path());
    let first_router = start_router_process(router_home_directory.path(), &runtime_directory);
    // Ends the router that the yes starts.
    let _second_router = RouterStartedByClient {
        runtime_directory: runtime_directory.clone(),
    };

    let mut invite_command =
        start_terminal_koshi_command(command_home_directory.path(), &["invite"], &[]);
    invite_command.wait_for_terminal_text(" on port 7654? [Y/n]");
    invite_command.wait_for_terminal_text(&format!(
        "koshi: the running router reads {}, not {}, and only the router's file sets the remote \
         port",
        router_config_file_path.display(),
        command_config_file_path.display()
    ));
    drop(first_router);
    invite_command.type_text("\r");
    let exit_status = invite_command.wait_for_exit();

    invite_command.wait_for_terminal_text(&format!(
        "koshi: the running router now reads {}",
        command_config_file_path.display()
    ));
    invite_command.wait_for_terminal_text(&format!(
        "in {}, so the port opens each time koshi starts.",
        command_config_file_path.display()
    ));
    assert_eq!(exit_status.code(), Some(0));
    assert!(!router_config_file_path.exists());
}

#[test]
fn two_commands_answered_at_once_share_one_port_and_one_line() {
    let _default_port_guard = lock_default_port();
    let scene = QuestionScene::with_router_running();

    let mut first_command = scene.start_invite_until_question();
    let mut second_command = scene.start_invite_until_question();
    first_command.type_text("\r");
    second_command.type_text("\r");
    let first_exit_status = first_command.wait_for_exit();
    let second_exit_status = second_command.wait_for_exit();

    assert_eq!(
        first_exit_status.code(),
        Some(0),
        "{}",
        first_command.read_terminal_text()
    );
    assert_eq!(
        second_exit_status.code(),
        Some(0),
        "{}",
        second_command.read_terminal_text()
    );
    assert_eq!(
        read_served_address(&scene.runtime_directory),
        Some(scene.read_saved_address())
    );
    let config_text =
        std::fs::read_to_string(&scene.config_file_path).expect("the koshi.kdl reads");
    assert_eq!(config_text.matches("remote-listen").count(), 1);
}

/// A `koshi.kdl` with the text `version 2` that takes no change until this
/// drops. On Unix it is a symbolic link into a folder that takes no new file.
/// On Windows it is a read-only file.
struct UnwritableConfigFile {
    #[cfg(unix)]
    read_only_directory: TempDir,
    #[cfg(windows)]
    config_file_path: PathBuf,
}

impl UnwritableConfigFile {
    /// Make the file at `config_file_path`, with its folder.
    fn create_at(config_file_path: &Path) -> UnwritableConfigFile {
        std::fs::create_dir_all(config_file_path.parent().expect("the config folder"))
            .expect("the config folder is created");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let read_only_directory = build_short_test_directory();
            let linked_config_file_path = read_only_directory.path().join("koshi.kdl");
            std::fs::write(&linked_config_file_path, "version 2\n")
                .expect("the linked file is written");
            std::os::unix::fs::symlink(&linked_config_file_path, config_file_path)
                .expect("the koshi.kdl link is created");
            std::fs::set_permissions(
                read_only_directory.path(),
                std::fs::Permissions::from_mode(0o500),
            )
            .expect("the linked folder takes no file");
            UnwritableConfigFile {
                read_only_directory,
            }
        }
        #[cfg(windows)]
        {
            std::fs::write(config_file_path, "version 2\n").expect("the file is written");
            let mut file_permissions = std::fs::metadata(config_file_path)
                .expect("the file's metadata reads")
                .permissions();
            file_permissions.set_readonly(true);
            std::fs::set_permissions(config_file_path, file_permissions)
                .expect("the file takes no change");
            UnwritableConfigFile {
                config_file_path: config_file_path.to_path_buf(),
            }
        }
    }
}

impl Drop for UnwritableConfigFile {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let _ = std::fs::set_permissions(
                self.read_only_directory.path(),
                std::fs::Permissions::from_mode(0o700),
            );
        }
        #[cfg(windows)]
        {
            if let Ok(file_metadata) = std::fs::metadata(&self.config_file_path) {
                let mut file_permissions = file_metadata.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                file_permissions.set_readonly(false);
                let _ = std::fs::set_permissions(&self.config_file_path, file_permissions);
            }
        }
    }
}

#[test]
fn a_koshi_kdl_that_cannot_be_written_leaves_the_port_open_until_the_router_ends() {
    #[cfg(unix)]
    // SAFETY: `geteuid` reads the user id of this process and takes no argument.
    if unsafe { libc::geteuid() } == 0 {
        // The root user writes in every folder.
        return;
    }
    let _default_port_guard = lock_default_port();
    let scene = QuestionScene::with_router_running();
    let _unwritable_config_file = UnwritableConfigFile::create_at(&scene.config_file_path);

    let mut invite_command = scene.start_invite_until_question();
    invite_command.type_text("\r");
    let exit_status = invite_command.wait_for_exit();
    let served_address = read_served_address(&scene.runtime_directory).expect("the port is open");

    invite_command.wait_for_terminal_text(&format!(
        "the port is open until the router ends, because {} was not changed: ",
        scene.config_file_path.display()
    ));
    invite_command.wait_for_terminal_text(&format!(
        "add `remote-listen \"{served_address}\"` to that file."
    ));
    assert_eq!(exit_status.code(), Some(0));
    assert_eq!(
        std::fs::read_to_string(&scene.config_file_path).expect("the koshi.kdl reads"),
        "version 2\n"
    );
    assert_port_answers(served_address);
}
