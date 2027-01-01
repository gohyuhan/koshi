//! Tests for the `koshi.kdl` app-config parser.

use super::*;

use std::net::Ipv6Addr;

use crate::types::{ClientConfig, LoggingConfig, NotificationConfig};

/// An absolute folder on the OS the test runs on, for `download-folder`.
#[cfg(unix)]
const TEST_DOWNLOAD_FOLDER: &str = "/home/user/Downloads";
/// An absolute folder on the OS the test runs on, for `download-folder`.
#[cfg(windows)]
const TEST_DOWNLOAD_FOLDER: &str = "C:/Users/user/Downloads";

/// Parses `config_source_text` as `koshi.kdl`, panicking on error, and drops
/// warnings.
fn parse_config(config_source_text: &str) -> PartialKoshiConfig {
    parse_file(config_source_text).layer
}

/// Parses `config_source_text`, returning both the layer and the warnings.
fn parse_with_warnings(config_source_text: &str) -> (PartialKoshiConfig, Vec<String>) {
    let app_config = parse_file(config_source_text);
    (app_config.layer, app_config.parse_warnings)
}

/// Parses `config_source_text` as `koshi.kdl` whole — layer, theme name, and warnings —
/// panicking on error.
fn parse_file(config_source_text: &str) -> AppConfigFile {
    let config_source_text_with_version = add_config_version(config_source_text);
    parse_app_config(Path::new("koshi.kdl"), &config_source_text_with_version)
        .expect("valid config")
}

/// Asserts `validation_error` is [`ConfigError::Validation`] with exactly
/// `expected_problem_messages`, in that order, and that its text is those
/// messages joined by `; `.
#[track_caller]
fn assert_validation(validation_error: ConfigError, expected_problem_messages: &[&str]) {
    let ConfigError::Validation { problem_messages } = &validation_error else {
        panic!("expected a validation error, got {validation_error:?}");
    };
    assert_eq!(problem_messages, expected_problem_messages);
    assert_eq!(
        validation_error.to_string(),
        expected_problem_messages.join("; ")
    );
}

fn add_config_version(config_source_text: &str) -> String {
    if config_source_text
        .lines()
        .any(|config_line_text| config_line_text.trim_start().starts_with("version "))
    {
        config_source_text.to_string()
    } else if let Some(config_source_text_without_bom) = config_source_text.strip_prefix('\u{feff}')
    {
        format!("\u{feff}version 1\n{config_source_text_without_bom}")
    } else {
        format!("version 1\n{config_source_text}")
    }
}

#[test]
fn version_only_source_sets_no_layer() {
    let app_config = parse_file("");
    assert_eq!(
        app_config,
        AppConfigFile {
            schema_version: 1,
            layer: PartialKoshiConfig::default(),
            theme_name: None,
            parse_warnings: Vec::new(),
            remote_listen_error: None,
        }
    );
}

#[test]
fn parse_records_the_schema_version_the_file_declares() {
    for schema_version in 1..=SCHEMA_VERSION {
        let app_config_file = parse_app_config(
            Path::new("koshi.kdl"),
            &format!("version {schema_version}\npane {{\n    gap 1\n}}\n"),
        )
        .unwrap();
        assert_eq!(app_config_file.schema_version, schema_version);
    }
}

#[test]
fn missing_version_is_a_validation_error() {
    let validation_error =
        parse_app_config(Path::new("koshi.kdl"), "pane {}").expect_err("version is required");
    assert_validation(
        validation_error,
        &["line 1, column 1: file must declare `version`"],
    );
}

#[test]
fn a_missing_version_names_where_the_first_node_starts() {
    let validation_error = parse_app_config(Path::new("koshi.kdl"), "// settings\n\npane {}")
        .expect_err("version is required");
    assert_validation(
        validation_error,
        &["line 3, column 1: file must declare `version`"],
    );
    let validation_error =
        parse_app_config(Path::new("koshi.kdl"), "").expect_err("version is required");
    assert_validation(
        validation_error,
        &["line 1, column 1: file must declare `version`"],
    );
}

#[test]
fn the_theme_line_records_the_name_outside_the_merge_layer() {
    // `koshi.kdl` only names the theme; the colors come from the matching
    // `themes/<name>.kdl`, which the loader reads. The name rides beside the
    // layer, never inside it.
    let app_config = parse_file("theme \"midnight\"");
    assert_eq!(app_config.theme_name, Some("midnight".to_string()));
    assert_eq!(app_config.layer.theme, None);
}

#[test]
fn a_blank_theme_name_is_skipped_with_a_warning() {
    // An empty name is skipped like any other bad field; the built-in theme
    // stands.
    let app_config = parse_file("theme \"\"");
    assert_eq!(app_config.theme_name, None);
    assert_eq!(
        app_config.parse_warnings,
        vec!["line 2, column 1: ignored `theme`: must not be empty".to_string()]
    );
}

#[test]
fn a_whitespace_only_theme_name_is_skipped_with_a_warning() {
    // `theme "   "` is treated as blank, not as a name of three spaces.
    let app_config = parse_file("theme \"   \"");
    assert_eq!(app_config.theme_name, None);
    assert_eq!(
        app_config.parse_warnings,
        vec!["line 2, column 1: ignored `theme`: must not be empty".to_string()]
    );
}

#[test]
fn a_non_string_theme_name_is_skipped_with_a_warning() {
    let app_config = parse_file("theme 42");
    assert_eq!(app_config.theme_name, None);
    assert_eq!(
        app_config.parse_warnings,
        vec!["line 2, column 1: ignored `theme`: expected a string".to_string()]
    );
}

#[test]
fn a_repeated_theme_line_keeps_the_first_and_warns() {
    // `theme` may appear once like the rest: the subsequent line is dropped and
    // the first stands.
    let app_config = parse_file("theme \"midnight\"\ntheme \"solarized\"");
    assert_eq!(app_config.theme_name, Some("midnight".to_string()));
    assert_eq!(
        app_config.parse_warnings,
        vec!["line 3, column 1: ignored duplicate `theme` section".to_string()]
    );
}

#[test]
fn allow_beta_features_records_what_it_is_set_to() {
    assert_eq!(
        parse_config("allow-beta-features #true").should_allow_beta_features,
        Some(true)
    );
    assert_eq!(
        parse_config("allow-beta-features #false").should_allow_beta_features,
        Some(false)
    );
}

#[test]
fn an_absent_allow_beta_features_sets_no_layer() {
    assert_eq!(parse_config("").should_allow_beta_features, None);
}

#[test]
fn a_non_boolean_allow_beta_features_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) = parse_with_warnings("allow-beta-features \"yes\"");
    assert_eq!(app_config_layer.should_allow_beta_features, None);
    assert_eq!(
        parse_warnings,
        vec![
            "line 2, column 1: ignored `allow-beta-features`: expected a boolean (#true or #false)"
                .to_string()
        ]
    );
}

#[test]
fn a_repeated_allow_beta_features_line_keeps_the_first_and_warns() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("allow-beta-features #true\nallow-beta-features #false");
    assert_eq!(app_config_layer.should_allow_beta_features, Some(true));
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 1: ignored duplicate `allow-beta-features` section".to_string()]
    );
}

#[test]
fn allow_other_users_records_what_it_is_set_to() {
    assert_eq!(
        parse_config("allow-other-users #true").should_allow_other_users,
        Some(true)
    );
    assert_eq!(
        parse_config("allow-other-users #false").should_allow_other_users,
        Some(false)
    );
}

#[test]
fn an_absent_allow_other_users_sets_no_layer() {
    // Absent leaves the field unset; the built-in `false` stands.
    assert_eq!(parse_config("").should_allow_other_users, None);
}

#[test]
fn a_non_boolean_allow_other_users_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) = parse_with_warnings("allow-other-users \"yes\"");
    assert_eq!(app_config_layer.should_allow_other_users, None);
    assert_eq!(
        parse_warnings,
        vec![
            "line 2, column 1: ignored `allow-other-users`: expected a boolean (#true or #false)"
                .to_string()
        ]
    );
}

#[test]
fn a_repeated_allow_other_users_line_keeps_the_first_and_warns() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("allow-other-users #true\nallow-other-users #false");
    assert_eq!(app_config_layer.should_allow_other_users, Some(true));
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 1: ignored duplicate `allow-other-users` section".to_string()]
    );
}

#[test]
fn remote_listen_records_the_address_it_names() {
    assert_eq!(
        parse_config("remote-listen \"127.0.0.1:7654\"").remote_listen_address,
        Some(Some(SocketAddr::from(([127, 0, 0, 1], 7654))))
    );
}

#[test]
fn an_absent_remote_listen_sets_no_layer() {
    // Absent leaves the field unset; no address is named.
    assert_eq!(parse_config("").remote_listen_address, None);
}

#[test]
fn a_non_string_remote_listen_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) = parse_with_warnings("remote-listen 7654");
    assert_eq!(app_config_layer.remote_listen_address, None);
    assert_eq!(
        parse_warnings,
        vec!["line 2, column 1: ignored `remote-listen`: expected a string".to_string()]
    );
}

#[test]
fn a_blank_remote_listen_is_skipped_with_a_warning() {
    // An empty value is skipped; the field stays unset.
    let (app_config_layer, parse_warnings) = parse_with_warnings("remote-listen \"\"");
    assert_eq!(app_config_layer.remote_listen_address, None);
    assert_eq!(
        parse_warnings,
        vec!["line 2, column 1: ignored `remote-listen`: must not be empty".to_string()]
    );
}

#[test]
fn an_ipv6_remote_listen_records_the_address_it_names() {
    assert_eq!(
        parse_config("remote-listen \"[::]:7654\"").remote_listen_address,
        Some(Some(SocketAddr::from((Ipv6Addr::UNSPECIFIED, 7654))))
    );
}

#[test]
fn a_host_name_remote_listen_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("remote-listen \"localhost:7654\"");
    assert_eq!(app_config_layer.remote_listen_address, None);
    assert_eq!(
        parse_warnings,
        vec![
            "line 2, column 1: ignored `remote-listen`: `localhost:7654` is not an IP address and port, such as \
             `192.0.2.20:7654`"
                .to_string()
        ]
    );
}

#[test]
fn a_remote_listen_with_no_port_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) = parse_with_warnings("remote-listen \"192.0.2.20\"");
    assert_eq!(app_config_layer.remote_listen_address, None);
    assert_eq!(
        parse_warnings,
        vec![
            "line 2, column 1: ignored `remote-listen`: `192.0.2.20` is not an IP address and port, such as \
             `192.0.2.20:7654`"
                .to_string()
        ]
    );
}

#[test]
fn a_repeated_remote_listen_line_keeps_the_first_and_warns() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("remote-listen \"127.0.0.1:7654\"\nremote-listen \"0.0.0.0:9000\"");
    assert_eq!(
        app_config_layer.remote_listen_address,
        Some(Some(SocketAddr::from(([127, 0, 0, 1], 7654))))
    );
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 1: ignored duplicate `remote-listen` section".to_string()]
    );
}

#[test]
fn shared_sessions_dir_records_the_directory_it_names() {
    assert_eq!(
        parse_config("shared-sessions-dir \"/var/run/koshi\"").shared_sessions_directory,
        Some(Some(PathBuf::from("/var/run/koshi")))
    );
}

#[test]
fn an_absent_shared_sessions_dir_sets_no_layer() {
    // Absent leaves the field unset; the platform's machine-wide directory
    // stands.
    assert_eq!(parse_config("").shared_sessions_directory, None);
}

#[test]
fn a_non_string_shared_sessions_dir_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) = parse_with_warnings("shared-sessions-dir 42");
    assert_eq!(app_config_layer.shared_sessions_directory, None);
    assert_eq!(
        parse_warnings,
        vec!["line 2, column 1: ignored `shared-sessions-dir`: expected a string".to_string()]
    );
}

#[test]
fn a_blank_shared_sessions_dir_is_skipped_with_a_warning() {
    // An empty value is skipped; the platform's machine-wide directory stands.
    let (app_config_layer, parse_warnings) = parse_with_warnings("shared-sessions-dir \"\"");
    assert_eq!(app_config_layer.shared_sessions_directory, None);
    assert_eq!(
        parse_warnings,
        vec!["line 2, column 1: ignored `shared-sessions-dir`: must not be empty".to_string()]
    );
}

