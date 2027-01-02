//! The kept listings and attributes of one session folder, in
//! memory: what the viewer holds, which folders a watch covers,
//! and whether an answer can come from what is held or desk must
//! be asked.
//!
//! A kept listing is complete, or it is partial: it holds only the names
//! that desk was asked about, each present or absent. Every answer from desk
//! names the change watch that stood on the folder before desk read it. While
//! that watch stands, each later change arrives as a watch record, so an
//! answer and a record that cross on the way end in the state of the record.
//! The answer to a change of the viewer's own is the exception: a record that
//! desk can have made before that change ended does not replace it. When the
//! two differ, desk is asked at the next use of the entry. While the viewer's own
//! rename, create or delete of a name runs, each record about that name is held.
//! It is applied once the change ended, with the newest folder attributes that
//! arrived until then.
//!
//! While no connection stands, an entry answers from its last known state: what
//! its listing held last. Once a connection stands again, desk is asked at the
//! first use of each entry.
//!
//! The module is pure: no I/O, no locks, no clock. One stamp
//! counter stands in for read recency. Plans return owned values,
//! and the executor makes a call to desk only on `AskDesk`.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use koshi_ipc::file_service::{
    EntryChangeKind, FileEntryKind, FileServiceAttributes, FileServiceEntry,
    FileServiceWatchRecord, FolderWatchState,
};

use koshi_link::file_service_client::ListedFolder;

use super::change_events::{SessionMachineChange, SessionMachineChangeKind};
use super::range_cache::{MIN_BLOCK_COST_BYTES, RANGE_CACHE_BLOCK_BYTE_COUNT};

#[cfg(test)]
mod tests;

/// The most entries kept across all listings.
pub(crate) const MAX_KEPT_ENTRY_COUNT: usize = 200_000;

/// The maximum paths that track changes during calls.
const MAX_CHANGED_PATH_COUNT: usize = 4096;

/// The most watch records held. A record beyond that is applied at once, after the
/// held ones about the same name.
const MAX_HELD_RECORD_COUNT: usize = 1024;

/// The most link targets kept.
const MAX_KEPT_LINK_TARGET_COUNT: usize = 4096;

/// The most files whose served version is kept. At the limit, the file kept
/// longest goes.
const MAX_SERVED_FILE_COUNT: usize = 4096;

/// The most entries of a folder that desk lists for one missing name.
pub(crate) const MAX_LISTED_ENTRY_COUNT_ON_MISS: u64 = 2048;

/// The most folders that one search for small files goes through.
const MAX_SEARCHED_FOLDER_COUNT: usize = 4096;

/// The version of a regular file whose bytes a read on this machine gave, or
/// that the viewer's own last change left, with the length and the mode of that
/// version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServedFile {
    pub file_version: String,
    pub file_length_bytes: u64,
    pub unix_mode: u32,
}

/// One regular file that fits one cache block, as its listing holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SmallFile {
    pub path_names: Vec<String>,
    pub file_version: String,
    /// The length of the file. Never 0.
    pub byte_count: u64,
}

impl SmallFile {
    /// How much of the cache limit the file takes at least.
    pub(crate) fn get_cache_byte_count(&self) -> u64 {
        self.byte_count.max(MIN_BLOCK_COST_BYTES)
    }
}

/// How one kept folder's freshness is established.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FolderCoverage {
    /// A live watch on this connection covers the folder. The
    /// number is the watch's number on this connection generation.
    Watched { change_watch_number: u64 },
    /// Desk holds no watch on the folder. Each use asks desk once.
    CheckedAtUse,
    /// The watch that covered the folder ended. The next use asks desk for
    /// the folder again.
    WatchLost,
}

/// What one kept listing holds about one name.
#[derive(Debug, Clone, PartialEq, Eq)]
enum KeptEntryState {
    /// The entry stands with these attributes.
    Present(FileServiceAttributes),
    /// Desk must be asked before the entry is used.
    Unread {
        /// The attributes that the listing held last. `None` for a name that
        /// it never held with attributes.
        last_attributes: Option<FileServiceAttributes>,
    },
    /// The listing before this one held the name, and desk said nothing about it
    /// since. Desk must be asked before the entry is used.
    CarriedOver {
        /// The attributes that the listing before this one held last.
        last_attributes: Option<FileServiceAttributes>,
    },
    /// No entry stands under the name.
    Absent,
}

/// One kept listing, ready to answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KnownFolderListing {
    /// Every entry of the folder, sorted by stored name. Each
    /// entry holds its attributes.
    pub entries: Vec<FileServiceEntry>,
    /// The names in the folder the wire cannot carry.
    pub unrepresentable_entry_names: Vec<String>,
}

/// The plan for one entry lookup or attribute read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KeptEntryPlan {
    /// The kept attributes answer the call.
    Answered(FileServiceAttributes),
    /// The watched folder holds no such name.
    NotFound,
    /// Desk must be asked for the one entry.
    AskDesk,
    /// Desk must be asked for the whole folder that holds the entry: another
    /// name of the folder was asked before.
    ListParentFolder,
}

/// The plan for one folder listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum KeptListPlan {
    /// The kept listing answers the call.
    Answered(KnownFolderListing),
    /// Desk must be asked.
    AskDesk,
}

/// One folder's kept listing.
#[derive(Debug, Clone)]
struct KeptListing {
    /// What the listing holds, by stored name.
    entry_state_by_name: BTreeMap<String, KeptEntryState>,
    /// Names the wire cannot carry, in the order desk sent them.
    unrepresentable_entry_names: Vec<String>,
    /// The folder's own attributes. `None` means desk must be asked before
    /// they are used.
    folder_attributes: Option<FileServiceAttributes>,
    /// The folder's own attributes that the listing held last, once
    /// `folder_attributes` is `None`.
    last_folder_attributes: Option<FileServiceAttributes>,
    /// How the folder's freshness is established.
    coverage: FolderCoverage,
    /// Whether a name that the listing does not hold stands for no entry.
    is_complete: bool,
    /// Whether the names of this listing were complete before the watch of the
    /// folder ended.
    has_been_complete: bool,
    /// Whether desk refused to list the folder for one missing name: it holds
    /// more than [`MAX_LISTED_ENTRY_COUNT_ON_MISS`] entries, or it cannot be
    /// listed.
    is_listing_on_miss_refused: bool,
    /// [`KeptEntries::name_change_count`] at the last change of the names that
    /// the folder shows. `0` before the first change.
    names_change_number: u64,
}

impl KeptListing {
    /// A partial listing that holds no name.
    fn new_partial(
        coverage: FolderCoverage,
        folder_attributes: Option<FileServiceAttributes>,
    ) -> KeptListing {
        KeptListing {
            entry_state_by_name: BTreeMap::new(),
            unrepresentable_entry_names: Vec::new(),
            folder_attributes,
            last_folder_attributes: None,
            coverage,
            is_complete: false,
            has_been_complete: false,
            is_listing_on_miss_refused: false,
            names_change_number: 0,
        }
    }

    /// Whether the folder shows the name `name`.
    fn has_name(&self, name: &str) -> bool {
        !matches!(
            self.entry_state_by_name.get(name),
            None | Some(KeptEntryState::Absent)
        )
    }

    /// The names that the folder shows, in name order.
    fn list_names(&self) -> impl Iterator<Item = &String> {
        self.entry_state_by_name
            .keys()
            .filter(|name| self.has_name(name))
    }

    /// An empty folder occupies one place.
    fn entry_count(&self) -> usize {
        (self.entry_state_by_name.len() + self.unrepresentable_entry_names.len()).max(1)
    }

    /// Set that desk must be asked before the entry `name` is used. The
    /// listing keeps the attributes that it held last.
    fn mark_unread(&mut self, name: &str) {
        let last_attributes = match self.entry_state_by_name.remove(name) {
            Some(KeptEntryState::Present(attributes)) => Some(attributes),
            Some(
                KeptEntryState::Unread { last_attributes }
                | KeptEntryState::CarriedOver { last_attributes },
            ) => last_attributes,
            Some(KeptEntryState::Absent) | None => None,
        };
        self.entry_state_by_name
            .insert(name.to_owned(), KeptEntryState::Unread { last_attributes });
    }

    /// What the listing says about `name`. `None` when it says nothing.
    fn find_entry_state(&self, name: &str) -> Option<&KeptEntryState> {
        match self.entry_state_by_name.get(name) {
            None if self.is_complete => Some(&KeptEntryState::Absent),
            entry_state => entry_state,
        }
    }

    /// Set the folder's own attributes. `None` keeps the attributes before it as
    /// the last known ones.
    fn set_folder_attributes(&mut self, folder_attributes: Option<FileServiceAttributes>) {
        let replaced_attributes = std::mem::replace(&mut self.folder_attributes, folder_attributes);
        if self.folder_attributes.is_some() {
            self.last_folder_attributes = None;
        } else if replaced_attributes.is_some() {
            self.last_folder_attributes = replaced_attributes;
        }
    }

