//! The `koshi join` forms that reach another machine.
//!
//! `koshi join --remote desk` opens the sessions of a saved server. When `desk` is
//! a device of the tailnet that is not saved, or that lets this machine in no
//! more, the command collects the invite that waits there for this machine, and
//! then joins with it as with a typed code.
//!
//! `koshi --remote desk` and a yes to the question of a join start a session on
//! `desk` (`run_start_with_remote`).
//!
//! `koshi join --invite` takes the code that `koshi invite` printed on
//! another machine, saves that machine as a server, and opens its sessions.
//!
//! The code is typed at a prompt that does not show it, or read from standard
//! input when that is not a terminal. The server is saved before anything is
//! sent to it ([`save_pending_join`]). When the link drops before the answer, the
//! next `koshi join --invite` with the same code and the next connection to the saved
//! server finish the join.
//!
//! [`save_pending_join`]: koshi_ipc::remote_servers::ServerStore::save_pending_join

use std::io::{self, IsTerminal};
use std::time::SystemTime;

use koshi_client::attach::{self, RemoteJoinEnd};
use koshi_core::ids::{parse_owned_session_id, parse_prefixed_uuid};
use koshi_core::text::sanitize_reported_text;
use koshi_ipc::invite_code::{InviteCode, INVITE_CODE_PREFIX};
use koshi_ipc::remote_servers::{SavedServer, ServerStore};
use koshi_ipc::remote_state::CertificateFile;
use koshi_ipc::tls::compute_certificate_fingerprint;
use koshi_link::config::LoadedAppConfig;
use koshi_link::error::CliError;
use koshi_link::progress_line::ProgressLine;
use koshi_link::rejoin_claim::RejoinClaim;
use koshi_link::remote_client::dial_stage::{format_dial_stage_text, DialStage};
use koshi_link::remote_client::{
    collect_tailscale_invite, complete_pending_join, find_saved_server, find_tailscale_server,
    find_tailscale_server_of_saved, format_join_arguments, format_saved_server_label,
    is_server_address, prompt_invite_code, read_piped_invite_code, start_remote_session,
    update_saved_server_store, DialError, PendingJoinError, RemoteLink, RemoteSessionStart,
    TailscaleServerMatch,
};

use crate::output::{self, JoinNextStep};
use crate::prompt::read_default_yes_answer;

#[cfg(test)]
mod tests;

/// Refuse `session_argument`, the word after `koshi join`, when it is an invite
/// code, and every word that stands beside `--invite`.
///
/// # Errors
/// [`CliError::InvalidArgs`], which does not repeat the word.
pub fn refuse_code_on_command_line(
    session_argument: &str,
    should_use_invite: bool,
) -> Result<(), CliError> {
    if !should_use_invite
        && !session_argument
            .trim_start()
            .starts_with(INVITE_CODE_PREFIX)
    {
        return Ok(());
    }
    Err(CliError::InvalidArgs {
        detail: "a code is not given on the command line, where the other accounts of this \
                 machine can read it; run `koshi join --invite` alone and paste the code when it \
                 asks"
            .to_string(),
    })
}

/// The session that a `koshi attach` of koshi 0.6 or 0.7 names, or `None` for one
/// that shows the sessions of a server. `server_reference` is the value of
/// `--remote`.
///
/// A terminal of those releases runs `attach session-<uuid>` to come back after
/// its session restarted into this build. When it ends instead, it prints one of
/// these commands for the person to run:
///
/// - `koshi attach session-<uuid>`
/// - `koshi attach 1001/session-<uuid>`
/// - `koshi attach --remote desk`
/// - `koshi attach --remote desk session-<uuid>`
///
/// # Errors
/// [`CliError::InvalidArgs`] for every other use of `koshi attach`, which names
/// `koshi join`.
pub fn parse_previous_attach_arguments(
    previous_arguments: &[String],
    server_reference: Option<&str>,
) -> Result<Option<String>, CliError> {
    match previous_arguments {
        [] if server_reference.is_some() => return Ok(None),
        [session_text] => {
            let is_session_id = session_text.starts_with("session-")
                && parse_prefixed_uuid(session_text, "session").is_ok();
            let is_owned_session_id = server_reference.is_none()
                && matches!(parse_owned_session_id(session_text), Ok(Some(_)));
            if is_session_id || is_owned_session_id {
                return Ok(Some(session_text.clone()));
            }
        }
        _ => {}
    }
    Err(CliError::InvalidArgs {
        detail: "`koshi attach` is now `koshi join`; it takes the same session and the same \
                 `--remote`"
            .to_string(),
    })
}

