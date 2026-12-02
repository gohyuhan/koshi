//! What a pane download offers, as the session tells the receiving viewer.

use serde::{Deserialize, Serialize};

/// What a download offer holds, as the receiving viewer shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadOfferSummary {
    /// The name of the first top-level entry, as the session machine names
    /// it: `report.pdf`. The viewer filters it with
    /// [`sanitize_reported_text`](crate::text::sanitize_reported_text)
    /// before it shows it.
    pub first_entry_name: String,
    /// How many top-level files and folders the offer holds: `1` for one file
    /// or one folder.
    pub top_level_entry_count: u32,
    /// The sum of the byte counts of every file the offer holds.
    pub total_byte_count: u64,
}
