//! `koshi invite --qr` against a real router: the code on standard output, and
//! the QR code or the line in its place on standard error.

mod common;

use std::net::Ipv4Addr;

use koshi_test_support::tcp_port::find_unassigned_port;
use tempfile::TempDir;

use common::{
    build_short_test_directory, resolve_runtime_directory_under_home, run_koshi_under_home,
    write_test_config, KoshiRunOutput, RouterStartedByClient,
};

/// What starts each line of a drawn QR code.
const QR_LINE_COLORS: &str = "\x1b[38;5;16;48;5;231m";

/// A test home whose router opens its port on every IPv4 address. The router
/// ends before the home is removed.
struct InvitingMachine {
    /// Ends the router when it drops.
    _router: RouterStartedByClient,
    home_directory: TempDir,
}

impl InvitingMachine {
    /// A fresh test home that names a free port in its `koshi.kdl`.
    fn new() -> InvitingMachine {
        let home_directory = build_short_test_directory();
        let port = find_unassigned_port(&[Ipv4Addr::UNSPECIFIED.into()]);
        write_test_config(
            home_directory.path(),
            &format!("version 2\nremote-listen \"0.0.0.0:{port}\"\n"),
        );
        InvitingMachine {
            _router: RouterStartedByClient {
                runtime_directory: resolve_runtime_directory_under_home(home_directory.path()),
            },
            home_directory,
        }
    }
}

#[test]
fn an_invite_with_qr_and_a_piped_standard_error_prints_the_code_alone_and_draws_nothing() {
    let machine = InvitingMachine::new();

    let KoshiRunOutput {
        standard_output,
        standard_error,
        exit_code,
    } = run_koshi_under_home(machine.home_directory.path(), &["invite", "--qr"]);

    assert_eq!(exit_code, Some(0), "{standard_error}");
    assert_eq!(standard_output.lines().count(), 1);
    assert!(
        standard_output.starts_with("koshi-invite/1:"),
        "standard output holds the code alone"
    );
    assert!(
        standard_error.ends_with("no QR code: standard error is not a terminal.\n"),
        "{standard_error}"
    );
    assert!(!standard_error.contains(QR_LINE_COLORS));

    let plain_run = run_koshi_under_home(machine.home_directory.path(), &["invite"]);
    assert_eq!(plain_run.exit_code, Some(0), "{}", plain_run.standard_error);
    assert!(
        !plain_run.standard_error.contains("QR"),
        "{}",
        plain_run.standard_error
    );
}

/// The terminal decides: the code of this machine is drawn whole on a terminal
/// large enough for every code, and not at all on one of 80 by 24.
#[cfg(unix)]
#[test]
fn an_invite_with_qr_draws_the_code_only_on_a_terminal_that_holds_it() {
    use common::terminal_client::{start_sized_terminal_koshi_command, TERMINAL_SIZE};
    use koshi_core::process::PtySize;

    let machine = InvitingMachine::new();
    let large_terminal_size = PtySize {
        column_count: 130,
        row_count: 70,
    };

    let mut large_command = start_sized_terminal_koshi_command(
        machine.home_directory.path(),
        &["invite", "--qr"],
        &[],
        large_terminal_size,
    );
    assert!(large_command.wait_for_exit().success());
    // The last line of a drawing is the bottom of its quiet zone.
    large_command.wait_for_terminal_text("\x1b[0m\r\n");
    let large_text = large_command.read_terminal_text();
    assert!(large_text.contains(QR_LINE_COLORS), "{large_text:?}");

    let mut small_command = start_sized_terminal_koshi_command(
        machine.home_directory.path(),
        &["invite", "--qr"],
        &[],
        TERMINAL_SIZE,
    );
    assert!(small_command.wait_for_exit().success());
    small_command.wait_for_terminal_text("The code above still works.");
    let small_text = small_command.read_terminal_text();
    assert!(
        small_text.contains("no QR code: it needs a terminal of "),
        "{small_text:?}"
    );
    assert!(!small_text.contains(QR_LINE_COLORS), "{small_text:?}");
}

