//! End-to-end input tests through the viewer's keymap: keys passed through to
//! the pane, the lock escape key, keys held while a multi-chord binding is
//! incomplete, multi-chord dispatch, the timeout fallback, which pane a press
//! may reach, host paste, and pane resize.

use super::*;
use koshi_core::command::TogglePaneFullscreenArgs;

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::sync::{mpsc, Arc};

use crate::runtime::command::tests::{
    attach_second_client, build_floating_new_pane_args, create_floating_pane,
    create_session_with_attached_client, get_command_outcome,
};
use crate::runtime::event::RuntimeEvent;
use crate::runtime::pty_inbox::InboxSink;
use crate::runtime::render_schedule::tests::{
    mark_changed_views_then_compute_frame_wait, subscribe_and_push_first_frame,
};
use crate::runtime::tests::build_viewer;
use koshi_config::conflict::KeymapVerdict;
use koshi_config::layer::{PartialKeybindingsConfig, PartialKoshiConfig, PartialLayoutDefaults};
use koshi_config::types::{BoundAction, KeybindingsConfig, ModeBindings, ModeName};
use koshi_core::action::ActionReference;
use koshi_core::command::{
    ClosePaneArgs, Command, FocusPaneArgs, FocusTarget, NewPaneArgs, NewPanePlacement,
    PanePlacementTarget, PlacePaneArgs, TiledPlacementTarget,
};
use koshi_core::geometry::{Direction, PaneArea, Point, Size};
use koshi_core::ids::SessionId;
use koshi_core::key::{
    BindingModifierFlags, ExtendedKeysMode, Key, KeyChord, KeyEventKind, KeyIdentity,
    KeyModifierFlags, KeySequence, NamedKey,
};
use koshi_core::lock::LockMode;
use koshi_core::mouse::{MouseButton, MouseKind, ScrollDirection};
use koshi_layout::edit::split_leaf;
use koshi_layout::tree::{LayoutNode, SplitNode};
use koshi_test_support::fake_pty::FakePtyBackend;
use koshi_test_support::fixtures::build_key_input_for_chord;
use std::time::{Duration, Instant};

use koshi_client::input::{InputReadStamp, KeyOutcome};
use koshi_client::Client as ViewerClient;
use koshi_ipc::protocol::FiredAction;
use koshi_pty::error::PtyError;
use koshi_renderer::snapshot::Delivery;

use crate::server::Server;

use koshi_core::command::{CommandEnvelope, CommandResult, CommandSource};
use koshi_core::ids::CommandId;
use koshi_core::registry::ActionRegistry;
use koshi_core::resolve::{resolve_action, DispatchPlan};
use std::time::SystemTime;

impl Server {
    /// Run the action a viewer's keypress resolved to, the way an attached
    /// viewer does: resolve `bound_action.action_reference` against the
    /// built-in table with `new_pane_direction`, dispatch the command it
    /// stands for attributed to `client_id`'s keybinding, then mark the view
    /// changed of each subscriber whose frame shows a changed state
    /// ([`Server::mark_changed_views`]). A viewer-local action dispatches
    /// nothing.
    ///
    /// An action that does not resolve dispatches nothing and marks nothing.
    fn handle_bound_action(
        &mut self,
        client_id: ClientId,
        fired_action: FiredAction,
        new_pane_direction: Direction,
    ) {
        let Ok(dispatch_plan) = resolve_action(
            &fired_action.action_reference,
            &ActionRegistry::new(),
            new_pane_direction,
        ) else {
            return;
        };
        if let DispatchPlan::Command(command) = dispatch_plan {
            let command_envelope = CommandEnvelope::from_parts(
                CommandId::new(),
                CommandSource::from_key_binding(client_id),
                *command,
            );
            let _ = self.dispatch(command_envelope);
        }
        self.mark_changed_views();
    }
}

/// The stamp of a read at `read_at` against a screen whose frame carries the
/// move count `0`.
fn build_input_read_stamp(read_at: Instant) -> InputReadStamp {
    InputReadStamp {
        read_at,
        painted_input_pane_moved_by_others_count: 0,
    }
}

fn build_test_server() -> (Server, Arc<FakePtyBackend>, ClientId, ViewerClient) {
    let (event_sender, inbox_receiver) = mpsc::channel();
    let fake_pty_backend = Arc::new(FakePtyBackend::with_pty_sink(Arc::new(
        InboxSink::from_event_sender(event_sender),
    )));
    let mut server =
        Server::from_runtime_parts(fake_pty_backend.clone(), inbox_receiver, Arc::default());
    let client_id = create_session_with_attached_client(
        &mut server,
        SessionId::new(),
        Size {
            column_count: 80,
            row_count: 24,
        },
        SystemTime::UNIX_EPOCH,
    )
    .expect("bootstrap");
    let viewer = build_viewer(client_id);
    (server, fake_pty_backend, client_id, viewer)
}

/// One keypress, the way the running binary delivers it: the viewer decides
/// what the chord means, and only what it resolves to reaches the session.
/// The viewer then applies the frame the session composes for it, when the
/// session still has the client.
fn apply_key_press(
    server: &mut Server,
    viewer: &mut ViewerClient,
    key_chord: KeyChord,
    current_time: Instant,
) {
    let client_id = viewer.get_client_id();
    match viewer.resolve_key(key_chord, build_input_read_stamp(current_time)) {
        KeyOutcome::Fire(fired_action) => {
            let new_pane_direction = viewer.get_client_config().layout.new_pane_direction;
            server.handle_bound_action(client_id, fired_action, new_pane_direction);
        }
        KeyOutcome::PassThrough(passthrough_key_chord) => {
            server.handle_key_inputs(
                client_id,
                &[build_key_input_for_chord(passthrough_key_chord)],
            );
        }
        KeyOutcome::Pending | KeyOutcome::Discard => {}
    }
    if let Some(render_snapshot) = server.build_snapshot(client_id) {
        viewer.apply_render_snapshot(&render_snapshot);
    }
}

/// Fire an open sequence's binding if its ambiguity deadline has passed, then
/// apply the frame the session composes for the viewer, when the session
/// still has the client.
fn expire_pending_key_sequence(
    server: &mut Server,
    viewer: &mut ViewerClient,
    current_time: Instant,
) {
    if let Some(fired_action) = viewer.expire_key_sequence(current_time) {
        let new_pane_direction = viewer.get_client_config().layout.new_pane_direction;
        server.handle_bound_action(viewer.get_client_id(), fired_action, new_pane_direction);
    }
    if let Some(render_snapshot) = server.build_snapshot(viewer.get_client_id()) {
        viewer.apply_render_snapshot(&render_snapshot);
    }
}

fn build_key_chord(modifier_flags: BindingModifierFlags, key_character: char) -> KeyChord {
    KeyChord::from_parts(modifier_flags, Key::Char(key_character))
}

/// An unmodified named key, for the arrows the default focus and resize
/// sequences continue with.
fn build_named_key_chord(named_key: NamedKey) -> KeyChord {
    KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(named_key))
}

fn get_only_pane_id(server: &Server) -> koshi_core::ids::PaneId {
    *server.live_pane_ids.iter().next().expect("one pane")
}

/// Whether the session still holds `client_id`.
fn is_client_attached(server: &Server, client_id: ClientId) -> bool {
    server
        .list_sessions()
        .values()
        .next()
        .expect("one session")
        .clients
        .get_client_by_id(client_id)
        .is_some()
}

/// The client's scroll offset for the pane — `0` means the view follows live output.
fn get_client_scroll_offset(
    server: &Server,
    client_id: ClientId,
    pane_id: koshi_core::ids::PaneId,
) -> usize {
    server
        .list_sessions()
        .values()
        .next()
        .expect("one session")
        .clients
        .get_client_by_id(client_id)
        .expect("client present")
        .get_scroll_offset(pane_id)
}

/// A bootstrapped server whose one client has scrolled its view 3 lines up into
/// a pane's history.
fn build_server_with_scrolled_client() -> (Server, koshi_core::ids::PaneId, ClientId, ViewerClient)
{
    let (mut server, _fake_pty_backend, client_id, viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        &b"\n".repeat(40),
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    ); // push lines into history
    server.scroll_up(client_id, pane_id, 3);
    (server, pane_id, client_id, viewer)
}

/// Runs `command` as if `client_id` had issued it from a keybinding, and
/// checks that it applied with exactly `expected_event_names`, in order.
fn dispatch_test_command(
    server: &mut Server,
    client_id: ClientId,
    command: Command,
    expected_event_names: &[&'static str],
) {
    let command_envelope = CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_key_binding(client_id),
        command,
    );
    assert_eq!(
        get_command_outcome(&server.dispatch(command_envelope)),
        Ok(expected_event_names.to_vec()),
        "test setup: the command applied"
    );
}

#[test]
fn unbound_plain_key_passes_to_focused_pty() {
    let (mut server, fake_pty_backend, _client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'a'),
        Instant::now(),
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![vec![b'a']]
    );
}

#[test]
fn an_unbound_arrow_follows_the_focused_panes_application_cursor_mode() {
    let (mut server, fake_pty_backend, _client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let up_key_chord = KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(NamedKey::Up));

    // A shell leaves application-cursor-keys mode off, and reads `ESC [ A`.
    apply_key_press(&mut server, &mut viewer, up_key_chord, Instant::now());
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1b[A".to_vec()]
    );

    // vim turns it on (DECCKM, `ESC [ ? 1 h`) and now reads `ESC O A` for the
    // same press. The pane's mode, not the press, picks the bytes.
    server.handle_pty_output(pane_id, b"\x1b[?1h", SystemTime::UNIX_EPOCH, Instant::now());
    apply_key_press(&mut server, &mut viewer, up_key_chord, Instant::now());
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1b[A".to_vec(), b"\x1bOA".to_vec()]
    );
}

