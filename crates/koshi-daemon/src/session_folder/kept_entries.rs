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

/// The most pending watch changes held for watch numbers no stored
/// listing names yet.
pub(crate) const MAX_PENDING_CHANGE_COUNT: usize = 4096;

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
    /// Entries this listing counts toward the kept-entry limit:
    /// named entries plus unrepresentable names.
    fn entry_count(&self) -> usize {
        self.entries_by_name.len() + self.unrepresentable_entry_names.len()
    }
}

/// The kept state at one path: a folder's listing of its children,
/// and one entry's own standalone attributes. The two name
/// different subjects and stand independently.
#[derive(Debug, Clone)]
struct KeptUnit {
    /// The listing of the folder at this path, when one stands.
    listing: Option<KeptListing>,
    /// The entry at this path's own attributes when held outside a
    /// parent listing. Outer `None`: no standalone record stands.
    /// Inner `None`: desk must be asked before use.
    standalone_attributes: Option<Option<FileServiceAttributes>>,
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

/// One watch change held for a watch number no stored listing
/// names yet.
#[derive(Debug, Clone)]
struct PendingEntryChange {
    folder_path_names: Vec<String>,
    entry_name: String,
}

/// The kept listings, attributes and watch accounting of one
/// session folder.
pub(crate) struct KeptEntries {
    /// Kept units by path names.
    unit_by_path: HashMap<Vec<String>, KeptUnit>,
    /// Unit paths by last-read stamp, smallest stamp first. Every
    /// touch, insert and removal keeps this index in step with
    /// `KeptUnit::last_read_stamp`.
    unit_paths_by_stamp: BTreeMap<u64, Vec<Vec<String>>>,
    /// Pending changes by watch number.
    pending_changes_by_watch_number: HashMap<u64, Vec<PendingEntryChange>>,
    /// The total pending change count across all numbers.
    pending_change_count: usize,
    /// Entries counted across all units.
    kept_entry_count: usize,
    /// The next read stamp to hand out.
    next_stamp: u64,
    /// The connection generation listings are stored against.
    current_connection_generation: u64,
}

impl KeptEntries {
    /// An empty kept store on connection generation 0.
    pub(crate) fn new() -> KeptEntries {
        KeptEntries {
            unit_by_path: HashMap::new(),
            unit_paths_by_stamp: BTreeMap::new(),
            pending_changes_by_watch_number: HashMap::new(),
            pending_change_count: 0,
            kept_entry_count: 0,
            next_stamp: 0,
            current_connection_generation: 0,
        }
    }

    /// Start a new connection generation: every folder goes
    /// `CheckedAtUse`, and every watch number and pending change
    /// clears.
    pub(crate) fn set_current_connection_generation(&mut self, connection_generation: u64) {
        self.current_connection_generation = connection_generation;
        self.invalidate_all_folders();
    }

    /// Every folder goes `CheckedAtUse`; watch numbers and pending
    /// changes clear. Kept listings and attributes stay.
    pub(crate) fn invalidate_all_folders(&mut self) {
        for kept_unit in self.unit_by_path.values_mut() {
            if let Some(listing) = &mut kept_unit.listing {
                listing.coverage = FolderCoverage::CheckedAtUse;
            }
        }
        self.pending_changes_by_watch_number.clear();
        self.pending_change_count = 0;
    }

    /// Stamp one unit as the most recently read, moving its path
    /// in the stamp index.
    fn touch_unit_indexed(
        next_stamp: &mut u64,
        unit_paths_by_stamp: &mut BTreeMap<u64, Vec<Vec<String>>>,
        kept_unit: &mut KeptUnit,
        unit_path: &[String],
    ) {
        Self::index_remove_stamp(unit_paths_by_stamp, kept_unit.last_read_stamp, unit_path);
        kept_unit.last_read_stamp = *next_stamp;
        *next_stamp += 1;
        Self::index_insert_stamp(unit_paths_by_stamp, kept_unit.last_read_stamp, unit_path);
    }

    /// Insert one path at one stamp in the stamp index.
    fn index_insert_stamp(
        unit_paths_by_stamp: &mut BTreeMap<u64, Vec<Vec<String>>>,
        stamp: u64,
        unit_path: &[String],
    ) {
        unit_paths_by_stamp
            .entry(stamp)
            .or_default()
            .push(unit_path.to_vec());
    }

