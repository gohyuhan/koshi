//! Which changes on the session machine reach the apps of the viewer machine
//! as change events.
//!
//! An app hears each change that changes what the session folder shows. A save
//! of the viewer itself raises no second event. While the viewer holds an
//! unsent edit of a file, the folder shows the edit, so a change of that file
//! on the session machine raises its event when the edit ends. The module notes
//! a file by its entry id, which stays the same across a rename in the folder.
//!
//! The module makes no I/O and reads no clock.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use koshi_ipc::file_service::{FileEntryKind, FileServiceAttributes};

use super::change_queue::ChangeQueue;
use super::id_table::IdTable;
use super::lock;

#[cfg(test)]
mod tests;

/// The most files whose version one map keeps. A full map is emptied before the
/// next file enters it.
const MAX_NOTED_FILE_COUNT: usize = 4096;

/// One change on the session machine that the viewer's system raises a change
/// event for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMachineChange {
    /// The path of the changed entry: names from a root. Empty for the root
    /// folder.
    pub path_names: Vec<String>,
    /// What changed.
    pub change_kind: SessionMachineChangeKind,
}

/// What changed about the entry of a [`SessionMachineChange`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionMachineChangeKind {
    /// A name that the folder did not show stands there now.
    Created {
        /// The kind of the new entry.
        entry_kind: FileEntryKind,
    },
    /// The bytes of a regular file changed. After a dropped change, it can name
    /// an entry of another kind.
    ContentChanged,
    /// The attributes of an entry changed.
    AttributesChanged,
    /// The entry is gone.
    Removed {
        /// The attributes that the folder showed last.
        last_attributes: FileServiceAttributes,
    },
}

/// The way of a change to the thread that raises the change events.
pub(crate) struct ChangeEvents {
    change_queue: Arc<ChangeQueue>,
    id_table: Arc<Mutex<IdTable>>,
    /// The version of the last save of the viewer, by the id of the file.
    saved_version_by_entry_id: HashMap<u64, String>,
    /// The last version that the session machine reported for a file while the
    /// viewer held an unsent edit of it, by the id of the file.
    held_version_by_entry_id: HashMap<u64, String>,
}

impl ChangeEvents {
    /// The changes of the session folder whose ids `id_table` holds. They go to
    /// `change_queue`.
    pub(crate) fn from_change_queue(
        change_queue: Arc<ChangeQueue>,
        id_table: Arc<Mutex<IdTable>>,
    ) -> Self {
        Self {
            change_queue,
            id_table,
            saved_version_by_entry_id: HashMap::new(),
            held_version_by_entry_id: HashMap::new(),
        }
    }

    fn find_entry_id(&self, path_names: &[String]) -> Option<u64> {
        lock(&self.id_table).find_entry_id_by_path(path_names)
    }

    /// Send `change` to the thread that raises the change events.
    pub(crate) fn send_change(&self, change: SessionMachineChange) {
        self.change_queue.push_change(change);
    }

    /// Take a change that the session machine reported. `file_version` is the
    /// entry's version after the change.
    ///
    /// A content or attribute change of the version that the viewer saved is
    /// dropped. One of a file with an unsent edit is held. A file with no id is
    /// neither.
    pub(crate) fn note_reported_change(
        &mut self,
        change: SessionMachineChange,
        file_version: Option<String>,
        has_unsent_edit: bool,
    ) {
        let is_change_in_place = matches!(
            change.change_kind,
            SessionMachineChangeKind::ContentChanged | SessionMachineChangeKind::AttributesChanged
        );
        let Some(file_version) = file_version.filter(|_| is_change_in_place) else {
            self.send_change(change);
            return;
        };
        let Some(entry_id) = self.find_entry_id(&change.path_names) else {
            self.send_change(change);
            return;
        };
        if self.saved_version_by_entry_id.get(&entry_id) == Some(&file_version) {
            return;
        }
        if has_unsent_edit {
            insert_bounded(&mut self.held_version_by_entry_id, entry_id, file_version);
            return;
        }
        self.send_change(change);
    }

    /// Note that a save of the viewer, finished or undone, gave the file at
    /// `path_names` the version `new_version`. With `is_edit_done`, no newer edit
    /// of the file waits, and a held change of another version is sent. A file
    /// with no id changes nothing.
    pub(crate) fn note_saved_edit(
        &mut self,
        path_names: &[String],
        new_version: &str,
        is_edit_done: bool,
    ) {
        let Some(entry_id) = self.find_entry_id(path_names) else {
            return;
        };
        insert_bounded(
            &mut self.saved_version_by_entry_id,
            entry_id,
            new_version.to_string(),
        );
        if self
            .held_version_by_entry_id
            .get(&entry_id)
            .is_some_and(|held_version| held_version == new_version)
        {
            self.held_version_by_entry_id.remove(&entry_id);
        }
        if is_edit_done && self.held_version_by_entry_id.remove(&entry_id).is_some() {
            self.send_content_change(path_names);
        }
    }

    /// Note that the unsent edit of the file at `path_names` ended with no save
    /// of it. The folder shows the session machine's file again, so the change
    /// is sent.
    pub(crate) fn note_dropped_edit(&mut self, path_names: &[String]) {
        if let Some(entry_id) = self.find_entry_id(path_names) {
            self.held_version_by_entry_id.remove(&entry_id);
        }
        self.send_content_change(path_names);
    }

    fn send_content_change(&self, path_names: &[String]) {
        self.send_change(SessionMachineChange {
            path_names: path_names.to_vec(),
            change_kind: SessionMachineChangeKind::ContentChanged,
        });
    }
}

fn insert_bounded(
    version_by_entry_id: &mut HashMap<u64, String>,
    entry_id: u64,
    file_version: String,
) {
    if version_by_entry_id.len() >= MAX_NOTED_FILE_COUNT {
        version_by_entry_id.clear();
    }
    version_by_entry_id.insert(entry_id, file_version);
}
