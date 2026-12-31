//! Reading the config files: at startup, and each time [`crate::config_watch`]
//! sees one change.
//!
//! Every loader reads the config directory its caller names. A process entry
//! resolves that directory through `koshi_paths::resolve_config_directory`
//! and passes it down; `None` reads no file and leaves every built-in
//! default in place. Reads the per-section files —
//! `koshi.kdl` (app settings), the color theme `koshi.kdl` names,
//! `keybinding.kdl` (key bindings) — parsing each into its override layer. The
//! runtime's reload transactions turn a parsed layer into live state.
//!
//! Themes are a folder, not a file: each one is a `themes/<name>.kdl`, and
//! `koshi.kdl`'s `theme "<name>"` line picks which. The name `default`, a
//! missing line, and a name whose file is absent all give koshi's built-in
//! colors.
//!
//! Each read gives a [`ConfigFileReading`] per file. A file that is absent
//! gives the built-in defaults. A file that exists and cannot be read or fails
//! to parse is refused: the layer that ran before the read stays, which is the
//! built-in defaults for a process that starts. `koshi.kdl` and the theme file are
//! field-partial: a single bad field is skipped and the rest of the file still
//! applies. `keybinding.kdl` is all-or-nothing: any parse error refuses the
//! whole file. [`load_keybinding_file`] reads and parses that file alone
//! and names why a file gives no layer. A conflict in a `keybinding.kdl` that
//! *parses* is caught where the viewer applies it, not here.
//!
//! [`load_app_config_file`] and [`read_viewer_config_files`] write no
//! log line of their own. They run before the tracing subscriber is installed,
//! and return each skip reason as a string the caller replays once tracing is
//! up.

use std::cell::Cell;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::{Arc, Mutex, PoisonError};

use koshi_config::app_config::{parse_app_config, AppConfigFile};
use koshi_config::error::ConfigError;
use koshi_config::keybinding::{parse_keybindings, KeybindingParseError};
use koshi_config::layer::{
    merge_client, merge_server, ConfigFileReading, PartialKeybindingsConfig, PartialKoshiConfig,
    PartialThemeConfig, ViewerConfigReading,
};
use koshi_config::parser::ParsedConfigFile;
use koshi_config::profile::{parse_profile, ProfileError};
use koshi_config::theme::parse_theme;
use koshi_config::types::{ClientConfig, RemoteServerConfig, ServerConfig, DEFAULT_THEME_NAME};
use koshi_core::text::sanitize_reported_text;
use koshi_ipc::router::RemoteListenSetting;
use koshi_layout::template::ProfileTemplate;
use koshi_observability::logging::{LogFileOwner, LoggingParameters};
#[cfg(unix)]
use koshi_runtime::ipc_server::{OtherUsers, OtherUsersSetting};

use crate::error::CliError;
use crate::remote_client::{wait_for_file_lock, STORE_LOCK_TIMEOUT_DURATION};

#[cfg(test)]
mod tests;

/// The name of the app-settings file in the config directory.
pub const APP_CONFIG_FILE_NAME: &str = "koshi.kdl";

/// The name of the key-bindings file in the config directory.
pub const KEYBINDING_FILE_NAME: &str = "keybinding.kdl";

/// `koshi.kdl` as one read of it left it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LoadedAppConfig {
    /// What the read found.
    pub app_config_outcome: AppConfigOutcome,
    /// One warning per skip, in file order, such as ``<path>: line 2, column
    /// 1: ignored unknown key `frobnicate`; did you mean `update`?``.
    pub config_warnings: Vec<String>,
}

/// What one read of `koshi.kdl` found.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum AppConfigOutcome {
    /// No file was read: no config directory is known, or the file is absent.
    #[default]
    Absent,
    /// The file exists and cannot be read, such as for a permission error or
    /// for bytes that are not UTF-8.
    Unreadable {
        /// The read error, such as `Permission denied (os error 13)`.
        read_error_text: String,
    },
    /// The text was read and does not parse.
    Refused {
        /// Why [`ParsedConfigFile::parse_app_config`] refused the text: the
        /// KDL error, or every problem of the file in file order.
        config_error: ConfigError,
    },
    /// The text parsed.
    Parsed {
        /// What [`ParsedConfigFile::parse_app_config`] gave: the schema
        /// version, the settings the file overrides, the theme name, and the
        /// warnings, each without the file path.
        app_config_file: Box<AppConfigFile>,
    },
}

impl LoadedAppConfig {
    /// What this read of `koshi.kdl` gives the process that reads it, the
    /// theme name of a file that parsed, and the warnings the read produced,
    /// in file order. [`AppConfigOutcome::Unreadable`] and
    /// [`AppConfigOutcome::Refused`] give [`ConfigFileReading::Refused`].
    #[must_use]
    pub fn into_app_config_reading(
        self,
    ) -> (
        ConfigFileReading<PartialKoshiConfig>,
        Option<String>,
        Vec<String>,
    ) {
        let (app_config_reading, theme_name) = match self.app_config_outcome {
            AppConfigOutcome::Parsed { app_config_file } => (
                ConfigFileReading::Parsed(app_config_file.layer),
                app_config_file.theme_name,
            ),
            AppConfigOutcome::Absent => (ConfigFileReading::Absent, None),
            AppConfigOutcome::Unreadable { .. } | AppConfigOutcome::Refused { .. } => {
                (ConfigFileReading::Refused, None)
            }
        };
        (app_config_reading, theme_name, self.config_warnings)
    }

    /// The layer of a `koshi.kdl` that parsed. `None` for one that was not
    /// read or does not parse.
    #[must_use]
    pub fn find_app_config_layer(&self) -> Option<&PartialKoshiConfig> {
        match &self.app_config_outcome {
            AppConfigOutcome::Parsed { app_config_file } => Some(&app_config_file.layer),
            AppConfigOutcome::Absent
            | AppConfigOutcome::Unreadable { .. }
            | AppConfigOutcome::Refused { .. } => None,
        }
    }

    /// [`find_app_config_layer`](Self::find_app_config_layer), taking the
    /// layer out.
    #[must_use]
    pub fn into_app_config_layer(self) -> Option<PartialKoshiConfig> {
        match self.app_config_outcome {
            AppConfigOutcome::Parsed { app_config_file } => Some(app_config_file.layer),
            AppConfigOutcome::Absent
            | AppConfigOutcome::Unreadable { .. }
            | AppConfigOutcome::Refused { .. } => None,
        }
    }

    /// [`into_app_config_layer`](Self::into_app_config_layer), and the
    /// warnings the read produced, in file order.
    #[must_use]
    pub fn into_app_config_layer_and_warnings(
        mut self,
    ) -> (Option<PartialKoshiConfig>, Vec<String>) {
        let config_warnings = std::mem::take(&mut self.config_warnings);
        (self.into_app_config_layer(), config_warnings)
    }

    /// What the `remote-listen` line of this `koshi.kdl` says. The first
    /// `remote-listen` line decides, as in every read of `koshi.kdl`.
    ///
    /// The `config_error` of [`RemoteListenSetting::Invalid`] is cut and
    /// filtered as [`sanitize_reported_text`] states.
    ///
    /// Example: the line `remote-listen "desk:7654"` gives `Invalid` with ``Its
    /// `remote-listen` line is not valid: `desk:7654` is not an IP address and
    /// port, such as `192.0.2.20:7654`. Fix or delete that line.``.
    #[must_use]
    pub fn get_remote_listen_setting(&self) -> RemoteListenSetting {
        let config_error = match &self.app_config_outcome {
            AppConfigOutcome::Absent => return RemoteListenSetting::Unset,
            AppConfigOutcome::Unreadable { read_error_text } => {
                format!("it cannot be read: {read_error_text}")
            }
            AppConfigOutcome::Refused { config_error } => {
                format!("it is not valid: {config_error}")
            }
            AppConfigOutcome::Parsed { app_config_file } => {
                if let Some(listen_address) = app_config_file.layer.remote_listen_address.flatten()
                {
                    return RemoteListenSetting::Address(listen_address);
                }
                let Some(remote_listen_error) = &app_config_file.remote_listen_error else {
                    return RemoteListenSetting::Unset;
                };
                format!(
                    "Its `remote-listen` line is not valid: {remote_listen_error}. Fix or delete that line."
                )
            }
        };
        RemoteListenSetting::Invalid {
            config_error: sanitize_reported_text(&config_error),
        }
    }
}

