//! The stages of a remote dial that a person sees named on a
//! [`ProgressLine`](crate::progress_line::ProgressLine).

/// The stage of a remote dial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialStage<'a> {
    /// The TCP connection to the server opens and the TLS handshake runs.
    Connecting {
        /// The server's saved name, or its address when it holds none.
        server_label: &'a str,
    },
    /// The server checks the secret this machine presents.
    Authenticating,
    /// The session joins this machine as a client.
    Attaching,
}

/// The text a progress line draws for `dial_stage`.
///
/// `Connecting { server_label: "desk" }` gives `connecting to desk…`,
/// `Authenticating` gives `authenticating…`, and `Attaching` gives
/// `attaching…`.
#[must_use]
pub fn format_dial_stage_text(dial_stage: DialStage<'_>) -> String {
    match dial_stage {
        DialStage::Connecting { server_label } => format!("connecting to {server_label}…"),
        DialStage::Authenticating => "authenticating…".to_string(),
        DialStage::Attaching => "attaching…".to_string(),
    }
}

#[cfg(test)]
mod tests;
