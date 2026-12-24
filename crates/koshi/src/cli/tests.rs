//! Parse tests for the `koshi` command-line grammar: the bare interactive
//! launch, the headless launch, lifecycle commands, the typed action
//! subcommands and their command mapping, and usage-error diagnostics.

use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::CommandFactory;
use clap::Parser;
use koshi_config::app_config::parse_app_config;
use koshi_core::action::{build_core_action_seeds, ActionHandlerReference};
use koshi_core::event::{RejectReason, SEVERAL_CLIENTS_ATTACHED_HELP};
use koshi_link::error::CliError;
use std::path::Path;

use super::*;
use uuid::Uuid;

fn parse_cli_arguments(argument_values: &[&str]) -> Cli {
    Cli::try_parse_from(argument_values).expect("argument values must parse")
}

fn parse_cli_error(argument_values: &[&str]) -> clap::Error {
    Cli::try_parse_from(argument_values).expect_err("argument values must fail to parse")
}

/// The parsed subcommand of `argument_values`.
fn parse_cli_command(argument_values: &[&str]) -> CliCommand {
    parse_cli_arguments(argument_values)
        .command
        .expect("argument values must carry a subcommand")
}

/// The `(action, command)` pair the subcommand of `argument_values` maps to,
/// for a CLI with no `koshi.kdl` — its `layout.new-pane-direction` is the
/// built-in `Right`.
fn build_cli_action(argument_values: &[&str]) -> (ActionReference, Command) {
    build_cli_action_for_direction(argument_values, Direction::Right)
}

/// [`build_cli_action`] for a CLI whose own `layout.new-pane-direction` is
/// `new_pane_direction`.
fn build_cli_action_for_direction(
    argument_values: &[&str],
    new_pane_direction: Direction,
) -> (ActionReference, Command) {
    parse_cli_command(argument_values)
        .build_action_command(&ResolvedTargets::default(), new_pane_direction)
        .expect("argument values must map to an action")
}

/// A fixed UUID so id-carrying asserts are exact.
fn build_fixed_test_uuid() -> Uuid {
    Uuid::parse_str("0192f0c1-2345-7000-8000-000000000001").expect("literal UUID is valid")
}

#[test]
fn bare_koshi_is_the_interactive_launch() {
    let cli = parse_cli_arguments(&["koshi"]);
    assert_eq!(
        cli,
        Cli {
            is_headless: false,
            should_allow_other_users: false,
            profile_name: None,
            remote_server_reference: None,
            certificate_fingerprint_text: None,
            command: None,
        }
    );
    assert!(cli.is_interactive_launch());
}

#[test]
fn profile_names_a_launch_profile_and_stays_an_interactive_launch() {
    let cli = parse_cli_arguments(&["koshi", "--profile", "dev"]);
    assert_eq!(cli.profile_name, Some("dev".to_string()));
    assert!(cli.is_interactive_launch());
}

#[test]
fn headless_creates_a_session_without_the_interactive_launch() {
    let cli = parse_cli_arguments(&["koshi", "--headless"]);
    assert_eq!(
        cli,
        Cli {
            is_headless: true,
            should_allow_other_users: false,
            profile_name: None,
            remote_server_reference: None,
            certificate_fingerprint_text: None,
            command: None,
        }
    );
    assert!(!cli.is_interactive_launch());
}

#[test]
fn headless_takes_the_other_users_flag_beside_it() {
    let cli = parse_cli_arguments(&["koshi", "--headless", "--allow-other-users"]);
    assert_eq!(
        cli,
        Cli {
            is_headless: true,
            should_allow_other_users: true,
            profile_name: None,
            remote_server_reference: None,
            certificate_fingerprint_text: None,
            command: None,
        }
    );
}

#[test]
fn the_other_users_flag_without_headless_is_a_usage_error() {
    // `--allow-other-users` requires `--headless`.
    let cli_error = parse_cli_error(&["koshi", "--allow-other-users"]);

    assert_eq!(cli_error.kind(), ErrorKind::MissingRequiredArgument);
}

#[test]
fn attach_without_a_session_picks_one_at_runtime() {
    let cli = parse_cli_arguments(&["koshi", "attach"]);
    assert_eq!(
        cli,
        Cli {
            is_headless: false,
            should_allow_other_users: false,
            profile_name: None,
            remote_server_reference: None,
            certificate_fingerprint_text: None,
            command: Some(CliCommand::Attach {
                session_argument: None,
                save_as: None,
            }),
        }
    );
}

#[test]
fn attach_takes_the_session_as_a_positional() {
    let session_id_text = format!("session-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_arguments(&["koshi", "attach", &session_id_text]).command,
        Some(CliCommand::Attach {
            session_argument: Some(session_id_text),
            save_as: None,
        })
    );
}

#[test]
fn attach_takes_a_server_and_the_name_to_save_it_under() {
    let cli = parse_cli_arguments(&[
        "koshi",
        "attach",
        "--remote",
        "laptop.local:7654",
        "--save-as",
        "work",
        "web",
    ]);
    assert_eq!(
        cli.remote_server_reference,
        Some("laptop.local:7654".to_string())
    );
    assert_eq!(
        cli.command,
        Some(CliCommand::Attach {
            session_argument: Some("web".to_string()),
            save_as: Some("work".to_string()),
        })
    );
}

#[test]
fn a_name_to_save_a_server_under_without_a_server_is_a_usage_error() {
    // `--save-as` is declared `requires = "remote_server_reference"`.
    let cli_error = parse_cli_error(&["koshi", "attach", "--save-as", "work"]);

    assert_eq!(cli_error.kind(), ErrorKind::MissingRequiredArgument);
}

#[test]
fn a_certificate_fingerprint_beside_a_server_reaches_each_verb_that_dials() {
    let certificate_fingerprint_text = "ab".repeat(32);
    let certificate_fingerprint = certificate_fingerprint_text.as_str();

    for verb in ["attach", "list-sessions", "new-pane"] {
        let cli = parse_cli_arguments(&[
            "koshi",
            verb,
            "--remote",
            "laptop.local:7654",
            "--certificate-fingerprint",
            certificate_fingerprint,
        ]);

        assert_eq!(
            cli.remote_server_reference,
            Some("laptop.local:7654".to_string()),
            "{verb}"
        );
        assert_eq!(
            cli.certificate_fingerprint_text,
            Some(certificate_fingerprint_text.clone()),
            "{verb}"
        );
    }
}

#[test]
fn a_certificate_fingerprint_without_a_server_is_a_usage_error_naming_the_server_flag() {
    // `--certificate-fingerprint` is declared
    // `requires = "remote_server_reference"`.
    let certificate_fingerprint_text = "ab".repeat(32);
    let certificate_fingerprint = certificate_fingerprint_text.as_str();

    for argument_values in [
        [
            "koshi",
            "attach",
            "--certificate-fingerprint",
            certificate_fingerprint,
        ],
        [
            "koshi",
            "list-sessions",
            "--certificate-fingerprint",
            certificate_fingerprint,
        ],
        [
            "koshi",
            "--headless",
            "--certificate-fingerprint",
            certificate_fingerprint,
        ],
    ] {
        let cli_error = parse_cli_error(&argument_values);

        assert_eq!(
            cli_error.kind(),
            ErrorKind::MissingRequiredArgument,
            "{argument_values:?}"
        );
        assert_eq!(
            cli_error.get(ContextKind::InvalidArg),
            Some(&ContextValue::Strings(
                vec!["--remote <SERVER>".to_string()]
            )),
            "{argument_values:?}"
        );
        assert_eq!(cli_error.exit_code(), 2, "{argument_values:?}");
    }
}

#[test]
fn a_server_option_before_the_verb_is_a_usage_error_naming_that_option() {
    let certificate_fingerprint_text = "ab".repeat(32);
    let certificate_fingerprint = certificate_fingerprint_text.as_str();

    for (argument_values, prior_option) in [
        (
            [
                "koshi",
                "--remote",
                "laptop.local:7654",
                "attach",
                "--save-as",
                "work",
            ],
            "--remote <SERVER>",
        ),
        (
            [
                "koshi",
                "--certificate-fingerprint",
                certificate_fingerprint,
                "attach",
                "--remote",
                "laptop.local:7654",
            ],
            "--certificate-fingerprint <FINGERPRINT>",
        ),
    ] {
        let cli_error = parse_cli_error(&argument_values);

        assert_eq!(
            cli_error.kind(),
            ErrorKind::ArgumentConflict,
            "{argument_values:?}"
        );
        assert_eq!(
            cli_error.get(ContextKind::PriorArg),
            Some(&ContextValue::String(prior_option.to_string())),
            "{argument_values:?}"
        );
        assert_eq!(
            cli_error.get(ContextKind::InvalidSubcommand),
            Some(&ContextValue::String("attach".to_string())),
            "{argument_values:?}"
        );
    }
}

#[test]
fn the_server_flag_reaches_the_action_verbs_and_the_bare_invocation() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "new-pane", "--remote", "work"]).remote_server_reference,
        Some("work".to_string())
    );
    assert_eq!(
        parse_cli_arguments(&["koshi", "close-pane", "--remote", "work"]).remote_server_reference,
        Some("work".to_string())
    );
    // A bare invocation parses here; dispatch refuses it.
    let bare_invocation = parse_cli_arguments(&["koshi", "--remote", "work"]);
    assert_eq!(
        bare_invocation.remote_server_reference,
        Some("work".to_string())
    );
    assert_eq!(bare_invocation.command, None);
}

#[test]
fn bare_detach_names_no_target_and_no_session() {
    let cli = parse_cli_arguments(&["koshi", "detach"]);
    assert_eq!(
        cli,
        Cli {
            is_headless: false,
            should_allow_other_users: false,
            profile_name: None,
            remote_server_reference: None,
            certificate_fingerprint_text: None,
            command: Some(CliCommand::Detach {
                detach_target: None,
                should_detach_all_clients: false,
            }),
        }
    );
}

#[test]
fn detach_takes_the_client_as_a_positional() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "detach", "3f2a"]).command,
        Some(CliCommand::Detach {
            detach_target: Some("3f2a".to_string()),
            should_detach_all_clients: false,
        })
    );
}

#[test]
fn detach_all_without_a_session_names_no_target() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "detach", "--all"]).command,
        Some(CliCommand::Detach {
            detach_target: None,
            should_detach_all_clients: true,
        })
    );
}

#[test]
fn detach_all_takes_the_session_as_a_positional() {
    let session_id_text = format!("session-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_arguments(&["koshi", "detach", "--all", &session_id_text]).command,
        Some(CliCommand::Detach {
            detach_target: Some(session_id_text),
            should_detach_all_clients: true,
        })
    );
}

#[test]
fn the_removed_attach_and_detach_root_flags_are_usage_errors() {
    for argument_values in [
        ["koshi", "--attach", "x"].as_slice(),
        ["koshi", "--detach"].as_slice(),
        ["koshi", "--detach-all"].as_slice(),
    ] {
        let cli_error = parse_cli_error(argument_values);
        assert_eq!(cli_error.kind(), ErrorKind::UnknownArgument);
        assert_eq!(cli_error.exit_code(), 2);
    }
}

#[test]
fn headless_conflicts_with_subcommands() {
    let cli_error = parse_cli_error(&["koshi", "--headless", "list-sessions"]);
    assert_eq!(cli_error.kind(), ErrorKind::ArgumentConflict);
}

#[test]
fn the_removed_new_verb_is_a_usage_error() {
    let cli_error = parse_cli_error(&["koshi", "new"]);
    assert_eq!(cli_error.kind(), ErrorKind::InvalidSubcommand);
    assert_eq!(cli_error.exit_code(), 2);
}

#[test]
fn lifecycle_commands_parse() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "list-sessions"]).command,
        Some(CliCommand::ListSessions {
            output_format: OutputFormat::Table
        })
    );
    assert_eq!(
        parse_cli_arguments(&["koshi", "doctor"]).command,
        Some(CliCommand::Doctor {
            output_format: OutputFormat::Table
        })
    );
}

#[test]
fn doctor_takes_a_format() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "doctor", "--format", "json"]).command,
        Some(CliCommand::Doctor {
            output_format: OutputFormat::Json
        })
    );
}

#[test]
fn a_subcommand_is_not_the_interactive_launch() {
    assert!(!parse_cli_arguments(&["koshi", "list-sessions"]).is_interactive_launch());
}

#[test]
fn kill_session_takes_an_optional_session() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "kill-session"]).command,
        Some(CliCommand::KillSession {
            session_reference: None,
        })
    );
    assert_eq!(
        parse_cli_arguments(&["koshi", "kill-session", "work"]).command,
        Some(CliCommand::KillSession {
            session_reference: Some(SessionReference::SessionName("work".to_string()))
        })
    );
}

#[test]
fn kill_session_rejects_a_second_positional() {
    let cli_error = parse_cli_error(&["koshi", "kill-session", "work", "extra"]);
    assert_eq!(cli_error.kind(), ErrorKind::UnknownArgument);
}

#[test]
fn flagless_subcommands_parse_to_their_variants() {
    let cases: &[(&str, CliCommand)] = &[
        (
            "toggle-pane-fullscreen",
            CliCommand::TogglePaneFullscreen { client_id: None },
        ),
        (
            "new-tab",
            CliCommand::NewTab {
                session_reference: None,
                client_id: None,
            },
        ),
        ("next-tab", CliCommand::NextTab { client_id: None }),
        ("previous-tab", CliCommand::PreviousTab { client_id: None }),
        ("lock", CliCommand::Lock { client_id: None }),
        ("unlock", CliCommand::Unlock { client_id: None }),
        ("toggle-lock", CliCommand::ToggleLock { client_id: None }),
        (
            "list-tabs",
            CliCommand::ListTabs {
                session_reference: None,
                output_format: OutputFormat::Table,
            },
        ),
        (
            "list-panes",
            CliCommand::ListPanes {
                session_reference: None,
                output_format: OutputFormat::Table,
            },
        ),
        (
            "list-clients",
            CliCommand::ListClients {
                session_reference: None,
                output_format: OutputFormat::Table,
            },
        ),
    ];
    for (command_name, expected_command) in cases {
        assert_eq!(
            parse_cli_arguments(&["koshi", command_name])
                .command
                .as_ref(),
            Some(expected_command)
        );
    }
}

#[test]
fn config_subcommands_parse_without_a_default_command() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "config", "path"]).command,
        Some(CliCommand::Config {
            command: ConfigCommand::Path,
        })
    );
    assert_eq!(
        parse_cli_arguments(&["koshi", "config", "explain", "koshi.pane.min-cols"]).command,
        Some(CliCommand::Config {
            command: ConfigCommand::Explain {
                config_key: "koshi.pane.min-cols".to_string(),
            },
        })
    );
    assert_eq!(
        parse_cli_arguments(&["koshi", "config", "check"]).command,
        Some(CliCommand::Config {
            command: ConfigCommand::Check,
        })
    );
    assert_eq!(
        parse_cli_arguments(&["koshi", "config", "migrate"]).command,
        Some(CliCommand::Config {
            command: ConfigCommand::Migrate,
        })
    );
    assert_eq!(
        parse_cli_error(&["koshi", "config"]).kind(),
        ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    );
    assert_eq!(
        parse_cli_error(&["koshi", "config", "default"]).kind(),
        ErrorKind::InvalidSubcommand
    );
}

// --- Debug subcommands ---

#[test]
fn dump_state_defaults_to_the_table_format() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "debug", "dump-state"]).command,
        Some(CliCommand::Debug {
            command: DebugCommand::DumpState {
                output_format: OutputFormat::Table,
            },
        })
    );
}

#[test]
fn dump_state_takes_the_json_format() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "debug", "dump-state", "--format", "json"]).command,
        Some(CliCommand::Debug {
            command: DebugCommand::DumpState {
                output_format: OutputFormat::Json,
            },
        })
    );
}

#[test]
fn dump_layout_defaults_to_every_tab_and_the_table_format() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "debug", "dump-layout"]).command,
        Some(CliCommand::Debug {
            command: DebugCommand::DumpLayout {
                tab_reference: None,
                output_format: OutputFormat::Table,
            },
        })
    );
}

#[test]
fn dump_layout_takes_a_tab_id() {
    let tab_id_text = format!("tab-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_arguments(&["koshi", "debug", "dump-layout", "--tab", &tab_id_text]).command,
        Some(CliCommand::Debug {
            command: DebugCommand::DumpLayout {
                tab_reference: Some(TabReference::TabId(TabId::from_uuid(
                    build_fixed_test_uuid()
                ))),
                output_format: OutputFormat::Table,
            },
        })
    );
}

#[test]
fn dump_layout_takes_a_tab_name() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "debug", "dump-layout", "--tab", "editor"]).command,
        Some(CliCommand::Debug {
            command: DebugCommand::DumpLayout {
                tab_reference: Some(TabReference::TabName("editor".to_string())),
                output_format: OutputFormat::Table,
            },
        })
    );
}

#[test]
fn dump_layout_takes_a_tab_and_the_json_format_together() {
    assert_eq!(
        parse_cli_arguments(&[
            "koshi",
            "debug",
            "dump-layout",
            "--tab",
            "editor",
            "--format",
            "json",
        ])
        .command,
        Some(CliCommand::Debug {
            command: DebugCommand::DumpLayout {
                tab_reference: Some(TabReference::TabName("editor".to_string())),
                output_format: OutputFormat::Json,
            },
        })
    );
}

#[test]
fn debug_events_defaults_to_every_event_and_the_table_format() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "debug", "events"]).command,
        Some(CliCommand::Debug {
            command: DebugCommand::Events {
                event_age_limit: None,
                event_name_filter: None,
                output_format: OutputFormat::Table,
            },
        })
    );
}

#[test]
fn debug_events_takes_a_window_a_filter_and_the_json_format_together() {
    assert_eq!(
        parse_cli_arguments(&[
            "koshi", "debug", "events", "--since", "5m", "--filter", "pane", "--format", "json",
        ])
        .command,
        Some(CliCommand::Debug {
            command: DebugCommand::Events {
                event_age_limit: Some(Duration::from_secs(300)),
                event_name_filter: Some("pane".to_string()),
                output_format: OutputFormat::Json,
            },
        })
    );
}

#[test]
fn debug_events_reads_every_length_unit() {
    for (since_text, expected_second_count) in
        [("45s", 45), ("5m", 300), ("2h", 7200), ("7d", 604_800)]
    {
        let argument_values = ["koshi", "debug", "events", "--since", since_text];
        assert_eq!(
            parse_cli_arguments(&argument_values).command,
            Some(CliCommand::Debug {
                command: DebugCommand::Events {
                    event_age_limit: Some(Duration::from_secs(expected_second_count)),
                    event_name_filter: None,
                    output_format: OutputFormat::Table,
                },
            }),
            "--since {since_text}"
        );
    }
}

#[test]
fn debug_events_refuses_an_empty_filter() {
    assert_eq!(
        parse_cli_error(&["koshi", "debug", "events", "--filter", ""]).kind(),
        ErrorKind::ValueValidation
    );
}

#[test]
fn debug_events_refuses_a_window_it_cannot_read() {
    for since_text in [
        "",
        "5",
        "5w",
        "five minutes",
        "never",
        "18446744073709551615d",
    ] {
        assert_eq!(
            parse_cli_error(&["koshi", "debug", "events", "--since", since_text]).kind(),
            ErrorKind::ValueValidation,
            "--since {since_text}"
        );
    }
    // A leading `-` reaches the parser only when the value is attached, since
    // clap reads a detached one as another flag.
    assert_eq!(
        parse_cli_error(&["koshi", "debug", "events", "--since=-5s"]).kind(),
        ErrorKind::ValueValidation
    );
}

#[test]
fn bare_debug_requires_a_subcommand() {
    assert_eq!(
        parse_cli_error(&["koshi", "debug"]).kind(),
        ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    );
}

#[test]
fn an_unknown_debug_subcommand_is_refused() {
    assert_eq!(
        parse_cli_error(&["koshi", "debug", "dump-everything"]).kind(),
        ErrorKind::InvalidSubcommand
    );
}

#[test]
fn an_unknown_dump_format_is_refused() {
    assert_eq!(
        parse_cli_error(&["koshi", "debug", "dump-state", "--format", "yaml"]).kind(),
        ErrorKind::InvalidValue
    );
}

#[test]
fn the_debug_dumps_are_queries_and_map_to_no_action() {
    for argument_values in [
        vec!["koshi", "debug", "dump-state"],
        vec!["koshi", "debug", "dump-layout"],
        vec!["koshi", "debug", "events"],
    ] {
        assert_eq!(
            parse_cli_command(&argument_values)
                .build_action_command(&ResolvedTargets::default(), Direction::Right),
            None,
            "{argument_values:?} must stay a read-only query",
        );
    }
}

// --- Keys subcommands ---

#[test]
fn bare_keys_requires_a_subcommand() {
    let cli_error = parse_cli_error(&["koshi", "keys"]);
    assert_eq!(
        cli_error.kind(),
        ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    );
}

#[test]
fn keys_list_parses_its_filters_and_format() {
    assert_eq!(
        parse_cli_command(&["koshi", "keys", "list"]),
        CliCommand::Keys {
            command: KeysCommand::List {
                input_mode_name: None,
                scope: None,
                output_format: OutputFormat::Table,
            }
        }
    );
    assert_eq!(
        parse_cli_command(&[
            "koshi", "keys", "list", "--mode", "locked", "--scope", "user", "--format", "json",
        ]),
        CliCommand::Keys {
            command: KeysCommand::List {
                input_mode_name: Some("locked".to_string()),
                scope: Some(KeymapScope::User),
                output_format: OutputFormat::Json,
            }
        }
    );
}

