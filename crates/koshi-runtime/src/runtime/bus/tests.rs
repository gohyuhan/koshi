//! Tests for [`EventBus`]: subscribers receive distinct ids and published
//! events in order over their own queues, a dropped receiver ends its
//! subscription, and an event that does not fit a full queue desyncs that
//! subscriber only, until a snapshot resyncs it. The quit and the restart each end
//! the stream: each reaches a desynced subscriber as well as a live one, and
//! each raises the bus's ending notice for the queues they do not fit, which
//! keeps the first ending raised, and wakes a writer that waits on such a
//! queue. Then the painted frame: it lands on a live
//! subscriber's queue, is refused by a desynced one, and on a full queue is
//! refused while the subscriber stays live. A frame or a resync snapshot that
//! finds the queue full marks the subscriber's writer handoff owed a frame
//! once, and nothing else marks it. Then a round's mouse answers, which
//! ride the same queue and desync the subscriber when they do not fit. Then
//! the writes for the machine a subscriber's client runs on: they wait in the
//! subscriber's waiting host writes, with their limit, behind one wake on the
//! queue, live or desynced. A full queue drops only the wake, and a resync
//! leaves the waiting writes where they are. Then the session a subscriber's
//! client moves to, which rides the queue the same way, and is refused for an
//! unknown subscriber and for a desynced one. Then a command rejection: it
//! rides the queue of a live subscriber, and a desynced subscriber holds it
//! in runs of equal rejections, at most [`MAX_HELD_COMMAND_REJECTION_COUNT`]
//! runs, until its resync snapshot carries them.
//!
//! Then the wire conversion: one queue item becomes the frame the client is
//! sent, and one host write becomes the frames that carry it. A pane
//! removal reaches every live subscriber and is sent as the pane alone, and a
//! resync is sent with the held panes it carries. An event with no wire form
//! reaches no subscriber and adds to no missed count.

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::thread;
use std::time::{Duration, Instant};

use koshi_core::command::{PanePlacementAnchor, PanePlacementTarget, TiledPlacementTarget};
use koshi_core::event::{
    ConfigReloaded, Event, FloatingPaneMinimizedChanged, FloatingPaneMoved, FloatingPanePinChanged,
    InputModeChanged, LayoutChanged, MouseSelectChanged, PaneClosing, PaneCommandFinished,
    PaneCommandStarted, PaneCreated, PaneFocused, PanePlacementCommitted, PaneProcessExited,
    PaneRemoved, PtyResized, QuitCause, SelectionChanged, TabClosed, TabCreated, TabFocused,
    TabMoved, TerminalTooSmallCause, TerminalTooSmallEntered,
};
use koshi_core::geometry::{Direction, PaneArea, Point, Size};
use koshi_core::ids::{ClientId, CommandId, PaneId, SessionId, SubscriberId, TabId};
use koshi_core::lock::LockMode;
use koshi_core::notification::NotificationQueueOwner;
use koshi_core::process::PtySize;
use koshi_layout::mode::LayoutMode;
use koshi_renderer::snapshot::{ClientSnapshot, LayoutAreaSnapshot, SessionSnapshot, TabSnapshot};
use koshi_test_support::fixtures::{
    build_counting_bytes, build_fixed_epoch_notification_queue, build_test_uuid_with_suffix,
};

use super::*;
use crate::runtime::delivery_queue::PacedReceive;

impl EventBus {
    /// How many subscribers are registered. Counts subscribers whose receiver
    /// is already gone but whose removal awaits the next publish or delivery.
    #[must_use]
    pub(crate) fn count_subscribers(&self) -> usize {
        self.subscribers.len()
    }

    /// The writer handoff of subscriber `subscriber_id`, or `None` when it is
    /// not registered.
    #[must_use]
    pub(crate) fn find_writer_handoff(
        &self,
        subscriber_id: SubscriberId,
    ) -> Option<Arc<WriterHandoff>> {
        self.find_subscriber_index(subscriber_id)
            .map(|subscriber_index| Arc::clone(&self.subscribers[subscriber_index].writer_handoff))
    }
}

/// An empty notification queue of the session
/// `00000000-0000-0000-0000-000000000001`. Equal on every call.
pub(crate) fn build_test_notification_queue() -> Box<NotificationQueue> {
    Box::new(build_fixed_epoch_notification_queue(
        NotificationQueueOwner::Session(SessionId::from_uuid(build_test_uuid_with_suffix(1))),
    ))
}

/// A minimal frame to resync from: one empty tab and no panes.
fn build_test_render_snapshot() -> Box<RenderSnapshot> {
    let tab_id = TabId::new();
    Box::new(RenderSnapshot {
        session_snapshot: SessionSnapshot {
            session_id: SessionId::new(),
            session_name: String::from("session"),
            active_tab_snapshot: TabSnapshot {
                tab_id,
                tab_name: String::from("tab"),
                layout_area: LayoutAreaSnapshot {
                    solved_size: Size {
                        column_count: 80,
                        row_count: 24,
                    },
                    pane_slots: Vec::new(),
                    stack_headers: Vec::new(),
                    layout_mode: LayoutMode::Tiled,
                    is_every_pane_suppressed: false,
                    gap_cell_count: 0,
                },
            },
            tabs_metadata: Vec::new(),
            floating_pane_slots: Vec::new(),
            floating_panes: Vec::new(),
            peers: Vec::new(),
            waiting_pane_count: 0,
        },
        pane_snapshots: Vec::new(),
        client_snapshot: ClientSnapshot {
            client_id: ClientId::new(),
            color_index: 0,
            label: String::new(),
            viewport_size: Size {
                column_count: 80,
                row_count: 24,
            },
            active_tab_id: tab_id,
            focused_pane_id: None,
            active_tab_focused_pane_id: None,
            lock_mode: LockMode::Normal,
            last_settled_lock_command_id: None,
            last_applied_floating_pane_move_command_id: None,
            is_mouse_selection_enabled: false,
            typed_pane_id: None,
            last_applied_placement_command_id: None,
            input_pane_moved_by_others_count: 0,
            dropped_input_request_count: 0,
            last_taken_request_id: 0,
            input_refusal_count: 0,
        },
        placement_preview: None,
    })
}

/// A fixed pane placement into `destination_tab_id`: a split to the right of
/// that tab, under command id `…0002`. Equal on every call with the same tab.
pub(crate) fn build_test_pane_placement_committed(
    destination_tab_id: TabId,
) -> PanePlacementCommitted {
    PanePlacementCommitted {
        command_id: CommandId::from_uuid(build_test_uuid_with_suffix(2)),
        source_pane_ids: vec![PaneId::from_uuid(build_test_uuid_with_suffix(3))],
        source_tab_id: Some(destination_tab_id),
        destination_tab_id: Some(destination_tab_id),
        placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Split {
            destination_tab_id,
            anchor: PanePlacementAnchor::Tab,
            direction: Direction::Right,
        }),
    }
}

/// [`build_test_pane_placement_committed`] under command id `…0004`: a second
/// placement that compares unequal to the first.
pub(crate) fn build_second_test_pane_placement_committed(
    destination_tab_id: TabId,
) -> PanePlacementCommitted {
    PanePlacementCommitted {
        command_id: CommandId::from_uuid(build_test_uuid_with_suffix(4)),
        ..build_test_pane_placement_committed(destination_tab_id)
    }
}

/// [`build_test_pane_placement_committed`] into `destination_tab_id`, as the
/// event a command publishes.
pub(crate) fn build_test_placement_event(destination_tab_id: TabId) -> Event {
    Event::PanePlacementCommitted(build_test_pane_placement_committed(destination_tab_id))
}

/// [`build_second_test_pane_placement_committed`] into `destination_tab_id`,
/// as the event a command publishes.
pub(crate) fn build_second_test_placement_event(destination_tab_id: TabId) -> Event {
    Event::PanePlacementCommitted(build_second_test_pane_placement_committed(
        destination_tab_id,
    ))
}

/// [`build_test_pane_placement_committed`] into `destination_tab_id`, as the
/// item a subscriber's queue holds.
pub(crate) fn build_test_placement_delivery(destination_tab_id: TabId) -> Delivery {
    Delivery::PanePlacementCommitted(build_test_pane_placement_committed(destination_tab_id))
}

/// [`build_second_test_pane_placement_committed`] into `destination_tab_id`,
/// as the item a subscriber's queue holds.
pub(crate) fn build_second_test_placement_delivery(destination_tab_id: TabId) -> Delivery {
    Delivery::PanePlacementCommitted(build_second_test_pane_placement_committed(
        destination_tab_id,
    ))
}

/// Subscribe to `bus`, then end the new subscriber's wait for its client's
/// attach answer: the subscriber starts live.
fn subscribe_live(bus: &mut EventBus) -> (SubscriberId, DeliveryReceiver, Arc<WriterHandoff>) {
    let (subscriber_id, delivery_receiver, writer_handoff) = bus.subscribe();
    bus.release_attach_answer_hold(subscriber_id);
    (subscriber_id, delivery_receiver, writer_handoff)
}

/// Fill every subscriber queue to capacity with
/// [`build_test_pane_placement_committed`] placements into `tab_id`.
fn fill_to_capacity(bus: &mut EventBus, tab_id: TabId) {
    for _ in 0..SUBSCRIBER_QUEUE_CAPACITY {
        bus.publish(&build_test_placement_event(tab_id));
    }
}

#[test]
fn a_new_bus_has_no_subscribers() {
    let bus = EventBus::new();
    assert_eq!(bus.count_subscribers(), 0);
}

