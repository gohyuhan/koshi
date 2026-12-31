//! Tests for `config`: file-name validation, the per-file readers, the beta
//! gate, the logging parameters, the new-pane direction, the other-users
//! policy, native image output, and the upload cleanup days.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use koshi_beta::beta_feature;
use koshi_config::layer::PartialLoggingConfig;
use koshi_config::types::{BoundAction, ModeBindings, ModeName, RgbColor};
use koshi_core::action::ActionReference;
use koshi_core::geometry::Direction;
use koshi_core::ids::SessionId;
use koshi_core::key::{BindingModifierFlags, Key, KeyChord, KeySequence};
use koshi_core::log::{LogFormat, LogLevel};

use super::*;

/// A beta-gated entry point: returns `1` when the gate is open and `0` when it
/// is closed.
#[beta_feature(otherwise = 0)]
fn mock_beta_entry_point() -> u32 {
    1
}

#[test]
fn a_plain_name_is_accepted() {
    assert!(is_plain_file_name("dev"));
    assert!(is_plain_file_name("work.2"));
    assert!(is_plain_file_name("my-profile"));
    assert!(is_plain_file_name("midnight"));
}

#[test]
fn a_path_traversing_or_absolute_name_is_rejected() {
    // Each of these joins to a `.kdl` outside `profile/` or `themes/`.
    assert!(!is_plain_file_name("../secret"));
    assert!(!is_plain_file_name("a/b"));
    assert!(!is_plain_file_name("/etc/passwd"));
    assert!(!is_plain_file_name(".."));
    assert!(!is_plain_file_name("."));
    assert!(!is_plain_file_name(""));
}

#[test]
fn a_nested_or_trailing_separator_name_is_rejected() {
    // `foo/` joins to the nested file `profile/foo/.kdl`, and `foo/..` ends in
    // a `..` component.
    assert!(!is_plain_file_name("foo/"));
    assert!(!is_plain_file_name("foo/.."));
}

#[test]
fn a_leading_or_embedded_dot_name_stays_plain() {
    // Only the exact `.` and `..` components are rejected. A leading dot or a
    // double dot inside a longer name is an ordinary flat file name.
    assert!(is_plain_file_name(".hidden"));
    assert!(is_plain_file_name("a..b"));
    assert!(is_plain_file_name("..config"));
    assert!(is_plain_file_name("config."));
}

#[test]
fn a_space_or_non_ascii_name_stays_plain() {
    // A space and a non-ASCII character are path separators on no platform:
    // each name joins to a `.kdl` directly under `profile/` or `themes/`.
    assert!(is_plain_file_name(" "));
    assert!(is_plain_file_name("my profile"));
    assert!(is_plain_file_name("日本語"));
    assert!(is_plain_file_name("thème"));
}

#[test]
fn a_backslash_in_a_name_follows_the_platform_separator() {
    // A backslash is a path separator on Windows, where `a\b` is rejected. On
    // Unix it is an ordinary character, and `a\b` stays plain.
    #[cfg(windows)]
    assert!(!is_plain_file_name("a\\b"));
    #[cfg(not(windows))]
    assert!(is_plain_file_name("a\\b"));
}

// --- read_config_file: absent, present, and unreadable files ---

/// `read_config_file`'s answer with the read error as its text.
fn read_config_file_as_text(config_path: &Path) -> Result<Option<String>, String> {
    read_config_file(config_path).map_err(|read_error| read_error.to_string())
}

#[test]
fn reading_an_absent_file_is_none() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    assert_eq!(
        read_config_file_as_text(&test_directory.path().join("missing.kdl")),
        Ok(None)
    );
}

#[test]
fn reading_a_present_file_returns_its_exact_text() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    let config_file_path = test_directory.path().join("present.kdl");
    fs::write(&config_file_path, "version 1\n").expect("write");
    assert_eq!(
        read_config_file_as_text(&config_file_path),
        Ok(Some("version 1\n".to_string()))
    );
}

#[test]
fn reading_a_directory_as_a_file_is_refused() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    assert_eq!(
        read_config_file_as_text(test_directory.path()),
        Err("expected a regular file".to_string())
    );
}

/// `present.kdl/keybinding.kdl` has a regular file as its parent. On Unix the
/// read fails with "not a directory", which is not an absent file.
#[cfg(unix)]
#[test]
fn reading_a_path_below_a_regular_file_is_its_read_error() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    let parent_file_path = test_directory.path().join("present.kdl");
    fs::write(&parent_file_path, "version 1\n").expect("write");
    let config_file_path = parent_file_path.join("keybinding.kdl");
    let read_error =
        fs::read_to_string(&config_file_path).expect_err("a regular file holds no entries");
    assert_eq!(
        read_config_file_as_text(&config_file_path),
        Err(read_error.to_string())
    );
}

#[test]
fn reading_an_empty_file_returns_an_empty_string() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    let config_file_path = test_directory.path().join("empty.kdl");
    fs::write(&config_file_path, "").expect("write");
    assert_eq!(
        read_config_file_as_text(&config_file_path),
        Ok(Some(String::new()))
    );
}

#[test]
fn reading_a_file_that_is_not_utf8_is_its_read_error() {
    // `0x80` starts no UTF-8 sequence: the read fails on every platform.
    let test_directory = tempfile::tempdir().expect("temp dir");
    let config_file_path = test_directory.path().join("invalid.kdl");
    fs::write(&config_file_path, [0x76, 0x65, 0x80, 0x72]).expect("write");
    let read_error = fs::read_to_string(&config_file_path).expect_err("the bytes are not UTF-8");
    assert_eq!(
        read_config_file_as_text(&config_file_path),
        Err(read_error.to_string())
    );
}

// --- load_app_config_at: clean, absent, unreadable, hard-error, and unknown-field files ---

#[test]
fn loading_a_clean_app_file_returns_a_layer_without_warnings() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    let config_file_path = test_directory.path().join("koshi.kdl");
    fs::write(&config_file_path, "version 1\n").expect("write");
    assert_eq!(
        load_app_config_at(&config_file_path).0,
        LoadedAppConfig {
            app_config_outcome: AppConfigOutcome::Parsed {
                app_config_file: Box::new(AppConfigFile {
                    schema_version: 1,
                    layer: PartialKoshiConfig::default(),
                    theme_name: None,
                    parse_warnings: Vec::new(),
                    remote_listen_error: None,
                }),
            },
            config_warnings: Vec::new(),
        }
    );
}

#[test]
fn loading_an_absent_app_file_is_absent_without_a_warning() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    assert_eq!(
        load_app_config_at(&test_directory.path().join("koshi.kdl")).0,
        LoadedAppConfig {
            app_config_outcome: AppConfigOutcome::Absent,
            config_warnings: Vec::new(),
        }
    );
}

#[test]
fn loading_an_app_file_that_cannot_be_read_keeps_the_read_error_with_a_warning() {
    // `koshi.kdl` is a directory.
    let test_directory = tempfile::tempdir().expect("temp dir");
    let config_file_path = test_directory.path().join("koshi.kdl");
    fs::create_dir(&config_file_path).expect("create dir");
    assert_eq!(
        load_app_config_at(&config_file_path).0,
        LoadedAppConfig {
            app_config_outcome: AppConfigOutcome::Unreadable {
                read_error_text: "expected a regular file".to_string(),
            },
            config_warnings: vec![format!(
                "could not read config file {}: expected a regular file",
                config_file_path.display()
            )],
        }
    );
}

#[test]
fn an_app_file_with_an_unsupported_version_is_refused_with_a_warning() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    let config_file_path = test_directory.path().join("koshi.kdl");
    fs::write(&config_file_path, "version 999\n").expect("write");
    assert_eq!(
        load_app_config_at(&config_file_path).0,
        LoadedAppConfig {
            app_config_outcome: AppConfigOutcome::Refused {
                config_error: ConfigError::Validation {
                    problem_messages: vec![
                        "line 1, column 1: config schema version 999 is newer than this koshi \
                         supports (3)"
                            .to_string()
                    ],
                },
            },
            config_warnings: vec![format!(
                "koshi.kdl not applied ({}): line 1, column 1: config schema version 999 is newer \
                 than this koshi supports (3)",
                config_file_path.display()
            )],
        }
    );
}

#[test]
fn an_app_file_from_a_newer_koshi_is_refused_naming_only_its_version() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    let config_file_path = test_directory.path().join("koshi.kdl");
    fs::write(&config_file_path, "version 4\nfrobnicate #true\n").expect("write");
    assert_eq!(
        load_app_config_at(&config_file_path).0,
        LoadedAppConfig {
            app_config_outcome: AppConfigOutcome::Refused {
                config_error: ConfigError::Validation {
                    problem_messages: vec![
                        "line 1, column 1: config schema version 4 is newer than this koshi \
                         supports (3)"
                            .to_string()
                    ],
                },
            },
            config_warnings: vec![format!(
                "koshi.kdl not applied ({}): line 1, column 1: config schema version 4 is newer \
                 than this koshi supports (3)",
                config_file_path.display()
            )],
        }
    );
}

#[test]
fn an_empty_app_file_is_refused_with_a_warning() {
    // An empty file names no `version`, which `parse_app_config` refuses.
    let test_directory = tempfile::tempdir().expect("temp dir");
    let config_file_path = test_directory.path().join("koshi.kdl");
    fs::write(&config_file_path, "").expect("write");
    assert_eq!(
        load_app_config_at(&config_file_path).0,
        LoadedAppConfig {
            app_config_outcome: AppConfigOutcome::Refused {
                config_error: ConfigError::Validation {
                    problem_messages: vec![
                        "line 1, column 1: file must declare `version`".to_string()
                    ],
                },
            },
            config_warnings: vec![format!(
                "koshi.kdl not applied ({}): line 1, column 1: file must declare `version`",
                config_file_path.display()
            )],
        }
    );
}

#[test]
fn an_app_file_with_a_bad_update_value_is_refused_naming_every_problem() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    let config_file_path = test_directory.path().join("koshi.kdl");
    let app_config_source_text =
        "version 2\nfrobnicate #true\npane {\n}\nupdate { auto-check \"yes\" }\n";
    fs::write(&config_file_path, app_config_source_text).expect("write");
    assert_eq!(
        load_app_config_at(&config_file_path).0,
        LoadedAppConfig {
            app_config_outcome: AppConfigOutcome::Refused {
                config_error: ConfigError::Validation {
                    problem_messages: vec![
                        "line 2, column 1: ignored unknown key `frobnicate`; did you mean \
                         `update`?"
                            .to_string(),
                        "line 5, column 10: invalid config key `update.auto-check`: expected a \
                         boolean (#true or #false)"
                            .to_string(),
                    ],
                },
            },
            config_warnings: vec![format!(
                "koshi.kdl not applied ({}): line 2, column 1: ignored unknown key `frobnicate`; \
                 did you mean `update`?; line 5, column 10: invalid config key \
                 `update.auto-check`: expected a boolean (#true or #false)",
                config_file_path.display()
            )],
        }
    );
}

#[test]
fn an_app_file_that_is_not_kdl_is_refused_naming_its_path_once() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    let config_file_path = test_directory.path().join("koshi.kdl");
    fs::write(&config_file_path, "version 2\npane {\n").expect("write");
    assert_eq!(
        load_app_config_at(&config_file_path).0,
        LoadedAppConfig {
            app_config_outcome: AppConfigOutcome::Refused {
                config_error: ConfigError::Parse {
                    parse_error_detail: "line 2, column 6: No closing '}' for child block"
                        .to_string(),
                },
            },
            config_warnings: vec![format!(
                "koshi.kdl not applied ({}): line 2, column 6: No closing '}}' for child block",
                config_file_path.display()
            )],
        }
    );
}

#[test]
fn an_unknown_app_field_is_kept_as_a_path_prefixed_skip_warning() {
    // A `koshi.kdl` that parses but names an unknown key applies its other
    // fields and records the skip, prefixed with the file it came from.
    let test_directory = tempfile::tempdir().expect("temp dir");
    let config_file_path = test_directory.path().join("koshi.kdl");
    fs::write(
        &config_file_path,
        "version 1\nfrobnicate 1\ntheme \"midnight\"\n",
    )
    .expect("write");
    assert_eq!(
        load_app_config_at(&config_file_path).0,
        LoadedAppConfig {
            app_config_outcome: AppConfigOutcome::Parsed {
                app_config_file: Box::new(AppConfigFile {
                    schema_version: 1,
                    layer: PartialKoshiConfig::default(),
                    theme_name: Some("midnight".to_string()),
                    parse_warnings: vec![
                        "line 2, column 1: ignored unknown key `frobnicate`; did you mean \
                         `update`?"
                            .to_string()
                    ],
                    remote_listen_error: None,
                }),
            },
            config_warnings: vec![format!(
                "{}: line 2, column 1: ignored unknown key `frobnicate`; did you mean `update`?",
                config_file_path.display()
            )],
        }
    );
}

