//! The stages of a remote dial that a person sees named on a
//! [`ProgressLine`](crate::progress_line::ProgressLine).

/// The stage of a remote dial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialStage<'a> {
    /// The Tailscale on this machine is asked which device a word names.
    FindingTailscaleDevice {
        /// The word the person typed.
        server_reference: &'a str,
    },
    /// The TCP connection to the server opens and the TLS handshake runs.
    Connecting {
        /// The server's saved name, or its address when it holds none.
        server_label: &'a str,
    },
    /// The server checks the secret this machine presents.
    Authenticating,
    /// The session joins this machine as a client.
    Attaching,
    /// The server starts a session.
    StartingSession {
        /// The server's saved name, or its address when it holds none.
        server_label: &'a str,
    },
}

/// The text a progress line draws for `dial_stage`.
///
/// `FindingTailscaleDevice { server_reference: "desk" }` gives `looking for desk
/// in Tailscale…`, `Connecting { server_label: "desk" }` gives `connecting to desk…`,
/// `Authenticating` gives `authenticating…`, `Attaching` gives `attaching…`, and
/// `StartingSession { server_label: "desk" }` gives `Starting a session on
/// desk…`.
#[must_use]
pub fn format_dial_stage_text(dial_stage: DialStage<'_>) -> String {
    match dial_stage {
        DialStage::FindingTailscaleDevice { server_reference } => {
            format!("looking for {server_reference} in Tailscale…")
        }
        DialStage::Connecting { server_label } => format!("connecting to {server_label}…"),
        DialStage::Authenticating => "authenticating…".to_string(),
        DialStage::Attaching => "attaching…".to_string(),
        DialStage::StartingSession { server_label } => {
            format!("Starting a session on {server_label}…")
        }
    }
}

#[cfg(test)]
mod tests;