#[test]
fn a_new_bus_has_raised_no_ending() {
    let bus = EventBus::new();
    assert_eq!(bus.get_ending_notice().get_session_ending(), None);
}

#[test]
fn publishing_to_a_bus_with_no_subscribers_removes_nobody() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();

    let removed_subscriber_ids = bus.publish(&build_test_placement_event(tab_id));

    assert_eq!(removed_subscriber_ids, Vec::new());
    assert_eq!(bus.count_subscribers(), 0);
    assert!(!bus.has_desynced_subscribers());
}

#[test]
fn a_subscriber_awaiting_its_attach_answer_takes_only_the_stream_end() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, delivery_receiver, writer_handoff) = bus.subscribe();

    bus.publish(&build_test_placement_event(tab_id));
    let queued_frame_number = bus.try_send_frame(subscriber_id, build_test_render_snapshot());
    let is_host_write_queued = bus.queue_host_write(subscriber_id, build_test_copy("c", b"secret"));
    let queued_resync_frame_number = bus.try_resync(
        subscriber_id,
        build_test_render_snapshot(),
        build_test_notification_queue(),
        Vec::new(),
        Vec::new(),
        None,
        Vec::new(),
    );

    assert_eq!(queued_frame_number, None);
    assert!(!is_host_write_queued);
    assert_eq!(queued_resync_frame_number, None);
    assert!(!bus.has_desynced_subscribers());
    assert_eq!(
        bus.list_desynced_subscriber_ids(),
        Vec::<SubscriberId>::new()
    );
    assert_eq!(
        writer_handoff.take_host_write_events(),
        Vec::<SessionEvent>::new()
    );
    assert!(
        delivery_receiver.try_recv().is_err(),
        "nothing reaches the queue"
    );

    bus.publish(&Event::Restarting);

    assert_eq!(delivery_receiver.try_recv(), Ok(Delivery::Restarting));
}

#[test]
fn a_released_subscriber_that_missed_nothing_turns_live_and_takes_its_first_frame() {
    let mut bus = EventBus::new();
    let (subscriber_id, delivery_receiver, _writer_handoff) = bus.subscribe();

    let render_snapshot = build_test_render_snapshot();

    bus.release_attach_answer_hold(subscriber_id);

    assert!(!bus.has_desynced_subscribers());
    assert!(bus.can_take_frame(subscriber_id));
    assert_eq!(
        bus.try_send_frame(subscriber_id, render_snapshot.clone()),
        Some(1)
    );
    assert_eq!(
        delivery_receiver.try_recv(),
        Ok(Delivery::Frame(render_snapshot))
    );
}

#[test]
fn a_released_subscriber_that_missed_a_port_set_takes_it_in_a_resync_snapshot() {
    let mut bus = EventBus::new();
    let (subscriber_id, delivery_receiver, _writer_handoff) = bus.subscribe();

    assert!(bus.send_pane_listening_ports(subscriber_id, Vec::new()));
    bus.release_attach_answer_hold(subscriber_id);

    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
    bus.try_resync(
        subscriber_id,
        build_test_render_snapshot(),
        build_test_notification_queue(),
        Vec::new(),
        Vec::new(),
        Some(Vec::new()),
        Vec::new(),
    );
    let Ok(Delivery::Snapshot {
        lag_report,
        pane_listening_ports,
        ..
    }) = delivery_receiver.try_recv()
    else {
        panic!("the first delivery is a resync snapshot");
    };
    assert_eq!(lag_report.dropped_event_count, 1);
    assert_eq!(pane_listening_ports, Some(Vec::new()));
}

#[test]
fn a_released_subscriber_that_missed_a_delivery_takes_a_resync_snapshot_first() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, delivery_receiver, _writer_handoff) = bus.subscribe();
    bus.publish(&build_test_placement_event(tab_id));
    let render_snapshot = build_test_render_snapshot();

    bus.release_attach_answer_hold(subscriber_id);

    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
    assert!(!bus.can_take_frame(subscriber_id));
    assert_eq!(
        bus.try_resync(
            subscriber_id,
            render_snapshot.clone(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        Some(1)
    );
    assert_eq!(
        delivery_receiver.try_recv(),
        Ok(Delivery::Snapshot {
            held_panes: Vec::new(),
            render_snapshot,
            lag_report: SubscriberLagged {
                subscriber_id,
                dropped_event_count: 1,
            },
            notification_queue: build_test_notification_queue(),
            held_command_rejections: Vec::new(),
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        })
    );
    assert!(bus.can_take_frame(subscriber_id));
}

#[test]
fn subscribers_receive_distinct_ids() {
    let mut bus = EventBus::new();
    let (first_subscriber_id, _first_receiver, _) = subscribe_live(&mut bus);
    let (second_subscriber_id, _second_receiver, _) = subscribe_live(&mut bus);

    assert_ne!(first_subscriber_id, second_subscriber_id);
    assert_eq!(bus.subscribers[0].subscriber_id, first_subscriber_id);
    assert_eq!(bus.subscribers[1].subscriber_id, second_subscriber_id);
}

#[test]
fn a_subscriber_receives_published_events_in_order() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (_subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);

    bus.publish(&build_test_placement_event(tab_id));
    bus.publish(&build_second_test_placement_event(tab_id));

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![
            build_test_placement_delivery(tab_id),
            build_second_test_placement_delivery(tab_id),
        ]
    );
}

#[test]
fn every_subscriber_receives_its_own_copy() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (_first_subscriber_id, first_receiver, _) = subscribe_live(&mut bus);
    let (_second_subscriber_id, second_receiver, _) = subscribe_live(&mut bus);

    bus.publish(&build_test_placement_event(tab_id));

    assert_eq!(
        first_receiver.try_iter().collect::<Vec<_>>(),
        vec![build_test_placement_delivery(tab_id)]
    );
    assert_eq!(
        second_receiver.try_iter().collect::<Vec<_>>(),
        vec![build_test_placement_delivery(tab_id)]
    );
}

#[test]
fn a_dropped_receiver_is_removed_on_the_next_publish() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (_keep_subscriber_id, keep_receiver, _) = subscribe_live(&mut bus);
    let (dropped_subscriber_id, dropped_receiver, _) = subscribe_live(&mut bus);
    drop(dropped_receiver);
    assert_eq!(bus.count_subscribers(), 2);

    let removed_subscriber_ids = bus.publish(&build_test_placement_event(tab_id));

    assert_eq!(removed_subscriber_ids, vec![dropped_subscriber_id]);
    assert_eq!(bus.count_subscribers(), 1);
    assert_eq!(
        keep_receiver.try_iter().collect::<Vec<_>>(),
        vec![build_test_placement_delivery(tab_id)]
    );

    let removed_subscriber_ids = bus.publish(&build_test_placement_event(tab_id));

    assert_eq!(removed_subscriber_ids, Vec::new());
}

#[test]
fn every_dropped_receiver_is_returned_in_subscription_order() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (first_subscriber_id, first_receiver, _) = subscribe_live(&mut bus);
    let (keep_subscriber_id, keep_receiver, _) = subscribe_live(&mut bus);
    let (third_subscriber_id, third_receiver, _) = subscribe_live(&mut bus);
    drop(first_receiver);
    drop(third_receiver);

    let removed_subscriber_ids = bus.publish(&build_test_placement_event(tab_id));

    assert_eq!(
        removed_subscriber_ids,
        vec![first_subscriber_id, third_subscriber_id]
    );
    assert!(bus.has_subscriber(keep_subscriber_id));
    assert_eq!(bus.count_subscribers(), 1);
    assert_eq!(
        keep_receiver.try_iter().collect::<Vec<_>>(),
        vec![build_test_placement_delivery(tab_id)]
    );
}

#[test]
fn an_event_that_does_not_fit_desyncs_that_subscriber_only() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (full_subscriber_id, full_subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    let (fresh_subscriber_id, fresh_subscriber_receiver, _) = subscribe_live(&mut bus);

    bus.publish(&build_second_test_placement_event(tab_id));

    assert!(bus.has_desynced_subscribers());
    assert_eq!(bus.list_desynced_subscriber_ids(), vec![full_subscriber_id]);

    // The fresh subscriber is untouched and still receiving.
    assert_eq!(
        fresh_subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![build_second_test_placement_delivery(tab_id)]
    );
    assert!(bus.has_subscriber(fresh_subscriber_id));

    // Draining the desynced queue does not resume it: nothing further arrives
    // until a snapshot lands.
    assert_eq!(
        full_subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![build_test_placement_delivery(tab_id); SUBSCRIBER_QUEUE_CAPACITY]
    );
    bus.publish(&build_test_placement_event(tab_id));
    bus.publish(&build_second_test_placement_event(tab_id));
    assert_eq!(
        full_subscriber_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
    assert_eq!(bus.list_desynced_subscriber_ids(), vec![full_subscriber_id]);
    assert_eq!(bus.count_subscribers(), 2);
}

#[test]
fn a_resync_onto_a_still_full_queue_fails_and_leaves_the_subscriber_desynced() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));
    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);

    assert_eq!(
        bus.try_resync(
            subscriber_id,
            build_test_render_snapshot(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        None
    );

    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
    // Nothing was queued: the backlog is still exactly the pre-gap events.
    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![build_test_placement_delivery(tab_id); SUBSCRIBER_QUEUE_CAPACITY]
    );
}