#[test]
fn a_buffered_key_reaches_no_pane_at_all_even_after_focus_moves() {
    // The chords of an unfinished key sequence belong to koshi, not to any
    // pane. Focus can move while one waits, for example on a `core:focus-pane`
    // command over IPC. No pane ever receives the buffered key.
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let original_pane_id = get_only_pane_id(&server);
    let up_key_chord = KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(NamedKey::Up));
    let current_time = Instant::now();

    // A second pane, which takes focus. It runs vim: application-cursor-keys on.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'n'),
        current_time,
    );
    let focused_pane_id = get_focused_pane_id(&server, client_id);
    assert_ne!(focused_pane_id, original_pane_id);
    server.handle_pty_output(
        focused_pane_id,
        b"\x1b[?1h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );

    // `<Up> x` makes a bare `<Up>` a prefix. Pressing `<Up>` opens a sequence.
    configure_normal_keybinding(
        &mut viewer,
        KeySequence::from_first_and_rest(
            up_key_chord,
            vec![build_key_chord(BindingModifierFlags::NONE, 'x')],
        ),
        ActionReference::from_core_action_name("new-tab").expect("valid core action name"),
    );
    apply_key_press(&mut server, &mut viewer, up_key_chord, current_time);

    // Focus moves off that pane without a keypress, on a `core:focus-pane`
    // command from the mouse. Only a keypress touches a pending sequence: the
    // buffered `<Up>` is still open when the focused pane changes.
    let command_envelope = CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::Mouse { client_id },
        Command::FocusPane(FocusPaneArgs {
            focus_target: FocusTarget::Pane(original_pane_id),
            client_id: Some(client_id),
        }),
    );
    let dispatch_result = server.dispatch(command_envelope);
    assert_eq!(
        get_focused_pane_id(&server, client_id),
        original_pane_id,
        "{dispatch_result:?}"
    );

    // `z` continues nothing: it is discarded, and the sequence stands. Neither
    // pane sees a byte: not the buffered `<Up>`, not the `z`.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'z'),
        current_time,
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(focused_pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(original_pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(
        viewer.get_pending_key_sequence().cloned(),
        Some(KeySequence::from(up_key_chord)),
        "the open sequence outlives a key it cannot use"
    );

    // Escape leaves the sequence, and still nothing is typed at either pane.
    apply_key_press(
        &mut server,
        &mut viewer,
        KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(NamedKey::Esc)),
        current_time,
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(focused_pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(original_pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn a_buffered_arrow_is_never_written_even_when_its_pane_flips_cursor_mode() {
    // A pane can turn application-cursor-keys mode on from its own output while
    // a sequence waits. The buffered `<Up>` is never written in either mode.
    let (mut server, fake_pty_backend, _client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let up_key_chord = KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(NamedKey::Up));

    // `<Up> x` makes a bare `<Up>` a prefix. Pressing `<Up>` opens a sequence
    // and passes nothing through.
    configure_normal_keybinding(
        &mut viewer,
        KeySequence::from_first_and_rest(
            up_key_chord,
            vec![build_key_chord(BindingModifierFlags::NONE, 'x')],
        ),
        ActionReference::from_core_action_name("new-tab").expect("valid core action name"),
    );

    // Press `<Up>` while the pane is a plain shell: buffered, nothing written.
    let current_time = Instant::now();
    apply_key_press(&mut server, &mut viewer, up_key_chord, current_time);
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );

    // The pane now turns application-cursor-keys mode ON, mid-sequence.
    server.handle_pty_output(pane_id, b"\x1b[?1h", SystemTime::UNIX_EPOCH, Instant::now());

    // `z` continues nothing. It is discarded and the sequence stands. The pane
    // sees neither the arrow nor the `z`, in either cursor mode.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'z'),
        current_time,
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );

    // Completing the sequence fires the binding and still writes no bytes to
    // the pane.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'x'),
        current_time,
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn a_modified_arrow_keeps_its_modifier_on_the_way_to_the_pane() {
    let (mut server, fake_pty_backend, _client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);

    // `<C-Right>` reaches the pane as `ESC [ 1 ; 5 C`, with the Control
    // modifier kept.
    apply_key_press(
        &mut server,
        &mut viewer,
        KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Named(NamedKey::Right)),
        Instant::now(),
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1b[1;5C".to_vec()]
    );
}

#[test]
fn the_lock_chord_flips_the_client_both_ways_without_pty_bytes() {
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let current_time = Instant::now();
    // `<C-l>` locks in normal mode…
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'l'),
        current_time,
    );
    assert_eq!(
        server
            .get_session_for_client(client_id)
            .unwrap()
            .clients
            .get_client_by_id(client_id)
            .unwrap()
            .get_lock_mode(),
        LockMode::Locked
    );
    // …and the same chord is the reserved unlock in locked mode.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'l'),
        current_time,
    );
    assert_eq!(
        server
            .get_session_for_client(client_id)
            .unwrap()
            .clients
            .get_client_by_id(client_id)
            .unwrap()
            .get_lock_mode(),
        LockMode::Normal
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn quit_binding_detaches_the_client_in_normal_mode() {
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'q'),
        Instant::now(),
    );
    // `auto-close-session` defaults off. The client leaves and the session
    // keeps running.
    assert!(!is_client_attached(&server, client_id));
    assert!(!server.is_quit_requested());
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn quit_binding_detaches_the_client_in_locked_mode_too() {
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let current_time = Instant::now();
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'l'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'q'),
        current_time,
    );
    assert!(!is_client_attached(&server, client_id));
    assert!(!server.is_quit_requested());
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn quit_binding_ends_the_session_when_auto_close_is_on() {
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    server.config.should_auto_close_session = true;
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'q'),
        Instant::now(),
    );
    // The sole client leaves and the setting ends the session. Teardown keeps
    // the graceful window.
    assert!(!is_client_attached(&server, client_id));
    assert!(server.is_quit_requested());
    assert!(!server.should_shutdown_immediately);
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn continuous_resize_keeps_the_prefix_armed_for_repeat_presses() {
    let (mut server, _fake_pty_backend, _client_id, mut viewer) = build_test_server();
    let current_time = Instant::now();
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'n'),
        current_time,
    );

    // First resize: full `<C-s> <Left>` sequence.
    let pty_sizes_before = server.pty_size_by_pane_id.clone();
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 's'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_named_key_chord(NamedKey::Left),
        current_time,
    );
    let pty_sizes_after_first_resize = server.pty_size_by_pane_id.clone();
    assert_ne!(pty_sizes_after_first_resize, pty_sizes_before);

    // The prefix stayed armed: `<Left>` alone fires the resize again…
    assert_eq!(
        viewer.get_pending_key_sequence().cloned(),
        Some(KeySequence::from(build_key_chord(
            BindingModifierFlags::CTRL,
            's'
        )))
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_named_key_chord(NamedKey::Left),
        current_time,
    );
    assert_ne!(server.pty_size_by_pane_id, pty_sizes_after_first_resize);

    // …and Escape puts the bar back to idle.
    apply_key_press(
        &mut server,
        &mut viewer,
        KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(NamedKey::Esc)),
        current_time,
    );
    assert_eq!(viewer.get_pending_key_sequence().cloned(), None);
}

#[test]
fn one_shot_bindings_clear_the_whole_sequence_after_firing() {
    let (mut server, _fake_pty_backend, _client_id, mut viewer) = build_test_server();
    let current_time = Instant::now();
    // `new-pane` is not continuous: after `<C-p> n` fires, nothing pends.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'n'),
        current_time,
    );
    assert_eq!(server.live_pane_ids.len(), 2);
    assert_eq!(viewer.get_pending_key_sequence().cloned(), None);
}

#[test]
fn locked_mode_passes_non_unlock_keys_verbatim() {
    let (mut server, fake_pty_backend, _client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let current_time = Instant::now();
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'l'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'x'),
        current_time,
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![vec![b'x']]
    );
}

#[test]
fn pane_prefix_updates_snapshot_then_new_pane_fires() {
    let (mut server, _fake_pty_backend, _client_id, mut viewer) = build_test_server();
    let current_time = Instant::now();
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    assert_eq!(
        viewer.get_pending_key_sequence().cloned(),
        Some(KeySequence::from(build_key_chord(
            BindingModifierFlags::CTRL,
            'p'
        )))
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'n'),
        current_time,
    );
    assert_eq!(server.live_pane_ids.len(), 2);
    assert_eq!(viewer.get_pending_key_sequence().cloned(), None);
}

#[test]
fn prefix_pending_never_expires() {
    let (mut server, fake_pty_backend, _client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let current_time = Instant::now();
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    // A prefix-only sequence arms no ambiguity deadline and outlives any
    // wait. Its one wakeup is the hint deadline, one which-key delay out;
    // from it the continuation hints stay up until the user presses another
    // key.
    assert_eq!(
        viewer.compute_next_key_wakeup(current_time),
        Some(Duration::from_millis(300))
    );
    expire_pending_key_sequence(
        &mut server,
        &mut viewer,
        current_time + Duration::from_secs(3600),
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(
        viewer.get_pending_key_sequence().cloned(),
        Some(KeySequence::from(build_key_chord(
            BindingModifierFlags::CTRL,
            'p'
        )))
    );
    assert!(!viewer.is_continuation_hint_hidden());
    assert_eq!(
        viewer.compute_next_key_wakeup(current_time + Duration::from_secs(3600)),
        None
    );
}

#[test]
fn escape_cancels_a_pending_sequence_silently() {
    let (mut server, fake_pty_backend, _client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let current_time = Instant::now();
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(NamedKey::Esc)),
        current_time,
    );
    // Neither the buffered prefix nor the Escape reaches the pane, and the
    // pending sequence is gone: the bar returns to its idle hints.
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(viewer.get_pending_key_sequence().cloned(), None);
}

#[test]
fn an_unmatched_continuation_is_discarded_and_the_sequence_stands() {
    let (mut server, fake_pty_backend, _client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let current_time = Instant::now();
    // `<C-p>` opens the pane prefix. `z` binds nothing under it: it goes
    // nowhere, and the prefix is still open. The shell sees neither `Ctrl-P`
    // nor the `z`.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'z'),
        current_time,
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(
        viewer.get_pending_key_sequence().cloned(),
        Some(KeySequence::from(build_key_chord(
            BindingModifierFlags::CTRL,
            'p'
        )))
    );

    // The sequence is live, not merely remembered: `n` still completes it.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'n'),
        current_time,
    );
    assert_eq!(server.live_pane_ids.len(), 2);
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn directional_focus_binding_moves_focus_across_a_split() {
    let (mut server, _fake_pty_backend, client_id, mut viewer) = build_test_server();
    let current_time = Instant::now();
    // Split: the new right pane takes focus.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'n'),
        current_time,
    );
    let focused_pane_id_after_split = get_focused_pane_id(&server, client_id);

    // `<C-p> <Left>` focuses the left neighbor.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_named_key_chord(NamedKey::Left),
        current_time,
    );
    let focused_left_pane_id = get_focused_pane_id(&server, client_id);
    assert_ne!(focused_left_pane_id, focused_pane_id_after_split);

    // Focus is continuous: the prefix stays armed, and `<Right>` alone returns
    // to the right pane.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_named_key_chord(NamedKey::Right),
        current_time,
    );
    assert_eq!(
        get_focused_pane_id(&server, client_id),
        focused_pane_id_after_split
    );
}

#[test]
fn directional_new_pane_binding_splits_on_that_side() {
    let (mut server, _fake_pty_backend, client_id, mut viewer) = build_test_server();
    let original_pane_id = get_only_pane_id(&server);
    let current_time = Instant::now();

    // `<C-p> h` opens a new pane on the left of the focused one, and the new
    // pane takes focus.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'h'),
        current_time,
    );
    assert_eq!(server.live_pane_ids.len(), 2);
    let new_pane_id = get_focused_pane_id(&server, client_id);
    assert_ne!(new_pane_id, original_pane_id);

    // The original pane is the new pane's right neighbor, where a left split
    // puts it.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_named_key_chord(NamedKey::Right),
        current_time,
    );
    assert_eq!(get_focused_pane_id(&server, client_id), original_pane_id);
}

