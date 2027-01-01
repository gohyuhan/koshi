//! Tests for ordered config validation and migration.

use std::path::Path;

use super::*;
use crate::app_config::parse_app_config;

fn list_no_schema_problems(
    _config_file_kind: ConfigFileKind,
    _config_path: &Path,
    _config_source_text: &str,
    _config_document: &KdlDocument,
) -> Vec<String> {
    Vec::new()
}

/// Panics: stands in for a schema whose problems must not be listed.
fn list_schema_problems_never(
    _config_file_kind: ConfigFileKind,
    _config_path: &Path,
    _config_source_text: &str,
    _config_document: &KdlDocument,
) -> Vec<String> {
    panic!("the schema problems were listed")
}

/// [`migrate_config`] on `config_source_text`, the text of the file at
/// `config_path`.
fn migrate_config_text(
    config_file_kind: ConfigFileKind,
    config_path: &Path,
    config_source_text: &str,
) -> Result<MigratedConfig, MigrationError> {
    migrate_config(
        config_file_kind,
        &ParsedConfigFile::parse(config_path, config_source_text.to_string()),
    )
}

/// [`migrate_with_registry`] on `config_source_text`, the text of the file at
/// `config_path`.
fn migrate_text_with_registry(
    config_file_kind: ConfigFileKind,
    config_path: &Path,
    config_source_text: &str,
    config_schemas: &[ConfigSchema],
    current_schema_version: u32,
) -> Result<MigratedConfig, MigrationError> {
    migrate_with_registry(
        config_file_kind,
        &ParsedConfigFile::parse(config_path, config_source_text.to_string()),
        config_schemas,
        current_schema_version,
    )
}

fn migrate_to_schema_two(
    _config_file_kind: ConfigFileKind,
    _config_path: &Path,
    config_source_text: &str,
    _config_document: &KdlDocument,
) -> Result<String, MigrationError> {
    Ok(config_source_text.replacen("version 1", "version 2", 1) + "step-one #true\n")
}

fn migrate_to_schema_three(
    _config_file_kind: ConfigFileKind,
    _config_path: &Path,
    config_source_text: &str,
    _config_document: &KdlDocument,
) -> Result<String, MigrationError> {
    Ok(config_source_text.replacen("version 2", "version 3", 1) + "step-two #true\n")
}

#[test]
fn a_file_on_the_current_schema_migrates_without_listing_its_problems() {
    let config_schemas = [
        ConfigSchema {
            schema_version: 1,
            list_schema_problems: list_schema_problems_never,
            migrate_to_next_schema: Some(migrate_to_schema_two),
        },
        ConfigSchema {
            schema_version: 2,
            list_schema_problems: list_schema_problems_never,
            migrate_to_next_schema: None,
        },
    ];

    let migrated_config = migrate_text_with_registry(
        ConfigFileKind::App,
        Path::new("koshi.kdl"),
        "version 2\nmade-up-key \"x\"\n",
        &config_schemas,
        2,
    )
    .unwrap();

    assert_eq!(
        migrated_config,
        MigratedConfig {
            source_schema_version: 2,
            target_schema_version: 2,
            migrated_config_file: None,
        }
    );
}

#[test]
fn current_valid_file_stays_byte_for_byte_unchanged() {
    let config_source_text = "version 3\ncolors { accent \"#ffffff\" }\n";

    let migrated_config = migrate_config_text(
        ConfigFileKind::Theme,
        Path::new("themes/plain.kdl"),
        config_source_text,
    )
    .unwrap();

    assert_eq!(migrated_config.source_schema_version, 3);
    assert_eq!(migrated_config.target_schema_version, 3);
    assert_eq!(migrated_config.migrated_config_file, None);
}

#[test]
fn production_registry_covers_every_supported_version() {
    validate_schema_registry(CONFIG_SCHEMAS, SCHEMA_VERSION).unwrap();
}

