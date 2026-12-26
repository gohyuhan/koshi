//! The addresses that an invite code holds for an open remote port.
//!
//! `koshi invite` lists them for the code it prints, and the router lists them
//! for the code it hands to a Tailscale device.

use std::net::{IpAddr, SocketAddr};

use koshi_core::text::is_shareable_host_name;
use koshi_host::host_addresses::HostAddress;

use crate::invite_code::InviteAddress;
use crate::remote_servers::MAX_SERVER_ADDRESS_COUNT;

#[cfg(test)]
mod tests;

/// The addresses a code holds.
#[derive(Debug, PartialEq, Eq)]
pub struct ListedInviteAddresses {
    /// The addresses, each one once.
    pub invite_addresses: Vec<InviteAddress>,
    /// How many addresses of this machine did not fit.
    pub left_out_address_count: usize,
}

/// Why no other machine can use a code for the open port.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InviteAddressError {
    /// The port is open on an address that only this machine or this link
    /// reaches.
    #[error(
        "the router listens on {remote_listen_address}, {address_kind}, so no other machine can \
         use a code. Set remote-listen in koshi.kdl to an address of this machine, such as \
         0.0.0.0:{}, then run `koshi invite` again",
        remote_listen_address.port()
    )]
    NotReachable {
        /// Where the port is open.
        remote_listen_address: SocketAddr,
        /// `a loopback address` or `an IPv6 link-local address`.
        address_kind: &'static str,
    },
    /// The port is open on every address, and this machine has none.
    #[error(
        "this machine has no network address right now, so no other machine can use a code. \
         Connect it to a network, then run `koshi invite` again"
    )]
    NoNetworkAddress,
}

/// The addresses another machine reaches the port on `remote_listen_address` at,
/// at most [`MAX_SERVER_ADDRESS_COUNT`] of them.
///
/// A port on one address gives that address. A port on every address gives
/// `host_ip_addresses` in their order, then the mDNS name `<host>.local`, where
/// `<host>` is the first dot-separated part of `host_name`. When this machine has
/// more addresses than fit, the first ones and the name keep their place.
/// [`list_host_addresses_for_listen_address`] gives the addresses of this
/// machine.
///
/// Example: `0.0.0.0:7654` on `desk.lan` with `192.0.2.20` and
/// `100.101.102.103` gives those two, then `desk.local`.
///
/// # Errors
/// [`InviteAddressError::NotReachable`] for a loopback address and for an IPv6
/// link-local address, and [`InviteAddressError::NoNetworkAddress`] for a port
/// on every address of a machine that has none.
pub fn list_invite_addresses(
    remote_listen_address: SocketAddr,
    host_ip_addresses: impl IntoIterator<Item = IpAddr>,
    host_name: Option<&str>,
) -> Result<ListedInviteAddresses, InviteAddressError> {
    let listen_ip_address = remote_listen_address.ip().to_canonical();
    let is_ipv6_link_local = matches!(
        listen_ip_address,
        IpAddr::V6(ipv6_address) if ipv6_address.is_unicast_link_local()
    );
    if listen_ip_address.is_loopback() || is_ipv6_link_local {
        return Err(InviteAddressError::NotReachable {
            remote_listen_address,
            address_kind: if is_ipv6_link_local {
                "an IPv6 link-local address"
            } else {
                "a loopback address"
            },
        });
    }
    if !listen_ip_address.is_unspecified() {
        return Ok(ListedInviteAddresses {
            invite_addresses: vec![InviteAddress::IpAddress(listen_ip_address)],
            left_out_address_count: 0,
        });
    }
    let mut invite_addresses: Vec<InviteAddress> = Vec::new();
    for host_ip_address in host_ip_addresses {
        let invite_address = InviteAddress::IpAddress(host_ip_address);
        if !invite_addresses.contains(&invite_address) {
            invite_addresses.push(invite_address);
        }
    }
    if invite_addresses.is_empty() {
        return Err(InviteAddressError::NoNetworkAddress);
    }
    let local_host_name = host_name
        .and_then(|host_name| host_name.split('.').next())
        .map(|host_label| format!("{host_label}.local"))
        .filter(|local_host_name| is_shareable_host_name(local_host_name));
    let max_ip_address_count = MAX_SERVER_ADDRESS_COUNT - usize::from(local_host_name.is_some());
    let left_out_address_count = invite_addresses.len().saturating_sub(max_ip_address_count);
    invite_addresses.truncate(max_ip_address_count);
    invite_addresses.extend(local_host_name.map(InviteAddress::HostName));
    Ok(ListedInviteAddresses {
        invite_addresses,
        left_out_address_count,
    })
}

/// The addresses of this machine a client on another machine can connect to
/// when the remote listener serves on `remote_listen_address`.
///
/// `0.0.0.0` and `[::ffff:0.0.0.0]` give the IPv4 entries of
/// `list_machine_addresses()`, and `[::]` its IPv6 entries, in the order it
/// gives them. Every other address gives none and does not call
/// `list_machine_addresses`. The caller passes
/// [`list_host_addresses`](koshi_host::host_addresses::list_host_addresses).
///
/// Example: `0.0.0.0:7654` on a machine with `192.0.2.20` and `2001:db8::20`
/// gives `192.0.2.20`.
pub fn list_host_addresses_for_listen_address(
    remote_listen_address: SocketAddr,
    list_machine_addresses: impl FnOnce() -> Vec<HostAddress>,
) -> Vec<HostAddress> {
    let listen_ip_address = remote_listen_address.ip().to_canonical();
    if !listen_ip_address.is_unspecified() {
        return Vec::new();
    }
    list_machine_addresses()
        .into_iter()
        .filter(|host_address| host_address.ip_address.is_ipv4() == listen_ip_address.is_ipv4())
        .collect()
}
