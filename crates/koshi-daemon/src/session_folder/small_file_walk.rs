//! Which small files to fetch before an app asks for them.
//!
//! A small file fits one cache block. When an app reads a second small file of
//! one folder, the walk of that app starts: the first window holds the other
//! small files of the folder. Once the app read half of a window, the next
//! window holds twice as many bytes and goes on after it, in walk order, inside
//! the deepest folder that holds every file the walk read. Walk order is the files
//! of a folder by name, then its subfolders by name, each with everything in it.
//! An app that goes on with the first file after that folder takes the walk
//! along. A read of any other file leaves the walk as it is. While one call to
//! desk takes longer than a second, the window halves instead.
//!
//! The files come from the kept listings. A folder with no kept listing counts as
//! empty.
//!
//! The module is pure: no I/O, no locks, no clock.

use std::collections::{HashMap, HashSet};

use super::kept_entries::{KeptEntries, SmallFile};
use super::range_cache::RANGE_CACHE_BLOCK_BYTE_COUNT;

#[cfg(test)]
mod tests;

/// The most bytes of the first window: one call.
pub(crate) const MAX_SMALL_FILE_CALL_BYTE_COUNT: u64 = 8 * RANGE_CACHE_BLOCK_BYTE_COUNT;

/// The most bytes of a window.
const MAX_WINDOW_BYTE_COUNT: u64 = 64 * RANGE_CACHE_BLOCK_BYTE_COUNT;

/// The most walks that are followed at one time.
const MAX_FOLLOWED_WALK_COUNT: usize = 8;

/// The most folders whose last read small file is held.
const MAX_NOTED_FOLDER_COUNT: usize = 64;

/// The small file that an app read last in one folder.
#[derive(Debug)]
struct LastReadFile {
    file_name: String,
    read_stamp: u64,
}

/// The walk of one app over small files.
#[derive(Debug)]
struct SmallFileWalk {
    /// The folder in which the walk started.
    first_folder: Vec<String>,
    /// The deepest folder that holds every file the walk read.
    common_folder: Vec<String>,
    /// The file after which the next window starts, in walk order.
    last_window_file: Vec<String>,
    /// The files of the last window, each with whether an app read it.
    is_read_by_window_file: HashMap<Vec<String>, bool>,
    read_file_count: usize,
    /// The files of the window before the last one.
    earlier_window_files: HashSet<Vec<String>>,
    window_byte_count: u64,
    /// Whether the last search after `last_window_file` found no file.
    is_search_empty: bool,
    last_read_stamp: u64,
}

impl SmallFileWalk {
    /// Whether the app read half of the last window.
    fn is_window_half_read(&self) -> bool {
        self.read_file_count * 2 >= self.is_read_by_window_file.len()
    }

    /// Note a read of the last window's file at `path_names`.
    fn note_window_file_read(&mut self, path_names: &[String], read_stamp: u64) {
        self.last_read_stamp = read_stamp;
        if let Some(is_read) = self.is_read_by_window_file.get_mut(path_names) {
            if !*is_read {
                *is_read = true;
                self.read_file_count += 1;
            }
        }
        self.widen_common_folder(path_names);
    }

    /// Make the common folder hold the file at `path_names` too.
    fn widen_common_folder(&mut self, path_names: &[String]) {
        let shared_name_count = self
            .common_folder
            .iter()
            .zip(path_names)
            .take_while(|(common_name, path_name)| common_name == path_name)
            .count();
        if shared_name_count < self.common_folder.len() {
            self.common_folder.truncate(shared_name_count);
            self.is_search_empty = false;
        }
    }

    /// Whether the app goes on with the file at `path_names`: it read half of the
    /// last window, and the file is the next one in walk order, at most one
    /// folder above the common folder.
    fn is_continued_by(&self, kept_entries: &KeptEntries, path_names: &[String]) -> bool {
        let outer_folder = &self.common_folder[..self.common_folder.len().saturating_sub(1)];
        self.is_window_half_read()
            && path_names.starts_with(outer_folder)
            && kept_entries.is_next_small_file(&self.last_window_file, path_names, outer_folder)
    }

    /// Take the next window: the files after the last window. A search that finds
    /// no file leaves the last window in place.
    fn take_next_window(
        &mut self,
        kept_entries: &KeptEntries,
        is_link_slow: bool,
    ) -> Vec<SmallFile> {
        if self.is_search_empty {
            return Vec::new();
        }
        let next_byte_count = if is_link_slow {
            (self.window_byte_count / 2).max(RANGE_CACHE_BLOCK_BYTE_COUNT)
        } else {
            (self.window_byte_count * 2).min(MAX_WINDOW_BYTE_COUNT)
        };
        let small_files = kept_entries.list_small_files_after(
            &self.last_window_file,
            &self.common_folder,
            next_byte_count,
        );
        let Some(last_file) = small_files.last() else {
            self.is_search_empty = true;
            return small_files;
        };
        self.last_window_file.clone_from(&last_file.path_names);
        self.window_byte_count = next_byte_count;
        self.replace_window(&small_files);
        small_files
    }

    fn replace_window(&mut self, small_files: &[SmallFile]) {
        self.earlier_window_files = self
            .is_read_by_window_file
            .drain()
            .map(|(path, _)| path)
            .collect();
        self.is_read_by_window_file = small_files
            .iter()
            .map(|small_file| (small_file.path_names.clone(), false))
            .collect();
        self.read_file_count = 0;
    }
}