// --- read_theme_file: selecting a `themes/<name>.kdl` by name ---

/// Writes `theme_source` to `themes/<theme_name>.kdl` under `config_directory`,
/// creates the theme directory, and returns the theme file path.
fn write_theme_file(config_directory: &Path, theme_name: &str, theme_source: &str) -> PathBuf {
    let themes_directory = config_directory.join("themes");
    fs::create_dir_all(&themes_directory).expect("create themes dir");
    let theme_file_path = themes_directory.join(format!("{theme_name}.kdl"));
    fs::write(&theme_file_path, theme_source).expect("write");
    theme_file_path
}

#[test]
fn a_selected_theme_is_read_from_the_themes_directory_and_named_after_its_file() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    write_theme_file(
        test_directory.path(),
        "midnight",
        "version 1\ncolors {\n    accent \"#f5c2ff\"\n}\n",
    );
    let mut config_warnings = Vec::new();
    let ConfigFileReading::Parsed(theme_config_layer) = read_theme_file(
        test_directory.path(),
        Some("midnight"),
        &mut config_warnings,
    ) else {
        panic!("the theme loads");
    };
    assert_eq!(theme_config_layer.theme_name, Some("midnight".to_string()));
    assert_eq!(
        theme_config_layer.colors.expect("colors set").accent,
        Some(RgbColor {
            red: 0xf5,
            green: 0xc2,
            blue: 0xff
        })
    );
    assert_eq!(config_warnings, Vec::<String>::new());
}

#[test]
fn selecting_the_default_theme_by_name_keeps_the_built_in_colors_silently() {
    // `default` names the built-in theme: no file is read and no warning is
    // recorded.
    let test_directory = tempfile::tempdir().expect("temp dir");
    let mut config_warnings = Vec::new();
    assert_eq!(
        read_theme_file(
            test_directory.path(),
            Some(DEFAULT_THEME_NAME),
            &mut config_warnings
        ),
        ConfigFileReading::Absent
    );
    assert_eq!(config_warnings, Vec::<String>::new());
}

#[test]
fn a_default_named_theme_file_is_ignored_in_favor_of_the_built_in_theme() {
    // Even with a `themes/default.kdl` on disk, the reserved name means the
    // built-in colors: the file is never read.
    let test_directory = tempfile::tempdir().expect("temp dir");
    write_theme_file(
        test_directory.path(),
        DEFAULT_THEME_NAME,
        "colors {\n    accent \"#ff0000\"\n}\n",
    );
    let mut config_warnings = Vec::new();
    assert_eq!(
        read_theme_file(
            test_directory.path(),
            Some(DEFAULT_THEME_NAME),
            &mut config_warnings
        ),
        ConfigFileReading::Absent
    );
    assert_eq!(config_warnings, Vec::<String>::new());
}

#[test]
fn a_theme_with_no_file_falls_back_to_the_default_with_a_warning() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    let mut config_warnings = Vec::new();
    assert_eq!(
        read_theme_file(test_directory.path(), Some("missing"), &mut config_warnings),
        ConfigFileReading::Absent
    );
    assert_eq!(
        config_warnings,
        vec![format!(
            "Theme `missing` was not found at {}. koshi uses the default theme.",
            test_directory
                .path()
                .join("themes")
                .join("missing.kdl")
                .display()
        )]
    );
}

#[test]
fn a_path_traversing_theme_name_is_rejected_before_any_file_is_read() {
    // `theme "../../secret"` reads no file.
    let test_directory = tempfile::tempdir().expect("temp dir");
    let mut config_warnings = Vec::new();
    assert_eq!(
        read_theme_file(
            test_directory.path(),
            Some("../../secret"),
            &mut config_warnings
        ),
        ConfigFileReading::Absent
    );
    assert_eq!(
        config_warnings,
        vec![
            "Theme name `../../secret` must be a plain name. koshi uses the default theme."
                .to_string()
        ]
    );
}

#[test]
fn an_empty_theme_name_is_rejected_before_any_file_is_read() {
    // `""` is not a plain name: no file under `themes/` is read.
    let test_directory = tempfile::tempdir().expect("temp dir");
    let mut config_warnings = Vec::new();
    assert_eq!(
        read_theme_file(test_directory.path(), Some(""), &mut config_warnings),
        ConfigFileReading::Absent
    );
    assert_eq!(
        config_warnings,
        vec!["Theme name `` must be a plain name. koshi uses the default theme.".to_string()]
    );
}

#[test]
fn an_unknown_theme_field_is_kept_as_a_path_prefixed_skip_warning() {
    // A theme file that parses but names an unknown color role applies its other
    // fields and records the skip, prefixed with the file it came from.
    let test_directory = tempfile::tempdir().expect("temp dir");
    let theme_file_path = write_theme_file(
        test_directory.path(),
        "midnight",
        "version 1\ncolors {\n    foreground \"#ffffff\"\n}\n",
    );
    let mut config_warnings = Vec::new();
    let ConfigFileReading::Parsed(theme_config_layer) = read_theme_file(
        test_directory.path(),
        Some("midnight"),
        &mut config_warnings,
    ) else {
        panic!("the theme loads");
    };
    assert_eq!(theme_config_layer.theme_name, Some("midnight".to_string()));
    assert_eq!(
        config_warnings,
        vec![format!(
            "{}: line 3, column 5: ignored unknown key `colors.foreground`; did you mean \
             `colors.ramp-end`?",
            theme_file_path.display()
        )]
    );
}

#[test]
fn a_theme_file_with_an_unsupported_version_falls_back_to_the_default_with_a_warning() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    let theme_file_path = write_theme_file(test_directory.path(), "midnight", "version 999\n");
    let mut config_warnings = Vec::new();
    assert_eq!(
        read_theme_file(
            test_directory.path(),
            Some("midnight"),
            &mut config_warnings
        ),
        ConfigFileReading::Refused
    );
    assert_eq!(
        config_warnings,
        vec![format!(
            "theme `midnight` not applied ({}): line 1, column 1: config schema version 999 is \
             newer than this koshi supports (3)",
            theme_file_path.display()
        )]
    );
}

#[test]
fn a_theme_file_with_two_refusals_names_both_and_falls_back_to_the_default() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    let theme_file_path =
        write_theme_file(test_directory.path(), "midnight", "version 0\nversion 2\n");
    let mut config_warnings = Vec::new();
    assert_eq!(
        read_theme_file(
            test_directory.path(),
            Some("midnight"),
            &mut config_warnings
        ),
        ConfigFileReading::Refused
    );
    assert_eq!(
        config_warnings,
        vec![format!(
            "theme `midnight` not applied ({}): line 1, column 1: config schema version must be \
             at least 1; line 2, column 1: `version` is declared more than once",
            theme_file_path.display()
        )]
    );
}

#[test]
fn a_theme_file_that_is_not_kdl_names_its_path_once_and_falls_back_to_the_default() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    let theme_file_path =
        write_theme_file(test_directory.path(), "midnight", "version 2\ncolors {\n");
    let mut config_warnings = Vec::new();
    assert_eq!(
        read_theme_file(
            test_directory.path(),
            Some("midnight"),
            &mut config_warnings
        ),
        ConfigFileReading::Refused
    );
    assert_eq!(
        config_warnings,
        vec![format!(
            "theme `midnight` not applied ({}): line 2, column 8: No closing '}}' for child \
             block",
            theme_file_path.display()
        )]
    );
}

#[test]
fn an_unreadable_theme_file_reports_the_cause_and_the_fallback_in_one_line() {
    // A directory stands where `midnight.kdl` goes. One warning carries the
    // path and the reason.
    let test_directory = tempfile::tempdir().expect("temp dir");
    let theme_file_path = test_directory.path().join("themes").join("midnight.kdl");
    fs::create_dir_all(&theme_file_path).expect("create dir in place of the file");
    let mut config_warnings = Vec::new();
    assert_eq!(
        read_theme_file(
            test_directory.path(),
            Some("midnight"),
            &mut config_warnings
        ),
        ConfigFileReading::Refused
    );
    assert_eq!(
        config_warnings,
        vec![format!(
            "theme `midnight` could not be read ({}): expected a regular file",
            theme_file_path.display()
        )]
    );
}

#[test]
fn a_theme_missing_from_an_existing_themes_directory_is_reported_as_not_found() {
    // An absent theme file gives the "not found" warning, never the "could not
    // be read" one.
    let test_directory = tempfile::tempdir().expect("temp dir");
    fs::create_dir_all(test_directory.path().join("themes")).expect("create themes dir");
    let mut config_warnings = Vec::new();
    assert_eq!(
        read_theme_file(
            test_directory.path(),
            Some("midnight"),
            &mut config_warnings
        ),
        ConfigFileReading::Absent
    );
    assert_eq!(
        config_warnings,
        vec![format!(
            "Theme `midnight` was not found at {}. koshi uses the default theme.",
            test_directory
                .path()
                .join("themes")
                .join("midnight.kdl")
                .display()
        )]
    );
}

// --- read_keybinding_file: valid and unparseable files ---

#[test]
fn loading_a_valid_keybinding_file_returns_a_layer_without_warnings() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    let config_file_path = test_directory.path().join("keybinding.kdl");
    fs::write(
        &config_file_path,
        "version 1\nmode \"normal\" {\n    bind \"<C-y>\" \"core:new-tab\"\n}\n",
    )
    .expect("write");
    let mut config_warnings = Vec::new();
    let ConfigFileReading::Parsed(keybindings_config_layer) =
        read_keybinding_file(&config_file_path, &mut config_warnings)
    else {
        panic!("the file loads");
    };
    assert_eq!(keybindings_config_layer.chord_timeout_ms, None);
    assert_eq!(keybindings_config_layer.which_key_delay_ms, None);
    assert_eq!(keybindings_config_layer.maximum_chord_depth, None);
    assert_eq!(keybindings_config_layer.leader, None);
    assert_eq!(keybindings_config_layer.unlock_alternative, None);
    assert_eq!(
        keybindings_config_layer.mode_bindings_by_name,
        Some(BTreeMap::from([(
            ModeName::from_text("normal"),
            ModeBindings {
                bound_action_by_key_sequence: BTreeMap::from([(
                    KeySequence::from(KeyChord::from_parts(
                        BindingModifierFlags::CTRL,
                        Key::Char('y')
                    )),
                    BoundAction {
                        action_reference: ActionReference::from_core_action_name("new-tab")
                            .expect("a core action name"),
                    },
                )]),
                removed_key_sequences: BTreeSet::new(),
            },
        )]))
    );
    assert_eq!(config_warnings, Vec::<String>::new());
}

#[test]
fn reading_an_absent_keybinding_file_gives_absent_without_a_warning() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    let mut config_warnings = Vec::new();
    assert_eq!(
        read_keybinding_file(
            &test_directory.path().join("keybinding.kdl"),
            &mut config_warnings
        ),
        ConfigFileReading::Absent
    );
    assert_eq!(config_warnings, Vec::<String>::new());
}

#[test]
fn an_unparseable_keybinding_file_drops_the_whole_file_with_a_warning() {
    // `keybinding.kdl` is all-or-nothing: any parse error drops the file. The
    // warning names every schema problem with its line and column, joined by
    // `; `.
    let keybinding_source = "mode \"normal\" {\n    bind \"<C-\" \"core:new-tab\"\n}\n";
    let test_directory = tempfile::tempdir().expect("temp dir");
    let config_file_path = test_directory.path().join("keybinding.kdl");
    fs::write(&config_file_path, keybinding_source).expect("write");
    let mut config_warnings = Vec::new();
    assert_eq!(
        read_keybinding_file(&config_file_path, &mut config_warnings),
        ConfigFileReading::Refused
    );
    assert_eq!(
        config_warnings,
        vec![format!(
            "keybinding.kdl not applied ({}): line 1, column 1: keybinding file must \
             declare `version`; line 2, column 10: invalid key `<C-`: missing closing `>`",
            config_file_path.display()
        )]
    );
}

