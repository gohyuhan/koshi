//! The id table of one session folder: one 64-bit id per session
//! machine path an app reached, the use order that evicts the
//! longest-unused leaf, and the framed journal in the `ids` file that
//! carries the table, the served version of each file with an id, and
//! the id counter across a router restart.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use koshi_ipc::file_service::{validate_path_names, FileEntryKind, FileServiceAttributes};
use koshi_observability::repeated_warning::WarningRateLimiter;
use koshi_storage::atomic::write_atomic;
use koshi_storage::disk_sync::{sync_file, SyncStrength};
use serde::{Deserialize, Serialize};

use super::SessionFolderError;

#[cfg(test)]
mod tests;

/// The id of the session folder root.
pub(crate) const ROOT_ENTRY_ID: u64 = 1;

/// The most ids the table holds at once.
pub(crate) const MAX_ENTRY_ID_COUNT: usize = 1_000_000;

/// Extra operations the journal may hold past one snapshot entry before
/// the whole table is rewritten.
const COMPACTION_EXTRA_OPERATION_COUNT: usize = 1024;

/// The magic bytes that start every journal frame.
const JOURNAL_FRAME_MAGIC: [u8; 4] = *b"KID1";

/// The journal frame format number.
const IDS_JOURNAL_FORMAT_VERSION: u32 = 1;

/// The bytes before a journal frame payload: magic, payload length, header
/// checksum, and payload checksum.
const JOURNAL_FRAME_HEADER_BYTE_COUNT: usize = 16;

/// The first byte of the journal frame payload length.
const JOURNAL_FRAME_PAYLOAD_LENGTH_OFFSET: usize = 4;

/// The first byte of the journal frame header checksum.
const JOURNAL_FRAME_HEADER_CHECKSUM_OFFSET: usize = 8;

/// The first byte of the journal frame payload checksum.
const JOURNAL_FRAME_PAYLOAD_CHECKSUM_OFFSET: usize = 12;

/// The version of a regular file whose bytes a read on this machine gave, or
/// that the viewer's own last change left, with the length and the mode of that
/// version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ServedFile {
    pub file_version: String,
    pub file_length_bytes: u64,
    pub unix_mode: u32,
}

/// One frame of the `ids` journal.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JournalFrame {
    journal_format: u32,
    frame_body: JournalFrameBody,
}

/// The body of one journal frame.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
enum JournalFrameBody {
    Snapshot(SnapshotFrame),
    Commit { operations: Vec<JournalOperation> },
}

/// The whole id table in one frame.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotFrame {
    records: Vec<SnapshotRecord>,
    served_files: Vec<SnapshotServedFile>,
    next_entry_id: u64,
}

/// One record in a snapshot, in use order from oldest to newest.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotRecord {
    entry_id: u64,
    parent_entry_id: u64,
    entry_name: String,
}

/// One served version in a snapshot.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotServedFile {
    served_entry_id: u64,
    file_version: String,
    file_length_bytes: u64,
    unix_mode: u32,
}

/// One table change in a commit frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum JournalOperation {
    InsertRecord {
        entry_id: u64,
        parent_entry_id: u64,
        entry_name: String,
    },
    LeaveRecord {
        left_entry_id: u64,
    },
    SetServedFile {
        served_entry_id: u64,
        file_version: String,
        file_length_bytes: u64,
        unix_mode: u32,
    },
    ForgetServedFile {
        forgotten_entry_id: u64,
    },
}

/// One id's place in the tree: its parent id and its name in the
/// parent folder.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IdRecord {
    /// The parent entry id. The root's parent is the root itself.
    parent_entry_id: u64,
    /// The entry's name in its parent folder. Empty at the root.
    entry_name: String,
}

/// The id table in memory.
pub(crate) struct IdTable {
    /// Every live record by entry id.
    record_by_entry_id: HashMap<u64, IdRecord>,
    /// The entry id of one (parent, name) pair.
    entry_id_by_parent_and_name: HashMap<(u64, String), u64>,
    /// Live child ids by parent id. An id with no entry here, or an
    /// empty set, is a leaf.
    child_entry_ids_by_parent_entry_id: HashMap<u64, HashSet<u64>>,
    /// The last touch stamp of each live id; higher is more recent.
    use_stamp_by_entry_id: HashMap<u64, u64>,
    /// The next stamp to hand out.
    next_use_stamp: u64,
    /// The next id to assign. Only grows.
    next_entry_id: u64,
    /// Entry ids by use stamp, smallest stamp first. Every
    /// touch, insert and removal keeps this index in step with
    /// `use_stamp_by_entry_id`, so the longest-unused leaf is
    /// the first non-root entry.
    entry_id_by_use_stamp: BTreeMap<u64, u64>,
    /// The served version of each live id that keeps one. An id that leaves
    /// the table leaves this map too.
    served_file_by_entry_id: HashMap<u64, ServedFile>,
}

/// The journal file and its append handle for one session folder.
struct IdJournal {
    /// The path of the `ids` file.
    ids_file_path: PathBuf,
    /// The append handle of the `ids` file, or `None` when the next write
    /// opens it.
    append_file: Option<File>,
    /// The journal file length in bytes that the last successful write or
    /// replay established.
    file_byte_count: u64,
    /// The number of journal entries the file holds: snapshot entries plus
    /// committed operations.
    stored_operation_count: usize,
    /// Whether the table holds served versions that the file does not hold.
    served_state_unpersisted: bool,
    /// Rate limit for the warning of a served version that could not be
    /// written.
    write_failure_warning: WarningRateLimiter,
    /// Test-only switch that makes the next snapshot rewrite fail.
    #[cfg(test)]
    fail_next_snapshot_write: bool,
    /// Test-only switch that makes the next snapshot rewrite report a parent
    /// directory sync failure after it replaces the directory entry.
    #[cfg(test)]
    fail_next_snapshot_write_after_replace: bool,
    /// Test-only switch that makes the next commit append fail.
    #[cfg(test)]
    fail_next_append_write: bool,
}

/// The id table store of one session folder.
pub(crate) struct IdTableStore {
    /// The live table, shared with readers that touch ids.
    id_table: Arc<Mutex<IdTable>>,
    /// Serializes every mutation and every journal write.
    journal: Mutex<IdJournal>,
    /// The first fatal journal error, kept for every later call.
    state_error: OnceLock<String>,
}

impl IdTable {
    fn new_empty() -> IdTable {
        let mut id_table = IdTable {
            record_by_entry_id: HashMap::new(),
            entry_id_by_parent_and_name: HashMap::new(),
            child_entry_ids_by_parent_entry_id: HashMap::new(),
            use_stamp_by_entry_id: HashMap::new(),
            next_use_stamp: 0,
            next_entry_id: ROOT_ENTRY_ID + 1,
            entry_id_by_use_stamp: BTreeMap::new(),
            served_file_by_entry_id: HashMap::new(),
        };
        id_table.insert_record(ROOT_ENTRY_ID, ROOT_ENTRY_ID, "");
        id_table
    }

    /// Whether every record's parent chain reaches the root with no
    /// cycle and no unknown parent.
    fn has_rooted_parent_chains(&self) -> bool {
        if !self.record_by_entry_id.contains_key(&ROOT_ENTRY_ID) {
            return false;
        }
        let mut rooted_entry_ids: HashSet<u64> =
            HashSet::with_capacity(self.record_by_entry_id.len());
        let mut pending_parent_entry_ids = vec![ROOT_ENTRY_ID];
        while let Some(parent_entry_id) = pending_parent_entry_ids.pop() {
            if !rooted_entry_ids.insert(parent_entry_id) {
                continue;
            }
            let Some(child_entry_ids) = self
                .child_entry_ids_by_parent_entry_id
                .get(&parent_entry_id)
            else {
                continue;
            };
            for child_entry_id in child_entry_ids {
                if self.record_by_entry_id.contains_key(child_entry_id) {
                    pending_parent_entry_ids.push(*child_entry_id);
                }
            }
        }
        rooted_entry_ids.len() == self.record_by_entry_id.len()
    }

    /// Drop every record and index entry.
    fn clear_records(&mut self) {
        self.record_by_entry_id.clear();
        self.entry_id_by_parent_and_name.clear();
        self.child_entry_ids_by_parent_entry_id.clear();
        self.use_stamp_by_entry_id.clear();
        self.entry_id_by_use_stamp.clear();
        self.next_use_stamp = 0;
        self.next_entry_id = ROOT_ENTRY_ID + 1;
        self.served_file_by_entry_id.clear();
    }

