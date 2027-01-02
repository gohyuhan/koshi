//! The id table of one session folder: one 64-bit id per session
//! machine path an app reached, the use order that evicts the
//! longest-unused leaf, the append-only `ids` file that carries
//! the table across a router restart, and the served version of each
//! file with an id, which the append-only `served-versions` file beside
//! `ids` carries across a router restart.
//!
//! Ids come from a counter that only grows. Within one state folder
//! an id is never reused. Touching an id stamps it and every
//! ancestor, so a parent always stands at least as recently used as
//! its children and the longest-unused id is always a leaf.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use koshi_ipc::file_service::{validate_path_names, FileEntryKind, FileServiceAttributes};
use serde::Serialize;
use serde_json::Value;

#[cfg(test)]
mod tests;

/// The id of the session folder root.
pub(crate) const ROOT_ENTRY_ID: u64 = 1;

/// The most ids the table holds at once.
pub(crate) const MAX_ENTRY_ID_COUNT: usize = 1_000_000;

/// Extra lines the `ids` file may hold past twice the live count
/// before it is rewritten whole.
const REWRITE_LINE_SLACK_COUNT: usize = 1024;

/// The lowest counter value a recovered table starts from:
/// 2 to the 62.
const RECOVERED_COUNTER_MINIMUM: u64 = 1 << 62;

/// The name of the file beside the `ids` file that keeps the served version
/// of each file with an id.
const SERVED_VERSIONS_FILE_NAME: &str = "served-versions";

/// The version of a regular file whose bytes a read on this machine gave, or
/// that the viewer's own last change left, with the length and the mode of that
/// version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServedFile {
    pub file_version: String,
    pub file_length_bytes: u64,
    pub unix_mode: u32,
}

/// One line of the `served-versions` file that keeps the served version of
/// the file `served_entry_id`.
#[derive(Serialize)]
struct ServedLine<'a> {
    served_entry_id: u64,
    file_version: &'a str,
    file_length_bytes: u64,
    unix_mode: u32,
}

/// One line of the `served-versions` file that drops the served version of
/// the file `forgotten_entry_id`.
#[derive(Serialize)]
struct ForgottenLine {
    forgotten_entry_id: u64,
}

/// The path of the `served-versions` file beside the `ids` file at
/// `ids_file_path`.
pub(crate) fn resolve_served_versions_file_path(ids_file_path: &Path) -> PathBuf {
    ids_file_path.with_file_name(SERVED_VERSIONS_FILE_NAME)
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

/// The first line of a rewritten `ids` file.
#[derive(Serialize)]
struct CounterLine {
    next_entry_id: u64,
}

/// One assign line of the `ids` file.
#[derive(Serialize)]
struct AssignLine {
    entry_id: u64,
    parent_entry_id: u64,
    entry_name: String,
}

/// One leave line of the `ids` file.
#[derive(Serialize)]
struct LeaveLine {
    left_entry_id: u64,
}

/// Open the append handle of the `ids` or the `served-versions` file at
/// `file_path`: create it mode 0600 on Unix, then append.
pub(crate) fn open_append_file(file_path: &Path) -> io::Result<File> {
    let mut open_options = OpenOptions::new();
    open_options.create(true).append(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_options.mode(0o600);
    }
    open_options.open(file_path)
}

/// The id table of one session folder, with its `ids` file.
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
    /// Lines the file holds: flushed lines plus the lines of the
    /// last whole rewrite.
    line_count_in_file: usize,
    /// Assign and leave lines queued for the next flush.
    pending_append_lines: Vec<String>,
    /// Entry ids by use stamp, smallest stamp first. Every
    /// touch, insert and removal keeps this index in step with
    /// `use_stamp_by_entry_id`, so the longest-unused leaf is
    /// the first non-root entry.
    entry_id_by_use_stamp: BTreeMap<u64, u64>,
    /// The served version of each live id that keeps one. An id that leaves
    /// the table leaves this map too.
    served_file_by_entry_id: HashMap<u64, ServedFile>,
    /// Lines the `served-versions` file holds: appended lines plus the lines
    /// of the last whole rewrite.
    served_line_count_in_file: usize,
    /// Served and forgotten lines queued for the next append to the
    /// `served-versions` file.
    pending_served_lines: Vec<String>,
}