#[test]
fn a_keybinding_file_that_is_not_kdl_warns_with_its_line_and_column() {
    let test_directory = tempfile::tempdir().expect("temp dir");
    let config_file_path = test_directory.path().join("keybinding.kdl");
    fs::write(&config_file_path, "version 2\nmode \"normal\" {\n").expect("write");
    let mut config_warnings = Vec::new();
    assert_eq!(
        read_keybinding_file(&config_file_path, &mut config_warnings),
        ConfigFileReading::Refused
    );
    assert_eq!(
        config_warnings,
        vec![format!(
            "keybinding.kdl not applied ({}): line 2, column 15: No closing '}}' for child \
             block",
            config_file_path.display()
        )]
    );
}

#[test]
fn an_unreadable_keybinding_file_gives_no_layer_with_a_warning() {
    // A directory stands where `keybinding.kdl` goes.
    let test_directory = tempfile::tempdir().expect("temp dir");
    let config_file_path = test_directory.path().join("keybinding.kdl");
    fs::create_dir(&config_file_path).expect("create directory");
    let mut config_warnings = Vec::new();
    assert_eq!(
        read_keybinding_file(&config_file_path, &mut config_warnings),
        ConfigFileReading::Refused
    );
    assert_eq!(
        config_warnings,
        vec![format!(
            "could not read config file {}: expected a regular file",
            config_file_path.display()
        )]
    );
}

