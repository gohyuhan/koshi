//! Which koshi build each koshi server runs: the router, and each session.
//!
//! The answers differ while an update is rolling out: the router and each
//! session replace their own process image, one after the other.

use std::path::Path;
use std::time::Instant;

use koshi_core::discovery::{ServerBuild, ServerKind, ServerVersionReport, ServerVersionRow};
use koshi_core::ids::SessionId;

use crate::error::CliError;
use crate::{discovery, ipc_client, router_client};

/// Add to `version_report` the row of what a version probe answered: `Ok(None)`
/// is nothing running, an empty string is a server too old to name its build,
/// and an error is a server that could not be asked. A server that could not be
/// asked also adds the note `<server> did not answer: <reason>`, where
/// `<server>` is `the router` or `session session-<uuid>`.
fn record_version_answer(
    version_report: &mut ServerVersionReport,
    server_kind: ServerKind,
    session_id: Option<SessionId>,
    version_answer: Result<Option<String>, CliError>,
) {
    let build = match version_answer {
        Ok(None) => ServerBuild::NotRunning,
        Ok(Some(server_version)) if server_version.is_empty() => ServerBuild::Unnamed,
        Ok(Some(version)) => ServerBuild::Running { version },
        Err(version_probe_error) => {
            let server_label = match session_id {
                Some(session_id) => format!("session {session_id}"),
                None => "the router".to_string(),
            };
            version_report.gap_notes.push(format!(
                "{server_label} did not answer: {version_probe_error}"
            ));
            ServerBuild::Unreachable {
                detail: version_probe_error.to_string(),
            }
        }
    };
    version_report.server_version_rows.push(ServerVersionRow {
        server_kind,
        session_id,
        build,
    });
}

/// The failure a version answer ends with when a server could not be asked, or
/// `None` when every one of them answered.
///
/// The caller prints the rows either way, then ends with this failure. Each
/// row that could not be asked counts,
/// and so does each of `unlisted_session_count` sessions that earned no row.
/// Each of `unread_path_count` paths adds its own clause.
///
/// Example: one row that could not be asked and `unread_path_count` 1 give
/// `1 koshi server did not answer; 1 path could not be read, so this answer is
/// incomplete`.
#[must_use]
pub fn build_unreachable_server_error(
    server_version_rows: &[ServerVersionRow],
    unlisted_session_count: usize,
    unread_path_count: usize,
) -> Option<CliError> {
    let unreachable_server_count = server_version_rows
        .iter()
        .filter(|server_version_row| {
            matches!(server_version_row.build, ServerBuild::Unreachable { .. })
        })
        .count()
        + unlisted_session_count;
    let mut unanswered_clauses = Vec::new();
    match unreachable_server_count {
        0 => {}
        1 => unanswered_clauses.push("1 koshi server did not answer".to_string()),
        unreachable_server_count => unanswered_clauses.push(format!(
            "{unreachable_server_count} koshi servers did not answer"
        )),
    }
    if unread_path_count > 0 {
        unanswered_clauses.push(discovery::format_unread_path_count(unread_path_count));
    }
    if unanswered_clauses.is_empty() {
        return None;
    }
    Some(CliError::IpcUnavailable {
        detail: format!(
            "{}, so this answer is incomplete",
            unanswered_clauses.join("; ")
        ),
    })
}

