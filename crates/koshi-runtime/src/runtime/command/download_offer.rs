//! Pane downloads: the files that `koshi download` names in a pane, offered to
//! one attached terminal of the session.
//!
//! A `koshi download` connection hands the dispatcher an offer
//! (`Server::offer_download`). The dispatcher picks the receiving terminal,
//! puts one [`Delivery::DownloadOffered`](koshi_renderer::snapshot::Delivery::DownloadOffered)
//! on that terminal's queue, and keeps the offer until it ends:
//!
//! - the terminal saved every file, or the transfer failed: the
//!   `koshi download` connection reads `Saved` or `Failed`;
//! - the terminal declined it: `Declined`;
//! - the terminal left the session: `ReceiverLeft`. A terminal whose link
//!   dropped has not left while the view it left stands
//!   ([`SavedViewStore`](crate::runtime::saved_view::SavedViewStore)) and
//!   the grant that admitted it stands: the `koshi download` connection reads
//!   `ReceiverAway`, and the client that takes that view back takes the offer
//!   too (`ReceiverReturned`). The offer ends with `ReceiverLeft` once that
//!   view stops standing untaken, or that grant expires or is revoked;
//! - the `koshi download` connection ended: the terminal reads
//!   [`Delivery::DownloadOfferWithdrawn`](koshi_renderer::snapshot::Delivery::DownloadOfferWithdrawn);
//! - a session restart kept the offer, and no `koshi download` bound to it
//!   again within [`RESTART_WINDOW_DURATION`]: the terminal reads
//!   `DownloadOfferWithdrawn`.
//!
//! An offer that a restart kept and that ends before a `koshi download` binds
//! to it again keeps its last update until its rebind deadline. A
//! `koshi download` that binds in that time reads that update.
//!
//! While the offer lives, the terminal opens its download on a transfer
//! connection (`Server::open_download`), and that connection reports how it
//! ended (`Server::end_download_transfer`).

use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Instant, SystemTime};

use koshi_core::client::ClientOrigin;
use koshi_core::download_offer::DownloadOfferSummary;
use koshi_core::ids::{ClientId, PaneId};
use koshi_ipc::endpoint::RESTART_WINDOW_DURATION;
use koshi_ipc::protocol::{ConnectionToken, IpcErrorCode, IpcErrorPayload, IpcResult};
use koshi_ipc::transfer::{
    DownloadOfferUpdate, DownloadRefusal, ReceiveBlock, TransferFailure, TransferId, TransferStop,
};
use koshi_renderer::snapshot::DownloadOfferDelivery;
use serde::{Deserialize, Serialize};

use crate::ipc_server::SESSION_RESTARTING_MESSAGE;
use crate::runtime::event::SessionEnding;
use crate::server::Server;
use crate::transfer_inventory::TransferInventory;

/// The pane downloads of the session, keyed by download id.
#[derive(Debug, Default)]
pub(crate) struct DownloadOffers {
    /// Each live offer, by its download id.
    offer_by_download_id: HashMap<TransferId, DownloadOffer>,
    /// The last update of each offer that a restart kept and that ended while
    /// no `koshi download` was bound to it, with the instant it is dropped.
    ended_offer_by_download_id: HashMap<TransferId, EndedOffer>,
}

/// The grant that admitted a terminal on another machine, as the router's
/// Hello names it ([`RemoteCaller`](koshi_ipc::protocol::RemoteCaller)).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteGrant {
    /// The hash of the grant's secret, as the token store keeps it: 64
    /// lowercase hex characters.
    pub grant_token_hash: String,
    /// When the grant stops standing, or `None` while nothing ends it: its
    /// expiry, or the moment the session read that the router revoked it,
    /// whichever comes first.
    pub grant_ends_at: Option<SystemTime>,
}

impl RemoteGrant {
    /// Whether the grant stands at `observed_time`: it has no end, or its
    /// end is after `observed_time`.
    fn is_standing_at(&self, observed_time: SystemTime) -> bool {
        self.grant_ends_at
            .is_none_or(|grant_ends_at| grant_ends_at > observed_time)
    }

    /// End the grant at `ended_at`, unless it already ends before it.
    fn end_grant_at(&mut self, ended_at: SystemTime) {
        let grant_ends_at = match self.grant_ends_at {
            Some(grant_ends_at) => grant_ends_at.min(ended_at),
            None => ended_at,
        };
        self.grant_ends_at = Some(grant_ends_at);
    }
}

/// What the router's Hello said about one attached client from another
/// machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAttachment {
    /// The transfer ticket the router minted for the attach
    /// ([`RemoteCaller::transfer_ticket`](koshi_ipc::protocol::RemoteCaller::transfer_ticket)),
    /// or `None` when the Hello carried none.
    pub transfer_ticket: Option<ConnectionToken>,
    /// The grant that admitted the client.
    pub remote_grant: RemoteGrant,
}

/// One live offer.
#[derive(Debug)]
struct DownloadOffer {
    /// The terminal the offer was made to.
    receiving_client_id: ClientId,
    /// The grant that admitted that terminal. The offer waits for a terminal
    /// whose link dropped only while this grant stands.
    receiving_grant: RemoteGrant,
    /// What the session calls that terminal, such as `alice (laptop)`: its
    /// label when the offer was made to it.
    receiving_client_label: String,
    /// The absolute paths `koshi download` named, in its order.
    source_paths: Vec<String>,
    /// What the offer holds.
    offer_summary: DownloadOfferSummary,
    /// The files the paths held when a `koshi download` last bound to the
    /// offer, or `None` for an offer a restart kept that no
    /// `koshi download` bound to since.
    transfer_inventory: Option<Arc<TransferInventory>>,
    /// The `koshi download` connection the offer reports to. The transfer
    /// connection that sends the offer's bytes holds it too, and reports
    /// progress through it.
    offer_binding: SharedOfferBinding,
    /// Stopped once the offer ends, or once another transfer connection takes
    /// over: the transfer connection that sends its bytes stops, and closes
    /// in both directions ([`TransferStop::stop`]). Each transfer connection
    /// that takes over gets a new one.
    transfer_stop: Arc<TransferStop>,
    /// The number of the transfer connection that sends the offer's bytes,
    /// or `None` while none sends them.
    transfer_connection_number: Option<u64>,
}