#[test]
fn load_keybinding_file_names_why_a_file_gives_no_layer() {
    let test_directory = tempfile::tempdir().expect("temp dir");

    let absent_file_path = test_directory.path().join("absent.kdl");
    match load_keybinding_file(&absent_file_path) {
        Ok(None) => {}
        other_outcome => panic!("expected an absent file, got {other_outcome:?}"),
    }

    let directory_file_path = test_directory.path().join("directory.kdl");
    fs::create_dir(&directory_file_path).expect("create directory");
    match load_keybinding_file(&directory_file_path) {
        Err(KeybindingFileError::Unreadable(read_error)) => {
            assert_eq!(read_error.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(read_error.to_string(), "expected a regular file");
        }
        other_outcome => panic!("expected an unreadable file, got {other_outcome:?}"),
    }

    let unparseable_file_path = test_directory.path().join("unparseable.kdl");
    fs::write(
        &unparseable_file_path,
        "version 2\nunlock_alternative \"<A-u>\"\n",
    )
    .expect("write");
    match load_keybinding_file(&unparseable_file_path) {
        Err(KeybindingFileError::Unparseable(KeybindingParseError::Invalid {
            keybinding_path,
            diagnostics,
        })) => {
            assert_eq!(keybinding_path, unparseable_file_path.display().to_string());
            let diagnostic_messages: Vec<&str> = diagnostics
                .iter()
                .map(|diagnostic| diagnostic.get_diagnostic_message())
                .collect();
            assert_eq!(
                diagnostic_messages,
                vec!["unknown key `unlock_alternative`; did you mean `unlock-alternative`?"]
            );
        }
        other_outcome => panic!("expected an unparseable file, got {other_outcome:?}"),
    }

    let parsed_file_path = test_directory.path().join("parsed.kdl");
    fs::write(&parsed_file_path, "version 2\nchord-timeout-ms 750\n").expect("write");
    match load_keybinding_file(&parsed_file_path) {
        Ok(Some(keybindings_config_layer)) => assert_eq!(
            keybindings_config_layer,
            PartialKeybindingsConfig {
                chord_timeout_ms: Some(750),
                ..PartialKeybindingsConfig::default()
            }
        ),
        other_outcome => panic!("expected a parsed file, got {other_outcome:?}"),
    }
}

// --- append_config_field_warnings: file-prefixed skip lines ---

#[test]
fn append_config_field_warnings_prefixes_each_skip_with_the_file_path() {
    let config_file_path = Path::new("some/koshi.kdl");
    let mut config_warnings = vec!["earlier".to_string()];
    append_config_field_warnings(
        config_file_path,
        &["first skip".to_string(), "second skip".to_string()],
        &mut config_warnings,
    );
    assert_eq!(
        config_warnings,
        vec![
            "earlier".to_string(),
            format!("{}: first skip", config_file_path.display()),
            format!("{}: second skip", config_file_path.display()),
        ]
    );
}

#[test]
fn append_config_field_warnings_adds_nothing_for_an_empty_skip_list() {
    let config_file_path = Path::new("themes/midnight.kdl");
    let mut config_warnings = Vec::new();
    append_config_field_warnings(config_file_path, &[], &mut config_warnings);
    assert_eq!(config_warnings, Vec::<String>::new());
}

/// `apply_beta_gate` opens the process-wide gate for `allow-beta-features
/// #true` and closes it for `#false` and for no `koshi.kdl` at all.
#[test]
fn apply_beta_gate_opens_the_gate_only_when_the_file_asks_for_it() {
    let enabled_config = PartialKoshiConfig {
        should_allow_beta_features: Some(true),
        ..Default::default()
    };
    let disabled_config = PartialKoshiConfig {
        should_allow_beta_features: Some(false),
        ..Default::default()
    };

    apply_beta_gate(Some(enabled_config.clone()));
    assert!(koshi_beta::should_allow_beta_features());

    apply_beta_gate(Some(disabled_config));
    assert!(!koshi_beta::should_allow_beta_features());

    // No `koshi.kdl` at all closes an open gate.
    apply_beta_gate(Some(enabled_config));
    assert!(koshi_beta::should_allow_beta_features());
    apply_beta_gate(None);
    assert!(!koshi_beta::should_allow_beta_features());

    // Text on disk → `load_app_config_at` → `apply_beta_gate` → a
    // `#[beta_feature]` function.
    let test_directory = tempfile::tempdir().expect("temp dir");
    let config_file_path = test_directory.path().join("koshi.kdl");

    fs::write(&config_file_path, "version 2\nallow-beta-features #true\n").expect("write");
    let loaded_app_config = load_app_config_at(&config_file_path).0;
    assert_eq!(loaded_app_config.config_warnings, Vec::<String>::new());
    apply_beta_gate(loaded_app_config.into_app_config_layer());
    assert_eq!(mock_beta_entry_point(), 1);

    fs::write(&config_file_path, "version 2\nallow-beta-features #false\n").expect("write");
    let loaded_app_config = load_app_config_at(&config_file_path).0;
    assert_eq!(loaded_app_config.config_warnings, Vec::<String>::new());
    apply_beta_gate(loaded_app_config.into_app_config_layer());
    assert_eq!(mock_beta_entry_point(), 0);
}

#[test]
fn build_logging_parameters_with_no_config_file_are_the_defaults() {
    let logging_parameters = build_logging_parameters(None, LogFileOwner::Router);

    assert!(!logging_parameters.is_enabled);
    assert_eq!(logging_parameters.log_level, LogLevel::Warning);
    assert_eq!(logging_parameters.log_format, LogFormat::Pretty);
    assert_eq!(logging_parameters.log_file_owner, LogFileOwner::Router);
    assert_eq!(logging_parameters.max_log_file_size_bytes, 4_194_304);
}

#[test]
fn build_logging_parameters_take_the_level_format_and_size_the_config_names() {
    let session_id = SessionId::new();
    let app_config = PartialKoshiConfig {
        logging: Some(PartialLoggingConfig {
            is_enabled: Some(true),
            log_level: Some(LogLevel::Info),
            log_format: Some(LogFormat::Json),
            max_log_file_size_in_mb: Some(16),
        }),
        ..Default::default()
    };

    let logging_parameters =
        build_logging_parameters(Some(&app_config), LogFileOwner::Session { session_id });

    assert!(logging_parameters.is_enabled);
    assert_eq!(logging_parameters.log_level, LogLevel::Info);
    assert_eq!(logging_parameters.log_format, LogFormat::Json);
    assert_eq!(
        logging_parameters.log_file_owner,
        LogFileOwner::Session { session_id }
    );
    assert_eq!(logging_parameters.max_log_file_size_bytes, 16_777_216);
}

#[test]
fn build_logging_parameters_keep_the_defaults_for_every_field_the_config_leaves_out() {
    let session_id = SessionId::new();
    let app_config = PartialKoshiConfig {
        logging: Some(PartialLoggingConfig {
            is_enabled: Some(true),
            log_level: None,
            log_format: None,
            max_log_file_size_in_mb: None,
        }),
        ..Default::default()
    };

    let logging_parameters =
        build_logging_parameters(Some(&app_config), LogFileOwner::Session { session_id });

    assert!(logging_parameters.is_enabled);
    assert_eq!(logging_parameters.log_level, LogLevel::Warning);
    assert_eq!(logging_parameters.log_format, LogFormat::Pretty);
    assert_eq!(
        logging_parameters.log_file_owner,
        LogFileOwner::Session { session_id }
    );
    assert_eq!(logging_parameters.max_log_file_size_bytes, 4_194_304);
}

// --- The direction a pane-opening verb uses with no `--direction` ---

#[test]
fn a_pane_with_no_direction_named_anywhere_opens_rightward() {
    assert_eq!(
        resolve_client_config(None).layout.new_pane_direction,
        Direction::Right
    );
}

#[test]
fn a_pane_with_no_direction_named_takes_the_one_the_config_names() {
    let app_config = PartialKoshiConfig {
        layout: Some(koshi_config::layer::PartialLayoutDefaults {
            new_pane_direction: Some(Direction::Left),
        }),
        ..Default::default()
    };

    assert_eq!(
        resolve_client_config(Some(app_config))
            .layout
            .new_pane_direction,
        Direction::Left
    );
}

#[test]
fn a_layout_section_naming_no_direction_still_opens_rightward() {
    let app_config = PartialKoshiConfig {
        layout: Some(koshi_config::layer::PartialLayoutDefaults {
            new_pane_direction: None,
        }),
        ..Default::default()
    };

    assert_eq!(
        resolve_client_config(Some(app_config))
            .layout
            .new_pane_direction,
        Direction::Right
    );
}

// --- Who may reach a session's control socket ---

#[cfg(unix)]
/// A `koshi.kdl` layer with `should_allow_other_users` and no shared directory.
fn build_other_user_access_config_layer(should_allow_other_users: bool) -> PartialKoshiConfig {
    PartialKoshiConfig {
        should_allow_other_users: Some(should_allow_other_users),
        ..Default::default()
    }
}

#[cfg(unix)]
/// A `koshi.kdl` layer with `should_allow_other_users` and
/// `shared_sessions_directory`.
fn build_other_user_access_config_layer_with_shared_sessions_directory(
    should_allow_other_users: bool,
    shared_sessions_directory: &str,
) -> PartialKoshiConfig {
    PartialKoshiConfig {
        should_allow_other_users: Some(should_allow_other_users),
        shared_sessions_directory: Some(Some(PathBuf::from(shared_sessions_directory))),
        ..Default::default()
    }
}

#[cfg(unix)]
/// The directory `other_users_policy` shares through, or `None` when the
/// session serves only the user who started it.
fn get_shared_sessions_directory(other_users_policy: Option<OtherUsers>) -> Option<PathBuf> {
    other_users_policy.map(|other_users_access_policy| other_users_access_policy.shared_directory)
}

#[cfg(unix)]
#[test]
fn a_fresh_install_serves_only_the_user_who_started_the_session() {
    assert_eq!(
        get_shared_sessions_directory(resolve_other_users_policy(None, false, None)),
        None
    );
}

#[cfg(unix)]
#[test]
fn a_config_turning_the_switch_off_serves_only_that_user() {
    assert_eq!(
        get_shared_sessions_directory(resolve_other_users_policy(
            Some(&build_other_user_access_config_layer(false)),
            false,
            None,
        )),
        None
    );
}

#[cfg(unix)]
#[test]
fn a_config_turning_the_switch_on_shares_through_the_machine_wide_directory() {
    assert_eq!(
        get_shared_sessions_directory(resolve_other_users_policy(
            Some(&build_other_user_access_config_layer(true)),
            false,
            None,
        )),
        Some(PathBuf::from("/tmp/koshi"))
    );
}

#[cfg(unix)]
#[test]
fn a_config_naming_a_shared_directory_shares_through_that_one() {
    assert_eq!(
        get_shared_sessions_directory(resolve_other_users_policy(
            Some(
                &build_other_user_access_config_layer_with_shared_sessions_directory(
                    true,
                    "/var/run/koshi"
                )
            ),
            false,
            None
        )),
        Some(PathBuf::from("/var/run/koshi"))
    );
}

#[cfg(unix)]
#[test]
fn naming_a_shared_directory_alone_serves_only_this_user() {
    // `shared-sessions-dir` without `allow-other-users #true` shares nothing.
    assert_eq!(
        get_shared_sessions_directory(resolve_other_users_policy(
            Some(
                &build_other_user_access_config_layer_with_shared_sessions_directory(
                    false,
                    "/var/run/koshi"
                )
            ),
            false,
            None
        )),
        None
    );
}

#[cfg(unix)]
#[test]
fn the_flag_shares_a_session_whose_config_says_no() {
    let other_users_policy = resolve_other_users_policy(
        Some(
            &build_other_user_access_config_layer_with_shared_sessions_directory(
                false,
                "/var/run/koshi",
            ),
        ),
        true,
        None,
    )
    .expect("the flag turns the switch on");

    assert_eq!(
        other_users_policy.shared_directory,
        PathBuf::from("/var/run/koshi")
    );
    // Under the flag, `is_enabled` returns `true` on every call, whatever the
    // app file says.
    assert!((other_users_policy.is_enabled)());
    assert!((other_users_policy.is_enabled)());
}

#[cfg(unix)]
#[test]
fn the_flag_shares_a_session_that_has_no_config_file_at_all() {
    assert_eq!(
        get_shared_sessions_directory(resolve_other_users_policy(None, true, None)),
        Some(PathBuf::from("/tmp/koshi"))
    );
}

// --- The settings a viewer resolves before it dials ---

#[test]
fn resolve_client_config_with_no_app_file_gives_the_defaults() {
    assert_eq!(resolve_client_config(None), ClientConfig::default());
}

#[test]
fn resolve_client_config_takes_the_values_the_app_file_names() {
    let app_config_layer = PartialKoshiConfig {
        supports_image_protocols: Some(false),
        remote_link_timeout_ms: Some(45_000),
        ..Default::default()
    };
    assert_eq!(
        resolve_client_config(Some(app_config_layer)),
        ClientConfig {
            supports_image_protocols: false,
            remote_link_timeout_ms: 45_000,
            ..ClientConfig::default()
        }
    );

    assert_eq!(
        resolve_client_config(Some(PartialKoshiConfig::default())),
        ClientConfig::default()
    );
}

// --- Reading the config directory a caller names ---

/// A fresh config directory holding a `koshi.kdl` with `app_config_text`.
fn build_config_directory_with_app_config(app_config_text: &str) -> tempfile::TempDir {
    let config_directory = tempfile::tempdir().expect("temp dir");
    fs::write(config_directory.path().join("koshi.kdl"), app_config_text).expect("write koshi.kdl");
    config_directory
}

#[test]
fn no_config_directory_reads_no_file_and_keeps_every_default() {
    let viewer_config_reading = read_viewer_config_files(None, load_app_config_file(None), None);

    assert_eq!(
        viewer_config_reading,
        ViewerConfigReading {
            config_warnings: vec![
                "No config directory found. koshi uses the built-in defaults.".to_string()
            ],
            ..ViewerConfigReading::default()
        }
    );
    assert_eq!(find_shared_sessions_base_directory(None), None);
}

// --- Reading a profile ---

/// The level, target and fields of every line `captured_logs` holds.
fn list_captured_log_records(
    captured_logs: &koshi_observability::logging::CapturedLogs,
) -> Vec<serde_json::Value> {
    captured_logs
        .lines()
        .iter()
        .map(|log_line| {
            let log_record: serde_json::Value =
                serde_json::from_str(log_line).expect("a captured log line is JSON");
            serde_json::json!({
                "level": log_record["level"],
                "target": log_record["target"],
                "fields": log_record["fields"],
            })
        })
        .collect()
}

/// A fresh config directory holding `profile/work.kdl` with
/// `profile_source_bytes`. Returns the directory and the profile path.
fn build_config_directory_with_work_profile(
    profile_source_bytes: &[u8],
) -> (tempfile::TempDir, PathBuf) {
    let config_directory = tempfile::tempdir().expect("temp dir");
    let profile_path = config_directory.path().join("profile").join("work.kdl");
    fs::create_dir_all(profile_path.parent().expect("profile parent")).expect("create profile/");
    fs::write(&profile_path, profile_source_bytes).expect("write profile");
    (config_directory, profile_path)
}

#[test]
fn a_profile_name_that_is_no_plain_name_gives_no_template_and_logs_why() {
    let config_directory = tempfile::tempdir().expect("temp dir");
    let (_subscriber_guard, captured_logs) = koshi_observability::logging::with_test_writer();

    let profile_template =
        resolve_profile_template(load_profile_file(config_directory.path(), "../secret", &[]));

    assert_eq!(profile_template, None);
    assert_eq!(
        list_captured_log_records(&captured_logs),
        vec![serde_json::json!({
            "level": "WARN",
            "target": "koshi_link::config",
            "fields": {
                "message": "profile name `../secret` must be a plain name. koshi starts a single shell.",
            },
        })]
    );
}

#[test]
fn an_absent_profile_gives_no_template_and_logs_its_path() {
    let config_directory = tempfile::tempdir().expect("temp dir");
    let profile_path = config_directory.path().join("profile").join("work.kdl");
    let (_subscriber_guard, captured_logs) = koshi_observability::logging::with_test_writer();

    let profile_template =
        resolve_profile_template(load_profile_file(config_directory.path(), "work", &[]));

    assert_eq!(profile_template, None);
    assert_eq!(
        list_captured_log_records(&captured_logs),
        vec![serde_json::json!({
            "level": "WARN",
            "target": "koshi_link::config",
            "fields": {
                "message": "profile `work` not found; starting a single shell",
                "path": profile_path.display().to_string(),
            },
        })]
    );
}

#[test]
fn an_unreadable_profile_gives_no_template_and_logs_its_read_error() {
    let (config_directory, profile_path) = build_config_directory_with_work_profile(&[0xff, 0xfe]);
    let read_error = fs::read_to_string(&profile_path).expect_err("bytes that are not UTF-8");
    let (_subscriber_guard, captured_logs) = koshi_observability::logging::with_test_writer();

    let profile_template =
        resolve_profile_template(load_profile_file(config_directory.path(), "work", &[]));

    assert_eq!(profile_template, None);
    assert_eq!(
        list_captured_log_records(&captured_logs),
        vec![serde_json::json!({
            "level": "WARN",
            "target": "koshi_link::config",
            "fields": {
                "message": "profile `work` could not be read; starting a single shell",
                "path": profile_path.display().to_string(),
                "read_error": read_error.to_string(),
            },
        })]
    );
}

#[test]
fn a_profile_that_does_not_parse_gives_no_template_and_logs_every_problem() {
    let (config_directory, profile_path) =
        build_config_directory_with_work_profile(b"version 2\npane {");
    let (_subscriber_guard, captured_logs) = koshi_observability::logging::with_test_writer();

    let profile_template =
        resolve_profile_template(load_profile_file(config_directory.path(), "work", &[]));

    assert_eq!(profile_template, None);
    assert_eq!(
        list_captured_log_records(&captured_logs),
        vec![serde_json::json!({
            "level": "WARN",
            "target": "koshi_link::config",
            "fields": {
                "message": "profile `work` not applied; starting a single shell",
                "path": profile_path.display().to_string(),
                "profile_problems": "line 2, column 6: No closing '}' for child block",
            },
        })]
    );
}

#[test]
fn a_profile_this_process_already_parsed_is_read_from_that_parse_and_not_from_disk() {
    let (config_directory, profile_path) = build_config_directory_with_work_profile(b"pane {");
    let parsed_profile_text = "version 2\ntab {\n    pane\n}\n";
    let parsed_config_files = [
        ParsedConfigFile::parse(
            &config_directory.path().join("koshi.kdl"),
            "version 2\n".to_string(),
        ),
        ParsedConfigFile::parse(&profile_path, parsed_profile_text.to_string()),
    ];

    let loaded_profile = load_profile_file(config_directory.path(), "work", &parsed_config_files);

    assert_eq!(loaded_profile.profile_name, "work");
    let ProfileOutcome::Parsed { profile_template } = loaded_profile.profile_outcome else {
        panic!("the parse held gives the template: {loaded_profile:?}");
    };
    assert_eq!(
        profile_template,
        parse_profile(&profile_path, parsed_profile_text).expect("the profile parses")
    );
}

#[test]
fn a_profile_parse_held_for_another_path_leaves_the_profile_read_from_disk() {
    let profile_source_text = "version 2\ntab {\n    pane\n}\n";
    let (config_directory, profile_path) =
        build_config_directory_with_work_profile(profile_source_text.as_bytes());
    let parsed_config_files = [ParsedConfigFile::parse(
        &config_directory.path().join("profile").join("home.kdl"),
        "pane {".to_string(),
    )];

    let loaded_profile = load_profile_file(config_directory.path(), "work", &parsed_config_files);

    let ProfileOutcome::Parsed { profile_template } = loaded_profile.profile_outcome else {
        panic!("the file on disk gives the template: {loaded_profile:?}");
    };
    assert_eq!(
        profile_template,
        parse_profile(&profile_path, profile_source_text).expect("the profile parses")
    );
}

#[test]
fn a_profile_name_that_is_no_plain_name_ignores_a_parse_held_at_its_joined_path() {
    let config_directory = tempfile::tempdir().expect("temp dir");
    let joined_profile_path = config_directory.path().join("profile").join("..kdl");
    let parsed_config_files = [ParsedConfigFile::parse(
        &joined_profile_path,
        "version 2\ntab {\n    pane\n}\n".to_string(),
    )];

    let loaded_profile = load_profile_file(config_directory.path(), ".", &parsed_config_files);

    assert_eq!(loaded_profile.profile_name, ".");
    let ProfileOutcome::NotPlainName = loaded_profile.profile_outcome else {
        panic!("`.` is no plain name: {loaded_profile:?}");
    };
}

#[test]
fn a_profile_that_parses_gives_its_template_and_logs_nothing() {
    let profile_source_text = "version 2\ntab {\n    pane\n}\n";
    let (config_directory, profile_path) =
        build_config_directory_with_work_profile(profile_source_text.as_bytes());
    let (_subscriber_guard, captured_logs) = koshi_observability::logging::with_test_writer();

    let profile_template =
        resolve_profile_template(load_profile_file(config_directory.path(), "work", &[]));

    assert_eq!(
        profile_template,
        Some(parse_profile(&profile_path, profile_source_text).expect("the profile parses"))
    );
    assert_eq!(
        list_captured_log_records(&captured_logs),
        Vec::<serde_json::Value>::new()
    );
}

#[cfg(unix)]
#[test]
fn a_config_directory_turning_the_switch_on_names_its_shared_directory() {
    let config_directory = build_config_directory_with_app_config(
        "version 2\nallow-other-users #true\nshared-sessions-dir \"/var/run/koshi\"\n",
    );

    assert_eq!(
        find_shared_sessions_base_directory(Some(config_directory.path())),
        Some(PathBuf::from("/var/run/koshi"))
    );
}

#[cfg(windows)]
#[test]
fn a_config_directory_turning_the_switch_on_names_no_shared_directory_on_windows() {
    let config_directory = build_config_directory_with_app_config(
        "version 2\nallow-other-users #true\nshared-sessions-dir \"C:\\\\koshi-shared\"\n",
    );

    assert_eq!(
        find_shared_sessions_base_directory(Some(config_directory.path())),
        None
    );
}

#[test]
fn a_config_turning_the_switch_on_loads_with_no_warning() {
    let config_directory = build_config_directory_with_app_config(
        "version 2\nallow-other-users #true\nshared-sessions-dir \"/var/run/koshi\"\n",
    );

    let viewer_config_reading = read_viewer_config_files(
        Some(config_directory.path()),
        load_app_config_file(Some(config_directory.path())),
        None,
    );

    assert_eq!(viewer_config_reading.config_warnings, Vec::<String>::new());
    let ConfigFileReading::Parsed(app_config_layer) = viewer_config_reading.app_config_reading
    else {
        panic!("koshi.kdl applies");
    };
    assert_eq!(
        (
            app_config_layer.should_allow_other_users,
            app_config_layer.shared_sessions_directory
        ),
        (Some(true), Some(Some(PathBuf::from("/var/run/koshi"))))
    );
}

#[test]
fn a_config_directory_leaving_the_switch_off_names_no_shared_directory() {
    let config_directory = build_config_directory_with_app_config(
        "version 2\nshared-sessions-dir \"/var/run/koshi\"\n",
    );

    assert_eq!(
        find_shared_sessions_base_directory(Some(config_directory.path())),
        None
    );
}

#[cfg(unix)]
#[test]
fn a_switch_left_to_the_file_is_read_from_the_config_directory_on_every_call() {
    let config_directory = build_config_directory_with_app_config(
        "version 2\nallow-other-users #true\nshared-sessions-dir \"/var/run/koshi\"\n",
    );
    let other_users_policy = resolve_other_users_policy(
        load_app_config_file(Some(config_directory.path())).find_app_config_layer(),
        false,
        Some(config_directory.path()),
    )
    .expect("the file turns the switch on");
    assert!((other_users_policy.is_enabled)());

    fs::write(
        config_directory.path().join("koshi.kdl"),
        "version 2\nallow-other-users #false\nshared-sessions-dir \"/var/run/koshi\"\n",
    )
    .expect("rewrite koshi.kdl");
    assert!(!(other_users_policy.is_enabled)());

    fs::write(
        config_directory.path().join("koshi.kdl"),
        "version 2\nallow-other-users #true\nshared-sessions-dir \"/var/run/koshi\"\n",
    )
    .expect("rewrite koshi.kdl");
    assert!((other_users_policy.is_enabled)());

    let unparseable_config_text = "version 2\nallow-other-users #true {\n";
    parse_app_config(
        &config_directory.path().join("koshi.kdl"),
        unparseable_config_text,
    )
    .expect_err("an unclosed block does not parse");
    fs::write(
        config_directory.path().join("koshi.kdl"),
        unparseable_config_text,
    )
    .expect("rewrite koshi.kdl");
    assert!(
        !(other_users_policy.is_enabled)(),
        "a file that does not parse turns the switch off"
    );

    fs::remove_file(config_directory.path().join("koshi.kdl")).expect("remove koshi.kdl");
    assert!(
        !(other_users_policy.is_enabled)(),
        "an absent file turns the switch off"
    );
}

#[test]
fn a_server_config_file_gives_the_remote_listen_address_it_names() {
    let config_directory = tempfile::tempdir().expect("a config directory");
    let app_config_path = config_directory.path().join("koshi.kdl");
    fs::write(
        &app_config_path,
        "version 2\nremote-listen \"127.0.0.1:7654\"\n",
    )
    .expect("the koshi.kdl is written");

    assert_eq!(
        load_server_config_file(&app_config_path).remote_listen_address,
        Some(std::net::SocketAddr::from(([127, 0, 0, 1], 7654)))
    );
}

#[test]
fn an_absent_or_unparseable_server_config_file_gives_the_built_in_defaults() {
    let config_directory = tempfile::tempdir().expect("a config directory");
    let app_config_path = config_directory.path().join("koshi.kdl");

    assert_eq!(
        load_server_config_file(&app_config_path),
        ServerConfig::default(),
        "an absent file"
    );

    fs::write(&app_config_path, "version 2\nremote-listen {\n").expect("the koshi.kdl is written");
    assert_eq!(
        load_server_config_file(&app_config_path),
        ServerConfig::default(),
        "a file that does not parse"
    );
}

#[test]
fn a_server_config_resolves_from_the_layer_folded_onto_the_built_in_defaults() {
    let app_config_layer = PartialKoshiConfig {
        remote_listen_address: Some(Some(std::net::SocketAddr::from(([127, 0, 0, 1], 7654)))),
        ..PartialKoshiConfig::default()
    };

    assert_eq!(
        resolve_server_config(Some(&app_config_layer)),
        ServerConfig {
            remote_listen_address: Some(std::net::SocketAddr::from(([127, 0, 0, 1], 7654))),
            ..ServerConfig::default()
        },
        "a layer naming an address"
    );
    assert_eq!(
        resolve_server_config(None),
        ServerConfig::default(),
        "no layer"
    );
}

#[test]
fn parsing_koshi_kdl_text_gives_what_reading_the_file_gives() {
    let app_config_text = "version 2\ntheme \"midnight\"\nfrobnicate 1\n";
    let config_directory = build_config_directory_with_app_config(app_config_text);
    let app_config_path = config_directory.path().join("koshi.kdl");

    let loaded_app_config = load_app_config_file(Some(config_directory.path()));

    assert_eq!(
        loaded_app_config,
        LoadedAppConfig {
            app_config_outcome: AppConfigOutcome::Parsed {
                app_config_file: Box::new(AppConfigFile {
                    schema_version: 2,
                    layer: PartialKoshiConfig::default(),
                    theme_name: Some("midnight".to_string()),
                    parse_warnings: vec![
                        "line 3, column 1: ignored unknown key `frobnicate`; did you mean \
                         `update`?"
                            .to_string()
                    ],
                    remote_listen_error: None,
                }),
            },
            config_warnings: vec![format!(
                "{}: line 3, column 1: ignored unknown key `frobnicate`; did you mean `update`?",
                app_config_path.display()
            )],
        }
    );
    assert_eq!(
        build_loaded_app_config(&ParsedConfigFile::parse(
            &app_config_path,
            app_config_text.to_string()
        )),
        loaded_app_config
    );
}

#[test]
fn loading_koshi_kdl_for_a_migration_keeps_the_parse_of_the_text_it_read() {
    let app_config_text = "version 1\nallow-beta-features #true\n";
    let config_directory = build_config_directory_with_app_config(app_config_text);
    let app_config_path = config_directory.path().join("koshi.kdl");

    assert_eq!(
        load_app_config_file_for_migration(Some(config_directory.path())),
        (
            load_app_config_file(Some(config_directory.path())),
            Some(ParsedConfigFile::parse(
                &app_config_path,
                app_config_text.to_string()
            ))
        )
    );
    assert_eq!(
        build_loaded_app_config(&ParsedConfigFile::parse(
            &app_config_path,
            app_config_text.to_string()
        )),
        load_app_config_file(Some(config_directory.path()))
    );

    let absent_config_directory = tempfile::tempdir().expect("temp dir");
    assert_eq!(
        load_app_config_file_for_migration(Some(absent_config_directory.path())),
        (LoadedAppConfig::default(), None)
    );

    let unreadable_config_directory = tempfile::tempdir().expect("temp dir");
    fs::create_dir(unreadable_config_directory.path().join("koshi.kdl")).expect("create dir");
    assert_eq!(
        load_app_config_file_for_migration(Some(unreadable_config_directory.path())),
        (
            load_app_config_file(Some(unreadable_config_directory.path())),
            None
        )
    );

    assert_eq!(
        load_app_config_file_for_migration(None),
        (load_app_config_file(None), None)
    );
}

#[test]
fn config_files_build_on_the_koshi_kdl_already_read_and_read_its_theme() {
    // `koshi.kdl` on disk names the theme `disk` and leaves `allow-other-users`
    // off. The `koshi.kdl` already read names the theme `passed` and turns it
    // on. Only the one already read applies.
    let config_directory = build_config_directory_with_app_config("version 2\ntheme \"disk\"\n");
    write_theme_file(
        config_directory.path(),
        "disk",
        "version 1\ncolors {\n    accent \"#000000\"\n}\n",
    );
    write_theme_file(
        config_directory.path(),
        "passed",
        "version 1\ncolors {\n    accent \"#f5c2ff\"\n}\n",
    );
    let loaded_app_config = LoadedAppConfig {
        app_config_outcome: AppConfigOutcome::Parsed {
            app_config_file: Box::new(AppConfigFile {
                schema_version: 2,
                layer: PartialKoshiConfig {
                    should_allow_other_users: Some(true),
                    ..PartialKoshiConfig::default()
                },
                theme_name: Some("passed".to_string()),
                parse_warnings: Vec::new(),
                remote_listen_error: None,
            }),
        },
        config_warnings: vec!["koshi.kdl: line 3, column 1: a warning of the read".to_string()],
    };

    let viewer_config_reading =
        read_viewer_config_files(Some(config_directory.path()), loaded_app_config, None);

    assert_eq!(
        viewer_config_reading.app_config_reading,
        ConfigFileReading::Parsed(PartialKoshiConfig {
            should_allow_other_users: Some(true),
            ..PartialKoshiConfig::default()
        })
    );
    assert_eq!(
        viewer_config_reading.selected_theme_name,
        Some("passed".to_string())
    );
    let ConfigFileReading::Parsed(theme_config_layer) = viewer_config_reading.theme_config_reading
    else {
        panic!("the passed theme loads");
    };
    assert_eq!(theme_config_layer.theme_name, Some("passed".to_string()));
    assert_eq!(
        theme_config_layer.colors.expect("colors set").accent,
        Some(RgbColor {
            red: 0xf5,
            green: 0xc2,
            blue: 0xff
        })
    );
    assert_eq!(
        viewer_config_reading.keybindings_config_reading,
        ConfigFileReading::Absent
    );
    assert_eq!(
        viewer_config_reading.config_warnings,
        vec!["koshi.kdl: line 3, column 1: a warning of the read".to_string()]
    );
}

#[cfg(unix)]
#[test]
fn a_layer_turning_the_switch_on_names_its_shared_directory() {
    let app_config_layer = PartialKoshiConfig {
        should_allow_other_users: Some(true),
        shared_sessions_directory: Some(Some(PathBuf::from("/var/run/koshi"))),
        ..PartialKoshiConfig::default()
    };

    assert_eq!(
        resolve_shared_sessions_base_directory_for_layer(Some(&app_config_layer)),
        Some(PathBuf::from("/var/run/koshi"))
    );
    assert_eq!(resolve_shared_sessions_base_directory_for_layer(None), None);
}

#[test]
fn the_upload_cleanup_days_come_from_a_parsed_file_and_an_unread_file_keeps_every_upload() {
    let five_days_directory = build_config_directory_with_app_config(
        "version 2\nfile-transfer {\n    upload-cleanup-days 5\n}\n",
    );
    let kept_directory = build_config_directory_with_app_config(
        "version 2\nfile-transfer {\n    upload-cleanup-days #false\n}\n",
    );
    let unparsed_directory = build_config_directory_with_app_config("file-transfer {\n");
    let unreadable_directory = tempfile::tempdir().expect("temp dir");
    fs::write(
        unreadable_directory.path().join("koshi.kdl"),
        [0xff, 0xfe, 0x00],
    )
    .expect("write koshi.kdl");
    let absent_directory = tempfile::tempdir().expect("temp dir");

    let read_cleanup_days = |config_directory: &std::path::Path| {
        resolve_upload_cleanup_days(&load_app_config_file(Some(config_directory)))
    };

    assert_eq!(read_cleanup_days(five_days_directory.path()), Some(5));
    assert_eq!(read_cleanup_days(kept_directory.path()), None);
    assert_eq!(read_cleanup_days(absent_directory.path()), Some(30));
    assert_eq!(read_cleanup_days(unparsed_directory.path()), None);
    assert_eq!(read_cleanup_days(unreadable_directory.path()), None);
    assert_eq!(
        resolve_upload_cleanup_days(&load_app_config_file(None)),
        Some(30)
    );
}

#[test]
fn a_refused_app_file_keeps_the_running_theme_name_and_reads_that_theme_again() {
    let config_directory = build_config_directory_with_app_config("version 2\npane {\n");
    write_theme_file(
        config_directory.path(),
        "midnight",
        "version 1\ncolors {\n    accent \"#f5c2ff\"\n}\n",
    );

    let viewer_config_reading = read_viewer_config_files(
        Some(config_directory.path()),
        load_app_config_file(Some(config_directory.path())),
        Some("midnight".to_string()),
    );

    assert_eq!(
        viewer_config_reading.app_config_reading,
        ConfigFileReading::Refused
    );
    assert_eq!(
        viewer_config_reading.selected_theme_name,
        Some("midnight".to_string())
    );
    let ConfigFileReading::Parsed(theme_config_layer) = viewer_config_reading.theme_config_reading
    else {
        panic!("the running theme loads");
    };
    assert_eq!(theme_config_layer.theme_name, Some("midnight".to_string()));
    assert_eq!(
        viewer_config_reading.config_warnings,
        vec![format!(
            "koshi.kdl not applied ({}): line 2, column 6: No closing '}}' for child block",
            config_directory.path().join("koshi.kdl").display()
        )]
    );
}

#[test]
fn an_absent_app_file_selects_no_theme_whatever_ran_before() {
    let config_directory = tempfile::tempdir().expect("temp dir");
    write_theme_file(config_directory.path(), "midnight", "version 1\n");

    let viewer_config_reading = read_viewer_config_files(
        Some(config_directory.path()),
        load_app_config_file(Some(config_directory.path())),
        Some("midnight".to_string()),
    );

    assert_eq!(viewer_config_reading, ViewerConfigReading::default());
}

#[test]
fn the_viewer_file_list_names_a_theme_file_only_for_a_plain_name_other_than_default() {
    let config_directory = Path::new("/home/user/.config/koshi");
    let fixed_file_paths = vec![
        config_directory.join("koshi.kdl"),
        config_directory.join("keybinding.kdl"),
    ];

    assert_eq!(
        list_viewer_config_file_paths(config_directory, None),
        fixed_file_paths
    );
    assert_eq!(
        list_viewer_config_file_paths(config_directory, Some(DEFAULT_THEME_NAME)),
        fixed_file_paths
    );
    assert_eq!(
        list_viewer_config_file_paths(config_directory, Some("../../secret")),
        fixed_file_paths
    );
    assert_eq!(
        list_viewer_config_file_paths(config_directory, Some("midnight")),
        vec![
            config_directory.join("koshi.kdl"),
            config_directory.join("keybinding.kdl"),
            config_directory.join("themes").join("midnight.kdl"),
        ]
    );
}

#[test]
fn a_scheme_is_added_after_the_last_argument_and_every_other_byte_stays() {
    assert_eq!(
        add_open_url_scheme_to_config_text(
            "version 2\nopen-url-schemes \"vscode\" // apps\npane { gap 1 }\n",
            "zoommtg"
        ),
        Ok(Some(
            "version 2\nopen-url-schemes \"vscode\" \"zoommtg\" // apps\npane { gap 1 }\n"
                .to_string()
        ))
    );
    assert_eq!(
        add_open_url_scheme_to_config_text("version 2\nopen-url-schemes\n", "zoommtg"),
        Ok(Some(
            "version 2\nopen-url-schemes \"zoommtg\"\n".to_string()
        ))
    );
}

#[test]
fn a_file_with_no_scheme_line_gains_one_at_its_end() {
    assert_eq!(
        add_open_url_scheme_to_config_text("version 2\nreduced-motion #true\n", "zoommtg"),
        Ok(Some(
            "version 2\nreduced-motion #true\n\nopen-url-schemes \"zoommtg\"\n".to_string()
        ))
    );
    assert_eq!(
        add_open_url_scheme_to_config_text("version 2", "zoommtg"),
        Ok(Some(
            "version 2\n\nopen-url-schemes \"zoommtg\"\n".to_string()
        ))
    );
}

#[test]
fn a_scheme_the_line_already_names_leaves_the_text_and_bad_kdl_is_refused() {
    assert_eq!(
        add_open_url_scheme_to_config_text("version 2\nopen-url-schemes \"ZoomMtg\"\n", "zoommtg"),
        Ok(None)
    );
    assert_eq!(
        add_open_url_scheme_to_config_text("version 2\npane {\n", "zoommtg"),
        Err(())
    );
}

#[test]
fn adding_a_scheme_writes_a_missing_file_and_updates_an_existing_one() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let missing_directory = config_directory.path().join("koshi");

    add_open_url_scheme_to_config(&missing_directory, "zoommtg").expect("the file is written");
    let written_text =
        fs::read_to_string(missing_directory.join(APP_CONFIG_FILE_NAME)).expect("the file reads");
    assert_eq!(
        written_text,
        format!(
            "version {}\n\nopen-url-schemes \"zoommtg\"\n",
            koshi_config::types::SCHEMA_VERSION
        )
    );

    add_open_url_scheme_to_config(&missing_directory, "vscode").expect("the file is updated");
    add_open_url_scheme_to_config(&missing_directory, "vscode").expect("the file stays");
    let updated_text =
        fs::read_to_string(missing_directory.join(APP_CONFIG_FILE_NAME)).expect("the file reads");
    assert_eq!(
        updated_text,
        format!(
            "version {}\n\nopen-url-schemes \"zoommtg\" \"vscode\"\n",
            koshi_config::types::SCHEMA_VERSION
        )
    );
    let parsed_app_config =
        koshi_config::app_config::parse_app_config(Path::new("koshi.kdl"), &updated_text)
            .expect("the written file parses");
    assert_eq!(
        parsed_app_config.layer.open_url_schemes,
        Some(vec!["zoommtg".to_string(), "vscode".to_string()])
    );
}

