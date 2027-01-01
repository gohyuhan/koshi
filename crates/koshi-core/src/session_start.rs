//! What a session started by a command from another machine keeps about that
//! start.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The id a viewer makes for one start of a session: a random UUID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionStartId(pub Uuid);

/// The start of a session that a command from another machine asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStartRecord {
    /// The id the viewer sent with the start.
    pub session_start_id: SessionStartId,
    /// The name of the grant that asked for the start.
    pub granted_identity: String,
    /// The hash of the secret of that grant.
    pub grant_token_hash: String,
}