#[test]
fn the_viewers_configured_split_direction_reaches_the_new_pane() {
    let (mut server, _fake_pty_backend, client_id, mut viewer) = build_test_server();
    let original_pane_id = get_only_pane_id(&server);
    let current_time = Instant::now();

    // The viewer folds `layout.new-pane-direction "down"` out of its own
    // `koshi.kdl`. The fired binding carries that direction to the split.
    // Nothing else in the process holds a split direction.
    viewer.apply_config_reading(koshi_config::layer::ViewerConfigReading {
        app_config_reading: koshi_config::layer::ConfigFileReading::Parsed(PartialKoshiConfig {
            layout: Some(PartialLayoutDefaults {
                new_pane_direction: Some(Direction::Down),
            }),
            ..PartialKoshiConfig::default()
        }),
        ..koshi_config::layer::ViewerConfigReading::default()
    });
    assert_eq!(
        viewer.get_client_config().layout.new_pane_direction,
        Direction::Down
    );

    let tab_id = get_active_tab_id(&server, client_id);
    let original_layout_tree = server
        .get_session_for_client(client_id)
        .expect("session")
        .tabs[&tab_id]
        .get_layout_tree()
        .clone();

    // `<C-p> n` is the direction-less new-pane binding.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'n'),
        current_time,
    );

    let new_pane_id = get_focused_pane_id(&server, client_id);
    assert_ne!(new_pane_id, original_pane_id);
    let expected_layout_tree = split_leaf(
        &original_layout_tree,
        original_pane_id,
        new_pane_id,
        Direction::Down,
    )
    .expect("split on the source leaf");
    assert_eq!(
        server
            .get_session_for_client(client_id)
            .expect("session")
            .tabs[&tab_id]
            .get_layout_tree(),
        &expected_layout_tree
    );
}

#[test]
fn a_user_bound_stacked_new_pane_key_builds_a_stack() {
    let (mut server, _fake_pty_backend, client_id, mut viewer) = build_test_server();
    let original_pane_id = get_only_pane_id(&server);
    let current_time = Instant::now();

    // `new-pane-stacked` ships with no default key. The test binds `<A-s>`.
    configure_normal_keybinding(
        &mut viewer,
        KeySequence::from(build_key_chord(BindingModifierFlags::ALT, 's')),
        ActionReference::from_core_action_name("new-pane-stacked").expect("valid name"),
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::ALT, 's'),
        current_time,
    );

    // The leaf becomes a two-member stack with the source as its active
    // member. The new pane takes the client's focus, so the client's view
    // opens it and draws the source as a header.
    assert_eq!(server.live_pane_ids.len(), 2);
    let new_pane_id = get_focused_pane_id(&server, client_id);
    assert_ne!(new_pane_id, original_pane_id);
    let session = server.get_session_for_client(client_id).expect("session");
    let client = session.clients.get_client_by_id(client_id).expect("client");
    let tab_id = client.get_active_tab_id();
    let layout_tree = session.tabs[&tab_id].get_layout_tree();
    assert_eq!(
        layout_tree,
        &LayoutNode::Split(SplitNode::from_stacked_pane_ids(
            vec![original_pane_id, new_pane_id],
            0
        ))
    );
    assert!(layout_tree.is_pane_collapsed(original_pane_id, client.list_focus_history(tab_id)));
}

#[test]
fn fullscreen_binding_toggles_the_layout_mode() {
    let (mut server, _fake_pty_backend, client_id, mut viewer) = build_test_server();
    let current_time = Instant::now();
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'n'),
        current_time,
    );

    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::ALT, 'f'),
        current_time,
    );
    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    assert_eq!(
        render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .layout_mode,
        koshi_layout::mode::LayoutMode::Fullscreen {
            focused_pane_id: get_focused_pane_id(&server, client_id)
        }
    );

    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::ALT, 'f'),
        current_time,
    );
    let render_snapshot = server.build_snapshot(client_id).expect("snapshot");
    assert_eq!(
        render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .layout_mode,
        koshi_layout::mode::LayoutMode::Tiled
    );
}

fn get_focused_pane_id(server: &Server, client_id: ClientId) -> koshi_core::ids::PaneId {
    let session = server.get_session_for_client(client_id).expect("session");
    let client_state = session.clients.get_client_by_id(client_id).expect("client");
    client_state
        .get_focused_pane_id(client_state.get_active_tab_id())
        .expect("a focused pane")
}

/// The tab the client is looking at.
fn get_active_tab_id(server: &Server, client_id: ClientId) -> koshi_core::ids::TabId {
    server
        .get_session_for_client(client_id)
        .expect("session")
        .clients
        .get_client_by_id(client_id)
        .expect("client")
        .get_active_tab_id()
}

#[test]
fn resize_prefix_moves_a_live_split_border() {
    let (mut server, _fake_pty_backend, _client_id, mut viewer) = build_test_server();
    let current_time = Instant::now();
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'n'),
        current_time,
    );
    let pty_sizes_before = server.pty_size_by_pane_id.clone();
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 's'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_named_key_chord(NamedKey::Left),
        current_time,
    );
    assert_ne!(server.pty_size_by_pane_id, pty_sizes_before);
}

#[test]
fn continuous_focus_rearm_walks_panes_with_repeated_arrows() {
    let (mut server, _fake_pty_backend, client_id, mut viewer) = build_test_server();
    let current_time = Instant::now();
    // Two splits: three panes across, focus on the right-most.
    for _ in 0..2 {
        apply_key_press(
            &mut server,
            &mut viewer,
            build_key_chord(BindingModifierFlags::CTRL, 'p'),
            current_time,
        );
        apply_key_press(
            &mut server,
            &mut viewer,
            build_key_chord(BindingModifierFlags::NONE, 'n'),
            current_time,
        );
    }
    let rightmost_pane_id = get_focused_pane_id(&server, client_id);

    // `<C-p> ←` moves one pane left and re-arms the prefix…
    let left_key_chord =
        KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(NamedKey::Left));
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(&mut server, &mut viewer, left_key_chord, current_time);
    let middle_pane_id = get_focused_pane_id(&server, client_id);
    assert_ne!(middle_pane_id, rightmost_pane_id);
    assert_eq!(
        viewer.get_pending_key_sequence().cloned(),
        Some(KeySequence::from(build_key_chord(
            BindingModifierFlags::CTRL,
            'p'
        )))
    );

    // …and a bare ← walks one further pane left.
    apply_key_press(&mut server, &mut viewer, left_key_chord, current_time);
    let leftmost_pane_id = get_focused_pane_id(&server, client_id);
    assert_ne!(leftmost_pane_id, middle_pane_id);
    assert_ne!(leftmost_pane_id, rightmost_pane_id);
}

#[test]
fn abandoned_rearmed_prefix_writes_nothing_to_the_pane() {
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let current_time = Instant::now();
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'n'),
        current_time,
    );
    let focused_pane_id = get_focused_pane_id(&server, client_id);

    // Resize once, leave the re-armed prefix hanging, then cancel with Esc.
    // The re-armed prefix carries no fallback bytes, and the shell sees none.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 's'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_named_key_chord(NamedKey::Left),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(NamedKey::Esc)),
        current_time,
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(focused_pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(viewer.get_pending_key_sequence().cloned(), None);
}

#[test]
fn an_unmatched_key_under_a_rearmed_prefix_is_discarded_and_it_stays_armed() {
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let current_time = Instant::now();
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'n'),
        current_time,
    );
    let focused_pane_id = get_focused_pane_id(&server, client_id);

    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 's'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_named_key_chord(NamedKey::Left),
        current_time,
    );
    let pty_sizes_after_one_resize = server.pty_size_by_pane_id.clone();

    // A re-armed prefix holds keys like any other open sequence. `z` resizes
    // nothing: it is discarded, not passed to the shell, and `<C-s>` stays
    // armed.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'z'),
        current_time,
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(focused_pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(server.pty_size_by_pane_id, pty_sizes_after_one_resize);
    assert_eq!(
        viewer.get_pending_key_sequence().cloned(),
        Some(KeySequence::from(build_key_chord(
            BindingModifierFlags::CTRL,
            's'
        )))
    );

    // Still armed: the next `<Left>` resizes again without re-pressing `<C-s>`.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_named_key_chord(NamedKey::Left),
        current_time,
    );
    assert_ne!(server.pty_size_by_pane_id, pty_sizes_after_one_resize);

    // Escape is the way out, and it types nothing at the pane.
    apply_key_press(
        &mut server,
        &mut viewer,
        KeyChord::from_parts(BindingModifierFlags::NONE, Key::Named(NamedKey::Esc)),
        current_time,
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(focused_pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(viewer.get_pending_key_sequence().cloned(), None);
}

#[test]
fn resize_binding_at_the_tab_edge_moves_the_opposite_border() {
    let (mut server, _fake_pty_backend, client_id, mut viewer) = build_test_server();
    let current_time = Instant::now();
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'n'),
        current_time,
    );
    let focused_pane_id = get_focused_pane_id(&server, client_id);
    let original_pty_size = server.pty_size_by_pane_id[&focused_pane_id];

    // The focused pane touches the tab's right edge. `<C-s> <Right>` has no
    // right border to grow through: the left border moves right and the pane
    // shrinks by one column.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 's'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_named_key_chord(NamedKey::Right),
        current_time,
    );
    let resized_pty_size = server.pty_size_by_pane_id[&focused_pane_id];
    assert_eq!(
        resized_pty_size.column_count,
        original_pty_size.column_count - 1
    );
    assert_eq!(resized_pty_size.row_count, original_pty_size.row_count);
}

/// Bind one `normal`-mode sequence to `action_reference` in the viewer's own keymap.
fn configure_normal_keybinding(
    viewer: &mut ViewerClient,
    key_sequence: KeySequence,
    action_reference: ActionReference,
) {
    configure_normal_keybindings(viewer, vec![(key_sequence, action_reference)]);
}

/// Bind one `locked`-mode sequence to `action_reference` beside the shipped
/// locked bindings, the unlock chord among them.
fn configure_locked_keybinding(
    viewer: &mut ViewerClient,
    key_sequence: KeySequence,
    action_reference: ActionReference,
) {
    let mut bound_action_by_key_sequence = KeybindingsConfig::default()
        .mode_bindings_by_name
        .remove(&ModeName::from_text("locked"))
        .expect("the shipped config binds locked mode")
        .bound_action_by_key_sequence;
    bound_action_by_key_sequence.insert(key_sequence, BoundAction { action_reference });
    let mut mode_bindings_by_name = BTreeMap::new();
    mode_bindings_by_name.insert(
        ModeName::from_text("locked"),
        ModeBindings {
            bound_action_by_key_sequence,
            removed_key_sequences: BTreeSet::new(),
        },
    );
    let keymap_report = viewer.apply_config_reading(koshi_config::layer::ViewerConfigReading {
        keybindings_config_reading: koshi_config::layer::ConfigFileReading::Parsed(
            PartialKeybindingsConfig {
                mode_bindings_by_name: Some(mode_bindings_by_name),
                ..PartialKeybindingsConfig::default()
            },
        ),
        ..koshi_config::layer::ViewerConfigReading::default()
    });
    assert_eq!(
        keymap_report
            .expect("a keybinding file was given")
            .get_verdict(),
        KeymapVerdict::Apply,
        "test setup: the candidate binding must apply cleanly"
    );
}

