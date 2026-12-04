//! Tests for the `koshi.kdl` transaction: what each side's effective config
//! folds to, that the file's foreign sections are dropped, and the events one
//! apply publishes.

use super::*;

use std::collections::{BTreeSet, HashMap};
use std::sync::{mpsc, Arc};
use std::time::SystemTime;

use crate::runtime::command::tests::{
    attach_client_to_only_tab, create_session_with_attached_client,
};
use crate::runtime::pty_inbox::InboxSink;
use koshi_config::layer::{
    PartialColorPalette, PartialKeybindingsConfig, PartialPaneConfig, PartialScrollbackConfig,
    PartialTerminalConfig, PartialThemeConfig,
};
use koshi_config::types::RgbColor;
use koshi_core::command::{Command, CommandEnvelope, CommandSource};
use koshi_core::event::PtyResized;
use koshi_core::geometry::Size;
use koshi_core::ids::{ClientId, CommandId, PaneId, SessionId};
use koshi_core::process::PtySize;
use koshi_layout::solver::PaneSizing;
use koshi_session::session::state::SessionViewChanges;
use koshi_test_support::fake_pty::FakePtyBackend;
use koshi_test_support::fixtures::build_new_pane_args;

fn build_test_server() -> (Server, ClientId) {
    let mut server = build_test_server_without_sessions();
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
    (server, client_id)
}

/// A runtime with no bootstrapped session — zero live clients to notify.
fn build_test_server_without_sessions() -> Server {
    let (event_sender, event_receiver) = mpsc::channel();
    Server::from_runtime_parts(
        Arc::new(FakePtyBackend::with_pty_sink(Arc::new(
            InboxSink::from_event_sender(event_sender),
        ))),
        event_receiver,
        Arc::default(),
    )
}

fn get_only_session_id(server: &Server) -> SessionId {
    *server.session_by_id.keys().next().expect("one session")
}

#[test]
fn load_startup_config_applies_the_app_layer_before_genesis() {
    let mut runtime = build_test_server_without_sessions();

    runtime.load_startup_config(Some(PartialKoshiConfig {
        pane: Some(PartialPaneConfig {
            minimum_column_count: Some(11),
            minimum_row_count: None,
            gap_cell_count: None,
        }),
        scrollback: Some(PartialScrollbackConfig {
            maximum_line_count: None,
            maximum_byte_count: None,
            should_scroll_to_input: Some(false),
        }),
        ..PartialKoshiConfig::default()
    }));

    assert_eq!(runtime.config.pane.minimum_column_count, 11);
    assert!(!runtime.client_config.scrollback.should_scroll_to_input);
}

#[test]
fn load_startup_config_without_a_file_leaves_the_built_in_defaults() {
    let mut runtime = build_test_server_without_sessions();

    runtime.load_startup_config(None);

    assert_eq!(runtime.config, ServerConfig::default());
    assert_eq!(runtime.client_config, ClientConfig::default());
}

#[test]
fn app_config_reload_replaces_the_startup_settings_and_notifies_each_session() {
    let (mut runtime, _client_id) = build_test_server();
    let session_id = get_only_session_id(&runtime);
    assert_eq!(
        runtime.config.pane.minimum_column_count, 2,
        "the built-in floor"
    );

    let reloaded_events = runtime.reload_app_config(PartialKoshiConfig {
        pane: Some(PartialPaneConfig {
            minimum_column_count: Some(7),
            minimum_row_count: None,
            gap_cell_count: None,
        }),
        ..PartialKoshiConfig::default()
    });
    assert_eq!(runtime.config.pane.minimum_column_count, 7);
    assert_eq!(
        reloaded_events,
        vec![Event::ConfigReloaded(ConfigReloaded { session_id })]
    );

    // An empty `koshi.kdl` replaces the whole app layer, so the floor falls
    // back to the built-in default rather than the previous file's value.
    runtime.reload_app_config(PartialKoshiConfig::default());
    assert_eq!(runtime.config.pane.minimum_column_count, 2);
}

