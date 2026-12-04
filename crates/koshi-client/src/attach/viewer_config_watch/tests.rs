//! Tests for the viewer's config watch: which readings reach the attach
//! loop, with which warnings, and what one does to the viewer.

use std::fs;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use koshi_config::conflict::{ConflictReport, KeymapVerdict};
use koshi_config::keybinding::parse_keybindings;
use koshi_config::layer::{
    ConfigFileReading, PartialKeybindingsConfig, PartialKoshiConfig, PartialMouseConfig,
    ViewerConfigReading,
};
use koshi_core::ids::ClientId;
use koshi_core::key::{BindingModifierFlags, Key, KeyChord, KeySequence, PendingKeySequence};
use koshi_core::notification::NotificationSeverity;
use koshi_observability::cleanup::TerminalCleanupGuard;

use super::*;
use crate::tests::TEST_VIEWPORT_SIZE;

/// The longest a test waits for a reading a file change must send.
const READING_WAIT_LIMIT: Duration = Duration::from_secs(10);

/// Config files in `/home/user/.config/koshi` whose last reading is
/// `last_viewer_config_reading`, sending to a channel nobody reads.
fn build_viewer_config_files(last_viewer_config_reading: ViewerConfigReading) -> ViewerConfigFiles {
    let (incoming_sender, _incoming_receiver) = mpsc::sync_channel(1);
    ViewerConfigFiles {
        config_directory: PathBuf::from("/home/user/.config/koshi"),
        last_viewer_config_reading,
        incoming_sender,
    }
}

fn build_reading_with_warnings(config_warnings: &[&str]) -> ViewerConfigReading {
    ViewerConfigReading {
        config_warnings: config_warnings
            .iter()
            .map(|config_warning| (*config_warning).to_string())
            .collect(),
        ..ViewerConfigReading::default()
    }
}

/// A viewer built on the built-in defaults.
fn build_test_client() -> Client {
    Client::from_client_id_and_viewport_size(
        ClientId::new(),
        TEST_VIEWPORT_SIZE,
        TerminalCleanupGuard::new(),
    )
}

/// The text of each warning `client`'s history holds, oldest first.
fn list_warning_texts(client: &Client) -> Vec<String> {
    client
        .get_notification_history()
        .list_merged_entries()
        .filter(|notification_entry| notification_entry.severity == NotificationSeverity::Warning)
        .map(|notification_entry| notification_entry.text.clone())
        .collect()
}

/// A `keybinding.kdl` layer whose conflict check fails: locked mode loses
/// its unlock key.
fn build_refused_keybindings_config_layer() -> PartialKeybindingsConfig {
    parse_keybindings(
        Path::new("keybinding.kdl"),
        "version 2\nmode \"locked\" {\n    remove \"<C-l>\"\n}\n",
    )
    .expect("the keymap parses")
}

fn build_app_config_layer(
    scroll_line_count: u16,
    max_frames_per_second: u16,
) -> PartialKoshiConfig {
    PartialKoshiConfig {
        mouse: Some(PartialMouseConfig {
            scroll_line_count: Some(scroll_line_count),
            ..PartialMouseConfig::default()
        }),
        max_frames_per_second: Some(max_frames_per_second),
        ..PartialKoshiConfig::default()
    }
}

fn build_config_files_read(
    viewer_config_reading: ViewerConfigReading,
    new_config_warnings: &[&str],
) -> ConfigFilesRead {
    ConfigFilesRead {
        viewer_config_reading,
        new_config_warnings: new_config_warnings
            .iter()
            .map(|config_warning| (*config_warning).to_string())
            .collect(),
    }
}