/// How long the viewer waits for the next chord of an ambiguous sequence.
fn get_chord_timeout(viewer: &ViewerClient) -> Duration {
    Duration::from_millis(u64::from(
        viewer.get_client_config().keybindings.chord_timeout_ms,
    ))
}

/// How many tabs the server's one session holds.
fn count_session_tabs(server: &Server) -> usize {
    server
        .list_sessions()
        .values()
        .next()
        .expect("one session")
        .tabs
        .len()
}

/// Binds `<C-y>` to `new-tab` and `<C-y> x` to `unlock` in normal mode.
/// `<C-y>` alone is then both a complete binding and a prefix, and pressing it
/// opens a sequence with an ambiguity deadline.
fn configure_ambiguous_ctrl_y_keybindings(viewer: &mut ViewerClient) {
    configure_normal_keybindings(
        viewer,
        vec![
            (
                KeySequence::from(build_key_chord(BindingModifierFlags::CTRL, 'y')),
                ActionReference::from_core_action_name("new-tab").expect("valid core action name"),
            ),
            (
                KeySequence::from_first_and_rest(
                    build_key_chord(BindingModifierFlags::CTRL, 'y'),
                    vec![build_key_chord(BindingModifierFlags::NONE, 'x')],
                ),
                ActionReference::from_core_action_name("unlock").expect("valid core action name"),
            ),
        ],
    );
}

/// The client's current lock mode.
fn get_client_lock_mode(server: &Server, client_id: ClientId) -> LockMode {
    server
        .get_session_for_client(client_id)
        .expect("session")
        .clients
        .get_client_by_id(client_id)
        .expect("client")
        .get_lock_mode()
}

/// Bind every `(key_sequence, action_reference)` pair in `bindings` under
/// `normal` mode in one `keybinding.kdl` the viewer reads. Each call replaces
/// the whole keybinding layer that an earlier call set.
fn configure_normal_keybindings(
    viewer: &mut ViewerClient,
    bindings: Vec<(KeySequence, ActionReference)>,
) {
    let mut bound_action_by_key_sequence = BTreeMap::new();
    for (key_sequence, action_reference) in bindings {
        bound_action_by_key_sequence.insert(key_sequence, BoundAction { action_reference });
    }
    let mut mode_bindings_by_name = BTreeMap::new();
    mode_bindings_by_name.insert(
        ModeName::from_text("normal"),
        ModeBindings {
            bound_action_by_key_sequence,
            removed_key_sequences: BTreeSet::new(),
        },
    );
    let keymap_report = viewer.apply_config_reading(koshi_config::layer::ViewerConfigReading {
        keybindings_config_reading: koshi_config::layer::ConfigFileReading::Parsed(
            PartialKeybindingsConfig {
                mode_bindings_by_name: Some(mode_bindings_by_name),
                ..PartialKeybindingsConfig::default()
            },
        ),
        ..koshi_config::layer::ViewerConfigReading::default()
    });
    assert_eq!(
        keymap_report
            .expect("a keybinding file was given")
            .get_verdict(),
        KeymapVerdict::Apply,
        "test setup: the candidate binding must apply cleanly"
    );
}

#[test]
fn a_key_from_an_unknown_client_writes_nothing() {
    let (mut server, fake_pty_backend, _client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);

    // A press arriving for a client the session does not know resolves to no
    // pane and writes nothing.
    server.handle_key_inputs(
        ClientId::new(),
        &[build_key_input_for_chord(build_key_chord(
            BindingModifierFlags::NONE,
            'x',
        ))],
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn a_key_writes_nothing_when_the_client_has_no_focused_pane() {
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let tab_id = server
        .get_session_for_client(client_id)
        .expect("session")
        .clients
        .get_client_by_id(client_id)
        .expect("client")
        .get_active_tab_id();
    server
        .get_session_for_client_mut(client_id)
        .expect("session")
        .clients
        .get_client_mut_by_id(client_id)
        .expect("client")
        .clear_focus_history(tab_id);

    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'x'),
        Instant::now(),
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

/// A tab whose only viewer reports [`PaneArea::Starving`] has no effective
/// size: it solves to no drawn pane and takes no keystroke.
#[test]
fn a_key_from_a_starving_sole_viewer_writes_nothing() {
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let _ = server.handle_client_resize(
        client_id,
        Size {
            column_count: 80,
            row_count: 24,
        },
        Some(PaneArea::Starving),
        false,
        None,
    );

    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'x'),
        Instant::now(),
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

/// A pane the tab has no room to draw takes no keystroke. The terminal shrinks
/// below the pane's minimum, the pane is suppressed, and `l` reaches no shell.
#[test]
fn a_key_writes_nothing_when_the_focused_pane_is_suppressed() {
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);

    // Shrink the terminal until the sole pane no longer fits: a pane needs
    // MIN_PANE_SIZE plus its one-cell border, and 3x3 leaves less than that.
    server.handle_client_resize(
        client_id,
        Size {
            column_count: 3,
            row_count: 3,
        },
        None,
        false,
        None,
    );
    assert!(
        server
            .build_snapshot(client_id)
            .expect("snapshot")
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .is_every_pane_suppressed,
        "test setup: the sole pane must be suppressed at this size"
    );

    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'l'),
        Instant::now(),
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

/// A key still reaches the pane once the terminal grows back: suppression
/// blocks the write while it lasts, and leaves nothing latched behind it.
#[test]
fn a_key_reaches_the_pane_again_once_it_is_no_longer_suppressed() {
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);

    server.handle_client_resize(
        client_id,
        Size {
            column_count: 3,
            row_count: 3,
        },
        None,
        false,
        None,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'l'),
        Instant::now(),
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );

    server.handle_client_resize(
        client_id,
        Size {
            column_count: 80,
            row_count: 24,
        },
        None,
        false,
        None,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'l'),
        Instant::now(),
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![vec![b'l']]
    );
}

/// A new floating pane takes its client's keys. While that client's own
/// terminal has no room to draw a floating pane, its key reaches no pane, also
/// while another attached terminal has room.
#[test]
fn a_key_reaches_the_focused_floating_pane_only_while_its_client_has_room_to_draw_it() {
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let tiled_pane_id = get_only_pane_id(&server);
    let htop_pane_id = create_floating_pane(
        &mut server,
        CommandSource::from_key_binding(client_id),
        build_floating_new_pane_args(None, None, false),
    );

    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'l'),
        Instant::now(),
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(htop_pane_id)
            .expect("writes"),
        vec![vec![b'l']]
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(tiled_pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );

    // A second 80x24 terminal keeps an 80x22 floating viewport for the
    // session. The first client's 3x3 terminal gives a 3x1 pane area, below
    // the 4x4 floating minimum.
    attach_second_client(&mut server, client_id, Some(tiled_pane_id));
    server.handle_client_resize(
        client_id,
        Size {
            column_count: 3,
            row_count: 3,
        },
        None,
        false,
        None,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'l'),
        Instant::now(),
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(htop_pane_id)
            .expect("writes"),
        vec![vec![b'l']]
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(tiled_pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

/// Split `source_pane_id` toward `direction` as a keybinding of `client_id`
/// does, and return the pane the split creates.
fn split_pane_for_client(
    server: &mut Server,
    client_id: ClientId,
    source_pane_id: PaneId,
    direction: Direction,
) -> PaneId {
    let previous_pane_ids: Vec<PaneId> = server.live_pane_ids.iter().copied().collect();
    let command_result = server.dispatch(CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_key_binding(client_id),
        Command::NewPane(NewPaneArgs {
            placement: NewPanePlacement::Split {
                source_pane_id: Some(source_pane_id),
                tab_reference: None,
                direction,
            },
            working_directory: None,
            spawn_spec: None,
            client_id: Some(client_id),
        }),
    ));
    let created_pane_ids: Vec<PaneId> = server
        .live_pane_ids
        .iter()
        .copied()
        .filter(|pane_id| !previous_pane_ids.contains(pane_id))
        .collect();
    assert_eq!(
        created_pane_ids.len(),
        1,
        "test setup: the split created one pane: {command_result:?}"
    );
    created_pane_ids[0]
}

/// Two columns of two panes each need six rows, so a `120x5` pane area
/// suppresses every tiled pane and the frame shows the terminal-too-small
/// overlay, while that pane area still has a floating viewport. The floating
/// pane that had the focus is minimized, the client's input reaches no pane,
/// and `l` reaches no PTY.
#[test]
fn a_key_reaches_no_pane_while_every_tiled_pane_is_suppressed_after_a_floating_pane_had_the_focus()
{
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let top_left_pane_id = get_only_pane_id(&server);
    let top_right_pane_id =
        split_pane_for_client(&mut server, client_id, top_left_pane_id, Direction::Right);
    split_pane_for_client(&mut server, client_id, top_right_pane_id, Direction::Down);
    split_pane_for_client(&mut server, client_id, top_left_pane_id, Direction::Down);
    let htop_pane_id = create_floating_pane(
        &mut server,
        CommandSource::from_key_binding(client_id),
        build_floating_new_pane_args(None, None, false),
    );
    assert_eq!(
        server.find_typed_pane(client_id),
        Some(htop_pane_id),
        "test setup: the floating pane takes the keys"
    );

    server.handle_client_resize(
        client_id,
        Size {
            column_count: 120,
            row_count: 7,
        },
        None,
        false,
        None,
    );

    assert!(
        server
            .build_snapshot(client_id)
            .expect("snapshot")
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .is_every_pane_suppressed,
        "test setup: every tiled pane is suppressed at a 120x5 pane area"
    );
    let attached_client = server
        .get_session_for_client(client_id)
        .expect("session")
        .clients
        .get_client_by_id(client_id)
        .expect("client");
    assert_eq!(
        attached_client.get_floating_viewport(),
        Some(Size {
            column_count: 120,
            row_count: 5,
        })
    );
    assert_eq!(attached_client.get_focused_floating_pane_id(), None);
    assert_eq!(server.find_typed_pane(client_id), None);

    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'l'),
        Instant::now(),
    );

    let live_pane_ids: Vec<PaneId> = server.live_pane_ids.iter().copied().collect();
    assert_eq!(live_pane_ids.len(), 5);
    for pane_id in live_pane_ids {
        assert_eq!(
            fake_pty_backend
                .list_pane_write_bytes(pane_id)
                .expect("writes"),
            Vec::<Vec<u8>>::new()
        );
    }
}