/// Read and parse `koshi.kdl` in `config_directory`. A file that is absent
/// gives [`AppConfigOutcome::Absent`] and no warning. A file that cannot be
/// read gives [`AppConfigOutcome::Unreadable`] and the warning `could not read
/// config file <path>: <read error>`. Text that is read is parsed once and
/// gives what [`build_loaded_app_config`] states. A `config_directory` of
/// `None` reads nothing and gives [`AppConfigOutcome::Absent`] and the one
/// warning `"No config directory found. koshi uses the built-in defaults."`.
#[must_use]
pub fn load_app_config_file(config_directory: Option<&Path>) -> LoadedAppConfig {
    load_app_config_file_for_migration(config_directory).0
}

/// [`load_app_config_file`], and the [`ParsedConfigFile`] the
/// [`LoadedAppConfig`] was built from: the text read with its KDL document.
/// The [`ParsedConfigFile`] is `None` when no text was read: no
/// `config_directory`, and a file that is absent or cannot be read.
#[must_use]
pub fn load_app_config_file_for_migration(
    config_directory: Option<&Path>,
) -> (LoadedAppConfig, Option<ParsedConfigFile>) {
    match config_directory {
        Some(config_directory) => load_app_config_at(&config_directory.join(APP_CONFIG_FILE_NAME)),
        None => (
            LoadedAppConfig {
                app_config_outcome: AppConfigOutcome::Absent,
                config_warnings: vec![
                    "No config directory found. koshi uses the built-in defaults.".to_string(),
                ],
            },
            None,
        ),
    }
}

/// Read and parse the `koshi.kdl` at `app_config_path`, as
/// [`load_app_config_file_for_migration`] states for a file it finds.
fn load_app_config_at(app_config_path: &Path) -> (LoadedAppConfig, Option<ParsedConfigFile>) {
    match read_config_file(app_config_path) {
        Ok(Some(app_config_source_text)) => {
            let app_config_file = ParsedConfigFile::parse(app_config_path, app_config_source_text);
            (
                build_loaded_app_config(&app_config_file),
                Some(app_config_file),
            )
        }
        Ok(None) => (LoadedAppConfig::default(), None),
        Err(read_error) => (
            LoadedAppConfig {
                app_config_outcome: AppConfigOutcome::Unreadable {
                    read_error_text: read_error.to_string(),
                },
                config_warnings: vec![format_config_read_warning(app_config_path, &read_error)],
            },
            None,
        ),
    }
}

/// The [`LoadedAppConfig`] of `app_config_file`, a `koshi.kdl` read and
/// parsed once. Reads the KDL document `app_config_file` holds and runs no
/// KDL parse.
///
/// A file that parses gives [`AppConfigOutcome::Parsed`] and one warning per
/// field-partial skip, prefixed with the file's path. A file that does not
/// parse (bad syntax, unknown version, bad `update`) gives
/// [`AppConfigOutcome::Refused`] and the one warning
/// `koshi.kdl not applied (<path>): <problems>`, where
/// `<problems>` is every problem of the file in file order, joined by `; `.
/// Both outcomes keep what [`ParsedConfigFile::parse_app_config`] gives.
#[must_use]
pub fn build_loaded_app_config(app_config_file: &ParsedConfigFile) -> LoadedAppConfig {
    let app_config_path = app_config_file.get_config_path();
    match app_config_file.parse_app_config() {
        Ok(app_config_file) => {
            let mut config_warnings = Vec::new();
            append_config_field_warnings(
                app_config_path,
                &app_config_file.parse_warnings,
                &mut config_warnings,
            );
            LoadedAppConfig {
                app_config_outcome: AppConfigOutcome::Parsed {
                    app_config_file: Box::new(app_config_file),
                },
                config_warnings,
            }
        }
        Err(config_error) => {
            let config_warnings = vec![format!(
                "koshi.kdl not applied ({}): {config_error}",
                app_config_path.display()
            )];
            LoadedAppConfig {
                app_config_outcome: AppConfigOutcome::Refused { config_error },
                config_warnings,
            }
        }
    }
}

/// Read the viewer's config files in `config_directory`, on
/// `loaded_app_config`, the `koshi.kdl` already read from it: the theme the
/// read selects, then `keybinding.kdl`.
///
/// `running_theme_name` is the theme name the viewer runs on, and the read
/// selects it when `loaded_app_config` is refused. A viewer that starts
/// passes `None`.
///
/// A file that exists and cannot be read or does not parse gives
/// [`ConfigFileReading::Refused`] and one warning. The caller replays the
/// warnings through the log once the tracing subscriber is up. A
/// `config_directory` of `None` reads no theme and no `keybinding.kdl`.
#[must_use]
pub fn read_viewer_config_files(
    config_directory: Option<&Path>,
    loaded_app_config: LoadedAppConfig,
    running_theme_name: Option<String>,
) -> ViewerConfigReading {
    let (app_config_reading, parsed_theme_name, mut config_warnings) =
        loaded_app_config.into_app_config_reading();
    let selected_theme_name = match app_config_reading {
        ConfigFileReading::Parsed(_) => parsed_theme_name,
        ConfigFileReading::Absent => None,
        ConfigFileReading::Refused => running_theme_name,
    };
    let Some(config_directory) = config_directory else {
        return ViewerConfigReading {
            app_config_reading,
            selected_theme_name,
            config_warnings,
            ..ViewerConfigReading::default()
        };
    };
    let theme_config_reading = read_theme_file(
        config_directory,
        selected_theme_name.as_deref(),
        &mut config_warnings,
    );
    let keybindings_config_reading = read_keybinding_file(
        &config_directory.join(KEYBINDING_FILE_NAME),
        &mut config_warnings,
    );
    ViewerConfigReading {
        app_config_reading,
        selected_theme_name,
        theme_config_reading,
        keybindings_config_reading,
        config_warnings,
    }
}

/// The paths of the files a viewer that runs on `selected_theme_name` reads
/// in `config_directory`: `koshi.kdl`, `keybinding.kdl`, then
/// `themes/<selected_theme_name>.kdl` when `read_theme_file` reads that
/// file.
#[must_use]
pub fn list_viewer_config_file_paths(
    config_directory: &Path,
    selected_theme_name: Option<&str>,
) -> Vec<PathBuf> {
    let mut config_file_paths = vec![
        config_directory.join(APP_CONFIG_FILE_NAME),
        config_directory.join(KEYBINDING_FILE_NAME),
    ];
    if let Some(theme_name) = selected_theme_name {
        if theme_name != DEFAULT_THEME_NAME && is_plain_file_name(theme_name) {
            config_file_paths.push(resolve_theme_file_path(config_directory, theme_name));
        }
    }
    config_file_paths
}

/// The path of the theme `theme_name` names: `themes/<theme_name>.kdl` under
/// `config_directory`.
fn resolve_theme_file_path(config_directory: &Path, theme_name: &str) -> PathBuf {
    config_directory
        .join("themes")
        .join(format!("{theme_name}.kdl"))
}

/// The tracing subscriber's settings for the process `log_file_owner` names:
/// `app_config_layer`'s `logging` section over the built-in defaults. The
/// router, the session server, every client attached to a session, and on
/// Windows the process holding a session's panes build their parameters here.
/// One session's lines all land in one file, and the router's in another.
/// `max-log-file-size-in-mb 4` gives a `max_log_file_size_bytes` of 4194304.
#[must_use]
pub fn build_logging_parameters(
    app_config_layer: Option<&PartialKoshiConfig>,
    log_file_owner: LogFileOwner,
) -> LoggingParameters {
    let logging_config = app_config_layer
        .map(PartialKoshiConfig::get_logging_config)
        .unwrap_or_default();
    LoggingParameters {
        is_enabled: logging_config.is_enabled,
        log_level: logging_config.log_level,
        log_format: logging_config.log_format,
        log_file_owner,
        max_log_file_size_bytes: u64::from(logging_config.max_log_file_size_in_mb) * 1024 * 1024,
    }
}