#[test]
fn a_reading_equal_to_the_last_reaches_nothing_and_a_new_one_carries_only_its_new_warnings() {
    let mut viewer_config_files =
        build_viewer_config_files(build_reading_with_warnings(&["koshi.kdl not applied"]));

    assert_eq!(
        viewer_config_files.record_reading(build_reading_with_warnings(&["koshi.kdl not applied"])),
        None
    );
    assert_eq!(
        viewer_config_files.record_reading(build_reading_with_warnings(&[
            "koshi.kdl not applied",
            "keybinding.kdl not applied",
        ])),
        Some(ConfigFilesRead {
            viewer_config_reading: build_reading_with_warnings(&[
                "koshi.kdl not applied",
                "keybinding.kdl not applied",
            ]),
            new_config_warnings: vec!["keybinding.kdl not applied".to_string()],
        })
    );
    assert_eq!(
        viewer_config_files.record_reading(ViewerConfigReading::default()),
        Some(ConfigFilesRead {
            viewer_config_reading: ViewerConfigReading::default(),
            new_config_warnings: Vec::new(),
        })
    );
    assert_eq!(
        viewer_config_files.record_reading(build_reading_with_warnings(&["koshi.kdl not applied"])),
        Some(ConfigFilesRead {
            viewer_config_reading: build_reading_with_warnings(&["koshi.kdl not applied"]),
            new_config_warnings: vec!["koshi.kdl not applied".to_string()],
        }),
        "a warning that went away and came back is new again"
    );
}

#[test]
fn a_change_to_keybinding_kdl_reaches_the_attach_loop_as_its_reading() {
    let config_directory = tempfile::tempdir().expect("a temporary folder");
    let startup_reading = read_viewer_config_files(
        Some(config_directory.path()),
        load_app_config_file(Some(config_directory.path())),
        None,
    );
    let (incoming_sender, incoming_receiver) = mpsc::sync_channel(8);
    let _config_file_watch =
        start_viewer_config_watch(config_directory.path(), startup_reading, incoming_sender)
            .expect("the watch starts");
    std::thread::sleep(koshi_link::config_watch::CONFIG_CHANGE_SETTLE_DURATION * 3);

    fs::write(
        config_directory.path().join("keybinding.kdl"),
        "version 2\nchord-timeout-ms 900\n",
    )
    .expect("the file is written");

    let Ok(Incoming::ConfigFilesRead(config_files_read)) =
        incoming_receiver.recv_timeout(READING_WAIT_LIMIT)
    else {
        panic!("the reading reaches the attach loop");
    };
    assert_eq!(
        config_files_read
            .viewer_config_reading
            .keybindings_config_reading,
        ConfigFileReading::Parsed(PartialKeybindingsConfig {
            chord_timeout_ms: Some(900),
            ..PartialKeybindingsConfig::default()
        })
    );
    assert_eq!(config_files_read.new_config_warnings, Vec::<String>::new());
}

#[test]
fn a_reloaded_reading_applies_live_settings_and_keeps_the_settings_this_attachment_started_with() {
    let mut client = build_test_client();
    client.apply_config_reading(crate::tests::build_viewer_config_reading(
        Some(PartialKoshiConfig {
            supports_image_protocols: Some(false),
            remote_link_timeout_ms: Some(20_000),
            ..build_app_config_layer(3, 60)
        }),
        None,
        None,
    ));

    apply_config_files_read(
        &mut client,
        build_config_files_read(
            crate::tests::build_viewer_config_reading(
                Some(PartialKoshiConfig {
                    supports_image_protocols: Some(true),
                    remote_link_timeout_ms: Some(5_000),
                    ..build_app_config_layer(7, 30)
                }),
                None,
                None,
            ),
            &[],
        ),
    );

    assert_eq!(client.get_client_config().mouse.scroll_line_count, 7);
    assert_eq!(client.get_client_config().max_frames_per_second, 60);
    assert!(!client.get_client_config().supports_image_protocols);
    assert_eq!(client.get_client_config().remote_link_timeout_ms, 20_000);
}

