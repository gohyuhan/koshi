//! Which blocks of a file to fetch before an app asks for them.
//!
//! A file that an app reads in order gets a window of blocks after the last
//! block it read. The window starts at [`FIRST_WINDOW_BLOCK_COUNT`] blocks at
//! the second block read in order, and doubles up to
//! [`MAX_WINDOW_BLOCK_COUNT`] blocks. A jump to another place in the file
//! ends the window. While one call to desk takes longer than
//! [`SLOW_CALL_DURATION`], the window halves instead.
//!
//! The module is pure: no I/O, no locks, no clock.

use std::collections::HashMap;
use std::ops::Range;
use std::time::Duration;

#[cfg(test)]
mod tests;

/// The blocks of the first window.
const FIRST_WINDOW_BLOCK_COUNT: u64 = 4;

/// The most blocks a window holds.
const MAX_WINDOW_BLOCK_COUNT: u64 = 64;

/// How far before or after the next block in order a read still counts as in
/// order, in blocks. The kernel sends the reads of one app side by side.
const REORDERED_BLOCK_COUNT: u64 = 8;

/// The call time above which a window gets smaller.
const SLOW_CALL_DURATION: Duration = Duration::from_secs(1);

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
        if remaining_block_count * 2 > followed_file.window_block_count {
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

    /// Note how long one call to desk for blocks ahead took.
    pub(crate) fn note_call_duration(&mut self, call_duration: Duration) {
        self.is_link_slow = call_duration > SLOW_CALL_DURATION;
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