#[test]
fn keys_list_mode_accepts_every_built_in_mode_name() {
    for lock_mode in LockMode::ALL {
        let mode_name = lock_mode.get_keymap_name();
        assert_eq!(
            parse_cli_command(&["koshi", "keys", "list", "--mode", mode_name]),
            CliCommand::Keys {
                command: KeysCommand::List {
                    input_mode_name: Some(mode_name.to_string()),
                    scope: None,
                    output_format: OutputFormat::Table,
                }
            }
        );
    }
}

#[test]
fn keys_list_refuses_a_mode_that_is_not_built_in() {
    for mode_name in ["bogus", "Normal", ""] {
        let cli_error = parse_cli_error(&["koshi", "keys", "list", "--mode", mode_name]);
        assert_eq!(
            cli_error.kind(),
            ErrorKind::InvalidValue,
            "for {mode_name:?}"
        );
    }
}

#[test]
fn keys_list_refuses_the_session_and_layout_scopes() {
    for scope_name in ["session", "layout"] {
        let cli_error = parse_cli_error(&["koshi", "keys", "list", "--scope", scope_name]);
        assert_eq!(
            cli_error.kind(),
            ErrorKind::InvalidValue,
            "for {scope_name}"
        );
    }
}

#[test]
fn keys_describe_parses_the_sequence() {
    assert_eq!(
        parse_cli_command(&["koshi", "keys", "describe", "<C-p> n"]),
        CliCommand::Keys {
            command: KeysCommand::Describe {
                key_sequence_text: "<C-p> n".to_string(),
                output_format: OutputFormat::Table,
            }
        }
    );
}

#[test]
fn keys_conflicts_parses_a_format() {
    assert_eq!(
        parse_cli_command(&["koshi", "keys", "conflicts", "--format", "json"]),
        CliCommand::Keys {
            command: KeysCommand::Conflicts {
                output_format: OutputFormat::Json,
            }
        }
    );
}

#[test]
fn keys_validate_parses_the_path() {
    assert_eq!(
        parse_cli_command(&["koshi", "keys", "validate", "my-keys.kdl"]),
        CliCommand::Keys {
            command: KeysCommand::Validate {
                keybinding_file_path: PathBuf::from("my-keys.kdl"),
                output_format: OutputFormat::Table,
            }
        }
    );
}

#[test]
fn keys_mutation_verbs_do_not_exist() {
    // Keybindings mutate through `keybinding.kdl` only; the `keys` tree is
    // read-only introspection.
    for verb in ["set", "remove", "reset"] {
        let cli_error = parse_cli_error(&["koshi", "keys", verb]);
        assert_eq!(cli_error.kind(), ErrorKind::InvalidSubcommand, "for {verb}");
    }
}

#[test]
fn keys_queries_map_to_no_action() {
    for argument_values in [
        vec!["koshi", "keys", "list"],
        vec!["koshi", "keys", "describe", "<C-y>"],
        vec!["koshi", "keys", "conflicts"],
        vec!["koshi", "keys", "validate", "f.kdl"],
    ] {
        assert_eq!(
            parse_cli_command(&argument_values)
                .build_action_command(&ResolvedTargets::default(), Direction::Right),
            None
        );
    }
}

// --- Discovery queries ---

#[test]
fn list_tabs_parses_a_typed_session_and_a_format() {
    let session_id_text = format!("session-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_arguments(&[
            "koshi",
            "list-tabs",
            "--session",
            &session_id_text,
            "--format",
            "json"
        ])
        .command,
        Some(CliCommand::ListTabs {
            session_reference: Some(SessionReference::SessionId(SessionId::from_uuid(
                build_fixed_test_uuid()
            ))),
            output_format: OutputFormat::Json,
        })
    );
}

#[test]
fn list_panes_parses_a_session_filter() {
    let session_id_text = format!("session-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_arguments(&["koshi", "list-panes", "--session", &session_id_text]).command,
        Some(CliCommand::ListPanes {
            session_reference: Some(SessionReference::SessionId(SessionId::from_uuid(
                build_fixed_test_uuid()
            ))),
            output_format: OutputFormat::Table,
        })
    );
}

#[test]
fn list_panes_takes_no_tab_filter() {
    let tab_id_text = format!("tab-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_error(&["koshi", "list-panes", "--tab", &tab_id_text]).kind(),
        ErrorKind::UnknownArgument
    );
}

#[test]
fn list_sessions_parses_the_json_format() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "list-sessions", "--format", "json"]).command,
        Some(CliCommand::ListSessions {
            output_format: OutputFormat::Json,
        })
    );
}

#[test]
fn format_rejects_an_unknown_value() {
    let cli_error = parse_cli_error(&["koshi", "list-sessions", "--format", "yaml"]);
    assert_eq!(cli_error.kind(), ErrorKind::InvalidValue);
}

#[test]
fn inspect_forms_parse_typed_ids() {
    let uuid = build_fixed_test_uuid();
    let inspect_cases: &[(&str, String, InspectTarget)] = &[
        (
            "session",
            format!("session-{uuid}"),
            InspectTarget::Session {
                session_reference: SessionReference::SessionId(SessionId::from_uuid(uuid)),
                output_format: OutputFormat::Table,
            },
        ),
        (
            "tab",
            format!("tab-{uuid}"),
            InspectTarget::Tab {
                tab_reference: TabReference::TabId(TabId::from_uuid(uuid)),
                output_format: OutputFormat::Table,
            },
        ),
        (
            "pane",
            format!("pane-{uuid}"),
            InspectTarget::Pane {
                pane_id: PaneId::from_uuid(uuid),
                output_format: OutputFormat::Table,
            },
        ),
        (
            "client",
            format!("client-{uuid}"),
            InspectTarget::Client {
                client_id: ClientId::from_uuid(uuid),
                output_format: OutputFormat::Table,
            },
        ),
    ];
    for (inspect_kind, inspect_target_text, expected_inspect_target) in inspect_cases {
        let command = parse_cli_command(&["koshi", "inspect", inspect_kind, inspect_target_text]);
        let CliCommand::Inspect { inspect_target } = command else {
            panic!("expected an inspect command for {inspect_kind}, got {command:?}");
        };
        assert_eq!(
            &inspect_target, expected_inspect_target,
            "for {inspect_kind}"
        );
    }
}

#[test]
fn inspect_parses_the_json_format() {
    let pane_id_text = format!("pane-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_arguments(&[
            "koshi",
            "inspect",
            "pane",
            &pane_id_text,
            "--format",
            "json"
        ])
        .command,
        Some(CliCommand::Inspect {
            inspect_target: InspectTarget::Pane {
                pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
                output_format: OutputFormat::Json,
            }
        })
    );
}

#[test]
fn inspect_requires_a_target() {
    let cli_error = parse_cli_error(&["koshi", "inspect"]);
    assert_eq!(
        cli_error.kind(),
        ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    );
    assert_eq!(cli_error.exit_code(), 2);
}

#[test]
fn inspect_rejects_an_id_of_the_wrong_kind() {
    let tab_id_text = format!("tab-{}", build_fixed_test_uuid());
    let cli_error = parse_cli_error(&["koshi", "inspect", "pane", &tab_id_text]);
    assert_eq!(cli_error.kind(), ErrorKind::ValueValidation);
}

// --- Action introspection ---

#[test]
fn actions_list_parses_with_a_default_and_a_json_format() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "actions", "list"]).command,
        Some(CliCommand::Actions {
            command: ActionsCommand::List {
                output_format: OutputFormat::Table,
            },
        })
    );
    assert_eq!(
        parse_cli_arguments(&["koshi", "actions", "list", "--format", "json"]).command,
        Some(CliCommand::Actions {
            command: ActionsCommand::List {
                output_format: OutputFormat::Json,
            },
        })
    );
}

#[test]
fn actions_explain_takes_an_action_name_and_a_format() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "actions", "explain", "new-pane"]).command,
        Some(CliCommand::Actions {
            command: ActionsCommand::Explain {
                action_reference_text: "new-pane".to_string(),
                output_format: OutputFormat::Table,
            },
        })
    );
    assert_eq!(
        parse_cli_arguments(&[
            "koshi",
            "actions",
            "explain",
            "core:new-pane",
            "--format",
            "json"
        ])
        .command,
        Some(CliCommand::Actions {
            command: ActionsCommand::Explain {
                action_reference_text: "core:new-pane".to_string(),
                output_format: OutputFormat::Json,
            },
        })
    );
}

#[test]
fn actions_requires_a_subcommand() {
    let cli_error = parse_cli_error(&["koshi", "actions"]);
    assert_eq!(
        cli_error.kind(),
        ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    );
    assert_eq!(cli_error.exit_code(), 2);
}

#[test]
fn actions_explain_requires_an_action() {
    let cli_error = parse_cli_error(&["koshi", "actions", "explain"]);
    assert_eq!(cli_error.kind(), ErrorKind::MissingRequiredArgument);
}

#[test]
fn a_duration_is_written_in_the_largest_unit_that_divides_it() {
    for (duration, duration_argument) in [
        (Duration::from_secs(604_800), "7d"),
        (Duration::from_secs(129_600), "36h"),
        (Duration::from_secs(5_400), "90m"),
        (Duration::from_secs(45), "45s"),
        (Duration::from_secs(86_401), "86401s"),
        (Duration::from_millis(1_500), "1s"),
        (Duration::ZERO, "0s"),
    ] {
        assert_eq!(format_duration_argument(duration), duration_argument);
    }
}

#[test]
fn the_command_tree_lists_exactly_the_declared_subcommands() {
    let mut subcommand_names: Vec<String> = Cli::command()
        .get_subcommands()
        .map(|command| command.get_name().to_string())
        .collect();
    subcommand_names.sort();
    let mut expected_subcommand_names: Vec<String> = [
        "actions",
        "attach",
        "close-pane",
        "close-tab",
        "config",
        "debug",
        "detach",
        "dock-pane",
        "doctor",
        "download",
        "focus-pane",
        "focus-tab",
        "folder",
        "forward",
        "input",
        "inspect",
        "invite",
        "keys",
        "kill-session",
        "list-clients",
        "list-panes",
        "list-sessions",
        "list-tabs",
        "lock",
        "minimize-pane",
        "move-pane",
        "move-tab",
        "new-pane",
        "new-tab",
        "next-tab",
        "open",
        "paste",
        "pin-pane",
        "place-pane",
        "previous-tab",
        "remote",
        "resize-pane",
        "restart-servers",
        "restore-pane",
        "resume-support",
        "run",
        "scroll-pane",
        "serve-pty-supervisor",
        "serve-router",
        "serve-session",
        "server-version",
        "share",
        "toggle-lock",
        "toggle-pane-fullscreen",
        "undock-pane",
        "unlock",
        "unpin-pane",
        "update",
        "upload",
        "version",
    ]
    .map(String::from)
    .to_vec();
    expected_subcommand_names.sort();
    assert_eq!(subcommand_names, expected_subcommand_names);
}

#[test]
fn serve_router_takes_the_wait_for_lock_flag() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "serve-router", "--runtime-dir", "X"]).command,
        Some(CliCommand::ServeRouter {
            runtime_directory: Some(PathBuf::from("X")),
            should_wait_for_lock: false,
            original_soft_open_file_limit: None,
        })
    );
    assert_eq!(
        parse_cli_arguments(&[
            "koshi",
            "serve-router",
            "--runtime-dir",
            "X",
            "--wait-for-lock"
        ])
        .command,
        Some(CliCommand::ServeRouter {
            runtime_directory: Some(PathBuf::from("X")),
            should_wait_for_lock: true,
            original_soft_open_file_limit: None,
        })
    );
    assert_eq!(
        parse_cli_arguments(&["koshi", "serve-router"]).command,
        Some(CliCommand::ServeRouter {
            runtime_directory: None,
            should_wait_for_lock: false,
            original_soft_open_file_limit: None,
        })
    );
}

#[test]
fn serve_session_parses_its_two_positionals_and_every_flag() {
    let session_id_text = format!("session-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_command(&["koshi", "serve-session", &session_id_text, "amber-fox"]),
        CliCommand::ServeSession {
            session_id: SessionId::from_uuid(build_fixed_test_uuid()),
            session_name: "amber-fox".to_string(),
            runtime_directory: None,
            profile_name: None,
            should_allow_other_users: false,
            resume_state_path: None,
            supervisor_token: None,
            supervisor_pid: None,
        }
    );
    assert_eq!(
        parse_cli_command(&[
            "koshi",
            "serve-session",
            &session_id_text,
            "amber-fox",
            "--runtime-dir",
            "R",
            "--profile",
            "dev",
            "--allow-other-users",
            "--resume",
            "image.bin",
            "--supervisor-token",
            "secret",
            "--supervisor-pid",
            "4321",
        ]),
        CliCommand::ServeSession {
            session_id: SessionId::from_uuid(build_fixed_test_uuid()),
            session_name: "amber-fox".to_string(),
            runtime_directory: Some(PathBuf::from("R")),
            profile_name: Some("dev".to_string()),
            should_allow_other_users: true,
            resume_state_path: Some(PathBuf::from("image.bin")),
            supervisor_token: Some(ConnectionToken::from_secret("secret")),
            supervisor_pid: Some(4321),
        }
    );
}

#[test]
fn serve_session_requires_both_positionals_and_a_session_id() {
    let session_id_text = format!("session-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_error(&["koshi", "serve-session"]).kind(),
        ErrorKind::MissingRequiredArgument
    );
    assert_eq!(
        parse_cli_error(&["koshi", "serve-session", &session_id_text]).kind(),
        ErrorKind::MissingRequiredArgument
    );
    let tab_id_text = format!("tab-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_error(&["koshi", "serve-session", &tab_id_text, "amber-fox"]).kind(),
        ErrorKind::ValueValidation
    );
}

#[test]
fn serve_session_supervisor_pid_takes_the_u32_range_and_nothing_past_it() {
    let session_id_text = format!("session-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_command(&[
            "koshi",
            "serve-session",
            &session_id_text,
            "amber-fox",
            "--supervisor-pid",
            "4294967295",
        ]),
        CliCommand::ServeSession {
            session_id: SessionId::from_uuid(build_fixed_test_uuid()),
            session_name: "amber-fox".to_string(),
            runtime_directory: None,
            profile_name: None,
            should_allow_other_users: false,
            resume_state_path: None,
            supervisor_token: None,
            supervisor_pid: Some(u32::MAX),
        }
    );
    assert_eq!(
        parse_cli_error(&[
            "koshi",
            "serve-session",
            &session_id_text,
            "amber-fox",
            "--supervisor-pid",
            "4294967296",
        ])
        .kind(),
        ErrorKind::ValueValidation
    );
}

#[test]
fn serve_pty_supervisor_parses_its_session_token_and_runtime_dir() {
    let session_id_text = format!("session-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_command(&["koshi", "serve-pty-supervisor", &session_id_text, "secret"]),
        CliCommand::ServePtySupervisor {
            session_id: SessionId::from_uuid(build_fixed_test_uuid()),
            supervisor_token: ConnectionToken::from_secret("secret"),
            runtime_directory: None,
        }
    );
    assert_eq!(
        parse_cli_command(&[
            "koshi",
            "serve-pty-supervisor",
            &session_id_text,
            "secret",
            "--runtime-dir",
            "R",
        ]),
        CliCommand::ServePtySupervisor {
            session_id: SessionId::from_uuid(build_fixed_test_uuid()),
            supervisor_token: ConnectionToken::from_secret("secret"),
            runtime_directory: Some(PathBuf::from("R")),
        }
    );
    assert_eq!(
        parse_cli_error(&["koshi", "serve-pty-supervisor", &session_id_text]).kind(),
        ErrorKind::MissingRequiredArgument
    );
}

#[test]
fn a_parsed_supervisor_secret_writes_stars_in_debug() {
    let session_id_text = format!("session-{}", build_fixed_test_uuid());
    let supervisor_command = parse_cli_command(&[
        "koshi",
        "serve-pty-supervisor",
        &session_id_text,
        "k7QxSecret",
    ]);
    let CliCommand::ServePtySupervisor {
        supervisor_token, ..
    } = &supervisor_command
    else {
        panic!("serve-pty-supervisor parses to ServePtySupervisor");
    };
    assert_eq!(supervisor_token.expose_secret(), "k7QxSecret");
    assert_eq!(format!("{supervisor_token:?}"), "ConnectionToken(***)");
    assert!(!format!("{supervisor_command:?}").contains("k7QxSecret"));

    let session_command = parse_cli_command(&[
        "koshi",
        "serve-session",
        &session_id_text,
        "amber-fox",
        "--supervisor-token",
        "k7QxSecret",
    ]);
    let CliCommand::ServeSession {
        supervisor_token, ..
    } = &session_command
    else {
        panic!("serve-session parses to ServeSession");
    };
    assert_eq!(
        supervisor_token
            .as_ref()
            .map(ConnectionToken::expose_secret),
        Some("k7QxSecret")
    );
    assert_eq!(
        format!("{supervisor_token:?}"),
        "Some(ConnectionToken(***))"
    );
    assert!(!format!("{session_command:?}").contains("k7QxSecret"));
}

#[test]
fn the_argument_free_verbs_take_no_arguments() {
    assert_eq!(
        parse_cli_command(&["koshi", "resume-support"]),
        CliCommand::ResumeSupport
    );
    assert_eq!(parse_cli_command(&["koshi", "update"]), CliCommand::Update);
    assert_eq!(
        parse_cli_command(&["koshi", "restart-servers"]),
        CliCommand::RestartServers
    );
    assert_eq!(
        parse_cli_error(&["koshi", "restart-servers", "--all"]).kind(),
        ErrorKind::UnknownArgument
    );
    assert_eq!(
        parse_cli_error(&["koshi", "resume-support", "extra"]).kind(),
        ErrorKind::UnknownArgument
    );
    assert_eq!(
        parse_cli_error(&["koshi", "update", "--now"]).kind(),
        ErrorKind::UnknownArgument
    );
}

#[test]
fn the_grammar_takes_the_verbs_the_spawners_name() {
    let cli_grammar = Cli::command();
    let subcommands: Vec<&str> = cli_grammar
        .get_subcommands()
        .map(clap::Command::get_name)
        .collect();

    for spawned_verb in [
        koshi_link::router_client::ROUTER_SUBCOMMAND,
        koshi_daemon::pty_supervisor::PTY_SUPERVISOR_SUBCOMMAND,
        koshi_daemon::session_server::SESSION_SERVER_SUBCOMMAND,
        koshi_daemon::session_server::RESUME_SUPPORT_SUBCOMMAND,
    ] {
        assert!(
            subcommands.contains(&spawned_verb),
            "a spawner runs `koshi {spawned_verb}`, and the grammar has no such verb: {subcommands:?}"
        );
    }
}

#[test]
fn the_help_hides_the_self_run_subcommands() {
    let hidden_subcommand_names: Vec<String> = Cli::command()
        .get_subcommands()
        .filter(|command| command.is_hide_set())
        .map(|command| command.get_name().to_string())
        .collect();

    assert_eq!(
        hidden_subcommand_names,
        [
            "serve-router",
            "serve-session",
            "serve-pty-supervisor",
            "resume-support"
        ]
    );
}

#[test]
fn an_unknown_subcommand_is_a_usage_error() {
    let cli_error = parse_cli_error(&["koshi", "explode"]);
    assert_eq!(cli_error.kind(), ErrorKind::InvalidSubcommand);
    assert_eq!(cli_error.exit_code(), 2);
}

#[test]
fn an_unknown_flag_is_a_usage_error() {
    let cli_error = parse_cli_error(&["koshi", "--frobnicate"]);
    assert_eq!(cli_error.kind(), ErrorKind::UnknownArgument);
    assert_eq!(cli_error.exit_code(), 2);
}

#[test]
fn help_and_version_display_and_exit_zero() {
    let help_display = parse_cli_error(&["koshi", "--help"]);
    assert_eq!(help_display.kind(), ErrorKind::DisplayHelp);
    assert_eq!(help_display.exit_code(), 0);

    let version_display = parse_cli_error(&["koshi", "--version"]);
    assert_eq!(version_display.kind(), ErrorKind::DisplayVersion);
    assert_eq!(version_display.exit_code(), 0);
}

#[test]
fn every_subcommand_answers_help() {
    for subcommand_name in Cli::command()
        .get_subcommands()
        .map(|command| command.get_name().to_string())
        .collect::<Vec<_>>()
    {
        let cli_error = parse_cli_error(&["koshi", &subcommand_name, "--help"]);
        assert_eq!(
            cli_error.kind(),
            ErrorKind::DisplayHelp,
            "for subcommand {subcommand_name}"
        );
    }
}

#[test]
fn an_unknown_flag_prints_the_flag_and_the_usage_lines() {
    assert_eq!(
        parse_cli_error(&["koshi", "--frobnicate"]).to_string(),
        "error: unexpected argument '--frobnicate' found\n\n\
         Usage: koshi [OPTIONS]\n       koshi <COMMAND>\n\n\
         For more information, try '--help'.\n"
    );
}

#[test]
fn an_unknown_subcommand_prints_the_subcommand_and_the_usage_lines() {
    assert_eq!(
        parse_cli_error(&["koshi", "explode"]).to_string(),
        "error: unrecognized subcommand 'explode'\n\n  tip: a similar subcommand exists: \
         'upload'\n\n\
         Usage: koshi [OPTIONS]\n       koshi <COMMAND>\n\n\
         For more information, try '--help'.\n"
    );
}

#[test]
fn an_invalid_direction_prints_every_direction_it_accepts() {
    assert_eq!(
        parse_cli_error(&["koshi", "new-pane", "--direction", "sideways"]).to_string(),
        "error: invalid value 'sideways' for '--direction <DIRECTION>'\n  \
         [possible values: right, down, left, up]\n\n\
         For more information, try '--help'.\n"
    );
}