#[test]
fn a_resync_queues_the_snapshot_behind_the_backlog_and_ahead_of_live_events() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));

    // Leave two pre-gap events on the queue so the ordering is visible.
    for _ in 0..SUBSCRIBER_QUEUE_CAPACITY - 2 {
        assert_eq!(
            subscriber_receiver.recv().unwrap(),
            build_test_placement_delivery(tab_id)
        );
    }

    let render_snapshot = build_test_render_snapshot();
    assert_eq!(
        bus.try_resync(
            subscriber_id,
            render_snapshot.clone(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        Some(1)
    );
    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());

    bus.publish(&build_second_test_placement_event(tab_id));

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![
            build_test_placement_delivery(tab_id),
            build_test_placement_delivery(tab_id),
            Delivery::Snapshot {
                held_panes: Vec::new(),
                render_snapshot,
                notification_queue: build_test_notification_queue(),
                lag_report: SubscriberLagged {
                    subscriber_id,
                    dropped_event_count: 1,
                },
                held_command_rejections: Vec::new(),
                dropped_command_rejection_count: 0,
                download_offers: Vec::new(),
                pane_listening_ports: None,
                waiting_viewer_requests: Vec::new(),
            },
            build_second_test_placement_delivery(tab_id),
        ]
    );
}

#[test]
fn the_dropped_count_holds_the_trigger_plus_every_withheld_event() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);

    // The trigger, then three withheld events: 1 + 3 = 4.
    bus.publish(&build_second_test_placement_event(tab_id));
    for _ in 0..3 {
        bus.publish(&build_test_placement_event(tab_id));
    }

    assert_eq!(
        subscriber_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );
    let render_snapshot = build_test_render_snapshot();
    assert_eq!(
        bus.try_resync(
            subscriber_id,
            render_snapshot.clone(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        Some(1)
    );

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Snapshot {
            held_panes: Vec::new(),
            render_snapshot,
            notification_queue: build_test_notification_queue(),
            lag_report: SubscriberLagged {
                subscriber_id,
                dropped_event_count: 4,
            },
            held_command_rejections: Vec::new(),
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        }]
    );
}

#[test]
fn a_live_subscriber_whose_queue_is_full_misses_the_restart() {
    // The queue is bounded: the restart is dropped like any other event that
    // does not fit. The ending notice holds it, and the client's writing
    // thread reads the notice.
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);

    bus.publish(&Event::Restarting);

    assert_eq!(
        bus.get_ending_notice().get_session_ending(),
        Some(SessionEnding::Restarting)
    );
    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
    let queued_deliveries = subscriber_receiver.try_iter().collect::<Vec<_>>();
    assert_eq!(queued_deliveries.len(), SUBSCRIBER_QUEUE_CAPACITY);
    assert!(
        queued_deliveries
            .iter()
            .all(|delivery| *delivery == build_test_placement_delivery(tab_id)),
        "the queue must hold its backlog and nothing else"
    );
}

#[test]
fn an_ending_that_finds_a_full_queue_wakes_a_writer_held_on_the_frame_at_its_head() {
    // The frame at the head is held while no frame may go, and the queue is
    // full behind it: the restart finds no room. The bus wakes the waiting
    // writer, and the writer reads the raised notice before its deadline.
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    assert_eq!(
        bus.try_send_frame(subscriber_id, build_test_render_snapshot()),
        Some(1)
    );
    let tab_id = TabId::new();
    for _ in 1..SUBSCRIBER_QUEUE_CAPACITY {
        bus.publish(&build_test_placement_event(tab_id));
    }
    let ending_notice = Arc::clone(bus.get_ending_notice());
    let wait_deadline = Instant::now() + Duration::from_secs(5);

    let publishing_thread = thread::spawn(move || {
        bus.publish(&Event::Restarting);
        bus
    });
    assert_eq!(
        subscriber_receiver.recv_paced(Some(wait_deadline), false, &ending_notice),
        PacedReceive::SessionEnding
    );
    assert!(
        Instant::now() < wait_deadline,
        "the bus's wake ends the wait before its deadline"
    );
    let bus = publishing_thread
        .join()
        .expect("the publishing thread finishes");
    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
}

#[test]
fn publishing_the_quit_raises_the_ending_notice_and_delivers_it() {
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);

    let removed_subscriber_ids = bus.publish(&Event::Quit(QuitCause::Requested));

    assert_eq!(removed_subscriber_ids, Vec::new());
    assert_eq!(
        bus.get_ending_notice().get_session_ending(),
        Some(SessionEnding::Quit)
    );
    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Quit]
    );
    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());
    assert!(bus.has_subscriber(subscriber_id));
}

#[test]
fn the_ending_notice_keeps_the_first_ending_it_was_raised_with() {
    let mut bus = EventBus::new();
    let (_subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);

    bus.publish(&Event::Restarting);
    bus.publish(&Event::Quit(QuitCause::Requested));

    assert_eq!(
        bus.get_ending_notice().get_session_ending(),
        Some(SessionEnding::Restarting)
    );
    // Both events still ride the queue; only the notice is set once.
    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Restarting, Delivery::Quit,]
    );
}

#[test]
fn a_desynced_subscriber_is_told_the_session_is_restarting() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));
    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
    // The client drains its backlog, so the queue has room again while the
    // subscriber is still awaiting its snapshot.
    assert_eq!(
        subscriber_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );

    bus.publish(&Event::Restarting);

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Restarting]
    );
}

#[test]
fn a_desynced_subscriber_is_told_the_session_quit() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));
    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
    assert_eq!(
        subscriber_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );

    bus.publish(&Event::Quit(QuitCause::Requested));

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Quit]
    );
}

#[test]
fn a_last_frame_that_does_not_fit_a_desynced_queue_is_counted() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));

    // The queue is still full, so the restart does not fit either: the count
    // holds the event that desynced the subscriber plus this one.
    bus.publish(&Event::Restarting);

    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
    assert_eq!(
        subscriber_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );
    let render_snapshot = build_test_render_snapshot();
    assert_eq!(
        bus.try_resync(
            subscriber_id,
            render_snapshot.clone(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        Some(1)
    );
    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Snapshot {
            held_panes: Vec::new(),
            render_snapshot,
            notification_queue: build_test_notification_queue(),
            lag_report: SubscriberLagged {
                subscriber_id,
                dropped_event_count: 2,
            },
            held_command_rejections: Vec::new(),
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        }]
    );
}

#[test]
fn a_desynced_subscriber_whose_receiver_is_gone_is_removed_by_the_resync() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));
    assert_eq!(
        subscriber_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );
    drop(subscriber_receiver);

    assert_eq!(
        bus.try_resync(
            subscriber_id,
            build_test_render_snapshot(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        None
    );

    assert!(!bus.has_subscriber(subscriber_id));
    assert_eq!(bus.count_subscribers(), 0);
    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());
}

#[test]
fn a_resync_of_a_live_or_unknown_subscriber_does_nothing() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    bus.publish(&build_test_placement_event(tab_id));

    assert_eq!(
        bus.try_resync(
            subscriber_id,
            build_test_render_snapshot(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        None
    );
    assert_eq!(
        bus.try_resync(
            SubscriberId::new(),
            build_test_render_snapshot(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        None
    );

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![build_test_placement_delivery(tab_id)]
    );
    assert_eq!(bus.count_subscribers(), 1);
}

#[test]
fn a_second_desync_counts_from_one_again() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);

    // First gap: the trigger plus two more withheld events.
    bus.publish(&build_second_test_placement_event(tab_id));
    for _ in 0..2 {
        bus.publish(&build_test_placement_event(tab_id));
    }
    assert_eq!(
        subscriber_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );
    assert_eq!(
        bus.try_resync(
            subscriber_id,
            build_test_render_snapshot(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        Some(1)
    );
    assert_eq!(subscriber_receiver.try_iter().count(), 1);

    // Second gap, on a queue refilled from scratch: the count restarts.
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));
    assert_eq!(
        subscriber_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );
    let render_snapshot = build_test_render_snapshot();
    assert_eq!(
        bus.try_resync(
            subscriber_id,
            render_snapshot.clone(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        Some(2)
    );

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Snapshot {
            held_panes: Vec::new(),
            render_snapshot,
            notification_queue: build_test_notification_queue(),
            lag_report: SubscriberLagged {
                subscriber_id,
                dropped_event_count: 1,
            },
            held_command_rejections: Vec::new(),
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        }]
    );
}

#[test]
fn a_resync_of_a_just_resynced_subscriber_does_nothing() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));
    assert_eq!(
        subscriber_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );
    assert_eq!(
        bus.try_resync(
            subscriber_id,
            build_test_render_snapshot(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        Some(1)
    );
    assert_eq!(subscriber_receiver.try_iter().count(), 1);

    assert_eq!(
        bus.try_resync(
            subscriber_id,
            build_test_render_snapshot(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        None
    );

    // No second frame was queued, and the subscriber is still live.
    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());
    bus.publish(&build_test_placement_event(tab_id));
    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![build_test_placement_delivery(tab_id)]
    );
}

#[test]
fn every_desynced_subscriber_is_listed_in_subscription_order() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (first_subscriber_id, first_receiver, _) = subscribe_live(&mut bus);
    let (second_subscriber_id, second_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    let (live_subscriber_id, _live_receiver, _) = subscribe_live(&mut bus);

    bus.publish(&build_second_test_placement_event(tab_id));

    assert_eq!(
        bus.list_desynced_subscriber_ids(),
        vec![first_subscriber_id, second_subscriber_id]
    );
    assert!(bus.has_subscriber(live_subscriber_id));
    assert_eq!(bus.count_subscribers(), 3);

    // Resyncing the first leaves the second listed, still in order.
    assert_eq!(first_receiver.try_iter().count(), SUBSCRIBER_QUEUE_CAPACITY);
    assert_eq!(
        bus.try_resync(
            first_subscriber_id,
            build_test_render_snapshot(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        Some(1)
    );
    assert_eq!(
        bus.list_desynced_subscriber_ids(),
        vec![second_subscriber_id]
    );
    assert_eq!(
        second_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );
}

#[test]
fn a_desynced_subscriber_whose_receiver_is_gone_survives_every_publish() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));
    drop(subscriber_receiver);

    // Withholding means no send, so no publish ever learns the receiver is
    // gone: the resync is the only thing that reaps it.
    let removed_subscriber_ids = bus.publish(&build_test_placement_event(tab_id));

    assert_eq!(removed_subscriber_ids, Vec::new());
    assert!(bus.has_subscriber(subscriber_id));
    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);

    assert_eq!(
        bus.try_resync(
            subscriber_id,
            build_test_render_snapshot(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        None
    );

    assert!(!bus.has_subscriber(subscriber_id));
    assert_eq!(bus.count_subscribers(), 0);
}

#[test]
fn unsubscribing_an_unknown_id_changes_nothing() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);

    bus.unsubscribe(SubscriberId::new());

    assert!(bus.has_subscriber(subscriber_id));
    assert_eq!(bus.count_subscribers(), 1);
    bus.publish(&build_test_placement_event(tab_id));
    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![build_test_placement_delivery(tab_id)]
    );
}

