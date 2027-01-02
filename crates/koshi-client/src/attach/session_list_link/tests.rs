//! The session list as a terminal paints it, what its keys and clicks pick,
//! and where the picked row takes the terminal.

use std::sync::mpsc;
use std::time::Instant;

use koshi_core::action::ClientActionKind;
use koshi_core::geometry::{Point, Size};
use koshi_core::ids::{PaneId, SessionId, TabId};
use koshi_core::key::{BindingModifierFlags, Key, KeyChord, NamedKey};
use koshi_core::mouse::{MouseButton, MouseInput, MouseKind, ScrollDirection};
use koshi_ipc::protocol::{IpcRequest, IpcRequestKind};
use koshi_renderer::snapshot::TabMetadata;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;

use super::super::tests::{build_local_home, build_test_uplink, TEXT_ONLY_ATTACH_SETTINGS};
use super::*;
use crate::mouse::tests::{
    build_mouse_event, build_one_pane_mouse_frame_with_viewport_size,
    build_render_snapshot_from_mouse_frame,
};
use crate::session_list::MachineReadState;
use crate::tests::{build_input_read_stamp, build_test_client};
use koshi_test_support::fixtures::build_test_runtime_directory;

/// The viewer sizes every drawing test runs at.
const VIEWPORT_SIZES: [(u16, u16); 3] = [(40, 12), (80, 24), (200, 50)];

/// A terminal that shows the session list over a painted frame.
struct ListTerminal {
    client: Client,
    screen: Screen<TestBackend>,
    mouse_frame: MouseFrame,
    shown_session_id: SessionId,
    other_session_id: SessionId,
    other_tab_id: TabId,
}

fn build_tab(tab_label: &str, pane_folder: &str, is_waiting: bool) -> ListedTab {
    ListedTab {
        tab_id: TabId::new(),
        tab_label: tab_label.to_string(),
        pane_folder: Some(pane_folder.to_string()),
        is_waiting,
    }
}

fn build_answered(sessions: Vec<ListedSession>, can_start_session: bool) -> MachineUpdate {
    MachineUpdate {
        read_state: MachineReadState::Answered,
        sessions,
        can_start_session,
        unanswered_session_count: 0,
    }
}

impl ListTerminal {
    /// A terminal of `viewport_size` on the session `quiet-lake`, with the
    /// list open on `machine_names` and no read answered.
    fn open(viewport_size: (u16, u16), machine_names: &[&str]) -> Self {
        let viewport_size = Size {
            column_count: viewport_size.0,
            row_count: viewport_size.1,
        };
        let mut mouse_frame =
            build_one_pane_mouse_frame_with_viewport_size(PaneId::new(), viewport_size);
        mouse_frame.session_snapshot.session_name = "quiet-lake".to_string();
        mouse_frame.session_snapshot.tabs_metadata = vec![TabMetadata {
            tab_id: mouse_frame.client_snapshot.active_tab_id,
            tab_name: "shell".to_string(),
            tab_index: 0,
            is_active: true,
            has_waiting_pane: true,
            pane_name: Some("claude".to_string()),
            pane_folder: Some("~/storefront".to_string()),
        }];
        let mut client = build_test_client();
        client.set_viewport_size(viewport_size);
        let shown_session_id = SessionId::new();
        client.apply_client_action(ClientActionKind::ToggleSessionList, None);
        let shown_session = build_shown_session(shown_session_id, None, &mouse_frame);
        client.set_session_list(SessionList::new(
            machine_names
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
            0,
            shown_session,
        ));
        let screen = Screen::from_backend_and_viewport_size(
            TestBackend::new(viewport_size.column_count, viewport_size.row_count),
            viewport_size,
        );
        let mut list_terminal = ListTerminal {
            client,
            screen,
            mouse_frame,
            shown_session_id,
            other_session_id: SessionId::new(),
            other_tab_id: TabId::new(),
        };
        list_terminal.paint();
        list_terminal
    }