/// An offer that a restart kept and that ended while no `koshi download` was
/// bound to it.
#[derive(Debug)]
struct EndedOffer {
    /// What the session called the terminal the offer was made to.
    receiving_client_label: String,
    /// The update the offer ended with.
    last_update: DownloadOfferUpdate,
    /// The sum of the byte counts of every file the offer held.
    total_byte_count: u64,
    /// The instant the record is dropped.
    rebind_deadline: Instant,
}

/// Where an offer reports to.
#[derive(Debug)]
pub enum OfferBinding {
    /// A `koshi download` connection is bound.
    Bound {
        /// The number the connection drew for this binding
        /// ([`DownloadOfferRequest::offer_binding_id`]).
        offer_binding_id: u64,
        /// Where the offer's updates go to the connection.
        update_sender: Sender<DownloadOfferUpdate>,
        /// The latest held byte count the connection has not written yet.
        pending_progress: PendingOfferProgress,
    },
    /// A restart kept the offer, and no `koshi download` bound to it since.
    /// The offer ends at `rebind_deadline` unless one binds.
    AwaitingRebind {
        /// When the offer ends.
        rebind_deadline: Instant,
    },
}

/// An offer's binding, shared by the dispatcher and the transfer connection
/// that sends the offer's bytes.
#[derive(Debug, Clone)]
pub struct SharedOfferBinding(Arc<Mutex<OfferBinding>>);

impl SharedOfferBinding {
    /// A binding that starts as `offer_binding`.
    fn from_binding(offer_binding: OfferBinding) -> Self {
        SharedOfferBinding(Arc::new(Mutex::new(offer_binding)))
    }

    /// The binding, locked. A poisoned lock still hands the binding back: no
    /// write to it can stop half done.
    fn lock_binding(&self) -> MutexGuard<'_, OfferBinding> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Send `download_offer_update` to the bound `koshi download`
    /// connection. An offer that awaits a rebind sends nothing, and a
    /// connection that is gone dropped its receiver.
    ///
    /// A `Progress` becomes the binding's pending count
    /// ([`PendingOfferProgress`]), and goes on the channel only when no count
    /// was pending. Example: `Progress 3` then `Progress 5`, sent before the
    /// connection takes the pending count, put one `Progress 3` on the
    /// channel, and leave `5` pending.
    pub fn send_update(&self, download_offer_update: DownloadOfferUpdate) {
        let OfferBinding::Bound {
            update_sender,
            pending_progress,
            ..
        } = &*self.lock_binding()
        else {
            return;
        };
        if let DownloadOfferUpdate::Progress { held_byte_count } = download_offer_update {
            if !pending_progress.replace_held_byte_count(held_byte_count) {
                return;
            }
        }
        let _ = update_sender.send(download_offer_update);
    }

    /// The rebind deadline of an offer that awaits a rebind, or `None`.
    fn find_rebind_deadline(&self) -> Option<Instant> {
        match &*self.lock_binding() {
            OfferBinding::Bound { .. } => None,
            OfferBinding::AwaitingRebind { rebind_deadline } => Some(*rebind_deadline),
        }
    }
}

/// The latest held byte count of an offer that its `koshi download`
/// connection has not written yet, shared by the offer's binding and that
/// connection.
#[derive(Debug, Clone, Default)]
pub struct PendingOfferProgress(Arc<Mutex<Option<u64>>>);

impl PendingOfferProgress {
    /// The pending count, locked. A poisoned lock still hands the count back:
    /// no write to it can stop half done.
    fn lock_held_byte_count(&self) -> MutexGuard<'_, Option<u64>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Make `held_byte_count` the pending count. Returns `true` when no count
    /// was pending.
    fn replace_held_byte_count(&self, held_byte_count: u64) -> bool {
        self.lock_held_byte_count()
            .replace(held_byte_count)
            .is_none()
    }

    /// Take the pending count, leaving none, or `None` when none is pending.
    pub fn take_held_byte_count(&self) -> Option<u64> {
        self.lock_held_byte_count().take()
    }
}

/// What a `koshi download` connection hands the dispatcher for one
/// `OfferDownload`.
#[derive(Debug, Clone)]
pub struct DownloadOfferRequest {
    /// The id the caller made for the offer.
    pub download_id: TransferId,
    /// The pane the caller runs in.
    pub pane_id: PaneId,
    /// The absolute paths the caller named.
    pub source_paths: Vec<String>,
    /// The terminal `--client` names, or `None`.
    pub receiving_client_id: Option<ClientId>,
    /// The files the paths hold.
    pub transfer_inventory: Arc<TransferInventory>,
    /// What the offer holds.
    pub offer_summary: DownloadOfferSummary,
    /// The number the connection drew for this binding. A withdrawal names it,
    /// and a withdrawal under another number changes nothing.
    pub offer_binding_id: u64,
    /// Where the offer's updates go.
    pub update_sender: Sender<DownloadOfferUpdate>,
    /// The latest held byte count the connection has not written yet.
    pub pending_progress: PendingOfferProgress,
    /// Where the answer goes: `DownloadOffered`, `DownloadAlreadyHere`,
    /// `DownloadRefused`, or the refusal of a session that restarts or ends.
    pub response_sender: Sender<IpcResult>,
}

