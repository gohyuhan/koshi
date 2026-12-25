//! Renderers for the `koshi join --invite` answers.

/// What happens after a join.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinNextStep {
    /// The command opens the sessions of the server itself.
    Opening,
    /// The person opens them with `koshi join`.
    Attach,
}

/// The line `koshi join --invite` prints, before it connects, for the saved server
/// `merging_server_label` that is the same machine as `server_label`:
/// `desk-home is the same machine as desk. Once desk lets this machine in,
/// desk-home becomes part of desk and is no longer saved. Use desk in its place.`.
#[must_use]
pub fn render_merging_server(merging_server_label: &str, server_label: &str) -> String {
    format!(
        "{merging_server_label} is the same machine as {server_label}. Once {server_label} lets \
         this machine in, {merging_server_label} becomes part of {server_label} and is no longer \
         saved. Use {server_label} in its place.\n"
    )
}

/// The lines `koshi join --invite` prints once the server named `server_label` let this
/// machine in: what is saved and what is next. `held_server_name` is the name the
/// code asked for, when another saved server holds it, and it puts one line in
/// front.
///
/// Example: `desk` with no held name and [`JoinNextStep::Opening`] gives `Saved desk.
/// Opening its sessions.`. `desk-2` with the held name `desk` puts `Another saved
/// server is named desk, so this one is desk-2.` in front.
#[must_use]
pub fn render_joined_server(
    server_label: &str,
    held_server_name: Option<&str>,
    join_next_step: JoinNextStep,
) -> String {
    let held_name_line = match held_server_name {
        Some(held_server_name) => format!(
            "Another saved server is named {held_server_name}, so this one is {server_label}.\n"
        ),
        None => String::new(),
    };
    let next_step = match join_next_step {
        JoinNextStep::Opening => "Opening its sessions.".to_string(),
        JoinNextStep::Attach => {
            format!("Run `koshi join --remote {server_label}` to open its sessions.")
        }
    };
    format!("{held_name_line}Saved {server_label}. {next_step}\n")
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