#[test]
fn unsubscribing_a_desynced_subscriber_clears_it_from_the_desynced_list() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, _subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));
    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);

    bus.unsubscribe(subscriber_id);

    assert!(!bus.has_subscriber(subscriber_id));
    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());
    assert!(!bus.has_desynced_subscribers());
    assert_eq!(bus.count_subscribers(), 0);
}

#[test]
fn unsubscribe_removes_that_subscriber_only() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (gone_subscriber_id, gone_receiver, _) = subscribe_live(&mut bus);
    let (keep_subscriber_id, keep_receiver, _) = subscribe_live(&mut bus);

    bus.unsubscribe(gone_subscriber_id);

    assert!(!bus.has_subscriber(gone_subscriber_id));
    assert!(bus.has_subscriber(keep_subscriber_id));
    assert_eq!(bus.count_subscribers(), 1);

    bus.publish(&build_test_placement_event(tab_id));
    assert_eq!(
        gone_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
    assert_eq!(
        keep_receiver.try_iter().collect::<Vec<_>>(),
        vec![build_test_placement_delivery(tab_id)]
    );
}

#[test]
fn a_frame_lands_on_a_live_subscribers_queue() {
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    let render_snapshot = build_test_render_snapshot();

    assert_eq!(
        bus.try_send_frame(subscriber_id, render_snapshot.clone()),
        Some(1)
    );

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Frame(render_snapshot)]
    );
    assert_eq!(bus.count_subscribers(), 1);
}

#[test]
fn a_frame_for_an_unknown_subscriber_is_refused() {
    let mut bus = EventBus::new();
    let (_subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);

    assert_eq!(
        bus.try_send_frame(SubscriberId::new(), build_test_render_snapshot()),
        None
    );

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
    assert_eq!(bus.count_subscribers(), 1);
}

#[test]
fn a_frame_for_a_desynced_subscriber_is_refused_and_queues_nothing() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));
    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
    // Drained, so a refusal here cannot be a full queue.
    assert_eq!(
        subscriber_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );

    assert_eq!(
        bus.try_send_frame(subscriber_id, build_test_render_snapshot()),
        None
    );

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
    assert_eq!(bus.count_subscribers(), 1);
}

#[test]
fn a_frame_that_does_not_fit_is_refused_and_leaves_the_subscriber_live() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);

    assert_eq!(
        bus.try_send_frame(subscriber_id, build_test_render_snapshot()),
        None
    );

    // A refused frame is not a gap in the stream: the next frame supersedes it,
    // and the subscriber keeps receiving with no snapshot.
    assert!(!bus.has_desynced_subscribers());
    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());
    assert_eq!(bus.count_subscribers(), 1);
    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![build_test_placement_delivery(tab_id); SUBSCRIBER_QUEUE_CAPACITY]
    );

    let render_snapshot = build_test_render_snapshot();
    assert_eq!(
        bus.try_send_frame(subscriber_id, render_snapshot.clone()),
        Some(1)
    );
    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Frame(render_snapshot)]
    );
}

#[test]
fn a_frame_that_does_not_fit_marks_one_owed_frame_and_a_frame_that_fits_marks_none() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);
    assert_eq!(
        bus.try_send_frame(subscriber_id, build_test_render_snapshot()),
        Some(1)
    );
    assert!(!writer_handoff.take_owed_frame_mark());
    assert_eq!(subscriber_receiver.try_iter().count(), 1);
    fill_to_capacity(&mut bus, tab_id);
    assert!(!writer_handoff.take_owed_frame_mark());

    assert_eq!(
        bus.try_send_frame(subscriber_id, build_test_render_snapshot()),
        None
    );

    assert!(writer_handoff.take_owed_frame_mark());
    assert!(!writer_handoff.take_owed_frame_mark());
}

#[test]
fn a_resync_snapshot_that_does_not_fit_marks_one_owed_frame_and_the_dropped_event_marks_none() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, _subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));
    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
    assert!(!writer_handoff.take_owed_frame_mark());

    assert_eq!(
        bus.try_resync(
            subscriber_id,
            build_test_render_snapshot(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        None
    );

    assert!(writer_handoff.take_owed_frame_mark());
    assert!(!writer_handoff.take_owed_frame_mark());
}

#[test]
fn a_subscriber_whose_receiver_is_gone_is_removed_by_the_frame() {
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    drop(subscriber_receiver);

    assert_eq!(
        bus.try_send_frame(subscriber_id, build_test_render_snapshot()),
        None
    );

    assert!(!bus.has_subscriber(subscriber_id));
    assert_eq!(bus.count_subscribers(), 0);
}

#[test]
fn an_answer_lands_on_a_live_subscribers_queue() {
    let pane_id = PaneId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);

    assert!(bus.try_send_mouse_answer(
        subscriber_id,
        9,
        vec![
            MouseAnswer::Scrolled {
                pane_id,
                top_row_number: Some(41),
            },
            MouseAnswer::Resized {
                pane_id,
                border_side: Direction::Up,
                resize_step: -1,
                applied_cell_count: 3,
            },
        ]
    ));

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::MouseAnswer {
            request_id: 9,
            mouse_answers: vec![
                MouseAnswer::Scrolled {
                    pane_id,
                    top_row_number: Some(41),
                },
                MouseAnswer::Resized {
                    pane_id,
                    border_side: Direction::Up,
                    resize_step: -1,
                    applied_cell_count: 3,
                },
            ],
        }]
    );
    assert_eq!(bus.count_subscribers(), 1);
}

#[test]
fn a_round_with_nothing_to_report_lands_as_an_empty_list() {
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);

    assert!(bus.try_send_mouse_answer(subscriber_id, 1, Vec::new()));

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::MouseAnswer {
            request_id: 1,
            mouse_answers: Vec::new(),
        }]
    );
    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());
}

#[test]
fn a_mouse_answer_for_an_unknown_subscriber_is_refused() {
    let mut bus = EventBus::new();
    let (_subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);

    assert!(!bus.try_send_mouse_answer(SubscriberId::new(), 4, Vec::new()));

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
    assert_eq!(bus.count_subscribers(), 1);
}

#[test]
fn a_mouse_answer_for_a_desynced_subscriber_is_refused_and_queues_nothing() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));
    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
    // Drained, so a refusal here cannot be a full queue.
    assert_eq!(
        subscriber_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );

    assert!(!bus.try_send_mouse_answer(subscriber_id, 5, Vec::new()));

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
    assert_eq!(bus.count_subscribers(), 1);
}

#[test]
fn a_mouse_answer_that_does_not_fit_desyncs_the_subscriber_and_a_resync_follows() {
    // A lost answer leaves the viewer's drag anchor where it was, so it may not
    // pass silently: the desync it causes is what puts a fresh frame on the
    // queue.
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);

    assert!(!bus.try_send_mouse_answer(
        subscriber_id,
        7,
        vec![MouseAnswer::Scrolled {
            pane_id,
            top_row_number: Some(12),
        }]
    ));

    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);

    // The event published next is withheld, not delivered on top of the gap,
    // and counted: 1 for the lost answer plus 1 for it.
    bus.publish(&build_second_test_placement_event(tab_id));
    assert_eq!(
        subscriber_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );

    let render_snapshot = build_test_render_snapshot();
    assert_eq!(
        bus.try_resync(
            subscriber_id,
            render_snapshot.clone(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        Some(1)
    );

    let queued_deliveries: Vec<_> = subscriber_receiver.try_iter().collect();
    assert_eq!(
        queued_deliveries,
        vec![Delivery::Snapshot {
            held_panes: Vec::new(),
            render_snapshot,
            notification_queue: build_test_notification_queue(),
            lag_report: SubscriberLagged {
                subscriber_id,
                dropped_event_count: 2,
            },
            held_command_rejections: Vec::new(),
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        }]
    );
    assert_eq!(
        build_wire_event(&queued_deliveries[0]),
        Some(SessionEvent::Resync {
            dropped_event_count: 2,
            notification_queue: *build_test_notification_queue(),
            held_panes: Vec::new(),
            held_command_rejections: Vec::new(),
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        })
    );
    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());
}

#[test]
fn a_subscriber_whose_receiver_is_gone_is_removed_by_its_mouse_answer() {
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    drop(subscriber_receiver);

    assert!(!bus.try_send_mouse_answer(subscriber_id, 2, Vec::new()));

    assert!(!bus.has_subscriber(subscriber_id));
    assert_eq!(bus.count_subscribers(), 0);
}