    /// Remove one path at one stamp from the stamp index.
    fn index_remove_stamp(
        unit_paths_by_stamp: &mut BTreeMap<u64, Vec<Vec<String>>>,
        stamp: u64,
        unit_path: &[String],
    ) {
        if let Some(paths_at_stamp) = unit_paths_by_stamp.get_mut(&stamp) {
            if let Some(path_position) = paths_at_stamp
                .iter()
                .position(|standing_path| standing_path == unit_path)
            {
                paths_at_stamp.swap_remove(path_position);
            }
            if paths_at_stamp.is_empty() {
                unit_paths_by_stamp.remove(&stamp);
            }
        }
    }

    /// Stamp the unit at `unit_path` as the most recently read.
    fn touch_path(&mut self, unit_path: &[String]) {
        let Some(kept_unit) = self.unit_by_path.get_mut(unit_path) else {
            return;
        };
        Self::touch_unit_indexed(
            &mut self.next_stamp,
            &mut self.unit_paths_by_stamp,
            kept_unit,
            unit_path,
        );
    }

    /// Plan a lookup of `entry_name` in the folder at
    /// `folder_path_names`.
    pub(crate) fn plan_lookup_entry(
        &mut self,
        folder_path_names: &[String],
        entry_name: &str,
    ) -> KeptEntryPlan {
        let Some(kept_unit) = self.unit_by_path.get_mut(folder_path_names) else {
            return KeptEntryPlan::AskDesk;
        };
        Self::touch_unit_indexed(
            &mut self.next_stamp,
            &mut self.unit_paths_by_stamp,
            kept_unit,
            folder_path_names,
        );
        let Some(listing) = &kept_unit.listing else {
            return KeptEntryPlan::AskDesk;
        };
        if listing.coverage == FolderCoverage::CheckedAtUse {
            return KeptEntryPlan::AskDesk;
        }
        match listing.entries_by_name.get(entry_name) {
            Some(Some(attributes)) => KeptEntryPlan::Answered(attributes.clone()),
            Some(None) => KeptEntryPlan::AskDesk,
            None => KeptEntryPlan::NotFound,
        }
    }

    /// Plan an attribute read of the entry at `entry_path_names`.
    /// Only a watched parent listing answers with no call.
    pub(crate) fn plan_read_entry_attributes(
        &mut self,
        entry_path_names: &[String],
    ) -> KeptEntryPlan {
        if entry_path_names.is_empty() {
            // The root's own attributes ride on the standalone
            // record; with no parent listing they never answer.
            return KeptEntryPlan::AskDesk;
        }
        let entry_name = entry_path_names.last().expect("the path is not empty");
        let parent_path_names = &entry_path_names[..entry_path_names.len() - 1];
        let Some(kept_unit) = self.unit_by_path.get_mut(parent_path_names) else {
            return KeptEntryPlan::AskDesk;
        };
        Self::touch_unit_indexed(
            &mut self.next_stamp,
            &mut self.unit_paths_by_stamp,
            kept_unit,
            parent_path_names,
        );
        let Some(listing) = &kept_unit.listing else {
            return KeptEntryPlan::AskDesk;
        };
        if listing.coverage == FolderCoverage::CheckedAtUse {
            return KeptEntryPlan::AskDesk;
        }
        match listing.entries_by_name.get(entry_name) {
            Some(Some(attributes)) => KeptEntryPlan::Answered(attributes.clone()),
            Some(None) => KeptEntryPlan::AskDesk,
            None => KeptEntryPlan::NotFound,
        }
    }

