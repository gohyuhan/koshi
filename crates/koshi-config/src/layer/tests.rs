//! Tests for config layering: precedence, deep field-level merge, the
//! whole-value replace of collection fields, and the split that folds one
//! parsed layer onto the session and the viewer separately.

use std::collections::BTreeMap;
use std::path::PathBuf;

use koshi_core::geometry::Direction;
use koshi_core::key::{BindingModifierFlags, Key, KeyChord};

use super::*;
use crate::types::{AttentionConfig, FileTransferConfig, ModeBindings, ModeName, RgbColor};

#[test]
fn default_partial_config_preserves_server_and_client_defaults() {
    let merged_server_config =
        merge_server(ServerConfig::default(), vec![PartialKoshiConfig::default()]);
    assert_eq!(merged_server_config, ServerConfig::default());

    let merged_client_config =
        merge_client(ClientConfig::default(), vec![PartialKoshiConfig::default()]);
    assert_eq!(merged_client_config, ClientConfig::default());
}

#[test]
fn no_config_layers_preserve_server_and_client_base_configs() {
    assert_eq!(
        merge_server(ServerConfig::default(), vec![]),
        ServerConfig::default()
    );
    assert_eq!(
        merge_client(ClientConfig::default(), vec![]),
        ClientConfig::default()
    );
}

#[test]
fn beta_features_are_off_unless_the_file_turns_them_on() {
    let merged_server_config =
        merge_server(ServerConfig::default(), vec![PartialKoshiConfig::default()]);
    assert!(!merged_server_config.should_allow_beta_features);
}

#[test]
fn allow_beta_features_folds_onto_the_session_side_only() {
    let config_layer = PartialKoshiConfig {
        should_allow_beta_features: Some(true),
        ..Default::default()
    };

    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer.clone()]);
    assert_eq!(
        merged_server_config,
        ServerConfig {
            should_allow_beta_features: true,
            ..ServerConfig::default()
        }
    );

    // A viewer folds the same file and is untouched by it.
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer]);
    assert_eq!(merged_client_config, ClientConfig::default());
}

#[test]
fn a_higher_precedence_layer_can_turn_beta_features_back_off() {
    let user_layer = PartialKoshiConfig {
        should_allow_beta_features: Some(true),
        ..Default::default()
    };
    let session_layer = PartialKoshiConfig {
        should_allow_beta_features: Some(false),
        ..Default::default()
    };

    assert!(
        !merge_server(ServerConfig::default(), vec![user_layer, session_layer])
            .should_allow_beta_features
    );
}

#[test]
fn a_session_is_reachable_by_its_own_user_only_unless_the_file_opens_it() {
    // The built-in default: with no `koshi.kdl`, only the user who started a
    // session can reach it.
    let merged_server_config =
        merge_server(ServerConfig::default(), vec![PartialKoshiConfig::default()]);
    assert!(!merged_server_config.should_allow_other_users);
    assert_eq!(merged_server_config.shared_sessions_directory, None);
}

#[test]
fn allow_other_users_folds_onto_the_session_side_only() {
    let config_layer = PartialKoshiConfig {
        should_allow_other_users: Some(true),
        ..Default::default()
    };

    // The session side takes the value.
    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer.clone()]);
    assert_eq!(
        merged_server_config,
        ServerConfig {
            should_allow_other_users: true,
            ..ServerConfig::default()
        }
    );

    // A viewer folds the same file and is untouched by it.
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer]);
    assert_eq!(merged_client_config, ClientConfig::default());
}

#[test]
fn a_higher_precedence_layer_can_shut_other_users_back_out() {
    let user_layer = PartialKoshiConfig {
        should_allow_other_users: Some(true),
        ..Default::default()
    };
    let session_layer = PartialKoshiConfig {
        should_allow_other_users: Some(false),
        ..Default::default()
    };

    assert!(
        !merge_server(ServerConfig::default(), vec![user_layer, session_layer])
            .should_allow_other_users
    );
}

#[test]
fn pane_clipboard_writes_are_on_with_an_eight_mebibyte_limit_unless_the_file_changes_them() {
    assert_eq!(
        merge_server(ServerConfig::default(), vec![PartialKoshiConfig::default()])
            .pane_clipboard_writes,
        PaneClipboardWriteConfig {
            should_allow_writes: true,
            maximum_copy_byte_count: 8_388_608,
        }
    );
}

#[test]
fn pane_clipboard_writes_fold_onto_the_session_side_only() {
    let config_layer = PartialKoshiConfig {
        pane_clipboard_writes: Some(PartialPaneClipboardWriteConfig {
            should_allow_writes: Some(true),
            maximum_copy_byte_count: Some(1024),
        }),
        ..Default::default()
    };

    assert_eq!(
        merge_server(ServerConfig::default(), vec![config_layer.clone()]),
        ServerConfig {
            pane_clipboard_writes: PaneClipboardWriteConfig {
                should_allow_writes: true,
                maximum_copy_byte_count: 1024,
            },
            ..ServerConfig::default()
        }
    );
    assert_eq!(
        merge_client(ClientConfig::default(), vec![config_layer]),
        ClientConfig::default()
    );
}