/// `lock` has no `--session` flag; the parser refuses it.
#[test]
fn a_session_target_on_lock_prints_the_flag_and_the_lock_usage_line() {
    assert_eq!(
        parse_cli_error(&["koshi", "lock", "--session", "work"]).to_string(),
        "error: unexpected argument '--session' found\n\n\
         Usage: koshi lock [OPTIONS]\n\n\
         For more information, try '--help'.\n"
    );
}

/// The rendered help of one verb, byte for byte: the about line, the usage
/// line, and every flag with its own help and default.
#[test]
fn resize_pane_help_renders_its_about_usage_and_flags() {
    assert_eq!(
        parse_cli_error(&["koshi", "resize-pane", "--help"]).to_string(),
        "Move one of a pane's borders: a positive size grows the pane toward the direction, \
         a negative size shrinks it\n\n\
         Usage: koshi resize-pane [OPTIONS] --direction <DIRECTION>\n\n\
         Options:\n      \
         --direction <DIRECTION>\n          Which of the pane's borders moves\n\n          \
         Possible values:\n          \
         - right: Rightward\n          \
         - down:  Downward\n          \
         - left:  Leftward\n          \
         - up:    Upward\n\n      \
         --size <SIZE>\n          \
         Signed number of cells the border moves, up to where a pane reaches its minimum \
         size; defaults to 1\n          \n          \
         [default: 1]\n\n      \
         --pane <PANE_ID>\n          Pane to resize; defaults to the focused pane\n\n      \
         --client <CLIENT_ID>\n          \
         Client whose view of a floating pane keeps the edge opposite the moved border in \
         place; defaults to the issuing client, else the session's only attached one\n\n      \
         --remote <SERVER>\n          \
         Run this invocation against the machine SERVER names — the name it was saved under, \
         or the `host:port` it listens on — instead of this one\n\n      \
         --certificate-fingerprint <FINGERPRINT>\n          \
         The fingerprint of the certificate the server `--remote` names must present: \
         `sha256:` followed by 64 lowercase hex characters, as `koshi share grant` prints it on \
         that machine. Needed \
         for a server this machine has not saved. A server it has saved takes the fingerprint \
         it holds, and refuses any other\n\n  \
         -h, --help\n          Print help (see a summary with '-h')\n"
    );
}

/// The long option names `koshi <verb_name> --help` lists, in the order it
/// lists them, without the leading `--`.
fn list_help_option_names(verb_name: &str) -> Vec<String> {
    parse_cli_error(&["koshi", verb_name, "--help"])
        .to_string()
        .lines()
        .filter_map(|help_line| {
            let help_line = help_line.trim_start();
            let help_line = help_line.strip_prefix("-h, ").unwrap_or(help_line);
            let option_text = help_line.strip_prefix("--")?;
            option_text.split_whitespace().next().map(str::to_owned)
        })
        .collect()
}

#[test]
fn verb_help_lists_the_remote_flags_after_the_verbs_own_flags() {
    assert_eq!(
        list_help_option_names("new-pane"),
        [
            "direction",
            "stacked",
            "floating",
            "pinned",
            "x",
            "y",
            "cols",
            "rows",
            "pane",
            "session",
            "tab",
            "client",
            "remote",
            "certificate-fingerprint",
            "help",
        ]
    );
    assert_eq!(
        list_help_option_names("dock-pane"),
        [
            "pane",
            "tab",
            "direction",
            "stack-onto",
            "all",
            "client",
            "remote",
            "certificate-fingerprint",
            "help",
        ]
    );
}

// --- Typed action arguments ---

#[test]
fn new_pane_parses_bare_and_with_every_flag() {
    assert_eq!(
        parse_cli_command(&["koshi", "new-pane"]),
        CliCommand::NewPane {
            new_pane_flags: NewPaneFlags {
                direction: None,
                should_stack: false,
                should_float: false,
                should_pin: false,
                top_left_column: None,
                top_left_row: None,
                floating_pane_width: None,
                floating_pane_height: None,
                pane_id: None,
                session_reference: None,
                tab_reference: None,
                client_id: None,
            },
        }
    );
    let pane_flag = format!("pane-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_command(&[
            "koshi",
            "new-pane",
            "--direction",
            "right",
            "--pane",
            &pane_flag
        ]),
        CliCommand::NewPane {
            new_pane_flags: NewPaneFlags {
                direction: Some(DirectionArgument::Right),
                should_stack: false,
                should_float: false,
                should_pin: false,
                top_left_column: None,
                top_left_row: None,
                floating_pane_width: None,
                floating_pane_height: None,
                pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
                session_reference: None,
                tab_reference: None,
                client_id: None,
            },
        }
    );
    assert_eq!(
        parse_cli_command(&["koshi", "new-pane", "--stacked"]),
        CliCommand::NewPane {
            new_pane_flags: NewPaneFlags {
                direction: None,
                should_stack: true,
                should_float: false,
                should_pin: false,
                top_left_column: None,
                top_left_row: None,
                floating_pane_width: None,
                floating_pane_height: None,
                pane_id: None,
                session_reference: None,
                tab_reference: None,
                client_id: None,
            },
        }
    );
}

#[test]
fn new_pane_direction_and_stacked_conflict() {
    let cli_error = parse_cli_error(&["koshi", "new-pane", "--direction", "left", "--stacked"]);
    assert_eq!(cli_error.kind(), ErrorKind::ArgumentConflict);
    assert_eq!(cli_error.exit_code(), 2);
}

/// With no `--direction`, `new-pane` splits toward the direction this
/// machine's `koshi.kdl` names, read by the real parser and the real client
/// fold.
#[test]
fn new_pane_without_a_direction_flag_follows_the_config_file() {
    let config_file = parse_app_config(
        Path::new("koshi.kdl"),
        "version 1\nlayout {\n    new-pane-direction \"down\"\n}\n",
    )
    .expect("the fixture parses");
    let configured_direction = koshi_link::config::resolve_client_config(Some(config_file.layer))
        .layout
        .new_pane_direction;
    assert_eq!(
        configured_direction,
        Direction::Down,
        "the file's own value"
    );

    let (_, mapped_command) =
        build_cli_action_for_direction(&["koshi", "new-pane"], configured_direction);
    assert_eq!(
        mapped_command,
        Command::NewPane(NewPaneArgs {
            placement: NewPanePlacement::Split {
                source_pane_id: None,
                tab_id: None,
                direction: Direction::Down,
            },
            working_directory: None,
            spawn_spec: None,
            client_id: None,
        })
    );
}

/// An explicit `--direction` beats the file, and `run` reads the file the same
/// way `new-pane` does.
#[test]
fn an_explicit_direction_flag_wins_over_the_config_file() {
    let (_, mapped_command) = build_cli_action_for_direction(
        &["koshi", "new-pane", "--direction", "left"],
        Direction::Down,
    );
    let Command::NewPane(command_args) = mapped_command else {
        panic!("new-pane maps to NewPane");
    };
    assert_eq!(
        command_args.placement,
        NewPanePlacement::Split {
            source_pane_id: None,
            tab_id: None,
            direction: Direction::Left,
        }
    );

    let (_, mapped_command) =
        build_cli_action_for_direction(&["koshi", "run", "--", "htop"], Direction::Down);
    let Command::NewPane(command_args) = mapped_command else {
        panic!("run maps to NewPane");
    };
    assert_eq!(
        command_args.placement,
        NewPanePlacement::Split {
            source_pane_id: None,
            tab_id: None,
            direction: Direction::Down,
        }
    );
}

/// No config directory, no `koshi.kdl`, or a file that did not parse: the fold
/// leaves the built-in `Right`.
#[test]
fn no_config_file_leaves_the_built_in_split_direction() {
    assert_eq!(
        koshi_link::config::resolve_client_config(None)
            .layout
            .new_pane_direction,
        Direction::Right
    );

    let (_, mapped_command) = build_cli_action(&["koshi", "new-pane"]);
    let Command::NewPane(command_args) = mapped_command else {
        panic!("new-pane maps to NewPane");
    };
    assert_eq!(
        command_args.placement,
        NewPanePlacement::Split {
            source_pane_id: None,
            tab_id: None,
            direction: Direction::Right,
        }
    );
}

#[test]
fn new_pane_parses_session_tab_and_client_targets() {
    let client_flag = format!("client-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_command(&[
            "koshi",
            "new-pane",
            "--session",
            "amber-fox",
            "--tab",
            "logs",
            "--client",
            &client_flag
        ]),
        CliCommand::NewPane {
            new_pane_flags: NewPaneFlags {
                direction: None,
                should_stack: false,
                should_float: false,
                should_pin: false,
                top_left_column: None,
                top_left_row: None,
                floating_pane_width: None,
                floating_pane_height: None,
                pane_id: None,
                session_reference: Some(SessionReference::SessionName("amber-fox".to_string())),
                tab_reference: Some(TabReference::TabName("logs".to_string())),
                client_id: Some(ClientId::from_uuid(build_fixed_test_uuid())),
            },
        }
    );
}

#[test]
fn new_pane_tab_given_as_an_id_reaches_the_command_without_a_lookup() {
    // With no resolved targets, a `--tab` id still reaches the command's
    // `tab` field.
    let tab_flag = format!("tab-{}", build_fixed_test_uuid());
    let (_, mapped_command) = build_cli_action(&["koshi", "new-pane", "--tab", &tab_flag]);
    assert_eq!(
        mapped_command,
        Command::NewPane(NewPaneArgs {
            placement: NewPanePlacement::Split {
                source_pane_id: None,
                tab_id: Some(TabId::from_uuid(build_fixed_test_uuid())),
                direction: Direction::Right,
            },
            working_directory: None,
            spawn_spec: None,
            client_id: None,
        })
    );
}

#[test]
fn new_pane_pane_and_tab_conflict() {
    let pane_flag = format!("pane-{}", build_fixed_test_uuid());
    let cli_error = parse_cli_error(&["koshi", "new-pane", "--pane", &pane_flag, "--tab", "logs"]);
    assert_eq!(cli_error.kind(), ErrorKind::ArgumentConflict);
    assert_eq!(cli_error.exit_code(), 2);
}

#[test]
fn lock_verbs_take_an_optional_client() {
    let client_flag = format!("client-{}", build_fixed_test_uuid());
    let client_id = Some(ClientId::from_uuid(build_fixed_test_uuid()));
    assert_eq!(
        parse_cli_command(&["koshi", "lock", "--client", &client_flag]),
        CliCommand::Lock { client_id }
    );
    let (_, mapped_command) = build_cli_action(&["koshi", "lock", "--client", &client_flag]);
    assert_eq!(
        mapped_command,
        Command::SetLockMode(LockModeArgs {
            is_locked: true,
            client_id,
        })
    );
    let (_, mapped_command) = build_cli_action(&["koshi", "unlock", "--client", &client_flag]);
    assert_eq!(
        mapped_command,
        Command::SetLockMode(LockModeArgs {
            is_locked: false,
            client_id,
        })
    );
    let (_, mapped_command) = build_cli_action(&["koshi", "toggle-lock", "--client", &client_flag]);
    assert_eq!(
        mapped_command,
        Command::ToggleLockMode(ToggleLockModeArgs { client_id })
    );
}

#[test]
fn new_tab_takes_an_optional_session_and_client() {
    let client_flag = format!("client-{}", build_fixed_test_uuid());
    let client_id = ClientId::from_uuid(build_fixed_test_uuid());
    assert_eq!(
        parse_cli_command(&["koshi", "new-tab", "--session", "amber-fox"]),
        CliCommand::NewTab {
            session_reference: Some(SessionReference::SessionName("amber-fox".to_string())),
            client_id: None,
        }
    );
    assert_eq!(
        parse_cli_command(&[
            "koshi",
            "new-tab",
            "--session",
            "amber-fox",
            "--client",
            &client_flag
        ]),
        CliCommand::NewTab {
            session_reference: Some(SessionReference::SessionName("amber-fox".to_string())),
            client_id: Some(client_id),
        }
    );
    assert_eq!(
        parse_cli_command(&["koshi", "new-tab", "--session", "amber-fox"])
            .get_target_session_reference(),
        Some(&SessionReference::SessionName("amber-fox".to_string()))
    );
}

#[test]
fn new_tab_carries_its_client_into_the_command_and_the_routing_target() {
    let client_flag = format!("client-{}", build_fixed_test_uuid());
    let client_id = ClientId::from_uuid(build_fixed_test_uuid());
    let parsed_command = parse_cli_command(&["koshi", "new-tab", "--client", &client_flag]);
    assert_eq!(parsed_command.get_target_client_id(), Some(client_id));
    assert_eq!(parsed_command.get_target_session_reference(), None);
    let (_, mapped_command) = build_cli_action(&["koshi", "new-tab", "--client", &client_flag]);
    assert_eq!(
        mapped_command,
        Command::NewTab(NewTabArgs {
            working_directory: None,
            client_id: Some(client_id),
        })
    );

    // With no flag the command names no client.
    let bare_command = parse_cli_command(&["koshi", "new-tab"]);
    assert_eq!(bare_command.get_target_client_id(), None);
}

#[test]
fn new_tab_client_value_must_read_as_a_client_id() {
    let cli_error = parse_cli_error(&["koshi", "new-tab", "--client", "amber-fox"]);
    assert_eq!(cli_error.kind(), ErrorKind::ValueValidation);
    assert_eq!(cli_error.exit_code(), 2);
}

#[test]
fn toggle_pane_fullscreen_takes_a_client_flag() {
    let client_flag = format!("client-{}", build_fixed_test_uuid());
    let client_id = ClientId::from_uuid(build_fixed_test_uuid());
    let parsed_command =
        parse_cli_command(&["koshi", "toggle-pane-fullscreen", "--client", &client_flag]);
    assert_eq!(
        parsed_command,
        CliCommand::TogglePaneFullscreen {
            client_id: Some(client_id),
        }
    );

    // The flag never reaches the command; it rides on the command's source.
    let (action_reference, mapped_command) = parsed_command
        .build_action_command(&ResolvedTargets::default(), Direction::Right)
        .expect("toggle-pane-fullscreen is an action");
    assert_eq!(
        action_reference,
        ActionReference::from_core_action_name("toggle-pane-fullscreen").expect("valid")
    );
    assert_eq!(mapped_command, Command::TogglePaneFullscreen);
}

#[test]
fn resize_pane_takes_a_client_flag_that_rides_on_the_source() {
    let client_flag = format!("client-{}", build_fixed_test_uuid());
    let client_id = ClientId::from_uuid(build_fixed_test_uuid());
    let parsed_command = parse_cli_command(&[
        "koshi",
        "resize-pane",
        "--direction",
        "right",
        "--size",
        "3",
        "--client",
        &client_flag,
    ]);
    assert_eq!(
        parsed_command,
        CliCommand::ResizePane {
            direction: DirectionArgument::Right,
            resize_amount_cells: 3,
            pane_id: None,
            client_id: Some(client_id),
        }
    );
    assert_eq!(parsed_command.get_target_client_id(), Some(client_id));
    assert_eq!(parsed_command.get_source_client_id(), Some(client_id));

    // The flag never reaches the command; it rides on the command's source.
    let (_, mapped_command) = parsed_command
        .build_action_command(&ResolvedTargets::default(), Direction::Left)
        .expect("resize-pane is an action");
    assert_eq!(
        mapped_command,
        Command::ResizePane(ResizePaneArgs {
            pane_id: None,
            direction: Direction::Right,
            resize_amount_cells: 3,
        })
    );
}

#[test]
fn a_fullscreen_client_flag_is_a_routing_target() {
    let client_id = ClientId::from_uuid(build_fixed_test_uuid());
    assert_eq!(
        CliCommand::TogglePaneFullscreen {
            client_id: Some(client_id),
        }
        .get_target_client_id(),
        Some(client_id)
    );
}

#[test]
fn an_invalid_direction_is_a_usage_error() {
    let cli_error = parse_cli_error(&["koshi", "new-pane", "--direction", "sideways"]);
    assert_eq!(cli_error.kind(), ErrorKind::InvalidValue);
    assert_eq!(cli_error.exit_code(), 2);
}

#[test]
fn every_direction_value_parses_to_its_core_direction() {
    let direction_cases: &[(&str, Direction)] = &[
        ("right", Direction::Right),
        ("down", Direction::Down),
        ("left", Direction::Left),
        ("up", Direction::Up),
    ];
    for (direction_text, expected_direction) in direction_cases {
        let (_, mapped_command) =
            build_cli_action(&["koshi", "new-pane", "--direction", direction_text]);
        assert_eq!(
            mapped_command,
            Command::NewPane(NewPaneArgs {
                placement: NewPanePlacement::Split {
                    source_pane_id: None,
                    tab_id: None,
                    direction: *expected_direction,
                },
                working_directory: None,
                spawn_spec: None,
                client_id: None,
            })
        );
    }
}

#[test]
fn close_pane_parses_target_force_and_all() {
    assert_eq!(
        parse_cli_command(&["koshi", "close-pane"]),
        CliCommand::ClosePane {
            pane_id: None,
            should_force_close: false,
            should_close_floating_pane: false,
        }
    );
    let pane_flag = format!("pane-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_command(&["koshi", "close-pane", "--pane", &pane_flag, "--force"]),
        CliCommand::ClosePane {
            pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
            should_force_close: true,
            should_close_floating_pane: false,
        }
    );
    assert_eq!(
        parse_cli_command(&["koshi", "close-pane", "--all"]),
        CliCommand::ClosePane {
            pane_id: None,
            should_force_close: false,
            should_close_floating_pane: true,
        }
    );
}

#[test]
fn resize_pane_defaults_the_size_to_one() {
    assert_eq!(
        parse_cli_command(&["koshi", "resize-pane", "--direction", "left"]),
        CliCommand::ResizePane {
            direction: DirectionArgument::Left,
            resize_amount_cells: 1,
            pane_id: None,
            client_id: None,
        }
    );
}

#[test]
fn resize_pane_accepts_a_negative_size_in_both_spellings() {
    assert_eq!(
        parse_cli_command(&["koshi", "resize-pane", "--direction", "up", "--size", "-3"]),
        CliCommand::ResizePane {
            direction: DirectionArgument::Up,
            resize_amount_cells: -3,
            pane_id: None,
            client_id: None,
        }
    );
    assert_eq!(
        parse_cli_command(&["koshi", "resize-pane", "--direction", "up", "--size=-3"]),
        CliCommand::ResizePane {
            direction: DirectionArgument::Up,
            resize_amount_cells: -3,
            pane_id: None,
            client_id: None,
        }
    );
}

#[test]
fn resize_pane_requires_a_direction() {
    let cli_error = parse_cli_error(&["koshi", "resize-pane", "--size", "2"]);
    assert_eq!(cli_error.kind(), ErrorKind::MissingRequiredArgument);
    assert_eq!(cli_error.exit_code(), 2);
}

#[test]
fn place_pane_requires_a_tab_and_direction_or_a_stack_target() {
    let pane_flag = format!("pane-{}", build_fixed_test_uuid());
    for argument_values in [
        vec!["koshi", "place-pane"],
        vec![
            "koshi",
            "place-pane",
            "--pane",
            pane_flag.as_str(),
            "--direction",
            "left",
        ],
        vec![
            "koshi",
            "place-pane",
            "--pane",
            pane_flag.as_str(),
            "--tab",
            "logs",
        ],
    ] {
        assert_eq!(
            parse_cli_error(&argument_values).kind(),
            ErrorKind::MissingRequiredArgument
        );
    }
}

/// The `(action, command)` pair `argument_values` maps to, with the routing
/// layer's `--tab` answer `resolved_tab_id`.
fn build_cli_action_with_resolved_tab(
    argument_values: &[&str],
    resolved_tab_id: TabId,
) -> (ActionReference, Command) {
    parse_cli_command(argument_values)
        .build_action_command(
            &ResolvedTargets {
                session_id: None,
                tab_id: Some(resolved_tab_id),
                pane_id: None,
            },
            Direction::Right,
        )
        .expect("argument values must map to an action")
}

/// The `core:` action reference named `action_name`.
fn build_core_action_reference(action_name: &str) -> ActionReference {
    ActionReference::from_core_action_name(action_name).expect("action name is valid")
}

#[test]
fn place_pane_stack_onto_builds_a_stack_target_with_no_tab() {
    let pane_id = PaneId::from_uuid(build_fixed_test_uuid());
    let stack_pane_id = PaneId::new();
    let pane_flag = pane_id.to_string();
    let stack_flag = stack_pane_id.to_string();
    let parsed_command = parse_cli_command(&[
        "koshi",
        "place-pane",
        "--pane",
        &pane_flag,
        "--stack-onto",
        &stack_flag,
    ]);
    assert_eq!(parsed_command.get_target_tab_reference(), None);
    assert_eq!(parsed_command.get_target_pane_id(), Some(pane_id));
    assert!(!parsed_command.is_bare_dock_pane());
    assert_eq!(
        build_cli_action(&[
            "koshi",
            "place-pane",
            "--pane",
            &pane_flag,
            "--stack-onto",
            &stack_flag,
        ]),
        (
            build_core_action_reference("place-pane"),
            Command::PlacePane(PlacePaneArgs {
                source_pane_id: Some(pane_id),
                placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Stack {
                    target_pane_id: stack_pane_id,
                }),
            }),
        )
    );
}

#[test]
fn place_pane_without_a_pane_places_the_focused_pane() {
    let tab_id = TabId::from_uuid(build_fixed_test_uuid());
    let tab_flag = tab_id.to_string();
    assert_eq!(
        build_cli_action(&[
            "koshi",
            "place-pane",
            "--tab",
            &tab_flag,
            "--direction",
            "down",
        ]),
        (
            build_core_action_reference("place-pane"),
            Command::PlacePane(PlacePaneArgs {
                source_pane_id: None,
                placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Split {
                    destination_tab_id: tab_id,
                    anchor: PanePlacementAnchor::Tab,
                    direction: Direction::Down,
                }),
            }),
        )
    );
}

