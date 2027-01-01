//! Tests for the server half.
//!
//! Construction defaults, the held service handles, and the wired event inbox.
//! A session with one tab and one pane. The two doors — commands in via
//! `submit_command`, events out via `subscribe` — with the identity every
//! attached client carries, and a detach that leaves the server healthy with
//! its panes alive. Frame delivery: a subscriber paused by a dropped critical
//! event is handed a fresh frame or dropped, and a due render hands every
//! client its own frame behind any bytes queued for that client's own
//! terminal. A freed slot on a queue that missed a frame hands that client
//! alone a frame, and a subscriber owed a frame is offered none until its
//! writing thread takes the owed-frame mark. The restart checks, an accepted
//! or refused restart request, and the announcements that wait for every
//! client to hold the session's last frame. The state that crosses an image
//! swap: what `carry_out` writes and what `resume` puts back. The view a client
//! leaves behind, taken back by the token the next attach presents.

use std::num::NonZeroU64;
use std::ops::ControlFlow;
use std::sync::mpsc;
use std::time::{Instant, SystemTime};

use crate::runtime::pty_inbox::InboxSink;
use koshi_core::attention::{Attention, AttentionReason, AttentionReasonKind, HeldPane};
use koshi_core::command::{
    ClosePaneArgs, Command, CommandSource, DetachArgs, NewPaneArgs, NewPanePlacement,
    PanePlacementAnchor, PanePlacementTarget, PlacePaneArgs, TiledPlacementTarget,
    ToggleLockModeArgs,
};
use koshi_core::event::{
    InputModeChanged, PaneClosing, PaneFocused, PaneProcessExited, PaneRemoved, SubscriberLagged,
};
use koshi_core::geometry::{Direction, FloatingPanePosition, PaneArea, Point};
use koshi_core::ids::{CommandId, TabId};
use koshi_core::lock::LockMode;
use koshi_core::notification::{
    NotificationEntry, NotificationQueue, NotificationQueueOwner, NotificationSeverity,
    NotificationSubject,
};
use koshi_core::process::PtySize;
use koshi_ipc::event::SessionEvent;
use koshi_ipc::protocol::ConnectionToken;
use koshi_layout::mode::LayoutMode;
use koshi_layout::tree::LayoutNode;
use koshi_pane::pane::state::PaneRecord;
use koshi_renderer::snapshot::{Delivery, PaneInputSequences};
use koshi_session::client::{ClientOrigin, ClientRegistry, FloatingPaneView};
use koshi_terminal::engine::TimedProgramFact;
use koshi_terminal::graphics::{
    DecodedImage, GraphicsProtocol, ImageAction, ImageDisplay, ImageRecord,
};
use koshi_terminal::state::ProgramFact;
use koshi_test_support::fake_pty::FakePtyBackend;

use super::*;
use crate::runtime::bus::tests::{build_test_copy, build_test_copy_event, build_test_pane_removed};
use crate::runtime::bus::SUBSCRIBER_QUEUE_CAPACITY;
use crate::runtime::command::tests::{
    attach_client_through_server, build_floating_new_pane_args, build_tab, create_floating_pane,
    create_session_with_attached_client, get_command_outcome, get_floating_pane_id_holding,
};
use crate::runtime::event::{AttachAccepted, SessionEnding};
use crate::runtime::render_schedule::tests::{
    mark_changed_views_then_compute_frame_wait, DEFAULT_FRAME_INTERVAL_DURATION,
};
use crate::runtime::saved_view::SavedView;

impl Server {
    /// The frames of every host write that `delivery_receiver`, a subscription
    /// that views `client_id`, hands the thread that writes its connection,
    /// read the way that thread reads it: after each delivery it reads, it
    /// takes every host write that waits, and a [`Delivery::HostWrite`] clears
    /// the queued wake first. Every other delivery read is dropped. `None`
    /// when no host write is taken, which a subscription the bus removed
    /// matches too.
    pub(crate) fn take_host_writes(
        &self,
        client_id: ClientId,
        delivery_receiver: &DeliveryReceiver,
    ) -> Option<Vec<SessionEvent>> {
        let writer_handoff = self
            .find_subscriber_id_by_client_id(client_id)
            .and_then(|subscriber_id| self.event_bus.find_writer_handoff(subscriber_id))?;
        let mut taken_host_write_events = Vec::new();
        for delivery in delivery_receiver.try_iter() {
            if delivery == Delivery::HostWrite {
                writer_handoff.clear_queued_wake();
            }
            taken_host_write_events.extend(writer_handoff.take_host_write_events());
        }
        (!taken_host_write_events.is_empty()).then_some(taken_host_write_events)
    }

    /// Borrow what this session and its clients' writing threads share about
    /// the session's last frame.
    pub(crate) fn get_ending_notice(&self) -> &Arc<crate::runtime::event::EndingNotice> {
        self.event_bus.get_ending_notice()
    }

    /// Borrow the event bus.
    pub(crate) fn get_event_bus(&self) -> &EventBus {
        &self.event_bus
    }
}

const TEST_VIEWPORT_SIZE: Size = Size {
    column_count: 80,
    row_count: 24,
};
/// The viewport of a second, out-of-process client. It differs from
/// [`TEST_VIEWPORT_SIZE`].
const REMOTE_VIEWPORT_SIZE: Size = Size {
    column_count: 100,
    row_count: 30,
};

/// A server bootstrapped with one session, one tab, and one shell pane, plus
/// its client id.
fn boot_server() -> (Server, ClientId) {
    let (mut server, _event_sender) = build_test_server_with_event_sender();
    let client_id = create_session_with_attached_client(
        &mut server,
        SessionId::new(),
        TEST_VIEWPORT_SIZE,
        SystemTime::now(),
    )
    .expect("bootstrap");
    (server, client_id)
}

#[test]
fn a_taken_frame_clears_the_prompt_input_sequence_it_reported() {
    let (mut server, client_id) = boot_server();
    let pane_id = *server.live_pane_ids.iter().next().expect("one pane");
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let prompt_input_sequence = NonZeroU64::new(7).expect("nonzero");
    let taken_at = Instant::now();
    server.record_numbered_inputs_taken(client_id, pane_id, [prompt_input_sequence], taken_at);
    server.record_prompt_input_sequence(pane_id, taken_at);
    server.push_frames(taken_at);
    let first_frame = delivery_receiver
        .try_iter()
        .find_map(|delivery| match delivery {
            Delivery::Frame(frame) => Some(frame),
            _ => None,
        })
        .expect("first frame");
    let first_input_sequences = first_frame
        .pane_snapshots
        .iter()
        .find(|pane| pane.pane_id == pane_id)
        .and_then(|pane| pane.input_sequences);
    assert_eq!(
        first_input_sequences,
        Some(PaneInputSequences {
            taken_input_sequence: Some(prompt_input_sequence),
            settled_input_sequence: None,
            prompt_input_sequence: Some(prompt_input_sequence),
        })
    );

    server.mark_client_view_changed(client_id);
    server.push_frames(taken_at + DEFAULT_FRAME_INTERVAL_DURATION);
    let second_frame = delivery_receiver
        .try_iter()
        .find_map(|delivery| match delivery {
            Delivery::Frame(frame) => Some(frame),
            _ => None,
        })
        .expect("second frame");
    let second_input_sequences = second_frame
        .pane_snapshots
        .iter()
        .find(|pane| pane.pane_id == pane_id)
        .and_then(|pane| pane.input_sequences);
    assert_eq!(
        second_input_sequences,
        Some(PaneInputSequences {
            taken_input_sequence: Some(prompt_input_sequence),
            settled_input_sequence: None,
            prompt_input_sequence: None,
        })
    );
}

/// One read of the shell's output holds `OSC 133 B` and `OSC 133 C`, in both
/// orders.
#[test]
fn a_command_started_after_the_prompt_takes_the_prompt_out_of_the_next_frame() {
    let input_sequence = NonZeroU64::new(7).expect("nonzero");
    for (program_facts, prompt_input_sequence) in [
        (
            [ProgramFact::PromptInput, ProgramFact::CommandStarted],
            None,
        ),
        (
            [ProgramFact::CommandStarted, ProgramFact::PromptInput],
            Some(input_sequence),
        ),
    ] {
        let (mut server, client_id) = boot_server();
        let pane_id = *server.live_pane_ids.iter().next().expect("one pane");
        let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
        server.handle_attach_answer_received(client_id);
        let read_instant = Instant::now();
        server.record_numbered_inputs_taken(client_id, pane_id, [input_sequence], read_instant);

        server.apply_program_facts(
            pane_id,
            program_facts
                .into_iter()
                .map(|program_fact| TimedProgramFact {
                    program_fact,
                    read_instant,
                })
                .collect(),
            SystemTime::now(),
            read_instant,
        );
        server.push_frames(read_instant);

        let frame = delivery_receiver
            .try_iter()
            .find_map(|delivery| match delivery {
                Delivery::Frame(frame) => Some(frame),
                _ => None,
            })
            .expect("a frame");
        assert_eq!(
            frame
                .pane_snapshots
                .iter()
                .find(|pane| pane.pane_id == pane_id)
                .and_then(|pane| pane.input_sequences),
            Some(PaneInputSequences {
                taken_input_sequence: Some(input_sequence),
                settled_input_sequence: None,
                prompt_input_sequence,
            })
        );
    }
}

#[test]
fn close_undriven_panes_uses_reported_exit_status_and_unobserved_fallback() {
    for (reported_exit_status, expected_exit_code) in
        [(Some(ExitStatus::ExitCode(7)), 7), (None, -1)]
    {
        let (mut server, _) = boot_server();
        let pane_id = *server.live_pane_ids.iter().next().expect("one pane");
        server.live_pane_ids.remove(&pane_id);
        let exit_status_by_pane_id = reported_exit_status
            .map(|exit_status| HashMap::from([(pane_id, exit_status)]))
            .unwrap_or_default();

        let exit_events = server.close_undriven_panes([pane_id], exit_status_by_pane_id);

        assert_eq!(
            exit_events.first(),
            Some(&Event::PaneProcessExited(PaneProcessExited {
                pane_id,
                exit_code: Some(expected_exit_code),
                signal: None,
            }))
        );
        assert!(server.get_session_for_pane(pane_id).is_none());
    }
}

#[test]
fn close_undriven_panes_removes_a_floating_pane_whose_child_is_gone() {
    let (mut server, client_id) = boot_server();
    let htop_pane_id = create_floating_pane(
        &mut server,
        CommandSource::from_key_binding(client_id),
        build_floating_new_pane_args(None, None, false),
    );
    let booted_client = server
        .list_sessions()
        .values()
        .next()
        .expect("the booted session")
        .clients
        .get_client_by_id(client_id)
        .expect("the booted client");
    let tab_id = booted_client.get_active_tab_id();
    let tiled_pane_id = booted_client
        .get_focused_pane_id(tab_id)
        .expect("the booted client focuses the tab's pane");
    server.live_pane_ids.remove(&htop_pane_id);

    let exit_events = server.close_undriven_panes([htop_pane_id], HashMap::new());

    // The floating pane took the client's input when it opened; its removal
    // returns the input to the tiled pane.
    assert_eq!(
        exit_events,
        vec![
            Event::PaneProcessExited(PaneProcessExited {
                pane_id: htop_pane_id,
                exit_code: Some(-1),
                signal: None,
            }),
            Event::PaneClosing(PaneClosing {
                pane_id: htop_pane_id,
            }),
            Event::PaneRemoved(PaneRemoved {
                pane_id: htop_pane_id,
                tab_id: None,
            }),
            Event::PaneFocused(PaneFocused {
                client_id,
                tab_id: Some(tab_id),
                pane_id: tiled_pane_id,
                previous_pane_id: Some(htop_pane_id),
            }),
        ]
    );
    assert!(server.get_session_for_pane(htop_pane_id).is_none());
    let session = server
        .list_sessions()
        .values()
        .next()
        .expect("the booted session");
    assert_eq!(session.floating_set.list_floating_panes(), &[]);
}

#[test]
fn a_floating_pane_is_shown_only_to_a_client_that_shows_it() {
    let (mut server, client_id) = boot_server();
    let htop_pane_id = create_floating_pane(
        &mut server,
        CommandSource::from_key_binding(client_id),
        build_floating_new_pane_args(None, None, false),
    );
    let htop_floating_pane_id = get_floating_pane_id_holding(&server, htop_pane_id);
    let later_client_id =
        attach_client_through_server(&mut server, client_id, TEST_VIEWPORT_SIZE, None);

    assert!(server.is_pane_shown_to_client(client_id, htop_pane_id));
    assert!(!server.is_pane_shown_to_client(later_client_id, htop_pane_id));

    assert!(server
        .get_client_mut(client_id)
        .expect("the booted client")
        .minimize_floating_pane(htop_floating_pane_id));

    assert!(!server.is_pane_shown_to_client(client_id, htop_pane_id));
}

/// Each subscription as its subscriber and the client it views, in
/// subscription order.
fn list_subscription_pairs(server: &Server) -> Vec<(SubscriberId, ClientId)> {
    server
        .subscriptions
        .iter()
        .map(|frame_subscription| {
            (
                frame_subscription.subscriber_id,
                frame_subscription.client_id,
            )
        })
        .collect()
}

/// A copy of the notification queue of `server`'s one session, boxed as a
/// [`Delivery::Snapshot`] carries it.
fn build_sole_session_notification_queue(server: &Server) -> Box<NotificationQueue> {
    Box::new(
        server
            .get_sole_session()
            .expect("the session")
            .notification_queue
            .clone(),
    )
}

/// One [`HeldPane`] per pane of `server`'s one session, in pane id order,
/// each waiting for nobody.
fn list_quiet_held_panes(server: &Server) -> Vec<HeldPane> {
    server
        .get_sole_session()
        .expect("the session")
        .panes
        .list_pane_records()
        .map(|pane_record| HeldPane {
            pane_id: pane_record.get_pane_id(),
            is_waiting: false,
        })
        .collect()
}

/// Publish critical events until every subscriber's queue overflows and pauses
/// it, so exactly one event was dropped for each.
fn pause_subscribers(server: &mut Server) {
    while !server.event_bus.has_desynced_subscribers() {
        server.event_bus.publish(&Event::Quit(QuitCause::Requested));
    }
}

fn build_test_server_with_event_sender() -> (Server, mpsc::Sender<RuntimeEvent>) {
    let (runtime_event_sender, inbox_receiver) = mpsc::channel();
    let pty_backend: Arc<dyn PtyBackend> = Arc::new(FakePtyBackend::with_pty_sink(Arc::new(
        InboxSink::from_event_sender(runtime_event_sender.clone()),
    )));
    let server = Server::from_runtime_parts(pty_backend, inbox_receiver, Arc::default());
    (server, runtime_event_sender)
}

#[test]
fn a_new_server_starts_with_no_sessions_or_engines() {
    let (server, _event_sender) = build_test_server_with_event_sender();

    assert!(server.list_sessions().is_empty());
    assert!(server.list_terminal_engines().is_empty());
    assert!(server.get_ipc_server().is_none());
}

#[test]
fn accessors_return_the_constructed_services() {
    let (server, _event_sender) = build_test_server_with_event_sender();

    assert_eq!(Arc::strong_count(server.get_pty_backend()), 1);
    assert_eq!(server.get_event_bus().count_subscribers(), 0);
}

#[test]
fn inbox_delivers_events_to_the_receiver() {
    let (server, runtime_event_sender) = build_test_server_with_event_sender();

    runtime_event_sender
        .send(RuntimeEvent::Quit)
        .expect("send to inbox");

    let received_runtime_event = server.get_inbox_receiver().try_recv();
    let Ok(RuntimeEvent::Quit) = received_runtime_event else {
        panic!("expected Quit, got {received_runtime_event:?}");
    };
}

#[test]
fn holds_one_session_with_one_tab_and_pane() {
    let (mut server, _inbox_sender) = build_test_server_with_event_sender();

    let session_id = SessionId::new();
    let tab_id = TabId::new();
    let pane_id = PaneId::new();

    let mut session = Session::from_identity_and_client_registry(
        session_id,
        "main".to_string(),
        SystemTime::UNIX_EPOCH,
        ClientRegistry::new(),
    );
    session
        .panes
        .register_pane_record(PaneRecord::from_terminal_pane(pane_id))
        .expect("pane registers");
    session.tabs.insert(
        tab_id,
        build_tab(tab_id, "shell", 0, LayoutNode::Pane(pane_id)),
    );

    server.session_by_id.insert(session_id, session);
    server.terminal_engine_by_pane_id.insert(
        pane_id,
        TerminalEngine::from_pty_size(PtySize {
            column_count: 80,
            row_count: 24,
        }),
    );

    assert_eq!(server.list_sessions().len(), 1);
    let session = server
        .list_sessions()
        .get(&session_id)
        .expect("session present");
    assert_eq!(session.session_id, session_id);

    assert_eq!(session.tabs.len(), 1);
    assert_eq!(
        session.tabs.get(&tab_id).expect("tab present").get_tab_id(),
        tab_id
    );

    assert_eq!(session.panes.count_pane_records(), 1);
    assert_eq!(
        session
            .panes
            .get_pane_record_by_id(pane_id)
            .expect("pane present")
            .get_pane_id(),
        pane_id
    );

    assert_eq!(server.list_terminal_engines().len(), 1);
    assert!(server.list_terminal_engines().contains_key(&pane_id));
}

#[test]
fn a_fresh_server_has_no_quit_flag_set() {
    let (server, _event_sender) = build_test_server_with_event_sender();

    assert!(!server.is_quit_requested());
}

#[test]
fn every_attached_client_of_the_host_account_is_host_with_its_own_suffix() {
    let (mut server, bootstrapped_client_id) = boot_server();
    let session_id = *server.list_sessions().keys().next().expect("session");
    let attached_client_id = attach_client_through_server(
        &mut server,
        bootstrapped_client_id,
        TEST_VIEWPORT_SIZE,
        None,
    );

    let clients = &server.list_sessions()[&session_id].clients;
    let bootstrapped_client = clients
        .get_client_by_id(bootstrapped_client_id)
        .expect("bootstrapped client");
    let attached_client = clients
        .get_client_by_id(attached_client_id)
        .expect("attached client");

    assert_eq!(
        bootstrapped_client.get_origin(),
        ClientOrigin::Local { is_same_user: true }
    );
    assert_eq!(
        attached_client.get_origin(),
        ClientOrigin::Local { is_same_user: true }
    );
    assert_eq!(bootstrapped_client.get_label(), "host");
    assert_eq!(attached_client.get_label(), "host-2");
}

/// Each fresh client takes the label its origin and grant identity give, past
/// the labels the session's clients already hold: the remote grant `bob` is
/// `bob` then `bob-2`, a remote grant named `host` is `host-2` beside the host
/// account's `host`, and another account's client and a remote client with no
/// identity each take a generated `C-<adjective>-<noun>`. A re-attach keeps
/// its label.
#[test]
fn every_fresh_client_takes_the_label_its_origin_and_grant_identity_give() {
    let (mut server, bootstrapped_client_id) = boot_server();
    let session_id = *server.list_sessions().keys().next().expect("session");
    let active_tab_id = server.list_sessions()[&session_id]
        .clients
        .get_client_by_id(bootstrapped_client_id)
        .expect("bootstrapped client")
        .get_active_tab_id();
    let attach_fresh_client =
        |server: &mut Server, client_origin: ClientOrigin, granted_identity: Option<&str>| {
            let client_id = ClientId::new();
            let _ = server.handle_client_attach(
                session_id,
                client_id,
                TEST_VIEWPORT_SIZE,
                None,
                false,
                active_tab_id,
                None,
                true,
                SystemTime::UNIX_EPOCH,
                client_origin,
                granted_identity,
                None,
            );
            client_id
        };

    let first_bob_client_id = attach_fresh_client(
        &mut server,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
    );
    let second_bob_client_id = attach_fresh_client(
        &mut server,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
    );
    let remote_host_client_id = attach_fresh_client(
        &mut server,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("host"),
    );
    let other_account_client_id = attach_fresh_client(
        &mut server,
        ClientOrigin::Local {
            is_same_user: false,
        },
        Some("alice"),
    );
    let unnamed_remote_client_id = attach_fresh_client(
        &mut server,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        None,
    );
    let _ = server.handle_client_attach(
        session_id,
        first_bob_client_id,
        TEST_VIEWPORT_SIZE,
        None,
        false,
        active_tab_id,
        None,
        true,
        SystemTime::UNIX_EPOCH,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("carol"),
        None,
    );

    let clients = &server.list_sessions()[&session_id].clients;
    let get_label = |client_id: ClientId| {
        clients
            .get_client_by_id(client_id)
            .expect("attached client")
            .get_label()
            .to_string()
    };
    assert_eq!(get_label(bootstrapped_client_id), "host");
    assert_eq!(get_label(first_bob_client_id), "bob");
    assert_eq!(get_label(second_bob_client_id), "bob-2");
    assert_eq!(get_label(remote_host_client_id), "host-2");
    for generated_client_id in [other_account_client_id, unnamed_remote_client_id] {
        let generated_label = get_label(generated_client_id);
        let generated_label_parts: Vec<&str> = generated_label.split('-').collect();
        assert_eq!(
            (generated_label_parts.len(), generated_label_parts[0]),
            (3, "C"),
            "a generated C-<adjective>-<noun>, got {generated_label}"
        );
    }
    assert_ne!(
        get_label(other_account_client_id),
        get_label(unnamed_remote_client_id)
    );
}

#[test]
fn detaching_a_client_leaves_the_server_healthy_with_panes_alive() {
    let (mut server, bootstrapped_client_id) = boot_server();
    let session_id = *server.list_sessions().keys().next().expect("session");
    let active_tab_id = server.list_sessions()[&session_id]
        .clients
        .get_client_by_id(bootstrapped_client_id)
        .expect("client record")
        .get_active_tab_id();

    // A second client attaches, then detaches again.
    let attached_client_id = ClientId::new();
    let emitted_events = server.handle_client_attach(
        session_id,
        attached_client_id,
        TEST_VIEWPORT_SIZE,
        None,
        false,
        active_tab_id,
        None,
        true,
        SystemTime::now(),
        ClientOrigin::Local { is_same_user: true },
        None,
        None,
    );
    // Same size, so nothing reflows; the joining client still lands on the
    // tab's pane, which is the one event a same-size attach carries.
    let focused_pane_id = server.list_sessions()[&session_id].tabs[&active_tab_id]
        .get_layout_tree()
        .list_leaf_pane_ids()
        .first()
        .copied()
        .expect("the tab holds one pane");
    assert_eq!(
        emitted_events,
        vec![Event::PaneFocused(PaneFocused {
            client_id: attached_client_id,
            tab_id: Some(active_tab_id),
            pane_id: focused_pane_id,
            previous_pane_id: None,
        })],
        "same-size attach reflows nothing"
    );
    let _ = server.handle_client_detach(attached_client_id);

    // The server still holds the session, its pane, and its engine; the
    // remaining client still renders.
    assert_eq!(server.list_sessions().len(), 1);
    assert_eq!(
        server.list_sessions()[&session_id]
            .panes
            .count_pane_records(),
        1
    );
    assert!(server.has_active_panes());
    assert_eq!(server.list_terminal_engines().len(), 1);
    assert_eq!(
        server
            .build_snapshot(bootstrapped_client_id)
            .expect("frame")
            .client_snapshot
            .client_id,
        bootstrapped_client_id
    );
    assert!(server.build_snapshot(attached_client_id).is_none());

    // Even the first client detaching removes only the view: the session and
    // its pane live on.
    let _ = server.handle_client_detach(bootstrapped_client_id);
    assert_eq!(server.list_sessions().len(), 1);
    assert_eq!(
        server.list_sessions()[&session_id]
            .panes
            .count_pane_records(),
        1
    );
    assert!(server.has_active_panes());
}

#[test]
fn submit_command_dispatches_against_live_state() {
    let (mut server, client_id) = boot_server();

    let command_id = CommandId::new();
    let command_result = server.submit_command(CommandEnvelope::from_parts(
        command_id,
        CommandSource::KeyBinding { client_id },
        Command::ToggleLockMode(ToggleLockModeArgs::default()),
    ));

    match command_result {
        CommandResult::Ok {
            command_id: applied_command_id,
            emitted_events,
        } => {
            assert_eq!(applied_command_id, command_id);
            assert_eq!(emitted_events.len(), 1, "the toggle emits one event");
        }
        CommandResult::Rejected { .. } => panic!("toggle-lock must apply, never reject"),
    }
    assert_eq!(
        server
            .list_sessions()
            .values()
            .next()
            .expect("session")
            .clients
            .get_client_by_id(client_id)
            .expect("client record")
            .get_lock_mode(),
        koshi_core::lock::LockMode::Locked
    );
}

