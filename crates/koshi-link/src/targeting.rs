//! Which running session a command goes to, and the refusals of a command that
//! names none, or more than one.
//!
//! The same rules pick the target of a command typed on this machine and of a
//! command another machine sent with `--remote`. They read a census of the
//! running sessions, and never ask a session themselves:
//!
//! - an explicit `--session` must match exactly one running session, by id or
//!   by name;
//! - otherwise an explicit `--pane`, `--tab` or `--client` picks the session
//!   that owns it;
//! - otherwise the count rule applies: exactly one running session is the
//!   default, several are refused with the flags that name one, and none is an
//!   error.
//!
//! A name that several sessions carry is refused with every id that matched.
//!
//! [`resolve_session_address`] and [`resolve_detach_target`] take the census as
//! a function, and call it only for a target that needs one: an id goes straight
//! to its session.

use std::path::Path;

use koshi_core::command::{Command, DetachArgs};
use koshi_core::command_target::{DetachTarget, SessionReference, SessionTarget, TabReference};
use koshi_core::discovery::SessionOverview;
use koshi_core::event::{format_member_not_in_session_help, RejectReason, SessionMemberId};
use koshi_core::ids::{ClientId, OwnedSessionId, SessionId, TabId};

use crate::discovery::{self, Discovered};
use crate::error::CliError;

/// Ask the sessions a `--session` flag can name to describe themselves: an id
/// asks that one session, `<user id>/<session id>` asks that one session in that
/// user's folder of the shared directory, and a name or an absent flag asks
/// every running session.
///
/// The census covers the sessions `runtime_directory` advertises and those
/// `shared_sessions_base_directory` advertises for the other local users; `None`
/// covers this user's alone. Nothing prints: the caller reports
/// [`gap_notes`](Discovered::gap_notes).
///
/// # Errors
/// What [`discovery::fetch_session_overview`] gives for a session named by id.
pub fn fetch_session_census(
    runtime_directory: &Path,
    shared_sessions_base_directory: Option<&Path>,
    session_reference: Option<&SessionReference>,
) -> Result<Discovered, CliError> {
    let (session_id, owner_user_id) = match session_reference {
        None | Some(SessionReference::SessionName(_)) => {
            return Ok(discovery::fetch_all_session_overviews(
                runtime_directory,
                shared_sessions_base_directory,
            ));
        }
        Some(SessionReference::SessionId(session_id)) => (*session_id, None),
        Some(SessionReference::OwnedSessionId(owned_session_id)) => (
            owned_session_id.session_id,
            Some(owned_session_id.owner_user_id),
        ),
    };
    let session_overview = discovery::fetch_session_overview(
        runtime_directory,
        shared_sessions_base_directory,
        session_id,
        owner_user_id,
        None,
    )?;
    Ok(Discovered::from_overview(session_overview, owner_user_id))
}

/// The part of `discovered_sessions`, which [`fetch_session_census`] gave for
/// `session_reference`, that the reference names: the one session it names, or
/// the census as it stands for `None`. The one session keeps the user id
/// [`Discovered::find_owner_user_id`] gives for it.
///
/// # Errors
/// What [`Discovered::build_missing_session_error`] gives for an id that no
/// session has, and what [`find_session_by_name`] gives for a name.
pub fn narrow_census_to_session(
    discovered_sessions: Discovered,
    session_reference: Option<&SessionReference>,
) -> Result<Discovered, CliError> {
    let Some(session_reference) = session_reference else {
        return Ok(discovered_sessions);
    };
    let session_overview = find_session_by_reference(&discovered_sessions, session_reference)?;
    Ok(Discovered::from_overview(
        session_overview.clone(),
        discovered_sessions.find_owner_user_id(session_overview.session.session_id),
    ))
}