#[test]
fn place_pane_and_dock_pane_refuse_a_stack_target_with_a_tab_or_a_direction() {
    let stack_flag = PaneId::new().to_string();
    for verb in ["place-pane", "dock-pane"] {
        for argument_values in [
            vec!["koshi", verb, "--stack-onto", &stack_flag, "--tab", "logs"],
            vec![
                "koshi",
                verb,
                "--stack-onto",
                &stack_flag,
                "--direction",
                "left",
            ],
        ] {
            assert_eq!(
                parse_cli_error(&argument_values).kind(),
                ErrorKind::ArgumentConflict,
                "for {argument_values:?}"
            );
        }
    }
}

#[test]
fn undock_pane_floats_the_named_or_focused_pane_at_an_optional_cell() {
    let pane_id = PaneId::from_uuid(build_fixed_test_uuid());
    let pane_flag = pane_id.to_string();
    assert_eq!(
        build_cli_action(&["koshi", "undock-pane"]),
        (
            build_core_action_reference("undock-pane"),
            Command::PlacePane(PlacePaneArgs {
                source_pane_id: None,
                placement_target: PanePlacementTarget::Floating {
                    top_left_cell: None,
                },
            }),
        )
    );
    assert_eq!(
        build_cli_action(&[
            "koshi",
            "undock-pane",
            "--pane",
            &pane_flag,
            "--x",
            "5",
            "--y",
            "3",
        ]),
        (
            build_core_action_reference("undock-pane"),
            Command::PlacePane(PlacePaneArgs {
                source_pane_id: Some(pane_id),
                placement_target: PanePlacementTarget::Floating {
                    top_left_cell: Some(Point { column: 5, row: 3 }),
                },
            }),
        )
    );
    for argument_values in [
        vec!["koshi", "undock-pane", "--x", "5"],
        vec!["koshi", "undock-pane", "--y", "3"],
    ] {
        assert_eq!(
            parse_cli_error(&argument_values).kind(),
            ErrorKind::MissingRequiredArgument,
            "for {argument_values:?}"
        );
    }
}

#[test]
fn dock_pane_with_no_tab_is_bare_and_lands_on_its_right_side() {
    let tab_id = TabId::from_uuid(build_fixed_test_uuid());
    let parsed_command = parse_cli_command(&["koshi", "dock-pane"]);
    assert!(parsed_command.is_bare_dock_pane());
    assert_eq!(parsed_command.get_target_tab_reference(), None);
    assert_eq!(
        build_cli_action_with_resolved_tab(&["koshi", "dock-pane"], tab_id),
        (
            build_core_action_reference("dock-pane"),
            Command::PlacePane(PlacePaneArgs {
                source_pane_id: None,
                placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Split {
                    destination_tab_id: tab_id,
                    anchor: PanePlacementAnchor::Tab,
                    direction: Direction::Right,
                }),
            }),
        )
    );
}

#[test]
fn dock_pane_with_a_tab_or_a_stack_target_is_not_bare() {
    let pane_id = PaneId::from_uuid(build_fixed_test_uuid());
    let pane_flag = pane_id.to_string();
    let tab_id = TabId::new();
    let tab_flag = tab_id.to_string();
    let stack_pane_id = PaneId::new();
    let stack_flag = stack_pane_id.to_string();

    let tab_command = parse_cli_command(&[
        "koshi",
        "dock-pane",
        "--pane",
        &pane_flag,
        "--tab",
        &tab_flag,
        "--direction",
        "up",
    ]);
    assert!(!tab_command.is_bare_dock_pane());
    assert_eq!(
        tab_command.get_target_tab_reference(),
        Some(&TabReference::TabId(tab_id))
    );
    assert_eq!(
        tab_command.build_action_command(&ResolvedTargets::default(), Direction::Right),
        Some((
            build_core_action_reference("dock-pane"),
            Command::PlacePane(PlacePaneArgs {
                source_pane_id: Some(pane_id),
                placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Split {
                    destination_tab_id: tab_id,
                    anchor: PanePlacementAnchor::Tab,
                    direction: Direction::Up,
                }),
            }),
        ))
    );

    let stack_command = parse_cli_command(&["koshi", "dock-pane", "--stack-onto", &stack_flag]);
    assert!(!stack_command.is_bare_dock_pane());
    assert_eq!(stack_command.get_target_pane_id(), Some(stack_pane_id));
    assert_eq!(
        stack_command.build_action_command(&ResolvedTargets::default(), Direction::Right),
        Some((
            build_core_action_reference("dock-pane"),
            Command::PlacePane(PlacePaneArgs {
                source_pane_id: None,
                placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Stack {
                    target_pane_id: stack_pane_id,
                }),
            }),
        ))
    );
}

#[test]
fn dock_pane_all_docks_the_whole_floating_pane_that_holds_the_pane() {
    let pane_id = PaneId::from_uuid(build_fixed_test_uuid());
    let pane_flag = pane_id.to_string();
    let tab_id = TabId::from_uuid(build_fixed_test_uuid());
    let stack_pane_id = PaneId::new();
    let stack_flag = stack_pane_id.to_string();

    assert_eq!(
        build_cli_action_with_resolved_tab(
            &["koshi", "dock-pane", "--pane", &pane_flag, "--all"],
            tab_id
        ),
        (
            build_core_action_reference("dock-pane"),
            Command::DockFloatingPane(DockFloatingPaneArgs {
                pane_id: Some(pane_id),
                placement_target: Some(TiledPlacementTarget::Split {
                    destination_tab_id: tab_id,
                    anchor: PanePlacementAnchor::Tab,
                    direction: Direction::Right,
                }),
            }),
        )
    );
    assert_eq!(
        parse_cli_command(&["koshi", "dock-pane", "--all", "--stack-onto", &stack_flag])
            .build_action_command(&ResolvedTargets::default(), Direction::Right),
        Some((
            build_core_action_reference("dock-pane"),
            Command::DockFloatingPane(DockFloatingPaneArgs {
                pane_id: None,
                placement_target: Some(TiledPlacementTarget::Stack {
                    target_pane_id: stack_pane_id,
                }),
            }),
        ))
    );
}

#[test]
fn move_pane_with_x_and_y_moves_a_floating_pane_for_the_named_client() {
    let pane_id = PaneId::from_uuid(build_fixed_test_uuid());
    let pane_flag = pane_id.to_string();
    let client_id = ClientId::from_uuid(build_fixed_test_uuid());
    let client_flag = client_id.to_string();
    let argument_values = [
        "koshi",
        "move-pane",
        "--pane",
        &pane_flag,
        "--x",
        "12",
        "--y",
        "4",
        "--client",
        &client_flag,
    ];
    let parsed_command = parse_cli_command(&argument_values);
    assert_eq!(parsed_command.get_source_client_id(), Some(client_id));
    assert_eq!(parsed_command.get_target_client_id(), Some(client_id));
    assert_eq!(
        build_cli_action(&argument_values),
        (
            build_core_action_reference("move-floating-pane"),
            Command::MoveFloatingPane(MoveFloatingPaneArgs {
                pane_id,
                top_left_cell: Point { column: 12, row: 4 },
            }),
        )
    );
}

#[test]
fn move_pane_refuses_mixed_or_incomplete_forms() {
    let pane_flag = PaneId::new().to_string();
    let client_flag = ClientId::new().to_string();
    for (argument_values, expected_error_kind) in [
        (
            vec!["koshi", "move-pane"],
            ErrorKind::MissingRequiredArgument,
        ),
        (
            vec!["koshi", "move-pane", "--x", "5", "--y", "3"],
            ErrorKind::MissingRequiredArgument,
        ),
        (
            vec!["koshi", "move-pane", "--pane", &pane_flag, "--x", "5"],
            ErrorKind::MissingRequiredArgument,
        ),
        (
            vec!["koshi", "move-pane", "--pane", &pane_flag, "--y", "3"],
            ErrorKind::MissingRequiredArgument,
        ),
        (
            vec![
                "koshi",
                "move-pane",
                "--direction",
                "up",
                "--pane",
                &pane_flag,
                "--x",
                "5",
                "--y",
                "3",
            ],
            ErrorKind::ArgumentConflict,
        ),
        (
            vec![
                "koshi",
                "move-pane",
                "--direction",
                "up",
                "--client",
                &client_flag,
            ],
            ErrorKind::ArgumentConflict,
        ),
    ] {
        assert_eq!(
            parse_cli_error(&argument_values).kind(),
            expected_error_kind,
            "for {argument_values:?}"
        );
    }
}

#[test]
fn pin_and_unpin_pane_set_the_pin_of_the_named_or_focused_floating_pane() {
    let pane_id = PaneId::from_uuid(build_fixed_test_uuid());
    let pane_flag = pane_id.to_string();
    let client_id = ClientId::from_uuid(build_fixed_test_uuid());
    let client_flag = client_id.to_string();
    let pin_arguments = [
        "koshi",
        "pin-pane",
        "--pane",
        &pane_flag,
        "--client",
        &client_flag,
    ];
    assert_eq!(
        build_cli_action(&pin_arguments),
        (
            build_core_action_reference("pin-pane"),
            Command::SetFloatingPanePinned(SetFloatingPanePinnedArgs {
                pane_id: Some(pane_id),
                is_pinned: true,
            }),
        )
    );
    assert_eq!(
        parse_cli_command(&pin_arguments).get_source_client_id(),
        Some(client_id)
    );
    assert_eq!(
        build_cli_action(&["koshi", "unpin-pane"]),
        (
            build_core_action_reference("unpin-pane"),
            Command::SetFloatingPanePinned(SetFloatingPanePinnedArgs {
                pane_id: None,
                is_pinned: false,
            }),
        )
    );
}

#[test]
fn minimize_and_restore_pane_act_on_one_pane_or_with_all_on_every_pane() {
    let pane_id = PaneId::from_uuid(build_fixed_test_uuid());
    let pane_flag = pane_id.to_string();
    let client_id = ClientId::from_uuid(build_fixed_test_uuid());
    let client_flag = client_id.to_string();
    assert_eq!(
        build_cli_action(&["koshi", "minimize-pane", "--pane", &pane_flag]),
        (
            build_core_action_reference("minimize-pane"),
            Command::SetFloatingPaneMinimized(SetFloatingPaneMinimizedArgs {
                pane_id: Some(pane_id),
                is_minimized: true,
            }),
        )
    );
    assert_eq!(
        build_cli_action(&["koshi", "restore-pane"]),
        (
            build_core_action_reference("restore-pane"),
            Command::SetFloatingPaneMinimized(SetFloatingPaneMinimizedArgs {
                pane_id: None,
                is_minimized: false,
            }),
        )
    );
    let minimize_all_arguments = ["koshi", "minimize-pane", "--all", "--client", &client_flag];
    assert_eq!(
        build_cli_action(&minimize_all_arguments),
        (
            build_core_action_reference("minimize-all-floating-panes"),
            Command::SetAllFloatingPanesMinimized(SetAllFloatingPanesMinimizedArgs {
                is_minimized: true,
            }),
        )
    );
    assert_eq!(
        parse_cli_command(&minimize_all_arguments).get_source_client_id(),
        Some(client_id)
    );
    assert_eq!(
        build_cli_action(&["koshi", "restore-pane", "--all"]),
        (
            build_core_action_reference("restore-all-floating-panes"),
            Command::SetAllFloatingPanesMinimized(SetAllFloatingPanesMinimizedArgs {
                is_minimized: false,
            }),
        )
    );
    for verb in ["minimize-pane", "restore-pane"] {
        assert_eq!(
            parse_cli_error(&["koshi", verb, "--pane", &pane_flag, "--all"]).kind(),
            ErrorKind::ArgumentConflict,
            "for {verb}"
        );
    }
}

#[test]
fn new_pane_floating_builds_a_floating_placement_from_every_flag() {
    let client_id = ClientId::from_uuid(build_fixed_test_uuid());
    let client_flag = client_id.to_string();
    assert_eq!(
        build_cli_action(&["koshi", "new-pane", "--floating"]),
        (
            build_core_action_reference("new-pane"),
            Command::NewPane(NewPaneArgs {
                placement: NewPanePlacement::Floating {
                    size: None,
                    top_left_cell: None,
                    is_pinned: false,
                },
                working_directory: None,
                spawn_spec: None,
                client_id: None,
            }),
        )
    );
    assert_eq!(
        build_cli_action(&[
            "koshi",
            "new-pane",
            "--floating",
            "--pinned",
            "--x",
            "5",
            "--y",
            "3",
            "--cols",
            "80",
            "--rows",
            "60%",
            "--client",
            &client_flag,
        ]),
        (
            build_core_action_reference("new-pane"),
            Command::NewPane(NewPaneArgs {
                placement: NewPanePlacement::Floating {
                    size: Some(FloatingPaneSize {
                        width: FloatingPaneDimension::Cells(NonZeroU16::new(80).unwrap()),
                        height: FloatingPaneDimension::Percent(AxisPercent::try_from(60).unwrap()),
                    }),
                    top_left_cell: Some(Point { column: 5, row: 3 }),
                    is_pinned: true,
                },
                working_directory: None,
                spawn_spec: None,
                client_id: Some(client_id),
            }),
        )
    );
}

#[test]
fn run_floating_builds_a_floating_placement_with_the_spawn_spec() {
    let (action_reference, command) =
        build_cli_action(&["koshi", "run", "--floating", "--", "htop", "-d", "5"]);
    assert_eq!(action_reference, build_core_action_reference("run"));
    let Command::NewPane(new_pane_args) = command else {
        panic!("run builds a new-pane command, not {command:?}");
    };
    assert_eq!(
        new_pane_args.placement,
        NewPanePlacement::Floating {
            size: None,
            top_left_cell: None,
            is_pinned: false,
        }
    );
    assert_eq!(
        new_pane_args.spawn_spec,
        Some(build_spawn_spec_from_arguments(&[
            "htop".to_string(),
            "-d".to_string(),
            "5".to_string(),
        ]))
    );
}

#[test]
fn new_pane_floating_refuses_tiled_flags_and_incomplete_pairs() {
    let pane_flag = PaneId::new().to_string();
    for (argument_values, expected_error_kind) in [
        (
            vec!["koshi", "new-pane", "--floating", "--direction", "left"],
            ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "new-pane", "--floating", "--stacked"],
            ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "new-pane", "--floating", "--pane", &pane_flag],
            ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "new-pane", "--floating", "--tab", "logs"],
            ErrorKind::ArgumentConflict,
        ),
        (
            vec!["koshi", "new-pane", "--floating", "--x", "5"],
            ErrorKind::MissingRequiredArgument,
        ),
        (
            vec!["koshi", "new-pane", "--floating", "--cols", "80"],
            ErrorKind::MissingRequiredArgument,
        ),
        (
            vec!["koshi", "new-pane", "--pinned"],
            ErrorKind::MissingRequiredArgument,
        ),
        (
            vec!["koshi", "new-pane", "--x", "5", "--y", "3"],
            ErrorKind::MissingRequiredArgument,
        ),
        (
            vec!["koshi", "run", "--floating", "--stacked", "--", "htop"],
            ErrorKind::ArgumentConflict,
        ),
    ] {
        assert_eq!(
            parse_cli_error(&argument_values).kind(),
            expected_error_kind,
            "for {argument_values:?}"
        );
    }
}

#[test]
fn floating_pane_dimension_parses_cells_and_percents_and_refuses_the_rest() {
    assert_eq!(
        parse_floating_pane_dimension("80"),
        Ok(FloatingPaneDimension::Cells(NonZeroU16::new(80).unwrap()))
    );
    assert_eq!(
        parse_floating_pane_dimension("65535"),
        Ok(FloatingPaneDimension::Cells(
            NonZeroU16::new(65535).unwrap()
        ))
    );
    assert_eq!(
        parse_floating_pane_dimension("1%"),
        Ok(FloatingPaneDimension::Percent(
            AxisPercent::try_from(1).unwrap()
        ))
    );
    assert_eq!(
        parse_floating_pane_dimension("100%"),
        Ok(FloatingPaneDimension::Percent(
            AxisPercent::try_from(100).unwrap()
        ))
    );
    for refused_percent in ["0%", "101%", "300%", "%", "-5%", "abc%"] {
        assert_eq!(
            parse_floating_pane_dimension(refused_percent),
            Err(format!(
                "`{refused_percent}` is not a percent from 1% to 100%"
            ))
        );
    }
    for refused_size in ["0", "65536", "-1", "abc", ""] {
        assert_eq!(
            parse_floating_pane_dimension(refused_size),
            Err(format!(
                "`{refused_size}` is not a size; give cells from 1 to 65535, like `80`, or a percent, like `60%`"
            ))
        );
    }
    assert_eq!(
        parse_cli_error(&[
            "koshi",
            "new-pane",
            "--floating",
            "--cols",
            "0",
            "--rows",
            "5"
        ])
        .kind(),
        ErrorKind::ValueValidation
    );
}

#[test]
fn input_parses_its_text_target_and_enter_flag() {
    assert_eq!(
        parse_cli_command(&["koshi", "input", "ls"]),
        CliCommand::Input {
            input_text: "ls".to_string(),
            pane_id: None,
            should_leave_input_at_prompt: false,
        }
    );
    let pane_flag = format!("pane-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_command(&[
            "koshi",
            "input",
            "--pane",
            &pane_flag,
            "--no-enter",
            "ls -la"
        ]),
        CliCommand::Input {
            input_text: "ls -la".to_string(),
            pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
            should_leave_input_at_prompt: true,
        }
    );
}

/// Text that starts with `-` is text, not a flag: `koshi input "-la"` types
/// `-la`. A real flag still parses as a flag on either side of the text.
#[test]
fn input_takes_text_that_starts_with_a_dash() {
    assert_eq!(
        parse_cli_command(&["koshi", "input", "-la"]),
        CliCommand::Input {
            input_text: "-la".to_string(),
            pane_id: None,
            should_leave_input_at_prompt: false,
        }
    );

    // A flag AFTER the text is still a flag, not more text.
    assert_eq!(
        parse_cli_command(&["koshi", "input", "ls", "--no-enter"]),
        CliCommand::Input {
            input_text: "ls".to_string(),
            pane_id: None,
            should_leave_input_at_prompt: true,
        }
    );
}

#[test]
fn input_requires_its_text() {
    let cli_error = parse_cli_error(&["koshi", "input"]);
    assert_eq!(cli_error.kind(), ErrorKind::MissingRequiredArgument);
}

/// The text travels as typed. A carriage return — the byte the Enter key
/// sends — follows it unless `--no-enter` is given.
#[test]
fn input_appends_enter_unless_no_enter_is_given() {
    let pane_flag = format!("pane-{}", build_fixed_test_uuid());

    let (action_reference, command) =
        build_cli_action(&["koshi", "input", "--pane", &pane_flag, "ls"]);
    assert_eq!(
        action_reference,
        ActionReference::from_core_action_name("write-to-pane").expect("valid")
    );
    assert_eq!(
        command,
        Command::WriteToPane(WriteToPaneArgs {
            pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
            pane_input_bytes: b"ls\r".to_vec(),
        })
    );

    let (_, command) = build_cli_action(&["koshi", "input", "--no-enter", "ls"]);
    assert_eq!(
        command,
        Command::WriteToPane(WriteToPaneArgs {
            pane_id: None,
            pane_input_bytes: b"ls".to_vec(),
        })
    );
}

#[test]
fn close_tab_parses_target_and_force() {
    let tab_flag = format!("tab-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_command(&["koshi", "close-tab", "--tab", &tab_flag, "--force"]),
        CliCommand::CloseTab {
            tab_reference: Some(TabReference::TabId(TabId::from_uuid(
                build_fixed_test_uuid()
            ))),
            session_reference: None,
            should_force_close: true,
        }
    );
    // A value that does not read as a tab id is taken as a tab name.
    assert_eq!(
        parse_cli_command(&["koshi", "close-tab", "--tab", "logs"]),
        CliCommand::CloseTab {
            tab_reference: Some(TabReference::TabName("logs".to_string())),
            session_reference: None,
            should_force_close: false,
        }
    );
}

#[test]
fn move_tab_requires_an_index() {
    assert_eq!(
        parse_cli_command(&["koshi", "move-tab", "--index", "2"]),
        CliCommand::MoveTab {
            tab_index: 2,
            tab_reference: None,
        }
    );
    let cli_error = parse_cli_error(&["koshi", "move-tab"]);
    assert_eq!(cli_error.kind(), ErrorKind::MissingRequiredArgument);
}

#[test]
fn focus_tab_takes_exactly_one_of_index_or_tab() {
    assert_eq!(
        parse_cli_command(&["koshi", "focus-tab", "--index", "1"]),
        CliCommand::FocusTab {
            tab_index: Some(1),
            tab_reference: None,
            client_id: None,
        }
    );
    let tab_flag = format!("tab-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_command(&["koshi", "focus-tab", "--tab", &tab_flag]),
        CliCommand::FocusTab {
            tab_index: None,
            tab_reference: Some(TabReference::TabId(TabId::from_uuid(
                build_fixed_test_uuid()
            ))),
            client_id: None,
        }
    );

    let both_targets_error =
        parse_cli_error(&["koshi", "focus-tab", "--index", "1", "--tab", &tab_flag]);
    assert_eq!(both_targets_error.kind(), ErrorKind::ArgumentConflict);
    let no_target_error = parse_cli_error(&["koshi", "focus-tab"]);
    assert_eq!(no_target_error.kind(), ErrorKind::MissingRequiredArgument);
}

