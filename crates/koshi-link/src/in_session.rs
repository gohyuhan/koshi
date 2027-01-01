//! In-session detection: reading the `KOSHI_*` variables at CLI startup.
//!
//! A `koshi` CLI run inside a koshi pane inherits the identity variables the
//! runtime injected at pane spawn: `KOSHI` (the in-session marker),
//! `KOSHI_SESSION_ID`, `KOSHI_PANE_ID`, and — when known at spawn —
//! `KOSHI_CLIENT_ID`.
//! [`InSessionContext::from_env`](crate::in_session::InSessionContext::from_env) reads
//! them once at startup. `KOSHI` absent means the CLI runs outside any
//! session (external mode). `KOSHI` present means the CLI claims in-session
//! identity, so the required variables must be present and well-formed; a
//! broken remainder is an error, never silently treated as external mode.
//!
//! The connection secret is not part of the environment: the CLI reads the
//! token from the session's endpoint file (`EndpointFile` in `koshi-ipc`)
//! when it connects.

use std::ffi::OsString;
use std::path::Path;

use koshi_core::ids::{ClientId, PaneId, SessionId};
use koshi_ipc::endpoint::compute_viewer_socket_environment_value;
use uuid::Uuid;

use crate::environment_variable::{parse_environment_variable_id, read_environment_variable};
use crate::error::CliError;
use crate::rejoin_claim::{
    REJOIN_CERTIFICATE_FINGERPRINT_VARIABLE_NAME, REJOIN_CLIENT_ID_VARIABLE_NAME,
    REJOIN_TOKEN_VARIABLE_NAME,
};

/// The environment variable whose presence marks a process as running inside a
/// koshi pane: `KOSHI`. Its value is not read.
pub const IN_SESSION_MARKER_VARIABLE_NAME: &str = "KOSHI";

/// The in-session identity a `koshi` CLI inherits from its pane's
/// environment.
///
/// The values are the spawn-time ids of the pane the CLI runs inside; the
/// runtime re-validates them against live state when the CLI presents them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InSessionContext {
    /// The session the pane belongs to (`KOSHI_SESSION_ID`).
    pub session_id: SessionId,
    /// The client designated to view the pane at spawn (`KOSHI_CLIENT_ID`);
    /// a pane created with no designated client carries none.
    pub client_id: Option<ClientId>,
    /// The pane the CLI runs inside (`KOSHI_PANE_ID`).
    pub pane_id: PaneId,
}

impl InSessionContext {
    /// Read the in-session identity from this process's environment.
    ///
    /// Returns `Ok(None)` when `KOSHI` is not set (external mode),
    /// `Ok(Some(_))` when the full identity is present and well-formed, and
    /// [`CliError::InSessionEnv`] when `KOSHI` is set but the rest of the
    /// identity is missing or malformed. Presence of `KOSHI` is the marker;
    /// its value is not inspected.
    pub fn from_env() -> Result<Option<InSessionContext>, CliError> {
        Self::from_environment_lookup(read_environment_variable)
    }