#[test]
fn production_migration_updates_each_config_file_kind() {
    let config_files = [
        (
            ConfigFileKind::App,
            Path::new("koshi.kdl"),
            "version 1\n",
            "version 3\n",
        ),
        (
            ConfigFileKind::Keybinding,
            Path::new("keybinding.kdl"),
            "version 1\nmode \"normal\" { bind \"<C-y>\" \"core:new-tab\" }\n",
            "version 3\nmode \"normal\" { bind \"<C-y>\" \"core:new-tab\" }\n",
        ),
        (
            ConfigFileKind::Theme,
            Path::new("themes/plain.kdl"),
            "version 1\ncolors { accent \"#ffffff\" }\n",
            "version 3\ncolors { accent \"#ffffff\" }\n",
        ),
        (
            ConfigFileKind::Profile,
            Path::new("profile/dev.kdl"),
            "version 1\ntab { pane }\n",
            "version 3\ntab { pane }\n",
        ),
    ];

    for (config_file_kind, config_path, config_source_text, expected_source_text) in config_files {
        let migrated_config =
            migrate_config_text(config_file_kind, config_path, config_source_text).unwrap();

        assert_eq!(migrated_config.source_schema_version, 1);
        assert_eq!(migrated_config.target_schema_version, 3);
        assert_eq!(
            migrated_config.migrated_config_file,
            Some(ParsedConfigFile::parse(
                config_path,
                expected_source_text.to_string()
            ))
        );
    }
}

#[test]
fn an_older_valid_file_reports_that_it_needs_migration() {
    let validated_config =
        validate_config(ConfigFileKind::App, Path::new("koshi.kdl"), "version 1\n").unwrap();

    assert_eq!(
        validated_config,
        ValidatedConfig {
            schema_version: 1,
            is_current: false,
        }
    );
}

#[test]
fn validating_a_parsed_koshi_kdl_gives_what_validating_its_text_gives() {
    // Not KDL, an empty file, each version problem, a version from a newer
    // koshi, and for every version this build supports a clean file, a file
    // with a warning, and a refused file with two problems.
    let mut app_config_texts = vec![
        "pane {\n".to_string(),
        String::new(),
        "frobnicate 1\nupdate { auto-check \"yes\" }\n".to_string(),
        format!("version {SCHEMA_VERSION}\nversion {SCHEMA_VERSION}\n"),
        "version \"two\"\n".to_string(),
        "version 0\n".to_string(),
        format!("version {}\nfrobnicate 1\n", SCHEMA_VERSION + 1),
    ];
    for schema_version in 1..=SCHEMA_VERSION {
        app_config_texts.push(format!("version {schema_version}\n"));
        app_config_texts.push(format!("version {schema_version}\nfrobnicate 1\n"));
        app_config_texts.push(format!(
            "version {schema_version}\nfrobnicate #true\nupdate {{ auto-check \"yes\" }}\n"
        ));
    }
    let config_path = Path::new("koshi.kdl");

    for app_config_text in app_config_texts {
        let app_config_result = parse_app_config(config_path, &app_config_text);
        assert_eq!(
            validate_parsed_app_config(config_path, app_config_result.as_ref()),
            validate_config(ConfigFileKind::App, config_path, &app_config_text),
            "{app_config_text:?}"
        );
    }
}

#[test]
fn schema_one_migration_changes_only_the_version_value() {
    let config_source_text =
        "// keep café\nversion 1 // keep this comment\ncolors { accent \"#ffffff\" }\n";

    let migrated_config = migrate_config_text(
        ConfigFileKind::Theme,
        Path::new("themes/plain.kdl"),
        config_source_text,
    )
    .unwrap();

    assert_eq!(
        migrated_config.migrated_config_file,
        Some(ParsedConfigFile::parse(
            Path::new("themes/plain.kdl"),
            "// keep café\nversion 3 // keep this comment\ncolors { accent \"#ffffff\" }\n"
                .to_string()
        ))
    );
}

#[test]
fn missing_version_is_rejected() {
    let migration_error = validate_config(
        ConfigFileKind::Theme,
        Path::new("themes/plain.kdl"),
        "colors {}\n",
    )
    .unwrap_err();

    assert_eq!(
        migration_error,
        MigrationError::Invalid {
            config_path: "themes/plain.kdl".to_string(),
            validation_error_detail: "line 1, column 1: file must declare `version`".to_string(),
        }
    );
}