/// The pane that every copy of [`build_test_copy`] is made in.
fn build_test_copy_pane_id() -> PaneId {
    PaneId::from_uuid(build_test_uuid_with_suffix(52))
}

/// The host write a copy of `copied_bytes` to `clipboard_targets` makes in one
/// fixed pane.
pub(crate) fn build_test_copy(clipboard_targets: &str, copied_bytes: &[u8]) -> HostWrite {
    HostWrite::from_clipboard_copy(
        build_test_copy_pane_id(),
        clipboard_targets,
        copied_bytes.to_vec(),
        true,
    )
}

/// The copy of `copied_bytes` that the person made in `pane_id` with koshi's
/// own copy action, to the clipboard `c`.
pub(crate) fn build_person_copy_event(pane_id: PaneId, copied_bytes: &[u8]) -> SessionEvent {
    SessionEvent::ClipboardCopyRequested {
        pane_id,
        clipboard_targets: "c".to_owned(),
        copied_bytes: copied_bytes.to_vec(),
        is_program_copy: false,
    }
}

/// The frame of a copy that fits one frame. `clipboard_targets` is in byte
/// order.
pub(crate) fn build_copy_event(
    pane_id: PaneId,
    clipboard_targets: &str,
    copied_bytes: &[u8],
) -> SessionEvent {
    SessionEvent::ClipboardCopyRequested {
        pane_id,
        clipboard_targets: clipboard_targets.to_string(),
        copied_bytes: copied_bytes.to_vec(),
        is_program_copy: true,
    }
}

/// The frame of the copy [`build_test_copy`] makes from the same arguments,
/// when that copy fits one frame.
pub(crate) fn build_test_copy_event(clipboard_targets: &str, copied_bytes: &[u8]) -> SessionEvent {
    build_copy_event(build_test_copy_pane_id(), clipboard_targets, copied_bytes)
}

/// The two frames of the copy [`build_test_copy`] makes from the same
/// arguments, when that copy is longer than one frame and not longer than two.
pub(crate) fn build_test_copy_events_of_two_runs(
    clipboard_targets: &str,
    copied_bytes: &[u8],
) -> Vec<SessionEvent> {
    let (part_bytes, last_run_bytes) = copied_bytes.split_at(MAX_CLIPBOARD_COPY_PART_BYTE_COUNT);
    vec![
        SessionEvent::ClipboardCopyPart {
            copied_bytes: part_bytes.to_vec(),
        },
        build_test_copy_event(clipboard_targets, last_run_bytes),
    ]
}

/// How many bytes a waiting copy holds that leaves room for 3 bytes more under
/// the 12582912 bytes of [`MAX_WAITING_HOST_WRITE_BYTE_COUNT`].
const NEAR_LIMIT_COPIED_BYTE_COUNT: usize = 12_582_909;

#[test]
fn a_clipboard_copy_keeps_its_pane_and_bytes_and_its_targets_in_byte_order() {
    assert_eq!(
        build_test_copy("pc", b"hello"),
        HostWrite::ClipboardCopy {
            pane_id: build_test_copy_pane_id(),
            clipboard_targets: "cp".to_string(),
            copied_bytes: b"hello".to_vec(),
            is_program_copy: true,
        }
    );
}

#[test]
fn a_host_write_waits_for_the_subscriber_and_queues_one_wake() {
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);

    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", b"hello")));

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<Delivery>>(),
        vec![Delivery::HostWrite]
    );
    assert_eq!(
        writer_handoff.take_host_write_events(),
        vec![build_test_copy_event("c", b"hello")]
    );
    assert_eq!(
        writer_handoff.take_host_write_events(),
        Vec::<SessionEvent>::new()
    );
    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());
}

#[test]
fn host_writes_behind_a_queued_wake_wait_in_order_with_no_second_wake() {
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);

    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", b"first")));
    assert!(bus.queue_host_write(subscriber_id, build_test_copy("p", b"second")));
    assert!(bus.queue_host_write(subscriber_id, build_test_copy("q", b"third")));

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<Delivery>>(),
        vec![Delivery::HostWrite]
    );
    assert_eq!(
        writer_handoff.take_host_write_events(),
        vec![
            build_test_copy_event("c", b"first"),
            build_test_copy_event("p", b"second"),
            build_test_copy_event("q", b"third"),
        ]
    );
}

#[test]
fn a_program_notification_and_a_clipboard_copy_never_replace_each_other() {
    let mut bus = EventBus::new();
    let (subscriber_id, _subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);
    let notification_bytes = b"\x1b]9;done\x1b\\".to_vec();

    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", b"first")));
    assert!(bus.queue_host_write(
        subscriber_id,
        HostWrite::ProgramNotification {
            host_write_bytes: notification_bytes.clone()
        }
    ));
    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", b"second")));

    assert_eq!(
        writer_handoff.take_host_write_events(),
        vec![
            SessionEvent::HostWrite {
                host_write_bytes: notification_bytes.clone(),
            },
            build_test_copy_event("c", b"second"),
        ]
    );

    assert!(bus.queue_host_write(
        subscriber_id,
        HostWrite::ProgramNotification {
            host_write_bytes: notification_bytes.clone()
        }
    ));
    assert!(bus.queue_host_write(subscriber_id, build_test_copy("p", b"third")));

    assert_eq!(
        writer_handoff.take_host_write_events(),
        vec![
            SessionEvent::HostWrite {
                host_write_bytes: notification_bytes,
            },
            build_test_copy_event("p", b"third"),
        ]
    );
}

#[test]
fn a_host_write_after_the_wake_is_read_queues_a_new_wake() {
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);
    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", b"first")));
    assert_eq!(subscriber_receiver.try_recv(), Ok(Delivery::HostWrite));
    writer_handoff.clear_queued_wake();
    assert_eq!(
        writer_handoff.take_host_write_events(),
        vec![build_test_copy_event("c", b"first")]
    );

    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", b"second")));

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<Delivery>>(),
        vec![Delivery::HostWrite]
    );
    assert_eq!(
        writer_handoff.take_host_write_events(),
        vec![build_test_copy_event("c", b"second")]
    );
}

#[test]
fn a_host_write_past_the_limit_beside_other_targets_is_refused_and_queues_no_wake() {
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);
    let waiting_copied_bytes = vec![b'a'; NEAR_LIMIT_COPIED_BYTE_COUNT];
    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", &waiting_copied_bytes)));
    assert_eq!(subscriber_receiver.try_recv(), Ok(Delivery::HostWrite));
    writer_handoff.clear_queued_wake();

    assert!(!bus.queue_host_write(subscriber_id, build_test_copy("p", b"bcde")));

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<Delivery>>(),
        Vec::new()
    );
    assert_eq!(
        writer_handoff.take_host_write_events(),
        build_test_copy_events_of_two_runs("c", &waiting_copied_bytes)
    );
}

#[test]
fn waiting_host_writes_up_to_the_limit_keep_every_byte() {
    let mut bus = EventBus::new();
    let (subscriber_id, _subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);
    let waiting_copied_bytes = vec![b'a'; NEAR_LIMIT_COPIED_BYTE_COUNT];
    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", &waiting_copied_bytes)));

    assert!(bus.queue_host_write(subscriber_id, build_test_copy("p", b"bcd")));

    let mut expected_events = build_test_copy_events_of_two_runs("c", &waiting_copied_bytes);
    expected_events.push(build_test_copy_event("p", b"bcd"));
    assert_eq!(writer_handoff.take_host_write_events(), expected_events);
}

#[test]
fn a_program_notification_past_the_limit_beside_a_waiting_copy_is_refused() {
    let mut bus = EventBus::new();
    let (subscriber_id, _subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);
    let waiting_copied_bytes = vec![b'a'; NEAR_LIMIT_COPIED_BYTE_COUNT];
    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", &waiting_copied_bytes)));

    assert!(!bus.queue_host_write(
        subscriber_id,
        HostWrite::ProgramNotification {
            host_write_bytes: b"\x1b]9;\x07".to_vec(),
        }
    ));

    assert_eq!(
        writer_handoff.take_host_write_events(),
        build_test_copy_events_of_two_runs("c", &waiting_copied_bytes)
    );
}

#[test]
fn a_host_write_for_the_same_targets_replaces_the_waiting_one_past_the_limit() {
    let mut bus = EventBus::new();
    let (subscriber_id, _subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);
    assert!(bus.queue_host_write(
        subscriber_id,
        build_test_copy("c", &vec![b'a'; NEAR_LIMIT_COPIED_BYTE_COUNT])
    ));

    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", b"bcde")));

    assert_eq!(
        writer_handoff.take_host_write_events(),
        vec![build_test_copy_event("c", b"bcde")]
    );
}

#[test]
fn a_host_write_replaces_only_the_waiting_ones_for_the_same_targets_in_any_order() {
    let mut bus = EventBus::new();
    let (subscriber_id, _subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);
    assert!(bus.queue_host_write(subscriber_id, build_test_copy("pc", b"first")));
    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", b"second")));

    assert!(bus.queue_host_write(subscriber_id, build_test_copy("cp", b"third")));

    assert_eq!(
        writer_handoff.take_host_write_events(),
        vec![
            build_test_copy_event("c", b"second"),
            build_test_copy_event("cp", b"third")
        ]
    );
}

