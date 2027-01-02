//! The name, mode and time changes of files that go into the outbox before desk
//! gets them.
//!
//! A change of a regular file goes into the outbox when no connection to desk
//! stands, and when the outbox already changes the name of the file. The folder
//! shows the change at once, and the outbox sender runs it on desk. Each entry
//! holds what one name ends in, so several changes of one name reach desk as
//! one.
//!
//! Example: desk is not reachable. An app renames `notes.md` to `notes.md~`,
//! writes a new `notes.md`, and deletes `notes.md~`. The outbox then holds one
//! edit of `notes.md` that replaces each byte, and starts from the version that
//! the app opened.
//!
//! A change goes into the outbox only when the viewer knows what each of its
//! names holds. A rename also needs each byte of the file on the viewer.

use std::sync::Arc;
use std::time::{Instant, SystemTime};

use koshi_ipc::file_service::{
    CreateRequestId, EntryTime, EntryTimes, FileEntryKind, FileServiceAttributes,
    FileServiceRefusal,
};
use koshi_link::file_service_client::{FileServiceCallError, FileServiceConnection};

use super::kept_entries::KeptEntryPlan;
use super::outbox::{
    DeskMayHold, DeskMove, MovedFile, OutboxClaim, OutboxEntryKind, OutboxMeta, OutboxSnapshot,
    ReplacedFile, WaitingName, NEW_FILE_BASE_VERSION,
};
use super::write_log::compute_unix_nanoseconds;
use super::{
    build_refused_entry_state, compare_rebased_write_content, list_unchanged_ranges,
    local_store_error_to_session, lock, outbox_error_to_session, read_standing_attributes,
    set_outbox_entry_state_if_revision, ContentCompareOutcome, DeskFileVersion, LiveConnection,
    OutboxEntryState, OwnNameChange, RenameIds, SaveRefusalReason, SessionFolder,
    SessionFolderError, SessionFolderSignal, SessionMachineChange, SessionMachineChangeKind,
    SharedSessionFolder, RANGE_CACHE_BLOCK_BYTE_COUNT,
};

#[cfg(test)]
mod tests;

/// What the viewer knows about one name without asking desk.
enum KnownName {
    /// Desk must be asked.
    Unknown,
    /// No entry stands there.
    Absent,
    /// A regular file stands there.
    File(FileServiceAttributes),
    /// An entry of another kind stands there.
    OtherKind,
}

/// How the call that moves a file on desk ended.
enum MoveOutcome {
    /// Desk has the file at its new path, with these attributes.
    Moved(FileServiceAttributes),
    /// The file is gone from its old path on desk. The viewer's bytes make a
    /// new file.
    NeedsNewFile,
    /// The file stays at its old path, and desk does not rename it, such as
    /// across two disks. The viewer's bytes make a new file, and the file at
    /// the old path stays until desk has the new one whole.
    NeedsCopy,
    /// The person decides.
    Stopped(OutboxEntryState),
}

/// Where a change of files goes.
pub(super) enum ChangeRoute<QueuedChange> {
    /// The outbox took the change, and gave this.
    Outbox(QueuedChange),
    /// Desk gets the change over this connection.
    Desk(LiveConnection),
}

/// The present time in nanoseconds since the Unix epoch.
pub(super) fn read_unix_time() -> i64 {
    compute_unix_nanoseconds(SystemTime::now())
}

/// `entry_time` as a stored time: `Now` becomes the present time.
fn fix_entry_time(entry_time: EntryTime) -> EntryTime {
    match entry_time {
        EntryTime::Now => EntryTime::UnixNanoseconds(read_unix_time()),
        EntryTime::UnixNanoseconds(_) => entry_time,
    }
}

impl SharedSessionFolder {
    /// Whether a change of the files `file_paths` goes into the outbox first: no
    /// connection stands, or the outbox changes one of the names.
    pub(super) fn should_queue_change(&self, file_paths: &[&[String]]) -> bool {
        self.is_link_down()
            || file_paths
                .iter()
                .any(|file_path| self.outbox.has_waiting_name(file_path))
    }