    /// Plan the attributes a file range read of the entry at
    /// `entry_path_names` uses. Kept attributes answer under any
    /// coverage; the latest open or answer set them. A watched
    /// parent listing that lacks the name answers `NotFound`.
    /// Anything else asks desk.
    pub(crate) fn plan_read_file_attributes(
        &mut self,
        entry_path_names: &[String],
    ) -> KeptEntryPlan {
        if entry_path_names.is_empty() {
            if let Some(kept_unit) = self.unit_by_path.get_mut(entry_path_names) {
                Self::touch_unit_indexed(
                    &mut self.next_stamp,
                    &mut self.unit_paths_by_stamp,
                    kept_unit,
                    entry_path_names,
                );
                if let Some(Some(attributes)) = &kept_unit.standalone_attributes {
                    return KeptEntryPlan::Answered(attributes.clone());
                }
            }
            return KeptEntryPlan::AskDesk;
        }
        let entry_name = entry_path_names.last().expect("the path is not empty");
        let parent_path_names = &entry_path_names[..entry_path_names.len() - 1];
        let parent_listing = self
            .unit_by_path
            .get(parent_path_names)
            .and_then(|parent_unit| parent_unit.listing.as_ref());
        if let Some(listing) = parent_listing {
            let listing_plan = match listing.entries_by_name.get(entry_name) {
                Some(Some(attributes)) => KeptEntryPlan::Answered(attributes.clone()),
                Some(None) => KeptEntryPlan::AskDesk,
                None => {
                    if listing.coverage == FolderCoverage::CheckedAtUse {
                        KeptEntryPlan::AskDesk
                    } else {
                        KeptEntryPlan::NotFound
                    }
                }
            };
            self.touch_path(parent_path_names);
            return listing_plan;
        }
        if let Some(kept_unit) = self.unit_by_path.get_mut(entry_path_names) {
            Self::touch_unit_indexed(
                &mut self.next_stamp,
                &mut self.unit_paths_by_stamp,
                kept_unit,
                entry_path_names,
            );
            if let Some(Some(attributes)) = &kept_unit.standalone_attributes {
                return KeptEntryPlan::Answered(attributes.clone());
            }
        }
        KeptEntryPlan::AskDesk
    }

    /// Plan a listing of the folder at `folder_path_names`. A
    /// watched listing answers only when every entry holds its
    /// attributes.
    pub(crate) fn plan_list_folder(&mut self, folder_path_names: &[String]) -> KeptListPlan {
        let Some(kept_unit) = self.unit_by_path.get_mut(folder_path_names) else {
            return KeptListPlan::AskDesk;
        };
        Self::touch_unit_indexed(
            &mut self.next_stamp,
            &mut self.unit_paths_by_stamp,
            kept_unit,
            folder_path_names,
        );
        let Some(listing) = &kept_unit.listing else {
            return KeptListPlan::AskDesk;
        };
        if listing.coverage == FolderCoverage::CheckedAtUse {
            return KeptListPlan::AskDesk;
        }
        let mut entries: Vec<FileServiceEntry> = Vec::with_capacity(listing.entries_by_name.len());
        for (entry_name, entry_attributes) in &listing.entries_by_name {
            let Some(entry_attributes) = entry_attributes else {
                return KeptListPlan::AskDesk;
            };
            entries.push(FileServiceEntry {
                entry_name: entry_name.clone(),
                attributes: entry_attributes.clone(),
            });
        }
        KeptListPlan::Answered(KnownFolderListing {
            entries,
            unrepresentable_entry_names: listing.unrepresentable_entry_names.clone(),
        })
    }

    /// Whether a listing stands at `folder_path_names`, under
    /// any coverage.
    pub(crate) fn has_listing(&self, folder_path_names: &[String]) -> bool {
        self.unit_by_path
            .get(folder_path_names)
            .and_then(|kept_unit| kept_unit.listing.as_ref())
            .is_some()
    }

    /// The listing at `folder_path_names` when every entry holds
    /// its attributes, under any coverage. `None` when no listing
    /// stands or an entry's attributes are unknown.
    pub(crate) fn get_listing_all_attributes_present(
        &self,
        folder_path_names: &[String],
    ) -> Option<KnownFolderListing> {
        let listing = self
            .unit_by_path
            .get(folder_path_names)
            .and_then(|kept_unit| kept_unit.listing.as_ref())?;
        let mut entries: Vec<FileServiceEntry> = Vec::with_capacity(listing.entries_by_name.len());
        for (entry_name, entry_attributes) in &listing.entries_by_name {
            entries.push(FileServiceEntry {
                entry_name: entry_name.clone(),
                attributes: entry_attributes.as_ref()?.clone(),
            });
        }
        Some(KnownFolderListing {
            entries,
            unrepresentable_entry_names: listing.unrepresentable_entry_names.clone(),
        })
    }

