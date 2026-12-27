//! Finding a server among the devices of the Tailscale on this machine, and
//! collecting the invite that waits there for this machine.
//!
//! The person on the server runs `koshi invite --tailscale laptop`. On `laptop`,
//! [`find_tailscale_server`] finds the server by the word the person typed, and
//! [`collect_tailscale_invite`] gives the invite code. The join that follows is
//! the join of every other code.

use std::net::{IpAddr, SocketAddr};

use koshi_core::text::sanitize_reported_text;
use koshi_host::tailscale_status::{
    format_unclear_device_refusal, read_tailscale_status, TailscaleDevice,
    TailscaleDeviceLookupError, TailscaleStatus, TailscaleStatusError,
};
use koshi_ipc::invite_code::InviteCode;
use koshi_ipc::remote_invites::CollectRefusal;
use koshi_ipc::remote_servers::{SavedServer, ServerStore};
use koshi_ipc::remote_tokens::hash_connection_token;
use koshi_ipc::remote_wire::{
    request_invite_collect, InviteCollectAnswer, InviteCollectError, RemoteServerFrame,
    REMOTE_REFUSED,
};
use koshi_ipc::router::DEFAULT_REMOTE_LISTEN_PORT;

use super::dial_stage::{format_dial_stage_text, DialStage};
use super::{
    build_ambiguous_saved_server_error, build_saved_server_not_found_error, classify_dial_failure,
    format_join_arguments, format_saved_server_label, format_unexpected_remote_answer,
    is_secret_shaped, is_server_address, load_saved_server_store, validate_remote_server_answer,
    DialError, DIAL_TIMEOUT_DURATION,
};
use crate::error::CliError;
use crate::progress_line::ProgressLine;

#[cfg(test)]
mod tests;

/// The way in with a code, as the end of a refusal.
const CODE_STEP_TEXT: &str =
    "run `koshi invite` on that machine, then `koshi join --invite` on this one";

/// What a word that names no saved server leads to in the tailnet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailscaleServerMatch {
    /// A saved server that has a Tailscale address of the device, its own or one
    /// of a pending join, under another name.
    Saved(Box<SavedServer>),
    /// A device that this machine saved no server for.
    NotSaved(TailscaleServer),
}

/// A device of the tailnet that this machine asks for an invite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleServer {
    /// What a message calls the device: the name of its saved server, else its
    /// machine name, else the word the person typed.
    server_label: String,
    /// The words after `koshi join --remote` that lead to the device and to the
    /// session the person named ([`format_join_arguments`]).
    join_arguments: String,
    /// The machine name of the device, or `None` when Tailscale gives none.
    machine_name: Option<String>,
    /// Each Tailscale address of the device with the port to dial, as
    /// `host:port`. Never empty.
    server_addresses: Vec<String>,
    /// The Tailscale addresses of this machine.
    local_ip_addresses: Vec<IpAddr>,
    /// What a person on the device types to name this machine: its machine name,
    /// its whole name, or an address when it has no name.
    this_device_name: String,
    /// What the saved server of the device holds, or `None` when there is none.
    saved_access: Option<SavedAccess>,
}

/// What a saved server tells about the device it leads to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SavedAccess {
    /// The certificate fingerprint that the device must present.
    certificate_fingerprint: String,
    /// The sha256 of the secret that the device does not admit any more.
    token_hash: String,
}