    /// Insert one record with a fresh use stamp.
    fn insert_record(&mut self, entry_id: u64, parent_entry_id: u64, entry_name: &str) {
        self.record_by_entry_id.insert(
            entry_id,
            IdRecord {
                parent_entry_id,
                entry_name: entry_name.to_string(),
            },
        );
        self.entry_id_by_parent_and_name
            .insert((parent_entry_id, entry_name.to_string()), entry_id);
        self.child_entry_ids_by_parent_entry_id
            .entry(parent_entry_id)
            .or_default()
            .insert(entry_id);
        self.use_stamp_by_entry_id
            .insert(entry_id, self.next_use_stamp);
        self.entry_id_by_use_stamp
            .insert(self.next_use_stamp, entry_id);
        self.next_use_stamp += 1;
    }

    /// Remove one record, its name index entry, its use stamp, its served
    /// version, and its place in its parent's child set. A parent child set
    /// left empty is removed. The record's own child set stays. Returns the
    /// removed record.
    fn remove_record(&mut self, entry_id: u64) -> Option<IdRecord> {
        let record = self.record_by_entry_id.remove(&entry_id)?;
        self.served_file_by_entry_id.remove(&entry_id);
        self.entry_id_by_parent_and_name
            .remove(&(record.parent_entry_id, record.entry_name.clone()));
        if let Some(child_entry_ids) = self
            .child_entry_ids_by_parent_entry_id
            .get_mut(&record.parent_entry_id)
        {
            child_entry_ids.remove(&entry_id);
            if child_entry_ids.is_empty() {
                self.child_entry_ids_by_parent_entry_id
                    .remove(&record.parent_entry_id);
            }
        }
        if let Some(previous_stamp) = self.use_stamp_by_entry_id.remove(&entry_id) {
            self.entry_id_by_use_stamp.remove(&previous_stamp);
        }
        Some(record)
    }

    /// The path names of `entry_id`, from the root. `None` when the
    /// table holds no such id.
    pub(crate) fn get_path_names(&self, entry_id: u64) -> Option<Vec<String>> {
        let mut entry_names: Vec<String> = Vec::new();
        let mut current_entry_id = entry_id;
        let mut step_count = 0usize;
        loop {
            if current_entry_id == ROOT_ENTRY_ID {
                if !self.record_by_entry_id.contains_key(&ROOT_ENTRY_ID) {
                    return None;
                }
                break;
            }
            let record = self.record_by_entry_id.get(&current_entry_id)?;
            entry_names.push(record.entry_name.clone());
            current_entry_id = record.parent_entry_id;
            step_count += 1;
            if step_count > self.record_by_entry_id.len() {
                return None;
            }
        }
        entry_names.reverse();
        Some(entry_names)
    }

    /// Stamp `entry_id` and every ancestor, in that order.
    pub(crate) fn touch_entry(&mut self, entry_id: u64) {
        let mut current_entry_id = entry_id;
        let mut visited_entry_count = 0usize;
        loop {
            if let Some(previous_stamp) = self.use_stamp_by_entry_id.remove(&current_entry_id) {
                self.entry_id_by_use_stamp.remove(&previous_stamp);
                let new_stamp = self.next_use_stamp;
                self.next_use_stamp += 1;
                self.use_stamp_by_entry_id
                    .insert(current_entry_id, new_stamp);
                self.entry_id_by_use_stamp
                    .insert(new_stamp, current_entry_id);
            }
            if current_entry_id == ROOT_ENTRY_ID {
                return;
            }
            let Some(record) = self.record_by_entry_id.get(&current_entry_id) else {
                return;
            };
            visited_entry_count += 1;
            if visited_entry_count > self.record_by_entry_id.len() {
                return;
            }
            current_entry_id = record.parent_entry_id;
        }
    }

    /// Every descendant id of `entry_id`, in no set order.
    fn descendant_entry_ids(&self, entry_id: u64) -> Vec<u64> {
        let mut descendant_ids = Vec::new();
        let mut pending_parent_ids = vec![entry_id];
        while let Some(parent_entry_id) = pending_parent_ids.pop() {
            let Some(child_entry_ids) = self
                .child_entry_ids_by_parent_entry_id
                .get(&parent_entry_id)
            else {
                continue;
            };
            for child_entry_id in child_entry_ids {
                descendant_ids.push(*child_entry_id);
                pending_parent_ids.push(*child_entry_id);
            }
        }
        descendant_ids
    }

    /// The parent id of `entry_id`, when the entry has one.
    pub(crate) fn parent_entry_id(&self, entry_id: u64) -> Option<u64> {
        if entry_id == ROOT_ENTRY_ID {
            return None;
        }
        self.record_by_entry_id
            .get(&entry_id)
            .map(|record| record.parent_entry_id)
    }

    /// The standing id of (`parent_entry_id`, `entry_name`), with no
    /// touch. `None` when the table holds no id for the pair.
    pub(crate) fn find_entry_id(&self, parent_entry_id: u64, entry_name: &str) -> Option<u64> {
        self.entry_id_by_parent_and_name
            .get(&(parent_entry_id, entry_name.to_string()))
            .copied()
    }

    /// The standing id of the entry at `path_names`, names from the root, with
    /// no touch. `None` when a name of the path has no id.
    pub(crate) fn find_entry_id_by_path(&self, path_names: &[String]) -> Option<u64> {
        path_names
            .iter()
            .try_fold(ROOT_ENTRY_ID, |parent_entry_id, entry_name| {
                self.find_entry_id(parent_entry_id, entry_name)
            })
    }

    /// The id of each entry that stands directly in the folder
    /// `folder_entry_id`, lowest first, with no touch.
    pub(crate) fn list_child_entry_ids(&self, folder_entry_id: u64) -> Vec<u64> {
        let mut child_entry_ids: Vec<u64> = self
            .child_entry_ids_by_parent_entry_id
            .get(&folder_entry_id)
            .into_iter()
            .flatten()
            .copied()
            // The root is its own parent.
            .filter(|child_entry_id| *child_entry_id != ROOT_ENTRY_ID)
            .collect();
        child_entry_ids.sort_unstable();
        child_entry_ids
    }

    /// Validate the parent and counter before a new assignment.
    fn can_assign(&self, parent_entry_id: u64) -> bool {
        self.record_by_entry_id.contains_key(&parent_entry_id) && self.next_entry_id < u64::MAX
    }

    /// Assign the id of (`parent_entry_id`, `entry_name`): the
    /// standing id when the pair holds one, else a fresh id from the
    /// counter, evicting the longest-unused leaf first when the
    /// table stands at its limit. Either way the id and its
    /// ancestors are touched. Applies each table change and returns its
    /// journal operation.
    fn assign_entry_id_with_operation(
        &mut self,
        parent_entry_id: u64,
        entry_name: &str,
    ) -> Option<(u64, Vec<JournalOperation>)> {
        if let Some(standing_entry_id) = self.find_entry_id(parent_entry_id, entry_name) {
            self.touch_entry(standing_entry_id);
            return Some((standing_entry_id, Vec::new()));
        }
        if !self.can_assign(parent_entry_id) {
            return None;
        }
        let mut operations = Vec::new();
        if self.record_by_entry_id.len() >= MAX_ENTRY_ID_COUNT {
            self.touch_entry(parent_entry_id);
            let least_recently_used_leaf_id =
                self.least_recently_used_leaf_id_outside_entry_ancestors(parent_entry_id)?;
            self.remove_record(least_recently_used_leaf_id);
            operations.push(JournalOperation::LeaveRecord {
                left_entry_id: least_recently_used_leaf_id,
            });
        }
        let entry_id = self.next_entry_id;
        self.next_entry_id = self.next_entry_id.saturating_add(1);
        self.insert_record(entry_id, parent_entry_id, entry_name);
        operations.push(JournalOperation::InsertRecord {
            entry_id,
            parent_entry_id,
            entry_name: entry_name.to_string(),
        });
        self.touch_entry(entry_id);
        Some((entry_id, operations))
    }