#[test]
fn a_command_event_with_no_wire_form_reaches_no_subscriber() {
    let (mut server, client_id) = boot_server();
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let command_id = CommandId::new();

    let command_result = server.submit_command(CommandEnvelope::from_parts(
        command_id,
        CommandSource::KeyBinding { client_id },
        Command::ToggleLockMode(ToggleLockModeArgs::default()),
    ));

    assert_eq!(
        command_result,
        CommandResult::Ok {
            command_id,
            emitted_events: vec![Event::InputModeChanged(InputModeChanged {
                client_id,
                lock_mode: LockMode::Locked,
            })],
        }
    );
    assert_eq!(delivery_receiver.try_iter().collect::<Vec<_>>(), Vec::new());
}

#[test]
fn publish_events_delivers_out_of_command_events_to_subscribers() {
    let (mut server, client_id) = boot_server();
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let published_events = vec![Event::Quit(QuitCause::Requested)];

    server.publish_events(&published_events);

    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Quit]
    );
}

#[test]
fn publish_events_remembers_out_of_command_events_in_the_recent_events_ring() {
    let (mut server, _client_id) = boot_server();
    let tab_id = TabId::new();

    server.publish_events(&[Event::LayoutChanged(koshi_core::event::LayoutChanged {
        tab_id,
    })]);

    let recent_event_records = server.recent_event_ring.list_recent_events();
    let recorded_event = recent_event_records
        .last()
        .expect("the published event is remembered");
    assert_eq!(
        (
            recorded_event.event_name.as_ref(),
            recorded_event.tab_id,
            recorded_event.pane_id
        ),
        ("LayoutChanged", Some(tab_id), None)
    );
}

#[test]
fn subscribing_records_which_client_the_subscriber_views() {
    let (mut server, client_id) = boot_server();

    let (_delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);

    assert_eq!(
        server
            .subscriptions
            .iter()
            .map(|frame_subscription| frame_subscription.client_id)
            .collect::<Vec<ClientId>>(),
        vec![client_id]
    );
}

#[test]
fn a_subscriber_whose_receiver_is_gone_loses_its_recorded_client_too() {
    let (mut server, client_id) = boot_server();
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let subscriber_id = server.subscriptions[0].subscriber_id;
    drop(delivery_receiver);

    server.publish_events(&[Event::Quit(QuitCause::Requested)]);

    assert!(!server.event_bus.has_subscriber(subscriber_id));
    assert_eq!(list_subscription_pairs(&server), Vec::new());
}

#[test]
fn a_session_post_to_a_subscriber_whose_receiver_is_gone_loses_its_recorded_client_too() {
    let (mut server, client_id) = boot_server();
    let session_id = *server.list_sessions().keys().next().expect("session");
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let subscriber_id = server.subscriptions[0].subscriber_id;
    drop(delivery_receiver);

    server.post_session_notification(
        session_id,
        NotificationSeverity::Error,
        "pane …a1b2 killed by signal 9.",
        None,
        None,
    );

    assert!(!server.event_bus.has_subscriber(subscriber_id));
    assert_eq!(list_subscription_pairs(&server), Vec::new());
}

#[test]
fn resyncing_hands_a_paused_subscriber_a_frame_of_the_client_it_views() {
    let (mut server, client_id) = boot_server();
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let subscriber_id = server.subscriptions[0].subscriber_id;
    pause_subscribers(&mut server);
    assert_eq!(
        server.event_bus.list_desynced_subscriber_ids(),
        vec![subscriber_id]
    );
    // Drain the queue: the frame fits on the next pass.
    let _delivery_backlog: Vec<Delivery> = delivery_receiver.try_iter().collect();
    let expected_render_snapshot = server.build_snapshot(client_id).expect("frame");

    server.resync_lagged(Instant::now());

    assert_eq!(server.event_bus.list_desynced_subscriber_ids(), Vec::new());
    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Snapshot {
            render_snapshot: Box::new(expected_render_snapshot),
            notification_queue: build_sole_session_notification_queue(&server),
            held_panes: list_quiet_held_panes(&server),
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
    assert_eq!(
        list_subscription_pairs(&server),
        vec![(subscriber_id, client_id)]
    );
}

/// A paused subscriber whose client is the tab's only viewer and reports
/// [`PaneArea::Starving`] is resynced with a frame carrying every pane
/// suppressed, and keeps its subscription.
#[test]
fn resyncing_a_starving_sole_viewer_keeps_its_subscription() {
    let (mut server, client_id) = boot_server();
    let _ = server.handle_client_resize(
        client_id,
        TEST_VIEWPORT_SIZE,
        Some(PaneArea::Starving),
        false,
        None,
    );
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let subscriber_id = server.subscriptions[0].subscriber_id;
    pause_subscribers(&mut server);
    assert_eq!(
        server.event_bus.list_desynced_subscriber_ids(),
        vec![subscriber_id]
    );
    let _delivery_backlog: Vec<Delivery> = delivery_receiver.try_iter().collect();
    let expected_render_snapshot = server.build_snapshot(client_id).expect("frame");
    assert!(
        expected_render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .is_every_pane_suppressed
    );
    assert_eq!(
        expected_render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .solved_size,
        Size {
            column_count: 0,
            row_count: 0
        }
    );

    server.resync_lagged(Instant::now());

    assert_eq!(server.event_bus.list_desynced_subscriber_ids(), Vec::new());
    assert_eq!(
        list_subscription_pairs(&server),
        vec![(subscriber_id, client_id)]
    );
    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Snapshot {
            render_snapshot: Box::new(expected_render_snapshot),
            notification_queue: build_sole_session_notification_queue(&server),
            held_panes: list_quiet_held_panes(&server),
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
fn resyncing_with_nobody_paused_delivers_nothing() {
    let (mut server, client_id) = boot_server();
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let subscriber_id = server.subscriptions[0].subscriber_id;

    server.resync_lagged(Instant::now());

    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
    assert_eq!(
        list_subscription_pairs(&server),
        vec![(subscriber_id, client_id)]
    );
    assert!(server.event_bus.has_subscriber(subscriber_id));
}

#[test]
fn a_resync_blocked_by_a_full_queue_retries_with_a_newer_frame() {
    let (mut server, client_id) = boot_server();
    let (delivery_receiver, writer_handoff) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let subscriber_id = server.subscriptions[0].subscriber_id;
    pause_subscribers(&mut server);

    // The queue is still full, so the frame does not fit and the subscriber
    // stays paused.
    server.resync_lagged(Instant::now());
    assert_eq!(
        server.event_bus.list_desynced_subscriber_ids(),
        vec![subscriber_id]
    );

    // Change the state the frame reports, then make room the way the writing
    // thread does: it reads the backlog and takes the owed-frame mark.
    let _ = server.submit_command(CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::KeyBinding { client_id },
        Command::ToggleLockMode(ToggleLockModeArgs::default()),
    ));
    let _backlog: Vec<Delivery> = delivery_receiver.try_iter().collect();
    assert!(writer_handoff.take_owed_frame_mark());
    let expected_render_snapshot = server.build_snapshot(client_id).expect("frame");
    assert_eq!(
        expected_render_snapshot.client_snapshot.lock_mode,
        koshi_core::lock::LockMode::Locked
    );

    server.resync_lagged(Instant::now());

    // The retry built a new frame: it carries the mode set after the first
    // attempt failed, not the one that was current then. The count covers the
    // event that triggered the pause alone: the mode change publishes
    // `InputModeChanged`, which reaches no subscriber.
    assert_eq!(server.event_bus.list_desynced_subscriber_ids(), Vec::new());
    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Snapshot {
            render_snapshot: Box::new(expected_render_snapshot),
            notification_queue: build_sole_session_notification_queue(&server),
            held_panes: list_quiet_held_panes(&server),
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
fn one_unresyncable_subscriber_does_not_block_the_others_frame() {
    let (mut server, client_id) = boot_server();
    let (kept_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let kept_subscriber_id = server.subscriptions[0].subscriber_id;
    // Straight off the bus, so nothing records which client it views.
    let (orphan_subscriber_id, orphan_receiver, _) = server.event_bus.subscribe();
    server
        .event_bus
        .release_attach_answer_hold(orphan_subscriber_id);
    pause_subscribers(&mut server);
    assert_eq!(
        server.event_bus.list_desynced_subscriber_ids(),
        vec![kept_subscriber_id, orphan_subscriber_id]
    );
    let _good_backlog: Vec<Delivery> = kept_receiver.try_iter().collect();
    let _orphan_backlog: Vec<Delivery> = orphan_receiver.try_iter().collect();
    let expected_render_snapshot = server.build_snapshot(client_id).expect("frame");

    server.resync_lagged(Instant::now());

    assert_eq!(
        kept_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Snapshot {
            render_snapshot: Box::new(expected_render_snapshot),
            notification_queue: build_sole_session_notification_queue(&server),
            held_panes: list_quiet_held_panes(&server),
            lag_report: SubscriberLagged {
                subscriber_id: kept_subscriber_id,
                dropped_event_count: 1,
            },
            held_command_rejections: Vec::new(),
            dropped_command_rejection_count: 0,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        }]
    );
    assert!(!server.event_bus.has_subscriber(orphan_subscriber_id));
    assert_eq!(
        orphan_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
    assert_eq!(
        list_subscription_pairs(&server),
        vec![(kept_subscriber_id, client_id)]
    );
}

#[test]
fn a_gone_receiver_costs_only_its_own_recorded_client() {
    let (mut server, client_id) = boot_server();
    let (kept_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let (gone_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let kept_subscriber_id = server.subscriptions[0].subscriber_id;
    let gone_subscriber_id = server.subscriptions[1].subscriber_id;
    drop(gone_receiver);

    server.publish_events(&[Event::Quit(QuitCause::Requested)]);

    assert!(!server.event_bus.has_subscriber(gone_subscriber_id));
    assert!(server.event_bus.has_subscriber(kept_subscriber_id));
    assert_eq!(
        list_subscription_pairs(&server),
        vec![(kept_subscriber_id, client_id)]
    );
    assert_eq!(
        kept_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Quit]
    );
}

#[test]
fn a_paused_subscriber_that_views_no_client_is_unsubscribed() {
    let (mut server, _client_id) = boot_server();
    // Straight off the bus, so nothing records which client it views.
    let (subscriber_id, delivery_receiver, _) = server.event_bus.subscribe();
    server.event_bus.release_attach_answer_hold(subscriber_id);
    pause_subscribers(&mut server);
    assert_eq!(
        server.event_bus.list_desynced_subscriber_ids(),
        vec![subscriber_id]
    );
    let _drained_deliveries: Vec<Delivery> = delivery_receiver.try_iter().collect();

    server.resync_lagged(Instant::now());

    assert_eq!(server.event_bus.count_subscribers(), 0);
    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
}

#[test]
fn a_paused_subscriber_whose_client_is_gone_is_unsubscribed() {
    let (mut server, _client_id) = boot_server();
    // No session holds this id, so no frame can ever be built for it.
    let client_id = ClientId::new();
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let subscriber_id = server.subscriptions[0].subscriber_id;
    pause_subscribers(&mut server);
    assert_eq!(
        server.event_bus.list_desynced_subscriber_ids(),
        vec![subscriber_id]
    );
    let _backlog: Vec<Delivery> = delivery_receiver.try_iter().collect();

    server.resync_lagged(Instant::now());

    assert_eq!(server.event_bus.count_subscribers(), 0);
    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
    assert_eq!(list_subscription_pairs(&server), Vec::new());
}

#[test]
fn pushing_frames_serves_every_client() {
    let (mut server, local_client_id) = boot_server();
    let remote_client_id =
        attach_client_through_server(&mut server, local_client_id, REMOTE_VIEWPORT_SIZE, None);
    let (local_receiver, _) = server.subscribe(local_client_id, 60, None);
    server.handle_attach_answer_received(local_client_id);
    let (remote_receiver, _) = server.subscribe(remote_client_id, 60, None);
    server.handle_attach_answer_received(remote_client_id);
    let local_frame = server.build_snapshot(local_client_id).expect("frame");
    let remote_frame = server.build_snapshot(remote_client_id).expect("frame");
    assert_eq!(
        local_frame.client_snapshot.viewport_size,
        TEST_VIEWPORT_SIZE
    );
    assert_eq!(
        remote_frame.client_snapshot.viewport_size,
        REMOTE_VIEWPORT_SIZE
    );

    server.push_frames(Instant::now());

    assert_eq!(
        local_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Frame(Box::new(local_frame))]
    );
    assert_eq!(
        remote_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Frame(Box::new(remote_frame))]
    );
}

#[test]
fn a_host_write_queues_its_wake_ahead_of_the_next_frame() {
    let (mut server, client_id) = boot_server();
    let (delivery_receiver, writer_handoff) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    // A copy of "hello", as `copy_to_clipboard` queues it.
    assert!(server.queue_host_write(client_id, build_test_copy("c", b"hello")));
    let expected_render_snapshot = server.build_snapshot(client_id).expect("frame");

    server.push_frames(Instant::now());

    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        vec![
            Delivery::HostWrite,
            Delivery::Frame(Box::new(expected_render_snapshot)),
        ]
    );
    assert_eq!(
        writer_handoff.take_host_write_events(),
        vec![build_test_copy_event("c", b"hello")]
    );
}

#[test]
fn a_host_write_for_a_client_with_no_subscriber_is_dropped() {
    let (mut server, client_id) = boot_server();

    assert!(!server.queue_host_write(client_id, build_test_copy("c", b"hello")));

    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    assert_eq!(server.take_host_writes(client_id, &delivery_receiver), None);
}

#[test]
fn a_detach_leaves_the_waiting_bytes_to_the_connection_writer_and_adds_none() {
    let (mut server, local_client_id) = boot_server();
    let remote_client_id =
        attach_client_through_server(&mut server, local_client_id, TEST_VIEWPORT_SIZE, None);
    let (delivery_receiver, writer_handoff) = server.subscribe(remote_client_id, 60, None);
    server.handle_attach_answer_received(remote_client_id);
    let subscriber_id = server.subscriptions[0].subscriber_id;
    assert!(server.queue_host_write(remote_client_id, build_test_copy("c", b"one")));
    assert!(server.queue_host_write(remote_client_id, build_test_copy("p", b"two")));

    let _ = server.handle_client_detach(remote_client_id);

    assert!(!server.event_bus.has_subscriber(subscriber_id));
    assert!(!server.queue_host_write(remote_client_id, build_test_copy("c", b"three")));
    assert_eq!(
        delivery_receiver
            .try_iter()
            .filter(|delivery| *delivery == Delivery::HostWrite)
            .count(),
        1
    );
    assert_eq!(
        writer_handoff.take_host_write_events(),
        vec![
            build_test_copy_event("c", b"one"),
            build_test_copy_event("p", b"two"),
        ]
    );
}

#[test]
fn pushing_frames_serves_no_client_that_detached() {
    let (mut server, local_client_id) = boot_server();
    let remote_client_id =
        attach_client_through_server(&mut server, local_client_id, TEST_VIEWPORT_SIZE, None);
    let (remote_receiver, _) = server.subscribe(remote_client_id, 60, None);
    server.handle_attach_answer_received(remote_client_id);
    let subscriber_id = server.subscriptions[0].subscriber_id;

    // The detach takes the subscription with the client record, so the push
    // finds nobody to build a frame for.
    let _ = server.handle_client_detach(remote_client_id);
    server.push_frames(Instant::now());

    assert_eq!(list_subscription_pairs(&server), Vec::new());
    assert!(!server.event_bus.has_subscriber(subscriber_id));
    assert_eq!(
        remote_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
}

#[test]
fn a_frame_for_a_gone_receiver_costs_that_subscription_its_recorded_client() {
    let (mut server, client_id) = boot_server();
    let (kept_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let (gone_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let kept_subscriber_id = server.subscriptions[0].subscriber_id;
    let gone_subscriber_id = server.subscriptions[1].subscriber_id;
    let expected_render_snapshot = server.build_snapshot(client_id).expect("frame");
    drop(gone_receiver);

    server.push_frames(Instant::now());

    assert!(!server.event_bus.has_subscriber(gone_subscriber_id));
    assert!(server.event_bus.has_subscriber(kept_subscriber_id));
    assert_eq!(
        list_subscription_pairs(&server),
        vec![(kept_subscriber_id, client_id)]
    );
    assert_eq!(
        kept_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Frame(Box::new(expected_render_snapshot))]
    );
}

#[test]
fn a_frame_blocked_by_a_full_queue_leaves_the_subscription_in_place() {
    let (mut server, client_id) = boot_server();
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let subscriber_id = server.subscriptions[0].subscriber_id;
    pause_subscribers(&mut server);
    // Free one slot and spend it on the resync frame: the subscriber is live
    // again, with a queue that is full again.
    let _oldest_delivery: Delivery = delivery_receiver.recv().expect("queued event");
    let resync_time = Instant::now();
    server.resync_lagged(resync_time);
    assert_eq!(server.event_bus.list_desynced_subscriber_ids(), Vec::new());
    server.mark_client_view_changed(client_id);
    let frame_time = resync_time + DEFAULT_FRAME_INTERVAL_DURATION;

    server.push_frames(frame_time);

    assert_eq!(
        list_subscription_pairs(&server),
        vec![(subscriber_id, client_id)]
    );
    assert!(server.event_bus.has_subscriber(subscriber_id));
    let mut expected_deliveries = vec![Delivery::Quit; SUBSCRIBER_QUEUE_CAPACITY - 1];
    expected_deliveries.push(Delivery::Snapshot {
        render_snapshot: Box::new(server.build_snapshot(client_id).expect("frame")),
        notification_queue: build_sole_session_notification_queue(&server),
        held_panes: list_quiet_held_panes(&server),
        lag_report: SubscriberLagged {
            subscriber_id,
            dropped_event_count: 1,
        },
        held_command_rejections: Vec::new(),
        dropped_command_rejection_count: 0,
        download_offers: Vec::new(),
        pane_listening_ports: None,
        waiting_viewer_requests: Vec::new(),
    });
    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        expected_deliveries,
        "the frame did not fit, so none was queued"
    );
    assert_eq!(
        mark_changed_views_then_compute_frame_wait(&mut server, client_id, frame_time),
        Some(Duration::ZERO),
        "the frame that did not fit leaves the view change in place"
    );
}

#[test]
fn a_paused_subscriber_whose_view_changed_sets_no_wakeup() {
    let (mut server, client_id) = boot_server();
    let (_delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    pause_subscribers(&mut server);
    let current_time = Instant::now();

    assert_eq!(
        mark_changed_views_then_compute_frame_wait(&mut server, client_id, current_time),
        Some(Duration::ZERO)
    );
    assert_eq!(server.compute_next_render_wakeup(current_time), None);
}

/// The (tab, pane) of each `PaneFocused` record `server`'s recent-events ring
/// holds for `client_id`, oldest first.
fn list_recorded_pane_focus(server: &Server, client_id: ClientId) -> Vec<(Option<TabId>, PaneId)> {
    server
        .recent_event_ring
        .list_recent_events()
        .into_iter()
        .filter(|event_record| {
            event_record.event_name == "PaneFocused" && event_record.client_id == Some(client_id)
        })
        .filter_map(|event_record| Some((event_record.tab_id, event_record.pane_id?)))
        .collect()
}

/// The pane of each `PtyResized` record `server`'s recent-events ring holds
/// for one of `pane_ids`, oldest first.
fn list_recorded_pty_resizes(server: &Server, pane_ids: &[PaneId]) -> Vec<PaneId> {
    server
        .recent_event_ring
        .list_recent_events()
        .into_iter()
        .filter(|event_record| event_record.event_name == "PtyResized")
        .filter_map(|event_record| event_record.pane_id)
        .filter(|pane_id| pane_ids.contains(pane_id))
        .collect()
}

/// Publish one pane removal [`SUBSCRIBER_QUEUE_CAPACITY`] times, which fills
/// the queue of every subscriber whose queue was empty and leaves it live.
/// Returns the removal.
fn fill_subscriber_queues(server: &mut Server) -> PaneRemoved {
    let pane_removed = build_test_pane_removed(TabId::new());
    for _ in 0..SUBSCRIBER_QUEUE_CAPACITY {
        server.event_bus.publish(&Event::PaneRemoved(pane_removed));
    }
    pane_removed
}

#[test]
fn freed_slots_on_two_full_queues_give_each_client_one_frame_and_owe_nothing_more() {
    let (mut server, local_client_id) = boot_server();
    let remote_client_id =
        attach_client_through_server(&mut server, local_client_id, REMOTE_VIEWPORT_SIZE, None);
    let (local_receiver, local_writer_handoff) = server.subscribe(local_client_id, 60, None);
    server.handle_attach_answer_received(local_client_id);
    let (remote_receiver, remote_writer_handoff) = server.subscribe(remote_client_id, 60, None);
    server.handle_attach_answer_received(remote_client_id);
    let removal_delivery = Delivery::PaneRemoved(fill_subscriber_queues(&mut server));
    // The first frames find both queues full: both frames are dropped, and
    // both subscribers are owed a frame.
    let render_time = Instant::now();
    server.push_frames(render_time);
    let local_frame = server.build_snapshot(local_client_id).expect("frame");
    let remote_frame = server.build_snapshot(remote_client_id).expect("frame");

    // Each writing thread reads one delivery, takes its mark, and wakes the
    // session, remote first. Each wake runs one pass of the serve loop, one
    // frame interval after the last.
    let wakes = [
        (&remote_receiver, &remote_writer_handoff),
        (&local_receiver, &local_writer_handoff),
    ];
    for (pass_number, (delivery_receiver, writer_handoff)) in (1..).zip(wakes) {
        assert_eq!(delivery_receiver.recv(), Ok(removal_delivery.clone()));
        assert!(writer_handoff.take_owed_frame_mark());
        let control_flow = server.handle_runtime_event(RuntimeEvent::QueueRoomFreed);
        assert_eq!(control_flow, std::ops::ControlFlow::Continue(()));
        server.push_due_frames(render_time + DEFAULT_FRAME_INTERVAL_DURATION * pass_number);
    }

    assert!(
        !remote_writer_handoff.take_owed_frame_mark(),
        "the local wake offers the full remote queue no frame"
    );
    assert!(!local_writer_handoff.take_owed_frame_mark());
    let mut expected_local_deliveries =
        vec![removal_delivery.clone(); SUBSCRIBER_QUEUE_CAPACITY - 1];
    expected_local_deliveries.push(Delivery::Frame(Box::new(local_frame)));
    assert_eq!(
        local_receiver.try_iter().collect::<Vec<_>>(),
        expected_local_deliveries
    );
    let mut expected_remote_deliveries = vec![removal_delivery; SUBSCRIBER_QUEUE_CAPACITY - 1];
    expected_remote_deliveries.push(Delivery::Frame(Box::new(remote_frame)));
    assert_eq!(
        remote_receiver.try_iter().collect::<Vec<_>>(),
        expected_remote_deliveries
    );
}

#[test]
fn a_freed_slot_taken_before_the_frame_owes_the_subscriber_a_frame_again() {
    let (mut server, client_id) = boot_server();
    let (delivery_receiver, writer_handoff) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let pane_removed = fill_subscriber_queues(&mut server);
    let removal_delivery = Delivery::PaneRemoved(pane_removed);
    let frame_time = Instant::now();
    server.push_frames(frame_time);
    assert_eq!(delivery_receiver.recv(), Ok(removal_delivery.clone()));
    assert!(writer_handoff.take_owed_frame_mark());
    // An event takes the freed slot before the session reads the wake.
    server.event_bus.publish(&Event::PaneRemoved(pane_removed));

    let _ = server.handle_runtime_event(RuntimeEvent::QueueRoomFreed);
    server.push_due_frames(frame_time);

    assert!(writer_handoff.take_owed_frame_mark());
    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        vec![removal_delivery; SUBSCRIBER_QUEUE_CAPACITY]
    );
}

#[test]
fn a_freed_slot_for_a_paused_subscriber_takes_the_resync_snapshot_and_no_frame() {
    let (mut server, client_id) = boot_server();
    let (delivery_receiver, writer_handoff) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let subscriber_id = server.subscriptions[0].subscriber_id;
    pause_subscribers(&mut server);
    let frame_time = Instant::now();
    server.resync_lagged(frame_time);
    let _oldest_delivery: Delivery = delivery_receiver.recv().expect("queued event");
    assert!(writer_handoff.take_owed_frame_mark());
    let expected_render_snapshot = server.build_snapshot(client_id).expect("frame");

    let _ = server.handle_runtime_event(RuntimeEvent::QueueRoomFreed);
    server.push_due_frames(frame_time);

    let mut expected_deliveries = vec![Delivery::Quit; SUBSCRIBER_QUEUE_CAPACITY - 1];
    expected_deliveries.push(Delivery::Snapshot {
        render_snapshot: Box::new(expected_render_snapshot),
        notification_queue: build_sole_session_notification_queue(&server),
        held_panes: list_quiet_held_panes(&server),
        lag_report: SubscriberLagged {
            subscriber_id,
            dropped_event_count: 1,
        },
        held_command_rejections: Vec::new(),
        dropped_command_rejection_count: 0,
        download_offers: Vec::new(),
        pane_listening_ports: None,
        waiting_viewer_requests: Vec::new(),
    });
    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        expected_deliveries
    );
    assert!(!writer_handoff.take_owed_frame_mark());
}

#[test]
fn a_render_offers_a_subscriber_owed_a_frame_nothing_until_its_writer_takes_the_mark() {
    let (mut server, client_id) = boot_server();
    let (delivery_receiver, writer_handoff) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let removal_delivery = Delivery::PaneRemoved(fill_subscriber_queues(&mut server));
    let frame_time = Instant::now();
    server.push_frames(frame_time);
    // The writing thread reads one delivery and has not taken its mark yet.
    assert_eq!(delivery_receiver.recv(), Ok(removal_delivery.clone()));

    server.push_frames(frame_time);
    let owed_deliveries: Vec<Delivery> = delivery_receiver.try_iter().collect();
    assert!(writer_handoff.take_owed_frame_mark());
    let expected_render_snapshot = server.build_snapshot(client_id).expect("frame");
    server.push_frames(frame_time);

    assert_eq!(
        owed_deliveries,
        vec![removal_delivery; SUBSCRIBER_QUEUE_CAPACITY - 1]
    );
    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Frame(Box::new(expected_render_snapshot))]
    );
}

#[test]
fn a_paused_subscriber_owed_a_frame_is_not_resynced_until_its_writer_takes_the_mark() {
    let (mut server, client_id) = boot_server();
    let (delivery_receiver, writer_handoff) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let subscriber_id = server.subscriptions[0].subscriber_id;
    pause_subscribers(&mut server);
    server.resync_lagged(Instant::now());
    // The writing thread reads one delivery and has not taken its mark yet.
    let _oldest_delivery: Delivery = delivery_receiver.recv().expect("queued event");

    server.resync_lagged(Instant::now());

    assert_eq!(
        server.event_bus.list_desynced_subscriber_ids(),
        vec![subscriber_id]
    );
    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Quit; SUBSCRIBER_QUEUE_CAPACITY - 1]
    );
    assert!(writer_handoff.take_owed_frame_mark());
}