/// Find the server that `server_reference`, a word that names no saved server,
/// leads to in the tailnet of this machine. Runs `tailscale status --json` once. A
/// progress line on standard error names the wait.
///
/// `server_reference` is a machine name, a whole name or a Tailscale address, with
/// `:<port>` behind it for a port other than [`DEFAULT_REMOTE_LISTEN_PORT`]. A
/// machine name and an address name only a device with the owner of this machine.
/// `session_argument` is the session the person named, for the commands that a
/// message prints.
///
/// Example: `desk` gives port 7654 of the device `desk`, and `desk:41234` gives
/// port 41234 of it. When a server is saved as `office` at that address and port,
/// it is the answer. An address that only a pending join of `office` holds counts
/// too.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the word leads to no device, to this machine, to
/// several devices, or to several saved servers, and when Tailscale gives no
/// status. Without Tailscale, it is the refusal of
/// [`build_saved_server_not_found_error`]. [`CliError::IpcUnavailable`] when the
/// saved-server store cannot be read.
pub fn find_tailscale_server(
    server_reference: &str,
    session_argument: Option<&str>,
) -> Result<TailscaleServerMatch, CliError> {
    if is_secret_shaped(server_reference) {
        return Err(build_saved_server_not_found_error(server_reference));
    }
    let status_result = read_status_with_progress(server_reference);
    let (_, saved_server_store) = load_saved_server_store()?;
    find_server_in_status(
        status_result,
        server_reference,
        session_argument,
        &saved_server_store,
    )
}

/// Read the status of the Tailscale on this machine to find `server_reference`,
/// while a progress line on standard error names the wait.
///
/// # Errors
/// What [`read_tailscale_status`] gives.
fn read_status_with_progress(
    server_reference: &str,
) -> Result<TailscaleStatus, TailscaleStatusError> {
    let mut progress_line = ProgressLine::from_stderr();
    progress_line.show_text(&format_dial_stage_text(DialStage::FindingTailscaleDevice {
        server_reference: &sanitize_reported_text(server_reference),
    }));
    read_tailscale_status()
}

/// [`find_tailscale_server`] with the status and the saved servers given.
///
/// # Errors
/// As [`find_tailscale_server`] states.
fn find_server_in_status(
    status_result: Result<TailscaleStatus, TailscaleStatusError>,
    server_reference: &str,
    session_argument: Option<&str>,
    saved_server_store: &ServerStore,
) -> Result<TailscaleServerMatch, CliError> {
    let reported_reference = sanitize_reported_text(server_reference);
    let build_code_refusal = |fact: String| {
        CliError::InvalidArgs {
        detail: format!("{reported_reference} is not saved, and {fact}. To join with a code instead, {CODE_STEP_TEXT}"),
    }
    };
    let status = match status_result {
        Ok(status) => status,
        Err(TailscaleStatusError::NotInstalled) => {
            return Err(build_saved_server_not_found_error(server_reference))
        }
        Err(status_error) => return Err(build_code_refusal(status_error.to_string())),
    };
    let (device_word, port) = split_server_address(server_reference)
        .unwrap_or((server_reference, DEFAULT_REMOTE_LISTEN_PORT));
    let device =
        status
            .find_device_by_word(device_word)
            .map_err(|lookup_error| match lookup_error {
                TailscaleDeviceLookupError::NotFound if is_server_address(server_reference) => {
                    build_saved_server_not_found_error(server_reference)
                }
                TailscaleDeviceLookupError::NotFound => CliError::InvalidArgs {
                    detail: format!(
                    "no saved server and no Tailscale device is named {reported_reference}; run \
                     `koshi remote list` or `tailscale status`"
                ),
                },
                TailscaleDeviceLookupError::ThisMachine => CliError::InvalidArgs {
                    detail: format!(
                    "{reported_reference} is this machine; run `koshi join` to open its sessions"
                ),
                },
                TailscaleDeviceLookupError::NeedsWholeName { devices } => {
                    format_unclear_device_refusal(
                        &sanitize_reported_text(device_word),
                        &devices,
                        "this machine",
                        "To join it",
                        |dns_name| {
                            let join_arguments =
                                format_join_arguments(&join_port(dns_name, port), session_argument);
                            format!("koshi join --remote {join_arguments}")
                        },
                    )
                    .map_or_else(build_code_refusal, |detail| {
                        CliError::InvalidArgs { detail }
                    })
                }
            })?;
    let saved_servers_of_device: Vec<&SavedServer> = saved_server_store
        .saved_servers
        .iter()
        .filter(|saved_server| {
            saved_server
                .list_addresses_in_dial_order()
                .iter()
                .any(|server_address| {
                    find_device_at_address(&status, server_address) == Some((device, port))
                })
        })
        .collect();
    match saved_servers_of_device.as_slice() {
        [] => {}
        [saved_server] => {
            return Ok(TailscaleServerMatch::Saved(Box::new(
                (*saved_server).clone(),
            )))
        }
        _ => return Err(build_ambiguous_saved_server_error(server_reference)),
    }
    let server_label = device
        .get_machine_name()
        .map_or(reported_reference.clone(), str::to_string);
    build_tailscale_server(
        &status,
        device,
        port,
        server_label,
        format_join_arguments(server_reference, session_argument),
        None,
    )
    .map(TailscaleServerMatch::NotSaved)
    .map_err(build_code_refusal)
}

