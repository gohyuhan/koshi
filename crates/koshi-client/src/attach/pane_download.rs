//! The pane downloads of one attachment. `koshi download report.pdf` in a
//! pane of a session on a server offers the files to this viewer
//! (`SessionEvent::DownloadOffered`), and the viewer saves them to its
//! download folder.
//!
//! Each offer this viewer holds is in one [`DownloadStep`]:
//!
//! 1. **Ask.** With `ask-before-download #true`, a notification entry asks
//!    `desk sends report.pdf (2.1 MB) to /home/user/Downloads` with the save
//!    and decline controls. With `#false`, the save starts at once.
//! 2. **Receive.** A worker opens a transfer connection that presents this
//!    attach's ticket and receives the files ([`receive_offered_download`]).
//! 3. **End.** A saved offer posts `Saved report.pdf (2.1 MB) to
//!    /home/user/Downloads`. A failed offer posts `report.pdf was not saved:
//!    <reason>`, deletes its partial files, and sends the reason to the
//!    session in a `DeclineDownload`.
//!
//! A transfer connection that ends after the attempt moved bytes starts the
//! next attempt at once. Any other lost connection waits for the link, at most
//! the link timeout while the link holds. The next attempt resumes from the
//! bytes the partial files hold.
//!
//! The session ends every offer made to a client that leaves it. A link that
//! comes back keeps every offer, as the same client or as the new client that
//! took back this viewer's view. The first resync after it names every offer
//! the session still holds for this viewer
//! ([`reconcile_download_offers`](Uplink::reconcile_download_offers)).

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime};

use koshi_core::byte_count::format_byte_count;
use koshi_core::download_offer::DownloadOfferSummary;
use koshi_core::notification::NotificationSeverity;
use koshi_core::text::sanitize_reported_text;
use koshi_ipc::event::HeldDownloadOffer;
use koshi_ipc::protocol::{ConnectionToken, IpcRequestKind};
use koshi_ipc::router::SessionSelector;
use koshi_ipc::transfer::{TransferFailure, TransferId, TransferStop};
use koshi_link::download_receiver::{
    receive_offered_download, DownloadReceiveError, DownloadReceiving,
};
use koshi_link::remote_client::{open_ticket_transfer_connection, DialError};
use koshi_runtime::attempt_progress::AttemptProgress;

use crate::notification_history::format_waiting_questions_text;
use crate::{Client, DownloadAnswer};

use super::paste_upload::RemoteSession;
use super::{Incoming, Uplink};

#[cfg(test)]
mod tests;

/// The pane downloads of one attachment: where offers come from, and every
/// offer this viewer holds.
pub(super) struct PaneDownload {
    /// The session on a server that offers downloads, or `None` for a
    /// session on this machine. A session on this machine offers this viewer
    /// nothing: its programs read this machine's files.
    remote_session: Option<RemoteSession>,
    /// The loop's channel, which the workers report on.
    incoming_sender: mpsc::SyncSender<Incoming>,
    /// Every offer this viewer holds, by id.
    offered_download_by_id: HashMap<TransferId, OfferedDownload>,
}

/// One offer this viewer holds.
struct OfferedDownload {
    /// What the notices call the offer: `report.pdf`, or `report.pdf and 2
    /// more`, with every character [`sanitize_reported_text`] removes gone.
    download_subject: String,
    /// The bytes of every file the offer holds.
    total_byte_count: u64,
    /// Where the offer stands.
    download_step: DownloadStep,
    /// The connection that the running attempt holds.
    transfer_stop: Arc<TransferStop>,
}

/// Where one offer stands.
enum DownloadStep {
    /// The notification entry asks.
    Asking,
    /// A worker receives the files.
    Receiving,
    /// The transfer connection ended, and the next attempt waits for the
    /// link.
    WaitingForLink {
        /// The partial files, as the last attempt left them.
        download_receiving: Box<DownloadReceiving>,
        /// While the attachment holds a link: when the download fails with
        /// `error_detail`. `None` while the attachment holds no link.
        give_up_at: Option<Instant>,
        /// What ended the last attempt.
        error_detail: String,
    },
    /// The download failed while the attachment held no link, and the
    /// `DeclineDownload` that carries `transfer_failure` waits for the
    /// link.
    Declining {
        /// Why the download failed.
        transfer_failure: TransferFailure,
    },
}