/// Zoom is per-client: one client zooming a pane does not silence another
/// client's keys. Client A zooms its pane. Client B, tiled on the same tab,
/// keeps typing into the pane B can still see. The key guard asks whether the
/// layout draws the pane for the typing client.
#[test]
fn one_client_zooming_does_not_stop_another_client_keys() {
    let (mut server, fake_pty_backend, first_client_id, mut viewer) = build_test_server();
    let current_time = Instant::now();
    let original_pane_id = get_only_pane_id(&server);

    // Split so the tab has two panes; client A's focus lands on the new one.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'n'),
        current_time,
    );
    let focused_pane_id = get_focused_pane_id(&server, first_client_id);
    assert_ne!(focused_pane_id, original_pane_id);

    // Client B joins the tab, focused on the first pane.
    let second_client_id =
        attach_second_client(&mut server, first_client_id, Some(original_pane_id));
    let mut second_viewer = build_viewer(second_client_id);

    // Client A zooms its own pane and hides `original_pane_id` from A's view only.
    dispatch_test_command(
        &mut server,
        first_client_id,
        Command::TogglePaneFullscreen(TogglePaneFullscreenArgs::default()),
        &["LayoutChanged"],
    );

    // B types. B is tiled and sees `original_pane_id`, and its key lands there.
    apply_key_press(
        &mut server,
        &mut second_viewer,
        build_key_chord(BindingModifierFlags::NONE, 'y'),
        current_time,
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(original_pane_id)
            .expect("writes"),
        vec![vec![b'y']]
    );

    // A types. A sees its zoomed pane, and its key lands there.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'z'),
        current_time,
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(focused_pane_id)
            .expect("writes"),
        vec![vec![b'z']]
    );
}

/// Two clients view one tab holding a stack. Only the stack's active member is
/// drawn; the others collapse to a one-line header. Focus is per-client, and
/// the active member belongs to the tab. Client B activating its member
/// collapses the pane client A still has focused, and client A's keys stop
/// reaching it. The collapsed pane is not suppressed: it draws no content.
#[test]
fn each_client_types_into_the_stack_member_its_own_view_opens() {
    let (mut server, fake_pty_backend, first_client_id, mut viewer) = build_test_server();
    let current_time = Instant::now();
    let original_pane_id = get_only_pane_id(&server);

    // Stack a second pane onto the original pane. The new member takes client
    // A's focus, and client A's view opens it.
    dispatch_test_command(
        &mut server,
        first_client_id,
        Command::NewPane(NewPaneArgs {
            placement: NewPanePlacement::Stacked {
                source_pane_id: Some(original_pane_id),
                tab_reference: None,
            },
            working_directory: None,
            spawn_spec: None,
            client_id: Some(first_client_id),
        }),
        &["PaneCreated", "LayoutChanged", "PaneFocused", "PtyResized"],
    );
    let stacked_pane_id = get_focused_pane_id(&server, first_client_id);
    assert_ne!(
        stacked_pane_id, original_pane_id,
        "test setup: the stacked pane took focus"
    );

    // Client B joins the same tab.
    let second_client_id =
        attach_second_client(&mut server, first_client_id, Some(stacked_pane_id));

    // Client B focuses the other member, and client B's view opens it.
    // Client A's view still opens the stacked pane client A focuses.
    dispatch_test_command(
        &mut server,
        second_client_id,
        Command::FocusPane(FocusPaneArgs {
            focus_target: FocusTarget::Pane(original_pane_id),
            client_id: Some(second_client_id),
        }),
        &["LayoutChanged", "PtyResized", "PaneFocused"],
    );
    assert_eq!(
        get_focused_pane_id(&server, first_client_id),
        stacked_pane_id,
        "test setup: the first client's focus did not move"
    );

    // Each client types into the member its own view opens.
    let mut second_viewer = build_viewer(second_client_id);
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'z'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut second_viewer,
        build_key_chord(BindingModifierFlags::NONE, 'y'),
        current_time,
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(stacked_pane_id)
            .expect("writes"),
        vec![vec![b'z']]
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(original_pane_id)
            .expect("writes"),
        vec![vec![b'y']]
    );
}

/// The client focuses the only tiled pane and types in a floating pane. Docking
/// the floating pane onto the tiled pane's stack collapses the tiled pane to a
/// header, and the docked pane takes its place and the client's keys.
#[test]
fn a_key_reaches_a_floating_pane_docked_onto_the_stack_of_the_focused_pane() {
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let tiled_pane_id = get_only_pane_id(&server);
    let htop_pane_id = create_floating_pane(
        &mut server,
        CommandSource::from_key_binding(client_id),
        build_floating_new_pane_args(None, None, false),
    );

    dispatch_test_command(
        &mut server,
        client_id,
        Command::PlacePane(PlacePaneArgs {
            source_pane_id: Some(htop_pane_id),
            placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Stack {
                target_pane_id: tiled_pane_id,
            }),
        }),
        &[
            "PanePlacementCommitted",
            "LayoutChanged",
            "PaneFocused",
            "PtyResized",
        ],
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'z'),
        Instant::now(),
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(htop_pane_id)
            .expect("writes"),
        vec![vec![b'z']]
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(tiled_pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

/// The client focuses `A` in `A | B`. Stacking `B` onto `A` collapses `A` to a
/// header, and `B` takes its place and the client's keys.
#[test]
fn a_key_reaches_the_pane_stacked_onto_the_focused_pane_of_its_own_tab() {
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let focused_pane_id = get_only_pane_id(&server);
    let CommandResult::Ok { .. } = server.dispatch(CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_key_binding(client_id),
        Command::NewPane(NewPaneArgs {
            placement: NewPanePlacement::Split {
                source_pane_id: Some(focused_pane_id),
                tab_reference: None,
                direction: Direction::Right,
            },
            working_directory: None,
            spawn_spec: None,
            client_id: None,
        }),
    )) else {
        panic!("test setup: the split applies");
    };
    let stacked_pane_id = get_focused_pane_id(&server, client_id);
    let CommandResult::Ok { .. } = server.dispatch(CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_key_binding(client_id),
        Command::FocusPane(FocusPaneArgs {
            focus_target: FocusTarget::Pane(focused_pane_id),
            client_id: None,
        }),
    )) else {
        panic!("test setup: the focus applies");
    };

    dispatch_test_command(
        &mut server,
        client_id,
        Command::PlacePane(PlacePaneArgs {
            source_pane_id: Some(stacked_pane_id),
            placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Stack {
                target_pane_id: focused_pane_id,
            }),
        }),
        &[
            "PanePlacementCommitted",
            "LayoutChanged",
            "PaneFocused",
            "PtyResized",
        ],
    );
    assert_eq!(get_focused_pane_id(&server, client_id), stacked_pane_id);
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'z'),
        Instant::now(),
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(stacked_pane_id)
            .expect("writes"),
        vec![vec![b'z']]
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(focused_pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

/// Stack `[A, B, C]` with `A` active in the tab's tree and the client's focus
/// history `C, A, B`: the client's view opens `C`. The terminal shrinks to
/// `3x3`, a command-line close removes `C`, and the terminal grows back to
/// `80x24`. The client's view opens `A`, its newest history entry left in the
/// stack. The client lands on `A`, and `l` reaches `A`.
#[test]
fn a_key_reaches_the_stack_member_the_clients_history_opens_after_a_close_in_a_too_small_terminal()
{
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let first_pane_id = get_only_pane_id(&server);
    let stack_new_pane = Command::NewPane(NewPaneArgs {
        placement: NewPanePlacement::Stacked {
            source_pane_id: None,
            tab_reference: None,
        },
        working_directory: None,
        spawn_spec: None,
        client_id: Some(client_id),
    });

    // Each new member takes the client's focus, and the client's view opens
    // it.
    dispatch_test_command(
        &mut server,
        client_id,
        stack_new_pane.clone(),
        &["PaneCreated", "LayoutChanged", "PaneFocused", "PtyResized"],
    );
    let second_pane_id = get_focused_pane_id(&server, client_id);
    dispatch_test_command(
        &mut server,
        client_id,
        stack_new_pane,
        &["PaneCreated", "LayoutChanged", "PaneFocused", "PtyResized"],
    );
    let closed_pane_id = get_focused_pane_id(&server, client_id);
    // Focus `A`, then `C`: the history reads `C, A, B`, and the client's view
    // opens `C`.
    dispatch_test_command(
        &mut server,
        client_id,
        Command::FocusPane(FocusPaneArgs {
            focus_target: FocusTarget::Pane(first_pane_id),
            client_id: Some(client_id),
        }),
        &["LayoutChanged", "PtyResized", "PaneFocused"],
    );
    dispatch_test_command(
        &mut server,
        client_id,
        Command::FocusPane(FocusPaneArgs {
            focus_target: FocusTarget::Pane(closed_pane_id),
            client_id: Some(client_id),
        }),
        &["LayoutChanged", "PaneFocused"],
    );
    let tab_id = get_active_tab_id(&server, client_id);
    let session = server.get_session_for_client(client_id).expect("session");
    let session_id = session.session_id;
    assert_eq!(
        session.tabs[&tab_id].get_layout_tree(),
        &LayoutNode::Split(SplitNode::from_stacked_pane_ids(
            vec![first_pane_id, second_pane_id, closed_pane_id],
            0,
        )),
        "test setup: `A` is the tree's active member"
    );
    assert_eq!(
        session.tabs[&tab_id].list_focus_mru(),
        [closed_pane_id, first_pane_id, second_pane_id],
        "test setup: the focus history reads `C, A, B`"
    );

    server.handle_client_resize(
        client_id,
        Size {
            column_count: 3,
            row_count: 3,
        },
        None,
        false,
        None,
    );
    let close_command_envelope = CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_external_cli(Some(session_id), None),
        Command::ClosePane(ClosePaneArgs {
            pane_id: Some(closed_pane_id),
            should_force_close: false,
            should_kill_process_tree: false,
        }),
    );
    assert_eq!(
        get_command_outcome(&server.dispatch(close_command_envelope)),
        Ok(vec![
            "PaneClosing",
            "PaneRemoved",
            "LayoutChanged",
            "PaneFocused",
            "TerminalTooSmallEntered",
        ])
    );
    assert_eq!(get_focused_pane_id(&server, client_id), first_pane_id);

    server.handle_client_resize(
        client_id,
        Size {
            column_count: 80,
            row_count: 24,
        },
        None,
        false,
        None,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'l'),
        Instant::now(),
    );

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(first_pane_id)
            .expect("writes"),
        vec![vec![b'l']]
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(second_pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn pending_sequences_stay_independent_across_clients_in_the_same_session() {
    let (mut server, fake_pty_backend, first_client_id, mut viewer) = build_test_server();
    let current_time = Instant::now();
    let original_pane_id = get_only_pane_id(&server);

    // Split: client A's focus moves to the new pane, and no client focuses
    // `original_pane_id`.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'n'),
        current_time,
    );
    let first_client_pane_id = get_focused_pane_id(&server, first_client_id);
    assert_ne!(first_client_pane_id, original_pane_id);

    // Client B joins the same session, focused on the original pane, a
    // different pane than client A's.
    let second_client_id =
        attach_second_client(&mut server, first_client_id, Some(original_pane_id));

    // Each viewer holds its own keymap and its own open sequence.
    let mut second_viewer = build_viewer(second_client_id);

    // Client A opens the pane prefix and leaves it hanging...
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        current_time,
    );
    // ...client B, meanwhile, sends an unrelated unbound key straight through
    // on its own (different) pane.
    apply_key_press(
        &mut server,
        &mut second_viewer,
        build_key_chord(BindingModifierFlags::NONE, 'z'),
        current_time,
    );

    // Only `z` reaches client B's own pane, never client A's buffered `<C-p>`
    // byte. Client A's pane sees nothing at all.
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(original_pane_id)
            .expect("writes"),
        vec![vec![b'z']]
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(first_client_pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(
        viewer.get_pending_key_sequence().cloned(),
        Some(KeySequence::from(build_key_chord(
            BindingModifierFlags::CTRL,
            'p'
        ))),
        "client A's sequence is still open"
    );
    assert_eq!(
        second_viewer.get_pending_key_sequence().cloned(),
        None,
        "client B never opened one of its own"
    );
}

