//! Event fan-out: the bounded per-subscriber delivery hub.
//!
//! `EventBus::subscribe` registers a subscriber and hands back its id, the
//! receiving end of that subscriber's own bounded queue, and its
//! [`WriterHandoff`].
//! `EventBus::publish` clones each pane placement, pane attention raise and
//! clear, quit and restart event into every subscriber's queue,
//! `EventBus::publish_notification_post` clones one post of the session's
//! notification queue into every subscriber's queue,
//! `EventBus::try_send_frame` puts the frame the session composed for one
//! subscriber's client on that subscriber's own queue, in the place of a frame
//! at the tail of the queue that the writing thread has not taken,
//! `EventBus::try_send_mouse_answer` puts one round of mouse answers on it,
//! `EventBus::try_send_client_action_request` puts one viewer-local action
//! the subscriber's client is asked to run on it,
//! `EventBus::queue_host_write` adds a clipboard copy or a notification aimed
//! at that subscriber's own machine to its waiting host writes, and
//! `EventBus::try_send_switch` puts the session that subscriber's client moves
//! to on its queue, and `EventBus::send_command_rejection` puts the session's
//! rejection of a command from that subscriber's client on it. Delivery never blocks the
//! dispatcher: a subscriber whose receiver was dropped is removed on the next
//! publish.
//!
//! An event that does not fit a subscriber's full queue marks the subscriber
//! desynced: it receives nothing at all while it counts the events it misses,
//! until `EventBus::try_resync` puts a fresh
//! [`RenderSnapshot`] on its queue and returns it to live delivery. The
//! snapshot rides the same queue as events, so the subscriber reads the
//! backlog it already had, then the snapshot, then live events again. A
//! notification post reaches a desynced subscriber through the notification
//! queue its snapshot carries. A mouse answer, a viewer action request or a
//! session switch that does not fit marks the subscriber desynced the same
//! way, and is never replayed; a frame that does not
//! fit is dropped and the subscriber stays live.
//!
//! A command rejection that does not fit marks the subscriber desynced and is
//! held, not missed. A desynced subscriber holds every rejection of its
//! client's commands, each run of equal rejections in a row as one
//! [`HeldCommandRejection`], at most `MAX_HELD_COMMAND_REJECTION_COUNT` runs.
//! The snapshot that returns the subscriber to live delivery carries the held
//! runs. Example: while `pane-a`'s client is desynced, three
//! `core:resize-pane-left` rejections and one `core:resize-pane-right`
//! rejection reach its resync snapshot as two runs, ×3 and ×1.
//!
//! A frame or a resync snapshot that does not fit also marks the subscriber's
//! [`WriterHandoff`] owed a frame. The thread that writes the subscriber's
//! connection takes that mark after the next delivery it reads, and sends
//! [`RuntimeEvent::QueueRoomFreed`](crate::runtime::event::RuntimeEvent::QueueRoomFreed)
//! to the session, which offers that subscriber alone a newer frame, or its
//! resync snapshot when it is paused. Until the mark is taken, the session
//! builds that subscriber no frame and no resync snapshot.
//!
//! Host writes never wait for room on the queue. They wait in the
//! subscriber's [`WriterHandoff`], which the thread that writes the
//! subscriber's connection empties before each delivery it reads. A
//! [`Delivery::HostWrite`] on the queue only wakes that thread, and a full
//! queue drops the wake and pauses no one.
//!
//! A subscriber starts desynced with nothing missed and awaiting its client's
//! attach answer: it receives nothing, and counts what it misses, as a
//! desynced subscriber does, and takes no resync snapshot and no host write.
//! `EventBus::release_attach_answer_hold` ends the wait. A subscriber that
//! missed nothing then turns live and takes every delivery published after
//! the release, in publish order: a notification posted after the release
//! reaches it ahead of its first frame. One that missed a delivery takes a
//! resync snapshot first.
//!
//! [`Event::Quit`] and [`Event::Restarting`] are the exception: each is the
//! stream's last frame, so it reaches a desynced subscriber as well as a live
//! one. A client reading either one leaves this socket; after a restart it
//! joins the session's new socket. Publishing either one also raises the
//! [`EndingNotice`] this bus shares with every attached client's writing
//! thread, which is the path that last frame takes to a client whose queue is
//! full.
//!
//! A subscriber in another process works in the wire spellings from
//! `koshi-ipc` instead. [`build_wire_event`] turns one queue item into the
//! frame that client is sent, and [`WriterHandoff::take_host_write_events`]
//! turns the waiting host writes into the frames that client is sent.

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::TrySendError;
use std::sync::{Arc, Mutex};

use koshi_core::action::ActionReference;
use koshi_core::attention::HeldPane;
use koshi_core::download_offer::DownloadOfferSummary;
use koshi_core::event::{Event, HeldCommandRejection, RejectReason, SubscriberLagged};
use koshi_core::forward::PaneListeningPort;
use koshi_core::ids::{CommandId, PaneId, SessionId, SubscriberId};
use koshi_core::mouse::MouseAnswer;
use koshi_core::notification::{
    NotificationEntry, NotificationQueue, MAX_QUEUED_NOTIFICATION_COUNT,
};
use koshi_ipc::event::{HeldDownloadOffer, SessionEvent, ViewerRequest};
use koshi_ipc::protocol::MAX_CLIPBOARD_COPY_PART_BYTE_COUNT;
use koshi_ipc::transfer::TransferId;
use koshi_renderer::snapshot::{Delivery, DownloadOfferDelivery, RenderSnapshot};

use crate::runtime::delivery_queue::{create_delivery_queue, DeliveryReceiver, DeliverySender};
use crate::runtime::event::{EndingNotice, SessionEnding};

/// How many undelivered items one subscriber's queue holds. Anything put on a
/// full queue is dropped for that subscriber, apart from a command rejection.
pub(crate) const SUBSCRIBER_QUEUE_CAPACITY: usize = 1024;

/// The most bytes several waiting host writes of one subscriber hold together:
/// 12 MiB. One host write waits alone at any size.
pub(crate) const MAX_WAITING_HOST_WRITE_BYTE_COUNT: usize = 12 * 1024 * 1024;

/// The most runs of command rejections one desynced subscriber holds: 256,
/// the most entries a client's notification queue holds.
pub(crate) const MAX_HELD_COMMAND_REJECTION_COUNT: usize = MAX_QUEUED_NOTIFICATION_COUNT;

/// Whether a subscriber is receiving events, or paused awaiting a snapshot.
#[derive(Debug, PartialEq, Eq)]
enum DeliveryState {
    /// Events are delivered as they are published.
    Live,
    /// A delivery did not fit the queue; nothing is delivered until a
    /// snapshot lands, apart from the event that ends the stream.
    Desynced {
        /// How many deliveries the subscriber has missed: the one that paused
        /// it when it was not a command rejection, plus each delivery to every
        /// subscriber since: a pane placement commit, a notification post, or
        /// a last frame its full queue had no room for. A download offer and a
        /// set of listening ports for this subscriber count too.
        dropped_event_count: u64,
        /// The rejections of the subscriber's client's commands since the
        /// pause, oldest first, each run of equal rejections in a row as one
        /// run. At most [`MAX_HELD_COMMAND_REJECTION_COUNT`] runs.
        held_command_rejections: VecDeque<HeldCommandRejection>,
        /// How many runs were dropped from the front of
        /// `held_command_rejections` for room.
        dropped_command_rejection_count: u64,
    },
}

impl DeliveryState {
    /// A paused state that missed `dropped_event_count` deliveries and holds
    /// no command rejection.
    fn from_dropped_event_count(dropped_event_count: u64) -> Self {
        DeliveryState::Desynced {
            dropped_event_count,
            held_command_rejections: VecDeque::new(),
            dropped_command_rejection_count: 0,
        }
    }
}

/// What putting one delivery on a subscriber's queue did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueDeliveryStatus {
    /// The delivery is on the queue.
    Sent,
    /// The queue was full: the delivery is gone and the subscriber is now
    /// desynced, awaiting a snapshot.
    Dropped,
    /// Nothing was queued and nothing is owed — the subscriber is unknown,
    /// already paused, or its receiver was gone and it has been removed.
    Skipped,
}