#[test]
fn a_refused_file_keeps_its_running_layer_and_posts_its_warning() {
    let mut client = build_test_client();
    let running_keybindings_config_layer = PartialKeybindingsConfig {
        chord_timeout_ms: Some(900),
        ..PartialKeybindingsConfig::default()
    };
    client.apply_config_reading(crate::tests::build_viewer_config_reading(
        Some(build_app_config_layer(3, 60)),
        None,
        Some(running_keybindings_config_layer),
    ));

    apply_config_files_read(
        &mut client,
        build_config_files_read(
            ViewerConfigReading {
                app_config_reading: ConfigFileReading::Refused,
                keybindings_config_reading: ConfigFileReading::Refused,
                ..ViewerConfigReading::default()
            },
            &["keybinding.kdl not applied (/home/user/.config/koshi/keybinding.kdl): line 2, column 1: unknown key"],
        ),
    );

    assert_eq!(client.get_client_config().mouse.scroll_line_count, 3);
    assert_eq!(client.get_client_config().keybindings.chord_timeout_ms, 900);
    assert_eq!(
        list_warning_texts(&client),
        vec![
            "keybinding.kdl not applied (/home/user/.config/koshi/keybinding.kdl): line 2, column \
             1: unknown key"
                .to_string()
        ]
    );
}

#[test]
fn an_absent_keybinding_file_puts_the_keymap_back_on_the_built_ins() {
    let mut client = build_test_client();
    client.apply_config_reading(crate::tests::build_viewer_config_reading(
        None,
        None,
        Some(PartialKeybindingsConfig {
            chord_timeout_ms: Some(900),
            ..PartialKeybindingsConfig::default()
        }),
    ));

    apply_config_files_read(
        &mut client,
        build_config_files_read(ViewerConfigReading::default(), &[]),
    );

    assert_eq!(
        client.get_client_config().keybindings.chord_timeout_ms,
        koshi_config::types::KeybindingsConfig::default().chord_timeout_ms
    );
    assert_eq!(client.config_layers.find_keybindings_config_layer(), None);
}

#[test]
fn a_keymap_refused_once_posts_its_warning_once_and_the_running_keymap_stays() {
    let mut client = build_test_client();
    let refused_reading = crate::tests::build_viewer_config_reading(
        None,
        None,
        Some(build_refused_keybindings_config_layer()),
    );

    apply_config_files_read(&mut client, build_config_files_read(refused_reading, &[]));
    apply_config_files_read(
        &mut client,
        build_config_files_read(
            crate::tests::build_viewer_config_reading(
                Some(build_app_config_layer(7, 60)),
                None,
                Some(build_refused_keybindings_config_layer()),
            ),
            &[],
        ),
    );

    assert_eq!(
        list_warning_texts(&client),
        vec![
            "keybinding.kdl was not applied: locked mode has no binding from `<C-l>` to \
             `core:unlock`; the unlock escape would be unreachable; `koshi keys conflicts` lists \
             every finding"
                .to_string()
        ]
    );
    assert_eq!(client.config_layers.find_keybindings_config_layer(), None);
    assert_eq!(client.get_client_config().mouse.scroll_line_count, 7);
    assert_eq!(
        client.apply_config_reading(crate::tests::build_viewer_config_reading(
            None,
            None,
            Some(build_refused_keybindings_config_layer()),
        )),
        None
    );
}

#[test]
fn a_change_that_leaves_keybinding_kdl_the_same_keeps_the_sequence_being_typed() {
    let mut client = build_test_client();
    let keybindings_config_layer = PartialKeybindingsConfig {
        chord_timeout_ms: Some(900),
        ..PartialKeybindingsConfig::default()
    };
    client.apply_config_reading(crate::tests::build_viewer_config_reading(
        None,
        None,
        Some(keybindings_config_layer.clone()),
    ));
    let pending_key_sequence = PendingKeySequence {
        sequence: KeySequence::from_first_and_rest(
            KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('p')),
            Vec::new(),
        ),
        ambiguity_deadline: None,
        continuation_hint_hidden_until: None,
        painted_input_pane_moved_by_others_count: 0,
    };
    client.pending_key_sequence = Some(pending_key_sequence.clone());

    apply_config_files_read(
        &mut client,
        build_config_files_read(
            crate::tests::build_viewer_config_reading(
                Some(build_app_config_layer(7, 60)),
                None,
                Some(keybindings_config_layer),
            ),
            &[],
        ),
    );

    assert_eq!(client.pending_key_sequence, Some(pending_key_sequence));
    assert_eq!(client.get_client_config().mouse.scroll_line_count, 7);
}