#[test]
fn one_viewer_open_sequence_is_invisible_to_another_viewer() {
    // Each viewer owns the sequence it is typing. A prefix one viewer holds
    // open is never continued by another viewer's next key.
    let (mut server, _fake_pty_backend, first_client_id, mut viewer) = build_test_server();
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'p'),
        Instant::now(),
    );

    // Client B joins the same session with no sequence of its own.
    let only_pane_id = get_only_pane_id(&server);
    let second_client_id = attach_second_client(&mut server, first_client_id, Some(only_pane_id));
    let mut second_viewer = build_viewer(second_client_id);

    assert_eq!(
        viewer.get_pending_key_sequence().cloned(),
        Some(KeySequence::from(build_key_chord(
            BindingModifierFlags::CTRL,
            'p'
        ))),
        "client A is mid-sequence"
    );
    assert_eq!(
        second_viewer.get_pending_key_sequence().cloned(),
        None,
        "client B has nothing open"
    );

    // B's `n` is its own key, not the continuation of `<C-p> n`. It passes
    // through, and A's sequence is still waiting.
    assert_eq!(
        second_viewer.resolve_key(
            build_key_chord(BindingModifierFlags::NONE, 'n'),
            build_input_read_stamp(Instant::now())
        ),
        KeyOutcome::PassThrough(build_key_chord(BindingModifierFlags::NONE, 'n'))
    );
    assert_eq!(
        viewer.get_pending_key_sequence().cloned(),
        Some(KeySequence::from(build_key_chord(
            BindingModifierFlags::CTRL,
            'p'
        ))),
        "A's sequence outlives B's keypress"
    );
}

#[test]
fn a_sequence_grows_to_the_chord_depth_cap_and_no_further() {
    let (mut server, fake_pty_backend, _client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    // A 4-chord binding, exactly the default `maximum_chord_depth`. A sequence
    // only grows while a longer live binding still starts with it, and the
    // merge drops any binding past the cap.
    let long_key_sequence = KeySequence::from_first_and_rest(
        build_key_chord(BindingModifierFlags::CTRL, 'y'),
        vec![
            build_key_chord(BindingModifierFlags::NONE, 'a'),
            build_key_chord(BindingModifierFlags::NONE, 'b'),
            build_key_chord(BindingModifierFlags::NONE, 'c'),
        ],
    );
    configure_normal_keybinding(
        &mut viewer,
        long_key_sequence.clone(),
        ActionReference::from_core_action_name("new-tab").expect("valid core action name"),
    );
    let tab_count_before = count_session_tabs(&server);

    let current_time = Instant::now();
    for key_chord in long_key_sequence.list_chords() {
        apply_key_press(&mut server, &mut viewer, *key_chord, current_time);
    }

    // The full-depth binding fires, the sequence closes, and nothing along the
    // way was typed at the pane.
    assert_eq!(count_session_tabs(&server), tab_count_before + 1);
    assert_eq!(viewer.get_pending_key_sequence().cloned(), None);
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn the_unlock_chord_escapes_a_locked_client_from_inside_an_open_sequence() {
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let current_time = Instant::now();
    // A locked-mode sequence of the user's own: `<C-x> a`. Pressing `<C-x>`
    // opens it, and the client is locked and mid-sequence at once.
    configure_locked_keybinding(
        &mut viewer,
        KeySequence::from_first_and_rest(
            build_key_chord(BindingModifierFlags::CTRL, 'x'),
            vec![build_key_chord(BindingModifierFlags::NONE, 'a')],
        ),
        ActionReference::from_core_action_name("new-tab").expect("valid core action name"),
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'l'),
        current_time,
    );
    assert_eq!(get_client_lock_mode(&server, client_id), LockMode::Locked);
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'x'),
        current_time,
    );
    assert_eq!(
        viewer.get_pending_key_sequence().cloned(),
        Some(KeySequence::from(build_key_chord(
            BindingModifierFlags::CTRL,
            'x'
        )))
    );

    // The unlock chord resolves ahead of the keymap and ahead of the open
    // sequence: the client unlocks, the held `<C-x>` is dropped and not typed
    // at the pane, and no pending sequence survives into normal mode.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'l'),
        current_time,
    );
    assert_eq!(get_client_lock_mode(&server, client_id), LockMode::Normal);
    assert_eq!(viewer.get_pending_key_sequence().cloned(), None);
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn a_locked_binding_holding_the_unlock_chord_never_fires_and_never_captures() {
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let current_time = Instant::now();
    // `<C-x> <C-l>` in locked mode: the unlock resolves at the `<C-l>` wherever
    // it is pressed, and this binding never fires. The config merge drops it as
    // dead, and `<C-x>` does not become a prefix.
    configure_locked_keybinding(
        &mut viewer,
        KeySequence::from_first_and_rest(
            build_key_chord(BindingModifierFlags::CTRL, 'x'),
            vec![KeybindingsConfig::RESERVED_UNLOCK],
        ),
        ActionReference::from_core_action_name("new-tab").expect("valid core action name"),
    );
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'l'),
        current_time,
    );
    assert_eq!(get_client_lock_mode(&server, client_id), LockMode::Locked);
    let tab_count_before = server
        .list_sessions()
        .values()
        .next()
        .expect("session")
        .tabs
        .len();

    // The dead binding wins no key: `<C-x>` opens no sequence and passes to the
    // pane verbatim, the same as every unbound key in locked mode.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'x'),
        current_time,
    );
    assert_eq!(viewer.get_pending_key_sequence().cloned(), None);
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![vec![0x18]]
    );

    // The unlock still unlocks: it is a continuation of nothing.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'l'),
        current_time,
    );
    assert_eq!(get_client_lock_mode(&server, client_id), LockMode::Normal);
    assert_eq!(
        server
            .list_sessions()
            .values()
            .next()
            .expect("session")
            .tabs
            .len(),
        tab_count_before,
        "the dead binding's action never runs"
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![vec![0x18]]
    );
}

#[test]
fn expire_key_sequences_before_the_deadline_leaves_pending_intact() {
    let (mut server, _fake_pty_backend, _client_id, mut viewer) = build_test_server();
    configure_ambiguous_ctrl_y_keybindings(&mut viewer);
    let current_time = Instant::now();
    let tab_count_before = count_session_tabs(&server);

    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'y'),
        current_time,
    );
    let ambiguity_deadline = current_time + get_chord_timeout(&viewer);
    expire_pending_key_sequence(
        &mut server,
        &mut viewer,
        ambiguity_deadline - Duration::from_millis(1),
    );

    assert_eq!(count_session_tabs(&server), tab_count_before);
    assert_eq!(
        viewer.get_pending_key_sequence().cloned(),
        Some(KeySequence::from(build_key_chord(
            BindingModifierFlags::CTRL,
            'y'
        )))
    );
}

#[test]
fn expire_key_sequences_at_the_deadline_fires_the_ambiguous_bindings_exact_match() {
    let (mut server, _fake_pty_backend, _client_id, mut viewer) = build_test_server();
    configure_ambiguous_ctrl_y_keybindings(&mut viewer);
    let current_time = Instant::now();
    let tab_count_before = count_session_tabs(&server);

    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'y'),
        current_time,
    );
    let ambiguity_deadline = current_time + get_chord_timeout(&viewer);
    expire_pending_key_sequence(&mut server, &mut viewer, ambiguity_deadline);

    assert_eq!(count_session_tabs(&server), tab_count_before + 1);
    assert_eq!(viewer.get_pending_key_sequence().cloned(), None);
}

#[test]
fn a_held_exact_binding_survives_a_key_it_cannot_use_and_fires_at_its_deadline() {
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    configure_ambiguous_ctrl_y_keybindings(&mut viewer);
    let current_time = Instant::now();
    let tab_count_before = count_session_tabs(&server);

    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'y'),
        current_time,
    );
    // `z` extends `<C-y>` into nothing. It is discarded, the sequence stays
    // open, and its deadline still stands.
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'z'),
        current_time,
    );
    assert_eq!(
        count_session_tabs(&server),
        tab_count_before,
        "the held binding waits for its ambiguity deadline, not for a mismatch"
    );
    assert_eq!(
        viewer.get_pending_key_sequence().cloned(),
        Some(KeySequence::from(build_key_chord(
            BindingModifierFlags::CTRL,
            'y'
        )))
    );

    // The deadline decides: `<C-y>`'s own binding fires, and the client lands on
    // the new tab. Neither the held chord nor the discarded `z` was ever typed.
    let ambiguity_deadline = current_time + get_chord_timeout(&viewer);
    expire_pending_key_sequence(&mut server, &mut viewer, ambiguity_deadline);
    assert_eq!(count_session_tabs(&server), tab_count_before + 1);
    let new_pane_id = get_focused_pane_id(&server, client_id);
    assert_ne!(new_pane_id, pane_id, "new-tab switched focus to a new pane");
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(new_pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(viewer.get_pending_key_sequence().cloned(), None);
}

#[test]
fn typing_snaps_a_scrolled_up_view_back_to_live_output() {
    let (mut server, pane_id, client_id, mut viewer) = build_server_with_scrolled_client();
    assert_eq!(get_client_scroll_offset(&server, client_id, pane_id), 3);

    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'a'),
        Instant::now(),
    );
    assert_eq!(get_client_scroll_offset(&server, client_id, pane_id), 0);
}

#[test]
fn typing_leaves_a_scrolled_up_view_in_place_when_scroll_on_input_is_off() {
    let (mut server, pane_id, client_id, mut viewer) = build_server_with_scrolled_client();
    server.client_config.scrollback.should_scroll_to_input = false;

    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'a'),
        Instant::now(),
    );
    assert_eq!(get_client_scroll_offset(&server, client_id, pane_id), 3);
}