/// One registered subscriber: its id, its delivery state, the sending end of
/// its queue, and its [`WriterHandoff`].
#[derive(Debug)]
struct Subscriber {
    /// Stable subscriber ID assigned at subscription, named in log lines about this
    /// subscriber.
    subscriber_id: SubscriberId,
    /// Whether this subscriber is receiving events or paused awaiting a
    /// snapshot.
    delivery_state: DeliveryState,
    /// Whether the subscriber's client has not said yet that it read the
    /// session's answer to its attach. While `true`, the subscriber is
    /// desynced, and takes no resync snapshot and no host write.
    is_awaiting_attach_answer: bool,
    /// Sending end of the subscriber's bounded queue; the receiver lives with
    /// the subscriber.
    delivery_sender: DeliverySender,
    /// What waits beside the queue for the thread that writes the client's
    /// connection, shared with that thread.
    writer_handoff: Arc<WriterHandoff>,
}

/// What the bus leaves beside one subscriber's queue for the thread that
/// writes that subscriber's client connection: the host writes that wait for
/// the machine the client runs on, and whether a frame or resync snapshot
/// found the queue full.
///
/// The host writes wait oldest first. The bus adds to them, and the writing
/// thread takes all of them before each delivery it reads. The bus marks a frame
/// owed when a frame or resync snapshot finds the queue full, and the writing
/// thread takes the mark after each delivery it reads
/// ([`take_owed_frame_mark`](Self::take_owed_frame_mark)).
#[derive(Debug, Default)]
pub struct WriterHandoff {
    /// The host writes that wait, oldest first.
    host_writes: Mutex<Vec<HostWrite>>,
    /// Whether a [`Delivery::HostWrite`] that wakes the writing thread is on
    /// the subscriber's queue. The bus sets it when it queues the wake, and
    /// clears it when a full queue drops the wake. The writing thread clears it
    /// when it reads the wake, and when it ends, after its receiver is gone.
    is_wake_queued: AtomicBool,
    /// Whether a frame or resync snapshot found the queue full since the
    /// writing thread last took the mark. The bus sets it while it holds the
    /// lock across the send that found the queue full.
    is_frame_owed: Mutex<bool>,
}

/// One write for the machine a client runs on: a clipboard copy, or bytes for
/// the client's terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostWrite {
    /// A copy for the client's clipboard.
    ClipboardCopy {
        /// The pane the copy was made in.
        pane_id: PaneId,
        /// The `OSC 52` targets of the copy, in byte order.
        clipboard_targets: String,
        /// The whole copy.
        copied_bytes: Vec<u8>,
        /// Whether a program in the pane made the copy, and not the person at
        /// the client.
        is_program_copy: bool,
    },
    /// A program notification relayed to the client's terminal.
    ProgramNotification {
        /// The whole escape sequence.
        host_write_bytes: Vec<u8>,
    },
}

impl HostWrite {
    /// The copy `copied_bytes` made in `pane_id` for `clipboard_targets`, with
    /// the targets in byte order. `is_program_copy` says that a program in the
    /// pane made it, and not the person at the client.
    ///
    /// Example: the targets `pc` are kept as `cp`.
    #[must_use]
    pub(crate) fn from_clipboard_copy(
        pane_id: PaneId,
        clipboard_targets: &str,
        copied_bytes: Vec<u8>,
        is_program_copy: bool,
    ) -> HostWrite {
        let mut sorted_targets: Vec<char> = clipboard_targets.chars().collect();
        sorted_targets.sort_unstable();
        HostWrite::ClipboardCopy {
            pane_id,
            clipboard_targets: sorted_targets.into_iter().collect(),
            copied_bytes,
            is_program_copy,
        }
    }

    /// How many bytes this write carries: the copy, or the escape sequence.
    fn get_byte_count(&self) -> usize {
        match self {
            HostWrite::ClipboardCopy { copied_bytes, .. } => copied_bytes.len(),
            HostWrite::ProgramNotification { host_write_bytes } => host_write_bytes.len(),
        }
    }

    /// Whether this write and `other_write` are clipboard copies setting the
    /// same targets.
    fn is_clipboard_copy_for_same_targets(&self, other_write: &HostWrite) -> bool {
        match (self, other_write) {
            (
                HostWrite::ClipboardCopy {
                    clipboard_targets: own_targets,
                    ..
                },
                HostWrite::ClipboardCopy {
                    clipboard_targets: other_targets,
                    ..
                },
            ) => own_targets == other_targets,
            _ => false,
        }
    }
}

impl WriterHandoff {
    /// Take every host write that waits, and leave none: the frames the client
    /// is sent for them, oldest write first. Empty when none waits.
    ///
    /// A program notification is one [`SessionEvent::HostWrite`]. A clipboard
    /// copy is one [`SessionEvent::ClipboardCopyPart`] for each run of
    /// [`MAX_CLIPBOARD_COPY_PART_BYTE_COUNT`] bytes before the last run, then
    /// one [`SessionEvent::ClipboardCopyRequested`] with the last run.
    ///
    /// Example: a copy of 30000000 bytes is two `ClipboardCopyPart` frames of
    /// 12582747 bytes, then one `ClipboardCopyRequested` frame of 4834506
    /// bytes.
    ///
    /// # Panics
    /// When a thread panicked while it held the host writes.
    #[must_use]
    pub fn take_host_write_events(&self) -> Vec<SessionEvent> {
        let waiting_host_writes =
            std::mem::take(&mut *self.host_writes.lock().expect("waiting host writes"));
        let mut host_write_events = Vec::with_capacity(waiting_host_writes.len());
        for waiting_host_write in waiting_host_writes {
            match waiting_host_write {
                HostWrite::ClipboardCopy {
                    pane_id,
                    clipboard_targets,
                    mut copied_bytes,
                    is_program_copy,
                } => {
                    let part_count =
                        copied_bytes.len().saturating_sub(1) / MAX_CLIPBOARD_COPY_PART_BYTE_COUNT;
                    let last_run_start = part_count * MAX_CLIPBOARD_COPY_PART_BYTE_COUNT;
                    for part_bytes in
                        copied_bytes[..last_run_start].chunks(MAX_CLIPBOARD_COPY_PART_BYTE_COUNT)
                    {
                        host_write_events.push(SessionEvent::ClipboardCopyPart {
                            copied_bytes: part_bytes.to_vec(),
                        });
                    }
                    copied_bytes.drain(..last_run_start);
                    host_write_events.push(SessionEvent::ClipboardCopyRequested {
                        pane_id,
                        clipboard_targets,
                        copied_bytes,
                        is_program_copy,
                    });
                }
                HostWrite::ProgramNotification { host_write_bytes } => {
                    host_write_events.push(SessionEvent::HostWrite { host_write_bytes });
                }
            }
        }
        host_write_events
    }

    /// Record that no [`Delivery::HostWrite`] waits on the subscriber's queue:
    /// the next bytes the bus adds queue a new wake. The writing thread calls
    /// it when it reads the wake, and when it ends, after its receiver is
    /// gone. The bus calls it when a full queue drops the wake.
    pub fn clear_queued_wake(&self) {
        self.is_wake_queued.store(false, Ordering::SeqCst);
    }

    /// Take the owed-frame mark: `true` when a frame or resync snapshot found
    /// the queue full since the last take, and the mark is cleared.
    ///
    /// The writing thread takes it after each delivery it reads. The bus sets
    /// the mark only on a full queue, which still holds a delivery the writing
    /// thread has not read.
    ///
    /// # Panics
    /// When a thread panicked while it held the mark.
    #[must_use]
    pub fn take_owed_frame_mark(&self) -> bool {
        std::mem::take(&mut *self.is_frame_owed.lock().expect("owed frame mark"))
    }

    /// Whether a frame or resync snapshot found the queue full since the
    /// writing thread last took the owed-frame mark. The mark stays.
    ///
    /// # Panics
    /// When a thread panicked while it held the mark.
    fn is_frame_owed(&self) -> bool {
        *self.is_frame_owed.lock().expect("owed frame mark")
    }

    /// Put `delivery`, a frame or a resync snapshot, on `delivery_sender`
    /// while holding the owed-frame mark, and set the mark when the queue is
    /// full. A frame takes the place of a frame at the tail of the queue
    /// ([`DeliverySender::try_send_frame`]). Returns what the send returned:
    /// the delivery's frame number on the queue, or the error.
    ///
    /// # Panics
    /// When a thread panicked while it held the mark.
    fn send_or_mark_frame_owed(
        &self,
        delivery_sender: &DeliverySender,
        delivery: Delivery,
    ) -> Result<u64, TrySendError<()>> {
        let mut is_frame_owed = self.is_frame_owed.lock().expect("owed frame mark");
        let send_result = delivery_sender.try_send_frame(delivery);
        if let Err(TrySendError::Full(())) = send_result {
            *is_frame_owed = true;
        }
        send_result
    }
}

