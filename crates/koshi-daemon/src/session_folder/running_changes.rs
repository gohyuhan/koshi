//! The changes of one session folder that wait for their answer from desk: a
//! rename, a delete, a create and a mode change.
//!
//! A change queues its paths before its first call, and runs once no earlier
//! change overlaps it. Two changes overlap when a path of one is a path of the
//! other, or stands under it. Work on any other path does not wait.
//!
//! Example: the rename of `docs` to `papers` runs. The delete of
//! `docs/old.txt` waits for it, and the rename of `notes.txt` runs beside it.

use std::cell::Cell;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use super::{lock, OwnNameChange, PendingRename, SharedSessionFolder};

#[cfg(test)]
mod tests;

/// One change and its paths: names from a root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FolderChange {
    /// The entry at `from_path_names` moves to `to_path_names`.
    Rename {
        from_path_names: Vec<String>,
        to_path_names: Vec<String>,
    },
    /// The entry goes.
    Delete { path_names: Vec<String> },
    /// The entry appears.
    Create { path_names: Vec<String> },
    /// The entry gets other permission bits, other times, or both.
    SetAttributes { path_names: Vec<String> },
}

impl FolderChange {
    fn list_paths(&self) -> Vec<&Vec<String>> {
        match self {
            FolderChange::Rename {
                from_path_names,
                to_path_names,
            } => vec![from_path_names, to_path_names],
            FolderChange::Delete { path_names }
            | FolderChange::Create { path_names }
            | FolderChange::SetAttributes { path_names } => vec![path_names],
        }
    }

    /// The names that this change gives an entry or takes from one.
    pub(super) fn list_changed_names(&self) -> Vec<Vec<String>> {
        match self {
            FolderChange::SetAttributes { .. } => Vec::new(),
            _ => self.list_paths().into_iter().cloned().collect(),
        }
    }

    /// Whether `path_names` is a path of this change, or stands under or above
    /// one.
    fn is_near(&self, path_names: &[String]) -> bool {
        self.list_paths().into_iter().any(|changed_path| {
            changed_path.starts_with(path_names) || path_names.starts_with(changed_path)
        })
    }

    fn is_overlapping(&self, other_change: &FolderChange) -> bool {
        other_change
            .list_paths()
            .into_iter()
            .any(|changed_path| self.is_near(changed_path))
    }

    /// Whether this change decides which entry the name `path_names` holds: the
    /// two names of a rename, and each name under the new one.
    pub(super) fn is_moving_name(&self, path_names: &[String]) -> bool {
        match self {
            FolderChange::Rename {
                from_path_names,
                to_path_names,
            } => path_names == from_path_names || path_names.starts_with(to_path_names),
            _ => false,
        }
    }

    /// Whether this change decides which names the folder `folder_path_names`
    /// holds.
    pub(super) fn is_moving_name_in(&self, folder_path_names: &[String]) -> bool {
        match self {
            FolderChange::Rename {
                from_path_names,
                to_path_names,
            } => {
                folder_path_names.starts_with(to_path_names)
                    || [from_path_names, to_path_names]
                        .into_iter()
                        .any(|moved_path| {
                            moved_path
                                .split_last()
                                .is_some_and(|(_, parent_path_names)| {
                                    parent_path_names == folder_path_names
                                })
                        })
            }
            _ => false,
        }
    }

    /// Whether this change gives the entry at `path_names` another path.
    pub(super) fn is_moving_entry(&self, path_names: &[String]) -> bool {
        match self {
            FolderChange::Rename {
                from_path_names, ..
            } => path_names.starts_with(from_path_names),
            _ => false,
        }
    }

    /// Whether the entry at `path_names` goes with this change: a delete, and a
    /// rename over it.
    pub(super) fn is_ending_entry(&self, path_names: &[String]) -> bool {
        match self {
            FolderChange::Rename {
                from_path_names,
                to_path_names,
            } => path_names.starts_with(to_path_names) && !path_names.starts_with(from_path_names),
            FolderChange::Delete { path_names: ended } => path_names.starts_with(ended),
            _ => false,
        }
    }