/// The `version` reason `migrate_config` stops on for `config_source_text`.
fn get_version_error_detail(config_source_text: &str) -> String {
    match migrate_config_text(
        ConfigFileKind::App,
        Path::new("koshi.kdl"),
        config_source_text,
    )
    .unwrap_err()
    {
        MigrationError::Version {
            config_path,
            version_error_detail,
        } => {
            assert_eq!(config_path, "koshi.kdl");
            version_error_detail
        }
        unexpected_migration_error => {
            panic!("expected a version error, got {unexpected_migration_error:?}")
        }
    }
}

#[test]
fn a_second_version_declaration_is_rejected() {
    assert_eq!(
        get_version_error_detail("version 1\nversion 1\n"),
        "line 2, column 1: `version` is declared more than once"
    );
}

#[test]
fn a_version_with_a_child_block_is_rejected() {
    assert_eq!(
        get_version_error_detail("version 1 {\n  extra 2\n}\n"),
        "line 1, column 1: `version` takes no children"
    );
}

#[test]
fn a_version_with_no_argument_is_rejected() {
    assert_eq!(
        get_version_error_detail("version\n"),
        "line 1, column 1: `version` takes exactly one integer argument"
    );
}

#[test]
fn a_version_with_two_arguments_is_rejected() {
    assert_eq!(
        get_version_error_detail("version 1 2\n"),
        "line 1, column 1: `version` takes exactly one integer argument"
    );
}

#[test]
fn a_version_given_as_a_property_is_rejected() {
    assert_eq!(
        get_version_error_detail("version schema=1\n"),
        "line 1, column 1: `version` takes exactly one integer argument"
    );
}

#[test]
fn a_non_integer_version_is_rejected() {
    assert_eq!(
        get_version_error_detail("version \"1\"\n"),
        "line 1, column 9: `version` must be an integer from 1 to 4294967295"
    );
}

#[test]
fn a_negative_version_is_rejected() {
    assert_eq!(
        get_version_error_detail("version -1\n"),
        "line 1, column 9: `version` must be an integer from 1 to 4294967295"
    );
}

#[test]
fn a_version_above_the_u32_ceiling_is_rejected() {
    assert_eq!(
        get_version_error_detail("version 4294967296\n"),
        "line 1, column 9: `version` must be an integer from 1 to 4294967295"
    );
}

#[test]
fn version_zero_is_rejected() {
    let migration_error =
        validate_config(ConfigFileKind::App, Path::new("koshi.kdl"), "version 0\n").unwrap_err();

    assert_eq!(
        migration_error,
        MigrationError::Invalid {
            config_path: "koshi.kdl".to_string(),
            validation_error_detail: "line 1, column 1: config schema version must be at least 1"
                .to_string(),
        }
    );
}

#[test]
fn bad_kdl_is_rejected_before_migration() {
    let migration_error = migrate_config_text(
        ConfigFileKind::App,
        Path::new("koshi.kdl"),
        "version 1\npane {",
    )
    .unwrap_err();

    assert_eq!(
        migration_error.to_string(),
        "config parse error in koshi.kdl: line 2, column 6: No closing '}' for child block"
    );
}

#[test]
fn field_partial_warning_is_a_validation_error() {
    let migration_error = validate_config(
        ConfigFileKind::App,
        Path::new("koshi.kdl"),
        "version 2\npane { min-col 2 }\n",
    )
    .unwrap_err();

    assert_eq!(
        migration_error,
        MigrationError::Invalid {
            config_path: "koshi.kdl".to_string(),
            validation_error_detail:
                "line 2, column 8: ignored unknown key `pane.min-col`; did you mean `pane.min-cols`?"
                    .to_string(),
        }
    );
}

#[test]
fn production_migration_keeps_a_field_partial_warning_in_the_migrated_file() {
    let migrated_config = migrate_config_text(
        ConfigFileKind::App,
        Path::new("koshi.kdl"),
        "version 1\npane { min-col 2 }\n",
    )
    .unwrap();

    assert_eq!(
        migrated_config,
        MigratedConfig {
            source_schema_version: 1,
            target_schema_version: 3,
            migrated_config_file: Some(ParsedConfigFile::parse(
                Path::new("koshi.kdl"),
                "version 3\npane { min-col 2 }\n".to_string()
            )),
        }
    );
}

