//! Which changes on the session machine reach the apps of the viewer machine
//! as change events.
//!
//! An app hears each change that changes what the session folder shows. A save
//! of the viewer itself raises no second event. While the viewer holds an
//! unsent edit of a file, the folder shows the edit, so a change of that file
//! on the session machine raises its event when the edit ends.
//!
//! The module is pure: no I/O, no locks, no clock.

use std::collections::HashMap;
use std::sync::mpsc::Sender;

use koshi_ipc::file_service::{FileEntryKind, FileServiceAttributes};

#[cfg(test)]
mod tests;

/// The most paths whose file version one map keeps. A full map is emptied
/// before the next path enters it.
const MAX_NOTED_PATH_COUNT: usize = 4096;

/// One change on the session machine that the viewer's system raises a change
/// event for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMachineChange {
    /// The folder of the changed entry: names from a root.
    pub folder_path_names: Vec<String>,
    /// The stored name of the changed entry.
    pub entry_name: String,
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
    /// The bytes of a regular file changed.
    ContentChanged,
    /// The attributes of an entry changed.
    AttributesChanged,
    /// The entry is gone.
    Removed {
        /// The attributes that the folder showed last.
        last_attributes: FileServiceAttributes,
    },
}

impl SessionMachineChange {
    /// A change of the entry at `path_names`. `None` for the root folder.
    pub(crate) fn from_path_names(
        path_names: &[String],
        change_kind: SessionMachineChangeKind,
    ) -> Option<Self> {
        let (entry_name, folder_path_names) = path_names.split_last()?;
        Some(Self {
            folder_path_names: folder_path_names.to_vec(),
            entry_name: entry_name.clone(),
            change_kind,
        })
    }

    /// The path of the changed entry: names from a root.
    pub(crate) fn build_path_names(&self) -> Vec<String> {
        let mut path_names = self.folder_path_names.clone();
        path_names.push(self.entry_name.clone());
        path_names
    }
}

/// The way of a change to the thread that raises the change events.
#[derive(Default)]
pub(crate) struct ChangeEvents {
    change_sender: Option<Sender<SessionMachineChange>>,
    /// The version of the last save of the viewer, by path.
    saved_version_by_path: HashMap<Vec<String>, String>,
    /// The last version that the session machine reported for a file while the
    /// viewer held an unsent edit of it, by path.
    held_version_by_path: HashMap<Vec<String>, String>,
}

impl ChangeEvents {
    pub(crate) fn set_change_sender(&mut self, change_sender: Sender<SessionMachineChange>) {
        self.change_sender = Some(change_sender);
    }

    pub(crate) fn clear_change_sender(&mut self) {
        self.change_sender = None;
    }

    /// Send `change` to the thread that raises the change events. With no such
    /// thread, the change is dropped.
    pub(crate) fn send_change(&self, change: SessionMachineChange) {
        if let Some(change_sender) = &self.change_sender {
            let _ = change_sender.send(change);
        }
    }

    /// Take a change that the session machine reported. `file_version` is the
    /// entry's version after the change.
    ///
    /// A content or attribute change of the version that the viewer saved is
    /// dropped. One of a file with an unsent edit is held.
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
        let path_names = change.build_path_names();
        if self.saved_version_by_path.get(&path_names) == Some(&file_version) {
            return;
        }
        if has_unsent_edit {
            insert_bounded(&mut self.held_version_by_path, path_names, file_version);
            return;
        }
        self.send_change(change);
    }

    /// Note that a save of the viewer gave the file at `path_names` the version
    /// `new_version`. With `is_edit_done`, no newer edit of the file waits, and
    /// a held change of another version is sent.
    pub(crate) fn note_saved_edit(
        &mut self,
        path_names: &[String],
        new_version: &str,
        is_edit_done: bool,
    ) {
        insert_bounded(
            &mut self.saved_version_by_path,
            path_names.to_vec(),
            new_version.to_string(),
        );
        if self
            .held_version_by_path
            .get(path_names)
            .is_some_and(|held_version| held_version == new_version)
        {
            self.held_version_by_path.remove(path_names);
        }
        if is_edit_done && self.held_version_by_path.remove(path_names).is_some() {
            self.send_content_change(path_names);
        }
    }

    /// Note that the unsent edit of the file at `path_names` ended with no save
    /// of it. The folder shows the session machine's file again, so the change
    /// is sent.
    pub(crate) fn note_dropped_edit(&mut self, path_names: &[String]) {
        self.held_version_by_path.remove(path_names);
        self.send_content_change(path_names);
    }

    fn send_content_change(&self, path_names: &[String]) {
        if let Some(change) = SessionMachineChange::from_path_names(
            path_names,
            SessionMachineChangeKind::ContentChanged,
        ) {
            self.send_change(change);
        }
    }
}

fn insert_bounded(
    version_by_path: &mut HashMap<Vec<String>, String>,
    path_names: Vec<String>,
    file_version: String,
) {
    if version_by_path.len() >= MAX_NOTED_PATH_COUNT {
        version_by_path.clear();
    }
    version_by_path.insert(path_names, file_version);
}
