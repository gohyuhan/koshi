//! The `koshi invite` command: print one code that lets one device in, cancel
//! the codes that no device has used, list the grants this machine has made, and
//! stop the grants of one name.
//!
//! A run outside every pane is never refused, the revoke that cuts a live
//! connection included. A run in a pane is refused while any client is attached
//! to that pane's session from another machine.
//!
//! A run that prints a code first opens the port that other machines connect to,
//! after one question when `koshi.kdl` names no address. It then asks the router for
//! an invite and puts its one-time secret, the certificate fingerprint of the open
//! port and the addresses of this machine in the code ([`InviteCode`](koshi_ipc::invite_code::InviteCode)). When the port
//! does not open, or no address reaches this machine from another one, no invite
//! is made.
//!
//! The code goes to standard output, and every other line to standard error:
//! `koshi invite | pbcopy` copies the code alone.

use std::io::{self, Write};
use std::net::IpAddr;
use std::path::Path;

use koshi_core::text::{format_counted_noun, is_shareable_host_name, sanitize_reported_text};
use koshi_ipc::invite_code::{InviteAddress, InviteCode};
use koshi_ipc::remote_servers::MAX_SERVER_ADDRESS_COUNT;
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::router::{RouterRequestKind, RouterResult};
use koshi_link::error::CliError;
use koshi_link::in_session::InSessionContext;
use koshi_link::{ipc_client, router_client};

use crate::cli::{Expiry, OutputFormat, SessionReference};
use crate::output::{self, ConnectTarget, RemoteReady};
use crate::{prompt, remote_access};

#[cfg(test)]
mod tests;

/// An invite that waits, ready to print.
#[derive(Debug, PartialEq, Eq)]
struct PreparedInvite {
    /// The text of the code.
    invite_code_text: String,
    /// The host name in the code, or `None` when it holds none.
    host_name: Option<String>,
}

/// The addresses a code holds.
#[derive(Debug, PartialEq, Eq)]
struct ListedInviteAddresses {
    /// The addresses, each one once.
    invite_addresses: Vec<InviteAddress>,
    /// How many addresses of this machine did not fit.
    left_out_address_count: usize,
}

/// Make one invite and print its code.
///
/// `invited_identity` names the grant the invite turns into; `None` takes the
/// name of the device. `session_reference` narrows the grant to one session.
/// `grant_expiry` counts from the use of the invite. `in_session_context` is the
/// pane this koshi runs in, or `None` outside every pane. `config_directory` holds
/// the `koshi.kdl` this koshi reads, or `None` when there is none.
///
/// # Errors
/// [`CliError::CommandRejected`] in a pane that someone on another machine sees,
/// and [`CliError::SessionNotFound`] for a session that is not running.
/// [`CliError::Runtime`] when the port stays closed, when no other
/// machine can reach it, when the router refuses the invite, and when the code
/// cannot be printed.
pub fn run_create_invite(
    invited_identity: Option<&str>,
    session_reference: Option<&SessionReference>,
    grant_expiry: Expiry,
    in_session_context: Option<&InSessionContext>,
    config_directory: Option<&Path>,
) -> Result<(), CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    remote_access::refuse_in_watched_pane(in_session_context, &runtime_directory)?;
    let token_scope = remote_access::resolve_token_scope(&runtime_directory, session_reference)?
        .unwrap_or(TokenScope::HostWide);
    let remote_ready = remote_access::open_remote_access(&runtime_directory, config_directory)?;
    let prepared_invite = prepare_invite(
        invited_identity,
        token_scope,
        grant_expiry,
        remote_ready,
        |port_notes| eprint!("{port_notes}"),
        |router_request_kind| {
            router_client::submit_router_request(&runtime_directory, router_request_kind)
        },
    )?;
    eprint!(
        "{}",
        output::render_invite_warning(prepared_invite.host_name.as_deref())
    );
    let mut code_writer = io::stdout();
    writeln!(code_writer, "{}", prepared_invite.invite_code_text)
        .and_then(|()| code_writer.flush())
        .map_err(|write_error| CliError::Runtime {
            detail: format!(
                "the code could not be printed: {write_error}. Run `koshi invite --cancel` to end it"
            ),
        })?;
    eprint!(
        "{}",
        output::render_invite_steps(session_reference, grant_expiry)
    );
    Ok(())
}

/// Cancel every invite that no device has used, and print how many there were.
///
/// # Errors
/// [`CliError::CommandRejected`] in a pane that someone on another machine sees,
/// and [`CliError::Runtime`] with the router's refusal.
pub fn run_cancel_invites(in_session_context: Option<&InSessionContext>) -> Result<(), CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    remote_access::refuse_in_watched_pane(in_session_context, &runtime_directory)?;
    match router_client::submit_router_request(
        &runtime_directory,
        RouterRequestKind::CancelInvites,
    )? {
        RouterResult::InvitesCancelled {
            cancelled_invite_count,
        } => {
            print!(
                "{}",
                output::render_cancelled_invites(cancelled_invite_count)
            );
            Ok(())
        }
        unexpected_router_result => Err(remote_access::build_router_refusal(
            &unexpected_router_result,
        )),
    }
}

