//! Tests exact failure output for a wrong release tag, and for missing and
//! unknown commands, including a non-UTF-8 command argument on Unix.

fn run_xtask(command_arguments: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(command_arguments)
        .output()
        .expect("the xtask binary runs")
}

#[test]
fn a_tag_of_another_version_fails_and_names_the_version_of_cargo_toml() {
    let out = run_xtask(&["release-tag", "v0.0.0-pr.1"]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(out.stdout, b"");
    assert_eq!(
        String::from_utf8(out.stderr).expect("the problem is UTF-8"),
        format!(
            "release-tag: Cargo.toml says {}, and the tag says v0.0.0-pr.1\n",
            env!("CARGO_PKG_VERSION")
        )
    );
}

#[test]
fn no_command_and_no_tag_print_usage_and_exit_with_failure() {
    assert_eq!(run_xtask(&["release-tag"]), run_xtask(&[]));
    let out = run_xtask(&[]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(out.stdout, b"");
    assert_eq!(
        String::from_utf8(out.stderr).expect("usage is UTF-8"),
        "usage: cargo xtask <command>\n\
         commands:\n\
         \x20 dep-guard           assert architecture dependency-direction rules\n\
         \x20 release-tag <tag>   check a release tag against the versions of this commit\n"
    );
}

#[test]
fn unknown_command_prints_diagnostic_and_usage_and_exits_with_failure() {
    let out = run_xtask(&["unknown"]);

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(out.stdout, b"");
    assert_eq!(
        String::from_utf8(out.stderr).expect("diagnostic is UTF-8"),
        "xtask: unknown command `unknown`\n\
         usage: cargo xtask <command>\n\
         commands:\n\
         \x20 dep-guard           assert architecture dependency-direction rules\n\
         \x20 release-tag <tag>   check a release tag against the versions of this commit\n"
    );
}

#[cfg(unix)]
#[test]
fn a_non_utf8_argument_is_reported_as_an_unknown_command() {
    use std::os::unix::ffi::OsStrExt;

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg(std::ffi::OsStr::from_bytes(b"\xff"))
        .output()
        .expect("the xtask binary runs");

    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "xtask: unknown command `\u{fffd}`\n\
         usage: cargo xtask <command>\n\
         commands:\n\
         \x20 dep-guard           assert architecture dependency-direction rules\n\
         \x20 release-tag <tag>   check a release tag against the versions of this commit\n"
    );
}
