//! Renderers for what `koshi join` prints when it joins a machine with an invite.

use koshi_link::remote_client::format_join_arguments;

/// What happens after a join.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinNextStep<'argument> {
    /// The command opens the sessions of the server itself.
    Opening,
    /// The command starts a session on the server itself.
    Starting,
    /// The person opens them with `koshi join`.
    Attach {
        /// The session the person named, or `None` when they named none.
        session_argument: Option<&'argument str>,
    },
}

/// The line a join prints, before it connects, for the saved server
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

/// The lines a join prints once the server named `server_label` let this
/// machine in: what is saved and what is next. `held_server_name` is the name the
/// code asked for, when another saved server holds it, and it puts one line in
/// front.
///
/// Example: `desk` with no held name and [`JoinNextStep::Opening`] gives `Saved desk.
/// Opening its sessions.`. `desk-2` with the held name `desk` puts `Another saved
/// server is named desk, so this one is desk-2.` in front. `desk` with
/// [`JoinNextStep::Attach`] and the session `web` gives `Saved desk. Run \`koshi
/// join --remote desk web\` to open that session.`.
#[must_use]
pub fn render_joined_server(
    server_label: &str,
    held_server_name: Option<&str>,
    join_next_step: JoinNextStep<'_>,
) -> String {
    let held_name_line = match held_server_name {
        Some(held_server_name) => format!(
            "Another saved server is named {held_server_name}, so this one is {server_label}.\n"
        ),
        None => String::new(),
    };
    let next_step = match join_next_step {
        JoinNextStep::Opening => "Opening its sessions.".to_string(),
        JoinNextStep::Starting => "Starting a session on it.".to_string(),
        JoinNextStep::Attach {
            session_argument: Some(session_argument),
        } => format!(
            "Run `koshi join --remote {}` to open that session.",
            format_join_arguments(server_label, Some(session_argument))
        ),
        JoinNextStep::Attach {
            session_argument: None,
        } => {
            let server_argument = format_join_arguments(server_label, None);
            format!(
                "Run `koshi join --remote {server_argument}` to open its sessions, or `koshi \
                 --headless --remote {server_argument}` to start one."
            )
        }
    };
    format!("{held_name_line}Saved {server_label}. {next_step}\n")
}

/// The error text for a server named `server_label` that did not answer a join:
/// `dial_failure`, then how to finish the join. The command it names holds
/// `session_argument` when the person named a session.
#[must_use]
pub fn render_unanswered_join(
    dial_failure: &str,
    server_label: &str,
    session_argument: Option<&str>,
) -> String {
    let join_arguments = format_join_arguments(server_label, session_argument);
    format!(
        "{dial_failure}\n  this machine keeps the code: `koshi join --remote {join_arguments}` \
         finishes the join once {server_label} answers. A code works for 10 minutes"
    )
}
