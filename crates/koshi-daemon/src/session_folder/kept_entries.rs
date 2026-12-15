//! The kept listings and attributes of one session folder, in
//! memory: what the viewer holds, which folders a watch covers,
//! and whether an answer can come from what is held or desk must
//! be asked.
//!
//! The module is pure: no I/O, no locks, no clock. One stamp
//! counter stands in for read recency. Plans return owned values,
//! and the executor makes a call to desk only on `AskDesk`.

use std::collections::{BTreeMap, HashMap};

use koshi_ipc::file_service::{
    EntryChangeKind, FileServiceAttributes, FileServiceEntry, FileServiceWatchRecord,
};

use koshi_link::file_service_client::ListedFolder;

#[cfg(test)]
mod tests;

/// The most entries kept across all listings and standalone records.
pub(crate) const MAX_KEPT_ENTRY_COUNT: usize = 200_000;

/// The maximum paths that track changes during calls.
const MAX_CHANGED_PATH_COUNT: usize = 4096;

/// How one kept folder's freshness is established.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FolderCoverage {
    /// A live watch on this connection covers the folder. The
    /// number is the watch's number on this connection generation.
    Watched { change_watch_number: u64 },
    /// No watch covers the folder. Each use asks desk once.
    CheckedAtUse,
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
    /// A complete watched listing holds no such name.
    NotFound,
    /// Desk must be asked.
    AskDesk,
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
    /// Entries by stored name. `None` means desk must be asked
    /// before the entry is used.
    entries_by_name: BTreeMap<String, Option<FileServiceAttributes>>,
    /// Names the wire cannot carry, in the order desk sent them.
    unrepresentable_entry_names: Vec<String>,
    /// How the folder's freshness is established.
    coverage: FolderCoverage,
}

impl KeptListing {
    /// An empty folder occupies one place.
    fn entry_count(&self) -> usize {
        (self.entries_by_name.len() + self.unrepresentable_entry_names.len()).max(1)
    }
}

/// The kept state at one path: a folder's listing of its children,
/// and one entry's own standalone attributes. The two name
/// different subjects and stand independently.
#[derive(Debug, Clone, Default)]
struct KeptUnit {
    /// The listing of the folder at this path, when one stands.
    listing: Option<KeptListing>,
    standalone_attributes: Option<FileServiceAttributes>,
    /// The stamp of the last read of this unit.
    last_read_stamp: u64,
}