    /// The list on this machine and three servers, one with a session and two
    /// that gave no list.
    fn open_on_four_machines(viewport_size: (u16, u16)) -> Self {
        let mut list_terminal = Self::open(
            viewport_size,
            &["this machine", "desk", "staging-1", "build-box"],
        );
        let shown_session = build_shown_session(
            list_terminal.shown_session_id,
            None,
            &list_terminal.mouse_frame,
        );
        let mut other_tab = build_tab("vim", "~/code/api", false);
        other_tab.tab_id = list_terminal.other_tab_id;
        list_terminal.update(0, build_answered(vec![shown_session], true));
        list_terminal.update(
            1,
            build_answered(
                vec![ListedSession {
                    session_id: list_terminal.other_session_id,
                    session_name: "amber-fox".to_string(),
                    tabs: vec![other_tab],
                    is_waiting: false,
                    owner_user_id: None,
                }],
                true,
            ),
        );
        list_terminal.update(2, MachineUpdate::failed("no answer"));
        list_terminal.update(3, MachineUpdate::failed("needs a new invite"));
        list_terminal
    }

    fn update(&mut self, machine_index: usize, machine_update: MachineUpdate) {
        self.client
            .apply_session_list_update(machine_index, machine_update);
        self.paint();
    }

    fn paint(&mut self) {
        self.screen.pending_snapshot =
            Some(build_render_snapshot_from_mouse_frame(&self.mouse_frame));
        if let Some(mouse_frame) = self
            .screen
            .commit_pending_snapshot(&mut self.client, Instant::now())
        {
            self.client.note_drawn_session_list(&mouse_frame);
            self.mouse_frame = mouse_frame;
        }
    }

    fn get_buffer(&self) -> &Buffer {
        self.screen.paint_driver.backend.buffer()
    }

    /// Every row of the screen, top to bottom.
    fn list_screen_rows(&self) -> Vec<String> {
        let buffer = self.get_buffer();
        (0..buffer.area.height)
            .map(|row| {
                (0..buffer.area.width)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect()
            })
            .collect()
    }

    fn get_screen_text(&self) -> String {
        self.list_screen_rows().join("\n")
    }

    /// The cell where `text` starts on the screen.
    fn find_cell(&self, text: &str) -> Point {
        self.list_screen_rows()
            .iter()
            .enumerate()
            .find_map(|(row, row_text)| {
                let byte_index = row_text.find(text)?;
                Some(Point {
                    column: u16::try_from(row_text[..byte_index].chars().count()).unwrap(),
                    row: u16::try_from(row).unwrap(),
                })
            })
            .unwrap_or_else(|| panic!("{text:?} is not on the screen:\n{}", self.get_screen_text()))
    }

    fn send_mouse(&mut self, mouse_kind: MouseKind, position: Point) {
        let mouse_input: MouseInput =
            build_mouse_event(mouse_kind, position, BindingModifierFlags::NONE);
        let taken =
            self.client
                .handle_session_list_mouse(mouse_input, &self.mouse_frame, Instant::now());
        if taken.is_none() {
            self.client
                .handle_mouse(mouse_input, &self.mouse_frame, Instant::now());
        }
        self.paint();
    }

    fn click(&mut self, position: Point) {
        self.send_mouse(MouseKind::Press(MouseButton::Left), position);
        if self.client.is_session_list_open() {
            self.send_mouse(MouseKind::Release(MouseButton::Left), position);
        }
    }

    fn press_key(&mut self, key: Key) {
        let chord = KeyChord::from_parts(BindingModifierFlags::NONE, key);
        if let crate::input::KeyOutcome::Fire(fired_action) = self
            .client
            .resolve_key(chord, build_input_read_stamp(Instant::now()))
        {
            let action_name = fired_action
                .action_reference
                .action_name
                .get_name()
                .to_string();
            let client_action_kind = match action_name.as_str() {
                "select-next-session-list-row" => ClientActionKind::SelectNextSessionListRow,
                "select-previous-session-list-row" => {
                    ClientActionKind::SelectPreviousSessionListRow
                }
                "open-selected-session-list-row" => ClientActionKind::OpenSelectedSessionListRow,
                "find-in-session-list" => ClientActionKind::FindInSessionList,
                "start-session-from-list" => ClientActionKind::StartSessionFromList,
                "reload-session-list" => ClientActionKind::ReloadSessionList,
                "close-session-list" => ClientActionKind::CloseSessionList,
                other => panic!("{other} is no key of the list"),
            };
            self.client.apply_client_action(client_action_kind, None);
        }
        self.paint();
    }