#[cfg(unix)]
#[test]
fn adding_a_scheme_writes_through_a_linked_config_file() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let target_path = config_directory.path().join("dotfiles-koshi.kdl");
    fs::write(&target_path, "version 2\n").expect("the target is written");
    std::os::unix::fs::symlink(
        &target_path,
        config_directory.path().join(APP_CONFIG_FILE_NAME),
    )
    .expect("the link is made");

    add_open_url_scheme_to_config(config_directory.path(), "zoommtg").expect("the file is written");

    assert!(
        fs::symlink_metadata(config_directory.path().join(APP_CONFIG_FILE_NAME))
            .expect("the link stays")
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_to_string(&target_path).expect("the target reads"),
        "version 2\n\nopen-url-schemes \"zoommtg\"\n"
    );
}

#[test]
fn adding_a_scheme_to_a_file_that_is_not_kdl_changes_nothing() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let config_path = config_directory.path().join(APP_CONFIG_FILE_NAME);
    fs::write(&config_path, "version 2\npane {\n").expect("the file is written");

    let add_error = add_open_url_scheme_to_config(config_directory.path(), "zoommtg")
        .expect_err("the file is not KDL");

    assert_eq!(
        add_error.to_string(),
        CliError::Config {
            detail: format!(
                "{} is not KDL. Add open-url-schemes by hand.",
                config_path.display()
            ),
        }
        .to_string()
    );
    assert_eq!(
        fs::read_to_string(&config_path).expect("the file reads"),
        "version 2\npane {\n"
    );
}

