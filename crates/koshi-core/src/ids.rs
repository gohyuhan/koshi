//! Typed identifiers.
//!
//! One newtype around a `UUIDv7` per entity; the types are not interchangeable.
//! Ids minted in one process sort by creation order. Every id is `Copy`,
//! hashable, ordered (usable as a `BTreeMap` key), and `serde`-serializable.
//! The wire form is the bare uuid; `Display` renders the prefixed form
//! (e.g. `pane-0192f0c1-…`). An id is generated (`new`), wrapped from an
//! existing UUID (`from_uuid`), or read from typed text with
//! [`parse_prefixed_uuid`] followed by `from_uuid`.
//!
//! The six id types below other than [`FloatingPaneId`] share the same shape: a
//! wrapped [`Uuid`], a `new` constructor that mints a fresh id, a `from_uuid`
//! constructor that wraps an existing one, a `get_uuid` accessor, and a
//! `Display` impl that prefixes the id with its entity name. [`FloatingPaneId`]
//! has `new`, `Default` and the `Display` impl only.
//!
//! [`LayoutAreaId`] names the layout tree that holds a pane: the tree of a tab,
//! or the tree of a floating pane.
//!
//! [`OwnedSessionId`] pairs a session id with the user id whose folder of the
//! shared directory advertises the session, as `1001/session-<uuid>`.
//! [`format_session_target`] writes that text, and [`parse_owned_session_id`]
//! reads it.

use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

/// Identifies a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SessionId(Uuid);

impl SessionId {
    /// Generate a new time-ordered identifier (`UUIDv7`).
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }

    /// Wrap an existing UUID without generating a new one.
    #[must_use]
    pub fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    /// Borrow the underlying UUID.
    #[must_use]
    pub fn get_uuid(&self) -> &Uuid {
        &self.0
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "session-{}", self.0)
    }
}

/// Identifies a connected client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ClientId(Uuid);

impl ClientId {
    /// Generate a new time-ordered identifier (`UUIDv7`).
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }

    /// Wrap an existing UUID without generating a new one.
    #[must_use]
    pub fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    /// Borrow the underlying UUID.
    #[must_use]
    pub fn get_uuid(&self) -> &Uuid {
        &self.0
    }
}

impl Default for ClientId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for ClientId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "client-{}", self.0)
    }
}

/// Identifies a tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TabId(Uuid);

impl TabId {
    /// Generate a new time-ordered identifier (`UUIDv7`).
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }

    /// Wrap an existing UUID without generating a new one.
    #[must_use]
    pub fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    /// Borrow the underlying UUID.
    #[must_use]
    pub fn get_uuid(&self) -> &Uuid {
        &self.0
    }
}

impl Default for TabId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for TabId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "tab-{}", self.0)
    }
}

/// Identifies a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PaneId(Uuid);

impl PaneId {
    /// Generate a new time-ordered identifier (`UUIDv7`).
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }

    /// Wrap an existing UUID without generating a new one.
    #[must_use]
    pub fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    /// Borrow the underlying UUID.
    #[must_use]
    pub fn get_uuid(&self) -> &Uuid {
        &self.0
    }

    /// The pane's label in a notification: `pane …` and the last four hex
    /// digits of its UUID. `0194f3c2-7a10-7c4e-9b2d-5e8f0c13a1b2` gives
    /// `pane …a1b2`.
    #[must_use]
    pub fn format_short_label(&self) -> String {
        let uuid_hex_digits = self.0.simple().to_string();
        let last_four_hex_digits = &uuid_hex_digits[uuid_hex_digits.len() - 4..];
        format!("pane …{last_four_hex_digits}")
    }
}

impl Default for PaneId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for PaneId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "pane-{}", self.0)
    }
}

/// Identifies a floating pane: the container that holds one layout tree of
/// panes. It names the floating pane inside one session only. `Display`
/// prints it as `floating-pane-<uuid>`. A painted frame and a `Layout` answer
/// carry it on each floating pane, and a `Discovery` answer on each pane of a
/// floating pane. No CLI flag reads it, and no command or event carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FloatingPaneId(Uuid);

impl FloatingPaneId {
    /// Generate a new time-ordered identifier (`UUIDv7`).
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl Default for FloatingPaneId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for FloatingPaneId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "floating-pane-{}", self.0)
    }
}

/// The layout tree that holds a pane: the tree of a tab, or the tree of a
/// floating pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LayoutAreaId {
    /// The layout tree of the tab `TabId`.
    Tab(TabId),
    /// The layout tree of the floating pane `FloatingPaneId`.
    FloatingPane(FloatingPaneId),
}

/// Identifies a dispatched command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CommandId(Uuid);