#[test]
fn migration_runs_every_adjacent_step_in_order() {
    let config_schemas = [
        ConfigSchema {
            schema_version: 1,
            list_schema_problems: list_no_schema_problems,
            migrate_to_next_schema: Some(migrate_to_schema_two),
        },
        ConfigSchema {
            schema_version: 2,
            list_schema_problems: list_no_schema_problems,
            migrate_to_next_schema: Some(migrate_to_schema_three),
        },
        ConfigSchema {
            schema_version: 3,
            list_schema_problems: list_no_schema_problems,
            migrate_to_next_schema: None,
        },
    ];

    let migrated_config = migrate_text_with_registry(
        ConfigFileKind::App,
        Path::new("koshi.kdl"),
        "version 1\n",
        &config_schemas,
        3,
    )
    .unwrap();

    assert_eq!(migrated_config.source_schema_version, 1);
    assert_eq!(migrated_config.target_schema_version, 3);
    assert_eq!(
        migrated_config.migrated_config_file,
        Some(ParsedConfigFile::parse(
            Path::new("koshi.kdl"),
            "version 3\nstep-one #true\nstep-two #true\n".to_string()
        ))
    );
}

#[test]
fn missing_adjacent_step_stops_the_chain() {
    let config_schemas = [
        ConfigSchema {
            schema_version: 1,
            list_schema_problems: list_no_schema_problems,
            migrate_to_next_schema: None,
        },
        ConfigSchema {
            schema_version: 2,
            list_schema_problems: list_no_schema_problems,
            migrate_to_next_schema: None,
        },
    ];

    let migration_error = migrate_text_with_registry(
        ConfigFileKind::App,
        Path::new("koshi.kdl"),
        "version 1\n",
        &config_schemas,
        2,
    )
    .unwrap_err();

    assert_eq!(
        migration_error,
        MigrationError::MissingStep {
            from_schema_version: 1,
            to_schema_version: 2,
        }
    );
}

/// Reports `bad old field` for a file holding `bad-old-field`, and
/// `missing required version 2 field` for a version 2 file without
/// `required #true`.
fn list_test_migration_schema_problems(
    _config_file_kind: ConfigFileKind,
    _config_path: &Path,
    config_source_text: &str,
    config_document: &KdlDocument,
) -> Vec<String> {
    let schema_version = parse_schema_version_from_document(config_document, u32::MAX)
        .expect("the caller read this version before listing problems");
    let mut schema_problems = Vec::new();
    if config_source_text.contains("bad-old-field") {
        schema_problems.push("bad old field".to_string());
    }
    if schema_version == 2 && !config_source_text.contains("required #true") {
        schema_problems.push("missing required version 2 field".to_string());
    }
    schema_problems
}

#[test]
fn a_source_schema_problem_is_carried_through_migration() {
    fn migrate_to_schema_two_with_required_field(
        _config_file_kind: ConfigFileKind,
        _config_path: &Path,
        config_source_text: &str,
        _config_document: &KdlDocument,
    ) -> Result<String, MigrationError> {
        Ok(config_source_text.replacen("version 1", "version 2", 1) + "required #true\n")
    }
    let config_schemas = [
        ConfigSchema {
            schema_version: 1,
            list_schema_problems: list_test_migration_schema_problems,
            migrate_to_next_schema: Some(migrate_to_schema_two_with_required_field),
        },
        ConfigSchema {
            schema_version: 2,
            list_schema_problems: list_test_migration_schema_problems,
            migrate_to_next_schema: None,
        },
    ];

    let migrated_config = migrate_text_with_registry(
        ConfigFileKind::App,
        Path::new("koshi.kdl"),
        "version 1\nbad-old-field #true\n",
        &config_schemas,
        2,
    )
    .unwrap();

    assert_eq!(
        migrated_config,
        MigratedConfig {
            source_schema_version: 1,
            target_schema_version: 2,
            migrated_config_file: Some(ParsedConfigFile::parse(
                Path::new("koshi.kdl"),
                "version 2\nbad-old-field #true\nrequired #true\n".to_string()
            )),
        }
    );
}

