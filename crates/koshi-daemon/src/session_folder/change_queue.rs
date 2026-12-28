//! The changes on the session machine that wait for the thread that raises
//! their change events on the viewer machine.
//!
//! The queue holds at most one removal and one other change for each path. A
//! change of a path that waits already joins the waiting one. Example: 500 saves
//! of `notes.md` on the session machine during one slow replay leave one
//! [`SessionMachineChangeKind::ContentChanged`].
//!
//! At most [`MAX_QUEUED_PATH_CHANGE_COUNT`] changes wait. The queue drops a new
//! change beyond that, and keeps the folder that holds the changed entry. Once
//! no change waits, it gives a change for each such folder, and then one for
//! each entry of the folder that has an id. An entry gets its id when the
//! viewer's system first asks for it.
//!
//! Example: the changes of `srv/a.txt` and `home/b.txt` are dropped. The queue
//! then gives a change of `home`, of each known entry in `home`, of `srv` and of
//! each known entry in `srv`. It gives none for `srv/docs/c.txt`.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Condvar, Mutex};

use super::change_events::{SessionMachineChange, SessionMachineChangeKind};
use super::id_table::{IdTable, MAX_ENTRY_ID_COUNT};
use super::local_store::is_viewer_own_name;
use super::lock;

#[cfg(test)]
mod tests;

/// The most changes that wait at one time.
pub(crate) const MAX_QUEUED_PATH_CHANGE_COUNT: usize = 16_384;

/// The most folders of dropped changes that the queue keeps: one for each id
/// that the viewer can hold. A folder beyond that gives no change.
const MAX_DROPPED_CHANGE_FOLDER_COUNT: usize = MAX_ENTRY_ID_COUNT;

/// Which of the two waiting changes of one path a change is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ChangeSlot {
    /// The entry goes.
    Removal,
    /// The entry appears or changes.
    Presence,
}

/// The entries of one folder whose changes the queue gives next, after it
/// dropped a change in that folder.
struct FolderRescan {
    folder_path_names: Vec<String>,
    /// The names that have no change yet, in name order.
    remaining_entry_names: VecDeque<String>,
}

#[derive(Default)]
struct QueuedChanges {
    /// Lowest number first.
    change_by_number: BTreeMap<u64, SessionMachineChange>,
    number_by_slot: HashMap<(Vec<String>, ChangeSlot), u64>,
    next_change_number: u64,
    /// The folder of each dropped change: names from a root.
    dropped_change_folders: BTreeSet<Vec<String>>,
    folder_rescan: Option<FolderRescan>,
    is_closed: bool,
}

/// The queue of one session folder.
#[derive(Default)]
pub(crate) struct ChangeQueue {
    queued_changes: Mutex<QueuedChanges>,
    queue_changed: Condvar,
}

impl ChangeQueue {
    /// Add `change`. It does not wait. A closed queue drops the change.
    pub(crate) fn push_change(&self, change: SessionMachineChange) {
        let mut queued_changes = lock(&self.queued_changes);
        if queued_changes.is_closed {
            return;
        }
        queued_changes.push_change(change);
        drop(queued_changes);
        self.queue_changed.notify_one();
    }

    /// Drop every change, and end each wait and each later one.
    pub(crate) fn close(&self) {
        *lock(&self.queued_changes) = QueuedChanges {
            is_closed: true,
            ..QueuedChanges::default()
        };
        self.queue_changed.notify_all();
    }

    /// Wait for the next change and take it. The names in the folder of a
    /// dropped change come from `id_table`. `None` once the queue is closed.
    pub(crate) fn wait_for_next_change(
        &self,
        id_table: &Mutex<IdTable>,
    ) -> Option<SessionMachineChange> {
        let mut queued_changes = lock(&self.queued_changes);
        loop {
            if queued_changes.is_closed {
                return None;
            }
            let next_change = queued_changes
                .take_first_change()
                .or_else(|| queued_changes.take_rescanned_change());
            if next_change.is_some() {
                return next_change;
            }
            if let Some(folder_path_names) = queued_changes.dropped_change_folders.pop_first() {
                // Neither lock is taken inside the other.
                drop(queued_changes);
                let mut entry_names = lock(id_table).list_entry_names(&folder_path_names);
                entry_names.retain(|entry_name| !is_viewer_own_name(entry_name));
                queued_changes = lock(&self.queued_changes);
                if queued_changes.is_closed {
                    return None;
                }
                queued_changes.folder_rescan = Some(FolderRescan {
                    folder_path_names: folder_path_names.clone(),
                    remaining_entry_names: entry_names.into(),
                });
                return Some(SessionMachineChange {
                    path_names: folder_path_names,
                    change_kind: SessionMachineChangeKind::AttributesChanged,
                });
            }
            queued_changes = self
                .queue_changed
                .wait(queued_changes)
                .unwrap_or_else(|poison| poison.into_inner());
        }
    }
}

