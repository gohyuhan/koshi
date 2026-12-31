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