/// What a transfer connection gets for an `OpenDownload` the dispatcher took.
#[derive(Debug, Clone)]
pub struct OpenedDownload {
    /// The absolute paths `koshi download` named.
    pub source_paths: Vec<String>,
    /// The files the paths held, or `None` when the connection walks the
    /// paths itself: an offer a restart kept that no `koshi download` bound
    /// to since.
    pub transfer_inventory: Option<Arc<TransferInventory>>,
    /// Where progress goes to the `koshi download` connection.
    pub offer_binding: SharedOfferBinding,
    /// Stopped once the offer ends, or once another transfer connection takes
    /// over.
    pub transfer_stop: Arc<TransferStop>,
}

/// How one transfer connection's sending of an offer's bytes ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadTransferEnd {
    /// The terminal saved every file under `saved_names`.
    Saved {
        /// The name each top-level entry took.
        saved_names: Vec<String>,
    },
    /// The transfer failed.
    Failed {
        /// Why it failed.
        transfer_failure: TransferFailure,
    },
    /// The connection ended. The terminal opens the download again.
    LinkEnded,
    /// The offer ended, and the connection stopped.
    Stopped,
}

/// One offer as an image swap carries it: the next image keeps it until a
/// `koshi download` binds to it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarriedDownloadOffer {
    /// The id of the offer.
    pub download_id: TransferId,
    /// The terminal the offer was made to.
    pub receiving_client_id: ClientId,
    /// The grant that admitted that terminal.
    pub receiving_grant: RemoteGrant,
    /// What the session calls that terminal, such as `alice (laptop)`.
    pub receiving_client_label: String,
    /// The absolute paths `koshi download` named.
    pub source_paths: Vec<String>,
    /// What the offer holds.
    pub offer_summary: DownloadOfferSummary,
}

/// The terminal an offer goes to, as [`Server::pick_receiving_client`]
/// picks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReceivingClient {
    /// A terminal on another machine whose grant reaches the whole machine.
    Remote(ClientId),
    /// A terminal of the account that runs the session, on this machine: it
    /// reads the files where they are.
    HostAccount,
}

/// Why [`Server::pick_receiving_client`] gives no terminal, with the reason
/// type `BlockReason` the caller's check returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PickRefusal<BlockReason> {
    /// The named client is not held by the session of the pane.
    NamedClientNotAttached {
        /// The named client.
        client_id: ClientId,
    },
    /// The named client cannot receive, for `block_reason`.
    NamedClientBlocked {
        /// The named client.
        client_id: ClientId,
        /// Why the client cannot receive.
        block_reason: BlockReason,
    },
    /// The last typist of the pane cannot receive, for `block_reason`.
    LastTypistBlocked {
        /// The last typist.
        client_id: ClientId,
        /// Why the client cannot receive.
        block_reason: BlockReason,
    },
    /// Several attached clients can receive, in client id order.
    SeveralClientsCanReceive {
        /// The clients that can receive.
        client_ids: Vec<ClientId>,
    },
    /// No attached client can receive, or no session holds the pane.
    NoClientCanReceive,
}

impl DownloadOffers {
    /// The earliest rebind deadline of an offer a restart kept, live or
    /// ended, or `None`.
    pub(crate) fn find_earliest_rebind_deadline(&self) -> Option<Instant> {
        let live_deadlines = self
            .offer_by_download_id
            .values()
            .filter_map(|download_offer| download_offer.offer_binding.find_rebind_deadline());
        let ended_deadlines = self
            .ended_offer_by_download_id
            .values()
            .map(|ended_offer| ended_offer.rebind_deadline);
        live_deadlines.chain(ended_deadlines).min()
    }
}

/// Why a terminal of origin `client_origin` cannot receive a pane download,
/// or `None` when it can: a terminal on another machine whose grant reaches
/// the whole machine, and a terminal of the account that runs the session.
fn find_receive_block(client_origin: ClientOrigin) -> Option<ReceiveBlock> {
    match client_origin {
        ClientOrigin::Remote {
            has_whole_machine_grant: true,
        }
        | ClientOrigin::Local { is_same_user: true } => None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        } => Some(ReceiveBlock::OneSessionToken),
        ClientOrigin::Local {
            is_same_user: false,
        } => Some(ReceiveBlock::OtherAccount),
    }
}

/// The receiving terminal for the client `client_id` of origin
/// `client_origin`, which can receive.
fn build_receiving_client(client_id: ClientId, client_origin: ClientOrigin) -> ReceivingClient {
    if client_origin == (ClientOrigin::Local { is_same_user: true }) {
        ReceivingClient::HostAccount
    } else {
        ReceivingClient::Remote(client_id)
    }
}

impl Server {
    /// Take one offer of `koshi download`, and send the answer into
    /// `download_offer_request.response_sender`:
    ///
    /// 1. A session that told its clients it restarts answers the
    ///    [`IpcErrorCode::Restarting`] refusal, and one that ends answers
    ///    [`IpcErrorCode::RequestFailed`] `session is stopping`.
    /// 2. An offer of the same id that a restart kept binds to this
    ///    connection, takes its files, and answers `DownloadOffered`. The
    ///    connection reads `Accepted` at once when the offer's transfer runs.
    ///    One that ended since answers `DownloadOffered`, and the connection
    ///    reads the update it ended with. An offer of the same id that a
    ///    connection is bound to answers [`DownloadRefusal::AlreadyRunning`].
    /// 3. The receiving terminal, as [`Self::pick_receiving_client`] states.
    ///    A terminal of the account that runs the session answers
    ///    `DownloadAlreadyHere`.
    /// 4. [`Delivery::DownloadOffered`](koshi_renderer::snapshot::Delivery::DownloadOffered)
    ///    goes on that terminal's queue. A terminal whose queue is full, or
    ///    whose subscriber is desynced, reads the offer in its next resync
    ///    snapshot. A terminal with no subscriber answers
    ///    [`DownloadRefusal::ClientNotReading`].
    /// 5. The offer is kept, and the answer is `DownloadOffered` with the
    ///    terminal's label.
    pub(crate) fn offer_download(&mut self, download_offer_request: DownloadOfferRequest) {
        let response_sender = download_offer_request.response_sender.clone();
        let answer_result = self.take_download_offer(download_offer_request);
        let _ = response_sender.send(answer_result);
    }

