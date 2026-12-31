//! `xtask` runs repository checks through `cargo xtask <command>` and is not
//! published.
//!
//! The commands are:
//!
//! - `dep-guard` checks direct dependency edges.
//! - `release-tag <tag>` checks that the tag names the version this commit
//!   builds and installs. With no tag, it writes the usage text to stderr and
//!   exits with failure.
//!
//! Further arguments are ignored. An unknown command such as `foo` writes
//! ``xtask: unknown command `foo` `` and the usage text to stderr, then exits
//! with failure. With no command, it writes only the usage text to stderr and
//! exits with failure. Invalid Unicode in an argument is replaced with
//! `U+FFFD`: in the first one it makes an unknown command.

use std::process::ExitCode;

mod dep_guard;
mod release_tag;

fn main() -> ExitCode {
    let mut arguments = std::env::args_os()
        .skip(1)
        .map(|argument| argument.to_string_lossy().into_owned());
    match (arguments.next().as_deref(), arguments.next()) {
        (Some("dep-guard"), _) => dep_guard::run_dependency_guard(),
        (Some("release-tag"), Some(release_tag)) => {
            release_tag::run_release_tag_check(&release_tag)
        }
        (Some("release-tag"), None) | (None, _) => {
            print_usage();
            ExitCode::FAILURE
        }
        (Some(unknown_command), _) => {
            eprintln!("xtask: unknown command `{unknown_command}`");
            print_usage();
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    eprintln!("usage: cargo xtask <command>");
    eprintln!("commands:");
    eprintln!("  dep-guard           assert architecture dependency-direction rules");
    eprintln!("  release-tag <tag>   check a release tag against the versions of this commit");
}