#[test]
fn a_higher_precedence_layer_overrides_each_pane_clipboard_write_field_on_its_own() {
    let user_layer = PartialKoshiConfig {
        pane_clipboard_writes: Some(PartialPaneClipboardWriteConfig {
            should_allow_writes: Some(true),
            maximum_copy_byte_count: Some(1024),
        }),
        ..Default::default()
    };
    let session_layer = PartialKoshiConfig {
        pane_clipboard_writes: Some(PartialPaneClipboardWriteConfig {
            should_allow_writes: Some(false),
            maximum_copy_byte_count: None,
        }),
        ..Default::default()
    };

    assert_eq!(
        merge_server(ServerConfig::default(), vec![user_layer, session_layer])
            .pane_clipboard_writes,
        PaneClipboardWriteConfig {
            should_allow_writes: false,
            maximum_copy_byte_count: 1024,
        }
    );
}

#[test]
fn attention_folds_onto_the_session_side_one_key_at_a_time() {
    let user_layer = PartialKoshiConfig {
        attention: Some(PartialAttentionConfig {
            should_raise_for_bell: Some(false),
            should_raise_for_notify: Some(false),
            should_raise_for_command_finished: None,
            should_raise_for_program_blocked: Some(false),
            should_raise_for_program_done: None,
            should_raise_for_program_failed: None,
        }),
        ..Default::default()
    };
    let session_layer = PartialKoshiConfig {
        attention: Some(PartialAttentionConfig {
            should_raise_for_bell: None,
            should_raise_for_notify: Some(true),
            should_raise_for_command_finished: None,
            should_raise_for_program_blocked: None,
            should_raise_for_program_done: Some(false),
            should_raise_for_program_failed: None,
        }),
        ..Default::default()
    };

    assert_eq!(
        merge_server(
            ServerConfig::default(),
            vec![user_layer.clone(), session_layer]
        ),
        ServerConfig {
            attention: AttentionConfig {
                should_raise_for_bell: false,
                should_raise_for_notify: true,
                should_raise_for_command_finished: true,
                should_raise_for_program_blocked: false,
                should_raise_for_program_done: false,
                should_raise_for_program_failed: true,
            },
            ..ServerConfig::default()
        }
    );
    assert_eq!(
        merge_client(ClientConfig::default(), vec![user_layer]),
        ClientConfig::default()
    );
}

#[test]
fn a_higher_precedence_layer_wins_on_the_shared_sessions_directory() {
    let user_layer = PartialKoshiConfig {
        shared_sessions_directory: Some(Some(PathBuf::from("/var/run/koshi"))),
        ..Default::default()
    };
    let session_layer = PartialKoshiConfig {
        shared_sessions_directory: Some(Some(PathBuf::from("/tmp/koshi"))),
        ..Default::default()
    };

    let merged_server_config = merge_server(
        ServerConfig::default(),
        vec![user_layer.clone(), session_layer],
    );
    assert_eq!(
        merged_server_config.shared_sessions_directory,
        Some(PathBuf::from("/tmp/koshi"))
    );

    // A viewer folds the same file and is untouched by it.
    let merged_client_config = merge_client(ClientConfig::default(), vec![user_layer]);
    assert_eq!(merged_client_config, ClientConfig::default());
}

#[test]
fn remote_listen_is_unset_without_a_configured_address() {
    // The built-in default: with no `koshi.kdl`, no listen address is set.
    let merged_server_config =
        merge_server(ServerConfig::default(), vec![PartialKoshiConfig::default()]);
    assert_eq!(merged_server_config.remote_listen_address, None);
}

#[test]
fn remote_listen_folds_onto_the_session_side_only() {
    let config_layer = PartialKoshiConfig {
        remote_listen_address: Some(Some(SocketAddr::from(([127, 0, 0, 1], 7654)))),
        ..Default::default()
    };

    // The session side takes the address.
    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer.clone()]);
    assert_eq!(
        merged_server_config,
        ServerConfig {
            remote_listen_address: Some(SocketAddr::from(([127, 0, 0, 1], 7654))),
            ..ServerConfig::default()
        }
    );

    // A viewer folds the same file and is untouched by it.
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer]);
    assert_eq!(merged_client_config, ClientConfig::default());
}

#[test]
fn a_higher_precedence_layer_wins_on_the_listen_address() {
    let user_layer = PartialKoshiConfig {
        remote_listen_address: Some(Some(SocketAddr::from(([127, 0, 0, 1], 7654)))),
        ..Default::default()
    };
    let session_layer = PartialKoshiConfig {
        remote_listen_address: Some(Some(SocketAddr::from(([0, 0, 0, 0], 9000)))),
        ..Default::default()
    };

    let merged_server_config =
        merge_server(ServerConfig::default(), vec![user_layer, session_layer]);
    assert_eq!(
        merged_server_config.remote_listen_address,
        Some(SocketAddr::from(([0, 0, 0, 0], 9000)))
    );
}

#[test]
fn a_session_stays_open_unless_the_file_closes_it() {
    // The built-in default: with no `koshi.kdl`, a session stays open after
    // its last client leaves.
    let merged_server_config =
        merge_server(ServerConfig::default(), vec![PartialKoshiConfig::default()]);
    assert!(!merged_server_config.should_auto_close_session);
}

#[test]
fn auto_close_session_folds_onto_the_session_side_only() {
    let config_layer = PartialKoshiConfig {
        should_auto_close_session: Some(true),
        ..Default::default()
    };

    // The session side takes the value.
    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer.clone()]);
    assert_eq!(
        merged_server_config,
        ServerConfig {
            should_auto_close_session: true,
            ..ServerConfig::default()
        }
    );

    // A viewer folds the same file and is untouched by it.
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer]);
    assert_eq!(merged_client_config, ClientConfig::default());
}