#[test]
fn app_config_reload_drops_theme_and_keybinding_sections() {
    let (mut runtime, _client_id) = build_test_server();

    runtime.reload_app_config(PartialKoshiConfig {
        theme: Some(PartialThemeConfig {
            theme_name: None,
            colors: Some(PartialColorPalette {
                ramp_start: Some(RgbColor::from_channels(0xff, 0x00, 0x00)),
                ..PartialColorPalette::default()
            }),
        }),
        keybindings: Some(PartialKeybindingsConfig {
            maximum_chord_depth: Some(0),
            ..PartialKeybindingsConfig::default()
        }),
        ..PartialKoshiConfig::default()
    });

    // Both foreign sections were dropped: the stored layer holds neither, and
    // each side's effective config is exactly what it was, palette included.
    assert_eq!(runtime.app_layer.theme, None);
    assert_eq!(runtime.app_layer.keybindings, None);
    assert_eq!(runtime.config, ServerConfig::default());
    assert_eq!(runtime.client_config, ClientConfig::default());
}

#[test]
fn a_reload_notifies_every_live_session_in_session_id_order() {
    let mut runtime = build_test_server_without_sessions();
    let first_session_id = SessionId::new();
    let second_session_id = SessionId::new();
    for (session_id, session_name) in [(first_session_id, "alpha"), (second_session_id, "beta")] {
        let viewport_size = Size {
            column_count: 80,
            row_count: 24,
        };
        runtime
            .bootstrap_session(
                session_id,
                session_name.to_owned(),
                viewport_size,
                SystemTime::UNIX_EPOCH,
            )
            .expect("bootstrap");
        attach_client_to_only_tab(
            &mut runtime,
            session_id,
            viewport_size,
            SystemTime::UNIX_EPOCH,
        );
    }

    let reloaded_events = runtime.reload_app_config(PartialKoshiConfig::default());

    let mut ordered_session_ids = [first_session_id, second_session_id];
    ordered_session_ids.sort_unstable();
    assert_eq!(
        reloaded_events,
        vec![
            Event::ConfigReloaded(ConfigReloaded {
                session_id: ordered_session_ids[0],
            }),
            Event::ConfigReloaded(ConfigReloaded {
                session_id: ordered_session_ids[1],
            }),
        ]
    );
}

#[test]
fn app_config_reload_lands_the_session_owned_sections_on_the_server() {
    // The other reload tests assert the server config is *unchanged*, which
    // stays true even when the fold never runs. This one pins the opposite
    // direction: `koshi.kdl`'s session-owned sections reach the session config.
    let (mut runtime, _client_id) = build_test_server();
    assert_eq!(
        runtime.config.pane.minimum_column_count, 2,
        "the built-in floor"
    );
    assert_eq!(runtime.config.terminal.term, "xterm-256color");

    runtime.reload_app_config(PartialKoshiConfig {
        pane: Some(PartialPaneConfig {
            minimum_column_count: Some(20),
            minimum_row_count: Some(5),
            gap_cell_count: None,
        }),
        scrollback: Some(PartialScrollbackConfig {
            maximum_line_count: Some(50_000),
            maximum_byte_count: None,
            should_scroll_to_input: Some(false),
        }),
        terminal: Some(PartialTerminalConfig {
            term: Some("screen-256color".to_owned()),
            colorterm: None,
            default_shell: Some(Some("/bin/fish".to_owned())),
            extended_keys_mode: None,
        }),
        ..PartialKoshiConfig::default()
    });

    assert_eq!(runtime.config.pane.minimum_column_count, 20);
    assert_eq!(runtime.config.pane.minimum_row_count, 5);
    assert_eq!(runtime.config.scrollback.maximum_line_count, 50_000);
    assert_eq!(runtime.config.terminal.term, "screen-256color");
    assert_eq!(
        runtime.config.terminal.default_shell,
        Some("/bin/fish".to_owned())
    );

    // The same file's viewer-owned section went to the viewer config the
    // session folds.
    assert!(!runtime.client_config.scrollback.should_scroll_to_input);
}