#[test]
fn a_step_that_adds_a_problem_to_a_source_with_one_stops_the_chain() {
    let config_schemas = [
        ConfigSchema {
            schema_version: 1,
            list_schema_problems: list_test_migration_schema_problems,
            migrate_to_next_schema: Some(migrate_to_schema_two),
        },
        ConfigSchema {
            schema_version: 2,
            list_schema_problems: list_test_migration_schema_problems,
            migrate_to_next_schema: None,
        },
    ];

    let migration_error = migrate_text_with_registry(
        ConfigFileKind::App,
        Path::new("koshi.kdl"),
        "version 1\nbad-old-field #true\n",
        &config_schemas,
        2,
    )
    .unwrap_err();

    assert_eq!(
        migration_error,
        MigrationError::Invalid {
            config_path: "koshi.kdl".to_string(),
            validation_error_detail: "bad old field; missing required version 2 field".to_string(),
        }
    );
}

#[test]
fn bad_migrated_schema_stops_the_chain() {
    let config_schemas = [
        ConfigSchema {
            schema_version: 1,
            list_schema_problems: list_test_migration_schema_problems,
            migrate_to_next_schema: Some(migrate_to_schema_two),
        },
        ConfigSchema {
            schema_version: 2,
            list_schema_problems: list_test_migration_schema_problems,
            migrate_to_next_schema: None,
        },
    ];

    let migration_error = migrate_text_with_registry(
        ConfigFileKind::App,
        Path::new("koshi.kdl"),
        "version 1\n",
        &config_schemas,
        2,
    )
    .unwrap_err();

    assert_eq!(
        migration_error,
        MigrationError::Invalid {
            config_path: "koshi.kdl".to_string(),
            validation_error_detail: "missing required version 2 field".to_string(),
        }
    );
}

#[test]
fn a_registry_missing_a_supported_version_is_refused_before_any_work() {
    let config_schemas = [ConfigSchema {
        schema_version: 2,
        list_schema_problems: list_no_schema_problems,
        migrate_to_next_schema: None,
    }];

    let migration_error = migrate_text_with_registry(
        ConfigFileKind::App,
        Path::new("koshi.kdl"),
        "version 2\n",
        &config_schemas,
        2,
    )
    .unwrap_err();

    assert_eq!(
        migration_error,
        MigrationError::MissingSchema { schema_version: 1 }
    );
}

#[test]
fn a_step_landing_on_the_wrong_version_stops_the_chain() {
    // `migrate_to_schema_three` rewrites `version 2` to `version 3`, so running it on the
    // version 1 file leaves the version untouched at 1, not the required 2.
    let config_schemas = [
        ConfigSchema {
            schema_version: 1,
            list_schema_problems: list_no_schema_problems,
            migrate_to_next_schema: Some(migrate_to_schema_three),
        },
        ConfigSchema {
            schema_version: 2,
            list_schema_problems: list_no_schema_problems,
            migrate_to_next_schema: None,
        },
    ];

    let migration_error = migrate_text_with_registry(
        ConfigFileKind::App,
        Path::new("koshi.kdl"),
        "version 1\n",
        &config_schemas,
        2,
    )
    .unwrap_err();

    assert_eq!(
        migration_error,
        MigrationError::Version {
            config_path: "koshi.kdl".to_string(),
            version_error_detail: "migration from version 1 produced version 1, expected 2"
                .to_string(),
        }
    );
}

#[test]
fn schema_version_newer_than_supported_is_rejected() {
    let migration_error =
        migrate_config_text(ConfigFileKind::App, Path::new("koshi.kdl"), "version 4\n")
            .unwrap_err();

    assert_eq!(
        migration_error,
        MigrationError::Version {
            config_path: "koshi.kdl".to_string(),
            version_error_detail:
                "line 1, column 1: config schema version 4 is newer than this koshi supports (3)"
                    .to_string(),
        }
    );
}

