//! The changes that wait for the thread that repeats them on the mounted folder.
//!
//! A change names its folder by the id that the viewer's system knows. The queue
//! drops a change in a folder with no id: no app can wait for a change there. A
//! change that waits while its folder is renamed is given with the new path.
//!
//! The queue holds at most two changes of one entry: its removal, and what stands
//! there after that. A new change of the entry joins the one that waits.
//!
//! Example: 500 saves of `notes.md` while the thread works give one
//! [`SessionMachineChangeKind::ContentChanged`].
//!
//! At most [`MAX_QUEUED_CHANGE_COUNT`] changes wait. The queue drops a new change
//! beyond that, and puts a rescan of its folder at the end of the line. A folder
//! has one rescan in the line at most. A rescan gives a change of the folder
//! itself, and then one for each entry of the folder that has an id. The changes
//! that wait behind a rescan alternate with those of its entries.
//!
//! Example: the change of `srv/a.txt` is dropped, and the viewer's system knows
//! `srv/a.txt` and `srv/docs`. The rescan gives a change of `srv`, of
//! `srv/a.txt` and of `srv/docs`. It gives none for `srv/docs/c.txt`.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex};

use super::change_events::{SessionMachineChange, SessionMachineChangeKind};
use super::id_table::IdTable;
use super::local_store::is_viewer_own_name;
use super::lock;

#[cfg(test)]
mod tests;

/// The most changes that wait at one time.
pub(crate) const MAX_QUEUED_CHANGE_COUNT: usize = 16_384;

/// Which waiting change of which entry a change is.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ChangeSlot {
    folder_entry_id: u64,
    entry_name: String,
    /// Whether the entry goes. A change of an entry that stands otherwise.
    is_removal: bool,
}

/// One place in the line.
enum QueuedNotice {
    /// An entry changed.
    EntryChange {
        change_slot: ChangeSlot,
        change_kind: SessionMachineChangeKind,
    },
    /// The queue dropped a change in the folder with this id.
    FolderRescan(u64),
}

#[derive(Default)]
struct QueuedChanges {
    /// Lowest number first.
    notice_by_number: BTreeMap<u64, QueuedNotice>,
    number_by_slot: HashMap<ChangeSlot, u64>,
    /// The folders with a rescan in the line.
    rescan_folder_entry_ids: HashSet<u64>,
    next_notice_number: u64,
    /// The entries of the folder that is rescanned, which have no change yet.
    remaining_rescan_entry_ids: VecDeque<u64>,
    /// Whether the last change came from the line.
    has_given_queued_change: bool,
    is_closed: bool,
}

/// The queue of one session folder.
pub(crate) struct ChangeQueue {
    id_table: Arc<Mutex<IdTable>>,
    queued_changes: Mutex<QueuedChanges>,
    queue_changed: Condvar,
}

impl ChangeQueue {
    /// An empty queue of the session folder whose ids `id_table` holds. The
    /// queue takes the lock of the table inside its own lock.
    pub(crate) fn from_id_table(id_table: Arc<Mutex<IdTable>>) -> Self {
        Self {
            id_table,
            queued_changes: Mutex::default(),
            queue_changed: Condvar::new(),
        }
    }