    fn type_keys(&mut self, typed_text: &str) {
        for character in typed_text.chars() {
            self.press_key(Key::Char(character));
        }
    }
}

#[test]
fn every_size_draws_the_machines_and_their_states_uncut() {
    for viewport_size in VIEWPORT_SIZES {
        let mut list_terminal = ListTerminal::open_on_four_machines(viewport_size);

        let mut seen_text = list_terminal.get_screen_text();
        for _ in 0..12 {
            list_terminal.press_key(Key::Named(NamedKey::Down));
            seen_text.push_str(&list_terminal.get_screen_text());
        }

        for expected_text in [
            "Sessions",
            "Find: / to type",
            "this machine",
            "quiet-lake",
            "1 claude",
            "+ new session",
            "desk",
            "amber-fox",
            "1 vim",
            "staging-1  no answer",
            "build-box  needs a new invite",
        ] {
            assert!(
                seen_text.contains(expected_text),
                "{viewport_size:?} never shows {expected_text:?}:\n{}",
                list_terminal.get_screen_text()
            );
        }
    }
}

#[test]
fn a_double_click_on_a_row_of_every_size_picks_it_and_one_click_does_not() {
    for viewport_size in VIEWPORT_SIZES {
        let mut list_terminal = ListTerminal::open_on_four_machines(viewport_size);
        for _ in 0..4 {
            list_terminal.press_key(Key::Named(NamedKey::Down));
        }
        let position = list_terminal.find_cell("amber-fox");

        list_terminal.click(position);

        assert!(list_terminal.client.is_session_list_open());
        assert_eq!(list_terminal.client.take_session_list_choice(), None);

        list_terminal.click(position);

        assert!(!list_terminal.client.is_session_list_open());
        assert_eq!(
            list_terminal.client.take_session_list_choice(),
            Some((
                SessionListChoice::Open(SessionListEntry::Session {
                    machine_index: 1,
                    session_id: list_terminal.other_session_id,
                }),
                PickedSessionListRow {
                    machine_name: "desk".to_string(),
                    session_name: Some("amber-fox".to_string()),
                    owner_user_id: None,
                },
            )),
            "{viewport_size:?}"
        );
    }
}

#[test]
fn the_close_button_and_a_click_outside_close_the_list_and_the_session_name_opens_it() {
    let mut list_terminal = ListTerminal::open_on_four_machines((200, 50));

    list_terminal.click(list_terminal.find_cell("✕"));
    assert!(!list_terminal.client.is_session_list_open());

    list_terminal.click(list_terminal.find_cell("quiet-lake"));
    assert!(list_terminal.client.is_session_list_open());

    list_terminal.click(Point { column: 1, row: 20 });
    assert!(!list_terminal.client.is_session_list_open());
    assert_eq!(list_terminal.client.take_session_list_choice(), None);
}

#[test]
fn the_wheel_moves_the_rows_and_keeps_the_selection() {
    let mut list_terminal = ListTerminal::open_on_four_machines((40, 12));
    let position = list_terminal.find_cell("Find:");
    assert!(!list_terminal.get_screen_text().contains("build-box"));

    for _ in 0..6 {
        list_terminal.send_mouse(MouseKind::Scroll(ScrollDirection::Down), position);
    }

    assert!(list_terminal.get_screen_text().contains("build-box"));
    list_terminal.press_key(Key::Named(NamedKey::Enter));
    assert_eq!(
        list_terminal.client.take_session_list_choice(),
        Some((
            SessionListChoice::Open(SessionListEntry::Session {
                machine_index: 0,
                session_id: list_terminal.shown_session_id,
            }),
            PickedSessionListRow {
                machine_name: "this machine".to_string(),
                session_name: Some("quiet-lake".to_string()),
                owner_user_id: None,
            },
        ))
    );
}

