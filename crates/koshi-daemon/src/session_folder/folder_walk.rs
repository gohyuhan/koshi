//! When to list a folder with its subfolders before an app asks for them.
//!
//! An app that looks into [`WALKED_FOLDER_COUNT`] folders of one parent folder, each
//! at most [`MAX_WALK_STEP_DURATION`] after the one before it, walks through that
//! parent. The parent is then listed once with its subfolders.
//!
//! The module is pure: no I/O, no locks. The caller gives the time.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;

/// How many folders of one parent an app looks into before the parent counts as
/// walked through.
const WALKED_FOLDER_COUNT: usize = 3;

/// The longest time between two folders of one walk.
const MAX_WALK_STEP_DURATION: Duration = Duration::from_secs(2);

/// The most parent folders that are followed at one time.
const MAX_FOLLOWED_PARENT_COUNT: usize = 64;

/// The folders of one parent that an app looked into.
#[derive(Debug)]
struct WalkedParent {
    folder_names: HashSet<String>,
    last_step_at: Instant,
    /// Whether the parent was given out for a listing.
    is_given_out: bool,
}

/// The walks through the folders of one session folder, on one connection.
#[derive(Debug, Default)]
pub(crate) struct FolderWalks {
    walked_parent_by_path: HashMap<Vec<String>, WalkedParent>,
}

impl FolderWalks {
    /// Note that an app looks into the folder at `folder_path_names`, of which no
    /// listing is kept. Returns the parent folder to list with its subfolders, once
    /// for each parent.
    pub(crate) fn note_unlisted_folder(
        &mut self,
        folder_path_names: &[String],
        looked_at: Instant,
    ) -> Option<Vec<String>> {
        let (folder_name, parent_path_names) = folder_path_names.split_last()?;
        if !self.walked_parent_by_path.contains_key(parent_path_names) {
            self.follow_parent(parent_path_names, looked_at);
        }
        let walked_parent = self.walked_parent_by_path.get_mut(parent_path_names)?;
        let is_step_late = looked_at.saturating_duration_since(walked_parent.last_step_at)
            > MAX_WALK_STEP_DURATION;
        if is_step_late {
            walked_parent.folder_names.clear();
        }
        walked_parent.last_step_at = looked_at;
        if walked_parent.is_given_out {
            return None;
        }
        walked_parent.folder_names.insert(folder_name.clone());
        if walked_parent.folder_names.len() < WALKED_FOLDER_COUNT {
            return None;
        }
        walked_parent.folder_names.clear();
        walked_parent.is_given_out = true;
        Some(parent_path_names.to_vec())
    }

    /// Follow one more parent folder. A full table drops the one with the oldest
    /// step.
    fn follow_parent(&mut self, parent_path_names: &[String], looked_at: Instant) {
        if self.walked_parent_by_path.len() >= MAX_FOLLOWED_PARENT_COUNT {
            let oldest_parent = self
                .walked_parent_by_path
                .iter()
                .min_by_key(|(_, walked_parent)| walked_parent.last_step_at)
                .map(|(parent_path_names, _)| parent_path_names.clone());
            if let Some(oldest_parent) = oldest_parent {
                self.walked_parent_by_path.remove(&oldest_parent);
            }
        }
        self.walked_parent_by_path.insert(
            parent_path_names.to_vec(),
            WalkedParent {
                folder_names: HashSet::new(),
                last_step_at: looked_at,
                is_given_out: false,
            },
        );
    }

    /// Forget every walk: a new connection stands, and no listing of the one before
    /// it is current.
    pub(crate) fn clear(&mut self) {
        self.walked_parent_by_path.clear();
    }
}