    /// The held attributes of the entry at `entry_path_names`
    /// under any coverage: the parent listing entry when a parent
    /// listing stands, else the standalone record. `None` when no
    /// usable attributes stand kept.
    pub(crate) fn get_kept_attributes(
        &self,
        entry_path_names: &[String],
    ) -> Option<FileServiceAttributes> {
        if entry_path_names.is_empty() {
            return self
                .unit_by_path
                .get(entry_path_names)
                .and_then(|kept_unit| kept_unit.standalone_attributes.as_ref())
                .cloned()
                .flatten();
        }
        let entry_name = entry_path_names.last().expect("the path is not empty");
        let parent_path_names = &entry_path_names[..entry_path_names.len() - 1];
        if let Some(parent_unit) = self.unit_by_path.get(parent_path_names) {
            if let Some(listing) = &parent_unit.listing {
                return listing.entries_by_name.get(entry_name).cloned().flatten();
            }
        }
        self.unit_by_path
            .get(entry_path_names)
            .and_then(|kept_unit| kept_unit.standalone_attributes.as_ref())
            .cloned()
            .flatten()
    }

    /// Whether usable attributes for the entry at
    /// `entry_path_names` stand kept, under the parent listing when
    /// one stands and the standalone record otherwise. Changes no
    /// stamp.
    pub(crate) fn has_kept_attributes(&self, entry_path_names: &[String]) -> bool {
        if entry_path_names.is_empty() {
            return self
                .unit_by_path
                .get(entry_path_names)
                .and_then(|kept_unit| kept_unit.standalone_attributes.as_ref())
                .is_some_and(|standalone| standalone.is_some());
        }
        let entry_name = entry_path_names.last().expect("the path is not empty");
        let parent_path_names = &entry_path_names[..entry_path_names.len() - 1];
        if let Some(parent_unit) = self.unit_by_path.get(parent_path_names) {
            if let Some(listing) = &parent_unit.listing {
                return listing
                    .entries_by_name
                    .get(entry_name)
                    .is_some_and(|entry_attributes| entry_attributes.is_some());
            }
        }
        self.unit_by_path
            .get(entry_path_names)
            .and_then(|kept_unit| kept_unit.standalone_attributes.as_ref())
            .is_some_and(|standalone| standalone.is_some())
    }

    /// Store every folder of one listing answer. A folder carries
    /// `Watched` coverage only when its listing carries a number
    /// and the answer came on the current connection generation;
    /// pending changes for a named number then set their entries'
    /// attributes to `None` and drop.
    pub(crate) fn store_listing_answer(
        &mut self,
        listed_folders: &[ListedFolder],
        answer_connection_generation: u64,
    ) {
        for listed_folder in listed_folders {
            let entry_count =
                listed_folder.entries.len() + listed_folder.unrepresentable_entry_names.len();
            let is_over_limit = entry_count > MAX_KEPT_ENTRY_COUNT;
            let pending_changes = match listed_folder.change_watch_number {
                Some(change_watch_number) => {
                    let taken_changes = self
                        .pending_changes_by_watch_number
                        .remove(&change_watch_number)
                        .unwrap_or_default();
                    self.pending_change_count = self
                        .pending_change_count
                        .saturating_sub(taken_changes.len());
                    taken_changes
                }
                None => Vec::new(),
            };
            if is_over_limit {
                // An over-limit listing replaces the kept listing
                // of the same folder with nothing.
                if let Some(kept_unit) = self.unit_by_path.get_mut(&listed_folder.folder_path_names)
                {
                    if let Some(previous_listing) = kept_unit.listing.take() {
                        self.kept_entry_count -= previous_listing.entry_count();
                    }
                }
                continue;
            }
            let coverage = match (
                listed_folder.change_watch_number,
                answer_connection_generation,
            ) {
                (Some(change_watch_number), answer_generation)
                    if answer_generation == self.current_connection_generation =>
                {
                    FolderCoverage::Watched {
                        change_watch_number,
                    }
                }
                _ => FolderCoverage::CheckedAtUse,
            };
            let mut entries_by_name: BTreeMap<String, Option<FileServiceAttributes>> =
                BTreeMap::new();
            for folder_entry in &listed_folder.entries {
                entries_by_name.insert(
                    folder_entry.entry_name.clone(),
                    Some(folder_entry.attributes.clone()),
                );
            }
            let new_listing = KeptListing {
                entries_by_name,
                unrepresentable_entry_names: listed_folder.unrepresentable_entry_names.clone(),
                coverage,
            };
            {
                let kept_unit = self
                    .unit_by_path
                    .entry(listed_folder.folder_path_names.clone())
                    .or_insert_with(|| KeptUnit {
                        listing: None,
                        standalone_attributes: None,
                        last_read_stamp: 0,
                    });
                let previous_listing_count = kept_unit
                    .listing
                    .as_ref()
                    .map_or(0, KeptListing::entry_count);
                self.kept_entry_count =
                    self.kept_entry_count - previous_listing_count + new_listing.entry_count();
                kept_unit.listing = Some(new_listing);
            }
            self.touch_path(&listed_folder.folder_path_names);
            // The stored listing is the one home of its entries:
            // standalone records of those entries leave.
            for folder_entry in &listed_folder.entries {
                let mut entry_path_names = listed_folder.folder_path_names.clone();
                entry_path_names.push(folder_entry.entry_name.clone());
                self.remove_standalone_record(&entry_path_names);
            }
            // Pending changes apply to the listing just stored (D5.4):
            // the listing alone cannot prove those entries current.
            self.apply_pending_changes(&listed_folder.folder_path_names, &pending_changes);
        }
        self.evict_excess_entries();
    }