#[test]
fn a_version_newer_than_the_registry_reads_is_refused_at_its_node() {
    let config_schemas = [
        ConfigSchema {
            schema_version: 1,
            list_schema_problems: list_no_schema_problems,
            migrate_to_next_schema: Some(migrate_to_schema_two),
        },
        ConfigSchema {
            schema_version: 2,
            list_schema_problems: list_no_schema_problems,
            migrate_to_next_schema: Some(migrate_to_schema_three),
        },
        ConfigSchema {
            schema_version: 3,
            list_schema_problems: list_no_schema_problems,
            migrate_to_next_schema: None,
        },
    ];

    let migration_error = migrate_text_with_registry(
        ConfigFileKind::App,
        Path::new("koshi.kdl"),
        "// settings\n  version 4\n",
        &config_schemas,
        3,
    )
    .unwrap_err();

    assert_eq!(
        migration_error.to_string(),
        "invalid config version in koshi.kdl: line 2, column 3: config schema version 4 is \
         newer than this koshi supports (3)"
    );
}

#[test]
fn validation_lists_every_problem_of_a_keybinding_file_with_no_version() {
    let migration_error = validate_config(
        ConfigFileKind::Keybinding,
        Path::new("keybinding.kdl"),
        "chord-timeout-ms 500\nmode \"normal\" { unbind \"<Tab>\" }\n",
    )
    .unwrap_err();

    assert_eq!(
        migration_error.to_string(),
        "invalid config file keybinding.kdl: line 1, column 1: keybinding file must declare \
         `version`; line 2, column 17: unknown key `unbind`; did you mean `bind`?"
    );
}

#[test]
fn an_older_valid_version_is_still_validated_against_its_own_schema() {
    let validated_config =
        validate_config(ConfigFileKind::App, Path::new("koshi.kdl"), "version 1\n").unwrap();

    assert_eq!(
        validated_config,
        ValidatedConfig {
            schema_version: 1,
            is_current: false,
        }
    );
}

#[test]
fn an_empty_file_declares_no_version() {
    assert_eq!(
        get_version_error_detail(""),
        "line 1, column 1: file must declare `version`"
    );
}

#[test]
fn a_valid_app_file_reports_the_version_it_declares() {
    let validated_config =
        validate_config(ConfigFileKind::App, Path::new("koshi.kdl"), "version 3\n").unwrap();

    assert_eq!(
        validated_config,
        ValidatedConfig {
            schema_version: 3,
            is_current: true,
        }
    );
}

#[test]
fn a_valid_keybinding_file_reports_the_version_it_declares() {
    let validated_config = validate_config(
        ConfigFileKind::Keybinding,
        Path::new("keybinding.kdl"),
        "version 3\nmode \"normal\" { bind \"<C-y>\" \"core:new-tab\" }\n",
    )
    .unwrap();

    assert_eq!(
        validated_config,
        ValidatedConfig {
            schema_version: 3,
            is_current: true,
        }
    );
}

#[test]
fn every_keybinding_schema_problem_lands_in_one_invalid_error() {
    let migration_error = validate_config(
        ConfigFileKind::Keybinding,
        Path::new("keybinding.kdl"),
        "version 2\nkeybindings { }\nmode \"normal\" { unbind \"<Tab>\" }\n",
    )
    .unwrap_err();

    assert_eq!(
        migration_error,
        MigrationError::Invalid {
            config_path: "keybinding.kdl".to_string(),
            validation_error_detail: "line 2, column 1: unknown key `keybindings`; did you mean \
                      `version`?; line 3, column 17: unknown key `unbind`; did you mean `bind`?"
                .to_string(),
        }
    );
}

#[test]
fn a_valid_profile_file_reports_the_version_it_declares() {
    let validated_config = validate_config(
        ConfigFileKind::Profile,
        Path::new("profile/dev.kdl"),
        "version 3\ntab { pane }\n",
    )
    .unwrap();

    assert_eq!(
        validated_config,
        ValidatedConfig {
            schema_version: 3,
            is_current: true,
        }
    );
}

#[test]
fn a_profile_schema_problem_becomes_an_invalid_error() {
    let migration_error = validate_config(
        ConfigFileKind::Profile,
        Path::new("profile/dev.kdl"),
        "version 2\n",
    )
    .unwrap_err();

    assert_eq!(
        migration_error,
        MigrationError::Invalid {
            config_path: "profile/dev.kdl".to_string(),
            validation_error_detail:
                "line 1, column 1: profile file must define at least one `tab`".to_string(),
        }
    );
}

