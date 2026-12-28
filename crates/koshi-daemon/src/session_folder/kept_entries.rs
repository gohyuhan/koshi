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
//!
//! The module is pure: no I/O, no locks, no clock. One stamp
//! counter stands in for read recency. Plans return owned values,
//! and the executor makes a call to desk only on `AskDesk`.

use std::collections::BTreeMap;
use std::ops::Bound;

use koshi_ipc::file_service::{
    validate_path_names, EntryChangeKind, FileEntryKind, FileServiceAttributes, FileServiceEntry,
    FileServiceWatchRecord, FolderWatchState,
};

use koshi_link::file_service_client::ListedFolder;

use super::change_events::{SessionMachineChange, SessionMachineChangeKind};
use super::local_store::is_viewer_own_name;

#[cfg(test)]
mod tests;

/// The most entries kept across all listings.
pub(crate) const MAX_KEPT_ENTRY_COUNT: usize = 200_000;

/// The maximum paths that track changes during calls.
const MAX_CHANGED_PATH_COUNT: usize = 4096;

/// The most entries of a folder that desk lists for one missing name.
pub(crate) const MAX_LISTED_ENTRY_COUNT_ON_MISS: u64 = 2048;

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

/// A kept folder, or one entry in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeptPosition {
    /// The kept folder: names from a root.
    pub folder_path_names: Vec<String>,
    /// The entry in the folder. `None` names the folder itself.
    pub entry_name: Option<String>,
}

impl KeptPosition {
    /// The path of the folder or the entry: names from a root.
    pub(crate) fn build_path_names(&self) -> Vec<String> {
        let mut path_names = self.folder_path_names.clone();
        path_names.extend(self.entry_name.clone());
        path_names
    }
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
    /// How the folder's freshness is established.
    coverage: FolderCoverage,
    /// Whether a name that the listing does not hold stands for no entry.
    is_complete: bool,
    /// Whether desk refused to list the folder for one missing name: it holds
    /// more than [`MAX_LISTED_ENTRY_COUNT_ON_MISS`] entries, or it cannot be
    /// listed.
    is_listing_on_miss_refused: bool,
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
            coverage,
            is_complete: false,
            is_listing_on_miss_refused: false,
        }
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
            Some(KeptEntryState::Unread { last_attributes }) => last_attributes,
            Some(KeptEntryState::Absent) | None => None,
        };
        self.entry_state_by_name
            .insert(name.to_owned(), KeptEntryState::Unread { last_attributes });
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
    /// The state that a watch record reported. `None` for a change that no
    /// watch record reported.
    reported_state: Option<KeptEntryState>,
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
}

impl KeptEntries {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_current_connection_generation(&mut self, generation: u64) {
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

    /// A reply cannot replace a change to its path or to an ancestor.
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
        (0..=path.len()).all(|depth| {
            self.last_change_by_path
                .get(&path[..depth])
                .is_none_or(|path_change| path_change.change_stamp <= started)
        })
    }

    fn record_change(&mut self, path: &[String]) {
        self.record_path_change(path, None);
    }