    /// Whether no edit of the file `path_names` goes to desk during this change.
    pub(super) fn is_holding_edit(&self, path_names: &[String]) -> bool {
        !matches!(self, FolderChange::Create { .. })
            && self
                .list_paths()
                .into_iter()
                .any(|changed_path| path_names.starts_with(changed_path))
    }
}

/// How far one change is.
enum ChangeStage {
    /// It waits for each earlier change that it overlaps.
    Queued,
    Running,
    /// Its answer was lost. The next one that needs its paths learns from desk
    /// whether the rename took place.
    Unsettled(Box<PendingRename>),
}

struct ChangeRecord {
    change_number: u64,
    change: FolderChange,
    change_stage: ChangeStage,
}

struct ChangeTable {
    /// Lowest number first.
    change_records: Vec<ChangeRecord>,
    next_change_number: u64,
    is_closed: bool,
}

/// Every change of one session folder that has not ended.
pub(super) struct RunningChanges {
    change_table: Mutex<ChangeTable>,
    table_changed: Condvar,
}

/// How a wait for changes ended.
pub(super) enum ChangeWait {
    /// No change stands in the way. `has_waited` tells whether one did.
    Free {
        has_waited: bool,
    },
    /// This rename stands in the way, and the caller settles it.
    Unsettled(ChangeTicket, Box<PendingRename>),
    TimedOut,
    /// A change that runs or is unsettled stands in the way, and the request
    /// runs in [`run_without_change_wait`].
    Refused,
    Closed,
}

/// What a thread does when a change stands in the way of its request.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChangeWaitRule {
    /// The request waits for the change.
    Wait,
    /// The wait ends at once with [`ChangeWait::Refused`]. `has_refused` tells
    /// whether one did.
    Refuse { has_refused: bool },
}

thread_local! {
    static CHANGE_WAIT_RULE: Cell<ChangeWaitRule> = const { Cell::new(ChangeWaitRule::Wait) };
}

/// Run `request` on this thread. Each wait for a change of a session folder
/// that it makes ends at once with [`ChangeWait::Refused`]. Returns the answer
/// of `request`, or `None` when a wait was refused. The caller runs a refused
/// request again, so a request changes a file only after its last wait. A run
/// inside another one leaves the answer of the outer run as it is.
///
/// Example: `notes.txt` is being renamed to `papers.txt`. A lookup of
/// `papers.txt` in `request` gives `OutboxEntrySending` at once, and the call
/// returns `None`.
pub(crate) fn run_without_change_wait<Answer>(request: impl FnOnce() -> Answer) -> Option<Answer> {
    let outer_rule = CHANGE_WAIT_RULE.replace(ChangeWaitRule::Refuse { has_refused: false });
    let answer = request();
    let has_refused =
        CHANGE_WAIT_RULE.replace(outer_rule) == ChangeWaitRule::Refuse { has_refused: true };
    (!has_refused).then_some(answer)
}

impl RunningChanges {
    /// The table of a folder that opens with `pending_renames`, each one with
    /// its change number.
    pub(super) fn from_pending_renames(pending_renames: Vec<(u64, PendingRename)>) -> Self {
        let next_change_number = pending_renames
            .iter()
            .map(|(change_number, _)| change_number + 1)
            .max()
            .unwrap_or(1);
        let mut change_records: Vec<ChangeRecord> = pending_renames
            .into_iter()
            .map(|(change_number, pending_rename)| ChangeRecord {
                change_number,
                change: pending_rename.build_change(),
                change_stage: ChangeStage::Unsettled(Box::new(pending_rename)),
            })
            .collect();
        change_records.sort_by_key(|change_record| change_record.change_number);
        RunningChanges {
            change_table: Mutex::new(ChangeTable {
                change_records,
                next_change_number,
                is_closed: false,
            }),
            table_changed: Condvar::new(),
        }
    }