/// The device of the tailnet that `saved_server` leads to, to ask it for a new
/// invite after it refused the saved secret. Runs `tailscale status --json` once. A
/// progress line on standard error names the wait.
///
/// The device is the first one that an address of `saved_server` leads to, in dial
/// order. The address that refused the secret can be another one, such as an
/// address of the local network. The device must present the saved certificate.
/// `session_argument` is the session the person named, for the commands that a
/// message prints.
///
/// `None` when Tailscale gives no status or has no network interface, when no
/// address leads to a device, and for a server with no saved fingerprint.
#[must_use]
pub fn find_tailscale_server_of_saved(
    saved_server: &SavedServer,
    session_argument: Option<&str>,
) -> Option<TailscaleServer> {
    saved_server.certificate_fingerprint.as_ref()?;
    let status = read_status_with_progress(saved_server.get_server_reference()).ok()?;
    find_saved_server_in_status(&status, saved_server, session_argument)
}

/// [`find_tailscale_server_of_saved`] with the status given.
fn find_saved_server_in_status(
    status: &TailscaleStatus,
    saved_server: &SavedServer,
    session_argument: Option<&str>,
) -> Option<TailscaleServer> {
    let saved_access = SavedAccess {
        certificate_fingerprint: saved_server.certificate_fingerprint.clone()?,
        token_hash: hash_connection_token(&saved_server.connection_token),
    };
    let dial_addresses = saved_server.list_addresses_in_dial_order();
    let (device, port) = dial_addresses
        .iter()
        .find_map(|server_address| find_device_at_address(status, server_address))?;
    build_tailscale_server(
        status,
        device,
        port,
        format_saved_server_label(saved_server),
        format_join_arguments(saved_server.get_server_reference(), session_argument),
        Some(saved_access),
    )
    .ok()
}

/// The [`TailscaleServer`] for `port` of `device`.
///
/// # Errors
/// The fact that stops a connection through Tailscale, with no closing period:
/// this machine has no Tailscale network interface, or one of the two devices has
/// no address.
fn build_tailscale_server(
    status: &TailscaleStatus,
    device: &TailscaleDevice,
    port: u16,
    server_label: String,
    join_arguments: String,
    saved_access: Option<SavedAccess>,
) -> Result<TailscaleServer, String> {
    let this_device = &status.this_device;
    if !status.has_network_interface {
        return Err(
            "Tailscale on this machine runs in userspace mode, so koshi cannot connect through it"
                .to_string(),
        );
    }
    let (Some(this_ip_address), false) = (
        this_device.ip_addresses.first(),
        device.ip_addresses.is_empty(),
    ) else {
        return Err(format!(
            "Tailscale gives {server_label} or this machine no address"
        ));
    };
    Ok(TailscaleServer {
        server_label,
        join_arguments,
        machine_name: device.get_machine_name().map(str::to_string),
        server_addresses: device
            .ip_addresses
            .iter()
            .map(|ip_address| SocketAddr::new(*ip_address, port).to_string())
            .collect(),
        local_ip_addresses: this_device.ip_addresses.clone(),
        this_device_name: this_device
            .find_name_on_device(device)
            .map_or_else(|| this_ip_address.to_string(), str::to_string),
        saved_access,
    })
}