    /// The answer of [`Self::offer_download`], with the offer kept when the
    /// answer is `DownloadOffered`.
    fn take_download_offer(&mut self, download_offer_request: DownloadOfferRequest) -> IpcResult {
        match self.event_bus.get_ending_notice().get_session_ending() {
            Some(SessionEnding::Restarting) => {
                return IpcResult::Error(IpcErrorPayload {
                    code: IpcErrorCode::Restarting,
                    message: SESSION_RESTARTING_MESSAGE.to_owned(),
                });
            }
            Some(SessionEnding::Quit) => {
                return IpcResult::Error(IpcErrorPayload {
                    code: IpcErrorCode::RequestFailed,
                    message: "session is stopping".to_owned(),
                });
            }
            None => {}
        }
        let download_id = download_offer_request.download_id;
        if let Some(rebind_answer) = self.rebind_download_offer(&download_offer_request) {
            return rebind_answer;
        }
        let receiving_client_id = match self.pick_receiving_client(
            download_offer_request.pane_id,
            download_offer_request.receiving_client_id,
            |_client_id, client_origin| find_receive_block(client_origin),
        ) {
            Ok((receiving_client_id, receiving_client_origin)) => {
                match build_receiving_client(receiving_client_id, receiving_client_origin) {
                    ReceivingClient::Remote(receiving_client_id) => receiving_client_id,
                    ReceivingClient::HostAccount => return IpcResult::DownloadAlreadyHere,
                }
            }
            Err(pick_refusal) => {
                return IpcResult::DownloadRefused {
                    download_refusal: match pick_refusal {
                        PickRefusal::NamedClientNotAttached { client_id } => {
                            DownloadRefusal::ClientNotAttached {
                                client_id: client_id.to_string(),
                            }
                        }
                        PickRefusal::NamedClientBlocked {
                            client_id,
                            block_reason,
                        } => DownloadRefusal::NamedClientCannotReceive {
                            client_label: self.format_client_label(client_id),
                            receive_block: block_reason,
                        },
                        PickRefusal::LastTypistBlocked {
                            client_id,
                            block_reason,
                        } => DownloadRefusal::LastTypistCannotReceive {
                            client_label: self.format_client_label(client_id),
                            receive_block: block_reason,
                        },
                        PickRefusal::SeveralClientsCanReceive { client_ids } => {
                            DownloadRefusal::SeveralClientsCanReceive {
                                client_labels: client_ids
                                    .iter()
                                    .map(|client_id| self.format_client_label(*client_id))
                                    .collect(),
                            }
                        }
                        PickRefusal::NoClientCanReceive => DownloadRefusal::NoClientCanReceive,
                    },
                };
            }
        };
        let Some(receiving_grant) = self
            .remote_attachment_by_client_id
            .get(&receiving_client_id)
            .map(|remote_attachment| remote_attachment.remote_grant.clone())
        else {
            return IpcResult::DownloadRefused {
                download_refusal: DownloadRefusal::ClientNotReading {
                    client_id: receiving_client_id.to_string(),
                },
            };
        };
        let is_offer_queued = self
            .find_subscriber_id_by_client_id(receiving_client_id)
            .is_some_and(|subscriber_id| {
                self.event_bus.send_download_offer(
                    subscriber_id,
                    download_id,
                    download_offer_request.offer_summary.clone(),
                )
            });
        let total_byte_count = download_offer_request.offer_summary.total_byte_count;
        if !is_offer_queued {
            return IpcResult::DownloadRefused {
                download_refusal: DownloadRefusal::ClientNotReading {
                    client_id: receiving_client_id.to_string(),
                },
            };
        }
        let receiving_client_label = self.format_client_label(receiving_client_id);
        self.download_offers.offer_by_download_id.insert(
            download_id,
            DownloadOffer {
                receiving_client_id,
                receiving_grant,
                receiving_client_label: receiving_client_label.clone(),
                source_paths: download_offer_request.source_paths,
                offer_summary: download_offer_request.offer_summary,
                transfer_inventory: Some(download_offer_request.transfer_inventory),
                offer_binding: SharedOfferBinding::from_binding(OfferBinding::Bound {
                    offer_binding_id: download_offer_request.offer_binding_id,
                    update_sender: download_offer_request.update_sender,
                    pending_progress: download_offer_request.pending_progress,
                }),
                transfer_stop: Arc::new(TransferStop::default()),
                transfer_connection_number: None,
            },
        );
        IpcResult::DownloadOffered {
            receiving_client_label,
            total_byte_count,
        }
    }