    /// Remove `entry_id` and every descendant id from the table and
    /// return the leave operation for each. Returns the removed ids: the
    /// descendants, then `entry_id`. Empty when `entry_id` is the root
    /// or the table holds no such id.
    fn remove_entry_subtree_with_operations(
        &mut self,
        entry_id: u64,
    ) -> (Vec<u64>, Vec<JournalOperation>) {
        if entry_id == ROOT_ENTRY_ID || !self.record_by_entry_id.contains_key(&entry_id) {
            return (Vec::new(), Vec::new());
        }
        let mut removed_entry_ids = self.descendant_entry_ids(entry_id);
        removed_entry_ids.push(entry_id);
        let mut operations = Vec::with_capacity(removed_entry_ids.len());
        for removed_entry_id in &removed_entry_ids {
            self.remove_record(*removed_entry_id);
            operations.push(JournalOperation::LeaveRecord {
                left_entry_id: *removed_entry_id,
            });
        }
        (removed_entry_ids, operations)
    }

    /// Move `entry_id` and its descendants under `new_parent_entry_id`
    /// with `new_entry_name`. The moved id keeps its served version. A
    /// different id at that name is removed with its descendants. Returns the
    /// removed ids and the journal operations, or `None` when `entry_id` is
    /// the root, the table holds no such id, `new_parent_entry_id` is not a
    /// record in the table, or `new_parent_entry_id` is `entry_id` or a
    /// descendant of `entry_id`.
    fn move_entry_id_with_operations(
        &mut self,
        entry_id: u64,
        new_parent_entry_id: u64,
        new_entry_name: &str,
    ) -> Option<(Vec<u64>, Vec<JournalOperation>)> {
        if entry_id == ROOT_ENTRY_ID
            || !self.record_by_entry_id.contains_key(&entry_id)
            || !self.record_by_entry_id.contains_key(&new_parent_entry_id)
        {
            return None;
        }
        let mut ancestor_entry_id = Some(new_parent_entry_id);
        let mut visited_entry_count = 0usize;
        while let Some(current_entry_id) = ancestor_entry_id {
            if current_entry_id == entry_id {
                return None;
            }
            if current_entry_id == ROOT_ENTRY_ID {
                break;
            }
            visited_entry_count += 1;
            if visited_entry_count > self.record_by_entry_id.len() {
                return None;
            }
            ancestor_entry_id = self
                .record_by_entry_id
                .get(&current_entry_id)
                .map(|record| record.parent_entry_id);
        }
        let standing_entry_id = self.find_entry_id(new_parent_entry_id, new_entry_name);
        let served_file = self.served_file_by_entry_id.remove(&entry_id);
        self.remove_record(entry_id);
        let mut operations = vec![JournalOperation::LeaveRecord {
            left_entry_id: entry_id,
        }];
        let replaced_entry_ids = match standing_entry_id {
            Some(replaced_entry_id) if replaced_entry_id != entry_id => {
                let (removed_ids, removed_operations) =
                    self.remove_entry_subtree_with_operations(replaced_entry_id);
                operations.extend(removed_operations);
                removed_ids
            }
            _ => Vec::new(),
        };
        self.insert_record(entry_id, new_parent_entry_id, new_entry_name);
        operations.push(JournalOperation::InsertRecord {
            entry_id,
            parent_entry_id: new_parent_entry_id,
            entry_name: new_entry_name.to_string(),
        });
        if let Some(served_file) = served_file {
            self.served_file_by_entry_id
                .insert(entry_id, served_file.clone());
            operations.push(JournalOperation::SetServedFile {
                served_entry_id: entry_id,
                file_version: served_file.file_version,
                file_length_bytes: served_file.file_length_bytes,
                unix_mode: served_file.unix_mode,
            });
        }
        self.touch_entry(entry_id);
        Some((replaced_entry_ids, operations))
    }

    /// The leaf (never the root, `entry_id`, or an ancestor of `entry_id`)
    /// with the smallest use stamp, or `None` when no such leaf exists.
    fn least_recently_used_leaf_id_outside_entry_ancestors(&self, entry_id: u64) -> Option<u64> {
        let mut protected_entry_ids: HashSet<u64> = HashSet::new();
        let mut current_entry_id = Some(entry_id);
        let mut visited_entry_count = 0usize;
        while let Some(protected_entry_id) = current_entry_id {
            protected_entry_ids.insert(protected_entry_id);
            if protected_entry_id == ROOT_ENTRY_ID {
                break;
            }
            visited_entry_count += 1;
            if visited_entry_count > self.record_by_entry_id.len() {
                break;
            }
            current_entry_id = self
                .record_by_entry_id
                .get(&protected_entry_id)
                .map(|record| record.parent_entry_id);
        }
        for entry_id in self.entry_id_by_use_stamp.values() {
            if protected_entry_ids.contains(entry_id) {
                continue;
            }
            let is_leaf = self
                .child_entry_ids_by_parent_entry_id
                .get(entry_id)
                .is_none_or(|child_entry_ids| child_entry_ids.is_empty());
            if !is_leaf {
                continue;
            }
            return Some(*entry_id);
        }
        None
    }

    /// Replace this table with `durable_table`. Each entry id that this table
    /// still holds takes its served version from this table, or has none when
    /// this table has none. Each entry id that only `durable_table` holds keeps
    /// the served version `durable_table` loaded. Returns whether the kept
    /// served versions differ from the durable table's served versions.
    fn replace_with_durable_table_keeping_served_files(
        &mut self,
        mut durable_table: IdTable,
    ) -> bool {
        let mut served_differs = false;
        durable_table
            .served_file_by_entry_id
            .retain(|entry_id, durable_served_file| {
                if !self.record_by_entry_id.contains_key(entry_id) {
                    return true;
                }
                let Some(live_served_file) = self.served_file_by_entry_id.get(entry_id) else {
                    served_differs = true;
                    return false;
                };
                if live_served_file != durable_served_file {
                    served_differs = true;
                }
                *durable_served_file = live_served_file.clone();
                true
            });
        for (&entry_id, served_file) in &self.served_file_by_entry_id {
            if durable_table.record_by_entry_id.contains_key(&entry_id) {
                if durable_table.served_file_by_entry_id.get(&entry_id) != Some(served_file) {
                    served_differs = true;
                }
                durable_table
                    .served_file_by_entry_id
                    .insert(entry_id, served_file.clone());
            }
        }
        *self = durable_table;
        served_differs
    }

    /// The served version of the file at `path_names`, names from the root:
    /// the version whose bytes the last read on this machine gave, or that the
    /// viewer's own last change left. `None` when the path has no id or its id
    /// keeps none.
    pub(crate) fn find_served_file(&self, path_names: &[String]) -> Option<&ServedFile> {
        let entry_id = self.find_entry_id_by_path(path_names)?;
        self.served_file_by_entry_id.get(&entry_id)
    }

    /// Keep `attributes` as the served version of the regular file at
    /// `path_names`. Attributes of another entry kind forget its served
    /// version. A path with no id keeps nothing. Returns its journal
    /// operation when the served version changes.
    fn record_served_file_with_operation(
        &mut self,
        path_names: &[String],
        attributes: &FileServiceAttributes,
    ) -> Option<JournalOperation> {
        let entry_id = self.find_entry_id_by_path(path_names)?;
        if attributes.entry_kind != FileEntryKind::RegularFile {
            return self.forget_served_entry_with_operation(entry_id);
        }
        let served_file = ServedFile {
            file_version: attributes.file_version.clone(),
            file_length_bytes: attributes.file_length_bytes,
            unix_mode: attributes.unix_mode,
        };
        if self.served_file_by_entry_id.get(&entry_id) == Some(&served_file) {
            return None;
        }
        let journal_operation = JournalOperation::SetServedFile {
            served_entry_id: entry_id,
            file_version: served_file.file_version.clone(),
            file_length_bytes: served_file.file_length_bytes,
            unix_mode: served_file.unix_mode,
        };
        self.served_file_by_entry_id.insert(entry_id, served_file);
        Some(journal_operation)
    }

    /// Keep `attributes` as the served version of the file at `path_names`
    /// ([`record_served_file_with_operation`](Self::record_served_file_with_operation))
    /// only when its served version is `served_version`. Every other served
    /// version stays, and a path with no served version keeps none.
    fn record_served_file_if_served_at_with_operation(
        &mut self,
        path_names: &[String],
        attributes: &FileServiceAttributes,
        served_version: &str,
    ) -> Option<JournalOperation> {
        let is_served_at = self
            .find_served_file(path_names)
            .is_some_and(|served_file| served_file.file_version == served_version);
        if is_served_at {
            return self.record_served_file_with_operation(path_names, attributes);
        }
        None
    }