/// The end of one download attempt, as its worker reports it on the loop's
/// channel.
pub(super) struct EndedDownloadAttempt {
    /// The offer the attempt received.
    download_id: TransferId,
    /// The link serial the attempt started under ([`Uplink::link_serial`]).
    link_serial: u64,
    /// The partial files, as the attempt left them.
    download_receiving: Box<DownloadReceiving>,
    /// The saved name of each top-level entry, or why the attempt ended.
    attempt_result: Result<Vec<String>, DownloadAttemptError>,
}

/// Why one download attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DownloadAttemptError {
    /// The transfer connection could not be opened, or ended. An attempt on a
    /// new connection resumes from the bytes the partial files hold.
    ConnectionLost {
        /// What ended it.
        error_detail: String,
        /// Whether the attempt moved bytes before it ended
        /// ([`AttemptProgress`]).
        has_moved_bytes: bool,
    },
    /// The download cannot go on.
    Failed {
        /// Why.
        transfer_failure: TransferFailure,
    },
}

impl PaneDownload {
    /// Whether a download has started and not ended.
    pub(super) fn is_receiving(&self) -> bool {
        self.offered_download_by_id
            .values()
            .any(|offered_download| {
                matches!(
                    offered_download.download_step,
                    DownloadStep::Receiving | DownloadStep::WaitingForLink { .. }
                )
            })
    }

    /// Pane downloads with no offer, from `remote_session`, whose workers
    /// report on `incoming_sender`.
    pub(super) fn from_remote_session(
        remote_session: Option<RemoteSession>,
        incoming_sender: mpsc::SyncSender<Incoming>,
    ) -> Self {
        PaneDownload {
            remote_session,
            incoming_sender,
            offered_download_by_id: HashMap::new(),
        }
    }

    /// End the connection of each running attempt. The attempt ends as a lost
    /// connection.
    pub(super) fn end_attempt_connections(&self) {
        for offered_download in self.offered_download_by_id.values() {
            offered_download.transfer_stop.end_attempt_connection();
        }
    }

    /// How long until the earliest moment a lost transfer connection fails
    /// its download, or `None` with no such moment.
    pub(super) fn compute_next_wakeup(&self, current_time: Instant) -> Option<Duration> {
        self.offered_download_by_id
            .values()
            .filter_map(|offered_download| match &offered_download.download_step {
                DownloadStep::WaitingForLink {
                    give_up_at: Some(give_up_at),
                    ..
                } => Some(*give_up_at),
                _ => None,
            })
            .min()
            .map(|give_up_at| give_up_at.saturating_duration_since(current_time))
    }
}

impl Uplink {
    /// Take the offer `download_id` of `offer_summary`, which a
    /// `DownloadOffered` or a `Resync` names. An offer this viewer holds
    /// changes nothing.
    ///
    /// With `ask-before-download #true`, the offer's entry asks
    /// `desk sends report.pdf (2.1 MB) to /home/user/Downloads`. With
    /// `#false`, the save starts at once. While 255 entries already ask
    /// ([`Client::post_download_offer_notification`]), the offer fails with
    /// `the receiving terminal stopped: 255 questions wait in this
    /// terminal` and asks nothing
    /// ([`fail_download`](Self::fail_download)). A viewer of a session on its own
    /// machine declines the offer with
    /// `the receiving terminal stopped: this terminal views a session on its
    /// own machine`.
    pub(super) fn take_download_offer(
        &mut self,
        client: &mut Client,
        download_id: TransferId,
        offer_summary: &DownloadOfferSummary,
    ) {
        if self
            .pane_download
            .offered_download_by_id
            .contains_key(&download_id)
        {
            return;
        }
        if self.pane_download.remote_session.is_none() {
            self.send_request(IpcRequestKind::DeclineDownload {
                download_id,
                receive_failure: Some(TransferFailure::ReceiverStopped {
                    error_detail: "this terminal views a session on its own machine".to_string(),
                }),
            });
            return;
        }
        let download_subject = format_download_subject(
            &sanitize_reported_text(&offer_summary.first_entry_name),
            offer_summary.top_level_entry_count,
        );
        let download_directory = client.find_download_directory();
        let should_ask_before_download = client
            .get_client_config()
            .file_transfer
            .should_ask_before_download;
        let question_text = format_download_question_text(
            self.get_session_place(),
            &download_subject,
            offer_summary.total_byte_count,
            download_directory.as_deref(),
        );
        self.pane_download.offered_download_by_id.insert(
            download_id,
            OfferedDownload {
                download_subject,
                total_byte_count: offer_summary.total_byte_count,
                download_step: DownloadStep::Asking,
                transfer_stop: Arc::default(),
            },
        );
        if !should_ask_before_download {
            self.save_download(client, download_id);
            return;
        }
        let is_question_posted =
            client.post_download_offer_notification(&question_text, download_id, SystemTime::now());
        if !is_question_posted {
            self.fail_download(
                client,
                download_id,
                DownloadReceiving::for_offered_download(None, download_id),
                TransferFailure::ReceiverStopped {
                    error_detail: format_waiting_questions_text(),
                },
            );
        }
    }