#[test]
fn adding_a_scheme_checks_the_parsed_config_and_its_final_scheme_list() {
    let invalid_config_directory = tempfile::tempdir().expect("a test directory");
    let invalid_config_path = invalid_config_directory.path().join(APP_CONFIG_FILE_NAME);
    let invalid_config_text = "version 999\nopen-url-schemes \"zoommtg\"\n";
    fs::write(&invalid_config_path, invalid_config_text).expect("the file is written");

    assert!(add_open_url_scheme_to_config(invalid_config_directory.path(), "zoommtg").is_err());
    assert_eq!(
        fs::read_to_string(&invalid_config_path).expect("the file reads"),
        invalid_config_text
    );

    let ignored_scheme_directory = tempfile::tempdir().expect("a test directory");
    let ignored_scheme_path = ignored_scheme_directory.path().join(APP_CONFIG_FILE_NAME);
    let ignored_scheme_text = "version 2\nopen-url-schemes 123\n";
    fs::write(&ignored_scheme_path, ignored_scheme_text).expect("the file is written");

    assert!(add_open_url_scheme_to_config(ignored_scheme_directory.path(), "zoommtg").is_err());
    assert_eq!(
        fs::read_to_string(&ignored_scheme_path).expect("the file reads"),
        ignored_scheme_text
    );
}

#[test]
fn adding_a_share_socket_writes_missing_blocks_and_sockets() {
    let missing_block_directory = tempfile::tempdir().expect("a test directory");
    let missing_block_path = missing_block_directory.path().join(APP_CONFIG_FILE_NAME);
    fs::write(&missing_block_path, "version 2\n").expect("the file is written");

    add_share_socket_to_config(missing_block_directory.path(), "desk", "SSH_AUTH_SOCK")
        .expect("the block is added");
    assert_eq!(
        fs::read_to_string(&missing_block_path).expect("the file reads"),
        "version 2\n\nremote-server \"desk\" {\n    share-sockets \"SSH_AUTH_SOCK\"\n}\n"
    );

    let inline_block_directory = tempfile::tempdir().expect("a test directory");
    let inline_block_path = inline_block_directory.path().join(APP_CONFIG_FILE_NAME);
    fs::write(
        &inline_block_path,
        "version 2\nremote-server \"desk\" { allow-remote-actions #true }\n",
    )
    .expect("the file is written");

    add_share_socket_to_config(inline_block_directory.path(), "desk", "SSH_AUTH_SOCK")
        .expect("the socket line is added");
    assert_eq!(
        fs::read_to_string(&inline_block_path).expect("the file reads"),
        "version 2\nremote-server \"desk\" { allow-remote-actions #true \n    share-sockets \"SSH_AUTH_SOCK\"\n}\n"
    );

    let missing_line_directory = tempfile::tempdir().expect("a test directory");
    let missing_line_path = missing_line_directory.path().join(APP_CONFIG_FILE_NAME);
    fs::write(
        &missing_line_path,
        "version 2\nremote-server \"desk\" {\n    allow-remote-actions #true\n}\n",
    )
    .expect("the file is written");

    add_share_socket_to_config(missing_line_directory.path(), "desk", "SSH_AUTH_SOCK")
        .expect("the socket line is added");
    assert_eq!(
        fs::read_to_string(&missing_line_path).expect("the file reads"),
        "version 2\nremote-server \"desk\" {\n    allow-remote-actions #true\n    share-sockets \"SSH_AUTH_SOCK\"\n}\n"
    );

    let existing_list_directory = tempfile::tempdir().expect("a test directory");
    let existing_list_path = existing_list_directory.path().join(APP_CONFIG_FILE_NAME);
    fs::write(
        &existing_list_path,
        "version 2\nremote-server \"desk\" {\n    share-sockets \"DISPLAY\"\n}\n",
    )
    .expect("the file is written");

    add_share_socket_to_config(existing_list_directory.path(), "desk", "SSH_AUTH_SOCK")
        .expect("the socket is added");
    assert_eq!(
        fs::read_to_string(&existing_list_path).expect("the file reads"),
        "version 2\nremote-server \"desk\" {\n    share-sockets \"DISPLAY\" \"SSH_AUTH_SOCK\"\n}\n"
    );
}

#[test]
fn adding_a_listed_share_socket_leaves_the_file_as_it_is() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let config_path = config_directory.path().join(APP_CONFIG_FILE_NAME);
    let config_text =
        "version 2\nremote-server \"desk\" {\n    share-sockets \"SSH_AUTH_SOCK\"\n}\n";
    fs::write(&config_path, config_text).expect("the file is written");

    add_share_socket_to_config(config_directory.path(), "desk", "SSH_AUTH_SOCK")
        .expect("the listed socket needs no write");
    assert_eq!(
        fs::read_to_string(&config_path).expect("the file reads"),
        config_text
    );
}

#[test]
fn adding_a_share_socket_refuses_a_bad_variable_and_bad_kdl() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let config_path = config_directory.path().join(APP_CONFIG_FILE_NAME);
    fs::write(&config_path, "version 2\n").expect("the file is written");

    assert!(add_share_socket_to_config(config_directory.path(), "desk", "not-a-variable").is_err());
    assert_eq!(
        fs::read_to_string(&config_path).expect("the file reads"),
        "version 2\n"
    );

    let invalid_text = "version 2\nremote-server \"desk\" {\n";
    fs::write(&config_path, invalid_text).expect("the file is written");
    let add_error = add_share_socket_to_config(config_directory.path(), "desk", "SSH_AUTH_SOCK")
        .expect_err("the file is not KDL");

    assert_eq!(
        add_error.to_string(),
        CliError::Config {
            detail: format!(
                "{} is not KDL. Add share-sockets by hand.",
                config_path.display()
            )
        }
        .to_string()
    );
    assert_eq!(
        fs::read_to_string(&config_path).expect("the file reads"),
        invalid_text
    );
}