#[test]
fn a_repeated_shared_sessions_dir_line_keeps_the_first_and_warns() {
    let (app_config_layer, parse_warnings) = parse_with_warnings(
        "shared-sessions-dir \"/var/run/koshi\"\nshared-sessions-dir \"/tmp/koshi\"",
    );
    assert_eq!(
        app_config_layer.shared_sessions_directory,
        Some(Some(PathBuf::from("/var/run/koshi")))
    );
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 1: ignored duplicate `shared-sessions-dir` section".to_string()]
    );
}

#[test]
fn auto_close_session_records_what_it_is_set_to() {
    assert_eq!(
        parse_config("auto-close-session #true").should_auto_close_session,
        Some(true)
    );
    assert_eq!(
        parse_config("auto-close-session #false").should_auto_close_session,
        Some(false)
    );
}

#[test]
fn an_absent_auto_close_session_sets_no_layer() {
    // Absent leaves the field unset; the built-in `false` stands.
    assert_eq!(parse_config("").should_auto_close_session, None);
}

#[test]
fn a_non_boolean_auto_close_session_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) = parse_with_warnings("auto-close-session \"yes\"");
    assert_eq!(app_config_layer.should_auto_close_session, None);
    assert_eq!(
        parse_warnings,
        vec![
            "line 2, column 1: ignored `auto-close-session`: expected a boolean (#true or #false)"
                .to_string()
        ]
    );
}

#[test]
fn pane_clipboard_writes_records_both_fields() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("pane-clipboard-writes {\n    allow #true\n    max-copy-bytes 1\n}");
    assert_eq!(
        app_config_layer.pane_clipboard_writes,
        Some(PartialPaneClipboardWriteConfig {
            should_allow_writes: Some(true),
            maximum_copy_byte_count: Some(1),
        })
    );
    assert_eq!(parse_warnings, Vec::<String>::new());
}

#[test]
fn an_absent_pane_clipboard_writes_section_sets_no_layer() {
    assert_eq!(parse_config("").pane_clipboard_writes, None);
}

#[test]
fn a_pane_clipboard_writes_section_sets_only_the_fields_it_lists() {
    assert_eq!(
        parse_config("pane-clipboard-writes {\n    allow #false\n}").pane_clipboard_writes,
        Some(PartialPaneClipboardWriteConfig {
            should_allow_writes: Some(false),
            maximum_copy_byte_count: None,
        })
    );
}

#[test]
fn a_max_copy_bytes_below_one_is_skipped_with_a_warning() {
    for max_copy_bytes_text in ["0", "-5"] {
        let (app_config_layer, parse_warnings) = parse_with_warnings(&format!(
            "pane-clipboard-writes {{\n    allow #true\n    max-copy-bytes {max_copy_bytes_text}\n}}"
        ));
        assert_eq!(
            app_config_layer.pane_clipboard_writes,
            Some(PartialPaneClipboardWriteConfig {
                should_allow_writes: Some(true),
                maximum_copy_byte_count: None,
            })
        );
        assert_eq!(
            parse_warnings,
            vec!["line 4, column 5: ignored `pane-clipboard-writes.max-copy-bytes`: must be at least 1".to_string()]
        );
    }
}

#[test]
fn a_max_copy_bytes_that_is_not_an_integer_is_skipped_with_a_warning() {
    for max_copy_bytes_text in ["\"8388608\"", "1.5", "#true"] {
        let (app_config_layer, parse_warnings) = parse_with_warnings(&format!(
            "pane-clipboard-writes {{\n    max-copy-bytes {max_copy_bytes_text}\n}}"
        ));
        assert_eq!(
            app_config_layer.pane_clipboard_writes,
            Some(PartialPaneClipboardWriteConfig::default())
        );
        assert_eq!(
            parse_warnings,
            vec!["line 3, column 5: ignored `pane-clipboard-writes.max-copy-bytes`: expected an integer".to_string()]
        );
    }
}

#[test]
fn a_max_copy_bytes_past_the_largest_size_becomes_the_largest_size() {
    assert_eq!(
        parse_config(
            "pane-clipboard-writes {\n    max-copy-bytes 999999999999999999999999999999\n}"
        )
        .pane_clipboard_writes,
        Some(PartialPaneClipboardWriteConfig {
            should_allow_writes: None,
            maximum_copy_byte_count: Some(usize::MAX),
        })
    );
}

#[test]
fn a_non_boolean_pane_clipboard_writes_allow_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("pane-clipboard-writes {\n    allow \"yes\"\n}");
    assert_eq!(
        app_config_layer.pane_clipboard_writes,
        Some(PartialPaneClipboardWriteConfig::default())
    );
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored `pane-clipboard-writes.allow`: expected a boolean (#true or #false)"
                .to_string()
        ]
    );
}

#[test]
fn an_unknown_pane_clipboard_writes_key_warns_with_the_nearest_key() {
    let (_, parse_warnings) =
        parse_with_warnings("pane-clipboard-writes {\n    max-copy-byte 10\n}");
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored unknown key `pane-clipboard-writes.max-copy-byte`; did you mean \
             `pane-clipboard-writes.max-copy-bytes`?"
                .to_string()
        ]
    );
}

#[test]
fn the_attention_section_records_each_key() {
    let (app_config_layer, parse_warnings) = parse_with_warnings(
        "attention {\n    bell #false\n    notify #true\n    command-finished #false\n    \
         program-blocked #false\n    program-done #true\n    program-failed #false\n}",
    );
    assert_eq!(
        app_config_layer.attention,
        Some(PartialAttentionConfig {
            should_raise_for_bell: Some(false),
            should_raise_for_notify: Some(true),
            should_raise_for_command_finished: Some(false),
            should_raise_for_program_blocked: Some(false),
            should_raise_for_program_done: Some(true),
            should_raise_for_program_failed: Some(false),
        })
    );
    assert_eq!(parse_warnings, Vec::<String>::new());
}

#[test]
fn an_absent_attention_section_sets_no_layer() {
    assert_eq!(parse_config("").attention, None);
}

#[test]
fn an_attention_section_sets_only_the_keys_it_lists() {
    assert_eq!(
        parse_config("attention {\n    command-finished #false\n}").attention,
        Some(PartialAttentionConfig {
            should_raise_for_bell: None,
            should_raise_for_notify: None,
            should_raise_for_command_finished: Some(false),
            should_raise_for_program_blocked: None,
            should_raise_for_program_done: None,
            should_raise_for_program_failed: None,
        })
    );
}

#[test]
fn a_non_boolean_unknown_or_repeated_attention_entry_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) = parse_with_warnings(
        "attention {\n    bell \"off\"\n    bel #false\n}\nattention {\n    notify #false\n}",
    );
    assert_eq!(
        app_config_layer.attention,
        Some(PartialAttentionConfig::default())
    );
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored `attention.bell`: expected a boolean (#true or #false)"
                .to_string(),
            "line 4, column 5: ignored unknown key `attention.bel`; did you mean \
             `attention.bell`?"
                .to_string(),
            "line 6, column 1: ignored duplicate `attention` section".to_string(),
        ]
    );
}

#[test]
fn a_colors_block_in_the_app_file_is_ignored() {
    // Colors belong to a theme file. An inline `colors` block in `koshi.kdl`
    // is an unknown top-level node and sets nothing.
    let app_config = parse_file("theme \"midnight\"\ncolors {\n    accent \"#ff0000\"\n}");
    assert_eq!(app_config.theme_name, Some("midnight".to_string()));
    assert_eq!(app_config.layer.theme, None);
    assert_eq!(
        app_config.parse_warnings,
        vec!["line 3, column 1: ignored unknown key `colors`; did you mean `copy`?".to_string()]
    );
}

#[test]
fn parse_update_applies_every_configured_field() {
    let update =
        parse_config("update {\n    auto-check #false\n    check-interval-days 30\n    allow-prerelease #true\n}")
            .update
            .expect("update section present");
    assert_eq!(
        update,
        PartialUpdateConfig {
            should_auto_check_for_updates: Some(false),
            check_interval_days: Some(30),
            should_allow_prerelease_updates: Some(true),
        }
    );
}

#[test]
fn a_non_boolean_allow_prerelease_is_a_validation_error() {
    let validation_error = parse_app_config(
        Path::new("koshi.kdl"),
        "version 2\nupdate {\n    allow-prerelease 1\n}",
    )
    .expect_err("integer is not a boolean");
    assert_validation(validation_error, &["line 3, column 5: invalid config key `update.allow-prerelease`: expected a boolean (#true or #false)"]);
}

#[test]
fn update_block_sets_only_the_fields_it_lists() {
    assert_eq!(
        parse_config("update {\n    auto-check #true\n}").update,
        Some(PartialUpdateConfig {
            should_auto_check_for_updates: Some(true),
            ..PartialUpdateConfig::default()
        })
    );
}

#[test]
fn empty_update_block_sets_an_all_none_section() {
    assert_eq!(
        parse_config("update {\n}").update,
        Some(PartialUpdateConfig::default())
    );
}

#[test]
fn an_unknown_top_level_node_warns_with_a_suggestion() {
    let (app_config_layer, parse_warnings) = parse_with_warnings("frobnicate {\n    whatever 5\n}");
    assert_eq!(app_config_layer.update, None);
    assert_eq!(app_config_layer.mouse, None);
    assert_eq!(
        parse_warnings,
        vec![
            "line 2, column 1: ignored unknown key `frobnicate`; did you mean `update`?"
                .to_string()
        ]
    );
}

#[test]
fn unknown_field_inside_update_warns() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("update {\n    auto-check #true\n    frequency 5\n}");
    let update = app_config_layer.update.expect("update section present");
    assert_eq!(update.should_auto_check_for_updates, Some(true));
    assert_eq!(update.check_interval_days, None);
    assert_eq!(
        parse_warnings,
        ["line 4, column 5: ignored unknown key `update.frequency`; did you mean `update.auto-check`?"]
    );
}

#[test]
fn non_boolean_auto_check_is_a_validation_error() {
    let validation_error = parse_app_config(
        Path::new("koshi.kdl"),
        "version 2\nupdate {\n    auto-check \"yes\"\n}",
    )
    .expect_err("string is not a boolean");
    assert_validation(validation_error, &["line 3, column 5: invalid config key `update.auto-check`: expected a boolean (#true or #false)"]);
}

#[test]
fn non_integer_interval_is_a_validation_error() {
    let validation_error = parse_app_config(
        Path::new("koshi.kdl"),
        "version 2\nupdate {\n    check-interval-days #true\n}",
    )
    .expect_err("boolean is not an integer");
    assert_validation(validation_error, &["line 3, column 5: invalid config key `update.check-interval-days`: expected an integer"]);
}

#[test]
fn negative_interval_is_a_validation_error() {
    let validation_error = parse_app_config(
        Path::new("koshi.kdl"),
        "version 2\nupdate {\n    check-interval-days -3\n}",
    )
    .expect_err("negative does not fit u32");
    assert_validation(validation_error, &["line 3, column 5: invalid config key `update.check-interval-days`: must be between 0 and 4294967295"]);
}

#[test]
fn extra_argument_on_a_field_is_a_validation_error() {
    let validation_error = parse_app_config(
        Path::new("koshi.kdl"),
        "version 2\nupdate {\n    check-interval-days 3 9\n}",
    )
    .expect_err("two values is not one");
    assert_validation(validation_error, &["line 3, column 5: invalid config key `update.check-interval-days`: expected exactly one value"]);
}

#[test]
fn a_duplicate_update_section_is_a_validation_error() {
    let validation_error = parse_app_config(
        Path::new("koshi.kdl"),
        "version 2\nupdate {\n    auto-check #true\n}\nupdate {\n    auto-check #false\n}",
    )
    .expect_err("two update sections");
    assert_validation(
        validation_error,
        &["line 5, column 1: `update` is declared more than once"],
    );
}

#[test]
fn a_refused_file_lists_every_problem_in_file_order() {
    let validation_error = parse_app_config(
        Path::new("koshi.kdl"),
        "version 2\nfrobnicate #true\npane {\n}\nupdate { auto-check \"yes\" }\n",
    )
    .expect_err("a bad update value refuses the file");
    assert_validation(
        validation_error,
        &[
            "line 2, column 1: ignored unknown key `frobnicate`; did you mean `update`?",
            "line 5, column 10: invalid config key `update.auto-check`: expected a boolean \
             (#true or #false)",
        ],
    );
}