    /// End the offer `download_id`, which the session withdrew: the `koshi
    /// download` that made it ended. An offer that asks loses its entry, an
    /// offer that waits for the link deletes its partial files, and either
    /// posts `desk stopped sending r.eport.pdf`. An offer that a worker
    /// receives posts the same notice, and the worker's end deletes its partial
    /// files. An offer whose decline waits for the link goes with no notice. An
    /// offer this viewer does not hold changes nothing.
    pub(super) fn withdraw_download_offer(&mut self, client: &mut Client, download_id: TransferId) {
        let Some(offered_download) = self
            .pane_download
            .offered_download_by_id
            .remove(&download_id)
        else {
            return;
        };
        match offered_download.download_step {
            DownloadStep::Asking => client.remove_download_offer_notification(download_id),
            DownloadStep::Receiving => {}
            DownloadStep::WaitingForLink {
                mut download_receiving,
                ..
            } => download_receiving.delete_partial_files(),
            DownloadStep::Declining { .. } => return,
        }
        client.post_core_notification(
            NotificationSeverity::Info,
            &format!(
                "{} stopped sending {}.",
                self.get_session_place(),
                offered_download.download_subject
            ),
            NonZeroU32::MIN,
            SystemTime::now(),
        );
    }

    /// Match the offers this viewer holds to `held_download_offers`, every
    /// offer a `Resync` names: an offer the list names that this viewer does
    /// not hold is taken
    /// ([`take_download_offer`](Self::take_download_offer)), and an offer
    /// this viewer holds that the list does not name is withdrawn
    /// ([`withdraw_download_offer`](Self::withdraw_download_offer)). An offer
    /// that a worker receives stays: its worker's end says how it ended.
    pub(super) fn reconcile_download_offers(
        &mut self,
        client: &mut Client,
        held_download_offers: &[HeldDownloadOffer],
    ) {
        let ended_download_ids: Vec<TransferId> = self
            .pane_download
            .offered_download_by_id
            .iter()
            .filter(|(download_id, offered_download)| {
                !matches!(offered_download.download_step, DownloadStep::Receiving)
                    && !held_download_offers
                        .iter()
                        .any(|held_download_offer| held_download_offer.download_id == **download_id)
            })
            .map(|(download_id, _)| *download_id)
            .collect();
        for download_id in ended_download_ids {
            self.withdraw_download_offer(client, download_id);
        }
        for held_download_offer in held_download_offers {
            self.take_download_offer(
                client,
                held_download_offer.download_id,
                &held_download_offer.offer_summary,
            );
        }
    }

    /// Apply every answer this viewer gave to an offer since the last call,
    /// oldest first ([`Client::take_download_answers`]): `Save` starts the
    /// save of an offer that asks, and `Deny` sends a `DeclineDownload`
    /// with no failure and ends the offer. An answer to an offer that does
    /// not ask changes nothing.
    pub(super) fn apply_download_answers(&mut self, client: &mut Client) {
        for (download_id, download_answer) in client.take_download_answers() {
            let is_asking = self
                .pane_download
                .offered_download_by_id
                .get(&download_id)
                .is_some_and(|offered_download| {
                    matches!(offered_download.download_step, DownloadStep::Asking)
                });
            if !is_asking {
                continue;
            }
            match download_answer {
                DownloadAnswer::Save => self.save_download(client, download_id),
                DownloadAnswer::Deny => {
                    self.pane_download
                        .offered_download_by_id
                        .remove(&download_id);
                    self.send_request(IpcRequestKind::DeclineDownload {
                        download_id,
                        receive_failure: None,
                    });
                }
            }
        }
    }

