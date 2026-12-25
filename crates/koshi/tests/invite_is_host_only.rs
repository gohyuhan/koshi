//! `koshi invite` runs on the machine hosting the session and nowhere else.
//!
//! `--remote` is refused two ways depending on where the flag sits, and both
//! refusals land before any connection is opened: naming a server that was never
//! saved changes nothing about either answer. The last test pins which terminals
//! the refusal of a watched pane reaches: a run in a pane, and never a run
//! outside every pane.

mod common;

use common::{build_koshi_command_under_home, build_short_test_directory};

/// Every form of `koshi invite`, without the `--remote` flag.
const INVITE_COMMAND_ARGUMENTS: [&[&str]; 4] = [
    &["invite", "bob"],
    &["invite", "--cancel"],
    &["invite", "--list"],
    &["invite", "--revoke", "bob"],
];

/// A server name this machine has not saved.
const UNSAVED_SERVER_NAME: &str = "some-other-box";

/// Run the koshi binary under a fresh test home with `arguments` and hand back
/// `(exit code, stdout, stderr)`.
fn run_koshi_with_arguments(arguments: &[&str]) -> (Option<i32>, String, String) {
    let test_home_directory = build_short_test_directory();
    let process_output = build_koshi_command_under_home(test_home_directory.path())
        .args(arguments)
        .output()
        .expect("the koshi binary runs");
    (
        process_output.status.code(),
        String::from_utf8_lossy(&process_output.stdout).into_owned(),
        String::from_utf8_lossy(&process_output.stderr).into_owned(),
    )
}

#[test]
fn a_remote_flag_before_an_invite_is_a_usage_error() {
    for invite_command_arguments in INVITE_COMMAND_ARGUMENTS {
        let mut command_arguments = vec!["--remote", UNSAVED_SERVER_NAME];
        command_arguments.extend_from_slice(invite_command_arguments);
        let (exit_code, stdout, stderr) = run_koshi_with_arguments(&command_arguments);

        // The root flags conflict with every subcommand
        // (`args_conflicts_with_subcommands`): clap refuses this spelling
        // before koshi's own code runs. Exit 2 is clap's usage error.
        assert_eq!(
            exit_code,
            Some(2),
            "`koshi {}` is a usage error: {stderr}",
            command_arguments.join(" ")
        );
        assert!(
            stderr.contains("cannot be used with '--remote <SERVER>'"),
            "the usage error names the flag it conflicts with: {stderr}"
        );
        assert!(
            stdout.is_empty(),
            "a refused invite prints no answer: {stdout}"
        );
    }
}

#[test]
fn a_remote_flag_after_an_invite_is_refused_before_anything_is_asked() {
    for invite_command_arguments in INVITE_COMMAND_ARGUMENTS {
        let mut command_arguments = invite_command_arguments.to_vec();
        command_arguments.extend_from_slice(&["--remote", UNSAVED_SERVER_NAME]);
        let (exit_code, stdout, stderr) = run_koshi_with_arguments(&command_arguments);

        // `--remote` is global: this spelling parses and reaches koshi's own
        // check. `--remote` carries `join`, `list-sessions`, `download`,
        // `upload`, and the action verbs, and `invite` is none of them. Exit 2 is
        // `CliExitCode::UsageOrConfig`, which `CliError::InvalidArgs` maps to
        // — the same code clap's own usage error uses.
        assert_eq!(
            exit_code,
            Some(2),
            "`koshi {}` is refused: {stderr}",
            command_arguments.join(" ")
        );
        assert_eq!(
            stderr.trim_end(),
            "koshi: invalid arguments: --remote works with `join`, `list-sessions`, \
             `download`, `upload`, `forward`, and the action verbs, such as `koshi join --remote \
             <server>`",
            "the refusal names what to type instead"
        );
        assert!(
            stdout.is_empty(),
            "a refused invite prints no answer: {stdout}"
        );
    }
}

/// A session name no running session carries.
const UNKNOWN_SESSION_NAME: &str = "ghost-session";

/// The session the pane variables name; no session server answers for it.
const PANE_SESSION_ID: &str = "11111111-1111-4111-8111-111111111111";

/// The pane the pane variables name.
const PANE_ID: &str = "22222222-2222-4222-8222-222222222222";

/// Run `koshi invite --list --session ghost-session` under a fresh test home and
/// hand back `(exit code, stdout, stderr)`.
///
/// The runtime directory the run names is one nothing creates. The run finds
/// no session endpoint and no router socket, and starts no router.
///
/// `is_in_pane` true sets the variables a session server exports into a pane:
/// `KOSHI`, `KOSHI_SESSION_ID`, and `KOSHI_PANE_ID`. False leaves the run with
/// no pane variable, even when the test suite runs in a pane.
fn run_invite_list_command(is_in_pane: bool) -> (Option<i32>, String, String) {
    let test_home_directory = build_short_test_directory();
    let mut process_command = build_koshi_command_under_home(test_home_directory.path());
    process_command.args(["invite", "--list", "--session", UNKNOWN_SESSION_NAME]);
    if is_in_pane {
        process_command
            .env("KOSHI", "1")
            .env("KOSHI_SESSION_ID", PANE_SESSION_ID)
            .env("KOSHI_PANE_ID", PANE_ID);
    }
    let process_output = process_command.output().expect("the koshi binary runs");
    (
        process_output.status.code(),
        String::from_utf8_lossy(&process_output.stdout).into_owned(),
        String::from_utf8_lossy(&process_output.stderr).into_owned(),
    )
}

#[test]
fn an_invite_outside_every_pane_passes_the_gate_and_an_invite_in_a_pane_meets_it() {
    let (exit_code, stdout, stderr) = run_invite_list_command(false);

    // Outside every pane the invite walks past the gate and stops at the session
    // the `--session` flag names. Exit 3 is `CliExitCode::SessionNotFound`,
    // which `CliError::SessionNotFound` maps to.
    assert_eq!(
        exit_code,
        Some(3),
        "an invite outside every pane reaches the session lookup: {stderr}"
    );
    assert_eq!(
        stderr.trim_end(),
        "koshi: session ghost-session is not running",
        "the session lookup answers, and no refusal does"
    );
    assert!(
        stdout.is_empty(),
        "an invite that names no running session prints no answer: {stdout}"
    );

    let (exit_code, stdout, stderr) = run_invite_list_command(true);

    // In a pane the gate runs first, and the session it asks answers nothing.
    // The invite is refused before the `--session` flag is resolved. Exit 1 is
    // `CliExitCode::RuntimeAction`, which `CliError::CommandRejected` maps to.
    assert_eq!(
        exit_code,
        Some(1),
        "an invite in a pane meets the gate: {stderr}"
    );
    assert!(
        stderr.contains("this session could not say who is attached to it"),
        "the gate refuses a pane whose session cannot say who watches it: {stderr}"
    );
    assert!(
        stdout.is_empty(),
        "a refused invite prints no answer: {stdout}"
    );
}