#[test]
fn a_theme_warning_is_a_validation_error() {
    let migration_error = validate_config(
        ConfigFileKind::Theme,
        Path::new("themes/plain.kdl"),
        "version 2\ncolors { accent \"#ffffff\" }\ncolors { }\n",
    )
    .unwrap_err();

    assert_eq!(
        migration_error,
        MigrationError::Invalid {
            config_path: "themes/plain.kdl".to_string(),
            validation_error_detail: "line 3, column 1: ignored duplicate `colors` section"
                .to_string(),
        }
    );
}

#[test]
fn validation_names_a_newer_schema_version_against_the_running_schema() {
    let migration_error =
        validate_config(ConfigFileKind::App, Path::new("koshi.kdl"), "version 4\n").unwrap_err();

    assert_eq!(
        migration_error,
        MigrationError::Invalid {
            config_path: "koshi.kdl".to_string(),
            validation_error_detail:
                "line 1, column 1: config schema version 4 is newer than this koshi supports (3)"
                    .to_string(),
        }
    );
}

#[test]
fn schema_two_migration_renames_the_download_refusal_action() {
    let migrated_config = migrate_config_text(
        ConfigFileKind::Keybinding,
        Path::new("keybinding.kdl"),
        "version 2\nmode \"notification-center\" { bind \"x\" \"core:decline-selected-download\" }\n",
    )
    .unwrap();

    assert_eq!(
        migrated_config.migrated_config_file,
        Some(ParsedConfigFile::parse(
            Path::new("keybinding.kdl"),
            "version 3\nmode \"notification-center\" { bind \"x\" \"core:deny-selected-download\" }\n"
                .to_string()
        ))
    );
}

#[test]
fn schema_two_migration_renames_the_download_refusal_action_in_every_string_form() {
    let migrated_config = migrate_config_text(
        ConfigFileKind::Keybinding,
        Path::new("keybinding.kdl"),
        "version 2\nmode \"notification-center\" {\n    bind \"x\" #\"core:decline-selected-download\"#\n    bind \"y\" core:decline-selected-download\n    bind \"z\" (action)\"core:decline-selected-download\"\n}\n",
    )
    .unwrap();

    assert_eq!(
        migrated_config.migrated_config_file,
        Some(ParsedConfigFile::parse(
            Path::new("keybinding.kdl"),
            "version 3\nmode \"notification-center\" {\n    bind \"x\" \"core:deny-selected-download\"\n    bind \"y\" \"core:deny-selected-download\"\n    bind \"z\" (action)\"core:deny-selected-download\"\n}\n"
                .to_string()
        ))
    );
}

#[test]
fn schema_two_migration_keeps_the_download_refusal_name_outside_a_bind_action() {
    for (config_file_kind, file_name, source_text) in [
        (
            ConfigFileKind::Profile,
            "profile/work.kdl",
            "version 2\ntab { pane { env \"LABEL\" \"core:decline-selected-download\" } }\n",
        ),
        (
            ConfigFileKind::App,
            "koshi.kdl",
            "version 2\nmode \"normal\" { bind \"x\" \"core:decline-selected-download\" }\n",
        ),
        (
            ConfigFileKind::Keybinding,
            "keybinding.kdl",
            "version 2\n// bind \"x\" \"core:decline-selected-download\"\nmode \"normal\" {\n    /-bind \"y\" \"core:decline-selected-download\"\n    bind \"z\" \"core:quit\"\n}\n",
        ),
    ] {
        let migrated_config =
            migrate_config_text(config_file_kind, Path::new(file_name), source_text).unwrap();

        assert_eq!(
            migrated_config.migrated_config_file,
            Some(ParsedConfigFile::parse(
                Path::new(file_name),
                source_text.replacen("version 2", "version 3", 1)
            )),
            "{config_file_kind:?}"
        );
    }
}

#[test]
fn an_entry_value_span_starts_after_the_type_annotation() {
    let kdl_document: KdlDocument = "bind \"x\" (action)\"core:quit\"".parse().unwrap();
    let action_entry = &kdl_document.nodes()[0].entries()[1];

    assert_eq!(
        find_entry_value_span(action_entry),
        SourceSpan::new(17.into(), 11)
    );
}