/// The session a `kill-session`, `detach --all` or `server-version` argument
/// names, and the user id whose folder of the shared directory advertises it. An
/// id is taken as it stands with no user id, and `<user id>/<session id>` as it
/// stands. A name must match one session of the census that `fetch_sessions`
/// gives, and an absent argument is the only session of that census, each with
/// the user id [`Discovered::find_owner_user_id`] gives.
///
/// # Errors
/// What [`find_session_by_name`] gives for a name. For an absent argument,
/// [`CliError::NoSessions`] when no session runs, and a refusal that names
/// `command_form`, such as `koshi kill-session <name>`, when several run.
pub fn resolve_session_address(
    session_reference: Option<&SessionReference>,
    command_form: &str,
    fetch_sessions: impl FnOnce() -> Discovered,
) -> Result<(SessionId, Option<u32>), CliError> {
    let discovered_sessions;
    let session_overview = match session_reference {
        Some(SessionReference::SessionId(session_id)) => return Ok((*session_id, None)),
        Some(SessionReference::OwnedSessionId(owned_session_id)) => {
            return Ok((
                owned_session_id.session_id,
                Some(owned_session_id.owner_user_id),
            ));
        }
        Some(SessionReference::SessionName(session_name)) => {
            discovered_sessions = fetch_sessions();
            find_session_by_name(&discovered_sessions, session_name)?
        }
        None => {
            discovered_sessions = fetch_sessions();
            select_only_session(
                &discovered_sessions,
                &format!("Several sessions are running. Name one: {command_form}"),
                &format!("Cannot tell which session is meant. Name one: {command_form}"),
            )?
        }
    };
    let session_id = session_overview.session.session_id;
    Ok((
        session_id,
        discovered_sessions.find_owner_user_id(session_id),
    ))
}

/// The session `detach_target` sends its command to, the user id whose folder of
/// the shared directory advertises it, and that command.
///
/// A client is looked up in the census `fetch_sessions` gives. A session is
/// resolved by [`resolve_session_address`], and its command names no client: the
/// session detaches its only attached client, and refuses with the attached ids
/// when there are several. A bare UUID that no attached client carries is a
/// session id when an answering session has that id or every session answered.
///
/// # Errors
/// What [`resolve_session_address`] gives, and what
/// [`Discovered::build_missing_target_error`] builds for a client that no
/// answering session holds.
pub fn resolve_detach_target(
    detach_target: &DetachTarget,
    fetch_sessions: impl FnOnce() -> Discovered,
) -> Result<(SessionId, Option<u32>, Command), CliError> {
    let (client_id, bare_session_id) = match detach_target {
        DetachTarget::EveryClientOf(session_reference) => {
            let (session_id, owner_user_id) = resolve_session_address(
                Some(session_reference),
                "koshi detach --all <name>",
                fetch_sessions,
            )?;
            return Ok((session_id, owner_user_id, Command::DetachAll));
        }
        DetachTarget::SoleClientOf(session_reference) => {
            let (session_id, owner_user_id) = resolve_session_address(
                Some(session_reference),
                "koshi detach <name>",
                fetch_sessions,
            )?;
            let detach_command = Command::Detach(DetachArgs { client_id: None });
            return Ok((session_id, owner_user_id, detach_command));
        }
        DetachTarget::Client(client_id) => (*client_id, None),
        DetachTarget::BareUuid(target_uuid) => (
            ClientId::from_uuid(*target_uuid),
            Some(SessionId::from_uuid(*target_uuid)),
        ),
    };
    let discovered_sessions = fetch_sessions();
    let holding_session_id = find_session_of_client(&discovered_sessions, client_id)
        .map(|session_overview| session_overview.session.session_id);
    let (session_id, detached_client_id) =
        match (holding_session_id, bare_session_id) {
            (Some(session_id), _) => (session_id, Some(client_id)),
            (None, Some(session_id))
                if discovered_sessions.is_complete()
                    || discovered_sessions.sessions.iter().any(|session_overview| {
                        session_overview.session.session_id == session_id
                    }) =>
            {
                (session_id, None)
            }
            (None, _) => {
                return Err(discovered_sessions
                    .build_missing_target_error("client", &client_id.to_string()));
            }
        };
    Ok((
        session_id,
        discovered_sessions.find_owner_user_id(session_id),
        Command::Detach(DetachArgs {
            client_id: detached_client_id,
        }),
    ))
}

/// The session of `discovered_sessions` that the client `client_id` is attached
/// to.
fn find_session_of_client(
    discovered_sessions: &Discovered,
    client_id: ClientId,
) -> Option<&SessionOverview> {
    discovered_sessions
        .sessions
        .iter()
        .find(|session_overview| {
            session_overview
                .clients
                .iter()
                .any(|attached_client| attached_client.client_id == client_id)
        })
}