    /// Forget the served version of the file at `path_names`. Returns its
    /// journal operation when it kept one.
    fn forget_served_file_with_operation(
        &mut self,
        path_names: &[String],
    ) -> Option<JournalOperation> {
        let entry_id = self.find_entry_id_by_path(path_names)?;
        self.forget_served_entry_with_operation(entry_id)
    }

    /// Forget the served version of `entry_id`, and return its forgotten
    /// operation when it kept one.
    fn forget_served_entry_with_operation(&mut self, entry_id: u64) -> Option<JournalOperation> {
        self.served_file_by_entry_id.remove(&entry_id)?;
        Some(JournalOperation::ForgetServedFile {
            forgotten_entry_id: entry_id,
        })
    }

    fn snapshot_frame(&self) -> SnapshotFrame {
        let records = self
            .entry_id_by_use_stamp
            .values()
            .filter_map(|entry_id| {
                let entry_record = self.record_by_entry_id.get(entry_id)?;
                Some(SnapshotRecord {
                    entry_id: *entry_id,
                    parent_entry_id: entry_record.parent_entry_id,
                    entry_name: entry_record.entry_name.clone(),
                })
            })
            .collect();
        let mut served_entry_ids: Vec<u64> = self.served_file_by_entry_id.keys().copied().collect();
        served_entry_ids.sort_unstable();
        let served_files = served_entry_ids
            .into_iter()
            .filter_map(|served_entry_id| {
                let served_file = self.served_file_by_entry_id.get(&served_entry_id)?;
                Some(SnapshotServedFile {
                    served_entry_id,
                    file_version: served_file.file_version.clone(),
                    file_length_bytes: served_file.file_length_bytes,
                    unix_mode: served_file.unix_mode,
                })
            })
            .collect();
        SnapshotFrame {
            records,
            served_files,
            next_entry_id: self.next_entry_id,
        }
    }

    fn snapshot_entry_count(&self) -> usize {
        self.record_by_entry_id.len() + self.served_file_by_entry_id.len()
    }

    #[cfg(test)]
    pub(crate) fn open(ids_file_path: &Path) -> io::Result<IdTable> {
        if !ids_file_path.exists()
            || std::fs::metadata(ids_file_path)
                .map(|metadata| metadata.len() == 0)
                .unwrap_or(false)
        {
            let fresh_table = IdTable::new_empty();
            let (snapshot_bytes, _entry_count) = encode_snapshot_frame(&fresh_table)?;
            write_atomic(ids_file_path, &snapshot_bytes)
                .map_err(|storage_error| io::Error::other(storage_error.to_string()))?;
        }
        let (replayed_journal, _append_file) = load_replayed_journal(ids_file_path)?;
        Ok(replayed_journal.id_table)
    }

    #[cfg(test)]
    pub(crate) fn assign_entry_id(&mut self, parent_entry_id: u64, entry_name: &str) -> u64 {
        self.assign_entry_id_with_operation(parent_entry_id, entry_name)
            .map(|(entry_id, _operation)| entry_id)
            .expect("the parent entry exists")
    }

    #[cfg(test)]
    pub(crate) fn move_entry_id(
        &mut self,
        entry_id: u64,
        new_parent_entry_id: u64,
        new_entry_name: &str,
    ) {
        self.move_entry_id_with_operations(entry_id, new_parent_entry_id, new_entry_name)
            .expect("the move is valid");
    }

    #[cfg(test)]
    pub(crate) fn remove_entry_subtree(&mut self, entry_id: u64) {
        let _ = self.remove_entry_subtree_with_operations(entry_id);
    }
}

/// The outcome of decoding one journal frame from a byte slice.
enum JournalFrameDecode<'a> {
    /// A complete, checksummed frame payload and its byte length.
    Complete {
        frame_payload_bytes: &'a [u8],
        consumed_byte_count: usize,
    },
    /// Bytes at the end that do not form a whole frame.
    TornTail,
    /// A complete header whose frame is corrupt.
    Corrupt(String),
}

/// Decode the first frame of `journal_bytes`.
fn decode_journal_frame(journal_bytes: &[u8]) -> JournalFrameDecode<'_> {
    if journal_bytes.is_empty() {
        return JournalFrameDecode::TornTail;
    }
    if journal_bytes.len() < JOURNAL_FRAME_MAGIC.len() {
        return if JOURNAL_FRAME_MAGIC.starts_with(journal_bytes) {
            JournalFrameDecode::TornTail
        } else {
            JournalFrameDecode::Corrupt("the journal frame magic bytes do not match".to_string())
        };
    }
    if journal_bytes[..JOURNAL_FRAME_MAGIC.len()] != JOURNAL_FRAME_MAGIC {
        return JournalFrameDecode::Corrupt(
            "the journal frame magic bytes do not match".to_string(),
        );
    }
    if journal_bytes.len() < JOURNAL_FRAME_HEADER_BYTE_COUNT {
        return JournalFrameDecode::TornTail;
    }
    let payload_length_bytes: [u8; 4] = journal_bytes
        [JOURNAL_FRAME_PAYLOAD_LENGTH_OFFSET..JOURNAL_FRAME_HEADER_CHECKSUM_OFFSET]
        .try_into()
        .expect("the payload length slice has four bytes");
    let payload_length = u32::from_le_bytes(payload_length_bytes) as usize;
    let header_checksum_bytes: [u8; 4] = journal_bytes
        [JOURNAL_FRAME_HEADER_CHECKSUM_OFFSET..JOURNAL_FRAME_PAYLOAD_CHECKSUM_OFFSET]
        .try_into()
        .expect("the header checksum slice has four bytes");
    let expected_header_checksum = u32::from_le_bytes(header_checksum_bytes);
    if compute_journal_header_checksum(&payload_length_bytes) != expected_header_checksum {
        return JournalFrameDecode::Corrupt(
            "the journal frame header checksum does not match".to_string(),
        );
    }
    let payload_checksum_bytes: [u8; 4] = journal_bytes
        [JOURNAL_FRAME_PAYLOAD_CHECKSUM_OFFSET..JOURNAL_FRAME_HEADER_BYTE_COUNT]
        .try_into()
        .expect("the payload checksum slice has four bytes");
    let expected_payload_checksum = u32::from_le_bytes(payload_checksum_bytes);
    let Some(frame_byte_count) = JOURNAL_FRAME_HEADER_BYTE_COUNT.checked_add(payload_length) else {
        return JournalFrameDecode::Corrupt("the journal frame length overflows".to_string());
    };
    if journal_bytes.len() < frame_byte_count {
        return JournalFrameDecode::TornTail;
    }
    let frame_payload_bytes = &journal_bytes[JOURNAL_FRAME_HEADER_BYTE_COUNT..frame_byte_count];
    if crc32fast::hash(frame_payload_bytes) != expected_payload_checksum {
        return JournalFrameDecode::Corrupt(
            "the journal frame payload checksum does not match".to_string(),
        );
    }
    JournalFrameDecode::Complete {
        frame_payload_bytes,
        consumed_byte_count: frame_byte_count,
    }
}

/// Compute the checksum of a journal frame's magic bytes and payload length.
fn compute_journal_header_checksum(payload_length_bytes: &[u8; 4]) -> u32 {
    let mut header_bytes = [0u8; 8];
    header_bytes[..JOURNAL_FRAME_MAGIC.len()].copy_from_slice(&JOURNAL_FRAME_MAGIC);
    header_bytes[JOURNAL_FRAME_MAGIC.len()..].copy_from_slice(payload_length_bytes);
    crc32fast::hash(&header_bytes)
}

/// Encode one journal frame: magic, payload length, header checksum, payload
/// checksum, and payload.
fn encode_journal_frame(frame_body: JournalFrameBody) -> io::Result<Vec<u8>> {
    let journal_frame = JournalFrame {
        journal_format: IDS_JOURNAL_FORMAT_VERSION,
        frame_body,
    };
    let frame_payload_bytes = serde_json::to_vec(&journal_frame)
        .map_err(|serialize_error| io::Error::other(serialize_error.to_string()))?;
    let payload_length = u32::try_from(frame_payload_bytes.len())
        .map_err(|length_error| io::Error::other(length_error.to_string()))?;
    let payload_length_bytes = payload_length.to_le_bytes();
    let header_checksum = compute_journal_header_checksum(&payload_length_bytes);
    let payload_checksum = crc32fast::hash(&frame_payload_bytes);
    let mut frame_bytes =
        Vec::with_capacity(JOURNAL_FRAME_HEADER_BYTE_COUNT + frame_payload_bytes.len());
    frame_bytes.extend_from_slice(&JOURNAL_FRAME_MAGIC);
    frame_bytes.extend_from_slice(&payload_length_bytes);
    frame_bytes.extend_from_slice(&header_checksum.to_le_bytes());
    frame_bytes.extend_from_slice(&payload_checksum.to_le_bytes());
    frame_bytes.extend_from_slice(&frame_payload_bytes);
    Ok(frame_bytes)
}