/// Fan-out hub: [`publish`](Self::publish) delivers each pane placement
/// commit, pane attention raise and clear, quit and restart to every live
/// subscriber, over that subscriber's own bounded queue. Every other event
/// reaches no subscriber.
#[derive(Debug)]
pub(crate) struct EventBus {
    /// Live subscribers, in subscription order.
    subscribers: Vec<Subscriber>,
    /// Shared with every attached client's writing thread: raised by
    /// [`publish`](Self::publish) with the last frame it delivers.
    ending_notice: Arc<EndingNotice>,
}

impl EventBus {
    /// A bus with no subscribers, over a session that is still serving.
    #[must_use]
    pub(crate) fn new() -> Self {
        EventBus {
            subscribers: Vec::new(),
            ending_notice: Arc::new(EndingNotice::default()),
        }
    }

    /// Borrow what this bus and every attached client's writing thread share
    /// about the session's last frame.
    pub(crate) fn get_ending_notice(&self) -> &Arc<EndingNotice> {
        &self.ending_notice
    }

    /// Register a subscriber and hand back its id, the receiving end of its
    /// queue, and its [`WriterHandoff`], with no host write waiting and no
    /// frame owed. The subscriber starts desynced with nothing missed, and
    /// awaiting its client's attach answer
    /// ([`release_attach_answer_hold`](Self::release_attach_answer_hold)).
    /// Dropping the receiver ends the subscription; the bus removes it on the
    /// next publish or delivery to it.
    pub(crate) fn subscribe(&mut self) -> (SubscriberId, DeliveryReceiver, Arc<WriterHandoff>) {
        let (delivery_sender, delivery_receiver) = create_delivery_queue(SUBSCRIBER_QUEUE_CAPACITY);
        let subscriber_id = SubscriberId::new();
        let writer_handoff = Arc::new(WriterHandoff::default());
        self.subscribers.push(Subscriber {
            subscriber_id,
            delivery_state: DeliveryState::from_dropped_event_count(0),
            is_awaiting_attach_answer: true,
            delivery_sender,
            writer_handoff: Arc::clone(&writer_handoff),
        });
        (subscriber_id, delivery_receiver, writer_handoff)
    }

