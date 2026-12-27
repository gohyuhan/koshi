//! The remote port of the router as a state: off, closed or open, and the
//! watch of the address it opens on.
//!
//! [`update_remote_port`] brings the port to the state of its address. It runs
//! for each notice of the [`AddressWatch`], for each status request, and after
//! a restart that did not happen.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::mpsc::Sender;
use std::sync::Arc;

use koshi_host::address_watch::{is_address_usable, AddressNotice, AddressWatch};
use koshi_ipc::router::{
    is_bound_to_configured_address, RemoteListenSetting, RemotePortClosedReason,
};
use koshi_link::config::{load_remote_listen_setting, APP_CONFIG_FILE_NAME};
use koshi_runtime::executable_watch::ExecutableWatch;

use super::{hold_restart, load_remote_listener_identity, RemoteState, RouterEvent};
use crate::remote_listener::{self, BoundRemoteListener, ServingRemoteListener};

#[cfg(test)]
mod tests;

/// What the remote port of this router is now.
pub(super) enum RemotePortState {
    /// No port opens: `koshi.kdl` named no address when this router started, or
    /// remote access was never switched on.
    Off {
        /// The address `koshi.kdl` named when this router started.
        named_address: Option<SocketAddr>,
    },
    /// Remote access is on, and the port is not open.
    Closed {
        /// The address the port opens on. Its port is the one that was open
        /// before, also when `koshi.kdl` names port `0`.
        listen_address: SocketAddr,
        /// Why the port is not open.
        closed_reason: RemotePortClosedReason,
    },
    /// The port is open.
    Open(ServingRemoteListener),
}

impl RemotePortState {
    /// The address the port is open on, or opens on, or the one `koshi.kdl`
    /// named while the port is off.
    pub(super) fn get_listen_address(&self) -> Option<SocketAddr> {
        match self {
            RemotePortState::Off { named_address } => *named_address,
            RemotePortState::Closed { listen_address, .. } => Some(*listen_address),
            RemotePortState::Open(serving_listener) => Some(serving_listener.listen_address),
        }
    }

    /// The listener of the open port, or `None` while no port is open.
    pub(super) fn get_open_listener(&self) -> Option<&ServingRemoteListener> {
        match self {
            RemotePortState::Open(serving_listener) => Some(serving_listener),
            RemotePortState::Off { .. } | RemotePortState::Closed { .. } => None,
        }
    }
}

/// The watch of the address the remote port opens on.
pub(super) enum AddressWatchState {
    /// No address is followed: the port is off, or it opens on every address.
    Unneeded,
    /// The watch sends a [`RouterEvent::AddressNotice`] for each change.
    Running {
        /// The number its notices carry.
        watch_number: u64,
        /// The watch, which ends when this drops.
        _address_watch: AddressWatch,
    },
    /// The system gives no notices.
    Failed {
        /// The error of the system.
        watch_error: String,
    },
}

impl RemoteState {
    /// Start a watch of the IP address of `listen_address` that sends its
    /// notices to `router_events_sender`. `0.0.0.0`, `[::]` and
    /// `[::ffff:0.0.0.0]` start none. A watch that cannot start is logged.
    pub(super) fn start_address_watch(
        &mut self,
        listen_address: SocketAddr,
        router_events_sender: &Sender<RouterEvent>,
    ) -> AddressWatchState {
        if listen_address.ip().to_canonical().is_unspecified() {
            return AddressWatchState::Unneeded;
        }
        let watch_number = self.next_address_watch_number;
        self.next_address_watch_number += 1;
        let notice_sender = router_events_sender.clone();
        let started_watch = AddressWatch::start(listen_address.ip(), move |address_notice| {
            let _ = notice_sender.send(RouterEvent::AddressNotice {
                watch_number,
                address_notice,
            });
        });
        match started_watch {
            Ok(address_watch) => AddressWatchState::Running {
                watch_number,
                _address_watch: address_watch,
            },
            Err(watch_error) => {
                tracing::warn!(
                    %watch_error,
                    "the system gives no address notices; the remote port does not follow \
                     {listen_address}"
                );
                AddressWatchState::Failed {
                    watch_error: watch_error.to_string(),
                }
            }
        }
    }

    /// Whether the remote port keeps this router running with no session: the
    /// port is open, or it is closed on an address the `koshi.kdl` names and a
    /// running watch can open it.
    pub(super) fn does_remote_port_keep_router_running(&self) -> bool {
        match self.remote_port_state {
            RemotePortState::Off { .. }
            | RemotePortState::Closed {
                closed_reason: RemotePortClosedReason::AddressNotNamed,
                ..
            } => false,
            RemotePortState::Closed { .. } => {
                matches!(self.address_watch_state, AddressWatchState::Running { .. })
            }
            RemotePortState::Open(_) => true,
        }
    }
}

/// Take the port at `listen_address`, presenting the certificate of
/// `data_directory`, without serving on it yet. The certificate is read, or
/// made, only when the machine has the address.
///
/// # Errors
/// [`RemotePortClosedReason::AddressAbsent`] when the machine does not have the
/// address. [`RemotePortClosedReason::OpenFailed`] for a certificate that
/// cannot be read or made, and for every other failure to take the port.
pub(super) fn take_remote_port(
    data_directory: &Path,
    listen_address: SocketAddr,
) -> Result<BoundRemoteListener, RemotePortClosedReason> {
    if !is_address_usable(listen_address) {
        return Err(RemotePortClosedReason::AddressAbsent);
    }
    let identity = load_remote_listener_identity(data_directory)
        .map_err(|open_error| RemotePortClosedReason::OpenFailed { open_error })?;
    remote_listener::bind_remote_listener(listen_address, identity)
        .map_err(|bind_error| build_closed_reason(&bind_error))
}

