//! Ends the link of a stream engine once this machine loses the address that the
//! link leaves from.

#[cfg(test)]
mod tests;

use std::net::SocketAddr;

use koshi_host::address_watch::{
    is_address_usable, AddressNotice, AddressWatch, FollowedAddresses,
};
use koshi_ipc::forward_stream::ForwardStreamEngine;

/// Watch `local_address`, the address of this machine that the link of
/// generation `link_generation` of `engine` leaves from, until the returned
/// watch drops. When this machine no longer has the address, that link ends at
/// once ([`ForwardStreamEngine::drop_link`]). `None` when the watch could not
/// start, and then the silence limit of the link ends it.
pub(crate) fn start_link_address_watch(
    local_address: SocketAddr,
    engine: &ForwardStreamEngine,
    link_generation: u64,
) -> Option<AddressWatch> {
    let watched_engine = engine.clone();
    let address_watch = AddressWatch::start(
        FollowedAddresses::One(local_address.ip()),
        move |address_notice| match address_notice {
            AddressNotice::AddressesChanged => {
                if !is_address_usable(local_address) {
                    watched_engine.drop_link(link_generation);
                }
            }
            AddressNotice::WatchEnded { watch_error } => {
                tracing::warn!(%watch_error, "the watch of a link's address ended");
            }
        },
    )
    .inspect_err(|watch_error| {
        tracing::warn!(%watch_error, "could not watch the address of a link");
    })
    .ok();
    // An address that went before the watch started gives no notice.
    if !is_address_usable(local_address) {
        engine.drop_link(link_generation);
    }
    address_watch
}