    /// The answer to an `OfferDownload` whose id names an offer the session
    /// holds, as step 2 of [`Self::offer_download`] states, or `None` for a
    /// new id.
    fn rebind_download_offer(
        &mut self,
        download_offer_request: &DownloadOfferRequest,
    ) -> Option<IpcResult> {
        let download_id = download_offer_request.download_id;
        if let Some(ended_offer) = self
            .download_offers
            .ended_offer_by_download_id
            .remove(&download_id)
        {
            let _ = download_offer_request
                .update_sender
                .send(ended_offer.last_update.clone());
            return Some(IpcResult::DownloadOffered {
                receiving_client_label: ended_offer.receiving_client_label,
                total_byte_count: ended_offer.total_byte_count,
            });
        }
        let is_receiver_away = self
            .download_offers
            .offer_by_download_id
            .get(&download_id)
            .is_some_and(|download_offer| {
                self.get_session_for_client(download_offer.receiving_client_id)
                    .is_none()
            });
        let download_offer = self
            .download_offers
            .offer_by_download_id
            .get_mut(&download_id)?;
        let mut offer_binding = download_offer.offer_binding.lock_binding();
        if let OfferBinding::Bound { .. } = *offer_binding {
            return Some(IpcResult::DownloadRefused {
                download_refusal: DownloadRefusal::AlreadyRunning,
            });
        }
        *offer_binding = OfferBinding::Bound {
            offer_binding_id: download_offer_request.offer_binding_id,
            update_sender: download_offer_request.update_sender.clone(),
            pending_progress: download_offer_request.pending_progress.clone(),
        };
        drop(offer_binding);
        if is_receiver_away {
            download_offer
                .offer_binding
                .send_update(DownloadOfferUpdate::ReceiverAway);
        }
        if download_offer.transfer_connection_number.is_some() {
            download_offer
                .offer_binding
                .send_update(DownloadOfferUpdate::Accepted);
        }
        download_offer.transfer_inventory =
            Some(Arc::clone(&download_offer_request.transfer_inventory));
        Some(IpcResult::DownloadOffered {
            receiving_client_label: download_offer.receiving_client_label.clone(),
            total_byte_count: download_offer.offer_summary.total_byte_count,
        })
    }

    /// The terminal of the pane `pane_id` that gets what the pane sends:
    ///
    /// 1. `named_client_id`, when the caller names one. A client the session
    ///    of the pane does not hold gives
    ///    [`PickRefusal::NamedClientNotAttached`]. One that `find_block`
    ///    refuses gives [`PickRefusal::NamedClientBlocked`].
    /// 2. Else the last typist of the pane (`last_typist_client_id_by_pane_id`),
    ///    when the session of the pane still holds that client. One that
    ///    `find_block` refuses gives [`PickRefusal::LastTypistBlocked`].
    /// 3. Else the only attached client `find_block` does not refuse.
    /// 4. Else [`PickRefusal::SeveralClientsCanReceive`] with their ids in
    ///    client id order, or [`PickRefusal::NoClientCanReceive`] when none
    ///    can, and when no session holds the pane.
    ///
    /// On success it returns the chosen client's id and origin.
    pub(crate) fn pick_receiving_client<BlockReason>(
        &self,
        pane_id: PaneId,
        named_client_id: Option<ClientId>,
        find_block: impl Fn(ClientId, ClientOrigin) -> Option<BlockReason>,
    ) -> Result<(ClientId, ClientOrigin), PickRefusal<BlockReason>> {
        let Some(session) = self.get_session_for_pane(pane_id) else {
            return Err(PickRefusal::NoClientCanReceive);
        };
        if let Some(named_client_id) = named_client_id {
            let Some(named_client) = session.clients.get_client_by_id(named_client_id) else {
                return Err(PickRefusal::NamedClientNotAttached {
                    client_id: named_client_id,
                });
            };
            if let Some(block_reason) = find_block(named_client_id, named_client.get_origin()) {
                return Err(PickRefusal::NamedClientBlocked {
                    client_id: named_client_id,
                    block_reason,
                });
            }
            return Ok((named_client_id, named_client.get_origin()));
        }
        let last_typist_client = self
            .last_typist_client_id_by_pane_id
            .get(&pane_id)
            .and_then(|last_typist_client_id| {
                session.clients.get_client_by_id(*last_typist_client_id)
            });
        if let Some(last_typist_client) = last_typist_client {
            let last_typist_client_id = last_typist_client.get_client_id();
            if let Some(block_reason) =
                find_block(last_typist_client_id, last_typist_client.get_origin())
            {
                return Err(PickRefusal::LastTypistBlocked {
                    client_id: last_typist_client_id,
                    block_reason,
                });
            }
            return Ok((last_typist_client_id, last_typist_client.get_origin()));
        }
        let receiving_clients: Vec<_> = session
            .clients
            .list_attached_clients()
            .filter(|client| find_block(client.get_client_id(), client.get_origin()).is_none())
            .collect();
        match receiving_clients.as_slice() {
            [] => Err(PickRefusal::NoClientCanReceive),
            [only_receiving_client] => Ok((
                only_receiving_client.get_client_id(),
                only_receiving_client.get_origin(),
            )),
            _ => Err(PickRefusal::SeveralClientsCanReceive {
                client_ids: receiving_clients
                    .iter()
                    .map(|client| client.get_client_id())
                    .collect(),
            }),
        }
    }

    /// The label of the client `client_id` as a session of this server holds
    /// it, or its id when no session holds it.
    pub(crate) fn format_client_label(&self, client_id: ClientId) -> String {
        self.get_session_for_client(client_id)
            .and_then(|session| session.clients.get_client_by_id(client_id))
            .map_or_else(
                || client_id.to_string(),
                |client| client.get_label().to_string(),
            )
    }

    /// End the offer `download_id` because the `koshi download` connection
    /// bound under `offer_binding_id` ended: the offer's transfer stops, and
    /// its terminal reads `DownloadOfferWithdrawn`. An offer bound under
    /// another number, and an offer that ended, change nothing.
    pub(crate) fn withdraw_download_offer(
        &mut self,
        download_id: TransferId,
        offer_binding_id: u64,
    ) {
        let is_bound_here = self
            .download_offers
            .offer_by_download_id
            .get(&download_id)
            .is_some_and(|download_offer| {
                matches!(
                    *download_offer.offer_binding.lock_binding(),
                    OfferBinding::Bound { offer_binding_id: bound_id, .. } if bound_id == offer_binding_id
                )
            });
        if is_bound_here {
            self.end_withdrawn_offer(download_id);
        }
    }