/// A `keybinding.kdl` layer that passes its conflict check: normal mode
/// binds `<A-z>` to `core:new-tab`.
fn build_applied_keybindings_config_layer() -> PartialKeybindingsConfig {
    parse_keybindings(
        Path::new("keybinding.kdl"),
        "version 2\nmode \"normal\" {\n    bind \"<A-z>\" \"core:new-tab\"\n}\n",
    )
    .expect("the keymap parses")
}

#[test]
fn a_reading_that_changes_a_layer_adds_one_to_the_config_revision_and_an_equal_or_refused_one_adds_none(
) {
    let mut client = build_test_client();
    assert_eq!(client.get_config_revision(), 0);

    apply_config_files_read(
        &mut client,
        build_config_files_read(
            crate::tests::build_viewer_config_reading(
                Some(build_app_config_layer(7, 60)),
                None,
                None,
            ),
            &[],
        ),
    );
    assert_eq!(client.get_config_revision(), 1);

    apply_config_files_read(
        &mut client,
        build_config_files_read(
            crate::tests::build_viewer_config_reading(
                Some(build_app_config_layer(7, 60)),
                None,
                None,
            ),
            &[],
        ),
    );
    assert_eq!(client.get_config_revision(), 1);

    apply_config_files_read(
        &mut client,
        build_config_files_read(
            crate::tests::build_viewer_config_reading(
                Some(build_app_config_layer(7, 60)),
                None,
                Some(build_refused_keybindings_config_layer()),
            ),
            &[],
        ),
    );
    assert_eq!(client.get_config_revision(), 1);
}

#[test]
fn a_keymap_reload_builds_the_rows_of_the_open_keybinding_hint_popup_again() {
    let mut client = build_test_client();
    client.open_keybinding_hint_popup(false);
    let content_before_reload = client.get_keybinding_hint_popup_content().cloned();

    apply_config_files_read(
        &mut client,
        build_config_files_read(
            crate::tests::build_viewer_config_reading(
                None,
                None,
                Some(build_applied_keybindings_config_layer()),
            ),
            &[],
        ),
    );
    let content_after_reload = client.get_keybinding_hint_popup_content().cloned();
    client.close_keybinding_hint_popup();
    client.open_keybinding_hint_popup(false);

    assert_ne!(content_after_reload, content_before_reload);
    assert_eq!(
        content_after_reload,
        client.get_keybinding_hint_popup_content().cloned()
    );
}

#[test]
fn a_keymap_refused_again_after_the_running_keymap_came_back_is_checked_again() {
    let mut client = build_test_client();
    let running_keybindings_config_layer = build_applied_keybindings_config_layer();
    let running_reading = crate::tests::build_viewer_config_reading(
        None,
        None,
        Some(running_keybindings_config_layer.clone()),
    );
    let refused_reading = crate::tests::build_viewer_config_reading(
        None,
        None,
        Some(build_refused_keybindings_config_layer()),
    );
    let _ = client.apply_config_reading(running_reading.clone());
    let first_refusal = client.apply_config_reading(refused_reading.clone());
    assert_eq!(
        first_refusal.as_ref().map(ConflictReport::get_verdict),
        Some(KeymapVerdict::Reject)
    );

    assert_eq!(client.apply_config_reading(running_reading), None);
    let second_refusal = client.apply_config_reading(refused_reading);

    assert_eq!(second_refusal, first_refusal);
    assert_eq!(
        client.config_layers.find_keybindings_config_layer(),
        Some(&running_keybindings_config_layer)
    );
}