fn invalid_journal_error(error_detail: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error_detail.into())
}

fn storage_error_to_io(storage_error: koshi_storage::error::StorageError) -> io::Error {
    io::Error::other(storage_error.to_string())
}

/// Open the `ids` journal file for reading, writing, and appending,
/// mode 0600 on Unix.
fn open_journal_file(ids_file_path: &Path) -> io::Result<File> {
    let mut open_options = OpenOptions::new();
    open_options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_options.mode(0o600);
    }
    open_options.open(ids_file_path)
}

fn encode_snapshot_frame(id_table: &IdTable) -> io::Result<(Vec<u8>, usize)> {
    let snapshot_frame = id_table.snapshot_frame();
    let entry_count = id_table.snapshot_entry_count();
    let frame_bytes = encode_journal_frame(JournalFrameBody::Snapshot(snapshot_frame))?;
    Ok((frame_bytes, entry_count))
}

/// Validate one snapshot record's shape.
fn validate_snapshot_record_shape(snapshot_record: &SnapshotRecord) -> io::Result<()> {
    let is_root_record = snapshot_record.entry_id == ROOT_ENTRY_ID
        && snapshot_record.parent_entry_id == ROOT_ENTRY_ID
        && snapshot_record.entry_name.is_empty();
    let is_valid_non_root = snapshot_record.entry_id > ROOT_ENTRY_ID
        && snapshot_record.entry_id < u64::MAX
        && validate_path_names(std::slice::from_ref(&snapshot_record.entry_name), false).is_ok();
    if !is_root_record && !is_valid_non_root {
        return Err(invalid_journal_error(
            "the journal snapshot holds a record with an invalid id or name",
        ));
    }
    Ok(())
}

/// Apply a snapshot frame to `id_table`.
fn apply_snapshot_frame(id_table: &mut IdTable, snapshot_frame: SnapshotFrame) -> io::Result<()> {
    if snapshot_frame.records.len() > MAX_ENTRY_ID_COUNT {
        return Err(invalid_journal_error(
            "the journal snapshot holds more records than the id table limit",
        ));
    }
    if snapshot_frame.next_entry_id <= ROOT_ENTRY_ID {
        return Err(invalid_journal_error(
            "the journal snapshot holds an invalid next entry id",
        ));
    }
    id_table.clear_records();
    let mut highest_entry_id = ROOT_ENTRY_ID;
    let mut has_root_record = false;
    for snapshot_record in snapshot_frame.records {
        validate_snapshot_record_shape(&snapshot_record)?;
        if id_table
            .record_by_entry_id
            .contains_key(&snapshot_record.entry_id)
            || id_table.entry_id_by_parent_and_name.contains_key(&(
                snapshot_record.parent_entry_id,
                snapshot_record.entry_name.clone(),
            ))
        {
            return Err(invalid_journal_error(
                "the journal snapshot holds a duplicate record or name",
            ));
        }
        if snapshot_record.entry_id == ROOT_ENTRY_ID {
            has_root_record = true;
        }
        id_table.insert_record(
            snapshot_record.entry_id,
            snapshot_record.parent_entry_id,
            &snapshot_record.entry_name,
        );
        highest_entry_id = highest_entry_id.max(snapshot_record.entry_id);
    }
    if !has_root_record {
        return Err(invalid_journal_error(
            "the journal snapshot does not hold the root record",
        ));
    }
    if snapshot_frame.next_entry_id <= highest_entry_id
        || snapshot_frame.next_entry_id <= ROOT_ENTRY_ID
    {
        return Err(invalid_journal_error(
            "the journal snapshot counter is not above every record id",
        ));
    }
    id_table.next_entry_id = snapshot_frame.next_entry_id;
    if !id_table.has_rooted_parent_chains() {
        return Err(invalid_journal_error(
            "the journal snapshot holds a record chain that does not reach the root",
        ));
    }
    let mut seen_served_entry_ids: HashSet<u64> = HashSet::new();
    for served_file in snapshot_frame.served_files {
        if !id_table
            .record_by_entry_id
            .contains_key(&served_file.served_entry_id)
            || !seen_served_entry_ids.insert(served_file.served_entry_id)
        {
            return Err(invalid_journal_error(
                "the journal snapshot holds a served version for an unknown or duplicate entry id",
            ));
        }
        id_table.served_file_by_entry_id.insert(
            served_file.served_entry_id,
            ServedFile {
                file_version: served_file.file_version,
                file_length_bytes: served_file.file_length_bytes,
                unix_mode: served_file.unix_mode,
            },
        );
    }
    Ok(())
}

/// Validate that `journal_operation` can apply to `id_table`.
fn validate_journal_operation(
    id_table: &IdTable,
    journal_operation: &JournalOperation,
) -> io::Result<()> {
    match journal_operation {
        JournalOperation::InsertRecord {
            entry_id,
            parent_entry_id,
            entry_name,
        } => {
            if *entry_id <= ROOT_ENTRY_ID
                || *entry_id == u64::MAX
                || validate_path_names(std::slice::from_ref(entry_name), false).is_err()
            {
                return Err(invalid_journal_error(
                    "the journal holds an insert with an invalid id or name",
                ));
            }
            if !id_table.record_by_entry_id.contains_key(parent_entry_id) {
                return Err(invalid_journal_error(
                    "the journal holds an insert whose parent has no id",
                ));
            }
            if id_table.record_by_entry_id.contains_key(entry_id)
                || id_table
                    .entry_id_by_parent_and_name
                    .contains_key(&(*parent_entry_id, entry_name.clone()))
            {
                return Err(invalid_journal_error(
                    "the journal holds an insert that duplicates a record or name",
                ));
            }
        }
        JournalOperation::LeaveRecord { left_entry_id } => {
            if *left_entry_id == ROOT_ENTRY_ID
                || !id_table.record_by_entry_id.contains_key(left_entry_id)
            {
                return Err(invalid_journal_error(
                    "the journal holds a leave for an unknown entry id",
                ));
            }
        }
        JournalOperation::SetServedFile {
            served_entry_id, ..
        } => {
            if !id_table.record_by_entry_id.contains_key(served_entry_id) {
                return Err(invalid_journal_error(
                    "the journal holds a served version for an unknown entry id",
                ));
            }
        }
        JournalOperation::ForgetServedFile { .. } => {}
    }
    Ok(())
}

/// Apply one commit frame's journal operations to `id_table`.
fn apply_commit_operations(
    id_table: &mut IdTable,
    journal_operations: Vec<JournalOperation>,
) -> io::Result<()> {
    if journal_operations.is_empty() {
        return Err(invalid_journal_error(
            "the journal holds an empty commit frame",
        ));
    }
    for journal_operation in journal_operations {
        validate_journal_operation(id_table, &journal_operation)?;
        match journal_operation {
            JournalOperation::InsertRecord {
                entry_id,
                parent_entry_id,
                entry_name,
            } => {
                id_table.next_entry_id = id_table
                    .next_entry_id
                    .max(entry_id.saturating_add(1))
                    .max(parent_entry_id.saturating_add(1))
                    .max(ROOT_ENTRY_ID + 1);
                id_table.insert_record(entry_id, parent_entry_id, &entry_name);
                id_table.touch_entry(entry_id);
            }
            JournalOperation::LeaveRecord { left_entry_id } => {
                id_table.remove_record(left_entry_id);
            }
            JournalOperation::SetServedFile {
                served_entry_id,
                file_version,
                file_length_bytes,
                unix_mode,
            } => {
                id_table.served_file_by_entry_id.insert(
                    served_entry_id,
                    ServedFile {
                        file_version,
                        file_length_bytes,
                        unix_mode,
                    },
                );
            }
            JournalOperation::ForgetServedFile { forgotten_entry_id } => {
                id_table.served_file_by_entry_id.remove(&forgotten_entry_id);
            }
        }
    }
    Ok(())
}

