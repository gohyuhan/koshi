//! The edits that wait in a `SessionFolder` against a real desk router: which
//! state a refused save leaves, what each answer does to the files on both
//! machines, and which signals the folder sends.

mod common;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use koshi_daemon::session_folder::{
    build_waiting_edits, OutboxChange, OutboxEntryState, OutboxEntrySummary, SaveRefusalReason,
    SessionFolder, SessionFolderError, SessionFolderSignal, SessionMachineChange,
    SessionMachineChangeKind,
};
#[cfg(unix)]
use koshi_ipc::file_service::CreatedLinkTarget;
use koshi_ipc::file_service::{EntryTime, EntryTimes, FileEntryKind, WrittenRange};
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::router::{RouterRequestKind, RouterResult};
use koshi_ipc::session_folder::{
    ShownEdit, WaitingEdit, WaitingEditAnswer, WaitingEditOutcome, WaitingEditState,
};

use common::session_folder_desk::{
    lookup_subject_entry, make_subject_folder, path_names_of, start_session_folder_test_session,
    write_file, SessionFolderTestSession,
};
use common::{send_router_request, WAIT_DURATION};

/// The file on desk before the edit.
const DESK_BYTES: &[u8] = b"0123456789";

/// The same file with the edit: `XY` at offset 2, and `Z` past the old end.
const EDITED_BYTES: &[u8] = b"01XY456789Z";

/// What another person writes to the file on desk.
const CHANGED_DESK_BYTES: &[u8] = b"another person wrote this";

/// The state of an edit that desk refused for want of write access.
const REFUSED_STATE: OutboxEntryState = OutboxEntryState::Refused {
    refusal_reason: SaveRefusalReason::NoWriteAccess,
};

/// A session folder with one edit of `subject/report.txt`.
struct EditedFolder {
    test_session: SessionFolderTestSession,
    folder: Arc<SessionFolder>,
    signal_receiver: Receiver<SessionFolderSignal>,
    subject_folder: PathBuf,
    file_path: PathBuf,
    path_names: Vec<String>,
    file_entry_id: u64,
}

impl EditedFolder {
    /// Open the folder of a desk whose `report.txt` holds [`DESK_BYTES`], and
    /// write the edit into the folder. The folder holds the whole old file when
    /// `should_read_first`.
    fn open_with_edit(should_read_first: bool) -> Self {
        EditedFolder::open_with_edit_after(should_read_first, |_| {})
    }

    /// [`open_with_edit`](Self::open_with_edit) of a `report.txt` that
    /// `prepare_desk_file` takes before the folder opens.
    fn open_with_edit_after(should_read_first: bool, prepare_desk_file: fn(&Path)) -> Self {
        let test_session = start_session_folder_test_session();
        let (subject_folder, _) = make_subject_folder(&test_session);
        let file_path = subject_folder.join("report.txt");
        write_file(&file_path, DESK_BYTES);
        prepare_desk_file(&file_path);
        let folder = test_session.open_session_folder();
        let (signal_sender, signal_receiver) = mpsc::channel();
        folder.set_signal_listener(Arc::new(move |session_folder_signal| {
            let _ = signal_sender.send(session_folder_signal);
        }));
        let subject_entry_id = lookup_subject_entry(&folder, &subject_folder);
        let file_entry_id = folder
            .lookup_entry(subject_entry_id, "report.txt")
            .expect("the file looks up")
            .entry_id;
        if should_read_first {
            let mut read_bytes = Vec::new();
            folder
                .read_file_range(file_entry_id, 0, 100, &mut read_bytes)
                .expect("the file reads");
            assert_eq!(read_bytes, DESK_BYTES);
        }
        folder
            .write_file_range(file_entry_id, 2, b"XY")
            .expect("the edit is written");
        folder
            .write_file_range(file_entry_id, 10, b"Z")
            .expect("the edit is written");
        EditedFolder {
            test_session,
            folder: Arc::new(folder),
            signal_receiver,
            path_names: path_names_of(&file_path),
            subject_folder,
            file_path,
            file_entry_id,
        }
    }

    /// An edit that desk refused because another person changed the file.
    fn build_changed(should_read_first: bool) -> Self {
        let edited_folder = EditedFolder::open_with_edit(should_read_first);
        write_file(&edited_folder.file_path, CHANGED_DESK_BYTES);
        edited_folder.save_edit();
        edited_folder.wait_for_state(&OutboxEntryState::ChangedOnDesk);
        edited_folder
    }

    /// An edit of a file that is gone from desk with its folder.
    fn build_gone() -> Self {
        let edited_folder = EditedFolder::open_with_edit(true);
        std::fs::remove_dir_all(&edited_folder.subject_folder).expect("the folder goes");
        edited_folder.save_edit();
        edited_folder.wait_for_state(&OutboxEntryState::GoneFromDesk);
        edited_folder
    }

    /// An edit that desk refused with [`REFUSED_STATE`]. Desk refuses every
    /// save until [`take_saves_on_desk`](Self::take_saves_on_desk).
    fn build_refused() -> Self {
        EditedFolder::build_refused_after(|_| {})
    }

    /// [`build_refused`](Self::build_refused) of a `report.txt` that
    /// `prepare_desk_file` takes before the folder opens.
    fn build_refused_after(prepare_desk_file: fn(&Path)) -> Self {
        let edited_folder = EditedFolder::open_with_edit_after(true, prepare_desk_file);
        edited_folder.test_session.set_desk_refusing_saves(true);
        edited_folder.save_edit();
        edited_folder.wait_for_state(&REFUSED_STATE);
        edited_folder
    }

    fn take_saves_on_desk(&self) {
        self.test_session.set_desk_refusing_saves(false);
    }

    /// Save the edit the way an app does.
    fn save_edit(&self) {
        self.folder
            .sync_file(self.file_entry_id)
            .expect("the edit is saved");
    }