#[test]
fn scrollback_line_count_override_keeps_byte_count_default() {
    let config_layer = PartialKoshiConfig {
        scrollback: Some(PartialScrollbackConfig {
            maximum_line_count: Some(5_000),
            maximum_byte_count: None,
            should_scroll_to_input: None,
        }),
        ..Default::default()
    };
    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer]);

    assert_eq!(merged_server_config.scrollback.maximum_line_count, 5_000);
    // `maximum_byte_count` keeps its default.
    assert_eq!(
        merged_server_config.scrollback.maximum_byte_count,
        32 * 1024 * 1024
    );
}

#[test]
fn higher_precedence_layer_sets_scrollback_line_count() {
    let user_layer = PartialKoshiConfig {
        scrollback: Some(PartialScrollbackConfig {
            maximum_line_count: Some(5_000),
            maximum_byte_count: None,
            should_scroll_to_input: None,
        }),
        ..Default::default()
    };
    let session_layer = PartialKoshiConfig {
        scrollback: Some(PartialScrollbackConfig {
            maximum_line_count: Some(20_000),
            maximum_byte_count: None,
            should_scroll_to_input: None,
        }),
        ..Default::default()
    };
    let merged_server_config =
        merge_server(ServerConfig::default(), vec![user_layer, session_layer]);

    assert_eq!(merged_server_config.scrollback.maximum_line_count, 20_000);
    assert_eq!(
        merged_server_config.scrollback.maximum_byte_count,
        32 * 1024 * 1024
    );
}

#[test]
fn unset_higher_precedence_layer_keeps_middle_scrollback_line_count() {
    // The base, a middle layer that sets `scrollback.maximum_line_count`, and
    // a highest layer that sets only `pane`. The field keeps the middle
    // layer's value.
    let middle_precedence_layer = PartialKoshiConfig {
        scrollback: Some(PartialScrollbackConfig {
            maximum_line_count: Some(7_000),
            maximum_byte_count: None,
            should_scroll_to_input: None,
        }),
        ..Default::default()
    };
    let highest_precedence_layer = PartialKoshiConfig {
        pane: Some(PartialPaneConfig {
            minimum_column_count: Some(3),
            minimum_row_count: None,
            gap_cell_count: None,
        }),
        ..Default::default()
    };
    let merged_server_config = merge_server(
        ServerConfig::default(),
        vec![middle_precedence_layer, highest_precedence_layer],
    );

    assert_eq!(merged_server_config.scrollback.maximum_line_count, 7_000);
    assert_eq!(merged_server_config.pane.minimum_column_count, 3);
}

#[test]
fn pane_and_mouse_sections_from_separate_layers_combine() {
    let user_layer = PartialKoshiConfig {
        pane: Some(PartialPaneConfig {
            minimum_column_count: Some(10),
            minimum_row_count: None,
            gap_cell_count: None,
        }),
        ..Default::default()
    };
    let session_layer = PartialKoshiConfig {
        mouse: Some(PartialMouseConfig {
            scroll_line_count: Some(7),
            ..Default::default()
        }),
        ..Default::default()
    };
    let config_layers = vec![user_layer, session_layer];
    let merged_server_config = merge_server(ServerConfig::default(), config_layers.clone());
    let merged_client_config = merge_client(ClientConfig::default(), config_layers);

    assert_eq!(merged_server_config.pane.minimum_column_count, 10);
    assert_eq!(merged_server_config.pane.minimum_row_count, 1);
    assert_eq!(merged_client_config.mouse.scroll_line_count, 7);
    assert!(merged_client_config.mouse.can_resize_pane_border);
}

#[test]
fn a_layer_that_sets_the_pane_gap_overrides_the_default() {
    let config_layer = PartialKoshiConfig {
        pane: Some(PartialPaneConfig {
            minimum_column_count: None,
            minimum_row_count: None,
            gap_cell_count: Some(3),
        }),
        ..Default::default()
    };
    let merged_with_layer = merge_server(ServerConfig::default(), vec![config_layer]);
    let merged_without_layer = merge_server(ServerConfig::default(), Vec::new());

    assert_eq!(merged_with_layer.pane.gap_cell_count, 3);
    assert_eq!(merged_without_layer.pane.gap_cell_count, 0);
}

#[test]
fn copy_whitespace_and_terminal_type_overrides_keep_siblings() {
    let config_layer = PartialKoshiConfig {
        copy: Some(PartialCopyConfig {
            should_trim_trailing_whitespace: Some(false),
        }),
        terminal: Some(PartialTerminalConfig {
            term: Some("screen-256color".to_string()),
            colorterm: None,
            default_shell: None,
            extended_keys_mode: None,
        }),
        ..Default::default()
    };
    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer.clone()]);
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer]);

    assert_eq!(
        merged_client_config,
        ClientConfig {
            copy: CopyConfig {
                should_trim_trailing_whitespace: false,
            },
            ..ClientConfig::default()
        }
    );
    assert_eq!(
        merged_server_config,
        ServerConfig {
            terminal: TerminalConfig {
                term: "screen-256color".to_string(),
                ..ServerConfig::default().terminal
            },
            ..ServerConfig::default()
        }
    );
}

#[test]
fn terminal_default_shell_override_sets_shell_path() {
    let config_layer = PartialKoshiConfig {
        terminal: Some(PartialTerminalConfig {
            term: None,
            colorterm: None,
            default_shell: Some(Some("/bin/zsh".to_string())),
            extended_keys_mode: None,
        }),
        ..Default::default()
    };
    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer]);
    assert_eq!(
        merged_server_config.terminal.default_shell,
        Some("/bin/zsh".to_string())
    );
}

