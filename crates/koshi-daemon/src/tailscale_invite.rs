//! What the threads of the router do for an invite that Tailscale carries: find
//! the device that a person named, find the device that a connection comes from,
//! and build the code that the device collects.
//!
//! The dispatcher runs none of this: a read of the status of Tailscale takes up
//! to 5 seconds.

use std::net::IpAddr;

use koshi_core::text::{is_shareable_host_name, sanitize_reported_text};
use koshi_host::host_addresses::list_host_addresses;
use koshi_host::tailscale_status::{
    TailscaleDevice, TailscaleDeviceLookupError, TailscaleStatus, TailscaleStatusError,
};
use koshi_ipc::invite_addresses::{
    list_host_addresses_for_listen_address, list_invite_addresses, InviteAddressError,
};
use koshi_ipc::invite_code::InviteCode;
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_invites::CollectRefusal;
use koshi_ipc::router::{InvitedTailscaleDevice, RemotePort};
use koshi_pty::working_directory::get_local_hostname;

#[cfg(test)]
mod tests;

/// The device that `device_word` names in `status_result`, the status of the
/// Tailscale on this machine. `host_name` is the name this machine goes by, or
/// `None` when the OS cannot say.
///
/// # Errors
/// The refusal for the person, with no closing period. It names the next step.
pub(crate) fn find_invited_device(
    status_result: Result<TailscaleStatus, TailscaleStatusError>,
    device_word: &str,
    host_name: Option<&str>,
) -> Result<InvitedTailscaleDevice, String> {
    let build_code_refusal = |fact: String| {
        format!("{fact}. To let the device in with a code instead, run `koshi invite`")
    };
    let machine_name = host_name.map_or("this machine".to_string(), sanitize_reported_text);
    let status =
        status_result.map_err(|status_error| build_code_refusal(status_error.to_string()))?;
    if !status.has_network_interface {
        return Err(build_code_refusal(format!(
            "Tailscale on {machine_name} runs in userspace mode, so koshi cannot see which device \
             connects"
        )));
    }
    let device = status
        .find_device_by_word(device_word)
        .map_err(|lookup_error| {
            let device_word = sanitize_reported_text(device_word);
            match lookup_error {
                TailscaleDeviceLookupError::NotFound => build_code_refusal(format!(
                    "no Tailscale device is named {device_word}; `tailscale status` lists the \
                     devices"
                )),
                TailscaleDeviceLookupError::ThisMachine => format!("{device_word} is this machine"),
                TailscaleDeviceLookupError::NeedsWholeName { devices } => {
                    describe_unclear_device(&device_word, &devices, &machine_name)
                        .unwrap_or_else(build_code_refusal)
                }
            }
        })?;
    let this_device = &status.this_device;
    let server_name = if device.has_same_owner_as(this_device) {
        this_device.get_machine_name()
    } else {
        this_device.dns_name.as_deref()
    };
    let Some(server_name) = server_name.filter(|_| !this_device.ip_addresses.is_empty()) else {
        return Err(build_code_refusal(format!(
            "Tailscale gives {machine_name} no name or no address"
        )));
    };
    Ok(InvitedTailscaleDevice {
        tailscale_node_id: device.node_id.clone(),
        device_name: device
            .get_machine_name()
            .map_or_else(|| device_word.to_string(), str::to_string),
        owner_login_name: device.owner_login_name.clone(),
        server_name: server_name.to_string(),
        server_ip_addresses: this_device.ip_addresses.clone(),
    })
}

/// The refusal of `device_word`, which can mean each of `devices` and names none
/// of them, with the whole names to type.
///
/// # Errors
/// The fact alone, when none of `devices` has a whole name.
fn describe_unclear_device(
    device_word: &str,
    devices: &[&TailscaleDevice],
    machine_name: &str,
) -> Result<String, String> {
    let device_fact = match devices {
        [device] => {
            let owner_note = match &device.owner_login_name {
                Some(owner_login_name) => format!(" ({owner_login_name})"),
                None => String::new(),
            };
            format!(
                "{device_word}{owner_note} and {machine_name} do not have the same owner in Tailscale"
            )
        }
        _ => format!("several Tailscale devices are named {device_word}"),
    };
    let whole_names: Vec<&str> = devices
        .iter()
        .filter_map(|device| device.dns_name.as_deref())
        .collect();
    if whole_names.is_empty() {
        return Err(device_fact);
    }
    Ok(format!(
        "{device_fact}. To let it in, give its whole name: `--tailscale {}`",
        whole_names.join("` or `--tailscale ")
    ))
}

/// The node id of the Tailscale device that a connection comes from.
///
/// `local_ip_address` and `remote_ip_address` are the two ends of the
/// connection. The local one must be a Tailscale address of this machine, and
/// another device of the tailnet must hold the remote one.
///
/// # Errors
/// [`CollectRefusal::TailscaleNotReadable`] for a status that cannot be read, and
/// [`CollectRefusal::NotOverTailscale`] for every other connection. The log gets
/// the reason of the first one.
pub(crate) fn find_calling_node_id(
    status_result: Result<TailscaleStatus, TailscaleStatusError>,
    local_ip_address: IpAddr,
    remote_ip_address: IpAddr,
) -> Result<String, CollectRefusal> {
    let status = status_result.map_err(|status_error| {
        tracing::warn!(%status_error, "a Tailscale device could not collect its invite");
        CollectRefusal::TailscaleNotReadable
    })?;
    if !status
        .this_device
        .ip_addresses
        .contains(&local_ip_address.to_canonical())
    {
        return Err(CollectRefusal::NotOverTailscale);
    }
    status
        .find_device_by_address(remote_ip_address)
        .map(|device| device.node_id.clone())
        .ok_or(CollectRefusal::NotOverTailscale)
}

/// The code of the invite `invite_secret` for `remote_port`, with the name and
/// the addresses that this machine has now.
///
/// `reached_ip_address` is the address of this machine that the device connected
/// to. For a port on every address, it is the first address of the code.
///
/// # Errors
/// What [`list_invite_addresses`] refuses.
pub(crate) fn build_collected_invite_code(
    invite_secret: ConnectionToken,
    remote_port: RemotePort,
    reached_ip_address: IpAddr,
) -> Result<InviteCode, InviteAddressError> {
    let remote_listen_address = remote_port.remote_listen_address;
    let host_name = get_local_hostname().filter(|host_name| is_shareable_host_name(host_name));
    let host_ip_addresses =
        list_host_addresses_for_listen_address(remote_listen_address, list_host_addresses)
            .into_iter()
            .map(|host_address| host_address.ip_address);
    let invite_addresses = list_invite_addresses(
        remote_listen_address,
        std::iter::once(reached_ip_address.to_canonical()).chain(host_ip_addresses),
        host_name.as_deref(),
    )?
    .invite_addresses;
    Ok(InviteCode {
        certificate_fingerprint: remote_port.certificate_fingerprint,
        invite_secret,
        port: remote_listen_address.port(),
        host_name,
        invite_addresses,
    })
}