#[test]
fn every_bad_update_field_is_listed() {
    let validation_error = parse_app_config(
        Path::new("koshi.kdl"),
        "version 2\nupdate {\n    auto-check \"yes\"\n    check-interval-days -3\n}",
    )
    .expect_err("two bad update values");
    assert_validation(
        validation_error,
        &[
            "line 3, column 5: invalid config key `update.auto-check`: expected a boolean \
             (#true or #false)",
            "line 4, column 5: invalid config key `update.check-interval-days`: must be between 0 \
             and 4294967295",
        ],
    );
}

#[test]
fn a_missing_version_is_listed_with_a_bad_update_field() {
    let validation_error = parse_app_config(
        Path::new("koshi.kdl"),
        "update {\n    auto-check \"yes\"\n}",
    )
    .expect_err("no version and a bad update value");
    assert_validation(
        validation_error,
        &[
            "line 1, column 1: file must declare `version`",
            "line 2, column 5: invalid config key `update.auto-check`: expected a boolean \
             (#true or #false)",
        ],
    );
}

#[test]
fn a_repeated_update_section_is_listed_and_its_fields_are_not_read() {
    let validation_error = parse_app_config(
        Path::new("koshi.kdl"),
        "version 2\nupdate {\n    auto-check \"yes\"\n}\nupdate {\n    allow-prerelease 1\n}",
    )
    .expect_err("a bad update value and a repeated update section");
    assert_validation(
        validation_error,
        &[
            "line 3, column 5: invalid config key `update.auto-check`: expected a boolean \
             (#true or #false)",
            "line 5, column 1: `update` is declared more than once",
        ],
    );
}

#[test]
fn a_current_schema_version_is_accepted() {
    let app_config_layer = parse_config("version 2\nupdate {\n    auto-check #false\n}");
    assert_eq!(
        app_config_layer
            .update
            .expect("update section present")
            .should_auto_check_for_updates,
        Some(false)
    );
}

#[test]
fn a_newer_schema_version_is_a_validation_error() {
    let validation_error = parse_app_config(Path::new("koshi.kdl"), "version 999")
        .expect_err("version newer than this build");
    assert_validation(
        validation_error,
        &["line 1, column 1: config schema version 999 is newer than this koshi supports (3)"],
    );
}

#[test]
fn a_duplicate_version_is_a_hard_error() {
    // A second `version` refuses the whole file; a repeated field-partial
    // section is only a warning.
    let validation_error = parse_app_config(
        Path::new("koshi.kdl"),
        "version 1\nversion 999\npane {\n    min-cols 5\n}",
    )
    .expect_err("duplicate version rejected");
    assert_validation(
        validation_error,
        &["line 2, column 1: `version` is declared more than once"],
    );
}

#[test]
fn a_version_with_children_is_a_validation_error() {
    let validation_error = parse_app_config(Path::new("koshi.kdl"), "version 1 {}")
        .expect_err("version children rejected");
    assert_validation(
        validation_error,
        &["line 1, column 1: `version` takes no children"],
    );
}

#[test]
fn syntax_error_is_a_parse_error() {
    let invalid_config_text = "update { auto-check #true";
    let config_parse_error =
        parse_app_config(Path::new("koshi.kdl"), invalid_config_text).expect_err("unclosed block");

    let ConfigError::Parse { parse_error_detail } = config_parse_error else {
        panic!("expected a parse error, got {config_parse_error:?}");
    };
    assert_eq!(
        parse_error_detail,
        "line 1, column 8: No closing '}' for child block"
    );
}

// --- Field-partial sections ---------------------------------------------------

#[test]
fn scrollback_section_parses_both_fields() {
    assert_eq!(
        parse_config("scrollback {\n    max-lines 50000\n    max-bytes 1048576\n}").scrollback,
        Some(PartialScrollbackConfig {
            maximum_line_count: Some(50_000),
            maximum_byte_count: Some(1_048_576),
            should_scroll_to_input: None,
        })
    );
}

#[test]
fn scrollback_scroll_on_input_parses() {
    let scrollback = parse_config("scrollback {\n    scroll-on-input #false\n}")
        .scrollback
        .expect("scrollback section present");
    assert_eq!(scrollback.should_scroll_to_input, Some(false));
}

#[test]
fn layout_new_pane_direction_parses() {
    let layout = parse_config("layout {\n    new-pane-direction \"down\"\n}")
        .layout
        .expect("layout section present");
    assert_eq!(layout.new_pane_direction, Some(Direction::Down));
}

#[test]
fn mouse_section_parses_every_field() {
    let mouse = parse_config(
        "mouse {\n    border-resize #false\n    scroll-lines 5\n    wheel \"ignore\"\n}",
    )
    .mouse
    .expect("mouse section present");
    assert_eq!(mouse.can_resize_pane_border, Some(false));
    assert_eq!(mouse.scroll_line_count, Some(5));
    assert_eq!(mouse.wheel_scroll, Some(WheelScroll::Ignore));
}

#[test]
fn remote_reconnect_records_what_it_is_set_to() {
    assert_eq!(
        parse_config("remote-reconnect #true").should_reconnect_remote_session,
        Some(true)
    );
    assert_eq!(
        parse_config("remote-reconnect #false").should_reconnect_remote_session,
        Some(false)
    );
}

#[test]
fn image_support_defaults_to_enabled_and_accepts_false() {
    assert!(ClientConfig::default().supports_image_protocols);
    assert_eq!(
        parse_config("image-support #false").supports_image_protocols,
        Some(false)
    );
}

#[test]
fn reduced_motion_defaults_to_disabled_and_accepts_true() {
    assert!(!ClientConfig::default().should_reduce_motion);
    assert_eq!(
        parse_config("reduced-motion #true").should_reduce_motion,
        Some(true)
    );
}

#[test]
fn stay_in_pane_placement_mode_after_placement_defaults_to_enabled_and_accepts_false() {
    assert!(ClientConfig::default().should_stay_in_pane_placement_mode_after_placement);
    assert_eq!(
        parse_config("stay-in-pane-placement-mode-after-placement #false")
            .should_stay_in_pane_placement_mode_after_placement,
        Some(false)
    );
}

#[test]
fn a_non_boolean_stay_in_pane_placement_mode_after_placement_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("stay-in-pane-placement-mode-after-placement \"no\"");
    assert_eq!(
        app_config_layer.should_stay_in_pane_placement_mode_after_placement,
        None
    );
    assert_eq!(
        parse_warnings,
        vec![
            "line 2, column 1: ignored `stay-in-pane-placement-mode-after-placement`: expected a boolean (#true or #false)"
                .to_string()
        ]
    );
}

#[test]
fn a_non_boolean_reduced_motion_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) = parse_with_warnings("reduced-motion \"yes\"");
    assert_eq!(app_config_layer.should_reduce_motion, None);
    assert_eq!(
        parse_warnings,
        vec![
            "line 2, column 1: ignored `reduced-motion`: expected a boolean (#true or #false)"
                .to_string()
        ]
    );
}

#[test]
fn an_absent_remote_reconnect_leaves_dialing_again_on() {
    // Absent leaves the field unset; the built-in `true` stands.
    assert_eq!(parse_config("").should_reconnect_remote_session, None);
    assert!(ClientConfig::default().should_reconnect_remote_session);
}

#[test]
fn a_non_boolean_remote_reconnect_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) = parse_with_warnings("remote-reconnect \"yes\"");
    assert_eq!(app_config_layer.should_reconnect_remote_session, None);
    assert_eq!(
        parse_warnings,
        vec![
            "line 2, column 1: ignored `remote-reconnect`: expected a boolean (#true or #false)"
                .to_string()
        ]
    );
}

#[test]
fn local_echo_defaults_to_auto_and_takes_each_mode() {
    assert_eq!(parse_config("").local_echo, None);
    assert_eq!(ClientConfig::default().local_echo, LocalEchoMode::Auto);
    for (mode_text, local_echo_mode) in [
        ("auto", LocalEchoMode::Auto),
        ("always", LocalEchoMode::Always),
        ("never", LocalEchoMode::Never),
    ] {
        assert_eq!(
            parse_config(&format!("local-echo \"{mode_text}\"")).local_echo,
            Some(local_echo_mode)
        );
    }
}

#[test]
fn a_local_echo_that_names_no_mode_is_skipped_with_a_warning() {
    for local_echo_line in ["local-echo \"on\"", "local-echo \"Auto\""] {
        let (app_config_layer, parse_warnings) = parse_with_warnings(local_echo_line);
        assert_eq!(app_config_layer.local_echo, None);
        assert_eq!(
            parse_warnings,
            vec![
                "line 2, column 1: ignored `local-echo`: expected \"auto\", \"always\", or \"never\""
                    .to_string()
            ]
        );
    }
}

#[test]
fn a_repeated_remote_reconnect_line_keeps_the_first_and_warns() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("remote-reconnect #false\nremote-reconnect #true");
    assert_eq!(
        app_config_layer.should_reconnect_remote_session,
        Some(false)
    );
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 1: ignored duplicate `remote-reconnect` section".to_string()]
    );
}

#[test]
fn remote_link_timeout_records_what_it_is_set_to_down_to_one_second() {
    assert_eq!(
        parse_config("remote-link-timeout-ms 45000").remote_link_timeout_ms,
        Some(45_000)
    );
    assert_eq!(
        parse_config("remote-link-timeout-ms 1000").remote_link_timeout_ms,
        Some(1_000)
    );
    assert_eq!(
        parse_config("remote-link-timeout-ms 4294967295").remote_link_timeout_ms,
        Some(u32::MAX)
    );
}

#[test]
fn an_absent_remote_link_timeout_leaves_thirty_seconds() {
    assert_eq!(parse_config("").remote_link_timeout_ms, None);
    assert_eq!(ClientConfig::default().remote_link_timeout_ms, 30_000);
}

#[test]
fn a_remote_link_timeout_out_of_range_or_not_an_integer_is_skipped_with_a_warning() {
    for (config_text, expected_warning) in [
        (
            "remote-link-timeout-ms 999",
            "line 2, column 1: ignored `remote-link-timeout-ms`: must be at least 1000",
        ),
        (
            "remote-link-timeout-ms 0",
            "line 2, column 1: ignored `remote-link-timeout-ms`: must be at least 1000",
        ),
        (
            "remote-link-timeout-ms -5",
            "line 2, column 1: ignored `remote-link-timeout-ms`: must be at least 1000",
        ),
        (
            "remote-link-timeout-ms 4294967296",
            "line 2, column 1: ignored `remote-link-timeout-ms`: must be at most 4294967295",
        ),
        (
            "remote-link-timeout-ms \"30s\"",
            "line 2, column 1: ignored `remote-link-timeout-ms`: expected an integer",
        ),
    ] {
        let (app_config_layer, parse_warnings) = parse_with_warnings(config_text);
        assert_eq!(
            app_config_layer.remote_link_timeout_ms, None,
            "{config_text}"
        );
        assert_eq!(
            parse_warnings,
            vec![expected_warning.to_string()],
            "{config_text}"
        );
    }
}

#[test]
fn a_repeated_remote_link_timeout_line_keeps_the_first_and_warns() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("remote-link-timeout-ms 5000\nremote-link-timeout-ms 9000");
    assert_eq!(app_config_layer.remote_link_timeout_ms, Some(5_000));
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 1: ignored duplicate `remote-link-timeout-ms` section".to_string()]
    );
}

#[test]
fn max_frames_per_second_records_each_value_from_30_to_120() {
    for max_frames_per_second in [30, 60, 120] {
        assert_eq!(
            parse_config(&format!("max-frames-per-second {max_frames_per_second}"))
                .max_frames_per_second,
            Some(max_frames_per_second)
        );
    }
}

#[test]
fn a_repeated_max_frames_per_second_line_keeps_the_first_and_warns() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("max-frames-per-second 30\nmax-frames-per-second 120");
    assert_eq!(app_config_layer.max_frames_per_second, Some(30));
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 1: ignored duplicate `max-frames-per-second` section".to_string()]
    );
}

#[test]
fn a_misspelled_max_frames_per_second_names_the_real_key() {
    let (app_config_layer, parse_warnings) = parse_with_warnings("max-frame-per-second 30");
    assert_eq!(app_config_layer.max_frames_per_second, None);
    assert_eq!(
        parse_warnings,
        vec![
            "line 2, column 1: ignored unknown key `max-frame-per-second`; did you mean `max-frames-per-second`?"
                .to_string()
        ]
    );
}