    /// Find where the change of the files `file_paths` goes, for a call that
    /// started at `call_start`.
    ///
    /// One read of the connection slot decides the route. While no connection
    /// stands, or while the outbox changes one of the names, `queue_change`
    /// runs first. A connection that stands at that read is the connection of
    /// the change, also when it ends right after. The change dials only when
    /// no connection stands and the outbox does not take it.
    ///
    /// `queue_change` puts the change into the outbox, or gives `None` with
    /// nothing changed. It also runs when desk does not answer inside the wait
    /// window. Example: the link ends while an app creates `new.md`, and
    /// the dial finds no desk. The outbox takes `new.md`.
    ///
    /// # Errors
    /// - [`SessionFolderError::GrantRefused`] when desk refused the grant.
    /// - [`SessionFolderError::Unreachable`] when desk does not answer and the
    ///   outbox does not take the change.
    /// - The errors of `queue_change`.
    pub(super) fn route_change<QueuedChange>(
        self: &Arc<Self>,
        file_paths: &[&[String]],
        call_start: Instant,
        mut queue_change: impl FnMut() -> Result<Option<QueuedChange>, SessionFolderError>,
    ) -> Result<ChangeRoute<QueuedChange>, SessionFolderError> {
        if let Some(grant_refusal) = self.grant_refusal_error() {
            return Err(grant_refusal);
        }
        let live_connection = self.find_live_connection();
        let has_waiting_name = file_paths
            .iter()
            .any(|file_path| self.outbox.has_waiting_name(file_path));
        if live_connection.is_none() || has_waiting_name {
            if let Some(queued_change) = queue_change()? {
                return Ok(ChangeRoute::Outbox(queued_change));
            }
        }
        let connect_result = if self.is_past_deadline(call_start) {
            Err(SessionFolderError::Unreachable)
        } else {
            match live_connection {
                Some(live_connection) => Ok(live_connection),
                None => self.ensure_live_connection(call_start),
            }
        };
        match connect_result {
            Ok(live_connection) => Ok(ChangeRoute::Desk(live_connection)),
            Err(SessionFolderError::Unreachable) => match queue_change()? {
                Some(queued_change) => Ok(ChangeRoute::Outbox(queued_change)),
                None => Err(SessionFolderError::Unreachable),
            },
            Err(connect_error) => Err(connect_error),
        }
    }

    /// What the viewer knows about `path_names`, which names no file of the
    /// viewer's own.
    fn find_known_name(&self, path_names: &[String]) -> KnownName {
        match self.outbox.find_waiting_name(path_names) {
            Some(WaitingName::File(attributes)) => return KnownName::File(attributes),
            Some(WaitingName::Gone) => return KnownName::Absent,
            None => {}
        }
        let plan = lock(&self.kept_entries).plan_read_entry_attributes(path_names);
        match plan {
            KeptEntryPlan::Answered(attributes)
                if attributes.entry_kind == FileEntryKind::RegularFile =>
            {
                KnownName::File(attributes)
            }
            KeptEntryPlan::Answered(_) => KnownName::OtherKind,
            KeptEntryPlan::NotFound => KnownName::Absent,
            KeptEntryPlan::AskDesk | KeptEntryPlan::ListParentFolder => self
                .outbox
                .describe_base_file(path_names)
                .map_or(KnownName::Unknown, KnownName::File),
        }
    }

    /// The attributes that the folder shows for the file `path_names` after a
    /// change of it went into the outbox.
    fn read_queued_attributes(
        &self,
        path_names: &[String],
    ) -> Result<FileServiceAttributes, SessionFolderError> {
        match self.find_known_name(path_names) {
            KnownName::File(attributes) => Ok(attributes),
            _ => Err(SessionFolderError::OutboxEntryNotFound),
        }
    }

    /// Whether the viewer holds each byte that the edit of `snapshot` did not
    /// change.
    fn is_base_held(&self, snapshot: &OutboxSnapshot) -> bool {
        list_unchanged_ranges(snapshot)
            .into_iter()
            .map(|unchanged_range| {
                unchanged_range.start
                    ..unchanged_range
                        .end
                        .min(snapshot.meta.base_file_length_bytes)
            })
            .filter(|base_range| !base_range.is_empty())
            .all(|base_range| {
                let mut block_indexes = base_range.start / RANGE_CACHE_BLOCK_BYTE_COUNT
                    ..base_range.end.div_ceil(RANGE_CACHE_BLOCK_BYTE_COUNT);
                block_indexes.all(|block_index| {
                    self.range_cache.has_block(
                        &snapshot.meta.path_names,
                        &snapshot.meta.base_version,
                        block_index,
                    )
                })
            })
    }
}

impl SessionFolder {
    /// Create the empty file `path_names` with `unix_mode` in the outbox. Gives
    /// its attributes, or `None` with nothing changed when the viewer does not
    /// know whether the name is free. `unanswered_create_request_id` is the id
    /// of a create of the path that went to desk and got no answer, or `None`.
    /// The caller holds the change of the name.
    ///
    /// # Errors
    /// - [`SessionFolderError::Refused`] with `Exists` for a name that an entry
    ///   has.
    /// - [`SessionFolderError::OutboxEntrySending`] while a send of the name
    ///   runs.
    /// - The state folder errors of the module rules.
    pub(super) fn queue_file_creation(
        &self,
        path_names: &[String],
        unix_mode: u32,
        unanswered_create_request_id: Option<CreateRequestId>,
    ) -> Result<Option<FileServiceAttributes>, SessionFolderError> {
        let shared = &self.shared;
        let _reservation = shared
            .outbox
            .reserve_files(&[path_names])
            .map_err(outbox_error_to_session)?;
        match shared.find_known_name(path_names) {
            KnownName::Unknown => return Ok(None),
            KnownName::File(_) | KnownName::OtherKind => {
                return Err(SessionFolderError::Refused(FileServiceRefusal::Exists))
            }
            KnownName::Absent => {}
        }
        // An edit of a file that is gone from desk waits for its question.
        if shared.outbox.entry_meta_for_path(path_names).is_some() {
            return Ok(None);
        }
        let _path_guard = shared.spool.path_guard(path_names);
        shared
            .outbox
            .create_file(
                path_names,
                unix_mode,
                read_unix_time(),
                unanswered_create_request_id,
            )
            .map_err(outbox_error_to_session)?;
        shared.read_queued_attributes(path_names).map(Some)
    }