    /// Deliver `event` to every live subscriber, and to every desynced one
    /// when `event` ends the stream. An event that ends the stream first
    /// raises the [`EndingNotice`], so a subscriber whose queue has no room
    /// for the event is told over the notice instead.
    ///
    /// A desynced subscriber receives nothing else, and counts what it misses.
    /// A live subscriber whose queue is full misses the event and becomes
    /// desynced. A desynced subscriber whose queue is full misses the last
    /// frame too, and counts it.
    ///
    /// A subscriber whose receiver is gone is removed, and its id returned so
    /// the caller can drop whatever it keeps alongside the subscription. The
    /// returned list is empty on every publish that removes nobody.
    ///
    /// Only [`Event::PanePlacementCommitted`], [`Event::PaneAttentionRaised`],
    /// [`Event::PaneAttentionCleared`], [`Event::PaneRemoved`], [`Event::Quit`]
    /// and [`Event::Restarting`] reach a subscriber, as
    /// [`Delivery::PanePlacementCommitted`], [`Delivery::PaneAttentionRaised`],
    /// [`Delivery::PaneAttentionCleared`], [`Delivery::PaneRemoved`],
    /// [`Delivery::Quit`] and [`Delivery::Restarting`]. Every other event
    /// reaches no subscriber, counts as missed by no desynced subscriber, and
    /// returns an empty list.
    /// The match names every [`Event`] variant and takes no wildcard arm.
    #[deny(
        clippy::wildcard_enum_match_arm,
        clippy::match_wildcard_for_single_variants
    )]
    pub(crate) fn publish(&mut self, event: &Event) -> Vec<SubscriberId> {
        let (delivery, session_ending) = match event {
            Event::PanePlacementCommitted(pane_placement_committed) => (
                Delivery::PanePlacementCommitted(pane_placement_committed.clone()),
                None,
            ),
            Event::PaneAttentionRaised(pane_attention_raised) => (
                Delivery::PaneAttentionRaised(pane_attention_raised.clone()),
                None,
            ),
            Event::PaneAttentionCleared(pane_attention_cleared) => (
                Delivery::PaneAttentionCleared(*pane_attention_cleared),
                None,
            ),
            Event::PaneRemoved(pane_removed) => (Delivery::PaneRemoved(*pane_removed), None),
            Event::Quit(_) => (Delivery::Quit, Some(SessionEnding::Quit)),
            Event::Restarting => (Delivery::Restarting, Some(SessionEnding::Restarting)),
            Event::PaneCreated(_)
            | Event::PaneProcessExited(_)
            | Event::PaneClosing(_)
            | Event::PaneFocused(_)
            | Event::LayoutChanged(_)
            | Event::FloatingPaneLayoutChanged(_)
            | Event::TabCreated(_)
            | Event::TabClosed(_)
            | Event::TabFocused(_)
            | Event::TabMoved(_)
            | Event::PtyResized(_)
            | Event::TerminalTooSmallEntered(_)
            | Event::ConfigReloaded(_)
            | Event::InputModeChanged(_)
            | Event::MouseSelectChanged(_)
            | Event::PaneCommandStarted(_)
            | Event::PaneCommandFinished(_)
            | Event::SelectionChanged(_)
            | Event::FloatingPaneMoved(_)
            | Event::FloatingPanePinChanged(_)
            | Event::FloatingPaneMinimizedChanged(_) => return Vec::new(),
        };
        // The stream's last frame, delivered whatever state the subscriber is
        // in: the client reading it leaves this socket. The notice carries it
        // to a client whose queue has no room left for it.
        if let Some(session_ending) = session_ending {
            self.ending_notice.raise_session_ending(session_ending);
        }
        self.deliver_to_every_subscriber(
            || delivery.clone(),
            session_ending.is_some(),
            event.get_event_name(),
        )
    }

    /// Deliver one post of the session's notification queue to every live
    /// subscriber: `posted_entry` as the queue holds it after the post, with the
    /// queue's `revision` after it. A desynced subscriber
    /// counts the post as missed, and a live one whose queue is full misses it
    /// and becomes desynced, as [`publish`](Self::publish) states for an
    /// event. Returns the subscribers removed for a receiver that is gone.
    pub(crate) fn publish_notification_post(
        &mut self,
        revision: u64,
        posted_entry: &NotificationEntry,
    ) -> Vec<SubscriberId> {
        self.deliver_to_every_subscriber(
            || Delivery::NotificationPosted {
                revision,
                posted_entry: Box::new(posted_entry.clone()),
            },
            false,
            "NotificationPosted",
        )
    }

    /// Put the delivery `build_delivery` builds on every live subscriber's
    /// queue, and on every desynced one when `is_stream_ending`. A desynced
    /// subscriber otherwise counts it as missed. A live subscriber whose queue
    /// is full misses it and becomes desynced; a desynced one whose queue is
    /// full misses it and counts it. Each drop logs `delivery_name`. Returns
    /// the subscribers removed for a receiver that is gone.
    fn deliver_to_every_subscriber(
        &mut self,
        build_delivery: impl Fn() -> Delivery,
        is_stream_ending: bool,
        delivery_name: &'static str,
    ) -> Vec<SubscriberId> {
        let mut removed_subscriber_ids = Vec::new();
        self.subscribers.retain_mut(|subscriber| {
            if let DeliveryState::Desynced {
                dropped_event_count,
                ..
            } = &mut subscriber.delivery_state
            {
                if !is_stream_ending {
                    *dropped_event_count += 1;
                    return true;
                }
            }
            match subscriber.delivery_sender.try_send(build_delivery()) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    // The writing thread reads the raised notice when it
                    // wakes, also while a frame waits at its queue's head.
                    if is_stream_ending {
                        subscriber.delivery_sender.wake_receiver();
                    }
                    match &mut subscriber.delivery_state {
                        DeliveryState::Desynced {
                            dropped_event_count,
                            ..
                        } => {
                            *dropped_event_count += 1;
                            tracing::warn!(
                                subscriber_id = %subscriber.subscriber_id,
                                event = delivery_name,
                                "last frame dropped; subscriber queue full"
                            );
                        }
                        delivery_state @ DeliveryState::Live => {
                            *delivery_state = DeliveryState::from_dropped_event_count(1);
                            tracing::warn!(
                                subscriber_id = %subscriber.subscriber_id,
                                event = delivery_name,
                                "event dropped; subscriber desynced, awaiting snapshot"
                            );
                        }
                    }
                    true
                }
                Err(TrySendError::Disconnected(_)) => {
                    removed_subscriber_ids.push(subscriber.subscriber_id);
                    false
                }
            }
        });
        removed_subscriber_ids
    }

    /// Whether any subscriber is desynced and awaiting a snapshot. A
    /// subscriber awaiting its client's attach answer is not.
    pub(crate) fn has_desynced_subscribers(&self) -> bool {
        self.subscribers.iter().any(|subscriber| {
            subscriber.delivery_state != DeliveryState::Live
                && !subscriber.is_awaiting_attach_answer
        })
    }

    /// The ids of every subscriber desynced and awaiting a snapshot, in
    /// subscription order. A subscriber awaiting its client's attach answer is
    /// not listed.
    pub(crate) fn list_desynced_subscriber_ids(&self) -> Vec<SubscriberId> {
        self.subscribers
            .iter()
            .filter(|subscriber| {
                subscriber.delivery_state != DeliveryState::Live
                    && !subscriber.is_awaiting_attach_answer
            })
            .map(|subscriber| subscriber.subscriber_id)
            .collect()
    }

    /// End `subscriber_id`'s wait for its client's attach answer. A
    /// subscriber that missed no delivery and holds no command rejection turns
    /// live and takes every delivery published after the release, in publish
    /// order. Any other one stays
    /// desynced, and the next [`try_resync`](Self::try_resync) puts its
    /// snapshot on its queue. A subscriber that is not registered changes
    /// nothing.
    ///
    /// Example: a notification posts while `bob`'s subscriber waits → after
    /// the release, `bob` reads a resync snapshot that counts `1` missed
    /// delivery and carries the notification queue, then live events.
    pub(crate) fn release_attach_answer_hold(&mut self, subscriber_id: SubscriberId) {
        let Some(subscriber_index) = self.find_subscriber_index(subscriber_id) else {
            return;
        };
        let subscriber = &mut self.subscribers[subscriber_index];
        subscriber.is_awaiting_attach_answer = false;
        if subscriber.delivery_state == DeliveryState::from_dropped_event_count(0) {
            subscriber.delivery_state = DeliveryState::Live;
        }
    }

    /// Whether `subscriber_id`'s client has not yet read its attach
    /// answer. An unknown subscriber reads as not awaiting.
    pub(crate) fn is_awaiting_attach_answer(&self, subscriber_id: SubscriberId) -> bool {
        self.subscribers
            .iter()
            .find(|subscriber| subscriber.subscriber_id == subscriber_id)
            .is_some_and(|subscriber| subscriber.is_awaiting_attach_answer)
    }

    /// Whether `subscriber_id` is still registered.
    pub(crate) fn has_subscriber(&self, subscriber_id: SubscriberId) -> bool {
        self.find_subscriber_index(subscriber_id).is_some()
    }

    /// Whether a frame or resync snapshot found `subscriber_id`'s queue full
    /// since its writing thread last took the owed-frame mark
    /// ([`WriterHandoff::take_owed_frame_mark`]). `false` when `subscriber_id`
    /// is not registered.
    pub(crate) fn is_frame_owed(&self, subscriber_id: SubscriberId) -> bool {
        self.find_subscriber_index(subscriber_id)
            .is_some_and(|subscriber_index| {
                self.subscribers[subscriber_index]
                    .writer_handoff
                    .is_frame_owed()
            })
    }

    /// Ask `subscriber_id`'s queue to report when its writing thread takes
    /// the frame numbered `frame_number`
    /// ([`DeliverySender::request_frame_taken_notice`]). Returns how many
    /// frames and resync snapshots the writing thread took when it took that
    /// frame already. Returns `None` when the frame still waits: the writing
    /// thread hands a
    /// [`RuntimeEvent::QueuedFrameTaken`](crate::runtime::event::RuntimeEvent::QueuedFrameTaken)
    /// to the dispatcher once it takes that frame. `None` too when
    /// `subscriber_id` is not registered.
    pub(crate) fn request_frame_taken_notice(
        &self,
        subscriber_id: SubscriberId,
        frame_number: u64,
    ) -> Option<u64> {
        let subscriber_index = self.find_subscriber_index(subscriber_id)?;
        self.subscribers[subscriber_index]
            .delivery_sender
            .request_frame_taken_notice(frame_number)
    }

    /// Whether `subscriber_id` is live and not owed a frame
    /// ([`is_frame_owed`](Self::is_frame_owed)). `false` when `subscriber_id`
    /// is not registered.
    pub(crate) fn can_take_frame(&self, subscriber_id: SubscriberId) -> bool {
        self.find_subscriber_index(subscriber_id)
            .is_some_and(|subscriber_index| {
                let subscriber = &self.subscribers[subscriber_index];
                subscriber.delivery_state == DeliveryState::Live
                    && !subscriber.writer_handoff.is_frame_owed()
            })
    }

    /// Where `subscriber_id` sits in the subscription-ordered list, or `None` when `subscriber_id`
    /// is not registered.
    fn find_subscriber_index(&self, subscriber_id: SubscriberId) -> Option<usize> {
        self.subscribers
            .iter()
            .position(|subscriber| subscriber.subscriber_id == subscriber_id)
    }

    /// Drop `subscriber_id`'s subscription. Does nothing when `subscriber_id` is not registered.
    pub(crate) fn unsubscribe(&mut self, subscriber_id: SubscriberId) {
        self.subscribers
            .retain(|subscriber| subscriber.subscriber_id != subscriber_id);
    }

    /// Put `snapshot`, `notification_queue`, the session's notification
    /// queue, `held_panes`, every pane the session holds,
    /// `download_offers`, every pane download offered to the subscriber's
    /// client that has not ended, `pane_listening_ports`, the whole
    /// set of pane listening ports the subscriber's client may receive
    /// automatic forwards of, and `waiting_viewer_requests`, every request that
    /// waits for that client's answer, on desynced subscriber
    /// `subscriber_id`'s queue and return it to live delivery, reporting how
    /// many deliveries it missed and carrying the command rejections it held.
    ///
    /// Returns the snapshot's frame number on the queue
    /// ([`DeliverySender::try_send_frame`]) once the snapshot is queued.
    /// Returns `None` when `subscriber_id` is unknown, when it is already
    /// live, when it awaits its client's attach answer, or when its queue is
    /// full. A full queue marks the subscriber's [`WriterHandoff`] owed a
    /// frame. A subscriber whose receiver is gone is removed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_resync(
        &mut self,
        subscriber_id: SubscriberId,
        render_snapshot: Box<RenderSnapshot>,
        notification_queue: Box<NotificationQueue>,
        held_panes: Vec<HeldPane>,
        download_offers: Vec<DownloadOfferDelivery>,
        pane_listening_ports: Option<Vec<PaneListeningPort>>,
        waiting_viewer_requests: Vec<ViewerRequest>,
    ) -> Option<u64> {
        let subscriber_index = self.find_subscriber_index(subscriber_id)?;
        let subscriber = &mut self.subscribers[subscriber_index];
        if subscriber.is_awaiting_attach_answer {
            return None;
        }
        let DeliveryState::Desynced {
            dropped_event_count,
            held_command_rejections,
            dropped_command_rejection_count,
        } = &subscriber.delivery_state
        else {
            return None;
        };
        let dropped_event_count = *dropped_event_count;
        let lag_report = SubscriberLagged {
            subscriber_id,
            dropped_event_count,
        };
        let held_command_rejections: Vec<HeldCommandRejection> =
            held_command_rejections.iter().cloned().collect();
        let held_command_rejection_count = held_command_rejections.len();
        let dropped_command_rejection_count = *dropped_command_rejection_count;
        match subscriber.writer_handoff.send_or_mark_frame_owed(
            &subscriber.delivery_sender,
            Delivery::Snapshot {
                render_snapshot,
                lag_report,
                notification_queue,
                held_panes,
                held_command_rejections,
                dropped_command_rejection_count,
                download_offers,
                pane_listening_ports,
                waiting_viewer_requests,
            },
        ) {
            Ok(frame_number) => {
                subscriber.delivery_state = DeliveryState::Live;
                tracing::info!(
                    subscriber_id = %subscriber_id,
                    dropped_event_count,
                    held_command_rejection_count,
                    dropped_command_rejection_count,
                    "snapshot queued; subscriber resynced"
                );
                Some(frame_number)
            }
            Err(TrySendError::Full(_)) => None,
            Err(TrySendError::Disconnected(_)) => {
                self.subscribers.remove(subscriber_index);
                None
            }
        }
    }

    /// Put `snapshot` on live subscriber `subscriber_id`'s queue as the frame its client
    /// draws. A frame at the tail of the queue that the writing thread has not
    /// taken is replaced by `snapshot`: the queue holds `Frame(a)`, `Event(e)`,
    /// `Frame(b)`, and a new `Frame(c)` leaves `Frame(a)`, `Event(e)`,
    /// `Frame(c)`.
    ///
    /// Returns the frame's number on the queue
    /// ([`DeliverySender::try_send_frame`]) once the frame is queued. Returns
    /// `None` when `subscriber_id` is unknown, when it is desynced — a paused
    /// subscriber takes its resync snapshot first — or when its queue is full.
    /// A full queue marks the subscriber's [`WriterHandoff`] owed a frame. A
    /// subscriber whose receiver is gone is removed.
    pub(crate) fn try_send_frame(
        &mut self,
        subscriber_id: SubscriberId,
        render_snapshot: Box<RenderSnapshot>,
    ) -> Option<u64> {
        let subscriber_index = self.find_subscriber_index(subscriber_id)?;
        let subscriber = &mut self.subscribers[subscriber_index];
        if subscriber.delivery_state != DeliveryState::Live {
            return None;
        }
        match subscriber.writer_handoff.send_or_mark_frame_owed(
            &subscriber.delivery_sender,
            Delivery::Frame(render_snapshot),
        ) {
            Ok(frame_number) => Some(frame_number),
            Err(TrySendError::Full(_)) => None,
            Err(TrySendError::Disconnected(_)) => {
                self.subscribers.remove(subscriber_index);
                None
            }
        }
    }

    /// Put `delivery` on live subscriber `subscriber_id`'s queue, and report what that did.
    ///
    /// A full queue drops the delivery and marks the subscriber desynced, so it
    /// is handed a fresh [`RenderSnapshot`] to resume from. A subscriber that is
    /// unknown or already paused takes nothing, and one whose receiver is gone
    /// is removed.
    fn try_send_delivery(
        &mut self,
        subscriber_id: SubscriberId,
        delivery: Delivery,
    ) -> QueueDeliveryStatus {
        let Some(subscriber_index) = self.find_subscriber_index(subscriber_id) else {
            return QueueDeliveryStatus::Skipped;
        };
        let subscriber = &mut self.subscribers[subscriber_index];
        if subscriber.delivery_state != DeliveryState::Live {
            return QueueDeliveryStatus::Skipped;
        }
        match subscriber.delivery_sender.try_send(delivery) {
            Ok(()) => QueueDeliveryStatus::Sent,
            Err(TrySendError::Full(_)) => {
                subscriber.delivery_state = DeliveryState::from_dropped_event_count(1);
                QueueDeliveryStatus::Dropped
            }
            Err(TrySendError::Disconnected(_)) => {
                self.subscribers.remove(subscriber_index);
                QueueDeliveryStatus::Skipped
            }
        }
    }

    /// Put `delivery`, which the subscriber's next [`Delivery::Snapshot`] carries
    /// too, on live subscriber `subscriber_id`'s queue. A desynced subscriber
    /// counts it as missed, so it takes that snapshot. Returns whether
    /// `subscriber_id` stays registered.
    ///
    /// Example: a download is offered to `bob` before `bob` read its attach
    /// answer → after the release, `bob` reads a resync snapshot that names the
    /// offer.
    fn send_or_leave_to_snapshot(
        &mut self,
        subscriber_id: SubscriberId,
        delivery: Delivery,
    ) -> bool {
        let delivery_status = self.try_send_delivery(subscriber_id, delivery);
        let Some(subscriber_index) = self.find_subscriber_index(subscriber_id) else {
            return false;
        };
        if let (
            QueueDeliveryStatus::Skipped,
            DeliveryState::Desynced {
                dropped_event_count,
                ..
            },
        ) = (
            delivery_status,
            &mut self.subscribers[subscriber_index].delivery_state,
        ) {
            *dropped_event_count += 1;
        }
        true
    }

    /// Put `mouse_answers`, the answer to mouse round `request_id`, on a live
    /// subscriber's queue.
    ///
    /// Returns `true` when queued. A full queue marks the subscriber desynced,
    /// and a missing, paused or disconnected subscriber returns `false`.
    pub(crate) fn try_send_mouse_answer(
        &mut self,
        subscriber_id: SubscriberId,
        request_id: u64,
        mouse_answers: Vec<MouseAnswer>,
    ) -> bool {
        match self.try_send_delivery(
            subscriber_id,
            Delivery::MouseAnswer {
                request_id,
                mouse_answers,
            },
        ) {
            QueueDeliveryStatus::Sent => true,
            QueueDeliveryStatus::Dropped => {
                tracing::warn!(
                    subscriber_id = %subscriber_id,
                    request_id,
                    "mouse answer dropped; subscriber desynced, awaiting snapshot"
                );
                false
            }
            QueueDeliveryStatus::Skipped => false,
        }
    }

    /// Put the request numbered `client_action_request_id` to run
    /// `action_reference` on a live subscriber's queue.
    ///
    /// Returns `true` when queued. A full queue marks the subscriber desynced,
    /// and a missing, paused or disconnected subscriber returns `false`. A
    /// request that returns `false` never reaches the client.
    pub(crate) fn try_send_client_action_request(
        &mut self,
        subscriber_id: SubscriberId,
        client_action_request_id: u64,
        action_reference: ActionReference,
    ) -> bool {
        match self.try_send_delivery(
            subscriber_id,
            Delivery::ClientActionRequested {
                client_action_request_id,
                action_reference,
            },
        ) {
            QueueDeliveryStatus::Sent => true,
            QueueDeliveryStatus::Dropped => {
                tracing::warn!(
                    subscriber_id = %subscriber_id,
                    client_action_request_id,
                    "viewer action request dropped; subscriber desynced, awaiting snapshot"
                );
                false
            }
            QueueDeliveryStatus::Skipped => false,
        }
    }

    /// Put one forward start from `pane_id`, numbered
    /// `forward_start_request_id`, on a live subscriber's queue.
    ///
    /// Returns `true` when queued. A full queue marks the subscriber
    /// desynced, and a missing, paused or disconnected subscriber
    /// returns `false`. A start that returns `false` never reaches the
    /// client.
    pub(crate) fn try_send_forward_start_request(
        &mut self,
        subscriber_id: SubscriberId,
        forward_start_request_id: u64,
        pane_id: PaneId,
        direction: koshi_ipc::forward_stream::ForwardDirection,
        listen_end: koshi_ipc::forward_stream::ForwardListenEnd,
        connect_end: koshi_ipc::forward_stream::ForwardConnectEnd,
    ) -> bool {
        match self.try_send_delivery(
            subscriber_id,
            Delivery::ForwardStartRequested {
                forward_start_request_id,
                pane_id,
                direction,
                listen_end,
                connect_end,
            },
        ) {
            QueueDeliveryStatus::Sent => true,
            QueueDeliveryStatus::Dropped => {
                tracing::warn!(
                    subscriber_id = %subscriber_id,
                    forward_start_request_id,
                    "forward start request dropped; subscriber desynced, awaiting snapshot"
                );
                false
            }
            QueueDeliveryStatus::Skipped => false,
        }
    }

    /// Put one viewer socket request numbered `viewer_socket_request_id` on a
    /// live subscriber's queue. Returns `true` when queued.
    pub(crate) fn try_send_viewer_socket_request(
        &mut self,
        subscriber_id: SubscriberId,
        viewer_socket_request_id: u64,
        pane_id: PaneId,
        variable_name: String,
    ) -> bool {
        match self.try_send_delivery(
            subscriber_id,
            Delivery::ViewerSocketRequested {
                viewer_socket_request_id,
                pane_id,
                variable_name,
            },
        ) {
            QueueDeliveryStatus::Sent => true,
            QueueDeliveryStatus::Dropped => {
                tracing::warn!(
                    subscriber_id = %subscriber_id,
                    viewer_socket_request_id,
                    "viewer socket request dropped; subscriber desynced, awaiting snapshot"
                );
                false
            }
            QueueDeliveryStatus::Skipped => false,
        }
    }

    /// Put one viewer socket frame on a live subscriber's queue. Returns
    /// `true` when queued.
    pub(crate) fn try_send_viewer_socket_frame(
        &mut self,
        subscriber_id: SubscriberId,
        viewer_socket_request_id: u64,
        frame: koshi_ipc::viewer_socket_stream::ViewerSocketFrame,
    ) -> bool {
        match self.try_send_delivery(
            subscriber_id,
            Delivery::ViewerSocketFrame {
                viewer_socket_request_id,
                frame,
            },
        ) {
            QueueDeliveryStatus::Sent => true,
            QueueDeliveryStatus::Dropped => {
                tracing::warn!(
                    subscriber_id = %subscriber_id,
                    viewer_socket_request_id,
                    "viewer socket frame dropped; subscriber desynced, awaiting snapshot"
                );
                false
            }
            QueueDeliveryStatus::Skipped => false,
        }
    }

    /// Put one viewer open request numbered `open_on_viewer_request_id` on a
    /// live subscriber's queue.
    ///
    /// Returns `true` when queued. A full queue marks the subscriber desynced,
    /// and a missing, paused or disconnected subscriber returns `false`.
    pub(crate) fn try_send_open_on_viewer_request(
        &mut self,
        subscriber_id: SubscriberId,
        open_on_viewer_request_id: u64,
        pane_id: PaneId,
        targets: Vec<koshi_ipc::protocol::ViewerOpenTarget>,
        options: koshi_ipc::protocol::ViewerOpenOptions,
    ) -> bool {
        match self.try_send_delivery(
            subscriber_id,
            Delivery::OpenOnViewerRequested {
                open_on_viewer_request_id,
                pane_id,
                targets,
                options,
            },
        ) {
            QueueDeliveryStatus::Sent => true,
            QueueDeliveryStatus::Dropped => {
                tracing::warn!(
                    subscriber_id = %subscriber_id,
                    open_on_viewer_request_id,
                    "viewer open request dropped; subscriber desynced, awaiting snapshot"
                );
                false
            }
            QueueDeliveryStatus::Skipped => false,
        }
    }

    /// Put `pane_link`, the answer to link lookup `request_id`, on a live
    /// subscriber's queue. A full queue drops it and marks the subscriber
    /// desynced.
    pub(crate) fn try_send_pane_link(
        &mut self,
        subscriber_id: SubscriberId,
        request_id: u64,
        pane_link: koshi_ipc::protocol::PaneLink,
    ) {
        if let QueueDeliveryStatus::Dropped = self.try_send_delivery(
            subscriber_id,
            Delivery::PaneLinkFound {
                request_id,
                pane_link,
            },
        ) {
            tracing::warn!(
                subscriber_id = %subscriber_id,
                request_id,
                "pane link answer dropped; subscriber desynced, awaiting snapshot"
            );
        }
    }

    /// Put one clipboard read request numbered `clipboard_read_request_id` on a
    /// live subscriber's queue.
    ///
    /// Returns `true` when queued. A full queue marks the subscriber desynced,
    /// and a missing, paused or disconnected subscriber returns `false`.
    pub(crate) fn try_send_clipboard_read_request(
        &mut self,
        subscriber_id: SubscriberId,
        clipboard_read_request_id: u64,
        pane_id: PaneId,
    ) -> bool {
        match self.try_send_delivery(
            subscriber_id,
            Delivery::ClipboardReadRequested {
                clipboard_read_request_id,
                pane_id,
            },
        ) {
            QueueDeliveryStatus::Sent => true,
            QueueDeliveryStatus::Dropped => {
                tracing::warn!(
                    subscriber_id = %subscriber_id,
                    clipboard_read_request_id,
                    "clipboard read request dropped; subscriber desynced, awaiting snapshot"
                );
                false
            }
            QueueDeliveryStatus::Skipped => false,
        }
    }

    /// Put [`Delivery::DownloadOffered`] for the offer `download_id` holding
    /// `offer_summary` on a live subscriber's queue.
    ///
    /// Returns `true` when `subscriber_id` stays registered: the offer is on
    /// its queue, or the subscriber is desynced and its next
    /// [`Delivery::Snapshot`] names the offer. A full queue marks the
    /// subscriber desynced. Returns `false` for a subscriber that is unknown
    /// or whose receiver is gone, which is removed.
    pub(crate) fn send_download_offer(
        &mut self,
        subscriber_id: SubscriberId,
        download_id: TransferId,
        offer_summary: DownloadOfferSummary,
    ) -> bool {
        self.send_or_leave_to_snapshot(
            subscriber_id,
            Delivery::DownloadOffered(DownloadOfferDelivery {
                download_id_bytes: download_id.get_bytes(),
                offer_summary,
            }),
        )
    }

    /// Put [`Delivery::DownloadOfferWithdrawn`] for the offer `download_id` on
    /// a live subscriber's queue. A full queue marks the subscriber desynced
    /// and drops the delivery, and a missing, paused or disconnected
    /// subscriber takes nothing: a desynced subscriber's next
    /// [`Delivery::Snapshot`] does not name the offer.
    pub(crate) fn send_download_offer_withdrawal(
        &mut self,
        subscriber_id: SubscriberId,
        download_id: TransferId,
    ) {
        let _ = self.try_send_delivery(
            subscriber_id,
            Delivery::DownloadOfferWithdrawn {
                download_id_bytes: download_id.get_bytes(),
            },
        );
    }

    /// Put [`Delivery::ViewerRequestWithdrawn`] for `viewer_request` on a live
    /// subscriber's queue. A full queue marks the subscriber desynced and drops
    /// the delivery, and a missing, paused or disconnected subscriber takes
    /// nothing: a desynced subscriber's next [`Delivery::Snapshot`] does not
    /// name the request.
    pub(crate) fn send_viewer_request_withdrawal(
        &mut self,
        subscriber_id: SubscriberId,
        viewer_request: ViewerRequest,
    ) {
        let _ = self.try_send_delivery(
            subscriber_id,
            Delivery::ViewerRequestWithdrawn { viewer_request },
        );
    }

    /// Put [`Delivery::PaneListeningPortsChanged`] holding
    /// `pane_listening_ports` on a live subscriber's queue.
    ///
    /// Returns `true` when `subscriber_id` stays registered: the set is on
    /// its queue, or the subscriber is desynced and its next
    /// [`Delivery::Snapshot`] names the set the session holds for it. A
    /// full queue marks the subscriber desynced. Returns `false` for a
    /// subscriber that is unknown or whose receiver is gone, which is
    /// removed.
    #[allow(dead_code)]
    pub(crate) fn send_pane_listening_ports(
        &mut self,
        subscriber_id: SubscriberId,
        pane_listening_ports: Vec<PaneListeningPort>,
    ) -> bool {
        self.send_or_leave_to_snapshot(
            subscriber_id,
            Delivery::PaneListeningPortsChanged(pane_listening_ports),
        )
    }

    /// Add `host_write` behind the host writes that wait for the machine
    /// subscriber `subscriber_id`'s client runs on, live or desynced alike. A
    /// waiting clipboard copy that sets the same clipboard targets, in any
    /// order, is removed first: `pc` and `cp` are the same targets, and `c`
    /// and `pc` are not. A program notification replaces no waiting write,
    /// and no waiting write replaces it. Then, when no wake is on its queue,
    /// put one [`Delivery::HostWrite`] there to wake the thread that writes
    /// the client's connection. A full queue drops that wake and changes no
    /// delivery state: the thread takes the waiting host writes before the
    /// next delivery it reads.
    ///
    /// When host writes the new write does not replace wait, and their bytes
    /// and the bytes of `host_write` together are more than
    /// [`MAX_WAITING_HOST_WRITE_BYTE_COUNT`], `host_write` is refused: no
    /// waiting host write changes, no wake is queued, and a warning is logged.
    /// Example: while a 7 MiB copy for `c` waits, a 7 MiB copy for `p` is
    /// refused, and a 7 MiB copy for `c` replaces the one that waits. A copy
    /// longer than [`MAX_WAITING_HOST_WRITE_BYTE_COUNT`] waits when no host
    /// write it does not replace waits.
    ///
    /// Returns `true` once `host_write` waits. Returns `false`, and adds
    /// nothing, when `subscriber_id` is not registered, awaits its client's
    /// attach answer, or `host_write` is refused. Returns `false` when the
    /// wake finds the receiver gone: the
    /// subscriber is removed with every host write that waits for it. A
    /// subscriber with a wake already on its queue takes no new wake, and its
    /// receiver is not checked. The thread that writes the client's connection
    /// clears that wake when it ends, after its receiver is gone: the next host
    /// write finds the receiver gone.
    ///
    /// # Panics
    /// When a thread panicked while it held the waiting host writes.
    pub(crate) fn queue_host_write(
        &mut self,
        subscriber_id: SubscriberId,
        host_write: HostWrite,
    ) -> bool {
        let Some(subscriber_index) = self.find_subscriber_index(subscriber_id) else {
            return false;
        };
        let subscriber = &self.subscribers[subscriber_index];
        if subscriber.is_awaiting_attach_answer {
            return false;
        }
        {
            let mut waiting_host_writes = subscriber
                .writer_handoff
                .host_writes
                .lock()
                .expect("waiting host writes");
            let kept_byte_count: usize = waiting_host_writes
                .iter()
                .filter(|waiting_host_write| {
                    !host_write.is_clipboard_copy_for_same_targets(waiting_host_write)
                })
                .map(HostWrite::get_byte_count)
                .sum();
            if kept_byte_count > 0
                && kept_byte_count + host_write.get_byte_count() > MAX_WAITING_HOST_WRITE_BYTE_COUNT
            {
                tracing::warn!(
                    subscriber_id = %subscriber_id,
                    waiting_byte_count = kept_byte_count,
                    refused_byte_count = host_write.get_byte_count(),
                    "host write refused; the client reads host writes slower than they arrive"
                );
                return false;
            }
            waiting_host_writes.retain(|waiting_host_write| {
                !host_write.is_clipboard_copy_for_same_targets(waiting_host_write)
            });
            waiting_host_writes.push(host_write);
        }
        if subscriber
            .writer_handoff
            .is_wake_queued
            .swap(true, Ordering::SeqCst)
        {
            return true;
        }
        match subscriber.delivery_sender.try_send(Delivery::HostWrite) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                subscriber.writer_handoff.clear_queued_wake();
                true
            }
            Err(TrySendError::Disconnected(_)) => {
                self.subscribers.remove(subscriber_index);
                false
            }
        }
    }

    /// Put the session live subscriber `subscriber_id`'s client moves to on that
    /// subscriber's queue: `session_id`, and `owner_user_id`, the user id whose
    /// folder of the shared directory advertises it, or `None` for a lookup by
    /// id alone. The thread that writes the client's connection
    /// writes the host writes that waited before the switch was queued
    /// ahead of it.
    ///
    /// Returns `true` once the switch is queued, `false` otherwise
    /// ([`Self::try_send_delivery`]). A dropped switch leaves the client in this
    /// session.
    pub(crate) fn try_send_switch(
        &mut self,
        subscriber_id: SubscriberId,
        session_id: SessionId,
        owner_user_id: Option<u32>,
    ) -> bool {
        match self.try_send_delivery(
            subscriber_id,
            Delivery::SwitchTo {
                session_id,
                owner_user_id,
            },
        ) {
            QueueDeliveryStatus::Sent => true,
            QueueDeliveryStatus::Dropped => {
                tracing::warn!(
                    subscriber_id = %subscriber_id,
                    session_id = %session_id,
                    "session switch dropped; subscriber desynced, awaiting snapshot"
                );
                false
            }
            QueueDeliveryStatus::Skipped => false,
        }
    }

    /// Deliver the session's rejection of command `command_id` to subscriber
    /// `subscriber_id`: `reject_reason`, the hint `help`, and `fired_action`,
    /// the action the client's key fired for the command or `None`.
    ///
    /// A live subscriber takes it on its queue. A live subscriber whose queue
    /// is full becomes desynced, holding the rejection and missing no
    /// delivery. A desynced subscriber holds it
    /// ([`hold_command_rejection`]). The snapshot that returns the subscriber
    /// to live delivery carries what it holds ([`try_resync`](Self::try_resync)).
    /// An unknown subscriber takes nothing, and one whose receiver is gone is
    /// removed.
    pub(crate) fn send_command_rejection(
        &mut self,
        subscriber_id: SubscriberId,
        command_id: CommandId,
        fired_action: Option<ActionReference>,
        reject_reason: RejectReason,
        help: Option<String>,
    ) {
        let Some(subscriber_index) = self.find_subscriber_index(subscriber_id) else {
            return;
        };
        let subscriber = &mut self.subscribers[subscriber_index];
        if let DeliveryState::Desynced {
            held_command_rejections,
            dropped_command_rejection_count,
            ..
        } = &mut subscriber.delivery_state
        {
            hold_command_rejection(
                held_command_rejections,
                dropped_command_rejection_count,
                fired_action,
                reject_reason,
                help,
            );
            return;
        }
        let rejection_delivery = Delivery::CommandRejected {
            command_id,
            fired_action,
            reject_reason,
            help,
        };
        match subscriber.delivery_sender.try_send(rejection_delivery) {
            Ok(()) => {}
            Err(TrySendError::Full(unsent_delivery)) => {
                let mut held_command_rejections = VecDeque::new();
                if let Delivery::CommandRejected {
                    fired_action,
                    reject_reason,
                    help,
                    ..
                } = unsent_delivery
                {
                    held_command_rejections.push_back(HeldCommandRejection {
                        fired_action,
                        reject_reason,
                        help,
                        repeat_count: NonZeroU32::MIN,
                    });
                }
                subscriber.delivery_state = DeliveryState::Desynced {
                    dropped_event_count: 0,
                    held_command_rejections,
                    dropped_command_rejection_count: 0,
                };
                tracing::warn!(
                    subscriber_id = %subscriber_id,
                    %command_id,
                    "command rejection held; subscriber desynced, awaiting snapshot"
                );
            }
            Err(TrySendError::Disconnected(_)) => {
                self.subscribers.remove(subscriber_index);
            }
        }
    }
}