#[test]
fn an_absent_max_frames_per_second_leaves_60() {
    assert_eq!(parse_config("").max_frames_per_second, None);
    assert_eq!(ClientConfig::default().max_frames_per_second, 60);
}

#[test]
fn a_max_frames_per_second_out_of_range_or_not_an_integer_is_skipped_with_a_warning() {
    for (config_text, expected_warning) in [
        (
            "max-frames-per-second 29",
            "line 2, column 1: ignored `max-frames-per-second`: must be between 30 and 120",
        ),
        (
            "max-frames-per-second 121",
            "line 2, column 1: ignored `max-frames-per-second`: must be between 30 and 120",
        ),
        (
            "max-frames-per-second 0",
            "line 2, column 1: ignored `max-frames-per-second`: must be between 30 and 120",
        ),
        (
            "max-frames-per-second -60",
            "line 2, column 1: ignored `max-frames-per-second`: must be between 30 and 120",
        ),
        (
            "max-frames-per-second 65596",
            "line 2, column 1: ignored `max-frames-per-second`: must be between 30 and 120",
        ),
        (
            "max-frames-per-second \"60\"",
            "line 2, column 1: ignored `max-frames-per-second`: expected an integer",
        ),
    ] {
        let (app_config_layer, parse_warnings) = parse_with_warnings(config_text);
        assert_eq!(
            app_config_layer.max_frames_per_second, None,
            "{config_text}"
        );
        assert_eq!(
            parse_warnings,
            vec![expected_warning.to_string()],
            "{config_text}"
        );
    }
}

#[test]
fn copy_section_parses() {
    let copy = parse_config("copy {\n    trim-trailing-whitespace #false\n}")
        .copy
        .expect("copy section present");
    assert_eq!(copy.should_trim_trailing_whitespace, Some(false));
}

#[test]
fn terminal_section_parses_including_default_shell() {
    let terminal =
        parse_config("terminal {\n    term \"xterm\"\n    colorterm \"truecolor\"\n    default-shell \"/bin/zsh\"\n}")
            .terminal
            .expect("terminal section present");
    assert_eq!(terminal.term, Some("xterm".to_string()));
    assert_eq!(terminal.colorterm, Some("truecolor".to_string()));
    assert_eq!(terminal.default_shell, Some(Some("/bin/zsh".to_string())));
}

#[test]
fn extended_keys_parses_both_modes_and_warns_on_any_other_value() {
    let on_request = parse_config("terminal {\n    extended-keys \"on-request\"\n}")
        .terminal
        .expect("terminal section present");
    assert_eq!(
        on_request.extended_keys_mode,
        Some(ExtendedKeysMode::OnRequest)
    );

    let always = parse_config("terminal {\n    extended-keys \"always\"\n}")
        .terminal
        .expect("terminal section present");
    assert_eq!(always.extended_keys_mode, Some(ExtendedKeysMode::Always));

    let (app_config_layer, parse_warnings) =
        parse_with_warnings("terminal {\n    extended-keys \"sometimes\"\n}");
    assert_eq!(
        app_config_layer
            .terminal
            .and_then(|terminal| terminal.extended_keys_mode),
        None
    );
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 5: ignored `terminal.extended-keys`: expected \"on-request\" or \"always\"".to_string()]
    );
}

#[test]
fn a_blank_term_or_colorterm_is_skipped_so_the_built_in_identity_stands() {
    // A blank or whitespace-only `term`/`colorterm` is dropped like any bad
    // field; the built-in `xterm-256color`/`truecolor` identity applies.
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("terminal {\n    term \"\"\n    colorterm \"  \"\n}");
    let terminal = app_config_layer.terminal.expect("terminal section present");
    assert_eq!(terminal.term, None);
    assert_eq!(terminal.colorterm, None);
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored `terminal.term`: must not be empty".to_string(),
            "line 4, column 5: ignored `terminal.colorterm`: must not be empty".to_string(),
        ]
    );
}

#[test]
fn an_empty_default_shell_is_skipped_so_the_shell_falls_back_to_the_environment() {
    // An empty or whitespace-only `default-shell` is dropped like any bad
    // field; `default_shell` stays unset and the spawn path falls back to
    // `$SHELL`/`%COMSPEC%`.
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("terminal {\n    default-shell \"\"\n}");
    assert_eq!(
        app_config_layer
            .terminal
            .and_then(|terminal| terminal.default_shell),
        None
    );
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 5: ignored `terminal.default-shell`: must not be empty".to_string()]
    );
}

#[test]
fn surrounding_whitespace_is_trimmed_off_every_nonempty_string_field() {
    // The value is stored trimmed of surrounding whitespace, the field still
    // applies, and no warning is raised.
    let app_config = parse_file(
        "theme \"  midnight  \"\n\
         terminal {\n\
         term \" xterm-256color \"\n\
         colorterm \"\\ttruecolor \"\n\
         default-shell \" /bin/zsh \"\n\
         }",
    );
    assert_eq!(app_config.theme_name, Some("midnight".to_string()));
    let terminal = app_config.layer.terminal.expect("terminal section present");
    assert_eq!(terminal.term, Some("xterm-256color".to_string()));
    assert_eq!(terminal.colorterm, Some("truecolor".to_string()));
    assert_eq!(terminal.default_shell, Some(Some("/bin/zsh".to_string())));
    assert!(
        app_config.parse_warnings.is_empty(),
        "trimming is not a skip: {:?}",
        app_config.parse_warnings
    );
}

#[test]
fn inner_whitespace_in_a_string_field_is_left_alone() {
    // Only the ends are trimmed; whitespace inside the value survives intact.
    let terminal =
        parse_config("terminal {\n    default-shell \"/Applications/My Shell/bin/sh\"\n}")
            .terminal
            .expect("terminal section present");
    assert_eq!(
        terminal.default_shell,
        Some(Some("/Applications/My Shell/bin/sh".to_string()))
    );
}

#[test]
fn logging_section_parses() {
    let logging =
        parse_config("logging {\n    enabled #true\n    level \"error\"\n    format \"json\"\n}")
            .logging
            .expect("logging section present");
    assert_eq!(logging.is_enabled, Some(true));
    assert_eq!(logging.log_level, Some(LogLevel::Error));
    assert_eq!(logging.log_format, Some(LogFormat::Json));
}

#[test]
fn logging_level_and_format_accept_each_variant() {
    for (log_level_text, expected_log_level) in [
        ("info", LogLevel::Info),
        ("warning", LogLevel::Warning),
        ("error", LogLevel::Error),
    ] {
        let logging = parse_config(&format!("logging {{\n    level \"{log_level_text}\"\n}}"))
            .logging
            .expect("logging section present");
        assert_eq!(
            logging.log_level,
            Some(expected_log_level),
            "level {log_level_text}"
        );
    }
    for (log_format_text, expected_log_format) in
        [("pretty", LogFormat::Pretty), ("json", LogFormat::Json)]
    {
        let logging = parse_config(&format!("logging {{\n    format \"{log_format_text}\"\n}}"))
            .logging
            .expect("logging section present");
        assert_eq!(
            logging.log_format,
            Some(expected_log_format),
            "format {log_format_text}"
        );
    }
}

#[test]
fn a_bad_logging_level_is_skipped_with_a_warning() {
    // `verbose` is not a level: it is dropped with a warning, and `enabled`
    // beside it still applies.
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("logging {\n    level \"verbose\"\n    enabled #true\n}");
    let logging = app_config_layer.logging.expect("logging section present");
    assert_eq!(logging.log_level, None, "the bad level is dropped");
    assert_eq!(
        logging.is_enabled,
        Some(true),
        "the sibling field still applies"
    );
    assert_eq!(
        parse_warnings,
        vec![
            r#"line 3, column 5: ignored `logging.level`: expected "info", "warning", or "error""#
                .to_string()
        ]
    );
}

#[test]
fn a_bad_field_is_skipped_and_the_rest_of_the_section_applies() {
    // `max-lines` is a string where a number is required: it is dropped, but
    // `max-bytes` beside it still applies, and the whole parse still succeeds.
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("scrollback {\n    max-lines \"oops\"\n    max-bytes 500\n}");
    let scrollback = app_config_layer
        .scrollback
        .expect("scrollback section present");
    assert_eq!(scrollback.maximum_line_count, None);
    assert_eq!(scrollback.maximum_byte_count, Some(500));
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 5: ignored `scrollback.max-lines`: expected an integer".to_string()]
    );
}

#[test]
fn a_negative_scrollback_cap_becomes_zero() {
    // A negative cap is clamped to 0 ("no scrollback"), with no warning.
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("scrollback {\n    max-lines -5\n}");
    assert_eq!(
        app_config_layer
            .scrollback
            .expect("scrollback present")
            .maximum_line_count,
        Some(0)
    );
    assert!(
        parse_warnings.is_empty(),
        "a negative cap is clamped, not warned"
    );
}

#[test]
fn a_bad_direction_value_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("layout {\n    new-pane-direction \"sideways\"\n}");
    assert_eq!(
        app_config_layer
            .layout
            .expect("layout section present")
            .new_pane_direction,
        None
    );
    assert_eq!(
        parse_warnings,
        vec![
            r#"line 3, column 5: ignored `layout.new-pane-direction`: expected "left", "right", "up", or "down""#
                .to_string()
        ]
    );
}

#[test]
fn an_unknown_field_in_a_section_warns() {
    let (_, parse_warnings) = parse_with_warnings("scrollback {\n    frequency 5\n}");
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored unknown key `scrollback.frequency`; did you mean `scrollback.max-lines`?"
                .to_string()
        ]
    );
}

#[test]
fn a_duplicate_field_partial_section_warns_and_keeps_the_first() {
    let (app_config_layer, parse_warnings) = parse_with_warnings(
        "scrollback {\n    max-lines 100\n}\nscrollback {\n    max-lines 200\n}",
    );
    assert_eq!(
        app_config_layer
            .scrollback
            .expect("scrollback present")
            .maximum_line_count,
        Some(100)
    );
    assert_eq!(
        parse_warnings,
        vec!["line 5, column 1: ignored duplicate `scrollback` section".to_string()]
    );
}

#[test]
fn the_pane_gap_line_records_its_value() {
    assert_eq!(
        parse_config("pane {\n    gap 3\n}")
            .pane
            .expect("pane present")
            .gap_cell_count,
        Some(3)
    );
}

#[test]
fn a_pane_block_without_a_gap_line_leaves_the_gap_unset() {
    assert_eq!(
        parse_config("pane {\n    min-cols 2\n}")
            .pane
            .expect("pane present")
            .gap_cell_count,
        None
    );
}

// -- adversarial: type confusion and bounds -------------------------------

#[test]
fn a_string_pane_dimension_is_skipped_as_a_non_integer() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("pane {\n    min-cols \"wide\"\n}");
    assert_eq!(
        app_config_layer
            .pane
            .expect("pane present")
            .minimum_column_count,
        None
    );
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 5: ignored `pane.min-cols`: expected an integer".to_string()]
    );
}

#[test]
fn a_string_pane_gap_is_skipped_as_a_non_integer() {
    let (app_config_layer, parse_warnings) = parse_with_warnings("pane {\n    gap \"wide\"\n}");
    assert_eq!(
        app_config_layer.pane.expect("pane present").gap_cell_count,
        None
    );
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 5: ignored `pane.gap`: expected an integer".to_string()]
    );
}

#[test]
fn a_negative_pane_gap_is_skipped_not_clamped() {
    let (app_config_layer, parse_warnings) = parse_with_warnings("pane {\n    gap -1\n}");
    assert_eq!(
        app_config_layer.pane.expect("pane present").gap_cell_count,
        None
    );
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 5: ignored `pane.gap`: must be between 0 and 65535".to_string()]
    );
}

#[test]
fn a_pane_gap_past_the_cell_count_limit_is_skipped() {
    let (app_config_layer, parse_warnings) = parse_with_warnings("pane {\n    gap 70000\n}");
    assert_eq!(
        app_config_layer.pane.expect("pane present").gap_cell_count,
        None
    );
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 5: ignored `pane.gap`: must be between 0 and 65535".to_string()]
    );
}