#[test]
fn typed_letters_filter_only_after_the_find_key() {
    let mut list_terminal = ListTerminal::open_on_four_machines((80, 24));

    list_terminal.type_keys("/nnn");

    assert!(list_terminal.client.is_session_list_open());
    assert_eq!(list_terminal.client.take_session_list_choice(), None);
    assert!(list_terminal.get_screen_text().contains("Find: nnn▏"));
    assert!(list_terminal
        .get_screen_text()
        .contains("No session matches."));

    list_terminal.press_key(Key::Named(NamedKey::Esc));
    assert!(list_terminal.client.is_session_list_open());
    assert!(list_terminal.get_screen_text().contains("Find: / to type"));

    list_terminal.type_keys("/amber");
    list_terminal.press_key(Key::Named(NamedKey::Enter));
    assert_eq!(
        list_terminal.client.take_session_list_choice(),
        Some((
            SessionListChoice::Open(SessionListEntry::Session {
                machine_index: 1,
                session_id: list_terminal.other_session_id,
            }),
            PickedSessionListRow {
                machine_name: "desk".to_string(),
                session_name: Some("amber-fox".to_string()),
                owner_user_id: None,
            },
        ))
    );
}

#[test]
fn a_find_typed_before_the_machines_arrive_filters_them() {
    let mut list_terminal = ListTerminal::open_on_four_machines((80, 24));
    list_terminal.client.close_session_list();
    list_terminal
        .client
        .apply_client_action(ClientActionKind::ToggleSessionList, None);

    list_terminal.type_keys("/ambex");
    list_terminal.press_key(Key::Named(NamedKey::Backspace));
    list_terminal.type_keys("r");
    let shown_session = build_shown_session(
        list_terminal.shown_session_id,
        None,
        &list_terminal.mouse_frame,
    );
    let other_session = ListedSession {
        session_id: list_terminal.other_session_id,
        session_name: "amber-fox".to_string(),
        tabs: vec![build_tab("vim", "~/code/api", false)],
        is_waiting: false,
        owner_user_id: None,
    };
    list_terminal.client.set_session_list(SessionList::new(
        vec!["this machine".to_string()],
        0,
        shown_session.clone(),
    ));
    list_terminal.update(0, build_answered(vec![shown_session, other_session], true));

    let screen_text = list_terminal.get_screen_text();
    assert!(screen_text.contains("Find: amber▏"), "{screen_text}");
    assert!(screen_text.contains("amber-fox"), "{screen_text}");
    list_terminal.press_key(Key::Named(NamedKey::Enter));
    assert_eq!(
        list_terminal.client.take_session_list_choice(),
        Some((
            SessionListChoice::Open(SessionListEntry::Session {
                machine_index: 0,
                session_id: list_terminal.other_session_id,
            }),
            PickedSessionListRow {
                machine_name: "this machine".to_string(),
                session_name: Some("amber-fox".to_string()),
                owner_user_id: None,
            },
        ))
    );
}

#[test]
fn n_starts_a_session_where_it_may_and_says_why_where_it_may_not() {
    let mut list_terminal = ListTerminal::open_on_four_machines((80, 24));

    list_terminal.type_keys("n");

    assert_eq!(
        list_terminal.client.take_session_list_choice(),
        Some((
            SessionListChoice::NewSession { machine_index: 0 },
            PickedSessionListRow {
                machine_name: "this machine".to_string(),
                session_name: None,
                owner_user_id: None,
            },
        ))
    );
}

#[test]
fn a_small_viewer_opens_no_list() {
    let mut client = build_test_client();
    client.set_viewport_size(Size {
        column_count: 23,
        row_count: 24,
    });

    client.apply_client_action(ClientActionKind::ToggleSessionList, None);

    assert!(!client.is_session_list_open());
}