#[test]
fn tab_focus_commands_take_an_optional_client() {
    let client_flag = format!("client-{}", build_fixed_test_uuid());
    let client_id = ClientId::from_uuid(build_fixed_test_uuid());
    assert_eq!(
        parse_cli_command(&[
            "koshi",
            "focus-tab",
            "--index",
            "1",
            "--client",
            &client_flag
        ]),
        CliCommand::FocusTab {
            tab_index: Some(1),
            tab_reference: None,
            client_id: Some(client_id),
        }
    );
    assert_eq!(
        parse_cli_command(&["koshi", "next-tab", "--client", &client_flag]),
        CliCommand::NextTab {
            client_id: Some(client_id),
        }
    );
    assert_eq!(
        parse_cli_command(&["koshi", "previous-tab", "--client", &client_flag]),
        CliCommand::PreviousTab {
            client_id: Some(client_id),
        }
    );

    // The client rides into the mapped command for all three verbs.
    let (_, mapped_command) = build_cli_action(&["koshi", "next-tab", "--client", &client_flag]);
    assert_eq!(
        mapped_command,
        Command::FocusTab(FocusTabArgs {
            focus_target: TabTarget::Next,
            client_id: Some(client_id),
        })
    );
    let (_, mapped_command) = build_cli_action(&[
        "koshi",
        "focus-tab",
        "--tab",
        &format!("tab-{}", build_fixed_test_uuid()),
        "--client",
        &client_flag,
    ]);
    assert_eq!(
        mapped_command,
        Command::FocusTab(FocusTabArgs {
            focus_target: TabTarget::Id(TabId::from_uuid(build_fixed_test_uuid())),
            client_id: Some(client_id),
        })
    );
}

#[test]
fn focus_pane_requires_a_pane_and_takes_an_optional_client() {
    let cli_error = parse_cli_error(&["koshi", "focus-pane"]);
    assert_eq!(cli_error.kind(), ErrorKind::MissingRequiredArgument);

    let pane_flag = format!("pane-{}", build_fixed_test_uuid());
    let client_flag = format!("client-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_command(&[
            "koshi",
            "focus-pane",
            "--pane",
            &pane_flag,
            "--client",
            &client_flag
        ]),
        CliCommand::FocusPane {
            pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
            should_focus_next_floating_pane: false,
            should_focus_previous_floating_pane: false,
            client_id: Some(ClientId::from_uuid(build_fixed_test_uuid())),
        }
    );
}

#[test]
fn focus_pane_next_and_previous_floating_build_the_floating_focus_targets() {
    let client_flag = format!("client-{}", build_fixed_test_uuid());
    assert_eq!(
        build_cli_action(&["koshi", "focus-pane", "--next-floating"]),
        (
            ActionReference::from_core_action_name("focus-next-floating-pane").unwrap(),
            Command::FocusPane(FocusPaneArgs {
                focus_target: FocusTarget::NextFloatingPane,
                client_id: None,
            }),
        )
    );
    assert_eq!(
        build_cli_action(&[
            "koshi",
            "focus-pane",
            "--previous-floating",
            "--client",
            &client_flag
        ]),
        (
            ActionReference::from_core_action_name("focus-previous-floating-pane").unwrap(),
            Command::FocusPane(FocusPaneArgs {
                focus_target: FocusTarget::PreviousFloatingPane,
                client_id: Some(ClientId::from_uuid(build_fixed_test_uuid())),
            }),
        )
    );
}

#[test]
fn focus_pane_takes_exactly_one_of_pane_next_floating_and_previous_floating() {
    let pane_flag = format!("pane-{}", build_fixed_test_uuid());
    for argument_values in [
        vec![
            "koshi",
            "focus-pane",
            "--pane",
            &pane_flag,
            "--next-floating",
        ],
        vec![
            "koshi",
            "focus-pane",
            "--pane",
            &pane_flag,
            "--previous-floating",
        ],
        vec![
            "koshi",
            "focus-pane",
            "--next-floating",
            "--previous-floating",
        ],
    ] {
        assert_eq!(
            parse_cli_error(&argument_values).kind(),
            ErrorKind::ArgumentConflict,
            "for {argument_values:?}"
        );
    }
}

#[test]
fn run_takes_its_command_after_the_separator() {
    assert_eq!(
        parse_cli_command(&["koshi", "run", "--", "htop", "-d", "5"]),
        CliCommand::Run {
            new_pane_flags: NewPaneFlags {
                direction: None,
                should_stack: false,
                should_float: false,
                should_pin: false,
                top_left_column: None,
                top_left_row: None,
                floating_pane_width: None,
                floating_pane_height: None,
                pane_id: None,
                session_reference: None,
                tab_reference: None,
                client_id: None,
            },
            command_arguments: vec!["htop".to_string(), "-d".to_string(), "5".to_string()],
        }
    );
    assert_eq!(
        parse_cli_command(&["koshi", "run", "--direction", "down", "--", "htop"]),
        CliCommand::Run {
            new_pane_flags: NewPaneFlags {
                direction: Some(DirectionArgument::Down),
                should_stack: false,
                should_float: false,
                should_pin: false,
                top_left_column: None,
                top_left_row: None,
                floating_pane_width: None,
                floating_pane_height: None,
                pane_id: None,
                session_reference: None,
                tab_reference: None,
                client_id: None,
            },
            command_arguments: vec!["htop".to_string()],
        }
    );
}

#[test]
fn run_takes_an_optional_source_pane() {
    let pane_flag = format!("pane-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_command(&["koshi", "run", "--pane", &pane_flag, "--", "htop"]),
        CliCommand::Run {
            new_pane_flags: NewPaneFlags {
                direction: None,
                should_stack: false,
                should_float: false,
                should_pin: false,
                top_left_column: None,
                top_left_row: None,
                floating_pane_width: None,
                floating_pane_height: None,
                pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
                session_reference: None,
                tab_reference: None,
                client_id: None,
            },
            command_arguments: vec!["htop".to_string()],
        }
    );

    // The source pane rides into the mapped command.
    let (_, mapped_command) =
        build_cli_action(&["koshi", "run", "--pane", &pane_flag, "--", "htop"]);
    assert_eq!(
        mapped_command,
        Command::NewPane(NewPaneArgs {
            placement: NewPanePlacement::Split {
                source_pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
                tab_id: None,
                direction: Direction::Right,
            },
            working_directory: None,
            spawn_spec: Some(SpawnSpec {
                environment_variable_removals: Default::default(),
                program: PathBuf::from("htop"),
                arguments: vec![],
                working_directory: None,
                environment_variables: BTreeMap::new(),
                shell_kind: ShellKind::Other("htop".to_string()),
            }),
            client_id: None,
        })
    );
}

#[test]
fn run_without_a_command_is_a_usage_error() {
    let bare_run_error = parse_cli_error(&["koshi", "run"]);
    assert_eq!(bare_run_error.kind(), ErrorKind::MissingRequiredArgument);
    let empty_run_error = parse_cli_error(&["koshi", "run", "--"]);
    assert_eq!(empty_run_error.kind(), ErrorKind::MissingRequiredArgument);
}

#[test]
fn run_rejects_a_command_not_behind_the_separator() {
    let cli_error = parse_cli_error(&["koshi", "run", "htop"]);
    assert_eq!(cli_error.kind(), ErrorKind::UnknownArgument);
}

#[test]
fn run_direction_and_stacked_conflict() {
    let cli_error = parse_cli_error(&[
        "koshi",
        "run",
        "--direction",
        "up",
        "--stacked",
        "--",
        "htop",
    ]);
    assert_eq!(cli_error.kind(), ErrorKind::ArgumentConflict);
}

// --- Id parsing ---

#[test]
fn ids_parse_prefixed_and_bare_forms() {
    let bare_uuid_text = build_fixed_test_uuid().to_string();
    assert_eq!(
        parse_cli_command(&["koshi", "close-pane", "--pane", &bare_uuid_text]),
        CliCommand::ClosePane {
            pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
            should_force_close: false,
            should_close_floating_pane: false,
        }
    );
    let prefixed = format!("pane-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_command(&["koshi", "close-pane", "--pane", &prefixed]),
        CliCommand::ClosePane {
            pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
            should_force_close: false,
            should_close_floating_pane: false,
        }
    );
}

#[test]
fn an_id_of_the_wrong_kind_is_a_usage_error() {
    let tab_id_text = format!("tab-{}", build_fixed_test_uuid());
    let cli_error = parse_cli_error(&["koshi", "close-pane", "--pane", &tab_id_text]);
    assert_eq!(cli_error.kind(), ErrorKind::ValueValidation);
    assert_eq!(cli_error.exit_code(), 2);
}

#[test]
fn a_malformed_id_is_a_usage_error() {
    let cli_error = parse_cli_error(&["koshi", "close-pane", "--pane", "not-a-uuid"]);
    assert_eq!(cli_error.kind(), ErrorKind::ValueValidation);
    assert_eq!(cli_error.exit_code(), 2);
}

// --- Value parsers, called directly ---

#[test]
fn each_id_parser_takes_its_own_prefix_a_bare_uuid_and_nothing_else() {
    let uuid = build_fixed_test_uuid();
    assert_eq!(
        parse_pane_id(&format!("pane-{uuid}")),
        Ok(PaneId::from_uuid(uuid))
    );
    assert_eq!(
        parse_pane_id(&uuid.to_string()),
        Ok(PaneId::from_uuid(uuid))
    );
    assert_eq!(
        parse_pane_id(&format!("tab-{uuid}")),
        Err("expected `pane-<uuid>` or a bare UUID".to_string())
    );

    assert_eq!(
        parse_client_id(&format!("client-{uuid}")),
        Ok(ClientId::from_uuid(uuid))
    );
    assert_eq!(
        parse_client_id("amber-fox"),
        Err("expected `client-<uuid>` or a bare UUID".to_string())
    );

    assert_eq!(
        parse_session_id(&format!("session-{uuid}")),
        Ok(SessionId::from_uuid(uuid))
    );
    assert_eq!(
        parse_session_id(""),
        Err("expected `session-<uuid>` or a bare UUID".to_string())
    );
}

/// The prefix is stripped once, so a value carrying it twice is neither a
/// prefixed id nor a bare UUID.
#[test]
fn a_doubled_id_prefix_is_refused() {
    let doubled_prefix_pane_id_text = format!("pane-pane-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_pane_id(&doubled_prefix_pane_id_text),
        Err("expected `pane-<uuid>` or a bare UUID".to_string())
    );
}

#[test]
fn parse_session_reference_reads_an_id_a_name_and_refuses_an_empty_value() {
    let uuid = build_fixed_test_uuid();
    assert_eq!(
        parse_session_reference(&format!("session-{uuid}")),
        Ok(SessionReference::SessionId(SessionId::from_uuid(uuid)))
    );
    assert_eq!(
        parse_session_reference(&uuid.to_string()),
        Ok(SessionReference::SessionId(SessionId::from_uuid(uuid)))
    );
    assert_eq!(
        parse_session_reference("work"),
        Ok(SessionReference::SessionName("work".to_string()))
    );
    // Another kind's id does not read as a session id, so it is kept whole as
    // a name.
    let tab_id_text = format!("tab-{uuid}");
    assert_eq!(
        parse_session_reference(&tab_id_text),
        Ok(SessionReference::SessionName(tab_id_text.clone()))
    );
    assert_eq!(
        parse_session_reference(""),
        Err("expected a session id or name".to_string())
    );
}

#[test]
fn parse_session_reference_reads_an_owned_id_and_refuses_any_other_slash_form() {
    let uuid = build_fixed_test_uuid();
    assert_eq!(
        parse_session_reference(&format!("1001/session-{uuid}")),
        Ok(SessionReference::OwnedSessionId(OwnedSessionId {
            owner_user_id: 1001,
            session_id: SessionId::from_uuid(uuid),
        }))
    );
    assert_eq!(
        parse_session_reference("1001/work"),
        Err("expected `<user id>/session-<uuid>`, such as `1001/session-<uuid>`".to_string())
    );
}

#[test]
fn parse_tab_reference_reads_an_id_a_name_and_refuses_an_empty_value() {
    let uuid = build_fixed_test_uuid();
    assert_eq!(
        parse_tab_reference(&format!("tab-{uuid}")),
        Ok(TabReference::TabId(TabId::from_uuid(uuid)))
    );
    assert_eq!(
        parse_tab_reference(&uuid.to_string()),
        Ok(TabReference::TabId(TabId::from_uuid(uuid)))
    );
    assert_eq!(
        parse_tab_reference("logs"),
        Ok(TabReference::TabName("logs".to_string()))
    );
    let pane_id_text = format!("pane-{uuid}");
    assert_eq!(
        parse_tab_reference(&pane_id_text),
        Ok(TabReference::TabName(pane_id_text.clone()))
    );
    assert_eq!(
        parse_tab_reference(""),
        Err("expected a tab id or name".to_string())
    );
}

#[test]
fn parse_event_filter_keeps_any_text_and_refuses_an_empty_value() {
    assert_eq!(parse_event_filter("pane"), Ok("pane".to_string()));
    assert_eq!(parse_event_filter("TabMoved"), Ok("TabMoved".to_string()));
    assert_eq!(parse_event_filter(" "), Ok(" ".to_string()));
    assert_eq!(parse_event_filter("☕"), Ok("☕".to_string()));
    assert_eq!(
        parse_event_filter(""),
        Err("expected part of an event name, such as pane or TabMoved".to_string())
    );
}

#[test]
fn parse_event_age_reads_a_count_and_one_unit_character() {
    const EXPECTED_DURATION_ERROR: &str = "expected a length such as 30s, 15m, 24h or 7d";

    assert_eq!(parse_event_age("45s"), Ok(Duration::from_secs(45)));
    assert_eq!(parse_event_age("5m"), Ok(Duration::from_secs(300)));
    assert_eq!(parse_event_age("2h"), Ok(Duration::from_secs(7_200)));
    assert_eq!(parse_event_age("7d"), Ok(Duration::from_secs(604_800)));
    assert_eq!(parse_event_age("0s"), Ok(Duration::ZERO));
    assert_eq!(parse_event_age("007h"), Ok(Duration::from_secs(25_200)));

    for refused_text in ["", "5", "s", "5w", "5S", "5 s", "-5s", "never", "五s"] {
        assert_eq!(
            parse_event_age(refused_text),
            Err(EXPECTED_DURATION_ERROR.to_string()),
            "for {refused_text:?}"
        );
    }
    // The count is checked for digits before it is read as a number.
    assert_eq!(
        parse_event_age("99999999999999999999x9s"),
        Err(EXPECTED_DURATION_ERROR.to_string())
    );
}

#[test]
fn parse_event_age_takes_up_to_u64_seconds_and_names_that_limit_past_it() {
    const TOO_LONG_DURATION_ERROR: &str = "a length is at most 18446744073709551615s";

    assert_eq!(
        parse_event_age("18446744073709551615s"),
        Ok(Duration::from_secs(u64::MAX))
    );
    // 213503982334601 days is the most days that fit in u64 seconds.
    assert_eq!(
        parse_event_age("213503982334601d"),
        Ok(Duration::from_secs(18_446_744_073_709_526_400))
    );
    // One day more, u64::MAX days, and a count one past u64::MAX.
    for refused_text in [
        "213503982334602d",
        "18446744073709551615d",
        "18446744073709551616s",
    ] {
        assert_eq!(
            parse_event_age(refused_text),
            Err(TOO_LONG_DURATION_ERROR.to_string()),
            "for {refused_text:?}"
        );
    }
}

#[test]
fn resolve_tab_reference_id_yields_an_id_only_when_the_flag_carried_one() {
    let tab_id = TabId::from_uuid(build_fixed_test_uuid());
    assert_eq!(
        resolve_tab_reference_id(&Some(TabReference::TabId(tab_id))),
        Some(tab_id)
    );
    assert_eq!(
        resolve_tab_reference_id(&Some(TabReference::TabName("logs".to_string()))),
        None
    );
    assert_eq!(resolve_tab_reference_id(&None), None);
}

#[test]
fn build_spawn_spec_from_arguments_takes_the_first_token_as_the_program() {
    assert_eq!(
        build_spawn_spec_from_arguments(&["htop".to_string(), "-d".to_string(), "5".to_string()]),
        SpawnSpec {
            environment_variable_removals: Default::default(),
            program: PathBuf::from("htop"),
            arguments: vec!["-d".to_string(), "5".to_string()],
            working_directory: None,
            environment_variables: BTreeMap::new(),
            shell_kind: ShellKind::Other("htop".to_string()),
        }
    );
    // The shell kind is the program path's file stem, lowercased.
    assert_eq!(
        build_spawn_spec_from_arguments(&["/bin/BASH".to_string()]).shell_kind,
        ShellKind::Bash
    );
    assert_eq!(
        build_spawn_spec_from_arguments(&["./scripts/deploy.sh".to_string()]).shell_kind,
        ShellKind::Other("deploy".to_string())
    );
}

#[test]
#[should_panic(expected = "index out of bounds")]
fn build_spawn_spec_from_arguments_panics_on_empty_arguments() {
    build_spawn_spec_from_arguments(&[]);
}

#[test]
fn a_session_reference_prints_as_the_user_named_it() {
    let uuid = build_fixed_test_uuid();
    assert_eq!(
        SessionReference::SessionId(SessionId::from_uuid(uuid)).to_string(),
        format!("session-{uuid}")
    );
    assert_eq!(
        SessionReference::SessionName("work".to_string()).to_string(),
        "work"
    );
    assert_eq!(SessionReference::SessionName(String::new()).to_string(), "");
    assert_eq!(
        SessionReference::OwnedSessionId(OwnedSessionId {
            owner_user_id: 1001,
            session_id: SessionId::from_uuid(uuid),
        })
        .to_string(),
        format!("1001/session-{uuid}")
    );
}

// --- Action mapping ---

#[test]
fn action_subcommands_map_to_their_exact_commands() {
    let pane_id = PaneId::from_uuid(build_fixed_test_uuid());
    let pane_flag = format!("pane-{}", build_fixed_test_uuid());
    let tab_id = TabId::from_uuid(build_fixed_test_uuid());
    let tab_flag = format!("tab-{}", build_fixed_test_uuid());
    let command_cases: Vec<(Vec<&str>, &str, Command)> = vec![
        (
            vec!["koshi", "new-pane", "--direction", "right"],
            "new-pane",
            Command::NewPane(NewPaneArgs {
                placement: NewPanePlacement::Split {
                    source_pane_id: None,
                    tab_id: None,
                    direction: Direction::Right,
                },
                working_directory: None,
                spawn_spec: None,
                client_id: None,
            }),
        ),
        (
            vec!["koshi", "new-pane", "--stacked", "--pane", &pane_flag],
            "new-pane",
            Command::NewPane(NewPaneArgs {
                placement: NewPanePlacement::Stacked {
                    source_pane_id: Some(pane_id),
                    tab_id: None,
                },
                working_directory: None,
                spawn_spec: None,
                client_id: None,
            }),
        ),
        (
            vec!["koshi", "close-pane", "--force"],
            "close-pane",
            Command::ClosePane(ClosePaneArgs {
                pane_id: None,
                should_force_close: true,
                should_kill_process_tree: false,
            }),
        ),
        (
            vec![
                "koshi",
                "close-pane",
                "--pane",
                &pane_flag,
                "--all",
                "--force",
            ],
            "close-pane",
            Command::CloseFloatingPane(CloseFloatingPaneArgs {
                pane_id: Some(pane_id),
                should_force_close: true,
                should_kill_process_tree: false,
            }),
        ),
        (
            vec![
                "koshi",
                "resize-pane",
                "--direction",
                "left",
                "--size",
                "-5",
            ],
            "resize-pane",
            Command::ResizePane(ResizePaneArgs {
                pane_id: None,
                direction: Direction::Left,
                resize_amount_cells: -5,
            }),
        ),
        (
            vec!["koshi", "move-pane", "--direction", "up"],
            "move-pane",
            Command::MovePane(MovePaneArgs {
                pane_id: None,
                direction: Direction::Up,
            }),
        ),
        (
            vec![
                "koshi",
                "move-pane",
                "--direction",
                "up",
                "--pane",
                &pane_flag,
            ],
            "move-pane",
            Command::MovePane(MovePaneArgs {
                pane_id: Some(pane_id),
                direction: Direction::Up,
            }),
        ),
        (
            vec![
                "koshi",
                "place-pane",
                "--pane",
                &pane_flag,
                "--tab",
                &tab_flag,
                "--direction",
                "left",
            ],
            "place-pane",
            Command::PlacePane(PlacePaneArgs {
                source_pane_id: Some(pane_id),
                placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Split {
                    destination_tab_id: tab_id,
                    anchor: PanePlacementAnchor::Tab,
                    direction: Direction::Left,
                }),
            }),
        ),
        (
            vec![
                "koshi",
                "scroll-pane",
                "--lines",
                "-5",
                "--pane",
                &pane_flag,
            ],
            "scroll-pane",
            Command::ScrollPane(ScrollPaneArgs {
                pane_id: Some(pane_id),
                scroll_line_count: -5,
            }),
        ),
        (
            vec!["koshi", "toggle-pane-fullscreen"],
            "toggle-pane-fullscreen",
            Command::TogglePaneFullscreen,
        ),
        (
            vec!["koshi", "new-tab"],
            "new-tab",
            Command::NewTab(NewTabArgs {
                working_directory: None,
                client_id: None,
            }),
        ),
        (
            vec!["koshi", "close-tab", "--tab", &tab_flag],
            "close-tab",
            Command::CloseTab(CloseTabArgs {
                tab_id: Some(tab_id),
                should_force_close: false,
                should_kill_process_tree: false,
            }),
        ),
        (
            vec!["koshi", "next-tab"],
            "next-tab",
            Command::FocusTab(FocusTabArgs {
                focus_target: TabTarget::Next,
                client_id: None,
            }),
        ),
        (
            vec!["koshi", "previous-tab"],
            "previous-tab",
            Command::FocusTab(FocusTabArgs {
                focus_target: TabTarget::Previous,
                client_id: None,
            }),
        ),
        (
            vec!["koshi", "move-tab", "--index", "3", "--tab", &tab_flag],
            "move-tab",
            Command::MoveTab(MoveTabArgs {
                tab_id: Some(tab_id),
                target_tab_index: 3,
            }),
        ),
        (
            vec!["koshi", "focus-tab", "--index", "0"],
            "focus-tab",
            Command::FocusTab(FocusTabArgs {
                focus_target: TabTarget::Index(0),
                client_id: None,
            }),
        ),
        (
            vec!["koshi", "focus-tab", "--tab", &tab_flag],
            "focus-tab",
            Command::FocusTab(FocusTabArgs {
                focus_target: TabTarget::Id(tab_id),
                client_id: None,
            }),
        ),
        (
            vec!["koshi", "focus-pane", "--pane", &pane_flag],
            "focus-pane",
            Command::FocusPane(FocusPaneArgs {
                focus_target: FocusTarget::Pane(pane_id),
                client_id: None,
            }),
        ),
        (
            vec!["koshi", "lock"],
            "lock",
            Command::SetLockMode(LockModeArgs {
                is_locked: true,
                client_id: None,
            }),
        ),
        (
            vec!["koshi", "unlock"],
            "unlock",
            Command::SetLockMode(LockModeArgs {
                is_locked: false,
                client_id: None,
            }),
        ),
        (
            vec!["koshi", "toggle-lock"],
            "toggle-lock",
            Command::ToggleLockMode(ToggleLockModeArgs::default()),
        ),
        (
            vec!["koshi", "run", "--stacked", "--", "htop", "-d", "5"],
            "run",
            Command::NewPane(NewPaneArgs {
                placement: NewPanePlacement::Stacked {
                    source_pane_id: None,
                    tab_id: None,
                },
                working_directory: None,
                spawn_spec: Some(SpawnSpec {
                    environment_variable_removals: Default::default(),
                    program: PathBuf::from("htop"),
                    arguments: vec!["-d".to_string(), "5".to_string()],
                    working_directory: None,
                    environment_variables: BTreeMap::new(),
                    shell_kind: ShellKind::Other("htop".to_string()),
                }),
                client_id: None,
            }),
        ),
    ];

    for (argument_values, action_name, expected_command) in command_cases {
        let (action_reference, mapped_command) = build_cli_action(&argument_values);
        assert_eq!(
            action_reference,
            ActionReference::from_core_action_name(action_name)
                .expect("test action names are valid"),
            "for {argument_values:?}"
        );
        assert_eq!(mapped_command, expected_command, "for {argument_values:?}");
    }
}

