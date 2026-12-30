//! How a person, a script or a command names its target: a session, a tab, or
//! the session a command goes to.
//!
//! [`SessionReference`] and [`TabReference`] name one session and one tab by id
//! or by display name. [`SessionTarget`] holds every flag of one command that
//! chooses the session it goes to.

use std::fmt;

use serde::{Deserialize, Serialize};

use uuid::Uuid;

use crate::action::ActionReference;
use crate::command::Command;
use crate::ids::{
    parse_owned_session_id, parse_prefixed_uuid, ClientId, OwnedSessionId, PaneId, SessionId, TabId,
};

/// A session named on the command line: a `session-<uuid>` id (or bare UUID),
/// `<user id>/<session id>` for a session another user of this machine started,
/// or a display name to look up against the running sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionReference {
    /// An exact session id.
    SessionId(SessionId),
    /// An exact session id in the folder of another user of this machine, such
    /// as `1001/session-<uuid>`.
    OwnedSessionId(OwnedSessionId),
    /// A display name; it must match exactly one running session.
    SessionName(String),
}

impl fmt::Display for SessionReference {
    /// Writes the reference as the user named it: the session id, the user id
    /// and the session id joined by `/`, or the display name.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionReference::SessionId(session_id) => session_id.fmt(formatter),
            SessionReference::OwnedSessionId(owned_session_id) => owned_session_id.fmt(formatter),
            SessionReference::SessionName(session_name) => formatter.write_str(session_name),
        }
    }
}

/// A tab named by a command: a `tab-<uuid>` id (or bare UUID), or a display
/// name to look up against the tabs of the session that runs the command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TabReference {
    /// An exact tab id.
    TabId(TabId),
    /// A display name; it must match exactly one tab.
    TabName(String),
}

/// What one command says about the session it goes to. A command that names
/// nothing goes to the only running session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTarget {
    /// The session `--session` names. It wins over the three fields below.
    pub session_reference: Option<SessionReference>,
    /// The pane `--pane` names: the session that holds it.
    pub pane_id: Option<PaneId>,
    /// The tab `--tab` names: the session that holds it.
    pub tab_reference: Option<TabReference>,
    /// The client `--client` names: the session it is attached to.
    pub client_id: Option<ClientId>,
    /// The flags of the command that choose a session, as the refusal of a
    /// command that names none lists them: `--session <name-or-id>`.
    pub session_choice_flags: Vec<String>,
}

/// What one action verb sends its session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionRequest {
    /// A command the session runs.
    Command(Box<Command>),
    /// A viewer-local action, such as `core:toggle-notification-center`, that
    /// the session asks one of its clients to run.
    ClientAction(ActionReference),
}

/// What `koshi detach <target>` names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DetachTarget {
    /// One attached client, by its `client-<uuid>` id.
    Client(ClientId),
    /// The only client attached to a session.
    SoleClientOf(SessionReference),
    /// A UUID with no prefix: the attached client that has it, else the only
    /// client attached to the session that has it.
    BareUuid(Uuid),
    /// Every client attached to a session, `detach --all`.
    EveryClientOf(SessionReference),
}

impl DetachTarget {
    /// The target that `detach_target_text`, typed after `koshi detach`, names.
    ///
    /// `<user id>/<session id>` and `session-<uuid>` name a session, and
    /// `client-<uuid>` names a client. A bare UUID is
    /// [`DetachTarget::BareUuid`]. Any other text is a session display name.
    ///
    /// # Errors
    /// The parse failure of text with any other `/`, and of a `session-` text
    /// with no UUID after it.
    pub fn from_target_text(detach_target_text: &str) -> Result<DetachTarget, String> {
        if let Some(owned_session_id) = parse_owned_session_id(detach_target_text)? {
            return Ok(DetachTarget::SoleClientOf(
                SessionReference::OwnedSessionId(owned_session_id),
            ));
        }
        if detach_target_text.starts_with("session-") {
            let session_uuid = parse_prefixed_uuid(detach_target_text, "session")?;
            return Ok(DetachTarget::SoleClientOf(SessionReference::SessionId(
                SessionId::from_uuid(session_uuid),
            )));
        }
        match parse_prefixed_uuid(detach_target_text, "client") {
            Ok(client_uuid) if detach_target_text.starts_with("client-") => {
                Ok(DetachTarget::Client(ClientId::from_uuid(client_uuid)))
            }
            Ok(target_uuid) => Ok(DetachTarget::BareUuid(target_uuid)),
            Err(_) => Ok(DetachTarget::SoleClientOf(SessionReference::SessionName(
                detach_target_text.to_string(),
            ))),
        }
    }
}

#[cfg(test)]
mod tests;
