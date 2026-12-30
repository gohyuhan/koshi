//! The `koshi join` forms that reach another machine.
//!
//! `koshi join --remote desk` opens the sessions of a saved server. When `desk` is
//! a device of the tailnet that is not saved, or that lets this machine in no
//! more, the command collects the invite that waits there for this machine, and
//! then joins with it as with a typed code.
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

use koshi_client::attach;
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
    find_tailscale_server_of_saved, format_saved_server_label, is_server_address,
    prompt_invite_code, read_piped_invite_code, update_saved_server_store, DialError,
    PendingJoinError, TailscaleServerMatch,
};

use crate::output::{self, JoinNextStep};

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
    let saved_server = match find_saved_server(server_reference)? {
        Some(saved_server) => saved_server,
        None => match find_tailscale_server(server_reference, session_argument)? {
            TailscaleServerMatch::Saved(saved_server) => *saved_server,
            TailscaleServerMatch::NotSaved(tailscale_server) => {
                let (invite_code, reached_address) = collect_tailscale_invite(&tailscale_server)?;
                return join_and_open(
                    &invite_code,
                    Some(&reached_address),
                    session_argument,
                    loaded_app_config,
                );
            }
        },
    };
    let access_refusal = match attach::connect_for_listing(&saved_server) {
        Ok((server_connection, saved_server)) => {
            return attach::attach_remote_session(
                server_connection,
                saved_server,
                server_reference,
                session_argument,
                loaded_app_config,
                rejoin_claim_reading,
            )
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
    join_and_open(
        &invite_code,
        Some(&reached_address),
        session_argument,
        loaded_app_config,
    )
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
    join_and_open(&invite_code, typed_address, None, loaded_app_config)
}

/// Join the server of `invite_code`, print what is saved, and open the session
/// that `session_argument` names, or one that the person picks for `None`.
///
/// `more_address` is an address of the server, as `host:port`, beside the ones the
/// code holds. Without a terminal, nothing opens, and one line names the command
/// that opens the sessions, or the session that `session_argument` names. With
/// no `session_argument`, a server that runs no session is no failure: one line
/// on standard output names the next command.
///
/// # Errors
/// As [`run_join_with_invite`] states for the time after the code is read.
fn join_and_open(
    invite_code: &InviteCode,
    more_address: Option<&str>,
    session_argument: Option<&str>,
    loaded_app_config: LoadedAppConfig,
) -> Result<(), CliError> {
    let (joined_server, held_server_name) =
        join_server(invite_code, more_address, session_argument)?;
    let server_label = format_saved_server_label(&joined_server);
    let is_terminal_present = io::stdin().is_terminal() && io::stdout().is_terminal();
    let join_next_step = if is_terminal_present {
        JoinNextStep::Opening
    } else {
        JoinNextStep::Attach { session_argument }
    };
    print!(
        "{}",
        output::render_joined_server(&server_label, held_server_name.as_deref(), join_next_step)
    );
    if !is_terminal_present {
        return Ok(());
    }
    match attach::attach_joined_server(joined_server, session_argument, loaded_app_config) {
        Err(CliError::RemoteSessionNotRunning { detail }) if session_argument.is_none() => {
            println!("{detail}");
            Ok(())
        }
        attach_result => attach_result,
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