    /// Build the identity from one lookup per environment variable name.
    fn from_environment_lookup(
        lookup_environment_variable: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<InSessionContext>, CliError> {
        if lookup_environment_variable(IN_SESSION_MARKER_VARIABLE_NAME).is_none() {
            return Ok(None);
        }
        let session_id = parse_required_environment_variable_id(
            &lookup_environment_variable,
            "KOSHI_SESSION_ID",
            "session",
        )
        .map(SessionId::from_uuid)?;
        let client_id = parse_optional_environment_variable_id(
            &lookup_environment_variable,
            "KOSHI_CLIENT_ID",
            "client",
        )?
        .map(ClientId::from_uuid);
        let pane_id = parse_required_environment_variable_id(
            &lookup_environment_variable,
            "KOSHI_PANE_ID",
            "pane",
        )
        .map(PaneId::from_uuid)?;
        Ok(Some(InSessionContext {
            session_id,
            client_id,
            pane_id,
        }))
    }
}

/// `variables` without what koshi added for one pane or one rejoin.
///
/// Removed: `KOSHI`, `KOSHI_SESSION_ID`, `KOSHI_CLIENT_ID`, `KOSHI_PANE_ID`,
/// `KOSHI_SOCKET` and the three `KOSHI_REJOIN_*` variables. With a
/// `KOSHI_SESSION_ID` that parses, also: every variable whose value is the
/// viewer socket path that `runtime_directory` gives the session for its name,
/// such as `SSH_AUTH_SOCK`. On Linux and macOS with that id, also: the
/// session's stand-in viewer tool folder in `PATH`, and a `BROWSER` that names
/// the `xdg-open` of that folder. Every other variable stays as it is.
#[must_use]
pub fn remove_pane_variables(
    variables: impl IntoIterator<Item = (OsString, OsString)>,
    runtime_directory: &Path,
) -> Vec<(OsString, OsString)> {
    let mut variables: Vec<(OsString, OsString)> = variables.into_iter().collect();
    let session_id = variables
        .iter()
        .find(|(variable_name, _)| variable_name == "KOSHI_SESSION_ID")
        .and_then(|(_, variable_value)| {
            parse_environment_variable_id(
                "KOSHI_SESSION_ID",
                &variable_value.to_string_lossy(),
                "session",
            )
            .ok()
        })
        .map(SessionId::from_uuid);
    variables.retain(|(variable_name, _)| {
        ![
            IN_SESSION_MARKER_VARIABLE_NAME,
            "KOSHI_SESSION_ID",
            "KOSHI_CLIENT_ID",
            "KOSHI_PANE_ID",
            "KOSHI_SOCKET",
            REJOIN_CLIENT_ID_VARIABLE_NAME,
            REJOIN_TOKEN_VARIABLE_NAME,
            REJOIN_CERTIFICATE_FINGERPRINT_VARIABLE_NAME,
        ]
        .iter()
        .any(|removed_name| variable_name == removed_name)
    });
    let Some(session_id) = session_id else {
        return variables;
    };
    variables.retain(|(variable_name, variable_value)| {
        variable_name.to_str().is_none_or(|variable_name| {
            compute_viewer_socket_environment_value(runtime_directory, session_id, variable_name)
                .is_none_or(|socket_path| *variable_value != *socket_path)
        })
    });
    #[cfg(unix)]
    {
        let viewer_tool_directory =
            koshi_ipc::endpoint::resolve_viewer_tool_directory_path(runtime_directory, session_id);
        let browser_path = viewer_tool_directory.join("xdg-open");
        variables.retain(|(variable_name, variable_value)| {
            variable_name != "BROWSER" || Path::new(variable_value) != browser_path
        });
        for (variable_name, variable_value) in &mut variables {
            if variable_name != "PATH" {
                continue;
            }
            let kept_entries = std::env::split_paths(variable_value)
                .filter(|path_entry| *path_entry != viewer_tool_directory);
            // Entries that `split_paths` gave always join back.
            if let Ok(joined_path) = std::env::join_paths(kept_entries) {
                *variable_value = joined_path;
            }
        }
    }
    variables
}

/// Parse a variable the in-session identity requires: missing or malformed
/// reports [`CliError::InSessionEnv`] naming the variable.
fn parse_required_environment_variable_id(
    lookup_environment_variable: &impl Fn(&str) -> Option<String>,
    environment_variable_name: &str,
    identifier_prefix: &str,
) -> Result<Uuid, CliError> {
    let environment_variable_text = lookup_environment_variable(environment_variable_name)
        .ok_or_else(|| CliError::InSessionEnv {
            detail: format!("`KOSHI` is set but `{environment_variable_name}` is missing"),
        })?;
    parse_environment_variable_id(
        environment_variable_name,
        &environment_variable_text,
        identifier_prefix,
    )
    .map_err(|detail| CliError::InSessionEnv { detail })
}

/// Parse a variable the in-session identity may omit: absent is `Ok(None)`,
/// present-but-malformed reports [`CliError::InSessionEnv`].
fn parse_optional_environment_variable_id(
    lookup_environment_variable: &impl Fn(&str) -> Option<String>,
    environment_variable_name: &str,
    identifier_prefix: &str,
) -> Result<Option<Uuid>, CliError> {
    lookup_environment_variable(environment_variable_name)
        .map(|environment_variable_text| {
            parse_environment_variable_id(
                environment_variable_name,
                &environment_variable_text,
                identifier_prefix,
            )
            .map_err(|detail| CliError::InSessionEnv { detail })
        })
        .transpose()
}

#[cfg(test)]
pub(crate) mod tests;