    /// Apply the end of a download attempt, `ended_download_attempt`:
    ///
    /// - saved: the offer ends, and posts `Saved report.pdf (2.1 MB) to
    ///   /home/user/Downloads`;
    /// - failed: the download fails ([`fail_download`](Self::fail_download));
    /// - a lost connection: with a link, an attempt that moved bytes, or that
    ///   started under an earlier link ([`Uplink::link_serial`]), starts the
    ///   next attempt at once, and any other attempt waits for the link until
    ///   the link timeout passes. With no link, it waits for the link.
    ///
    /// The end of an attempt for an offer that this viewer no longer holds
    /// deletes the attempt's partial files.
    pub(super) fn handle_ended_download_attempt(
        &mut self,
        client: &mut Client,
        ended_download_attempt: EndedDownloadAttempt,
    ) {
        let EndedDownloadAttempt {
            download_id,
            link_serial,
            mut download_receiving,
            attempt_result,
        } = ended_download_attempt;
        let is_receiving = self
            .pane_download
            .offered_download_by_id
            .get(&download_id)
            .is_some_and(|offered_download| {
                matches!(offered_download.download_step, DownloadStep::Receiving)
            });
        if !is_receiving {
            download_receiving.delete_partial_files();
            return;
        }
        match attempt_result {
            Ok(saved_names) => {
                let Some(offered_download) = self
                    .pane_download
                    .offered_download_by_id
                    .remove(&download_id)
                else {
                    return;
                };
                let saved_subject = match saved_names.as_slice() {
                    [first_saved_name, ..] => format_download_subject(
                        first_saved_name,
                        u32::try_from(saved_names.len()).unwrap_or(u32::MAX),
                    ),
                    [] => offered_download.download_subject,
                };
                let saved_folder = download_receiving
                    .get_download_directory()
                    .map(|download_directory| download_directory.display().to_string())
                    .unwrap_or_default();
                client.post_core_notification(
                    NotificationSeverity::Info,
                    &format!(
                        "Saved {saved_subject} ({}) to `{saved_folder}`.",
                        format_byte_count(offered_download.total_byte_count)
                    ),
                    NonZeroU32::MIN,
                    SystemTime::now(),
                );
            }
            Err(DownloadAttemptError::Failed { transfer_failure }) => {
                self.fail_download(client, download_id, *download_receiving, transfer_failure);
            }
            Err(DownloadAttemptError::ConnectionLost {
                error_detail,
                has_moved_bytes,
            }) => {
                if self.is_linked && (has_moved_bytes || link_serial != self.link_serial) {
                    self.start_download_attempt(client, download_id, download_receiving);
                    return;
                }
                let link_timeout = Duration::from_millis(u64::from(self.remote_link_timeout_ms));
                let give_up_at = self.is_linked.then(|| Instant::now() + link_timeout);
                if let Some(offered_download) = self
                    .pane_download
                    .offered_download_by_id
                    .get_mut(&download_id)
                {
                    offered_download.download_step = DownloadStep::WaitingForLink {
                        download_receiving,
                        give_up_at,
                        error_detail,
                    };
                }
            }
        }
    }