    /// Set pending attributes to `None` on the entries they name in
    /// the listing stored at `folder_path_names`.
    fn apply_pending_changes(
        &mut self,
        folder_path_names: &[String],
        pending_changes: &[PendingEntryChange],
    ) {
        let Some(kept_unit) = self.unit_by_path.get_mut(folder_path_names) else {
            return;
        };
        let Some(listing) = &mut kept_unit.listing else {
            return;
        };
        for pending_change in pending_changes {
            if pending_change.folder_path_names == folder_path_names {
                if let Some(entry_attributes) =
                    listing.entries_by_name.get_mut(&pending_change.entry_name)
                {
                    *entry_attributes = None;
                }
            }
        }
    }

    /// Remove the standalone record at `entry_path_names` when one
    /// stands, and the unit itself when nothing else stands there.
    fn remove_standalone_record(&mut self, entry_path_names: &[String]) {
        let mut remove_unit = false;
        if let Some(kept_unit) = self.unit_by_path.get_mut(entry_path_names) {
            if kept_unit.standalone_attributes.is_some() {
                self.kept_entry_count -= 1;
                kept_unit.standalone_attributes = None;
            }
            remove_unit = kept_unit.listing.is_none() && kept_unit.standalone_attributes.is_none();
        }
        if remove_unit {
            if let Some(removed_unit) = self.unit_by_path.remove(entry_path_names) {
                Self::index_remove_stamp(
                    &mut self.unit_paths_by_stamp,
                    removed_unit.last_read_stamp,
                    entry_path_names,
                );
            }
        }
    }

    /// Store `attributes` as the entry's own, in its one home:
    /// the parent listing entry when a parent listing stands
    /// (any standalone record of the entry leaves), else the
    /// standalone record at the entry path.
    pub(crate) fn store_entry_attributes(
        &mut self,
        entry_path_names: &[String],
        entry_attributes: FileServiceAttributes,
    ) {
        let parent_listing_stands = !entry_path_names.is_empty()
            && self
                .unit_by_path
                .get(&entry_path_names[..entry_path_names.len() - 1])
                .and_then(|parent_unit| parent_unit.listing.as_ref())
                .is_some();
        if parent_listing_stands {
            self.remove_standalone_record(entry_path_names);
            let entry_name = entry_path_names
                .last()
                .expect("the path is not empty")
                .clone();
            let parent_path_names = &entry_path_names[..entry_path_names.len() - 1];
            if let Some(parent_unit) = self.unit_by_path.get_mut(parent_path_names) {
                if let Some(listing) = &mut parent_unit.listing {
                    if !listing.entries_by_name.contains_key(&entry_name) {
                        self.kept_entry_count += 1;
                    }
                    listing
                        .entries_by_name
                        .insert(entry_name, Some(entry_attributes));
                }
            }
            self.touch_path(parent_path_names);
        } else {
            let standalone_unit = self
                .unit_by_path
                .entry(entry_path_names.to_vec())
                .or_insert_with(|| KeptUnit {
                    listing: None,
                    standalone_attributes: None,
                    last_read_stamp: 0,
                });
            if standalone_unit.standalone_attributes.is_none() {
                self.kept_entry_count += 1;
            }
            standalone_unit.standalone_attributes = Some(Some(entry_attributes));
            self.touch_path(entry_path_names);
        }
        self.evict_excess_entries();
    }