#[test]
fn a_reload_solves_every_tab_of_a_live_session_with_the_new_pane_sizing() {
    let (mut runtime, _client_id) = build_test_server();
    let session_id = get_only_session_id(&runtime);
    let _ = runtime
        .session_by_id
        .get_mut(&session_id)
        .expect("the session exists")
        .take_view_changes();

    let reloaded_events = runtime.reload_app_config(PartialKoshiConfig {
        pane: Some(PartialPaneConfig {
            minimum_column_count: Some(7),
            minimum_row_count: Some(4),
            gap_cell_count: Some(1),
        }),
        ..PartialKoshiConfig::default()
    });

    let session = &runtime.session_by_id[&session_id];
    assert_eq!(
        session.get_pane_sizing(),
        PaneSizing {
            minimum_size: Size {
                column_count: 7,
                row_count: 4,
            },
            gap_cell_count: 1,
        }
    );
    assert_eq!(session.validate_session_consistency(), Ok(()));
    assert_eq!(
        reloaded_events,
        vec![Event::ConfigReloaded(ConfigReloaded { session_id })]
    );
    let view_changes = runtime
        .session_by_id
        .get_mut(&session_id)
        .expect("the session exists")
        .take_view_changes();
    assert!(view_changes.is_pane_sizing_changed);
    assert_eq!(
        view_changes.layout_changed_tab_ids,
        BTreeSet::new(),
        "the one pane fills its tab at a gap of 0 cells and of 1 cell"
    );
}

#[test]
fn a_reload_that_widens_the_gap_resizes_the_pty_of_each_pane_whose_content_rect_changed() {
    let (mut runtime, client_id) = build_test_server();
    let _ = runtime.dispatch(CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::from_key_binding(client_id),
        Command::NewPane(build_new_pane_args()),
    ));
    let session_id = get_only_session_id(&runtime);
    let pty_size_before_reload_by_pane_id = runtime.pty_size_by_pane_id.clone();
    assert_eq!(pty_size_before_reload_by_pane_id.len(), 2);

    let reloaded_events = runtime.reload_app_config(PartialKoshiConfig {
        pane: Some(PartialPaneConfig {
            minimum_column_count: None,
            minimum_row_count: None,
            gap_cell_count: Some(1),
        }),
        ..PartialKoshiConfig::default()
    });

    let count_columns = |pty_size_by_pane_id: &HashMap<PaneId, PtySize>| -> u16 {
        pty_size_by_pane_id
            .values()
            .map(|pty_size| pty_size.column_count)
            .sum()
    };
    assert_eq!(
        count_columns(&runtime.pty_size_by_pane_id),
        count_columns(&pty_size_before_reload_by_pane_id) - 1,
        "the one-cell gap between the two side-by-side panes takes one column"
    );
    let mut expected_events: Vec<Event> = Vec::new();
    for (pane_id, pty_size_before_reload) in &pty_size_before_reload_by_pane_id {
        let pty_size = runtime.pty_size_by_pane_id[pane_id];
        assert_eq!(pty_size.row_count, pty_size_before_reload.row_count);
        if pty_size != *pty_size_before_reload {
            expected_events.push(Event::PtyResized(PtyResized {
                pane_id: *pane_id,
                pty_size,
            }));
        }
    }
    assert_eq!(
        expected_events.len(),
        1,
        "one of the two panes gives up the column"
    );
    expected_events.push(Event::ConfigReloaded(ConfigReloaded { session_id }));
    assert_eq!(reloaded_events, expected_events);
}