/// Why a port that failed to bind with `bind_error` is closed.
pub(super) fn build_closed_reason(bind_error: &std::io::Error) -> RemotePortClosedReason {
    if bind_error.kind() == std::io::ErrorKind::AddrNotAvailable {
        return RemotePortClosedReason::AddressAbsent;
    }
    RemotePortClosedReason::OpenFailed {
        open_error: bind_error.to_string(),
    }
}

/// The state of the port once it was tried at `listen_address`: open and
/// served, or closed with the reason.
pub(super) fn open_or_close_remote_port(
    remote_state: &RemoteState,
    data_directory: &Path,
    listen_address: SocketAddr,
    executable_watch: &Arc<ExecutableWatch>,
    router_events_sender: &Sender<RouterEvent>,
) -> RemotePortState {
    match take_remote_port(data_directory, listen_address) {
        Ok(bound_listener) => RemotePortState::Open(bound_listener.start_serving(
            router_events_sender.clone(),
            Arc::clone(executable_watch),
            remote_state.admission_limits.clone(),
        )),
        Err(closed_reason) => RemotePortState::Closed {
            listen_address,
            closed_reason,
        },
    }
}

/// Whether the `koshi.kdl` in `config_directory` names `listen_address` now, as
/// [`is_bound_to_configured_address`] compares them. A file that is absent or
/// cannot be read, and a `config_directory` of `None`, name no address.
fn does_config_name_address(config_directory: Option<&Path>, listen_address: SocketAddr) -> bool {
    let Some(config_directory) = config_directory else {
        return false;
    };
    match load_remote_listen_setting(&config_directory.join(APP_CONFIG_FILE_NAME)) {
        RemoteListenSetting::Address(named_address) => {
            is_bound_to_configured_address(listen_address, named_address)
        }
        RemoteListenSetting::Unset | RemoteListenSetting::Invalid { .. } => false,
    }
}

/// Serve one notice of the watch numbered `watch_number`. A notice of another
/// watch than the running one changes nothing.
///
/// [`AddressNotice::WatchEnded`] is logged and kept as the error of the watch.
/// It and [`AddressNotice::AddressRemoved`] close an open port, and
/// [`update_remote_port`] opens it again when the machine has the address.
pub(super) fn serve_address_notice(
    remote_state: &mut RemoteState,
    config_directory: Option<&Path>,
    watch_number: u64,
    address_notice: AddressNotice,
    executable_watch: &Arc<ExecutableWatch>,
    router_events_sender: &Sender<RouterEvent>,
) {
    match &remote_state.address_watch_state {
        AddressWatchState::Running {
            watch_number: running_watch_number,
            ..
        } if *running_watch_number == watch_number => {}
        _ => return,
    }
    let is_address_lost = match address_notice {
        AddressNotice::AddressesChanged => false,
        AddressNotice::AddressRemoved => true,
        AddressNotice::WatchEnded { watch_error } => {
            tracing::warn!(
                %watch_error,
                "the address notices ended; the remote port does not follow its address"
            );
            remote_state.address_watch_state = AddressWatchState::Failed { watch_error };
            true
        }
    };
    update_remote_port(
        remote_state,
        config_directory,
        is_address_lost,
        executable_watch,
        router_events_sender,
    );
}

/// Bring the remote port to the state of its address.
///
/// 1. An open port closes when `is_address_lost` holds, or when the machine does
///    not have its address. The connections accepted before go on.
/// 2. A closed port opens when the `koshi.kdl` in `config_directory` names its
///    address, the machine has that address, and the port can be taken. It
///    stays closed while a restart is due.
///
/// A port that is off stays off. Each change of state is logged.
pub(super) fn update_remote_port(
    remote_state: &mut RemoteState,
    config_directory: Option<&Path>,
    is_address_lost: bool,
    executable_watch: &Arc<ExecutableWatch>,
    router_events_sender: &Sender<RouterEvent>,
) {
    if let RemotePortState::Open(serving_listener) = &remote_state.remote_port_state {
        let listen_address = serving_listener.listen_address;
        if is_address_lost || !is_address_usable(listen_address) {
            remote_state.remote_port_state = RemotePortState::Closed {
                listen_address,
                closed_reason: RemotePortClosedReason::AddressAbsent,
            };
            tracing::info!("the remote port on {listen_address} closed: its address changed");
        }
    }
    let RemotePortState::Closed {
        listen_address,
        closed_reason: previous_reason,
    } = &remote_state.remote_port_state
    else {
        return;
    };
    let listen_address = *listen_address;
    let Some(data_directory) = &remote_state.data_directory else {
        return;
    };
    if hold_restart(remote_state).is_none() {
        return;
    }
    let next_state = if does_config_name_address(config_directory, listen_address) {
        open_or_close_remote_port(
            remote_state,
            data_directory,
            listen_address,
            executable_watch,
            router_events_sender,
        )
    } else {
        RemotePortState::Closed {
            listen_address,
            closed_reason: RemotePortClosedReason::AddressNotNamed,
        }
    };
    match &next_state {
        RemotePortState::Open(_) => {
            tracing::info!("the remote port is open on {listen_address}");
        }
        RemotePortState::Closed { closed_reason, .. } if closed_reason != previous_reason => {
            tracing::warn!("{}", closed_reason.format_with_address(listen_address));
        }
        RemotePortState::Closed { .. } | RemotePortState::Off { .. } => {}
    }
    remote_state.remote_port_state = next_state;
}
