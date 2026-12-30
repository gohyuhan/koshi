//! Builds the environment changes for a spawned child: the inherited variables
//! it does not get, and the overlay on the others.
//!
//! The overlay sets the terminal identity, adds the zsh bootstrap variable, and
//! applies the caller's overrides over the inherited parent environment.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;

use koshi_core::process::{ShellKind, SpawnSpec};

/// The variables that tmux, GNU screen and Zellij set for a program in one of
/// their panes, to say that it runs there.
const OUTER_MULTIPLEXER_VARIABLE_NAMES: [&str; 6] = [
    "TMUX",
    "TMUX_PANE",
    "STY",
    "ZELLIJ",
    "ZELLIJ_PANE_ID",
    "ZELLIJ_SESSION_NAME",
];

/// The names of the inherited variables that a spawned child does not get: the
/// removals of `spawn_spec`, and each variable of
/// [`OUTER_MULTIPLEXER_VARIABLE_NAMES`]. When `inherited_terminal_program`, the
/// inherited `TERM_PROGRAM`, is `tmux`, also `TERM_PROGRAM` and
/// `TERM_PROGRAM_VERSION`.
///
/// The caller removes them from the inherited environment, then applies
/// [`build_environment_overlay`]: a variable that `spawn_spec` sets itself stays.
///
/// Example: koshi started in tmux gives a pane no `TMUX`, and koshi started in
/// Ghostty gives it `TERM_PROGRAM=ghostty`.
pub fn list_removed_variable_names(
    spawn_spec: &SpawnSpec,
    inherited_terminal_program: Option<&OsStr>,
) -> BTreeSet<String> {
    let mut removed_variable_names = spawn_spec.environment_variable_removals.clone();
    removed_variable_names.extend(OUTER_MULTIPLEXER_VARIABLE_NAMES.map(str::to_string));
    if inherited_terminal_program == Some(OsStr::new("tmux")) {
        removed_variable_names.extend(["TERM_PROGRAM", "TERM_PROGRAM_VERSION"].map(str::to_string));
    }
    removed_variable_names
}

/// Build the environment overlay for a spawned child.
///
/// The overlay sets `TERM=xterm-256color` and `COLORTERM=truecolor`. A zsh
/// spec also gets an empty `PROMPT_EOL_MARK`; other shell kinds do not. Entries
/// in the spawn specification's environment variables are applied last and
/// replace defaults with the same key.
///
/// The returned map contains only overlay entries. The caller applies it over
/// the inherited parent environment; on Windows, names match
/// case-insensitively.
pub fn build_environment_overlay(spawn_spec: &SpawnSpec) -> BTreeMap<String, String> {
    let mut environment_overlay = BTreeMap::new();

    // Set the terminal identity for every shell.
    environment_overlay.insert("TERM".to_string(), "xterm-256color".to_string());
    environment_overlay.insert("COLORTERM".to_string(), "truecolor".to_string());

    // zsh gets an empty `PROMPT_EOL_MARK`, which removes the inverse `%` that
    // its `PROMPT_CR`/`PROMPT_SP` options print after output with no newline.
    // Other shell kinds get no bootstrap key.
    match spawn_spec.shell_kind {
        ShellKind::Zsh => {
            environment_overlay.insert("PROMPT_EOL_MARK".to_string(), String::new());
        }
        ShellKind::Bash
        | ShellKind::Fish
        | ShellKind::PowerShell
        | ShellKind::Nu
        | ShellKind::Other(_) => {}
    }

    // Apply explicit entries last so they replace matching defaults.
    environment_overlay.extend(spawn_spec.environment_variables.clone());
    environment_overlay
}

#[cfg(test)]
mod tests;