    /// Delete the file `path_names`, which has the id `entry_id`, in the
    /// outbox. Returns `false` with nothing changed when the viewer does not know
    /// that a regular file stands there. `is_delete_unanswered` is whether a
    /// delete of the path went to desk and got no answer. The caller holds the
    /// change of the name.
    ///
    /// # Errors
    /// - [`SessionFolderError::Refused`] with `NotFound` for a name that no entry
    ///   has.
    /// - The other errors of [`Self::queue_file_creation`].
    pub(super) fn queue_file_deletion(
        &self,
        entry_id: u64,
        path_names: &[String],
        is_delete_unanswered: bool,
    ) -> Result<bool, SessionFolderError> {
        let shared = &self.shared;
        let _reservation = shared
            .outbox
            .reserve_files(&[path_names])
            .map_err(outbox_error_to_session)?;
        let attributes = match shared.find_known_name(path_names) {
            KnownName::Unknown | KnownName::OtherKind => return Ok(false),
            KnownName::Absent => {
                return Err(SessionFolderError::Refused(FileServiceRefusal::NotFound))
            }
            KnownName::File(attributes) => attributes,
        };
        let _path_guards = shared.spool.lock_all_path_guards();
        shared
            .spool
            .remove_subtree(path_names)
            .map_err(SessionFolderError::StateFolder)?;
        shared
            .outbox
            .delete_file(
                path_names,
                &attributes,
                read_unix_time(),
                is_delete_unanswered,
            )
            .map_err(outbox_error_to_session)?;
        shared.remove_entry_subtree_id(entry_id)?;
        Ok(true)
    }

    /// Give the file `path_names` the mode `unix_mode` and the times
    /// `entry_times` in the outbox. A time of `Now` is the time of this call.
    /// Gives its attributes, or `None` with nothing changed when the viewer does
    /// not know that a regular file stands there. The caller holds the change of
    /// the name.
    ///
    /// # Errors
    /// The errors of [`Self::queue_file_creation`] but `Exists`.
    pub(super) fn queue_file_attributes(
        &self,
        path_names: &[String],
        unix_mode: Option<u32>,
        entry_times: EntryTimes,
    ) -> Result<Option<FileServiceAttributes>, SessionFolderError> {
        let shared = &self.shared;
        let _reservation = shared
            .outbox
            .reserve_files(&[path_names])
            .map_err(outbox_error_to_session)?;
        let KnownName::File(mut base_attributes) = shared.find_known_name(path_names) else {
            return Ok(None);
        };
        let _path_guard = shared.spool.path_guard(path_names);
        if let Some(edit) = shared.spool.describe(path_names) {
            base_attributes.file_version = edit.base_version;
            base_attributes.file_length_bytes = edit.base_file_length_bytes;
            base_attributes.unix_mode = edit.base_unix_mode.unwrap_or(base_attributes.unix_mode);
        }
        let stored_times = EntryTimes {
            accessed_time: entry_times.accessed_time.map(fix_entry_time),
            modified_time: entry_times.modified_time.map(fix_entry_time),
        };
        shared
            .outbox
            .set_file_attributes(path_names, &base_attributes, unix_mode, stored_times)
            .map_err(outbox_error_to_session)?;
        shared.read_queued_attributes(path_names).map(Some)
    }