#[test]
fn every_mapped_action_matches_its_seeded_command_kind() {
    // Each argument list exercises one CLI action surface. Its mapping agrees with the
    // seed table on the action's existence and on the command kind it
    // dispatches.
    let seeds = build_core_action_seeds();
    let argument_value_lists: &[&[&str]] = &[
        &["koshi", "new-pane"],
        &["koshi", "close-pane"],
        &["koshi", "resize-pane", "--direction", "left"],
        &["koshi", "move-pane", "--direction", "right"],
        &["koshi", "scroll-pane", "--lines", "3"],
        &["koshi", "toggle-pane-fullscreen"],
        &["koshi", "new-tab"],
        &["koshi", "close-tab"],
        &["koshi", "next-tab"],
        &["koshi", "previous-tab"],
        &["koshi", "move-tab", "--index", "0"],
        &["koshi", "focus-tab", "--index", "0"],
        &[
            "koshi",
            "focus-pane",
            "--pane",
            "0192f0c1-2345-7000-8000-000000000001",
        ],
        &["koshi", "focus-pane", "--next-floating"],
        &["koshi", "focus-pane", "--previous-floating"],
        &["koshi", "lock"],
        &["koshi", "unlock"],
        &["koshi", "toggle-lock"],
        &["koshi", "run", "--", "htop"],
        &["koshi", "new-pane", "--floating"],
        &["koshi", "undock-pane"],
        &[
            "koshi",
            "dock-pane",
            "--tab",
            "tab-0192f0c1-2345-7000-8000-000000000001",
        ],
        &[
            "koshi",
            "move-pane",
            "--pane",
            "0192f0c1-2345-7000-8000-000000000001",
            "--x",
            "1",
            "--y",
            "1",
        ],
        &["koshi", "pin-pane"],
        &["koshi", "unpin-pane"],
        &["koshi", "minimize-pane"],
        &["koshi", "minimize-pane", "--all"],
        &["koshi", "restore-pane"],
        &["koshi", "restore-pane", "--all"],
    ];

    for argument_values in argument_value_lists {
        let (action_reference, mapped_command) = build_cli_action(argument_values);
        let (_, action_metadata) = seeds
            .iter()
            .find(|(seeded_action_reference, _)| *seeded_action_reference == action_reference)
            .unwrap_or_else(|| panic!("action {action_reference} is not in the seed table"));
        let ActionHandlerReference::CoreCommand(expected_command_kind) = action_metadata.handler
        else {
            panic!("action {action_reference} is seeded with an unexpected handler");
        };
        // `Command::NewPane(NewPaneArgs { .. })` prints `NewPane(...)`, and
        // `CommandKind::NewPane` prints `NewPane`.
        let mapped_debug_text = format!("{mapped_command:?}");
        let mapped_variant_name = mapped_debug_text
            .split(['(', ' '])
            .next()
            .expect("split yields at least one piece");
        assert_eq!(
            mapped_variant_name,
            format!("{expected_command_kind:?}"),
            "for {argument_values:?}"
        );
    }
}

#[test]
fn non_action_subcommands_map_to_none() {
    let argument_value_lists: &[&[&str]] = &[
        &["koshi", "list-sessions"],
        &["koshi", "kill-session"],
        &["koshi", "attach"],
        &["koshi", "detach"],
        &["koshi", "doctor"],
        &["koshi", "config", "path"],
        &["koshi", "actions", "list"],
        &[
            "koshi",
            "inspect",
            "pane",
            "pane-0192f0c1-2345-7000-8000-000000000001",
        ],
        &["koshi", "list-tabs"],
        &["koshi", "list-panes"],
        &["koshi", "list-clients"],
        &["koshi", "keys", "list"],
    ];
    for argument_values in argument_value_lists {
        let parsed_command = parse_cli_command(argument_values);
        assert!(
            !parsed_command.is_action_verb(),
            "{argument_values:?} must not be an action"
        );
        assert_eq!(
            parsed_command.build_action_command(&ResolvedTargets::default(), Direction::Right),
            None,
            "for {argument_values:?}"
        );
    }
}

#[test]
fn the_self_run_and_store_verbs_map_to_no_action() {
    let session_id_text = format!("session-{}", build_fixed_test_uuid());
    let argument_value_lists: Vec<Vec<&str>> = vec![
        vec!["koshi", "update"],
        vec!["koshi", "restart-servers"],
        vec!["koshi", "resume-support"],
        vec!["koshi", "serve-router"],
        vec!["koshi", "serve-session", &session_id_text, "amber-fox"],
        vec!["koshi", "serve-pty-supervisor", &session_id_text, "token"],
        vec!["koshi", "share", "list"],
        vec!["koshi", "invite", "bob"],
        vec!["koshi", "invite", "--cancel"],
        vec!["koshi", "remote", "list"],
    ];
    for argument_values in &argument_value_lists {
        let parsed_command = parse_cli_command(argument_values);
        assert!(
            !parsed_command.is_action_verb(),
            "{argument_values:?} must not be an action"
        );
        assert_eq!(
            parsed_command.build_action_command(&ResolvedTargets::default(), Direction::Right),
            None,
            "for {argument_values:?}"
        );
    }
}

// --- Routing targets ---

#[test]
fn target_session_names_the_session_of_every_verb_that_takes_one() {
    let argument_value_lists: Vec<Vec<&str>> = vec![
        vec!["koshi", "new-pane", "--session", "work"],
        vec!["koshi", "run", "--session", "work", "--", "htop"],
        vec!["koshi", "new-tab", "--session", "work"],
        vec!["koshi", "close-tab", "--session", "work"],
    ];
    for argument_values in &argument_value_lists {
        assert_eq!(
            parse_cli_command(argument_values).get_target_session_reference(),
            Some(&SessionReference::SessionName("work".to_string())),
            "for {argument_values:?}"
        );
    }
    // A listing's `--session` is a discovery scope, not a routing target.
    assert_eq!(
        parse_cli_command(&["koshi", "list-tabs", "--session", "work"])
            .get_target_session_reference(),
        None
    );
    assert_eq!(
        parse_cli_command(&["koshi", "kill-session", "work"]).get_target_session_reference(),
        None
    );
    assert_eq!(
        parse_cli_command(&["koshi", "new-pane"]).get_target_session_reference(),
        None
    );
}

#[test]
fn target_tab_names_the_tab_of_every_verb_that_takes_one() {
    let argument_value_lists: Vec<Vec<&str>> = vec![
        vec!["koshi", "new-pane", "--tab", "logs"],
        vec!["koshi", "run", "--tab", "logs", "--", "htop"],
        vec!["koshi", "close-tab", "--tab", "logs"],
        vec!["koshi", "move-tab", "--index", "0", "--tab", "logs"],
        vec!["koshi", "focus-tab", "--tab", "logs"],
        vec![
            "koshi",
            "place-pane",
            "--pane",
            "pane-0192f0c1-2345-7000-8000-000000000001",
            "--tab",
            "logs",
            "--direction",
            "left",
        ],
    ];
    for argument_values in &argument_value_lists {
        assert_eq!(
            parse_cli_command(argument_values).get_target_tab_reference(),
            Some(&TabReference::TabName("logs".to_string())),
            "for {argument_values:?}"
        );
    }
    // `debug dump-layout` takes a `--tab` that narrows the dump, not a route.
    assert_eq!(
        parse_cli_command(&["koshi", "debug", "dump-layout", "--tab", "logs"])
            .get_target_tab_reference(),
        None
    );
    assert_eq!(
        parse_cli_command(&["koshi", "new-pane"]).get_target_tab_reference(),
        None
    );
}

#[test]
fn target_pane_names_the_pane_of_every_verb_that_takes_one() {
    let pane_id = PaneId::from_uuid(build_fixed_test_uuid());
    let pane_flag = format!("pane-{}", build_fixed_test_uuid());
    let with_pane: Vec<Vec<&str>> = vec![
        vec!["koshi", "new-pane", "--pane", &pane_flag],
        vec!["koshi", "run", "--pane", &pane_flag, "--", "htop"],
        vec!["koshi", "close-pane", "--pane", &pane_flag],
        vec![
            "koshi",
            "resize-pane",
            "--direction",
            "up",
            "--pane",
            &pane_flag,
        ],
        vec![
            "koshi",
            "move-pane",
            "--direction",
            "left",
            "--pane",
            &pane_flag,
        ],
        vec![
            "koshi",
            "place-pane",
            "--pane",
            &pane_flag,
            "--tab",
            "logs",
            "--direction",
            "left",
        ],
        vec!["koshi", "scroll-pane", "--lines", "3", "--pane", &pane_flag],
        vec!["koshi", "input", "--pane", &pane_flag, "ls"],
        vec!["koshi", "focus-pane", "--pane", &pane_flag],
    ];
    for argument_values in &with_pane {
        assert_eq!(
            parse_cli_command(argument_values).get_target_pane_id(),
            Some(pane_id),
            "for {argument_values:?}"
        );
    }

    let without_pane: Vec<Vec<&str>> = vec![
        vec!["koshi", "new-pane"],
        vec!["koshi", "close-pane"],
        vec!["koshi", "input", "ls"],
        vec!["koshi", "move-pane", "--direction", "left"],
        vec!["koshi", "new-tab"],
        vec!["koshi", "lock"],
        vec!["koshi", "list-panes"],
    ];
    for argument_values in &without_pane {
        assert_eq!(
            parse_cli_command(argument_values).get_target_pane_id(),
            None,
            "for {argument_values:?}"
        );
    }
}

#[test]
fn target_client_names_the_client_of_every_verb_that_takes_one() {
    let client_id = ClientId::from_uuid(build_fixed_test_uuid());
    let client_flag = format!("client-{}", build_fixed_test_uuid());
    let pane_flag = format!("pane-{}", build_fixed_test_uuid());
    // (arguments, whether the client rides on the command source)
    let argument_value_lists: Vec<(Vec<&str>, bool)> = vec![
        (vec!["koshi", "new-pane", "--client", &client_flag], false),
        (
            vec!["koshi", "run", "--client", &client_flag, "--", "htop"],
            false,
        ),
        (vec!["koshi", "new-tab", "--client", &client_flag], false),
        (vec!["koshi", "next-tab", "--client", &client_flag], false),
        (
            vec!["koshi", "previous-tab", "--client", &client_flag],
            false,
        ),
        (
            vec![
                "koshi",
                "focus-tab",
                "--index",
                "0",
                "--client",
                &client_flag,
            ],
            false,
        ),
        (
            vec![
                "koshi",
                "focus-pane",
                "--pane",
                &pane_flag,
                "--client",
                &client_flag,
            ],
            false,
        ),
        (vec!["koshi", "lock", "--client", &client_flag], false),
        (vec!["koshi", "unlock", "--client", &client_flag], false),
        (
            vec!["koshi", "toggle-lock", "--client", &client_flag],
            false,
        ),
        (
            vec!["koshi", "toggle-pane-fullscreen", "--client", &client_flag],
            true,
        ),
        (
            vec![
                "koshi",
                "place-pane",
                "--pane",
                &pane_flag,
                "--tab",
                "logs",
                "--direction",
                "left",
                "--client",
                &client_flag,
            ],
            true,
        ),
        (
            vec![
                "koshi",
                "scroll-pane",
                "--lines",
                "3",
                "--client",
                &client_flag,
            ],
            true,
        ),
        (
            vec![
                "koshi",
                "resize-pane",
                "--direction",
                "left",
                "--client",
                &client_flag,
            ],
            true,
        ),
        (vec!["koshi", "undock-pane", "--client", &client_flag], true),
        (vec!["koshi", "dock-pane", "--client", &client_flag], true),
        (vec!["koshi", "unpin-pane", "--client", &client_flag], true),
        (
            vec!["koshi", "restore-pane", "--client", &client_flag],
            true,
        ),
    ];
    for (argument_values, is_client_on_source) in &argument_value_lists {
        let cli_command = parse_cli_command(argument_values);
        assert_eq!(
            cli_command.get_target_client_id(),
            Some(client_id),
            "for {argument_values:?}"
        );
        assert_eq!(
            cli_command.get_source_client_id(),
            is_client_on_source.then_some(client_id),
            "for {argument_values:?}"
        );
    }

    for argument_values in [
        vec!["koshi", "close-pane"],
        vec!["koshi", "move-tab", "--index", "0"],
        vec!["koshi", "toggle-pane-fullscreen"],
    ] {
        let cli_command = parse_cli_command(&argument_values);
        assert_eq!(
            cli_command.get_target_client_id(),
            None,
            "for {argument_values:?}"
        );
        assert_eq!(
            cli_command.get_source_client_id(),
            None,
            "for {argument_values:?}"
        );
    }
}

/// A `--tab` the routing layer resolved wins over the same flag given
/// directly as an id.
#[test]
fn a_resolved_tab_target_wins_over_a_tab_flag_given_as_an_id() {
    let flag_tab_id = TabId::from_uuid(build_fixed_test_uuid());
    let resolved_tab_id = TabId::new();
    assert_ne!(flag_tab_id, resolved_tab_id);
    let tab_flag = flag_tab_id.to_string();
    let resolved_targets = ResolvedTargets {
        session_id: None,
        tab_id: Some(resolved_tab_id),
        pane_id: None,
    };

    let (_, mapped_command) = parse_cli_command(&["koshi", "close-tab", "--tab", &tab_flag])
        .build_action_command(&resolved_targets, Direction::Right)
        .expect("close-tab is an action");
    assert_eq!(
        mapped_command,
        Command::CloseTab(CloseTabArgs {
            tab_id: Some(resolved_tab_id),
            should_force_close: false,
            should_kill_process_tree: false,
        })
    );

    let (_, mapped_command) = parse_cli_command(&["koshi", "new-pane", "--tab", &tab_flag])
        .build_action_command(&resolved_targets, Direction::Right)
        .expect("new-pane is an action");
    assert_eq!(
        mapped_command,
        Command::NewPane(NewPaneArgs {
            placement: NewPanePlacement::Split {
                source_pane_id: None,
                tab_id: Some(resolved_tab_id),
                direction: Direction::Right,
            },
            working_directory: None,
            spawn_spec: None,
            client_id: None,
        })
    );
}

/// A pane verb given no `--pane` acts on the default pane the routing layer
/// resolved. A `--pane` flag wins over it, and `--all` names no pane.
#[test]
fn a_pane_verb_given_no_pane_flag_acts_on_the_resolved_default_pane() {
    let flag_pane_id = PaneId::from_uuid(build_fixed_test_uuid());
    let pane_flag = format!("pane-{}", build_fixed_test_uuid());
    let default_pane_id = PaneId::new();
    assert_ne!(flag_pane_id, default_pane_id);
    let resolved_targets = ResolvedTargets {
        session_id: None,
        tab_id: None,
        pane_id: Some(default_pane_id),
    };
    let expected_commands = [
        (
            vec!["koshi", "resize-pane", "--direction", "left"],
            Command::ResizePane(ResizePaneArgs {
                pane_id: Some(default_pane_id),
                direction: Direction::Left,
                resize_amount_cells: 1,
            }),
        ),
        (
            vec!["koshi", "scroll-pane", "--lines", "3"],
            Command::ScrollPane(ScrollPaneArgs {
                pane_id: Some(default_pane_id),
                scroll_line_count: 3,
            }),
        ),
        (
            vec!["koshi", "move-pane", "--direction", "up"],
            Command::MovePane(MovePaneArgs {
                pane_id: Some(default_pane_id),
                direction: Direction::Up,
            }),
        ),
        (
            vec!["koshi", "place-pane", "--stack-onto", &pane_flag],
            Command::PlacePane(PlacePaneArgs {
                source_pane_id: Some(default_pane_id),
                placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Stack {
                    target_pane_id: flag_pane_id,
                }),
            }),
        ),
        (
            vec!["koshi", "undock-pane"],
            Command::PlacePane(PlacePaneArgs {
                source_pane_id: Some(default_pane_id),
                placement_target: PanePlacementTarget::Floating {
                    top_left_cell: None,
                },
            }),
        ),
        (
            vec!["koshi", "dock-pane", "--stack-onto", &pane_flag],
            Command::PlacePane(PlacePaneArgs {
                source_pane_id: Some(default_pane_id),
                placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Stack {
                    target_pane_id: flag_pane_id,
                }),
            }),
        ),
        (
            vec!["koshi", "pin-pane"],
            Command::SetFloatingPanePinned(SetFloatingPanePinnedArgs {
                pane_id: Some(default_pane_id),
                is_pinned: true,
            }),
        ),
        (
            vec!["koshi", "unpin-pane", "--pane", &pane_flag],
            Command::SetFloatingPanePinned(SetFloatingPanePinnedArgs {
                pane_id: Some(flag_pane_id),
                is_pinned: false,
            }),
        ),
        (
            vec!["koshi", "minimize-pane"],
            Command::SetFloatingPaneMinimized(SetFloatingPaneMinimizedArgs {
                pane_id: Some(default_pane_id),
                is_minimized: true,
            }),
        ),
        (
            vec!["koshi", "restore-pane", "--all"],
            Command::SetAllFloatingPanesMinimized(SetAllFloatingPanesMinimizedArgs {
                is_minimized: false,
            }),
        ),
    ];
    for (argument_values, expected_command) in expected_commands {
        let (_, mapped_command) = parse_cli_command(&argument_values)
            .build_action_command(&resolved_targets, Direction::Right)
            .expect("every listed verb is an action");
        assert_eq!(mapped_command, expected_command, "for {argument_values:?}");
    }
}

// --- Discovery scope ---

#[test]
fn every_inspect_form_is_a_discovery_query() {
    let pane_id_text = format!("pane-{}", build_fixed_test_uuid());
    let client_id_text = format!("client-{}", build_fixed_test_uuid());
    assert!(parse_cli_command(&["koshi", "inspect", "tab", "logs"]).is_discovery_query());
    assert!(parse_cli_command(&["koshi", "inspect", "pane", &pane_id_text]).is_discovery_query());
    assert!(
        parse_cli_command(&["koshi", "inspect", "client", &client_id_text]).is_discovery_query()
    );

    for argument_values in [
        vec!["koshi", "new-pane"],
        vec!["koshi", "close-pane"],
        vec!["koshi", "lock"],
        vec!["koshi", "attach"],
        vec!["koshi", "doctor"],
        vec!["koshi", "keys", "list"],
        vec!["koshi", "debug", "dump-state"],
    ] {
        assert!(
            !parse_cli_command(&argument_values).is_discovery_query(),
            "for {argument_values:?}"
        );
    }
}