    /// Take the last known state of `previous_listing`, a listing of the same
    /// folder, for each thing that this partial listing does not hold.
    fn take_last_known_state(&mut self, previous_listing: &KeptListing) {
        self.has_been_complete = previous_listing.is_complete || previous_listing.has_been_complete;
        for (name, entry_state) in &previous_listing.entry_state_by_name {
            let last_attributes = match entry_state {
                KeptEntryState::Present(attributes) => Some(attributes.clone()),
                KeptEntryState::Unread { last_attributes }
                | KeptEntryState::CarriedOver { last_attributes } => last_attributes.clone(),
                KeptEntryState::Absent => continue,
            };
            self.entry_state_by_name
                .entry(name.clone())
                .or_insert(KeptEntryState::CarriedOver { last_attributes });
        }
        if self.unrepresentable_entry_names.is_empty() {
            self.unrepresentable_entry_names
                .clone_from(&previous_listing.unrepresentable_entry_names);
        }
    }

    /// What the listing says about `name` while no connection stands. `None`
    /// when it says nothing.
    fn find_last_known_entry_state(&self, name: &str) -> Option<&KeptEntryState> {
        match self.entry_state_by_name.get(name) {
            None if self.is_complete || self.has_been_complete => Some(&KeptEntryState::Absent),
            entry_state => entry_state,
        }
    }

    fn get_last_known_folder_attributes(&self) -> Option<&FileServiceAttributes> {
        self.folder_attributes
            .as_ref()
            .or(self.last_folder_attributes.as_ref())
    }

    fn is_watched(&self) -> bool {
        matches!(self.coverage, FolderCoverage::Watched { .. })
    }

    /// Set what the listing holds about `name`. A complete listing holds no
    /// absent name.
    fn set_entry_state(&mut self, name: &str, entry_state: KeptEntryState) {
        if matches!(entry_state, KeptEntryState::Unread { .. }) {
            self.mark_unread(name);
        } else if self.is_complete && entry_state == KeptEntryState::Absent {
            self.entry_state_by_name.remove(name);
        } else {
            self.entry_state_by_name
                .insert(name.to_owned(), entry_state);
        }
    }
}

/// One kept listing and when it was last read.
#[derive(Debug, Clone)]
struct KeptUnit {
    /// The listing of the folder at this path.
    listing: KeptListing,
    /// The stamp of the last read of this unit.
    last_read_stamp: u64,
}

/// The last change of one path.
#[derive(Debug, Clone)]
struct PathChange {
    /// The stamp of the change.
    change_stamp: u64,
    /// The stamp of the last change after which another entry can stand at the
    /// path. 0 without one.
    replaced_stamp: u64,
    /// The state that a watch record reported. `None` for a change that no
    /// watch record reported.
    reported_state: Option<KeptEntryState>,
}

/// Whether `change_kind` says that a name got an entry or lost it.
fn is_name_change(change_kind: EntryChangeKind) -> bool {
    matches!(
        change_kind,
        EntryChangeKind::Created | EntryChangeKind::Renamed | EntryChangeKind::Removed
    )
}

/// Whether two reads of one path found the same entry. An entry with no identity
/// key is the same as no other.
fn is_same_entry(first: &FileServiceAttributes, second: &FileServiceAttributes) -> bool {
    !first.entry_identity_key.is_empty() && first.entry_identity_key == second.entry_identity_key
}

/// The folder and the name of the entry that `record` is about. `None` for a record
/// about no entry.
fn find_record_entry(record: &FileServiceWatchRecord) -> Option<(&[String], &str)> {
    match record {
        FileServiceWatchRecord::EntryChanged {
            folder_path_names,
            entry_name,
            ..
        } => Some((folder_path_names, entry_name)),
        _ => None,
    }
}

/// Whether `path` is the path of the entry `entry_name` in `folder_path_names`.
fn is_path_of(path: &[String], folder_path_names: &[String], entry_name: &str) -> bool {
    path.split_last()
        .is_some_and(|(name, parent)| name == entry_name && parent == folder_path_names)
}

/// The target of one version of a link.
#[derive(Debug, Clone, PartialEq, Eq)]
struct KeptLinkTarget {
    /// The version of the link that has the target.
    file_version: String,
    /// The names of the target.
    target_names: Vec<String>,
}

/// Kept entries, ordered by path and by read time.
#[derive(Default)]
pub(crate) struct KeptEntries {
    unit_by_path: BTreeMap<Vec<String>, KeptUnit>,
    path_by_stamp: BTreeMap<u64, Vec<String>>,
    kept_entry_count: usize,
    next_stamp: u64,
    current_connection_generation: u64,
    has_watch_stream: bool,
    change_stamp: u64,
    discard_before: u64,
    last_change_by_path: BTreeMap<Vec<String>, PathChange>,
    /// The highest answer number that the current connection read.
    last_answer_number: Arc<AtomicU64>,
    /// The value of `last_answer_number` after the viewer's own last change of
    /// each path on the current connection.
    own_change_number_by_path: BTreeMap<Vec<String>, u64>,
    /// The number of every own change that the map no longer holds, or a higher
    /// one. A path that the map does not hold takes this number.
    dropped_own_change_number: u64,
    /// The names that the viewer's own running changes give an entry or take
    /// from one. A name stands here once for each such change.
    own_changing_paths: Vec<Vec<String>>,
    /// The watch records about those names, oldest first.
    held_records: Vec<FileServiceWatchRecord>,
    /// The target of each link, as desk answered it last.
    link_target_by_path: BTreeMap<Vec<String>, KeptLinkTarget>,
    /// The changes of the names of the kept listings, over all folders.
    name_change_count: u64,
    /// The served version of each file, with the stamp it was kept at. A new
    /// edit of the file starts from it.
    served_file_by_path: BTreeMap<Vec<String>, (u64, ServedFile)>,
    /// The paths of `served_file_by_path` by their stamp, oldest first.
    served_path_by_stamp: BTreeMap<u64, Vec<String>>,
    /// The stamp the next served file is kept at.
    next_served_stamp: u64,
}

impl KeptEntries {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Follow the connection `generation`, or none for generation 0.
    /// `last_answer_number` holds the highest answer number that this connection
    /// read.
    pub(crate) fn set_current_connection(
        &mut self,
        generation: u64,
        last_answer_number: Arc<AtomicU64>,
    ) {
        self.last_answer_number = last_answer_number;
        self.own_change_number_by_path.clear();
        self.dropped_own_change_number = 0;
        self.held_records.clear();
        self.current_connection_generation = generation;
        self.has_watch_stream = generation != 0;
        self.invalidate_all_folders();
    }

    pub(crate) fn end_watch_stream(&mut self) {
        self.has_watch_stream = false;
        self.invalidate_all_folders();
    }

    fn invalidate_all_folders(&mut self) {
        for unit in self.unit_by_path.values_mut() {
            if unit.listing.is_watched() {
                unit.listing.coverage = FolderCoverage::WatchLost;
            }
        }
        self.change_stamp += 1;
        self.discard_before = self.change_stamp;
        self.last_change_by_path.clear();
    }

    /// Capture this under the same lock that applies watch records.
    pub(crate) fn read_stamp(&self) -> u64 {
        self.change_stamp
    }

    /// A reply cannot replace a change to its path, and says nothing about a
    /// path below a folder that another entry replaced.
    pub(crate) fn can_apply(&self, path: &[String], generation: u64, started: u64) -> bool {
        generation == self.current_connection_generation && self.is_path_unchanged(path, started)
    }

    pub(super) fn is_path_unchanged(&self, path: &[String], started: u64) -> bool {
        if started < self.discard_before {
            return false;
        }
        if started == self.change_stamp {
            return true;
        }
        self.find_change_since(path, started).is_none()
            && self.has_same_folders_above(path, started)
    }

    /// The last change of `path`, when it is newer than `started`.
    fn find_change_since(&self, path: &[String], started: u64) -> Option<&PathChange> {
        self.last_change_by_path
            .get(path)
            .filter(|path_change| path_change.change_stamp > started)
    }

    /// Whether every folder above `path` is the one that stood there at
    /// `started`.
    fn has_same_folders_above(&self, path: &[String], started: u64) -> bool {
        (0..path.len()).all(|depth| {
            self.last_change_by_path
                .get(&path[..depth])
                .is_none_or(|path_change| path_change.replaced_stamp <= started)
        })
    }

    /// Whether the folder that an answer gave as `folder_attributes` still
    /// stands at `path`. The call that got the answer started at `started`.
    /// Attributes of the folder can have changed since.
    fn is_same_folder(
        &self,
        path: &[String],
        folder_attributes: &FileServiceAttributes,
        started: u64,
    ) -> bool {
        if started < self.discard_before || !self.has_same_folders_above(path, started) {
            return false;
        }
        self.find_change_since(path, started)
            .is_none_or(|path_change| {
                path_change.replaced_stamp <= started
                    || matches!(
                        &path_change.reported_state,
                        Some(KeptEntryState::Present(attributes))
                            if is_same_entry(attributes, folder_attributes)
                    )
            })
    }