#[test]
fn a_push_queues_nothing_for_a_gone_client_and_drops_a_gone_receivers_subscription() {
    let (mut server, client_id) = boot_server();
    // No session holds this id, so no frame can ever be built for it.
    let unknown_client_id = ClientId::new();
    let (unknown_client_receiver, _) = server.subscribe(unknown_client_id, 60, None);
    server.handle_attach_answer_received(unknown_client_id);
    let (gone_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let unknown_client_subscriber_id = server.subscriptions[0].subscriber_id;
    let gone_subscriber_id = server.subscriptions[1].subscriber_id;
    drop(gone_receiver);
    let frame_time = Instant::now();

    server.push_frames(frame_time);

    assert_eq!(
        unknown_client_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
    assert!(!server.event_bus.has_subscriber(gone_subscriber_id));
    assert_eq!(
        list_subscription_pairs(&server),
        vec![(unknown_client_subscriber_id, unknown_client_id)]
    );
    assert_eq!(
        server.compute_next_render_wakeup(frame_time),
        None,
        "a client the session shows no frame for is owed none"
    );
}

#[test]
fn constructor_starts_on_an_empty_app_layer_and_the_built_in_defaults() {
    let (runtime_event_sender, inbox_receiver) = mpsc::channel();
    let pty_backend: Arc<dyn PtyBackend> = Arc::new(FakePtyBackend::with_pty_sink(Arc::new(
        InboxSink::from_event_sender(runtime_event_sender),
    )));

    let server = Server::from_runtime_parts(pty_backend, inbox_receiver, Arc::default());

    // The constructor reads nothing from disk and holds no settings.
    // `load_startup_config` loads the first `koshi.kdl`.
    assert_eq!(server.app_layer, PartialKoshiConfig::default());
    assert_eq!(server.config, ServerConfig::default());
    assert_eq!(server.client_config, ClientConfig::default());
}

/// The one session a booted server holds, and the tab and root pane its client
/// is looking at.
fn get_booted_parts(server: &Server, client_id: ClientId) -> (SessionId, TabId, PaneId) {
    let session_id = *server
        .session_by_id
        .keys()
        .next()
        .expect("the booted session");
    let session = &server.session_by_id[&session_id];
    let tab_id = session
        .clients
        .get_client_by_id(client_id)
        .expect("the booted client")
        .get_active_tab_id();
    let pane_id = session.tabs[&tab_id]
        .list_focus_mru()
        .first()
        .copied()
        .expect("the tab's root pane");
    (session_id, tab_id, pane_id)
}

/// The view the client `client_id` of a booted session files: `color_index`, `label`,
/// `booted_tab_id` active with `root_pane_id` focused, no zoom,
/// `scroll_offset_by_pane_id` as its scroll positions, and no floating pane
/// view.
fn build_booted_saved_view(
    client_id: ClientId,
    color_index: u32,
    label: &str,
    booted_tab_id: TabId,
    root_pane_id: PaneId,
    scroll_offset_by_pane_id: HashMap<PaneId, usize>,
) -> SavedView {
    SavedView {
        client_id,
        color_index,
        label: label.to_string(),
        active_tab_id: booted_tab_id,
        focus_history_by_tab_id: HashMap::from([(booted_tab_id, vec![root_pane_id])]),
        zoomed_pane_id_by_tab_id: HashMap::new(),
        scroll_offset_by_pane_id,
        floating_pane_view_by_floating_pane_id: HashMap::new(),
        shown_floating_pane_ids: Vec::new(),
        unannounced_arrival: None,
        last_taken_request_id: 0,
    }
}

/// Add a tab named `second` to `session_id`, holding one new pane record.
/// Returns the tab and its pane.
fn add_additional_tab(server: &mut Server, session_id: SessionId) -> (TabId, PaneId) {
    let tab_id = TabId::new();
    let pane_id = PaneId::new();
    let session = server
        .session_by_id
        .get_mut(&session_id)
        .expect("the session");
    session
        .panes
        .register_pane_record(PaneRecord::from_terminal_pane(pane_id))
        .expect("a fresh pane id");
    let tab_index = session.tabs.len();
    session.tabs.insert(
        tab_id,
        build_tab(tab_id, "second", tab_index, LayoutNode::Pane(pane_id)),
    );
    (tab_id, pane_id)
}

/// A file at `binary_file_path` holding nothing, carrying `file_mode` on Unix.
#[cfg(unix)]
fn write_binary(binary_file_path: &Path, file_mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::write(binary_file_path, b"").expect("the stand-in binary is written");
    std::fs::set_permissions(binary_file_path, std::fs::Permissions::from_mode(file_mode))
        .expect("the stand-in binary takes the mode asked for");
}

#[test]
fn a_readable_binary_this_machine_could_run_passes_the_binary_check() {
    let binary_directory =
        std::env::temp_dir().join(format!("koshi-restart-ok-{}", std::process::id()));
    std::fs::create_dir_all(&binary_directory).expect("the directory is created");
    let executable_path = binary_directory.join("koshi");
    #[cfg(unix)]
    write_binary(&executable_path, 0o755);
    #[cfg(not(unix))]
    std::fs::write(&executable_path, b"").expect("the stand-in binary is written");

    assert_eq!(is_binary_runnable(&executable_path), Ok(()));

    let _ = std::fs::remove_dir_all(&binary_directory);
}

#[test]
fn a_binary_that_cannot_be_read_fails_the_binary_check_naming_the_path() {
    let binary_directory =
        std::env::temp_dir().join(format!("koshi-restart-gone-{}", std::process::id()));
    std::fs::create_dir_all(&binary_directory).expect("the directory is created");
    let executable_path = binary_directory.join("koshi");
    let metadata_error = std::fs::metadata(&executable_path).expect_err("nothing is at that path");

    assert_eq!(
        is_binary_runnable(&executable_path),
        Err(format!(
            "the binary at {} could not be read: {metadata_error}",
            executable_path.display()
        ))
    );

    let _ = std::fs::remove_dir_all(&binary_directory);
}

// A binary that the kernel refuses to exec fails the check before the swap
// starts.
#[cfg(unix)]
#[test]
fn a_binary_with_no_execute_bit_fails_the_binary_check_naming_the_path() {
    let binary_directory =
        std::env::temp_dir().join(format!("koshi-restart-noexec-{}", std::process::id()));
    std::fs::create_dir_all(&binary_directory).expect("the directory is created");
    let executable_path = binary_directory.join("koshi");
    write_binary(&executable_path, 0o644);

    assert_eq!(
        is_binary_runnable(&executable_path),
        Err(format!(
            "the binary at {} is not executable",
            executable_path.display()
        ))
    );

    let _ = std::fs::remove_dir_all(&binary_directory);
}

#[cfg(unix)]
#[test]
fn a_pane_whose_terminal_exposes_no_descriptor_fails_the_pane_check_naming_it() {
    let carried_pane_id = PaneId::new();
    let stranded_pane_id = PaneId::new();
    let panes = [
        CarriedPtyPane {
            pane_id: carried_pane_id,
            terminal_fd: Some(9),
            process_id: 51234,
            pty_size: PtySize {
                column_count: 80,
                row_count: 24,
            },
            exit_status: None,
        },
        CarriedPtyPane {
            pane_id: stranded_pane_id,
            terminal_fd: None,
            process_id: 51235,
            pty_size: PtySize {
                column_count: 80,
                row_count: 24,
            },
            exit_status: None,
        },
    ];

    assert_eq!(
        can_carry_panes(&panes),
        Err(format!(
            "pane {stranded_pane_id} has no terminal descriptor, so its terminal cannot cross the swap"
        ))
    );
    assert_eq!(can_carry_panes(&panes[..1]), Ok(()));
    // A session holding no pane holds no restart back either.
    assert_eq!(can_carry_panes(&[]), Ok(()));
}

// Windows keeps every pane's pseudoconsole in the supervisor process, which
// outlives the swap. The pane check refuses no pane on Windows.
#[cfg(windows)]
#[test]
fn no_pane_holds_a_restart_back_on_windows() {
    let panes = [CarriedPtyPane {
        pane_id: PaneId::new(),
        process_id: 51234,
        pty_size: PtySize {
            column_count: 80,
            row_count: 24,
        },
        exit_status: None,
    }];

    assert_eq!(can_carry_panes(&panes), Ok(()));
    assert_eq!(can_carry_panes(&[]), Ok(()));
}

#[test]
fn a_restart_refusal_reads_as_its_sentence() {
    assert_eq!(
        RestartRefusal::UnfitProgramFile {
            refusal_reason: "the binary at /x is not executable".to_string(),
        }
        .to_string(),
        "the binary at /x is not executable"
    );
    assert_eq!(
        RestartRefusal::PaneNotReady {
            refusal_reason: "pane 3 has no terminal descriptor".to_string(),
        }
        .to_string(),
        "pane 3 has no terminal descriptor"
    );
    assert_eq!(
        RestartRefusal::ImageReplacementUnsupported.to_string(),
        "this koshi cannot replace its own image, so it cannot restart"
    );
}

#[test]
fn only_a_pane_not_ready_can_end_while_the_program_file_stays_the_same() {
    assert_eq!(
        [
            RestartRefusal::UnfitProgramFile {
                refusal_reason: String::new(),
            },
            RestartRefusal::PaneNotReady {
                refusal_reason: String::new(),
            },
            RestartRefusal::ImageReplacementUnsupported,
        ]
        .map(|restart_refusal| restart_refusal.can_end_without_file_change()),
        [false, true, false]
    );
}

#[test]
fn a_taken_restart_raises_the_flag_and_changes_nothing_else() {
    let (mut server, client_id) = boot_server();
    let (session_id, _tab_id, _pane_id) = get_booted_parts(&server, client_id);
    let (response_sender, response_receiver) = mpsc::channel();

    let _ = server.handle_runtime_event(RuntimeEvent::IpcRestart { response_sender });

    response_receiver
        .try_recv()
        .expect("the dispatcher answers the restart");
    assert!(server.is_restart_requested());
    assert!(!server.is_quit_requested());
    assert_eq!(server.session_by_id[&session_id].clients.count_clients(), 1);
    assert_eq!(server.live_pane_ids.len(), 1);
}

#[test]
fn a_restart_taken_back_lowers_the_flag_and_the_next_one_is_taken_again() {
    let (mut server, _client_id) = boot_server();
    let _ = server.handle_runtime_event(RuntimeEvent::IpcRestart {
        response_sender: mpsc::channel().0,
    });
    assert!(server.is_restart_requested());

    server.cancel_restart();

    assert!(!server.is_restart_requested());
    assert!(!server.is_quit_requested());
    let _ = server.handle_runtime_event(RuntimeEvent::IpcRestart {
        response_sender: mpsc::channel().0,
    });
    assert!(server.is_restart_requested());
}

#[test]
fn an_attach_claiming_a_carried_client_keeps_its_id_zoom_focus_and_tab() {
    let (mut server, client_id) = boot_server();
    let (session_id, tab_id, pane_id) = get_booted_parts(&server, client_id);
    let (additional_tab_id, _) = add_additional_tab(&mut server, session_id);
    {
        let client = server.get_client_mut(client_id).expect("the booted client");
        client.update_focused_pane(tab_id, pane_id);
        client.zoom_pane(tab_id, pane_id);
        client.set_scroll_offset(pane_id, 7);
        // The client was looking at the second tab when the image was replaced.
        client.update_active_tab_id(additional_tab_id);
    }
    let resume_token = server.saved_view_store.mint_resume_token(client_id);
    server.client_ids_awaiting_reconnect.insert(client_id);

    let attachment = server
        .handle_ipc_attach(
            Some(client_id),
            Some(resume_token),
            REMOTE_VIEWPORT_SIZE,
            None,
            false,
            None,
            true,
            SystemTime::now(),
            ClientOrigin::Local { is_same_user: true },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the session hands the record back");

    assert_eq!(attachment.client_id, client_id);
    assert_eq!(attachment.session_id, session_id);
    assert_eq!(server.session_by_id[&session_id].clients.count_clients(), 1);
    assert!(server.client_ids_awaiting_reconnect.is_empty());
    let client = server.session_by_id[&session_id]
        .clients
        .get_client_by_id(client_id)
        .expect("the same record");
    assert_eq!(client.get_active_tab_id(), additional_tab_id);
    assert_eq!(client.get_focused_pane_id(tab_id), Some(pane_id));
    assert_eq!(client.get_zoomed_pane_id(tab_id), Some(pane_id));
    assert_eq!(client.get_scroll_offset(pane_id), 7);
    assert_eq!(client.get_viewport_size(), REMOTE_VIEWPORT_SIZE);
}

#[test]
fn handle_ipc_attach_lists_every_pane_the_session_holds_with_whether_it_waits() {
    let (mut server, client_id) = boot_server();
    let (session_id, _, pane_id) = get_booted_parts(&server, client_id);
    let _ = server
        .session_by_id
        .get_mut(&session_id)
        .expect("the booted session")
        .set_pane_attention(
            pane_id,
            Some(Attention::from_pending_reason(
                SystemTime::UNIX_EPOCH,
                koshi_core::attention::PendingAttentionReason {
                    reason: AttentionReason::Bell,
                    withdrawable_notification_id: None,
                },
            )),
        );

    let attachment = server
        .handle_ipc_attach(
            None,
            None,
            REMOTE_VIEWPORT_SIZE,
            None,
            false,
            None,
            true,
            SystemTime::now(),
            ClientOrigin::Local { is_same_user: true },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the session admits the attach");

    assert_eq!(
        attachment.held_panes,
        vec![HeldPane {
            pane_id,
            is_waiting: true,
        }]
    );
}

/// The attach reply hands back the report the session recorded.
#[test]
fn handle_ipc_attach_echoes_the_stored_pane_area() {
    let (mut server, _client_id) = boot_server();

    let starving_attachment = server
        .handle_ipc_attach(
            None,
            None,
            REMOTE_VIEWPORT_SIZE,
            Some(PaneArea::Starving),
            false,
            None,
            true,
            SystemTime::now(),
            ClientOrigin::Local { is_same_user: true },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the session mints a client");
    assert_eq!(starving_attachment.pane_area, Some(PaneArea::Starving));

    let unreported_attachment = server
        .handle_ipc_attach(
            None,
            None,
            REMOTE_VIEWPORT_SIZE,
            None,
            false,
            None,
            true,
            SystemTime::now(),
            ClientOrigin::Local { is_same_user: true },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the session mints a client");
    assert_eq!(unreported_attachment.pane_area, None);
}

#[test]
fn an_attach_claiming_a_client_this_session_does_not_hold_mints_a_new_one() {
    let (mut server, client_id) = boot_server();
    let (session_id, tab_id, _pane_id) = get_booted_parts(&server, client_id);
    let stranger_client_id = ClientId::new();

    let attachment = server
        .handle_ipc_attach(
            Some(stranger_client_id),
            None,
            REMOTE_VIEWPORT_SIZE,
            None,
            false,
            None,
            true,
            SystemTime::now(),
            ClientOrigin::Local { is_same_user: true },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the session mints a client instead of refusing");

    assert_ne!(attachment.client_id, stranger_client_id);
    assert_ne!(attachment.client_id, client_id);
    assert_eq!(server.session_by_id[&session_id].clients.count_clients(), 2);
    let minted_client = server.session_by_id[&session_id]
        .clients
        .get_client_by_id(attachment.client_id)
        .expect("the minted record");
    assert_eq!(minted_client.get_active_tab_id(), tab_id);
}

#[test]
fn an_attach_claiming_a_client_a_connection_is_streaming_for_mints_a_new_one() {
    let (mut server, client_id) = boot_server();
    let (session_id, _tab_id, _pane_id) = get_booted_parts(&server, client_id);
    // The record came across a swap. The first attach claims it with its
    // token and holds its queue. The record is in use when the second attach
    // names it.
    let resume_token = server.saved_view_store.mint_resume_token(client_id);
    server.client_ids_awaiting_reconnect.insert(client_id);
    let held_attachment = server
        .handle_ipc_attach(
            Some(client_id),
            Some(resume_token),
            TEST_VIEWPORT_SIZE,
            None,
            false,
            None,
            true,
            SystemTime::now(),
            ClientOrigin::Local { is_same_user: true },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the first attach takes the record");
    assert_eq!(held_attachment.client_id, client_id);

    let newly_minted_attachment = server
        .handle_ipc_attach(
            Some(client_id),
            None,
            REMOTE_VIEWPORT_SIZE,
            None,
            false,
            None,
            true,
            SystemTime::now(),
            ClientOrigin::Local { is_same_user: true },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the second attach mints a client instead of refusing");

    assert_ne!(newly_minted_attachment.client_id, client_id);
    assert_eq!(server.session_by_id[&session_id].clients.count_clients(), 2);
    // The client already streaming keeps its record and its own subscription:
    // a second caller naming the same id takes neither.
    let viewed_client_ids: Vec<ClientId> = server
        .subscriptions
        .iter()
        .map(|frame_subscription| frame_subscription.client_id)
        .collect();
    assert_eq!(
        viewed_client_ids.len(),
        2,
        "each attach holds one subscription"
    );
    assert_eq!(
        viewed_client_ids
            .iter()
            .filter(|&&viewed_client_id| viewed_client_id == client_id)
            .count(),
        1,
        "the claimed record is streamed for by exactly one connection"
    );
    assert_eq!(
        viewed_client_ids
            .iter()
            .filter(|&&viewed_client_id| viewed_client_id == newly_minted_attachment.client_id)
            .count(),
        1,
        "and the minted record by exactly one other"
    );
    assert_eq!(
        server.session_by_id[&session_id]
            .clients
            .get_client_by_id(client_id)
            .expect("the record the first attach took")
            .get_viewport_size(),
        TEST_VIEWPORT_SIZE,
        "the second attach must not move the first client's viewport"
    );
}

#[test]
fn an_attach_naming_no_client_to_come_back_as_mints_one_on_the_first_tab() {
    let (mut server, client_id) = boot_server();
    let (session_id, tab_id, _pane_id) = get_booted_parts(&server, client_id);

    let attachment = server
        .handle_ipc_attach(
            None,
            None,
            REMOTE_VIEWPORT_SIZE,
            None,
            false,
            None,
            true,
            SystemTime::now(),
            ClientOrigin::Local { is_same_user: true },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the session mints a client");

    assert_ne!(attachment.client_id, client_id);
    assert_eq!(server.session_by_id[&session_id].clients.count_clients(), 2);
    assert_eq!(
        server.session_by_id[&session_id]
            .clients
            .get_client_by_id(attachment.client_id)
            .expect("the minted record")
            .get_active_tab_id(),
        tab_id
    );
}

/// A second pane in the tab the booted client views, split rightward from that
/// tab's root pane, so zooming one pane changes the size the tab's panes solve
/// to. Returns the new pane's id.
fn split_booted_pane(server: &mut Server, client_id: ClientId, root_pane_id: PaneId) -> PaneId {
    let session_id = *server
        .session_by_id
        .keys()
        .next()
        .expect("the booted session");
    let command_result = server.submit_command(CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::KeyBinding { client_id },
        Command::NewPane(NewPaneArgs {
            placement: NewPanePlacement::Split {
                source_pane_id: None,
                tab_reference: None,
                direction: Direction::Right,
            },
            working_directory: None,
            spawn_spec: None,
            client_id: None,
        }),
    ));
    assert_eq!(
        get_command_outcome(&command_result),
        Ok(vec![
            "PaneCreated",
            "LayoutChanged",
            "PaneFocused",
            "PtyResized",
            "PtyResized"
        ]),
        "the split ran"
    );
    let added_pane_ids: Vec<PaneId> = server.session_by_id[&session_id]
        .panes
        .list_pane_records()
        .map(PaneRecord::get_pane_id)
        .filter(|&pane_id| pane_id != root_pane_id)
        .collect();
    assert_eq!(added_pane_ids.len(), 1, "the split added exactly one pane");
    added_pane_ids[0]
}

/// Attach over `handle_ipc_attach` presenting `resume_token` at `attached_at`,
/// and hand back what the session minted.
fn attach_with_token(
    server: &mut Server,
    resume_token: Option<ConnectionToken>,
    attached_at: SystemTime,
) -> AttachAccepted {
    attach_from_origin_with_token(
        server,
        resume_token,
        ClientOrigin::Local { is_same_user: true },
        None,
        attached_at,
    )
}

/// Attach as [`attach_from_origin_with_lost_answer`] does, then hand over the
/// client's word that it read the answer ([`receive_attach_answer`]).
fn attach_from_origin_with_token(
    server: &mut Server,
    resume_token: Option<ConnectionToken>,
    client_origin: ClientOrigin,
    granted_identity: Option<&str>,
    attached_at: SystemTime,
) -> AttachAccepted {
    let attachment = attach_from_origin_with_lost_answer(
        server,
        resume_token,
        client_origin,
        granted_identity,
        attached_at,
    );
    receive_attach_answer(server, attachment.client_id);
    attachment
}

/// Hand `server` the `AttachAnswerReceived` of `client_id`, as the reading
/// loop hands it over.
fn receive_attach_answer(server: &mut Server, client_id: ClientId) {
    let _ = server.handle_runtime_event(RuntimeEvent::ClientAttachAnswerReceived { client_id });
}

/// Attach through [`Server::handle_ipc_attach`] as a connection from
/// `client_origin` carrying `granted_identity`, presenting `resume_token` and
/// no client id, at `attached_at`. The client never says that it read the
/// answer.
fn attach_from_origin_with_lost_answer(
    server: &mut Server,
    resume_token: Option<ConnectionToken>,
    client_origin: ClientOrigin,
    granted_identity: Option<&str>,
    attached_at: SystemTime,
) -> AttachAccepted {
    server
        .handle_ipc_attach(
            None,
            resume_token,
            TEST_VIEWPORT_SIZE,
            None,
            false,
            None,
            true,
            attached_at,
            client_origin,
            granted_identity,
            60,
            None,
            None,
            false,
        )
        .expect("the session mints a client")
}

#[test]
fn an_attach_presenting_no_token_still_mints_one_and_files_no_view() {
    let (mut server, _client_id) = boot_server();
    let now = SystemTime::now();

    let attachment = attach_with_token(&mut server, None, now);

    assert_eq!(
        attachment.resume_token.expose_secret().len(),
        64,
        "a minted token is 32 random bytes written as hex"
    );
    // Nothing has detached, so the token this attach minted takes back nothing.
    assert_eq!(
        server
            .saved_view_store
            .take_saved_view(&attachment.resume_token, now),
        None
    );
}

/// The `color_index` of `client_id` in the session that holds it.
fn get_client_color_index(server: &Server, client_id: ClientId) -> u32 {
    server
        .get_session_for_client(client_id)
        .and_then(|session| session.clients.get_client_by_id(client_id))
        .expect("the client is attached")
        .get_color_index()
}

/// The label of `client_id` in the session that holds it.
fn get_client_label(server: &Server, client_id: ClientId) -> String {
    server
        .get_session_for_client(client_id)
        .and_then(|session| session.clients.get_client_by_id(client_id))
        .expect("the client is attached")
        .get_label()
        .to_string()
}

#[test]
fn a_fresh_client_takes_the_lowest_index_no_attached_client_holds() {
    let (mut server, booted_client_id) = boot_server();
    let attached_client_ids: Vec<ClientId> = (0..3)
        .map(|_| {
            attach_client_through_server(&mut server, booted_client_id, TEST_VIEWPORT_SIZE, None)
        })
        .collect();
    assert_eq!(get_client_color_index(&server, booted_client_id), 0);
    assert_eq!(
        attached_client_ids
            .iter()
            .map(|attached_client_id| get_client_color_index(&server, *attached_client_id))
            .collect::<Vec<u32>>(),
        vec![1, 2, 3]
    );

    let _ = server.handle_client_detach(attached_client_ids[0]);
    let gap_filling_client_id =
        attach_client_through_server(&mut server, booted_client_id, TEST_VIEWPORT_SIZE, None);
    let next_client_id =
        attach_client_through_server(&mut server, booted_client_id, TEST_VIEWPORT_SIZE, None);

    assert_eq!(get_client_color_index(&server, gap_filling_client_id), 1);
    assert_eq!(get_client_color_index(&server, next_client_id), 4);
}

#[test]
fn three_hundred_attached_clients_each_hold_an_index_no_other_client_holds() {
    let (mut server, booted_client_id) = boot_server();
    for _ in 1..300 {
        attach_client_through_server(&mut server, booted_client_id, TEST_VIEWPORT_SIZE, None);
    }

    let mut color_indexes: Vec<u32> = server
        .get_session_for_client(booted_client_id)
        .expect("the booted session")
        .clients
        .list_attached_clients()
        .map(|client| client.get_color_index())
        .collect();
    color_indexes.sort_unstable();
    assert_eq!(color_indexes, (0..300).collect::<Vec<u32>>());
}

#[test]
fn a_re_attach_keeps_its_index_and_label_whatever_saved_view_it_names() {
    let (mut server, booted_client_id) = boot_server();
    let (session_id, booted_tab_id, root_pane_id) = get_booted_parts(&server, booted_client_id);
    let saved_view = build_booted_saved_view(
        booted_client_id,
        7,
        "bob",
        booted_tab_id,
        root_pane_id,
        HashMap::new(),
    );

    let _ = server.handle_client_attach(
        session_id,
        booted_client_id,
        TEST_VIEWPORT_SIZE,
        None,
        false,
        booted_tab_id,
        None,
        true,
        SystemTime::now(),
        ClientOrigin::Local { is_same_user: true },
        None,
        Some(&saved_view),
    );

    assert_eq!(get_client_color_index(&server, booted_client_id), 0);
    assert_eq!(get_client_label(&server, booted_client_id), "host");
}

#[test]
fn a_token_takes_back_the_index_its_client_held_while_no_attached_client_holds_it() {
    let (mut server, booted_client_id) = boot_server();
    let now = SystemTime::now();
    let first_attachment = attach_with_token(&mut server, None, now);
    let leaving_attachment = attach_with_token(&mut server, None, now);
    assert_eq!(
        get_client_color_index(&server, leaving_attachment.client_id),
        2
    );
    server.save_client_view(leaving_attachment.client_id, now);
    let _ = server.handle_client_detach(leaving_attachment.client_id);
    let _ = server.handle_client_detach(first_attachment.client_id);

    let returning_attachment =
        attach_with_token(&mut server, Some(leaving_attachment.resume_token), now);

    // Index 1 is free as well; the saved index 2 comes first.
    assert_eq!(get_client_color_index(&server, booted_client_id), 0);
    assert_eq!(
        get_client_color_index(&server, returning_attachment.client_id),
        2
    );
}

#[test]
fn a_token_whose_index_another_client_took_gets_the_lowest_free_index() {
    let (mut server, booted_client_id) = boot_server();
    let now = SystemTime::now();
    let leaving_attachment = attach_with_token(&mut server, None, now);
    server.save_client_view(leaving_attachment.client_id, now);
    let _ = server.handle_client_detach(leaving_attachment.client_id);
    let taking_attachment = attach_with_token(&mut server, None, now);

    let returning_attachment =
        attach_with_token(&mut server, Some(leaving_attachment.resume_token), now);

    assert_eq!(get_client_color_index(&server, booted_client_id), 0);
    assert_eq!(
        get_client_color_index(&server, taking_attachment.client_id),
        1
    );
    assert_eq!(
        get_client_color_index(&server, returning_attachment.client_id),
        2
    );
}

/// A grant `bob` followed by a grant `bob` with a zero width space shows the
/// same text: the second client takes `bob\u{200B}-2`. A client whose saved
/// label `b\u{2060}ob` shows the same text as the attached `bob` takes the
/// label its grant gives instead.
#[test]
fn a_label_that_shows_the_same_text_as_an_attached_label_takes_a_suffix() {
    let (mut server, _booted_client_id) = boot_server();
    let now = SystemTime::now();
    let joined_bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("b\u{2060}ob"),
        now,
    );
    server.save_client_view(joined_bob_attachment.client_id, now);
    let _ = server.handle_client_detach(joined_bob_attachment.client_id);
    let plain_bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let spaced_bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob\u{200B}"),
        now,
    );

    let returning_attachment = attach_from_origin_with_token(
        &mut server,
        Some(joined_bob_attachment.resume_token),
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("b\u{2060}ob"),
        now,
    );

    assert_eq!(
        get_client_label(&server, plain_bob_attachment.client_id),
        "bob"
    );
    assert_eq!(
        get_client_label(&server, spaced_bob_attachment.client_id),
        "bob\u{200B}-2"
    );
    assert_eq!(
        get_client_label(&server, returning_attachment.client_id),
        "b\u{2060}ob-3"
    );
}

/// `bob` and `bob-2` attach with the grant `bob`, `bob` leaves, and `bob-2`'s
/// link drops: its view is filed, then its record goes. Its redial with the
/// token comes back as `bob-2`, not as the free `bob`.
#[test]
fn a_token_takes_back_the_label_its_client_held_while_no_attached_client_holds_it() {
    let (mut server, _booted_client_id) = boot_server();
    let now = SystemTime::now();
    let first_bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let dropped_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    assert_eq!(
        get_client_label(&server, dropped_attachment.client_id),
        "bob-2"
    );
    let _ = server.handle_client_detach(first_bob_attachment.client_id);
    server.save_client_view(dropped_attachment.client_id, now);
    let _ = server.handle_client_detach(dropped_attachment.client_id);

    let redialed_attachment = attach_from_origin_with_token(
        &mut server,
        Some(dropped_attachment.resume_token),
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );

    assert_eq!(
        get_client_label(&server, redialed_attachment.client_id),
        "bob-2"
    );
}

/// While `bob-2` is away, a new client with the grant `bob` takes the free
/// `bob-2`. The returning `bob-2` finds its label held and takes `bob-3`.
#[test]
fn a_token_whose_label_another_client_took_gets_the_label_its_grant_gives() {
    let (mut server, _booted_client_id) = boot_server();
    let now = SystemTime::now();
    let _first_bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let dropped_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    server.save_client_view(dropped_attachment.client_id, now);
    let _ = server.handle_client_detach(dropped_attachment.client_id);
    let taking_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );

    let returning_attachment = attach_from_origin_with_token(
        &mut server,
        Some(dropped_attachment.resume_token),
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );

    assert_eq!(
        get_client_label(&server, taking_attachment.client_id),
        "bob-2"
    );
    assert_eq!(
        get_client_label(&server, returning_attachment.client_id),
        "bob-3"
    );
}

#[test]
fn a_token_naming_a_client_still_attached_hands_its_index_to_the_client_that_replaces_it() {
    let (mut server, booted_client_id) = boot_server();
    let now = SystemTime::now();
    let first_attachment = attach_with_token(&mut server, None, now);
    let replaced_attachment = attach_with_token(&mut server, None, now);
    let _ = server.handle_client_detach(first_attachment.client_id);

    let replacing_attachment =
        attach_with_token(&mut server, Some(replaced_attachment.resume_token), now);

    assert!(server
        .get_session_for_client(replaced_attachment.client_id)
        .is_none());
    assert_eq!(get_client_color_index(&server, booted_client_id), 0);
    assert_eq!(
        get_client_color_index(&server, replacing_attachment.client_id),
        2
    );
    assert_eq!(
        get_client_label(&server, replacing_attachment.client_id),
        "host-3"
    );
}

#[test]
fn a_client_awaiting_its_reconnect_keeps_its_index_from_fresh_clients_and_takes_it_back() {
    let (mut server, booted_client_id) = boot_server();
    let reconnecting_client_id =
        attach_client_through_server(&mut server, booted_client_id, TEST_VIEWPORT_SIZE, None);
    let resume_token = server
        .saved_view_store
        .mint_resume_token(reconnecting_client_id);
    server
        .client_ids_awaiting_reconnect
        .insert(reconnecting_client_id);

    let fresh_attachment = attach_with_token(&mut server, None, SystemTime::now());
    let reconnected_attachment = server
        .handle_ipc_attach(
            Some(reconnecting_client_id),
            Some(resume_token),
            TEST_VIEWPORT_SIZE,
            None,
            false,
            None,
            true,
            SystemTime::now(),
            ClientOrigin::Local { is_same_user: true },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the session hands the record back");

    assert_eq!(reconnected_attachment.client_id, reconnecting_client_id);
    assert_eq!(get_client_color_index(&server, booted_client_id), 0);
    assert_eq!(get_client_color_index(&server, reconnecting_client_id), 1);
    assert_eq!(
        get_client_color_index(&server, fresh_attachment.client_id),
        2
    );
}

#[test]
fn a_token_takes_back_the_tab_focus_zoom_and_scroll_the_client_left() {
    let (mut server, client_id) = boot_server();
    let (session_id, booted_tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let split_pane_id = split_booted_pane(&mut server, client_id, root_pane_id);
    let (additional_tab_id, additional_pane_id) = add_additional_tab(&mut server, session_id);
    let leaving_attachment = attach_with_token(&mut server, None, SystemTime::now());
    // 600 newlines on a 24-row viewport retain at least 576 lines, so the offset
    // of 500 the view files stands inside the split pane's history.
    server.handle_pty_output(
        split_pane_id,
        &b"\n".repeat(600),
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    {
        let client = server
            .get_client_mut(leaving_attachment.client_id)
            .expect("the client that is about to leave");
        client.update_focused_pane(booted_tab_id, root_pane_id);
        client.update_focused_pane(additional_tab_id, additional_pane_id);
        client.zoom_pane(booted_tab_id, root_pane_id);
        client.set_scroll_offset(split_pane_id, 500);
        client.update_active_tab_id(additional_tab_id);
    }
    let detached_at = SystemTime::now();
    server.save_client_view(leaving_attachment.client_id, detached_at);
    let _ = server.handle_client_detach(leaving_attachment.client_id);

    let returning_attachment = attach_with_token(
        &mut server,
        Some(leaving_attachment.resume_token),
        detached_at,
    );

    assert_eq!(returning_attachment.client_id, leaving_attachment.client_id);
    let client = server.session_by_id[&session_id]
        .clients
        .get_client_by_id(returning_attachment.client_id)
        .expect("the client the token attached");
    assert_eq!(client.get_active_tab_id(), additional_tab_id);
    assert_eq!(
        client.get_focused_pane_id(booted_tab_id),
        Some(root_pane_id)
    );
    assert_eq!(
        client.get_focused_pane_id(additional_tab_id),
        Some(additional_pane_id)
    );
    assert_eq!(
        client.get_layout_mode(booted_tab_id),
        LayoutMode::Fullscreen {
            focused_pane_id: root_pane_id
        }
    );
    assert_eq!(client.get_layout_mode(additional_tab_id), LayoutMode::Tiled);
    assert_eq!(client.get_scroll_offset(split_pane_id), 500);
}

#[test]
fn a_token_whose_focused_pane_moved_to_another_tab_keeps_the_focus_the_attach_gave() {
    let (mut server, client_id) = boot_server();
    let (session_id, booted_tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let split_pane_id = split_booted_pane(&mut server, client_id, root_pane_id);
    let (additional_tab_id, _additional_pane_id) = add_additional_tab(&mut server, session_id);
    let leaving_attachment = attach_with_token(&mut server, None, SystemTime::now());
    {
        let client = server
            .get_client_mut(leaving_attachment.client_id)
            .expect("the client that is about to leave");
        client.update_focused_pane(booted_tab_id, split_pane_id);
        client.zoom_pane(booted_tab_id, split_pane_id);
    }
    let detached_at = SystemTime::now();
    server.save_client_view(leaving_attachment.client_id, detached_at);
    let _ = server.handle_client_detach(leaving_attachment.client_id);
    let placement_result = server.submit_command(CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::KeyBinding { client_id },
        Command::PlacePane(PlacePaneArgs {
            source_pane_id: Some(split_pane_id),
            placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Split {
                destination_tab_id: additional_tab_id,
                anchor: PanePlacementAnchor::Tab,
                direction: Direction::Right,
            }),
        }),
    ));
    assert_eq!(
        get_command_outcome(&placement_result),
        Ok(vec![
            "PanePlacementCommitted",
            "LayoutChanged",
            "LayoutChanged",
            "TabFocused",
            "PaneFocused",
            "PaneFocused"
        ]),
        "the placement ran"
    );

    let returning_attachment = attach_with_token(
        &mut server,
        Some(leaving_attachment.resume_token),
        detached_at,
    );

    let client = server.session_by_id[&session_id]
        .clients
        .get_client_by_id(returning_attachment.client_id)
        .expect("the client the token attached");
    assert_eq!(
        client.get_focused_pane_id(booted_tab_id),
        Some(root_pane_id)
    );
    assert_eq!(client.get_layout_mode(booted_tab_id), LayoutMode::Tiled);
}

#[test]
fn a_restored_view_announces_the_focus_it_puts_back() {
    let (mut server, client_id) = boot_server();
    let (session_id, booted_tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let split_pane_id = split_booted_pane(&mut server, client_id, root_pane_id);
    let leaving_attachment = attach_with_token(&mut server, None, SystemTime::now());
    {
        let session = server
            .session_by_id
            .get_mut(&session_id)
            .expect("the session");
        // An attach that restores nothing lands on the tab's first leaf,
        // `root_pane_id`. The leaving client focuses `split_pane_id`.
        session
            .clients
            .get_client_mut_by_id(leaving_attachment.client_id)
            .expect("the client that is about to leave")
            .update_focused_pane(booted_tab_id, split_pane_id);
    }
    let detached_at = SystemTime::now();
    server.save_client_view(leaving_attachment.client_id, detached_at);
    let _ = server.handle_client_detach(leaving_attachment.client_id);

    let recorded_focus_count_before_return =
        list_recorded_pane_focus(&server, leaving_attachment.client_id).len();
    let returning_attachment = attach_with_token(
        &mut server,
        Some(leaving_attachment.resume_token),
        detached_at,
    );

    assert_eq!(
        list_recorded_pane_focus(&server, returning_attachment.client_id)
            [recorded_focus_count_before_return..],
        vec![
            (Some(booted_tab_id), root_pane_id),
            (Some(booted_tab_id), split_pane_id),
        ],
        "the attach lands on the tab's first leaf, then the restored view moves the focus back"
    );
    assert_eq!(
        server.session_by_id[&session_id]
            .clients
            .get_client_by_id(returning_attachment.client_id)
            .expect("the client the token attached")
            .list_focus_history(booted_tab_id),
        [split_pane_id, root_pane_id]
    );
}

#[test]
fn a_token_takes_back_the_floating_view_and_the_floating_pane_that_takes_the_input() {
    let (mut server, client_id) = boot_server();
    let (session_id, booted_tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let leaving_attachment = attach_with_token(&mut server, None, SystemTime::now());
    let pinned_pane_id = create_floating_pane(
        &mut server,
        CommandSource::from_key_binding(leaving_attachment.client_id),
        build_floating_new_pane_args(None, None, false),
    );
    let pinned_floating_pane_id = get_floating_pane_id_holding(&server, pinned_pane_id);
    let minimized_pane_id = create_floating_pane(
        &mut server,
        CommandSource::from_key_binding(leaving_attachment.client_id),
        build_floating_new_pane_args(None, None, false),
    );
    let minimized_floating_pane_id = get_floating_pane_id_holding(&server, minimized_pane_id);
    let focused_pane_id = create_floating_pane(
        &mut server,
        CommandSource::from_key_binding(leaving_attachment.client_id),
        build_floating_new_pane_args(None, None, false),
    );
    let focused_floating_pane_id = get_floating_pane_id_holding(&server, focused_pane_id);
    {
        let client = server
            .get_client_mut(leaving_attachment.client_id)
            .expect("the client that is about to leave");
        client.pin_floating_pane(pinned_floating_pane_id, Point { column: 4, row: 2 });
        assert!(client.minimize_floating_pane(minimized_floating_pane_id));
    }
    let detached_at = SystemTime::now();
    server.save_client_view(leaving_attachment.client_id, detached_at);
    let _ = server.handle_client_detach(leaving_attachment.client_id);

    let recorded_focus_count_before_return =
        list_recorded_pane_focus(&server, leaving_attachment.client_id).len();
    let returning_attachment = attach_with_token(
        &mut server,
        Some(leaving_attachment.resume_token),
        detached_at,
    );

    let session = &server.session_by_id[&session_id];
    let client = session
        .clients
        .get_client_by_id(returning_attachment.client_id)
        .expect("the client the token attached");
    assert_eq!(
        client.list_floating_pane_views(),
        HashMap::from([
            (
                pinned_floating_pane_id,
                FloatingPaneView {
                    position: FloatingPanePosition::Pinned(Point { column: 4, row: 2 }),
                    is_minimized: false,
                    focus_history: vec![pinned_pane_id],
                    zoomed_pane_id: None,
                },
            ),
            (
                minimized_floating_pane_id,
                FloatingPaneView {
                    position: FloatingPanePosition::Default,
                    is_minimized: true,
                    focus_history: vec![minimized_pane_id],
                    zoomed_pane_id: None,
                },
            ),
            (
                focused_floating_pane_id,
                FloatingPaneView {
                    position: FloatingPanePosition::Default,
                    is_minimized: false,
                    focus_history: vec![focused_pane_id],
                    zoomed_pane_id: None,
                },
            ),
        ])
    );
    assert_eq!(
        client.list_shown_floating_pane_ids(),
        [pinned_floating_pane_id, focused_floating_pane_id]
    );
    assert_eq!(
        client.get_focused_floating_pane_id(),
        Some(focused_floating_pane_id)
    );
    assert_eq!(session.validate_session_consistency(), Ok(()));
    assert_eq!(
        server.find_typed_pane(returning_attachment.client_id),
        Some(focused_pane_id)
    );
    assert_eq!(
        list_recorded_pane_focus(&server, returning_attachment.client_id)
            [recorded_focus_count_before_return..],
        vec![(Some(booted_tab_id), root_pane_id), (None, focused_pane_id),],
        "the attach lands on the tab's pane, then the restored floating pane takes the input"
    );
}

#[test]
fn a_token_drops_a_floating_pane_closed_since_the_detach_and_moves_its_input() {
    let (mut server, client_id) = boot_server();
    let (session_id, _booted_tab_id, _root_pane_id) = get_booted_parts(&server, client_id);
    let leaving_attachment = attach_with_token(&mut server, None, SystemTime::now());
    let staying_pane_id = create_floating_pane(
        &mut server,
        CommandSource::from_key_binding(leaving_attachment.client_id),
        build_floating_new_pane_args(None, None, false),
    );
    let staying_floating_pane_id = get_floating_pane_id_holding(&server, staying_pane_id);
    let closing_pane_id = create_floating_pane(
        &mut server,
        CommandSource::from_key_binding(leaving_attachment.client_id),
        build_floating_new_pane_args(None, None, false),
    );
    let detached_at = SystemTime::now();
    server.save_client_view(leaving_attachment.client_id, detached_at);
    let _ = server.handle_client_detach(leaving_attachment.client_id);
    let _ = server.handle_child_exit(closing_pane_id, ExitStatus::ExitCode(0));

    let returning_attachment = attach_with_token(
        &mut server,
        Some(leaving_attachment.resume_token),
        detached_at,
    );

    let session = &server.session_by_id[&session_id];
    let client = session
        .clients
        .get_client_by_id(returning_attachment.client_id)
        .expect("the client the token attached");
    assert_eq!(
        client.list_floating_pane_views(),
        HashMap::from([(
            staying_floating_pane_id,
            FloatingPaneView {
                position: FloatingPanePosition::Default,
                is_minimized: false,
                focus_history: vec![staying_pane_id],
                zoomed_pane_id: None,
            },
        )])
    );
    assert_eq!(
        client.list_shown_floating_pane_ids(),
        [staying_floating_pane_id]
    );
    assert_eq!(
        client.get_focused_floating_pane_id(),
        Some(staying_floating_pane_id)
    );
    assert_eq!(session.validate_session_consistency(), Ok(()));
    assert_eq!(
        server.find_typed_pane(returning_attachment.client_id),
        Some(staying_pane_id)
    );
}

#[test]
fn a_token_whose_pane_lost_its_history_comes_back_at_the_live_bottom() {
    let (mut server, client_id) = boot_server();
    let (session_id, _booted_tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let split_pane_id = split_booted_pane(&mut server, client_id, root_pane_id);
    let leaving_attachment = attach_with_token(&mut server, None, SystemTime::now());
    server.handle_pty_output(
        split_pane_id,
        &b"\n".repeat(600),
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    server
        .get_client_mut(leaving_attachment.client_id)
        .expect("the client that is about to leave")
        .set_scroll_offset(split_pane_id, 500);
    let detached_at = SystemTime::now();
    server.save_client_view(leaving_attachment.client_id, detached_at);
    let _ = server.handle_client_detach(leaving_attachment.client_id);
    // `CSI 3 J` — what `clear` sends when terminfo names `E3` — drops every
    // retained line of the split pane while the view stands.
    server.handle_pty_output(
        split_pane_id,
        b"\x1b[3J",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    assert_eq!(
        server.terminal_engine_by_pane_id[&split_pane_id]
            .get_terminal_state()
            .get_scrollback()
            .get_retained_line_count(),
        0
    );

    let returning_attachment = attach_with_token(
        &mut server,
        Some(leaving_attachment.resume_token),
        detached_at,
    );

    let client = server.session_by_id[&session_id]
        .clients
        .get_client_by_id(returning_attachment.client_id)
        .expect("the client the token attached");
    assert_eq!(client.get_scroll_offset(split_pane_id), 0);
    assert!(!client.is_view_held(split_pane_id));
}

#[test]
fn the_same_token_twice_takes_the_view_back_once() {
    let (mut server, client_id) = boot_server();
    let (session_id, booted_tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let (additional_tab_id, _) = add_additional_tab(&mut server, session_id);
    let leaving_attachment = attach_with_token(&mut server, None, SystemTime::now());
    {
        let client = server
            .get_client_mut(leaving_attachment.client_id)
            .expect("the client that is about to leave");
        client.zoom_pane(booted_tab_id, root_pane_id);
        client.update_active_tab_id(additional_tab_id);
    }
    let detached_at = SystemTime::now();
    server.save_client_view(leaving_attachment.client_id, detached_at);
    let _ = server.handle_client_detach(leaving_attachment.client_id);
    let resume_token = leaving_attachment.resume_token;

    let restored_attachment =
        attach_with_token(&mut server, Some(resume_token.clone()), detached_at);
    let newly_minted_attachment = attach_with_token(&mut server, Some(resume_token), detached_at);

    let clients = &server.session_by_id[&session_id].clients;
    let restored_client = clients
        .get_client_by_id(restored_attachment.client_id)
        .expect("the restored client");
    assert_eq!(restored_client.get_active_tab_id(), additional_tab_id);
    assert_eq!(
        restored_client.get_layout_mode(booted_tab_id),
        LayoutMode::Fullscreen {
            focused_pane_id: root_pane_id
        }
    );
    let newly_minted_client = clients
        .get_client_by_id(newly_minted_attachment.client_id)
        .expect("the newly minted client");
    assert_eq!(newly_minted_client.get_active_tab_id(), booted_tab_id);
    assert_eq!(
        newly_minted_client.get_layout_mode(booted_tab_id),
        LayoutMode::Tiled
    );
}

#[test]
fn a_token_presented_one_second_after_its_24_hours_takes_nothing_back() {
    let (mut server, client_id) = boot_server();
    let (session_id, booted_tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let (additional_tab_id, _) = add_additional_tab(&mut server, session_id);
    let leaving_attachment = attach_with_token(&mut server, None, SystemTime::now());
    {
        let client = server
            .get_client_mut(leaving_attachment.client_id)
            .expect("the client that is about to leave");
        client.zoom_pane(booted_tab_id, root_pane_id);
        client.update_active_tab_id(additional_tab_id);
    }
    let detached_at = SystemTime::now();
    server.save_client_view(leaving_attachment.client_id, detached_at);
    let _ = server.handle_client_detach(leaving_attachment.client_id);

    let returning_attachment = attach_with_token(
        &mut server,
        Some(leaving_attachment.resume_token),
        detached_at + Duration::from_secs(24 * 60 * 60 + 1),
    );

    let client = server.session_by_id[&session_id]
        .clients
        .get_client_by_id(returning_attachment.client_id)
        .expect("the minted client");
    assert_eq!(client.get_active_tab_id(), booted_tab_id);
    assert_eq!(client.get_layout_mode(booted_tab_id), LayoutMode::Tiled);
}

#[test]
fn a_view_whose_tab_was_closed_while_it_stood_comes_back_on_the_first_tab() {
    let (mut server, client_id) = boot_server();
    let (session_id, booted_tab_id, _root) = get_booted_parts(&server, client_id);
    let (additional_tab_id, _) = add_additional_tab(&mut server, session_id);
    let leaving_attachment = attach_with_token(&mut server, None, SystemTime::now());
    server
        .get_client_mut(leaving_attachment.client_id)
        .expect("the client that is about to leave")
        .update_active_tab_id(additional_tab_id);
    let detached_at = SystemTime::now();
    server.save_client_view(leaving_attachment.client_id, detached_at);
    let _ = server.handle_client_detach(leaving_attachment.client_id);
    server
        .session_by_id
        .get_mut(&session_id)
        .expect("the session")
        .tabs
        .remove(&additional_tab_id);

    let returning_attachment = attach_with_token(
        &mut server,
        Some(leaving_attachment.resume_token),
        detached_at,
    );

    assert_eq!(
        server.session_by_id[&session_id]
            .clients
            .get_client_by_id(returning_attachment.client_id)
            .expect("the client the token attached")
            .get_active_tab_id(),
        booted_tab_id
    );
}

#[test]
fn a_view_whose_zoomed_pane_was_closed_while_it_stood_comes_back_tiled() {
    let (mut server, client_id) = boot_server();
    let (session_id, booted_tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let split_pane_id = split_booted_pane(&mut server, client_id, root_pane_id);
    let leaving_attachment = attach_with_token(&mut server, None, SystemTime::now());
    {
        let client = server
            .get_client_mut(leaving_attachment.client_id)
            .expect("the client that is about to leave");
        client.update_focused_pane(booted_tab_id, root_pane_id);
        client.zoom_pane(booted_tab_id, split_pane_id);
    }
    let detached_at = SystemTime::now();
    server.save_client_view(leaving_attachment.client_id, detached_at);
    let _ = server.handle_client_detach(leaving_attachment.client_id);
    let close_result = server.submit_command(CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::KeyBinding { client_id },
        Command::ClosePane(ClosePaneArgs {
            pane_id: Some(split_pane_id),
            should_force_close: true,
            should_kill_process_tree: false,
        }),
    ));
    assert_eq!(
        get_command_outcome(&close_result),
        Ok(vec![
            "PaneClosing",
            "PaneRemoved",
            "LayoutChanged",
            "PaneFocused",
            "PtyResized"
        ]),
        "the close ran"
    );

    let returning_attachment = attach_with_token(
        &mut server,
        Some(leaving_attachment.resume_token),
        detached_at,
    );

    let client = server.session_by_id[&session_id]
        .clients
        .get_client_by_id(returning_attachment.client_id)
        .expect("the client the token attached");
    assert_eq!(client.get_layout_mode(booted_tab_id), LayoutMode::Tiled);
    assert_eq!(
        client.get_focused_pane_id(booted_tab_id),
        Some(root_pane_id)
    );
}

#[test]
fn a_view_whose_focused_pane_was_closed_while_it_stood_comes_back_unfocused_there() {
    let (mut server, client_id) = boot_server();
    let (session_id, booted_tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let (additional_tab_id, additional_pane_id) = add_additional_tab(&mut server, session_id);
    let leaving_attachment = attach_with_token(&mut server, None, SystemTime::now());
    {
        let client = server
            .get_client_mut(leaving_attachment.client_id)
            .expect("the client that is about to leave");
        client.update_focused_pane(booted_tab_id, root_pane_id);
        client.update_focused_pane(additional_tab_id, additional_pane_id);
    }
    let detached_at = SystemTime::now();
    server.save_client_view(leaving_attachment.client_id, detached_at);
    let _ = server.handle_client_detach(leaving_attachment.client_id);
    let close_result = server.submit_command(CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::KeyBinding { client_id },
        Command::ClosePane(ClosePaneArgs {
            pane_id: Some(additional_pane_id),
            should_force_close: true,
            should_kill_process_tree: false,
        }),
    ));
    assert_eq!(
        get_command_outcome(&close_result),
        Ok(vec!["PaneClosing", "PaneRemoved", "TabClosed"]),
        "the close ran"
    );

    let returning_attachment = attach_with_token(
        &mut server,
        Some(leaving_attachment.resume_token),
        detached_at,
    );

    let client = server.session_by_id[&session_id]
        .clients
        .get_client_by_id(returning_attachment.client_id)
        .expect("the client the token attached");
    assert_eq!(client.get_focused_pane_id(additional_tab_id), None);
    assert_eq!(
        client.get_focused_pane_id(booted_tab_id),
        Some(root_pane_id)
    );
}

#[test]
fn taking_a_zoom_back_resizes_the_tabs_panes() {
    let (mut server, client_id) = boot_server();
    let (_, booted_tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let split_pane_id = split_booted_pane(&mut server, client_id, root_pane_id);
    let leaving_attachment = attach_with_token(&mut server, None, SystemTime::now());
    // A tab's panes are solved once per viewer, and each pane takes its
    // smallest rect across them. The client whose zoom comes back is the tab's
    // only viewer, and it stays tiled until the restore zooms it.
    let _ = server.handle_client_detach(client_id);
    {
        let client = server
            .get_client_mut(leaving_attachment.client_id)
            .expect("the client that is about to leave");
        client.update_focused_pane(booted_tab_id, root_pane_id);
        client.zoom_pane(booted_tab_id, root_pane_id);
    }
    let detached_at = SystemTime::now();
    server.save_client_view(leaving_attachment.client_id, detached_at);
    let _ = server.handle_client_detach(leaving_attachment.client_id);
    let resized_pane_ids_before =
        list_recorded_pty_resizes(&server, &[root_pane_id, split_pane_id]);

    let _returning_attachment = attach_with_token(
        &mut server,
        Some(leaving_attachment.resume_token),
        detached_at,
    );

    let mut expected_resized_pane_ids = resized_pane_ids_before;
    expected_resized_pane_ids.push(root_pane_id);
    assert_eq!(
        list_recorded_pty_resizes(&server, &[root_pane_id, split_pane_id]),
        expected_resized_pane_ids
    );
    // The zoomed pane fills the tab: 80x24 less the tabline and hint rows is
    // 80x22, less the one-cell border on each side is 78x20.
    assert_eq!(
        server.pty_size_by_pane_id[&root_pane_id],
        PtySize {
            column_count: 78,
            row_count: 20
        }
    );
}

#[test]
fn a_client_the_restart_grace_still_holds_files_no_view_and_keeps_its_token() {
    let (mut server, client_id) = boot_server();
    let (_, booted_tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    {
        let client = server.get_client_mut(client_id).expect("the booted client");
        client.update_focused_pane(booted_tab_id, root_pane_id);
        client.set_scroll_offset(root_pane_id, 500);
    }
    let resume_token = server.saved_view_store.mint_resume_token(client_id);
    let now = SystemTime::now();
    server.client_ids_awaiting_reconnect.insert(client_id);

    server.save_client_view(client_id, now);

    assert_eq!(
        server.saved_view_store.take_saved_view(&resume_token, now),
        None
    );
    // The hash still stands, so the restart path decides this record's fate.
    server.client_ids_awaiting_reconnect.remove(&client_id);
    server.save_client_view(client_id, now);
    assert_eq!(
        server.saved_view_store.take_saved_view(&resume_token, now),
        Some(build_booted_saved_view(
            client_id,
            0,
            "host",
            booted_tab_id,
            root_pane_id,
            HashMap::from([(root_pane_id, 500)])
        ))
    );
}

#[test]
fn a_detach_with_no_view_filed_leaves_its_token_taking_nothing_back() {
    let (mut server, client_id) = boot_server();
    let (session_id, booted_tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let (additional_tab_id, _) = add_additional_tab(&mut server, session_id);
    let leaving_attachment = attach_with_token(&mut server, None, SystemTime::now());
    {
        let client = server
            .get_client_mut(leaving_attachment.client_id)
            .expect("the client that is about to leave");
        client.zoom_pane(booted_tab_id, root_pane_id);
        client.update_active_tab_id(additional_tab_id);
    }
    let now = SystemTime::now();
    // The `core:detach` and `core:quit` path: the record goes with no view
    // filed for it.
    let _ = server.handle_client_detach(leaving_attachment.client_id);

    let returning_attachment =
        attach_with_token(&mut server, Some(leaving_attachment.resume_token), now);

    let client = server.session_by_id[&session_id]
        .clients
        .get_client_by_id(returning_attachment.client_id)
        .expect("the minted client");
    assert_eq!(client.get_active_tab_id(), booted_tab_id);
    assert_eq!(client.get_layout_mode(booted_tab_id), LayoutMode::Tiled);
    assert_eq!(client.get_scroll_offset(root_pane_id), 0);
}

#[test]
fn an_attach_that_finds_no_session_spends_no_token() {
    let (mut server, client_id) = boot_server();
    let (_, booted_tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let now = SystemTime::now();
    let leaving_attachment = attach_with_token(&mut server, None, now);
    server
        .get_client_mut(leaving_attachment.client_id)
        .expect("the client that just attached")
        .set_scroll_offset(root_pane_id, 42);
    server.save_client_view(leaving_attachment.client_id, now);

    // The process is past its last session, so there is nothing to attach to.
    server.session_by_id.clear();
    let refused_attachment = server.handle_ipc_attach(
        None,
        Some(leaving_attachment.resume_token.clone()),
        TEST_VIEWPORT_SIZE,
        None,
        false,
        None,
        true,
        now,
        ClientOrigin::Local { is_same_user: true },
        None,
        60,
        None,
        None,
        false,
    );

    assert!(refused_attachment.is_none(), "no session is left to join");
    assert_eq!(
        server
            .saved_view_store
            .take_saved_view(&leaving_attachment.resume_token, now),
        Some(build_booted_saved_view(
            leaving_attachment.client_id,
            1,
            "host-2",
            booted_tab_id,
            root_pane_id,
            HashMap::from([(root_pane_id, 42)])
        )),
        "the refused attach read no token and spent none"
    );
}

#[test]
fn a_connection_that_never_reached_its_stream_files_no_view() {
    let (mut server, client_id) = boot_server();
    let (_, _booted_tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let now = SystemTime::now();
    let undelivered_attachment = attach_with_token(&mut server, None, now);
    server
        .get_client_mut(undelivered_attachment.client_id)
        .expect("the client that just attached")
        .set_scroll_offset(root_pane_id, 12);

    server
        .saved_view_store
        .forget_client_resume_token(undelivered_attachment.client_id);
    server.save_client_view(undelivered_attachment.client_id, now);

    assert_eq!(
        server
            .saved_view_store
            .take_saved_view(&undelivered_attachment.resume_token, now),
        None,
        "the token never reached that client, so its view is not filed"
    );
}

#[test]
fn a_client_the_session_no_longer_holds_files_no_view_and_drops_its_token() {
    let (mut server, client_id) = boot_server();
    let (_, booted_tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let detached_attachment = attach_with_token(&mut server, None, SystemTime::now());
    let now = SystemTime::now();
    let _ = server.handle_client_detach(detached_attachment.client_id);

    server.save_client_view(detached_attachment.client_id, now);

    assert_eq!(
        server
            .saved_view_store
            .take_saved_view(&detached_attachment.resume_token, now),
        None
    );
    // The store still takes the next mint and files against it.
    let next_attachment = attach_with_token(&mut server, None, now);
    server
        .get_client_mut(next_attachment.client_id)
        .expect("the client that just attached")
        .set_scroll_offset(root_pane_id, 500);
    server.save_client_view(next_attachment.client_id, now);
    assert_eq!(
        server
            .saved_view_store
            .take_saved_view(&next_attachment.resume_token, now),
        Some(build_booted_saved_view(
            next_attachment.client_id,
            1,
            "host-2",
            booted_tab_id,
            root_pane_id,
            HashMap::from([(root_pane_id, 500)])
        ))
    );
}

#[test]
fn a_resumed_server_starts_with_every_carried_client_awaiting_its_own_attach() {
    let (mut server, client_id) = boot_server();
    let (_header, body) = server.carry_out(&[]).expect("a session to carry");

    let resumed_server = resume_carried_server(body, HashMap::new());

    assert_eq!(
        resumed_server.client_ids_awaiting_reconnect,
        HashSet::from([client_id])
    );
    assert!(!resumed_server.is_restart_requested());
}

#[test]
fn closing_the_grace_window_detaches_only_the_clients_that_never_came_back() {
    let (mut server, client_id) = boot_server();
    let (session_id, _tab_id, _pane_id) = get_booted_parts(&server, client_id);
    let absent_client_id =
        attach_client_through_server(&mut server, client_id, TEST_VIEWPORT_SIZE, None);
    server.client_ids_awaiting_reconnect.insert(client_id);
    server
        .client_ids_awaiting_reconnect
        .insert(absent_client_id);
    let resume_token = server.saved_view_store.mint_resume_token(client_id);
    // One of the two came back before the window closed.
    let _held = server
        .handle_ipc_attach(
            Some(client_id),
            Some(resume_token),
            TEST_VIEWPORT_SIZE,
            None,
            false,
            None,
            true,
            SystemTime::now(),
            ClientOrigin::Local { is_same_user: true },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the record is handed back");

    server.handle_drop_unclaimed_clients(SystemTime::now());

    let clients = &server.session_by_id[&session_id].clients;
    assert_eq!(clients.count_clients(), 1);
    assert_eq!(
        clients
            .get_client_by_id(client_id)
            .map(|client| client.get_client_id()),
        Some(client_id)
    );
    assert_eq!(
        clients
            .get_client_by_id(absent_client_id)
            .map(|client| client.get_client_id()),
        None
    );
    assert!(server.client_ids_awaiting_reconnect.is_empty());
}

#[test]
fn closing_the_grace_window_with_nobody_awaited_detaches_nobody() {
    let (mut server, client_id) = boot_server();
    let (session_id, _tab_id, _pane_id) = get_booted_parts(&server, client_id);

    let emitted_events = server.handle_drop_unclaimed_clients(SystemTime::now());

    assert_eq!(emitted_events, Vec::new());
    assert_eq!(server.session_by_id[&session_id].clients.count_clients(), 1);
}

#[test]
fn closing_the_grace_window_keeps_a_session_left_with_no_client_under_auto_close() {
    let (mut server, client_id) = boot_server();
    let (session_id, _tab_id, _pane_id) = get_booted_parts(&server, client_id);
    server.config.should_auto_close_session = true;
    server.client_ids_awaiting_reconnect.insert(client_id);

    server.handle_drop_unclaimed_clients(SystemTime::now());

    assert_eq!(server.session_by_id[&session_id].clients.count_clients(), 0);
    assert!(server.client_ids_awaiting_reconnect.is_empty());
    assert!(!server.is_quit_requested());
}

#[test]
fn a_quit_applied_before_the_swap_is_carried_to_the_next_image() {
    // A quit lands after the clients are told the session is restarting. The
    // swap runs to the end, and the carried state holds the quit for the next
    // image.
    let (mut server, _client_id) = boot_server();
    server.is_quit_requested = true;

    let (_header, body) = server.carry_out(&[]).expect("a session to carry");
    assert_eq!(
        body.carried_quit,
        Some(CarriedQuit::Graceful),
        "the carried state records the quit and its kind"
    );

    let resumed_server = resume_carried_server(body, HashMap::new());
    assert!(resumed_server.is_quit_requested());
    assert!(
        !resumed_server.should_shutdown_immediately,
        "a graceful quit stays graceful across the swap"
    );
}

#[test]
fn a_zero_grace_quit_is_still_zero_grace_after_the_swap() {
    // `request_quit` sets the flag and the kind together, and the carried state
    // holds both.
    let (mut server, _client_id) = boot_server();
    server.is_quit_requested = true;
    server.should_shutdown_immediately = true;

    let (_header, body) = server.carry_out(&[]).expect("a session to carry");
    assert_eq!(body.carried_quit, Some(CarriedQuit::Immediate));

    let resumed_server = resume_carried_server(body, HashMap::new());
    assert!(resumed_server.is_quit_requested());
    assert!(resumed_server.should_shutdown_immediately);
}

#[test]
fn a_session_that_still_expects_a_client_back_is_not_ended_by_a_carried_quit() {
    // The clients were told to come back: the quit waits for them. The grace
    // window that empties the set bounds the wait.
    let (mut server, client_id) = boot_server();
    let (_session_id, _tab_id, _pane_id) = get_booted_parts(&server, client_id);
    server.is_quit_requested = true;
    server.client_ids_awaiting_reconnect.insert(ClientId::new());

    assert!(
        server.is_awaiting_client(),
        "a carried record is still unclaimed"
    );

    server.handle_drop_unclaimed_clients(SystemTime::now());

    assert!(
        !server.is_awaiting_client(),
        "the window closing is what lets the quit through"
    );
}

#[test]
fn a_swap_with_no_quit_behind_it_comes_back_serving() {
    let (mut server, _client_id) = boot_server();
    assert!(!server.is_quit_requested());

    let (_header, body) = server.carry_out(&[]).expect("a session to carry");
    assert_eq!(body.carried_quit, None);

    let resumed_server = resume_carried_server(body, HashMap::new());
    assert!(!resumed_server.is_quit_requested());
}

#[test]
fn a_detach_that_lands_while_a_client_is_awaited_leaves_its_record_alone() {
    // The connection of a client that was told the session is restarting ends,
    // and its detach arrives while the grace window holds that record. The
    // record stays until the window closes.
    let (mut server, client_id) = boot_server();
    let (session_id, _tab_id, _pane_id) = get_booted_parts(&server, client_id);
    server.client_ids_awaiting_reconnect.insert(client_id);

    let emitted_events = server.handle_client_detach(client_id);

    assert_eq!(emitted_events, Vec::new());
    assert_eq!(server.session_by_id[&session_id].clients.count_clients(), 1);
    assert_eq!(
        server.session_by_id[&session_id]
            .clients
            .get_client_by_id(client_id)
            .map(|client| client.get_client_id()),
        Some(client_id)
    );
    assert!(server.client_ids_awaiting_reconnect.contains(&client_id));

    // The window closing is what detaches it, and it takes the record with it.
    server.handle_drop_unclaimed_clients(SystemTime::now());

    assert_eq!(server.session_by_id[&session_id].clients.count_clients(), 0);
    assert!(server.client_ids_awaiting_reconnect.is_empty());
}

#[test]
fn the_restart_announcement_waits_for_every_client_to_hold_the_frame() {
    // `announce_restarting` returns once no client writing thread is left
    // running.
    let (mut server, _client_id) = boot_server();
    let ending_notice = Arc::clone(server.get_ending_notice());
    ending_notice.record_writer_started();
    let writer_ending_notice = Arc::clone(&ending_notice);
    let wait_started_at = Instant::now();
    let writer_thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        writer_ending_notice.record_writer_ended();
    });

    server.announce_restarting();
    let waited_duration = wait_started_at.elapsed();

    assert_eq!(
        ending_notice.get_session_ending(),
        Some(SessionEnding::Restarting),
        "the notice must name the frame the clients are told"
    );
    assert_eq!(
        ending_notice.wait_until_writers_end(Instant::now()),
        0,
        "the call must return only once no writing thread is left"
    );
    assert!(
        waited_duration >= Duration::from_millis(150),
        "the call returned after {waited_duration:?}, before the writing thread ended"
    );
    writer_thread.join().expect("the writing thread ends");
}

#[test]
fn the_restart_announcement_gives_up_on_a_client_that_never_takes_the_frame() {
    // A client that stopped reading its socket leaves its writing thread
    // blocked inside the write. `announce_restarting` stops waiting for that
    // thread after `CLIENT_NOTIFICATION_TIMEOUT_DURATION`.
    let (mut server, _client_id) = boot_server();
    let ending_notice = Arc::clone(server.get_ending_notice());
    ending_notice.record_writer_started();

    let wait_started_at = Instant::now();
    server.announce_restarting();
    let waited_duration = wait_started_at.elapsed();

    assert_eq!(
        ending_notice.wait_until_writers_end(Instant::now()),
        1,
        "the writing thread that never ends must still be counted"
    );
    assert!(
        waited_duration >= CLIENT_NOTIFICATION_TIMEOUT_DURATION,
        "the call returned after {waited_duration:?}, before the limit"
    );
    assert!(
        waited_duration < CLIENT_NOTIFICATION_TIMEOUT_DURATION * 3,
        "the call waited {waited_duration:?}, well past the limit"
    );
}

#[test]
fn the_quit_announcement_tells_the_clients_the_session_ended() {
    // `announce_quit` publishes the quit to every subscriber and records the
    // quit frame on the ending notice.
    let (mut server, _client_id) = boot_server();
    let (subscriber_id, delivery_receiver, _) = server.event_bus.subscribe();
    server.event_bus.release_attach_answer_hold(subscriber_id);

    server.announce_quit();

    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Quit]
    );
    assert_eq!(
        server.get_ending_notice().get_session_ending(),
        Some(SessionEnding::Quit),
        "the notice must name the frame the clients are told"
    );
}

#[test]
fn the_quit_announcement_leaves_a_published_quit_as_the_only_one() {
    // Closing the last tab publishes the quit itself, which raises the notice.
    // The stream's last frame goes out once.
    let (mut server, _client_id) = boot_server();
    let (subscriber_id, delivery_receiver, _) = server.event_bus.subscribe();
    server.event_bus.release_attach_answer_hold(subscriber_id);
    server.publish_events(&[Event::Quit(QuitCause::Requested)]);

    server.announce_quit();

    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Quit]
    );
}

#[test]
fn a_quit_announced_after_a_restart_keeps_the_restart_as_the_last_frame() {
    // The notice keeps the frame it was raised with first: the quit publishes
    // nothing.
    let (mut server, _client_id) = boot_server();
    let (subscriber_id, delivery_receiver, _) = server.event_bus.subscribe();
    server.event_bus.release_attach_answer_hold(subscriber_id);

    server.announce_restarting();
    server.announce_quit();

    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Restarting],
        "the restart frame must be the only one published"
    );
    assert_eq!(
        server.get_ending_notice().get_session_ending(),
        Some(SessionEnding::Restarting),
        "the notice must keep the frame the clients were told"
    );
}

#[test]
fn a_second_restart_taken_leaves_one_swap_asked_for() {
    // Two `koshi update` runs can reach one session before its loop reads the
    // flag. Each request is answered on its own, and the loop still exits into
    // exactly one swap.
    let (mut server, _client_id) = boot_server();
    let (first_response_sender, first_response_receiver) = mpsc::channel();
    let (second_response_sender, second_response_receiver) = mpsc::channel();

    let _ = server.handle_runtime_event(RuntimeEvent::IpcRestart {
        response_sender: first_response_sender,
    });
    let _ = server.handle_runtime_event(RuntimeEvent::IpcRestart {
        response_sender: second_response_sender,
    });

    first_response_receiver
        .try_recv()
        .expect("the first is answered");
    second_response_receiver
        .try_recv()
        .expect("the second is answered");
    assert!(server.is_restart_requested());
    server.cancel_restart();
    assert!(
        !server.is_restart_requested(),
        "one cancel takes the restart back, whatever the count of requests"
    );
}

#[test]
fn a_carried_client_that_never_came_back_is_detached_even_after_its_tab_was_closed() {
    // The grace window closes on a record whose tab was closed while the client
    // was away. The detach removes the record from the session.
    let (mut server, client_id) = boot_server();
    let (session_id, _booted_tab_id, _booted_pane_id) = get_booted_parts(&server, client_id);
    let (closed_tab_id, _) = add_additional_tab(&mut server, session_id);
    {
        let session = server
            .session_by_id
            .get_mut(&session_id)
            .expect("the session");
        session
            .clients
            .get_client_mut_by_id(client_id)
            .expect("the booted client")
            .update_active_tab_id(closed_tab_id);
        session.tabs.remove(&closed_tab_id);
    }
    server.client_ids_awaiting_reconnect.insert(client_id);

    server.handle_drop_unclaimed_clients(SystemTime::now());

    assert_eq!(server.session_by_id[&session_id].clients.count_clients(), 0);
    assert!(server.client_ids_awaiting_reconnect.is_empty());
}

#[test]
fn after_a_swap_a_carried_client_comes_back_only_with_the_token_its_last_attach_minted() {
    // A viewer names the owner's client id after a swap, first with no token,
    // then with the viewer's own token. Each attach is a fresh client, and the
    // owner's token takes the owner's record back.
    let (mut server, booted_client_id) = boot_server();
    let (session_id, _booted_tab_id, _root_pane_id) = get_booted_parts(&server, booted_client_id);
    let owner_attachment = attach_with_token(&mut server, None, SystemTime::now());
    let viewer_attachment = attach_with_token(&mut server, None, SystemTime::now());
    let pty_size_by_pane_id = server.pty_size_by_pane_id.clone();
    let (_header, body) = server.carry_out(&[]).expect("a session to carry");
    let mut resumed_server = resume_carried_server(body, pty_size_by_pane_id);

    let tokenless_attachment = resumed_server
        .handle_ipc_attach(
            Some(owner_attachment.client_id),
            None,
            REMOTE_VIEWPORT_SIZE,
            None,
            false,
            None,
            true,
            SystemTime::now(),
            ClientOrigin::Remote {
                has_whole_machine_grant: false,
            },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the session mints a client");
    let foreign_token_attachment = resumed_server
        .handle_ipc_attach(
            Some(owner_attachment.client_id),
            Some(viewer_attachment.resume_token),
            REMOTE_VIEWPORT_SIZE,
            None,
            false,
            None,
            true,
            SystemTime::now(),
            ClientOrigin::Remote {
                has_whole_machine_grant: false,
            },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the session mints a client");

    assert_ne!(tokenless_attachment.client_id, owner_attachment.client_id);
    assert_ne!(
        foreign_token_attachment.client_id,
        owner_attachment.client_id
    );
    assert_eq!(
        resumed_server.client_ids_awaiting_reconnect,
        HashSet::from([booted_client_id, owner_attachment.client_id]),
        "the viewer's token took the viewer's own record over, and the owner's record still waits"
    );

    let owner_returning_attachment = resumed_server
        .handle_ipc_attach(
            Some(owner_attachment.client_id),
            Some(owner_attachment.resume_token),
            TEST_VIEWPORT_SIZE,
            None,
            false,
            None,
            true,
            SystemTime::now(),
            ClientOrigin::Local { is_same_user: true },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the session hands the record back");

    assert_eq!(
        owner_returning_attachment.client_id,
        owner_attachment.client_id
    );
    assert_eq!(
        resumed_server.client_ids_awaiting_reconnect,
        HashSet::from([booted_client_id])
    );
    assert_eq!(
        resumed_server.session_by_id[&session_id]
            .clients
            .count_clients(),
        4
    );
}

#[test]
fn after_a_swap_a_carried_client_with_no_token_hash_is_not_handed_back_by_its_id() {
    // The booted client's attach minted no token. Its record waits for the
    // grace window.
    let (mut server, client_id) = boot_server();
    let pty_size_by_pane_id = server.pty_size_by_pane_id.clone();
    let (_header, body) = server.carry_out(&[]).expect("a session to carry");
    let mut resumed_server = resume_carried_server(body, pty_size_by_pane_id);

    let attachment = resumed_server
        .handle_ipc_attach(
            Some(client_id),
            None,
            TEST_VIEWPORT_SIZE,
            None,
            false,
            None,
            true,
            SystemTime::now(),
            ClientOrigin::Local { is_same_user: true },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the session mints a client");

    assert_ne!(attachment.client_id, client_id);
    assert_eq!(
        resumed_server.client_ids_awaiting_reconnect,
        HashSet::from([client_id])
    );
}

#[test]
fn a_view_filed_before_a_swap_comes_back_by_its_token_after_it() {
    let (mut server, client_id) = boot_server();
    let (session_id, _booted_tab_id, _root_pane_id) = get_booted_parts(&server, client_id);
    let (additional_tab_id, additional_pane_id) = add_additional_tab(&mut server, session_id);
    let leaving_attachment = attach_with_token(&mut server, None, SystemTime::now());
    server
        .get_client_mut(leaving_attachment.client_id)
        .expect("the client that is about to leave")
        .update_active_tab_id(additional_tab_id);
    let detached_at = SystemTime::now();
    server.save_client_view(leaving_attachment.client_id, detached_at);
    let _ = server.handle_client_detach(leaving_attachment.client_id);
    let mut pty_size_by_pane_id = server.pty_size_by_pane_id.clone();
    pty_size_by_pane_id.insert(
        additional_pane_id,
        PtySize {
            column_count: 80,
            row_count: 22,
        },
    );
    let (_header, body) = server.carry_out(&[]).expect("a session to carry");
    let mut resumed_server = resume_carried_server(body, pty_size_by_pane_id);

    let returning_attachment = attach_with_token(
        &mut resumed_server,
        Some(leaving_attachment.resume_token),
        detached_at,
    );

    assert_eq!(
        resumed_server.session_by_id[&session_id]
            .clients
            .get_client_by_id(returning_attachment.client_id)
            .expect("the client the token attached")
            .get_active_tab_id(),
        additional_tab_id
    );
}

#[test]
fn closing_the_grace_window_files_each_unclaimed_view_under_its_token() {
    let (mut server, client_id) = boot_server();
    let (session_id, _booted_tab_id, _root_pane_id) = get_booted_parts(&server, client_id);
    let (additional_tab_id, additional_pane_id) = add_additional_tab(&mut server, session_id);
    let away_attachment = attach_with_token(&mut server, None, SystemTime::now());
    server
        .get_client_mut(away_attachment.client_id)
        .expect("the client that does not come back")
        .update_active_tab_id(additional_tab_id);
    let mut pty_size_by_pane_id = server.pty_size_by_pane_id.clone();
    pty_size_by_pane_id.insert(
        additional_pane_id,
        PtySize {
            column_count: 80,
            row_count: 22,
        },
    );
    let (_header, body) = server.carry_out(&[]).expect("a session to carry");
    let mut resumed_server = resume_carried_server(body, pty_size_by_pane_id);
    let unclaimed_client_deadline = SystemTime::now();

    resumed_server.handle_drop_unclaimed_clients(unclaimed_client_deadline);

    assert_eq!(
        resumed_server.session_by_id[&session_id]
            .clients
            .count_clients(),
        0
    );
    let returning_attachment = attach_with_token(
        &mut resumed_server,
        Some(away_attachment.resume_token),
        unclaimed_client_deadline,
    );
    assert_eq!(
        resumed_server.session_by_id[&session_id]
            .clients
            .get_client_by_id(returning_attachment.client_id)
            .expect("the client the token attached")
            .get_active_tab_id(),
        additional_tab_id
    );
}

#[test]
fn a_carried_client_whose_tab_is_gone_is_taken_over_by_its_token_and_keeps_its_view() {
    // The client's tab was closed while it was away, and its record cannot be
    // handed back. Its token takes the record over: the fresh client lands on
    // the first tab with the zoom the record held there.
    let (mut server, client_id) = boot_server();
    let (session_id, booted_tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let split_pane_id = split_booted_pane(&mut server, client_id, root_pane_id);
    let (closed_tab_id, _) = add_additional_tab(&mut server, session_id);
    {
        let session = server
            .session_by_id
            .get_mut(&session_id)
            .expect("the session");
        let client = session
            .clients
            .get_client_mut_by_id(client_id)
            .expect("the booted client");
        client.zoom_pane(booted_tab_id, split_pane_id);
        client.update_active_tab_id(closed_tab_id);
        session.tabs.remove(&closed_tab_id);
    }
    let resume_token = server.saved_view_store.mint_resume_token(client_id);
    server.client_ids_awaiting_reconnect.insert(client_id);

    let attachment = server
        .handle_ipc_attach(
            Some(client_id),
            Some(resume_token),
            TEST_VIEWPORT_SIZE,
            None,
            false,
            None,
            true,
            SystemTime::now(),
            ClientOrigin::Local { is_same_user: true },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the session mints a client");

    assert_eq!(attachment.client_id, client_id);
    assert_eq!(server.client_ids_awaiting_reconnect, HashSet::new());
    let clients = &server.session_by_id[&session_id].clients;
    assert_eq!(clients.count_clients(), 1);
    let client = clients
        .get_client_by_id(attachment.client_id)
        .expect("the minted client");
    assert_eq!(client.get_active_tab_id(), booted_tab_id);
    assert_eq!(
        client.get_zoomed_pane_id(booted_tab_id),
        Some(split_pane_id)
    );
}

#[test]
fn a_token_proven_claim_on_a_client_a_connection_is_streaming_for_takes_that_client_over() {
    // A viewer on another machine dials again with its id and its token before
    // the session read that its first link dropped. The dial takes the
    // streaming record over and does not share its id.
    let (mut server, client_id) = boot_server();
    let (session_id, _booted_tab_id, _root_pane_id) = get_booted_parts(&server, client_id);
    let first_attachment = attach_with_token(&mut server, None, SystemTime::now());

    let second_attachment = server
        .handle_ipc_attach(
            Some(first_attachment.client_id),
            Some(first_attachment.resume_token.clone()),
            TEST_VIEWPORT_SIZE,
            None,
            false,
            None,
            true,
            SystemTime::now(),
            ClientOrigin::Remote {
                has_whole_machine_grant: false,
            },
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the session mints a client");

    assert_ne!(second_attachment.client_id, first_attachment.client_id);
    let clients = &server.session_by_id[&session_id].clients;
    assert_eq!(clients.count_clients(), 2);
    assert_eq!(
        clients
            .get_client_by_id(first_attachment.client_id)
            .map(|client| client.get_client_id()),
        None
    );
}

#[test]
fn a_session_switch_reaches_every_subscriber_that_views_the_client() {
    let (mut server, client_id) = boot_server();
    let (first_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let (second_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let onlooker_client_id = ClientId::new();
    let (onlooker_receiver, _) = server.subscribe(onlooker_client_id, 60, None);
    server.handle_attach_answer_received(onlooker_client_id);
    let target_session_id = SessionId::new();

    assert!(server.send_switch(
        client_id,
        &koshi_core::command::SwitchTarget::Session {
            session_id: target_session_id,
            owner_user_id: Some(1001),
            session_name: None
        },
        None,
    ));

    let expected_delivery = Delivery::SwitchTo {
        target: koshi_core::command::SwitchTarget::Session {
            session_id: target_session_id,
            owner_user_id: Some(1001),
            session_name: None,
        },
        pane_id: None,
    };
    assert_eq!(
        first_receiver.try_iter().collect::<Vec<_>>(),
        vec![expected_delivery.clone()]
    );
    assert_eq!(
        second_receiver.try_iter().collect::<Vec<_>>(),
        vec![expected_delivery]
    );
    assert_eq!(
        onlooker_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
}

#[test]
fn a_session_switch_for_a_client_no_subscriber_views_is_held_by_nobody() {
    let (mut server, client_id) = boot_server();
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);

    assert!(!server.send_switch(
        ClientId::new(),
        &koshi_core::command::SwitchTarget::Session {
            session_id: SessionId::new(),
            owner_user_id: None,
            session_name: None
        },
        None,
    ));

    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
}

#[test]
fn a_session_switch_offered_to_a_paused_subscriber_is_held_by_nobody() {
    let (mut server, client_id) = boot_server();
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let subscriber_id = server.subscriptions[0].subscriber_id;
    pause_subscribers(&mut server);
    let _backlog: Vec<Delivery> = delivery_receiver.try_iter().collect();

    assert!(!server.send_switch(
        client_id,
        &koshi_core::command::SwitchTarget::Session {
            session_id: SessionId::new(),
            owner_user_id: None,
            session_name: None
        },
        None,
    ));

    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        Vec::<Delivery>::new()
    );
    assert_eq!(
        server.event_bus.list_desynced_subscriber_ids(),
        vec![subscriber_id]
    );
}

#[test]
fn handing_the_inbox_over_keeps_the_receiver_the_panes_deliver_into() {
    let (server, sender) = build_test_server_with_event_sender();
    sender
        .send(RuntimeEvent::Quit)
        .expect("send before the swap");

    let inbox_receiver = server.into_inbox_receiver();

    sender
        .send(RuntimeEvent::Quit)
        .expect("send after the swap");
    for _ in 0..2 {
        let received_runtime_event = inbox_receiver.try_recv();
        let Ok(RuntimeEvent::Quit) = received_runtime_event else {
            panic!("expected Quit, got {received_runtime_event:?}");
        };
    }
    let Err(mpsc::TryRecvError::Empty) = inbox_receiver.try_recv() else {
        panic!("expected nothing more on the inbox");
    };
}

/// A server resumed from `body` over a fake PTY backend whose output wakes
/// the server's own inbox, with `pty_size_by_pane_id` as the carried PTY sizes,
/// no startup config, and no exit status.
fn resume_carried_server(
    body: ResumeBody,
    pty_size_by_pane_id: HashMap<PaneId, PtySize>,
) -> Server {
    let (runtime_event_sender, inbox_receiver) = mpsc::channel();
    Server::resume(
        Arc::new(FakePtyBackend::with_pty_sink(Arc::new(
            InboxSink::from_event_sender(runtime_event_sender),
        ))),
        inbox_receiver,
        Arc::default(),
        None,
        body,
        RESUME_FORMAT,
        pty_size_by_pane_id,
        HashMap::new(),
    )
}

/// One live pane as the PTY backend reports it: no terminal descriptor, so no
/// terminal name is read for it.
fn build_carried_pty_pane(pane_id: PaneId, pty_size: PtySize) -> CarriedPtyPane {
    CarriedPtyPane {
        pane_id,
        #[cfg(unix)]
        terminal_fd: None,
        process_id: 51234,
        pty_size,
        exit_status: None,
    }
}

#[test]
fn carrying_out_names_the_session_the_body_carries() {
    let (mut server, client_id) = boot_server();
    let (session_id, _tab_id, _pane_id) = get_booted_parts(&server, client_id);
    let session_name = server.session_by_id[&session_id].session_name.clone();

    let (header, body) = server.carry_out(&[]).expect("a session to carry");

    assert_eq!(header.session_id, session_id);
    assert_eq!(header.session_name, session_name);
    assert_eq!(body.session_by_id[&session_id].session_id, session_id);
    assert_eq!(body.session_by_id[&session_id].session_name, session_name);
    assert!(body.session_by_id[&session_id]
        .clients
        .get_client_by_id(client_id)
        .is_some());
}

#[test]
fn carrying_out_a_server_with_no_session_carries_nothing_and_changes_nothing() {
    let (mut server, _inbox_sender) = build_test_server_with_event_sender();

    assert!(server.carry_out(&[]).is_none());

    assert!(server.list_sessions().is_empty());
    assert!(server.list_terminal_engines().is_empty());
}

#[test]
fn carrying_out_sizes_each_pane_by_this_servers_record_and_the_backend_otherwise() {
    let (mut server, client_id) = boot_server();
    let (session_id, _tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let session_name = server.session_by_id[&session_id].session_name.clone();
    // 80x24 less the tabline and hint rows is 80x22, less the one-cell border
    // on each side is 78x20.
    assert_eq!(
        server.pty_size_by_pane_id[&root_pane_id],
        PtySize {
            column_count: 78,
            row_count: 20
        }
    );
    let unrecorded_pane_id = PaneId::new();
    let panes = [
        build_carried_pty_pane(
            root_pane_id,
            PtySize {
                column_count: 1,
                row_count: 1,
            },
        ),
        build_carried_pty_pane(
            unrecorded_pane_id,
            PtySize {
                column_count: 40,
                row_count: 12,
            },
        ),
    ];

    let (header, body) = server.carry_out(&panes).expect("a session to carry");

    assert_eq!(header.resume_format, RESUME_FORMAT);
    assert_eq!(header.session_id, session_id);
    assert_eq!(header.session_name, session_name);
    assert_eq!(
        header.carried_panes,
        vec![
            CarriedPane {
                pane_id: root_pane_id,
                process_id: 51234,
                row_count: 20,
                column_count: 78,
                terminal_fd: None,
                terminal_name: None,
                exit_status: None,
            },
            CarriedPane {
                pane_id: unrecorded_pane_id,
                process_id: 51234,
                row_count: 12,
                column_count: 40,
                terminal_fd: None,
                terminal_name: None,
                exit_status: None,
            },
        ]
    );
    // The state moved out of the server and into the body.
    assert_eq!(body.session_by_id.len(), 1);
    assert_eq!(body.carried_pane_state_by_pane_id.len(), 1);
    assert!(server.list_sessions().is_empty());
    assert!(server.list_terminal_engines().is_empty());
}

#[test]
fn a_resumed_server_puts_every_carried_engine_back_with_its_undecoded_bytes() {
    let (mut server, client_id) = boot_server();
    let (_session_id, _tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    // "hi" is printed; `ESC [` opens a control sequence that has no final byte
    // yet, so the parser stops there and holds those two bytes.
    server.handle_pty_output(
        root_pane_id,
        b"hi\x1b[",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    assert_eq!(
        server.terminal_engine_by_pane_id[&root_pane_id].get_undecoded_terminal_bytes(),
        b"\x1b["
    );
    let carried_size = server.pty_size_by_pane_id[&root_pane_id];

    let (_header, body) = server.carry_out(&[]).expect("a session to carry");
    assert_eq!(
        body.carried_pane_state_by_pane_id[&root_pane_id].undecoded_bytes,
        b"\x1b[".to_vec()
    );
    let carried_state = body.carried_pane_state_by_pane_id[&root_pane_id]
        .terminal_state
        .clone();

    let resumed_server = resume_carried_server(body, HashMap::from([(root_pane_id, carried_size)]));

    assert_eq!(resumed_server.terminal_engine_by_pane_id.len(), 1);
    assert_eq!(
        resumed_server.terminal_engine_by_pane_id[&root_pane_id].get_terminal_state(),
        &carried_state
    );
    assert_eq!(
        resumed_server.terminal_engine_by_pane_id[&root_pane_id].get_undecoded_terminal_bytes(),
        b"\x1b["
    );
    assert_eq!(
        resumed_server.pty_size_by_pane_id,
        HashMap::from([(root_pane_id, carried_size)])
    );
    assert_eq!(resumed_server.live_pane_ids, HashSet::from([root_pane_id]));
}

#[test]
fn a_resumed_server_keeps_queued_graphics_events() {
    let (mut server, client_id) = boot_server();
    let (_session_id, _tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    server.handle_pty_output(
        root_pane_id,
        b"\x1b_Ga=T,f=32,s=1,v=1,c=1,r=1,C=1;/wAA/w==\x1b\\",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    let (_header, body) = server.carry_out(&[]).expect("a session to carry");
    assert_eq!(
        body.carried_pane_state_by_pane_id[&root_pane_id]
            .graphics_events
            .len(),
        1
    );

    let mut resumed_server = resume_carried_server(
        body,
        HashMap::from([(
            root_pane_id,
            PtySize {
                column_count: 78,
                row_count: 20,
            },
        )]),
    );

    let terminal_engine = resumed_server
        .terminal_engine_by_pane_id
        .get_mut(&root_pane_id)
        .expect("the terminal engine");
    assert_eq!(
        terminal_engine
            .get_terminal_state()
            .list_image_placements()
            .len(),
        1
    );
    assert_eq!(
        terminal_engine.get_terminal_state().list_image_placements()[0].get_image_anchor(),
        (0, 0)
    );
    assert_eq!(
        terminal_engine.take_graphics_events(),
        vec![Ok(ImageRecord {
            protocol: GraphicsProtocol::Kitty,
            image: (DecodedImage {
                pixel_width: 1,
                pixel_height: 1,
                rgba_bytes: vec![255, 0, 0, 255],
            })
            .into(),
            animation: None,
            action: ImageAction::TransmitAndDisplay,
            display: ImageDisplay {
                requested_column_count: Some(1),
                requested_row_count: Some(1),
                should_move_cursor: false,
                ..ImageDisplay::default()
            },
            anchor: (0, 0),
        })]
    );
}

#[test]
fn a_resumed_server_keeps_the_graphics_queue_overflow_report() {
    let (mut server, client_id) = boot_server();
    let (_session_id, _tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let mut graphics_input_bytes = Vec::new();
    for _ in 0..66 {
        graphics_input_bytes
            .extend_from_slice(b"\x1b_Ga=T,f=32,s=1,v=1,c=1,r=1,C=1;/wAA/w==\x1b\\");
    }
    server.handle_pty_output(
        root_pane_id,
        &graphics_input_bytes,
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    let (_header, body) = server.carry_out(&[]).expect("a session to carry");
    assert_eq!(
        body.carried_pane_state_by_pane_id[&root_pane_id]
            .graphics_events
            .len(),
        koshi_terminal::engine::MAX_GRAPHICS_EVENT_BATCH_COUNT
    );

    let mut resumed_server = resume_carried_server(
        body,
        HashMap::from([(
            root_pane_id,
            PtySize {
                column_count: 78,
                row_count: 20,
            },
        )]),
    );
    let graphics_events = resumed_server
        .terminal_engine_by_pane_id
        .get_mut(&root_pane_id)
        .expect("the resumed engine")
        .take_graphics_events();

    assert_eq!(
        graphics_events.len(),
        koshi_terminal::engine::MAX_GRAPHICS_EVENT_BATCH_COUNT
    );
    assert_eq!(
        graphics_events.last(),
        Some(&Err(koshi_terminal::graphics::GraphicsError::QueueFull {
            dropped_event_count: 2
        }))
    );
}

#[test]
fn a_resumed_server_keeps_graphics_inside_a_split_screen_wrapper() {
    let (mut server, client_id) = boot_server();
    let (_session_id, _tab_id, root_pane_id) = get_booted_parts(&server, client_id);
    let image_graphics_bytes = b"\x1b]1337;File=inline=1;width=1;height=1:iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=\x07";
    let split_byte_index = image_graphics_bytes.len() / 2;
    let screen_wrap = |inner_graphics_bytes: &[u8]| {
        let mut wrapped_graphics_bytes = b"\x1bP".to_vec();
        wrapped_graphics_bytes.extend_from_slice(inner_graphics_bytes);
        wrapped_graphics_bytes.extend_from_slice(b"\x1b\\");
        wrapped_graphics_bytes
    };

    server.handle_pty_output(
        root_pane_id,
        &screen_wrap(&image_graphics_bytes[..split_byte_index]),
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    let (_header, body) = server.carry_out(&[]).expect("a session to carry");

    let mut resumed_server = resume_carried_server(
        body,
        HashMap::from([(
            root_pane_id,
            PtySize {
                column_count: 78,
                row_count: 20,
            },
        )]),
    );
    resumed_server.handle_pty_output(
        root_pane_id,
        &screen_wrap(&image_graphics_bytes[split_byte_index..]),
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    let graphics_events = resumed_server
        .terminal_engine_by_pane_id
        .get_mut(&root_pane_id)
        .expect("the resumed engine")
        .take_graphics_events();
    assert_eq!(graphics_events.len(), 1);
    let graphics_event = graphics_events
        .into_iter()
        .next()
        .expect("the resumed image event")
        .expect("the resumed image decodes");
    assert_eq!(graphics_event.protocol, GraphicsProtocol::Iterm2);
    assert_eq!(graphics_event.image.pixel_width, 1);
    assert_eq!(graphics_event.image.pixel_height, 1);
    assert_eq!(graphics_event.image.rgba_bytes, vec![0, 0, 0, 255]);
    assert_eq!(graphics_event.action, ImageAction::Display);
    assert_eq!(
        graphics_event.display,
        ImageDisplay {
            requested_width: Some(koshi_terminal::graphics::ImageDimension::Cells(1)),
            requested_height: Some(koshi_terminal::graphics::ImageDimension::Cells(1)),
            ..ImageDisplay::default()
        }
    );
    assert_eq!(graphics_event.anchor, (0, 0));
}

#[cfg(unix)]
#[test]
fn the_pane_check_names_the_first_pane_with_no_terminal_descriptor() {
    let pane_without_terminal_id = PaneId::new();
    let other_pane_id = PaneId::new();
    let panes = [
        build_carried_pty_pane(
            pane_without_terminal_id,
            PtySize {
                column_count: 80,
                row_count: 24,
            },
        ),
        build_carried_pty_pane(
            other_pane_id,
            PtySize {
                column_count: 80,
                row_count: 24,
            },
        ),
    ];

    assert_eq!(
        can_carry_panes(&panes),
        Err(format!(
            "pane {pane_without_terminal_id} has no terminal descriptor, so its terminal cannot cross the swap"
        ))
    );
}

#[cfg(unix)]
#[test]
fn a_binary_only_others_may_execute_passes_the_binary_check() {
    let binary_directory =
        std::env::temp_dir().join(format!("koshi-restart-otherexec-{}", std::process::id()));
    std::fs::create_dir_all(&binary_directory).expect("the directory is created");
    let executable_path = binary_directory.join("koshi");
    // The check tests `mode & 0o111`, so one execute bit anywhere in the mode
    // is enough.
    write_binary(&executable_path, 0o001);

    assert_eq!(is_binary_runnable(&executable_path), Ok(()));

    let _ = std::fs::remove_dir_all(&binary_directory);
}

/// Every delivery waiting on `delivery_receiver`, and whether its sender is
/// gone once they are read.
fn drain_deliveries(delivery_receiver: &DeliveryReceiver) -> (Vec<Delivery>, bool) {
    let mut waiting_deliveries = Vec::new();
    loop {
        match delivery_receiver.try_recv() {
            Ok(delivery) => waiting_deliveries.push(delivery),
            Err(mpsc::TryRecvError::Empty) => return (waiting_deliveries, false),
            Err(mpsc::TryRecvError::Disconnected) => return (waiting_deliveries, true),
        }
    }
}

/// A session left with one attached client, the one this returns, and
/// `auto-close-session` on.
fn boot_server_with_one_attached_client_under_auto_close() -> (Server, AttachAccepted) {
    let (mut server, genesis_client_id) = boot_server();
    let attachment = attach_with_token(&mut server, None, SystemTime::now());
    let _ = server.handle_client_detach(genesis_client_id);
    server.config.should_auto_close_session = true;
    (server, attachment)
}

#[test]
fn a_returning_client_leaves_its_view_filed_and_its_session_running_under_auto_close() {
    let (mut server, attachment) = boot_server_with_one_attached_client_under_auto_close();
    let (_, booted_tab_id, root_pane_id) = get_booted_parts(&server, attachment.client_id);
    let detached_at = SystemTime::now();

    let control_flow = server.handle_runtime_event(RuntimeEvent::ClientDetached {
        client_id: attachment.client_id,
        detached_at,
        is_streamed: true,
        is_returning: true,
        has_sent_leaving: false,
    });

    assert_eq!(control_flow, std::ops::ControlFlow::Continue(()));
    assert_eq!(
        server.session_by_id[&attachment.session_id]
            .clients
            .count_clients(),
        0
    );
    assert!(
        !server.is_quit_requested(),
        "a client that may attach again does not end the session"
    );
    assert_eq!(
        server
            .saved_view_store
            .take_saved_view(&attachment.resume_token, detached_at),
        Some(build_booted_saved_view(
            attachment.client_id,
            1,
            "host-2",
            booted_tab_id,
            root_pane_id,
            HashMap::new()
        )),
        "the view is filed under the token the attach minted"
    );
}

#[test]
fn a_client_that_does_not_return_ends_its_session_under_auto_close_and_still_files_its_view_with_or_without_leaving(
) {
    for has_sent_leaving in [true, false] {
        let (mut server, attachment) = boot_server_with_one_attached_client_under_auto_close();
        let (_, booted_tab_id, root_pane_id) = get_booted_parts(&server, attachment.client_id);
        let detached_at = SystemTime::now();

        let _ = server.handle_runtime_event(RuntimeEvent::ClientDetached {
            client_id: attachment.client_id,
            detached_at,
            is_streamed: true,
            is_returning: false,
            has_sent_leaving,
        });

        assert_eq!(
            server.session_by_id[&attachment.session_id]
                .clients
                .count_clients(),
            0,
            "has_sent_leaving {has_sent_leaving}"
        );
        assert!(
            server.is_quit_requested(),
            "has_sent_leaving {has_sent_leaving}"
        );
        assert_eq!(
            server
                .saved_view_store
                .take_saved_view(&attachment.resume_token, detached_at),
            Some(build_booted_saved_view(
                attachment.client_id,
                1,
                "host-2",
                booted_tab_id,
                root_pane_id,
                HashMap::new()
            )),
            "has_sent_leaving {has_sent_leaving}"
        );
    }
}

#[test]
fn a_returning_client_the_attach_reply_never_reached_files_no_view_and_keeps_its_session() {
    let (mut server, attachment) = boot_server_with_one_attached_client_under_auto_close();
    let detached_at = SystemTime::now();

    let _ = server.handle_runtime_event(RuntimeEvent::ClientDetached {
        client_id: attachment.client_id,
        detached_at,
        is_streamed: false,
        is_returning: true,
        has_sent_leaving: false,
    });

    assert_eq!(
        server.session_by_id[&attachment.session_id]
            .clients
            .count_clients(),
        0
    );
    assert!(!server.is_quit_requested());
    assert_eq!(
        server
            .saved_view_store
            .take_saved_view(&attachment.resume_token, detached_at),
        None
    );
}

#[test]
fn a_returning_detach_of_a_client_the_restart_grace_holds_changes_nothing() {
    let (mut server, client_id) = boot_server();
    let (session_id, _tab_id, _pane_id) = get_booted_parts(&server, client_id);
    server.client_ids_awaiting_reconnect.insert(client_id);

    assert_eq!(server.handle_returning_client_detach(client_id), Vec::new());
    assert_eq!(server.session_by_id[&session_id].clients.count_clients(), 1);
    assert!(server.client_ids_awaiting_reconnect.contains(&client_id));
}

#[test]
fn a_token_of_a_client_still_attached_takes_its_view_and_removes_that_client() {
    let (mut server, genesis_client_id) = boot_server();
    let (session_id, booted_tab_id, _root_pane_id) = get_booted_parts(&server, genesis_client_id);
    let (additional_tab_id, _additional_pane_id) = add_additional_tab(&mut server, session_id);
    let first_attachment = attach_with_token(&mut server, None, SystemTime::now());
    server
        .get_client_mut(first_attachment.client_id)
        .expect("the first client")
        .update_active_tab_id(additional_tab_id);
    let first_resume_token = first_attachment.resume_token.clone();

    let second_attachment = attach_with_token(
        &mut server,
        Some(first_resume_token.clone()),
        SystemTime::now(),
    );

    let session = &server.session_by_id[&session_id];
    assert_ne!(second_attachment.client_id, first_attachment.client_id);
    assert!(session
        .clients
        .get_client_by_id(first_attachment.client_id)
        .is_none());
    assert_eq!(
        session.clients.count_clients(),
        2,
        "the genesis client and the new one"
    );
    assert_eq!(
        session
            .clients
            .get_client_by_id(second_attachment.client_id)
            .expect("the client the token attached")
            .get_active_tab_id(),
        additional_tab_id
    );
    let (_, is_first_queue_closed) = drain_deliveries(&first_attachment.deliveries);
    assert!(is_first_queue_closed, "the removed client's queue closes");

    // The token is spent: presenting it again takes nothing over.
    let third_attachment =
        attach_with_token(&mut server, Some(first_resume_token), SystemTime::now());
    let session = &server.session_by_id[&session_id];
    assert_eq!(
        session
            .clients
            .get_client_by_id(second_attachment.client_id)
            .map(|client| client.get_active_tab_id()),
        Some(additional_tab_id)
    );
    assert_eq!(
        session
            .clients
            .get_client_by_id(third_attachment.client_id)
            .expect("the fresh client")
            .get_active_tab_id(),
        booted_tab_id
    );
}

#[test]
fn a_take_over_keeps_the_session_running_under_auto_close() {
    let (mut server, attachment) = boot_server_with_one_attached_client_under_auto_close();
    let (_, booted_tab_id, _) = get_booted_parts(&server, attachment.client_id);

    let returning_attachment = attach_with_token(
        &mut server,
        Some(attachment.resume_token.clone()),
        SystemTime::now(),
    );

    let session = &server.session_by_id[&attachment.session_id];
    assert_eq!(session.clients.count_clients(), 1);
    assert_eq!(
        session
            .clients
            .get_client_by_id(returning_attachment.client_id)
            .map(|client| client.get_active_tab_id()),
        Some(booted_tab_id)
    );
    assert!(!server.is_quit_requested());
}

#[test]
fn a_session_post_reaches_every_attached_client_once_and_stays_in_the_session_queue() {
    let (mut server, first_client_id) = boot_server();
    let session_id = *server.list_sessions().keys().next().expect("session");
    let second_client_id =
        attach_client_through_server(&mut server, first_client_id, TEST_VIEWPORT_SIZE, None);
    let (first_delivery_receiver, _) = server.subscribe(first_client_id, 60, None);
    server.handle_attach_answer_received(first_client_id);
    let (second_delivery_receiver, _) = server.subscribe(second_client_id, 60, None);
    server.handle_attach_answer_received(second_client_id);

    let control_flow = server.handle_runtime_event(RuntimeEvent::PostSessionNotification {
        session_id,
        severity: NotificationSeverity::Error,
        text: "pane …a1b2 killed by signal 9.".to_string(),
    });
    assert_eq!(control_flow, ControlFlow::Continue(()));

    let notification_queue = &server.list_sessions()[&session_id].notification_queue;
    let queued_entries: Vec<NotificationEntry> =
        notification_queue.list_queued_entries().cloned().collect();
    let [posted_entry] = queued_entries.as_slice() else {
        panic!("the session queue holds the one post, not {queued_entries:?}");
    };
    assert_eq!(
        posted_entry.notification_id.owner,
        NotificationQueueOwner::Session(session_id)
    );
    assert_eq!(posted_entry.notification_id.sequence, 0);
    assert_eq!(posted_entry.severity, NotificationSeverity::Error);
    assert_eq!(posted_entry.text, "pane …a1b2 killed by signal 9.");
    assert_eq!(notification_queue.get_revision(), 1);
    let expected_deliveries = vec![Delivery::NotificationPosted {
        revision: 1,
        posted_entry: Box::new(posted_entry.clone()),
    }];
    assert_eq!(
        first_delivery_receiver
            .try_iter()
            .collect::<Vec<Delivery>>(),
        expected_deliveries
    );
    assert_eq!(
        second_delivery_receiver
            .try_iter()
            .collect::<Vec<Delivery>>(),
        expected_deliveries
    );
}

#[test]
fn a_killed_pane_the_session_survives_posts_one_error_to_each_attached_client() {
    let (mut server, first_client_id) = boot_server();
    let (session_id, _, root_pane_id) = get_booted_parts(&server, first_client_id);
    let second_client_id =
        attach_client_through_server(&mut server, first_client_id, TEST_VIEWPORT_SIZE, None);
    let split_pane_id = split_booted_pane(&mut server, first_client_id, root_pane_id);
    let (first_delivery_receiver, _) = server.subscribe(first_client_id, 60, None);
    server.handle_attach_answer_received(first_client_id);
    let (second_delivery_receiver, _) = server.subscribe(second_client_id, 60, None);
    server.handle_attach_answer_received(second_client_id);

    let exit_events = server.handle_child_exit(split_pane_id, ExitStatus::Signaled(9));
    server.publish_events(&exit_events);

    let expected_text = format!("{} killed by signal 9.", split_pane_id.format_short_label());
    for delivery_receiver in [first_delivery_receiver, second_delivery_receiver] {
        let posted_texts: Vec<String> = delivery_receiver
            .try_iter()
            .filter_map(|delivery| match delivery {
                Delivery::NotificationPosted { posted_entry, .. } => Some(posted_entry.text),
                _ => None,
            })
            .collect();
        assert_eq!(posted_texts, vec![expected_text.clone()]);
    }
    let session = &server.list_sessions()[&session_id];
    assert_eq!(session.notification_queue.list_queued_entries().count(), 1);
}

#[test]
fn a_post_to_a_session_this_process_does_not_hold_changes_nothing() {
    let (mut server, client_id) = boot_server();
    let session_id = *server.list_sessions().keys().next().expect("session");
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let queue_before = server.list_sessions()[&session_id]
        .notification_queue
        .clone();

    server.post_session_notification(
        SessionId::new(),
        NotificationSeverity::Error,
        "lost",
        None,
        None,
    );

    assert_eq!(
        server.list_sessions()[&session_id].notification_queue,
        queue_before
    );
    assert_eq!(delivery_receiver.try_iter().count(), 0);
}

#[test]
fn a_paused_subscriber_that_missed_a_post_gets_the_whole_queue_in_its_resync() {
    let (mut server, client_id) = boot_server();
    let session_id = *server.list_sessions().keys().next().expect("session");
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let subscriber_id = server.subscriptions[0].subscriber_id;
    pause_subscribers(&mut server);
    server.post_session_notification(
        session_id,
        NotificationSeverity::Warning,
        "koshi.kdl: unknown key `tab-bar`",
        None,
        None,
    );
    let _delivery_backlog: Vec<Delivery> = delivery_receiver.try_iter().collect();
    let expected_render_snapshot = server.build_snapshot(client_id).expect("frame");
    let expected_notification_queue = server.list_sessions()[&session_id]
        .notification_queue
        .clone();

    server.resync_lagged(Instant::now());

    assert_eq!(
        expected_notification_queue
            .list_queued_entries()
            .map(|queued_entry| queued_entry.text.as_str())
            .collect::<Vec<&str>>(),
        vec!["koshi.kdl: unknown key `tab-bar`"]
    );
    assert_eq!(
        delivery_receiver.try_iter().collect::<Vec<_>>(),
        vec![Delivery::Snapshot {
            render_snapshot: Box::new(expected_render_snapshot),
            notification_queue: Box::new(expected_notification_queue),
            held_panes: list_quiet_held_panes(&server),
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

/// The text and the subject of each `NotificationPosted` that
/// `delivery_receiver` holds, oldest first. Every other delivery is dropped.
fn take_posted_notices(
    delivery_receiver: &DeliveryReceiver,
) -> Vec<(String, Option<NotificationSubject>)> {
    delivery_receiver
        .try_iter()
        .filter_map(|delivery| match delivery {
            Delivery::NotificationPosted { posted_entry, .. } => {
                Some((posted_entry.text, posted_entry.subject))
            }
            _ => None,
        })
        .collect()
}

/// The text and the subject of each entry `notification_queue` holds, oldest
/// first.
fn list_queued_notices(
    notification_queue: &NotificationQueue,
) -> Vec<(String, Option<NotificationSubject>)> {
    notification_queue
        .list_queued_entries()
        .map(|queued_entry| (queued_entry.text.clone(), queued_entry.subject.clone()))
        .collect()
}

/// `text` as a notice that reports on the client `subject_client_id`.
fn build_notice(text: &str, subject_client_id: ClientId) -> (String, Option<NotificationSubject>) {
    (
        text.to_string(),
        Some(NotificationSubject::Client(subject_client_id)),
    )
}

/// A connection end with no `Leaving` for `client_id`, as the driver takes it
/// from a reading loop that streamed: `is_returning` is what the connection
/// reports about attaching again.
fn build_lost_connection_detach(client_id: ClientId, is_returning: bool) -> RuntimeEvent {
    RuntimeEvent::ClientDetached {
        client_id,
        detached_at: SystemTime::now(),
        is_streamed: true,
        is_returning,
        has_sent_leaving: false,
    }
}

#[test]
fn a_remote_attach_posts_joined_remotely_to_every_client_once_the_joiner_reads_its_answer() {
    let (mut server, host_client_id) = boot_server();
    let (host_delivery_receiver, _) = server.subscribe(host_client_id, 60, None);
    server.handle_attach_answer_received(host_client_id);

    let bob_attachment = attach_from_origin_with_lost_answer(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        SystemTime::now(),
    );
    assert_eq!(take_posted_notices(&host_delivery_receiver), Vec::new());
    assert_eq!(
        list_queued_notices(&bob_attachment.notification_queue),
        Vec::new()
    );

    receive_attach_answer(&mut server, bob_attachment.client_id);
    let joined_notice = build_notice("bob (2) joined remotely.", bob_attachment.client_id);
    assert_eq!(
        take_posted_notices(&host_delivery_receiver),
        vec![joined_notice.clone()]
    );
    assert_eq!(
        take_posted_notices(&bob_attachment.deliveries),
        vec![joined_notice]
    );

    receive_attach_answer(&mut server, bob_attachment.client_id);
    assert_eq!(take_posted_notices(&host_delivery_receiver), Vec::new());
}

#[test]
fn an_answer_receipt_for_a_client_no_session_holds_posts_nothing() {
    let (mut server, host_client_id) = boot_server();
    let (host_delivery_receiver, _) = server.subscribe(host_client_id, 60, None);
    server.handle_attach_answer_received(host_client_id);

    receive_attach_answer(&mut server, ClientId::new());

    assert_eq!(take_posted_notices(&host_delivery_receiver), Vec::new());
}

#[test]
fn a_client_that_never_reads_its_answer_leaves_or_disconnects_with_no_notice() {
    let now = SystemTime::now();
    let (mut server, host_client_id) = boot_server();
    let (host_delivery_receiver, _) = server.subscribe(host_client_id, 60, None);
    server.handle_attach_answer_received(host_client_id);
    let bob_attachment = attach_from_origin_with_lost_answer(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let carol_attachment = attach_from_origin_with_lost_answer(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("carol"),
        now,
    );

    let _ = server.handle_runtime_event(RuntimeEvent::ClientDetached {
        client_id: bob_attachment.client_id,
        detached_at: now,
        is_streamed: true,
        is_returning: false,
        has_sent_leaving: true,
    });
    let _ = server.handle_runtime_event(build_lost_connection_detach(
        carol_attachment.client_id,
        true,
    ));

    assert_eq!(take_posted_notices(&host_delivery_receiver), Vec::new());
}

#[test]
fn an_attach_from_another_account_posts_joined_from_another_account_on_this_machine() {
    let (mut server, host_client_id) = boot_server();
    let (host_delivery_receiver, _) = server.subscribe(host_client_id, 60, None);
    server.handle_attach_answer_received(host_client_id);

    let other_account_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Local {
            is_same_user: false,
        },
        None,
        SystemTime::now(),
    );

    let other_account_label = get_client_label(&server, other_account_attachment.client_id);
    assert_eq!(
        take_posted_notices(&host_delivery_receiver),
        vec![build_notice(
            &format!("{other_account_label} (2) joined from another account on this machine."),
            other_account_attachment.client_id
        )]
    );
}

#[test]
fn the_host_account_posts_for_its_last_and_first_terminal_while_another_person_is_present() {
    let now = SystemTime::now();
    let (mut server, first_host_client_id) = boot_server();
    let bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let second_host_attachment = attach_with_token(&mut server, None, now);

    let _ = server.handle_client_detach(second_host_attachment.client_id);
    let _ = server.handle_client_detach(first_host_client_id);
    let returning_host_attachment = attach_with_token(&mut server, None, now);
    let _ = attach_with_token(&mut server, None, now);

    assert_eq!(
        take_posted_notices(&bob_attachment.deliveries),
        vec![
            build_notice("bob (2) joined remotely.", bob_attachment.client_id),
            build_notice("host (1) left.", first_host_client_id),
            build_notice("host (1) joined.", returning_host_attachment.client_id),
        ]
    );
}

#[test]
fn a_host_terminal_with_nobody_else_present_posts_nothing() {
    let (mut server, host_client_id) = boot_server();

    let _ = server.handle_client_detach(host_client_id);
    let _ = attach_with_token(&mut server, None, SystemTime::now());

    let session = server.get_sole_session().expect("the session");
    assert_eq!(list_queued_notices(&session.notification_queue), Vec::new());
}

#[test]
fn a_leaving_that_does_not_attach_again_posts_left_and_a_connection_that_may_posts_disconnected() {
    let now = SystemTime::now();
    let (mut server, host_client_id) = boot_server();
    let bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let carol_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("carol"),
        now,
    );
    let (host_delivery_receiver, _) = server.subscribe(host_client_id, 60, None);
    server.handle_attach_answer_received(host_client_id);
    let _ = take_posted_notices(&bob_attachment.deliveries);
    let _ = take_posted_notices(&carol_attachment.deliveries);

    let _ = server.handle_runtime_event(RuntimeEvent::ClientDetached {
        client_id: bob_attachment.client_id,
        detached_at: now,
        is_streamed: true,
        is_returning: false,
        has_sent_leaving: true,
    });
    let _ = server.handle_runtime_event(build_lost_connection_detach(
        carol_attachment.client_id,
        true,
    ));

    assert_eq!(
        take_posted_notices(&host_delivery_receiver),
        vec![
            build_notice("bob (2) left.", bob_attachment.client_id),
            build_notice("carol (3) disconnected.", carol_attachment.client_id),
        ]
    );
    assert_eq!(take_posted_notices(&bob_attachment.deliveries), Vec::new());
    assert_eq!(
        take_posted_notices(&carol_attachment.deliveries),
        vec![build_notice("bob (2) left.", bob_attachment.client_id)]
    );
}

#[test]
fn a_connection_on_this_machine_that_ends_with_no_leaving_posts_disconnected() {
    let (mut server, host_client_id) = boot_server();
    let other_account_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Local {
            is_same_user: false,
        },
        None,
        SystemTime::now(),
    );
    let other_account_label = get_client_label(&server, other_account_attachment.client_id);
    let (host_delivery_receiver, _) = server.subscribe(host_client_id, 60, None);
    server.handle_attach_answer_received(host_client_id);

    let _ = server.handle_runtime_event(build_lost_connection_detach(
        other_account_attachment.client_id,
        false,
    ));

    assert_eq!(
        take_posted_notices(&host_delivery_receiver),
        vec![build_notice(
            &format!("{other_account_label} (2) disconnected."),
            other_account_attachment.client_id
        )]
    );
    assert_eq!(
        server
            .get_session_for_client(other_account_attachment.client_id)
            .map(|session| session.session_id),
        None
    );
}

#[test]
fn a_detach_command_posts_left_once_and_the_connection_end_after_it_posts_nothing() {
    let (mut server, host_client_id) = boot_server();
    let bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        SystemTime::now(),
    );
    let (host_delivery_receiver, _) = server.subscribe(host_client_id, 60, None);
    server.handle_attach_answer_received(host_client_id);

    let _ = server.submit_command(CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::KeyBinding {
            client_id: bob_attachment.client_id,
        },
        Command::Detach(DetachArgs::default()),
    ));
    let _ = server.handle_runtime_event(build_lost_connection_detach(
        bob_attachment.client_id,
        false,
    ));

    assert_eq!(
        take_posted_notices(&host_delivery_receiver),
        vec![build_notice("bob (2) left.", bob_attachment.client_id)]
    );
}

#[test]
fn detach_all_posts_left_for_each_client_in_client_id_order() {
    let now = SystemTime::now();
    let (mut server, host_client_id) = boot_server();
    let bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let carol_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("carol"),
        now,
    );
    let _ = server.handle_client_detach(host_client_id);
    let notice_count_before = server
        .get_sole_session()
        .expect("the session")
        .notification_queue
        .list_queued_entries()
        .count();

    let _ = server.submit_command(CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::KeyBinding {
            client_id: bob_attachment.client_id,
        },
        Command::DetachAll,
    ));

    let mut left_notices = [
        (bob_attachment.client_id, "bob (2) left."),
        (carol_attachment.client_id, "carol (3) left."),
    ];
    left_notices.sort_by_key(|(left_client_id, _)| *left_client_id);
    let expected_notices: Vec<(String, Option<NotificationSubject>)> = left_notices
        .into_iter()
        .map(|(left_client_id, notice_text)| build_notice(notice_text, left_client_id))
        .collect();
    let session = server.get_sole_session().expect("the session");
    assert_eq!(
        list_queued_notices(&session.notification_queue)[notice_count_before..].to_vec(),
        expected_notices
    );
}

#[test]
fn a_dropped_link_posts_disconnected_and_its_redial_posts_reconnected_under_the_same_number() {
    let now = SystemTime::now();
    let (mut server, host_client_id) = boot_server();
    let (host_delivery_receiver, _) = server.subscribe(host_client_id, 60, None);
    server.handle_attach_answer_received(host_client_id);
    let bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );

    let _ =
        server.handle_runtime_event(build_lost_connection_detach(bob_attachment.client_id, true));
    let returning_bob_attachment = attach_from_origin_with_token(
        &mut server,
        Some(bob_attachment.resume_token.clone()),
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );

    assert_eq!(
        take_posted_notices(&host_delivery_receiver),
        vec![
            build_notice("bob (2) joined remotely.", bob_attachment.client_id),
            build_notice("bob (2) disconnected.", bob_attachment.client_id),
            build_notice("bob (2) reconnected.", returning_bob_attachment.client_id),
        ]
    );
    assert_eq!(
        take_posted_notices(&returning_bob_attachment.deliveries),
        vec![build_notice(
            "bob (2) reconnected.",
            returning_bob_attachment.client_id
        )]
    );
}

/// `bob`'s link drops and comes back 3 times while nothing else posts.
/// Every change reaches the host as it happens, and each one takes the place
/// of the one before it in the session's queue: the queue holds
/// `bob (2) joined remotely`, then `bob (2) reconnected` ×6.
#[test]
fn a_link_that_drops_and_comes_back_again_and_again_holds_one_entry_in_the_session_queue() {
    let now = SystemTime::now();
    let (mut server, host_client_id) = boot_server();
    let session_id = *server.list_sessions().keys().next().expect("session");
    let (host_delivery_receiver, _) = server.subscribe(host_client_id, 60, None);
    server.handle_attach_answer_received(host_client_id);
    let mut bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let mut expected_posted_notices = vec![build_notice(
        "bob (2) joined remotely.",
        bob_attachment.client_id,
    )];

    for _ in 0..3 {
        let dropped_client_id = bob_attachment.client_id;
        let _ = server.handle_runtime_event(build_lost_connection_detach(dropped_client_id, true));
        bob_attachment = attach_from_origin_with_token(
            &mut server,
            Some(bob_attachment.resume_token.clone()),
            ClientOrigin::Remote {
                has_whole_machine_grant: false,
            },
            Some("bob"),
            now,
        );
        expected_posted_notices.push(build_notice("bob (2) disconnected.", dropped_client_id));
        expected_posted_notices.push(build_notice(
            "bob (2) reconnected.",
            bob_attachment.client_id,
        ));
    }

    assert_eq!(
        take_posted_notices(&host_delivery_receiver),
        expected_posted_notices
    );
    let notification_queue = &server.list_sessions()[&session_id].notification_queue;
    assert_eq!(
        list_queued_notices(notification_queue),
        vec![
            expected_posted_notices[0].clone(),
            build_notice("bob (2) reconnected.", bob_attachment.client_id),
        ]
    );
    assert_eq!(
        notification_queue
            .list_queued_entries()
            .map(|queued_entry| queued_entry.repeat_count)
            .collect::<Vec<u32>>(),
        vec![1, 6]
    );
}

#[test]
fn a_redial_before_the_drop_is_read_posts_disconnected_then_reconnected() {
    let now = SystemTime::now();
    let (mut server, host_client_id) = boot_server();
    let (host_delivery_receiver, _) = server.subscribe(host_client_id, 60, None);
    server.handle_attach_answer_received(host_client_id);
    let bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );

    let returning_bob_attachment = attach_from_origin_with_token(
        &mut server,
        Some(bob_attachment.resume_token.clone()),
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );

    assert_eq!(
        take_posted_notices(&host_delivery_receiver),
        vec![
            build_notice("bob (2) joined remotely.", bob_attachment.client_id),
            build_notice("bob (2) disconnected.", bob_attachment.client_id),
            build_notice("bob (2) reconnected.", returning_bob_attachment.client_id),
        ]
    );
    assert_eq!(
        take_posted_notices(&bob_attachment.deliveries),
        vec![build_notice(
            "bob (2) joined remotely.",
            bob_attachment.client_id
        )]
    );
}

#[test]
fn an_image_swap_keeps_the_attention_kinds_each_pane_posted_since_its_last_visit() {
    let (mut server, _) = boot_server();
    let pane_id = *server.live_pane_ids.iter().next().expect("one pane");
    server
        .get_session_for_pane_mut(pane_id)
        .and_then(|session| session.panes.get_pane_record_mut_by_id(pane_id))
        .expect("the pane has a record")
        .notified_attention_kinds = vec![
        AttentionReasonKind::ProgramBlocked,
        AttentionReasonKind::Notify,
    ];

    let resumed_server = swap_server_image(&mut server);

    assert_eq!(
        resumed_server
            .get_session_for_pane(pane_id)
            .and_then(|session| session.panes.get_pane_record_by_id(pane_id))
            .expect("the pane has a record")
            .notified_attention_kinds,
        [
            AttentionReasonKind::ProgramBlocked,
            AttentionReasonKind::Notify
        ]
    );
}

/// `server` carried across an image swap and resumed: every client it held
/// awaits its re-attach.
fn swap_server_image(server: &mut Server) -> Server {
    let pty_size_by_pane_id = server.pty_size_by_pane_id.clone();
    let (_header, body) = server.carry_out(&[]).expect("a session to carry");
    resume_carried_server(body, pty_size_by_pane_id)
}

/// Attach to `server` from another machine as `claimed_attachment`'s client,
/// presenting its token, and hand back what the session answered.
fn claim_remote_client(server: &mut Server, claimed_attachment: &AttachAccepted) -> AttachAccepted {
    claim_client_from_origin(
        server,
        claimed_attachment,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
    )
}

/// Attach to `server` from `client_origin` as `claimed_attachment`'s client,
/// presenting its token, and hand back what the session answered. The client
/// never says that it read the answer.
fn claim_client_from_origin(
    server: &mut Server,
    claimed_attachment: &AttachAccepted,
    client_origin: ClientOrigin,
) -> AttachAccepted {
    server
        .handle_ipc_attach(
            Some(claimed_attachment.client_id),
            Some(claimed_attachment.resume_token.clone()),
            TEST_VIEWPORT_SIZE,
            None,
            false,
            None,
            true,
            SystemTime::now(),
            client_origin,
            None,
            60,
            None,
            None,
            false,
        )
        .expect("the session hands the record back")
}

#[test]
fn a_resume_claim_and_a_token_takeover_of_a_record_awaiting_its_reattach_post_nothing() {
    let now = SystemTime::now();
    let (mut server, _host_client_id) = boot_server();
    let bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let carol_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("carol"),
        now,
    );
    let mut resumed_server = swap_server_image(&mut server);
    let notices_before = list_queued_notices(
        &resumed_server
            .get_sole_session()
            .expect("the session")
            .notification_queue,
    );

    let presence_notices_before: Vec<(String, Option<NotificationSubject>)> = notices_before
        .iter()
        .filter(|(_, subject)| subject.is_some())
        .cloned()
        .collect();
    assert_eq!(
        presence_notices_before,
        vec![
            build_notice("bob (2) joined remotely.", bob_attachment.client_id),
            build_notice("carol (3) joined remotely.", carol_attachment.client_id),
        ]
    );

    let claimed_bob_attachment = claim_remote_client(&mut resumed_server, &bob_attachment);
    receive_attach_answer(&mut resumed_server, claimed_bob_attachment.client_id);
    let carol_takeover_attachment = attach_from_origin_with_token(
        &mut resumed_server,
        Some(carol_attachment.resume_token.clone()),
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("carol"),
        now,
    );

    assert_eq!(claimed_bob_attachment.client_id, bob_attachment.client_id);
    assert_eq!(
        carol_takeover_attachment.client_id,
        carol_attachment.client_id
    );
    let session = resumed_server.get_sole_session().expect("the session");
    assert_eq!(
        list_queued_notices(&session.notification_queue),
        notices_before
    );
}

#[test]
fn the_grace_window_closing_posts_disconnected_for_each_unclaimed_client_host_account_first() {
    let now = SystemTime::now();
    let (mut server, host_client_id) = boot_server();
    let bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let dave_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("dave"),
        now,
    );
    let mut resumed_server = swap_server_image(&mut server);
    let claimed_dave_attachment = claim_remote_client(&mut resumed_server, &dave_attachment);
    receive_attach_answer(&mut resumed_server, claimed_dave_attachment.client_id);

    let _ = resumed_server.handle_drop_unclaimed_clients(now);

    assert_eq!(
        take_posted_notices(&claimed_dave_attachment.deliveries),
        vec![
            build_notice("host (1) disconnected.", host_client_id),
            build_notice("bob (2) disconnected.", bob_attachment.client_id),
        ]
    );
}

#[test]
fn the_grace_window_closing_posts_disconnected_for_a_host_terminal_whose_only_other_person_also_awaits(
) {
    let now = SystemTime::now();
    let (mut server, genesis_host_client_id) = boot_server();
    let bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let host_attachment = attach_with_token(&mut server, None, now);
    let _ = server.handle_client_detach(genesis_host_client_id);
    let host_label = get_client_label(&server, host_attachment.client_id);
    let host_number = server
        .get_client_mut(host_attachment.client_id)
        .expect("the host terminal")
        .get_color_index()
        + 1;
    let mut resumed_server = swap_server_image(&mut server);
    let notices_before = list_queued_notices(
        &resumed_server
            .get_sole_session()
            .expect("the session")
            .notification_queue,
    );

    let _ = resumed_server.handle_drop_unclaimed_clients(now);

    assert!(
        bob_attachment.client_id < host_attachment.client_id,
        "bob's id sorts first"
    );
    let mut expected_notices = notices_before;
    expected_notices.push(build_notice(
        &format!("{host_label} ({host_number}) disconnected."),
        host_attachment.client_id,
    ));
    expected_notices.push(build_notice(
        "bob (2) disconnected.",
        bob_attachment.client_id,
    ));
    let session = resumed_server.get_sole_session().expect("the session");
    assert_eq!(
        list_queued_notices(&session.notification_queue),
        expected_notices
    );
}

/// The text and the subject of each entry the sole session of `server` queued
/// after its first `queued_notice_count` entries, oldest first.
fn list_queued_notices_after(
    server: &Server,
    queued_notice_count: usize,
) -> Vec<(String, Option<NotificationSubject>)> {
    let session = server.get_sole_session().expect("the session");
    list_queued_notices(&session.notification_queue)[queued_notice_count..].to_vec()
}

#[test]
fn a_redial_whose_answer_is_lost_posts_nothing_and_the_next_redial_with_the_same_token_posts_reconnected_once(
) {
    let now = SystemTime::now();
    let (mut server, host_client_id) = boot_server();
    let (host_delivery_receiver, _) = server.subscribe(host_client_id, 60, None);
    server.handle_attach_answer_received(host_client_id);
    let bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let _ =
        server.handle_runtime_event(build_lost_connection_detach(bob_attachment.client_id, true));

    let lost_redial_attachment = attach_from_origin_with_lost_answer(
        &mut server,
        Some(bob_attachment.resume_token.clone()),
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let _ = server.handle_runtime_event(build_lost_connection_detach(
        lost_redial_attachment.client_id,
        true,
    ));
    let redial_attachment = attach_from_origin_with_token(
        &mut server,
        Some(bob_attachment.resume_token.clone()),
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );

    assert_eq!(
        take_posted_notices(&host_delivery_receiver),
        vec![
            build_notice("bob (2) joined remotely.", bob_attachment.client_id),
            build_notice("bob (2) disconnected.", bob_attachment.client_id),
            build_notice("bob (2) reconnected.", redial_attachment.client_id),
        ]
    );
    assert_eq!(
        server
            .saved_view_store
            .take_saved_view(&lost_redial_attachment.resume_token, now),
        None,
        "the redial took back the one view filed under both tokens"
    );
}

#[test]
fn a_second_redial_with_the_same_token_replaces_a_redial_whose_answer_is_lost_with_no_notice() {
    let now = SystemTime::now();
    let (mut server, host_client_id) = boot_server();
    let (host_delivery_receiver, _) = server.subscribe(host_client_id, 60, None);
    server.handle_attach_answer_received(host_client_id);
    let bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let _ =
        server.handle_runtime_event(build_lost_connection_detach(bob_attachment.client_id, true));

    let lost_redial_attachment = attach_from_origin_with_lost_answer(
        &mut server,
        Some(bob_attachment.resume_token.clone()),
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let redial_attachment = attach_from_origin_with_token(
        &mut server,
        Some(bob_attachment.resume_token.clone()),
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );

    assert_eq!(
        take_posted_notices(&host_delivery_receiver),
        vec![
            build_notice("bob (2) joined remotely.", bob_attachment.client_id),
            build_notice("bob (2) disconnected.", bob_attachment.client_id),
            build_notice("bob (2) reconnected.", redial_attachment.client_id),
        ]
    );
    assert_eq!(
        server
            .get_session_for_client(lost_redial_attachment.client_id)
            .map(|session| session.session_id),
        None
    );
}

#[test]
fn a_restart_claim_whose_answer_is_lost_comes_back_with_the_token_it_presented() {
    let now = SystemTime::now();
    let (mut server, _host_client_id) = boot_server();
    let bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let mut resumed_server = swap_server_image(&mut server);
    let queued_notice_count = list_queued_notices_after(&resumed_server, 0).len();

    let claimed_bob_attachment = claim_remote_client(&mut resumed_server, &bob_attachment);
    let _ = resumed_server.handle_runtime_event(build_lost_connection_detach(
        claimed_bob_attachment.client_id,
        true,
    ));
    let redial_attachment = attach_from_origin_with_token(
        &mut resumed_server,
        Some(bob_attachment.resume_token.clone()),
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );

    assert_eq!(
        list_queued_notices_after(&resumed_server, queued_notice_count),
        vec![build_notice(
            "bob (2) reconnected.",
            redial_attachment.client_id
        )]
    );
    assert_eq!(
        resumed_server
            .get_session_for_client(redial_attachment.client_id)
            .and_then(|session| session.notification_queue.list_queued_entries().last())
            .map(|newest_entry| newest_entry.repeat_count),
        Some(2)
    );
}

#[test]
fn a_late_detach_of_a_restart_claim_whose_answer_is_lost_leaves_the_next_dial_attached() {
    let now = SystemTime::now();
    let (mut server, _host_client_id) = boot_server();
    let bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let mut resumed_server = swap_server_image(&mut server);
    let session_id = resumed_server
        .get_sole_session()
        .expect("the session")
        .session_id;
    let queued_notice_count = list_queued_notices_after(&resumed_server, 0).len();
    let claimed_bob_attachment = claim_remote_client(&mut resumed_server, &bob_attachment);
    assert_eq!(claimed_bob_attachment.client_id, bob_attachment.client_id);
    // The claim's writer stops: its receiver goes, and the next publish drops
    // its subscription before the reading loop reports the detach.
    drop(claimed_bob_attachment);
    resumed_server.publish_events(&[Event::Quit(QuitCause::Requested)]);

    let redial_attachment = claim_remote_client(&mut resumed_server, &bob_attachment);
    receive_attach_answer(&mut resumed_server, redial_attachment.client_id);
    let _ = resumed_server.handle_runtime_event(RuntimeEvent::ClientDetached {
        client_id: bob_attachment.client_id,
        detached_at: now,
        is_streamed: false,
        is_returning: true,
        has_sent_leaving: false,
    });

    assert_ne!(redial_attachment.client_id, bob_attachment.client_id);
    assert_eq!(
        resumed_server
            .get_session_for_client(redial_attachment.client_id)
            .map(|session| session.session_id),
        Some(session_id)
    );
    let viewed_client_ids: Vec<ClientId> = resumed_server
        .subscriptions
        .iter()
        .map(|frame_subscription| frame_subscription.client_id)
        .collect();
    assert_eq!(viewed_client_ids, vec![redial_attachment.client_id]);
    assert_eq!(
        list_queued_notices_after(&resumed_server, queued_notice_count),
        vec![build_notice(
            "bob (2) reconnected.",
            redial_attachment.client_id
        )]
    );
    assert_eq!(
        resumed_server
            .get_session_for_client(redial_attachment.client_id)
            .and_then(|session| session.notification_queue.list_queued_entries().last())
            .map(|newest_entry| newest_entry.repeat_count),
        Some(2)
    );
}

#[test]
fn a_token_takeover_of_a_record_whose_arrival_never_posted_posts_that_arrival_on_the_answer() {
    let now = SystemTime::now();
    let (mut server, _host_client_id) = boot_server();
    let bob_attachment = attach_from_origin_with_lost_answer(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let mut resumed_server = swap_server_image(&mut server);
    let queued_notice_count = list_queued_notices_after(&resumed_server, 0).len();

    let takeover_attachment = attach_from_origin_with_lost_answer(
        &mut resumed_server,
        Some(bob_attachment.resume_token.clone()),
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    assert_eq!(
        list_queued_notices_after(&resumed_server, queued_notice_count),
        Vec::new()
    );

    receive_attach_answer(&mut resumed_server, takeover_attachment.client_id);
    assert_eq!(
        list_queued_notices_after(&resumed_server, queued_notice_count),
        vec![build_notice(
            "bob (2) joined remotely.",
            takeover_attachment.client_id
        )]
    );
}

#[test]
fn the_grace_window_closing_posts_nothing_for_a_client_whose_arrival_never_posted() {
    let now = SystemTime::now();
    let (mut server, host_client_id) = boot_server();
    let _bob_attachment = attach_from_origin_with_lost_answer(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let dave_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("dave"),
        now,
    );
    let mut resumed_server = swap_server_image(&mut server);
    let claimed_dave_attachment = claim_remote_client(&mut resumed_server, &dave_attachment);
    receive_attach_answer(&mut resumed_server, claimed_dave_attachment.client_id);

    let _ = resumed_server.handle_drop_unclaimed_clients(now);

    assert_eq!(
        take_posted_notices(&claimed_dave_attachment.deliveries),
        vec![build_notice("host (1) disconnected.", host_client_id)]
    );
}

#[test]
fn a_redial_whose_reply_was_never_written_files_its_view_under_the_token_it_presented() {
    let now = SystemTime::now();
    let (mut server, host_client_id) = boot_server();
    let (host_delivery_receiver, _) = server.subscribe(host_client_id, 60, None);
    server.handle_attach_answer_received(host_client_id);
    let bob_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );
    let _ =
        server.handle_runtime_event(build_lost_connection_detach(bob_attachment.client_id, true));
    let unwritten_redial_attachment = attach_from_origin_with_lost_answer(
        &mut server,
        Some(bob_attachment.resume_token.clone()),
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );

    let _ = server.handle_runtime_event(RuntimeEvent::ClientDetached {
        client_id: unwritten_redial_attachment.client_id,
        detached_at: now,
        is_streamed: false,
        is_returning: true,
        has_sent_leaving: false,
    });
    assert_eq!(
        server
            .saved_view_store
            .take_saved_view(&unwritten_redial_attachment.resume_token, now),
        None,
        "the token the unwritten reply carried takes back nothing"
    );
    let redial_attachment = attach_from_origin_with_token(
        &mut server,
        Some(bob_attachment.resume_token.clone()),
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("bob"),
        now,
    );

    assert_eq!(
        take_posted_notices(&host_delivery_receiver),
        vec![
            build_notice("bob (2) joined remotely.", bob_attachment.client_id),
            build_notice("bob (2) disconnected.", bob_attachment.client_id),
            build_notice("bob (2) reconnected.", redial_attachment.client_id),
        ]
    );
}

#[test]
fn an_owner_terminal_whose_reclaim_answer_is_lost_keeps_the_owner_present_until_its_connection_ends(
) {
    let now = SystemTime::now();
    let (mut server, host_client_id) = boot_server();
    let host_attachment = attach_with_token(&mut server, None, now);
    let second_host_attachment = attach_with_token(&mut server, None, now);
    let carol_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("carol"),
        now,
    );
    let _ = server.handle_client_detach(host_client_id);
    let second_host_label = get_client_label(&server, second_host_attachment.client_id);
    let second_host_number = server
        .get_client_mut(second_host_attachment.client_id)
        .expect("the second host terminal")
        .get_color_index()
        + 1;
    let mut resumed_server = swap_server_image(&mut server);
    let host_account = ClientOrigin::Local { is_same_user: true };
    let claimed_host_attachment =
        claim_client_from_origin(&mut resumed_server, &host_attachment, host_account);
    receive_attach_answer(&mut resumed_server, claimed_host_attachment.client_id);
    let claimed_carol_attachment = claim_remote_client(&mut resumed_server, &carol_attachment);
    receive_attach_answer(&mut resumed_server, claimed_carol_attachment.client_id);
    let _ = claim_client_from_origin(&mut resumed_server, &second_host_attachment, host_account);

    let _ = resumed_server.handle_runtime_event(RuntimeEvent::ClientDetached {
        client_id: claimed_host_attachment.client_id,
        detached_at: now,
        is_streamed: true,
        is_returning: false,
        has_sent_leaving: true,
    });
    assert_eq!(
        take_posted_notices(&claimed_carol_attachment.deliveries),
        Vec::new(),
        "the second host terminal still stands for the owner"
    );

    let _ = resumed_server.handle_runtime_event(build_lost_connection_detach(
        second_host_attachment.client_id,
        true,
    ));
    assert_eq!(
        take_posted_notices(&claimed_carol_attachment.deliveries),
        vec![build_notice(
            &format!("{second_host_label} ({second_host_number}) disconnected."),
            second_host_attachment.client_id
        )]
    );
}

#[test]
fn an_owner_terminal_still_on_its_way_back_after_an_update_keeps_the_owner_present() {
    let now = SystemTime::now();
    let (mut server, host_client_id) = boot_server();
    let host_attachment = attach_with_token(&mut server, None, now);
    let second_host_attachment = attach_with_token(&mut server, None, now);
    let carol_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("carol"),
        now,
    );
    let _ = server.handle_client_detach(host_client_id);
    let second_host_label = get_client_label(&server, second_host_attachment.client_id);
    let second_host_number = server
        .get_client_mut(second_host_attachment.client_id)
        .expect("the second host terminal")
        .get_color_index()
        + 1;
    let mut resumed_server = swap_server_image(&mut server);
    let host_account = ClientOrigin::Local { is_same_user: true };
    let claimed_host_attachment =
        claim_client_from_origin(&mut resumed_server, &host_attachment, host_account);
    receive_attach_answer(&mut resumed_server, claimed_host_attachment.client_id);
    let claimed_carol_attachment = claim_remote_client(&mut resumed_server, &carol_attachment);
    receive_attach_answer(&mut resumed_server, claimed_carol_attachment.client_id);

    let _ = resumed_server.handle_runtime_event(RuntimeEvent::ClientDetached {
        client_id: claimed_host_attachment.client_id,
        detached_at: now,
        is_streamed: true,
        is_returning: false,
        has_sent_leaving: true,
    });
    let claimed_second_host_attachment =
        claim_client_from_origin(&mut resumed_server, &second_host_attachment, host_account);
    receive_attach_answer(
        &mut resumed_server,
        claimed_second_host_attachment.client_id,
    );
    assert_eq!(
        take_posted_notices(&claimed_carol_attachment.deliveries),
        Vec::new()
    );

    let _ = resumed_server.handle_runtime_event(RuntimeEvent::ClientDetached {
        client_id: claimed_second_host_attachment.client_id,
        detached_at: now,
        is_streamed: true,
        is_returning: false,
        has_sent_leaving: true,
    });
    assert_eq!(
        take_posted_notices(&claimed_carol_attachment.deliveries),
        vec![build_notice(
            &format!("{second_host_label} ({second_host_number}) left."),
            second_host_attachment.client_id
        )]
    );
}

#[test]
fn the_grace_window_closing_posts_one_owner_departure_for_two_unclaimed_owner_terminals() {
    let now = SystemTime::now();
    let (mut server, host_client_id) = boot_server();
    let second_host_attachment = attach_with_token(&mut server, None, now);
    let carol_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("carol"),
        now,
    );
    let last_owner_client_id = host_client_id.max(second_host_attachment.client_id);
    let last_owner_label = get_client_label(&server, last_owner_client_id);
    let last_owner_number = server
        .get_client_mut(last_owner_client_id)
        .expect("the last owner terminal")
        .get_color_index()
        + 1;
    let mut resumed_server = swap_server_image(&mut server);
    let claimed_carol_attachment = claim_remote_client(&mut resumed_server, &carol_attachment);
    receive_attach_answer(&mut resumed_server, claimed_carol_attachment.client_id);

    let _ = resumed_server.handle_drop_unclaimed_clients(now);

    assert_eq!(
        take_posted_notices(&claimed_carol_attachment.deliveries),
        vec![build_notice(
            &format!("{last_owner_label} ({last_owner_number}) disconnected."),
            last_owner_client_id
        )]
    );
}

#[test]
fn a_fresh_owner_terminal_posts_nothing_while_another_owner_terminal_is_on_its_way_back() {
    let now = SystemTime::now();
    let (mut server, genesis_host_client_id) = boot_server();
    let _waiting_host_attachment = attach_with_token(&mut server, None, now);
    let carol_attachment = attach_from_origin_with_token(
        &mut server,
        None,
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
        Some("carol"),
        now,
    );
    let _ = server.handle_client_detach(genesis_host_client_id);
    let mut resumed_server = swap_server_image(&mut server);
    let claimed_carol_attachment = claim_remote_client(&mut resumed_server, &carol_attachment);
    receive_attach_answer(&mut resumed_server, claimed_carol_attachment.client_id);

    let _ = attach_with_token(&mut resumed_server, None, now);

    assert_eq!(
        take_posted_notices(&claimed_carol_attachment.deliveries),
        Vec::new()
    );
}