#[test]
fn new_pane_direction_layer_overrides_default() {
    let config_layer = PartialKoshiConfig {
        layout: Some(PartialLayoutDefaults {
            new_pane_direction: Some(Direction::Down),
        }),
        ..Default::default()
    };
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer]);

    assert_eq!(
        merged_client_config.layout.new_pane_direction,
        Direction::Down
    );
}

#[test]
fn theme_accent_override_keeps_other_color_roles() {
    let overridden_accent_color = RgbColor::from_channels(0xff, 0x00, 0x00);
    let config_layer = PartialKoshiConfig {
        theme: Some(PartialThemeConfig {
            theme_name: None,
            colors: Some(PartialColorPalette {
                accent: Some(overridden_accent_color),
                ..Default::default()
            }),
        }),
        ..Default::default()
    };
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer]);

    let default_theme = ClientConfig::default().theme;
    assert_eq!(
        merged_client_config.theme,
        ThemeConfig {
            colors: ColorPalette {
                accent: overridden_accent_color,
                ..default_theme.colors
            },
            ..default_theme
        }
    );
}

#[test]
fn logging_override_sets_enabled_level_format_and_max_log_file_size() {
    let config_layer = PartialKoshiConfig {
        logging: Some(PartialLoggingConfig {
            is_enabled: Some(true),
            log_level: Some(LogLevel::Error),
            log_format: Some(LogFormat::Json),
            max_log_file_size_in_mb: Some(16),
        }),
        ..Default::default()
    };
    // Logging is process-local: both sides read the same section, each for its
    // own log file.
    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer.clone()]);
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer]);

    assert!(merged_server_config.logging.is_enabled);
    assert_eq!(merged_server_config.logging.log_level, LogLevel::Error);
    assert_eq!(merged_server_config.logging.log_format, LogFormat::Json);
    assert_eq!(merged_server_config.logging.max_log_file_size_in_mb, 16);
    assert!(merged_client_config.logging.is_enabled);
    assert_eq!(merged_client_config.logging.log_level, LogLevel::Error);
    assert_eq!(merged_client_config.logging.log_format, LogFormat::Json);
    assert_eq!(merged_client_config.logging.max_log_file_size_in_mb, 16);

    // An absent logging section leaves the defaults (disabled, warning, pretty, 4 MiB).
    let default_server_config =
        merge_server(ServerConfig::default(), vec![PartialKoshiConfig::default()]);
    assert!(!default_server_config.logging.is_enabled);
    assert_eq!(default_server_config.logging.log_level, LogLevel::Warning);
    assert_eq!(default_server_config.logging.log_format, LogFormat::Pretty);
    assert_eq!(default_server_config.logging.max_log_file_size_in_mb, 4);
}

#[test]
fn partial_logging_config_keeps_unset_fields_at_defaults() {
    // The startup accessor: an absent section yields the built-in defaults, a
    // present one applies only its set fields and keeps the defaults for the rest.
    let empty_partial_config = PartialKoshiConfig::default();
    assert_eq!(
        empty_partial_config.get_logging_config(),
        LoggingConfig::default()
    );

    let partial_logging_config = PartialKoshiConfig {
        logging: Some(PartialLoggingConfig {
            is_enabled: Some(true),
            log_level: Some(LogLevel::Info),
            log_format: None,
            max_log_file_size_in_mb: None,
        }),
        ..Default::default()
    };
    let resolved_logging_config = partial_logging_config.get_logging_config();
    assert!(resolved_logging_config.is_enabled);
    assert_eq!(resolved_logging_config.log_level, LogLevel::Info);
    assert_eq!(
        resolved_logging_config.log_format,
        LogFormat::Pretty,
        "unset field keeps the default"
    );
    assert_eq!(
        resolved_logging_config.max_log_file_size_in_mb, 4,
        "unset field keeps the default"
    );
}