#[test]
fn only_a_listing_flag_or_an_inspected_session_names_a_discovery_session() {
    let pane_id_text = format!("pane-{}", build_fixed_test_uuid());
    let client_id_text = format!("client-{}", build_fixed_test_uuid());
    for argument_values in [
        vec!["koshi", "list-tabs", "--session", "main"],
        vec!["koshi", "list-panes", "--session", "main"],
        vec!["koshi", "list-clients", "--session", "main"],
        vec!["koshi", "inspect", "session", "main"],
    ] {
        assert_eq!(
            parse_cli_command(&argument_values).get_discovery_session_reference(),
            Some(&SessionReference::SessionName("main".to_string())),
            "for {argument_values:?}"
        );
    }

    for argument_values in [
        vec!["koshi", "list-sessions"],
        vec!["koshi", "list-panes"],
        vec!["koshi", "list-clients"],
        vec!["koshi", "inspect", "tab", "logs"],
        vec!["koshi", "inspect", "pane", &pane_id_text],
        vec!["koshi", "inspect", "client", &client_id_text],
        vec!["koshi", "new-pane", "--session", "main"],
    ] {
        assert_eq!(
            parse_cli_command(&argument_values).get_discovery_session_reference(),
            None,
            "for {argument_values:?}"
        );
    }
}

// --- Adversarial: duplicate flags, boundaries, and unicode ---

#[test]
fn a_repeated_single_valued_flag_is_a_usage_error_not_a_last_wins() {
    // A single-valued flag given twice is a usage error, for a root flag
    // (`--profile`) and a subcommand flag (`--format`) alike.
    let profile_twice = parse_cli_error(&["koshi", "--profile", "first", "--profile", "second"]);
    assert_eq!(profile_twice.kind(), ErrorKind::ArgumentConflict);
    assert_eq!(profile_twice.exit_code(), 2);

    let format_twice = parse_cli_error(&[
        "koshi",
        "list-sessions",
        "--format",
        "json",
        "--format",
        "table",
    ]);
    assert_eq!(format_twice.kind(), ErrorKind::ArgumentConflict);
}

#[test]
fn attach_accepts_an_empty_session_id() {
    // `attach` keeps its positional as typed, with no value parser on it.
    assert_eq!(
        parse_cli_arguments(&["koshi", "attach", ""]).command,
        Some(CliCommand::Attach {
            session_argument: Some(String::new()),
            save_as: None,
        })
    );
}

#[test]
fn attach_accepts_a_unicode_session_id() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "attach", "café-上海"]).command,
        Some(CliCommand::Attach {
            session_argument: Some("café-上海".to_string()),
            save_as: None,
        })
    );
}

/// A session or tab argument runs a value parser that refuses an empty value,
/// so clap reports it before the verb runs.
#[test]
fn an_empty_session_or_tab_argument_is_a_usage_error() {
    for argument_values in [
        vec!["koshi", "kill-session", ""],
        vec!["koshi", "list-tabs", "--session", ""],
        vec!["koshi", "new-tab", "--session", ""],
        vec!["koshi", "inspect", "session", ""],
        vec!["koshi", "close-tab", "--tab", ""],
        vec!["koshi", "inspect", "tab", ""],
        vec!["koshi", "debug", "dump-layout", "--tab", ""],
    ] {
        let cli_error = parse_cli_error(&argument_values);
        assert_eq!(
            cli_error.kind(),
            ErrorKind::ValueValidation,
            "for {argument_values:?}"
        );
        assert_eq!(cli_error.exit_code(), 2, "for {argument_values:?}");
    }
}

/// The text reaches the pane as its own UTF-8 bytes, empty text included.
#[test]
fn input_sends_the_text_bytes_as_typed() {
    let (_, mapped_command) = build_cli_action(&["koshi", "input", ""]);
    assert_eq!(
        mapped_command,
        Command::WriteToPane(WriteToPaneArgs {
            pane_id: None,
            pane_input_bytes: b"\r".to_vec(),
        })
    );

    let (_, mapped_command) = build_cli_action(&["koshi", "input", "--no-enter", ""]);
    assert_eq!(
        mapped_command,
        Command::WriteToPane(WriteToPaneArgs {
            pane_id: None,
            pane_input_bytes: Vec::new(),
        })
    );

    let (_, mapped_command) = build_cli_action(&["koshi", "input", "echo ☕"]);
    assert_eq!(
        mapped_command,
        Command::WriteToPane(WriteToPaneArgs {
            pane_id: None,
            pane_input_bytes: "echo ☕\r".as_bytes().to_vec(),
        })
    );

    // A newline inside the text is kept, and Enter still follows it.
    let (_, mapped_command) = build_cli_action(&["koshi", "input", "a\nb"]);
    assert_eq!(
        mapped_command,
        Command::WriteToPane(WriteToPaneArgs {
            pane_id: None,
            pane_input_bytes: b"a\nb\r".to_vec(),
        })
    );
}

#[test]
fn focus_tab_index_rejects_a_negative_number() {
    let cli_error = parse_cli_error(&["koshi", "focus-tab", "--index", "-1"]);
    assert_eq!(cli_error.kind(), ErrorKind::UnknownArgument);
}

#[test]
fn focus_tab_index_rejects_an_overflowing_number() {
    // One past `usize::MAX` (18446744073709551615 on a 64-bit target).
    let cli_error = parse_cli_error(&["koshi", "focus-tab", "--index", "18446744073709551616"]);
    assert_eq!(cli_error.kind(), ErrorKind::ValueValidation);
}

#[test]
fn resize_pane_size_accepts_the_i16_boundaries() {
    assert_eq!(
        parse_cli_command(&[
            "koshi",
            "resize-pane",
            "--direction",
            "up",
            "--size",
            "32767"
        ]),
        CliCommand::ResizePane {
            direction: DirectionArgument::Up,
            resize_amount_cells: i16::MAX,
            pane_id: None,
            client_id: None,
        }
    );
    assert_eq!(
        parse_cli_command(&[
            "koshi",
            "resize-pane",
            "--direction",
            "up",
            "--size",
            "-32768"
        ]),
        CliCommand::ResizePane {
            direction: DirectionArgument::Up,
            resize_amount_cells: i16::MIN,
            pane_id: None,
            client_id: None,
        }
    );
}

#[test]
fn resize_pane_size_rejects_i16_overflow() {
    let cli_error = parse_cli_error(&[
        "koshi",
        "resize-pane",
        "--direction",
        "up",
        "--size",
        "32768",
    ]);
    assert_eq!(cli_error.kind(), ErrorKind::ValueValidation);
}

#[test]
fn output_format_name_is_case_sensitive() {
    let cli_error = parse_cli_error(&["koshi", "list-sessions", "--format", "Table"]);
    assert_eq!(cli_error.kind(), ErrorKind::InvalidValue);
}

#[test]
fn an_id_with_only_the_prefix_and_a_dash_is_rejected() {
    let cli_error = parse_cli_error(&["koshi", "close-pane", "--pane", "pane-"]);
    assert_eq!(cli_error.kind(), ErrorKind::ValueValidation);
}

#[test]
fn a_prefix_collision_without_a_separating_dash_is_rejected() {
    // "panes-<uuid>" strips as far as "pane" (a true prefix of "panes"),
    // leaving "s-<uuid>" — which does not start with '-', so the dash-strip
    // fails and the whole original string is tried as a bare UUID, which it
    // is not.
    let pane_selector = format!("panes-{}", build_fixed_test_uuid());
    let cli_error = parse_cli_error(&["koshi", "close-pane", "--pane", &pane_selector]);
    assert_eq!(cli_error.kind(), ErrorKind::ValueValidation);
}

#[test]
fn a_session_value_that_is_not_an_id_parses_as_a_name() {
    // `--session` takes a name or an id. A value that does not read as an id
    // — here a "sessions-" prefix — is kept whole as a name, and routing
    // refuses it subsequently when no session bears it.
    let session_selector = format!("sessions-{}", build_fixed_test_uuid());
    assert_eq!(
        parse_cli_command(&["koshi", "new-tab", "--session", &session_selector]),
        CliCommand::NewTab {
            session_reference: Some(SessionReference::SessionName(session_selector)),
            client_id: None,
        }
    );
}

#[test]
fn id_parse_error_message_names_the_expected_forms() {
    assert_eq!(
        parse_pane_id("not-a-uuid"),
        Err("expected `pane-<uuid>` or a bare UUID".to_string())
    );
    assert_eq!(
        parse_cli_error(&["koshi", "close-pane", "--pane", "not-a-uuid"]).to_string(),
        "error: invalid value 'not-a-uuid' for '--pane <PANE_ID>': \
         expected `pane-<uuid>` or a bare UUID\n\n\
         For more information, try '--help'.\n"
    );
}

#[test]
fn a_bare_uppercase_uuid_parses() {
    // The UUID's own hex digits are case-insensitive even though the
    // `<prefix>-` stripping is a case-sensitive byte match.
    let uppercase_uuid_text = build_fixed_test_uuid().to_string().to_uppercase();
    assert_eq!(
        parse_cli_command(&["koshi", "close-pane", "--pane", &uppercase_uuid_text]),
        CliCommand::ClosePane {
            pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
            should_force_close: false,
            should_close_floating_pane: false,
        }
    );
}

#[test]
fn run_accepts_an_empty_program_token() {
    assert_eq!(
        parse_cli_command(&["koshi", "run", "--", ""]),
        CliCommand::Run {
            new_pane_flags: NewPaneFlags {
                direction: None,
                should_stack: false,
                should_float: false,
                should_pin: false,
                top_left_column: None,
                top_left_row: None,
                floating_pane_width: None,
                floating_pane_height: None,
                pane_id: None,
                session_reference: None,
                tab_reference: None,
                client_id: None,
            },
            command_arguments: vec![String::new()],
        }
    );
    let (_, mapped_command) = build_cli_action(&["koshi", "run", "--", ""]);
    assert_eq!(
        mapped_command,
        Command::NewPane(NewPaneArgs {
            placement: NewPanePlacement::Split {
                source_pane_id: None,
                tab_id: None,
                direction: Direction::Right,
            },
            working_directory: None,
            spawn_spec: Some(SpawnSpec {
                environment_variable_removals: Default::default(),
                program: PathBuf::new(),
                arguments: vec![],
                working_directory: None,
                environment_variables: BTreeMap::new(),
                shell_kind: ShellKind::Other(String::new()),
            }),
            client_id: None,
        })
    );
}

#[test]
fn run_program_name_is_preserved_verbatim_for_non_ascii() {
    let (_, mapped_command) = build_cli_action(&["koshi", "run", "--", "☕"]);
    let Command::NewPane(NewPaneArgs {
        spawn_spec: Some(spawn_spec),
        ..
    }) = mapped_command
    else {
        panic!("expected NewPane carrying a program");
    };
    assert_eq!(spawn_spec.program, PathBuf::from("☕"));
    assert_eq!(spawn_spec.shell_kind, ShellKind::Other("☕".to_string()));
}

// --- Session and tab arguments: id or name, verb by verb ---

/// The [`SessionReference`] the session-taking verb in `argument_values` parsed.
fn parse_session_reference_from_arguments(argument_values: &[&str]) -> SessionReference {
    match parse_cli_command(argument_values) {
        CliCommand::KillSession { session_reference }
        | CliCommand::ListTabs {
            session_reference, ..
        }
        | CliCommand::ListPanes {
            session_reference, ..
        }
        | CliCommand::ListClients {
            session_reference, ..
        } => session_reference.expect("the arguments name a session"),
        CliCommand::Inspect {
            inspect_target:
                InspectTarget::Session {
                    session_reference, ..
                },
        } => session_reference,
        unexpected_command => panic!("the arguments name no session: {unexpected_command:?}"),
    }
}

/// The [`TabReference`] the tab-taking verb in `argument_values` parsed.
fn parse_tab_reference_from_arguments(argument_values: &[&str]) -> TabReference {
    match parse_cli_command(argument_values) {
        CliCommand::MoveTab { tab_reference, .. } | CliCommand::FocusTab { tab_reference, .. } => {
            tab_reference.expect("the arguments name a tab")
        }
        CliCommand::Inspect {
            inspect_target: InspectTarget::Tab { tab_reference, .. },
        } => tab_reference,
        unexpected_command => panic!("the arguments name no tab: {unexpected_command:?}"),
    }
}

/// Every verb taking a session runs the one id-else-name gate:
/// `session-<uuid>` is an id, `work` is a name.
#[test]
fn every_session_argument_parses_an_id_or_a_name() {
    let session_argument = format!("session-{}", build_fixed_test_uuid());
    let verb_prefixes: &[&[&str]] = &[
        &["koshi", "kill-session"],
        &["koshi", "list-tabs", "--session"],
        &["koshi", "list-panes", "--session"],
        &["koshi", "list-clients", "--session"],
        &["koshi", "inspect", "session"],
    ];
    for verb_prefix in verb_prefixes {
        let mut arguments_with_id = verb_prefix.to_vec();
        arguments_with_id.push(&session_argument);
        assert_eq!(
            parse_session_reference_from_arguments(&arguments_with_id),
            SessionReference::SessionId(SessionId::from_uuid(build_fixed_test_uuid())),
            "for {arguments_with_id:?}"
        );

        let mut arguments_with_name = verb_prefix.to_vec();
        arguments_with_name.push("work");
        assert_eq!(
            parse_session_reference_from_arguments(&arguments_with_name),
            SessionReference::SessionName("work".to_string()),
            "for {arguments_with_name:?}"
        );
    }
}

/// Every verb taking a tab runs the one id-else-name gate: `tab-<uuid>` is an
/// id, `logs` is a name.
#[test]
fn every_tab_argument_parses_an_id_or_a_name() {
    let tab_argument = format!("tab-{}", build_fixed_test_uuid());
    let verb_prefixes: &[&[&str]] = &[
        &["koshi", "move-tab", "--index", "2", "--tab"],
        &["koshi", "focus-tab", "--tab"],
        &["koshi", "inspect", "tab"],
    ];
    for verb_prefix in verb_prefixes {
        let mut arguments_with_id = verb_prefix.to_vec();
        arguments_with_id.push(&tab_argument);
        assert_eq!(
            parse_tab_reference_from_arguments(&arguments_with_id),
            TabReference::TabId(TabId::from_uuid(build_fixed_test_uuid())),
            "for {arguments_with_id:?}"
        );

        let mut arguments_with_name = verb_prefix.to_vec();
        arguments_with_name.push("logs");
        assert_eq!(
            parse_tab_reference_from_arguments(&arguments_with_name),
            TabReference::TabName("logs".to_string()),
            "for {arguments_with_name:?}"
        );
    }
}

/// A `--tab` id rides into the mapped command with no resolved targets; a
/// `--tab` name rides in as the id the routing layer resolved it to.
#[test]
fn move_tab_and_focus_tab_carry_their_tab_id_into_the_command() {
    let tab_id = TabId::from_uuid(build_fixed_test_uuid());
    let tab_flag = format!("tab-{}", build_fixed_test_uuid());

    let (_, mapped_command) =
        build_cli_action(&["koshi", "move-tab", "--index", "2", "--tab", &tab_flag]);
    assert_eq!(
        mapped_command,
        Command::MoveTab(MoveTabArgs {
            tab_id: Some(tab_id),
            target_tab_index: 2,
        })
    );
    let (_, mapped_command) = build_cli_action(&["koshi", "focus-tab", "--tab", &tab_flag]);
    assert_eq!(
        mapped_command,
        Command::FocusTab(FocusTabArgs {
            focus_target: TabTarget::Id(tab_id),
            client_id: None,
        })
    );

    let resolved_targets = ResolvedTargets {
        session_id: None,
        tab_id: Some(tab_id),
        pane_id: None,
    };
    assert_eq!(
        parse_cli_command(&["koshi", "move-tab", "--index", "2", "--tab", "logs"])
            .build_action_command(&resolved_targets, Direction::Right),
        Some((
            ActionReference::from_core_action_name("move-tab").expect("valid"),
            Command::MoveTab(MoveTabArgs {
                tab_id: Some(tab_id),
                target_tab_index: 2,
            })
        ))
    );
    assert_eq!(
        parse_cli_command(&["koshi", "focus-tab", "--tab", "logs"])
            .build_action_command(&resolved_targets, Direction::Right),
        Some((
            ActionReference::from_core_action_name("focus-tab").expect("valid"),
            Command::FocusTab(FocusTabArgs {
                focus_target: TabTarget::Id(tab_id),
                client_id: None,
            })
        ))
    );
}

#[test]
fn place_pane_with_a_named_tab_is_classified_before_routing_resolves_the_tab() {
    let pane_id = PaneId::from_uuid(build_fixed_test_uuid());
    let pane_flag = format!("pane-{}", build_fixed_test_uuid());
    let destination_tab_id = TabId::from_uuid(build_fixed_test_uuid());
    let parsed_command = parse_cli_command(&[
        "koshi",
        "place-pane",
        "--pane",
        &pane_flag,
        "--tab",
        "monitoring",
        "--direction",
        "left",
    ]);

    assert!(parsed_command.is_action_verb());

    let (_, mapped_command) = parsed_command
        .build_action_command(
            &ResolvedTargets {
                session_id: None,
                tab_id: Some(destination_tab_id),
                pane_id: None,
            },
            Direction::Right,
        )
        .expect("a routed place-pane command maps to a core command");
    assert_eq!(
        mapped_command,
        Command::PlacePane(PlacePaneArgs {
            source_pane_id: Some(pane_id),
            placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Split {
                destination_tab_id,
                anchor: PanePlacementAnchor::Tab,
                direction: Direction::Left,
            }),
        })
    );
}

#[test]
fn the_version_verbs_parse() {
    assert_eq!(
        parse_cli_arguments(&["koshi", "version"]).command,
        Some(CliCommand::Version {
            output_format: OutputFormat::Table,
        })
    );
    assert_eq!(
        parse_cli_arguments(&["koshi", "version", "--format", "json"]).command,
        Some(CliCommand::Version {
            output_format: OutputFormat::Json,
        })
    );
    assert_eq!(
        parse_cli_arguments(&["koshi", "server-version"]).command,
        Some(CliCommand::ServerVersion {
            session_reference: None,
            output_format: OutputFormat::Table,
        })
    );
    assert_eq!(
        parse_cli_arguments(&["koshi", "server-version", "--format", "json"]).command,
        Some(CliCommand::ServerVersion {
            session_reference: None,
            output_format: OutputFormat::Json,
        })
    );
}

#[test]
fn server_version_takes_a_session_by_name_or_by_id() {
    let session_id = SessionId::new();
    assert_eq!(
        parse_cli_arguments(&["koshi", "server-version", "--session", "work"]).command,
        Some(CliCommand::ServerVersion {
            session_reference: Some(SessionReference::SessionName("work".to_string())),
            output_format: OutputFormat::Table,
        })
    );
    assert_eq!(
        parse_cli_arguments(&[
            "koshi",
            "server-version",
            "--session",
            &session_id.to_string()
        ])
        .command,
        Some(CliCommand::ServerVersion {
            session_reference: Some(SessionReference::SessionId(session_id)),
            output_format: OutputFormat::Table,
        })
    );
}

#[test]
fn server_version_rejects_an_unknown_format() {
    let cli_error = parse_cli_error(&["koshi", "server-version", "--format", "yaml"]);
    assert_eq!(cli_error.kind(), ErrorKind::InvalidValue);
}

#[test]
fn neither_version_verb_is_an_action_the_socket_serves() {
    assert_eq!(
        parse_cli_command(&["koshi", "version"])
            .build_action_command(&ResolvedTargets::default(), Direction::Right),
        None
    );
    assert_eq!(
        parse_cli_command(&["koshi", "server-version"])
            .build_action_command(&ResolvedTargets::default(), Direction::Right),
        None
    );
}

/// `koshi --remote work` names another machine and is not the interactive
/// launch.
#[test]
fn a_bare_invocation_naming_a_server_is_not_the_interactive_launch() {
    let cli = parse_cli_arguments(&["koshi", "--remote", "work"]);

    assert_eq!(
        cli,
        Cli {
            is_headless: false,
            should_allow_other_users: false,
            profile_name: None,
            remote_server_reference: Some("work".to_string()),
            certificate_fingerprint_text: None,
            command: None,
        }
    );
    assert!(!cli.is_interactive_launch());
}

/// The discovery split: every `list-*` verb and every `inspect` form is a
/// discovery query, and an action verb is not.
#[test]
fn discovery_queries_are_the_listings_and_inspects() {
    assert!(parse_cli_command(&["koshi", "list-sessions"]).is_discovery_query());
    assert!(parse_cli_command(&["koshi", "list-tabs"]).is_discovery_query());
    assert!(parse_cli_command(&["koshi", "list-panes"]).is_discovery_query());
    assert!(parse_cli_command(&["koshi", "list-clients"]).is_discovery_query());
    assert!(parse_cli_command(&["koshi", "inspect", "session", "main"]).is_discovery_query());
    assert!(!parse_cli_command(&["koshi", "new-tab"]).is_discovery_query());
}

/// A discovery query names its one session — a listing's `--session` flag or
/// the session an `inspect session` targets — and spans all sessions
/// otherwise.
#[test]
fn a_discovery_query_names_its_session_scope() {
    assert_eq!(
        parse_cli_command(&["koshi", "list-tabs", "--session", "main"])
            .get_discovery_session_reference(),
        Some(&SessionReference::SessionName("main".to_string()))
    );
    assert_eq!(
        parse_cli_command(&["koshi", "inspect", "session", "main"])
            .get_discovery_session_reference(),
        Some(&SessionReference::SessionName("main".to_string()))
    );
    assert_eq!(
        parse_cli_command(&["koshi", "list-tabs"]).get_discovery_session_reference(),
        None
    );
    assert_eq!(
        parse_cli_command(&["koshi", "list-sessions"]).get_discovery_session_reference(),
        None
    );
}