impl KeptUnit {
    /// Entries this unit counts toward the kept-entry limit.
    fn entry_count(&self) -> usize {
        let listing_count = self.listing.as_ref().map_or(0, KeptListing::entry_count);
        listing_count + usize::from(self.standalone_attributes.is_some())
    }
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
    last_change_by_path: HashMap<Vec<String>, u64>,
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
            if let Some(listing) = &mut unit.listing {
                listing.coverage = FolderCoverage::CheckedAtUse;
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
                .is_none_or(|stamp| *stamp <= started)
        })
    }

    fn record_change(&mut self, path: &[String]) {
        self.change_stamp += 1;
        if self.last_change_by_path.len() >= MAX_CHANGED_PATH_COUNT {
            self.discard_before = self.change_stamp;
            self.last_change_by_path.clear();
        }
        self.last_change_by_path
            .insert(path.to_vec(), self.change_stamp);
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
            self.kept_entry_count -= unit.entry_count();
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

    pub(crate) fn plan_lookup_entry(&mut self, parent: &[String], name: &str) -> KeptEntryPlan {
        self.touch_path(parent);
        let Some(listing) = self.listing(parent) else {
            return KeptEntryPlan::AskDesk;
        };
        if listing.coverage == FolderCoverage::CheckedAtUse {
            return KeptEntryPlan::AskDesk;
        }
        match listing.entries_by_name.get(name) {
            Some(Some(attributes)) => KeptEntryPlan::Answered(attributes.clone()),
            Some(None) => KeptEntryPlan::AskDesk,
            None => KeptEntryPlan::NotFound,
        }
    }

    pub(crate) fn plan_read_entry_attributes(&mut self, path: &[String]) -> KeptEntryPlan {
        match path.split_last() {
            Some((name, parent)) => self.plan_lookup_entry(parent, name),
            None => KeptEntryPlan::AskDesk,
        }
    }

    fn listing(&self, path: &[String]) -> Option<&KeptListing> {
        self.unit_by_path.get(path)?.listing.as_ref()
    }

    pub(crate) fn plan_list_folder(&mut self, path: &[String]) -> KeptListPlan {
        self.touch_path(path);
        if self
            .listing(path)
            .is_none_or(|listing| listing.coverage == FolderCoverage::CheckedAtUse)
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
        let mut entries = Vec::with_capacity(listing.entries_by_name.len());
        for (name, attributes) in &listing.entries_by_name {
            entries.push(FileServiceEntry {
                entry_name: name.clone(),
                attributes: attributes.clone()?,
            });
        }
        Some(KnownFolderListing {
            entries,
            unrepresentable_entry_names: listing.unrepresentable_entry_names.clone(),
        })
    }

    pub(crate) fn get_kept_attributes(&self, path: &[String]) -> Option<FileServiceAttributes> {
        if let Some((name, parent)) = path.split_last() {
            if let Some(listing) = self.listing(parent) {
                return listing.entries_by_name.get(name)?.clone();
            }
        }
        self.unit_by_path.get(path)?.standalone_attributes.clone()
    }

    pub(crate) fn store_listing_answer(
        &mut self,
        folders: &[ListedFolder],
        generation: u64,
        started: u64,
    ) {
        let Some(requested) = folders.first() else {
            return;
        };
        if !self.can_apply(&requested.folder_path_names, generation, started) {
            return;
        }
        let mut applicable_folders: Vec<&ListedFolder> = folders
            .iter()
            .filter(|folder| self.can_apply(&folder.folder_path_names, generation, started))
            .collect();
        applicable_folders.sort_by_key(|folder| folder.folder_path_names.len());
        let mut recorded_paths: Vec<Vec<String>> = Vec::new();
        for folder in applicable_folders {
            let path = &folder.folder_path_names;
            let count = folder.entries.len() + folder.unrepresentable_entry_names.len();
            if count > MAX_KEPT_ENTRY_COUNT {
                self.remove_subtree_units(path);
                if !recorded_paths
                    .iter()
                    .any(|recorded| path.starts_with(recorded))
                {
                    self.record_change(path);
                    recorded_paths.push(path.clone());
                }
                continue;
            }
            self.remove_descendant_units(path);
            let coverage = match folder.change_watch_number {
                Some(change_watch_number) if self.has_watch_stream => FolderCoverage::Watched {
                    change_watch_number,
                },
                _ => FolderCoverage::CheckedAtUse,
            };
            let mut entries_by_name = BTreeMap::new();
            let mut child_path = path.clone();
            for child in &folder.entries {
                child_path.push(child.entry_name.clone());
                self.clear_standalone(&child_path);
                child_path.pop();
                entries_by_name.insert(child.entry_name.clone(), Some(child.attributes.clone()));
            }
            let listing = KeptListing {
                entries_by_name,
                coverage,
                unrepresentable_entry_names: folder.unrepresentable_entry_names.clone(),
            };
            let unit = self.unit_by_path.entry(path.clone()).or_default();
            self.kept_entry_count -= unit.entry_count();
            unit.listing = Some(listing);
            self.kept_entry_count += unit.entry_count();
            self.touch_path(path);
            self.evict_excess_entries();
            if !recorded_paths
                .iter()
                .any(|recorded| path.starts_with(recorded))
            {
                self.record_change(path);
                recorded_paths.push(path.clone());
            }
        }
    }

    fn remove_descendant_units(&mut self, path: &[String]) {
        let descendants: Vec<_> = self
            .unit_by_path
            .range(path.to_vec()..)
            .take_while(|(candidate, _)| candidate.starts_with(path))
            .filter(|(candidate, _)| candidate.as_slice() != path)
            .map(|(candidate, _)| candidate.clone())
            .collect();
        for descendant in descendants {
            self.remove_unit(&descendant);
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

    fn clear_standalone(&mut self, path: &[String]) {
        let Some(unit) = self.unit_by_path.get_mut(path) else {
            return;
        };
        if unit.standalone_attributes.take().is_some() {
            self.kept_entry_count -= 1;
        }
        if unit.listing.is_none() {
            self.remove_unit(path);
        }
    }

    pub(crate) fn store_entry_attributes(
        &mut self,
        path: &[String],
        attributes: FileServiceAttributes,
    ) {
        if let Some((name, parent)) = path.split_last() {
            if self.listing(parent).is_some() {
                self.clear_standalone(path);
                self.set_listing_entry(parent, name, Some(attributes));
                return;
            }
        }
        let unit = self.unit_by_path.entry(path.to_vec()).or_default();
        if unit.standalone_attributes.replace(attributes).is_none() {
            self.kept_entry_count += 1;
        }
        self.touch_path(path);
        self.evict_excess_entries();
    }

    fn set_listing_entry(
        &mut self,
        parent: &[String],
        name: &str,
        attributes: Option<FileServiceAttributes>,
    ) {
        let Some(listing) = self
            .unit_by_path
            .get_mut(parent)
            .and_then(|unit| unit.listing.as_mut())
        else {
            return;
        };
        self.kept_entry_count -= listing.entry_count();
        listing.entries_by_name.insert(name.to_owned(), attributes);
        self.kept_entry_count += listing.entry_count();
        self.touch_path(parent);
        self.evict_excess_entries();
    }

    pub(crate) fn mark_attributes_unknown(&mut self, path: &[String]) {
        self.record_change(path);
        self.clear_standalone(path);
        if let Some((name, parent)) = path.split_last() {
            self.set_listing_entry(parent, name, None);
        }
    }

    pub(crate) fn remove_entry(&mut self, path: &[String]) {
        self.record_change(path);
        if let Some((name, parent)) = path.split_last() {
            if let Some(listing) = self
                .unit_by_path
                .get_mut(parent)
                .and_then(|unit| unit.listing.as_mut())
            {
                self.kept_entry_count -= listing.entry_count();
                listing.entries_by_name.remove(name);
                self.kept_entry_count += listing.entry_count();
            }
        }
        let descendants: Vec<_> = self
            .unit_by_path
            .range(path.to_vec()..)
            .take_while(|(candidate, _)| candidate.starts_with(path))
            .map(|(candidate, _)| candidate.clone())
            .collect();
        for descendant in descendants {
            self.remove_unit(&descendant);
        }
    }

    pub(crate) fn apply_watch_record(
        &mut self,
        record: &FileServiceWatchRecord,
    ) -> Vec<Vec<String>> {
        match record {
            FileServiceWatchRecord::WatchesLost => self.invalidate_all_folders(),
            FileServiceWatchRecord::WatchEnded {
                watch_number,
                folder_path_names,
            } => {
                self.record_change(folder_path_names);
                if let Some(listing) = self
                    .unit_by_path
                    .get_mut(folder_path_names)
                    .and_then(|unit| unit.listing.as_mut())
                {
                    if listing.coverage
                        == (FolderCoverage::Watched {
                            change_watch_number: *watch_number,
                        })
                    {
                        listing.coverage = FolderCoverage::CheckedAtUse;
                    }
                }
            }
            FileServiceWatchRecord::EntryChanged {
                watch_number,
                folder_path_names,
                entry_name,
                change_kind,
                attributes,
            } => {
                if let Some(listing) = self.listing(folder_path_names) {
                    if matches!(
                        listing.coverage,
                        FolderCoverage::Watched {
                            change_watch_number
                        } if change_watch_number != *watch_number
                    ) {
                        return Vec::new();
                    }
                }
                self.record_change(folder_path_names);
                let mut path = folder_path_names.clone();
                path.push(entry_name.clone());
                let previous = self.get_kept_attributes(&path);
                if *change_kind == EntryChangeKind::Removed
                    || (matches!(
                        change_kind,
                        EntryChangeKind::Created | EntryChangeKind::Renamed
                    ) && attributes.is_none())
                {
                    self.remove_entry(&path);
                    return vec![path];
                }
                if matches!(
                    change_kind,
                    EntryChangeKind::Created | EntryChangeKind::Renamed
                ) {
                    self.remove_entry(&path);
                }
                let should_drop_blocks = matches!(
                    change_kind,
                    EntryChangeKind::ContentChanged
                        | EntryChangeKind::Created
                        | EntryChangeKind::Renamed
                ) || previous.as_ref().map(|old| &old.file_version)
                    != attributes.as_ref().map(|new| &new.file_version);
                self.set_listing_entry(folder_path_names, entry_name, attributes.clone());
                if should_drop_blocks {
                    return vec![path];
                }
            }
        }
        Vec::new()
    }
}