#[test]
fn keybinding_mode_bindings_replace_base_modes_wholesale() {
    let mut client_config = ClientConfig::default();
    client_config
        .keybindings
        .mode_bindings_by_name
        .insert(ModeName::from_text("normal"), ModeBindings::default());

    let mut replacement_mode_bindings = BTreeMap::new();
    replacement_mode_bindings.insert(ModeName::from_text("resize"), ModeBindings::default());
    let config_layer = PartialKoshiConfig {
        keybindings: Some(PartialKeybindingsConfig {
            mode_bindings_by_name: Some(replacement_mode_bindings.clone()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let merged_client_config = merge_client(client_config, vec![config_layer]);

    // The whole map is replaced: the base's "normal" entry is gone.
    assert_eq!(
        merged_client_config.keybindings.mode_bindings_by_name,
        replacement_mode_bindings
    );
}

#[test]
fn unlock_alternative_key_chord_can_be_set_and_cleared() {
    let alternative_unlock_key_chord =
        KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('u'));
    let set_unlock_key_chord_layer = PartialKoshiConfig {
        keybindings: Some(PartialKeybindingsConfig {
            unlock_alternative: Some(Some(alternative_unlock_key_chord)),
            ..Default::default()
        }),
        ..Default::default()
    };
    let merged_client_config =
        merge_client(ClientConfig::default(), vec![set_unlock_key_chord_layer]);
    assert_eq!(
        merged_client_config.keybindings.unlock_alternative,
        Some(alternative_unlock_key_chord)
    );

    // A higher-precedence layer can set the value back to "keep the built-in unlock key".
    let clear_unlock_key_chord_layer = PartialKoshiConfig {
        keybindings: Some(PartialKeybindingsConfig {
            unlock_alternative: Some(None),
            ..Default::default()
        }),
        ..Default::default()
    };
    let cleared_client_config =
        merge_client(merged_client_config, vec![clear_unlock_key_chord_layer]);
    assert_eq!(cleared_client_config.keybindings.unlock_alternative, None);

    // A layer that leaves the field unset keeps the base value, `None`.
    assert_eq!(
        merge_client(ClientConfig::default(), vec![PartialKoshiConfig::default()])
            .keybindings
            .unlock_alternative,
        None
    );
}

#[test]
fn keybinding_leader_override_keeps_timing_defaults() {
    let config_layer = PartialKoshiConfig {
        keybindings: Some(PartialKeybindingsConfig {
            leader: Some(Leader::Modifiers(BindingModifierFlags::ALT)),
            ..Default::default()
        }),
        ..Default::default()
    };
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer]);

    assert_eq!(
        merged_client_config.keybindings,
        KeybindingsConfig {
            leader: Leader::Modifiers(BindingModifierFlags::ALT),
            ..KeybindingsConfig::default()
        }
    );
}

#[test]
fn the_scrollback_section_splits_its_caps_from_its_follow_behavior() {
    // One `scrollback` block in the file, read by both sides: the caps bound
    // the buffer the session owns, `scroll-on-input` is the viewer's own
    // follow behavior.
    let config_layer = PartialKoshiConfig {
        scrollback: Some(PartialScrollbackConfig {
            maximum_line_count: Some(500),
            maximum_byte_count: Some(1_024),
            should_scroll_to_input: Some(false),
        }),
        ..Default::default()
    };
    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer.clone()]);
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer]);

    assert_eq!(merged_server_config.scrollback.maximum_line_count, 500);
    assert_eq!(merged_server_config.scrollback.maximum_byte_count, 1_024);
    assert!(!merged_client_config.scrollback.should_scroll_to_input);
}

#[test]
fn each_side_folds_only_its_own_sections() {
    // One layer carrying both sides' sections folds each onto only its own
    // side: a viewer cannot set the shell a session spawns, and a session
    // cannot set a viewer's colors.
    let config_layer = PartialKoshiConfig {
        terminal: Some(PartialTerminalConfig {
            term: None,
            colorterm: None,
            default_shell: Some(Some("/bin/fish".to_string())),
            extended_keys_mode: None,
        }),
        theme: Some(PartialThemeConfig {
            theme_name: Some("midnight".to_string()),
            colors: None,
        }),
        ..Default::default()
    };
    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer.clone()]);
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer]);

    // Each side took its own section.
    assert_eq!(
        merged_server_config.terminal.default_shell,
        Some("/bin/fish".to_string())
    );
    assert_eq!(merged_client_config.theme.theme_name, "midnight");

    // Neither side's untouched fields moved: the other side's section did not
    // leak in, and the section it does own kept its defaults elsewhere.
    assert_eq!(merged_server_config.terminal.term, "xterm-256color");
    assert_eq!(merged_server_config.terminal.colorterm, "truecolor");
    assert_eq!(
        merged_client_config.theme.colors,
        ClientConfig::default().theme.colors
    );
}

#[test]
fn config_layers_from_no_files_is_the_empty_default() {
    assert_eq!(
        ConfigLayers::from_config_file_layers(None, None, None),
        ConfigLayers::default()
    );
    assert_eq!(
        ConfigLayers::default().resolve_effective_client_config(),
        ClientConfig::default()
    );
}

#[test]
fn config_layers_drop_the_app_layers_theme_and_keybinding_sections() {
    // The app layer's theme and keybinding sections are dropped. With no
    // theme file and no `keybinding.kdl`, the palette and bindings stay built
    // in.
    let config_layers = ConfigLayers::from_config_file_layers(
        Some(PartialKoshiConfig {
            theme: Some(PartialThemeConfig {
                theme_name: Some("smuggled".to_string()),
                colors: Some(PartialColorPalette {
                    accent: Some(RgbColor::from_channels(1, 2, 3)),
                    ..PartialColorPalette::default()
                }),
            }),
            keybindings: Some(PartialKeybindingsConfig {
                maximum_chord_depth: Some(0),
                ..PartialKeybindingsConfig::default()
            }),
            layout: Some(PartialLayoutDefaults {
                new_pane_direction: Some(Direction::Down),
            }),
            ..PartialKoshiConfig::default()
        }),
        None,
        None,
    );

    let merged_client_config = config_layers.resolve_effective_client_config();
    assert_eq!(merged_client_config.theme, ClientConfig::default().theme);
    assert_eq!(
        merged_client_config.keybindings,
        ClientConfig::default().keybindings
    );
    // Its own sections still apply.
    assert_eq!(
        merged_client_config.layout.new_pane_direction,
        Direction::Down
    );
}

#[test]
fn config_layers_let_the_theme_and_keybinding_files_win_over_the_app_layer() {
    let config_layers = ConfigLayers::from_config_file_layers(
        Some(PartialKoshiConfig {
            layout: Some(PartialLayoutDefaults {
                new_pane_direction: Some(Direction::Down),
            }),
            ..PartialKoshiConfig::default()
        }),
        Some(PartialThemeConfig {
            theme_name: Some("ocean".to_string()),
            colors: None,
        }),
        Some(PartialKeybindingsConfig {
            maximum_chord_depth: Some(4),
            ..PartialKeybindingsConfig::default()
        }),
    );

    let merged_client_config = config_layers.resolve_effective_client_config();
    assert_eq!(
        merged_client_config.layout.new_pane_direction,
        Direction::Down
    );
    assert_eq!(merged_client_config.theme.theme_name, "ocean");
    assert_eq!(merged_client_config.keybindings.maximum_chord_depth, 4);
}