/// Print every grant this machine has made, or, with `session_reference`, the
/// ones that reach that session, a host-wide grant included.
///
/// # Errors
/// [`CliError::CommandRejected`] in a pane that someone on another machine sees,
/// [`CliError::SessionNotFound`] for a session that is not running, and
/// [`CliError::Runtime`] with the router's refusal.
pub fn run_list_grants(
    session_reference: Option<&SessionReference>,
    output_format: OutputFormat,
    in_session_context: Option<&InSessionContext>,
) -> Result<(), CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    remote_access::refuse_in_watched_pane(in_session_context, &runtime_directory)?;
    let token_scope = remote_access::resolve_token_scope(&runtime_directory, session_reference)?;
    match router_client::submit_router_request(
        &runtime_directory,
        RouterRequestKind::ListTokens { scope: token_scope },
    )? {
        RouterResult::Tokens(token_entries) => {
            print!(
                "{}",
                output::render_grant_list(&token_entries, output_format)
            );
            Ok(())
        }
        unexpected_router_result => Err(remote_access::build_router_refusal(
            &unexpected_router_result,
        )),
    }
}

/// Stop the grants of `revoked_identity`, or, with `session_reference`, the one
/// on that session, and print what stopped.
///
/// A name that also holds a host-wide grant, with `session_reference` given, is
/// asked about first: a yes stops both grants, and a no stops neither.
///
/// # Errors
/// [`CliError::CommandRejected`] in a pane that someone on another machine sees,
/// [`CliError::SessionNotFound`] for a session that is not running, and
/// [`CliError::Runtime`] with the router's refusal.
pub fn run_revoke_grants(
    revoked_identity: &str,
    session_reference: Option<&SessionReference>,
    in_session_context: Option<&InSessionContext>,
) -> Result<(), CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    remote_access::refuse_in_watched_pane(in_session_context, &runtime_directory)?;
    let token_scope = remote_access::resolve_token_scope(&runtime_directory, session_reference)?;
    remote_access::revoke_grants(
        revoked_identity,
        token_scope.as_ref(),
        prompt::read_yes_answer,
        |router_request_kind| {
            router_client::submit_router_request(&runtime_directory, router_request_kind)
        },
    )
}

/// Ask the router for an invite and build its code, for the port that
/// `remote_ready` describes. A port that stayed open on another address than
/// `koshi.kdl` names is used, and a note says so.
///
/// `report_port_notes` gets what the person has to know about the open port and
/// the addresses, in whole lines. The notes about the port arrive also when no
/// code can be made. `request_router` carries one control-plane request to the
/// router and hands back its answer. It is not called when no code can be made.
///
/// # Errors
/// As [`run_create_invite`] states.
fn prepare_invite(
    invited_identity: Option<&str>,
    token_scope: TokenScope,
    grant_expiry: Expiry,
    remote_ready: RemoteReady,
    mut report_port_notes: impl FnMut(&str),
    request_router: impl FnOnce(RouterRequestKind) -> Result<RouterResult, CliError>,
) -> Result<PreparedInvite, CliError> {
    let connect_target = match remote_ready {
        RemoteReady::On {
            connect_target,
            remote_listen_notes,
        } => {
            report_port_notes(&output::render_remote_listen_notes(
                &remote_listen_notes,
                connect_target.remote_listen_address,
            ));
            connect_target
        }
        RemoteReady::Blocked {
            open_refusal,
            connect_target: Some(connect_target),
            ..
        } => {
            report_port_notes(&format!(
                "the port did not move: {}. It is still open on {}.\n",
                sanitize_reported_text(&open_refusal),
                connect_target.remote_listen_address
            ));
            connect_target
        }
        RemoteReady::Blocked {
            is_remote_access_enabled,
            open_refusal,
            connect_target: None,
        } => {
            return Err(build_closed_port_error(&output::render_port_refusal(
                is_remote_access_enabled,
                &open_refusal,
            )))
        }
        RemoteReady::NoTerminal {
            router_config_file_path,
        } => {
            return Err(build_closed_port_error(
                &output::render_missing_listen_address(router_config_file_path.as_deref()),
            ))
        }
        RemoteReady::Off => {
            return Err(build_closed_port_error(
                "the port stays closed. Run `koshi invite` to open it.",
            ))
        }
    };
    let host_name = connect_target
        .host_name
        .clone()
        .filter(|host_name| is_shareable_host_name(host_name));
    let ListedInviteAddresses {
        invite_addresses,
        left_out_address_count,
    } = list_invite_addresses(&connect_target, host_name.as_deref())?;
    if left_out_address_count > 0 {
        report_port_notes(&format!(
            "the code has no room for {} of this machine. If the other machine cannot connect, set \
             remote-listen in koshi.kdl to the address it can reach, then run `koshi invite` \
             again.\n",
            format_counted_noun(
                left_out_address_count,
                "network address",
                "network addresses"
            )
        ));
    }

    let router_request_kind = RouterRequestKind::CreateInvite {
        invited_identity: invited_identity.map(str::to_string),
        scope: token_scope,
        expires_in: match grant_expiry {
            Expiry::After(expiration_duration) => Some(expiration_duration),
            Expiry::Never => None,
        },
    };
    let invite_secret = match request_router(router_request_kind)? {
        RouterResult::InviteCreated { invite_secret } => invite_secret,
        unexpected_router_result => {
            return Err(remote_access::build_router_refusal(
                &unexpected_router_result,
            ))
        }
    };
    let invite_code_text = InviteCode {
        certificate_fingerprint: connect_target.certificate_fingerprint,
        invite_secret,
        port: connect_target.remote_listen_address.port(),
        host_name: host_name.clone(),
        invite_addresses,
    }
    .format_invite_code()
    .map_err(|invite_code_error| CliError::Runtime {
        detail: invite_code_error.to_string(),
    })?;
    Ok(PreparedInvite {
        invite_code_text,
        host_name,
    })
}