/// Join a session on the machine that `server_reference` names in this terminal.
/// `session_argument` names the session, and `None` picks one.
///
/// 1. A saved server that answers to `server_reference` is the one to connect to,
///    and Tailscale is not asked.
/// 2. With no such server, the device of the tailnet that the word names is looked
///    up ([`find_tailscale_server`]). A saved server at its address is the one to
///    connect to. A device that is not saved gives its invite.
/// 3. When the server lets this machine in no more, and an address of it leads to a
///    device of the tailnet, that device is asked for a new invite.
///
/// With `KOSHI_REJOIN_CLIENT_ID` and `KOSHI_REJOIN_TOKEN` set and a
/// `session_argument`, the terminal comes back to its session
/// ([`attach::return_to_remote_session`]), and none of these steps runs.
///
/// A join that names no session and meets a server that runs none asks `desk
/// runs no session. Start one? [Y/n]`, and a pick of the new-session row of the
/// list starts one too.
///
/// # Errors
/// [`CliError::AccessRefused`] for a server that lets this machine in no more and
/// gives no new invite, with the reason of each. What [`find_tailscale_server`],
/// [`collect_tailscale_invite`], [`attach::connect_for_listing`],
/// [`attach::attach_remote_session`] and [`attach::attach_joined_server`] give.
pub fn run_join_with_remote(
    server_reference: &str,
    session_argument: Option<&str>,
    loaded_app_config: LoadedAppConfig,
) -> Result<(), CliError> {
    let rejoin_claim_reading = match (RejoinClaim::from_env(), session_argument) {
        (Ok(Some(rejoin_claim)), Some(session_argument)) => {
            return attach::return_to_remote_session(
                server_reference,
                session_argument,
                loaded_app_config,
                rejoin_claim,
            )
        }
        (rejoin_claim_reading, _) => rejoin_claim_reading,
    };
    reach_joined_server(
        server_reference,
        ServerAction::Join { session_argument },
        loaded_app_config,
        rejoin_claim_reading,
    )
}

/// Start a session on the machine that `server_reference` names, found as
/// [`run_join_with_remote`] finds it, and open it in this terminal. With
/// `is_headless`, nothing is opened, and the session's id prints as `[SESSION
/// ID]: <id>` on standard output. The session opens the profile `profile_name`
/// of that machine.
///
/// # Errors
/// [`CliError::InvalidArgs`] with no terminal and no `is_headless`, and nothing
/// is sent. What [`run_join_with_remote`] gives for the server, and
/// [`start_remote_session`] for the start.
pub fn run_start_with_remote(
    server_reference: &str,
    profile_name: Option<&str>,
    is_headless: bool,
    loaded_app_config: LoadedAppConfig,
) -> Result<(), CliError> {
    if !is_headless {
        require_terminal_for_start(server_reference)?;
    }
    reach_joined_server(
        server_reference,
        ServerAction::Start {
            profile_name,
            is_headless,
        },
        loaded_app_config,
        Ok(None),
    )
}

/// What a command does on the server it reaches.
#[derive(Debug, Clone, Copy)]
enum ServerAction<'command> {
    /// Open the sessions of the server: the one `session_argument` names, or one
    /// the person picks.
    Join {
        session_argument: Option<&'command str>,
    },
    /// Start a session.
    Start {
        profile_name: Option<&'command str>,
        is_headless: bool,
    },
}

impl<'command> ServerAction<'command> {
    /// The session the person named.
    fn find_session_argument(self) -> Option<&'command str> {
        match self {
            ServerAction::Join { session_argument } => session_argument,
            ServerAction::Start { .. } => None,
        }
    }
}

/// An admitted server, ready for [`ServerAction`].
enum ReachedServer {
    /// A connection for a listing of the sessions.
    Listing(RemoteLink, SavedServer),
    /// A session the server started.
    Started(RemoteSessionStart),
}