    /// Fail every download whose lost transfer connection waited for the link
    /// past its give-up moment at `current_time`, with
    /// `the receiving terminal stopped: <what ended the last attempt>`
    /// ([`fail_download`](Self::fail_download)).
    pub(super) fn expire_download_timers(&mut self, client: &mut Client, current_time: Instant) {
        let expired_download_ids: Vec<TransferId> = self
            .pane_download
            .offered_download_by_id
            .iter()
            .filter(|(_, offered_download)| {
                matches!(
                    offered_download.download_step,
                    DownloadStep::WaitingForLink {
                        give_up_at: Some(give_up_at),
                        ..
                    } if give_up_at <= current_time
                )
            })
            .map(|(download_id, _)| *download_id)
            .collect();
        for download_id in expired_download_ids {
            let Some(offered_download) = self
                .pane_download
                .offered_download_by_id
                .get_mut(&download_id)
            else {
                continue;
            };
            let DownloadStep::WaitingForLink {
                download_receiving,
                error_detail,
                ..
            } = std::mem::replace(&mut offered_download.download_step, DownloadStep::Receiving)
            else {
                continue;
            };
            self.fail_download(
                client,
                download_id,
                *download_receiving,
                TransferFailure::ReceiverStopped {
                    error_detail: sanitize_reported_text(&error_detail),
                },
            );
        }
    }

    /// Apply the end of the attachment's link to the session
    /// ([`Uplink::note_link_lost`]): a lost transfer connection waits for
    /// the next link instead of a deadline.
    pub(super) fn note_download_link_lost(&mut self) {
        for offered_download in self.pane_download.offered_download_by_id.values_mut() {
            if let DownloadStep::WaitingForLink { give_up_at, .. } =
                &mut offered_download.download_step
            {
                *give_up_at = None;
            }
        }
    }

    /// Apply a new link to the session ([`Uplink::note_link_restored`]):
    /// send each held `DeclineDownload`, and start each attempt that waits
    /// for the link on the new ticket. An offer that asks keeps its entry.
    pub(super) fn note_download_link_restored(&mut self, client: &mut Client) {
        let download_ids: Vec<TransferId> = self
            .pane_download
            .offered_download_by_id
            .keys()
            .copied()
            .collect();
        for download_id in download_ids {
            self.resume_download_after_link(client, download_id);
        }
    }

    /// Send the held decline of the offer `download_id` and end the offer,
    /// or start the attempt that waits for the link. Any other offer stays.
    fn resume_download_after_link(&mut self, client: &mut Client, download_id: TransferId) {
        let Some(offered_download) = self
            .pane_download
            .offered_download_by_id
            .get_mut(&download_id)
        else {
            return;
        };
        match std::mem::replace(&mut offered_download.download_step, DownloadStep::Receiving) {
            DownloadStep::Declining { transfer_failure } => {
                self.pane_download
                    .offered_download_by_id
                    .remove(&download_id);
                self.send_request(IpcRequestKind::DeclineDownload {
                    download_id,
                    receive_failure: Some(transfer_failure),
                });
            }
            DownloadStep::WaitingForLink {
                download_receiving, ..
            } => self.start_download_attempt(client, download_id, download_receiving),
            other_step => offered_download.download_step = other_step,
        }
    }

    /// Start the save of the offer `download_id` into this viewer's download
    /// folder ([`Client::find_download_directory`]).
    fn save_download(&mut self, client: &mut Client, download_id: TransferId) {
        let download_directory = client.find_download_directory();
        self.start_download_attempt(
            client,
            download_id,
            Box::new(DownloadReceiving::for_offered_download(
                download_directory,
                download_id,
            )),
        );
    }

