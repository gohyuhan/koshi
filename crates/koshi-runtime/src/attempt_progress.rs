//! Whether one attempt of a transfer moved bytes, read from the held byte
//! counts that [`send_transfer_files`](crate::transfer_sender::send_transfer_files)
//! and [`receive_transfer_files`](crate::transfer_receiver::receive_transfer_files)
//! report.

#[cfg(test)]
mod tests;

/// The held byte counts one attempt reported. The first count is the bytes
/// held when the attempt started. A later count above the count before it is
/// bytes the attempt moved.
///
/// Example: the counts `3`, `0`, `2` moved bytes at `2`. The counts `5`,
/// `5` moved none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AttemptProgress {
    /// The last count reported, or `None` before the first one.
    last_held_byte_count: Option<u64>,
    /// Whether a count rose above the count before it.
    has_moved_bytes: bool,
}

impl AttemptProgress {
    /// Record `held_byte_count`, the next count the attempt reported.
    pub fn record_held_byte_count(&mut self, held_byte_count: u64) {
        if self
            .last_held_byte_count
            .is_some_and(|last_held_byte_count| held_byte_count > last_held_byte_count)
        {
            self.has_moved_bytes = true;
        }
        self.last_held_byte_count = Some(held_byte_count);
    }

    /// Whether a recorded count rose above the count before it.
    #[must_use]
    pub fn has_moved_bytes(&self) -> bool {
        self.has_moved_bytes
    }
}