/// Add one command rejection behind `held_command_rejections`, the runs a
/// desynced subscriber holds: `fired_action`, `reject_reason` and `help`.
///
/// A rejection equal to the newest run in all three adds 1 to that run's
/// `repeat_count`, which saturates at [`u32::MAX`]. Any other rejection
/// starts a new run with `repeat_count` 1. A new run that finds
/// [`MAX_HELD_COMMAND_REJECTION_COUNT`] runs held first drops the oldest run
/// and adds 1 to `dropped_command_rejection_count`.
///
/// Example: holding `core:resize-pane-left` with
/// [`RejectReason::MinimumSize`] twice, then `core:resize-pane-right` with the
/// same reason, gives the runs `core:resize-pane-left` ×2 and
/// `core:resize-pane-right` ×1.
fn hold_command_rejection(
    held_command_rejections: &mut VecDeque<HeldCommandRejection>,
    dropped_command_rejection_count: &mut u64,
    fired_action: Option<ActionReference>,
    reject_reason: RejectReason,
    help: Option<String>,
) {
    if let Some(newest_run) = held_command_rejections.back_mut() {
        if newest_run.fired_action == fired_action
            && newest_run.reject_reason == reject_reason
            && newest_run.help == help
        {
            newest_run.repeat_count = newest_run.repeat_count.saturating_add(1);
            return;
        }
    }
    if held_command_rejections.len() == MAX_HELD_COMMAND_REJECTION_COUNT {
        held_command_rejections.pop_front();
        *dropped_command_rejection_count += 1;
    }
    held_command_rejections.push_back(HeldCommandRejection {
        fired_action,
        reject_reason,
        help,
        repeat_count: NonZeroU32::MIN,
    });
}