/// Every action name `build_action_command` builds is a registered core action, and the
/// 30 argument lists name 30 different actions.
#[test]
fn every_cli_action_name_is_a_registered_core_action() {
    use std::collections::BTreeSet;

    let registered_core_action_names: BTreeSet<String> = build_core_action_seeds()
        .iter()
        .map(|(action_reference, _)| action_reference.to_string())
        .collect();

    // One argument list per CLI verb that maps to an action.
    let pane_id_text = PaneId::new().to_string();
    let action_verbs: Vec<Vec<&str>> = vec![
        vec!["koshi", "new-pane"],
        vec!["koshi", "close-pane"],
        vec!["koshi", "resize-pane", "--direction", "left"],
        vec!["koshi", "move-pane", "--direction", "left"],
        vec![
            "koshi",
            "place-pane",
            "--pane",
            &pane_id_text,
            "--tab",
            "tab-0192f0c1-2345-7000-8000-000000000001",
            "--direction",
            "left",
        ],
        vec!["koshi", "scroll-pane", "--lines", "3"],
        vec!["koshi", "toggle-pane-fullscreen"],
        vec!["koshi", "input", "echo hi"],
        vec!["koshi", "new-tab"],
        vec!["koshi", "close-tab"],
        vec!["koshi", "focus-tab", "--index", "1"],
        vec!["koshi", "move-tab", "--index", "1"],
        vec!["koshi", "next-tab"],
        vec!["koshi", "previous-tab"],
        vec!["koshi", "focus-pane", "--pane", &pane_id_text],
        vec!["koshi", "focus-pane", "--next-floating"],
        vec!["koshi", "focus-pane", "--previous-floating"],
        vec!["koshi", "lock"],
        vec!["koshi", "unlock"],
        vec!["koshi", "toggle-lock"],
        vec!["koshi", "run", "--", "htop"],
        vec!["koshi", "undock-pane"],
        vec![
            "koshi",
            "dock-pane",
            "--tab",
            "tab-0192f0c1-2345-7000-8000-000000000001",
        ],
        vec![
            "koshi",
            "move-pane",
            "--pane",
            &pane_id_text,
            "--x",
            "1",
            "--y",
            "1",
        ],
        vec!["koshi", "pin-pane"],
        vec!["koshi", "unpin-pane"],
        vec!["koshi", "minimize-pane"],
        vec!["koshi", "minimize-pane", "--all"],
        vec!["koshi", "restore-pane"],
        vec!["koshi", "restore-pane", "--all"],
    ];

    let mut cli_action_names = BTreeSet::new();
    for argument_values in &action_verbs {
        let parsed_command = parse_cli_command(argument_values);
        assert!(
            parsed_command.is_action_verb(),
            "{argument_values:?} must be an action"
        );
        let (action_reference, _) = parsed_command
            .build_action_command(&ResolvedTargets::default(), Direction::Right)
            .unwrap_or_else(|| panic!("{argument_values:?} maps to an action"));
        assert!(
            registered_core_action_names.contains(&action_reference.to_string()),
            "{argument_values:?} names {action_reference}, which build_core_action_seeds does not register"
        );
        cli_action_names.insert(action_reference.to_string());
    }
    let expected_registered_action_names: BTreeSet<String> = [
        "core:close-pane",
        "core:close-tab",
        "core:dock-pane",
        "core:focus-next-floating-pane",
        "core:focus-pane",
        "core:focus-previous-floating-pane",
        "core:focus-tab",
        "core:lock",
        "core:minimize-all-floating-panes",
        "core:minimize-pane",
        "core:move-floating-pane",
        "core:move-pane",
        "core:move-tab",
        "core:new-pane",
        "core:new-tab",
        "core:next-tab",
        "core:pin-pane",
        "core:place-pane",
        "core:previous-tab",
        "core:resize-pane",
        "core:restore-all-floating-panes",
        "core:restore-pane",
        "core:run",
        "core:scroll-pane",
        "core:toggle-lock",
        "core:toggle-pane-fullscreen",
        "core:undock-pane",
        "core:unlock",
        "core:unpin-pane",
        "core:write-to-pane",
    ]
    .map(String::from)
    .into_iter()
    .collect();
    assert_eq!(cli_action_names, expected_registered_action_names);
}

#[test]
fn every_id_the_json_output_prints_parses_back_through_its_target_flag() {
    let session_id = SessionId::from_uuid(Uuid::from_u128(1));
    let tab_id = TabId::from_uuid(Uuid::from_u128(2));
    let pane_id = PaneId::from_uuid(Uuid::from_u128(3));
    let client_id = ClientId::from_uuid(Uuid::from_u128(4));
    let pane_listing_json: serde_json::Value = serde_json::from_str(&crate::output::render_panes(
        &[koshi_link::discovery::PaneRow {
            pane_id,
            pane_name: None,
            layout_area: koshi_link::discovery::PaneRowLayoutArea::Tab {
                tab_id,
                tab_name: "editor".to_string(),
            },
            session_id,
            session_name: "quiet-lake".to_string(),
            attention: None,
            program_status: None,
        }],
        OutputFormat::Json,
    ))
    .expect("the listing is JSON");
    let client_listing_json: serde_json::Value =
        serde_json::from_str(&crate::output::render_clients(
            &[koshi_link::discovery::ClientRow {
                client_id,
                label: "C-swift-otter".to_string(),
                color_index: 0,
                session_id,
                session_name: "quiet-lake".to_string(),
            }],
            OutputFormat::Json,
        ))
        .expect("the listing is JSON");
    let grant_listing_json: serde_json::Value =
        serde_json::from_str(&crate::output::render_share_list(
            &[koshi_ipc::remote_tokens::TokenEntry {
                identity: "alice".to_string(),
                scope: koshi_ipc::remote_tokens::TokenScope::Session(session_id),
                issued_at: std::time::SystemTime::UNIX_EPOCH,
                expires_at: None,
                last_used_at: None,
                revoked_at: None,
            }],
            OutputFormat::Json,
        ))
        .expect("the listing is JSON");

    let printed_pane_id = pane_listing_json[0]["pane_id"].as_str().expect("an id");
    let printed_tab_id = pane_listing_json[0]["tab_id"].as_str().expect("an id");
    let printed_session_id = pane_listing_json[0]["session_id"].as_str().expect("an id");
    let printed_client_id = client_listing_json[0]["client_id"].as_str().expect("an id");
    let printed_scope = grant_listing_json[0]["scope"].as_str().expect("a scope");

    assert_eq!(printed_pane_id, "pane-00000000-0000-0000-0000-000000000003");
    assert_eq!(parse_pane_id(printed_pane_id), Ok(pane_id));
    assert_eq!(
        parse_tab_reference(printed_tab_id),
        Ok(TabReference::TabId(tab_id))
    );
    assert_eq!(
        parse_session_reference(printed_session_id),
        Ok(SessionReference::SessionId(session_id))
    );
    assert_eq!(parse_client_id(printed_client_id), Ok(client_id));
    assert_eq!(
        parse_session_reference(printed_scope),
        Ok(SessionReference::SessionId(session_id))
    );
}

// --- `koshi actions run` ---

/// What `koshi actions run <action_reference_text>` sends, with no
/// `--client`, the built-in `Right` split direction and 3 scroll lines.
fn build_actions_run_request_for(action_reference_text: &str) -> Result<SessionRequest, CliError> {
    build_actions_run_request(action_reference_text, None, Direction::Right, 3)
}

#[test]
fn every_registered_action_runs_as_its_key_does_or_names_the_verb_that_takes_its_arguments() {
    let action_registry = ActionRegistry::new();
    let action_seeds = build_core_action_seeds();
    assert_eq!(action_seeds.len(), 106);
    for (action_reference, action_metadata) in &action_seeds {
        let key_dispatch_plan = koshi_core::resolve::resolve_action_with_scroll_line_count(
            action_reference,
            &action_registry,
            Direction::Right,
            3,
        );
        let actions_run_request = build_actions_run_request_for(&action_reference.to_string());
        match (key_dispatch_plan, actions_run_request) {
            (Ok(DispatchPlan::Command(key_command)), Ok(SessionRequest::Command(run_command))) => {
                assert_eq!(*run_command, *key_command, "{action_reference}");
            }
            (
                Ok(DispatchPlan::ClientAction(client_action_kind)),
                Ok(SessionRequest::ClientAction(run_reference)),
            ) => {
                assert_eq!(&run_reference, action_reference);
                assert_eq!(
                    action_metadata.handler,
                    ActionHandlerReference::CoreClient(client_action_kind)
                );
            }
            (Err(ResolveError::ArgumentsRequired { .. }), Err(run_error)) => {
                let verb_invocation = format_argument_verb_invocation(action_reference);
                assert_eq!(
                    run_error.to_string(),
                    format!(
                        "invalid arguments: {action_reference} takes arguments; run \
                         {verb_invocation}"
                    )
                );
                let verb_name = verb_invocation
                    .split_whitespace()
                    .nth(1)
                    .expect("the invocation names a verb");
                assert_eq!(
                    parse_cli_error(&["koshi", verb_name, "--help"]).kind(),
                    ErrorKind::DisplayHelp,
                    "{verb_invocation} is a verb"
                );
            }
            (key_dispatch_plan, actions_run_request) => panic!(
                "{action_reference}: the key gives {key_dispatch_plan:?}, actions run gives \
                 {actions_run_request:?}"
            ),
        }
    }
}

#[test]
fn actions_run_takes_a_bare_name_or_a_full_reference() {
    assert_eq!(
        build_actions_run_request_for("next-tab").expect("registered"),
        build_actions_run_request_for("core:next-tab").expect("registered")
    );
    assert_eq!(
        build_actions_run_request_for("toggle-notification-center").expect("registered"),
        SessionRequest::ClientAction(
            ActionReference::from_core_action_name("toggle-notification-center")
                .expect("valid name")
        )
    );
}

#[test]
fn actions_run_refuses_text_that_names_no_action_as_explain_does() {
    for action_reference_text in ["core:frob", "frob", "plugin:next-tab", "Next Tab", ""] {
        assert_eq!(
            build_actions_run_request_for(action_reference_text)
                .expect_err("names no action")
                .to_string(),
            format!("unknown action: {action_reference_text}")
        );
    }
}

#[test]
fn actions_run_puts_its_client_in_a_command_that_has_a_client_argument() {
    let client_id = ClientId::from_uuid(build_fixed_test_uuid());
    assert_eq!(
        build_actions_run_request("lock", Some(client_id), Direction::Right, 3)
            .expect("registered"),
        SessionRequest::Command(Box::new(Command::SetLockMode(LockModeArgs {
            is_locked: true,
            client_id: Some(client_id),
        })))
    );
    assert_eq!(
        build_actions_run_request("quit", Some(client_id), Direction::Right, 3)
            .expect("registered"),
        SessionRequest::Command(Box::new(Command::Quit(QuitArgs {
            client_id: Some(client_id),
        })))
    );
    assert_eq!(
        build_actions_run_request("close-pane", Some(client_id), Direction::Right, 3)
            .expect("registered"),
        SessionRequest::Command(Box::new(Command::ClosePane(ClosePaneArgs::default())))
    );
}

#[test]
fn actions_run_builds_with_this_clis_direction_and_scroll_line_count() {
    assert_eq!(
        build_actions_run_request("new-pane", None, Direction::Down, 3).expect("registered"),
        SessionRequest::Command(Box::new(Command::NewPane(NewPaneArgs {
            placement: NewPanePlacement::Split {
                source_pane_id: None,
                tab_id: None,
                direction: Direction::Down,
            },
            working_directory: None,
            spawn_spec: None,
            client_id: None,
        })))
    );
    assert_eq!(
        build_actions_run_request("scroll-pane-down", None, Direction::Right, 7)
            .expect("registered"),
        SessionRequest::Command(Box::new(Command::ScrollPane(ScrollPaneArgs {
            pane_id: None,
            scroll_line_count: -7,
        })))
    );
}

#[test]
fn actions_run_is_an_action_verb_whose_client_rides_on_its_source() {
    let client_id = ClientId::from_uuid(build_fixed_test_uuid());
    let client_id_text = client_id.to_string();
    let parsed_command = parse_cli_command(&[
        "koshi",
        "actions",
        "run",
        "close-pane",
        "--client",
        &client_id_text,
    ]);

    assert!(parsed_command.is_action_verb());
    assert_eq!(parsed_command.get_target_client_id(), Some(client_id));
    assert_eq!(parsed_command.get_source_client_id(), Some(client_id));
    assert_eq!(
        parsed_command.list_session_choice_flags(),
        &["--client <client-id>"]
    );
    assert_eq!(
        parsed_command.build_action_command(&ResolvedTargets::default(), Direction::Right),
        None
    );
    for argument_values in [
        &["koshi", "actions", "list"][..],
        &["koshi", "actions", "explain", "new-tab"][..],
    ] {
        assert!(!parse_cli_command(argument_values).is_action_verb());
    }
}

#[test]
fn the_session_request_of_a_verb_is_its_command_and_of_actions_run_is_its_request() {
    let new_tab_command = parse_cli_command(&["koshi", "new-tab"]);
    assert_eq!(
        new_tab_command.build_session_request(&ResolvedTargets::default(), Direction::Right, None),
        SessionRequest::Command(Box::new(Command::NewTab(NewTabArgs::default())))
    );

    let actions_run_command = parse_cli_command(&["koshi", "actions", "run", "new-tab"]);
    let actions_run_request = build_actions_run_request_for("new-tab").expect("registered");
    assert_eq!(
        actions_run_command.build_session_request(
            &ResolvedTargets::default(),
            Direction::Right,
            Some(actions_run_request.clone()),
        ),
        actions_run_request
    );
}

#[test]
fn each_action_verb_names_the_flags_that_pick_its_session() {
    let flag_cases: [(&[&str], &[&str]); 5] = [
        (
            &["koshi", "new-pane"],
            &[
                "--session <name-or-id>",
                "--tab <name-or-id>",
                "--pane <pane-id>",
                "--client <client-id>",
            ],
        ),
        (&["koshi", "lock"], &["--client <client-id>"]),
        (&["koshi", "close-pane"], &["--pane <pane-id>"]),
        (
            &["koshi", "move-tab", "--index", "0"],
            &["--tab <name-or-id>"],
        ),
        (
            &["koshi", "close-tab"],
            &["--session <name-or-id>", "--tab <name-or-id>"],
        ),
    ];
    for (argument_values, expected_flags) in flag_cases {
        assert_eq!(
            parse_cli_command(argument_values).list_session_choice_flags(),
            expected_flags,
            "{argument_values:?}"
        );
    }
    assert_eq!(
        parse_cli_command(&["koshi", "list-sessions"]).list_session_choice_flags(),
        &[] as &[&str]
    );
}

#[test]
fn move_tab_with_several_clients_names_the_tab_flag() {
    let command = parse_cli_command(&["koshi", "move-tab", "--index", "2"]);
    let help = CliCommand::format_command_rejection_help(
        &command,
        RejectReason::TargetAmbiguous,
        Some(SEVERAL_CLIENTS_ATTACHED_HELP.to_string()),
    );

    assert_eq!(
        CliError::CommandRejected {
            reason: RejectReason::TargetAmbiguous,
            help,
        }
        .to_string(),
        "target matched more than one; specify an explicit id\n  several clients are attached; \
         pass --tab <name-or-id>"
    );
}

#[test]
fn lock_with_several_clients_names_the_client_flag() {
    let command = parse_cli_command(&["koshi", "lock"]);
    let help = CliCommand::format_command_rejection_help(
        &command,
        RejectReason::TargetAmbiguous,
        Some(SEVERAL_CLIENTS_ATTACHED_HELP.to_string()),
    );

    assert_eq!(
        CliError::CommandRejected {
            reason: RejectReason::TargetAmbiguous,
            help,
        }
        .to_string(),
        "target matched more than one; specify an explicit id\n  several clients are attached; \
         pass --client <client-id>"
    );
}

#[test]
fn a_bare_new_pane_with_several_clients_names_every_flag_that_picks_its_target() {
    let command = parse_cli_command(&["koshi", "new-pane"]);
    let help = CliCommand::format_command_rejection_help(
        &command,
        RejectReason::TargetAmbiguous,
        Some(SEVERAL_CLIENTS_ATTACHED_HELP.to_string()),
    );

    assert_eq!(
        help.as_deref(),
        Some(
            "several clients are attached; pass --pane <pane-id> or --tab <name-or-id> or \
             --client <client-id>"
        )
    );
}

#[test]
fn new_tab_naming_its_session_with_several_clients_names_only_the_client_flag() {
    let command = parse_cli_command(&["koshi", "new-tab", "--session", "work"]);
    let help = CliCommand::format_command_rejection_help(
        &command,
        RejectReason::TargetAmbiguous,
        Some(SEVERAL_CLIENTS_ATTACHED_HELP.to_string()),
    );

    assert_eq!(
        help.as_deref(),
        Some("several clients are attached; pass --client <client-id>")
    );
}

#[test]
fn each_verb_names_the_flags_that_pick_the_client_it_acts_for() {
    let client_choice_cases: [(&[&str], &[&str]); 10] = [
        (
            &["koshi", "new-pane"],
            &[
                "--pane <pane-id>",
                "--tab <name-or-id>",
                "--client <client-id>",
            ],
        ),
        (
            &["koshi", "new-pane", "--floating"],
            &["--client <client-id>"],
        ),
        (
            &["koshi", "run", "--", "true"],
            &[
                "--pane <pane-id>",
                "--tab <name-or-id>",
                "--client <client-id>",
            ],
        ),
        (
            &["koshi", "run", "--floating", "--", "true"],
            &["--client <client-id>"],
        ),
        (&["koshi", "new-tab"], &["--client <client-id>"]),
        (
            &["koshi", "focus-tab", "--index", "2"],
            &["--client <client-id>"],
        ),
        (
            &["koshi", "move-tab", "--index", "2"],
            &["--tab <name-or-id>"],
        ),
        (&["koshi", "close-tab"], &["--tab <name-or-id>"]),
        (&["koshi", "close-pane"], &["--pane <pane-id>"]),
        (&["koshi", "list-sessions"], &[]),
    ];

    for (argument_values, client_choice_flags) in client_choice_cases {
        assert_eq!(
            parse_cli_command(argument_values).list_client_choice_flags(),
            client_choice_flags,
            "{argument_values:?}"
        );
    }
}

#[test]
fn an_action_text_parses_as_a_bare_name_or_a_core_reference() {
    let new_tab_reference = ActionReference::from_core_action_name("new-tab").expect("valid name");
    assert_eq!(
        parse_action_reference_text("new-tab"),
        Some(new_tab_reference.clone())
    );
    assert_eq!(
        parse_action_reference_text("core:new-tab"),
        Some(new_tab_reference)
    );
    assert_eq!(parse_action_reference_text("plugin:new-tab"), None);
    assert_eq!(parse_action_reference_text("New Tab"), None);
}

#[test]
fn an_action_that_takes_arguments_names_the_verb_that_supplies_them() {
    for (action_name, expected_invocation) in [
        ("focus-tab", "koshi focus-tab"),
        ("write-to-pane", "koshi input"),
        ("move-floating-pane", "koshi move-pane --x --y"),
    ] {
        assert_eq!(
            format_argument_verb_invocation(
                &ActionReference::from_core_action_name(action_name).expect("valid name")
            ),
            expected_invocation
        );
    }
}

#[test]
fn download_parses_paths_client_folder_and_replace() {
    assert_eq!(
        parse_cli_command(&["koshi", "download", "report.pdf", "notes"]),
        CliCommand::Download {
            paths: vec!["report.pdf".to_string(), "notes".to_string()],
            client_id: None,
            destination_directory: None,
            should_replace: false,
        }
    );
    let parsed_cli = parse_cli_arguments(&[
        "koshi",
        "download",
        "/srv/db.dump",
        "--remote",
        "desk",
        "--to",
        "/home/user/backups",
        "--replace",
    ]);
    assert_eq!(parsed_cli.remote_server_reference.as_deref(), Some("desk"));
    assert_eq!(
        parsed_cli.command,
        Some(CliCommand::Download {
            paths: vec!["/srv/db.dump".to_string()],
            client_id: None,
            destination_directory: Some(PathBuf::from("/home/user/backups")),
            should_replace: true,
        })
    );
}

#[test]
fn download_and_upload_need_at_least_one_path() {
    assert_eq!(
        parse_cli_error(&["koshi", "download"]).kind(),
        ErrorKind::MissingRequiredArgument
    );
    assert_eq!(
        parse_cli_error(&["koshi", "upload", "--remote", "desk"]).kind(),
        ErrorKind::MissingRequiredArgument
    );
}

#[test]
fn download_refuses_client_with_remote() {
    let client_id_text = Uuid::nil().to_string();
    assert_eq!(
        parse_cli_error(&[
            "koshi",
            "download",
            "report.pdf",
            "--client",
            &client_id_text,
            "--remote",
            "desk",
        ])
        .kind(),
        ErrorKind::ArgumentConflict
    );
}

#[test]
fn download_refuses_to_and_replace_without_remote() {
    assert_eq!(
        parse_cli_error(&[
            "koshi",
            "download",
            "report.pdf",
            "--to",
            "/home/user/backups"
        ])
        .kind(),
        ErrorKind::MissingRequiredArgument
    );
    assert_eq!(
        parse_cli_error(&["koshi", "download", "report.pdf", "--replace"]).kind(),
        ErrorKind::MissingRequiredArgument
    );
}

#[test]
fn upload_parses_local_paths() {
    assert_eq!(
        parse_cli_command(&["koshi", "upload", "shot.png", "--remote", "desk"]),
        CliCommand::Upload {
            local_paths: vec![PathBuf::from("shot.png")],
        }
    );
}