/// The result of replaying a journal file's bytes.
struct ReplayedJournal {
    id_table: IdTable,
    stored_operation_count: usize,
    valid_byte_count: usize,
}

/// Replay the bytes of the `ids` journal file.
fn replay_journal_bytes(journal_file_bytes: &[u8]) -> io::Result<ReplayedJournal> {
    let mut id_table = IdTable::new_empty();
    let mut journal_byte_offset = 0usize;
    let mut frame_index = 0usize;
    let mut stored_operation_count = 0usize;
    while journal_byte_offset < journal_file_bytes.len() {
        let remaining_journal_bytes = &journal_file_bytes[journal_byte_offset..];
        let frame_payload_bytes = match decode_journal_frame(remaining_journal_bytes) {
            JournalFrameDecode::TornTail => {
                break;
            }
            JournalFrameDecode::Corrupt(error_detail) => {
                return Err(invalid_journal_error(error_detail));
            }
            JournalFrameDecode::Complete {
                frame_payload_bytes,
                consumed_byte_count,
            } => {
                journal_byte_offset += consumed_byte_count;
                frame_payload_bytes
            }
        };
        let journal_frame: JournalFrame = serde_json::from_slice(frame_payload_bytes)
            .map_err(|parse_error| invalid_journal_error(parse_error.to_string()))?;
        if journal_frame.journal_format != IDS_JOURNAL_FORMAT_VERSION {
            return Err(invalid_journal_error(format!(
                "the journal frame format is {}, not {}",
                journal_frame.journal_format, IDS_JOURNAL_FORMAT_VERSION
            )));
        }
        match journal_frame.frame_body {
            JournalFrameBody::Snapshot(snapshot_frame) => {
                if frame_index != 0 {
                    return Err(invalid_journal_error(
                        "the journal holds a snapshot after its first frame",
                    ));
                }
                apply_snapshot_frame(&mut id_table, snapshot_frame)?;
                stored_operation_count = id_table.snapshot_entry_count();
            }
            JournalFrameBody::Commit { operations } => {
                if frame_index == 0 {
                    return Err(invalid_journal_error(
                        "the journal does not start with a snapshot frame",
                    ));
                }
                let operation_count = operations.len();
                apply_commit_operations(&mut id_table, operations)?;
                stored_operation_count += operation_count;
            }
        }
        frame_index += 1;
    }
    if frame_index == 0 && !journal_file_bytes.is_empty() {
        return Err(invalid_journal_error(
            "the journal does not hold a complete frame",
        ));
    }
    if frame_index == 0 {
        return Err(invalid_journal_error(
            "the journal does not hold a snapshot frame",
        ));
    }
    if !id_table.has_rooted_parent_chains() {
        return Err(invalid_journal_error(
            "the journal leaves a record chain that does not reach the root",
        ));
    }
    Ok(ReplayedJournal {
        id_table,
        stored_operation_count,
        valid_byte_count: journal_byte_offset,
    })
}

/// Read and replay the journal file at `ids_file_path`, truncating a torn final
/// frame after the last whole frame and syncing the cut file.
fn load_replayed_journal(ids_file_path: &Path) -> io::Result<(ReplayedJournal, File)> {
    let mut journal_file = open_journal_file(ids_file_path)?;
    let file_length = journal_file.metadata()?.len();
    journal_file.seek(SeekFrom::Start(0))?;
    let mut journal_file_bytes = Vec::with_capacity(file_length as usize);
    journal_file.read_to_end(&mut journal_file_bytes)?;
    let replayed = replay_journal_bytes(&journal_file_bytes)?;
    if replayed.valid_byte_count < journal_file_bytes.len() {
        journal_file.set_len(replayed.valid_byte_count as u64)?;
        sync_file(&journal_file, SyncStrength::Ordered)?;
    }
    Ok((replayed, journal_file))
}

impl IdTableStore {
    /// Open the store at `ids_file_path`. A missing or empty file starts a
    /// fresh table and writes a snapshot frame.
    ///
    /// # Errors
    /// The `io` error of reading, replaying, truncating, or writing the file,
    /// or of opening its append handle.
    pub(crate) fn open(ids_file_path: &Path) -> io::Result<Arc<IdTableStore>> {
        let file_length = match std::fs::metadata(ids_file_path) {
            Ok(metadata) => metadata.len(),
            Err(metadata_error) if metadata_error.kind() == io::ErrorKind::NotFound => 0,
            Err(metadata_error) => return Err(metadata_error),
        };
        if file_length == 0 {
            let id_table = IdTable::new_empty();
            let (snapshot_bytes, entry_count) = encode_snapshot_frame(&id_table)?;
            write_atomic(ids_file_path, &snapshot_bytes).map_err(storage_error_to_io)?;
            let append_file = open_journal_file(ids_file_path)?;
            let journal = IdJournal {
                ids_file_path: ids_file_path.to_path_buf(),
                append_file: Some(append_file),
                file_byte_count: snapshot_bytes.len() as u64,
                stored_operation_count: entry_count,
                served_state_unpersisted: false,
                write_failure_warning: WarningRateLimiter::new(),
                #[cfg(test)]
                fail_next_snapshot_write: false,
                #[cfg(test)]
                fail_next_snapshot_write_after_replace: false,
                #[cfg(test)]
                fail_next_append_write: false,
            };
            return Ok(Arc::new(IdTableStore {
                id_table: Arc::new(Mutex::new(id_table)),
                journal: Mutex::new(journal),
                state_error: OnceLock::new(),
            }));
        }
        let (replayed, journal_file) = load_replayed_journal(ids_file_path)?;
        let journal = IdJournal {
            ids_file_path: ids_file_path.to_path_buf(),
            append_file: Some(journal_file),
            file_byte_count: replayed.valid_byte_count as u64,
            stored_operation_count: replayed.stored_operation_count,
            served_state_unpersisted: false,
            write_failure_warning: WarningRateLimiter::new(),
            #[cfg(test)]
            fail_next_snapshot_write: false,
            #[cfg(test)]
            fail_next_snapshot_write_after_replace: false,
            #[cfg(test)]
            fail_next_append_write: false,
        };
        Ok(Arc::new(IdTableStore {
            id_table: Arc::new(Mutex::new(replayed.id_table)),
            journal: Mutex::new(journal),
            state_error: OnceLock::new(),
        }))
    }

    /// The live table, for readers that only read ids.
    pub(crate) fn shared_table(&self) -> Arc<Mutex<IdTable>> {
        Arc::clone(&self.id_table)
    }

    /// The first fatal journal error, when one occurred.
    pub(crate) fn state_error(&self) -> Option<String> {
        self.state_error.get().cloned()
    }

    /// Refuse every operation after a fatal journal error.
    pub(crate) fn check_state(&self) -> Result<(), SessionFolderError> {
        match self.state_error.get() {
            Some(error_detail) => Err(SessionFolderError::StateFolder(io::Error::other(
                error_detail.clone(),
            ))),
            None => Ok(()),
        }
    }

    fn set_state_error(&self, error_detail: String) {
        let _ = self.state_error.set(error_detail);
    }

    fn ensure_append_file(&self, journal: &mut IdJournal) -> io::Result<()> {
        if journal.append_file.is_some() {
            return Ok(());
        }
        let append_file = open_journal_file(&journal.ids_file_path)?;
        let file_length = append_file.metadata()?.len();
        journal.file_byte_count = file_length;
        journal.append_file = Some(append_file);
        Ok(())
    }

    fn render_snapshot_bytes(&self) -> io::Result<(Vec<u8>, usize)> {
        let id_table = lock_mutex(&self.id_table);
        encode_snapshot_frame(&id_table)
    }

    fn append_commit_bytes(&self, journal: &mut IdJournal, commit_bytes: &[u8]) -> io::Result<()> {
        #[cfg(test)]
        if journal.fail_next_append_write {
            journal.fail_next_append_write = false;
            return Err(io::Error::other("test append write failure"));
        }
        self.ensure_append_file(journal)?;
        let append_file = journal
            .append_file
            .as_mut()
            .expect("the journal append file was just opened");
        append_file.seek(SeekFrom::End(0))?;
        append_file.write_all(commit_bytes)?;
        sync_file(append_file, SyncStrength::Ordered)
    }