impl CommandId {
    /// Generate a new time-ordered identifier (`UUIDv7`).
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }

    /// Wrap an existing UUID without generating a new one.
    #[must_use]
    pub fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    /// Borrow the underlying UUID.
    #[must_use]
    pub fn get_uuid(&self) -> &Uuid {
        &self.0
    }
}

impl Default for CommandId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for CommandId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "command-{}", self.0)
    }
}

/// Identifies an event subscriber.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SubscriberId(Uuid);

impl SubscriberId {
    /// Generate a new time-ordered identifier (`UUIDv7`).
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }

    /// Wrap an existing UUID without generating a new one.
    #[must_use]
    pub fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    /// Borrow the underlying UUID.
    #[must_use]
    pub fn get_uuid(&self) -> &Uuid {
        &self.0
    }
}

impl Default for SubscriberId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for SubscriberId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "subscriber-{}", self.0)
    }
}

/// A session named together with the user whose folder of the shared directory
/// advertises it, as a person types it: `<user id>/<session id>`. Displays as
/// `1001/session-<uuid>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedSessionId {
    /// The user id that owns the folder advertising the session, such as `1001`.
    pub owner_user_id: u32,
    /// The session's id.
    pub session_id: SessionId,
}

impl fmt::Display for OwnedSessionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.owner_user_id, self.session_id)
    }
}

/// The text that names `session_id` to `koshi join`: `<user id>/<session id>`
/// when `owner_user_id` is set, and the session id alone otherwise.
///
/// Example — `Some(1001)` gives `1001/session-01a0…`, and `None` gives
/// `session-01a0…`.
#[must_use]
pub fn format_session_target(session_id: SessionId, owner_user_id: Option<u32>) -> String {
    match owner_user_id {
        Some(owner_user_id) => OwnedSessionId {
            owner_user_id,
            session_id,
        }
        .to_string(),
        None => session_id.to_string(),
    }
}

/// Reads `session_text` as an [`OwnedSessionId`] when it holds a `/`. The part
/// before the first `/` is a user id in decimal with no sign and no leading
/// zero, and the part after it is a session id as [`parse_prefixed_uuid`]
/// reads it with the prefix `session`. `Ok(None)` for text with no `/`.
///
/// Example — `1001/session-01a0…` gives user `1001` and that session, while
/// `quiet-lake` and `session-01a0…` give `Ok(None)`.
///
/// # Errors
/// ``expected `<user id>/session-<uuid>`, such as `1001/session-<uuid>` `` for
/// text with a `/` that is not that form, such as `01001/session-01a0…`,
/// `alice/session-01a0…` or `1001/quiet-lake`.
pub fn parse_owned_session_id(session_text: &str) -> Result<Option<OwnedSessionId>, String> {
    let Some((owner_text, session_id_text)) = session_text.split_once('/') else {
        return Ok(None);
    };
    let owner_user_id = owner_text
        .parse::<u32>()
        .ok()
        .filter(|owner_user_id| owner_user_id.to_string() == owner_text);
    let session_uuid = parse_prefixed_uuid(session_id_text, "session").ok();
    match (owner_user_id, session_uuid) {
        (Some(owner_user_id), Some(session_uuid)) => Ok(Some(OwnedSessionId {
            owner_user_id,
            session_id: SessionId::from_uuid(session_uuid),
        })),
        _ => Err(String::from(
            "expected `<user id>/session-<uuid>`, such as `1001/session-<uuid>`",
        )),
    }
}

/// Reads an identifier a person typed, in either spelling koshi accepts: the
/// prefixed form an identifier prints as, or the UUID on its own.
///
/// `identifier_prefix` is the word before the hyphen, e.g. `"session"`, matched
/// case-sensitively. The uuid part is read by [`Uuid::parse_str`], which
/// accepts the hyphenated form, 32 hex digits with no hyphens, the
/// `urn:uuid:` form, and the braced form.
///
/// Example — `parse_prefixed_uuid("session-01a0…", "session")` and
/// `parse_prefixed_uuid("01a0…", "session")` both read the same uuid, and
/// `parse_prefixed_uuid("pane-01a0…", "session")` fails with
/// ``expected `session-<uuid>` or a bare UUID``.
///
/// # Errors
/// Returns the sentence above when the text is neither spelling.
pub fn parse_prefixed_uuid(identifier_text: &str, identifier_prefix: &str) -> Result<Uuid, String> {
    let uuid_text = identifier_text
        .strip_prefix(identifier_prefix)
        .and_then(|remaining_identifier_text| remaining_identifier_text.strip_prefix('-'))
        .unwrap_or(identifier_text);
    Uuid::parse_str(uuid_text)
        .map_err(|_| format!("expected `{identifier_prefix}-<uuid>` or a bare UUID"))
}

#[cfg(test)]
mod tests;