/// The session of `discovered_sessions` that `session_reference` names: the one
/// with its id, or the only one with its name.
///
/// # Errors
/// What [`Discovered::build_missing_session_error`] gives for an id no session
/// has, and what [`find_session_by_name`] gives for a name.
fn find_session_by_reference<'a>(
    discovered_sessions: &'a Discovered,
    session_reference: &SessionReference,
) -> Result<&'a SessionOverview, CliError> {
    match session_reference {
        SessionReference::SessionId(session_id)
        | SessionReference::OwnedSessionId(OwnedSessionId { session_id, .. }) => {
            discovered_sessions
                .sessions
                .iter()
                .find(|session_overview| session_overview.session.session_id == *session_id)
                .ok_or_else(|| {
                    discovered_sessions.build_missing_session_error(&session_reference.to_string())
                })
        }
        SessionReference::SessionName(session_name) => {
            find_session_by_name(discovered_sessions, session_name)
        }
    }
}

/// The one running session named `session_name`, over the discovered sessions.
///
/// # Errors
/// [`CliError::SessionNotFound`] when no session that answered carries the
/// session name; [`CliError::IpcUnavailable`] when exactly one carries it and a
/// running session did not answer, so "exactly one" cannot be told;
/// [`CliError::CommandRejected`] with [`RejectReason::TargetAmbiguous`],
/// naming every matching id, when several carry it.
pub fn find_session_by_name<'a>(
    discovered_sessions: &'a Discovered,
    session_name: &str,
) -> Result<&'a SessionOverview, CliError> {
    let matching_session_overviews: Vec<&SessionOverview> = discovered_sessions
        .sessions
        .iter()
        .filter(|session_overview| session_overview.session.session_name == session_name)
        .collect();
    match matching_session_overviews.as_slice() {
        [] => Err(discovered_sessions.build_missing_session_error(session_name)),
        [only_session_overview] if discovered_sessions.is_complete() => Ok(only_session_overview),
        [_] => Err(discovered_sessions
            .build_unanswered_error(&format!("cannot tell whether `{session_name}` is unique"))),
        multiple_session_overviews => {
            let matching_session_ids = multiple_session_overviews
                .iter()
                .map(|session_overview| session_overview.session.session_id.to_string())
                .collect::<Vec<String>>()
                .join(", ");
            Err(build_target_rejection(
                RejectReason::TargetAmbiguous,
                format!(
                    "Several sessions are named `{session_name}`: {matching_session_ids}. Use the session id."
                ),
            ))
        }
    }
}

/// The count rule over the discovered sessions: the sole running session, when
/// every running session answered.
///
/// # Errors
/// [`CliError::CommandRejected`] with [`RejectReason::TargetAmbiguous`]
/// carrying the ambiguous-session message when more than one session answered;
/// [`CliError::NoSessions`] when none is running;
/// [`CliError::IpcUnavailable`] carrying the incomplete-discovery message when a running session
/// did not answer, so "exactly one" cannot be told.
fn select_only_session<'a>(
    discovered_sessions: &'a Discovered,
    ambiguous_sessions_message: &str,
    incomplete_discovery_message: &str,
) -> Result<&'a SessionOverview, CliError> {
    let mut running_session_overviews = discovered_sessions.sessions.iter();
    match (
        running_session_overviews.next(),
        running_session_overviews.next(),
    ) {
        (Some(_), Some(_)) => Err(build_target_rejection(
            RejectReason::TargetAmbiguous,
            ambiguous_sessions_message.to_string(),
        )),
        (Some(only_session_overview), None) if discovered_sessions.is_complete() => {
            Ok(only_session_overview)
        }
        (None, _) if discovered_sessions.is_complete() => Err(CliError::NoSessions),
        _ => Err(discovered_sessions.build_unanswered_error(incomplete_discovery_message)),
    }
}