/// What the session's control socket needs to serve the other users of this
/// machine, or `None` when only the user who started the session may reach it.
///
/// `is_other_user_access_forced` is the `--allow-other-users` flag: `true`
/// serves them whatever `koshi.kdl` says, and `false` leaves the answer to
/// that file's `allow-other-users`.
///
/// A forced switch stays on for the session's whole life. A switch left to the
/// file is read again from `koshi.kdl` in `config_directory` on every request
/// from another user: an `allow-other-users` turned off after the session
/// started closes the connections it had admitted. The file is parsed again
/// only when its text differs from the text read last.
///
/// The socket's directory is `koshi.kdl`'s `shared-sessions-dir` when it names
/// one, and `/tmp/koshi` otherwise.
#[cfg(unix)]
#[must_use]
pub fn resolve_other_users_policy(
    app_config_layer: Option<&PartialKoshiConfig>,
    is_other_user_access_forced: bool,
    config_directory: Option<&Path>,
) -> Option<OtherUsers> {
    let server_config = resolve_server_config(app_config_layer);
    if !is_other_user_access_forced && !server_config.should_allow_other_users {
        return None;
    }
    let shared_sessions_directory = resolve_shared_sessions_directory(&server_config);
    let other_user_access_check: OtherUsersSetting = if is_other_user_access_forced {
        Arc::new(|| true)
    } else {
        let config_path =
            config_directory.map(|config_directory| config_directory.join(APP_CONFIG_FILE_NAME));
        let last_access_answer = Mutex::new(None);
        Arc::new(move || {
            config_path.as_deref().is_some_and(|config_path| {
                is_other_user_access_allowed(config_path, &last_access_answer)
            })
        })
    };
    Some(OtherUsers {
        shared_directory: shared_sessions_directory,
        is_enabled: other_user_access_check,
    })
}

/// The machine-wide directory the sessions of one user are advertised in:
/// `server_config`'s `shared-sessions-dir` when it names one, and `/tmp/koshi`
/// otherwise.
///
/// The session server creates its socket here, and a `koshi` command looks
/// here for the sessions the other local users started.
#[cfg(unix)]
#[must_use]
pub fn resolve_shared_sessions_directory(server_config: &ServerConfig) -> PathBuf {
    server_config
        .shared_sessions_directory
        .clone()
        .unwrap_or_else(koshi_paths::resolve_shared_sessions_directory)
}

/// The `server` settings the `koshi.kdl` at `app_config_path` carries right
/// now, folded onto the built-in defaults. Reads and parses the file on each
/// call. A file that is absent, unreadable, or unparseable gives the built-in
/// defaults. Warnings are dropped.
///
/// Example: a file holding `remote-listen "127.0.0.1:7654"` gives a config
/// whose `remote_listen_address` is `127.0.0.1:7654`.
#[must_use]
pub fn load_server_config_file(app_config_path: &Path) -> ServerConfig {
    merge_server(
        ServerConfig::default(),
        load_app_config_at(app_config_path)
            .0
            .into_app_config_layer()
            .into_iter()
            .collect(),
    )
}

/// What the `remote-listen` line of the `koshi.kdl` at `app_config_path` says
/// right now, as [`LoadedAppConfig::get_remote_listen_setting`] states. Reads and
/// parses the file on each call.
#[must_use]
pub fn load_remote_listen_setting(app_config_path: &Path) -> RemoteListenSetting {
    load_app_config_at(app_config_path)
        .0
        .get_remote_listen_setting()
}

/// The `allow-other-users` answer for one text of `koshi.kdl`.
#[cfg(unix)]
struct OtherUserAccessAnswer {
    /// The file's text, or `None` when the file was absent or unreadable.
    config_source_text: Option<String>,
    /// Whether that text turns `allow-other-users` on.
    is_allowed: bool,
}

/// Whether `koshi.kdl` at `config_path` carries `allow-other-users` right now.
///
/// The file is read on each call. It is parsed only when its text differs
/// from the text `last_access_answer` holds, which then holds the new text and
/// its answer. A file that is absent, unreadable or not valid gives `false`.
#[cfg(unix)]
fn is_other_user_access_allowed(
    config_path: &Path,
    last_access_answer: &Mutex<Option<OtherUserAccessAnswer>>,
) -> bool {
    let config_source_text = read_config_file(config_path).unwrap_or(None);
    let mut last_access_answer = last_access_answer
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(access_answer) = last_access_answer.as_ref() {
        if access_answer.config_source_text == config_source_text {
            return access_answer.is_allowed;
        }
    }
    let app_config_layer = config_source_text
        .as_deref()
        .and_then(|config_source_text| {
            parse_app_config(config_path, config_source_text)
                .ok()
                .map(|app_config_file| app_config_file.layer)
        });
    let is_allowed = merge_server(
        ServerConfig::default(),
        app_config_layer.into_iter().collect(),
    )
    .should_allow_other_users;
    *last_access_answer = Some(OtherUserAccessAnswer {
        config_source_text,
        is_allowed,
    });
    is_allowed
}

/// The server settings `app_config_layer` gives, folded onto the built-in
/// defaults. `None` gives [`ServerConfig::default`]. Example: a layer that sets
/// `remote-listen "127.0.0.1:7654"` gives `remote_listen_address`
/// `127.0.0.1:7654`, with every other field at its default.
#[must_use]
pub fn resolve_server_config(app_config_layer: Option<&PartialKoshiConfig>) -> ServerConfig {
    merge_server(
        ServerConfig::default(),
        app_config_layer.cloned().into_iter().collect(),
    )
}

/// The machine-wide directory holding the sessions other local users started,
/// as [`compute_shared_sessions_base_directory`] gives it for the `koshi.kdl`
/// layer `app_config_layer` folded onto the built-in defaults. A layer of
/// `None` gives `None`.
#[must_use]
pub fn resolve_shared_sessions_base_directory_for_layer(
    app_config_layer: Option<&PartialKoshiConfig>,
) -> Option<PathBuf> {
    compute_shared_sessions_base_directory(&resolve_server_config(app_config_layer))
}

/// The `file-transfer.upload-cleanup-days` of `loaded_app_config`: the days
/// a finished upload stays, or `None` to keep every finished upload.
///
/// - A file that parsed gives its value folded onto the built-in defaults: a
///   file with no such key gives `Some(30)`, and `upload-cleanup-days #false`
///   gives `None`.
/// - An absent file gives the built-in `Some(30)`.
/// - A file that cannot be read or does not parse gives `None`.
#[must_use]
pub fn resolve_upload_cleanup_days(loaded_app_config: &LoadedAppConfig) -> Option<u32> {
    match &loaded_app_config.app_config_outcome {
        AppConfigOutcome::Absent | AppConfigOutcome::Parsed { .. } => {
            resolve_server_config(loaded_app_config.find_app_config_layer()).upload_cleanup_days
        }
        AppConfigOutcome::Unreadable { .. } | AppConfigOutcome::Refused { .. } => None,
    }
}

/// The machine-wide directory holding the sessions other local users started,
/// as [`compute_shared_sessions_base_directory`] gives it for `koshi.kdl` in
/// `config_directory`. A `config_directory` of `None` gives `None`.
///
/// `koshi.kdl` is read again on each call, so the answer is the one the file
/// holds at this moment.
#[must_use]
pub fn find_shared_sessions_base_directory(config_directory: Option<&Path>) -> Option<PathBuf> {
    let config_directory = config_directory?;
    compute_shared_sessions_base_directory(&load_server_config_file(
        &config_directory.join(APP_CONFIG_FILE_NAME),
    ))
}

/// The machine-wide directory holding the sessions other local users started,
/// as `resolve_shared_sessions_directory` names it, while `server_config`
/// has `allow-other-users` on. `None` while it is off, and always `None` on
/// Windows, where `allow-other-users` and `shared-sessions-dir` have no effect.
///
/// Example: `allow-other-users #true` with no `shared-sessions-dir` gives
/// `Some("/tmp/koshi")` on Linux and macOS, and `None` on Windows.
#[must_use]
pub fn compute_shared_sessions_base_directory(server_config: &ServerConfig) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        server_config
            .should_allow_other_users
            .then(|| resolve_shared_sessions_directory(server_config))
    }
    #[cfg(windows)]
    {
        let _ = server_config;
        None
    }
}

/// Records `koshi.kdl`'s top-level `allow-beta-features` on the beta gate that
/// every `#[beta_feature]` entry point reads.
pub fn apply_beta_gate(app_config_layer: Option<PartialKoshiConfig>) {
    let server_config = merge_server(
        ServerConfig::default(),
        app_config_layer.into_iter().collect(),
    );
    koshi_beta::set_beta_features_allowed(server_config.should_allow_beta_features);
}