/// The outcome of replaying the `ids` file.
enum ReplayOutcome {
    /// The table stands loaded; `next_entry_id` follows.
    Loaded { next_entry_id: u64 },
    /// Line `line_number` (1-based) does not parse or validate.
    Malformed { line_number: usize },
}

impl IdTable {
    /// Open the table stored at `ids_file_path`, or start an empty
    /// one. A missing or empty file starts fresh. A malformed line
    /// empties the table, rewrites the file whole, and starts the
    /// counter at a random value in `[2^62, 2^63)`.
    ///
    /// The served versions then load from the `served-versions` file beside
    /// it ([`load_served_versions`](Self::load_served_versions)). A table
    /// that started empty after a malformed line keeps no served version, and
    /// its `served-versions` file is rewritten empty.
    ///
    /// # Errors
    /// The `io` error of reading, truncating, rewriting or opening
    /// either file, or of drawing the recovered counter.
    pub(crate) fn open(ids_file_path: &Path) -> io::Result<IdTable> {
        let mut table = IdTable {
            record_by_entry_id: HashMap::new(),
            entry_id_by_parent_and_name: HashMap::new(),
            child_entry_ids_by_parent_entry_id: HashMap::new(),
            use_stamp_by_entry_id: HashMap::new(),
            next_use_stamp: 0,
            next_entry_id: ROOT_ENTRY_ID + 1,
            line_count_in_file: 0,
            pending_append_lines: Vec::new(),
            entry_id_by_use_stamp: BTreeMap::new(),
            served_file_by_entry_id: HashMap::new(),
            served_line_count_in_file: 0,
            pending_served_lines: Vec::new(),
        };
        let file_content = read_whole_line_text(ids_file_path)?;
        let line_texts: Vec<&str> = file_content.lines().collect();
        table.line_count_in_file = line_texts.len();
        let served_versions_file_path = resolve_served_versions_file_path(ids_file_path);
        match table.replay_lines(&line_texts) {
            ReplayOutcome::Loaded { next_entry_id } => {
                table.next_entry_id = next_entry_id;
                table.load_served_versions(&served_versions_file_path)?;
            }
            ReplayOutcome::Malformed { line_number } => {
                tracing::warn!(
                    "the session folder id table is unreadable at line {line_number}; \
                     the table starts empty"
                );
                let mut recovered_counter_bytes = [0u8; 8];
                getrandom::fill(&mut recovered_counter_bytes)
                    .map_err(|random_error| io::Error::other(random_error.to_string()))?;
                let recovered_counter = RECOVERED_COUNTER_MINIMUM
                    + (u64::from_le_bytes(recovered_counter_bytes) % RECOVERED_COUNTER_MINIMUM);
                table.clear_records();
                table.next_entry_id = recovered_counter;
                let (rewrite_text, rewrite_line_count) = table.render_rewrite_text();
                write_rewritten_file(ids_file_path, &rewrite_text)?;
                table.line_count_in_file = rewrite_line_count;
                write_rewritten_file(&served_versions_file_path, "")?;
            }
        }
        table.insert_root_if_absent();
        // A rewrite lists children first. Appended assignments can follow their parents.
        let mut promoted = Vec::new();
        for (&stamp, &entry_id) in &table.entry_id_by_use_stamp {
            let parent_id = table.record_by_entry_id[&entry_id].parent_entry_id;
            if table.use_stamp_by_entry_id[&parent_id] < stamp {
                promoted.push(parent_id);
            }
        }
        for parent_id in promoted {
            table.touch_entry(parent_id);
        }
        Ok(table)
    }

