//! Where a copy made in a pane ends when a real `koshi attach` client on a
//! pseudo terminal shows the pane.
//!
//! The client's `PATH` names one folder. The folder holds a fake `pbcopy` that
//! writes its locale, its arguments and its standard input to files in the test
//! home. No test changes the clipboard of the machine that runs it.
#![cfg(unix)]

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
#[cfg(target_os = "macos")]
use std::time::Instant;

use koshi_core::ids::SessionId;

mod common;

use common::session_connection::{create_pane, wait_for_session_connection};
use common::terminal_client::{
    start_terminal_koshi_command, RouterStartedByClient, TerminalKoshiCommand,
};
use common::{
    build_shell_spawn_spec, build_short_test_directory, resolve_runtime_directory_under_home,
    start_session_server_under_home, wait_for_attached_client_count, SessionProcess,
};
#[cfg(target_os = "macos")]
use common::{POLL_INTERVAL_DURATION, WAIT_DURATION};

/// The `OSC 52` sequence that copies `héllo` to the clipboard.
const HELLO_COPY_BYTES: &[u8] = b"\x1b]52;c;aMOpbGxv\x07";

/// A pane script that writes [`HELLO_COPY_BYTES`], then stays.
const COPY_HELLO_SCRIPT: &str = "printf '\\033]52;c;aMOpbGxv\\007'; sleep 60";

/// Write a fake `pbcopy` into `home_directory`/`bin`. It writes `LC_ALL` and its
/// arguments to `arguments.txt` in `home_directory`, and then its standard input
/// to `clipboard.txt`, which appears once it is whole.
fn write_fake_pbcopy(home_directory: &Path) {
    let program_directory = home_directory.join("bin");
    std::fs::create_dir(&program_directory).expect("the program folder is made");
    let program_path = program_directory.join("pbcopy");
    let home_path = home_directory.display();
    std::fs::write(
        &program_path,
        format!(
            "#!/bin/sh\nprintf '%s %s' \"$LC_ALL\" \"$*\" > '{home_path}/arguments.txt'\n\
             /bin/cat > '{home_path}/clipboard.tmp'\n\
             /bin/mv '{home_path}/clipboard.tmp' '{home_path}/clipboard.txt'\n"
        ),
    )
    .expect("the fake pbcopy is written");
    std::fs::set_permissions(&program_path, std::fs::Permissions::from_mode(0o755))
        .expect("the fake pbcopy may run");
}

/// A client on a terminal that shows a pane which copied `héllo`, and the
/// processes behind it.
struct CopyingSession {
    /// The client.
    terminal_client: TerminalKoshiCommand,
    /// The session server.
    _session_process: SessionProcess,
    /// The router that the client started.
    _router: RouterStartedByClient,
}

/// Start a session under `home_directory`, attach a client with `ssh_variables`
/// in its environment and the fake `pbcopy` on its `PATH`, then make a pane that
/// runs [`COPY_HELLO_SCRIPT`].
fn start_copying_session(
    home_directory: &Path,
    ssh_variables: &[(&str, &OsStr)],
) -> CopyingSession {
    write_fake_pbcopy(home_directory);
    let runtime_directory = resolve_runtime_directory_under_home(home_directory);
    let session_id = SessionId::new();
    let session_process =
        start_session_server_under_home(home_directory, &runtime_directory, session_id);
    let router = RouterStartedByClient {
        runtime_directory: runtime_directory.clone(),
    };
    let (mut control_connection, _) = wait_for_session_connection(&runtime_directory, session_id);
    let program_directory = home_directory.join("bin");
    let mut client_variables = vec![("PATH", program_directory.as_os_str())];
    client_variables.extend_from_slice(ssh_variables);
    let mut terminal_client = start_terminal_koshi_command(
        home_directory,
        &["attach", &session_id.to_string()],
        &client_variables,
    );
    wait_for_attached_client_count(
        &runtime_directory,
        session_id,
        1,
        &mut terminal_client.running_client,
    );
    let client_id = koshi_link::discovery::fetch_session_overview(
        &runtime_directory,
        None,
        session_id,
        None,
        None,
    )
    .expect("the session server describes itself")
    .clients
    .first()
    .expect("one client is attached")
    .client_id;
    create_pane(
        &mut control_connection,
        session_id,
        client_id,
        Some(build_shell_spawn_spec(COPY_HELLO_SCRIPT)),
    );
    CopyingSession {
        terminal_client,
        _session_process: session_process,
        _router: router,
    }
}

/// Whether `terminal_output_bytes` holds the start of an `OSC 52` sequence.
#[cfg(target_os = "macos")]
fn has_osc52_sequence(terminal_output_bytes: &[u8]) -> bool {
    terminal_output_bytes
        .windows(b"\x1b]52;".len())
        .any(|window| window == b"\x1b]52;")
}

#[cfg(target_os = "macos")]
#[test]
fn a_mac_client_at_its_own_screen_writes_a_pane_copy_with_pbcopy_and_no_osc_52() {
    let home_directory = build_short_test_directory();

    let copying_session = start_copying_session(home_directory.path(), &[]);

    let wait_deadline = Instant::now() + WAIT_DURATION;
    let clipboard_text = loop {
        if let Ok(clipboard_text) =
            std::fs::read_to_string(home_directory.path().join("clipboard.txt"))
        {
            break clipboard_text;
        }
        assert!(Instant::now() < wait_deadline, "pbcopy never ran");
        std::thread::sleep(POLL_INTERVAL_DURATION);
    };
    assert_eq!(clipboard_text, "héllo");
    assert_eq!(
        std::fs::read_to_string(home_directory.path().join("arguments.txt"))
            .expect("pbcopy wrote its arguments"),
        "en_US.UTF-8 -pboard general"
    );
    assert!(!has_osc52_sequence(
        &copying_session
            .terminal_client
            .terminal_output_bytes
            .lock()
            .expect("the terminal output lock")
    ));
}

#[test]
fn a_client_in_an_ssh_login_writes_a_pane_copy_as_osc_52_and_runs_no_pbcopy() {
    let home_directory = build_short_test_directory();

    let copying_session = start_copying_session(
        home_directory.path(),
        &[("SSH_CONNECTION", OsStr::new("192.0.2.1 50000 192.0.2.2 22"))],
    );

    copying_session.terminal_client.wait_for_terminal_output(
        "held the OSC 52 copy",
        |terminal_output_bytes| {
            terminal_output_bytes
                .windows(HELLO_COPY_BYTES.len())
                .any(|window| window == HELLO_COPY_BYTES)
        },
    );
    assert!(!home_directory.path().join("arguments.txt").exists());
}