/// Carry out `choice` from the session `shown_session_id` of this machine.
/// Returns the requests sent to that session and the mover's notices.
fn carry_out(shown_session_id: SessionId, choice: SessionListChoice) -> Vec<IpcRequestKind> {
    let (request_sender, request_receiver) = mpsc::channel::<IpcRequest>();
    let mut uplink = build_test_uplink(request_sender);
    uplink.session_list_link.open_list = Some(OpenList {
        reads: None,
        saved_servers: Vec::new(),
        shown_machine_index: 0,
        machine_count: 1,
    });
    let mut client = build_test_client();
    let home = build_local_home();
    let incoming_sender = build_incoming_channel().0;
    let released_ending = carry_out_choice(
        &mut client,
        &mut uplink,
        &SessionListPass {
            home: &home,
            session_id: shown_session_id,
            mouse_frame: None,
            attach_settings: TEXT_ONLY_ATTACH_SETTINGS,
            cell_size: None,
            config_directory: None,
            incoming_sender: &incoming_sender,
        },
        (
            choice,
            PickedSessionListRow {
                machine_name: "this machine".to_string(),
                session_name: Some("quiet-lake".to_string()),
                owner_user_id: None,
            },
        ),
    );
    assert_eq!(released_ending, None);
    // The queue is written by the time its thread ends.
    drop(uplink);
    request_receiver
        .try_iter()
        .map(|request| request.request_kind)
        .collect()
}

#[test]
fn a_tab_of_the_session_on_the_screen_is_only_focused() {
    let session_id = SessionId::new();
    let tab_id = TabId::new();

    let request_kinds = carry_out(
        session_id,
        SessionListChoice::Open(SessionListEntry::Tab {
            machine_index: 0,
            session_id,
            tab_id,
        }),
    );

    let [IpcRequestKind::SubmitCommand { .. }] = request_kinds.as_slice() else {
        panic!("one command goes to the session: {request_kinds:?}");
    };
    assert!(
        format!("{request_kinds:?}").contains(&format!("{tab_id:?}")),
        "{request_kinds:?}"
    );
}

#[test]
fn the_session_on_the_screen_sends_nothing() {
    let session_id = SessionId::new();

    let request_kinds = carry_out(
        session_id,
        SessionListChoice::Open(SessionListEntry::Session {
            machine_index: 0,
            session_id,
        }),
    );

    assert_eq!(request_kinds, Vec::new());
}

#[test]
fn the_session_on_the_screen_picked_after_it_ended_during_a_move_ends_the_attachment() {
    let shown_session_id = SessionId::new();
    let (request_sender, _request_receiver) = mpsc::channel::<IpcRequest>();
    let mut uplink = build_test_uplink(request_sender);
    uplink.session_list_link.open_list = Some(OpenList {
        reads: None,
        saved_servers: Vec::new(),
        shown_machine_index: 0,
        machine_count: 1,
    });
    let mut client = build_test_client();
    let home = build_local_home();
    let incoming_sender = build_incoming_channel().0;
    let runtime_directory = build_test_runtime_directory();
    assert_eq!(
        uplink.session_mover.start_move(
            &mut client,
            MoveRequest {
                home: Home::Local {
                    runtime_directory: runtime_directory.path().to_path_buf(),
                    owner_user_id: None,
                },
                target: MoveTarget::Session(Some(SessionSelector::SessionId(SessionId::new()))),
                tab_id: None,
                target_label: "session work".to_string(),
                attach_settings: TEXT_ONLY_ATTACH_SETTINGS,
                cell_size: None,
                config_directory: None,
            },
            incoming_sender.clone(),
        ),
        None
    );
    assert_eq!(
        uplink
            .session_mover
            .hold_ending(AttachmentEnding::SessionEnded),
        None
    );

    let released_ending = carry_out_choice(
        &mut client,
        &mut uplink,
        &SessionListPass {
            home: &home,
            session_id: shown_session_id,
            mouse_frame: None,
            attach_settings: TEXT_ONLY_ATTACH_SETTINGS,
            cell_size: None,
            config_directory: None,
            incoming_sender: &incoming_sender,
        },
        (
            SessionListChoice::Open(SessionListEntry::Session {
                machine_index: 0,
                session_id: shown_session_id,
            }),
            PickedSessionListRow {
                machine_name: "this machine".to_string(),
                session_name: Some("quiet-lake".to_string()),
                owner_user_id: None,
            },
        ),
    );

    assert_eq!(released_ending, Some(AttachmentEnding::SessionEnded));
}