/// This viewer's settings: `app_config_layer` folded onto the built-in
/// defaults. `None` gives [`ClientConfig::default`]. Example: a layer that sets
/// `image-support #false` gives `supports_image_protocols` `false`, with every
/// other field at its default. The CLI folds the same sections: a
/// pane-opening verb given no `--direction` splits toward
/// `layout.new_pane_direction`, which is
/// [`Direction::Right`](koshi_core::geometry::Direction::Right) with no
/// `koshi.kdl`.
#[must_use]
pub fn resolve_client_config(app_config_layer: Option<PartialKoshiConfig>) -> ClientConfig {
    merge_client(
        ClientConfig::default(),
        app_config_layer.into_iter().collect(),
    )
}

/// The text of the config file at `config_path`, through a symbolic link to
/// it. The type is checked on the opened file, and a FIFO is refused with no
/// wait for a writer.
///
/// # Errors
/// `expected a regular file`, with [`io::ErrorKind::InvalidInput`], for a
/// folder, a FIFO and a device. [`io::ErrorKind::NotFound`] for a path or a
/// link that names no file. Else the open or read error, such as for a
/// permission error or for bytes that are not UTF-8.
pub fn load_config_text(config_path: &Path) -> io::Result<String> {
    let build_file_type_error =
        || io::Error::new(io::ErrorKind::InvalidInput, "expected a regular file");
    // Windows refuses to open a folder with a permission error.
    if cfg!(windows) && !fs::metadata(config_path)?.is_file() {
        return Err(build_file_type_error());
    }
    let config_file = open_config_file(config_path)?;
    if !config_file.metadata()?.is_file() {
        return Err(build_file_type_error());
    }
    io::read_to_string(config_file)
}

/// Open `config_path` for reading, with no wait for the writer of a FIFO.
///
/// The open uses `O_NONBLOCK`. A regular file that another program holds a
/// lease on answers that with [`io::ErrorKind::WouldBlock`], and is opened
/// again with a wait for the lease.
#[cfg(unix)]
fn open_config_file(config_path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    let open_result = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(config_path);
    match open_result {
        Err(open_error) if open_error.kind() == io::ErrorKind::WouldBlock => {
            fs::File::open(config_path)
        }
        open_result => open_result,
    }
}

/// Open `config_path` for reading.
#[cfg(windows)]
fn open_config_file(config_path: &Path) -> io::Result<fs::File> {
    fs::File::open(config_path)
}

/// The file's text, or `Ok(None)` when the file is absent.
///
/// # Errors
/// The error [`load_config_text`] gives for a path that exists.
fn read_config_file(config_path: &Path) -> io::Result<Option<String>> {
    match load_config_text(config_path) {
        Ok(config_source_text) => Ok(Some(config_source_text)),
        Err(read_error) if read_error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(read_error) => Err(read_error),
    }
}

/// The warning for a config file that exists and cannot be read:
/// `could not read config file <path>: <read error>`.
fn format_config_read_warning(config_path: &Path, read_error: &io::Error) -> String {
    format!(
        "could not read config file {}: {read_error}",
        config_path.display()
    )
}

/// Read the theme `theme_name` selects, `themes/<theme_name>.kdl` under
/// `config_directory`, into its color layer, naming the layer after the file
/// it came from and recording every field-partial skip.
///
/// - `None` and [`DEFAULT_THEME_NAME`] give [`ConfigFileReading::Absent`]
///   and no warning.
/// - A name that is not a plain file name, and a file that is absent, give
///   [`ConfigFileReading::Absent`] and one warning that ends in `; using the
///   default theme`. Example — `theme "../../x"` gives `theme name \`../../x\`
///   must be a plain name; using the default theme`.
/// - A file that cannot be read gives [`ConfigFileReading::Refused`] and the
///   warning `theme \`<name>\` could not be read (<path>): <read error>`.
/// - A file that fails to parse gives [`ConfigFileReading::Refused`] and the
///   warning `theme \`<name>\` not applied (<path>): <problems>`, which names
///   every problem of the file in file order, joined by `; `.
fn read_theme_file(
    config_directory: &Path,
    theme_name: Option<&str>,
    config_warnings: &mut Vec<String>,
) -> ConfigFileReading<PartialThemeConfig> {
    let Some(theme_name) = theme_name else {
        return ConfigFileReading::Absent;
    };
    if theme_name == DEFAULT_THEME_NAME {
        return ConfigFileReading::Absent;
    }
    // A theme name is a single file stem under `themes/`, held to the same
    // rule as a profile name: `theme "../../secret"` stops here, before any
    // file is opened.
    if !is_plain_file_name(theme_name) {
        config_warnings.push(format!(
            "Theme name `{theme_name}` must be a plain name. koshi uses the {DEFAULT_THEME_NAME} theme."
        ));
        return ConfigFileReading::Absent;
    }
    let theme_path = resolve_theme_file_path(config_directory, theme_name);
    // One read: an absent file and an unreadable one give different warnings.
    let theme_source_text = match load_config_text(&theme_path) {
        Ok(theme_source_text) => theme_source_text,
        Err(read_error) if read_error.kind() == io::ErrorKind::NotFound => {
            config_warnings.push(format!(
                "Theme `{theme_name}` was not found at {}. koshi uses the {DEFAULT_THEME_NAME} theme.",
                theme_path.display()
            ));
            return ConfigFileReading::Absent;
        }
        Err(read_error) => {
            config_warnings.push(format!(
                "theme `{theme_name}` could not be read ({}): {read_error}",
                theme_path.display()
            ));
            return ConfigFileReading::Refused;
        }
    };
    match parse_theme(&theme_path, &theme_source_text) {
        Ok((mut theme_config_layer, field_warnings)) => {
            append_config_field_warnings(&theme_path, &field_warnings, config_warnings);
            // The file carries no name of its own. The layer takes the `name`
            // that selected it.
            theme_config_layer.theme_name = Some(theme_name.to_string());
            ConfigFileReading::Parsed(theme_config_layer)
        }
        Err(parse_error) => {
            config_warnings.push(format!(
                "theme `{theme_name}` not applied ({}): {parse_error}",
                theme_path.display()
            ));
            ConfigFileReading::Refused
        }
    }
}

/// Why a `keybinding.kdl` that exists gives no keybinding layer.
#[derive(Debug)]
pub enum KeybindingFileError {
    /// The file exists and cannot be read, such as for a permission error or
    /// for bytes that are not UTF-8.
    Unreadable(io::Error),
    /// The file does not parse. Any parse error refuses the whole file.
    Unparseable(KeybindingParseError),
}

/// Read and parse the `keybinding.kdl` at `keybinding_file_path`
/// all-or-nothing. Returns `Ok(None)` when the file is absent.
///
/// # Errors
/// [`KeybindingFileError::Unreadable`] when the file exists and cannot be
/// read; [`KeybindingFileError::Unparseable`] when it does not parse.
pub fn load_keybinding_file(
    keybinding_file_path: &Path,
) -> Result<Option<PartialKeybindingsConfig>, KeybindingFileError> {
    let keybinding_source_text = match read_config_file(keybinding_file_path) {
        Ok(Some(keybinding_source_text)) => keybinding_source_text,
        Ok(None) => return Ok(None),
        Err(read_error) => return Err(KeybindingFileError::Unreadable(read_error)),
    };
    parse_keybindings(keybinding_file_path, &keybinding_source_text)
        .map(Some)
        .map_err(KeybindingFileError::Unparseable)
}

/// Read the `keybinding.kdl` at `config_path` all-or-nothing
/// ([`load_keybinding_file`]).
///
/// An absent file gives [`ConfigFileReading::Absent`]. A file that cannot be
/// read or does not parse gives [`ConfigFileReading::Refused`] and one
/// warning in `config_warnings`. The warning for a file that does not parse
/// names every problem with its line and column, joined by `; `, such as
/// ``keybinding.kdl not applied (<path>): line 2, column 1: unknown key
/// \`unlock_alternative\`; did you mean \`unlock-alternative\`?``.
fn read_keybinding_file(
    config_path: &Path,
    config_warnings: &mut Vec<String>,
) -> ConfigFileReading<PartialKeybindingsConfig> {
    match load_keybinding_file(config_path) {
        Ok(Some(keybindings_config_layer)) => ConfigFileReading::Parsed(keybindings_config_layer),
        Ok(None) => ConfigFileReading::Absent,
        Err(KeybindingFileError::Unreadable(read_error)) => {
            config_warnings.push(format_config_read_warning(config_path, &read_error));
            ConfigFileReading::Refused
        }
        Err(KeybindingFileError::Unparseable(parse_error)) => {
            config_warnings.push(format!(
                "keybinding.kdl not applied ({}): {}",
                config_path.display(),
                parse_error.list_problem_messages().join("; ")
            ));
            ConfigFileReading::Refused
        }
    }
}