/// Dial `saved_server` as `server_action` needs it.
fn dial_server(
    saved_server: &SavedServer,
    server_action: ServerAction<'_>,
) -> Result<ReachedServer, DialError> {
    match server_action {
        ServerAction::Join { .. } => {
            let (server_connection, saved_server) = attach::connect_for_listing(saved_server)?;
            Ok(ReachedServer::Listing(server_connection, saved_server))
        }
        ServerAction::Start { profile_name, .. } => {
            let mut progress_line = ProgressLine::from_stderr();
            start_remote_session(saved_server, profile_name, &mut progress_line)
                .map(ReachedServer::Started)
        }
    }
}

/// Find the server that `server_reference` names, as [`run_join_with_remote`]
/// states, and run `server_action` on it.
fn reach_joined_server(
    server_reference: &str,
    server_action: ServerAction<'_>,
    loaded_app_config: LoadedAppConfig,
    rejoin_claim_reading: Result<Option<RejoinClaim>, CliError>,
) -> Result<(), CliError> {
    let session_argument = server_action.find_session_argument();
    let saved_server = match find_saved_server(server_reference)? {
        Some(saved_server) => saved_server,
        None => match find_tailscale_server(server_reference, session_argument)? {
            TailscaleServerMatch::Saved(saved_server) => *saved_server,
            TailscaleServerMatch::NotSaved(tailscale_server) => {
                let (invite_code, reached_address) = collect_tailscale_invite(&tailscale_server)?;
                return join_and_run(
                    &invite_code,
                    Some(&reached_address),
                    server_action,
                    loaded_app_config,
                );
            }
        },
    };
    let access_refusal = match dial_server(&saved_server, server_action) {
        Ok(ReachedServer::Listing(server_connection, saved_server)) => {
            let join_end = attach::attach_remote_session(
                server_connection,
                saved_server.clone(),
                server_reference,
                session_argument,
                loaded_app_config,
                rejoin_claim_reading,
            )?;
            return finish_join(join_end, &saved_server, server_reference);
        }
        Ok(ReachedServer::Started(remote_session_start)) => {
            return open_started_session(remote_session_start, server_action, loaded_app_config)
        }
        Err(DialError::Refused(access_refusal @ CliError::AccessRefused { .. })) => access_refusal,
        Err(dial_error) => return Err(dial_error.into()),
    };
    let Some(tailscale_server) = find_tailscale_server_of_saved(&saved_server, session_argument)
    else {
        return Err(access_refusal);
    };
    let (invite_code, reached_address) =
        collect_tailscale_invite(&tailscale_server).map_err(|collect_error| {
            CliError::AccessRefused {
                detail: format!("{access_refusal}\n  {collect_error}"),
            }
        })?;
    join_and_run(
        &invite_code,
        Some(&reached_address),
        server_action,
        loaded_app_config,
    )
}

/// Open the session a server started in this terminal, or print its id for a
/// headless start.
fn open_started_session(
    remote_session_start: RemoteSessionStart,
    server_action: ServerAction<'_>,
    loaded_app_config: LoadedAppConfig,
) -> Result<(), CliError> {
    let RemoteSessionStart {
        remote_link,
        saved_server,
        started_session,
    } = remote_session_start;
    if matches!(
        server_action,
        ServerAction::Start {
            is_headless: true,
            ..
        }
    ) {
        println!("[SESSION ID]: {}", started_session.session_id);
        return Ok(());
    }
    attach::attach_started_session(
        remote_link,
        saved_server,
        started_session.session_id,
        loaded_app_config,
    )
}

/// Start the session the person asked for after a join: the pick of the new
/// row, or a yes to `<server> runs no session. Start one? [Y/n]`. With no
/// terminal the question is not asked, and a server that runs none is an error
/// that names `koshi --headless --remote <server>`.
fn finish_join(
    join_end: RemoteJoinEnd,
    saved_server: &SavedServer,
    server_label: &str,
) -> Result<(), CliError> {
    let loaded_app_config = match join_end {
        RemoteJoinEnd::Left => return Ok(()),
        RemoteJoinEnd::NewSessionPicked(loaded_app_config) => loaded_app_config,
        RemoteJoinEnd::NoSessionRuns(loaded_app_config) => {
            let question = format!("{server_label} runs no session. Start one? [Y/n] ");
            // The session opens on standard output, so the question is asked
            // only when that is a terminal too.
            let start_answer = io::stdout()
                .is_terminal()
                .then(|| read_default_yes_answer(&question))
                .flatten();
            match start_answer {
                Some(true) => loaded_app_config,
                Some(false) => return Ok(()),
                None => {
                    return Err(CliError::RemoteSessionNotRunning {
                        detail: format!(
                            "{server_label} runs no session; `koshi --headless --remote {}` \
                             starts one",
                            format_join_arguments(server_label, None)
                        ),
                    })
                }
            }
        }
    };
    require_terminal_for_start(server_label)?;
    let server_action = ServerAction::Start {
        profile_name: None,
        is_headless: false,
    };
    match dial_server(saved_server, server_action)? {
        ReachedServer::Started(remote_session_start) => {
            open_started_session(remote_session_start, server_action, loaded_app_config)
        }
        ReachedServer::Listing(..) => unreachable!("a start dial gives a started session"),
    }
}