/// The failure of an invite whose port is not open. `closed_port_reason` says
/// why in whole sentences.
fn build_closed_port_error(closed_port_reason: &str) -> CliError {
    CliError::Runtime {
        detail: format!("{closed_port_reason} No code was made."),
    }
}

/// The addresses another machine reaches `connect_target` at, at most
/// [`MAX_SERVER_ADDRESS_COUNT`] of them.
///
/// A port on one address gives that address. A port on every address gives the
/// addresses of this machine, then the mDNS name `<host>.local`, where `<host>`
/// is the first dot-separated part of `host_name`. The name keeps its place
/// when this machine has more addresses than fit.
///
/// Example: `0.0.0.0:7654` on `desk.lan` with `192.0.2.20` and
/// `100.101.102.103` gives those two, then `desk.local`.
///
/// # Errors
/// [`CliError::Runtime`] for a loopback address, for an IPv6 link-local
/// address, and for a port on every address of a machine that has none.
fn list_invite_addresses(
    connect_target: &ConnectTarget,
    host_name: Option<&str>,
) -> Result<ListedInviteAddresses, CliError> {
    let remote_listen_address = connect_target.remote_listen_address;
    let listen_ip_address = remote_listen_address.ip().to_canonical();
    let is_ipv6_link_local = matches!(
        listen_ip_address,
        IpAddr::V6(ipv6_address) if ipv6_address.is_unicast_link_local()
    );
    if listen_ip_address.is_loopback() || is_ipv6_link_local {
        let address_kind = if is_ipv6_link_local {
            "an IPv6 link-local address"
        } else {
            "a loopback address"
        };
        return Err(CliError::Runtime {
            detail: format!(
                "the router listens on {remote_listen_address}, {address_kind}, so no other \
                 machine can use a code. Set remote-listen in koshi.kdl to an address of this \
                 machine, such as 0.0.0.0:{}, then run `koshi invite` again",
                remote_listen_address.port()
            ),
        });
    }
    if !listen_ip_address.is_unspecified() {
        return Ok(ListedInviteAddresses {
            invite_addresses: vec![InviteAddress::IpAddress(listen_ip_address)],
            left_out_address_count: 0,
        });
    }
    if connect_target.host_addresses.is_empty() {
        return Err(CliError::Runtime {
            detail: "this machine has no network address right now, so no other machine can use a \
                     code. Connect it to a network, then run `koshi invite` again"
                .to_string(),
        });
    }
    let local_host_name = host_name
        .and_then(|host_name| host_name.split('.').next())
        .map(|host_label| format!("{host_label}.local"))
        .filter(|local_host_name| is_shareable_host_name(local_host_name));
    let max_ip_address_count = MAX_SERVER_ADDRESS_COUNT - usize::from(local_host_name.is_some());
    let mut invite_addresses: Vec<InviteAddress> = Vec::new();
    for host_address in &connect_target.host_addresses {
        let invite_address = InviteAddress::IpAddress(host_address.ip_address);
        if !invite_addresses.contains(&invite_address) {
            invite_addresses.push(invite_address);
        }
    }
    let left_out_address_count = invite_addresses.len().saturating_sub(max_ip_address_count);
    invite_addresses.truncate(max_ip_address_count);
    invite_addresses.extend(local_host_name.map(InviteAddress::HostName));
    Ok(ListedInviteAddresses {
        invite_addresses,
        left_out_address_count,
    })
}