#[test]
fn an_out_of_range_pane_dimension_is_skipped_with_the_range_reason() {
    // 70000 overflows u16 and -1 underflows it; both are skipped with the same
    // bound reason, and the default dimension stands.
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("pane {\n    min-cols 70000\n    min-rows -1\n}");
    let pane = app_config_layer.pane.expect("pane present");
    assert_eq!(pane.minimum_column_count, None);
    assert_eq!(pane.minimum_row_count, None);
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored `pane.min-cols`: must be between 0 and 65535".to_string(),
            "line 4, column 5: ignored `pane.min-rows`: must be between 0 and 65535".to_string(),
        ]
    );
}

#[test]
fn a_negative_scroll_lines_is_skipped_not_clamped() {
    // Scroll lines is a plain u16 field: a negative value is dropped with a
    // warning. Only the scrollback caps clamp.
    let (app_config_layer, parse_warnings) = parse_with_warnings("mouse {\n    scroll-lines -5\n}");
    assert_eq!(
        app_config_layer
            .mouse
            .expect("mouse present")
            .scroll_line_count,
        None
    );
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored `mouse.scroll-lines`: must be between 0 and 65535"
                .to_string()
        ]
    );
}

#[test]
fn a_garbage_version_value_is_a_validation_error() {
    let validation_error = parse_app_config(Path::new("koshi.kdl"), "version \"abc\"")
        .expect_err("string is not a version integer");
    assert_validation(
        validation_error,
        &["line 1, column 9: `version` must be an integer from 1 to 4294967295"],
    );
}

#[test]
fn a_negative_version_is_a_validation_error() {
    let validation_error = parse_app_config(Path::new("koshi.kdl"), "version -1")
        .expect_err("a negative version does not fit u32");
    assert_validation(
        validation_error,
        &["line 1, column 9: `version` must be an integer from 1 to 4294967295"],
    );
}

#[test]
fn a_comments_only_file_sets_no_layer_and_no_warnings() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("// only a comment\n// and another\n");
    assert_eq!(app_config_layer, PartialKoshiConfig::default());
    assert!(parse_warnings.is_empty());
}

#[test]
fn carriage_return_line_endings_parse_like_line_feeds() {
    // Text with CRLF line endings parses to the same values as the same text
    // with LF line endings.
    let line_feed_config_text = "scrollback {\n    max-lines 123\n}\n";
    let carriage_return_config_text = "scrollback {\r\n    max-lines 123\r\n}\r\n";
    let line_feed_scrollback = parse_config(line_feed_config_text)
        .scrollback
        .expect("lf scrollback present");
    let carriage_return_scrollback = parse_config(carriage_return_config_text)
        .scrollback
        .expect("crlf scrollback present");
    assert_eq!(line_feed_scrollback.maximum_line_count, Some(123));
    assert_eq!(carriage_return_scrollback.maximum_line_count, Some(123));
}

#[test]
fn a_whitespace_only_file_sets_no_layer_and_no_warnings() {
    // Spaces, tabs, and blank lines with no node at all leave every section
    // unset, the same as an empty file, and raise no warning.
    let (app_config_layer, parse_warnings) = parse_with_warnings("   \n\t  \n \n");
    assert_eq!(app_config_layer, PartialKoshiConfig::default());
    assert!(parse_warnings.is_empty());
}

#[test]
fn a_leading_byte_order_mark_is_tolerated() {
    // Text that starts with a UTF-8 byte order mark (U+FEFF) parses as if the
    // mark were absent.
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("\u{feff}scrollback {\n    max-lines 5\n}");
    assert_eq!(
        app_config_layer
            .scrollback
            .expect("scrollback present")
            .maximum_line_count,
        Some(5)
    );
    assert!(parse_warnings.is_empty());
}

#[test]
fn a_float_where_an_integer_is_required_is_skipped_as_a_non_integer() {
    // `1.5` parses as a KDL float, which is the wrong kind for a u16 dimension:
    // the field is dropped with the same reason a string would give, and the
    // default dimension stands.
    let (app_config_layer, parse_warnings) = parse_with_warnings("pane {\n    min-cols 1.5\n}");
    assert_eq!(
        app_config_layer
            .pane
            .expect("pane present")
            .minimum_column_count,
        None
    );
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 5: ignored `pane.min-cols`: expected an integer".to_string()]
    );
}

#[test]
fn the_largest_u32_interval_is_accepted_and_one_past_it_is_a_validation_error() {
    // u32's ceiling, 4294967295, fits the strict `update` interval field; one
    // more overflows it and refuses the whole file with the range reason.
    let at_maximum_config = parse_config("update {\n    check-interval-days 4294967295\n}")
        .update
        .expect("update present");
    assert_eq!(at_maximum_config.check_interval_days, Some(4_294_967_295));

    let validation_error = parse_app_config(
        Path::new("koshi.kdl"),
        "version 2\nupdate {\n    check-interval-days 4294967296\n}",
    )
    .expect_err("one past u32 max");
    assert_validation(validation_error, &["line 3, column 5: invalid config key `update.check-interval-days`: must be between 0 and 4294967295"]);
}

#[test]
fn the_first_unsupported_schema_version_is_rejected_at_the_boundary() {
    // The build supports schema version 3; version 4, one past the boundary,
    // is the smallest rejected version, named in the exact detail.
    let validation_error = parse_app_config(Path::new("koshi.kdl"), "version 4")
        .expect_err("version 4 is newer than this build");
    assert_validation(
        validation_error,
        &["line 1, column 1: config schema version 4 is newer than this koshi supports (3)"],
    );
}

#[test]
fn a_repeated_field_inside_one_section_keeps_the_last_value() {
    // Two `min-cols` lines in one `pane` block is not a duplicate section: the
    // subsequent value wins and no warning is raised.
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("pane {\n    min-cols 5\n    min-cols 10\n}");
    assert_eq!(
        app_config_layer
            .pane
            .expect("pane present")
            .minimum_column_count,
        Some(10)
    );
    assert!(parse_warnings.is_empty());
}

#[test]
fn a_field_with_no_value_is_skipped_with_a_warning() {
    // A bare `min-cols` with no argument has zero values where exactly one is
    // required: it is dropped like any bad field and the default stands.
    let (app_config_layer, parse_warnings) = parse_with_warnings("pane {\n    min-cols\n}");
    assert_eq!(
        app_config_layer
            .pane
            .expect("pane present")
            .minimum_column_count,
        None
    );
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 5: ignored `pane.min-cols`: expected exactly one value".to_string()]
    );
}

#[test]
fn an_unterminated_quote_is_a_parse_error_not_a_panic() {
    // A string value left open by a newline is a KDL lexer error, surfaced as
    // a parse error.
    let invalid_config_text = "terminal {\n    term \"xterm\n}";
    let config_parse_error = parse_app_config(Path::new("koshi.kdl"), invalid_config_text)
        .expect_err("unterminated string");

    let ConfigError::Parse { parse_error_detail } = config_parse_error else {
        panic!("expected a parse error, got {config_parse_error:?}");
    };
    assert_eq!(
        parse_error_detail,
        "line 2, column 10: Unexpected newline in single-line quoted string"
    );
}

#[test]
fn hostile_byte_sequences_never_panic_and_a_subsequent_valid_parse_still_succeeds() {
    // Each malformed input below returns a result and does not panic. A panic
    // fails the test, and the result is discarded.
    let hostile_config_sources: &[&str] = &[
        "\0",
        "{",
        "}",
        "pane {",
        "\"unterminated",
        "pane {\n    min-cols=5\n}",
        "pane {\n    min-cols \0\n}",
        "\u{feff}\u{feff}\u{feff}",
        "scrollback {\n    max-lines 999999999999999999999999999999\n}",
        &format!(
            "// {}\nscrollback {{\n    max-lines 7\n}}",
            "x".repeat(200_000)
        ),
        &"\u{4f60}\u{597d}".repeat(500),
        "version\tupdate\tpane",
        &"a {".repeat(5000),
        &"{".repeat(5000),
    ];
    for config_source_text in hostile_config_sources {
        let _ = parse_app_config(Path::new("koshi.kdl"), config_source_text);
    }

    // After the malformed inputs, a valid config still parses to its value.
    let valid_config = parse_config("scrollback {\n    max-lines 4242\n}");
    assert_eq!(
        valid_config
            .scrollback
            .expect("scrollback present")
            .maximum_line_count,
        Some(4242)
    );
}

#[test]
fn version_zero_is_a_validation_error() {
    let validation_error = parse_app_config(Path::new("koshi.kdl"), "version 0")
        .expect_err("schema versions start at one");
    assert_validation(
        validation_error,
        &["line 1, column 1: config schema version must be at least 1"],
    );
}

#[test]
fn a_version_with_a_named_property_is_a_validation_error() {
    // `version v=1` carries a named property where one plain value is required.
    let validation_error = parse_app_config(Path::new("koshi.kdl"), "version v=1")
        .expect_err("a property is not a plain value");
    assert_validation(
        validation_error,
        &["line 1, column 1: `version` takes exactly one integer argument"],
    );
}

#[test]
fn a_version_after_the_last_section_still_counts() {
    // `version` may appear anywhere in the file, not only on the first line.
    let app_config_layer = parse_config("pane {\n    min-cols 2\n}\nversion 1");
    assert_eq!(
        app_config_layer
            .pane
            .expect("pane present")
            .minimum_column_count,
        Some(2)
    );
}

#[test]
fn a_section_line_with_no_block_sets_an_all_none_section() {
    // A bare `pane` line has no `{ … }` block: the section is marked present
    // with every field unset, and no warning is raised.
    let (app_config_layer, parse_warnings) = parse_with_warnings("pane");
    assert_eq!(app_config_layer.pane, Some(PartialPaneConfig::default()));
    assert!(parse_warnings.is_empty());
}

#[test]
fn a_bare_update_line_sets_an_all_none_section() {
    let (app_config_layer, parse_warnings) = parse_with_warnings("update");
    assert_eq!(
        app_config_layer.update,
        Some(PartialUpdateConfig::default())
    );
    assert!(parse_warnings.is_empty());
}

#[test]
fn a_theme_line_with_a_child_block_is_skipped_with_a_warning() {
    let app_config = parse_file("theme \"midnight\" {\n}");
    assert_eq!(app_config.theme_name, None);
    assert_eq!(
        app_config.parse_warnings,
        vec!["line 2, column 1: ignored `theme`: takes no children".to_string()]
    );
}

#[test]
fn a_theme_line_with_no_value_is_skipped_with_a_warning() {
    let app_config = parse_file("theme");
    assert_eq!(app_config.theme_name, None);
    assert_eq!(
        app_config.parse_warnings,
        vec!["line 2, column 1: ignored `theme`: expected exactly one value".to_string()]
    );
}

#[test]
fn remote_listen_and_shared_sessions_dir_values_are_trimmed() {
    let app_config =
        parse_file("remote-listen \" 127.0.0.1:7654 \"\nshared-sessions-dir \" /var/run/koshi \"");
    assert_eq!(
        app_config.layer.remote_listen_address,
        Some(Some(SocketAddr::from(([127, 0, 0, 1], 7654))))
    );
    assert_eq!(
        app_config.layer.shared_sessions_directory,
        Some(Some(PathBuf::from("/var/run/koshi")))
    );
    assert!(app_config.parse_warnings.is_empty());
}

#[test]
fn an_update_field_with_a_child_block_is_a_validation_error() {
    let validation_error = parse_app_config(
        Path::new("koshi.kdl"),
        "version 2\nupdate {\n    auto-check #true {\n    }\n}",
    )
    .expect_err("a field carries no block");
    assert_validation(
        validation_error,
        &["line 3, column 5: invalid config key `update.auto-check`: takes no children"],
    );
}

#[test]
fn a_repeated_update_field_keeps_the_last_value() {
    // Two `auto-check` lines in one `update` block read like repeated fields
    // in a field-partial section: the subsequent value wins, with no warning.
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("update {\n    auto-check #true\n    auto-check #false\n}");
    assert_eq!(
        app_config_layer
            .update
            .expect("update present")
            .should_auto_check_for_updates,
        Some(false)
    );
    assert!(parse_warnings.is_empty());
}