/// Appends each field-partial skip from a parsed file to `config_warnings`,
/// prefixed with the file it came from, such as ``<path>: line 2, column 1:
/// ignored unknown key `frobnicate`; did you mean `update`?``.
fn append_config_field_warnings(
    config_path: &Path,
    field_warnings: &[String],
    config_warnings: &mut Vec<String>,
) {
    for field_warning in field_warnings {
        config_warnings.push(format!("{}: {field_warning}", config_path.display()));
    }
}

/// One read of `profile/<profile_name>.kdl`, as [`load_profile_file`] gives
/// it.
#[derive(Debug)]
pub struct LoadedProfile {
    /// The name `--profile` gave, such as `work`.
    pub profile_name: String,
    /// What the read found.
    pub profile_outcome: ProfileOutcome,
}

/// What one read of a profile file found.
#[derive(Debug)]
pub enum ProfileOutcome {
    /// The profile name is not a plain file name, such as `../secret`. No file
    /// was read.
    NotPlainName,
    /// No file is at `profile_path`.
    Absent {
        /// The path read: `<config directory>/profile/<profile_name>.kdl`.
        profile_path: PathBuf,
    },
    /// The file at `profile_path` exists and cannot be read, such as for a
    /// permission error or for bytes that are not UTF-8.
    Unreadable {
        /// The path read.
        profile_path: PathBuf,
        /// The read error.
        read_error: io::Error,
    },
    /// The text was read and does not parse. Profiles are all-or-nothing: any
    /// schema violation refuses the whole file.
    Refused {
        /// The path read.
        profile_path: PathBuf,
        /// Why [`parse_profile`] refused the text.
        profile_error: ProfileError,
    },
    /// The text parsed.
    Parsed {
        /// The tabs and panes the profile opens.
        profile_template: ProfileTemplate,
    },
}

/// Read and parse `profile/<profile_name>.kdl` from `config_directory`.
/// Writes no log line: [`resolve_profile_template`] writes the line for a
/// profile that gives no template.
///
/// A `profile_name` that is not a plain file name gives
/// [`ProfileOutcome::NotPlainName`] and opens no file. When
/// `parsed_config_files` holds the file at the profile's path, the profile is
/// read from that parse, and the file is not read again. Every other profile
/// is read from disk: a file that is absent gives [`ProfileOutcome::Absent`],
/// and one that cannot be read gives [`ProfileOutcome::Unreadable`]. Text
/// that parses gives [`ProfileOutcome::Parsed`], and text that does not gives
/// [`ProfileOutcome::Refused`].
#[must_use]
pub fn load_profile_file(
    config_directory: &Path,
    profile_name: &str,
    parsed_config_files: &[ParsedConfigFile],
) -> LoadedProfile {
    // A profile name is a single file stem under `profile/`. An absolute path,
    // a `..`, or an embedded separator is refused: `--profile ../secret` and
    // `--profile /etc/x` both stop here, before any file is opened.
    let profile_outcome = if is_plain_file_name(profile_name) {
        let profile_path = config_directory
            .join("profile")
            .join(format!("{profile_name}.kdl"));
        let parsed_profile_file = parsed_config_files
            .iter()
            .find(|parsed_config_file| parsed_config_file.get_config_path() == profile_path);
        match parsed_profile_file {
            Some(parsed_profile_file) => {
                build_profile_outcome(profile_path, parsed_profile_file.parse_profile())
            }
            None => load_profile_outcome(profile_path),
        }
    } else {
        ProfileOutcome::NotPlainName
    };
    LoadedProfile {
        profile_name: profile_name.to_string(),
        profile_outcome,
    }
}

/// Read and parse the profile at `profile_path`, as [`load_profile_file`]
/// states for a profile it reads from disk.
fn load_profile_outcome(profile_path: PathBuf) -> ProfileOutcome {
    match load_config_text(&profile_path) {
        Ok(profile_source_text) => {
            let profile_parse_result = parse_profile(&profile_path, &profile_source_text);
            build_profile_outcome(profile_path, profile_parse_result)
        }
        Err(read_error) if read_error.kind() == io::ErrorKind::NotFound => {
            ProfileOutcome::Absent { profile_path }
        }
        Err(read_error) => ProfileOutcome::Unreadable {
            profile_path,
            read_error,
        },
    }
}

/// [`ProfileOutcome::Parsed`] for a template, and [`ProfileOutcome::Refused`]
/// with `profile_path` for an error.
fn build_profile_outcome(
    profile_path: PathBuf,
    profile_parse_result: Result<ProfileTemplate, ProfileError>,
) -> ProfileOutcome {
    match profile_parse_result {
        Ok(profile_template) => ProfileOutcome::Parsed { profile_template },
        Err(profile_error) => ProfileOutcome::Refused {
            profile_path,
            profile_error,
        },
    }
}

/// The template `loaded_profile` gives, or `None`, and the caller then starts
/// a single shell. A profile that gives no template writes one warn line:
///
/// - [`ProfileOutcome::NotPlainName`]: ``profile name `<name>` must be a
///   plain name; starting a single shell``.
/// - [`ProfileOutcome::Absent`]: ``profile `<name>` not found; starting a
///   single shell``, with the `path` field.
/// - [`ProfileOutcome::Unreadable`]: ``profile `<name>` could not be read;
///   starting a single shell``, with the `path` and `read_error` fields.
/// - [`ProfileOutcome::Refused`]: ``profile `<name>` not applied; starting a
///   single shell``, with the `path` field and the `profile_problems` field,
///   which names every problem with its line and column, joined by `; `.
#[must_use]
pub fn resolve_profile_template(loaded_profile: LoadedProfile) -> Option<ProfileTemplate> {
    let LoadedProfile {
        profile_name,
        profile_outcome,
    } = loaded_profile;
    match profile_outcome {
        ProfileOutcome::Parsed { profile_template } => Some(profile_template),
        ProfileOutcome::NotPlainName => {
            tracing::warn!(
                "profile name `{profile_name}` must be a plain name. koshi starts a single shell."
            );
            None
        }
        ProfileOutcome::Absent { profile_path } => {
            tracing::warn!(path = %profile_path.display(), "profile `{profile_name}` not found; starting a single shell");
            None
        }
        ProfileOutcome::Unreadable {
            profile_path,
            read_error,
        } => {
            tracing::warn!(path = %profile_path.display(), %read_error, "profile `{profile_name}` could not be read; starting a single shell");
            None
        }
        ProfileOutcome::Refused {
            profile_path,
            profile_error,
        } => {
            let profile_problems = profile_error.list_problem_messages().join("; ");
            tracing::warn!(path = %profile_path.display(), %profile_problems, "profile `{profile_name}` not applied; starting a single shell");
            None
        }
    }
}

/// Whether `file_name` is exactly its own file name — no separators, no root
/// or prefix, no `.`/`..`, not empty. A plain name joins to a
/// `<directory>/<file_name>.kdl` directly under `<directory>`, never a nested
/// path and never one that escapes `<directory>`. A file name whose final
/// component differs from the whole string (`../x`, `a/b`, `/etc/x`, `foo/`)
/// is not a plain name.
///
/// Both name-selected config files are held to this: the `--profile <name>`
/// under `profile/` and the `theme "<name>"` under `themes/`.
fn is_plain_file_name(file_name: &str) -> bool {
    Path::new(file_name)
        .file_name()
        .and_then(|file_name_component| file_name_component.to_str())
        == Some(file_name)
}