#[test]
fn update_overrides_fold_onto_the_viewer_side_only() {
    let config_layer = PartialKoshiConfig {
        update: Some(PartialUpdateConfig {
            should_auto_check_for_updates: Some(false),
            check_interval_days: Some(30),
            should_allow_prerelease_updates: Some(true),
        }),
        ..Default::default()
    };

    // The viewer side takes the section.
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer.clone()]);
    assert!(!merged_client_config.update.should_auto_check_for_updates);
    assert_eq!(merged_client_config.update.check_interval_days, 30);
    assert!(merged_client_config.update.should_allow_prerelease_updates);

    // A session folds the same file and is untouched by it.
    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer]);
    assert_eq!(merged_server_config, ServerConfig::default());
}

#[test]
fn an_update_layer_keeps_the_fields_it_leaves_unset() {
    let config_layer = PartialKoshiConfig {
        update: Some(PartialUpdateConfig {
            check_interval_days: Some(1),
            ..Default::default()
        }),
        ..Default::default()
    };
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer]);

    assert_eq!(merged_client_config.update.check_interval_days, 1);
    assert!(merged_client_config.update.should_auto_check_for_updates); // default kept
    assert!(!merged_client_config.update.should_allow_prerelease_updates); // default kept
}

#[test]
fn remote_link_timeout_folds_onto_the_viewer_side_only() {
    let config_layer = PartialKoshiConfig {
        remote_link_timeout_ms: Some(90_000),
        ..Default::default()
    };

    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer.clone()]);
    assert_eq!(
        merged_client_config,
        ClientConfig {
            remote_link_timeout_ms: 90_000,
            ..ClientConfig::default()
        }
    );

    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer]);
    assert_eq!(merged_server_config, ServerConfig::default());
}

#[test]
fn max_frames_per_second_folds_onto_the_viewer_side_only() {
    let config_layer = PartialKoshiConfig {
        max_frames_per_second: Some(120),
        ..Default::default()
    };

    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer.clone()]);
    assert_eq!(
        merged_client_config,
        ClientConfig {
            max_frames_per_second: 120,
            ..ClientConfig::default()
        }
    );

    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer]);
    assert_eq!(merged_server_config, ServerConfig::default());
}

#[test]
fn local_echo_folds_onto_the_viewer_side_only() {
    let config_layer = PartialKoshiConfig {
        local_echo: Some(LocalEchoMode::Never),
        ..Default::default()
    };

    assert_eq!(
        merge_client(ClientConfig::default(), vec![config_layer.clone()]),
        ClientConfig {
            local_echo: LocalEchoMode::Never,
            ..ClientConfig::default()
        }
    );
    assert_eq!(
        merge_server(ServerConfig::default(), vec![config_layer]),
        ServerConfig::default()
    );
}

#[test]
fn remote_reconnect_folds_onto_the_viewer_side_only() {
    // The built-in default: with no `koshi.kdl`, a viewer reconnects by
    // itself.
    assert!(ClientConfig::default().should_reconnect_remote_session);

    let config_layer = PartialKoshiConfig {
        should_reconnect_remote_session: Some(false),
        ..Default::default()
    };

    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer.clone()]);
    assert_eq!(
        merged_client_config,
        ClientConfig {
            should_reconnect_remote_session: false,
            ..ClientConfig::default()
        }
    );

    // A session folds the same file and is untouched by it.
    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer]);
    assert_eq!(merged_server_config, ServerConfig::default());
}

#[test]
fn image_support_folds_onto_the_viewer_side_only() {
    assert!(ClientConfig::default().supports_image_protocols);

    let config_layer = PartialKoshiConfig {
        supports_image_protocols: Some(false),
        ..Default::default()
    };
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer.clone()]);
    assert!(!merged_client_config.supports_image_protocols);

    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer]);
    assert_eq!(merged_server_config, ServerConfig::default());
}

#[test]
fn stay_in_pane_placement_mode_after_placement_folds_onto_the_viewer_side_only() {
    assert!(ClientConfig::default().should_stay_in_pane_placement_mode_after_placement);

    let config_layer = PartialKoshiConfig {
        should_stay_in_pane_placement_mode_after_placement: Some(false),
        ..Default::default()
    };
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer.clone()]);
    assert!(!merged_client_config.should_stay_in_pane_placement_mode_after_placement);

    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer]);
    assert_eq!(merged_server_config, ServerConfig::default());
}

#[test]
fn reduced_motion_folds_onto_the_viewer_side_only() {
    assert!(!ClientConfig::default().should_reduce_motion);

    let config_layer = PartialKoshiConfig {
        should_reduce_motion: Some(true),
        ..Default::default()
    };
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer.clone()]);
    assert!(merged_client_config.should_reduce_motion);

    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer]);
    assert_eq!(merged_server_config, ServerConfig::default());
}

#[test]
fn mouse_overrides_fold_onto_the_viewer_side_only() {
    let config_layer = PartialKoshiConfig {
        mouse: Some(PartialMouseConfig {
            can_resize_pane_border: Some(false),
            scroll_line_count: Some(9),
            wheel_scroll: Some(WheelScroll::Ignore),
        }),
        ..Default::default()
    };

    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer.clone()]);
    assert!(!merged_client_config.mouse.can_resize_pane_border);
    assert_eq!(merged_client_config.mouse.scroll_line_count, 9);
    assert_eq!(merged_client_config.mouse.wheel_scroll, WheelScroll::Ignore);

    // A session folds the same file and is untouched by it.
    let merged_server_config = merge_server(ServerConfig::default(), vec![config_layer]);
    assert_eq!(merged_server_config, ServerConfig::default());
}