    /// Whether the entry that `attributes` describe is the one that the listing
    /// of its folder held last at `path`.
    fn is_last_known_entry(&self, path: &[String], attributes: &FileServiceAttributes) -> bool {
        let Some((name, parent)) = path.split_last() else {
            return false;
        };
        let entry_state = self
            .listing(parent)
            .and_then(|listing| listing.entry_state_by_name.get(name));
        matches!(
            entry_state,
            Some(
                KeptEntryState::Present(known_attributes)
                    | KeptEntryState::Unread {
                        last_attributes: Some(known_attributes),
                    }
                    | KeptEntryState::CarriedOver {
                        last_attributes: Some(known_attributes),
                    }
            ) if is_same_entry(known_attributes, attributes)
        )
    }

    /// Note a change of `path` after which another entry can stand there.
    fn record_change(&mut self, path: &[String]) {
        self.record_path_change(path, None, false);
    }

    /// Note a change of `path`. With `is_entry_kept`, the entry that stood there
    /// before still does.
    fn record_path_change(
        &mut self,
        path: &[String],
        reported_state: Option<KeptEntryState>,
        is_entry_kept: bool,
    ) {
        self.change_stamp += 1;
        if self.last_change_by_path.len() >= MAX_CHANGED_PATH_COUNT {
            self.discard_before = self.change_stamp;
            self.last_change_by_path.clear();
        }
        let replaced_stamp = if is_entry_kept {
            self.last_change_by_path
                .get(path)
                .map_or(0, |path_change| path_change.replaced_stamp)
        } else {
            self.change_stamp
        };
        self.last_change_by_path.insert(
            path.to_vec(),
            PathChange {
                change_stamp: self.change_stamp,
                replaced_stamp,
                reported_state,
            },
        );
    }

    /// Hold each watch record about a name in `paths`, which a change of the
    /// viewer's own gives an entry or takes from one, until
    /// [`end_own_name_change`](Self::end_own_name_change).
    pub(crate) fn begin_own_name_change(&mut self, paths: &[Vec<String>]) {
        self.own_changing_paths.extend_from_slice(paths);
    }

    /// End the change that began with `paths`. Gives the held records about names
    /// that no other running change of the viewer holds, oldest first, for the
    /// caller to apply under the same lock.
    pub(crate) fn end_own_name_change(
        &mut self,
        paths: &[Vec<String>],
    ) -> Vec<FileServiceWatchRecord> {
        for path in paths {
            let path_index = self
                .own_changing_paths
                .iter()
                .position(|own_changing_path| own_changing_path == path);
            if let Some(path_index) = path_index {
                self.own_changing_paths.swap_remove(path_index);
            }
        }
        let (held_records, ended_records) = std::mem::take(&mut self.held_records)
            .into_iter()
            .partition(|held_record| self.is_own_name_changing(held_record));
        self.held_records = held_records;
        ended_records
    }