/// The walks over small files of one session folder.
#[derive(Debug, Default)]
pub(crate) struct SmallFileWalks {
    walks: Vec<SmallFileWalk>,
    last_read_file_by_folder: HashMap<Vec<String>, LastReadFile>,
    next_stamp: u64,
}

impl SmallFileWalks {
    /// Note that an app reads the small file at `path_names`, and answer the files
    /// to fetch ahead, in walk order. The answer never holds that file.
    pub(crate) fn note_read(
        &mut self,
        kept_entries: &KeptEntries,
        path_names: &[String],
        is_link_slow: bool,
    ) -> Vec<SmallFile> {
        self.next_stamp += 1;
        let read_stamp = self.next_stamp;
        if let Some(walk) = self
            .walks
            .iter_mut()
            .find(|walk| walk.is_read_by_window_file.contains_key(path_names))
        {
            walk.note_window_file_read(path_names, read_stamp);
            if !walk.is_window_half_read() {
                return Vec::new();
            }
            return walk.take_next_window(kept_entries, is_link_slow);
        }
        if self
            .walks
            .iter()
            .any(|walk| walk.earlier_window_files.contains(path_names))
        {
            return Vec::new();
        }
        if let Some(walk) = self
            .walks
            .iter_mut()
            .find(|walk| walk.is_continued_by(kept_entries, path_names))
        {
            walk.last_read_stamp = read_stamp;
            walk.widen_common_folder(path_names);
            walk.last_window_file = path_names.to_vec();
            walk.is_search_empty = false;
            return walk.take_next_window(kept_entries, is_link_slow);
        }
        self.note_first_reads(kept_entries, path_names, read_stamp)
    }

    /// Note a read that belongs to no walk. The second small file of one folder
    /// starts a walk. In a folder in which a followed walk started, only the
    /// next file after the last read one starts another walk, in the place of
    /// the first.
    fn note_first_reads(
        &mut self,
        kept_entries: &KeptEntries,
        path_names: &[String],
        read_stamp: u64,
    ) -> Vec<SmallFile> {
        let Some((file_name, folder_path_names)) = path_names.split_last() else {
            return Vec::new();
        };
        let Some(previous_file_name) =
            self.replace_last_read_file(folder_path_names, file_name, read_stamp)
        else {
            return Vec::new();
        };
        if previous_file_name == *file_name {
            return Vec::new();
        }
        let mut previous_path_names = folder_path_names.to_vec();
        previous_path_names.push(previous_file_name);
        let has_walk = self
            .walks
            .iter()
            .any(|walk| walk.first_folder == folder_path_names);
        if has_walk
            && !kept_entries.is_next_small_file(&previous_path_names, path_names, folder_path_names)
        {
            return Vec::new();
        }
        self.start_walk(kept_entries, path_names, &previous_path_names, read_stamp)
    }

    /// Set the last read small file of a folder, and return the one before it. A
    /// full table drops the folder read longest ago.
    fn replace_last_read_file(
        &mut self,
        folder_path_names: &[String],
        file_name: &str,
        read_stamp: u64,
    ) -> Option<String> {
        if self.last_read_file_by_folder.len() >= MAX_NOTED_FOLDER_COUNT
            && !self
                .last_read_file_by_folder
                .contains_key(folder_path_names)
        {
            let oldest_folder = self
                .last_read_file_by_folder
                .iter()
                .min_by_key(|(_, last_read_file)| last_read_file.read_stamp)
                .map(|(folder_path_names, _)| folder_path_names.clone());
            if let Some(oldest_folder) = oldest_folder {
                self.last_read_file_by_folder.remove(&oldest_folder);
            }
        }
        self.last_read_file_by_folder
            .insert(
                folder_path_names.to_vec(),
                LastReadFile {
                    file_name: file_name.to_string(),
                    read_stamp,
                },
            )
            .map(|last_read_file| last_read_file.file_name)
    }

    /// Start the walk of an app that read the two files of one folder. The first
    /// window holds the other small files of the folder: those after the file at
    /// `path_names` by name, then those before it. A full table drops the walk
    /// read longest ago.
    fn start_walk(
        &mut self,
        kept_entries: &KeptEntries,
        path_names: &[String],
        previous_path_names: &[String],
        read_stamp: u64,
    ) -> Vec<SmallFile> {
        let folder_path_names = &path_names[..path_names.len() - 1];
        let (small_files, last_window_file) = kept_entries.list_other_small_files(
            path_names,
            previous_path_names,
            MAX_SMALL_FILE_CALL_BYTE_COUNT,
        );
        self.walks
            .retain(|walk| walk.first_folder != folder_path_names);
        if self.walks.len() >= MAX_FOLLOWED_WALK_COUNT {
            let oldest_walk_index = self
                .walks
                .iter()
                .enumerate()
                .min_by_key(|(_, walk)| walk.last_read_stamp)
                .map(|(walk_index, _)| walk_index);
            if let Some(oldest_walk_index) = oldest_walk_index {
                self.walks.swap_remove(oldest_walk_index);
            }
        }
        let mut walk = SmallFileWalk {
            first_folder: folder_path_names.to_vec(),
            common_folder: folder_path_names.to_vec(),
            last_window_file,
            is_read_by_window_file: HashMap::new(),
            read_file_count: 0,
            earlier_window_files: HashSet::new(),
            window_byte_count: small_files
                .iter()
                .map(SmallFile::get_cache_byte_count)
                .sum::<u64>()
                .max(RANGE_CACHE_BLOCK_BYTE_COUNT),
            is_search_empty: false,
            last_read_stamp: read_stamp,
        };
        walk.replace_window(&small_files);
        self.walks.push(walk);
        small_files
    }
}