    /// Set the entry's attributes to `None` in its one home, so
    /// the next use asks desk.
    pub(crate) fn mark_attributes_unknown(&mut self, entry_path_names: &[String]) {
        if entry_path_names.is_empty() {
            if let Some(kept_unit) = self.unit_by_path.get_mut(entry_path_names) {
                if kept_unit.standalone_attributes.is_some() {
                    kept_unit.standalone_attributes = Some(None);
                }
            }
            return;
        }
        let entry_name = entry_path_names.last().expect("the path is not empty");
        let parent_path_names = &entry_path_names[..entry_path_names.len() - 1];
        let parent_listing_stands = self
            .unit_by_path
            .get(parent_path_names)
            .and_then(|parent_unit| parent_unit.listing.as_ref())
            .is_some();
        if parent_listing_stands {
            if let Some(parent_unit) = self.unit_by_path.get_mut(parent_path_names) {
                if let Some(listing) = &mut parent_unit.listing {
                    if let Some(entry_attributes) = listing.entries_by_name.get_mut(entry_name) {
                        *entry_attributes = None;
                    }
                }
            }
            return;
        }
        if let Some(kept_unit) = self.unit_by_path.get_mut(entry_path_names) {
            if kept_unit.standalone_attributes.is_some() {
                kept_unit.standalone_attributes = Some(None);
            }
        }
    }

    /// Drop the entry at `entry_path_names` from its parent
    /// listing, and drop the unit at its path. A subtree scan
    /// runs only when the removed path held a listing: a file
    /// has no subtree units.
    pub(crate) fn remove_entry(&mut self, entry_path_names: &[String]) {
        let removed_had_listing = self
            .unit_by_path
            .get(entry_path_names)
            .and_then(|kept_unit| kept_unit.listing.as_ref())
            .is_some();
        if !entry_path_names.is_empty() {
            let entry_name = entry_path_names.last().expect("the path is not empty");
            let parent_path_names = &entry_path_names[..entry_path_names.len() - 1];
            let removed_from_parent_listing = self
                .unit_by_path
                .get_mut(parent_path_names)
                .and_then(|parent_unit| parent_unit.listing.as_mut())
                .and_then(|listing| listing.entries_by_name.remove(entry_name))
                .is_some();
            if removed_from_parent_listing {
                self.kept_entry_count -= 1;
            }
        }
        let paths_to_remove: Vec<Vec<String>> = if removed_had_listing {
            self.unit_by_path
                .keys()
                .filter(|unit_path| unit_path.starts_with(entry_path_names))
                .cloned()
                .collect()
        } else {
            vec![entry_path_names.to_vec()]
        };
        for unit_path in paths_to_remove {
            if let Some(removed_unit) = self.unit_by_path.remove(&unit_path) {
                Self::index_remove_stamp(
                    &mut self.unit_paths_by_stamp,
                    removed_unit.last_read_stamp,
                    &unit_path,
                );
                self.kept_entry_count -= removed_unit.entry_count();
            }
        }
    }

    /// Apply one watch record. Returns the entry paths whose
    /// cached byte ranges the executor must drop.
    pub(crate) fn apply_watch_record(
        &mut self,
        watch_record: &FileServiceWatchRecord,
    ) -> Vec<Vec<String>> {
        match watch_record {
            FileServiceWatchRecord::EntryChanged {
                watch_number,
                folder_path_names,
                entry_name,
                change_kind,
                attributes,
            } => self.apply_entry_changed(
                *watch_number,
                folder_path_names,
                entry_name,
                *change_kind,
                attributes.clone(),
            ),
            FileServiceWatchRecord::WatchEnded {
                watch_number,
                folder_path_names,
            } => {
                if let Some(kept_unit) = self.unit_by_path.get_mut(folder_path_names) {
                    if let Some(listing) = &mut kept_unit.listing {
                        if listing.coverage
                            == (FolderCoverage::Watched {
                                change_watch_number: *watch_number,
                            })
                        {
                            listing.coverage = FolderCoverage::CheckedAtUse;
                        }
                    }
                }
                Vec::new()
            }
            FileServiceWatchRecord::WatchesLost => {
                self.invalidate_all_folders();
                Vec::new()
            }
        }
    }