    /// Rename the file `from_path_names` to `to_path_names` in the outbox, over a
    /// regular file when one stands there. Gives its attributes, or `None` with
    /// nothing changed when the viewer does not know what one of the names holds,
    /// when one of them holds an entry of another kind, and when the viewer does
    /// not hold each byte of the file. `is_rename_unanswered` is whether the
    /// rename went to desk and got no answer. The caller holds the change of
    /// both names.
    ///
    /// # Errors
    /// The errors of [`Self::queue_file_creation`].
    pub(super) fn queue_file_rename(
        &self,
        rename_ids: RenameIds,
        from_path_names: &[String],
        to_path_names: &[String],
        is_rename_unanswered: bool,
    ) -> Result<Option<FileServiceAttributes>, SessionFolderError> {
        let shared = &self.shared;
        let _reservation = shared
            .outbox
            .reserve_files(&[from_path_names, to_path_names])
            .map_err(outbox_error_to_session)?;
        let KnownName::File(source_attributes) = shared.find_known_name(from_path_names) else {
            return Ok(None);
        };
        let replaced_attributes = match shared.find_known_name(to_path_names) {
            KnownName::Unknown | KnownName::OtherKind => return Ok(None),
            KnownName::Absent => None,
            KnownName::File(attributes) => Some(attributes),
        };
        if shared
            .local_store
            .has_rename_collision(from_path_names, to_path_names)
        {
            return Err(SessionFolderError::Refused(FileServiceRefusal::Exists));
        }
        loop {
            let Some(snapshot) = self.finish_renamed_edit(from_path_names, &source_attributes)?
            else {
                return Ok(None);
            };
            let entry_number = snapshot.entry_number;
            let source_edit = snapshot.outbox_snapshot;
            let desk_file = match shared.outbox.find_entry_meta(to_path_names) {
                Some((_, outbox_meta))
                    if matches!(outbox_meta.entry_kind, OutboxEntryKind::NewFile { .. })
                        || outbox_meta.base_version == NEW_FILE_BASE_VERSION =>
                {
                    None
                }
                Some((_, outbox_meta)) => Some((
                    outbox_meta.base_version,
                    outbox_meta.base_file_length_bytes,
                    outbox_meta.base_unix_mode,
                )),
                None => replaced_attributes.as_ref().map(|attributes| {
                    match shared.find_served_file(to_path_names) {
                        Some(served_file) => (
                            served_file.file_version.clone(),
                            served_file.file_length_bytes,
                            Some(served_file.unix_mode),
                        ),
                        None => (
                            attributes.file_version.clone(),
                            attributes.file_length_bytes,
                            Some(attributes.unix_mode),
                        ),
                    }
                }),
            };
            let uncovered_write = match &desk_file {
                Some(_) => Some(shared.collect_uncovered_ranges(entry_number, &source_edit)?),
                None => None,
            };
            let replaced_file = desk_file.as_ref().zip(uncovered_write.as_ref()).map(
                |((file_version, file_length_bytes, unix_mode), uncovered_write)| ReplacedFile {
                    file_version,
                    file_length_bytes: *file_length_bytes,
                    unix_mode: *unix_mode,
                    uncovered_write: &uncovered_write.finished_write,
                },
            );
            let _path_guards = shared.spool.lock_all_path_guards();
            let has_newer_write = shared.spool.describe(from_path_names).is_some()
                || !shared
                    .outbox
                    .is_entry_at_revision(entry_number, source_edit.revision);
            if has_newer_write {
                continue;
            }
            shared
                .spool
                .remove_subtree(to_path_names)
                .map_err(SessionFolderError::StateFolder)?;
            shared
                .outbox
                .rename_file(
                    from_path_names,
                    to_path_names,
                    &source_attributes,
                    replaced_file.as_ref(),
                    read_unix_time(),
                    is_rename_unanswered,
                )
                .map_err(outbox_error_to_session)?;
            if replaced_file.is_none() {
                self.move_base_blocks(&source_edit.meta, to_path_names);
            }
            shared
                .local_store
                .rename_subtree(from_path_names, to_path_names)
                .map_err(local_store_error_to_session)?;
            shared.move_entry_id(
                rename_ids.entry_id,
                rename_ids.new_parent_entry_id,
                to_path_names.last().map_or("", String::as_str),
                rename_ids.replaced_entry_id,
            )?;
            return shared.read_queued_attributes(to_path_names).map(Some);
        }
    }

    /// Move the unfinished edit of the file `path_names` into the outbox, and take
    /// a snapshot of the file's entry. A file with no entry gets one that changes
    /// nothing of `base_attributes`. `None` when the viewer does not hold each
    /// byte of the file. The caller reserved the file.
    fn finish_renamed_edit(
        &self,
        path_names: &[String],
        base_attributes: &FileServiceAttributes,
    ) -> Result<Option<RenamedEdit>, SessionFolderError> {
        let shared = &self.shared;
        let _path_guard = shared.spool.path_guard(path_names);
        shared.move_spooled_edit_to_outbox(path_names)?;
        let is_edited = shared.outbox.find_entry_meta(path_names).is_some();
        if !is_edited {
            shared
                .outbox
                .set_file_attributes(path_names, base_attributes, None, EntryTimes::default())
                .map_err(outbox_error_to_session)?;
        }
        let Some((entry_number, _)) = shared.outbox.find_entry_meta(path_names) else {
            return Err(SessionFolderError::OutboxEntryNotFound);
        };
        let outbox_snapshot = shared
            .outbox
            .snapshot(entry_number)
            .map_err(outbox_error_to_session)?;
        if shared.is_base_held(&outbox_snapshot) {
            return Ok(Some(RenamedEdit {
                entry_number,
                outbox_snapshot,
            }));
        }
        if !is_edited {
            shared
                .outbox
                .remove_reserved_entry(entry_number)
                .map_err(outbox_error_to_session)?;
        }
        Ok(None)
    }

    /// Move the cached blocks of the version that `outbox_meta` started from to
    /// the path `to_path_names`.
    fn move_base_blocks(&self, outbox_meta: &OutboxMeta, to_path_names: &[String]) {
        let build_file_version = |path_names| DeskFileVersion {
            path_names,
            file_version: &outbox_meta.base_version,
            file_length_bytes: outbox_meta.base_file_length_bytes,
        };
        self.shared.move_cached_blocks(
            &build_file_version(&outbox_meta.path_names),
            &build_file_version(to_path_names),
            None,
        );
    }
}