#[test]
fn keybinding_timing_overrides_leave_the_bindings_alone() {
    let config_layer = PartialKoshiConfig {
        keybindings: Some(PartialKeybindingsConfig {
            chord_timeout_ms: Some(1_200),
            which_key_delay_ms: Some(50),
            maximum_chord_depth: Some(7),
            ..Default::default()
        }),
        ..Default::default()
    };
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer]);

    assert_eq!(merged_client_config.keybindings.chord_timeout_ms, 1_200);
    assert_eq!(merged_client_config.keybindings.which_key_delay_ms, 50);
    assert_eq!(merged_client_config.keybindings.maximum_chord_depth, 7);
    assert_eq!(
        merged_client_config.keybindings.mode_bindings_by_name,
        ClientConfig::default().keybindings.mode_bindings_by_name
    );
    assert_eq!(
        merged_client_config.keybindings.leader,
        ClientConfig::default().keybindings.leader
    );
}

#[test]
fn every_color_role_can_be_overridden() {
    let palette_color = RgbColor::from_channels(0x0a, 0x0b, 0x0c);
    let config_layer = PartialKoshiConfig {
        theme: Some(PartialThemeConfig {
            theme_name: None,
            colors: Some(PartialColorPalette {
                ramp_start: Some(palette_color),
                ramp_end: Some(palette_color),
                on_ramp: Some(palette_color),
                on_ramp_dim: Some(palette_color),
                accent: Some(palette_color),
                on_accent: Some(palette_color),
                border_focused: Some(palette_color),
                border_unfocused: Some(palette_color),
                border_hover: Some(palette_color),
                border_attention: Some(palette_color),
                stack_header_fg: Some(palette_color),
                stack_header_bg: Some(palette_color),
                letterbox: Some(palette_color),
                bar_bg: Some(palette_color),
            }),
        }),
        ..Default::default()
    };
    let merged_client_config = merge_client(ClientConfig::default(), vec![config_layer]);

    assert_eq!(
        merged_client_config.theme.colors,
        ColorPalette {
            ramp_start: palette_color,
            ramp_end: palette_color,
            on_ramp: palette_color,
            on_ramp_dim: palette_color,
            accent: palette_color,
            on_accent: palette_color,
            border_focused: palette_color,
            border_unfocused: palette_color,
            border_hover: palette_color,
            border_attention: palette_color,
            stack_header_fg: palette_color,
            stack_header_bg: palette_color,
            letterbox: palette_color,
            bar_bg: palette_color,
        }
    );
}

#[test]
fn a_higher_precedence_layer_can_clear_the_listen_address() {
    let user_layer = PartialKoshiConfig {
        remote_listen_address: Some(Some(SocketAddr::from(([127, 0, 0, 1], 7654)))),
        ..Default::default()
    };
    let session_layer = PartialKoshiConfig {
        remote_listen_address: Some(None),
        ..Default::default()
    };

    let merged_server_config =
        merge_server(ServerConfig::default(), vec![user_layer, session_layer]);
    assert_eq!(merged_server_config.remote_listen_address, None);
}

#[test]
fn a_higher_precedence_layer_can_clear_the_shared_sessions_directory() {
    let user_layer = PartialKoshiConfig {
        shared_sessions_directory: Some(Some(PathBuf::from("/var/run/koshi"))),
        ..Default::default()
    };
    let session_layer = PartialKoshiConfig {
        shared_sessions_directory: Some(None),
        ..Default::default()
    };

    let merged_server_config =
        merge_server(ServerConfig::default(), vec![user_layer, session_layer]);
    assert_eq!(merged_server_config.shared_sessions_directory, None);
}

#[test]
fn a_higher_precedence_layer_can_clear_the_default_shell() {
    let user_layer = PartialKoshiConfig {
        terminal: Some(PartialTerminalConfig {
            term: None,
            colorterm: None,
            default_shell: Some(Some("/bin/zsh".to_string())),
            extended_keys_mode: None,
        }),
        ..Default::default()
    };
    let session_layer = PartialKoshiConfig {
        terminal: Some(PartialTerminalConfig {
            term: None,
            colorterm: None,
            default_shell: Some(None),
            extended_keys_mode: None,
        }),
        ..Default::default()
    };

    let merged_server_config =
        merge_server(ServerConfig::default(), vec![user_layer, session_layer]);
    assert_eq!(merged_server_config.terminal.default_shell, None);
    assert_eq!(merged_server_config.terminal.term, "xterm-256color"); // sibling untouched
}