    /// Start an attempt of the offer `download_id` into
    /// `download_receiving`: a worker opens a transfer connection on this
    /// attach's ticket and receives the files ([`run_download_attempt`]).
    /// With no link, the attempt waits for the next one. A server that handed
    /// this attach no transfer ticket, and a worker that cannot start, fail
    /// the download ([`fail_download`](Self::fail_download)).
    fn start_download_attempt(
        &mut self,
        client: &mut Client,
        download_id: TransferId,
        download_receiving: Box<DownloadReceiving>,
    ) {
        let Some(offered_download) = self
            .pane_download
            .offered_download_by_id
            .get_mut(&download_id)
        else {
            let mut download_receiving = download_receiving;
            download_receiving.delete_partial_files();
            return;
        };
        if !self.is_linked {
            offered_download.download_step = DownloadStep::WaitingForLink {
                download_receiving,
                give_up_at: None,
                error_detail: "the link to the session ended".to_string(),
            };
            return;
        }
        offered_download.download_step = DownloadStep::Receiving;
        let transfer_stop = Arc::clone(&offered_download.transfer_stop);
        let (Some(remote_session), Some(transfer_ticket)) = (
            self.pane_download.remote_session.clone(),
            self.transfer_ticket.clone(),
        ) else {
            self.fail_download(
                client,
                download_id,
                *download_receiving,
                TransferFailure::ReceiverStopped {
                    error_detail: "the server handed this attach no transfer ticket".to_string(),
                },
            );
            return;
        };
        let remote_link_timeout_ms = self.remote_link_timeout_ms;
        let incoming_sender = self.pane_download.incoming_sender.clone();
        let link_serial = self.link_serial;
        let (receiving_sender, receiving_receiver) =
            mpsc::sync_channel::<Box<DownloadReceiving>>(1);
        let spawn_result = std::thread::Builder::new()
            .name("koshi-download".to_string())
            .spawn(move || {
                let Ok(mut download_receiving) = receiving_receiver.recv() else {
                    return;
                };
                let attempt_result = run_download_attempt(
                    &remote_session,
                    &transfer_ticket,
                    download_id,
                    &mut download_receiving,
                    remote_link_timeout_ms,
                    &transfer_stop,
                );
                transfer_stop.clear_attempt_connection();
                let _ = incoming_sender.send(Incoming::DownloadAttemptEnded(Box::new(
                    EndedDownloadAttempt {
                        download_id,
                        link_serial,
                        download_receiving,
                        attempt_result,
                    },
                )));
            });
        let failure_detail = match spawn_result {
            Ok(_) => match receiving_sender.send(download_receiving) {
                Ok(()) => return,
                Err(mpsc::SendError(download_receiving)) => (
                    download_receiving,
                    "the download worker ended before it started".to_string(),
                ),
            },
            Err(spawn_error) => (
                download_receiving,
                format!("the download worker could not start: {spawn_error}"),
            ),
        };
        let (download_receiving, error_detail) = failure_detail;
        self.fail_download(
            client,
            download_id,
            *download_receiving,
            TransferFailure::ReceiverStopped {
                error_detail: sanitize_reported_text(&error_detail),
            },
        );
    }

    /// Fail the offer `download_id` with `transfer_failure`: delete the partial
    /// files of `download_receiving` and post `report.pdf was not saved:
    /// <transfer_failure>`. With a link, the offer ends with a
    /// `DeclineDownload` that carries `transfer_failure`. With no link, the
    /// decline waits for the next link
    /// ([`note_download_link_restored`](Self::note_download_link_restored)).
    fn fail_download(
        &mut self,
        client: &mut Client,
        download_id: TransferId,
        mut download_receiving: DownloadReceiving,
        transfer_failure: TransferFailure,
    ) {
        download_receiving.delete_partial_files();
        let Some(offered_download) = self
            .pane_download
            .offered_download_by_id
            .get_mut(&download_id)
        else {
            return;
        };
        client.post_core_notification(
            NotificationSeverity::Warning,
            &format!(
                "{} was not saved: {transfer_failure}.",
                offered_download.download_subject
            ),
            NonZeroU32::MIN,
            SystemTime::now(),
        );
        if !self.is_linked {
            offered_download.download_step = DownloadStep::Declining { transfer_failure };
            return;
        }
        self.pane_download
            .offered_download_by_id
            .remove(&download_id);
        self.send_request(IpcRequestKind::DeclineDownload {
            download_id,
            receive_failure: Some(transfer_failure),
        });
    }
}

/// The question a download offer asks: who sends what, how large, and the
/// folder it saves to, `download_directory` in full. With no folder, the
/// question names the `download-folder` setting instead.
///
/// - `desk`, `report.pdf`, 1500 bytes, `/home/user/Downloads` →
///   `desk sends report.pdf (1.5 kB) to /home/user/Downloads`
/// - the same with no folder → `desk sends report.pdf (1.5 kB). No download
///   folder is known. Set download-folder in koshi.kdl.`
fn format_download_question_text(
    session_place: &str,
    download_subject: &str,
    total_byte_count: u64,
    download_directory: Option<&Path>,
) -> String {
    let byte_count_text = format_byte_count(total_byte_count);
    match download_directory {
        Some(download_directory) => format!(
            "{session_place} sends {download_subject} ({byte_count_text}) to {}.",
            sanitize_reported_text(&download_directory.display().to_string())
        ),
        None => format!(
            "{session_place} sends {download_subject} ({byte_count_text}). No download folder is known. Set download-folder in koshi.kdl."
        ),
    }
}