/// The edit of a file that a rename moves, whose bytes are all on the viewer.
struct RenamedEdit {
    entry_number: u64,
    outbox_snapshot: OutboxSnapshot,
}

/// Send the new file of `snapshot` to desk. The entry becomes an edit of the file
/// that desk has then, and the next pass of the sender sends its bytes. A name
/// that another file on desk has too waits for the person. A file that a change
/// of this entry can have made there is the entry's own, as
/// [`create_file_on_desk`] and [`move_file_on_desk`] state.
///
/// # Errors
/// The refused, connection and state folder errors of the module rules.
pub(super) fn send_new_file(
    shared: &Arc<SharedSessionFolder>,
    entry_number: u64,
    send_claim: OutboxClaim,
    snapshot: &OutboxSnapshot,
    call_start: Instant,
) -> Result<(), SessionFolderError> {
    let path_names = &snapshot.meta.path_names;
    let renamed_file = snapshot
        .meta
        .moved_from
        .as_ref()
        .filter(|moved_file| moved_file.desk_move == DeskMove::Rename);
    if let Some(moved_file) = renamed_file {
        match move_file_on_desk(
            shared,
            moved_file,
            path_names,
            snapshot.meta.desk_may_hold.as_ref(),
            call_start,
        )? {
            MoveOutcome::Moved(attributes) => {
                settle_moved_file(shared, entry_number, snapshot, moved_file, &attributes)?;
            }
            MoveOutcome::NeedsNewFile => shared
                .outbox
                .clear_moved_from(entry_number)
                .map_err(outbox_error_to_session)?,
            MoveOutcome::NeedsCopy => shared
                .outbox
                .mark_moved_file_copied(entry_number)
                .map_err(outbox_error_to_session)?,
            MoveOutcome::Stopped(outbox_state) => {
                return set_outbox_entry_state_if_revision(
                    shared,
                    send_claim,
                    snapshot.revision,
                    outbox_state,
                );
            }
        }
        shared.wake_outbox_sender();
        return Ok(());
    }
    let has_base_bytes = snapshot.meta.base_file_length_bytes > 0;
    if has_base_bytes && shared.spool.describe(path_names).is_some() {
        return Ok(());
    }
    let uncovered_write = if has_base_bytes {
        Some(shared.collect_uncovered_ranges(entry_number, snapshot)?)
    } else {
        None
    };
    let attributes = match create_file_on_desk(shared, entry_number, &snapshot.meta, call_start)? {
        Ok(attributes) => attributes,
        Err(outbox_state) => {
            return set_outbox_entry_state_if_revision(
                shared,
                send_claim,
                snapshot.revision,
                outbox_state,
            );
        }
    };
    let _path_guard = shared.spool.path_guard(path_names);
    match uncovered_write {
        Some(uncovered_write) => shared
            .outbox
            .move_whole_edit_to_base(
                entry_number,
                &uncovered_write.finished_write,
                path_names,
                &attributes,
            )
            .map_err(outbox_error_to_session)?,
        None => {
            shared
                .outbox
                .mark_file_on_desk(
                    entry_number,
                    &attributes.file_version,
                    0,
                    attributes.unix_mode,
                )
                .map_err(outbox_error_to_session)?;
            shared.move_edits_to_version(path_names, NEW_FILE_BASE_VERSION, &attributes)?;
        }
    }
    shared.wake_outbox_sender();
    Ok(())
}

