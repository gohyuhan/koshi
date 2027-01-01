//! Checks that a release tag names the version this commit builds and installs.

use std::path::Path;
use std::process::ExitCode;

#[cfg(test)]
mod tests;

/// The workspace version in `Cargo.toml`, such as `0.8.0`.
const WORKSPACE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The install scripts, by their path from the repository root.
const INSTALL_SCRIPT_PATHS: [&str; 2] = ["install.sh", "install.ps1"];

/// Checks `release_tag`, such as `v0.8.0`, against this commit
/// ([`list_release_tag_problems`]).
///
/// If every version agrees, prints `release-tag: ok (v0.8.0)` on stdout and
/// returns [`ExitCode::SUCCESS`]. Else prints one `release-tag: ...` line per
/// problem on stderr and returns [`ExitCode::FAILURE`]. An install script that
/// cannot be read is a problem.
pub fn run_release_tag_check(release_tag: &str) -> ExitCode {
    let repository_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut install_scripts: Vec<(&str, String)> = Vec::new();
    for script_path in INSTALL_SCRIPT_PATHS {
        match std::fs::read_to_string(repository_root.join(script_path)) {
            Ok(script_text) => install_scripts.push((script_path, script_text)),
            Err(read_error) => {
                eprintln!("release-tag: {script_path} cannot be read: {read_error}");
                return ExitCode::FAILURE;
            }
        }
    }

    let release_tag_problems =
        list_release_tag_problems(release_tag, WORKSPACE_VERSION, &install_scripts);
    if release_tag_problems.is_empty() {
        println!("release-tag: ok ({release_tag})");
        return ExitCode::SUCCESS;
    }
    for release_tag_problem in &release_tag_problems {
        eprintln!("release-tag: {release_tag_problem}");
    }
    ExitCode::FAILURE
}

/// One sentence per file whose version is not the one `release_tag` names:
///
/// - `Cargo.toml`: `workspace_version` with a `v` before it must equal the
///   tag, the pre-release part included. `v0.8.0-pr.1` needs `0.8.0-pr.1`.
/// - Each of `install_scripts`, a path with its text: its `release_version`
///   must equal the tag. A pre-release tag, one with a `-`, skips the scripts,
///   which install the last stable release.
fn list_release_tag_problems(
    release_tag: &str,
    workspace_version: &str,
    install_scripts: &[(&str, String)],
) -> Vec<String> {
    let mut release_tag_problems = Vec::new();
    if release_tag != format!("v{workspace_version}") {
        release_tag_problems.push(format!(
            "Cargo.toml says {workspace_version}, and the tag says {release_tag}"
        ));
    }
    if release_tag.contains('-') {
        return release_tag_problems;
    }
    for (script_path, script_text) in install_scripts {
        match find_script_release_version(script_text) {
            Some(script_version) if script_version == release_tag => {}
            Some(script_version) => release_tag_problems.push(format!(
                "{script_path} installs {script_version}, and the tag says {release_tag}"
            )),
            None => release_tag_problems.push(format!("{script_path} sets no release_version")),
        }
    }
    release_tag_problems
}

/// The quoted value of the first line of `script_text` that sets
/// `release_version`: `v0.7.0` for `release_version="v0.7.0"` and for
/// `$release_version = "v0.7.0"`. `None` when no line does.
fn find_script_release_version(script_text: &str) -> Option<&str> {
    script_text.lines().find_map(|line| {
        let line = line.trim_start();
        let assigned_text = line
            .strip_prefix('$')
            .unwrap_or(line)
            .strip_prefix("release_version")?
            .trim_start()
            .strip_prefix('=')?;
        let quoted_text = assigned_text.trim_start().strip_prefix('"')?;
        quoted_text.split_once('"').map(|(version, _)| version)
    })
}