#[test]
fn unknown_top_level_nodes_warn_once_each() {
    // Unknown names are not deduplicated: each occurrence warns.
    let (_, parse_warnings) = parse_with_warnings("frobnicate 1\nfrobnicate 2");
    assert_eq!(
        parse_warnings,
        vec![
            "line 2, column 1: ignored unknown key `frobnicate`; did you mean `update`?"
                .to_string(),
            "line 3, column 1: ignored unknown key `frobnicate`; did you mean `update`?"
                .to_string(),
        ]
    );
}

#[test]
fn the_same_unknown_key_twice_gives_two_warnings_told_apart_by_location() {
    let (_, parse_warnings) = parse_with_warnings("pane {\n    bogus 1\n    bogus 2\n}");
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored unknown key `pane.bogus`; did you mean `pane.gap`?"
                .to_string(),
            "line 4, column 5: ignored unknown key `pane.bogus`; did you mean `pane.gap`?"
                .to_string(),
        ]
    );
}

#[test]
fn each_repeated_section_gives_a_warning_at_its_own_line() {
    let (_, parse_warnings) = parse_with_warnings("pane {}\npane {}\npane {}");
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 1: ignored duplicate `pane` section".to_string(),
            "line 4, column 1: ignored duplicate `pane` section".to_string(),
        ]
    );
}

#[test]
fn warnings_arrive_in_file_order() {
    let (_, parse_warnings) =
        parse_with_warnings("theme \"\"\npane {\n    min-cols \"x\"\n}\nfrobnicate 1");
    assert_eq!(
        parse_warnings,
        vec![
            "line 2, column 1: ignored `theme`: must not be empty".to_string(),
            "line 4, column 5: ignored `pane.min-cols`: expected an integer".to_string(),
            "line 6, column 1: ignored unknown key `frobnicate`; did you mean `update`?"
                .to_string(),
        ]
    );
}

#[test]
fn a_scrollback_cap_above_usize_max_becomes_usize_max() {
    // 18446744073709551616 is one past u64::MAX; the cap saturates at
    // usize::MAX with no warning.
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("scrollback {\n    max-lines 18446744073709551616\n}");
    assert_eq!(
        app_config_layer
            .scrollback
            .expect("scrollback present")
            .maximum_line_count,
        Some(usize::MAX)
    );
    assert!(parse_warnings.is_empty());
}

#[test]
fn scroll_lines_at_the_u16_ceiling_is_accepted_and_one_past_is_skipped() {
    let maximum_scroll_lines_config = parse_config("mouse {\n    scroll-lines 65535\n}");
    assert_eq!(
        maximum_scroll_lines_config
            .mouse
            .expect("mouse present")
            .scroll_line_count,
        Some(65535)
    );

    let (app_config_layer, parse_warnings) =
        parse_with_warnings("mouse {\n    scroll-lines 65536\n}");
    assert_eq!(
        app_config_layer
            .mouse
            .expect("mouse present")
            .scroll_line_count,
        None
    );
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored `mouse.scroll-lines`: must be between 0 and 65535"
                .to_string()
        ]
    );
}

#[test]
fn a_field_with_a_named_property_is_skipped_with_a_warning() {
    // `min-cols x=5` carries a named property where one plain value is
    // required.
    let (app_config_layer, parse_warnings) = parse_with_warnings("pane {\n    min-cols x=5\n}");
    assert_eq!(
        app_config_layer
            .pane
            .expect("pane present")
            .minimum_column_count,
        None
    );
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 5: ignored `pane.min-cols`: expected exactly one value".to_string()]
    );
}

#[test]
fn wheel_accepts_each_variant() {
    for (wheel_behavior_text, expected_wheel_behavior) in [
        ("scroll-scrollback", WheelScroll::ScrollScrollback),
        ("ignore", WheelScroll::Ignore),
    ] {
        let mouse = parse_config(&format!(
            "mouse {{\n    wheel \"{wheel_behavior_text}\"\n}}"
        ))
        .mouse
        .expect("mouse section present");
        assert_eq!(
            mouse.wheel_scroll,
            Some(expected_wheel_behavior),
            "wheel {wheel_behavior_text}"
        );
    }
}

#[test]
fn a_bad_wheel_value_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) = parse_with_warnings("mouse {\n    wheel \"zoom\"\n}");
    assert_eq!(
        app_config_layer.mouse.expect("mouse present").wheel_scroll,
        None
    );
    assert_eq!(
        parse_warnings,
        vec![
            r#"line 3, column 5: ignored `mouse.wheel`: expected "scroll-scrollback" or "ignore""#
                .to_string()
        ]
    );
}

#[test]
fn a_bad_logging_format_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("logging {\n    format \"xml\"\n}");
    assert_eq!(
        app_config_layer
            .logging
            .expect("logging present")
            .log_format,
        None
    );
    assert_eq!(
        parse_warnings,
        vec![
            r#"line 3, column 5: ignored `logging.format`: expected "pretty" or "json""#
                .to_string()
        ]
    );
}

#[test]
fn max_log_file_size_in_mb_records_each_value_from_1_to_1024() {
    for max_log_file_size_in_mb in [1, 4, 1024] {
        let logging = parse_config(&format!(
            "logging {{\n    max-log-file-size-in-mb {max_log_file_size_in_mb}\n}}"
        ))
        .logging
        .expect("logging section present");
        assert_eq!(
            logging.max_log_file_size_in_mb,
            Some(max_log_file_size_in_mb)
        );
    }
}

#[test]
fn an_absent_max_log_file_size_in_mb_leaves_4() {
    let logging = parse_config("logging {\n    enabled #true\n}")
        .logging
        .expect("logging section present");
    assert_eq!(logging.max_log_file_size_in_mb, None);
    assert_eq!(LoggingConfig::default().max_log_file_size_in_mb, 4);
}

#[test]
fn a_max_log_file_size_in_mb_out_of_range_or_not_an_integer_is_skipped_with_a_warning() {
    for (config_text, expected_warning) in [
        (
            "logging {\n    max-log-file-size-in-mb 0\n    enabled #true\n}",
            "line 3, column 5: ignored `logging.max-log-file-size-in-mb`: must be between 1 and 1024",
        ),
        (
            "logging {\n    max-log-file-size-in-mb 1025\n    enabled #true\n}",
            "line 3, column 5: ignored `logging.max-log-file-size-in-mb`: must be between 1 and 1024",
        ),
        (
            "logging {\n    max-log-file-size-in-mb -4\n    enabled #true\n}",
            "line 3, column 5: ignored `logging.max-log-file-size-in-mb`: must be between 1 and 1024",
        ),
        (
            "logging {\n    max-log-file-size-in-mb 4294967300\n    enabled #true\n}",
            "line 3, column 5: ignored `logging.max-log-file-size-in-mb`: must be between 1 and 1024",
        ),
        (
            "logging {\n    max-log-file-size-in-mb \"4\"\n    enabled #true\n}",
            "line 3, column 5: ignored `logging.max-log-file-size-in-mb`: expected an integer",
        ),
        (
            "logging {\n    max-log-file-size-in-mb 4.5\n    enabled #true\n}",
            "line 3, column 5: ignored `logging.max-log-file-size-in-mb`: expected an integer",
        ),
    ] {
        let (app_config_layer, parse_warnings) = parse_with_warnings(config_text);
        let logging = app_config_layer
            .logging
            .expect("logging section present");
        assert_eq!(logging.max_log_file_size_in_mb, None, "{config_text}");
        assert_eq!(logging.is_enabled, Some(true), "{config_text}");
        assert_eq!(
            parse_warnings,
            vec![expected_warning.to_string()],
            "{config_text}"
        );
    }
}

#[test]
fn a_misspelled_max_log_file_size_in_mb_names_the_real_key() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("logging {\n    max-log-file-size-mb 8\n}");
    assert_eq!(
        app_config_layer
            .logging
            .expect("logging section present")
            .max_log_file_size_in_mb,
        None
    );
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored unknown key `logging.max-log-file-size-mb`; did you mean `logging.max-log-file-size-in-mb`?"
                .to_string()
        ]
    );
}

#[test]
fn new_pane_direction_accepts_each_variant() {
    for (direction_text, expected_direction) in [
        ("left", Direction::Left),
        ("right", Direction::Right),
        ("up", Direction::Up),
        ("down", Direction::Down),
    ] {
        let layout = parse_config(&format!(
            "layout {{\n    new-pane-direction \"{direction_text}\"\n}}"
        ))
        .layout
        .expect("layout section present");
        assert_eq!(
            layout.new_pane_direction,
            Some(expected_direction),
            "direction {direction_text}"
        );
    }
}

#[test]
fn an_unknown_field_in_each_section_suggests_its_nearest_key() {
    // One near-miss per section, each one edit away from a real key.
    for (config_source_text, expected_warning) in [
        (
            "pane {\n    min-col 5\n}",
            "line 3, column 5: ignored unknown key `pane.min-col`; did you mean `pane.min-cols`?",
        ),
        (
            "layout {\n    new-pane-directio \"down\"\n}",
            "line 3, column 5: ignored unknown key `layout.new-pane-directio`; did you mean `layout.new-pane-direction`?",
        ),
        (
            "mouse {\n    whel \"ignore\"\n}",
            "line 3, column 5: ignored unknown key `mouse.whel`; did you mean `mouse.wheel`?",
        ),
        (
            "copy {\n    trim-trailing-whitespac #true\n}",
            "line 3, column 5: ignored unknown key `copy.trim-trailing-whitespac`; did you mean `copy.trim-trailing-whitespace`?",
        ),
        (
            "terminal {\n    trem \"xterm\"\n}",
            "line 3, column 5: ignored unknown key `terminal.trem`; did you mean `terminal.term`?",
        ),
        (
            "logging {\n    levl \"info\"\n}",
            "line 3, column 5: ignored unknown key `logging.levl`; did you mean `logging.level`?",
        ),
    ] {
        let (_, parse_warnings) = parse_with_warnings(config_source_text);
        assert_eq!(
            parse_warnings,
            vec![expected_warning.to_string()],
            "source {config_source_text:?}"
        );
    }
}

#[test]
fn a_section_written_with_a_value_instead_of_a_block_is_named_in_the_warnings() {
    // `scrollback 5000` reads as a section with no block: nothing of it is
    // applied, and a warning names the section.
    let (app_config_layer, parse_warnings) = parse_with_warnings("scrollback 5000");

    assert_eq!(
        app_config_layer.scrollback,
        Some(PartialScrollbackConfig::default())
    );
    assert_eq!(
        parse_warnings,
        vec![
            "line 2, column 1: ignored `scrollback` value: a section takes a `{ … }` block"
                .to_string()
        ]
    );
}

#[test]
fn a_section_carrying_both_a_value_and_a_block_reads_the_block_and_names_the_value() {
    let (app_config_layer, parse_warnings) = parse_with_warnings("pane 7 { min-cols 12 }");

    assert_eq!(
        app_config_layer.pane,
        Some(PartialPaneConfig {
            minimum_column_count: Some(12),
            ..PartialPaneConfig::default()
        })
    );
    assert_eq!(
        parse_warnings,
        vec!["line 2, column 1: ignored `pane` value: a section takes a `{ … }` block".to_string()]
    );
}

#[test]
fn a_non_boolean_image_support_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) = parse_with_warnings("image-support \"yes\"");
    assert_eq!(app_config_layer.supports_image_protocols, None);
    assert_eq!(
        parse_warnings,
        vec![
            "line 2, column 1: ignored `image-support`: expected a boolean (#true or #false)"
                .to_string()
        ]
    );
}

#[test]
fn a_repeated_image_support_line_keeps_the_first_and_warns() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("image-support #false\nimage-support #true");
    assert_eq!(app_config_layer.supports_image_protocols, Some(false));
    assert_eq!(
        parse_warnings,
        vec!["line 3, column 1: ignored duplicate `image-support` section".to_string()]
    );
}

#[test]
fn the_notifications_section_records_each_key() {
    let (app_config_layer, parse_warnings) = parse_with_warnings(
        "notifications {\n    toast #false\n    attention-bell #false\n    system-notifications #true\n    toast-position \"bottom-left\"\n    toast-duration-ms 5000\n}",
    );
    assert_eq!(
        app_config_layer.notifications,
        Some(PartialNotificationConfig {
            should_show_toasts: Some(false),
            should_ring_attention_bell: Some(false),
            should_show_system_notifications: Some(true),
            toast_position: Some(ToastPosition::BottomLeft),
            toast_duration_ms: Some(5_000),
        })
    );
    assert_eq!(parse_warnings, Vec::<String>::new());
}