/// Create the empty file of `outbox_meta`, the new file `entry_number`, on
/// desk, as one create request id: the id of the create that
/// `outbox_meta.desk_may_hold` names, else a new one. Desk answers a create
/// that an earlier call with that id made with that file
/// ([`FileServiceCall::CreateFile`](koshi_ipc::file_service::FileServiceCall::CreateFile)).
/// Gives its attributes, or the state that the entry waits in when desk did not
/// create it. A file that `outbox_meta` names as the file a rename moved to
/// the path is the entry's own, once it has the mode of the entry. Any other
/// file that stands there gives [`OutboxEntryState::ChangedOnDesk`]. A create
/// that ended before any byte of its request was written
/// ([`FileServiceCallError::is_unsent`]) counts as no create.
///
/// When a create of this call got no answer and the call ends with no file of
/// the entry on desk, the entry records the id of that create
/// ([`super::outbox::Outbox::mark_create_unanswered`]) before the outcome
/// returns.
///
/// # Errors
/// The errors of [`run_on_desk`], [`SessionFolderError::StateFolder`] when no
/// new id can be made, and an error of that record instead.
fn create_file_on_desk(
    shared: &Arc<SharedSessionFolder>,
    entry_number: u64,
    outbox_meta: &OutboxMeta,
    call_start: Instant,
) -> Result<Result<FileServiceAttributes, OutboxEntryState>, SessionFolderError> {
    let path_names = &outbox_meta.path_names;
    let unix_mode = outbox_meta.get_shown_mode().unwrap_or(0o600);
    let create_request_id = match &outbox_meta.desk_may_hold {
        Some(DeskMayHold::CreatedFile { create_request_id }) => *create_request_id,
        Some(DeskMayHold::MovedFile { .. }) | None => generate_create_request_id()?,
    };
    let _own_name_change = OwnNameChange::begin(shared, vec![path_names.clone()]);
    let mut has_lost_answer = false;
    let create_outcome = run_on_desk(shared, call_start, |live_connection, started| {
        let connection = &live_connection.connection;
        let attributes = match connection.create_file(path_names, unix_mode, create_request_id) {
            Ok(attributes) => attributes,
            Err(FileServiceCallError::Refused(FileServiceRefusal::Exists)) => {
                let moved_file = match &outbox_meta.desk_may_hold {
                    Some(desk_may_hold @ DeskMayHold::MovedFile { .. }) => {
                        find_held_file(connection, path_names, desk_may_hold)?
                    }
                    Some(DeskMayHold::CreatedFile { .. }) | None => None,
                };
                let Some(standing_attributes) = moved_file else {
                    return Ok(Err(OutboxEntryState::ChangedOnDesk));
                };
                if standing_attributes.unix_mode == unix_mode {
                    standing_attributes
                } else {
                    match connection.set_attributes(
                        path_names,
                        Some(&standing_attributes.file_version),
                        Some(unix_mode),
                        EntryTimes::default(),
                    ) {
                        Ok(answer) => answer.attributes,
                        Err(FileServiceCallError::Refused(refusal)) => {
                            return Ok(Err(build_refused_entry_state(refusal)));
                        }
                        Err(call_error) => return Err(call_error),
                    }
                }
            }
            Err(FileServiceCallError::Refused(refusal)) => {
                return Ok(Err(build_refused_entry_state(refusal)));
            }
            Err(call_error) => {
                has_lost_answer |= !call_error.is_unsent();
                return Err(call_error);
            }
        };
        lock(&shared.kept_entries).settle_own_change(
            path_names,
            Some(&attributes),
            live_connection.connection_generation,
            started,
        );
        shared.record_served_file(path_names, &attributes);
        Ok(Ok(attributes))
    });
    let is_file_on_desk = matches!(create_outcome, Ok(Ok(_)));
    if has_lost_answer && !is_file_on_desk {
        shared
            .outbox
            .mark_create_unanswered(entry_number, create_request_id)
            .map_err(outbox_error_to_session)?;
    }
    create_outcome
}

/// The file at `path_names` on desk when it is the file of `desk_may_hold`:
/// for a created file, the empty regular file that desk finds by the create
/// request id
/// ([`FileServiceConnection::find_created_file`]); for a moved file, the
/// regular file with its non-empty identity key. `None` for every other case.
///
/// # Errors
/// The connection errors of the call.
fn find_held_file(
    connection: &FileServiceConnection,
    path_names: &[String],
    desk_may_hold: &DeskMayHold,
) -> Result<Option<FileServiceAttributes>, FileServiceCallError> {
    let held_attributes = match desk_may_hold {
        DeskMayHold::CreatedFile { create_request_id } => connection
            .find_created_file(path_names, *create_request_id)?
            .filter(|attributes| attributes.file_length_bytes == 0),
        DeskMayHold::MovedFile { entry_identity_key } => {
            read_standing_attributes(connection, path_names)?.filter(|attributes| {
                !entry_identity_key.is_empty()
                    && *entry_identity_key == attributes.entry_identity_key
            })
        }
    };
    Ok(held_attributes.filter(|attributes| attributes.entry_kind == FileEntryKind::RegularFile))
}

/// A new create request id ([`CreateRequestId::generate`]).
///
/// # Errors
/// [`SessionFolderError::StateFolder`] with the error of the system random
/// source.
pub(super) fn generate_create_request_id() -> Result<CreateRequestId, SessionFolderError> {
    CreateRequestId::generate().map_err(|random_error| {
        SessionFolderError::StateFolder(std::io::Error::other(random_error.to_string()))
    })
}