#[test]
fn adding_an_allowed_forward_target_changes_that_list_alone() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let config_path = config_directory.path().join(APP_CONFIG_FILE_NAME);
    fs::write(
        &config_path,
        "version 2\nremote-server \"desk\" {\n    share-sockets \"SSH_AUTH_SOCK\"\n}\n",
    )
    .expect("the file is written");

    for (forward_target, expected_target_line) in [
        ("localhost:3000", "allow-forward-targets \"localhost:3000\""),
        (
            "[::1]:80",
            "allow-forward-targets \"localhost:3000\" \"[::1]:80\"",
        ),
        (
            "localhost:3000",
            "allow-forward-targets \"localhost:3000\" \"[::1]:80\"",
        ),
    ] {
        add_allowed_forward_target_to_config(config_directory.path(), "desk", forward_target)
            .expect("the target is listed");
        assert_eq!(
            fs::read_to_string(&config_path).expect("the file reads"),
            format!(
                "version 2\nremote-server \"desk\" {{\n    share-sockets \"SSH_AUTH_SOCK\"\n    \
                 {expected_target_line}\n}}\n"
            )
        );
    }
}

#[test]
fn adding_an_allowed_forward_target_refuses_a_text_that_is_no_target() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let config_path = config_directory.path().join(APP_CONFIG_FILE_NAME);
    fs::write(&config_path, "version 2\n").expect("the file is written");

    let add_error =
        add_allowed_forward_target_to_config(config_directory.path(), "desk", "Desk:80")
            .expect_err("the host is not in lowercase");

    assert_eq!(
        add_error.to_string(),
        CliError::InvalidArgs {
            detail: "`Desk:80` is not a `<host>:<port>` in lowercase".to_string()
        }
        .to_string()
    );
    assert_eq!(
        fs::read_to_string(&config_path).expect("the file reads"),
        "version 2\n"
    );
}

/// Each row holds a `koshi.kdl` text, the answer saved for `desk`, and the
/// text the file holds after it. Saving the same answer again changes nothing.
#[test]
fn saving_a_remote_action_answer_edits_only_the_lines_of_its_server() {
    for (config_text, can_server_act_on_viewer, expected_config_text) in [
        // No block.
        (
            "version 2\n",
            true,
            "version 2\n\nremote-server \"desk\" {\n    allow-remote-actions #true\n    \
             auto-forward-ports #true\n}\n",
        ),
        (
            "version 2\n",
            false,
            "version 2\n\nremote-server \"desk\" {\n    allow-remote-actions #false\n}\n",
        ),
        // A block with no braces, with empty braces, and on one line.
        (
            "version 2\nremote-server \"desk\"\n",
            true,
            "version 2\nremote-server \"desk\" {\n    allow-remote-actions #true\n    \
             auto-forward-ports #true\n}\n",
        ),
        (
            "version 2\nremote-server \"desk\" {\n}\n",
            true,
            "version 2\nremote-server \"desk\" {\n    allow-remote-actions #true\n    \
             auto-forward-ports #true\n}\n",
        ),
        (
            "version 2\nremote-server \"desk\" {}\n",
            true,
            "version 2\nremote-server \"desk\" {\n    allow-remote-actions #true\n    \
             auto-forward-ports #true\n}\n",
        ),
        (
            "version 2\nremote-server \"desk\" { share-sockets \"SSH_AUTH_SOCK\" }\n",
            true,
            "version 2\nremote-server \"desk\" { share-sockets \"SSH_AUTH_SOCK\" \n    \
             allow-remote-actions #true\n    auto-forward-ports #true\n}\n",
        ),
        // Comments, other keys and another server stay.
        (
            "version 2 // two\n\nremote-server \"lab\" {\n    allow-remote-actions #false\n}\n\n\
             /* mine */ remote-server \"desk\" {\n    // sockets\n    share-sockets \"DISPLAY\"\n}\n\
             reduced-motion #true\n",
            true,
            "version 2 // two\n\nremote-server \"lab\" {\n    allow-remote-actions #false\n}\n\n\
             /* mine */ remote-server \"desk\" {\n    // sockets\n    share-sockets \"DISPLAY\"\n    \
             allow-remote-actions #true\n    auto-forward-ports #true\n}\n\
             reduced-motion #true\n",
        ),
        // A held key takes the new value in its place.
        (
            "version 2\nremote-server \"desk\" {\n    allow-remote-actions \"yes\" // why\n}\n",
            false,
            "version 2\nremote-server \"desk\" {\n    allow-remote-actions #false // why\n}\n",
        ),
        (
            "version 2\nremote-server \"desk\" {\n    auto-forward-ports #false\n}\n",
            true,
            "version 2\nremote-server \"desk\" {\n    auto-forward-ports #true\n    \
             allow-remote-actions #true\n}\n",
        ),
        (
            "version 2\nremote-server \"desk\" {\n    allow-remote-actions #true\n    \
             allow-remote-actions #true\n}\n",
            false,
            "version 2\nremote-server \"desk\" {\n    allow-remote-actions #false\n    \
             allow-remote-actions #false\n}\n",
        ),
        // Deny leaves the port forwards line.
        (
            "version 2\nremote-server \"desk\" {\n    allow-remote-actions #true\n    \
             auto-forward-ports #true\n}\n",
            false,
            "version 2\nremote-server \"desk\" {\n    allow-remote-actions #false\n    \
             auto-forward-ports #true\n}\n",
        ),
        // A block name with spaces around it names the same server.
        (
            "version 2\nremote-server \" desk \" {\n}\n",
            false,
            "version 2\nremote-server \" desk \" {\n    allow-remote-actions #false\n}\n",
        ),
        // The line break of the file is kept.
        (
            "version 2\r\nremote-server \"desk\" {\r\n}\r\n",
            true,
            "version 2\r\nremote-server \"desk\" {\r\n    allow-remote-actions #true\r\n    \
             auto-forward-ports #true\r\n}\r\n",
        ),
        (
            "version 2\r\n",
            false,
            "version 2\r\n\r\nremote-server \"desk\" {\r\n    allow-remote-actions #false\r\n}\r\n",
        ),
        // A closing brace in a comment or in disabled children is not the
        // closing brace of the block.
        (
            "version 2\nremote-server \"desk\" {\n} /* } */\n",
            false,
            "version 2\nremote-server \"desk\" {\n    allow-remote-actions #false\n} /* } */\n",
        ),
        (
            "version 2\nremote-server \"desk\" {\n} /- {\n}\n",
            false,
            "version 2\nremote-server \"desk\" {\n    allow-remote-actions #false\n} /- {\n}\n",
        ),
        // A block with two arguments names no server.
        (
            "version 2\nremote-server \"desk\" \"x\" {\n}\n",
            false,
            "version 2\nremote-server \"desk\" \"x\" {\n}\n\nremote-server \"desk\" {\n    \
             allow-remote-actions #false\n}\n",
        ),
    ] {
        let config_directory = tempfile::tempdir().expect("a test directory");
        let config_path = config_directory.path().join(APP_CONFIG_FILE_NAME);
        fs::write(&config_path, config_text).expect("the file is written");

        for save_count in 1..=2 {
            save_remote_action_answer_to_config(
                config_directory.path(),
                "desk",
                can_server_act_on_viewer,
            )
            .unwrap_or_else(|save_error| panic!("from {config_text:?}: {save_error}"));
            assert_eq!(
                fs::read_to_string(&config_path).expect("the file reads"),
                expected_config_text,
                "save {save_count} of {can_server_act_on_viewer} from {config_text:?}"
            );
        }
    }
}

#[test]
fn saving_a_remote_action_answer_writes_a_missing_folder_and_escapes_the_name() {
    let parent_directory = tempfile::tempdir().expect("a test directory");
    let config_directory = parent_directory.path().join("koshi");

    for save_count in 1..=2 {
        save_remote_action_answer_to_config(&config_directory, "de\"s\\k", true)
            .expect("the answer is saved");
        assert_eq!(
            fs::read_to_string(config_directory.join(APP_CONFIG_FILE_NAME))
                .expect("the file reads"),
            "version 3\n\nremote-server \"de\\\"s\\\\k\" {\n    allow-remote-actions #true\n    \
             auto-forward-ports #true\n}\n",
            "save {save_count}"
        );
    }
}

#[test]
fn saving_a_remote_action_answer_to_a_file_that_is_not_kdl_changes_nothing() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let config_path = config_directory.path().join(APP_CONFIG_FILE_NAME);
    fs::write(&config_path, "version 2\npane {\n").expect("the file is written");

    let save_error = save_remote_action_answer_to_config(config_directory.path(), "desk", true)
        .expect_err("the file is not KDL");

    assert_eq!(
        save_error.to_string(),
        CliError::Config {
            detail: format!(
                "{} is not KDL. Add allow-remote-actions by hand.",
                config_path.display()
            ),
        }
        .to_string()
    );
    assert_eq!(
        fs::read_to_string(&config_path).expect("the file reads"),
        "version 2\npane {\n"
    );
}

#[test]
fn adding_a_share_socket_edits_a_block_with_no_braces_and_a_name_with_spaces() {
    for (config_text, expected_config_text) in [
        (
            "version 2\nremote-server \"desk\"\n",
            "version 2\nremote-server \"desk\" {\n    share-sockets \"SSH_AUTH_SOCK\"\n}\n",
        ),
        (
            "version 2\nremote-server \" desk \" {\n}\n",
            "version 2\nremote-server \" desk \" {\n    share-sockets \"SSH_AUTH_SOCK\"\n}\n",
        ),
    ] {
        let config_directory = tempfile::tempdir().expect("a test directory");
        let config_path = config_directory.path().join(APP_CONFIG_FILE_NAME);
        fs::write(&config_path, config_text).expect("the file is written");

        add_share_socket_to_config(config_directory.path(), "desk", "SSH_AUTH_SOCK")
            .unwrap_or_else(|add_error| panic!("from {config_text:?}: {add_error}"));
        assert_eq!(
            fs::read_to_string(&config_path).expect("the file reads"),
            expected_config_text,
            "from {config_text:?}"
        );
    }
}

/// `address_text`, such as `192.0.2.20:7654`, as an address.
fn parse_listen_address(address_text: &str) -> SocketAddr {
    address_text.parse().expect("an address literal")
}

#[test]
fn a_remote_listen_line_is_added_at_the_end_and_every_other_byte_stays() {
    for (config_text, expected_config_text) in [
        (
            "version 2\nreduced-motion #true",
            "version 2\nreduced-motion #true\n\nremote-listen \"0.0.0.0:7654\"\n",
        ),
        (
            "// remote-listen \"192.0.2.20:7654\"\n/-remote-listen \"192.0.2.20:7654\"\n",
            "// remote-listen \"192.0.2.20:7654\"\n/-remote-listen \"192.0.2.20:7654\"\n\n\
             remote-listen \"0.0.0.0:7654\"\n",
        ),
    ] {
        assert_eq!(
            add_remote_listen_to_config_text(config_text, parse_listen_address("0.0.0.0:7654")),
            Ok(Some(expected_config_text.to_string())),
            "from {config_text:?}"
        );
    }
}

#[test]
fn a_remote_listen_line_that_is_there_stays_whatever_it_names_and_bad_kdl_is_refused() {
    for config_text in [
        "remote-listen \"192.0.2.20:7654\"\n",
        "remote-listen \" 127.0.0.1:7654 \"\n",
        "remote-listen \"127.0.0.1:7654\" {}\n",
        "remote-listen /* local tunnel */ \"127.0.0.1:0\"\n",
        "remote-listen \"desk:7654\" // home\n",
        "remote-listen\n",
    ] {
        assert_eq!(
            add_remote_listen_to_config_text(config_text, parse_listen_address("0.0.0.0:7654")),
            Ok(None),
            "from {config_text:?}"
        );
    }
    assert_eq!(
        add_remote_listen_to_config_text("pane {\n", parse_listen_address("0.0.0.0:7654")),
        Err(())
    );
}

#[test]
fn adding_a_remote_listen_address_writes_a_missing_file_once() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let missing_directory = config_directory.path().join("koshi");
    let config_path = missing_directory.join(APP_CONFIG_FILE_NAME);
    let expected_config_text = format!(
        "version {}\n\nremote-listen \"0.0.0.0:7654\"\n",
        koshi_config::types::SCHEMA_VERSION
    );

    let has_added_first =
        add_remote_listen_to_config(&missing_directory, parse_listen_address("0.0.0.0:7654"))
            .expect("the file is written");
    let has_added_second =
        add_remote_listen_to_config(&missing_directory, parse_listen_address("192.0.2.20:9000"))
            .expect("the file stays");

    assert!(has_added_first);
    assert!(!has_added_second);
    assert_eq!(
        fs::read_to_string(&config_path).expect("the file reads"),
        expected_config_text
    );
    assert_eq!(
        load_remote_listen_setting(&config_path),
        RemoteListenSetting::Address(parse_listen_address("0.0.0.0:7654"))
    );
}

