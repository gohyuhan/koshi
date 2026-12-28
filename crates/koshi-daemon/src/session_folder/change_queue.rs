//! The changes on the session machine that wait for the thread that raises
//! their change events on the viewer machine.
//!
//! The queue holds at most one removal and one other change for each path. A
//! change of a path that waits already joins the waiting one. Example: 500 saves
//! of `notes.md` on the session machine during one slow replay leave one
//! [`SessionMachineChangeKind::ContentChanged`].
//!
//! At most [`MAX_QUEUED_PATH_CHANGE_COUNT`] changes wait. The queue drops a new
//! change beyond that, and keeps the lowest folder that holds every dropped one.
//! Once no change waits, it gives a change for that folder, for each folder the
//! viewer keeps under it, and for each entry the viewer keeps in them.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Condvar, Mutex};

use koshi_ipc::file_service::FileEntryKind;

use super::change_events::{SessionMachineChange, SessionMachineChangeKind};
use super::kept_entries::{KeptEntries, KeptPosition};
use super::lock;

#[cfg(test)]
mod tests;

/// The most changes that wait at one time.
pub(crate) const MAX_QUEUED_PATH_CHANGE_COUNT: usize = 16_384;

/// Which of the two waiting changes of one path a change is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ChangeSlot {
    /// The entry goes.
    Removal,
    /// The entry appears or changes.
    Presence,
}

/// The read of the kept entries under one folder, after the queue dropped
/// changes under it.
struct Rescan {
    /// The lowest folder that holds every dropped change: names from a root.
    folder_path_names: Vec<String>,
    /// The last kept folder or entry that the rescan gave. `None` before the
    /// first one.
    last_position: Option<KeptPosition>,
}

#[derive(Default)]
struct QueuedChanges {
    /// Lowest number first.
    change_by_number: BTreeMap<u64, SessionMachineChange>,
    number_by_slot: HashMap<(Vec<String>, ChangeSlot), u64>,
    next_change_number: u64,
    rescan: Option<Rescan>,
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

    /// Wait for the next change and take it. A rescan reads `kept_entries`.
    /// `None` once the queue is closed.
    pub(crate) fn wait_for_next_change(
        &self,
        kept_entries: &Mutex<KeptEntries>,
    ) -> Option<SessionMachineChange> {
        let mut queued_changes = lock(&self.queued_changes);
        loop {
            if queued_changes.is_closed {
                return None;
            }
            if let Some(change) = queued_changes.take_first_change() {
                return Some(change);
            }
            if let Some(rescan) = queued_changes.rescan.take() {
                // Neither lock is taken inside the other.
                drop(queued_changes);
                let rescan_step = take_rescan_step(rescan, &lock(kept_entries));
                queued_changes = lock(&self.queued_changes);
                if let Some((change, next_rescan)) = rescan_step {
                    queued_changes.resume_rescan(next_rescan);
                    if change.is_some() && !queued_changes.is_closed {
                        return change;
                    }
                }
                continue;
            }
            queued_changes = self
                .queue_changed
                .wait(queued_changes)
                .unwrap_or_else(|poison| poison.into_inner());
        }
    }
}

/// The next change of `rescan` with the rescan after it, or `None` at its end.
/// The change is `None` for a root folder.
fn take_rescan_step(
    rescan: Rescan,
    kept_entries: &KeptEntries,
) -> Option<(Option<SessionMachineChange>, Rescan)> {
    let (next_position, entry_kind) = kept_entries
        .find_next_present_position(&rescan.folder_path_names, rescan.last_position.as_ref())?;
    let change_kind = if entry_kind == FileEntryKind::RegularFile {
        SessionMachineChangeKind::ContentChanged
    } else {
        SessionMachineChangeKind::AttributesChanged
    };
    let change =
        SessionMachineChange::from_path_names(&next_position.build_path_names(), change_kind);
    Some((
        change,
        Rescan {
            folder_path_names: rescan.folder_path_names,
            last_position: Some(next_position),
        },
    ))
}

impl QueuedChanges {
    fn push_change(&mut self, change: SessionMachineChange) {
        let path_names = change.build_path_names();
        let removal_slot = (path_names.clone(), ChangeSlot::Removal);
        let presence_slot = (path_names, ChangeSlot::Presence);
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
            self.widen_rescan(change.folder_path_names);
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
            .remove(&(change.build_path_names(), slot));
        Some(change)
    }

    /// Start the rescan again, over the folder that holds `folder_path_names`
    /// and the folder of the rescan that waits.
    fn widen_rescan(&mut self, mut folder_path_names: Vec<String>) {
        if let Some(rescan) = &self.rescan {
            let shared_name_count = folder_path_names
                .iter()
                .zip(&rescan.folder_path_names)
                .take_while(|(dropped_name, rescanned_name)| dropped_name == rescanned_name)
                .count();
            folder_path_names.truncate(shared_name_count);
        }
        self.rescan = Some(Rescan {
            folder_path_names,
            last_position: None,
        });
    }

    /// Keep `rescan` for its next step. When the queue dropped a change during
    /// the last step, the rescan starts again over both folders.
    fn resume_rescan(&mut self, rescan: Rescan) {
        if self.rescan.is_some() {
            self.widen_rescan(rescan.folder_path_names);
        } else {
            self.rescan = Some(rescan);
        }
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