    /// Replay `line_texts` in order into the records, setting use
    /// stamps in file order.
    fn replay_lines(&mut self, line_texts: &[&str]) -> ReplayOutcome {
        let mut counter_from_file: Option<u64> = None;
        let mut highest_assigned_entry_id: u64 = 0;
        for (line_index, line_text) in line_texts.iter().enumerate() {
            let line_number = line_index + 1;
            let parsed_line: Value = match serde_json::from_str(line_text) {
                Ok(parsed_line) => parsed_line,
                Err(_) => return ReplayOutcome::Malformed { line_number },
            };
            let Some(line_object) = parsed_line.as_object() else {
                return ReplayOutcome::Malformed { line_number };
            };
            let mut key_names: Vec<&str> = line_object.keys().map(String::as_str).collect();
            key_names.sort_unstable();
            if key_names == ["next_entry_id"] && line_index == 0 {
                let Some(counter_value) = line_object["next_entry_id"].as_u64() else {
                    return ReplayOutcome::Malformed { line_number };
                };
                counter_from_file = Some(counter_value);
                continue;
            }
            if key_names == ["entry_id", "entry_name", "parent_entry_id"] {
                let (Some(entry_id), Some(parent_entry_id), Some(entry_name)) = (
                    line_object["entry_id"].as_u64(),
                    line_object["parent_entry_id"].as_u64(),
                    line_object["entry_name"].as_str(),
                ) else {
                    return ReplayOutcome::Malformed { line_number };
                };
                let is_root_line = entry_id == ROOT_ENTRY_ID
                    && parent_entry_id == ROOT_ENTRY_ID
                    && entry_name.is_empty();
                if !is_root_line
                    && (entry_id <= ROOT_ENTRY_ID
                        || validate_path_names(&[entry_name.to_string()], false).is_err())
                {
                    return ReplayOutcome::Malformed { line_number };
                }
                if self.record_by_entry_id.contains_key(&entry_id)
                    || self
                        .entry_id_by_parent_and_name
                        .contains_key(&(parent_entry_id, entry_name.to_string()))
                {
                    return ReplayOutcome::Malformed { line_number };
                }
                self.insert_record(entry_id, parent_entry_id, entry_name);
                highest_assigned_entry_id = highest_assigned_entry_id.max(entry_id);
                continue;
            }
            if key_names == ["left_entry_id"] {
                let Some(left_entry_id) = line_object["left_entry_id"].as_u64() else {
                    return ReplayOutcome::Malformed { line_number };
                };
                if left_entry_id == ROOT_ENTRY_ID || self.remove_record(left_entry_id).is_none() {
                    return ReplayOutcome::Malformed { line_number };
                }
                continue;
            }
            return ReplayOutcome::Malformed { line_number };
        }
        if !self.has_rooted_parent_chains() {
            // The line number names no single line; the whole file is
            // the defect. Report the last line so the log points at
            // the table, not at an innocent record.
            return ReplayOutcome::Malformed {
                line_number: line_texts.len(),
            };
        }
        let next_entry_id = counter_from_file
            .unwrap_or(0)
            .max(highest_assigned_entry_id.saturating_add(1))
            .max(ROOT_ENTRY_ID + 1);
        ReplayOutcome::Loaded { next_entry_id }
    }

    /// Load the served versions from the `served-versions` file at
    /// `served_versions_file_path`. A missing file keeps none. A line for an id
    /// that the table does not hold is skipped. A malformed line drops every
    /// served version and rewrites the file empty.
    ///
    /// # Errors
    /// The `io` error of reading, truncating or rewriting the file.
    fn load_served_versions(&mut self, served_versions_file_path: &Path) -> io::Result<()> {
        let file_content = read_whole_line_text(served_versions_file_path)?;
        let line_texts: Vec<&str> = file_content.lines().collect();
        match self.replay_served_lines(&line_texts) {
            Ok(()) => self.served_line_count_in_file = line_texts.len(),
            Err(line_number) => {
                tracing::warn!(
                    "the session folder served versions are unreadable at line {line_number}; \
                     every file counts as unread"
                );
                self.served_file_by_entry_id.clear();
                write_rewritten_file(served_versions_file_path, "")?;
                self.served_line_count_in_file = 0;
            }
        }
        Ok(())
    }