/// The path a migration writes `config_path` through: the link target for a
/// symbolic link, and `config_path` itself otherwise. `Ok(None)` when nothing
/// is at `config_path`. `read <path>: <error>` when the path cannot be
/// inspected or a link cannot be followed, and
/// `read <path>: expected a regular file` when the path, or the link target,
/// is not a regular file.
pub fn resolve_config_write_path(config_path: &Path) -> Result<Option<PathBuf>, String> {
    let link_metadata = match fs::symlink_metadata(config_path) {
        Ok(link_metadata) => link_metadata,
        Err(io_error) if io_error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(io_error) => return Err(format!("read {}: {io_error}", config_path.display())),
    };
    let (config_file_metadata, config_write_path) = if link_metadata.file_type().is_symlink() {
        let config_write_path = fs::canonicalize(config_path)
            .map_err(|io_error| format!("read {}: {io_error}", config_path.display()))?;
        let config_file_metadata = fs::metadata(config_path)
            .map_err(|io_error| format!("read {}: {io_error}", config_path.display()))?;
        (config_file_metadata, config_write_path)
    } else {
        (link_metadata, config_path.to_path_buf())
    };
    if !config_file_metadata.is_file() {
        return Err(format!(
            "read {}: expected a regular file",
            config_path.display()
        ));
    }
    Ok(Some(config_write_path))
}

/// Opens `<config_directory>/.migration.lock`, creating it with mode `0600` on
/// Unix, and takes its exclusive lock, waiting up to
/// [`STORE_LOCK_TIMEOUT_DURATION`] for another koshi to finish its change. A
/// config migration and every change of one setting each hold it while they
/// write. `Ok(None)` when `config_directory` does not exist.
///
/// # Errors
/// Returns [`CliError::Config`] with `<directory> is not a directory`,
/// `read <directory>: <error>`, `open <lock path>: <error>`, or
/// `lock <lock path>: <error>`.
pub fn take_config_write_lock(config_directory: &Path) -> Result<Option<fs::File>, CliError> {
    match fs::metadata(config_directory) {
        Ok(directory_metadata) if directory_metadata.is_dir() => {}
        Ok(_) => {
            return Err(CliError::Config {
                detail: format!("{} is not a directory", config_directory.display()),
            });
        }
        Err(read_error) if read_error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(read_error) => {
            return Err(CliError::Config {
                detail: format!("read {}: {read_error}", config_directory.display()),
            });
        }
    }
    let migration_lock_path = config_directory.join(".migration.lock");
    let mut migration_lock_options = fs::File::options();
    migration_lock_options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        migration_lock_options.mode(0o600);
    }
    let migration_lock_file =
        migration_lock_options
            .open(&migration_lock_path)
            .map_err(|open_error| CliError::Config {
                detail: format!("open {}: {open_error}", migration_lock_path.display()),
            })?;
    wait_for_file_lock(
        &migration_lock_file,
        STORE_LOCK_TIMEOUT_DURATION,
        "Another koshi is changing the config files. Try again.",
    )
    .map_err(|lock_error| CliError::Config {
        detail: format!("lock {}: {lock_error}", migration_lock_path.display()),
    })?;
    Ok(Some(migration_lock_file))
}

/// Change the `koshi.kdl` in `config_directory` with `edit_config_text`, while
/// it holds the config write lock ([`take_config_write_lock`]).
///
/// A missing folder is created, and a missing file is edited as the text
/// `version <schema>`. `edit_config_text` gives the changed text, or `Ok(None)`
/// to leave the file as it is. `is_setting_listed` says whether the settings
/// read from the resulting text hold the change. The file is replaced
/// atomically, through a symbolic link's target
/// ([`resolve_config_write_path`]). A file that was replaced counts as changed
/// when its folder cannot be synced to disk, which logs a warning. `setting_name` is the key that the errors
/// name, such as `open-url-schemes`.
///
/// # Errors
/// [`CliError::Config`] with `create <folder>: <error>`, `read <path>:
/// <error>`, `<path> is not KDL. Add <setting> by hand.` when
/// `edit_config_text` gives `Err(())`, `<path> is invalid: <error>`, `<path>
/// does not list <setting>`, `write <path>: <error>`, or the lock's error.
fn update_app_config_file(
    config_directory: &Path,
    setting_name: &str,
    edit_config_text: impl FnOnce(&str) -> Result<Option<String>, ()>,
    is_setting_listed: impl FnOnce(&PartialKoshiConfig) -> bool,
) -> Result<(), CliError> {
    fs::create_dir_all(config_directory).map_err(|create_error| CliError::Config {
        detail: format!("create {}: {create_error}", config_directory.display()),
    })?;
    let Some(_config_write_lock) = take_config_write_lock(config_directory)? else {
        return Err(CliError::Config {
            detail: format!("create {}: the folder is gone", config_directory.display()),
        });
    };
    let config_path = config_directory.join(APP_CONFIG_FILE_NAME);
    let (config_write_path, config_text) = match resolve_config_write_path(&config_path)
        .map_err(|detail| CliError::Config { detail })?
    {
        None => (
            config_path,
            format!("version {}\n", koshi_config::types::SCHEMA_VERSION),
        ),
        Some(config_write_path) => {
            let config_text =
                load_config_text(&config_write_path).map_err(|read_error| CliError::Config {
                    detail: format!("read {}: {read_error}", config_write_path.display()),
                })?;
            (config_write_path, config_text)
        }
    };
    let changed_config_text = edit_config_text(&config_text).map_err(|()| CliError::Config {
        detail: format!(
            "{} is not KDL. Add {setting_name} by hand.",
            config_write_path.display()
        ),
    })?;
    let resulting_config_text = changed_config_text.as_deref().unwrap_or(&config_text);
    let app_config_file =
        parse_app_config(&config_write_path, resulting_config_text).map_err(|parse_error| {
            CliError::Config {
                detail: format!("{} is invalid: {parse_error}", config_write_path.display()),
            }
        })?;
    if !is_setting_listed(&app_config_file.layer) {
        return Err(CliError::Config {
            detail: format!(
                "{} does not list {setting_name}",
                config_write_path.display()
            ),
        });
    }
    let Some(changed_config_text) = changed_config_text else {
        return Ok(());
    };
    let Err(write_error) =
        koshi_storage::atomic::write_atomic(&config_write_path, changed_config_text.as_bytes())
    else {
        return Ok(());
    };
    // `write_atomic` syncs the folder after it replaces the file.
    let has_replaced_file = fs::read_to_string(&config_write_path)
        .is_ok_and(|written_config_text| written_config_text == changed_config_text);
    if has_replaced_file {
        tracing::warn!(
            config_path = %config_write_path.display(),
            %write_error,
            "the config file was replaced, and its folder could not be synced to disk"
        );
        return Ok(());
    }
    Err(CliError::Config {
        detail: format!("write {}: {write_error}", config_write_path.display()),
    })
}

/// The line break of `config_text`: `\r\n` when the text holds one, and
/// `\n` otherwise.
fn resolve_config_line_break(config_text: &str) -> &'static str {
    if config_text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

/// `config_text` with a blank line, `added_node_text` and a line break after it,
/// in the line break of `config_text` ([`resolve_config_line_break`]).
/// An empty `config_text` gets no blank line. The blank line ends a last line
/// that a `\` continues, so `added_node_text` is always a node of its own.
///
/// Example: `version 2\n` and `remote-listen "0.0.0.0:7654"` give
/// `version 2\n\nremote-listen "0.0.0.0:7654"\n`.
fn append_config_node(config_text: &str, added_node_text: &str) -> String {
    let line_break = resolve_config_line_break(config_text);
    let separator = if config_text.is_empty() {
        String::new()
    } else if config_text.ends_with('\n') {
        line_break.to_string()
    } else {
        line_break.repeat(2)
    };
    format!("{config_text}{separator}{added_node_text}{line_break}")
}

/// Add `url_scheme`, a lower-case URL scheme other than `file`, to the
/// `open-url-schemes` line of the `koshi.kdl` in `config_directory`, as
/// `update_app_config_file` writes it:
///
/// 1. A file with no `open-url-schemes` line gains that line at its end.
/// 2. A line that lacks the scheme gains ` "<scheme>"` after its last
///    argument. Every other byte of the file stays.
/// 3. A line that holds the scheme leaves the file as it is.
///
/// # Errors
/// What `update_app_config_file` gives.
pub fn add_open_url_scheme_to_config(
    config_directory: &Path,
    url_scheme: &str,
) -> Result<(), CliError> {
    update_app_config_file(
        config_directory,
        "open-url-schemes",
        |config_text| add_open_url_scheme_to_config_text(config_text, url_scheme),
        |app_config_layer| {
            app_config_layer
                .open_url_schemes
                .as_deref()
                .is_some_and(|schemes| {
                    schemes
                        .iter()
                        .any(|scheme| scheme.eq_ignore_ascii_case(url_scheme))
                })
        },
    )
}

