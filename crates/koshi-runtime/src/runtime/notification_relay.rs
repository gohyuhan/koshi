//! Relay of the desktop notifications a pane's program sends to the
//! receiving terminal of the pane: the same notification as host-write
//! bytes the terminal shows as a system notification.
//!
//! [`Server::relay_program_notification`] runs for every finished program
//! notification, watched pane or not. It picks the receiving terminal by
//! the shared picker ([`Server::pick_receiving_client`]) with the
//! notification check ([`Server::find_notification_block`]) and queues the
//! sequence bytes on that terminal. [`Server::relay_notification_withdrawal`]
//! runs for every withdrawal. It goes to every attached terminal whose
//! origin can receive a relayed notification. At most one notification and
//! one withdrawal per pane per second reach the relay. A refusal drops the
//! notification.

use std::time::{Duration, Instant, SystemTime};

use koshi_core::client::ClientOrigin;
use koshi_core::ids::{ClientId, PaneId, SessionId};
use koshi_ipc::bytes::format_hex;
use koshi_ipc::protocol::ViewerConsent;
use koshi_terminal::state::NotificationSequence;
use sha2::{Digest, Sha256};

use crate::runtime::bus::HostWrite;
use crate::runtime::command::download_offer::PickRefusal;
use crate::server::Server;

/// The read instants of the last program notification and the last
/// withdrawal of one pane that reached the relay.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct NotificationRelayWindows {
    /// The read instant of the pane's last notification that reached the
    /// relay, relayed or not, or `None` before the first.
    last_notification_read_instant: Option<Instant>,
    /// The read instant of the pane's last withdrawal that reached the
    /// relay, relayed or not, or `None` before the first.
    last_withdrawal_read_instant: Option<Instant>,
}

/// Why a terminal does not get a program's notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotificationBlock {
    /// The terminal's grant reaches one session only.
    OneSessionToken,
    /// The terminal runs under another account on this machine.
    OtherAccount,
    /// The terminal's person turned system notifications off.
    SystemNotificationsOff,
    /// The terminal is on another machine and its person did not allow this
    /// server to act on that machine.
    RemoteActionsNotAllowed,
}

/// The least time between two program notifications of one pane that reach
/// the relay, and between two withdrawals: one second.
const RELAY_WINDOW_DURATION: Duration = Duration::from_secs(1);

