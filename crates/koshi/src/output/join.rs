//! Renderers for the `koshi join --invite` answers.

/// What happens after a join.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinNextStep {
    /// The command opens the sessions of the server itself.
    Opening,
    /// The person opens them with `koshi join`.
    Attach,
}

/// What a join changed about the names of the saved servers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinNameChanges {
    /// The name the code asked for, when another saved server holds it.
    pub held_server_name: Option<String>,
    /// The names of the records of the same machine that the joined server took
    /// in.
    pub merged_server_names: Vec<String>,
}

/// The lines `koshi join --invite` prints once the server named `server_label` let this
/// machine in: one line for each of `name_changes`, then what is saved and what
/// is next.
///
/// Example: `desk` with no change and [`JoinNextStep::Opening`] gives `Saved desk.
/// Opening its sessions.`. `desk-2` with the held name `desk` puts `Another saved
/// server is named desk, so this one is desk-2.` in front. `desk` with the merged
/// name `desk-home` puts `desk-home is the same machine, so it is now part of
/// desk.` in front.
#[must_use]
pub fn render_joined_server(
    server_label: &str,
    name_changes: &JoinNameChanges,
    join_next_step: JoinNextStep,
) -> String {
    let mut name_lines = String::new();
    if let Some(held_server_name) = &name_changes.held_server_name {
        name_lines.push_str(&format!(
            "Another saved server is named {held_server_name}, so this one is {server_label}.\n"
        ));
    }
    for merged_server_name in &name_changes.merged_server_names {
        name_lines.push_str(&format!(
            "{merged_server_name} is the same machine, so it is now part of {server_label}.\n"
        ));
    }
    let next_step = match join_next_step {
        JoinNextStep::Opening => "Opening its sessions.".to_string(),
        JoinNextStep::Attach => {
            format!("Run `koshi join --remote {server_label}` to open its sessions.")
        }
    };
    format!("{name_lines}Saved {server_label}. {next_step}\n")
}

/// The line `koshi join --invite` prints for a server that runs no session this machine
/// reaches: `desk has no session; run \`koshi\` on desk, then \`koshi join
/// --remote desk\` here`.
#[must_use]
pub fn render_server_without_session(server_label: &str) -> String {
    format!(
        "{server_label} has no session; run `koshi` on {server_label}, then `koshi join \
         --remote {server_label}` here\n"
    )
}

/// The error text for a server named `server_label` that did not answer a join:
/// `dial_failure`, then how to finish the join.
#[must_use]
pub fn render_unanswered_join(dial_failure: &str, server_label: &str) -> String {
    format!(
        "{dial_failure}\n  this machine keeps the code: `koshi join --remote {server_label}` \
         finishes the join once {server_label} answers. A code works for 10 minutes"
    )
}