/// What the notices call an offer of `top_level_entry_count` top-level
/// entries, the first named `first_entry_name`: `report.pdf` for one entry,
/// `report.pdf and 2 more` for three.
fn format_download_subject(first_entry_name: &str, top_level_entry_count: u32) -> String {
    match top_level_entry_count {
        0 | 1 => first_entry_name.to_string(),
        _ => format!("{first_entry_name} and {} more", top_level_entry_count - 1),
    }
}

/// Run one attempt of the offer `download_id` into `download_receiving`:
/// open a transfer connection to `remote_session` that presents
/// `transfer_ticket`, then receive every byte the partial files do not hold
/// ([`receive_offered_download`]). The connection's reads and writes end
/// after `remote_link_timeout_ms` of silence, and each side writes a
/// keepalive frame after a third of it while it waits for the other side or
/// its work finishes steps. `transfer_stop` keeps the handle on the
/// connection's socket.
///
/// # Errors
/// [`DownloadAttemptError::ConnectionLost`] for a connection that could not
/// be opened or ended, and [`DownloadAttemptError::Failed`] for every other
/// end.
fn run_download_attempt(
    remote_session: &RemoteSession,
    transfer_ticket: &ConnectionToken,
    download_id: TransferId,
    download_receiving: &mut DownloadReceiving,
    remote_link_timeout_ms: u32,
    transfer_stop: &TransferStop,
) -> Result<Vec<String>, DownloadAttemptError> {
    let (mut frame_reader, frame_writer) = open_ticket_transfer_connection(
        &remote_session.saved_server_handle,
        &SessionSelector::SessionId(remote_session.session_id),
        transfer_ticket,
        Duration::from_millis(u64::from(remote_link_timeout_ms)),
        Some(transfer_stop),
        |_| {},
    )
    .map_err(classify_download_dial_error)?;
    let mut attempt_progress = AttemptProgress::default();
    let receive_result = receive_offered_download(
        &mut frame_reader,
        frame_writer,
        download_id,
        download_receiving,
        Some(remote_link_timeout_ms),
        |held_byte_count| attempt_progress.record_held_byte_count(held_byte_count),
    );
    receive_result.map_err(|receive_error| {
        classify_download_receive_error(receive_error, attempt_progress.has_moved_bytes())
    })
}

/// The attempt error of `dial_error`: a path that failed and a restarting
/// server lose the connection, and a refusal fails the download with
/// [`TransferFailure::ReceiverStopped`].
fn classify_download_dial_error(dial_error: DialError) -> DownloadAttemptError {
    match dial_error {
        DialError::Unreachable(dial_failure) | DialError::Restarting(dial_failure) => {
            DownloadAttemptError::ConnectionLost {
                error_detail: dial_failure.to_string(),
                has_moved_bytes: false,
            }
        }
        DialError::Refused(refusal) => DownloadAttemptError::Failed {
            transfer_failure: TransferFailure::ReceiverStopped {
                error_detail: sanitize_reported_text(&refusal.to_string()),
            },
        },
    }
}

/// The attempt error of `receive_error`: an ended connection loses it,
/// carrying `has_moved_bytes`, a transfer failure fails the download with
/// that failure, and every other end fails it with
/// [`TransferFailure::ReceiverStopped`].
fn classify_download_receive_error(
    receive_error: DownloadReceiveError,
    has_moved_bytes: bool,
) -> DownloadAttemptError {
    match receive_error {
        DownloadReceiveError::LinkEnded => DownloadAttemptError::ConnectionLost {
            error_detail: receive_error.to_string(),
            has_moved_bytes,
        },
        DownloadReceiveError::Failed { transfer_failure } => {
            DownloadAttemptError::Failed { transfer_failure }
        }
        receive_error => DownloadAttemptError::Failed {
            transfer_failure: TransferFailure::ReceiverStopped {
                error_detail: sanitize_reported_text(&receive_error.to_string()),
            },
        },
    }
}