    /// Take `record`, which arrived now. Gives the records for the caller to apply
    /// under the same lock, oldest first. A record about a name that a running
    /// change of the viewer holds is held, and gives none. One beyond
    /// [`MAX_HELD_RECORD_COUNT`] gives the held records about its name, then itself.
    pub(crate) fn hold_watch_record(
        &mut self,
        record: FileServiceWatchRecord,
    ) -> Vec<FileServiceWatchRecord> {
        self.refresh_held_folder_attributes(&record);
        if !self.is_own_name_changing(&record) {
            return vec![record];
        }
        if self.held_records.len() < MAX_HELD_RECORD_COUNT {
            self.held_records.push(record);
            return Vec::new();
        }
        let record_entry = find_record_entry(&record);
        let (mut due_records, held_records): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.held_records)
                .into_iter()
                .partition(|held_record| find_record_entry(held_record) == record_entry);
        self.held_records = held_records;
        due_records.push(record);
        due_records
    }

    /// Give each held record the folder attributes of `record`, which arrived after
    /// it, when it carries attributes of the same folder: as the folder of its
    /// entry, or as its entry.
    fn refresh_held_folder_attributes(&mut self, record: &FileServiceWatchRecord) {
        let (FileServiceWatchRecord::EntryChanged {
            folder_path_names: changed_folder_path,
            folder_attributes: new_attributes,
            ..
        }
        | FileServiceWatchRecord::FolderChanged {
            folder_path_names: changed_folder_path,
            folder_attributes: new_attributes,
            ..
        }) = record
        else {
            return;
        };
        for held_record in &mut self.held_records {
            let FileServiceWatchRecord::EntryChanged {
                folder_path_names,
                entry_name,
                attributes,
                folder_attributes,
                ..
            } = held_record
            else {
                continue;
            };
            if folder_path_names == changed_folder_path {
                folder_attributes.clone_from(new_attributes);
            }
            let is_changed_folder = is_path_of(changed_folder_path, folder_path_names, entry_name);
            if is_changed_folder && attributes.is_some() && new_attributes.is_some() {
                attributes.clone_from(new_attributes);
            }
        }
    }

    /// Whether `record` is about a name that a running change of the viewer holds.
    fn is_own_name_changing(&self, record: &FileServiceWatchRecord) -> bool {
        let Some((folder_path_names, entry_name)) = find_record_entry(record) else {
            return false;
        };
        self.own_changing_paths
            .iter()
            .any(|own_changing_path| is_path_of(own_changing_path, folder_path_names, entry_name))
    }

    /// Note that the viewer's own change of the entry at `path` ended. A watch
    /// record that desk made before then no longer decides what the entry is.
    fn note_own_change(&mut self, path: &[String]) {
        let own_change_number = self.last_answer_number.load(Ordering::SeqCst);
        if self.own_change_number_by_path.len() >= MAX_CHANGED_PATH_COUNT {
            self.dropped_own_change_number = own_change_number;
            self.own_change_number_by_path.clear();
        }
        self.own_change_number_by_path
            .insert(path.to_vec(), own_change_number);
    }

    /// Whether the last change of `path` is the viewer's own: no watch record
    /// reported a state of `path` after it.
    fn is_last_change_own(&self, path: &[String]) -> bool {
        self.own_change_number_by_path.contains_key(path)
            && self
                .last_change_by_path
                .get(path)
                .is_some_and(|path_change| path_change.reported_state.is_none())
    }

    /// Whether desk can have made a watch record about `path` before it
    /// finished the viewer's own last change of `path`. `last_answer_number` is
    /// the one of the record.
    fn is_record_before_own_change(&self, path: &[String], last_answer_number: u64) -> bool {
        let own_change_number = self
            .own_change_number_by_path
            .get(path)
            .unwrap_or(&self.dropped_own_change_number);
        last_answer_number < *own_change_number
    }

    /// The names in `folder_path_names` that changed after `started`, each
    /// with its last change.
    fn list_entry_changes_since<'a>(
        &'a self,
        folder_path_names: &'a [String],
        started: u64,
    ) -> impl Iterator<Item = (&'a String, &'a PathChange)> {
        self.last_change_by_path
            .range(folder_path_names.to_vec()..)
            .take_while(|(path, _)| path.starts_with(folder_path_names))
            .filter(move |(path, path_change)| {
                path.len() == folder_path_names.len() + 1 && path_change.change_stamp > started
            })
            .filter_map(|(path, path_change)| Some((path.last()?, path_change)))
    }

    fn touch_path(&mut self, path: &[String]) {
        let Some(unit) = self.unit_by_path.get_mut(path) else {
            return;
        };
        self.path_by_stamp.remove(&unit.last_read_stamp);
        self.next_stamp += 1;
        unit.last_read_stamp = self.next_stamp;
        self.path_by_stamp.insert(self.next_stamp, path.to_vec());
    }

    fn remove_unit(&mut self, path: &[String]) {
        if let Some(unit) = self.unit_by_path.remove(path) {
            self.path_by_stamp.remove(&unit.last_read_stamp);
            self.kept_entry_count -= unit.listing.entry_count();
        }
    }

    fn evict_excess_entries(&mut self) {
        while self.kept_entry_count > MAX_KEPT_ENTRY_COUNT {
            let (_, path) = self
                .path_by_stamp
                .pop_first()
                .expect("each kept unit has a use stamp");
            self.remove_unit(&path);
        }
    }

    /// Whether a connection stands. Without one, the last known state of an
    /// entry answers.
    fn has_connection(&self) -> bool {
        self.current_connection_generation != 0
    }

    /// Plan one read of the entry at `path`, which names no root, for a call
    /// that changes the entry. `AskDesk` while no connection stands.
    pub(crate) fn plan_change_entry(&mut self, path: &[String]) -> KeptEntryPlan {
        if self.has_connection() {
            self.plan_read_entry_attributes(path)
        } else {
            KeptEntryPlan::AskDesk
        }
    }

    /// Plan one attribute read of the root at `path`, which has no folder above
    /// it: the root's own watch answers.
    pub(crate) fn plan_read_root_attributes(&mut self, path: &[String]) -> KeptEntryPlan {
        self.touch_path(path);
        self.plan_folder_attributes(path, None)
    }

    /// Plan one lookup or attribute read of the entry at `path`, which names
    /// no root.
    pub(crate) fn plan_read_entry_attributes(&mut self, path: &[String]) -> KeptEntryPlan {
        let Some((name, parent)) = path.split_last() else {
            return KeptEntryPlan::AskDesk;
        };
        self.touch_path(parent);
        if !self.has_connection() {
            return self.plan_last_known_attributes(path);
        }
        let Some(listing) = self.listing(parent) else {
            return KeptEntryPlan::AskDesk;
        };
        let missing_name_plan = if self.has_watch_stream
            && !listing.is_listing_on_miss_refused
            && !listing.entry_state_by_name.is_empty()
        {
            KeptEntryPlan::ListParentFolder
        } else {
            KeptEntryPlan::AskDesk
        };
        match listing.coverage {
            FolderCoverage::CheckedAtUse => return KeptEntryPlan::AskDesk,
            FolderCoverage::WatchLost => return missing_name_plan,
            FolderCoverage::Watched { .. } => {}
        }
        match listing.entry_state_by_name.get(name) {
            Some(KeptEntryState::Present(attributes)) => {
                if attributes.entry_kind == FileEntryKind::Directory {
                    self.plan_folder_attributes(path, Some(attributes))
                } else {
                    KeptEntryPlan::Answered(attributes.clone())
                }
            }
            Some(KeptEntryState::CarriedOver { .. }) => missing_name_plan,
            Some(KeptEntryState::Unread { .. }) => KeptEntryPlan::AskDesk,
            Some(KeptEntryState::Absent) => KeptEntryPlan::NotFound,
            None if listing.is_complete => KeptEntryPlan::NotFound,
            None => missing_name_plan,
        }
    }

    /// Plan one lookup or attribute read of the entry at `path`, which names no
    /// root, while no connection stands: the last attributes that the listing of
    /// its folder held answer, and a name that a complete listing does not hold
    /// stands for no entry. The attributes of a folder's own listing answer
    /// before both. `AskDesk` for an entry that no listing tells about.
    fn plan_last_known_attributes(&self, path: &[String]) -> KeptEntryPlan {
        let own_attributes = self
            .listing(path)
            .and_then(KeptListing::get_last_known_folder_attributes);
        let entry_state = path.split_last().and_then(|(name, parent)| {
            self.listing(parent)
                .and_then(|listing| listing.find_last_known_entry_state(name))
        });
        match (own_attributes, entry_state) {
            (_, Some(KeptEntryState::Absent)) => KeptEntryPlan::NotFound,
            (Some(attributes), _)
            | (None, Some(KeptEntryState::Present(attributes)))
            | (
                None,
                Some(
                    KeptEntryState::Unread {
                        last_attributes: Some(attributes),
                    }
                    | KeptEntryState::CarriedOver {
                        last_attributes: Some(attributes),
                    },
                ),
            ) => KeptEntryPlan::Answered(attributes.clone()),
            (
                None,
                None
                | Some(
                    KeptEntryState::Unread {
                        last_attributes: None,
                    }
                    | KeptEntryState::CarriedOver {
                        last_attributes: None,
                    },
                ),
            ) => KeptEntryPlan::AskDesk,
        }
    }

    /// Plan the attributes of the folder at `path`. `listed_attributes` is
    /// what the watched folder that holds it says about it. The folder's own
    /// watch, when one stands, answers instead. While no connection stands, the
    /// last attributes that the folder's own listing held answer.
    fn plan_folder_attributes(
        &self,
        path: &[String],
        listed_attributes: Option<&FileServiceAttributes>,
    ) -> KeptEntryPlan {
        let folder_attributes = match self.listing(path) {
            Some(listing) if !self.has_connection() => listing.get_last_known_folder_attributes(),
            Some(listing) => match listing.coverage {
                FolderCoverage::Watched { .. } => listing.folder_attributes.as_ref(),
                FolderCoverage::CheckedAtUse => None,
                FolderCoverage::WatchLost => listed_attributes,
            },
            None => listed_attributes,
        };
        match folder_attributes {
            Some(folder_attributes) => KeptEntryPlan::Answered(folder_attributes.clone()),
            None => KeptEntryPlan::AskDesk,
        }
    }

    /// Change the modified time of the folder at `path` into the time that the
    /// folder shows. The lowest bit is 0 while the folder's own listing stands
    /// with a watch or is checked at each use, and 1 for every other folder.
    /// Twice the number of the last change of the folder's names is added.
    ///
    /// The macOS NFS client keeps the names it read from a folder until the
    /// folder's modified time differs. A folder that desk stops watching
    /// shows another time than before, and shows another time again after its
    /// next use. A folder whose names change shows another time, also when
    /// desk reports the same modified time before and after the change.
    ///
    /// Example: desk creates `a` and `b`, and each watch record gives the time
    /// after both. The folder shows one time with `a` alone and another with
    /// `a` and `b`.
    pub(crate) fn mark_folder_time(
        &self,
        path: &[String],
        folder_attributes: &mut FileServiceAttributes,
    ) {
        let is_followed = self
            .listing(path)
            .is_some_and(|listing| listing.coverage != FolderCoverage::WatchLost);
        let names_change_number = self
            .listing(path)
            .map_or(0, |listing| listing.names_change_number);
        folder_attributes.modified_time_unix_ns &= !1;
        folder_attributes.modified_time_unix_ns = folder_attributes
            .modified_time_unix_ns
            .saturating_add_unsigned(2 * names_change_number);
        if !is_followed {
            folder_attributes.modified_time_unix_ns |= 1;
        }
    }

    fn listing(&self, path: &[String]) -> Option<&KeptListing> {
        Some(&self.unit_by_path.get(path)?.listing)
    }

    /// The small files after the file at `after_path_names`, up to
    /// `maximum_byte_count` bytes of the cache, inside `scope_folder`, which
    /// holds that file. The order is the files of a folder by name, then its
    /// subfolders by name, each with everything in it. A folder with no kept
    /// listing counts as empty. The search ends after
    /// [`MAX_SEARCHED_FOLDER_COUNT`] folders.
    pub(crate) fn list_small_files_after(
        &self,
        after_path_names: &[String],
        scope_folder: &[String],
        maximum_byte_count: u64,
    ) -> Vec<SmallFile> {
        let mut small_files = Vec::new();
        let Some((after_file_name, first_folder)) = after_path_names.split_last() else {
            return small_files;
        };
        let mut remaining_byte_count = maximum_byte_count;
        let mut folder_path_names = first_folder.to_vec();
        let mut first_name_bound = Bound::Excluded(after_file_name.as_str());
        for _ in 0..MAX_SEARCHED_FOLDER_COUNT {
            let is_folder_whole = self.append_small_files(
                &folder_path_names,
                (first_name_bound, Bound::Unbounded),
                &mut remaining_byte_count,
                &mut small_files,
            );
            if !is_folder_whole {
                break;
            }
            first_name_bound = Bound::Unbounded;
            let Some(next_folder) = self.find_next_folder(folder_path_names, scope_folder) else {
                break;
            };
            folder_path_names = next_folder;
        }
        small_files
    }

    /// Whether the file at `path_names` is the first small file after the one at
    /// `after_path_names`, in the order of [`Self::list_small_files_after`] and
    /// inside `scope_folder`.
    pub(crate) fn is_next_small_file(
        &self,
        after_path_names: &[String],
        path_names: &[String],
        scope_folder: &[String],
    ) -> bool {
        self.list_small_files_after(after_path_names, scope_folder, 1)
            .first()
            .is_some_and(|small_file| small_file.path_names == path_names)
    }

    /// The small files of the folder of the file at `path_names`, without that file
    /// and the one at `previous_path_names`, up to `maximum_byte_count` bytes of the
    /// cache: those after the file by name, then those before it. Also returns
    /// the last file by name up to which the first part goes.
    pub(crate) fn list_other_small_files(
        &self,
        path_names: &[String],
        previous_path_names: &[String],
        maximum_byte_count: u64,
    ) -> (Vec<SmallFile>, Vec<String>) {
        let mut small_files = Vec::new();
        let Some((file_name, folder_path_names)) = path_names.split_last() else {
            return (small_files, Vec::new());
        };
        let mut remaining_byte_count = maximum_byte_count;
        let is_folder_whole = self.append_small_files(
            folder_path_names,
            (Bound::Excluded(file_name.as_str()), Bound::Unbounded),
            &mut remaining_byte_count,
            &mut small_files,
        );
        let last_file_path_names = small_files
            .last()
            .map_or(path_names, |small_file| &small_file.path_names)
            .to_vec();
        if is_folder_whole {
            self.append_small_files(
                folder_path_names,
                (Bound::Unbounded, Bound::Excluded(file_name.as_str())),
                &mut remaining_byte_count,
                &mut small_files,
            );
        }
        small_files.retain(|small_file| small_file.path_names != previous_path_names);
        (small_files, last_file_path_names)
    }

    /// Append the small files of the folder at `folder_path_names` whose names are
    /// in `name_bounds`, by name, and take the cache bytes of each from
    /// `remaining_byte_count`. The first file is appended whatever is left.
    /// Returns `false` at the first file that does not fit.
    fn append_small_files(
        &self,
        folder_path_names: &[String],
        name_bounds: (Bound<&str>, Bound<&str>),
        remaining_byte_count: &mut u64,
        small_files: &mut Vec<SmallFile>,
    ) -> bool {
        let Some(listing) = self.listing(folder_path_names) else {
            return true;
        };
        for (entry_name, entry_state) in listing.entry_state_by_name.range::<str, _>(name_bounds) {
            let KeptEntryState::Present(attributes) = entry_state else {
                continue;
            };
            if attributes.entry_kind != FileEntryKind::RegularFile
                || !(1..=RANGE_CACHE_BLOCK_BYTE_COUNT).contains(&attributes.file_length_bytes)
            {
                continue;
            }
            let mut path_names = folder_path_names.to_vec();
            path_names.push(entry_name.clone());
            let small_file = SmallFile {
                path_names,
                file_version: attributes.file_version.clone(),
                byte_count: attributes.file_length_bytes,
            };
            let cache_byte_count = small_file.get_cache_byte_count();
            if cache_byte_count > *remaining_byte_count && !small_files.is_empty() {
                return false;
            }
            *remaining_byte_count = remaining_byte_count.saturating_sub(cache_byte_count);
            small_files.push(small_file);
        }
        true
    }

    /// The folder after `folder_path_names` in the order of
    /// [`Self::list_small_files_after`]: its first subfolder, or the next folder
    /// beside it or beside a folder above it, inside `scope_folder`.
    fn find_next_folder(
        &self,
        mut folder_path_names: Vec<String>,
        scope_folder: &[String],
    ) -> Option<Vec<String>> {
        let mut after_name = None;
        loop {
            if let Some(subfolder_name) =
                self.find_subfolder_after(&folder_path_names, after_name.as_deref())
            {
                folder_path_names.push(subfolder_name.clone());
                return Some(folder_path_names);
            }
            if folder_path_names.len() <= scope_folder.len() {
                return None;
            }
            after_name = folder_path_names.pop();
        }
    }

    /// The first subfolder of the folder at `folder_path_names` by name, after the
    /// name `after_name` when there is one.
    fn find_subfolder_after(
        &self,
        folder_path_names: &[String],
        after_name: Option<&str>,
    ) -> Option<&String> {
        let first_name_bound = after_name.map_or(Bound::Unbounded, Bound::Excluded);
        self.listing(folder_path_names)?
            .entry_state_by_name
            .range::<str, _>((first_name_bound, Bound::Unbounded))
            .find(|(_, entry_state)| {
                matches!(
                    entry_state,
                    KeptEntryState::Present(attributes)
                        if attributes.entry_kind == FileEntryKind::Directory
                )
            })
            .map(|(entry_name, _)| entry_name)
    }

    /// Whether a listing of the folder at `path` is kept that names every entry,
    /// or that desk refused to complete.
    pub(crate) fn is_folder_listed(&self, path: &[String]) -> bool {
        self.listing(path).is_some_and(|listing| {
            listing.coverage != FolderCoverage::WatchLost
                && (listing.is_complete || listing.is_listing_on_miss_refused)
        })
    }

    /// Plan one listing of the folder at `path`: a complete listing answers
    /// while a watch covers the folder, and while no connection stands.
    pub(crate) fn plan_list_folder(&mut self, path: &[String]) -> KeptListPlan {
        self.touch_path(path);
        let has_connection = self.has_connection();
        if !self.listing(path).is_some_and(|listing| {
            if has_connection {
                listing.is_complete && listing.is_watched()
            } else {
                listing.is_complete || listing.has_been_complete
            }
        }) {
            return KeptListPlan::AskDesk;
        }
        match self.build_known_listing(path) {
            Some(listing) => KeptListPlan::Answered(listing),
            None => KeptListPlan::AskDesk,
        }
    }

    /// Every entry that the listing of the folder at `path` holds, with its
    /// attributes. While no connection stands, an entry that desk must be asked
    /// about has the attributes that the listing held last. `None` when an entry
    /// has no such attributes.
    fn build_known_listing(&self, path: &[String]) -> Option<KnownFolderListing> {
        let listing = self.listing(path)?;
        let mut entries = Vec::with_capacity(listing.entry_state_by_name.len());
        for (name, entry_state) in &listing.entry_state_by_name {
            let attributes = match entry_state {
                KeptEntryState::Present(attributes) => attributes,
                KeptEntryState::Unread {
                    last_attributes: Some(attributes),
                }
                | KeptEntryState::CarriedOver {
                    last_attributes: Some(attributes),
                } if !self.has_connection() => attributes,
                KeptEntryState::Unread { .. } | KeptEntryState::CarriedOver { .. } => return None,
                KeptEntryState::Absent => continue,
            };
            entries.push(FileServiceEntry {
                entry_name: name.clone(),
                attributes: attributes.clone(),
            });
        }
        Some(KnownFolderListing {
            entries,
            unrepresentable_entry_names: listing.unrepresentable_entry_names.clone(),
        })
    }

    /// Whether the answer `folder` about the folder at `path`, from a call that
    /// started at `started`, still describes a folder that the kept entries can
    /// hold: the link stands, the same folder stands at `path`, and no newer
    /// watch than the one of `folder` covers it.
    fn can_keep_folder_answer(
        &self,
        path: &[String],
        folder: &FolderWatchState,
        generation: u64,
        started: u64,
    ) -> bool {
        let change_watch_number = folder.change_watch_number;
        if generation != self.current_connection_generation
            || !self.is_same_folder(path, &folder.folder_attributes, started)
        {
            return false;
        }
        match self.listing(path).map(|listing| listing.coverage) {
            Some(FolderCoverage::Watched {
                change_watch_number: kept_watch_number,
            }) => change_watch_number.is_some_and(|number| number >= kept_watch_number),
            _ => true,
        }
    }

    /// Note that an answer about the folder at `path` was used and not kept.
    /// A folder that no watch covers is then checked at each use.
    fn note_unkept_folder_answer(&mut self, path: &[String]) {
        if self.listing(path).is_some_and(KeptListing::is_watched) {
            return;
        }
        self.replace_listing(
            path,
            KeptListing::new_partial(FolderCoverage::CheckedAtUse, None),
        );
    }

    /// The coverage that the watch number of one answer gives.
    fn build_answer_coverage(&self, change_watch_number: Option<u64>) -> FolderCoverage {
        match change_watch_number {
            Some(change_watch_number) if self.has_watch_stream => FolderCoverage::Watched {
                change_watch_number,
            },
            _ => FolderCoverage::CheckedAtUse,
        }
    }

    /// The folder's own attributes after an answer with `folder` from a call
    /// that started at `started`. The attributes that the same watch kept
    /// stay. `None` when a change of the folder crossed the answer.
    fn settle_folder_attributes(
        &self,
        path: &[String],
        folder: &FolderWatchState,
        started: u64,
    ) -> Option<FileServiceAttributes> {
        let kept_listing = self.listing(path).filter(|listing| {
            listing.is_watched()
                && listing.coverage == self.build_answer_coverage(folder.change_watch_number)
        });
        if let Some(kept_attributes) =
            kept_listing.and_then(|listing| listing.folder_attributes.clone())
        {
            return Some(kept_attributes);
        }
        let has_crossed_change = self.find_change_since(path, started).is_some()
            || self
                .list_entry_changes_since(path, started)
                .next()
                .is_some();
        (!has_crossed_change).then(|| folder.folder_attributes.clone())
    }

    /// Keep each folder of one listing answer. The call started at
    /// `started`. A name whose change crossed the answer takes the state of
    /// its watch record.
    pub(crate) fn store_listing_answer(
        &mut self,
        folders: &[ListedFolder],
        generation: u64,
        started: u64,
    ) {
        let mut folders_by_depth: Vec<&ListedFolder> = folders.iter().collect();
        folders_by_depth.sort_by_key(|folder| folder.folder_path_names.len());
        for folder in folders_by_depth {
            self.store_listed_folder(folder, generation, started);
        }
    }

    fn store_listed_folder(&mut self, folder: &ListedFolder, generation: u64, started: u64) {
        let path = &folder.folder_path_names;
        let can_keep_answer =
            self.can_keep_folder_answer(path, &folder.folder, generation, started);
        if folder.entries.len() + folder.unrepresentable_entry_names.len() > MAX_KEPT_ENTRY_COUNT {
            if can_keep_answer {
                self.remove_subtree_units(path);
            }
            self.note_unkept_folder_answer(path);
            return;
        }
        let listing = self.build_answered_listing(folder, started);
        if !can_keep_answer {
            self.note_unkept_listing(folder, listing, generation, started);
            return;
        }
        self.remove_units_of_missing_folders(path, &listing);
        self.replace_listing(path, listing);
    }

    /// The listing that the answer `folder` of a call that started at `started`
    /// gives. A name whose change crossed the answer takes the state of its
    /// watch record.
    fn build_answered_listing(&self, folder: &ListedFolder, started: u64) -> KeptListing {
        let path = &folder.folder_path_names;
        let mut listing = KeptListing {
            entry_state_by_name: folder
                .entries
                .iter()
                .map(|folder_entry| {
                    (
                        folder_entry.entry_name.clone(),
                        KeptEntryState::Present(folder_entry.attributes.clone()),
                    )
                })
                .collect(),
            unrepresentable_entry_names: folder.unrepresentable_entry_names.clone(),
            folder_attributes: self.settle_folder_attributes(path, &folder.folder, started),
            last_folder_attributes: None,
            coverage: self.build_answer_coverage(folder.folder.change_watch_number),
            is_complete: true,
            has_been_complete: false,
            is_listing_on_miss_refused: false,
            names_change_number: 0,
        };
        for (name, path_change) in self.list_entry_changes_since(path, started) {
            match &path_change.reported_state {
                Some(reported_state) => listing.set_entry_state(name, reported_state.clone()),
                None if listing.entry_state_by_name.contains_key(name) => {
                    listing.mark_unread(name);
                }
                None => listing.is_complete = false,
            }
        }
        listing
    }

    /// Note that the listing answer `folder`, which gives `listing`, was used
    /// and not kept as current. It becomes the last known state of the folder,
    /// and the folder is checked at each use. A folder that a watch covers, a
    /// folder that is known to be gone, and an answer of an older connection
    /// than `generation` names keep what was known before.
    fn note_unkept_listing(
        &mut self,
        folder: &ListedFolder,
        mut listing: KeptListing,
        generation: u64,
        started: u64,
    ) {
        let path = &folder.folder_path_names;
        if self.current_connection_generation > generation
            || self.is_folder_watched(path)
            || self.is_known_to_be_gone(path)
        {
            self.note_unkept_folder_answer(path);
            return;
        }
        // The changes from before `discard_before` are not known by name.
        listing.is_complete &= started >= self.discard_before;
        let mut last_known_listing = KeptListing::new_partial(FolderCoverage::CheckedAtUse, None);
        last_known_listing.last_folder_attributes = Some(folder.folder.folder_attributes.clone());
        last_known_listing.take_last_known_state(&listing);
        self.replace_listing(path, last_known_listing);
    }

    /// Whether a kept listing says that no entry stands at `path` or at a
    /// folder above it.
    fn is_known_to_be_gone(&self, path: &[String]) -> bool {
        (0..path.len()).any(|parent_depth| {
            self.listing(&path[..parent_depth])
                .and_then(|listing| listing.find_last_known_entry_state(&path[parent_depth]))
                == Some(&KeptEntryState::Absent)
        })
    }

    /// Keep what desk answered about the folder at `path` in the answer of a
    /// call that started at `started`. The names that the same watch kept stay.
    /// Returns whether the kept entries hold the folder now.
    fn keep_answered_folder(
        &mut self,
        path: &[String],
        folder: &FolderWatchState,
        generation: u64,
        started: u64,
    ) -> bool {
        if !self.can_keep_folder_answer(path, folder, generation, started) {
            self.note_unkept_folder_answer(path);
            return false;
        }
        let coverage = self.build_answer_coverage(folder.change_watch_number);
        let folder_attributes = self.settle_folder_attributes(path, folder, started);
        match self.get_listing_mut(path) {
            Some(listing) if listing.is_watched() && listing.coverage == coverage => {
                listing.set_folder_attributes(folder_attributes);
            }
            kept_listing => {
                let is_listing_on_miss_refused =
                    kept_listing.is_some_and(|listing| listing.is_listing_on_miss_refused);
                let mut listing = KeptListing::new_partial(coverage, folder_attributes);
                listing.is_listing_on_miss_refused = is_listing_on_miss_refused;
                self.replace_listing(path, listing);
            }
        }
        true
    }

    /// Keep what desk answered about the root at `path`, and answer the root's
    /// attributes now. The call started at `started`.
    pub(crate) fn settle_root_answer(
        &mut self,
        path: &[String],
        root_folder: &FolderWatchState,
        generation: u64,
        started: u64,
    ) -> FileServiceAttributes {
        self.keep_answered_folder(path, root_folder, generation, started);
        self.listing(path)
            .and_then(|listing| listing.folder_attributes.clone())
            .unwrap_or_else(|| root_folder.folder_attributes.clone())
    }

    /// Keep what desk answered about the one entry at `path` and about the
    /// folder that holds it, and answer what the entry is now. `path` names no
    /// root. `answer` is `None` when no entry stands at the path. The call
    /// started at `started`. An entry whose change crossed the answer takes
    /// the state of its watch record.
    pub(crate) fn settle_entry_answer(
        &mut self,
        path: &[String],
        answer: Option<FileServiceAttributes>,
        parent_folder: &FolderWatchState,
        generation: u64,
        started: u64,
    ) -> Option<FileServiceAttributes> {
        let Some((name, parent)) = path.split_last() else {
            return answer;
        };
        if !self.keep_answered_folder(parent, parent_folder, generation, started) {
            return answer;
        }
        let crossed_change = self.find_change_since(path, started).cloned();
        match crossed_change {
            None => {
                self.store_entry_answer(path, answer.as_ref(), started);
                answer
            }
            Some(PathChange {
                reported_state: Some(reported_state),
                ..
            }) => {
                self.set_listing_entry(parent, name, reported_state.clone());
                match reported_state {
                    KeptEntryState::Present(attributes) => Some(attributes),
                    KeptEntryState::Unread { .. } | KeptEntryState::CarriedOver { .. } => answer,
                    KeptEntryState::Absent => None,
                }
            }
            Some(PathChange {
                reported_state: None,
                ..
            }) => answer,
        }
    }

    /// Keep one answer about the entry at `path` that no change crossed.
    fn store_entry_answer(
        &mut self,
        path: &[String],
        answer: Option<&FileServiceAttributes>,
        started: u64,
    ) {
        let Some(attributes) = answer else {
            if let Some((name, parent)) = path.split_last() {
                self.set_listing_entry(parent, name, KeptEntryState::Absent);
            }
            self.remove_subtree_units(path);
            return;
        };
        if let Some((name, parent)) = path.split_last() {
            self.set_listing_entry(parent, name, KeptEntryState::Present(attributes.clone()));
        }
        let has_crossed_change = self
            .list_entry_changes_since(path, started)
            .next()
            .is_some();
        if let Some(listing) = self.get_listing_mut(path) {
            if listing.folder_attributes.is_none() && !has_crossed_change {
                listing.set_folder_attributes(Some(attributes.clone()));
            }
        }
    }

    /// Note that desk refuses to list the folder at `path` for one missing
    /// name.
    pub(crate) fn note_listing_on_miss_refused(&mut self, path: &[String]) {
        if let Some(listing) = self.get_listing_mut(path) {
            listing.is_listing_on_miss_refused = true;
        }
    }

    fn get_listing_mut(&mut self, path: &[String]) -> Option<&mut KeptListing> {
        Some(&mut self.unit_by_path.get_mut(path)?.listing)
    }

    /// Keep `listing` as the listing of the folder at `path`. What a partial one
    /// does not hold, and the folder's own attributes that it does not hold, stay
    /// as the last known state. A partial one that names every last known entry
    /// takes no entry of the listing before it.
    fn replace_listing(&mut self, path: &[String], mut listing: KeptListing) {
        if let Some(previous_listing) = self.listing(path) {
            if listing.folder_attributes.is_none() && listing.last_folder_attributes.is_none() {
                listing.last_folder_attributes =
                    previous_listing.get_last_known_folder_attributes().cloned();
            }
            if !listing.is_complete && !listing.has_been_complete {
                listing.take_last_known_state(previous_listing);
            }
            listing.names_change_number = previous_listing.names_change_number;
            if !listing.list_names().eq(previous_listing.list_names()) {
                self.name_change_count += 1;
                listing.names_change_number = self.name_change_count;
            }
        }
        self.remove_unit(path);
        self.kept_entry_count += listing.entry_count();
        self.next_stamp += 1;
        self.path_by_stamp.insert(self.next_stamp, path.to_vec());
        self.unit_by_path.insert(
            path.to_vec(),
            KeptUnit {
                listing,
                last_read_stamp: self.next_stamp,
            },
        );
        self.evict_excess_entries();
    }

    /// Remove the units under `path` that stand below a name which
    /// `listing` does not hold as a folder.
    fn remove_units_of_missing_folders(&mut self, path: &[String], listing: &KeptListing) {
        let missing_paths: Vec<_> = self
            .unit_by_path
            .range(path.to_vec()..)
            .take_while(|(candidate, _)| candidate.starts_with(path))
            .filter(|(candidate, _)| candidate.len() > path.len())
            .filter(|(candidate, _)| {
                match listing.entry_state_by_name.get(&candidate[path.len()]) {
                    Some(KeptEntryState::Present(attributes)) => {
                        attributes.entry_kind != FileEntryKind::Directory
                    }
                    Some(KeptEntryState::Unread { .. } | KeptEntryState::CarriedOver { .. }) => {
                        false
                    }
                    Some(KeptEntryState::Absent) | None => true,
                }
            })
            .map(|(candidate, _)| candidate.clone())
            .collect();
        for missing_path in missing_paths {
            self.remove_unit(&missing_path);
        }
    }

    pub(crate) fn remove_subtree_units(&mut self, path: &[String]) {
        let subtree: Vec<_> = self
            .unit_by_path
            .range(path.to_vec()..)
            .take_while(|(candidate, _)| candidate.starts_with(path))
            .map(|(candidate, _)| candidate.clone())
            .collect();
        for descendant in subtree {
            self.remove_unit(&descendant);
        }
    }

    /// Keep what the viewer's own change of the entry at `path` ended in:
    /// `attributes`, or `None` for an entry that no longer stands, as
    /// [`apply_own_change_to_listings`](Self::apply_own_change_to_listings)
    /// states. The served version of `path` becomes `attributes`
    /// ([`record_served_file`](Self::record_served_file)).
    pub(crate) fn settle_own_change(
        &mut self,
        path: &[String],
        attributes: Option<&FileServiceAttributes>,
        generation: u64,
        started: u64,
    ) {
        match attributes {
            Some(attributes) => self.record_served_file(path, attributes),
            None => self.forget_served_file(path),
        }
        self.apply_own_change_to_listings(path, attributes, generation, started);
    }

    /// Keep what the viewer's own change of the mode or the times of the entry
    /// at `path` ended in: `attributes`, as
    /// [`apply_own_change_to_listings`](Self::apply_own_change_to_listings)
    /// states. `replaced_version` is the version whose bytes the change kept,
    /// or `None` when desk names none. The served version of `path` becomes
    /// `attributes` only when it is `replaced_version`. Every other served
    /// version stays, and a path with no served version keeps none.
    ///
    /// Example: an app read `version-1`, desk then holds `version-2`, and a
    /// mode change answers `replaced_version` `version-2`: the served version
    /// stays `version-1`, so the app's next save finds the file changed on desk.
    pub(crate) fn settle_own_attributes_change(
        &mut self,
        path: &[String],
        attributes: &FileServiceAttributes,
        replaced_version: Option<&str>,
        generation: u64,
        started: u64,
    ) {
        let is_served_version_replaced = match (self.find_served_file(path), replaced_version) {
            (Some(served_file), Some(replaced_version)) => {
                served_file.file_version == replaced_version
            }
            _ => false,
        };
        if is_served_version_replaced {
            self.record_served_file(path, attributes);
        }
        self.apply_own_change_to_listings(path, Some(attributes), generation, started);
    }

    /// Keep in the listings what the viewer's own change of the entry at
    /// `path` ended in: `attributes`, or `None` for an entry that no longer
    /// stands. The call that made the change started at `started` on the
    /// connection `generation`. When another change crossed the call and says
    /// something else, desk is asked at the next use of the entry, and
    /// `attributes` are its last known state.
    fn apply_own_change_to_listings(
        &mut self,
        path: &[String],
        attributes: Option<&FileServiceAttributes>,
        generation: u64,
        started: u64,
    ) {
        let changed_state = match attributes {
            Some(attributes) => KeptEntryState::Present(attributes.clone()),
            None => KeptEntryState::Absent,
        };
        let is_crossed = !self.can_apply(path, generation, started)
            && path.split_last().is_none_or(|(name, parent)| {
                self.listing(parent)
                    .and_then(|listing| listing.find_entry_state(name))
                    != Some(&changed_state)
            });
        if is_crossed {
            self.mark_attributes_unknown(path);
            if let Some(attributes) = attributes {
                self.set_last_known_attributes(path, attributes);
            }
            return;
        }
        match attributes {
            Some(attributes) => {
                let is_entry_kept = self.is_last_known_entry(path, attributes);
                self.record_path_change(path, None, is_entry_kept);
                self.store_changed_attributes(path, attributes.clone());
            }
            None => self.remove_entry(path),
        }
    }

    /// Keep `attributes` as the served version of the regular file at `path`:
    /// the version whose bytes the last read on this machine gave, or that the
    /// viewer's own last change left. Attributes of another entry kind forget
    /// the served version of `path`. At [`MAX_SERVED_FILE_COUNT`] files, the
    /// file kept longest goes.
    pub(crate) fn record_served_file(
        &mut self,
        path: &[String],
        attributes: &FileServiceAttributes,
    ) {
        self.forget_served_file(path);
        if attributes.entry_kind != FileEntryKind::RegularFile {
            return;
        }
        let served_stamp = self.next_served_stamp;
        self.next_served_stamp += 1;
        self.served_file_by_path.insert(
            path.to_vec(),
            (
                served_stamp,
                ServedFile {
                    file_version: attributes.file_version.clone(),
                    file_length_bytes: attributes.file_length_bytes,
                    unix_mode: attributes.unix_mode,
                },
            ),
        );
        self.served_path_by_stamp
            .insert(served_stamp, path.to_vec());
        while self.served_file_by_path.len() > MAX_SERVED_FILE_COUNT {
            let Some((_, oldest_path)) = self.served_path_by_stamp.pop_first() else {
                break;
            };
            self.served_file_by_path.remove(&oldest_path);
        }
    }

    /// Forget the served version of the file at `path`.
    pub(crate) fn forget_served_file(&mut self, path: &[String]) {
        if let Some((served_stamp, _)) = self.served_file_by_path.remove(path) {
            self.served_path_by_stamp.remove(&served_stamp);
        }
    }

    /// The served version of the file at `path`, or `None` when none is kept.
    pub(crate) fn find_served_file(&self, path: &[String]) -> Option<&ServedFile> {
        self.served_file_by_path
            .get(path)
            .map(|(_, served_file)| served_file)
    }

    /// Keep `attributes` as the last known state of the entry at `path`, which
    /// its folder's listing holds as unread.
    fn set_last_known_attributes(&mut self, path: &[String], attributes: &FileServiceAttributes) {
        let Some((name, parent)) = path.split_last() else {
            return;
        };
        let entry_state = self
            .get_listing_mut(parent)
            .and_then(|listing| listing.entry_state_by_name.get_mut(name));
        if let Some(KeptEntryState::Unread { last_attributes }) = entry_state {
            *last_attributes = Some(attributes.clone());
        }
    }

    /// Keep the attributes that desk answered about the entry at `path`: in the
    /// listing of its folder, and in the entry's own listing when it is a
    /// watched folder. A folder with no kept listing keeps nothing.
    pub(crate) fn store_changed_attributes(
        &mut self,
        path: &[String],
        attributes: FileServiceAttributes,
    ) {
        if let Some(listing) = self.get_listing_mut(path) {
            if listing.is_watched() {
                listing.set_folder_attributes(Some(attributes.clone()));
            }
        }
        self.set_changed_entry(path, KeptEntryState::Present(attributes));
    }

    /// Set what the listing of its folder holds about the entry at `path` after
    /// the viewer's own change.
    fn set_changed_entry(&mut self, path: &[String], entry_state: KeptEntryState) {
        self.note_own_change(path);
        if let Some((name, parent)) = path.split_last() {
            self.set_listing_entry(parent, name, entry_state);
        }
    }

    fn set_listing_entry(&mut self, parent: &[String], name: &str, entry_state: KeptEntryState) {
        let Some(unit) = self.unit_by_path.get_mut(parent) else {
            return;
        };
        let listing = &mut unit.listing;
        self.kept_entry_count -= listing.entry_count();
        let had_name = listing.has_name(name);
        listing.set_entry_state(name, entry_state);
        if listing.has_name(name) != had_name {
            self.name_change_count += 1;
            listing.names_change_number = self.name_change_count;
        }
        self.kept_entry_count += listing.entry_count();
        self.touch_path(parent);
        self.evict_excess_entries();
    }

    pub(crate) fn mark_attributes_unknown(&mut self, path: &[String]) {
        self.record_change(path);
        if let Some(listing) = self.get_listing_mut(path) {
            listing.set_folder_attributes(None);
        }
        self.set_changed_entry(
            path,
            KeptEntryState::Unread {
                last_attributes: None,
            },
        );
    }

    /// Keep `target_names`, which desk answered about the link at `path`, as the
    /// target of the link's last known version. The call started at `started` on
    /// the connection `generation`. An answer that a change of the link crossed,
    /// and one about a link with no known version, is not kept.
    pub(crate) fn store_link_target(
        &mut self,
        path: &[String],
        target_names: Vec<String>,
        generation: u64,
        started: u64,
    ) {
        if !self.can_apply(path, generation, started) {
            return;
        }
        let KeptEntryPlan::Answered(link_attributes) = self.plan_last_known_attributes(path) else {
            return;
        };
        if self.link_target_by_path.len() >= MAX_KEPT_LINK_TARGET_COUNT {
            self.link_target_by_path.clear();
        }
        self.link_target_by_path.insert(
            path.to_vec(),
            KeptLinkTarget {
                file_version: link_attributes.file_version,
                target_names,
            },
        );
    }

    /// The target of the last known version of the link at `path`, while no
    /// connection stands. `None` when desk answered no target of that version.
    pub(crate) fn find_last_known_link_target(&self, path: &[String]) -> Option<Vec<String>> {
        if self.has_connection() {
            return None;
        }
        let KeptEntryPlan::Answered(link_attributes) = self.plan_last_known_attributes(path) else {
            return None;
        };
        self.link_target_by_path
            .get(path)
            .filter(|link_target| link_target.file_version == link_attributes.file_version)
            .map(|link_target| link_target.target_names.clone())
    }

    /// The last attributes that desk gave of the entry at `path`, which names
    /// no root.
    pub(crate) fn find_attributes(&self, path: &[String]) -> Option<FileServiceAttributes> {
        match self.plan_last_known_attributes(path) {
            KeptEntryPlan::Answered(attributes) => Some(attributes),
            _ => None,
        }
    }

    pub(crate) fn remove_entry(&mut self, path: &[String]) {
        self.record_change(path);
        self.set_changed_entry(path, KeptEntryState::Absent);
        self.remove_subtree_units(path);
    }

    /// The change that `record` makes to what the folder shows, with the
    /// entry's version after it. Call this before
    /// [`apply_watch_record`](Self::apply_watch_record) of the same record.
    ///
    /// `None` for a record of a watch that ended, of a name that the viewer's
    /// own system uses, of attributes that the folder showed last, and of the
    /// end of a name that it did not show. `None` too for a record that desk can
    /// have made before the viewer's own last change of the entry ended: that
    /// change gives a record of its own.
    pub(crate) fn describe_change(
        &self,
        record: &FileServiceWatchRecord,
    ) -> Option<(SessionMachineChange, Option<String>)> {
        let FileServiceWatchRecord::EntryChanged {
            watch_number,
            folder_path_names,
            entry_name,
            change_kind,
            attributes,
            folder_attributes: _,
            last_answer_number,
        } = record
        else {
            return None;
        };
        if self.is_watch_replaced(folder_path_names, *watch_number) {
            return None;
        }
        let mut path_names = folder_path_names.clone();
        path_names.push(entry_name.clone());
        if self.is_record_before_own_change(&path_names, *last_answer_number) {
            return None;
        }
        // What the folder showed last.
        let last_attributes = match self
            .listing(folder_path_names)
            .and_then(|listing| listing.entry_state_by_name.get(entry_name))
        {
            Some(KeptEntryState::Present(attributes)) => Some(attributes),
            Some(
                KeptEntryState::Unread { last_attributes }
                | KeptEntryState::CarriedOver { last_attributes },
            ) => last_attributes.as_ref(),
            Some(KeptEntryState::Absent) | None => None,
        };
        let described_kind = match attributes {
            None => match change_kind {
                EntryChangeKind::ContentChanged | EntryChangeKind::AttributesChanged => {
                    return None
                }
                EntryChangeKind::Removed | EntryChangeKind::Created | EntryChangeKind::Renamed => {
                    SessionMachineChangeKind::Removed {
                        last_attributes: last_attributes?.clone(),
                    }
                }
            },
            Some(new_attributes) if last_attributes == Some(new_attributes) => return None,
            Some(new_attributes) => {
                let is_new_name = is_name_change(*change_kind) && last_attributes.is_none();
                if is_new_name {
                    SessionMachineChangeKind::Created {
                        entry_kind: new_attributes.entry_kind,
                    }
                } else if new_attributes.entry_kind == FileEntryKind::RegularFile
                    && *change_kind != EntryChangeKind::AttributesChanged
                {
                    SessionMachineChangeKind::ContentChanged
                } else {
                    SessionMachineChangeKind::AttributesChanged
                }
            }
        };
        Some((
            SessionMachineChange {
                path_names,
                change_kind: described_kind,
            },
            attributes
                .as_ref()
                .map(|new_attributes| new_attributes.file_version.clone()),
        ))
    }

    /// Whether a listing of the folder is kept.
    pub(crate) fn is_folder_kept(&self, folder_path_names: &[String]) -> bool {
        self.listing(folder_path_names).is_some()
    }

    /// Whether a watch covers the folder now.
    pub(crate) fn is_folder_watched(&self, folder_path_names: &[String]) -> bool {
        self.listing(folder_path_names)
            .is_some_and(KeptListing::is_watched)
    }

    /// Whether another watch than `watch_number` covers the folder now.
    fn is_watch_replaced(&self, folder_path_names: &[String], watch_number: u64) -> bool {
        self.listing(folder_path_names).is_some_and(|listing| {
            matches!(
                listing.coverage,
                FolderCoverage::Watched {
                    change_watch_number
                } if change_watch_number != watch_number
            )
        })
    }

    pub(crate) fn apply_watch_record(&mut self, record: &FileServiceWatchRecord) {
        match record {
            FileServiceWatchRecord::WatchesLost => self.invalidate_all_folders(),
            FileServiceWatchRecord::WatchEnded {
                watch_number,
                folder_path_names,
            } => {
                self.record_change(folder_path_names);
                if let Some(listing) = self.get_listing_mut(folder_path_names) {
                    if listing.coverage
                        == (FolderCoverage::Watched {
                            change_watch_number: *watch_number,
                        })
                    {
                        listing.coverage = FolderCoverage::WatchLost;
                    }
                }
            }
            FileServiceWatchRecord::FolderChanged {
                watch_number,
                folder_path_names,
                folder_attributes,
                last_answer_number,
            } => {
                if self.is_watch_replaced(folder_path_names, *watch_number) {
                    return;
                }
                if !self
                    .listing(folder_path_names)
                    .is_some_and(KeptListing::is_watched)
                {
                    self.record_path_change(
                        folder_path_names,
                        folder_attributes.clone().map(KeptEntryState::Present),
                        folder_attributes.is_some(),
                    );
                }
                self.store_folder_attributes(
                    folder_path_names,
                    folder_attributes.as_ref(),
                    *last_answer_number,
                );
            }
            FileServiceWatchRecord::EntryChanged {
                watch_number,
                folder_path_names,
                entry_name,
                change_kind,
                attributes,
                folder_attributes,
                last_answer_number,
            } => {
                if self.is_watch_replaced(folder_path_names, *watch_number) {
                    return;
                }
                self.store_folder_attributes(
                    folder_path_names,
                    folder_attributes.as_ref(),
                    *last_answer_number,
                );
                let mut path = folder_path_names.clone();
                path.push(entry_name.clone());
                let entry_state = match attributes {
                    Some(attributes) => KeptEntryState::Present(attributes.clone()),
                    None if is_name_change(*change_kind) => KeptEntryState::Absent,
                    None => KeptEntryState::Unread {
                        last_attributes: None,
                    },
                };
                let is_same_state = self
                    .listing(folder_path_names)
                    .and_then(|listing| listing.find_entry_state(entry_name))
                    == Some(&entry_state);
                if is_same_state && self.is_last_change_own(&path) {
                    return;
                }
                let is_entry_kept = attributes.as_ref().is_some_and(|attributes| {
                    !is_name_change(*change_kind) || self.is_last_known_entry(&path, attributes)
                });
                if self.is_record_before_own_change(&path, *last_answer_number) {
                    if !is_same_state {
                        self.record_path_change(&path, None, is_entry_kept);
                        self.set_listing_entry(
                            folder_path_names,
                            entry_name,
                            KeptEntryState::Unread {
                                last_attributes: None,
                            },
                        );
                    }
                    return;
                }
                self.record_path_change(&path, Some(entry_state.clone()), is_entry_kept);
                if is_name_change(*change_kind) && !is_entry_kept {
                    self.remove_subtree_units(&path);
                }
                self.set_listing_entry(folder_path_names, entry_name, entry_state);
                if let (Some(listing), Some(attributes)) = (self.get_listing_mut(&path), attributes)
                {
                    if listing.is_watched() {
                        listing.set_folder_attributes(Some(attributes.clone()));
                    }
                }
            }
        }
    }

    /// Keep the attributes that a watch record carries of the watched folder
    /// itself: in its own listing, and in the listing of the folder above it.
    /// Attributes that desk can have read before the viewer's own last change of
    /// the folder ended are not kept: when they differ, desk is asked at the
    /// next use of the folder. While such a change runs, the attributes count as a
    /// change that crosses its answer.
    fn store_folder_attributes(
        &mut self,
        path: &[String],
        folder_attributes: Option<&FileServiceAttributes>,
        last_answer_number: u64,
    ) {
        if self
            .own_changing_paths
            .iter()
            .any(|own_changing_path| own_changing_path == path)
        {
            self.record_path_change(
                path,
                folder_attributes.cloned().map(KeptEntryState::Present),
                folder_attributes.is_some(),
            );
        }
        let is_before_own_change = self.is_record_before_own_change(path, last_answer_number);
        if is_before_own_change {
            if let Some(listing) = self.get_listing_mut(path) {
                if listing.folder_attributes.as_ref() != folder_attributes {
                    listing.set_folder_attributes(None);
                }
            }
            return;
        }
        if let Some(listing) = self.get_listing_mut(path) {
            listing.set_folder_attributes(folder_attributes.cloned());
        }
        let (Some((name, parent)), Some(folder_attributes)) =
            (path.split_last(), folder_attributes)
        else {
            return;
        };
        let has_listed_folder = self.listing(parent).is_some_and(|listing| {
            matches!(
                listing.entry_state_by_name.get(name),
                Some(KeptEntryState::Present(_))
            )
        });
        if has_listed_folder {
            self.set_listing_entry(
                parent,
                name,
                KeptEntryState::Present(folder_attributes.clone()),
            );
        }
    }
}