    /// End each wait, and each later one, with [`ChangeWait::Closed`].
    pub(super) fn close(&self) {
        lock(&self.change_table).is_closed = true;
        self.table_changed.notify_all();
    }

    /// Whether `is_searched` holds for a change that runs or is unsettled.
    pub(super) fn has_change(&self, is_searched: impl Fn(&FolderChange) -> bool) -> bool {
        lock(&self.change_table)
            .change_records
            .iter()
            .any(|change_record| {
                !matches!(change_record.change_stage, ChangeStage::Queued)
                    && is_searched(&change_record.change)
            })
    }

    pub(super) fn has_unsettled_rename(&self) -> bool {
        lock(&self.change_table)
            .change_records
            .iter()
            .any(|change_record| matches!(change_record.change_stage, ChangeStage::Unsettled(_)))
    }
}

/// The place of one change in the table. Dropping it ends the change: the
/// watch records that it held are applied, the changes and the requests that wait
/// for it go on, and the edits that it held go to desk.
pub(super) struct ChangeTicket {
    shared: Arc<SharedSessionFolder>,
    change_number: u64,
    is_kept: bool,
    /// Holds the watch records about the names of the change while it runs.
    own_name_change: Option<OwnNameChange>,
}

impl ChangeTicket {
    pub(super) fn get_change_number(&self) -> u64 {
        self.change_number
    }

    /// Hold each watch record about `changed_names` until the change ends.
    pub(super) fn hold_watch_records_of(&mut self, changed_names: Vec<Vec<String>>) {
        self.own_name_change = Some(OwnNameChange::begin(&self.shared, changed_names));
    }

    /// Wait until no earlier change overlaps this one, then run it.
    pub(super) fn wait_for_turn(&self, wait_deadline: Instant) -> ChangeWait {
        let change_number = self.change_number;
        self.shared.wait_until_free(
            wait_deadline,
            |change_table| {
                let own_change = change_table
                    .change_records
                    .iter()
                    .find(|change_record| change_record.change_number == change_number)?;
                change_table.change_records.iter().position(|earlier| {
                    earlier.change_number < change_number
                        && earlier.change.is_overlapping(&own_change.change)
                })
            },
            |change_table| {
                if let Some(own_record) = find_change_record(change_table, change_number) {
                    own_record.change_stage = ChangeStage::Running;
                }
            },
        )
    }

    /// Keep the rename in the table for the next one that needs its paths.
    pub(super) fn leave_unsettled(mut self, pending_rename: Box<PendingRename>) {
        self.own_name_change = None;
        self.is_kept = true;
        if let Some(own_record) = find_change_record(
            &mut lock(&self.shared.running_changes.change_table),
            self.change_number,
        ) {
            own_record.change_stage = ChangeStage::Unsettled(pending_rename);
        }
        self.shared.running_changes.table_changed.notify_all();
    }
}

impl Drop for ChangeTicket {
    fn drop(&mut self) {
        if self.is_kept {
            return;
        }
        self.own_name_change = None;
        let running_changes = &self.shared.running_changes;
        lock(&running_changes.change_table)
            .change_records
            .retain(|change_record| change_record.change_number != self.change_number);
        running_changes.table_changed.notify_all();
        self.shared.wake_outbox_sender();
    }
}

fn find_change_record(
    change_table: &mut ChangeTable,
    change_number: u64,
) -> Option<&mut ChangeRecord> {
    change_table
        .change_records
        .iter_mut()
        .find(|change_record| change_record.change_number == change_number)
}