#[test]
fn each_toast_position_names_its_corner() {
    for (position_text, expected_toast_position) in [
        ("top-right", ToastPosition::TopRight),
        ("top-left", ToastPosition::TopLeft),
        ("bottom-right", ToastPosition::BottomRight),
        ("bottom-left", ToastPosition::BottomLeft),
    ] {
        assert_eq!(
            parse_config(&format!(
                "notifications {{\n    toast-position \"{position_text}\"\n}}"
            ))
            .notifications
            .and_then(|notifications| notifications.toast_position),
            Some(expected_toast_position)
        );
    }
}

#[test]
fn a_toast_duration_at_each_end_of_its_range_is_taken() {
    for toast_duration_ms in [1_000, 60_000] {
        assert_eq!(
            parse_config(&format!(
                "notifications {{\n    toast-duration-ms {toast_duration_ms}\n}}"
            ))
            .notifications
            .and_then(|notifications| notifications.toast_duration_ms),
            Some(toast_duration_ms)
        );
    }
}

#[test]
fn an_invalid_notifications_value_is_skipped_with_a_warning_and_the_others_apply() {
    let (app_config_layer, parse_warnings) = parse_with_warnings(
        "notifications {\n    toast \"yes\"\n    toast-position \"middle\"\n    toast-duration-ms 999\n    toast-durations 5000\n    attention-bell 1\n}\nnotifications {\n    toast-duration-ms 60001\n}",
    );
    assert_eq!(
        app_config_layer.notifications,
        Some(PartialNotificationConfig::default())
    );
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored `notifications.toast`: expected a boolean (#true or #false)"
                .to_string(),
            "line 4, column 5: ignored `notifications.toast-position`: expected \"top-right\", \
             \"top-left\", \"bottom-right\", or \"bottom-left\""
                .to_string(),
            "line 5, column 5: ignored `notifications.toast-duration-ms`: must be between 1000 \
             and 60000"
                .to_string(),
            "line 6, column 5: ignored unknown key `notifications.toast-durations`; did you mean \
             `notifications.toast-duration-ms`?"
                .to_string(),
            "line 7, column 5: ignored `notifications.attention-bell`: expected a boolean (#true \
             or #false)"
                .to_string(),
            "line 9, column 1: ignored duplicate `notifications` section".to_string(),
        ]
    );
}

#[test]
fn a_toast_duration_past_its_range_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("notifications {\n    toast-duration-ms 60001\n}");
    assert_eq!(
        app_config_layer.notifications,
        Some(PartialNotificationConfig::default())
    );
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored `notifications.toast-duration-ms`: must be between 1000 \
             and 60000"
                .to_string()
        ]
    );
}

#[test]
fn a_non_boolean_system_notifications_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("notifications {\n    system-notifications \"yes\"\n}");
    assert_eq!(
        app_config_layer.notifications,
        Some(PartialNotificationConfig {
            should_show_system_notifications: None,
            ..PartialNotificationConfig::default()
        })
    );
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored `notifications.system-notifications`: expected a boolean \
             (#true or #false)"
                .to_string()
        ]
    );
}

#[test]
fn a_file_without_the_notifications_section_reads_the_defaults() {
    let app_config_file = parse_file("reduced-motion #true");
    assert_eq!(app_config_file.layer.notifications, None);
    assert_eq!(app_config_file.schema_version, 1);
    assert_eq!(
        ClientConfig::default().notifications,
        NotificationConfig {
            should_show_toasts: true,
            should_ring_attention_bell: true,
            should_show_system_notifications: false,
            toast_position: ToastPosition::TopRight,
            toast_duration_ms: 3_000,
        }
    );
}

#[test]
fn the_file_transfer_section_records_each_key() {
    let (app_config_layer, parse_warnings) = parse_with_warnings(&format!(
        "file-transfer {{\n    ask-before-upload #true\n    ask-before-download #false\n    \
         download-folder \"{TEST_DOWNLOAD_FOLDER}\"\n    upload-cleanup-days 36500\n}}"
    ));
    assert_eq!(
        app_config_layer.file_transfer,
        Some(PartialFileTransferConfig {
            should_ask_before_upload: Some(true),
            should_ask_before_download: Some(false),
            download_directory: Some(PathBuf::from(TEST_DOWNLOAD_FOLDER)),
            upload_cleanup_days: Some(Some(36500)),
        })
    );
    assert_eq!(parse_warnings, Vec::<String>::new());
}

#[test]
fn an_absent_remote_server_section_sets_no_layer_and_no_viewer_blocks() {
    assert_eq!(parse_config("").remote_servers, None);
    assert_eq!(
        ClientConfig::default().remote_servers,
        Vec::<RemoteServerConfig>::new()
    );
}

#[test]
fn a_remote_server_section_records_its_server_and_key() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("remote-server \"desk\" {\n    allow-remote-actions #true\n}");
    assert_eq!(
        app_config_layer.remote_servers,
        Some(vec![RemoteServerConfig {
            server_reference: "desk".to_string(),
            can_server_act_on_viewer: Some(true),
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            session_folder_idle_minutes: 10,
            share_sockets: Vec::new(),
            allowed_forward_targets: Vec::new(),
        }])
    );
    assert_eq!(parse_warnings, Vec::<String>::new());
}

#[test]
fn a_false_allow_remote_actions_records_a_refusal() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("remote-server \"desk\" {\n    allow-remote-actions #false\n}");
    assert_eq!(
        app_config_layer.remote_servers,
        Some(vec![RemoteServerConfig {
            server_reference: "desk".to_string(),
            can_server_act_on_viewer: Some(false),
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            session_folder_idle_minutes: 10,
            share_sockets: Vec::new(),
            allowed_forward_targets: Vec::new(),
        }])
    );
    assert_eq!(parse_warnings, Vec::<String>::new());
}

#[test]
fn two_remote_server_sections_record_in_file_order_and_an_empty_block_holds_no_answer() {
    let (app_config_layer, parse_warnings) = parse_with_warnings(
        "remote-server \"desk\" {\n    allow-remote-actions #true\n}\nremote-server \"laptop\" {\n}",
    );
    assert_eq!(
        app_config_layer.remote_servers,
        Some(vec![
            RemoteServerConfig {
                server_reference: "desk".to_string(),
                can_server_act_on_viewer: Some(true),
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                session_folder_idle_minutes: 10,
                share_sockets: Vec::new(),
                allowed_forward_targets: Vec::new(),
            },
            RemoteServerConfig {
                server_reference: "laptop".to_string(),
                can_server_act_on_viewer: None,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                session_folder_idle_minutes: 10,
                share_sockets: Vec::new(),
                allowed_forward_targets: Vec::new(),
            },
        ])
    );
    assert_eq!(parse_warnings, Vec::<String>::new());
}

#[test]
fn an_unknown_remote_server_key_warns_with_a_suggestion_and_the_block_holds_no_answer() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("remote-server \"desk\" {\n    allow-remote-action #true\n}");
    assert_eq!(
        app_config_layer.remote_servers,
        Some(vec![RemoteServerConfig {
            server_reference: "desk".to_string(),
            can_server_act_on_viewer: None,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            session_folder_idle_minutes: 10,
            share_sockets: Vec::new(),
            allowed_forward_targets: Vec::new(),
        }])
    );
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored unknown key `remote-server.allow-remote-action`; did you \
             mean `remote-server.allow-remote-actions`?"
                .to_string()
        ]
    );
}

#[test]
fn a_non_boolean_allow_remote_actions_warns_and_the_block_holds_no_answer() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("remote-server \"desk\" {\n    allow-remote-actions \"yes\"\n}");
    assert_eq!(
        app_config_layer.remote_servers,
        Some(vec![RemoteServerConfig {
            server_reference: "desk".to_string(),
            can_server_act_on_viewer: None,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            session_folder_idle_minutes: 10,
            share_sockets: Vec::new(),
            allowed_forward_targets: Vec::new(),
        }])
    );
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored `remote-server.allow-remote-actions`: expected a boolean \
             (#true or #false)"
                .to_string()
        ]
    );
}

#[test]
fn an_auto_forward_ports_true_records_on() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("remote-server \"desk\" {\n    auto-forward-ports #true\n}");
    assert_eq!(
        app_config_layer.remote_servers,
        Some(vec![RemoteServerConfig {
            server_reference: "desk".to_string(),
            can_server_act_on_viewer: None,
            should_auto_forward_ports: true,
            can_server_write_clipboard: true,
            session_folder_idle_minutes: 10,
            share_sockets: Vec::new(),
            allowed_forward_targets: Vec::new(),
        }])
    );
    assert_eq!(parse_warnings, Vec::<String>::new());
}

#[test]
fn a_non_boolean_auto_forward_ports_warns_and_the_block_records_off() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("remote-server \"desk\" {\n    auto-forward-ports \"yes\"\n}");
    assert_eq!(
        app_config_layer.remote_servers,
        Some(vec![RemoteServerConfig {
            server_reference: "desk".to_string(),
            can_server_act_on_viewer: None,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            session_folder_idle_minutes: 10,
            share_sockets: Vec::new(),
            allowed_forward_targets: Vec::new(),
        }])
    );
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored `remote-server.auto-forward-ports`: expected a boolean \
             (#true or #false)"
                .to_string()
        ]
    );
}

#[test]
fn an_absent_auto_forward_ports_records_off() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("remote-server \"desk\" {\n    allow-remote-actions #true\n}");
    assert_eq!(
        app_config_layer.remote_servers,
        Some(vec![RemoteServerConfig {
            server_reference: "desk".to_string(),
            can_server_act_on_viewer: Some(true),
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            session_folder_idle_minutes: 10,
            share_sockets: Vec::new(),
            allowed_forward_targets: Vec::new(),
        }])
    );
    assert_eq!(parse_warnings, Vec::<String>::new());
}

#[test]
fn a_session_folder_idle_minutes_in_range_records_its_value() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("remote-server \"desk\" {\n    session-folder-idle-minutes 30\n}");
    assert_eq!(
        app_config_layer.remote_servers,
        Some(vec![RemoteServerConfig {
            server_reference: "desk".to_string(),
            can_server_act_on_viewer: None,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            session_folder_idle_minutes: 30,
            share_sockets: Vec::new(),
            allowed_forward_targets: Vec::new(),
        }])
    );
    assert_eq!(parse_warnings, Vec::<String>::new());
}

#[test]
fn a_session_folder_idle_minutes_out_of_range_warns_and_records_the_default() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("remote-server \"desk\" {\n    session-folder-idle-minutes 0\n}");
    assert_eq!(
        app_config_layer.remote_servers,
        Some(vec![RemoteServerConfig {
            server_reference: "desk".to_string(),
            can_server_act_on_viewer: None,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            session_folder_idle_minutes: 10,
            share_sockets: Vec::new(),
            allowed_forward_targets: Vec::new(),
        }])
    );
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored `remote-server.session-folder-idle-minutes`: must be \
             between 1 and 10080"
                .to_string()
        ]
    );
}

#[test]
fn a_remote_server_without_a_string_argument_warns_and_records_nothing() {
    for (config_source_text, expected_warning) in [
        (
            "remote-server {\n    allow-remote-actions #true\n}",
            "line 2, column 1: ignored `remote-server`: expected a string",
        ),
        (
            "remote-server 5 {\n    allow-remote-actions #true\n}",
            "line 2, column 1: ignored `remote-server`: expected a string",
        ),
        (
            "remote-server \"\" {\n    allow-remote-actions #true\n}",
            "line 2, column 1: ignored `remote-server`: must not be empty",
        ),
    ] {
        let (app_config_layer, parse_warnings) = parse_with_warnings(config_source_text);
        assert_eq!(
            app_config_layer.remote_servers, None,
            "{config_source_text}"
        );
        assert_eq!(
            parse_warnings,
            vec![expected_warning.to_string()],
            "{config_source_text}"
        );
    }
}

#[test]
fn a_second_remote_server_naming_the_same_server_warns_and_is_ignored() {
    let (app_config_layer, parse_warnings) = parse_with_warnings(
        "remote-server \"desk\" {\n    allow-remote-actions #true\n}\nremote-server \"desk\" {\n    \
         allow-remote-actions #false\n}",
    );
    assert_eq!(
        app_config_layer.remote_servers,
        Some(vec![RemoteServerConfig {
            server_reference: "desk".to_string(),
            can_server_act_on_viewer: Some(true),
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            session_folder_idle_minutes: 10,
            share_sockets: Vec::new(),
            allowed_forward_targets: Vec::new(),
        }])
    );
    assert_eq!(
        parse_warnings,
        vec!["line 5, column 1: ignored duplicate `remote-server` section for `desk`".to_string()]
    );
}