    /// Remove the offer `download_id`, stop its transfer, and put
    /// `DownloadOfferWithdrawn` on its terminal's queue.
    fn end_withdrawn_offer(&mut self, download_id: TransferId) {
        let Some(download_offer) = self
            .download_offers
            .offer_by_download_id
            .remove(&download_id)
        else {
            return;
        };
        download_offer.transfer_stop.stop();
        if let Some(subscriber_id) =
            self.find_subscriber_id_by_client_id(download_offer.receiving_client_id)
        {
            self.event_bus
                .send_download_offer_withdrawal(subscriber_id, download_id);
        }
    }

    /// End the offer `download_id` with `last_update`: its transfer stops,
    /// and its `koshi download` connection reads `last_update`. An offer that
    /// awaits a rebind keeps `last_update` until its rebind deadline. An id
    /// no offer holds changes nothing.
    fn end_download_offer(&mut self, download_id: TransferId, last_update: DownloadOfferUpdate) {
        let Some(download_offer) = self
            .download_offers
            .offer_by_download_id
            .remove(&download_id)
        else {
            return;
        };
        download_offer.transfer_stop.stop();
        match download_offer.offer_binding.find_rebind_deadline() {
            Some(rebind_deadline) => {
                self.download_offers.ended_offer_by_download_id.insert(
                    download_id,
                    EndedOffer {
                        receiving_client_label: download_offer.receiving_client_label,
                        last_update,
                        total_byte_count: download_offer.offer_summary.total_byte_count,
                        rebind_deadline,
                    },
                );
            }
            None => download_offer.offer_binding.send_update(last_update),
        }
    }

    /// The terminal `client_id` declined the offer `download_id`: the offer
    /// ends with `Declined` for no `receive_failure`, and with `Failed`
    /// carrying `receive_failure` otherwise. An offer made to another
    /// terminal changes nothing.
    pub(crate) fn decline_download(
        &mut self,
        client_id: ClientId,
        download_id: TransferId,
        receive_failure: Option<TransferFailure>,
    ) {
        let is_made_to_client = self
            .download_offers
            .offer_by_download_id
            .get(&download_id)
            .is_some_and(|download_offer| download_offer.receiving_client_id == client_id);
        if !is_made_to_client {
            return;
        }
        let last_update = match receive_failure {
            None => DownloadOfferUpdate::Declined,
            Some(transfer_failure) => DownloadOfferUpdate::Failed { transfer_failure },
        };
        self.end_download_offer(download_id, last_update);
    }

    /// Open the offer `download_id` for the transfer connection numbered
    /// `connection_number`, whose ticket is `transfer_ticket`. The offer's
    /// `koshi download` connection reads `Accepted`.
    ///
    /// While another transfer connection sends the offer's bytes, this one
    /// takes over: the other one's transfer is stopped, and its connection
    /// closes in both directions ([`TransferStop::stop`]). Its end report
    /// then changes nothing ([`Self::end_download_transfer`]).
    ///
    /// # Errors
    /// [`DownloadRefusal::NotAllowed`] for a ticket no attached client holds,
    /// [`DownloadRefusal::OfferNotFound`] for an id no live offer holds, and
    /// [`DownloadRefusal::OfferForAnotherClient`] for an offer made to
    /// another terminal.
    pub(crate) fn open_download(
        &mut self,
        download_id: TransferId,
        transfer_ticket: &ConnectionToken,
        connection_number: u64,
    ) -> Result<OpenedDownload, DownloadRefusal> {
        let ticket_client_id = self
            .remote_attachment_by_client_id
            .iter()
            .find(|(_, remote_attachment)| {
                remote_attachment.transfer_ticket.as_ref() == Some(transfer_ticket)
            })
            .map(|(client_id, _)| *client_id)
            .ok_or(DownloadRefusal::NotAllowed)?;
        let download_offer = self
            .download_offers
            .offer_by_download_id
            .get_mut(&download_id)
            .ok_or(DownloadRefusal::OfferNotFound)?;
        if download_offer.receiving_client_id != ticket_client_id {
            return Err(DownloadRefusal::OfferForAnotherClient);
        }
        let replaced_connection_number = download_offer
            .transfer_connection_number
            .replace(connection_number);
        if replaced_connection_number.is_some() {
            download_offer.transfer_stop.stop();
            download_offer.transfer_stop = Arc::new(TransferStop::default());
        }
        download_offer
            .offer_binding
            .send_update(DownloadOfferUpdate::Accepted);
        Ok(OpenedDownload {
            source_paths: download_offer.source_paths.clone(),
            transfer_inventory: download_offer.transfer_inventory.clone(),
            offer_binding: download_offer.offer_binding.clone(),
            transfer_stop: Arc::clone(&download_offer.transfer_stop),
        })
    }

    /// Apply how the transfer connection numbered `connection_number` ended
    /// its sending of the offer `download_id`. A save or a failure ends the
    /// offer with `Saved` or `Failed`. An ended connection keeps the offer
    /// for the next `OpenDownload`. A stop changes nothing: the offer
    /// already ended, or another connection took over. A report from a
    /// connection that no longer sends the offer's bytes changes nothing.
    pub(crate) fn end_download_transfer(
        &mut self,
        download_id: TransferId,
        connection_number: u64,
        download_transfer_end: DownloadTransferEnd,
    ) {
        let is_sending_connection = self
            .download_offers
            .offer_by_download_id
            .get(&download_id)
            .is_some_and(|download_offer| {
                download_offer.transfer_connection_number == Some(connection_number)
            });
        if !is_sending_connection {
            return;
        }
        match download_transfer_end {
            DownloadTransferEnd::Saved { saved_names } => {
                self.end_download_offer(download_id, DownloadOfferUpdate::Saved { saved_names });
            }
            DownloadTransferEnd::Failed { transfer_failure } => {
                self.end_download_offer(
                    download_id,
                    DownloadOfferUpdate::Failed { transfer_failure },
                );
            }
            DownloadTransferEnd::LinkEnded => {
                if let Some(download_offer) = self
                    .download_offers
                    .offer_by_download_id
                    .get_mut(&download_id)
                {
                    download_offer.transfer_connection_number = None;
                }
            }
            DownloadTransferEnd::Stopped => {}
        }
    }