/// Move `moved_file` to `to_path_names` on desk. Another file at its old path
/// stays there. A move that took place in an earlier call is one that takes
/// place now. The file of `desk_may_hold` at `to_path_names` is one that the
/// viewer made, and the move replaces it.
fn move_file_on_desk(
    shared: &Arc<SharedSessionFolder>,
    moved_file: &MovedFile,
    to_path_names: &[String],
    desk_may_hold: Option<&DeskMayHold>,
    call_start: Instant,
) -> Result<MoveOutcome, SessionFolderError> {
    let from_path_names = &moved_file.path_names;
    let _own_name_change = OwnNameChange::begin(
        shared,
        vec![from_path_names.clone(), to_path_names.to_vec()],
    );
    run_on_desk(shared, call_start, |live_connection, started| {
        let connection = &live_connection.connection;
        let replaced_file = match desk_may_hold {
            Some(desk_may_hold) => find_held_file(connection, to_path_names, desk_may_hold)?,
            None => None,
        };
        let rename_result = connection.rename_entry(
            from_path_names,
            to_path_names,
            replaced_file
                .as_ref()
                .map(|attributes| attributes.file_version.as_str()),
            Some(&moved_file.attributes.entry_identity_key),
        );
        let attributes = match rename_result {
            Ok(attributes) => attributes,
            Err(FileServiceCallError::Refused(refusal)) => {
                let is_at_old_path = read_standing_attributes(connection, from_path_names)?
                    .is_some_and(|source_attributes| {
                        is_moved_entry(moved_file, &source_attributes)
                    });
                let destination_attributes = read_standing_attributes(connection, to_path_names)?;
                match destination_attributes {
                    Some(attributes)
                        if !is_at_old_path && is_moved_entry(moved_file, &attributes) =>
                    {
                        attributes
                    }
                    Some(_) => return Ok(MoveOutcome::Stopped(OutboxEntryState::ChangedOnDesk)),
                    None if !is_at_old_path => return Ok(MoveOutcome::NeedsNewFile),
                    None => {
                        return Ok(match refusal {
                            FileServiceRefusal::CrossDevice
                            | FileServiceRefusal::RenameUnsupportedByFileSystem => {
                                MoveOutcome::NeedsCopy
                            }
                            refusal => MoveOutcome::Stopped(build_refused_entry_state(refusal)),
                        })
                    }
                }
            }
            Err(call_error) => return Err(call_error),
        };
        let mut kept_entries = lock(&shared.kept_entries);
        for (path_names, settled_attributes) in
            [(to_path_names, Some(&attributes)), (from_path_names, None)]
        {
            kept_entries.settle_own_change(
                path_names,
                settled_attributes,
                live_connection.connection_generation,
                started,
            );
        }
        drop(kept_entries);
        shared.settle_renamed_served_file(to_path_names, &moved_file.attributes, &attributes);
        Ok(MoveOutcome::Moved(attributes))
    })
}

/// Whether `attributes` are of the entry that `moved_file` names.
pub(super) fn is_moved_entry(moved_file: &MovedFile, attributes: &FileServiceAttributes) -> bool {
    let entry_identity_key = &moved_file.attributes.entry_identity_key;
    !entry_identity_key.is_empty() && *entry_identity_key == attributes.entry_identity_key
}

/// Make the entry of `snapshot` an edit of the file that desk moved to the
/// entry's path, where it has `attributes`. A file whose bytes are not the ones
/// that the edit started from keeps the old base version, so the edit asks the
/// person.
pub(super) fn settle_moved_file(
    shared: &Arc<SharedSessionFolder>,
    entry_number: u64,
    snapshot: &OutboxSnapshot,
    moved_file: &MovedFile,
    attributes: &FileServiceAttributes,
) -> Result<(), SessionFolderError> {
    let path_names = &snapshot.meta.path_names;
    let base_version = &snapshot.meta.base_version;
    let source_attributes = &moved_file.attributes;
    let is_replacing_file = snapshot.meta.entry_kind == OutboxEntryKind::Edit;
    let has_same_bytes = attributes.file_length_bytes == source_attributes.file_length_bytes
        && attributes.modified_time_unix_ns == source_attributes.modified_time_unix_ns
        && (is_replacing_file || source_attributes.file_version == *base_version);
    let _path_guard = shared.spool.path_guard(path_names);
    let (new_version, base_file_length_bytes) = if has_same_bytes {
        (&attributes.file_version, attributes.file_length_bytes)
    } else {
        (base_version, snapshot.meta.base_file_length_bytes)
    };
    shared
        .outbox
        .mark_file_on_desk(
            entry_number,
            new_version,
            base_file_length_bytes,
            attributes.unix_mode,
        )
        .map_err(outbox_error_to_session)?;
    if has_same_bytes {
        shared.move_edits_to_version(path_names, base_version, attributes)?;
    }
    Ok(())
}