/// Every koshi server this user can reach and the build it named: the router
/// first, then one row per session, in session id order. The router has
/// [`SERVER_ANSWER_TIMEOUT_DURATION`](ipc_client::SERVER_ANSWER_TIMEOUT_DURATION)
/// to answer.
///
/// The sessions are the same set `list-sessions` asks — this user's own, as
/// [`list_own_sessions`](ipc_client::list_own_sessions) gives them, and while
/// `allow-other-users` is on, the ones other local users started, as
/// `list_foreign_sessions` lists them. Up to
/// [`MAX_SESSIONS_ASKED_AT_ONCE`](ipc_client::MAX_SESSIONS_ASKED_AT_ONCE)
/// sessions are asked at the same time through
/// [`ask_sessions_at_once`](ipc_client::ask_sessions_at_once), and every
/// exchange ends by one deadline,
/// [`SERVER_ANSWER_TIMEOUT_DURATION`](ipc_client::SERVER_ANSWER_TIMEOUT_DURATION)
/// after the router answered. A session restarting earns a row that could not
/// be asked, and so does each session id the shared directory advertises more
/// than once. The sessions the shared directory holds past its caps earn no
/// row: their count is in the report, and a note says so. Neither do the
/// sessions under a path a listing could not read: the count of those paths is
/// in the report, and a note names each one.
///
/// `session_address` narrows the answer to that one session and leaves out the
/// router: the session id, and the user id whose folder of the shared directory
/// advertises it, as
/// [`resolve_session_address`](crate::targeting::resolve_session_address) gives
/// them.
///
/// A server that could not be asked earns a row saying so, and the other rows
/// still come back; [`build_unreachable_server_error`] turns those rows into the failure
/// the caller ends with.
///
/// `shared_sessions_base_directory` names where the sessions of other users are
/// listed from. `None` asks only this user's sessions. Nothing prints: the
/// caller reports [`gap_notes`](ServerVersionReport::gap_notes).
#[must_use]
pub fn list_server_version_rows(
    runtime_directory: &Path,
    shared_sessions_base_directory: Option<&Path>,
    session_address: Option<(SessionId, Option<u32>)>,
) -> ServerVersionReport {
    let mut version_report = ServerVersionReport {
        server_version_rows: Vec::new(),
        unlisted_session_count: 0,
        unread_path_count: 0,
        gap_notes: Vec::new(),
    };
    if let Some((session_id, owner_user_id)) = session_address {
        let version_answer = ipc_client::find_running_session_version(
            runtime_directory,
            shared_sessions_base_directory,
            session_id,
            owner_user_id,
            Some(Instant::now() + ipc_client::SERVER_ANSWER_TIMEOUT_DURATION),
        );
        record_version_answer(
            &mut version_report,
            ServerKind::Session,
            Some(session_id),
            version_answer,
        );
        return version_report;
    }

    let router_version_answer = router_client::find_running_router_version(
        runtime_directory,
        Some(Instant::now() + ipc_client::SERVER_ANSWER_TIMEOUT_DURATION),
    );
    record_version_answer(
        &mut version_report,
        ServerKind::Router,
        None,
        router_version_answer,
    );
    let answer_deadline = Instant::now() + ipc_client::SERVER_ANSWER_TIMEOUT_DURATION;
    let census_plan =
        discovery::plan_session_census(runtime_directory, shared_sessions_base_directory);
    version_report
        .gap_notes
        .extend(discovery::list_census_gap_notes(&census_plan));
    version_report.unlisted_session_count = census_plan.unlisted_session_count;
    version_report.unread_path_count = census_plan.unread_paths.len();
    for duplicated_session in &census_plan.duplicated_sessions {
        record_version_answer(
            &mut version_report,
            ServerKind::Session,
            Some(duplicated_session.session_id),
            Err(duplicated_session.build_refusal_error()),
        );
    }
    let session_asks = census_plan.session_asks;
    let version_answers = ipc_client::ask_sessions_at_once(
        &session_asks,
        Some(answer_deadline),
        |(session_id, foreign_session_advertisement)| match foreign_session_advertisement {
            None => ipc_client::find_running_session_version(
                runtime_directory,
                None,
                *session_id,
                None,
                Some(answer_deadline),
            ),
            Some(foreign_session_advertisement) => ipc_client::find_foreign_session_version(
                *session_id,
                &foreign_session_advertisement.socket_address,
                answer_deadline,
            ),
        },
    );
    for ((session_id, _), version_answer) in session_asks.iter().zip(version_answers) {
        record_version_answer(
            &mut version_report,
            ServerKind::Session,
            Some(*session_id),
            version_answer,
        );
    }
    version_report.server_version_rows[1..]
        .sort_by_key(|server_version_row| server_version_row.session_id);
    version_report
}

#[cfg(test)]
mod tests;