    fn record_path_change(&mut self, path: &[String], reported_state: Option<KeptEntryState>) {
        self.change_stamp += 1;
        if self.last_change_by_path.len() >= MAX_CHANGED_PATH_COUNT {
            self.discard_before = self.change_stamp;
            self.last_change_by_path.clear();
        }
        self.last_change_by_path.insert(
            path.to_vec(),
            PathChange {
                change_stamp: self.change_stamp,
                reported_state,
            },
        );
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
            Some(KeptEntryState::Unread { .. }) => KeptEntryPlan::AskDesk,
            Some(KeptEntryState::Absent) => KeptEntryPlan::NotFound,
            None if listing.is_complete => KeptEntryPlan::NotFound,
            None => missing_name_plan,
        }
    }

    /// Plan the attributes of the folder at `path`. `listed_attributes` is
    /// what the watched folder that holds it says about it. The folder's own
    /// watch, when one stands, answers instead.
    fn plan_folder_attributes(
        &self,
        path: &[String],
        listed_attributes: Option<&FileServiceAttributes>,
    ) -> KeptEntryPlan {
        let folder_attributes = match self.listing(path) {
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

    /// Set the lowest bit of the modified time of the folder at `path`: 0
    /// while the folder's own listing stands with a watch or is checked at
    /// each use, and 1 for every other folder.
    ///
    /// The macOS NFS client keeps the names it read from a folder until the
    /// folder's modified time differs. A folder that desk stops watching
    /// shows another time than before, and shows another time again after its
    /// next use.
    pub(crate) fn mark_folder_time(
        &self,
        path: &[String],
        folder_attributes: &mut FileServiceAttributes,
    ) {
        let is_followed = self
            .listing(path)
            .is_some_and(|listing| listing.coverage != FolderCoverage::WatchLost);
        folder_attributes.modified_time_unix_ns &= !1;
        if !is_followed {
            folder_attributes.modified_time_unix_ns |= 1;
        }
    }

    fn listing(&self, path: &[String]) -> Option<&KeptListing> {
        Some(&self.unit_by_path.get(path)?.listing)
    }

    pub(crate) fn plan_list_folder(&mut self, path: &[String]) -> KeptListPlan {
        self.touch_path(path);
        if !self
            .listing(path)
            .is_some_and(|listing| listing.is_watched() && listing.is_complete)
        {
            return KeptListPlan::AskDesk;
        }
        match self.get_listing_all_attributes_present(path) {
            Some(listing) => KeptListPlan::Answered(listing),
            None => KeptListPlan::AskDesk,
        }
    }

    pub(crate) fn get_listing_all_attributes_present(
        &self,
        path: &[String],
    ) -> Option<KnownFolderListing> {
        let listing = self.listing(path)?;
        let mut entries = Vec::with_capacity(listing.entry_state_by_name.len());
        for (name, entry_state) in &listing.entry_state_by_name {
            let KeptEntryState::Present(attributes) = entry_state else {
                return None;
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

    /// Whether an answer about the folder at `path`, from a call that started
    /// at `started`, still describes a folder that the kept entries can hold:
    /// the link stands, neither the folder nor one above it changed, and no
    /// newer watch than `change_watch_number` covers the folder.
    fn can_keep_folder_answer(
        &self,
        path: &[String],
        change_watch_number: Option<u64>,
        generation: u64,
        started: u64,
    ) -> bool {
        if !self.can_apply(path, generation, started) {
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
        let has_crossed_change = self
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
        let change_watch_number = folder.folder.change_watch_number;
        if !self.can_keep_folder_answer(path, change_watch_number, generation, started) {
            self.note_unkept_folder_answer(path);
            return;
        }
        if folder.entries.len() + folder.unrepresentable_entry_names.len() > MAX_KEPT_ENTRY_COUNT {
            self.remove_subtree_units(path);
            self.note_unkept_folder_answer(path);
            return;
        }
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
            coverage: self.build_answer_coverage(change_watch_number),
            is_complete: true,
            is_listing_on_miss_refused: false,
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
        self.remove_units_of_missing_folders(path, &listing);
        self.replace_listing(path, listing);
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
        let change_watch_number = folder.change_watch_number;
        if !self.can_keep_folder_answer(path, change_watch_number, generation, started) {
            self.note_unkept_folder_answer(path);
            return false;
        }
        let coverage = self.build_answer_coverage(change_watch_number);
        let folder_attributes = self.settle_folder_attributes(path, folder, started);
        match self.get_listing_mut(path) {
            Some(listing) if listing.is_watched() && listing.coverage == coverage => {
                listing.folder_attributes = folder_attributes;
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
        let crossed_change = self
            .last_change_by_path
            .get(path)
            .filter(|path_change| path_change.change_stamp > started)
            .cloned();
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
                    KeptEntryState::Unread { .. } => answer,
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
            self.forget_entry(path);
            return;
        };
        self.store_entry_attributes(path, attributes.clone());
        let has_crossed_change = self
            .list_entry_changes_since(path, started)
            .next()
            .is_some();
        if let Some(listing) = self.get_listing_mut(path) {
            if listing.folder_attributes.is_none() && !has_crossed_change {
                listing.folder_attributes = Some(attributes.clone());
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

    fn replace_listing(&mut self, path: &[String], listing: KeptListing) {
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
                    Some(KeptEntryState::Unread { .. }) => false,
                    Some(KeptEntryState::Absent) | None => true,
                }
            })
            .map(|(candidate, _)| candidate.clone())
            .collect();
        for missing_path in missing_paths {
            self.remove_unit(&missing_path);
        }
    }

    fn remove_subtree_units(&mut self, path: &[String]) {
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

    /// Keep the attributes of the entry at `path` in the listing of its
    /// folder. A folder with no kept listing keeps nothing.
    pub(crate) fn store_entry_attributes(
        &mut self,
        path: &[String],
        attributes: FileServiceAttributes,
    ) {
        if let Some((name, parent)) = path.split_last() {
            self.set_listing_entry(parent, name, KeptEntryState::Present(attributes));
        }
    }

    fn set_listing_entry(&mut self, parent: &[String], name: &str, entry_state: KeptEntryState) {
        let Some(unit) = self.unit_by_path.get_mut(parent) else {
            return;
        };
        let listing = &mut unit.listing;
        self.kept_entry_count -= listing.entry_count();
        listing.set_entry_state(name, entry_state);
        self.kept_entry_count += listing.entry_count();
        self.touch_path(parent);
        self.evict_excess_entries();
    }

    pub(crate) fn mark_attributes_unknown(&mut self, path: &[String]) {
        self.record_change(path);
        if let Some((name, parent)) = path.split_last() {
            self.set_listing_entry(
                parent,
                name,
                KeptEntryState::Unread {
                    last_attributes: None,
                },
            );
        }
    }

    pub(crate) fn remove_entry(&mut self, path: &[String]) {
        self.record_change(path);
        self.forget_entry(path);
    }

    /// Keep that no entry stands at `path`, and drop everything kept under it.
    fn forget_entry(&mut self, path: &[String]) {
        if let Some((name, parent)) = path.split_last() {
            self.set_listing_entry(parent, name, KeptEntryState::Absent);
        }
        self.remove_subtree_units(path);
    }

    /// The change that `record` makes to what the folder shows, with the
    /// entry's version after it. Call this before
    /// [`apply_watch_record`](Self::apply_watch_record) of the same record.
    ///
    /// `None` for a record of a watch that ended, of a name that is no valid
    /// entry name or that the viewer's own system uses, of attributes that the
    /// folder shows already, and of the end of a name that it did not show.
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
        } = record
        else {
            return None;
        };
        let mut path_names = folder_path_names.clone();
        path_names.push(entry_name.clone());
        if validate_path_names(&path_names, false).is_err() || is_viewer_own_name(entry_name) {
            return None;
        }
        if self.is_watch_replaced(folder_path_names, *watch_number) {
            return None;
        }
        // `last_attributes` is what the folder showed last, and
        // `shown_attributes` what it shows without a question to desk.
        let (shown_attributes, last_attributes) = match self
            .listing(folder_path_names)
            .and_then(|listing| listing.entry_state_by_name.get(entry_name))
        {
            Some(KeptEntryState::Present(attributes)) => (Some(attributes), Some(attributes)),
            Some(KeptEntryState::Unread { last_attributes }) => (None, last_attributes.as_ref()),
            Some(KeptEntryState::Absent) | None => (None, None),
        };
        let is_gone = *change_kind == EntryChangeKind::Removed;
        let described_kind = match attributes.as_ref().filter(|_| !is_gone) {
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
            Some(new_attributes) if shown_attributes == Some(new_attributes) => return None,
            Some(new_attributes) => {
                let is_new_name = matches!(
                    change_kind,
                    EntryChangeKind::Created | EntryChangeKind::Renamed
                ) && last_attributes.is_none();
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
                folder_path_names: folder_path_names.clone(),
                entry_name: entry_name.clone(),
                change_kind: described_kind,
            },
            attributes
                .as_ref()
                .map(|new_attributes| new_attributes.file_version.clone()),
        ))
    }

    /// The kept folder or entry after `last_position` among the kept folders at
    /// or under `path`, with its kind. Each folder comes before its entries, and
    /// an entry comes only while its attributes are kept. `None` for
    /// `last_position` starts at the first folder. The read moves no folder in
    /// the read order.
    pub(crate) fn find_next_present_position(
        &self,
        path: &[String],
        last_position: Option<&KeptPosition>,
    ) -> Option<(KeptPosition, FileEntryKind)> {
        let first_bound = match last_position {
            None => Bound::Included(path.to_vec()),
            Some(last_position) => {
                let next_entry = self.find_next_present_entry(last_position);
                if next_entry.is_some() {
                    return next_entry;
                }
                Bound::Excluded(last_position.folder_path_names.clone())
            }
        };
        let (folder_path_names, _) = self
            .unit_by_path
            .range((first_bound, Bound::Unbounded))
            .next()
            .filter(|(folder_path_names, _)| folder_path_names.starts_with(path))?;
        Some((
            KeptPosition {
                folder_path_names: folder_path_names.clone(),
                entry_name: None,
            },
            FileEntryKind::Directory,
        ))
    }

    /// The present entry after `last_position` in the same folder.
    fn find_next_present_entry(
        &self,
        last_position: &KeptPosition,
    ) -> Option<(KeptPosition, FileEntryKind)> {
        let first_bound = match &last_position.entry_name {
            None => Bound::Unbounded,
            Some(entry_name) => Bound::Excluded(entry_name.as_str()),
        };
        self.listing(&last_position.folder_path_names)?
            .entry_state_by_name
            .range::<str, _>((first_bound, Bound::Unbounded))
            .find_map(|(entry_name, entry_state)| match entry_state {
                KeptEntryState::Present(attributes) => Some((
                    KeptPosition {
                        folder_path_names: last_position.folder_path_names.clone(),
                        entry_name: Some(entry_name.clone()),
                    },
                    attributes.entry_kind,
                )),
                KeptEntryState::Unread { .. } | KeptEntryState::Absent => None,
            })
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
            } => {
                if self.is_watch_replaced(folder_path_names, *watch_number) {
                    return;
                }
                if !self
                    .listing(folder_path_names)
                    .is_some_and(KeptListing::is_watched)
                {
                    self.record_change(folder_path_names);
                }
                self.store_folder_attributes(folder_path_names, folder_attributes.as_ref());
            }
            FileServiceWatchRecord::EntryChanged {
                watch_number,
                folder_path_names,
                entry_name,
                change_kind,
                attributes,
                folder_attributes,
            } => {
                if self.is_watch_replaced(folder_path_names, *watch_number) {
                    return;
                }
                self.store_folder_attributes(folder_path_names, folder_attributes.as_ref());
                let mut path = folder_path_names.clone();
                path.push(entry_name.clone());
                let is_name_change = matches!(
                    change_kind,
                    EntryChangeKind::Created | EntryChangeKind::Renamed
                );
                let is_removed = *change_kind == EntryChangeKind::Removed
                    || (is_name_change && attributes.is_none());
                let entry_state = match attributes {
                    _ if is_removed => KeptEntryState::Absent,
                    Some(attributes) => KeptEntryState::Present(attributes.clone()),
                    None => KeptEntryState::Unread {
                        last_attributes: None,
                    },
                };
                self.record_path_change(&path, Some(entry_state.clone()));
                if is_removed || is_name_change {
                    self.remove_subtree_units(&path);
                }
                self.set_listing_entry(folder_path_names, entry_name, entry_state);
                if let (Some(listing), Some(attributes)) = (self.get_listing_mut(&path), attributes)
                {
                    if listing.is_watched() {
                        listing.folder_attributes = Some(attributes.clone());
                    }
                }
            }
        }
    }

    /// Keep the attributes that a watch record carries of the watched folder
    /// itself: in its own listing, and in the listing of the folder above it.
    fn store_folder_attributes(
        &mut self,
        path: &[String],
        folder_attributes: Option<&FileServiceAttributes>,
    ) {
        if let Some(listing) = self.get_listing_mut(path) {
            listing.folder_attributes = folder_attributes.cloned();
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