    /// Replay `line_texts` of the `served-versions` file in order. Gives the
    /// 1-based number of the first line that does not parse or validate.
    fn replay_served_lines(&mut self, line_texts: &[&str]) -> Result<(), usize> {
        for (line_index, line_text) in line_texts.iter().enumerate() {
            let line_number = line_index + 1;
            let parsed_line: Value = serde_json::from_str(line_text).map_err(|_| line_number)?;
            let line_object = parsed_line.as_object().ok_or(line_number)?;
            let mut key_names: Vec<&str> = line_object.keys().map(String::as_str).collect();
            key_names.sort_unstable();
            if key_names
                == [
                    "file_length_bytes",
                    "file_version",
                    "served_entry_id",
                    "unix_mode",
                ]
            {
                let (
                    Some(served_entry_id),
                    Some(file_version),
                    Some(file_length_bytes),
                    Some(unix_mode),
                ) = (
                    line_object["served_entry_id"].as_u64(),
                    line_object["file_version"].as_str(),
                    line_object["file_length_bytes"].as_u64(),
                    line_object["unix_mode"]
                        .as_u64()
                        .and_then(|unix_mode| u32::try_from(unix_mode).ok()),
                )
                else {
                    return Err(line_number);
                };
                if self.record_by_entry_id.contains_key(&served_entry_id) {
                    self.served_file_by_entry_id.insert(
                        served_entry_id,
                        ServedFile {
                            file_version: file_version.to_string(),
                            file_length_bytes,
                            unix_mode,
                        },
                    );
                }
                continue;
            }
            if key_names == ["forgotten_entry_id"] {
                let forgotten_entry_id = line_object["forgotten_entry_id"]
                    .as_u64()
                    .ok_or(line_number)?;
                self.served_file_by_entry_id.remove(&forgotten_entry_id);
                continue;
            }
            return Err(line_number);
        }
        Ok(())
    }

    /// Whether every record's parent chain reaches the root with no
    /// cycle and no unknown parent.
    fn has_rooted_parent_chains(&self) -> bool {
        for entry_id in self.record_by_entry_id.keys() {
            let mut current_entry_id = *entry_id;
            let mut step_count = 0usize;
            loop {
                if current_entry_id == ROOT_ENTRY_ID {
                    break;
                }
                let Some(record) = self.record_by_entry_id.get(&current_entry_id) else {
                    return false;
                };
                current_entry_id = record.parent_entry_id;
                step_count += 1;
                if step_count > self.record_by_entry_id.len() {
                    return false;
                }
            }
        }
        true
    }

    /// Drop every record and index entry.
    fn clear_records(&mut self) {
        self.record_by_entry_id.clear();
        self.entry_id_by_parent_and_name.clear();
        self.child_entry_ids_by_parent_entry_id.clear();
        self.use_stamp_by_entry_id.clear();
        self.entry_id_by_use_stamp.clear();
        self.next_use_stamp = 0;
        self.pending_append_lines.clear();
        self.served_file_by_entry_id.clear();
        self.pending_served_lines.clear();
    }