impl Server {
    /// Relay the program notification of `pane_id` to its receiving
    /// terminal. `title`, `body` and `notification_id` are the sanitized
    /// fields of the finished notification; `read_instant` and `read_at`
    /// are its read times. A notification inside one second of the pane's
    /// previous notification, relayed or refused, is dropped. A refused
    /// terminal or a refused host write drops it with one debug line.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn relay_program_notification(
        &mut self,
        pane_id: PaneId,
        title: &Option<String>,
        body: &str,
        notification_id: &Option<String>,
        notification_sequence: NotificationSequence,
        read_instant: Instant,
        read_at: SystemTime,
    ) {
        {
            let windows = self
                .notification_relay_windows_by_pane_id
                .entry(pane_id)
                .or_default();
            if !is_relay_allowed(windows.last_notification_read_instant, read_instant) {
                return;
            }
            windows.last_notification_read_instant = Some(read_instant);
        }
        let client_id = match self.pick_notification_receiving_client(pane_id) {
            Ok(client_id) => client_id,
            Err(block_reason_text) => {
                tracing::debug!(%pane_id, %block_reason_text, "program notification not relayed");
                return;
            }
        };
        let Some(session_id) = self
            .get_session_for_pane(pane_id)
            .map(|session| session.session_id)
        else {
            return;
        };
        let host_write_bytes = build_notification_host_write_bytes(
            session_id,
            pane_id,
            title,
            body,
            notification_id,
            notification_sequence,
            read_at,
        );
        if !self.queue_host_write(
            client_id,
            HostWrite::ProgramNotification { host_write_bytes },
        ) {
            tracing::debug!(%pane_id, %client_id, "program notification host write refused");
        }
    }

    /// Relay the withdrawal `notification_id` of `pane_id` to every attached
    /// terminal of the pane's session whose origin can receive a relayed
    /// notification: a terminal of the account that runs the session on this
    /// machine, and a terminal on another machine whose grant reaches the
    /// whole machine. Its consent is not read. A withdrawal inside the pane's
    /// withdrawal window after its previous withdrawal is dropped. A refused
    /// host write drops the close for that terminal with one debug line.
    pub(crate) fn relay_notification_withdrawal(
        &mut self,
        pane_id: PaneId,
        notification_id: &str,
        read_instant: Instant,
    ) {
        {
            let windows = self
                .notification_relay_windows_by_pane_id
                .entry(pane_id)
                .or_default();
            if !is_relay_allowed(windows.last_withdrawal_read_instant, read_instant) {
                return;
            }
            windows.last_withdrawal_read_instant = Some(read_instant);
        }
        let Some(session) = self.get_session_for_pane(pane_id) else {
            return;
        };
        let session_id = session.session_id;
        let receiving_client_ids: Vec<ClientId> = session
            .clients
            .list_attached_clients()
            .filter(|client| {
                !matches!(
                    self.find_notification_block(client.get_client_id(), client.get_origin()),
                    Some(NotificationBlock::OtherAccount | NotificationBlock::OneSessionToken)
                )
            })
            .map(|client| client.get_client_id())
            .collect();
        let host_write = HostWrite::ProgramNotification {
            host_write_bytes: build_notification_withdrawal_bytes(
                session_id,
                pane_id,
                notification_id,
            ),
        };
        for client_id in receiving_client_ids {
            if !self.queue_host_write(client_id, host_write.clone()) {
                tracing::debug!(%pane_id, %client_id, "program notification withdrawal host write refused");
            }
        }
    }

    /// The receiving terminal of `pane_id` for a program notification, or
    /// the text naming why no terminal gets it.
    fn pick_notification_receiving_client(&self, pane_id: PaneId) -> Result<ClientId, String> {
        match self.pick_receiving_client(pane_id, None, |client_id, client_origin| {
            self.find_notification_block(client_id, client_origin)
        }) {
            Ok((client_id, _client_origin)) => Ok(client_id),
            Err(PickRefusal::LastTypistBlocked { block_reason, .. }) => {
                Err(format!("{block_reason:?}"))
            }
            Err(PickRefusal::NamedClientBlocked { block_reason, .. }) => {
                Err(format!("{block_reason:?}"))
            }
            Err(PickRefusal::SeveralClientsCanReceive { .. }) => {
                Err("several terminals".to_string())
            }
            Err(PickRefusal::NoClientCanReceive | PickRefusal::NamedClientNotAttached { .. }) => {
                Err("no terminal".to_string())
            }
        }
    }

    /// Why the terminal `client_id` of origin `client_origin` does not get a
    /// program notification, or `None` when it does. A client with no
    /// consent record reads as all-false consent. A terminal of the account
    /// that runs the session on this machine needs system notifications on;
    /// a terminal on another machine whose grant reaches the whole machine
    /// needs system notifications on and machine actions allowed.
    fn find_notification_block(
        &self,
        client_id: ClientId,
        client_origin: ClientOrigin,
    ) -> Option<NotificationBlock> {
        let viewer_consent = self
            .viewer_consent_by_client_id
            .get(&client_id)
            .copied()
            .unwrap_or(ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            });
        match client_origin {
            ClientOrigin::Local {
                is_same_user: false,
            } => Some(NotificationBlock::OtherAccount),
            ClientOrigin::Remote {
                has_whole_machine_grant: false,
            } => Some(NotificationBlock::OneSessionToken),
            ClientOrigin::Local { is_same_user: true } => {
                if viewer_consent.should_show_system_notifications {
                    None
                } else {
                    Some(NotificationBlock::SystemNotificationsOff)
                }
            }
            ClientOrigin::Remote {
                has_whole_machine_grant: true,
            } => {
                if !viewer_consent.should_show_system_notifications {
                    Some(NotificationBlock::SystemNotificationsOff)
                } else if viewer_consent.can_server_act_on_viewer {
                    None
                } else {
                    Some(NotificationBlock::RemoteActionsNotAllowed)
                }
            }
        }
    }
}