    /// Apply one `EntryChanged` record: now when a watched listing
    /// names its number, pending otherwise.
    fn apply_entry_changed(
        &mut self,
        watch_number: u64,
        folder_path_names: &[String],
        entry_name: &str,
        change_kind: EntryChangeKind,
        changed_attributes: Option<FileServiceAttributes>,
    ) -> Vec<Vec<String>> {
        let mut entry_path_names = folder_path_names.to_vec();
        entry_path_names.push(entry_name.to_string());
        let stored_watch_number = self
            .unit_by_path
            .get(folder_path_names)
            .and_then(|kept_unit| kept_unit.listing.as_ref())
            .and_then(|listing| match listing.coverage {
                FolderCoverage::Watched {
                    change_watch_number,
                } => Some(change_watch_number),
                FolderCoverage::CheckedAtUse => None,
            });
        if stored_watch_number != Some(watch_number) {
            if self.pending_change_count >= MAX_PENDING_CHANGE_COUNT {
                self.invalidate_all_folders();
                return Vec::new();
            }
            self.pending_changes_by_watch_number
                .entry(watch_number)
                .or_default()
                .push(PendingEntryChange {
                    folder_path_names: folder_path_names.to_vec(),
                    entry_name: entry_name.to_string(),
                });
            self.pending_change_count += 1;
            return Vec::new();
        }
        let previous_attributes = self
            .unit_by_path
            .get(folder_path_names)
            .and_then(|kept_unit| kept_unit.listing.as_ref())
            .and_then(|listing| listing.entries_by_name.get(entry_name))
            .cloned()
            .flatten();
        if change_kind == EntryChangeKind::Removed && changed_attributes.is_none() {
            self.remove_entry(&entry_path_names);
            self.evict_excess_entries();
            return vec![entry_path_names];
        }
        if let Some(new_attributes) = changed_attributes {
            let has_new_version = previous_attributes
                .as_ref()
                .is_none_or(|previous| previous.file_version != new_attributes.file_version);
            self.store_entry_attributes(&entry_path_names, new_attributes);
            let drops_blocks = change_kind == EntryChangeKind::ContentChanged || has_new_version;
            return if drops_blocks {
                vec![entry_path_names]
            } else {
                Vec::new()
            };
        }
        // No attributes and not a removal: the entry must be asked
        // about before use.
        self.mark_attributes_unknown(&entry_path_names);
        if change_kind == EntryChangeKind::ContentChanged {
            vec![entry_path_names]
        } else {
            Vec::new()
        }
    }

    /// Evict whole units, least recently read first, until the kept
    /// count stands at the limit. Takes the front of the stamp
    /// index; no scan runs.
    fn evict_excess_entries(&mut self) {
        while self.kept_entry_count > MAX_KEPT_ENTRY_COUNT {
            let Some((front_stamp, unit_path)) = self.pop_least_recently_read() else {
                break;
            };
            if let Some(removed_unit) = self.unit_by_path.remove(&unit_path) {
                debug_assert_eq!(removed_unit.last_read_stamp, front_stamp);
                self.kept_entry_count -= removed_unit.entry_count();
            }
        }
    }

    /// Pop the least recently read path from the stamp index.
    fn pop_least_recently_read(&mut self) -> Option<(u64, Vec<String>)> {
        let front_stamp = *self.unit_paths_by_stamp.keys().next()?;
        let unit_path = self
            .unit_paths_by_stamp
            .get_mut(&front_stamp)
            .and_then(|paths_at_stamp| paths_at_stamp.pop())?;
        if self
            .unit_paths_by_stamp
            .get(&front_stamp)
            .is_some_and(|paths_at_stamp| paths_at_stamp.is_empty())
        {
            self.unit_paths_by_stamp.remove(&front_stamp);
        }
        Some((front_stamp, unit_path))
    }
}