/// The device of the tailnet and the port that `server_address`, a `host:port`,
/// leads to.
fn find_device_at_address<'status>(
    status: &'status TailscaleStatus,
    server_address: &str,
) -> Option<(&'status TailscaleDevice, u16)> {
    let (host_text, port) = split_server_address(server_address)?;
    Some((status.find_device_by_host(host_text)?, port))
}

/// The host and the port of `server_address`, with no brackets around an IPv6
/// address. `None` for a word that [`is_server_address`] does not accept.
///
/// Example: `[fd7a:115c:a1e0::1]:7654` gives `fd7a:115c:a1e0::1` and 7654.
fn split_server_address(server_address: &str) -> Option<(&str, u16)> {
    if !is_server_address(server_address) {
        return None;
    }
    let (host_text, port_text) = server_address.rsplit_once(':')?;
    let bare_host_text = host_text
        .strip_prefix('[')
        .and_then(|unopened_text| unopened_text.strip_suffix(']'))
        .unwrap_or(host_text);
    Some((bare_host_text, port_text.parse().ok()?))
}

/// `device_name`, with `:<port>` behind it when `port` is not
/// [`DEFAULT_REMOTE_LISTEN_PORT`].
fn join_port(device_name: &str, port: u16) -> String {
    match port {
        DEFAULT_REMOTE_LISTEN_PORT => device_name.to_string(),
        port => format!("{device_name}:{port}"),
    }
}

/// Collect the invite that waits on `tailscale_server` for this machine. Gives its
/// code, named after the machine name of the server, and the address that
/// answered.
///
/// The connection sends one
/// [`CollectInvite`](koshi_ipc::remote_wire::RemoteClientFrame::CollectInvite) and
/// no secret. The code must hold the fingerprint of the certificate that the server
/// presented on it. For a saved server, that is the saved fingerprint. A progress
/// line on standard error names the wait.
///
/// # Errors
/// [`CliError::IpcUnavailable`] when no address answered, or one presented another
/// certificate than the saved one. [`CliError::OutdatedServer`] and
/// [`CliError::OutdatedKoshi`] when the two builds speak no common version.
/// [`CliError::Runtime`] for a refusal of the server, for a connection that did not
/// go through Tailscale, and for a code with another fingerprint.
pub fn collect_tailscale_invite(
    tailscale_server: &TailscaleServer,
) -> Result<(InviteCode, String), CliError> {
    let saved_access = tailscale_server.saved_access.as_ref();
    let mut progress_line = ProgressLine::from_stderr();
    progress_line.show_text(&format_dial_stage_text(DialStage::Connecting {
        server_label: &tailscale_server.server_label,
    }));
    let collect_result = request_invite_collect(
        &tailscale_server.server_addresses,
        saved_access.map(|saved_access| saved_access.certificate_fingerprint.as_str()),
        &tailscale_server.local_ip_addresses,
        saved_access.map(|saved_access| saved_access.token_hash.clone()),
        DIAL_TIMEOUT_DURATION,
    );
    match collect_result {
        Ok(invite_collect_answer) => read_collected_invite(tailscale_server, invite_collect_answer),
        Err(InviteCollectError::Dial(ipc_error)) => {
            match classify_dial_failure(ipc_error, &tailscale_server.server_label) {
                DialError::Unreachable(CliError::IpcUnavailable { detail }) => {
                    Err(CliError::IpcUnavailable {
                        detail: format!(
                            "{detail}\n  {} opens its port with `koshi invite --tailscale {}`, and \
                             the access rules of your tailnet must let this machine reach that port",
                            tailscale_server.server_label, tailscale_server.this_device_name
                        ),
                    })
                }
                dial_error => Err(dial_error.into()),
            }
        }
        Err(route_error @ InviteCollectError::NotOverTailscale { .. }) => Err(CliError::Runtime {
            detail: format!(
                "{route_error}, so koshi closed it. To join with a code instead, {CODE_STEP_TEXT}"
            ),
        }),
    }
}