#[test]
fn a_host_write_longer_than_the_limit_with_nothing_waiting_waits_whole() {
    let mut bus = EventBus::new();
    let (subscriber_id, _subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);
    let copied_bytes = build_counting_bytes(MAX_WAITING_HOST_WRITE_BYTE_COUNT + 1);

    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", &copied_bytes)));

    assert_eq!(
        writer_handoff.take_host_write_events(),
        build_test_copy_events_of_two_runs("c", &copied_bytes)
    );
}

#[test]
fn a_host_write_longer_than_the_limit_replaces_the_waiting_one_for_the_same_targets() {
    let mut bus = EventBus::new();
    let (subscriber_id, _subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);
    let copied_bytes = build_counting_bytes(MAX_WAITING_HOST_WRITE_BYTE_COUNT + 1);
    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", b"older")));

    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", &copied_bytes)));

    assert_eq!(
        writer_handoff.take_host_write_events(),
        build_test_copy_events_of_two_runs("c", &copied_bytes)
    );
}

#[test]
fn a_host_write_for_an_unknown_subscriber_is_refused() {
    let mut bus = EventBus::new();
    let (_subscriber_id, subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);

    assert!(!bus.queue_host_write(SubscriberId::new(), build_test_copy("c", b"hello")));

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
    assert_eq!(
        writer_handoff.take_host_write_events(),
        Vec::<SessionEvent>::new()
    );
    assert_eq!(bus.count_subscribers(), 1);
    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());
}

#[test]
fn a_full_queue_drops_only_the_wake_and_the_next_host_write_queues_one() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);

    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", b"hello")));

    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());
    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<Delivery>>(),
        vec![build_test_placement_delivery(tab_id); SUBSCRIBER_QUEUE_CAPACITY]
    );
    assert!(bus.queue_host_write(subscriber_id, build_test_copy("p", b"next")));
    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<Delivery>>(),
        vec![Delivery::HostWrite]
    );
    assert_eq!(
        writer_handoff.take_host_write_events(),
        vec![
            build_test_copy_event("c", b"hello"),
            build_test_copy_event("p", b"next"),
        ]
    );
}

#[test]
fn a_desynced_subscriber_with_room_on_its_queue_takes_the_wake() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));
    assert_eq!(
        subscriber_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );

    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", b"hello")));

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<Delivery>>(),
        vec![Delivery::HostWrite]
    );
    assert_eq!(
        writer_handoff.take_host_write_events(),
        vec![build_test_copy_event("c", b"hello")]
    );
    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
}

#[test]
fn waiting_host_writes_outlast_a_resync_that_fills_the_last_free_slot() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));
    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", b"hello")));
    assert_eq!(
        subscriber_receiver.try_recv(),
        Ok(build_test_placement_delivery(tab_id))
    );

    let render_snapshot = build_test_render_snapshot();
    assert_eq!(
        bus.try_resync(
            subscriber_id,
            render_snapshot.clone(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        Some(1)
    );

    let queued_deliveries: Vec<Delivery> = subscriber_receiver.try_iter().collect();
    assert_eq!(queued_deliveries.len(), SUBSCRIBER_QUEUE_CAPACITY);
    assert_eq!(
        queued_deliveries.last(),
        Some(&Delivery::Snapshot {
            held_panes: Vec::new(),
            render_snapshot,
            notification_queue: build_test_notification_queue(),
            lag_report: SubscriberLagged {
                subscriber_id,
                dropped_event_count: 1,
            },
            held_command_rejections: Vec::new(),
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        })
    );
    assert_eq!(
        writer_handoff.take_host_write_events(),
        vec![build_test_copy_event("c", b"hello")]
    );
}

#[test]
fn a_subscriber_whose_receiver_is_gone_is_removed_by_the_host_write() {
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _writer_handoff) = subscribe_live(&mut bus);
    drop(subscriber_receiver);

    assert!(!bus.queue_host_write(subscriber_id, build_test_copy("c", b"hello")));

    assert!(!bus.has_subscriber(subscriber_id));
    assert_eq!(bus.count_subscribers(), 0);
    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());
}

#[test]
fn a_host_write_wake_has_no_wire_frame() {
    assert_eq!(build_wire_event(&Delivery::HostWrite), None);
}

#[test]
fn an_empty_copy_becomes_one_empty_frame() {
    assert_eq!(
        take_events_of_one_copy(b""),
        vec![build_test_copy_event("c", b"")]
    );
}

#[test]
fn a_copy_of_exactly_one_frame_becomes_one_frame() {
    let copied_bytes = build_counting_bytes(MAX_CLIPBOARD_COPY_PART_BYTE_COUNT);

    assert_eq!(
        take_events_of_one_copy(&copied_bytes),
        vec![build_test_copy_event("c", &copied_bytes)]
    );
}

#[test]
fn a_copy_past_one_frame_becomes_full_parts_then_the_rest() {
    let copied_bytes = build_counting_bytes(2 * MAX_CLIPBOARD_COPY_PART_BYTE_COUNT + 5);

    assert_eq!(
        take_events_of_one_copy(&copied_bytes),
        vec![
            SessionEvent::ClipboardCopyPart {
                copied_bytes: copied_bytes[..MAX_CLIPBOARD_COPY_PART_BYTE_COUNT].to_vec(),
            },
            SessionEvent::ClipboardCopyPart {
                copied_bytes: copied_bytes
                    [MAX_CLIPBOARD_COPY_PART_BYTE_COUNT..2 * MAX_CLIPBOARD_COPY_PART_BYTE_COUNT]
                    .to_vec(),
            },
            build_test_copy_event("c", &copied_bytes[2 * MAX_CLIPBOARD_COPY_PART_BYTE_COUNT..]),
        ]
    );
}

#[test]
fn a_copy_of_exactly_two_frames_becomes_one_part_and_a_full_last_frame() {
    let copied_bytes = build_counting_bytes(2 * MAX_CLIPBOARD_COPY_PART_BYTE_COUNT);

    assert_eq!(
        take_events_of_one_copy(&copied_bytes),
        build_test_copy_events_of_two_runs("c", &copied_bytes)
    );
}

/// The frames of one copy of `copied_bytes` to the target `c` that waits alone.
fn take_events_of_one_copy(copied_bytes: &[u8]) -> Vec<SessionEvent> {
    let mut bus = EventBus::new();
    let (subscriber_id, _subscriber_receiver, writer_handoff) = subscribe_live(&mut bus);
    assert!(bus.queue_host_write(subscriber_id, build_test_copy("c", copied_bytes)));
    writer_handoff.take_host_write_events()
}

#[test]
fn a_switch_reaches_the_subscriber_as_the_session_and_user_it_names() {
    let session_id = SessionId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);

    assert!(bus.try_send_switch(subscriber_id, session_id, Some(1001)));

    let queued_deliveries: Vec<Delivery> = subscriber_receiver.try_iter().collect();
    assert_eq!(
        queued_deliveries,
        vec![Delivery::SwitchTo {
            session_id,
            owner_user_id: Some(1001),
        }]
    );
    assert_eq!(
        build_wire_event(&queued_deliveries[0]),
        Some(SessionEvent::SwitchTo {
            session_id,
            owner_user_id: Some(1001),
        })
    );
    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());
    assert_eq!(bus.count_subscribers(), 1);
}

#[test]
fn a_rejected_command_reaches_its_subscriber_with_the_fired_action_and_help() {
    let command_id = CommandId::new();
    let fired_action = ActionReference::from_core_action_name("resize-pane-left")
        .expect("the action name is valid");
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    let (other_subscriber_id, other_subscriber_receiver, _) = subscribe_live(&mut bus);

    bus.send_command_rejection(
        subscriber_id,
        command_id,
        Some(fired_action.clone()),
        RejectReason::MinimumSize,
        Some("the pane is at its minimum width".to_string()),
    );

    let queued_delivery = subscriber_receiver
        .try_recv()
        .expect("the rejection reaches its subscriber");
    assert_eq!(
        queued_delivery,
        Delivery::CommandRejected {
            command_id,
            fired_action: Some(fired_action.clone()),
            reject_reason: RejectReason::MinimumSize,
            help: Some("the pane is at its minimum width".to_string()),
        }
    );
    assert_eq!(
        build_wire_event(&queued_delivery),
        Some(SessionEvent::CommandRejected {
            command_id,
            fired_action: Some(fired_action),
            reject_reason: RejectReason::MinimumSize,
            help: Some("the pane is at its minimum width".to_string()),
        })
    );
    assert_ne!(other_subscriber_id, subscriber_id);
    assert_eq!(other_subscriber_receiver.try_iter().count(), 0);
    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());
}

/// A run of `repeat_count` rejections of `core:<action_name>` with
/// [`RejectReason::MinimumSize`] and no hint.
fn build_held_resize_rejection(action_name: &str, repeat_count: u32) -> HeldCommandRejection {
    HeldCommandRejection {
        fired_action: Some(
            ActionReference::from_core_action_name(action_name).expect("the action name is valid"),
        ),
        reject_reason: RejectReason::MinimumSize,
        help: None,
        repeat_count: NonZeroU32::new(repeat_count).expect("the repeat count is not zero"),
    }
}

/// Send `subscriber_id` a rejection of a new command fired by
/// `core:<action_name>`, with [`RejectReason::MinimumSize`] and no hint.
fn send_resize_rejection(bus: &mut EventBus, subscriber_id: SubscriberId, action_name: &str) {
    bus.send_command_rejection(
        subscriber_id,
        CommandId::new(),
        Some(
            ActionReference::from_core_action_name(action_name).expect("the action name is valid"),
        ),
        RejectReason::MinimumSize,
        None,
    );
}

