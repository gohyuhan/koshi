//! The environment a login shell gives: the marker entries, and each way a
//! login shell fails to give one.

use super::*;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::unix::{parse_environment_output, read_login_environment, LoginAccount};

/// The bytes [`write_environment`] writes for `variables`.
fn build_environment_bytes(variables: &[(&str, &str)]) -> Vec<u8> {
    let mut output_bytes = Vec::new();
    write_environment(
        &mut output_bytes,
        variables.iter().map(|(variable_name, variable_value)| {
            (
                OsString::from(variable_name),
                OsString::from(variable_value),
            )
        }),
    )
    .expect("write to a vector");
    output_bytes
}

/// `variables` as the parser gives them.
fn build_variables(variables: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    variables
        .iter()
        .map(|(variable_name, variable_value)| {
            (
                OsString::from(variable_name),
                OsString::from(variable_value),
            )
        })
        .collect()
}

#[test]
fn an_environment_is_read_between_the_markers_and_no_other_text() {
    let variables = [("LANG", "C"), ("LINES", "one\ntwo"), ("EQUATION", "a=b")];
    let mut output_bytes = b"welcome to this machine".to_vec();
    output_bytes.extend(build_environment_bytes(&variables));
    output_bytes.extend_from_slice(b"bye\0AFTER=1\0");

    assert_eq!(
        parse_environment_output(&output_bytes),
        Some(build_variables(&variables))
    );
}

#[test]
fn an_environment_with_no_end_marker_is_not_read() {
    let output_bytes = build_environment_bytes(&[("LANG", "C")]);

    assert_eq!(
        parse_environment_output(&output_bytes[..output_bytes.len() - 1]),
        None
    );
    assert_eq!(parse_environment_output(b"\0LANG=C\0"), None);
    assert_eq!(parse_environment_output(b""), None);
}

#[test]
fn an_entry_with_no_name_or_no_separator_is_left_out() {
    let output_bytes = b"\0koshi-environment-start\0=nameless\0bare\0A=\0koshi-environment-end\0";

    assert_eq!(
        parse_environment_output(output_bytes),
        Some(build_variables(&[("A", "")]))
    );
}

/// A home folder whose `.profile` holds `profile_text`, and whose
/// `print-environment` file writes `MARKER` and `SHELL` between the markers.
/// `/bin/sh` reads that file when it is run as `/bin/sh print-environment`.
fn build_home_directory(profile_text: &str) -> tempfile::TempDir {
    let home_directory = tempfile::tempdir().expect("a home folder");
    std::fs::write(home_directory.path().join(".profile"), profile_text).expect("write .profile");
    std::fs::write(
        home_directory.path().join(PRINT_ENVIRONMENT_SUBCOMMAND),
        "printf '\\0koshi-environment-start\\0MARKER=%s\\0SHELL=%s\\0INHERITED=%s\\0koshi-environment-end\\0' \"$MARKER\" \"$SHELL\" \"$INHERITED\"\n",
    )
    .expect("write the print program");
    home_directory
}

/// The environment `login_shell` gives in `home_directory`, started from one
/// inherited variable the login does not keep.
fn read_test_environment(
    login_shell: &str,
    home_directory: &Path,
    time_limit: Duration,
) -> Option<Vec<(OsString, OsString)>> {
    read_login_environment(
        &LoginAccount {
            login_shell: PathBuf::from(login_shell),
            user_name: OsString::from("user"),
        },
        home_directory,
        Path::new("/bin/sh"),
        build_variables(&[("INHERITED", "router")]),
        time_limit,
    )
}

#[test]
fn a_login_shell_gives_what_its_profile_exports_and_its_greeting_is_not_read() {
    let home_directory = build_home_directory("echo greeting\nexport MARKER=from-profile\n");

    assert_eq!(
        read_test_environment("/bin/sh", home_directory.path(), Duration::from_secs(30)),
        Some(build_variables(&[
            ("MARKER", "from-profile"),
            ("SHELL", "/bin/sh"),
            ("INHERITED", ""),
        ]))
    );
}

#[test]
fn bash_as_the_login_shell_gives_what_its_profile_exports() {
    let home_directory = build_home_directory("export MARKER=from-profile\n");

    assert_eq!(
        read_test_environment("/bin/bash", home_directory.path(), Duration::from_secs(30)),
        Some(build_variables(&[
            ("MARKER", "from-profile"),
            ("SHELL", "/bin/bash"),
            ("INHERITED", ""),
        ]))
    );
}

#[cfg(target_os = "macos")]
#[test]
fn zsh_and_tcsh_as_the_login_shell_give_what_their_login_files_export() {
    let home_directory = build_home_directory("");
    std::fs::write(
        home_directory.path().join(".zprofile"),
        "export MARKER=from-zprofile\n",
    )
    .expect("write .zprofile");
    std::fs::write(
        home_directory.path().join(".login"),
        "setenv MARKER from-login\n",
    )
    .expect("write .login");

    for (login_shell, marker) in [("/bin/zsh", "from-zprofile"), ("/bin/tcsh", "from-login")] {
        assert_eq!(
            read_test_environment(login_shell, home_directory.path(), Duration::from_secs(30)),
            Some(build_variables(&[
                ("MARKER", marker),
                ("SHELL", login_shell),
                ("INHERITED", ""),
            ])),
            "{login_shell}"
        );
    }
}

#[test]
fn a_login_shell_that_ends_without_the_environment_gives_none() {
    let home_directory = build_home_directory("exit 1\n");

    assert_eq!(
        read_test_environment("/bin/sh", home_directory.path(), Duration::from_secs(30)),
        None
    );
}

#[test]
fn a_login_shell_that_does_not_exist_gives_none() {
    let home_directory = build_home_directory("");

    assert_eq!(
        read_test_environment(
            "/nonexistent/shell",
            home_directory.path(),
            Duration::from_secs(30)
        ),
        None
    );
}

#[test]
fn a_login_shell_that_prints_without_end_gives_none() {
    let home_directory = build_home_directory("while :; do echo 0123456789abcdef; done\n");

    assert_eq!(
        read_test_environment("/bin/sh", home_directory.path(), Duration::from_secs(30)),
        None
    );
}

#[test]
fn a_login_shell_past_the_time_limit_is_ended_with_every_process_it_started() {
    let home_directory = build_home_directory("sleep 30 &\necho $! > child.pid\nwait\n");
    let read_started_at = std::time::Instant::now();

    assert_eq!(
        read_test_environment("/bin/sh", home_directory.path(), Duration::from_secs(2)),
        None
    );
    assert!(
        read_started_at.elapsed() < Duration::from_secs(20),
        "the read waited for the shell to end on its own"
    );

    let child_process_id: libc::pid_t =
        std::fs::read_to_string(home_directory.path().join("child.pid"))
            .expect("the profile wrote the child's process id")
            .trim()
            .parse()
            .expect("a process id");
    // The system collects the killed child after the group kill returns.
    let gone_deadline = std::time::Instant::now() + Duration::from_secs(10);
    // SAFETY: signal `0` checks that the process exists and sends nothing.
    while unsafe { libc::kill(child_process_id, 0) } == 0 {
        assert!(
            std::time::Instant::now() < gone_deadline,
            "the child of the login shell is still running"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