    /// Add `change`. It does not wait. A closed queue drops the change. A change
    /// of the root itself and one in a folder with no id are dropped too.
    pub(crate) fn push_change(&self, change: SessionMachineChange) {
        let mut folder_path_names = change.path_names;
        let Some(entry_name) = folder_path_names.pop() else {
            return;
        };
        let found_folder_entry_id = lock(&self.id_table).find_entry_id_by_path(&folder_path_names);
        let Some(folder_entry_id) = found_folder_entry_id else {
            return;
        };
        let mut queued_changes = lock(&self.queued_changes);
        if queued_changes.is_closed {
            return;
        }
        queued_changes.push_change(folder_entry_id, entry_name, change.change_kind);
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

    /// Wait for the next change and take it, with the path that the entry has
    /// now. `None` once the queue is closed.
    pub(crate) fn wait_for_next_change(&self) -> Option<SessionMachineChange> {
        let mut queued_changes = lock(&self.queued_changes);
        loop {
            if queued_changes.is_closed {
                return None;
            }
            let next_change = self.take_next_change(&mut queued_changes);
            if next_change.is_some() {
                return next_change;
            }
            queued_changes = self
                .queue_changed
                .wait(queued_changes)
                .unwrap_or_else(|poison| poison.into_inner());
        }
    }

    /// Take the next change that waits. It leaves out a change of an entry whose
    /// folder has no id any more. `None` when no change is left.
    fn take_next_change(&self, queued_changes: &mut QueuedChanges) -> Option<SessionMachineChange> {
        loop {
            if let Some(entry_id) = queued_changes.take_rescanned_entry_id() {
                let rescanned_change = self.describe_rescanned_entry(entry_id);
                if rescanned_change.is_some() {
                    return rescanned_change;
                }
                continue;
            }
            let id_table = lock(&self.id_table);
            match queued_changes.take_first_notice()? {
                QueuedNotice::EntryChange {
                    change_slot,
                    change_kind,
                } => {
                    if let Some(mut path_names) =
                        id_table.get_path_names(change_slot.folder_entry_id)
                    {
                        path_names.push(change_slot.entry_name);
                        return Some(SessionMachineChange {
                            path_names,
                            change_kind,
                        });
                    }
                }
                QueuedNotice::FolderRescan(folder_entry_id) => {
                    if let Some(path_names) = id_table.get_path_names(folder_entry_id) {
                        queued_changes.remaining_rescan_entry_ids =
                            id_table.list_child_entry_ids(folder_entry_id).into();
                        return Some(SessionMachineChange {
                            path_names,
                            change_kind: SessionMachineChangeKind::AttributesChanged,
                        });
                    }
                }
            }
        }
    }

    /// The change that a rescan gives for the entry `entry_id`. The entry can be
    /// of any kind. `None` for an entry that has no id any more, and for one that
    /// only the viewer's own system uses.
    fn describe_rescanned_entry(&self, entry_id: u64) -> Option<SessionMachineChange> {
        let path_names = lock(&self.id_table).get_path_names(entry_id)?;
        if is_viewer_own_name(path_names.last()?) {
            return None;
        }
        Some(SessionMachineChange {
            path_names,
            change_kind: SessionMachineChangeKind::ContentChanged,
        })
    }
}

impl QueuedChanges {
    fn push_change(
        &mut self,
        folder_entry_id: u64,
        entry_name: String,
        change_kind: SessionMachineChangeKind,
    ) {
        let is_removal = matches!(change_kind, SessionMachineChangeKind::Removed { .. });
        let mut change_slot = ChangeSlot {
            folder_entry_id,
            entry_name,
            is_removal: false,
        };
        if is_removal {
            if let Some(notice_number) = self.number_by_slot.remove(&change_slot) {
                self.notice_by_number.remove(&notice_number);
            }
            change_slot.is_removal = true;
            // The first removal stays.
            if self.number_by_slot.contains_key(&change_slot) {
                return;
            }
        } else {
            let waiting_notice = self
                .number_by_slot
                .get(&change_slot)
                .and_then(|notice_number| self.notice_by_number.get_mut(notice_number));
            if let Some(QueuedNotice::EntryChange {
                change_kind: waiting_kind,
                ..
            }) = waiting_notice
            {
                if get_presence_rank(&change_kind) >= get_presence_rank(waiting_kind) {
                    *waiting_kind = change_kind;
                }
                return;
            }
        }
        if self.number_by_slot.len() >= MAX_QUEUED_CHANGE_COUNT {
            self.queue_folder_rescan(folder_entry_id);
            return;
        }
        self.number_by_slot
            .insert(change_slot.clone(), self.next_notice_number);
        self.push_notice(QueuedNotice::EntryChange {
            change_slot,
            change_kind,
        });
    }

    /// Put a rescan of the folder at the end of the line, unless one waits.
    fn queue_folder_rescan(&mut self, folder_entry_id: u64) {
        if self.rescan_folder_entry_ids.insert(folder_entry_id) {
            self.push_notice(QueuedNotice::FolderRescan(folder_entry_id));
        }
    }

    fn push_notice(&mut self, notice: QueuedNotice) {
        self.notice_by_number
            .insert(self.next_notice_number, notice);
        self.next_notice_number += 1;
    }

    /// Take the next entry of the folder that is rescanned. `None` when no entry
    /// is left, and when it is the turn of a change that waits first in the line.
    fn take_rescanned_entry_id(&mut self) -> Option<u64> {
        let is_change_first = matches!(
            self.notice_by_number.first_key_value(),
            Some((_, QueuedNotice::EntryChange { .. }))
        );
        if is_change_first && !self.has_given_queued_change {
            return None;
        }
        let entry_id = self.remaining_rescan_entry_ids.pop_front()?;
        self.has_given_queued_change = false;
        Some(entry_id)
    }

    /// Take the first notice of the line.
    fn take_first_notice(&mut self) -> Option<QueuedNotice> {
        let (_, notice) = self.notice_by_number.pop_first()?;
        match &notice {
            QueuedNotice::EntryChange { change_slot, .. } => {
                self.number_by_slot.remove(change_slot);
                self.has_given_queued_change = true;
            }
            QueuedNotice::FolderRescan(folder_entry_id) => {
                self.rescan_folder_entry_ids.remove(folder_entry_id);
            }
        }
        Some(notice)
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