/// Add the line `remote-listen "<listen_address>"` at the end of the
/// `koshi.kdl` in `config_directory`, as `update_app_config_file` writes it, and
/// say whether the line was added. A file that has a `remote-listen` line,
/// whatever it names, stays as it is and gives `false`.
///
/// # Errors
/// What `update_app_config_file` gives.
pub fn add_remote_listen_to_config(
    config_directory: &Path,
    listen_address: SocketAddr,
) -> Result<bool, CliError> {
    let has_added_line = Cell::new(false);
    update_app_config_file(
        config_directory,
        "remote-listen",
        |config_text| {
            let changed_config_text =
                add_remote_listen_to_config_text(config_text, listen_address)?;
            has_added_line.set(changed_config_text.is_some());
            Ok(changed_config_text)
        },
        |app_config_layer| {
            !has_added_line.get()
                || app_config_layer.remote_listen_address == Some(Some(listen_address))
        },
    )?;
    Ok(has_added_line.get())
}

/// `config_text` with `remote-listen "<listen_address>"` as a new last line.
/// `Ok(None)` when it has a top-level `remote-listen` line. Every other byte
/// stays.
///
/// Example: `version 2\n` and `0.0.0.0:7654` give
/// `version 2\n\nremote-listen "0.0.0.0:7654"\n`.
///
/// # Errors
/// `Err(())` for a text that is not KDL.
fn add_remote_listen_to_config_text(
    config_text: &str,
    listen_address: SocketAddr,
) -> Result<Option<String>, ()> {
    let config_document: kdl::KdlDocument = config_text.parse().map_err(|_| ())?;
    if config_document.get("remote-listen").is_some() {
        return Ok(None);
    }
    Ok(Some(append_config_node(
        config_text,
        &format!("remote-listen \"{listen_address}\""),
    )))
}

/// `config_text` with `url_scheme` added to its first top-level
/// `open-url-schemes` line, or with `open-url-schemes "<scheme>"` as a new last
/// line when it has none. `Ok(None)` when the line already names the scheme,
/// in any case. Every other byte stays.
///
/// Example: `version 2\nopen-url-schemes "vscode" // apps\n` and `zoommtg` give
/// `version 2\nopen-url-schemes "vscode" "zoommtg" // apps\n`.
///
/// # Errors
/// `Err(())` for a text that is not KDL.
fn add_open_url_scheme_to_config_text(
    config_text: &str,
    url_scheme: &str,
) -> Result<Option<String>, ()> {
    let config_document: kdl::KdlDocument = config_text.parse().map_err(|_| ())?;
    let added_argument_text = format!(" \"{url_scheme}\"");
    let Some(schemes_node) = config_document
        .nodes()
        .iter()
        .find(|config_node| config_node.name().value() == "open-url-schemes")
    else {
        return Ok(Some(append_config_node(
            config_text,
            &format!("open-url-schemes{added_argument_text}"),
        )));
    };
    let has_url_scheme = schemes_node.entries().iter().any(|scheme_entry| {
        scheme_entry.name().is_none()
            && scheme_entry
                .value()
                .as_string()
                .is_some_and(|scheme_text| scheme_text.eq_ignore_ascii_case(url_scheme))
    });
    if has_url_scheme {
        return Ok(None);
    }
    let mut updated_config_text = config_text.to_string();
    updated_config_text.insert_str(
        compute_node_entries_end_offset(schemes_node),
        &added_argument_text,
    );
    Ok(Some(updated_config_text))
}

/// Add `variable_name` to the `share-sockets` line of the `remote-server`
/// block for `server_reference` in the `koshi.kdl` in `config_directory`, as
/// `update_app_config_file` writes it:
///
/// 1. A missing block gains one at the end of the file.
/// 2. A block with no `share-sockets` line gains that line.
/// 3. A `share-sockets` line that lacks `variable_name` gains
///    ` "<variable_name>"` after its last entry.
/// 4. A line that holds `variable_name` leaves the file as it is.
///
/// # Errors
/// [`CliError::InvalidArgs`] for a `variable_name` that is not an environment
/// variable name, and what `update_app_config_file` gives.
pub fn add_share_socket_to_config(
    config_directory: &Path,
    server_reference: &str,
    variable_name: &str,
) -> Result<(), CliError> {
    if !koshi_config::types::is_viewer_socket_variable_name(variable_name) {
        return Err(CliError::InvalidArgs {
            detail: format!("`{variable_name}` is not an environment variable name"),
        });
    }
    add_remote_server_list_value_to_config(
        config_directory,
        server_reference,
        "share-sockets",
        variable_name,
        |remote_server_config| &remote_server_config.share_sockets,
    )
}

/// Add `forward_target`, a `<host>:<port>` text, to the
/// `allow-forward-targets` line of the `remote-server` block for
/// `server_reference` in the `koshi.kdl` in `config_directory`. The block and
/// the line change as [`add_share_socket_to_config`] states.
///
/// # Errors
/// [`CliError::InvalidArgs`] for a `forward_target` that
/// [`is_forward_target`](koshi_config::types::is_forward_target) refuses, and
/// what `update_app_config_file` gives.
pub fn add_allowed_forward_target_to_config(
    config_directory: &Path,
    server_reference: &str,
    forward_target: &str,
) -> Result<(), CliError> {
    if !koshi_config::types::is_forward_target(forward_target) {
        return Err(CliError::InvalidArgs {
            detail: format!("`{forward_target}` is not a `<host>:<port>` in lowercase"),
        });
    }
    add_remote_server_list_value_to_config(
        config_directory,
        server_reference,
        "allow-forward-targets",
        forward_target,
        |remote_server_config| &remote_server_config.allowed_forward_targets,
    )
}

/// Add `added_value` to the `list_key` line of the `remote-server` block for
/// `server_reference` in the `koshi.kdl` in `config_directory`.
/// `read_listed_values` reads that list from the parsed block.
///
/// # Errors
/// What `update_app_config_file` gives.
fn add_remote_server_list_value_to_config(
    config_directory: &Path,
    server_reference: &str,
    list_key: &str,
    added_value: &str,
    read_listed_values: impl Fn(&RemoteServerConfig) -> &[String],
) -> Result<(), CliError> {
    update_app_config_file(
        config_directory,
        list_key,
        |config_text| {
            add_remote_server_list_value_to_config_text(
                config_text,
                server_reference,
                list_key,
                added_value,
            )
        },
        |app_config_layer| {
            app_config_layer
                .remote_servers
                .as_deref()
                .is_some_and(|remote_servers| {
                    remote_servers.iter().any(|remote_server_config| {
                        remote_server_config.server_reference == server_reference.trim()
                            && read_listed_values(remote_server_config)
                                .iter()
                                .any(|listed_value| listed_value == added_value)
                    })
                })
        },
    )
}

/// `config_text` with `added_value` added to the `list_key` child of the
/// `remote-server` block that names `server_reference`
/// ([`find_remote_server_block`]), or with a new block at the end when none
/// does. `Ok(None)` when the child already lists `added_value`. Every other
/// byte stays.
fn add_remote_server_list_value_to_config_text(
    config_text: &str,
    server_reference: &str,
    list_key: &str,
    added_value: &str,
) -> Result<Option<String>, ()> {
    let config_document: kdl::KdlDocument = config_text.parse().map_err(|_| ())?;
    let added_child_text = format!("{list_key} \"{}\"", escape_kdl_string(added_value));
    let Some((block_node_index, block_node)) =
        find_remote_server_block(&config_document, server_reference)
    else {
        return Ok(Some(append_remote_server_block(
            config_text,
            server_reference,
            &added_child_text,
        )));
    };
    let list_node = block_node
        .children()
        .and_then(|block_children| block_children.get(list_key));
    let Some(list_node) = list_node else {
        return add_remote_server_block_child(
            config_text,
            &config_document,
            block_node_index,
            &added_child_text,
        )
        .map(Some);
    };
    let is_value_listed = list_node.entries().iter().any(|list_entry| {
        list_entry.name().is_none() && list_entry.value().as_string() == Some(added_value)
    });
    if is_value_listed {
        return Ok(None);
    }
    let mut updated_config_text = config_text.to_string();
    updated_config_text.insert_str(
        compute_node_entries_end_offset(list_node),
        &format!(" \"{}\"", escape_kdl_string(added_value)),
    );
    Ok(Some(updated_config_text))
}