    /// Insert the root record when the table holds none.
    fn insert_root_if_absent(&mut self) {
        if !self.record_by_entry_id.contains_key(&ROOT_ENTRY_ID) {
            self.insert_record(ROOT_ENTRY_ID, ROOT_ENTRY_ID, "");
        }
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
            current_entry_id = record.parent_entry_id;
        }
    }

    /// Every descendant id of `entry_id`, in no set order.
    pub(crate) fn descendant_entry_ids(&self, entry_id: u64) -> Vec<u64> {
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
    pub(crate) fn can_assign(&self, parent_entry_id: u64) -> bool {
        self.record_by_entry_id.contains_key(&parent_entry_id) && self.next_entry_id < u64::MAX
    }

    /// Assign the id of (`parent_entry_id`, `entry_name`): the
    /// standing id when the pair holds one, else a fresh id from the
    /// counter, evicting the longest-unused leaf first when the
    /// table stands at its limit. Either way the id and its
    /// ancestors are touched.
    pub(crate) fn assign_entry_id(&mut self, parent_entry_id: u64, entry_name: &str) -> u64 {
        if let Some(standing_entry_id) = self.find_entry_id(parent_entry_id, entry_name) {
            self.touch_entry(standing_entry_id);
            return standing_entry_id;
        }
        while self.record_by_entry_id.len() >= MAX_ENTRY_ID_COUNT {
            self.touch_entry(parent_entry_id);
            let Some(least_recently_used_leaf_id) = self.least_recently_used_leaf_id() else {
                break;
            };
            self.remove_record(least_recently_used_leaf_id);
            let leave_line = LeaveLine {
                left_entry_id: least_recently_used_leaf_id,
            };
            self.pending_append_lines.push(format!(
                "{}\n",
                serde_json::to_string(&leave_line).unwrap_or_default()
            ));
        }
        let entry_id = self.next_entry_id;
        self.next_entry_id = self.next_entry_id.saturating_add(1);
        self.insert_record(entry_id, parent_entry_id, entry_name);
        let assign_line = AssignLine {
            entry_id,
            parent_entry_id,
            entry_name: entry_name.to_string(),
        };
        self.pending_append_lines.push(format!(
            "{}\n",
            serde_json::to_string(&assign_line).unwrap_or_default()
        ));
        self.touch_entry(entry_id);
        entry_id
    }

    /// Remove `entry_id` and every descendant id from the table and
    /// queue a leave line for each. Returns the removed ids: the
    /// descendants, then `entry_id`. Empty when `entry_id` is the root
    /// or the table holds no such id.
    pub(crate) fn remove_entry_subtree(&mut self, entry_id: u64) -> Vec<u64> {
        if entry_id == ROOT_ENTRY_ID || !self.record_by_entry_id.contains_key(&entry_id) {
            return Vec::new();
        }
        let mut removed_entry_ids = self.descendant_entry_ids(entry_id);
        removed_entry_ids.push(entry_id);
        for removed_entry_id in &removed_entry_ids {
            self.remove_record(*removed_entry_id);
            let leave_line = LeaveLine {
                left_entry_id: *removed_entry_id,
            };
            self.pending_append_lines.push(format!(
                "{}\n",
                serde_json::to_string(&leave_line).unwrap_or_default()
            ));
        }
        removed_entry_ids
    }

    /// Move `entry_id` and its descendants under `new_parent_entry_id`
    /// with `new_entry_name`. The moved id keeps its served version. A
    /// different id at that name is removed with its descendants. Returns the
    /// removed ids, or `None` when `entry_id` is the root or the table holds
    /// no such id.
    pub(crate) fn move_entry_id(
        &mut self,
        entry_id: u64,
        new_parent_entry_id: u64,
        new_entry_name: &str,
    ) -> Option<Vec<u64>> {
        if entry_id == ROOT_ENTRY_ID || !self.record_by_entry_id.contains_key(&entry_id) {
            return None;
        }
        let standing_entry_id = self.find_entry_id(new_parent_entry_id, new_entry_name);
        let served_file = self.served_file_by_entry_id.remove(&entry_id);
        self.remove_record(entry_id);
        let leave_line = LeaveLine {
            left_entry_id: entry_id,
        };
        self.pending_append_lines.push(format!(
            "{}\n",
            serde_json::to_string(&leave_line).unwrap_or_default()
        ));
        let replaced_entry_ids = match standing_entry_id {
            Some(replaced_entry_id) if replaced_entry_id != entry_id => {
                self.remove_entry_subtree(replaced_entry_id)
            }
            _ => Vec::new(),
        };
        self.insert_record(entry_id, new_parent_entry_id, new_entry_name);
        if let Some(served_file) = served_file {
            self.served_file_by_entry_id.insert(entry_id, served_file);
        }
        let assign_line = AssignLine {
            entry_id,
            parent_entry_id: new_parent_entry_id,
            entry_name: new_entry_name.to_string(),
        };
        self.pending_append_lines.push(format!(
            "{}\n",
            serde_json::to_string(&assign_line).unwrap_or_default()
        ));
        self.touch_entry(entry_id);
        Some(replaced_entry_ids)
    }

    /// The leaf (never the root) with the smallest use stamp:
    /// the first non-root entry of the stamp index. Touching an
    /// id stamps every ancestor after it, so that entry's id has
    /// no live children.
    fn least_recently_used_leaf_id(&self) -> Option<u64> {
        for entry_id in self.entry_id_by_use_stamp.values() {
            if *entry_id == ROOT_ENTRY_ID {
                continue;
            }
            debug_assert!(
                self.child_entry_ids_by_parent_entry_id
                    .get(entry_id)
                    .is_none_or(|child_entry_ids| child_entry_ids.is_empty()),
                "the least recently used id is a leaf"
            );
            return Some(*entry_id);
        }
        None
    }

    /// Take the queued append lines. The caller writes them under
    /// the append lock, outside the id lock.
    pub(crate) fn take_pending_append_lines(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_append_lines)
    }

    /// Count `appended_line_count` lines the caller wrote.
    /// Returns whether the file holds more than twice the live
    /// count plus the slack, so the caller rewrites it whole.
    pub(crate) fn note_lines_appended(&mut self, appended_line_count: usize) -> bool {
        self.line_count_in_file += appended_line_count;
        let live_count = self.record_by_entry_id.len();
        self.line_count_in_file > 2 * live_count + REWRITE_LINE_SLACK_COUNT
    }

    /// Note a whole rewrite the caller finished writing and
    /// renaming: queued lines stand represented in it and drop.
    pub(crate) fn note_rewritten(&mut self, rewritten_line_count: usize) {
        self.line_count_in_file = rewritten_line_count;
        self.pending_append_lines.clear();
    }

    /// Replace this table with `durable_table`. Each entry id that this table
    /// still holds takes its served version from this table, or has none when
    /// this table has none. Each entry id that only `durable_table` holds keeps
    /// the served version `durable_table` loaded. The durable table's pending
    /// served lines drop.
    pub(crate) fn replace_with_durable_table_keeping_served_files(
        &mut self,
        mut durable_table: IdTable,
    ) {
        durable_table
            .served_file_by_entry_id
            .retain(|entry_id, _| !self.record_by_entry_id.contains_key(entry_id));
        for (&entry_id, served_file) in &self.served_file_by_entry_id {
            if durable_table.record_by_entry_id.contains_key(&entry_id) {
                durable_table
                    .served_file_by_entry_id
                    .insert(entry_id, served_file.clone());
            }
        }
        durable_table.pending_served_lines.clear();
        *self = durable_table;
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
    /// version. A path with no id keeps nothing. A change queues one line for
    /// the `served-versions` file.
    pub(crate) fn record_served_file(
        &mut self,
        path_names: &[String],
        attributes: &FileServiceAttributes,
    ) {
        let Some(entry_id) = self.find_entry_id_by_path(path_names) else {
            return;
        };
        if attributes.entry_kind != FileEntryKind::RegularFile {
            self.forget_served_entry(entry_id);
            return;
        }
        let served_file = ServedFile {
            file_version: attributes.file_version.clone(),
            file_length_bytes: attributes.file_length_bytes,
            unix_mode: attributes.unix_mode,
        };
        if self.served_file_by_entry_id.get(&entry_id) == Some(&served_file) {
            return;
        }
        let served_line = ServedLine {
            served_entry_id: entry_id,
            file_version: &served_file.file_version,
            file_length_bytes: served_file.file_length_bytes,
            unix_mode: served_file.unix_mode,
        };
        self.pending_served_lines.push(format!(
            "{}\n",
            serde_json::to_string(&served_line).unwrap_or_default()
        ));
        self.served_file_by_entry_id.insert(entry_id, served_file);
    }

    /// Keep `attributes` as the served version of the file at `path_names`
    /// ([`record_served_file`](Self::record_served_file)) only when its served
    /// version is `served_version`. Every other served version stays, and a
    /// path with no served version keeps none.
    ///
    /// Example: an app read `version-1`, desk then holds `version-2`, and a
    /// mode change answers the version it kept as `version-2`: the served
    /// version stays `version-1`, so the app's next save finds the file
    /// changed on desk.
    pub(crate) fn record_served_file_if_served_at(
        &mut self,
        path_names: &[String],
        attributes: &FileServiceAttributes,
        served_version: &str,
    ) {
        let is_served_at = self
            .find_served_file(path_names)
            .is_some_and(|served_file| served_file.file_version == served_version);
        if is_served_at {
            self.record_served_file(path_names, attributes);
        }
    }

    /// Forget the served version of the file at `path_names`. A change queues
    /// one line for the `served-versions` file.
    pub(crate) fn forget_served_file(&mut self, path_names: &[String]) {
        if let Some(entry_id) = self.find_entry_id_by_path(path_names) {
            self.forget_served_entry(entry_id);
        }
    }

    /// Forget the served version of `entry_id`, and queue its forgotten line
    /// when it kept one.
    fn forget_served_entry(&mut self, entry_id: u64) {
        if self.served_file_by_entry_id.remove(&entry_id).is_none() {
            return;
        }
        let forgotten_line = ForgottenLine {
            forgotten_entry_id: entry_id,
        };
        self.pending_served_lines.push(format!(
            "{}\n",
            serde_json::to_string(&forgotten_line).unwrap_or_default()
        ));
    }

    /// Take the queued lines of the `served-versions` file. The caller writes
    /// them under its append lock, outside the id lock.
    pub(crate) fn take_pending_served_lines(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_served_lines)
    }

    /// Count `appended_line_count` lines the caller wrote to the
    /// `served-versions` file. Returns whether the file holds more than twice
    /// the served count plus the slack, so the caller rewrites it whole.
    pub(crate) fn note_served_lines_appended(&mut self, appended_line_count: usize) -> bool {
        self.served_line_count_in_file += appended_line_count;
        self.served_line_count_in_file
            > 2 * self.served_file_by_entry_id.len() + REWRITE_LINE_SLACK_COUNT
    }

    /// Render every served version as the whole text of the `served-versions`
    /// file, one served line per file, and drop the queued lines, which the
    /// text holds. Returns the text and its line count. The caller writes and
    /// renames the text, then calls
    /// [`note_served_rewritten`](Self::note_served_rewritten).
    pub(crate) fn render_served_rewrite_text(&mut self) -> (String, usize) {
        self.pending_served_lines.clear();
        let mut file_text = String::new();
        for (entry_id, served_file) in &self.served_file_by_entry_id {
            let served_line = ServedLine {
                served_entry_id: *entry_id,
                file_version: &served_file.file_version,
                file_length_bytes: served_file.file_length_bytes,
                unix_mode: served_file.unix_mode,
            };
            file_text.push_str(&format!(
                "{}\n",
                serde_json::to_string(&served_line).unwrap_or_default()
            ));
        }
        (file_text, self.served_file_by_entry_id.len())
    }

    /// Note a whole rewrite of the `served-versions` file that holds
    /// `rewritten_line_count` lines.
    pub(crate) fn note_served_rewritten(&mut self, rewritten_line_count: usize) {
        self.served_line_count_in_file = rewritten_line_count;
    }

    /// Render the whole table as rewrite text: a counter line,
    /// then one assign line per live record in ascending use
    /// order. Returns the text and its line count. The caller
    /// writes and renames the text, then calls `note_rewritten`.
    pub(crate) fn render_rewrite_text(&self) -> (String, usize) {
        let mut file_text = String::new();
        let counter_line = CounterLine {
            next_entry_id: self.next_entry_id,
        };
        file_text.push_str(&format!(
            "{}\n",
            serde_json::to_string(&counter_line).unwrap_or_default()
        ));
        let mut line_count = 1usize;
        for entry_id in self.entry_id_by_use_stamp.values() {
            let Some(record) = self.record_by_entry_id.get(entry_id) else {
                continue;
            };
            let assign_line = AssignLine {
                entry_id: *entry_id,
                parent_entry_id: record.parent_entry_id,
                entry_name: record.entry_name.clone(),
            };
            file_text.push_str(&format!(
                "{}\n",
                serde_json::to_string(&assign_line).unwrap_or_default()
            ));
            line_count += 1;
        }
        (file_text, line_count)
    }
}