/// Pick the one running session an external command targets. Precedence:
/// the explicit `--session`, else the owner of an explicit `--pane`/`--tab`/
/// `--client`, else the count rule (one running session is the default).
/// Whatever picked it, every explicitly named pane and client must then
/// belong to the picked session — a mismatch refuses rather than retargets.
///
/// Every branch that would answer "nowhere", "there is only this one", or
/// "exactly one has this name" needs a complete census: with a running
/// session unasked ([`Discovered::is_complete`]), the command is refused.
///
/// A count rule refusal names the flags of
/// [`session_choice_flags`](SessionTarget::session_choice_flags): `koshi lock`
/// with two sessions running gives `Several sessions are running. Name one with
/// --client <client-id>`.
///
/// # Errors
/// [`CliError::CommandRejected`] with [`RejectReason::TargetNotFound`] or
/// [`RejectReason::TargetAmbiguous`]; [`CliError::SessionNotFound`] for a
/// `--session` that names no running session; [`CliError::NoSessions`] when
/// nothing is named and no session runs; [`CliError::IpcUnavailable`] when the
/// answer needs a session that did not answer.
pub fn select_target_session<'a>(
    session_target: &SessionTarget,
    discovered_sessions: &'a Discovered,
) -> Result<&'a SessionOverview, CliError> {
    let session_overviews = discovered_sessions.sessions.as_slice();
    let selected_session_overview = if let Some(session_reference) =
        &session_target.session_reference
    {
        find_session_by_reference(discovered_sessions, session_reference)?
    } else if let Some(pane_id) = session_target.pane_id {
        session_overviews
            .iter()
            .find(|session_overview| {
                session_overview
                    .panes
                    .iter()
                    .any(|pane_record| pane_record.pane_id == pane_id)
            })
            .ok_or_else(|| {
                discovered_sessions.build_missing_target_error("pane", &pane_id.to_string())
            })?
    } else if let Some(tab_reference) = &session_target.tab_reference {
        select_session_for_tab(tab_reference, discovered_sessions)?
    } else if let Some(client_id) = session_target.client_id {
        find_session_of_client(discovered_sessions, client_id).ok_or_else(|| {
            discovered_sessions.build_missing_target_error("client", &client_id.to_string())
        })?
    } else {
        let session_choice_text = session_target.session_choice_flags.join(" or ");
        select_only_session(
            discovered_sessions,
            &format!("Several sessions are running. Name one with {session_choice_text}"),
            &format!("Cannot tell which session to target. Name one with {session_choice_text}"),
        )?
    };

    // An explicit pane or client must live in the picked session, whichever
    // rule picked it.
    if let Some(pane_id) = session_target.pane_id {
        if !selected_session_overview
            .panes
            .iter()
            .any(|pane_record| pane_record.pane_id == pane_id)
        {
            return Err(build_target_rejection(
                RejectReason::TargetNotFound,
                format_member_not_in_session_help(
                    SessionMemberId::Pane(pane_id),
                    &selected_session_overview.session.session_name,
                ),
            ));
        }
    }
    if let Some(client_id) = session_target.client_id {
        if !selected_session_overview
            .clients
            .iter()
            .any(|attached_client| attached_client.client_id == client_id)
        {
            return Err(build_target_rejection(
                RejectReason::TargetNotFound,
                format_member_not_in_session_help(
                    SessionMemberId::Client(client_id),
                    &selected_session_overview.session.session_name,
                ),
            ));
        }
    }
    Ok(selected_session_overview)
}