/// Write whether a program in a pane of `server_reference` may act on this
/// machine into the `remote-server` block of that server in the `koshi.kdl` in
/// `config_directory`, as `update_app_config_file` writes it:
///
/// 1. `true` sets `allow-remote-actions #true` and `auto-forward-ports #true`.
/// 2. `false` sets `allow-remote-actions #false` and leaves
///    `auto-forward-ports` as it is.
///
/// A missing block is added at the end of the file. A key that the block holds
/// with another value, or with a value that is no boolean, takes the new value
/// in its place. A block that holds every value already leaves the file as it
/// is.
///
/// # Errors
/// What `update_app_config_file` gives.
pub fn save_remote_action_answer_to_config(
    config_directory: &Path,
    server_reference: &str,
    can_server_act_on_viewer: bool,
) -> Result<(), CliError> {
    update_app_config_file(
        config_directory,
        "allow-remote-actions",
        |config_text| {
            save_remote_action_answer_to_config_text(
                config_text,
                server_reference,
                can_server_act_on_viewer,
            )
        },
        |app_config_layer| {
            app_config_layer
                .remote_servers
                .as_deref()
                .is_some_and(|remote_servers| {
                    remote_servers.iter().any(|remote_server_config| {
                        remote_server_config.server_reference == server_reference.trim()
                            && remote_server_config.can_server_act_on_viewer
                                == Some(can_server_act_on_viewer)
                            && (!can_server_act_on_viewer
                                || remote_server_config.should_auto_forward_ports)
                    })
                })
        },
    )
}

/// `config_text` with the keys that [`save_remote_action_answer_to_config`]
/// sets for `can_server_act_on_viewer`. `Ok(None)` when every key holds its
/// value already.
///
/// Example: `version 2\n`, `desk` and `false` give
/// `version 2\n\nremote-server "desk" {\n    allow-remote-actions #false\n}\n`.
///
/// # Errors
/// `Err(())` for a text that is not KDL.
fn save_remote_action_answer_to_config_text(
    config_text: &str,
    server_reference: &str,
    can_server_act_on_viewer: bool,
) -> Result<Option<String>, ()> {
    let allowed_config_text = set_remote_server_boolean_key_in_config_text(
        config_text,
        server_reference,
        "allow-remote-actions",
        can_server_act_on_viewer,
    )?;
    if !can_server_act_on_viewer {
        return Ok(allowed_config_text);
    }
    let forwarding_config_text = set_remote_server_boolean_key_in_config_text(
        allowed_config_text.as_deref().unwrap_or(config_text),
        server_reference,
        "auto-forward-ports",
        true,
    )?;
    Ok(forwarding_config_text.or(allowed_config_text))
}

/// `config_text` with `key_name` set to `is_key_enabled` in the
/// `remote-server` block that names `server_reference`
/// ([`find_remote_server_block`]). A missing block and a missing key are added.
/// Each line of the block that gives `key_name` another value takes the new
/// value in its place. `Ok(None)` when nothing changes. Every other byte stays.
///
/// # Errors
/// `Err(())` for a text that is not KDL.
fn set_remote_server_boolean_key_in_config_text(
    config_text: &str,
    server_reference: &str,
    key_name: &str,
    is_key_enabled: bool,
) -> Result<Option<String>, ()> {
    let config_document: kdl::KdlDocument = config_text.parse().map_err(|_| ())?;
    let key_text = format!("{key_name} #{is_key_enabled}");
    let Some((block_node_index, block_node)) =
        find_remote_server_block(&config_document, server_reference)
    else {
        return Ok(Some(append_remote_server_block(
            config_text,
            server_reference,
            &key_text,
        )));
    };
    let key_nodes: Vec<&kdl::KdlNode> = block_node
        .children()
        .map(|block_children| block_children.nodes())
        .unwrap_or_default()
        .iter()
        .filter(|child_node| child_node.name().value() == key_name)
        .collect();
    if key_nodes.is_empty() {
        return add_remote_server_block_child(
            config_text,
            &config_document,
            block_node_index,
            &key_text,
        )
        .map(Some);
    }
    let mut updated_config_text = config_text.to_string();
    let mut has_changed = false;
    // The last line first: a replacement moves no offset before it.
    for key_node in key_nodes.into_iter().rev() {
        let has_wanted_value = matches!(
            key_node.entries(),
            [key_entry] if key_entry.name().is_none()
                && key_entry.value().as_bool() == Some(is_key_enabled)
        );
        if has_wanted_value {
            continue;
        }
        updated_config_text.replace_range(
            key_node.name().span().offset()..compute_node_entries_end_offset(key_node),
            &key_text,
        );
        has_changed = true;
    }
    Ok(has_changed.then_some(updated_config_text))
}

/// The `remote-server` block of `config_document` that names
/// `server_reference`, with its place among the top-level nodes: the first
/// block whose one argument is a string that equals `server_reference`, both
/// without surrounding whitespace. The config parser reads the same block for
/// that server.
fn find_remote_server_block<'document>(
    config_document: &'document kdl::KdlDocument,
    server_reference: &str,
) -> Option<(usize, &'document kdl::KdlNode)> {
    config_document
        .nodes()
        .iter()
        .enumerate()
        .find(|(_, config_node)| {
            let [reference_entry] = config_node.entries() else {
                return false;
            };
            config_node.name().value() == "remote-server"
                && reference_entry.name().is_none()
                && reference_entry.value().as_string().map(str::trim)
                    == Some(server_reference.trim())
        })
}

/// `config_text` with a `remote-server` block for `server_reference` that
/// holds the line `child_text` at its end ([`append_config_node`]).
fn append_remote_server_block(
    config_text: &str,
    server_reference: &str,
    child_text: &str,
) -> String {
    let line_break = resolve_config_line_break(config_text);
    append_config_node(
        config_text,
        &format!(
            "remote-server \"{}\" {{{line_break}    {child_text}{line_break}}}",
            escape_kdl_string(server_reference.trim())
        ),
    )
}

/// `config_text`, which parses to `config_document`, with the line
/// `child_text` as the last line of the block at `block_node_index` among the
/// top-level nodes. A block with no braces gains them.
///
/// Example: `remote-server "desk"` and `allow-remote-actions #true` give
/// `remote-server "desk" {\n    allow-remote-actions #true\n}`.
///
/// # Errors
/// `Err(())` when the block does not exist, or when no place in it takes the
/// line.
fn add_remote_server_block_child(
    config_text: &str,
    config_document: &kdl::KdlDocument,
    block_node_index: usize,
    child_text: &str,
) -> Result<String, ()> {
    let line_break = resolve_config_line_break(config_text);
    let block_node = config_document.nodes().get(block_node_index).ok_or(())?;
    let Some(block_children) = block_node.children() else {
        let mut updated_config_text = config_text.to_string();
        updated_config_text.insert_str(
            compute_node_entries_end_offset(block_node),
            &format!(" {{{line_break}    {child_text}{line_break}}}"),
        );
        return Ok(updated_config_text);
    };
    let block_start = block_node.span().offset();
    let block_text = config_text
        .get(block_start..block_start + block_node.span().len())
        .ok_or(())?;
    // The span of a node can end in a comment that holds a `}`. The closing
    // brace is the one before which the line becomes a child of the block.
    for (brace_offset, _) in block_text.rmatch_indices('}') {
        let leading_line_break = if block_text[..brace_offset].ends_with('\n') {
            ""
        } else {
            line_break
        };
        let mut updated_config_text = config_text.to_string();
        updated_config_text.insert_str(
            block_start + brace_offset,
            &format!("{leading_line_break}    {child_text}{line_break}"),
        );
        let updated_child_count = updated_config_text
            .parse::<kdl::KdlDocument>()
            .ok()
            .and_then(|updated_document| {
                let updated_children =
                    updated_document.nodes().get(block_node_index)?.children()?;
                Some(updated_children.nodes().len())
            });
        if updated_child_count == Some(block_children.nodes().len() + 1) {
            return Ok(updated_config_text);
        }
    }
    Err(())
}

/// The byte offset right after the last entry of `config_node`, or right after
/// its name when it has no entry.
fn compute_node_entries_end_offset(config_node: &kdl::KdlNode) -> usize {
    let last_span = config_node
        .entries()
        .last()
        .map_or_else(|| config_node.name().span(), |last_entry| last_entry.span());
    last_span.offset() + last_span.len()
}

/// `value` quoted for a KDL string.
fn escape_kdl_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            other_character => escaped.push(other_character),
        }
    }
    escaped
}