/// Whether a notification read at `read_instant` reaches the relay after
/// the previous one read at `last_read_instant`: at most one per
/// [`RELAY_WINDOW_DURATION`].
fn is_relay_allowed(last_read_instant: Option<Instant>, read_instant: Instant) -> bool {
    last_read_instant.is_none_or(|last_read_instant| {
        read_instant.saturating_duration_since(last_read_instant) >= RELAY_WINDOW_DURATION
    })
}

/// The host-write bytes of a program notification, in the sequence form of
/// `notification_sequence`, every sequence ending with `ESC \`.
///
/// Example: `Osc777`, title `Some("Build")` and body `"done"` give
/// `ESC ] 777 ; notify ; Build ; done ESC \`.
fn build_notification_host_write_bytes(
    session_id: SessionId,
    pane_id: PaneId,
    title: &Option<String>,
    body: &str,
    notification_id: &Option<String>,
    notification_sequence: NotificationSequence,
    read_at: SystemTime,
) -> Vec<u8> {
    let notification_text = match notification_sequence {
        NotificationSequence::Osc9 => format!("\x1b]9;{body}\x1b\\"),
        NotificationSequence::Osc777 => {
            format!(
                "\x1b]777;notify;{};{body}\x1b\\",
                title.as_deref().unwrap_or("")
            )
        }
        NotificationSequence::Osc99 => {
            let relay_id = build_osc99_relay_id(session_id, pane_id, notification_id, read_at);
            match (title, body.is_empty()) {
                (Some(title), false) => format!(
                    "\x1b]99;i={relay_id}:d=0;{title}\x1b\\\x1b]99;i={relay_id}:p=body;{body}\x1b\\"
                ),
                (Some(title), true) => format!("\x1b]99;i={relay_id};{title}\x1b\\"),
                (None, false) => format!("\x1b]99;i={relay_id}:p=body;{body}\x1b\\"),
                (None, true) => format!("\x1b]99;i={relay_id};\x1b\\"),
            }
        }
    };
    notification_text.into_bytes()
}

/// The host-write bytes of a withdrawal of the notification the program
/// named `notification_id` in `pane_id`.
///
/// Example: session `00000000-0000-0000-0000-000000000001`, pane
/// `pane-00000000-0000-0000-0000-000000000002` and id `1` give
/// `ESC ] 99 ; i=koshi-<session uuid>-pane-<pane uuid>-6b86b273ff34fce19d6b804eff5a3f5747ada4eaa22f1d49c01e52ddb7875b4b:p=close ; ESC \`.
fn build_notification_withdrawal_bytes(
    session_id: SessionId,
    pane_id: PaneId,
    notification_id: &str,
) -> Vec<u8> {
    format!(
        "\x1b]99;i={}:p=close;\x1b\\",
        build_program_relay_id(session_id, pane_id, notification_id)
    )
    .into_bytes()
}

/// The relay id of the program id `program_notification_id` in `pane_id`:
/// `koshi-<session uuid>-<pane id>-<SHA-256 of program_notification_id as 64 lowercase hex characters>`.
///
/// Example: program id `1` gives
/// `koshi-<session uuid>-<pane id>-6b86b273ff34fce19d6b804eff5a3f5747ada4eaa22f1d49c01e52ddb7875b4b`.
fn build_program_relay_id(
    session_id: SessionId,
    pane_id: PaneId,
    program_notification_id: &str,
) -> String {
    format!(
        "koshi-{}-{pane_id}-{}",
        session_id.get_uuid(),
        format_hex(&Sha256::digest(program_notification_id.as_bytes()))
    )
}

/// The `i` key of a relayed OSC 99 notification: [`build_program_relay_id`]
/// when the program sent an `i`, else
/// `koshi-<session uuid>-<pane id>-u<read time in nanoseconds since the Unix
/// epoch>`.
fn build_osc99_relay_id(
    session_id: SessionId,
    pane_id: PaneId,
    notification_id: &Option<String>,
    read_at: SystemTime,
) -> String {
    match notification_id {
        Some(program_notification_id) => {
            build_program_relay_id(session_id, pane_id, program_notification_id)
        }
        None => {
            let read_time_nanoseconds = read_at
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            format!(
                "koshi-{}-{pane_id}-u{read_time_nanoseconds}",
                session_id.get_uuid()
            )
        }
    }
}

#[cfg(test)]
mod tests;