#[test]
fn a_skipped_notifications_value_keeps_the_lower_layers_value() {
    let user_layer = PartialKoshiConfig {
        notifications: Some(PartialNotificationConfig {
            should_show_toasts: Some(false),
            should_ring_attention_bell: Some(false),
            should_show_system_notifications: None,
            toast_position: Some(ToastPosition::BottomRight),
            toast_duration_ms: Some(5_000),
        }),
        ..Default::default()
    };
    let session_layer = PartialKoshiConfig {
        notifications: Some(PartialNotificationConfig {
            should_show_toasts: None,
            should_ring_attention_bell: None,
            should_show_system_notifications: None,
            toast_position: Some(ToastPosition::TopLeft),
            toast_duration_ms: None,
        }),
        ..Default::default()
    };
    let merged_client_config =
        merge_client(ClientConfig::default(), vec![user_layer, session_layer]);

    assert_eq!(
        merged_client_config.notifications,
        NotificationConfig {
            should_show_toasts: false,
            should_ring_attention_bell: false,
            should_show_system_notifications: false,
            toast_position: ToastPosition::TopLeft,
            toast_duration_ms: 5_000,
        }
    );
    let merged_server_config = merge_server(
        ServerConfig::default(),
        vec![PartialKoshiConfig {
            notifications: Some(PartialNotificationConfig {
                should_show_toasts: Some(false),
                should_ring_attention_bell: Some(false),
                should_show_system_notifications: None,
                toast_position: None,
                toast_duration_ms: None,
            }),
            ..Default::default()
        }],
    );
    assert_eq!(merged_server_config, ServerConfig::default());
}

#[test]
fn file_transfer_folds_its_viewer_keys_onto_the_viewer_and_its_cleanup_onto_the_session() {
    let app_layer = PartialKoshiConfig {
        file_transfer: Some(PartialFileTransferConfig {
            should_ask_before_upload: Some(true),
            should_ask_before_download: None,
            download_directory: Some(PathBuf::from("/home/user/Downloads")),
            upload_cleanup_days: Some(None),
        }),
        ..Default::default()
    };

    assert_eq!(
        merge_server(ServerConfig::default(), vec![app_layer.clone()]),
        ServerConfig {
            upload_cleanup_days: None,
            ..ServerConfig::default()
        }
    );
    assert_eq!(
        merge_client(ClientConfig::default(), vec![app_layer]),
        ClientConfig {
            file_transfer: FileTransferConfig {
                should_ask_before_upload: true,
                should_ask_before_download: true,
                download_directory: Some(PathBuf::from("/home/user/Downloads")),
            },
            ..ClientConfig::default()
        }
    );
}

#[test]
fn a_file_with_no_file_transfer_block_gives_the_four_defaults() {
    let server_config = merge_server(ServerConfig::default(), vec![PartialKoshiConfig::default()]);
    let client_config = merge_client(ClientConfig::default(), vec![PartialKoshiConfig::default()]);

    assert_eq!(server_config.upload_cleanup_days, Some(30));
    assert_eq!(
        client_config.file_transfer,
        FileTransferConfig {
            should_ask_before_upload: false,
            should_ask_before_download: true,
            download_directory: None,
        }
    );
}

#[test]
fn a_reading_runs_the_parsed_layer_the_defaults_for_an_absent_file_and_the_running_layer_for_a_refused_one(
) {
    assert_eq!(
        ConfigFileReading::Parsed(7).resolve_running_layer(Some(3)),
        Some(7)
    );
    assert_eq!(
        ConfigFileReading::<u8>::Absent.resolve_running_layer(Some(3)),
        None
    );
    assert_eq!(
        ConfigFileReading::<u8>::Refused.resolve_running_layer(Some(3)),
        Some(3)
    );
    assert_eq!(
        ConfigFileReading::<u8>::Refused.resolve_running_layer(None),
        None
    );
}

#[test]
fn running_layers_keep_a_refused_file_and_drop_an_absent_one() {
    let keybindings_config_layer = PartialKeybindingsConfig {
        chord_timeout_ms: Some(900),
        ..PartialKeybindingsConfig::default()
    };
    let theme_config_layer = PartialThemeConfig {
        theme_name: Some("midnight".to_string()),
        ..PartialThemeConfig::default()
    };
    let running_config_layers = ConfigLayers::from_config_file_layers(
        None,
        Some(theme_config_layer.clone()),
        Some(keybindings_config_layer.clone()),
    );

    let kept_config_layers = running_config_layers.resolve_running_layers(
        ConfigFileReading::Absent,
        ConfigFileReading::Refused,
        ConfigFileReading::Refused,
    );
    let dropped_config_layers = running_config_layers.resolve_running_layers(
        ConfigFileReading::Absent,
        ConfigFileReading::Absent,
        ConfigFileReading::Absent,
    );

    assert_eq!(kept_config_layers, running_config_layers);
    assert_eq!(
        kept_config_layers.find_keybindings_config_layer(),
        Some(&keybindings_config_layer)
    );
    assert_eq!(dropped_config_layers, ConfigLayers::default());
    assert_eq!(dropped_config_layers.find_keybindings_config_layer(), None);
}

#[test]
fn a_theme_with_a_bar_bg_and_no_letterbox_fills_the_letterbox_with_the_bar_bg() {
    let resolve_letterbox = |colors: PartialColorPalette| {
        ConfigLayers::from_config_file_layers(
            None,
            Some(PartialThemeConfig {
                theme_name: None,
                colors: Some(colors),
            }),
            None,
        )
        .resolve_effective_client_config()
        .theme
        .colors
        .letterbox
    };

    assert_eq!(
        resolve_letterbox(PartialColorPalette {
            bar_bg: Some(RgbColor::from_channels(0xfa, 0xfa, 0xfa)),
            ..PartialColorPalette::default()
        }),
        RgbColor::from_channels(0xfa, 0xfa, 0xfa)
    );
    assert_eq!(
        resolve_letterbox(PartialColorPalette {
            bar_bg: Some(RgbColor::from_channels(0xfa, 0xfa, 0xfa)),
            letterbox: Some(RgbColor::from_channels(1, 2, 3)),
            ..PartialColorPalette::default()
        }),
        RgbColor::from_channels(1, 2, 3)
    );
}