/// Refuse a start that would open a session with no terminal to open it in.
fn require_terminal_for_start(server_label: &str) -> Result<(), CliError> {
    if io::stdin().is_terminal() && io::stdout().is_terminal() {
        return Ok(());
    }
    Err(CliError::InvalidArgs {
        detail: format!(
            "this terminal cannot open a session; `koshi --headless --remote {}` starts one",
            format_join_arguments(server_label, None)
        ),
    })
}

/// Join the machine whose invite code the person gives, then open its sessions
/// in this terminal.
///
/// `typed_address` is an address where that machine answers, as `host:port`,
/// beside the ones the code holds. The sessions open when standard input and
/// standard output are terminals. Without them the server is saved, and one line
/// names the command that opens its sessions.
///
/// When this machine saved that machine more than once, one line for each other
/// saved server is printed before the connection starts. It says that this saved
/// server becomes part of the joined one, also when a later connection finishes
/// the join.
///
/// # Errors
/// [`CliError::InvalidArgs`] for a `typed_address` that is no address and for
/// input that ends before a whole code. [`CliError::Runtime`] for a text that is
/// no code of the format this build reads, for a code that this user made on this
/// machine, and for a server that could not save the join.
/// [`CliError::AccessRefused`] for every other refusal of the server. What
/// [`complete_pending_join`] gives for a server that did not answer. Every error of
/// [`attach::attach_joined_server`].
pub fn run_join_with_invite(
    typed_address: Option<&str>,
    loaded_app_config: LoadedAppConfig,
) -> Result<(), CliError> {
    if let Some(typed_address) = typed_address.filter(|address| !is_server_address(address)) {
        return Err(CliError::InvalidArgs {
            detail: format!(
                "with --invite, --remote takes the address of the machine that made the code, \
                 such as desk.example.com:7654, not `{}`",
                sanitize_reported_text(typed_address)
            ),
        });
    }
    let invite_code = if io::stdin().is_terminal() {
        prompt_invite_code("Paste the code from `koshi invite`: ")?
    } else {
        read_piped_invite_code(io::stdin().lock())?
    };
    if is_code_of_this_machine(&invite_code) {
        return Err(CliError::Runtime {
            detail: "this code is from this machine; run `koshi join` to open its sessions"
                .to_string(),
        });
    }
    join_and_run(
        &invite_code,
        typed_address,
        ServerAction::Join {
            session_argument: None,
        },
        loaded_app_config,
    )
}

/// Join the server of `invite_code`, print what is saved, and run
/// `server_action` on it.
///
/// `more_address` is an address of the server, as `host:port`, beside the ones the
/// code holds. Without a terminal, a join opens nothing, and one line names the
/// command that opens the sessions, or the session that the action names. A
/// join that names no session and meets a server that runs none asks to start
/// one ([`finish_join`]).
///
/// # Errors
/// As [`run_join_with_invite`] states for the time after the code is read, and
/// [`run_start_with_remote`] for a start.
fn join_and_run(
    invite_code: &InviteCode,
    more_address: Option<&str>,
    server_action: ServerAction<'_>,
    loaded_app_config: LoadedAppConfig,
) -> Result<(), CliError> {
    let session_argument = server_action.find_session_argument();
    let (joined_server, held_server_name) =
        join_server(invite_code, more_address, session_argument)?;
    let server_label = format_saved_server_label(&joined_server);
    let is_terminal_present = io::stdin().is_terminal() && io::stdout().is_terminal();
    let join_next_step = match server_action {
        ServerAction::Start { .. } => JoinNextStep::Starting,
        ServerAction::Join { .. } if is_terminal_present => JoinNextStep::Opening,
        ServerAction::Join { session_argument } => JoinNextStep::Attach { session_argument },
    };
    let saved_line =
        output::render_joined_server(&server_label, held_server_name.as_deref(), join_next_step);
    match server_action {
        // Standard output of a headless start holds the session id alone.
        ServerAction::Start {
            is_headless: true, ..
        } => eprint!("{saved_line}"),
        ServerAction::Start { .. } | ServerAction::Join { .. } => print!("{saved_line}"),
    }
    match server_action {
        ServerAction::Start { .. } => match dial_server(&joined_server, server_action)? {
            ReachedServer::Started(remote_session_start) => {
                open_started_session(remote_session_start, server_action, loaded_app_config)
            }
            ReachedServer::Listing(..) => unreachable!("a start dial gives a started session"),
        },
        ServerAction::Join { .. } if !is_terminal_present => Ok(()),
        ServerAction::Join { session_argument } => {
            match attach::attach_joined_server(
                joined_server.clone(),
                session_argument,
                loaded_app_config,
            ) {
                Err(CliError::RemoteSessionNotRunning { detail }) if session_argument.is_none() => {
                    println!("{detail}");
                    Ok(())
                }
                Err(attach_error) => Err(attach_error),
                Ok(join_end) => finish_join(join_end, &joined_server, &server_label),
            }
        }
    }
}