    /// Wait until the outbox holds what `is_expected` takes.
    fn wait_for_entries(&self, is_expected: impl Fn(&[OutboxEntrySummary]) -> bool) {
        let deadline = Instant::now() + WAIT_DURATION;
        loop {
            let outbox_entries = self.folder.list_outbox_entries();
            if is_expected(&outbox_entries) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the outbox holds {outbox_entries:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn wait_for_state(&self, expected_state: &OutboxEntryState) {
        self.wait_for_entries(|outbox_entries| {
            matches!(outbox_entries, [outbox_entry] if outbox_entry.outbox_state == *expected_state)
        });
    }

    fn wait_for_empty_outbox(&self) {
        self.wait_for_entries(<[OutboxEntrySummary]>::is_empty);
    }

    /// The one edit that waits, as a terminal of `laptop` takes it.
    fn get_waiting_edit(&self) -> WaitingEdit {
        let waiting_edits = build_waiting_edits(self.folder.list_outbox_entries(), "laptop");
        assert_eq!(waiting_edits.len(), 1, "{waiting_edits:?}");
        waiting_edits[0].clone()
    }

    /// Give `waiting_edit_answer` to the one edit that waits.
    fn answer(
        &self,
        waiting_edit_answer: &WaitingEditAnswer,
    ) -> Result<WaitingEditOutcome, SessionFolderError> {
        let waiting_edit = self.get_waiting_edit();
        self.folder.answer_waiting_edit(
            waiting_edit.entry_number,
            &self.path_names,
            waiting_edit.edit_revision,
            waiting_edit_answer,
            "laptop",
        )
    }

    fn assert_applied(&self, waiting_edit_answer: &WaitingEditAnswer) {
        let answer_result = self.answer(waiting_edit_answer);
        assert!(
            matches!(answer_result, Ok(WaitingEditOutcome::Applied)),
            "{answer_result:?} for {:?} with the cached blocks {:?}",
            self.folder.list_outbox_entries(),
            self.list_cached_block_headers()
        );
    }

    fn find_cache_path(&self) -> PathBuf {
        self.folder.state_folder_path().join("cache")
    }

    /// The header of each cached block: 4 length bytes, then JSON text.
    fn list_cached_block_headers(&self) -> Vec<String> {
        std::fs::read_dir(self.find_cache_path())
            .expect("the cache folder lists")
            .map(|folder_entry| {
                let block_file_path = folder_entry.expect("the block file lists").path();
                let file_bytes = std::fs::read(block_file_path).expect("the block file reads");
                let (length_bytes, header_and_payload) = file_bytes.split_at(4);
                let header_byte_count =
                    u32::from_be_bytes(length_bytes.try_into().expect("4 length bytes")) as usize;
                String::from_utf8_lossy(&header_and_payload[..header_byte_count]).into_owned()
            })
            .collect()
    }

    /// Run `run_while_unreadable` while the one cached block file does not open.
    fn run_with_unreadable_block(&self, run_while_unreadable: impl FnOnce()) {
        let block_file_path = std::fs::read_dir(self.find_cache_path())
            .expect("the cache folder lists")
            .next()
            .expect("the cache holds one block")
            .expect("the block file lists")
            .path();
        let moved_file_path = self.folder.state_folder_path().join("moved-block");
        std::fs::rename(&block_file_path, &moved_file_path).expect("the block file moves");
        std::fs::create_dir(&block_file_path).expect("a folder takes its place");
        run_while_unreadable();
        std::fs::remove_dir(&block_file_path).expect("the folder goes");
        std::fs::rename(&moved_file_path, &block_file_path).expect("the block file is back");
    }

    /// Assert that no answer left a file of its own in the state folder.
    fn assert_no_whole_edit_file(&self) {
        let whole_edits_path = self.folder.state_folder_path().join("whole-edits");
        let left_file_count = std::fs::read_dir(&whole_edits_path)
            .expect("the folder of the answers lists")
            .count();
        assert_eq!(left_file_count, 0);
    }

    fn read_desk_file(&self, file_name: &str) -> Vec<u8> {
        std::fs::read(self.subject_folder.join(file_name)).expect("the desk file reads")
    }
}

#[test]
fn a_saved_edit_reaches_desk_and_its_signals_name_the_file() {
    let edited_folder = EditedFolder::open_with_edit(false);
    edited_folder.save_edit();
    edited_folder.wait_for_empty_outbox();
    assert_eq!(edited_folder.read_desk_file("report.txt"), EDITED_BYTES);

    let deadline = Instant::now() + WAIT_DURATION;
    let mut outbox_changes = Vec::new();
    loop {
        match edited_folder
            .signal_receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("the folder says that desk saved the edit")
        {
            SessionFolderSignal::OutboxChanged { outbox_change } => {
                outbox_changes.push(outbox_change);
            }
            SessionFolderSignal::EditSaved { path_names } => {
                assert_eq!(path_names, edited_folder.path_names);
                break;
            }
            other_signal => panic!("the folder sent {other_signal:?}"),
        }
    }
    let Some(OutboxChange::EntriesChanged { outbox_entries }) = outbox_changes.first() else {
        panic!("the folder sent {outbox_changes:?}");
    };
    assert_eq!(outbox_entries.len(), 1);
    assert_eq!(outbox_entries[0].path_names, edited_folder.path_names);
    assert_eq!(
        outbox_changes.last(),
        Some(&OutboxChange::EntryRemoved {
            entry_number: outbox_entries[0].entry_number,
        })
    );
    edited_folder.folder.close();
}

#[test]
fn overwrite_replaces_the_changed_file_with_the_whole_edited_file() {
    let edited_folder = EditedFolder::build_changed(true);
    assert_eq!(
        edited_folder.get_waiting_edit().edit_state,
        WaitingEditState::ChangedOnServer {
            copy_file_name: "report (laptop).txt".to_string()
        }
    );
    assert_eq!(
        edited_folder.read_desk_file("report.txt"),
        CHANGED_DESK_BYTES
    );

    edited_folder.assert_applied(&WaitingEditAnswer::Overwrite);

    edited_folder.assert_no_whole_edit_file();
    edited_folder.wait_for_empty_outbox();
    assert_eq!(edited_folder.read_desk_file("report.txt"), EDITED_BYTES);
    edited_folder.folder.close();
}

#[test]
fn save_copy_leaves_the_changed_file_and_takes_the_next_free_name() {
    let edited_folder = EditedFolder::build_changed(true);
    write_file(
        &edited_folder.subject_folder.join("report (laptop).txt"),
        b"an earlier copy",
    );

    edited_folder.assert_applied(&WaitingEditAnswer::SaveCopy);

    edited_folder.wait_for_empty_outbox();
    assert_eq!(
        edited_folder.read_desk_file("report.txt"),
        CHANGED_DESK_BYTES
    );
    assert_eq!(
        edited_folder.read_desk_file("report (laptop).txt"),
        b"an earlier copy"
    );
    assert_eq!(
        edited_folder.read_desk_file("report (laptop 2).txt"),
        EDITED_BYTES
    );
    edited_folder.folder.close();
}

#[test]
fn an_edit_whose_other_bytes_are_held_nowhere_stays_and_changes_nothing_on_desk() {
    let edited_folder = EditedFolder::build_changed(false);
    for waiting_edit_answer in [WaitingEditAnswer::Overwrite, WaitingEditAnswer::SaveCopy] {
        let answer_result = edited_folder.answer(&waiting_edit_answer);
        assert!(
            matches!(answer_result, Err(SessionFolderError::EditIncomplete)),
            "{answer_result:?}"
        );
        edited_folder.assert_no_whole_edit_file();
    }
    edited_folder.wait_for_state(&OutboxEntryState::ChangedOnDesk);
    assert_eq!(
        edited_folder.read_desk_file("report.txt"),
        CHANGED_DESK_BYTES
    );
    assert!(!edited_folder
        .subject_folder
        .join("report (laptop).txt")
        .exists());
    edited_folder.folder.close();
}

#[cfg(unix)]
#[test]
fn an_answer_that_the_outbox_cannot_store_leaves_no_new_file_on_desk() {
    use std::os::unix::fs::PermissionsExt;

    for (edited_folder, waiting_edit_answer, created_file_name, waiting_state) in [
        (
            EditedFolder::build_changed(true),
            WaitingEditAnswer::SaveCopy,
            "report (laptop).txt",
            OutboxEntryState::ChangedOnDesk,
        ),
        (
            EditedFolder::build_gone(),
            WaitingEditAnswer::CreateAgain,
            "report.txt",
            OutboxEntryState::GoneFromDesk,
        ),
    ] {
        let outbox_path = edited_folder.folder.state_folder_path().join("outbox");
        let set_outbox_mode = |unix_mode| {
            std::fs::set_permissions(&outbox_path, std::fs::Permissions::from_mode(unix_mode))
                .expect("the mode of the outbox is set");
        };

        set_outbox_mode(0o500);
        let answer_result = edited_folder.answer(&waiting_edit_answer);
        set_outbox_mode(0o700);

        assert!(
            matches!(answer_result, Err(SessionFolderError::StateFolder(_))),
            "{answer_result:?}"
        );
        assert!(!edited_folder
            .subject_folder
            .join(created_file_name)
            .exists());
        edited_folder.wait_for_state(&waiting_state);
        edited_folder.assert_applied(&waiting_edit_answer);
        edited_folder.wait_for_empty_outbox();
        assert_eq!(
            edited_folder.read_desk_file(created_file_name),
            EDITED_BYTES
        );
        edited_folder.folder.close();
    }
}

#[test]
fn a_rename_ends_with_an_error_when_desk_cannot_be_reached_and_the_edit_stays() {
    let mut edited_folder = EditedFolder::open_with_edit(true);
    let subject_entry_id =
        lookup_subject_entry(&edited_folder.folder, &edited_folder.subject_folder);
    edited_folder.test_session.end_router();
    wait_for_signal(&edited_folder.signal_receiver, |session_folder_signal| {
        *session_folder_signal == SessionFolderSignal::ReachabilityChanged
    });
    let path_names = edited_folder.path_names.clone();
    let file_entry_id = edited_folder.file_entry_id;
    let folder = std::sync::Arc::new(edited_folder.folder);
    let (rename_sender, rename_receiver) = mpsc::channel();
    let renaming_folder = std::sync::Arc::clone(&folder);
    std::thread::spawn(move || {
        for _ in 0..2 {
            let rename_result =
                renaming_folder.rename_entry(file_entry_id, subject_entry_id, "renamed.txt", None);
            let _ = rename_sender.send(rename_result);
        }
    });

    for _ in 0..2 {
        let rename_result = rename_receiver
            .recv_timeout(WAIT_DURATION)
            .expect("the rename ends");
        assert!(
            matches!(
                rename_result,
                Err(SessionFolderError::EditIncomplete | SessionFolderError::Unreachable)
            ),
            "{rename_result:?}"
        );
    }
    let outbox_entries = folder.list_outbox_entries();
    assert_eq!(outbox_entries.len(), 1);
    assert_eq!(outbox_entries[0].path_names, path_names);
    assert_eq!(
        outbox_entries[0].outbox_state,
        OutboxEntryState::WaitingToSend
    );
    folder.close();
}

#[test]
fn create_again_brings_back_the_file_and_the_folder_that_held_it() {
    let edited_folder = EditedFolder::build_gone();
    assert_eq!(
        edited_folder.get_waiting_edit().edit_state,
        WaitingEditState::GoneFromServer
    );

    edited_folder.assert_applied(&WaitingEditAnswer::CreateAgain);

    edited_folder.wait_for_empty_outbox();
    assert_eq!(edited_folder.read_desk_file("report.txt"), EDITED_BYTES);
    edited_folder.folder.close();
}

#[test]
fn an_answer_about_a_file_that_came_back_or_went_away_asks_the_question_that_fits() {
    let gone_folder = EditedFolder::build_gone();
    std::fs::create_dir(&gone_folder.subject_folder).expect("the folder comes back");
    write_file(&gone_folder.file_path, CHANGED_DESK_BYTES);
    gone_folder.assert_applied(&WaitingEditAnswer::CreateAgain);
    gone_folder.wait_for_state(&OutboxEntryState::ChangedOnDesk);
    assert_eq!(gone_folder.read_desk_file("report.txt"), CHANGED_DESK_BYTES);
    gone_folder.folder.close();

    let changed_folder = EditedFolder::build_changed(true);
    std::fs::remove_file(&changed_folder.file_path).expect("the file goes");
    changed_folder.assert_applied(&WaitingEditAnswer::Overwrite);
    changed_folder.wait_for_state(&OutboxEntryState::GoneFromDesk);
    assert!(!changed_folder.file_path.exists());
    changed_folder.folder.close();
}

#[test]
fn an_answer_that_cannot_read_a_cached_block_now_works_when_it_is_given_again() {
    let edited_folder = EditedFolder::build_gone();

    edited_folder.run_with_unreadable_block(|| {
        let answer_result = edited_folder.answer(&WaitingEditAnswer::CreateAgain);
        assert!(
            matches!(answer_result, Err(SessionFolderError::StateFolder(_))),
            "{answer_result:?}"
        );
    });
    assert!(!edited_folder.subject_folder.exists());

    edited_folder.assert_applied(&WaitingEditAnswer::CreateAgain);
    edited_folder.wait_for_empty_outbox();
    assert_eq!(edited_folder.read_desk_file("report.txt"), EDITED_BYTES);
    edited_folder.folder.close();
}

#[test]
fn a_read_that_cannot_read_a_cached_block_takes_the_bytes_from_desk() {
    let edited_folder = EditedFolder::open_with_edit(true);

    edited_folder.run_with_unreadable_block(|| {
        let mut read_bytes = Vec::new();
        edited_folder
            .folder
            .read_file_range(edited_folder.file_entry_id, 0, 100, &mut read_bytes)
            .expect("the file reads");
        assert_eq!(read_bytes, EDITED_BYTES);
    });
    edited_folder.folder.close();
}

#[test]
fn keep_on_viewer_saves_the_whole_file_beside_an_older_one_and_ends_the_edit() {
    let edited_folder = EditedFolder::build_gone();
    let download_directory = tempfile::tempdir().expect("a download folder");
    write_file(
        &download_directory.path().join("report.txt"),
        b"an older download",
    );

    let answer_result = edited_folder.answer(&WaitingEditAnswer::KeepOnViewer {
        download_directory: download_directory.path().to_path_buf(),
    });

    let kept_path = download_directory.path().join("report (2).txt");
    match answer_result {
        Ok(WaitingEditOutcome::KeptOnViewer {
            kept_path: answered_path,
        }) => assert_eq!(answered_path, kept_path),
        other_result => panic!("the answer gave {other_result:?}"),
    }
    assert_eq!(
        std::fs::read(&kept_path).expect("the kept file reads"),
        EDITED_BYTES
    );
    assert_eq!(edited_folder.folder.list_outbox_entries(), Vec::new());
    assert!(!edited_folder.subject_folder.exists());
    edited_folder.folder.close();
}

#[test]
fn keep_on_viewer_saves_the_whole_file_of_an_edit_that_desk_refused() {
    let edited_folder = EditedFolder::build_refused();
    let download_directory = tempfile::tempdir().expect("a download folder");

    let answer_result = edited_folder.answer(&WaitingEditAnswer::KeepOnViewer {
        download_directory: download_directory.path().to_path_buf(),
    });

    let kept_path = download_directory.path().join("report.txt");
    match answer_result {
        Ok(WaitingEditOutcome::KeptOnViewer {
            kept_path: answered_path,
        }) => assert_eq!(answered_path, kept_path),
        other_result => panic!("the answer gave {other_result:?}"),
    }
    assert_eq!(
        std::fs::read(&kept_path).expect("the kept file reads"),
        EDITED_BYTES
    );
    assert_eq!(edited_folder.folder.list_outbox_entries(), Vec::new());
    assert_eq!(edited_folder.read_desk_file("report.txt"), DESK_BYTES);
    edited_folder.take_saves_on_desk();
    edited_folder.folder.close();
}

#[test]
fn an_edit_that_cannot_be_kept_on_the_viewer_stays_in_the_outbox() {
    let edited_folder = EditedFolder::build_refused();
    let earlier_entries = edited_folder.folder.list_outbox_entries();

    let answer_result = edited_folder.answer(&WaitingEditAnswer::KeepOnViewer {
        download_directory: edited_folder.file_path.clone(),
    });

    assert!(
        matches!(answer_result, Err(SessionFolderError::StateFolder(_))),
        "{answer_result:?}"
    );
    assert_eq!(edited_folder.folder.list_outbox_entries(), earlier_entries);
    edited_folder.take_saves_on_desk();
    edited_folder.folder.close();
}

#[test]
fn a_rename_onto_another_file_waits_until_desk_has_the_whole_edit() {
    let edited_folder = EditedFolder::open_with_edit(true);
    let target_file = edited_folder.subject_folder.join("target.txt");
    write_file(&target_file, b"the old target");
    let subject_entry_id =
        lookup_subject_entry(&edited_folder.folder, &edited_folder.subject_folder);
    let target_entry_id = edited_folder
        .folder
        .lookup_entry(subject_entry_id, "target.txt")
        .expect("the target looks up")
        .entry_id;
    edited_folder
        .folder
        .write_file_range(target_entry_id, 0, b"an edit that the rename replaces")
        .expect("the target edit is written");

    edited_folder
        .folder
        .rename_entry(
            edited_folder.file_entry_id,
            subject_entry_id,
            "target.txt",
            None,
        )
        .expect("the rename is taken");
    edited_folder
        .folder
        .sync_file(edited_folder.file_entry_id)
        .expect("the renamed file syncs");
    assert_eq!(
        edited_folder
            .folder
            .lookup_entry(subject_entry_id, "target.txt")
            .expect("the renamed file looks up")
            .entry_id,
        edited_folder.file_entry_id
    );

    assert_eq!(edited_folder.read_desk_file("target.txt"), EDITED_BYTES);
    assert!(!edited_folder.file_path.exists());
    assert_eq!(edited_folder.folder.list_outbox_entries(), Vec::new());
    edited_folder.folder.close();
}

#[test]
fn an_edit_that_desk_did_not_take_replaces_no_other_file() {
    let edited_folder = EditedFolder::build_changed(true);
    write_file(
        &edited_folder.subject_folder.join("target.txt"),
        b"the old target",
    );
    let subject_entry_id =
        lookup_subject_entry(&edited_folder.folder, &edited_folder.subject_folder);

    let rename_result = edited_folder.folder.rename_entry(
        edited_folder.file_entry_id,
        subject_entry_id,
        "target.txt",
        None,
    );

    assert!(
        matches!(rename_result, Err(SessionFolderError::EditIncomplete)),
        "{rename_result:?}"
    );
    assert_eq!(
        edited_folder.read_desk_file("target.txt"),
        b"the old target"
    );
    assert_eq!(
        edited_folder.read_desk_file("report.txt"),
        CHANGED_DESK_BYTES
    );
    edited_folder.wait_for_state(&OutboxEntryState::ChangedOnDesk);
    edited_folder.folder.close();
}

#[test]
fn a_mode_change_of_an_open_file_does_not_make_its_edit_a_conflict() {
    let edited_folder = EditedFolder::open_with_edit(true);
    edited_folder
        .folder
        .set_attributes(
            edited_folder.file_entry_id,
            Some(0o600),
            EntryTimes::default(),
            None,
        )
        .expect("the mode is set");

    edited_folder.save_edit();

    edited_folder.wait_for_empty_outbox();
    assert_eq!(edited_folder.read_desk_file("report.txt"), EDITED_BYTES);
    edited_folder.folder.close();
}

#[test]
fn a_mode_change_that_makes_a_file_writable_lets_its_refused_edit_through() {
    let edited_folder =
        EditedFolder::build_refused_after(|file_path| set_read_only(file_path, true));
    edited_folder.take_saves_on_desk();
    edited_folder
        .folder
        .set_attributes(
            edited_folder.file_entry_id,
            Some(0o644),
            EntryTimes::default(),
            None,
        )
        .expect("the mode is set");

    edited_folder.assert_applied(&WaitingEditAnswer::Send);

    edited_folder.wait_for_empty_outbox();
    assert_eq!(edited_folder.read_desk_file("report.txt"), EDITED_BYTES);
    edited_folder.folder.close();
}

#[test]
fn an_edit_of_a_read_only_file_reaches_desk_and_the_file_stays_read_only() {
    let edited_folder =
        EditedFolder::open_with_edit_after(true, |file_path| set_read_only(file_path, true));

    edited_folder.save_edit();

    edited_folder.wait_for_empty_outbox();
    assert_eq!(edited_folder.read_desk_file("report.txt"), EDITED_BYTES);
    let desk_permissions = std::fs::metadata(&edited_folder.file_path)
        .expect("the file has attributes")
        .permissions();
    assert!(desk_permissions.readonly());
    set_read_only(&edited_folder.file_path, false);
    edited_folder.folder.close();
}

#[test]
fn a_save_that_desk_undid_is_no_change_of_another_person() {
    let edited_folder =
        EditedFolder::open_with_edit_after(true, |file_path| set_read_only(file_path, true));
    let folder = &edited_folder.folder;
    let no_space_state = OutboxEntryState::Refused {
        refusal_reason: SaveRefusalReason::NoSpace,
    };
    folder
        .truncate_file(edited_folder.file_entry_id, 1 << 60)
        .expect("the file is made longer than desk has space for");
    edited_folder.save_edit();
    edited_folder.wait_for_state(&no_space_state);
    edited_folder.assert_applied(&WaitingEditAnswer::Send);
    edited_folder.wait_for_state(&no_space_state);
    assert_eq!(edited_folder.read_desk_file("report.txt"), DESK_BYTES);

    folder
        .truncate_file(edited_folder.file_entry_id, EDITED_BYTES.len() as u64)
        .expect("the file is made short again");
    edited_folder.save_edit();

    edited_folder.wait_for_empty_outbox();
    assert_eq!(edited_folder.read_desk_file("report.txt"), EDITED_BYTES);
    set_read_only(&edited_folder.file_path, false);
    folder.close();
}

#[cfg(unix)]
#[test]
fn a_new_read_only_file_reaches_desk_with_its_bytes_and_its_mode() {
    let edited_folder = EditedFolder::open_with_edit(false);
    let folder = &edited_folder.folder;
    let subject_entry_id = lookup_subject_entry(folder, &edited_folder.subject_folder);
    for (file_name, created_mode, later_mode) in [
        ("object", 0o444, None),
        ("private", 0o400, None),
        ("changed", 0o644, Some(0o444)),
    ] {
        let entry_id = folder
            .create_file(subject_entry_id, file_name, created_mode)
            .expect("the file is made")
            .entry_id;
        folder
            .write_file_range(entry_id, 0, b"the bytes of an object")
            .expect("the bytes are written");
        if let Some(later_mode) = later_mode {
            folder
                .set_attributes(entry_id, Some(later_mode), EntryTimes::default(), None)
                .expect("the mode is set");
        }
        folder
            .confirm_file_sync(entry_id)
            .expect("the file is saved");
        edited_folder.wait_for_empty_outbox();
        let desk_path = edited_folder.subject_folder.join(file_name);
        assert_eq!(
            read_unix_mode(&desk_path),
            later_mode.unwrap_or(created_mode)
        );
        assert_eq!(
            edited_folder.read_desk_file(file_name),
            b"the bytes of an object"
        );
    }
    folder.close();
}

#[test]
fn a_file_whose_edit_desk_refused_keeps_its_name_and_its_folder_can_move() {
    let edited_folder = EditedFolder::build_refused();
    let folder = &edited_folder.folder;
    let subject_entry_id = lookup_subject_entry(folder, &edited_folder.subject_folder);

    let rename_result = folder.rename_entry(
        edited_folder.file_entry_id,
        subject_entry_id,
        "renamed.txt",
        None,
    );

    assert!(
        matches!(
            rename_result,
            Err(SessionFolderError::SaveRefused {
                refusal_reason: SaveRefusalReason::NoWriteAccess
            })
        ),
        "{rename_result:?}"
    );
    assert_eq!(edited_folder.read_desk_file("report.txt"), DESK_BYTES);
    edited_folder.wait_for_state(&REFUSED_STATE);

    let home_folder = edited_folder.test_session.server_home_directory.path();
    let home_entry_id = lookup_subject_entry(folder, home_folder);
    folder
        .rename_entry(subject_entry_id, home_entry_id, "moved", None)
        .expect("the folder moves with its edit");
    let moved_file_path = home_folder.join("moved/report.txt");
    assert_eq!(
        std::fs::read(&moved_file_path).expect("the moved file reads"),
        DESK_BYTES
    );
    let outbox_entries = folder.list_outbox_entries();
    assert_eq!(outbox_entries.len(), 1);
    assert_eq!(
        outbox_entries[0].path_names,
        path_names_of(&moved_file_path)
    );
    assert_eq!(outbox_entries[0].outbox_state, REFUSED_STATE);

    folder
        .delete_entry(edited_folder.file_entry_id, None)
        .expect("the file goes with its edit");
    assert!(!moved_file_path.exists());
    assert_eq!(folder.list_outbox_entries(), Vec::new());
    edited_folder.take_saves_on_desk();
    folder.close();
}

#[test]
fn an_app_that_syncs_a_file_hears_that_desk_refused_the_last_save_and_the_new_save_is_sent() {
    let edited_folder = EditedFolder::build_refused();
    let folder = &edited_folder.folder;
    folder
        .sync_file(edited_folder.file_entry_id)
        .expect("a close reports no refusal");
    edited_folder.wait_for_state(&REFUSED_STATE);
    folder
        .write_file_range(edited_folder.file_entry_id, 0, b"W")
        .expect("the app writes again");
    edited_folder.take_saves_on_desk();

    let sync_result = folder.confirm_file_sync(edited_folder.file_entry_id);

    assert!(
        matches!(
            sync_result,
            Err(SessionFolderError::SaveRefused {
                refusal_reason: SaveRefusalReason::NoWriteAccess
            })
        ),
        "{sync_result:?}"
    );
    edited_folder.wait_for_empty_outbox();
    assert_eq!(edited_folder.read_desk_file("report.txt"), b"W1XY456789Z");
    folder
        .confirm_file_sync(edited_folder.file_entry_id)
        .expect("no refusal stands");
    folder.close();
}

#[test]
fn a_mode_change_does_not_hide_the_change_of_another_person() {
    let edited_folder = EditedFolder::open_with_edit(true);
    write_file(&edited_folder.file_path, CHANGED_DESK_BYTES);
    edited_folder
        .folder
        .set_attributes(
            edited_folder.file_entry_id,
            Some(0o600),
            EntryTimes::default(),
            None,
        )
        .expect("the mode is set");

    edited_folder.save_edit();

    edited_folder.wait_for_state(&OutboxEntryState::ChangedOnDesk);
    assert_eq!(
        edited_folder.read_desk_file("report.txt"),
        CHANGED_DESK_BYTES
    );
    edited_folder.folder.close();
}

/// The entry times that hold the modification time `unix_nanoseconds` alone.
fn modified_at(unix_nanoseconds: i64) -> EntryTimes {
    EntryTimes {
        accessed_time: None,
        modified_time: Some(EntryTime::UnixNanoseconds(unix_nanoseconds)),
    }
}

/// The modification time of `path` on desk. A link is not followed.
fn read_modified_time(path: &Path) -> std::time::SystemTime {
    std::fs::symlink_metadata(path)
        .expect("the entry has attributes")
        .modified()
        .expect("the entry has a modification time")
}

/// A modification time in 2020 with nanoseconds, and the same time as a
/// `SystemTime`.
const OLD_TIME_UNIX_NS: i64 = 1_600_000_000_123_456_700;

fn old_time() -> std::time::SystemTime {
    std::time::UNIX_EPOCH + Duration::from_nanos(OLD_TIME_UNIX_NS as u64)
}

#[test]
fn the_time_that_an_app_gives_an_open_file_reaches_desk_with_its_bytes() {
    let edited_folder = EditedFolder::open_with_edit(true);
    let folder = &edited_folder.folder;
    let shown_attributes = folder
        .set_attributes(
            edited_folder.file_entry_id,
            None,
            modified_at(OLD_TIME_UNIX_NS),
            None,
        )
        .expect("the time is set");
    assert_eq!(shown_attributes.modified_time_unix_ns, OLD_TIME_UNIX_NS);
    assert_ne!(read_modified_time(&edited_folder.file_path), old_time());

    edited_folder.save_edit();

    edited_folder.wait_for_empty_outbox();
    assert_eq!(edited_folder.read_desk_file("report.txt"), EDITED_BYTES);
    assert_eq!(read_modified_time(&edited_folder.file_path), old_time());
    folder.close();
}

#[test]
fn a_write_after_a_time_change_gives_the_file_a_new_time() {
    let edited_folder = EditedFolder::open_with_edit(true);
    let folder = &edited_folder.folder;
    let file_entry_id = edited_folder.file_entry_id;
    folder
        .set_attributes(file_entry_id, None, modified_at(OLD_TIME_UNIX_NS), None)
        .expect("the time is set");
    folder
        .write_file_range(file_entry_id, 0, b"W")
        .expect("the app writes");

    edited_folder.save_edit();

    edited_folder.wait_for_empty_outbox();
    assert_eq!(edited_folder.read_desk_file("report.txt"), b"W1XY456789Z");
    let desk_time = read_modified_time(&edited_folder.file_path);
    assert!(desk_time > old_time() + Duration::from_secs(24 * 60 * 60));
    folder.close();
}

#[test]
fn a_time_change_alone_reaches_desk_and_asks_no_question() {
    let edited_folder = EditedFolder::open_with_edit(true);
    let folder = &edited_folder.folder;
    edited_folder.save_edit();
    edited_folder.wait_for_empty_outbox();
    let subject_entry_id = lookup_subject_entry(folder, &edited_folder.subject_folder);
    let new_file_id = folder
        .create_file(subject_entry_id, "empty.txt", 0o644)
        .expect("the file is made")
        .entry_id;
    let new_folder_id = folder
        .create_folder(subject_entry_id, "folder", 0o755)
        .expect("the folder is made")
        .entry_id;
    for entry_id in [edited_folder.file_entry_id, new_file_id, new_folder_id] {
        let shown_attributes = folder
            .set_attributes(entry_id, None, modified_at(OLD_TIME_UNIX_NS), None)
            .expect("the time is set");
        // The lowest bit of the time that a folder shows is a mark.
        assert_eq!(
            shown_attributes.modified_time_unix_ns & !1,
            OLD_TIME_UNIX_NS
        );
    }
    folder.sync_file(new_file_id).expect("the file is saved");

    edited_folder.wait_for_empty_outbox();
    for entry_name in ["report.txt", "empty.txt", "folder"] {
        let desk_path = edited_folder.subject_folder.join(entry_name);
        assert_eq!(read_modified_time(&desk_path), old_time(), "{entry_name}");
    }
    assert_eq!(edited_folder.read_desk_file("report.txt"), EDITED_BYTES);
    folder.close();
}

#[cfg(unix)]
#[test]
fn a_time_change_of_a_link_leaves_the_time_of_its_target() {
    let edited_folder = EditedFolder::open_with_edit(false);
    let folder = &edited_folder.folder;
    let subject_entry_id = lookup_subject_entry(folder, &edited_folder.subject_folder);
    let target_time = read_modified_time(&edited_folder.file_path);
    let link_id = folder
        .create_link(
            subject_entry_id,
            "latest",
            &CreatedLinkTarget::Relative {
                target_names: vec!["report.txt".to_string()],
            },
        )
        .expect("the link is made")
        .entry_id;
    folder
        .set_attributes(link_id, None, modified_at(OLD_TIME_UNIX_NS), None)
        .expect("the time is set");
    let link_path = edited_folder.subject_folder.join("latest");
    assert_eq!(read_modified_time(&link_path), old_time());
    assert_eq!(read_modified_time(&edited_folder.file_path), target_time);
    folder.close();
}

#[test]
fn a_time_change_does_not_hide_the_change_of_another_person() {
    let edited_folder = EditedFolder::open_with_edit(true);
    write_file(&edited_folder.file_path, CHANGED_DESK_BYTES);
    edited_folder
        .folder
        .set_attributes(
            edited_folder.file_entry_id,
            None,
            modified_at(OLD_TIME_UNIX_NS),
            None,
        )
        .expect("the time is set");

    edited_folder.save_edit();

    edited_folder.wait_for_state(&OutboxEntryState::ChangedOnDesk);
    assert_eq!(
        edited_folder.read_desk_file("report.txt"),
        CHANGED_DESK_BYTES
    );
    edited_folder.folder.close();
}

#[test]
fn a_file_that_is_being_sent_can_be_deleted() {
    let edited_folder = EditedFolder::open_with_edit(true);
    edited_folder.save_edit();
    edited_folder
        .folder
        .delete_entry(edited_folder.file_entry_id, None)
        .expect("the delete is taken");
    assert!(!edited_folder.file_path.exists());
    assert_eq!(edited_folder.folder.list_outbox_entries(), Vec::new());
    edited_folder.folder.close();
}

#[test]
fn show_gives_the_changed_parts_and_discard_removes_the_edit_alone() {
    let edited_folder = EditedFolder::build_changed(true);
    match edited_folder.answer(&WaitingEditAnswer::Show) {
        Ok(WaitingEditOutcome::Shown(shown_edit)) => assert_eq!(
            shown_edit,
            ShownEdit {
                path_names: edited_folder.path_names.clone(),
                file_length_bytes: 11,
                first_written_ranges: vec![
                    WrittenRange {
                        start_offset_byte_count: 2,
                        byte_count: 2,
                    },
                    WrittenRange {
                        start_offset_byte_count: 10,
                        byte_count: 1,
                    },
                ],
                written_range_count: 2,
            }
        ),
        other_result => panic!("the answer gave {other_result:?}"),
    }
    edited_folder.wait_for_state(&OutboxEntryState::ChangedOnDesk);

    edited_folder.assert_applied(&WaitingEditAnswer::Discard);

    assert_eq!(edited_folder.folder.list_outbox_entries(), Vec::new());
    assert_eq!(
        edited_folder.read_desk_file("report.txt"),
        CHANGED_DESK_BYTES
    );
    edited_folder.folder.close();
}

/// Take the changes that `edited_folder` gives to the thread that raises the
/// change events, until the folder closes.
fn receive_changes(edited_folder: &EditedFolder) -> Receiver<SessionMachineChange> {
    let (change_sender, change_receiver) = mpsc::channel();
    let folder = Arc::clone(&edited_folder.folder);
    std::thread::spawn(move || {
        while let Some(change) = folder.wait_for_next_change() {
            let _ = change_sender.send(change);
        }
    });
    change_receiver
}

/// Wait for one change for each of `expected_changes`, a path and what changed
/// there, in that order. Skips the changes outside the home of the edited
/// file's machine, a change that repeats the one before it, a removal, and a
/// change of the attributes of an entry that is not in the folder of the edited
/// file. Desk reports the last one at any time after an entry of a folder comes
/// or goes.
fn assert_next_changes(
    edited_folder: &EditedFolder,
    change_receiver: &Receiver<SessionMachineChange>,
    expected_changes: &[(&Path, SessionMachineChangeKind)],
) {
    let home_path_names = path_names_of(edited_folder.test_session.server_home_directory.path());
    let subject_path_names = path_names_of(&edited_folder.subject_folder);
    let mut previous_change: Option<SessionMachineChange> = None;
    for (changed_path, change_kind) in expected_changes {
        let change = loop {
            let change = change_receiver
                .recv_timeout(WAIT_DURATION)
                .expect("the folder sends the change");
            let is_in_subject_folder = change.path_names.starts_with(&subject_path_names)
                && change.path_names != subject_path_names;
            let is_attributes_change_elsewhere = change.change_kind
                == SessionMachineChangeKind::AttributesChanged
                && !is_in_subject_folder;
            if change.path_names.starts_with(&home_path_names)
                && change.path_names != home_path_names
                && previous_change.as_ref() != Some(&change)
                && !is_attributes_change_elsewhere
                && !matches!(change.change_kind, SessionMachineChangeKind::Removed { .. })
            {
                break change;
            }
        };
        previous_change = Some(change.clone());
        assert_eq!(
            change,
            SessionMachineChange {
                path_names: path_names_of(changed_path),
                change_kind: change_kind.clone(),
            }
        );
    }
}

#[test]
fn an_edit_that_ends_with_no_save_of_its_file_tells_the_apps_to_read_the_file_again() {
    let discarded_edit = EditedFolder::build_changed(true);
    let change_receiver = receive_changes(&discarded_edit);
    discarded_edit.assert_applied(&WaitingEditAnswer::Discard);
    assert_next_changes(
        &discarded_edit,
        &change_receiver,
        &[(
            &discarded_edit.file_path,
            SessionMachineChangeKind::ContentChanged,
        )],
    );
    discarded_edit.folder.close();

    let copied_edit = EditedFolder::build_changed(true);
    let change_receiver = receive_changes(&copied_edit);
    copied_edit.assert_applied(&WaitingEditAnswer::SaveCopy);
    assert_next_changes(
        &copied_edit,
        &change_receiver,
        &[
            (
                &copied_edit.subject_folder.join("report (laptop).txt"),
                SessionMachineChangeKind::Created {
                    entry_kind: FileEntryKind::RegularFile,
                },
            ),
            (
                &copied_edit.file_path,
                SessionMachineChangeKind::ContentChanged,
            ),
        ],
    );
    copied_edit.folder.close();
}

#[test]
fn a_file_that_create_again_brings_back_is_new_to_the_apps_with_its_folder() {
    let edited_folder = EditedFolder::build_gone();
    let change_receiver = receive_changes(&edited_folder);
    edited_folder.assert_applied(&WaitingEditAnswer::CreateAgain);
    assert_next_changes(
        &edited_folder,
        &change_receiver,
        &[
            (
                &edited_folder.subject_folder,
                SessionMachineChangeKind::Created {
                    entry_kind: FileEntryKind::Directory,
                },
            ),
            (
                &edited_folder.file_path,
                SessionMachineChangeKind::Created {
                    entry_kind: FileEntryKind::RegularFile,
                },
            ),
        ],
    );
    edited_folder.folder.close();
}

#[test]
fn an_answer_that_the_state_does_not_offer_changes_nothing() {
    let changed_folder = EditedFolder::build_changed(true);
    let gone_folder = EditedFolder::build_gone();
    let keep_answer = WaitingEditAnswer::KeepOnViewer {
        download_directory: PathBuf::from("/koshi-test-no-such-folder"),
    };
    for (edited_folder, waiting_edit_answer) in [
        (&changed_folder, WaitingEditAnswer::Send),
        (&changed_folder, WaitingEditAnswer::CreateAgain),
        (&changed_folder, keep_answer),
        (&gone_folder, WaitingEditAnswer::Send),
        (&gone_folder, WaitingEditAnswer::Overwrite),
        (&gone_folder, WaitingEditAnswer::SaveCopy),
    ] {
        let earlier_entries = edited_folder.folder.list_outbox_entries();
        let answer_result = edited_folder.answer(&waiting_edit_answer);
        assert!(
            matches!(answer_result, Err(SessionFolderError::AnswerNotOffered)),
            "{waiting_edit_answer:?}: {answer_result:?}"
        );
        assert_eq!(edited_folder.folder.list_outbox_entries(), earlier_entries);
    }
    changed_folder.folder.close();
    gone_folder.folder.close();
}

#[test]
fn an_answer_that_names_another_edit_or_file_changes_nothing() {
    let edited_folder = EditedFolder::build_changed(true);
    let WaitingEdit {
        entry_number,
        edit_revision,
        ..
    } = edited_folder.get_waiting_edit();
    let answer = |answered_number, answered_path_names: &[String]| {
        edited_folder.folder.answer_waiting_edit(
            answered_number,
            answered_path_names,
            edit_revision,
            &WaitingEditAnswer::Discard,
            "laptop",
        )
    };

    let ended_answer = answer(entry_number + 1, &edited_folder.path_names);
    assert!(
        matches!(ended_answer, Ok(WaitingEditOutcome::AnsweredElsewhere)),
        "{ended_answer:?}"
    );
    let other_file_answer = answer(entry_number, &["other.txt".to_string()]);
    assert!(
        matches!(
            other_file_answer,
            Err(SessionFolderError::OutboxEntryNotFound)
        ),
        "{other_file_answer:?}"
    );

    edited_folder.wait_for_state(&OutboxEntryState::ChangedOnDesk);
    edited_folder.folder.close();
}

#[test]
fn an_edit_that_an_app_writes_again_waits_for_the_app_to_save() {
    let edited_folder = EditedFolder::build_changed(true);
    edited_folder
        .folder
        .write_file_range(edited_folder.file_entry_id, 0, b"W")
        .expect("the app writes again");
    for waiting_edit_answer in [
        WaitingEditAnswer::Overwrite,
        WaitingEditAnswer::SaveCopy,
        WaitingEditAnswer::Discard,
    ] {
        let answer_result = edited_folder.answer(&waiting_edit_answer);
        assert!(
            matches!(answer_result, Err(SessionFolderError::EditInUse)),
            "{answer_result:?}"
        );
    }
    assert_eq!(
        edited_folder.read_desk_file("report.txt"),
        CHANGED_DESK_BYTES
    );

    edited_folder.save_edit();
    edited_folder.wait_for_state(&OutboxEntryState::ChangedOnDesk);
    edited_folder.assert_applied(&WaitingEditAnswer::Overwrite);
    edited_folder.wait_for_empty_outbox();
    assert_eq!(edited_folder.read_desk_file("report.txt"), b"W1XY456789Z");
    edited_folder.folder.close();
}

/// Set whether the file at `file_path` is read-only.
fn set_read_only(file_path: &Path, is_read_only: bool) {
    let mut permissions = std::fs::metadata(file_path)
        .expect("the file has attributes")
        .permissions();
    permissions.set_readonly(is_read_only);
    std::fs::set_permissions(file_path, permissions).expect("the permissions are set");
}

#[test]
fn an_answer_about_an_older_save_deletes_and_sends_nothing() {
    let edited_folder = EditedFolder::build_changed(true);
    let answered_edit = edited_folder.get_waiting_edit();
    edited_folder
        .folder
        .write_file_range(edited_folder.file_entry_id, 0, b"NEW")
        .expect("the newer edit is written");
    edited_folder.save_edit();
    edited_folder.wait_for_state(&OutboxEntryState::ChangedOnDesk);
    let newer_edit = edited_folder.get_waiting_edit();
    assert_eq!(newer_edit.entry_number, answered_edit.entry_number);
    assert_ne!(newer_edit.edit_revision, answered_edit.edit_revision);
    let download_directory = tempfile::tempdir().expect("a download folder");

    for waiting_edit_answer in [
        WaitingEditAnswer::Discard,
        WaitingEditAnswer::Send,
        WaitingEditAnswer::Show,
        WaitingEditAnswer::Overwrite,
        WaitingEditAnswer::SaveCopy,
        WaitingEditAnswer::CreateAgain,
        WaitingEditAnswer::KeepOnViewer {
            download_directory: download_directory.path().to_path_buf(),
        },
    ] {
        let answer_result = edited_folder.folder.answer_waiting_edit(
            answered_edit.entry_number,
            &edited_folder.path_names,
            answered_edit.edit_revision,
            &waiting_edit_answer,
            "laptop",
        );
        assert!(
            matches!(answer_result, Err(SessionFolderError::EditChanged)),
            "{waiting_edit_answer:?}: {answer_result:?}"
        );
    }
    assert_eq!(edited_folder.get_waiting_edit(), newer_edit);
    assert_eq!(
        edited_folder.read_desk_file("report.txt"),
        CHANGED_DESK_BYTES
    );

    edited_folder.assert_applied(&WaitingEditAnswer::Overwrite);
    edited_folder.wait_for_empty_outbox();
    assert_eq!(edited_folder.read_desk_file("report.txt"), b"NEWY456789Z");
    edited_folder.folder.close();
}

#[test]
fn an_edit_whose_folder_was_unmounted_still_saves_a_whole_copy() {
    let edited_folder = EditedFolder::build_changed(true);
    edited_folder.folder.unmount().expect("the folder unmounts");
    let EditedFolder {
        test_session,
        folder,
        subject_folder,
        path_names,
        ..
    } = edited_folder;
    drop(folder);

    let folder = test_session.open_session_folder();
    let waiting_edit = build_waiting_edits(folder.list_outbox_entries(), "laptop")[0].clone();
    let answer_result = folder.answer_waiting_edit(
        waiting_edit.entry_number,
        &path_names,
        waiting_edit.edit_revision,
        &WaitingEditAnswer::SaveCopy,
        "laptop",
    );

    assert!(
        matches!(answer_result, Ok(WaitingEditOutcome::Applied)),
        "{answer_result:?}"
    );
    let deadline = Instant::now() + WAIT_DURATION;
    while !folder.list_outbox_entries().is_empty() {
        assert!(Instant::now() < deadline, "the copy reaches desk");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(
        std::fs::read(subject_folder.join("report (laptop).txt")).expect("the copy reads"),
        EDITED_BYTES
    );
    folder.close();
}

/// Set the permission bits of `path`.
#[cfg(unix)]
fn set_unix_mode(path: &Path, unix_mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(unix_mode))
        .expect("the mode is set");
}

/// The permission bits of `path`.
#[cfg(unix)]
fn read_unix_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .expect("the entry has attributes")
        .permissions()
        .mode()
        & 0o7777
}

#[cfg(unix)]
#[test]
fn a_saved_copy_gives_no_one_more_access_than_the_first_file_and_the_file_on_desk() {
    for (prepare_desk_file, changed_unix_mode, copy_unix_mode) in [
        (
            (|file_path| set_unix_mode(file_path, 0o600)) as fn(&Path),
            0o644,
            0o600,
        ),
        (|file_path| set_unix_mode(file_path, 0o644), 0o600, 0o600),
        (|file_path| set_unix_mode(file_path, 0o755), 0o755, 0o755),
    ] {
        let edited_folder = EditedFolder::open_with_edit_after(true, prepare_desk_file);
        write_file(&edited_folder.file_path, CHANGED_DESK_BYTES);
        set_unix_mode(&edited_folder.file_path, changed_unix_mode);
        edited_folder.save_edit();
        edited_folder.wait_for_state(&OutboxEntryState::ChangedOnDesk);

        edited_folder.assert_applied(&WaitingEditAnswer::SaveCopy);

        edited_folder.wait_for_empty_outbox();
        assert_eq!(
            edited_folder.read_desk_file("report (laptop).txt"),
            EDITED_BYTES
        );
        assert_eq!(
            read_unix_mode(&edited_folder.subject_folder.join("report (laptop).txt")),
            copy_unix_mode
        );
        edited_folder.folder.close();
    }
}

#[cfg(unix)]
#[test]
fn a_file_created_again_has_its_first_mode_in_a_folder_of_the_owner_alone() {
    for (prepare_desk_file, unix_mode) in [
        (
            (|file_path| set_unix_mode(file_path, 0o600)) as fn(&Path),
            0o600,
        ),
        (|file_path| set_unix_mode(file_path, 0o755), 0o755),
    ] {
        let edited_folder = EditedFolder::open_with_edit_after(true, prepare_desk_file);
        std::fs::remove_dir_all(&edited_folder.subject_folder).expect("the folder goes");
        edited_folder.save_edit();
        edited_folder.wait_for_state(&OutboxEntryState::GoneFromDesk);

        edited_folder.assert_applied(&WaitingEditAnswer::CreateAgain);

        edited_folder.wait_for_empty_outbox();
        assert_eq!(edited_folder.read_desk_file("report.txt"), EDITED_BYTES);
        assert_eq!(read_unix_mode(&edited_folder.file_path), unix_mode);
        assert_eq!(read_unix_mode(&edited_folder.subject_folder), 0o700);
        edited_folder.folder.close();
    }
}

#[cfg(unix)]
#[test]
fn an_edit_kept_on_this_machine_is_readable_by_its_owner_alone() {
    let edited_folder = EditedFolder::build_gone();
    let download_directory = tempfile::tempdir().expect("a download folder");
    let answer_result = edited_folder.answer(&WaitingEditAnswer::KeepOnViewer {
        download_directory: download_directory.path().to_path_buf(),
    });
    assert!(
        matches!(answer_result, Ok(WaitingEditOutcome::KeptOnViewer { .. })),
        "{answer_result:?}"
    );
    assert_eq!(
        read_unix_mode(&download_directory.path().join("report.txt")),
        0o600
    );
    edited_folder.folder.close();
}

/// Take the signals of `signal_receiver` until `is_awaited` takes one.
fn wait_for_signal(
    signal_receiver: &Receiver<SessionFolderSignal>,
    is_awaited: impl Fn(&SessionFolderSignal) -> bool,
) {
    let deadline = Instant::now() + WAIT_DURATION;
    while !is_awaited(
        &signal_receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("the awaited signal arrives"),
    ) {}
}

#[test]
fn a_revoked_grant_signals_with_no_app_call_and_keeps_the_edit() {
    let mut edited_folder = EditedFolder::build_changed(true);
    let revoke_answer = send_router_request(
        &mut edited_folder.test_session.router_connection,
        RouterRequestKind::RevokeToken {
            identity: "viewer".to_string(),
            scope: None,
        },
    );
    assert_eq!(
        revoke_answer,
        RouterResult::Revoked(vec![TokenScope::HostWide])
    );

    wait_for_signal(&edited_folder.signal_receiver, |session_folder_signal| {
        *session_folder_signal == SessionFolderSignal::GrantRefused
    });

    assert!(edited_folder.folder.has_refused_grant());
    edited_folder.wait_for_state(&OutboxEntryState::ChangedOnDesk);
    edited_folder.folder.close();
}

#[test]
fn a_desk_that_ends_signals_that_it_is_unreachable_with_no_app_call() {
    let mut edited_folder = EditedFolder::build_changed(true);
    assert!(edited_folder.folder.is_server_reachable());
    edited_folder.test_session.end_router();

    wait_for_signal(&edited_folder.signal_receiver, |session_folder_signal| {
        *session_folder_signal == SessionFolderSignal::ReachabilityChanged
    });

    assert!(!edited_folder.folder.is_server_reachable());
    edited_folder.folder.close();
}