/// The frame an attached client is sent for one item off its queue, or `None`
/// when no [`SessionEvent`] spells that item.
///
/// A [`Delivery::Frame`] gives `None`: the connection writer sends it as a
/// painted update ([`crate::runtime::painted_update`]), and a client that can
/// paint images receives new RGBA records after it.
///
/// A [`Delivery::Snapshot`] becomes [`SessionEvent::Resync`] carrying the count
/// of missed deliveries, the session's notification queue, the panes the
/// session holds, the held command rejections, and the count of held runs
/// dropped for room. The connection
/// writer sends the snapshot's frame right after it, as a painted update.
///
/// A [`Delivery::NotificationPosted`] becomes
/// [`SessionEvent::NotificationPosted`] carrying the same revision and posted
/// entry.
///
/// A [`Delivery::MouseAnswer`] becomes [`SessionEvent::MouseAnswer`] carrying
/// the id of the round it answers and that round's answers.
///
/// A [`Delivery::HostWrite`] gives `None`: it only wakes the writing thread,
/// and the waiting host writes go out as the frames
/// [`WriterHandoff::take_host_write_events`] lists.
///
/// A [`Delivery::SwitchTo`] becomes [`SessionEvent::SwitchTo`] carrying the id
/// of the session the client attaches to next and the user id whose shared
/// folder advertises it.
///
/// A [`Delivery::CommandRejected`] becomes [`SessionEvent::CommandRejected`]
/// carrying the same command id, fired action, reason and hint. A
/// [`Delivery::ClientActionRequested`] becomes
/// [`SessionEvent::ClientActionRequested`] carrying the same number and
/// action. A [`Delivery::ForwardStartRequested`] becomes
/// [`SessionEvent::ForwardStartRequested`] carrying the same number,
/// direction and ends. A [`Delivery::DownloadOffered`] becomes
/// [`SessionEvent::DownloadOffered`] and a
/// [`Delivery::DownloadOfferWithdrawn`] becomes
/// [`SessionEvent::DownloadOfferWithdrawn`], each carrying the id that its 32
/// bytes hold.
///
/// A [`Delivery::PanePlacementCommitted`] becomes
/// [`SessionEvent::PanePlacementCommitted`] carrying the same command id,
/// source panes, source and destination tabs, and placement target. A
/// [`Delivery::ViewerRequestWithdrawn`] becomes
/// [`SessionEvent::ViewerRequestWithdrawn`] naming the same request. A
/// [`Delivery::PaneAttentionRaised`] becomes
/// [`SessionEvent::PaneAttentionRaised`] carrying the same pane, tab, reason
/// and raise time, and a [`Delivery::PaneAttentionCleared`] becomes
/// [`SessionEvent::PaneAttentionCleared`] carrying the same pane, tab and
/// client. A [`Delivery::PaneRemoved`] becomes [`SessionEvent::PaneRemoved`]
/// carrying the same pane. A [`Delivery::Quit`] becomes
/// [`SessionEvent::Quit`], and a [`Delivery::Restarting`] becomes
/// [`SessionEvent::Restarting`].
///
/// The match names every [`Delivery`] variant and takes no wildcard arm.
#[must_use]
#[deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]
pub fn build_wire_event(delivery: &Delivery) -> Option<SessionEvent> {
    match delivery {
        Delivery::PanePlacementCommitted(pane_placement_committed) => {
            Some(SessionEvent::PanePlacementCommitted {
                command_id: pane_placement_committed.command_id,
                source_pane_ids: pane_placement_committed.source_pane_ids.clone(),
                source_tab_id: pane_placement_committed.source_tab_id,
                destination_tab_id: pane_placement_committed.destination_tab_id,
                placement_target: pane_placement_committed.placement_target.clone(),
            })
        }
        Delivery::PaneAttentionRaised(pane_attention_raised) => {
            Some(SessionEvent::PaneAttentionRaised {
                pane_id: pane_attention_raised.pane_id,
                tab_id: pane_attention_raised.tab_id,
                reason: pane_attention_raised.reason.clone(),
                raised_at: pane_attention_raised.raised_at,
            })
        }
        Delivery::PaneAttentionCleared(pane_attention_cleared) => {
            Some(SessionEvent::PaneAttentionCleared {
                pane_id: pane_attention_cleared.pane_id,
                tab_id: pane_attention_cleared.tab_id,
                client_id: pane_attention_cleared.client_id,
            })
        }
        Delivery::PaneRemoved(pane_removed) => Some(SessionEvent::PaneRemoved {
            pane_id: pane_removed.pane_id,
        }),
        Delivery::Quit => Some(SessionEvent::Quit),
        Delivery::Restarting => Some(SessionEvent::Restarting),
        Delivery::Frame(_) => None,
        Delivery::Snapshot {
            lag_report,
            notification_queue,
            held_panes,
            held_command_rejections,
            dropped_command_rejection_count,
            download_offers,
            pane_listening_ports,
            waiting_viewer_requests,
            ..
        } => Some(SessionEvent::Resync {
            dropped_event_count: lag_report.dropped_event_count,
            notification_queue: NotificationQueue::clone(notification_queue),
            held_panes: held_panes.clone(),
            held_command_rejections: held_command_rejections.clone(),
            dropped_command_rejection_count: *dropped_command_rejection_count,
            download_offers: download_offers
                .iter()
                .map(build_held_download_offer)
                .collect(),
            pane_listening_ports: pane_listening_ports.clone(),
            waiting_viewer_requests: waiting_viewer_requests.clone(),
        }),
        Delivery::NotificationPosted {
            revision,
            posted_entry,
        } => Some(SessionEvent::NotificationPosted {
            revision: *revision,
            posted_entry: NotificationEntry::clone(posted_entry),
        }),
        Delivery::MouseAnswer {
            request_id,
            mouse_answers,
        } => Some(SessionEvent::MouseAnswer {
            request_id: *request_id,
            mouse_answers: mouse_answers.clone(),
        }),
        Delivery::HostWrite => None,
        Delivery::SwitchTo {
            session_id,
            owner_user_id,
        } => Some(SessionEvent::SwitchTo {
            session_id: *session_id,
            owner_user_id: *owner_user_id,
        }),
        Delivery::CommandRejected {
            command_id,
            fired_action,
            reject_reason,
            help,
        } => Some(SessionEvent::CommandRejected {
            command_id: *command_id,
            fired_action: fired_action.clone(),
            reject_reason: *reject_reason,
            help: help.clone(),
        }),
        Delivery::ClientActionRequested {
            client_action_request_id,
            action_reference,
        } => Some(SessionEvent::ClientActionRequested {
            client_action_request_id: *client_action_request_id,
            action_reference: action_reference.clone(),
        }),
        Delivery::DownloadOffered(download_offer_delivery) => {
            let held_download_offer = build_held_download_offer(download_offer_delivery);
            Some(SessionEvent::DownloadOffered {
                download_id: held_download_offer.download_id,
                offer_summary: held_download_offer.offer_summary,
            })
        }
        Delivery::DownloadOfferWithdrawn { download_id_bytes } => {
            Some(SessionEvent::DownloadOfferWithdrawn {
                download_id: TransferId::from_bytes(*download_id_bytes),
            })
        }
        Delivery::PaneListeningPortsChanged(pane_listening_ports) => {
            Some(SessionEvent::PaneListeningPortsChanged {
                pane_listening_ports: pane_listening_ports.clone(),
            })
        }
        Delivery::ViewerRequestWithdrawn { viewer_request } => {
            Some(SessionEvent::ViewerRequestWithdrawn {
                viewer_request: *viewer_request,
            })
        }
        Delivery::ForwardStartRequested {
            forward_start_request_id,
            pane_id,
            direction,
            listen_end,
            connect_end,
        } => Some(SessionEvent::ForwardStartRequested {
            forward_start_request_id: *forward_start_request_id,
            pane_id: *pane_id,
            direction: *direction,
            listen_end: listen_end.clone(),
            connect_end: connect_end.clone(),
        }),
        Delivery::OpenOnViewerRequested {
            open_on_viewer_request_id,
            pane_id,
            targets,
            options,
        } => Some(SessionEvent::OpenOnViewerRequested {
            open_on_viewer_request_id: *open_on_viewer_request_id,
            pane_id: *pane_id,
            targets: targets.clone(),
            options: options.clone(),
        }),
        Delivery::PaneLinkFound {
            request_id,
            pane_link,
        } => Some(SessionEvent::PaneLinkFound {
            request_id: *request_id,
            pane_link: pane_link.clone(),
        }),
        Delivery::ClipboardReadRequested {
            clipboard_read_request_id,
            pane_id,
        } => Some(SessionEvent::ClipboardReadRequested {
            clipboard_read_request_id: *clipboard_read_request_id,
            pane_id: *pane_id,
        }),
        Delivery::ViewerSocketRequested {
            viewer_socket_request_id,
            pane_id,
            variable_name,
        } => Some(SessionEvent::ViewerSocketRequested {
            viewer_socket_request_id: *viewer_socket_request_id,
            pane_id: *pane_id,
            variable_name: variable_name.clone(),
        }),
        Delivery::ViewerSocketFrame { .. } => None,
    }
}

/// The wire form of `download_offer_delivery`: the id its 32 bytes hold, and
/// its summary.
fn build_held_download_offer(download_offer_delivery: &DownloadOfferDelivery) -> HeldDownloadOffer {
    HeldDownloadOffer {
        download_id: TransferId::from_bytes(download_offer_delivery.download_id_bytes),
        offer_summary: download_offer_delivery.offer_summary.clone(),
    }
}

#[cfg(test)]
pub(crate) mod tests;