    /// End every offer made to `client_id`, which is leaving the session,
    /// with `ReceiverLeft`.
    pub(crate) fn end_departed_client_offers(&mut self, client_id: ClientId) {
        let departed_download_ids: Vec<TransferId> = self
            .download_offers
            .offer_by_download_id
            .iter()
            .filter(|(_, download_offer)| download_offer.receiving_client_id == client_id)
            .map(|(download_id, _)| *download_id)
            .collect();
        for download_id in departed_download_ids {
            self.end_download_offer(download_id, DownloadOfferUpdate::ReceiverLeft);
        }
    }

    /// Tell the `koshi download` of every offer made to `client_id`, whose
    /// link dropped, that the offer waits for it (`ReceiverAway`), when the
    /// offer can still wait at `observed_time`
    /// ([`find_offer_return_deadline`](Self::find_offer_return_deadline)).
    /// An offer that cannot wait sends nothing here: the next
    /// [`end_unreturned_client_offers`](Self::end_unreturned_client_offers)
    /// ends it.
    pub(crate) fn note_departed_client_offers_away(
        &self,
        client_id: ClientId,
        observed_time: SystemTime,
    ) {
        for download_offer in self.download_offers.offer_by_download_id.values() {
            if download_offer.receiving_client_id == client_id
                && self
                    .find_offer_return_deadline(download_offer, observed_time)
                    .is_some()
            {
                download_offer
                    .offer_binding
                    .send_update(DownloadOfferUpdate::ReceiverAway);
            }
        }
    }

    /// Hand every offer made to `departed_client_id` to `client_id`, the
    /// client that took back the view `departed_client_id` left, under
    /// `client_id`'s label. Each offer's `koshi download` reads
    /// `ReceiverReturned` with that label. Every other offer stays where it
    /// is.
    ///
    /// Example: `alice (laptop)` holds the offer of `report.pdf` as client
    /// `2`, its link drops, and it attaches again as client `5` with its
    /// resume token: the offer is client `5`'s, and client `5`'s first resync
    /// snapshot names it.
    pub(crate) fn move_returned_client_offers(
        &mut self,
        departed_client_id: ClientId,
        client_id: ClientId,
    ) {
        let receiving_client_label = self.format_client_label(client_id);
        for download_offer in self.download_offers.offer_by_download_id.values_mut() {
            if download_offer.receiving_client_id == departed_client_id {
                download_offer.receiving_client_id = client_id;
                download_offer
                    .receiving_client_label
                    .clone_from(&receiving_client_label);
                download_offer
                    .offer_binding
                    .send_update(DownloadOfferUpdate::ReceiverReturned {
                        receiving_client_label: receiving_client_label.clone(),
                    });
            }
        }
    }

    /// File `remote_attachment`, what the router's Hello said about the
    /// attached client `client_id`, and give every offer made to that client
    /// its grant.
    pub(crate) fn file_remote_attachment(
        &mut self,
        client_id: ClientId,
        remote_attachment: RemoteAttachment,
    ) {
        for download_offer in self.download_offers.offer_by_download_id.values_mut() {
            if download_offer.receiving_client_id == client_id {
                download_offer.receiving_grant = remote_attachment.remote_grant.clone();
            }
        }
        self.remote_attachment_by_client_id
            .insert(client_id, remote_attachment);
    }

    /// End at `ended_at` every grant whose secret hashes to one of
    /// `grant_token_hashes`: the grant of each attached client it admitted,
    /// and the grant each offer holds for its terminal. An offer made to a
    /// terminal whose link dropped stops waiting for it
    /// ([`end_unreturned_client_offers`](Self::end_unreturned_client_offers)).
    ///
    /// Example: `koshi invite --revoke alice` on this machine ends the grant
    /// that admitted `alice (laptop)`, whose link the revoke closed. The
    /// offer of `report.pdf` made to it ends with `ReceiverLeft` at the end
    /// of the dispatch pass.
    pub(crate) fn end_remote_grants(
        &mut self,
        grant_token_hashes: &[String],
        ended_at: SystemTime,
    ) {
        for remote_attachment in self.remote_attachment_by_client_id.values_mut() {
            if grant_token_hashes.contains(&remote_attachment.remote_grant.grant_token_hash) {
                remote_attachment.remote_grant.end_grant_at(ended_at);
            }
        }
        for download_offer in self.download_offers.offer_by_download_id.values_mut() {
            if grant_token_hashes.contains(&download_offer.receiving_grant.grant_token_hash) {
                download_offer.receiving_grant.end_grant_at(ended_at);
            }
        }
    }

    /// The instant after `observed_time` at which `download_offer` stops
    /// waiting for its terminal: when the view that terminal left stops
    /// standing
    /// ([`SavedViewStore::find_view_expiry_by_client_id`](crate::runtime::saved_view::SavedViewStore::find_view_expiry_by_client_id)),
    /// or when its grant ends, whichever comes first. `None` when no view of
    /// that terminal stands, or its grant ended, at `observed_time`.
    fn find_offer_return_deadline(
        &self,
        download_offer: &DownloadOffer,
        observed_time: SystemTime,
    ) -> Option<SystemTime> {
        if !download_offer.receiving_grant.is_standing_at(observed_time) {
            return None;
        }
        let view_expiry = self
            .saved_view_store
            .find_view_expiry_by_client_id(download_offer.receiving_client_id, observed_time)?;
        match download_offer.receiving_grant.grant_ends_at {
            Some(grant_ends_at) => Some(view_expiry.min(grant_ends_at)),
            None => Some(view_expiry),
        }
    }