/// Whether `invite_code` names the certificate that the router of this user
/// presents. `false` when this user has none, and when it cannot be read.
fn is_code_of_this_machine(invite_code: &InviteCode) -> bool {
    koshi_paths::resolve_data_directory()
        .and_then(|data_directory| {
            CertificateFile::load_from_path(&CertificateFile::resolve_certificate_file_path(
                &data_directory,
            ))
            .ok()
        })
        .is_some_and(|certificate_file| {
            compute_certificate_fingerprint(&certificate_file.cert_der)
                == invite_code.certificate_fingerprint
        })
}

/// Save the server of `invite_code`, print the saved servers that become part of
/// it, and use the code there. `more_address` is an address of the server beside
/// the ones the code holds. `session_argument` is the session the person named, for
/// the command that an unanswered join prints. Gives the server as it is saved
/// then, and the name the code asked for when another saved server holds it.
///
/// # Errors
/// As [`run_join_with_invite`] states.
fn join_server(
    invite_code: &InviteCode,
    more_address: Option<&str>,
    session_argument: Option<&str>,
) -> Result<(SavedServer, Option<String>), CliError> {
    let (pending_server, merging_server_labels) = update_saved_server_store(|server_store| {
        let pending_server =
            server_store.save_pending_join(invite_code, more_address, SystemTime::now());
        let merging_server_labels = list_other_servers_of_machine(server_store, &pending_server);
        Ok((pending_server, merging_server_labels))
    })?;
    let pending_server_label = format_saved_server_label(&pending_server);
    for merging_server_label in &merging_server_labels {
        print!(
            "{}",
            output::render_merging_server(merging_server_label, &pending_server_label)
        );
    }
    let wanted_server_name = invite_code.get_server_name();
    let held_server_name = (pending_server.is_saved_by_pending_join()
        && pending_server.server_name.as_ref() != Some(&wanted_server_name))
    .then_some(wanted_server_name);
    let mut dial_progress_line = ProgressLine::from_stderr();
    dial_progress_line.show_text(&format_dial_stage_text(DialStage::Connecting {
        server_label: &pending_server_label,
    }));
    let join_result = complete_pending_join(&pending_server, None);
    drop(dial_progress_line);
    match join_result {
        Ok(joined_server) => Ok((joined_server, held_server_name)),
        Err(PendingJoinError::Unanswered(DialError::Unreachable(CliError::IpcUnavailable {
            detail,
        }))) => Err(CliError::IpcUnavailable {
            detail: output::render_unanswered_join(
                &detail,
                &pending_server_label,
                session_argument,
            ),
        }),
        Err(pending_join_error) => Err(DialError::from(pending_join_error).into()),
    }
}

/// The label ([`format_saved_server_label`]) of each other record of
/// `server_store` with the certificate fingerprint of `saved_server`, in store
/// order.
fn list_other_servers_of_machine(
    server_store: &ServerStore,
    saved_server: &SavedServer,
) -> Vec<String> {
    server_store
        .saved_servers
        .iter()
        .filter(|other_server| {
            other_server.certificate_fingerprint == saved_server.certificate_fingerprint
                && *other_server != saved_server
        })
        .map(format_saved_server_label)
        .collect()
}