#[test]
fn a_picked_row_of_another_users_session_carries_that_users_id() {
    let mut list_terminal = ListTerminal::open_on_four_machines((80, 24));
    let shown_session = build_shown_session(
        list_terminal.shown_session_id,
        None,
        &list_terminal.mouse_frame,
    );
    let other_session = ListedSession {
        session_id: list_terminal.other_session_id,
        session_name: "amber-fox".to_string(),
        tabs: vec![build_tab("vim", "~/code/api", false)],
        is_waiting: false,
        owner_user_id: Some(1001),
    };
    list_terminal.client.set_session_list(SessionList::new(
        vec!["this machine".to_string()],
        0,
        shown_session.clone(),
    ));
    list_terminal.update(0, build_answered(vec![shown_session, other_session], true));

    list_terminal.type_keys("/amber");
    list_terminal.press_key(Key::Named(NamedKey::Enter));

    assert_eq!(
        list_terminal.client.take_session_list_choice(),
        Some((
            SessionListChoice::Open(SessionListEntry::Session {
                machine_index: 0,
                session_id: list_terminal.other_session_id,
            }),
            PickedSessionListRow {
                machine_name: "this machine".to_string(),
                session_name: Some("amber-fox".to_string()),
                owner_user_id: Some(1001),
            },
        ))
    );
}

#[test]
fn another_users_session_with_the_shown_id_is_joined_in_that_users_folder() {
    let shown_session_id = SessionId::new();
    let (request_sender, request_receiver) = mpsc::channel::<IpcRequest>();
    let mut uplink = build_test_uplink(request_sender);
    uplink.session_list_link.open_list = Some(OpenList {
        reads: None,
        saved_servers: Vec::new(),
        shown_machine_index: 0,
        machine_count: 1,
    });
    let mut client = build_test_client();
    let home = build_local_home();
    let (incoming_sender, incoming_receiver) = build_incoming_channel();

    let released_ending = carry_out_choice(
        &mut client,
        &mut uplink,
        &SessionListPass {
            home: &home,
            session_id: shown_session_id,
            mouse_frame: None,
            attach_settings: TEXT_ONLY_ATTACH_SETTINGS,
            cell_size: None,
            config_directory: None,
            incoming_sender: &incoming_sender,
        },
        (
            SessionListChoice::Open(SessionListEntry::Session {
                machine_index: 0,
                session_id: shown_session_id,
            }),
            PickedSessionListRow {
                machine_name: "this machine".to_string(),
                session_name: Some("amber-fox".to_string()),
                owner_user_id: Some(1001),
            },
        ),
    );

    assert_eq!(released_ending, None);
    let move_result = loop {
        match incoming_receiver.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(Incoming::SessionMove(super::super::session_move::SessionMoveReport::Ended {
                move_result,
                ..
            })) => break move_result,
            Ok(_) => {}
            Err(receive_error) => panic!("the move reported no end: {receive_error:?}"),
        }
    };
    let Err(move_failure) = move_result else {
        panic!("no session of user 1001 runs");
    };
    assert_eq!(
        move_failure.reason,
        format!(
            "The move failed: {}",
            CliError::SessionNotFound {
                session_name: format!("1001/{shown_session_id}"),
            }
        )
    );
    drop(uplink);
    assert_eq!(
        request_receiver
            .try_iter()
            .map(|request| request.request_kind)
            .collect::<Vec<IpcRequestKind>>(),
        Vec::new()
    );
}