    /// At `observed_time`, end with `ReceiverLeft` every live offer made to a
    /// terminal that no session holds and that the offer cannot wait for
    /// ([`find_offer_return_deadline`](Self::find_offer_return_deadline)).
    /// An offer made to an attached terminal, or to a client record a restart
    /// carried, stays.
    pub(crate) fn end_unreturned_client_offers(&mut self, observed_time: SystemTime) {
        let unreturned_download_ids: Vec<TransferId> = self
            .download_offers
            .offer_by_download_id
            .iter()
            .filter(|(_, download_offer)| {
                self.get_session_for_client(download_offer.receiving_client_id)
                    .is_none()
                    && self
                        .find_offer_return_deadline(download_offer, observed_time)
                        .is_none()
            })
            .map(|(download_id, _)| *download_id)
            .collect();
        for download_id in unreturned_download_ids {
            self.end_download_offer(download_id, DownloadOfferUpdate::ReceiverLeft);
        }
    }

    /// The earliest instant after `observed_time` at which a live offer made
    /// to a terminal that no session holds stops waiting for it
    /// ([`find_offer_return_deadline`](Self::find_offer_return_deadline)),
    /// or `None` when no live offer waits for a terminal.
    pub(crate) fn find_earliest_offer_return_deadline(
        &self,
        observed_time: SystemTime,
    ) -> Option<SystemTime> {
        self.download_offers
            .offer_by_download_id
            .values()
            .filter(|download_offer| {
                self.get_session_for_client(download_offer.receiving_client_id)
                    .is_none()
            })
            .filter_map(|download_offer| {
                self.find_offer_return_deadline(download_offer, observed_time)
            })
            .min()
    }

    /// At `current_time`, withdraw every live offer whose rebind deadline is
    /// at or before it, and drop every ended offer whose deadline is.
    pub(crate) fn withdraw_unbound_download_offers(&mut self, current_time: Instant) {
        self.download_offers
            .ended_offer_by_download_id
            .retain(|_, ended_offer| ended_offer.rebind_deadline > current_time);
        let overdue_download_ids: Vec<TransferId> = self
            .download_offers
            .offer_by_download_id
            .iter()
            .filter(|(_, download_offer)| {
                download_offer
                    .offer_binding
                    .find_rebind_deadline()
                    .is_some_and(|rebind_deadline| rebind_deadline <= current_time)
            })
            .map(|(download_id, _)| *download_id)
            .collect();
        for download_id in overdue_download_ids {
            self.end_withdrawn_offer(download_id);
        }
    }

    /// Every live offer made to `client_id`, in download id order, as a
    /// resync snapshot names it.
    pub(crate) fn list_client_download_offers(
        &self,
        client_id: ClientId,
    ) -> Vec<DownloadOfferDelivery> {
        let mut download_offers: Vec<DownloadOfferDelivery> = self
            .download_offers
            .offer_by_download_id
            .iter()
            .filter(|(_, download_offer)| download_offer.receiving_client_id == client_id)
            .map(|(download_id, download_offer)| DownloadOfferDelivery {
                download_id_bytes: download_id.get_bytes(),
                offer_summary: download_offer.offer_summary.clone(),
            })
            .collect();
        download_offers.sort_by_key(|download_offer| download_offer.download_id_bytes);
        download_offers
    }

    /// Every live offer as an image swap carries it, in download id order.
    /// An ended offer is not carried.
    pub fn list_carried_download_offers(&self) -> Vec<CarriedDownloadOffer> {
        let mut carried_download_offers: Vec<CarriedDownloadOffer> = self
            .download_offers
            .offer_by_download_id
            .iter()
            .map(|(download_id, download_offer)| CarriedDownloadOffer {
                download_id: *download_id,
                receiving_client_id: download_offer.receiving_client_id,
                receiving_grant: download_offer.receiving_grant.clone(),
                receiving_client_label: download_offer.receiving_client_label.clone(),
                source_paths: download_offer.source_paths.clone(),
                offer_summary: download_offer.offer_summary.clone(),
            })
            .collect();
        carried_download_offers
            .sort_by_key(|carried_download_offer| carried_download_offer.download_id);
        carried_download_offers
    }

    /// Keep each of `carried_download_offers` awaiting a rebind until
    /// `resumed_at` plus [`RESTART_WINDOW_DURATION`].
    pub(crate) fn restore_download_offers(
        &mut self,
        carried_download_offers: Vec<CarriedDownloadOffer>,
        resumed_at: Instant,
    ) {
        for carried_download_offer in carried_download_offers {
            self.download_offers.offer_by_download_id.insert(
                carried_download_offer.download_id,
                DownloadOffer {
                    receiving_client_id: carried_download_offer.receiving_client_id,
                    receiving_grant: carried_download_offer.receiving_grant,
                    receiving_client_label: carried_download_offer.receiving_client_label,
                    source_paths: carried_download_offer.source_paths,
                    offer_summary: carried_download_offer.offer_summary,
                    transfer_inventory: None,
                    offer_binding: SharedOfferBinding::from_binding(OfferBinding::AwaitingRebind {
                        rebind_deadline: resumed_at + RESTART_WINDOW_DURATION,
                    }),
                    transfer_stop: Arc::new(TransferStop::default()),
                    transfer_connection_number: None,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests;
