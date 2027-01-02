//! Which blocks of a file to fetch before an app asks for them.
//!
//! A file that an app reads in order gets a window of blocks after the last
//! block it read. The window starts at [`FIRST_WINDOW_BLOCK_COUNT`] blocks at
//! the second block read in order. When the app read half of it, or as many
//! blocks as one call fetches, the window is filled again, and it doubles up to
//! [`MAX_WINDOW_BLOCK_COUNT`] blocks. A jump to another place in the file
//! ends the window. While one call to desk takes longer than
//! [`SLOW_CALL_DURATION`], the window halves instead.
//!
//! One call for blocks or small files ahead brings as many blocks as the last
//! such call moved in [`TARGET_CALL_DURATION`], from 1 to
//! [`MAX_CALL_BLOCK_COUNT`]. Before the first call it brings 1 block. Example:
//! a call that moved 256 KiB in 2 s gives calls of 1 block; a call that moved
//! 1 MiB in 100 ms gives calls of 7 blocks.
//!
//! The module is pure: no I/O, no locks, no clock.

use std::collections::HashMap;
use std::ops::Range;
use std::time::Duration;

use koshi_ipc::forward_stream::frame::STREAM_RECEIVE_WINDOW_BYTE_COUNT;

use super::range_cache::RANGE_CACHE_BLOCK_BYTE_COUNT;

#[cfg(test)]
mod tests;

/// The most blocks that one call to desk fetches: 7. Their bytes, with the
/// records before and after them, stay under the receive window of the call's
/// stream.
pub(crate) const MAX_CALL_BLOCK_COUNT: u64 =
    STREAM_RECEIVE_WINDOW_BYTE_COUNT / RANGE_CACHE_BLOCK_BYTE_COUNT - 1;

/// The blocks of the first window.
const FIRST_WINDOW_BLOCK_COUNT: u64 = 4;

/// The most blocks a window holds.
const MAX_WINDOW_BLOCK_COUNT: u64 = 64;

/// How far before or after the next block in order a read still counts as in
/// order, in blocks. The kernel sends the reads of one app side by side.
const REORDERED_BLOCK_COUNT: u64 = 8;

/// The call time above which a window gets smaller.
const SLOW_CALL_DURATION: Duration = Duration::from_secs(1);

/// The time that one call for blocks or small files ahead takes at the rate of
/// the last such call: 500 ms.
const TARGET_CALL_DURATION: Duration = Duration::from_millis(500);

/// The most files whose reads are followed at one time.
const MAX_FOLLOWED_FILE_COUNT: usize = 64;

/// The reads of one file version.
#[derive(Debug, Clone)]
struct FollowedFile {
    file_version: String,
    /// The block after the last block that an app read.
    next_block_index: u64,
    /// The block after the last block of the window.
    window_end_block_index: u64,
    window_block_count: u64,
    /// The stamp of the last read.
    last_read_stamp: u64,
}

/// The followed reads of one session folder.
#[derive(Debug, Default)]
pub(crate) struct ReadAhead {
    followed_file_by_path: HashMap<Vec<String>, FollowedFile>,
    next_stamp: u64,
    is_link_slow: bool,
    /// The file bytes per second that the last call for blocks or small files
    /// ahead moved, or `None` before the first such call.
    last_call_byte_rate: Option<u64>,
}