#[test]
fn a_remote_listen_setting_separates_no_line_an_address_and_what_is_not_valid() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let config_path = config_directory.path().join(APP_CONFIG_FILE_NAME);
    assert_eq!(
        load_remote_listen_setting(&config_path),
        RemoteListenSetting::Unset,
        "no file"
    );

    for (config_text, expected_setting) in [
        ("version 2\n", RemoteListenSetting::Unset),
        (
            "version 2\nfrobnicate \"remote-listen\"\n",
            RemoteListenSetting::Unset,
        ),
        // The warnings of these two lines quote the words of a `remote-listen` warning.
        (
            "version 2\nopen-url-schemes \"ignored `remote-listen`: example\"\n",
            RemoteListenSetting::Unset,
        ),
        (
            "version 2\n\"ignored `remote-listen`: example\"\n",
            RemoteListenSetting::Unset,
        ),
        (
            "version 2\nremote-listen \" 127.0.0.1:7654 \"\n",
            RemoteListenSetting::Address(parse_listen_address("127.0.0.1:7654")),
        ),
        (
            "version 2\nremote-listen \"127.0.0.1:0\"\n",
            RemoteListenSetting::Address(parse_listen_address("127.0.0.1:0")),
        ),
        (
            "version 2\nremote-listen \"127.0.0.1:7654\"\nremote-listen \"desk:7654\"\n",
            RemoteListenSetting::Address(parse_listen_address("127.0.0.1:7654")),
        ),
        (
            "version 2\nremote-listen \"desk:7654\"\nremote-listen \"127.0.0.1:7654\"\n",
            RemoteListenSetting::Invalid {
                config_error:
                    "Its `remote-listen` line is not valid: `desk:7654` is not an IP address and port, such as `192.0.2.20:7654`. Fix or delete that line."
                        .to_string(),
            },
        ),
        (
            "version 2\nremote-listen \"127.0.0.1:7654\" {}\n",
            RemoteListenSetting::Invalid {
                config_error: "Its `remote-listen` line is not valid: takes no children. Fix or delete that line."
                    .to_string(),
            },
        ),
    ] {
        fs::write(&config_path, config_text).expect("the file is written");
        assert_eq!(
            load_remote_listen_setting(&config_path),
            expected_setting,
            "from {config_text:?}"
        );
    }

    fs::write(&config_path, "version 2\npane {\n").expect("the file is written");
    let RemoteListenSetting::Invalid { config_error } = load_remote_listen_setting(&config_path)
    else {
        panic!("a file that is not KDL names no address");
    };
    assert!(
        config_error.starts_with("it is not valid: "),
        "{config_error}"
    );

    fs::write(&config_path, b"\xff").expect("the file is written");
    let read_error = fs::read_to_string(&config_path).expect_err("the bytes are not UTF-8");
    assert_eq!(
        load_remote_listen_setting(&config_path),
        RemoteListenSetting::Invalid {
            config_error: format!("it cannot be read: {read_error}"),
        }
    );
}

#[cfg(unix)]
#[test]
fn a_config_file_that_is_a_fifo_is_refused_without_waiting_for_a_writer() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let list_config_path = |file_name: &str| config_directory.path().join(file_name);
    for folder_name in ["themes", "profile"] {
        fs::create_dir(list_config_path(folder_name)).expect("the folder is made");
    }
    for file_name in [
        APP_CONFIG_FILE_NAME,
        KEYBINDING_FILE_NAME,
        "themes/midnight.kdl",
        "profile/work.kdl",
    ] {
        let fifo_path_text =
            std::ffi::CString::new(list_config_path(file_name).as_os_str().as_encoded_bytes())
                .expect("the path holds no NUL byte");
        // SAFETY: `fifo_path_text` is a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(fifo_path_text.as_ptr(), 0o600) }, 0);
    }

    // A read that waits for a writer holds its own thread, and the test ends.
    let (read_sender, read_receiver) = std::sync::mpsc::channel();
    let read_directory = config_directory.path().to_path_buf();
    std::thread::spawn(move || {
        let remote_listen_setting =
            load_remote_listen_setting(&read_directory.join(APP_CONFIG_FILE_NAME));
        let viewer_config_reading = read_viewer_config_files(
            Some(&read_directory),
            load_app_config_file(Some(&read_directory)),
            Some("midnight".to_string()),
        );
        let profile_outcome = load_profile_file(&read_directory, "work", &[]).profile_outcome;
        let _ = read_sender.send((
            remote_listen_setting,
            viewer_config_reading.config_warnings,
            profile_outcome,
        ));
    });
    let (remote_listen_setting, config_warnings, profile_outcome) = read_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("no read waits for a writer");

    assert_eq!(
        remote_listen_setting,
        RemoteListenSetting::Invalid {
            config_error: "it cannot be read: expected a regular file".to_string(),
        }
    );
    assert_eq!(
        config_warnings,
        [
            format!(
                "could not read config file {}: expected a regular file",
                list_config_path(APP_CONFIG_FILE_NAME).display()
            ),
            format!(
                "theme `midnight` could not be read ({}): expected a regular file",
                list_config_path("themes/midnight.kdl").display()
            ),
            format!(
                "could not read config file {}: expected a regular file",
                list_config_path(KEYBINDING_FILE_NAME).display()
            ),
        ]
    );
    let ProfileOutcome::Unreadable {
        profile_path,
        read_error,
    } = profile_outcome
    else {
        panic!("the profile cannot be read, got {profile_outcome:?}");
    };
    assert_eq!(profile_path, list_config_path("profile/work.kdl"));
    assert_eq!(read_error.to_string(), "expected a regular file");
}

#[cfg(unix)]
#[test]
fn a_link_to_a_config_file_reads_the_file_it_names() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let target_path = config_directory.path().join("dotfiles.kdl");
    fs::write(
        &target_path,
        "version 2\nremote-listen \"127.0.0.1:7654\"\n",
    )
    .expect("the file is written");
    let config_path = config_directory.path().join(APP_CONFIG_FILE_NAME);
    std::os::unix::fs::symlink(&target_path, &config_path).expect("the link is made");

    assert_eq!(
        load_remote_listen_setting(&config_path),
        RemoteListenSetting::Address(parse_listen_address("127.0.0.1:7654"))
    );

    fs::remove_file(&target_path).expect("the file is removed");
    assert_eq!(
        load_remote_listen_setting(&config_path),
        RemoteListenSetting::Unset,
        "a link that names no file"
    );
}

/// A folder that takes a new file and cannot be opened for the sync that
/// follows: the replacement lands, and `write_atomic` reports a failure.
#[cfg(unix)]
#[test]
fn a_file_replaced_in_a_folder_that_cannot_be_synced_counts_as_changed() {
    use std::os::unix::fs::PermissionsExt;

    // SAFETY: `geteuid` reads the user id of this process and takes no argument.
    if unsafe { libc::geteuid() } == 0 {
        // The root user opens every folder.
        return;
    }
    let config_directory = tempfile::tempdir().expect("a test directory");
    let config_path = config_directory.path().join(APP_CONFIG_FILE_NAME);
    fs::write(&config_path, "version 2\n").expect("the file is written");
    let set_directory_mode = |mode| {
        fs::set_permissions(config_directory.path(), fs::Permissions::from_mode(mode))
            .expect("the folder's mode is set");
    };
    set_directory_mode(0o300);
    koshi_storage::atomic::write_atomic(&config_path, b"version 2\n")
        .expect_err("the folder cannot be opened for its sync");

    let add_result = add_remote_listen_to_config(
        config_directory.path(),
        parse_listen_address("0.0.0.0:7654"),
    );
    set_directory_mode(0o700);

    assert!(add_result.expect("the line is in the file"));
    assert_eq!(
        fs::read_to_string(&config_path).expect("the file reads"),
        "version 2\n\nremote-listen \"0.0.0.0:7654\"\n"
    );
}

#[test]
fn a_config_lock_that_another_koshi_holds_is_an_error_at_the_deadline() {
    let lock_directory = tempfile::tempdir().expect("a test directory");
    let lock_file_path = lock_directory.path().join(".migration.lock");
    let held_lock_file = fs::File::create(&lock_file_path).expect("the lock file is made");
    held_lock_file.lock().expect("the lock is free");
    let waiting_lock_file = fs::File::open(&lock_file_path).expect("the lock file opens");

    let lock_error = wait_for_file_lock(&waiting_lock_file, Duration::ZERO, "try again")
        .expect_err("the lock is held");
    assert_eq!(lock_error.to_string(), "try again");

    drop(held_lock_file);
    wait_for_file_lock(&waiting_lock_file, Duration::ZERO, "try again").expect("the lock is free");
}

#[test]
fn saving_a_remote_listen_address_in_a_file_that_is_not_kdl_changes_nothing() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let config_path = config_directory.path().join(APP_CONFIG_FILE_NAME);
    fs::write(&config_path, "version 2\npane {\n").expect("the file is written");

    let save_error = add_remote_listen_to_config(
        config_directory.path(),
        parse_listen_address("0.0.0.0:7654"),
    )
    .expect_err("the file is not KDL");

    assert_eq!(
        save_error.to_string(),
        format!(
            "config failed: {} is not KDL. Add remote-listen by hand.",
            config_path.display()
        )
    );
    assert_eq!(
        fs::read_to_string(&config_path).expect("the file reads"),
        "version 2\npane {\n"
    );
}

#[test]
fn a_line_added_after_a_continued_last_line_is_a_node_of_its_own() {
    for config_text in [
        "version 2\nopen-url-schemes \"zoommtg\" \\",
        "version 2\nopen-url-schemes \"zoommtg\" \\\n",
        "version 2\nopen-url-schemes \"zoommtg\" \\ // apps\n",
    ] {
        let config_directory = tempfile::tempdir().expect("a test directory");
        let config_path = config_directory.path().join(APP_CONFIG_FILE_NAME);
        fs::write(&config_path, config_text).expect("the file is written");

        let has_added_line = add_remote_listen_to_config(
            config_directory.path(),
            parse_listen_address("0.0.0.0:7654"),
        )
        .expect("the file is written");
        add_share_socket_to_config(config_directory.path(), "desk", "SSH_AUTH_SOCK")
            .expect("the block is added");

        assert!(has_added_line, "from {config_text:?}");
        let app_config_layer = load_app_config_file(Some(config_directory.path()))
            .into_app_config_layer()
            .expect("the file parses");
        assert_eq!(
            app_config_layer.open_url_schemes,
            Some(vec!["zoommtg".to_string()]),
            "from {config_text:?}"
        );
        assert_eq!(
            app_config_layer.remote_listen_address,
            Some(Some(parse_listen_address("0.0.0.0:7654"))),
            "from {config_text:?}"
        );
    }
}

#[test]
fn the_error_of_a_setting_that_is_not_valid_is_cut_to_the_reported_text_limit() {
    let config_directory = tempfile::tempdir().expect("a test directory");
    let config_path = config_directory.path().join(APP_CONFIG_FILE_NAME);
    let long_value = "a".repeat(100_000);
    for (config_text, expected_error_start) in [
        (
            format!("version 2\nremote-listen \"{long_value}\"\n"),
            "Its `remote-listen` line is not valid: `aaaa",
        ),
        (
            format!(
                "version 2\nupdate {{ auto-check #true }}\nupdate {{}}\ntheme 1\n{long_value} 1\n"
            ),
            "it is not valid: ",
        ),
    ] {
        fs::write(&config_path, config_text).expect("the file is written");
        let remote_listen_setting = load_remote_listen_setting(&config_path);
        let RemoteListenSetting::Invalid { config_error } = &remote_listen_setting else {
            panic!("the setting is not valid, got {remote_listen_setting:?}");
        };
        assert!(
            config_error.starts_with(expected_error_start),
            "{config_error}"
        );
        assert_eq!(
            config_error.len(),
            koshi_core::text::MAX_REPORTED_TEXT_BYTE_COUNT
        );
    }
}