/// Delete the file of `snapshot` on desk. The deletion waits while another entry
/// holds the file under its new name. A file that desk changed since the viewer
/// read it stays, and so does one that desk refuses to delete: the folder shows it
/// again, and its router hears why. The deletion of a new file that desk can hold
/// deletes that file, and leaves any other entry at the path with no message.
///
/// # Errors
/// The connection and state folder errors of the module rules.
pub(super) fn send_deletion(
    shared: &Arc<SharedSessionFolder>,
    send_claim: &OutboxClaim,
    snapshot: &OutboxSnapshot,
    call_start: Instant,
) -> Result<(), SessionFolderError> {
    let path_names = &snapshot.meta.path_names;
    if shared.outbox.is_moved_away(path_names) {
        return Ok(());
    }
    let _own_name_change = OwnNameChange::begin(shared, vec![path_names.clone()]);
    let mut deleted_version = snapshot.meta.base_version.clone();
    if let Some(desk_may_hold) = &snapshot.meta.desk_may_hold {
        let held_file = run_on_desk(shared, call_start, |live_connection, _| {
            find_held_file(&live_connection.connection, path_names, desk_may_hold)
        })?;
        let Some(held_attributes) = held_file else {
            return shared
                .outbox
                .remove_claimed_entry(send_claim)
                .map(|_| ())
                .map_err(outbox_error_to_session);
        };
        deleted_version = held_attributes.file_version;
    }
    let kept_reason = loop {
        let delete_result =
            run_on_desk(
                shared,
                call_start,
                |live_connection, started| match live_connection
                    .connection
                    .delete_entry(path_names, Some(&deleted_version))
                {
                    Ok(()) | Err(FileServiceCallError::Refused(FileServiceRefusal::NotFound)) => {
                        lock(&shared.kept_entries).settle_own_change(
                            path_names,
                            None,
                            live_connection.connection_generation,
                            started,
                        );
                        shared.forget_served_file(path_names);
                        Ok(Ok(()))
                    }
                    Err(FileServiceCallError::Refused(refusal)) => Ok(Err(refusal)),
                    Err(call_error) => Err(call_error),
                },
            )?;
        match delete_result {
            Ok(()) => break None,
            Err(FileServiceRefusal::Changed) => {
                match find_own_saved_version(shared, snapshot, call_start)? {
                    Some(saved_version) if saved_version != deleted_version => {
                        deleted_version = saved_version;
                    }
                    _ => break Some("it changed there".to_string()),
                }
            }
            Err(refusal) => {
                break Some(
                    SaveRefusalReason::from_refusal(refusal)
                        .describe()
                        .to_string(),
                )
            }
        }
    };
    shared
        .outbox
        .remove_claimed_entry(send_claim)
        .map_err(outbox_error_to_session)?;
    if let Some(reason_text) = kept_reason {
        lock(&shared.kept_entries).mark_attributes_unknown(path_names);
        shared.send_shown_again(path_names);
        shared.send_signal(SessionFolderSignal::DeletionRefused {
            path_names: path_names.clone(),
            reason_text,
        });
    }
    Ok(())
}

/// The version of the file of `snapshot` on desk, when it holds the bytes that
/// the viewer sent before it deleted the file. `None` for any other file.
fn find_own_saved_version(
    shared: &Arc<SharedSessionFolder>,
    snapshot: &OutboxSnapshot,
    call_start: Instant,
) -> Result<Option<String>, SessionFolderError> {
    if !snapshot.finished_write.has_new_content() {
        return Ok(None);
    }
    let path_names = &snapshot.meta.path_names;
    let desk_attributes = run_on_desk(shared, call_start, |live_connection, _| {
        read_standing_attributes(&live_connection.connection, path_names)
    })?;
    let Some(desk_attributes) = desk_attributes.filter(|attributes| {
        attributes.entry_kind == FileEntryKind::RegularFile
            && attributes.file_length_bytes == snapshot.finished_write.file_length_bytes
    }) else {
        return Ok(None);
    };
    let compare_outcome =
        compare_rebased_write_content(shared, snapshot, path_names, &desk_attributes)?;
    Ok((compare_outcome == ContentCompareOutcome::SameContent)
        .then_some(desk_attributes.file_version))
}

/// Run `call_desk` with a live connection and the stamp of the kept entries before
/// the call, again on the next connection when its connection ended, inside the
/// wait window that began at `call_start`.
///
/// # Errors
/// The refused, connection and closed folder errors of the module rules.
fn run_on_desk<Answer>(
    shared: &Arc<SharedSessionFolder>,
    call_start: Instant,
    mut call_desk: impl FnMut(&LiveConnection, u64) -> Result<Answer, FileServiceCallError>,
) -> Result<Answer, SessionFolderError> {
    loop {
        if let Some(grant_refusal) = shared.grant_refusal_error() {
            return Err(grant_refusal);
        }
        if shared.is_past_deadline(call_start) {
            return Err(SessionFolderError::Unreachable);
        }
        let live_connection = shared.ensure_live_connection(call_start)?;
        let started = lock(&shared.kept_entries).read_stamp();
        match call_desk(&live_connection, started) {
            Ok(answer) => return Ok(answer),
            Err(FileServiceCallError::Refused(refusal)) => {
                return Err(SessionFolderError::Refused(refusal))
            }
            Err(call_error) => {
                if let Some(session_error) =
                    shared.handle_call_error(call_error, live_connection.connection_generation)
                {
                    return Err(session_error);
                }
            }
        }
    }
}

impl SharedSessionFolder {
    /// Tell the apps that the folder shows the file `path_names` of desk again.
    pub(super) fn send_shown_again(&self, path_names: &[String]) {
        lock(&self.change_events).send_change(SessionMachineChange {
            path_names: path_names.to_vec(),
            change_kind: SessionMachineChangeKind::Created {
                entry_kind: FileEntryKind::RegularFile,
            },
        });
    }
}
