//! The entries that create calls made, by the create request id each call
//! carried. A create call that asks again with the same id, after a call that
//! got no answer, finds the entry that the first call made.
//!
//! A record lives in memory. At most [`MAX_CREATED_ENTRY_COUNT`] records
//! stand, and a new record past that drops the oldest one. A router that
//! starts again holds no record.

use std::collections::{HashMap, VecDeque};
use std::sync::{Condvar, Mutex, MutexGuard};

use koshi_ipc::file_service::{CreateRequestId, FileEntryKind, FileServiceAttributes};

#[cfg(test)]
mod tests;

/// The most create records that [`CreatedEntries`] holds: 4096.
const MAX_CREATED_ENTRY_COUNT: usize = 4096;

/// The entry that one create call made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CreatedEntry {
    /// Where the call made the entry.
    path_names: Vec<String>,
    /// The entry's identity key when the call made it.
    entry_identity_key: String,
    /// The entry's version when the call made it.
    file_version: String,
}

impl CreatedEntry {
    /// The entry of `attributes`, made at `path_names`.
    pub(crate) fn from_attributes(
        path_names: &[String],
        attributes: &FileServiceAttributes,
    ) -> CreatedEntry {
        CreatedEntry {
            path_names: path_names.to_vec(),
            entry_identity_key: attributes.entry_identity_key.clone(),
            file_version: attributes.file_version.clone(),
        }
    }

    /// Whether `attributes`, read at `path_names`, are of this entry: the same
    /// path, the same non-empty identity key, and for an entry that is not a
    /// folder the same version.
    pub(crate) fn is_entry_of(
        &self,
        path_names: &[String],
        attributes: &FileServiceAttributes,
    ) -> bool {
        self.path_names == path_names
            && !self.entry_identity_key.is_empty()
            && self.entry_identity_key == attributes.entry_identity_key
            && (attributes.entry_kind == FileEntryKind::Directory
                || self.file_version == attributes.file_version)
    }
}

/// What one create request id names.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CreateRecord {
    /// A create call with the id runs.
    Running,
    /// A create call with the id made this entry.
    Made(CreatedEntry),
}

/// The records and the order they came in.
#[derive(Debug, Default)]
struct CreateRecords {
    /// The record of each create request id.
    record_by_request_id: HashMap<CreateRequestId, CreateRecord>,
    /// Each id of `record_by_request_id`, the oldest first.
    request_ids_oldest_first: VecDeque<CreateRequestId>,
}

impl CreateRecords {
    /// Set the record of `create_request_id`. A new id past
    /// [`MAX_CREATED_ENTRY_COUNT`] drops the oldest record.
    fn set_record(&mut self, create_request_id: CreateRequestId, create_record: CreateRecord) {
        let earlier_record = self
            .record_by_request_id
            .insert(create_request_id, create_record);
        if earlier_record.is_some() {
            return;
        }
        self.request_ids_oldest_first.push_back(create_request_id);
        if self.request_ids_oldest_first.len() > MAX_CREATED_ENTRY_COUNT {
            if let Some(oldest_request_id) = self.request_ids_oldest_first.pop_front() {
                self.record_by_request_id.remove(&oldest_request_id);
            }
        }
    }

    /// Remove the record of `create_request_id`.
    fn remove_record(&mut self, create_request_id: CreateRequestId) {
        if self
            .record_by_request_id
            .remove(&create_request_id)
            .is_some()
        {
            self.request_ids_oldest_first
                .retain(|request_id| *request_id != create_request_id);
        }
    }
}

/// The create records of one router.
#[derive(Debug, Default)]
pub(crate) struct CreatedEntries {
    /// The records.
    create_records: Mutex<CreateRecords>,
    /// Woken each time a running create ends.
    create_ended: Condvar,
}

impl CreatedEntries {
    /// Start a create call with `create_request_id`: wait until no other call
    /// with the id runs, mark the id as running, and give the entry that an
    /// earlier call with the id made, or `None`. The caller ends the call with
    /// [`end_create`](Self::end_create).
    pub(crate) fn start_create(&self, create_request_id: CreateRequestId) -> Option<CreatedEntry> {
        let mut create_records = self.wait_for_no_running_create(create_request_id);
        let earlier_entry = match create_records.record_by_request_id.get(&create_request_id) {
            Some(CreateRecord::Made(created_entry)) => Some(created_entry.clone()),
            Some(CreateRecord::Running) | None => None,
        };
        create_records.set_record(create_request_id, CreateRecord::Running);
        earlier_entry
    }

    /// End the create call with `create_request_id`: record `created_entry`
    /// as the entry the id made, or with `None` remove the record, and wake
    /// each call that waits for the id.
    pub(crate) fn end_create(
        &self,
        create_request_id: CreateRequestId,
        created_entry: Option<CreatedEntry>,
    ) {
        let mut create_records = lock_create_records(&self.create_records);
        match created_entry {
            Some(created_entry) => {
                create_records.set_record(create_request_id, CreateRecord::Made(created_entry));
            }
            None => create_records.remove_record(create_request_id),
        }
        drop(create_records);
        self.create_ended.notify_all();
    }

    /// The entry that a create call with `create_request_id` made, once no
    /// call with the id runs, or `None` when no call with the id made one.
    pub(crate) fn find_created_entry(
        &self,
        create_request_id: CreateRequestId,
    ) -> Option<CreatedEntry> {
        let create_records = self.wait_for_no_running_create(create_request_id);
        match create_records.record_by_request_id.get(&create_request_id) {
            Some(CreateRecord::Made(created_entry)) => Some(created_entry.clone()),
            Some(CreateRecord::Running) | None => None,
        }
    }

    /// The records, once no create call with `create_request_id` runs.
    fn wait_for_no_running_create(
        &self,
        create_request_id: CreateRequestId,
    ) -> MutexGuard<'_, CreateRecords> {
        let mut create_records = lock_create_records(&self.create_records);
        while create_records.record_by_request_id.get(&create_request_id)
            == Some(&CreateRecord::Running)
        {
            create_records = self
                .create_ended
                .wait(create_records)
                .unwrap_or_else(|poison_error| poison_error.into_inner());
        }
        create_records
    }
}

/// Lock `create_records`, past a poisoned lock.
fn lock_create_records(create_records: &Mutex<CreateRecords>) -> MutexGuard<'_, CreateRecords> {
    create_records
        .lock()
        .unwrap_or_else(|poison_error| poison_error.into_inner())
}