#[test]
fn a_rejection_that_finds_the_queue_full_is_held_and_the_resync_carries_it() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);

    send_resize_rejection(&mut bus, subscriber_id, "resize-pane-left");

    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![build_test_placement_delivery(tab_id); SUBSCRIBER_QUEUE_CAPACITY]
    );
    let render_snapshot = build_test_render_snapshot();
    assert_eq!(
        bus.try_resync(
            subscriber_id,
            render_snapshot.clone(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        Some(1)
    );
    let resync_delivery = Delivery::Snapshot {
        held_panes: Vec::new(),
        render_snapshot,
        notification_queue: build_test_notification_queue(),
        lag_report: SubscriberLagged {
            subscriber_id,
            dropped_event_count: 0,
        },
        held_command_rejections: vec![build_held_resize_rejection("resize-pane-left", 1)],
        dropped_command_rejection_count: 0,
        download_offers: Vec::new(),
        pane_listening_ports: None,
        waiting_viewer_requests: Vec::new(),
    };
    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![resync_delivery.clone()]
    );
    assert_eq!(
        build_wire_event(&resync_delivery),
        Some(SessionEvent::Resync {
            dropped_event_count: 0,
            notification_queue: NotificationQueue::clone(&build_test_notification_queue()),
            held_panes: Vec::new(),
            held_command_rejections: vec![build_held_resize_rejection("resize-pane-left", 1)],
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        })
    );
    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());
}

#[test]
fn a_desynced_subscriber_merges_equal_rejections_in_a_row_and_misses_none_of_them() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));

    send_resize_rejection(&mut bus, subscriber_id, "resize-pane-left");
    send_resize_rejection(&mut bus, subscriber_id, "resize-pane-left");
    send_resize_rejection(&mut bus, subscriber_id, "resize-pane-right");
    send_resize_rejection(&mut bus, subscriber_id, "resize-pane-left");

    assert_eq!(
        subscriber_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );
    let render_snapshot = build_test_render_snapshot();
    assert_eq!(
        bus.try_resync(
            subscriber_id,
            render_snapshot.clone(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        Some(1)
    );
    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Snapshot {
            held_panes: Vec::new(),
            render_snapshot,
            notification_queue: build_test_notification_queue(),
            lag_report: SubscriberLagged {
                subscriber_id,
                dropped_event_count: 1,
            },
            held_command_rejections: vec![
                build_held_resize_rejection("resize-pane-left", 2),
                build_held_resize_rejection("resize-pane-right", 1),
                build_held_resize_rejection("resize-pane-left", 1),
            ],
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        }]
    );
}

#[test]
fn a_desynced_subscriber_holding_the_most_runs_drops_the_oldest_for_a_new_one() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));

    for rejection_index in 0..=MAX_HELD_COMMAND_REJECTION_COUNT {
        bus.send_command_rejection(
            subscriber_id,
            CommandId::new(),
            None,
            RejectReason::InvalidState,
            Some(format!("hint {rejection_index}")),
        );
    }

    assert_eq!(
        subscriber_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );
    assert_eq!(
        bus.try_resync(
            subscriber_id,
            build_test_render_snapshot(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        Some(1)
    );
    let Ok(Delivery::Snapshot {
        held_command_rejections,
        dropped_command_rejection_count,
        ..
    }) = subscriber_receiver.try_recv()
    else {
        panic!("the resync snapshot is on the queue");
    };
    let expected_held_command_rejections: Vec<HeldCommandRejection> = (1
        ..=MAX_HELD_COMMAND_REJECTION_COUNT)
        .map(|rejection_index| HeldCommandRejection {
            fired_action: None,
            reject_reason: RejectReason::InvalidState,
            help: Some(format!("hint {rejection_index}")),
            repeat_count: NonZeroU32::MIN,
        })
        .collect();
    assert_eq!(held_command_rejections, expected_held_command_rejections);
    assert_eq!(dropped_command_rejection_count, 1);
}

#[test]
fn a_run_held_the_most_times_stays_at_the_most() {
    let mut held_command_rejections = VecDeque::from([HeldCommandRejection {
        repeat_count: NonZeroU32::MAX,
        ..build_held_resize_rejection("resize-pane-left", 1)
    }]);
    let mut dropped_command_rejection_count = 0;

    hold_command_rejection(
        &mut held_command_rejections,
        &mut dropped_command_rejection_count,
        Some(
            ActionReference::from_core_action_name("resize-pane-left")
                .expect("the action name is valid"),
        ),
        RejectReason::MinimumSize,
        None,
    );

    assert_eq!(
        held_command_rejections,
        VecDeque::from([HeldCommandRejection {
            repeat_count: NonZeroU32::MAX,
            ..build_held_resize_rejection("resize-pane-left", 1)
        }])
    );
    assert_eq!(dropped_command_rejection_count, 0);
}

#[test]
fn a_resync_that_finds_the_queue_full_keeps_the_held_rejections_for_the_next_resync() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    send_resize_rejection(&mut bus, subscriber_id, "resize-pane-left");

    assert_eq!(
        bus.try_resync(
            subscriber_id,
            build_test_render_snapshot(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        None
    );
    send_resize_rejection(&mut bus, subscriber_id, "resize-pane-left");
    assert_eq!(
        subscriber_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );
    let render_snapshot = build_test_render_snapshot();
    assert_eq!(
        bus.try_resync(
            subscriber_id,
            render_snapshot.clone(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        Some(1)
    );

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Snapshot {
            held_panes: Vec::new(),
            render_snapshot,
            notification_queue: build_test_notification_queue(),
            lag_report: SubscriberLagged {
                subscriber_id,
                dropped_event_count: 0,
            },
            held_command_rejections: vec![build_held_resize_rejection("resize-pane-left", 2)],
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        }]
    );
}

#[test]
fn a_rejection_for_an_unknown_subscriber_or_a_gone_receiver_is_not_held() {
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    let unknown_subscriber_id = SubscriberId::new();
    drop(subscriber_receiver);

    send_resize_rejection(&mut bus, unknown_subscriber_id, "resize-pane-left");
    assert_eq!(bus.count_subscribers(), 1);
    send_resize_rejection(&mut bus, subscriber_id, "resize-pane-left");

    assert_eq!(bus.count_subscribers(), 0);
    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());
}

#[test]
fn a_full_queue_desyncs_the_subscriber_and_drops_the_switch() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);

    assert!(!bus.try_send_switch(subscriber_id, SessionId::new(), None));

    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
    assert_eq!(bus.count_subscribers(), 1);
    // The backlog that filled the queue, and nothing else: the switch is gone,
    // and the desync is what puts a fresh frame on the queue.
    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<Delivery>>(),
        vec![build_test_placement_delivery(tab_id); SUBSCRIBER_QUEUE_CAPACITY]
    );
}

#[test]
fn a_switch_for_an_unknown_subscriber_is_refused() {
    let mut bus = EventBus::new();
    let (_subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);

    assert!(!bus.try_send_switch(SubscriberId::new(), SessionId::new(), None));

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
    assert_eq!(bus.count_subscribers(), 1);
    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());
}

#[test]
fn a_switch_for_a_desynced_subscriber_is_refused_and_queues_nothing() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));
    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
    // Drained, so a refusal here cannot be a full queue.
    assert_eq!(
        subscriber_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );

    assert!(!bus.try_send_switch(subscriber_id, SessionId::new(), None));

    assert_eq!(
        subscriber_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
    assert_eq!(bus.list_desynced_subscriber_ids(), vec![subscriber_id]);
    assert_eq!(bus.count_subscribers(), 1);
}

#[test]
fn a_subscriber_whose_receiver_is_gone_is_removed_by_the_switch() {
    let mut bus = EventBus::new();
    let (subscriber_id, subscriber_receiver, _) = subscribe_live(&mut bus);
    drop(subscriber_receiver);

    assert!(!bus.try_send_switch(subscriber_id, SessionId::new(), None));

    assert!(!bus.has_subscriber(subscriber_id));
    assert_eq!(bus.count_subscribers(), 0);
    assert_eq!(bus.list_desynced_subscriber_ids(), Vec::new());
}

#[test]
fn each_session_event_delivery_converts_to_its_wire_frame() {
    let tab_id = TabId::new();
    let pane_placement_committed = build_test_pane_placement_committed(tab_id);

    assert_eq!(
        build_wire_event(&Delivery::PanePlacementCommitted(
            pane_placement_committed.clone()
        )),
        Some(SessionEvent::PanePlacementCommitted {
            command_id: pane_placement_committed.command_id,
            source_pane_ids: pane_placement_committed.source_pane_ids.clone(),
            source_tab_id: Some(tab_id),
            destination_tab_id: Some(tab_id),
            placement_target: pane_placement_committed.placement_target,
        })
    );
    assert_eq!(build_wire_event(&Delivery::Quit), Some(SessionEvent::Quit));
    assert_eq!(
        build_wire_event(&Delivery::Restarting),
        Some(SessionEvent::Restarting)
    );
    let notification_center_toggle =
        ActionReference::from_core_action_name("toggle-notification-center").expect("valid name");
    assert_eq!(
        build_wire_event(&Delivery::ClientActionRequested {
            client_action_request_id: 7,
            action_reference: notification_center_toggle.clone(),
        }),
        Some(SessionEvent::ClientActionRequested {
            client_action_request_id: 7,
            action_reference: notification_center_toggle,
        })
    );
}