/// The session owning an explicitly named tab: by id, the one session whose
/// tab list holds it; by name, the name must match exactly one tab across
/// every running session — matches spanning several sessions demand the tab
/// id or `--session`, matches all in one session resolve to that session
/// (the duplicate-tab refusal is [`resolve_target_tab`]'s), and a sole match counts
/// only when every running session answered.
fn select_session_for_tab<'a>(
    tab_reference: &TabReference,
    discovered_sessions: &'a Discovered,
) -> Result<&'a SessionOverview, CliError> {
    match tab_reference {
        TabReference::TabId(tab_id) => discovered_sessions
            .sessions
            .iter()
            .find(|session_overview| {
                session_overview
                    .tabs
                    .iter()
                    .any(|tab_record| tab_record.tab_id == *tab_id)
            })
            .ok_or_else(|| {
                discovered_sessions.build_missing_target_error("tab", &tab_id.to_string())
            }),
        TabReference::TabName(tab_name) => {
            let matching_tab_locations: Vec<(&SessionOverview, TabId)> = discovered_sessions
                .sessions
                .iter()
                .flat_map(|session_overview| {
                    session_overview
                        .tabs
                        .iter()
                        .filter(|tab_record| tab_record.tab_name == *tab_name)
                        .map(move |tab_record| (session_overview, tab_record.tab_id))
                })
                .collect();
            match matching_tab_locations.as_slice() {
                [(only_session_overview, _)] if discovered_sessions.is_complete() => {
                    Ok(*only_session_overview)
                }
                [_] => Err(discovered_sessions.build_unanswered_error(&format!(
                    "cannot tell whether tab `{tab_name}` is unique"
                ))),
                [] => Err(discovered_sessions
                    .build_missing_target_error("tab named", &format!("`{tab_name}`"))),
                multiple_tab_locations => {
                    let has_one_session_owner =
                        multiple_tab_locations.windows(2).all(|tab_location_pair| {
                            tab_location_pair[0].0.session.session_id
                                == tab_location_pair[1].0.session.session_id
                        });
                    if has_one_session_owner {
                        // One session owns every match, so the session answer
                        // is that session; the duplicate-tab refusal, with the
                        // ids, is resolve_target_tab's.
                        return Ok(multiple_tab_locations[0].0);
                    }
                    let tab_locations = multiple_tab_locations
                        .iter()
                        .map(|(session_overview, tab_id)| {
                            format!(
                                "{tab_id} in session `{}`",
                                session_overview.session.session_name
                            )
                        })
                        .collect::<Vec<String>>()
                        .join(", ");
                    Err(build_target_rejection(
                        RejectReason::TargetAmbiguous,
                        format!(
                            "Several tabs are named `{tab_name}`: {tab_locations}. Use the tab id or --session."
                        ),
                    ))
                }
            }
        }
    }
}

/// Resolve a `--tab` flag within the target session: an id must be one of
/// the session's tabs, and a name must match exactly one of them.
fn resolve_target_tab(
    session_overview: &SessionOverview,
    tab_reference: &TabReference,
) -> Result<TabId, CliError> {
    match tab_reference {
        TabReference::TabId(tab_id) => {
            if session_overview
                .tabs
                .iter()
                .any(|tab_record| tab_record.tab_id == *tab_id)
            {
                Ok(*tab_id)
            } else {
                Err(build_target_rejection(
                    RejectReason::TargetNotFound,
                    format_member_not_in_session_help(
                        SessionMemberId::Tab(*tab_id),
                        &session_overview.session.session_name,
                    ),
                ))
            }
        }
        TabReference::TabName(tab_name) => {
            let matching_tab_ids: Vec<TabId> = session_overview
                .tabs
                .iter()
                .filter(|tab_record| tab_record.tab_name == *tab_name)
                .map(|tab_record| tab_record.tab_id)
                .collect();
            match matching_tab_ids.as_slice() {
                [only_tab_id] => Ok(*only_tab_id),
                [] => Err(build_target_rejection(
                    RejectReason::TargetNotFound,
                    format!(
                        "no tab named `{tab_name}` in session `{}`",
                        session_overview.session.session_name
                    ),
                )),
                multiple_tab_ids => {
                    let matching_tab_ids_text = multiple_tab_ids
                        .iter()
                        .map(|tab_id| tab_id.to_string())
                        .collect::<Vec<String>>()
                        .join(", ");
                    Err(build_target_rejection(
                        RejectReason::TargetAmbiguous,
                        format!(
                            "Several tabs are named `{tab_name}` in session `{}`: {matching_tab_ids_text}. Use the tab id.",
                            session_overview.session.session_name
                        ),
                    ))
                }
            }
        }
    }
}

/// The tab a `--tab` flag names, over the sessions in scope: an id passes
/// straight through with no lookup, and a name must match exactly one tab of
/// exactly one session.
pub fn resolve_tab_reference(
    discovered_sessions: &Discovered,
    tab_reference: &TabReference,
) -> Result<TabId, CliError> {
    match tab_reference {
        TabReference::TabId(tab_id) => Ok(*tab_id),
        TabReference::TabName(_) => resolve_target_tab(
            select_session_for_tab(tab_reference, discovered_sessions)?,
            tab_reference,
        ),
    }
}

/// A routing refusal, carrying `reason` and `help` as
/// [`CliError::CommandRejected`].
fn build_target_rejection(reason: RejectReason, help: String) -> CliError {
    CliError::CommandRejected {
        reason,
        help: Some(help),
    }
}

#[cfg(test)]
mod tests;