    /// Replace the journal file with a snapshot of the current table and reset
    /// the journal counters. Drops the append handle before replacement. After
    /// a failed replacement, reopens and replays the journal path, then loads
    /// the append handle, byte count, operation count, and unpersisted served
    /// state from that file.
    fn write_snapshot(&self, journal: &mut IdJournal) -> io::Result<()> {
        #[cfg(test)]
        if journal.fail_next_snapshot_write {
            journal.fail_next_snapshot_write = false;
            return self.recover_after_failed_snapshot_write(
                journal,
                io::Error::other("test snapshot write failure"),
            );
        }
        let (snapshot_bytes, entry_count) = match self.render_snapshot_bytes() {
            Ok(rendered_snapshot) => rendered_snapshot,
            Err(render_error) => {
                journal.served_state_unpersisted = true;
                return Err(render_error);
            }
        };
        journal.append_file = None;
        let write_result =
            write_atomic(&journal.ids_file_path, &snapshot_bytes).map_err(storage_error_to_io);
        #[cfg(test)]
        let write_result = if journal.fail_next_snapshot_write_after_replace {
            journal.fail_next_snapshot_write_after_replace = false;
            write_result.and_then(|()| {
                Err(io::Error::other(
                    "test snapshot parent directory sync failure",
                ))
            })
        } else {
            write_result
        };
        match write_result {
            Ok(()) => {
                journal.file_byte_count = snapshot_bytes.len() as u64;
                journal.stored_operation_count = entry_count;
                journal.served_state_unpersisted = false;
                Ok(())
            }
            Err(write_error) => self.recover_after_failed_snapshot_write(journal, write_error),
        }
    }

    /// Reopen the journal path after a failed snapshot write and set the append
    /// handle, byte count, operation count, and unpersisted served state from
    /// the file that stands at the path.
    fn recover_after_failed_snapshot_write(
        &self,
        journal: &mut IdJournal,
        write_error: io::Error,
    ) -> io::Result<()> {
        journal.append_file = None;
        match load_replayed_journal(&journal.ids_file_path) {
            Ok((replayed, journal_file)) => {
                journal.append_file = Some(journal_file);
                journal.file_byte_count = replayed.valid_byte_count as u64;
                journal.stored_operation_count = replayed.stored_operation_count;
                let id_table = lock_mutex(&self.id_table);
                journal.served_state_unpersisted =
                    id_table.served_file_by_entry_id != replayed.id_table.served_file_by_entry_id;
                Err(write_error)
            }
            Err(reopen_error) => {
                journal.served_state_unpersisted = true;
                let error_detail = format!(
                    "the session folder id journal could not be reopened after a failed snapshot write: {reopen_error}"
                );
                tracing::error!("{error_detail}");
                self.set_state_error(error_detail.clone());
                Err(io::Error::other(format!("{write_error}; {error_detail}")))
            }
        }
    }

    fn record_served_write_failure(&self, journal: &mut IdJournal, write_error: io::Error) {
        if journal
            .write_failure_warning
            .record_warning_if_due(std::time::Instant::now())
        {
            tracing::warn!("the session folder served versions were not written: {write_error}");
        }
    }

    fn compact_if_needed(&self, journal: &mut IdJournal) -> bool {
        let id_table = lock_mutex(&self.id_table);
        let snapshot_entry_count = id_table.snapshot_entry_count();
        let needs_compaction = journal.stored_operation_count
            > snapshot_entry_count.saturating_add(COMPACTION_EXTRA_OPERATION_COUNT);
        drop(id_table);
        if !needs_compaction {
            return false;
        }
        match self.write_snapshot(journal) {
            Ok(()) => true,
            Err(compaction_error) => {
                tracing::warn!("the session folder id table did not compact: {compaction_error}");
                false
            }
        }
    }

    /// Truncate the journal file back to `previous_byte_count` after an
    /// incomplete append. The append handle stays open on the same file.
    fn truncate_to_previous_byte_count(
        journal: &mut IdJournal,
        previous_byte_count: u64,
    ) -> io::Result<()> {
        let Some(append_file) = journal.append_file.as_ref() else {
            return Ok(());
        };
        append_file.set_len(previous_byte_count)?;
        sync_file(append_file, SyncStrength::Ordered)
    }

    /// Recover the table and journal after an append or append-open failure
    /// for an id mutation. The caller holds the journal lock and has already
    /// tried a snapshot rewrite.
    fn recover_after_failed_id_write(
        &self,
        journal: &mut IdJournal,
        append_was_started: bool,
        write_error: io::Error,
    ) -> SessionFolderError {
        if append_was_started {
            let previous_byte_count = journal.file_byte_count;
            if let Err(truncate_error) =
                Self::truncate_to_previous_byte_count(journal, previous_byte_count)
            {
                let error_detail = format!(
                    "the session folder id file could not be truncated after a failed write: {truncate_error}"
                );
                tracing::error!("{error_detail}");
                self.set_state_error(error_detail.clone());
                return SessionFolderError::StateFolder(io::Error::other(error_detail));
            }
        }
        let durable_table = match std::fs::read(&journal.ids_file_path).and_then(
            |journal_file_bytes| {
                let replayed = replay_journal_bytes(&journal_file_bytes)?;
                if replayed.valid_byte_count < journal_file_bytes.len() {
                    return Err(invalid_journal_error(
                        "the journal still holds a torn tail after a failed write",
                    ));
                }
                Ok(replayed)
            },
        ) {
            Ok(replayed) => replayed,
            Err(restore_error) => {
                let error_detail = format!(
                    "the id table could not be restored after append and rewrite failures: {restore_error}"
                );
                tracing::error!("{error_detail}");
                self.set_state_error(error_detail.clone());
                return SessionFolderError::StateFolder(io::Error::other(error_detail));
            }
        };
        let served_differs = {
            let mut id_table = lock_mutex(&self.id_table);
            id_table.replace_with_durable_table_keeping_served_files(durable_table.id_table)
        };
        journal.file_byte_count = durable_table.valid_byte_count as u64;
        journal.stored_operation_count = durable_table.stored_operation_count;
        journal.served_state_unpersisted = served_differs;
        if served_differs {
            self.record_served_write_failure(journal, write_error);
        }
        SessionFolderError::StateFolder(io::Error::other("the id table could not be written"))
    }

    /// Persist one id mutation: append its commit frame, compact when the
    /// journal grows past its limit, and fall back to a whole snapshot when
    /// the append fails. The caller holds the journal lock and has already
    /// changed the live table.
    fn persist_id_operations(
        &self,
        journal: &mut IdJournal,
        operations: &[JournalOperation],
    ) -> Result<(), SessionFolderError> {
        if operations.is_empty() {
            return Ok(());
        }
        let previous_byte_count = journal.file_byte_count;
        let commit_bytes = encode_journal_frame(JournalFrameBody::Commit {
            operations: operations.to_vec(),
        })
        .map_err(SessionFolderError::StateFolder)?;
        if let Err(open_or_write_error) = self.append_commit_bytes(journal, &commit_bytes) {
            let append_was_started = journal.file_byte_count == previous_byte_count
                && journal.append_file.is_some()
                && journal.file_byte_count != 0;
            if append_was_started {
                let _truncate_result =
                    Self::truncate_to_previous_byte_count(journal, previous_byte_count);
            }
            if self.write_snapshot(journal).is_ok() {
                return Ok(());
            }
            return Err(self.recover_after_failed_id_write(
                journal,
                append_was_started,
                open_or_write_error,
            ));
        }
        journal.file_byte_count += commit_bytes.len() as u64;
        journal.stored_operation_count += operations.len();
        self.compact_if_needed(journal);
        Ok(())
    }