impl ReadAhead {
    /// Note that an app reads `read_blocks` of the file at `path_names`, and
    /// answer the blocks to fetch ahead. The answer is empty when there is
    /// nothing to fetch. `file_block_count` is the length of the file in
    /// blocks.
    pub(crate) fn note_read(
        &mut self,
        path_names: &[String],
        file_version: &str,
        read_blocks: Range<u64>,
        file_block_count: u64,
    ) -> Range<u64> {
        self.next_stamp += 1;
        let last_read_stamp = self.next_stamp;
        let is_followed = self
            .followed_file_by_path
            .get(path_names)
            .is_some_and(|followed_file| {
                followed_file.file_version == file_version
                    && read_blocks.start <= followed_file.next_block_index + REORDERED_BLOCK_COUNT
                    && read_blocks.end + REORDERED_BLOCK_COUNT >= followed_file.next_block_index
            });
        if !is_followed {
            self.follow_file(
                path_names,
                FollowedFile {
                    file_version: file_version.to_string(),
                    next_block_index: read_blocks.end,
                    window_end_block_index: read_blocks.end,
                    window_block_count: 0,
                    last_read_stamp,
                },
            );
            return 0..0;
        }
        let is_link_slow = self.is_link_slow;
        let Some(followed_file) = self.followed_file_by_path.get_mut(path_names) else {
            return 0..0;
        };
        followed_file.last_read_stamp = last_read_stamp;
        if read_blocks.end <= followed_file.next_block_index {
            return 0..0;
        }
        followed_file.next_block_index = read_blocks.end;
        let window_start = followed_file.window_end_block_index.max(read_blocks.end);
        let remaining_block_count = window_start - read_blocks.end;
        let read_block_count = followed_file
            .window_block_count
            .saturating_sub(remaining_block_count);
        let is_half_read = remaining_block_count * 2 <= followed_file.window_block_count;
        if !is_half_read && read_block_count < MAX_CALL_BLOCK_COUNT {
            return 0..0;
        }
        followed_file.window_block_count = match followed_file.window_block_count {
            0 => FIRST_WINDOW_BLOCK_COUNT,
            window_block_count if is_link_slow => {
                (window_block_count / 2).max(FIRST_WINDOW_BLOCK_COUNT)
            }
            window_block_count => (window_block_count * 2).min(MAX_WINDOW_BLOCK_COUNT),
        };
        let window_end = (read_blocks.end + followed_file.window_block_count)
            .min(file_block_count)
            .max(window_start);
        followed_file.window_end_block_index = window_end;
        window_start..window_end
    }

    /// Note that one call to desk for blocks or small files ahead brought
    /// `answer_byte_count` file bytes in `call_duration`: the rate of the
    /// next calls.
    pub(crate) fn note_call(&mut self, answer_byte_count: u64, call_duration: Duration) {
        self.is_link_slow = call_duration > SLOW_CALL_DURATION;
        let byte_rate =
            u128::from(answer_byte_count) * 1_000_000 / call_duration.as_micros().max(1);
        self.last_call_byte_rate = Some(u64::try_from(byte_rate).unwrap_or(u64::MAX));
    }

    /// The blocks that one call for blocks or small files ahead brings: the
    /// bytes that the rate of the last such call moves in
    /// [`TARGET_CALL_DURATION`], from 1 to [`MAX_CALL_BLOCK_COUNT`]. 1 before the
    /// first call.
    pub(crate) fn get_call_block_count(&self) -> u64 {
        let Some(last_call_byte_rate) = self.last_call_byte_rate else {
            return 1;
        };
        let target_byte_count =
            u128::from(last_call_byte_rate) * TARGET_CALL_DURATION.as_micros() / 1_000_000;
        let target_block_count = target_byte_count / u128::from(RANGE_CACHE_BLOCK_BYTE_COUNT);
        u64::try_from(target_block_count)
            .unwrap_or(MAX_CALL_BLOCK_COUNT)
            .clamp(1, MAX_CALL_BLOCK_COUNT)
    }

    /// The file bytes that the rate of the last call for blocks or small files
    /// ahead moves in `round_trip_duration`. `None` before the first call, and
    /// after a call that moved no byte.
    ///
    /// Example: a call that moved 1 MiB in 1 s, and a round trip of 100 ms,
    /// give `104857`.
    pub(crate) fn compute_round_trip_byte_count(
        &self,
        round_trip_duration: Duration,
    ) -> Option<u64> {
        let last_call_byte_rate = self
            .last_call_byte_rate
            .filter(|byte_rate| *byte_rate > 0)?;
        let round_trip_byte_count =
            u128::from(last_call_byte_rate) * round_trip_duration.as_micros() / 1_000_000;
        Some(u64::try_from(round_trip_byte_count).unwrap_or(u64::MAX))
    }

    /// Whether the last call to desk for blocks ahead took longer than
    /// [`SLOW_CALL_DURATION`].
    pub(crate) fn is_link_slow(&self) -> bool {
        self.is_link_slow
    }

    /// Follow one more file. A full table drops the file read longest ago.
    fn follow_file(&mut self, path_names: &[String], followed_file: FollowedFile) {
        if self.followed_file_by_path.len() >= MAX_FOLLOWED_FILE_COUNT
            && !self.followed_file_by_path.contains_key(path_names)
        {
            let oldest_path = self
                .followed_file_by_path
                .iter()
                .min_by_key(|(_, followed_file)| followed_file.last_read_stamp)
                .map(|(path_names, _)| path_names.clone());
            if let Some(oldest_path) = oldest_path {
                self.followed_file_by_path.remove(&oldest_path);
            }
        }
        self.followed_file_by_path
            .insert(path_names.to_vec(), followed_file);
    }
}