/// The text of the file at `file_path` up to its last whole line. A missing
/// file gives an empty text. A file whose last line has no newline, as a write
/// cut by a process end leaves it, is cut back to its last whole line, so the
/// next append starts on a line boundary.
///
/// # Errors
/// The `io` error of reading or truncating the file.
fn read_whole_line_text(file_path: &Path) -> io::Result<String> {
    let mut file_content = match std::fs::read_to_string(file_path) {
        Ok(content) => content,
        Err(read_error) if read_error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(read_error) => return Err(read_error),
    };
    if file_content.is_empty() || file_content.ends_with('\n') {
        return Ok(file_content);
    }
    let whole_byte_count = file_content
        .rfind('\n')
        .map(|newline_index| newline_index + 1)
        .unwrap_or(0);
    OpenOptions::new()
        .write(true)
        .open(file_path)?
        .set_len(whole_byte_count as u64)?;
    file_content.truncate(whole_byte_count);
    Ok(file_content)
}

/// Write `file_text` to `<name>.new` beside `file_path` (mode 0600 on
/// Unix), then rename it over `file_path`.
///
/// # Errors
/// The `io` error of writing or renaming.
pub(crate) fn write_rewritten_file(file_path: &Path, file_text: &str) -> io::Result<()> {
    let new_file_path = file_path.with_extension("new");
    {
        let mut new_file_options = OpenOptions::new();
        new_file_options.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            new_file_options.mode(0o600);
        }
        let mut new_file = new_file_options.open(&new_file_path)?;
        new_file.write_all(file_text.as_bytes())?;
        new_file.sync_all()?;
    }
    std::fs::rename(&new_file_path, file_path)
}