#[test]
fn an_absent_file_transfer_section_sets_no_layer() {
    assert_eq!(parse_config("").file_transfer, None);
}

#[test]
fn upload_cleanup_days_false_keeps_every_upload_and_one_is_the_least_count() {
    assert_eq!(
        parse_config("file-transfer {\n    upload-cleanup-days #false\n}").file_transfer,
        Some(PartialFileTransferConfig {
            upload_cleanup_days: Some(None),
            ..PartialFileTransferConfig::default()
        })
    );
    assert_eq!(
        parse_config("file-transfer {\n    upload-cleanup-days 1\n}").file_transfer,
        Some(PartialFileTransferConfig {
            upload_cleanup_days: Some(Some(1)),
            ..PartialFileTransferConfig::default()
        })
    );
}

#[test]
fn an_upload_cleanup_days_outside_its_range_or_of_another_kind_is_skipped_with_a_warning() {
    for refused_value in ["0", "36501", "-1", "#true", "\"30\"", "1.5"] {
        let (app_config_layer, parse_warnings) = parse_with_warnings(&format!(
            "file-transfer {{\n    upload-cleanup-days {refused_value}\n}}"
        ));
        assert_eq!(
            app_config_layer.file_transfer,
            Some(PartialFileTransferConfig::default()),
            "{refused_value}"
        );
        assert_eq!(
            parse_warnings,
            vec![
                "line 3, column 5: ignored `file-transfer.upload-cleanup-days`: expected an \
                 integer from 1 to 36500, or #false"
                    .to_string()
            ],
            "{refused_value}"
        );
    }
}

#[test]
fn an_empty_or_relative_download_folder_is_skipped_with_a_warning_naming_the_key() {
    let (app_config_layer, parse_warnings) = parse_with_warnings(
        "file-transfer {\n    download-folder \"\"\n    download-folder \"Downloads\"\n    \
         download-folder \"~/Downloads\"\n}",
    );
    assert_eq!(
        app_config_layer.file_transfer,
        Some(PartialFileTransferConfig::default())
    );
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored `file-transfer.download-folder`: must not be empty"
                .to_string(),
            "line 4, column 5: ignored `file-transfer.download-folder`: `Downloads` is not an \
             absolute path"
                .to_string(),
            "line 5, column 5: ignored `file-transfer.download-folder`: `~/Downloads` is not an \
             absolute path"
                .to_string(),
        ]
    );
}

#[test]
fn a_non_boolean_or_unknown_file_transfer_entry_is_skipped_with_a_warning() {
    let (app_config_layer, parse_warnings) = parse_with_warnings(
        "file-transfer {\n    ask-before-upload \"yes\"\n    ask-before-downloads #true\n}",
    );
    assert_eq!(
        app_config_layer.file_transfer,
        Some(PartialFileTransferConfig::default())
    );
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored `file-transfer.ask-before-upload`: expected a boolean \
             (#true or #false)"
                .to_string(),
            "line 4, column 5: ignored unknown key `file-transfer.ask-before-downloads`; did you \
             mean `file-transfer.ask-before-download`?"
                .to_string(),
        ]
    );
}

#[test]
fn open_url_schemes_keeps_each_scheme_once_in_lower_case() {
    assert_eq!(
        parse_config(r#"open-url-schemes "Zoommtg" "vscode" "zoommtg""#).open_url_schemes,
        Some(vec!["zoommtg".to_string(), "vscode".to_string()])
    );
    assert_eq!(
        parse_config("open-url-schemes").open_url_schemes,
        Some(Vec::new())
    );
}

#[test]
fn open_url_schemes_with_a_bad_argument_is_ignored_with_a_warning() {
    for (config_source_text, expected_warning) in [
        (
            r#"open-url-schemes "zoom mtg""#,
            "line 2, column 1: ignored `open-url-schemes`: `zoom mtg` is not a URL scheme",
        ),
        (
            r#"open-url-schemes "FILE""#,
            "line 2, column 1: ignored `open-url-schemes`: `file` links never open from a pane",
        ),
        (
            "open-url-schemes 7",
            "line 2, column 1: ignored `open-url-schemes`: expected URL schemes as strings, \
             such as \"zoommtg\"",
        ),
        (
            r#"open-url-schemes scheme="zoommtg""#,
            "line 2, column 1: ignored `open-url-schemes`: expected URL schemes as strings, \
             such as \"zoommtg\"",
        ),
    ] {
        let (partial_koshi_config, parse_warnings) = parse_with_warnings(config_source_text);
        assert_eq!(
            partial_koshi_config.open_url_schemes, None,
            "{config_source_text}"
        );
        assert_eq!(parse_warnings, vec![expected_warning.to_string()]);
    }
}

#[test]
fn open_url_schemes_reaches_the_client_config() {
    assert_eq!(
        ClientConfig::default().open_url_schemes,
        Vec::<String>::new()
    );
    let client_config = crate::layer::merge_client(
        ClientConfig::default(),
        vec![parse_config(r#"open-url-schemes "zoommtg""#)],
    );
    assert_eq!(client_config.open_url_schemes, vec!["zoommtg".to_string()]);
}

#[test]
fn viewer_socket_variables_keep_each_name_once_in_file_order() {
    assert_eq!(
        parse_config(r#"viewer-socket-variables "SSH_AUTH_SOCK" "_agent" "SSH_AUTH_SOCK""#)
            .viewer_socket_variables,
        Some(vec!["SSH_AUTH_SOCK".to_string(), "_agent".to_string()])
    );
    assert_eq!(
        parse_config("viewer-socket-variables").viewer_socket_variables,
        Some(Vec::new())
    );
}

#[test]
fn viewer_socket_variables_with_a_bad_argument_are_ignored_with_a_warning() {
    for (config_source_text, expected_warning) in [
        (
            r#"viewer-socket-variables "SSH-AUTH-SOCK""#,
            "line 2, column 1: ignored `viewer-socket-variables`: `SSH-AUTH-SOCK` is not an \
             environment variable name",
        ),
        (
            "viewer-socket-variables 7",
            "line 2, column 1: ignored `viewer-socket-variables`: expected strings as arguments",
        ),
        (
            r#"viewer-socket-variables name="SSH_AUTH_SOCK""#,
            "line 2, column 1: ignored `viewer-socket-variables`: expected strings as arguments",
        ),
    ] {
        let (partial_koshi_config, parse_warnings) = parse_with_warnings(config_source_text);
        assert_eq!(
            partial_koshi_config.viewer_socket_variables, None,
            "{config_source_text}"
        );
        assert_eq!(parse_warnings, vec![expected_warning.to_string()]);
    }
}

#[test]
fn viewer_socket_variables_reach_the_server_config() {
    assert_eq!(
        crate::types::ServerConfig::default().viewer_socket_variables,
        vec!["SSH_AUTH_SOCK".to_string()]
    );
    let server_config = crate::layer::merge_server(
        crate::types::ServerConfig::default(),
        vec![parse_config(r#"viewer-socket-variables "MY_AGENT""#)],
    );
    assert_eq!(
        server_config.viewer_socket_variables,
        vec!["MY_AGENT".to_string()]
    );
}

#[test]
fn a_remote_server_share_sockets_keeps_each_name_once() {
    let (app_config_layer, parse_warnings) = parse_with_warnings(
        "remote-server \"desk\" {\n    share-sockets \"SSH_AUTH_SOCK\" \"MY_AGENT\" \"SSH_AUTH_SOCK\"\n}",
    );
    let remote_server_config = app_config_layer
        .remote_servers
        .and_then(|remote_server_configs| remote_server_configs.into_iter().next())
        .expect("one remote-server block");
    assert_eq!(
        remote_server_config.share_sockets,
        vec!["SSH_AUTH_SOCK".to_string(), "MY_AGENT".to_string()]
    );
    assert_eq!(parse_warnings, Vec::<String>::new());
}

#[test]
fn a_remote_server_forward_target_is_a_lowercase_host_and_a_port() {
    for (key_text, expected_targets, expected_warnings) in [
        (
            "allow-forward-targets \"localhost:3000\" \"[::1]:80\" \"localhost:3000\"",
            vec!["localhost:3000".to_string(), "[::1]:80".to_string()],
            Vec::new(),
        ),
        ("allow-forward-targets", Vec::new(), Vec::new()),
        (
            "allow-forward-targets \"localhost:3000\" \"Desk:80\"",
            Vec::new(),
            vec![
                "line 3, column 5: ignored `remote-server.allow-forward-targets`: `Desk:80` \
                 is not a `<host>:<port>` in lowercase"
                    .to_string(),
            ],
        ),
    ] {
        let (app_config_layer, parse_warnings) =
            parse_with_warnings(&format!("remote-server \"desk\" {{\n    {key_text}\n}}"));
        let remote_server_config = app_config_layer
            .remote_servers
            .and_then(|remote_server_configs| remote_server_configs.into_iter().next())
            .expect("one remote-server block");
        assert_eq!(
            remote_server_config.allowed_forward_targets, expected_targets,
            "{key_text}"
        );
        assert_eq!(parse_warnings, expected_warnings, "{key_text}");
    }
}

#[test]
fn a_forward_target_has_one_spelling() {
    for (host, port, expected_target) in [
        ("localhost", 3000, Some("localhost:3000")),
        ("Desk.lan", 80, Some("desk.lan:80")),
        ("::1", 3000, Some("[::1]:3000")),
        ("localhost", 0, None),
        ("", 80, None),
        ("two words", 80, None),
        ("d\u{e9}sk", 80, None),
        ("[::1]", 80, None),
    ] {
        assert_eq!(
            crate::types::format_forward_target(host, port).as_deref(),
            expected_target,
            "{host} {port}"
        );
    }
    for forward_target in ["localhost:3000", "[::1]:3000", "10.0.0.5:65535"] {
        assert!(
            crate::types::is_forward_target(forward_target),
            "{forward_target}"
        );
    }
    for refused_text in [
        "localhost",
        "::1:3000",
        "[localhost]:3000",
        "Desk:80",
        "localhost:0",
        "localhost:080",
        "localhost:+80",
        "localhost:65536",
        ":80",
        "",
    ] {
        assert!(
            !crate::types::is_forward_target(refused_text),
            "{refused_text}"
        );
    }
}

#[test]
fn a_remote_server_share_sockets_with_a_bad_name_warns() {
    let (app_config_layer, parse_warnings) =
        parse_with_warnings("remote-server \"desk\" {\n    share-sockets \"SSH-AUTH-SOCK\"\n}");
    let remote_server_config = app_config_layer
        .remote_servers
        .and_then(|remote_server_configs| remote_server_configs.into_iter().next())
        .expect("one remote-server block");
    assert_eq!(remote_server_config.share_sockets, Vec::<String>::new());
    assert_eq!(
        parse_warnings,
        vec![
            "line 3, column 5: ignored `remote-server.share-sockets`: `SSH-AUTH-SOCK` is not \
             an environment variable name"
                .to_string()
        ]
    );
}

#[test]
fn only_the_first_remote_listen_line_gives_the_remote_listen_error() {
    let quoted_words = "ignored `remote-listen`: example";
    for (config_source_text, expected_error) in [
        ("".to_string(), None),
        ("remote-listen \"127.0.0.1:7654\"".to_string(), None),
        // Warnings of other lines that quote the words of a `remote-listen` warning.
        (format!("open-url-schemes \"{quoted_words}\""), None),
        (format!("\"{quoted_words}\""), None),
        (
            "remote-listen 7654".to_string(),
            Some("expected a string".to_string()),
        ),
        (
            "remote-listen \"127.0.0.1:7654\"\nremote-listen \"desk\"".to_string(),
            None,
        ),
        (
            "remote-listen \"desk\"\nremote-listen \"127.0.0.1:7654\"".to_string(),
            Some("`desk` is not an IP address and port, such as `192.0.2.20:7654`".to_string()),
        ),
    ] {
        assert_eq!(
            parse_file(&config_source_text).remote_listen_error,
            expected_error,
            "from {config_source_text:?}"
        );
    }
}