impl QueuedChanges {
    fn push_change(&mut self, change: SessionMachineChange) {
        let removal_slot = (change.path_names.clone(), ChangeSlot::Removal);
        let presence_slot = (change.path_names.clone(), ChangeSlot::Presence);
        let slot = if matches!(change.change_kind, SessionMachineChangeKind::Removed { .. }) {
            if let Some(change_number) = self.number_by_slot.remove(&presence_slot) {
                self.change_by_number.remove(&change_number);
            }
            // The first removal stays.
            if self.number_by_slot.contains_key(&removal_slot) {
                return;
            }
            removal_slot
        } else {
            let waiting_change = self
                .number_by_slot
                .get(&presence_slot)
                .and_then(|change_number| self.change_by_number.get_mut(change_number));
            if let Some(waiting_change) = waiting_change {
                if get_presence_rank(&change.change_kind)
                    >= get_presence_rank(&waiting_change.change_kind)
                {
                    waiting_change.change_kind = change.change_kind;
                }
                return;
            }
            presence_slot
        };
        if self.change_by_number.len() >= MAX_QUEUED_PATH_CHANGE_COUNT {
            self.keep_folder_of_dropped_change(change.path_names);
            return;
        }
        self.number_by_slot.insert(slot, self.next_change_number);
        self.change_by_number
            .insert(self.next_change_number, change);
        self.next_change_number += 1;
    }

    fn take_first_change(&mut self) -> Option<SessionMachineChange> {
        let (_, change) = self.change_by_number.pop_first()?;
        let slot = if matches!(change.change_kind, SessionMachineChangeKind::Removed { .. }) {
            ChangeSlot::Removal
        } else {
            ChangeSlot::Presence
        };
        self.number_by_slot
            .remove(&(change.path_names.clone(), slot));
        Some(change)
    }

    /// Keep the folder that holds the entry `path_names`, whose change the queue
    /// drops. The root folder holds itself.
    fn keep_folder_of_dropped_change(&mut self, mut path_names: Vec<String>) {
        path_names.pop();
        let folder_path_names = path_names;
        if self.dropped_change_folders.contains(&folder_path_names) {
            return;
        }
        if self.dropped_change_folders.len() >= MAX_DROPPED_CHANGE_FOLDER_COUNT {
            tracing::warn!("the apps hear no change of one folder: too many folders changed");
            return;
        }
        self.dropped_change_folders.insert(folder_path_names);
    }

    /// The change of the next entry of the folder that is rescanned. Any kind of
    /// entry gives [`SessionMachineChangeKind::ContentChanged`].
    fn take_rescanned_change(&mut self) -> Option<SessionMachineChange> {
        let folder_rescan = self.folder_rescan.as_mut()?;
        let Some(entry_name) = folder_rescan.remaining_entry_names.pop_front() else {
            self.folder_rescan = None;
            return None;
        };
        let mut path_names = folder_rescan.folder_path_names.clone();
        path_names.push(entry_name);
        Some(SessionMachineChange {
            path_names,
            change_kind: SessionMachineChangeKind::ContentChanged,
        })
    }
}

/// Which of two changes of an entry that stands says more: a new entry, then
/// new bytes, then new attributes.
fn get_presence_rank(change_kind: &SessionMachineChangeKind) -> u8 {
    match change_kind {
        SessionMachineChangeKind::Created { .. } => 2,
        SessionMachineChangeKind::ContentChanged => 1,
        SessionMachineChangeKind::AttributesChanged | SessionMachineChangeKind::Removed { .. } => 0,
    }
}