    /// Persist one served-version mutation. A failure leaves the served state
    /// in memory, marks it unpersisted, and writes a rate-limited warning.
    /// The caller holds the journal lock and has already changed the live
    /// table.
    fn persist_served_operations(&self, journal: &mut IdJournal, operations: &[JournalOperation]) {
        if journal.served_state_unpersisted {
            if let Err(snapshot_error) = self.write_snapshot(journal) {
                self.record_served_write_failure(journal, snapshot_error);
            }
            return;
        }
        if operations.is_empty() {
            return;
        }
        let previous_byte_count = journal.file_byte_count;
        let commit_bytes = match encode_journal_frame(JournalFrameBody::Commit {
            operations: operations.to_vec(),
        }) {
            Ok(commit_bytes) => commit_bytes,
            Err(encode_error) => {
                journal.served_state_unpersisted = true;
                self.record_served_write_failure(journal, encode_error);
                return;
            }
        };
        let append_result = self.append_commit_bytes(journal, &commit_bytes);
        if let Err(append_error) = append_result {
            let append_was_started =
                journal.append_file.is_some() && journal.file_byte_count == previous_byte_count;
            if append_was_started {
                let _truncate_result =
                    Self::truncate_to_previous_byte_count(journal, previous_byte_count);
            }
            if self.write_snapshot(journal).is_ok() {
                return;
            }
            let append_still_needs_truncation =
                journal.append_file.is_some() && journal.file_byte_count == previous_byte_count;
            if append_still_needs_truncation
                && Self::truncate_to_previous_byte_count(journal, previous_byte_count).is_err()
            {
                let error_detail = "the session folder id file could not be truncated after a failed served version write".to_string();
                tracing::error!("{error_detail}");
                self.set_state_error(error_detail);
                return;
            }
            self.record_served_write_failure(journal, append_error);
            return;
        }
        journal.file_byte_count += commit_bytes.len() as u64;
        journal.stored_operation_count += operations.len();
        self.compact_if_needed(journal);
    }

    /// Resolve `entry_id` to its path names, touching the id and every
    /// ancestor.
    pub(crate) fn resolve_entry_path_names(
        &self,
        entry_id: u64,
    ) -> Result<Vec<String>, SessionFolderError> {
        self.check_state()?;
        let mut id_table = lock_mutex(&self.id_table);
        self.check_state()?;
        let path_names = id_table.get_path_names(entry_id);
        if path_names.is_some() {
            id_table.touch_entry(entry_id);
        }
        path_names.ok_or(SessionFolderError::StaleEntryId)
    }

    /// Remove `entry_id` and every descendant from the id table, persist the
    /// leave operations, and then run `on_removed` with the removed ids.
    pub(crate) fn remove_entry_subtree(
        &self,
        entry_id: u64,
        on_removed: impl FnOnce(&[u64]),
    ) -> Result<(), SessionFolderError> {
        self.check_state()?;
        let mut journal = lock_mutex(&self.journal);
        self.check_state()?;
        let (removed_entry_ids, operations) = {
            let mut id_table = lock_mutex(&self.id_table);
            id_table.remove_entry_subtree_with_operations(entry_id)
        };
        if removed_entry_ids.is_empty() {
            return Err(SessionFolderError::StaleEntryId);
        }
        self.persist_id_operations(&mut journal, &operations)?;
        on_removed(&removed_entry_ids);
        Ok(())
    }

    /// Move `entry_id` in the id table, remove a standing destination entry
    /// with its descendants, persist the operations, and then run `on_removed`
    /// with the removed ids.
    pub(crate) fn move_entry_id(
        &self,
        entry_id: u64,
        new_parent_entry_id: u64,
        new_entry_name: &str,
        on_removed: impl FnOnce(&[u64]),
    ) -> Result<(), SessionFolderError> {
        self.check_state()?;
        let mut journal = lock_mutex(&self.journal);
        self.check_state()?;
        let (removed_entry_ids, operations) = {
            let mut id_table = lock_mutex(&self.id_table);
            if id_table.find_entry_id(new_parent_entry_id, new_entry_name) == Some(entry_id) {
                return Ok(());
            }
            let Some((removed_entry_ids, moved_operations)) = id_table
                .move_entry_id_with_operations(entry_id, new_parent_entry_id, new_entry_name)
            else {
                return Err(SessionFolderError::StaleEntryId);
            };
            (removed_entry_ids, moved_operations)
        };
        self.persist_id_operations(&mut journal, &operations)?;
        on_removed(&removed_entry_ids);
        Ok(())
    }

    /// The served version of the file at `path_names`.
    pub(crate) fn find_served_file(&self, path_names: &[String]) -> Option<ServedFile> {
        lock_mutex(&self.id_table)
            .find_served_file(path_names)
            .cloned()
    }

    fn apply_served_mutation(&self, mutate: impl FnOnce(&mut IdTable) -> Option<JournalOperation>) {
        if self.state_error.get().is_some() {
            return;
        }
        let mut journal = lock_mutex(&self.journal);
        if self.state_error.get().is_some() {
            return;
        }
        let journal_operation = {
            let mut id_table = lock_mutex(&self.id_table);
            mutate(&mut id_table)
        };
        let operations: Vec<JournalOperation> = journal_operation.into_iter().collect();
        self.persist_served_operations(&mut journal, &operations);
    }

    /// Keep `attributes` as the served version of the file at `path_names`.
    pub(crate) fn record_served_file(
        &self,
        path_names: &[String],
        attributes: &FileServiceAttributes,
    ) {
        self.apply_served_mutation(|id_table| {
            id_table.record_served_file_with_operation(path_names, attributes)
        });
    }

    /// Keep `attributes` as the served version of the file at `path_names`
    /// only when its served version is `served_version`.
    pub(crate) fn record_served_file_if_served_at(
        &self,
        path_names: &[String],
        attributes: &FileServiceAttributes,
        served_version: &str,
    ) {
        self.apply_served_mutation(|id_table| {
            id_table.record_served_file_if_served_at_with_operation(
                path_names,
                attributes,
                served_version,
            )
        });
    }

    /// Forget the served version of the file at `path_names`.
    pub(crate) fn forget_served_file(&self, path_names: &[String]) {
        self.apply_served_mutation(|id_table| {
            id_table.forget_served_file_with_operation(path_names)
        });
    }

    /// Give an id to each folder above the entry `path_names` that has none. A
    /// failure goes to the log at debug level.
    pub(crate) fn assign_parent_folder_id(&self, path_names: &[String]) {
        let folder_path_names = &path_names[..path_names.len().saturating_sub(1)];
        if folder_path_names.is_empty() {
            return;
        }
        {
            let id_table = lock_mutex(&self.id_table);
            if id_table.find_entry_id_by_path(folder_path_names).is_some() {
                return;
            }
        }
        let assign_result =
            folder_path_names
                .iter()
                .try_fold(ROOT_ENTRY_ID, |parent_entry_id, folder_name| {
                    self.assign_entry_ids(parent_entry_id, std::slice::from_ref(folder_name))
                        .map(|entry_ids| entry_ids[0])
                });
        if let Err(assign_error) = assign_result {
            tracing::debug!(%assign_error, "a changed folder got no id");
        }
    }

    /// Assign ids to each of `entry_names` under `parent_entry_id`.
    pub(crate) fn assign_entry_ids(
        &self,
        parent_entry_id: u64,
        entry_names: &[String],
    ) -> Result<Vec<u64>, SessionFolderError> {
        self.check_state()?;
        let mut journal = lock_mutex(&self.journal);
        self.check_state()?;
        let (entry_ids, operations) = {
            let mut id_table = lock_mutex(&self.id_table);
            let mut missing_names: HashSet<&str> = HashSet::new();
            for entry_name in entry_names {
                if id_table
                    .find_entry_id(parent_entry_id, entry_name)
                    .is_none()
                {
                    missing_names.insert(entry_name.as_str());
                }
            }
            let has_new_entry = !missing_names.is_empty();
            if has_new_entry
                && (!id_table.can_assign(parent_entry_id)
                    || id_table
                        .next_entry_id
                        .checked_add(missing_names.len() as u64)
                        .is_none())
            {
                return Err(SessionFolderError::StaleEntryId);
            }
            let mut entry_ids = Vec::with_capacity(entry_names.len());
            let mut operations = Vec::new();
            for entry_name in entry_names {
                let Some((entry_id, assignment_operations)) =
                    id_table.assign_entry_id_with_operation(parent_entry_id, entry_name)
                else {
                    return Err(SessionFolderError::StaleEntryId);
                };
                entry_ids.push(entry_id);
                operations.extend(assignment_operations);
            }
            (entry_ids, operations)
        };
        self.persist_id_operations(&mut journal, &operations)?;
        Ok(entry_ids)
    }

    /// Rewrite the whole journal file at session stop.
    pub(crate) fn compact(&self) -> io::Result<()> {
        if let Some(error_detail) = self.state_error.get() {
            return Err(io::Error::other(error_detail.clone()));
        }
        let mut journal = lock_mutex(&self.journal);
        if let Some(error_detail) = self.state_error.get() {
            return Err(io::Error::other(error_detail.clone()));
        }
        self.write_snapshot(&mut journal)
    }
}

fn lock_mutex<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
