//! The build of this koshi program, as `koshi version` reports it.
//!
//! The builds the koshi servers run are
//! [`koshi_link::server_versions`]'s. [`crate::output`] renders both.

use serde::Serialize;

/// The build of the koshi program that ran this command, as `koshi version`
/// reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ClientVersion {
    /// The build this program was compiled at.
    pub version: String,
}

impl ClientVersion {
    /// The build this program was compiled at.
    #[must_use]
    pub fn build_client_version() -> ClientVersion {
        ClientVersion {
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

#[cfg(test)]
mod tests;