#[test]
fn a_reload_that_keeps_the_pane_sizing_changes_no_view() {
    let (mut runtime, _client_id) = build_test_server();
    let session_id = get_only_session_id(&runtime);
    let _ = runtime
        .session_by_id
        .get_mut(&session_id)
        .expect("the session exists")
        .take_view_changes();

    let _ = runtime.reload_app_config(PartialKoshiConfig {
        scrollback: Some(PartialScrollbackConfig {
            maximum_line_count: None,
            maximum_byte_count: None,
            should_scroll_to_input: Some(false),
        }),
        ..PartialKoshiConfig::default()
    });

    assert_eq!(
        runtime
            .session_by_id
            .get_mut(&session_id)
            .expect("the session exists")
            .take_view_changes(),
        SessionViewChanges::default()
    );
}

#[test]
fn reload_with_no_live_sessions_emits_no_events_but_still_applies() {
    let mut runtime = build_test_server_without_sessions();

    let reloaded_events = runtime.reload_app_config(PartialKoshiConfig {
        pane: Some(PartialPaneConfig {
            minimum_column_count: Some(9),
            minimum_row_count: None,
            gap_cell_count: None,
        }),
        ..PartialKoshiConfig::default()
    });

    // No session means no one to notify, but the config still swaps.
    assert_eq!(reloaded_events, Vec::new());
    assert_eq!(runtime.config.pane.minimum_column_count, 9);
}

fn build_pane_floor_layer(minimum_column_count: u16) -> PartialKoshiConfig {
    PartialKoshiConfig {
        pane: Some(PartialPaneConfig {
            minimum_column_count: Some(minimum_column_count),
            minimum_row_count: None,
            gap_cell_count: None,
        }),
        ..PartialKoshiConfig::default()
    }
}

#[test]
fn a_changed_file_applies_and_an_equal_or_refused_one_keeps_the_running_settings() {
    let (mut runtime, _client_id) = build_test_server();
    let session_id = get_only_session_id(&runtime);

    let changed_events =
        runtime.apply_app_config_reading(ConfigFileReading::Parsed(build_pane_floor_layer(7)), &[]);
    let equal_events =
        runtime.apply_app_config_reading(ConfigFileReading::Parsed(build_pane_floor_layer(7)), &[]);
    let refused_events = runtime.apply_app_config_reading(ConfigFileReading::Refused, &[]);

    assert_eq!(
        changed_events,
        vec![Event::ConfigReloaded(ConfigReloaded { session_id })]
    );
    assert_eq!(equal_events, Vec::new());
    assert_eq!(refused_events, Vec::new());
    assert_eq!(runtime.config.pane.minimum_column_count, 7);

    let absent_events = runtime.apply_app_config_reading(ConfigFileReading::Absent, &[]);

    assert_eq!(
        absent_events,
        vec![Event::ConfigReloaded(ConfigReloaded { session_id })]
    );
    assert_eq!(runtime.config.pane.minimum_column_count, 2);
}

#[test]
fn each_new_warning_of_a_reading_posts_one_warning_to_every_session() {
    let (mut runtime, _client_id) = build_test_server();
    let session_id = get_only_session_id(&runtime);

    runtime.apply_app_config_reading(
        ConfigFileReading::Refused,
        &[
            "koshi.kdl not applied (/home/user/.config/koshi/koshi.kdl): line 2, column 6: No \
           closing '}' for child block"
                .to_string(),
        ],
    );

    let posted_entries: Vec<(NotificationSeverity, String)> = runtime.session_by_id[&session_id]
        .notification_queue
        .list_queued_entries()
        .map(|notification_entry| (notification_entry.severity, notification_entry.text.clone()))
        .collect();
    assert_eq!(
        posted_entries,
        vec![(
            NotificationSeverity::Warning,
            "koshi.kdl not applied (/home/user/.config/koshi/koshi.kdl): line 2, column 6: No \
             closing '}' for child block"
                .to_string()
        )]
    );
}