#[test]
fn a_pane_removal_reaches_every_live_subscriber_and_writes_the_pane_alone() {
    let mut bus = EventBus::new();
    let (_, first_receiver, _) = subscribe_live(&mut bus);
    let (_, second_receiver, _) = subscribe_live(&mut bus);
    let pane_removed = PaneRemoved {
        pane_id: PaneId::new(),
        tab_id: Some(TabId::new()),
    };

    assert_eq!(
        bus.publish(&Event::PaneRemoved(pane_removed)),
        Vec::<SubscriberId>::new()
    );

    for delivery_receiver in [first_receiver, second_receiver] {
        assert_eq!(
            delivery_receiver.try_iter().collect::<Vec<_>>(),
            vec![Delivery::PaneRemoved(pane_removed)]
        );
    }
    assert_eq!(
        build_wire_event(&Delivery::PaneRemoved(pane_removed)),
        Some(SessionEvent::PaneRemoved {
            pane_id: pane_removed.pane_id,
        })
    );
}

#[test]
fn a_resync_writes_the_held_panes_it_carries() {
    let held_panes = vec![
        HeldPane {
            pane_id: PaneId::new(),
            is_waiting: true,
        },
        HeldPane {
            pane_id: PaneId::new(),
            is_waiting: false,
        },
    ];

    assert_eq!(
        build_wire_event(&Delivery::Snapshot {
            render_snapshot: build_test_render_snapshot(),
            notification_queue: build_test_notification_queue(),
            held_panes: held_panes.clone(),
            lag_report: SubscriberLagged {
                subscriber_id: SubscriberId::new(),
                dropped_event_count: 1,
            },
            held_command_rejections: Vec::new(),
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        }),
        Some(SessionEvent::Resync {
            dropped_event_count: 1,
            notification_queue: *build_test_notification_queue(),
            held_panes,
            held_command_rejections: Vec::new(),
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        })
    );
}

#[test]
fn a_placement_of_a_floating_pane_writes_no_source_tab() {
    let command_id = CommandId::new();
    let pane_id = PaneId::new();
    let tab_id = TabId::new();
    let placement_target = PanePlacementTarget::Tiled(TiledPlacementTarget::Split {
        destination_tab_id: tab_id,
        anchor: PanePlacementAnchor::Tab,
        direction: Direction::Down,
    });

    assert_eq!(
        build_wire_event(&Delivery::PanePlacementCommitted(PanePlacementCommitted {
            command_id,
            source_pane_ids: vec![pane_id],
            source_tab_id: None,
            destination_tab_id: Some(tab_id),
            placement_target: placement_target.clone(),
        })),
        Some(SessionEvent::PanePlacementCommitted {
            command_id,
            source_pane_ids: vec![pane_id],
            source_tab_id: None,
            destination_tab_id: Some(tab_id),
            placement_target,
        })
    );
}

/// One of every [`Event`] variant that [`EventBus::publish`] delivers to no
/// subscriber: every variant apart from `PanePlacementCommitted`,
/// `PaneAttentionRaised`, `PaneAttentionCleared`, `PaneRemoved`, `Quit` and
/// `Restarting`.
fn list_events_with_no_wire_form() -> Vec<Event> {
    let client_id = ClientId::new();
    let pane_id = PaneId::new();
    let other_pane_id = PaneId::new();
    let session_id = SessionId::new();
    let tab_id = TabId::new();
    let other_tab_id = TabId::new();

    vec![
        Event::PaneCreated(PaneCreated {
            pane_id,
            tab_id: Some(tab_id),
        }),
        Event::PaneProcessExited(PaneProcessExited {
            pane_id,
            exit_code: Some(130),
            signal: None,
        }),
        Event::PaneClosing(PaneClosing { pane_id }),
        Event::PaneFocused(PaneFocused {
            client_id,
            tab_id: Some(tab_id),
            pane_id,
            previous_pane_id: Some(other_pane_id),
        }),
        Event::LayoutChanged(LayoutChanged { tab_id }),
        Event::TabCreated(TabCreated { tab_id }),
        Event::TabClosed(TabClosed { tab_id }),
        Event::TabFocused(TabFocused {
            client_id,
            tab_id,
            previous_tab_id: other_tab_id,
        }),
        Event::TabMoved(TabMoved {
            tab_id,
            previous_tab_index: 2,
            new_tab_index: 0,
        }),
        Event::PtyResized(PtyResized {
            pane_id,
            pty_size: PtySize {
                column_count: 80,
                row_count: 24,
            },
        }),
        Event::TerminalTooSmallEntered(TerminalTooSmallEntered {
            client_id,
            viewport_size: Size {
                column_count: 4,
                row_count: 2,
            },
            pane_area: Some(PaneArea::Reported(Size {
                column_count: 4,
                row_count: 0,
            })),
            cause: TerminalTooSmallCause::Terminal,
        }),
        Event::ConfigReloaded(ConfigReloaded { session_id }),
        Event::InputModeChanged(InputModeChanged {
            client_id,
            lock_mode: LockMode::Locked,
        }),
        Event::MouseSelectChanged(MouseSelectChanged {
            client_id,
            is_enabled: true,
        }),
        Event::PaneCommandStarted(PaneCommandStarted { pane_id }),
        Event::PaneCommandFinished(PaneCommandFinished { pane_id }),
        Event::SelectionChanged(SelectionChanged {
            client_id,
            pane_id,
            selection: None,
        }),
        Event::FloatingPaneMoved(FloatingPaneMoved {
            client_id,
            pane_ids: vec![pane_id],
            top_left_cell: Point { column: 70, row: 2 },
        }),
        Event::FloatingPanePinChanged(FloatingPanePinChanged {
            client_id,
            pane_ids: vec![pane_id],
            is_pinned: true,
        }),
        Event::FloatingPaneMinimizedChanged(FloatingPaneMinimizedChanged {
            client_id,
            pane_ids: vec![pane_id],
            is_minimized: true,
        }),
    ]
}

#[test]
fn an_event_with_no_wire_form_reaches_no_subscriber_and_adds_to_no_missed_count() {
    let tab_id = TabId::new();
    let mut bus = EventBus::new();
    let (desynced_subscriber_id, desynced_subscriber_receiver, _) = subscribe_live(&mut bus);
    fill_to_capacity(&mut bus, tab_id);
    bus.publish(&build_second_test_placement_event(tab_id));
    assert_eq!(
        desynced_subscriber_receiver.try_iter().count(),
        SUBSCRIBER_QUEUE_CAPACITY
    );
    let (live_subscriber_id, live_subscriber_receiver, _) = subscribe_live(&mut bus);
    let (gone_subscriber_id, gone_subscriber_receiver, _) = subscribe_live(&mut bus);
    drop(gone_subscriber_receiver);

    for runtime_event in list_events_with_no_wire_form() {
        let event_name = runtime_event.get_event_name();
        assert_eq!(
            bus.publish(&runtime_event),
            Vec::<SubscriberId>::new(),
            "{event_name} removed a subscriber"
        );
    }

    assert_eq!(
        live_subscriber_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
    assert!(bus.has_subscriber(live_subscriber_id));
    assert!(bus.has_subscriber(gone_subscriber_id));
    let render_snapshot = build_test_render_snapshot();
    assert_eq!(
        bus.try_resync(
            desynced_subscriber_id,
            render_snapshot.clone(),
            build_test_notification_queue(),
            Vec::new(),
            Vec::new(),
            None,
            Vec::new(),
        ),
        Some(1)
    );
    assert_eq!(
        desynced_subscriber_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Snapshot {
            held_panes: Vec::new(),
            render_snapshot,
            notification_queue: build_test_notification_queue(),
            lag_report: SubscriberLagged {
                subscriber_id: desynced_subscriber_id,
                dropped_event_count: 1,
            },
            held_command_rejections: Vec::new(),
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        }]
    );
}

#[test]
fn a_frame_has_no_json_spelling() {
    assert_eq!(
        build_wire_event(&Delivery::Frame(build_test_render_snapshot())),
        None
    );
}

#[test]
fn a_snapshot_converts_to_a_resync_carrying_the_dropped_count() {
    assert_eq!(
        build_wire_event(&Delivery::Snapshot {
            render_snapshot: build_test_render_snapshot(),
            held_panes: Vec::new(),
            notification_queue: build_test_notification_queue(),
            lag_report: SubscriberLagged {
                subscriber_id: SubscriberId::new(),
                dropped_event_count: 4,
            },
            held_command_rejections: Vec::new(),
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        }),
        Some(SessionEvent::Resync {
            dropped_event_count: 4,
            notification_queue: *build_test_notification_queue(),
            held_panes: Vec::new(),
            held_command_rejections: Vec::new(),
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        })
    );
}

#[test]
fn a_round_of_answers_converts_to_the_wire_round_it_answers() {
    let pane_id = PaneId::new();

    assert_eq!(
        build_wire_event(&Delivery::MouseAnswer {
            request_id: 12,
            mouse_answers: vec![
                MouseAnswer::Scrolled {
                    pane_id,
                    top_row_number: None,
                },
                MouseAnswer::Resized {
                    pane_id,
                    border_side: Direction::Left,
                    resize_step: 1,
                    applied_cell_count: 5,
                },
            ],
        }),
        Some(SessionEvent::MouseAnswer {
            request_id: 12,
            mouse_answers: vec![
                MouseAnswer::Scrolled {
                    pane_id,
                    top_row_number: None,
                },
                MouseAnswer::Resized {
                    pane_id,
                    border_side: Direction::Left,
                    resize_step: 1,
                    applied_cell_count: 5,
                },
            ],
        })
    );
    assert_eq!(
        build_wire_event(&Delivery::MouseAnswer {
            request_id: 13,
            mouse_answers: Vec::new(),
        }),
        Some(SessionEvent::MouseAnswer {
            request_id: 13,
            mouse_answers: Vec::new(),
        })
    );
}