#[test]
fn typing_on_the_alternate_screen_leaves_the_view_to_the_program() {
    let (mut server, pane_id, client_id, mut viewer) = build_server_with_scrolled_client();
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1049h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    ); // enter the alternate screen

    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::NONE, 'a'),
        Instant::now(),
    );
    assert_eq!(get_client_scroll_offset(&server, client_id, pane_id), 3);
}

#[test]
fn pasting_snaps_a_scrolled_up_view_back_to_live_output() {
    let (mut server, pane_id, client_id, _viewer) = build_server_with_scrolled_client();

    server.handle_host_paste_with_input_sequence(client_id, "ls\n", None);
    assert_eq!(get_client_scroll_offset(&server, client_id, pane_id), 0);
}

#[test]
fn an_empty_host_paste_writes_nothing() {
    let (mut server, fake_pty_backend, client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);

    // Selecting nothing and hitting the OS paste key hands the session an
    // empty string. No empty write reaches the shell.
    server.handle_host_paste_with_input_sequence(client_id, "", None);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn a_host_paste_from_an_unknown_client_writes_nothing() {
    let (mut server, fake_pty_backend, _client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);

    // A paste arriving for a client the session does not know has no lock mode
    // to read and writes nothing.
    server.handle_host_paste_with_input_sequence(ClientId::new(), "ls", None);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn a_host_paste_still_reaches_the_pane_while_the_client_is_locked() {
    let (mut server, fake_pty_backend, client_id, mut viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    apply_key_press(
        &mut server,
        &mut viewer,
        build_key_chord(BindingModifierFlags::CTRL, 'l'),
        Instant::now(),
    );
    assert_eq!(get_client_lock_mode(&server, client_id), LockMode::Locked);

    server.handle_host_paste_with_input_sequence(client_id, "ls", None);

    // Locked mode passes what it does not bind, and it binds no paste.
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"ls".to_vec()]
    );
}

#[test]
fn a_host_paste_writes_nothing_when_the_focused_pane_is_suppressed() {
    let (mut server, fake_pty_backend, client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);

    // 3x3 leaves less than MIN_PANE_SIZE plus the pane's one-cell border. The
    // sole pane draws no content, and a paste reaches no pane.
    server.handle_client_resize(
        client_id,
        Size {
            column_count: 3,
            row_count: 3,
        },
        None,
        false,
        None,
    );
    assert!(
        server
            .build_snapshot(client_id)
            .expect("snapshot")
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .is_every_pane_suppressed,
        "test setup: the sole pane must be suppressed at this size"
    );

    server.handle_host_paste_with_input_sequence(client_id, "ls", None);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn a_bound_action_the_session_does_not_know_dispatches_nothing() {
    let (mut server, fake_pty_backend, client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let tab_count_before = count_session_tabs(&server);

    // A viewer keymap naming an action this session's registry has no entry
    // for: the action resolves to no plan, no command is dispatched, and the
    // chord is not written to the pane either.
    server.handle_bound_action(
        client_id,
        FiredAction {
            action_reference: ActionReference::from_core_action_name("no-such-action")
                .expect("valid core action name"),
            painted_input_pane_moved_by_others_count: 0,
        },
        Direction::Right,
    );

    assert_eq!(count_session_tabs(&server), tab_count_before);
    assert_eq!(server.live_pane_ids.len(), 1);
    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

// ------------------------ the pane's own keyboard flags decide the bytes ----

/// The bytes the fake backend saw written to `pane_id`, joined in order.
fn get_pane_write_bytes(
    fake_pty_backend: &FakePtyBackend,
    pane_id: koshi_core::ids::PaneId,
) -> Vec<u8> {
    fake_pty_backend
        .list_pane_write_bytes(pane_id)
        .expect("writes")
        .concat()
}

/// A Shift+Enter press, as a terminal that speaks the Kitty keyboard protocol
/// reports it.
fn build_shift_enter_press() -> KeyInput {
    KeyInput {
        key: KeyIdentity::Key(Key::Named(NamedKey::Enter)),
        key_event_kind: KeyEventKind::Press,
        shifted_key: None,
        base_layout_key: None,
        associated_text: String::new(),
        modifier_flags: KeyModifierFlags::SHIFT,
        input_sequence: None,
    }
}

#[test]
fn default_sends_legacy_shift_enter_to_pane_without_keyboard_flags() {
    let (mut server, fake_pty_backend, client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);

    server.handle_key_inputs(client_id, &[build_shift_enter_press()]);

    assert_eq!(
        get_pane_write_bytes(&fake_pty_backend, pane_id),
        b"\r".to_vec()
    );
}

#[test]
fn an_unwritten_key_does_not_take_its_input_sequence() {
    let (mut server, fake_pty_backend, client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let (delivery_receiver, _) = server.subscribe(client_id, 60, None);
    server.handle_attach_answer_received(client_id);
    let unwritten_key_release = KeyInput {
        key_event_kind: KeyEventKind::Release,
        input_sequence: Some(NonZeroU64::new(7).expect("nonzero")),
        ..build_shift_enter_press()
    };

    server.handle_key_inputs(
        client_id,
        &[unwritten_key_release, build_shift_enter_press()],
    );

    assert_eq!(
        get_pane_write_bytes(&fake_pty_backend, pane_id),
        b"\r".to_vec()
    );
    server.mark_client_view_changed(client_id);
    server.push_frames(Instant::now());
    let frame = delivery_receiver
        .try_iter()
        .find_map(|delivery| match delivery {
            Delivery::Frame(frame) => Some(frame),
            _ => None,
        })
        .expect("frame");
    let input_sequences = frame
        .pane_snapshots
        .iter()
        .find(|pane| pane.pane_id == pane_id)
        .and_then(|pane| pane.input_sequences);
    assert_eq!(input_sequences, None);
}

#[test]
fn a_pane_that_pushed_flag_eight_reads_shift_enter_as_a_csi_u_report() {
    let (mut server, fake_pty_backend, client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);

    // The program in the pane asks for every key as an escape code.
    server.handle_pty_output(pane_id, b"\x1b[>8u", SystemTime::UNIX_EPOCH, Instant::now());
    server.handle_key_inputs(client_id, &[build_shift_enter_press()]);

    assert_eq!(
        get_pane_write_bytes(&fake_pty_backend, pane_id),
        b"\x1b[13;2u".to_vec()
    );
}

#[test]
fn a_pane_reads_the_flags_of_the_screen_it_is_on_at_the_write() {
    let (mut server, fake_pty_backend, client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);

    // The program pushes flag 8 on the primary screen, then enters the
    // alternate screen, whose own stack is empty.
    server.handle_pty_output(
        pane_id,
        b"\x1b[>8u\x1b[?1049h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    server.handle_key_inputs(client_id, &[build_shift_enter_press()]);
    assert_eq!(
        get_pane_write_bytes(&fake_pty_backend, pane_id),
        b"\r".to_vec()
    );

    // Back on the primary screen its own stack still holds flag 8.
    server.handle_pty_output(
        pane_id,
        b"\x1b[?1049l",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    server.handle_key_inputs(client_id, &[build_shift_enter_press()]);
    assert_eq!(
        get_pane_write_bytes(&fake_pty_backend, pane_id),
        b"\r\x1b[13;2u".to_vec()
    );
}

#[test]
fn always_sends_distinct_shift_enter_to_pane_without_keyboard_flags() {
    let (mut server, fake_pty_backend, client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    server.config.terminal.extended_keys_mode = ExtendedKeysMode::Always;

    server.handle_key_inputs(client_id, &[build_shift_enter_press()]);

    assert_eq!(
        get_pane_write_bytes(&fake_pty_backend, pane_id),
        b"\x1b[13;2u".to_vec()
    );
}

#[test]
fn a_release_reaches_a_pane_only_when_that_pane_asked_for_event_kinds() {
    let (mut server, fake_pty_backend, client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let mut a_key_release_input =
        build_key_input_for_chord(build_key_chord(BindingModifierFlags::NONE, 'a'));
    a_key_release_input.key_event_kind = KeyEventKind::Release;

    server.handle_key_inputs(client_id, std::slice::from_ref(&a_key_release_input));
    assert_eq!(
        get_pane_write_bytes(&fake_pty_backend, pane_id),
        Vec::<u8>::new()
    );

    server.handle_pty_output(
        pane_id,
        b"\x1b[>10u",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    server.handle_key_inputs(client_id, std::slice::from_ref(&a_key_release_input));
    assert_eq!(
        get_pane_write_bytes(&fake_pty_backend, pane_id),
        b"\x1b[97;1:3u".to_vec()
    );
}

// ------------------------------- the keys of one read go in one write ----

/// The unmodified presses that type `typed_text`, one key per character, as
/// the viewer reads them.
fn build_presses_for_text(typed_text: &str) -> Vec<KeyInput> {
    typed_text
        .chars()
        .map(|typed_character| {
            build_key_input_for_chord(build_key_chord(BindingModifierFlags::NONE, typed_character))
        })
        .collect()
}

#[test]
fn the_keys_of_one_read_reach_the_pane_in_one_write() {
    let (mut server, fake_pty_backend, client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let mut key_inputs = build_presses_for_text("echo 1 é-ü-ñ-ç");
    key_inputs.push(build_key_input_for_chord(build_named_key_chord(
        NamedKey::Enter,
    )));

    server.handle_key_inputs(client_id, &key_inputs);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec!["echo 1 é-ü-ñ-ç\r".as_bytes().to_vec()]
    );
}

#[test]
fn a_release_in_one_read_adds_no_bytes_to_the_write_of_its_read() {
    let (mut server, fake_pty_backend, client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let mut a_key_release_input =
        build_key_input_for_chord(build_key_chord(BindingModifierFlags::NONE, 'a'));
    a_key_release_input.key_event_kind = KeyEventKind::Release;
    let key_inputs = [
        build_key_input_for_chord(build_key_chord(BindingModifierFlags::NONE, 'a')),
        a_key_release_input,
        build_key_input_for_chord(build_key_chord(BindingModifierFlags::NONE, 'b')),
    ];

    server.handle_key_inputs(client_id, &key_inputs);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"ab".to_vec()]
    );
}

#[test]
fn the_keys_of_one_read_are_each_encoded_for_the_pane_flags_in_one_write() {
    let (mut server, fake_pty_backend, client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    // The program in the pane asks for every key as an escape code.
    server.handle_pty_output(pane_id, b"\x1b[>8u", SystemTime::UNIX_EPOCH, Instant::now());

    server.handle_key_inputs(client_id, &build_presses_for_text("ab"));

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        vec![b"\x1b[97u\x1b[98u".to_vec()]
    );
}

#[test]
fn a_read_whose_write_the_backend_refuses_writes_none_of_its_keys() {
    let (mut server, fake_pty_backend, client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    server.handle_pty_output(
        pane_id,
        &b"\n".repeat(40),
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    server.scroll_up(client_id, pane_id, 3);
    fake_pty_backend.fail_writes_on(
        pane_id,
        PtyError::InputQueueFull {
            pane_id,
            queued_byte_count: koshi_pty::backend::state::MAX_QUEUED_PANE_INPUT_BYTE_COUNT,
        },
    );

    server.handle_key_inputs(client_id, &build_presses_for_text("abc"));

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
    assert_eq!(
        get_client_scroll_offset(&server, client_id, pane_id),
        3,
        "a refused write leaves the view as it is"
    );
}

#[test]
fn a_keyboard_event_with_no_keys_writes_nothing() {
    let (mut server, fake_pty_backend, client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);

    server.handle_key_inputs(client_id, &[]);

    assert_eq!(
        fake_pty_backend
            .list_pane_write_bytes(pane_id)
            .expect("writes"),
        Vec::<Vec<u8>>::new()
    );
}

#[test]
fn keys_and_paste_set_the_last_typist_and_pane_operator_and_mouse_input_sets_only_the_operator() {
    let (mut server, _fake_pty_backend, alice_client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    let bob_client_id = attach_second_client(&mut server, alice_client_id, Some(pane_id));
    let carol_client_id = attach_second_client(&mut server, alice_client_id, Some(pane_id));

    server.handle_key_inputs(
        alice_client_id,
        &[build_key_input_for_chord(build_key_chord(
            BindingModifierFlags::NONE,
            'x',
        ))],
    );
    assert_eq!(
        server.last_typist_client_id_by_pane_id.get(&pane_id),
        Some(&alice_client_id)
    );
    assert_eq!(
        server
            .last_operator_by_pane_id
            .get(&pane_id)
            .map(|operator| &operator.client_id),
        Some(&alice_client_id)
    );

    server.handle_host_paste_with_input_sequence(bob_client_id, "ls\n", None);
    assert_eq!(
        server.last_typist_client_id_by_pane_id.get(&pane_id),
        Some(&bob_client_id)
    );
    assert_eq!(
        server
            .last_operator_by_pane_id
            .get(&pane_id)
            .map(|operator| &operator.client_id),
        Some(&bob_client_id)
    );

    server.handle_pty_output(
        pane_id,
        b"\x1b[?1000h\x1b[?1006h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    server.forward_mouse_to_pane_with_input_sequence(
        alice_client_id,
        pane_id,
        MouseKind::Press(MouseButton::Left),
        BindingModifierFlags::NONE,
        Point { column: 0, row: 0 },
        None,
    );
    assert_eq!(
        server.last_typist_client_id_by_pane_id.get(&pane_id),
        Some(&bob_client_id)
    );
    assert_eq!(
        server
            .last_operator_by_pane_id
            .get(&pane_id)
            .map(|operator| &operator.client_id),
        Some(&alice_client_id)
    );

    server.handle_pty_output(
        pane_id,
        b"\x1b[?1003h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    server.forward_mouse_to_pane_with_input_sequence(
        bob_client_id,
        pane_id,
        MouseKind::Scroll(ScrollDirection::Up),
        BindingModifierFlags::NONE,
        Point { column: 0, row: 0 },
        None,
    );
    server.forward_mouse_to_pane_with_input_sequence(
        bob_client_id,
        pane_id,
        MouseKind::Motion,
        BindingModifierFlags::NONE,
        Point { column: 0, row: 0 },
        None,
    );
    assert_eq!(
        server.last_typist_client_id_by_pane_id.get(&pane_id),
        Some(&bob_client_id)
    );
    assert_eq!(
        server
            .last_operator_by_pane_id
            .get(&pane_id)
            .map(|operator| &operator.client_id),
        Some(&alice_client_id),
        "a wheel tick or pointer motion leaves the operator unchanged"
    );

    server.handle_pty_output(
        pane_id,
        b"\x1b[?1049h\x1b[?1007h",
        SystemTime::UNIX_EPOCH,
        Instant::now(),
    );
    server.write_alternate_scroll_arrows_with_input_sequence(
        carol_client_id,
        pane_id,
        true,
        1,
        None,
    );
    assert_eq!(
        server.last_typist_client_id_by_pane_id.get(&pane_id),
        Some(&bob_client_id)
    );
    assert_eq!(
        server
            .last_operator_by_pane_id
            .get(&pane_id)
            .map(|operator| &operator.client_id),
        Some(&alice_client_id),
        "alternate-screen scroll leaves the operator unchanged"
    );

    server.handle_key_inputs(
        alice_client_id,
        &[build_key_input_for_chord(build_key_chord(
            BindingModifierFlags::NONE,
            'y',
        ))],
    );
    assert_eq!(
        server.last_typist_client_id_by_pane_id.get(&pane_id),
        Some(&alice_client_id)
    );
    server.forward_mouse_to_pane_with_input_sequence(
        bob_client_id,
        pane_id,
        MouseKind::Scroll(ScrollDirection::Up),
        BindingModifierFlags::NONE,
        Point { column: 0, row: 0 },
        None,
    );
    assert_eq!(
        server.last_typist_client_id_by_pane_id.get(&pane_id),
        Some(&alice_client_id),
        "a wheel tick over a pane leaves its last typist unchanged"
    );
}

#[test]
fn recording_an_operator_for_a_client_with_no_session_inserts_nothing() {
    let (mut server, _fake_pty_backend, _alice_client_id, _viewer) = build_test_server();
    let pane_id = get_only_pane_id(&server);
    server.record_pane_operator(ClientId::new(), pane_id);
    assert_eq!(
        server
            .last_operator_by_pane_id
            .get(&pane_id)
            .map(|operator| &operator.client_id),
        None
    );
}

/// The uptime that the session reads when an input arrives.
const SESSION_UPTIME: MachineUptime = MachineUptime::from_millis(600_000);

#[test]
fn an_input_is_taken_up_to_thirty_seconds_old_and_an_input_of_unknown_age_is_refused() {
    let typed_before = |age_ms: u64| {
        Some(MachineUptime::from_millis(
            SESSION_UPTIME.get_millis() - age_ms,
        ))
    };
    // When the input was typed, the session's uptime, and whether the session
    // takes the input.
    let rows = [
        (typed_before(0), Some(SESSION_UPTIME), true),
        (typed_before(30_000), Some(SESSION_UPTIME), true),
        (typed_before(30_001), Some(SESSION_UPTIME), false),
        (typed_before(600_000), Some(SESSION_UPTIME), false),
        (
            Some(MachineUptime::from_millis(600_001)),
            Some(SESSION_UPTIME),
            true,
        ),
        (None, Some(SESSION_UPTIME), false),
        (typed_before(0), None, false),
    ];
    for (typed_at, session_uptime, is_taken) in rows {
        let row_name = format!("{typed_at:?} {session_uptime:?}");
        let (mut server, _fake_pty_backend, client_id, _viewer) = build_test_server();
        assert_eq!(
            server.take_client_input(client_id, 7, typed_at, session_uptime, Instant::now()),
            is_taken,
            "{row_name}"
        );
        let client = server.get_client_mut(client_id).expect("attached");
        assert_eq!(
            (
                client.get_last_taken_request_id(),
                client.get_input_refusal_count(),
                client.is_refusing_input()
            ),
            if is_taken {
                (7, 0, false)
            } else {
                (0, 1, true)
            },
            "{row_name}"
        );
    }
}

#[test]
fn a_refusal_drops_each_input_until_the_answer_that_names_it() {
    let (mut server, _fake_pty_backend, client_id, _viewer) = build_test_server();
    let current_time = Instant::now();
    let take_recent_input = |server: &mut Server, request_id: u64| {
        server.take_client_input(
            client_id,
            request_id,
            Some(SESSION_UPTIME),
            Some(SESSION_UPTIME),
            current_time,
        )
    };
    let accept_input = |server: &mut Server, input_refusal_count: u64| {
        let _ = server.handle_runtime_event(RuntimeEvent::ClientAcceptedInputRefusal {
            client_id,
            input_refusal_count,
        });
    };

    assert!(!server.take_client_input(client_id, 1, None, Some(SESSION_UPTIME), current_time));
    assert!(!take_recent_input(&mut server, 2));
    accept_input(&mut server, 0);
    assert!(!take_recent_input(&mut server, 3));
    accept_input(&mut server, 1);
    assert!(take_recent_input(&mut server, 4));

    // The answer to the first refusal does not answer the second.
    assert!(!server.take_client_input(client_id, 5, None, Some(SESSION_UPTIME), current_time));
    accept_input(&mut server, 1);
    assert!(!take_recent_input(&mut server, 6));
    accept_input(&mut server, 2);
    assert!(take_recent_input(&mut server, 7));
    assert_eq!(
        server
            .get_client_mut(client_id)
            .expect("attached")
            .get_last_taken_request_id(),
        7
    );
}

#[test]
fn an_input_that_an_ended_connection_brought_is_not_taken_again() {
    let (mut server, _fake_pty_backend, client_id, _viewer) = build_test_server();
    let taken_request_ids: Vec<u64> = [5, 6, 5, 6, 7, 7]
        .into_iter()
        .filter(|request_id| {
            server.take_client_input(
                client_id,
                *request_id,
                Some(SESSION_UPTIME),
                Some(SESSION_UPTIME),
                Instant::now(),
            )
        })
        .collect();

    assert_eq!(taken_request_ids, [5, 6, 7]);
    let unknown_client_id = ClientId::new();
    assert!(!server.take_client_input(
        unknown_client_id,
        1,
        Some(SESSION_UPTIME),
        Some(SESSION_UPTIME),
        Instant::now(),
    ));
}

#[test]
fn a_taken_input_that_changes_nothing_is_named_by_a_frame_one_second_later() {
    let (mut server, _fake_pty_backend, client_id, _viewer) = build_test_server();
    let taken_at = Instant::now();
    let _delivery_receiver = subscribe_and_push_first_frame(&mut server, client_id, taken_at);
    let take_input_at = |server: &mut Server, request_id: u64, current_time: Instant| {
        assert!(server.take_client_input(
            client_id,
            request_id,
            Some(SESSION_UPTIME),
            Some(SESSION_UPTIME),
            current_time,
        ));
    };
    take_input_at(&mut server, 1, taken_at);
    // A second input does not move the time of the frame.
    take_input_at(&mut server, 2, taken_at + Duration::from_millis(900));

    let early_time = taken_at + Duration::from_millis(999);
    server.update_input_sequences(early_time);
    assert_eq!(
        mark_changed_views_then_compute_frame_wait(&mut server, client_id, early_time),
        None
    );
    let due_time = taken_at + Duration::from_secs(1);
    server.update_input_sequences(due_time);
    assert_eq!(
        mark_changed_views_then_compute_frame_wait(&mut server, client_id, due_time),
        Some(Duration::ZERO)
    );
}