impl SharedSessionFolder {
    /// Give `change` the next place in the table. It does not run yet.
    pub(super) fn queue_change(self: &Arc<Self>, change: FolderChange) -> ChangeTicket {
        let mut change_table = lock(&self.running_changes.change_table);
        let change_number = change_table.next_change_number;
        change_table.next_change_number += 1;
        change_table.change_records.push(ChangeRecord {
            change_number,
            change,
            change_stage: ChangeStage::Queued,
        });
        ChangeTicket {
            shared: Arc::clone(self),
            change_number,
            is_kept: false,
            own_name_change: None,
        }
    }

    /// Wait while a change that runs or is unsettled matches `is_blocking`.
    pub(super) fn wait_for_blocking_change(
        self: &Arc<Self>,
        is_blocking: impl Fn(&FolderChange) -> bool,
        wait_deadline: Instant,
    ) -> ChangeWait {
        self.wait_until_free(
            wait_deadline,
            |change_table| {
                change_table
                    .change_records
                    .iter()
                    .position(|change_record| {
                        !matches!(change_record.change_stage, ChangeStage::Queued)
                            && is_blocking(&change_record.change)
                    })
            },
            |_| {},
        )
    }

    /// Take the first unsettled rename whose change number is above
    /// `last_change_number`, for its caller to settle.
    pub(super) fn take_unsettled_rename(
        self: &Arc<Self>,
        last_change_number: u64,
    ) -> Option<(ChangeTicket, Box<PendingRename>)> {
        let mut change_table = lock(&self.running_changes.change_table);
        let record_index = change_table
            .change_records
            .iter()
            .position(|change_record| {
                change_record.change_number > last_change_number
                    && matches!(change_record.change_stage, ChangeStage::Unsettled(_))
            })?;
        self.claim_unsettled_rename(&mut change_table.change_records[record_index])
    }

    /// Run the rename of `change_record` again for its caller, when it is
    /// unsettled.
    fn claim_unsettled_rename(
        self: &Arc<Self>,
        change_record: &mut ChangeRecord,
    ) -> Option<(ChangeTicket, Box<PendingRename>)> {
        match std::mem::replace(&mut change_record.change_stage, ChangeStage::Running) {
            ChangeStage::Unsettled(pending_rename) => Some((
                ChangeTicket {
                    shared: Arc::clone(self),
                    change_number: change_record.change_number,
                    is_kept: false,
                    own_name_change: None,
                },
                pending_rename,
            )),
            other_stage => {
                change_record.change_stage = other_stage;
                None
            }
        }
    }

    /// Wait until `find_blocking_index` finds no record, then run `take_turn`
    /// on the same table.
    fn wait_until_free(
        self: &Arc<Self>,
        wait_deadline: Instant,
        find_blocking_index: impl Fn(&ChangeTable) -> Option<usize>,
        take_turn: impl FnOnce(&mut ChangeTable),
    ) -> ChangeWait {
        let mut has_waited = false;
        let mut change_table = lock(&self.running_changes.change_table);
        loop {
            if change_table.is_closed {
                return ChangeWait::Closed;
            }
            let Some(blocking_index) = find_blocking_index(&change_table) else {
                take_turn(&mut change_table);
                return ChangeWait::Free { has_waited };
            };
            if matches!(CHANGE_WAIT_RULE.get(), ChangeWaitRule::Refuse { .. }) {
                CHANGE_WAIT_RULE.set(ChangeWaitRule::Refuse { has_refused: true });
                return ChangeWait::Refused;
            }
            if let Some((change_ticket, pending_rename)) =
                self.claim_unsettled_rename(&mut change_table.change_records[blocking_index])
            {
                return ChangeWait::Unsettled(change_ticket, pending_rename);
            }
            let remaining_wait = wait_deadline.saturating_duration_since(Instant::now());
            if remaining_wait.is_zero() {
                return ChangeWait::TimedOut;
            }
            has_waited = true;
            change_table = self
                .running_changes
                .table_changed
                .wait_timeout(change_table, remaining_wait)
                .unwrap_or_else(|poison| poison.into_inner())
                .0;
        }
    }
}