/// What `koshi invite --qr` writes to a pseudo terminal of 130 by 70 that is
/// its controlling terminal, with `environment_variables` added to the
/// environment that [`build_koshi_child_environment`] gives. The command exits
/// with code `0`.
#[cfg(unix)]
fn run_invite_qr_on_controlling_terminal(
    home_directory: &std::path::Path,
    environment_variables: &[(&str, &str)],
) -> String {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::mpsc::{self, Sender};
    use std::sync::Arc;
    use std::time::Duration;

    use common::{build_koshi_child_environment, TerminalOutput};
    use koshi_core::ids::PaneId;
    use koshi_core::process::{ExitStatus as PaneExitStatus, PtySize, ShellKind, SpawnSpec};
    use koshi_pty::backend::state::{PtyBackend, PtySink};
    use koshi_pty::portable::PortablePtyBackend;

    struct TerminalRecorder {
        terminal_output: Arc<TerminalOutput>,
        exit_status_sender: Sender<PaneExitStatus>,
    }

    impl PtySink for TerminalRecorder {
        fn accept_output_bytes(&self, _pane_id: PaneId, output_bytes: Vec<u8>) -> bool {
            self.terminal_output.append_output_bytes(&output_bytes);
            true
        }

        fn accept_exit_status(&self, _pane_id: PaneId, exit_status: PaneExitStatus) {
            let _ = self.exit_status_sender.send(exit_status);
        }
    }

    let (child_environment_variables, removed_variable_names) =
        build_koshi_child_environment(home_directory);
    let environment_variables: BTreeMap<String, String> = child_environment_variables
        .iter()
        .map(|(variable_name, variable_value)| {
            (
                variable_name.to_string_lossy().into_owned(),
                variable_value.to_string_lossy().into_owned(),
            )
        })
        .chain(
            environment_variables
                .iter()
                .map(|(variable_name, variable_value)| {
                    ((*variable_name).to_string(), (*variable_value).to_string())
                }),
        )
        .collect();
    let terminal_output = Arc::new(TerminalOutput::default());
    let (exit_status_sender, exit_status_receiver) = mpsc::channel();
    let pty_backend = PortablePtyBackend::with_pty_sink(Arc::new(TerminalRecorder {
        terminal_output: Arc::clone(&terminal_output),
        exit_status_sender,
    }));
    pty_backend
        .spawn_pane(
            PaneId::new(),
            SpawnSpec {
                program: PathBuf::from(env!("CARGO_BIN_EXE_koshi")),
                arguments: vec!["invite".to_string(), "--qr".to_string()],
                working_directory: Some(home_directory.to_path_buf()),
                environment_variables,
                environment_variable_removals: removed_variable_names
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
                shell_kind: ShellKind::Other("koshi".to_string()),
            },
            PtySize {
                column_count: 130,
                row_count: 70,
            },
        )
        .expect("the koshi binary starts");
    let exit_status = exit_status_receiver
        .recv_timeout(Duration::from_secs(30))
        .expect("the command exits");
    assert!(
        matches!(exit_status, PaneExitStatus::ExitCode(0)),
        "the command ended with {exit_status:?}"
    );
    // The last line of a drawing is the bottom of its quiet zone.
    terminal_output.wait_for_output_bytes("showed the end of the QR code", |output_bytes| {
        String::from_utf8_lossy(output_bytes).contains("\x1b[0m\r\n")
    });
    String::from_utf8_lossy(&terminal_output.read_output_bytes()).into_owned()
}

/// On its controlling terminal, koshi asks about pictures outside tmux, and in
/// a tmux pane asks nothing and draws the code as text.
#[cfg(unix)]
#[test]
fn an_invite_with_qr_in_a_tmux_pane_draws_text_and_asks_nothing() {
    let machine = InvitingMachine::new();

    let plain_text = run_invite_qr_on_controlling_terminal(machine.home_directory.path(), &[]);
    let tmux_text = run_invite_qr_on_controlling_terminal(
        machine.home_directory.path(),
        &[("TMUX", "/tmp/tmux-1000/default,5000,0")],
    );

    assert!(plain_text.contains("\x1b[c"), "{plain_text:?}");
    assert!(tmux_text.contains(QR_LINE_COLORS), "{tmux_text:?}");
    assert!(!tmux_text.contains("\x1b[c"), "{tmux_text:?}");
}