/// The code and the address of `invite_collect_answer`, the answer of
/// `tailscale_server`.
///
/// # Errors
/// As [`collect_tailscale_invite`] states.
fn read_collected_invite(
    tailscale_server: &TailscaleServer,
    invite_collect_answer: InviteCollectAnswer,
) -> Result<(InviteCode, String), CliError> {
    let InviteCollectAnswer {
        collect_answer,
        reached_address,
        certificate_fingerprint,
    } = invite_collect_answer;
    let server_label = &tailscale_server.server_label;
    match collect_answer {
        RemoteServerFrame::InviteCollected { invite_code }
            if invite_code.certificate_fingerprint != certificate_fingerprint =>
        {
            Err(CliError::Runtime {
                detail: format!(
                    "{server_label} gave an invite for another certificate than its own, so koshi \
                     did not use it"
                ),
            })
        }
        RemoteServerFrame::InviteCollected { invite_code } => Ok((
            InviteCode {
                host_name: tailscale_server
                    .machine_name
                    .clone()
                    .or(invite_code.host_name),
                ..invite_code
            },
            reached_address,
        )),
        RemoteServerFrame::CollectRefused { collect_refusal } => Err(CliError::Runtime {
            detail: format_collect_refusal(collect_refusal, tailscale_server),
        }),
        RemoteServerFrame::Refused {
            message,
            remote_protocol_version: None,
            ..
        } if message == REMOTE_REFUSED => Err(CliError::OutdatedServer {
            detail: format!(
                "the koshi on {server_label} cannot read the request for an invite: it runs an \
                 older release than this koshi {}. update koshi on {server_label}",
                env!("CARGO_PKG_VERSION")
            ),
        }),
        RemoteServerFrame::Refused { message, .. } if message == REMOTE_REFUSED => {
            Err(CliError::Runtime {
                detail: format_collect_refusal(CollectRefusal::CodeNotMade, tailscale_server),
            })
        }
        unexpected_answer => Err(
            match validate_remote_server_answer(&reached_address, &unexpected_answer) {
                Err(dial_error) => dial_error.into(),
                Ok(()) => CliError::Runtime {
                    detail: format_unexpected_remote_answer(&reached_address, "Welcome"),
                },
            },
        ),
    }
}

/// What a person reads when `tailscale_server` gives no invite for
/// `collect_refusal`.
///
/// Example: `NoInvite` from `desk` on `laptop` reads `desk has no invite for
/// laptop; run \`koshi invite --tailscale laptop\` on desk, then \`koshi join
/// --remote desk\` here`.
fn format_collect_refusal(
    collect_refusal: CollectRefusal,
    tailscale_server: &TailscaleServer,
) -> String {
    let TailscaleServer {
        server_label,
        join_arguments,
        this_device_name,
        ..
    } = tailscale_server;
    match collect_refusal {
        CollectRefusal::NoInvite => format!(
            "{server_label} has no invite for {this_device_name}; run `koshi invite --tailscale \
             {this_device_name}` on {server_label}, then `koshi join --remote {join_arguments}` \
             here"
        ),
        CollectRefusal::InviteUsed => format!(
            "{this_device_name} used its invite already. To join again, run `koshi invite \
             --tailscale {this_device_name}` on {server_label}. If that use was not yours, \
             `koshi invite --list` on {server_label} names the device, and `koshi invite \
             --revoke` stops its access"
        ),
        CollectRefusal::TailscaleNotReadable => format!(
            "{server_label} cannot ask its Tailscale which device this is. Check Tailscale on \
             {server_label}. To join with a code instead, {CODE_STEP_TEXT}"
        ),
        CollectRefusal::NotOverTailscale => format!(
            "the connection did not reach {server_label} through Tailscale. To join with a code \
             instead, {CODE_STEP_TEXT}"
        ),
        CollectRefusal::CodeNotMade => format!(
            "{server_label} could not make the code: its koshi restarts, or could not save it. The \
             invite still waits; run `koshi join --remote {join_arguments}` again"
        ),
    }
}
