//! A `SessionFolder` whose link to a real desk router goes down and comes back:
//! what the viewer shows and takes in that time, and what desk holds after it.

mod common;

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use koshi_daemon::session_folder::{
    build_waiting_edits, OutboxEntryState, SessionFolder, SessionFolderError, SessionFolderSignal,
    SessionMachineChange, SessionMachineChangeKind,
};
use koshi_ipc::file_service::{
    EntryTime, EntryTimes, FileEntryKind, FileServiceRefusal, MAX_SMALL_FILE_BYTE_COUNT,
};
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::router::{RouterRequestKind, RouterResult};
use koshi_ipc::session_folder::{
    SentWaitingEdit, WaitingEditAnswer, WaitingEditOutcome, WaitingEditState,
};

use common::link_relay::{start_link_relay, LinkRelay};
use common::session_folder_desk::{
    lookup_subject_entry, make_subject_folder, path_names_of, sorted_entry_names,
    start_session_folder_test_session, write_file, SessionFolderTestSession,
};
use common::{send_router_request, WAIT_DURATION};

/// `notes.md` on desk before the link goes down.
const DESK_BYTES: &[u8] = b"0123456789";

/// The content of a file that is one byte too large for the read-ahead of small
/// files, so the viewer holds none of it before an app reads it.
static UNREAD_BYTES: [u8; MAX_SMALL_FILE_BYTE_COUNT as usize + 1] =
    [b'u'; MAX_SMALL_FILE_BYTE_COUNT as usize + 1];

/// The most time that one call may take while the link is down.
const OFFLINE_CALL_LIMIT: Duration = Duration::from_secs(1);

/// A session folder on a desk whose `subject` folder holds `notes.md` and
/// `other.md`. The viewer listed the folder and read both files.
struct OfflineDesk {
    test_session: SessionFolderTestSession,
    link_relay: LinkRelay,
    folder: Arc<SessionFolder>,
    signal_receiver: Receiver<SessionFolderSignal>,
    subject_folder: PathBuf,
    subject_entry_id: u64,
}

/// Open the session folder of `test_session`. Hands back its signals too.
fn open_folder(
    test_session: &SessionFolderTestSession,
) -> (Arc<SessionFolder>, Receiver<SessionFolderSignal>) {
    let folder = test_session.open_session_folder();
    let (signal_sender, signal_receiver) = mpsc::channel();
    folder.set_signal_listener(Arc::new(move |session_folder_signal| {
        let _ = signal_sender.send(session_folder_signal);
    }));
    (Arc::new(folder), signal_receiver)
}

impl OfflineDesk {
    fn open() -> Self {
        OfflineDesk::open_with(&[], Duration::ZERO)
    }

    /// [`open`](Self::open) with `unread_files` on desk too, which the viewer
    /// lists and does not read, and with a link that passes each byte after
    /// `one_way_delay`.
    fn open_with(unread_files: &[(&str, &[u8])], one_way_delay: Duration) -> Self {
        let mut test_session = start_session_folder_test_session();
        let (subject_folder, _) = make_subject_folder(&test_session);
        for (entry_name, content_bytes) in unread_files {
            write_file(&subject_folder.join(entry_name), content_bytes);
        }
        write_file(&subject_folder.join("notes.md"), DESK_BYTES);
        write_file(&subject_folder.join("other.md"), b"other");
        let link_relay = start_link_relay(test_session.listener_address, one_way_delay);
        test_session.listener_address = link_relay.relay_address;
        let (folder, signal_receiver) = open_folder(&test_session);
        let subject_entry_id = lookup_subject_entry(&folder, &subject_folder);
        let offline_desk = OfflineDesk {
            test_session,
            link_relay,
            folder,
            signal_receiver,
            subject_folder,
            subject_entry_id,
        };
        assert_eq!(offline_desk.list_names().len(), 2 + unread_files.len());
        assert_eq!(offline_desk.read_shown("notes.md"), DESK_BYTES);
        assert_eq!(offline_desk.read_shown("other.md"), b"other");
        offline_desk
    }

    /// The names that the folder shows.
    fn list_names(&self) -> Vec<String> {
        sorted_entry_names(
            &self
                .folder
                .list_folder(self.subject_entry_id)
                .expect("the folder lists"),
        )
    }

    fn lookup(&self, entry_name: &str) -> u64 {
        self.folder
            .lookup_entry(self.subject_entry_id, entry_name)
            .unwrap_or_else(|lookup_error| panic!("{entry_name}: {lookup_error}"))
            .entry_id
    }

    /// The bytes that the folder shows for `entry_name`.
    fn read_shown(&self, entry_name: &str) -> Vec<u8> {
        let mut read_bytes = Vec::new();
        self.folder
            .read_file_range(self.lookup(entry_name), 0, 1000, &mut read_bytes)
            .expect("the file reads");
        read_bytes
    }

    /// Create `entry_name` with `content_bytes` and save it, as an app does.
    fn create(&self, entry_name: &str, content_bytes: &[u8]) {
        let entry_id = self
            .folder
            .create_file(self.subject_entry_id, entry_name, 0o640)
            .expect("the file is created")
            .entry_id;
        self.folder
            .write_file_range(entry_id, 0, content_bytes)
            .expect("the file is written");
        self.folder.sync_file(entry_id).expect("the file is saved");
    }

    /// Add `added_bytes` at the end of `entry_name` and save it.
    fn append(&self, entry_name: &str, added_bytes: &[u8]) {
        let entry_id = self.lookup(entry_name);
        let file_length_bytes = self
            .folder
            .read_entry_attributes(entry_id)
            .expect("the attributes read")
            .file_length_bytes;
        self.folder
            .write_file_range(entry_id, file_length_bytes, added_bytes)
            .expect("the file is written");
        self.folder.sync_file(entry_id).expect("the file is saved");
    }

    fn rename(&self, from_entry_name: &str, to_entry_name: &str) {
        self.folder
            .rename_entry(
                self.lookup(from_entry_name),
                self.subject_entry_id,
                to_entry_name,
                None,
            )
            .unwrap_or_else(|rename_error| panic!("{from_entry_name}: {rename_error}"));
    }

    fn delete(&self, entry_name: &str) {
        self.folder
            .delete_entry(self.lookup(entry_name), None)
            .expect("the file is deleted");
    }

    /// The files of the `subject` folder on desk with their bytes, by name.
    fn read_desk(&self) -> Vec<(String, Vec<u8>)> {
        let mut desk_files: Vec<_> = std::fs::read_dir(&self.subject_folder)
            .expect("desk lists its folder")
            .map(|folder_entry| {
                let folder_entry = folder_entry.expect("the entry lists");
                (
                    folder_entry.file_name().into_string().expect("a text name"),
                    std::fs::read(folder_entry.path()).expect("desk reads the file"),
                )
            })
            .collect();
        desk_files.sort();
        desk_files
    }

    /// Check that desk holds exactly `expected_files`, sorted by name.
    fn assert_desk_holds(&self, expected_files: &[(&str, &[u8])]) {
        let expected_files: Vec<_> = expected_files
            .iter()
            .map(|(entry_name, content_bytes)| (entry_name.to_string(), content_bytes.to_vec()))
            .collect();
        assert_eq!(self.read_desk(), expected_files);
    }

    /// The states of the changes that desk does not have, by file name.
    fn list_waiting_states(&self) -> Vec<(String, OutboxEntryState)> {
        self.folder
            .list_outbox_entries()
            .into_iter()
            .map(|outbox_entry| {
                (
                    outbox_entry
                        .path_names
                        .last()
                        .cloned()
                        .expect("a file name"),
                    outbox_entry.outbox_state,
                )
            })
            .collect()
    }

    fn wait_for_states(&self, expected_states: &[(&str, OutboxEntryState)]) {
        let expected_states: Vec<_> = expected_states
            .iter()
            .map(|(entry_name, outbox_state)| (entry_name.to_string(), outbox_state.clone()))
            .collect();
        let wait_start = Instant::now();
        while self.list_waiting_states() != expected_states {
            assert!(
                wait_start.elapsed() < WAIT_DURATION,
                "{:?}",
                self.folder.list_outbox_entries()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Bring the link up, and wait until desk has every change.
    fn reconnect_and_send_all(&self) {
        self.link_relay.bring_link_up();
        self.wait_for_states(&[]);
    }
}

/// Run `folder_call`, which must end inside [`OFFLINE_CALL_LIMIT`].
fn run_offline_call<Answer>(call_name: &str, folder_call: impl FnOnce() -> Answer) -> Answer {
    let call_start = Instant::now();
    let answer = folder_call();
    let elapsed = call_start.elapsed();
    assert!(elapsed < OFFLINE_CALL_LIMIT, "{call_name} took {elapsed:?}");
    answer
}

/// The most time that the first change may take after the link went silent, on a
/// busy machine. A change that waits for the answer of desk takes 10 seconds.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const SILENT_CHANGE_LIMIT: Duration = Duration::from_secs(5);

/// One way an app changes `notes.md`, and the files of desk after it.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct AppChange {
    change_name: &'static str,
    run: fn(&OfflineDesk),
    desk_files: &'static [(&'static str, &'static [u8])],
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl OfflineDesk {
    fn set_mode(&self, entry_name: &str) {
        self.folder
            .set_attributes(
                self.lookup(entry_name),
                Some(0o600),
                EntryTimes::default(),
                None,
            )
            .expect("the mode is set");
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
const APP_CHANGES: &[AppChange] = &[
    AppChange {
        change_name: "append",
        run: |desk| desk.append("notes.md", b"!"),
        desk_files: &[("notes.md", b"0123456789!"), ("other.md", b"other")],
    },
    AppChange {
        change_name: "save by rename",
        run: |desk| {
            desk.create("notes.md.tmp", b"new notes");
            desk.rename("notes.md.tmp", "notes.md");
        },
        desk_files: &[("notes.md", b"new notes"), ("other.md", b"other")],
    },
    AppChange {
        change_name: "vim :wq",
        run: |desk| {
            desk.rename("notes.md", "notes.md~");
            desk.create("notes.md", b"new notes");
            desk.set_mode("notes.md");
            desk.delete("notes.md~");
        },
        desk_files: &[("notes.md", b"new notes"), ("other.md", b"other")],
    },
    AppChange {
        change_name: "sed -i",
        run: |desk| {
            desk.create("sedAb12", b"new notes");
            desk.set_mode("sedAb12");
            desk.rename("sedAb12", "notes.md");
        },
        desk_files: &[("notes.md", b"new notes"), ("other.md", b"other")],
    },
    AppChange {
        change_name: "new file",
        run: |desk| desk.create("new.md", b"new"),
        desk_files: &[
            ("new.md", b"new"),
            ("notes.md", DESK_BYTES),
            ("other.md", b"other"),
        ],
    },
    AppChange {
        change_name: "scratch file",
        run: |desk| {
            desk.create("scratch", b"scratch");
            desk.delete("scratch");
        },
        desk_files: &[("notes.md", DESK_BYTES), ("other.md", b"other")],
    },
    AppChange {
        change_name: "two renames",
        run: |desk| {
            desk.rename("notes.md", "moved.md");
            desk.rename("moved.md", "last.md");
        },
        desk_files: &[("last.md", DESK_BYTES), ("other.md", b"other")],
    },
    AppChange {
        change_name: "delete and make again",
        run: |desk| {
            desk.delete("notes.md");
            desk.create("notes.md", b"again");
        },
        desk_files: &[("notes.md", b"again"), ("other.md", b"other")],
    },
    AppChange {
        change_name: "delete",
        run: |desk| desk.delete("notes.md"),
        desk_files: &[("other.md", b"other")],
    },
    AppChange {
        change_name: "chmod",
        run: |desk| desk.set_mode("notes.md"),
        desk_files: &[("notes.md", DESK_BYTES), ("other.md", b"other")],
    },
];

/// The files of desk after `app_change`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn desk_files_after(app_change: &AppChange) -> Vec<(String, Vec<u8>)> {
    app_change
        .desk_files
        .iter()
        .map(|(entry_name, content_bytes)| (entry_name.to_string(), content_bytes.to_vec()))
        .collect()
}

/// Run `check` for each change of an app at once, each on a desk of its own.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn check_every_app_change(check: impl Fn(&AppChange, &OfflineDesk) + Sync) {
    let check = &check;
    thread::scope(|scope| {
        for app_change in APP_CHANGES {
            scope.spawn(move || {
                let desk = OfflineDesk::open();
                check(app_change, &desk);
                desk.folder.close();
            });
        }
    });
}

/// Run `app_change`, which must end inside [`SILENT_CHANGE_LIMIT`].
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_silent_change(app_change: &AppChange, desk: &OfflineDesk) {
    let change_start = Instant::now();
    (app_change.run)(desk);
    let elapsed = change_start.elapsed();
    assert!(
        elapsed < SILENT_CHANGE_LIMIT,
        "{} took {elapsed:?}",
        app_change.change_name
    );
}

/// The link passes no byte and closes no connection. Each change of an app ends
/// inside [`SILENT_CHANGE_LIMIT`], however long the link was silent before it, and desk has
/// it once after the link returns.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn each_change_ends_soon_on_a_silent_link_and_reaches_desk_once() {
    for silent_milliseconds in [500, 3_000, 8_000, 15_000] {
        check_every_app_change(|app_change, desk| {
            desk.link_relay.drop_every_byte();
            thread::sleep(Duration::from_millis(silent_milliseconds));
            run_silent_change(app_change, desk);
            desk.link_relay.restore_every_byte();
            desk.wait_for_states(&[]);
            assert_eq!(
                desk.read_desk(),
                desk_files_after(app_change),
                "{} after {silent_milliseconds} ms",
                app_change.change_name
            );
        });
    }
}

/// Desk gets each change and its answers do not arrive. The change ends inside 3
/// seconds, and desk does not make it a second time after the link returns.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_change_that_desk_took_before_the_link_went_silent_is_made_once() {
    check_every_app_change(|app_change, desk| {
        desk.link_relay.hold_client_bytes();
        run_silent_change(app_change, desk);
        desk.link_relay.cut_every_connection();
        desk.link_relay.release_client_bytes();
        desk.wait_for_states(&[]);
        assert_eq!(
            desk.read_desk(),
            desk_files_after(app_change),
            "{}",
            app_change.change_name
        );
    });
}

/// After the first call found the link silent, a call that only desk can
/// answer ends at once.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_call_that_needs_desk_ends_at_once_after_the_link_went_silent() {
    let desk = OfflineDesk::open();
    desk.link_relay.drop_every_byte();
    desk.delete("other.md");

    run_offline_call("new folder", || {
        let folder_error = desk
            .folder
            .create_folder(desk.subject_entry_id, "made", 0o750)
            .expect_err("desk is away");
        assert!(
            matches!(folder_error, SessionFolderError::Unreachable),
            "{folder_error:?}"
        );
    });
    desk.folder.close();
}

/// A link with a long round trip, and a link that waits between calls, stay up:
/// the viewer keeps its one connection.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_slow_link_that_answers_keeps_its_connection() {
    for one_way_delay in [Duration::from_millis(90), Duration::from_millis(1000)] {
        let desk = OfflineDesk::open_with(&[("unread.bin", &UNREAD_BYTES)], one_way_delay);
        thread::sleep(Duration::from_secs(3));
        desk.set_mode("notes.md");
        desk.rename("other.md", "moved.md");
        desk.delete("moved.md");
        assert_eq!(desk.list_waiting_states(), []);
        assert_eq!(desk.link_relay.count_relayed_connections(), 1);
        desk.folder.close();
    }
}

#[test]
fn files_read_before_open_list_and_save_at_once_while_the_link_is_down() {
    let desk = OfflineDesk::open();
    desk.link_relay.take_link_down();

    run_offline_call("list", || {
        assert_eq!(desk.list_names(), ["notes.md", "other.md"]);
    });
    run_offline_call("read", || {
        assert_eq!(desk.read_shown("notes.md"), DESK_BYTES);
    });
    run_offline_call("open", || {
        desk.folder
            .open_file(desk.lookup("notes.md"), true)
            .expect("the file opens");
    });
    run_offline_call("append", || desk.append("notes.md", b"AB"));
    run_offline_call("second append", || desk.append("notes.md", b"C"));
    run_offline_call("create", || desk.create("new.md", b"new"));
    run_offline_call("read back", || {
        assert_eq!(desk.read_shown("notes.md"), b"0123456789ABC");
        assert_eq!(desk.read_shown("new.md"), b"new");
        assert_eq!(desk.list_names(), ["new.md", "notes.md", "other.md"]);
    });
    desk.assert_desk_holds(&[("notes.md", DESK_BYTES), ("other.md", b"other")]);

    desk.reconnect_and_send_all();

    desk.assert_desk_holds(&[
        ("new.md", b"new"),
        ("notes.md", b"0123456789ABC"),
        ("other.md", b"other"),
    ]);
    assert_eq!(desk.list_names(), ["new.md", "notes.md", "other.md"]);
    desk.folder.close();
}

#[test]
fn a_save_by_rename_while_the_link_is_down_reaches_desk_as_one_new_file_content() {
    let desk = OfflineDesk::open();
    desk.link_relay.take_link_down();

    desk.create("notes.md.tmp", b"new notes");
    desk.rename("notes.md.tmp", "notes.md");
    desk.rename("other.md", "other.md~");
    desk.create("other.md", b"new other");
    desk.delete("other.md~");
    assert_eq!(desk.list_names(), ["notes.md", "other.md"]);
    assert_eq!(desk.read_shown("notes.md"), b"new notes");
    assert_eq!(desk.read_shown("other.md"), b"new other");

    desk.reconnect_and_send_all();

    desk.assert_desk_holds(&[("notes.md", b"new notes"), ("other.md", b"new other")]);
    assert_eq!(desk.list_names(), ["notes.md", "other.md"]);
    assert_eq!(desk.read_shown("notes.md"), b"new notes");
    desk.folder.close();
}

#[test]
fn files_that_swap_their_names_while_the_link_is_down_swap_them_on_desk() {
    let desk = OfflineDesk::open();
    desk.link_relay.take_link_down();

    desk.rename("notes.md", "swap.md");
    desk.rename("other.md", "notes.md");
    desk.rename("swap.md", "other.md");
    assert_eq!(desk.read_shown("notes.md"), b"other");
    assert_eq!(desk.read_shown("other.md"), DESK_BYTES);

    desk.reconnect_and_send_all();

    desk.assert_desk_holds(&[("notes.md", b"other"), ("other.md", DESK_BYTES)]);
    desk.folder.close();
}

#[test]
fn an_old_name_that_gets_another_file_while_the_link_is_down_gets_it_on_desk() {
    for is_renamed_onto in [true, false] {
        let desk = OfflineDesk::open();
        desk.link_relay.take_link_down();

        desk.rename("notes.md", "notes.md~");
        if is_renamed_onto {
            desk.rename("other.md", "notes.md");
        } else {
            desk.create("notes.md", b"other");
            desk.delete("other.md");
        }
        desk.reconnect_and_send_all();

        desk.assert_desk_holds(&[("notes.md", b"other"), ("notes.md~", DESK_BYTES)]);
        desk.folder.close();
    }
}

#[cfg(unix)]
#[test]
fn a_file_renamed_while_the_link_is_down_is_the_same_file_on_desk_after_it() {
    use std::os::unix::fs::MetadataExt;
    let desk = OfflineDesk::open();
    let read_inode = |entry_name| {
        std::fs::metadata(desk.subject_folder.join(entry_name))
            .expect("desk reads the file")
            .ino()
    };
    let inode_before = read_inode("notes.md");
    desk.link_relay.take_link_down();

    desk.rename("notes.md", "moved.md");
    desk.append("moved.md", b"!");
    desk.reconnect_and_send_all();

    desk.assert_desk_holds(&[("moved.md", b"0123456789!"), ("other.md", b"other")]);
    assert_eq!(read_inode("moved.md"), inode_before);
    desk.folder.close();
}

#[test]
fn a_file_deleted_while_the_link_is_down_is_deleted_on_desk_unless_it_changed_there() {
    let desk = OfflineDesk::open();
    desk.link_relay.take_link_down();
    run_offline_call("delete", || {
        desk.delete("notes.md");
        desk.delete("other.md");
    });
    assert_eq!(desk.list_names(), Vec::<String>::new());
    write_file(&desk.subject_folder.join("other.md"), b"changed on desk");
    let changed_folder = Arc::clone(&desk.folder);
    let (change_sender, change_receiver) = mpsc::channel();
    thread::spawn(move || {
        while let Some(change) = changed_folder.wait_for_next_change() {
            if change_sender.send(change).is_err() {
                return;
            }
        }
    });

    desk.reconnect_and_send_all();

    desk.assert_desk_holds(&[("other.md", b"changed on desk")]);
    let deletion_refused = desk
        .signal_receiver
        .try_iter()
        .find_map(|session_folder_signal| match session_folder_signal {
            SessionFolderSignal::DeletionRefused {
                path_names,
                reason_text,
            } => Some((path_names, reason_text)),
            _ => None,
        });
    assert_eq!(
        deletion_refused,
        Some((
            path_names_of(&desk.subject_folder.join("other.md")),
            "it changed there".to_string()
        ))
    );
    assert_eq!(desk.list_names(), ["other.md"]);
    assert_eq!(desk.read_shown("other.md"), b"changed on desk");
    let shown_again = SessionMachineChange {
        path_names: path_names_of(&desk.subject_folder.join("other.md")),
        change_kind: SessionMachineChangeKind::Created {
            entry_kind: FileEntryKind::RegularFile,
        },
    };
    while change_receiver
        .recv_timeout(WAIT_DURATION)
        .expect("the apps hear that the file is back")
        != shown_again
    {}
    desk.folder.close();
}

#[test]
fn a_change_on_desk_while_the_link_is_down_asks_the_question_and_loses_no_edit() {
    let desk = OfflineDesk::open();
    desk.link_relay.take_link_down();
    desk.append("notes.md", b"mine");
    desk.append("other.md", b"mine");
    desk.create("new.md", b"my new file");
    write_file(&desk.subject_folder.join("notes.md"), b"theirs");
    std::fs::remove_file(desk.subject_folder.join("other.md")).expect("the file goes");
    write_file(&desk.subject_folder.join("new.md"), b"their new file");

    desk.link_relay.bring_link_up();

    desk.wait_for_states(&[
        ("notes.md", OutboxEntryState::ChangedOnDesk),
        ("other.md", OutboxEntryState::GoneFromDesk),
        ("new.md", OutboxEntryState::ChangedOnDesk),
    ]);
    desk.assert_desk_holds(&[("new.md", b"their new file"), ("notes.md", b"theirs")]);
    assert_eq!(desk.read_shown("notes.md"), b"0123456789mine");
    assert_eq!(desk.read_shown("new.md"), b"my new file");
    let kept_edit_length_bytes = desk
        .folder
        .list_outbox_entries()
        .into_iter()
        .find(|outbox_entry| outbox_entry.outbox_state == OutboxEntryState::GoneFromDesk)
        .map(|outbox_entry| outbox_entry.file_length_bytes);
    assert_eq!(kept_edit_length_bytes, Some(9));
    desk.folder.close();
}

/// Give `waiting_edit_answer` to the change of `entry_name` that waits, as a
/// terminal of `laptop`.
fn answer_change(desk: &OfflineDesk, entry_name: &str, waiting_edit_answer: &WaitingEditAnswer) {
    let waiting_edit = build_waiting_edits(desk.folder.list_outbox_entries(), "laptop")
        .into_iter()
        .find(|waiting_edit| {
            waiting_edit
                .path_names
                .last()
                .is_some_and(|name| name == entry_name)
        })
        .expect("a change of the file waits");
    let outcome = desk
        .folder
        .answer_waiting_edit(
            waiting_edit.entry_number,
            &waiting_edit.path_names,
            waiting_edit.edit_revision,
            waiting_edit_answer,
            "laptop",
        )
        .expect("the answer is taken");
    assert!(
        matches!(outcome, WaitingEditOutcome::Applied),
        "{outcome:?}"
    );
}

#[test]
fn an_answer_about_a_new_file_whose_name_desk_got_too_keeps_the_chosen_bytes() {
    let mine: &[u8] = b"my new file";
    let theirs: &[u8] = b"theirs";
    for (waiting_edit_answer, new_files) in [
        (WaitingEditAnswer::Overwrite, vec![("new.md", mine)]),
        (
            WaitingEditAnswer::SaveCopy,
            vec![("new (laptop).md", mine), ("new.md", theirs)],
        ),
        (WaitingEditAnswer::Discard, vec![("new.md", theirs)]),
    ] {
        let desk = OfflineDesk::open();
        desk.link_relay.take_link_down();
        desk.create("new.md", mine);
        write_file(&desk.subject_folder.join("new.md"), theirs);
        desk.link_relay.bring_link_up();
        desk.wait_for_states(&[("new.md", OutboxEntryState::ChangedOnDesk)]);

        answer_change(&desk, "new.md", &waiting_edit_answer);
        desk.wait_for_states(&[]);

        let mut desk_files = new_files.clone();
        desk_files.extend([("notes.md", DESK_BYTES), ("other.md", b"other")]);
        desk.assert_desk_holds(&desk_files);
        for (entry_name, content_bytes) in new_files {
            assert_eq!(desk.read_shown(entry_name), content_bytes);
        }
        desk.folder.close();
    }
}

#[test]
fn an_answer_about_a_renamed_file_whose_name_desk_got_too_decides_both_names() {
    let theirs: &[u8] = b"theirs";
    for (waiting_edit_answer, desk_files) in [
        (
            WaitingEditAnswer::Overwrite,
            vec![("moved.md", DESK_BYTES), ("other.md", b"other")],
        ),
        (
            WaitingEditAnswer::SaveCopy,
            vec![
                ("moved (laptop).md", DESK_BYTES),
                ("moved.md", theirs),
                ("other.md", b"other"),
            ],
        ),
        (
            WaitingEditAnswer::Discard,
            vec![
                ("moved.md", theirs),
                ("notes.md", DESK_BYTES),
                ("other.md", b"other"),
            ],
        ),
    ] {
        let desk = OfflineDesk::open();
        desk.link_relay.take_link_down();
        desk.rename("notes.md", "moved.md");
        write_file(&desk.subject_folder.join("moved.md"), theirs);
        desk.link_relay.bring_link_up();
        desk.wait_for_states(&[
            ("moved.md", OutboxEntryState::ChangedOnDesk),
            ("notes.md", OutboxEntryState::WaitingToSend),
        ]);

        answer_change(&desk, "moved.md", &waiting_edit_answer);
        desk.wait_for_states(&[]);

        desk.assert_desk_holds(&desk_files);
        for (entry_name, content_bytes) in desk_files {
            assert_eq!(desk.read_shown(entry_name), content_bytes);
        }
        desk.folder.close();
    }
}

#[test]
fn a_renamed_file_that_changed_or_went_on_desk_keeps_every_byte() {
    let theirs: &[u8] = b"theirs";
    for (is_edited, new_desk_bytes, moved_states, moved_bytes) in [
        (false, Some(theirs), vec![], theirs),
        (
            true,
            Some(theirs),
            vec![("moved.md", OutboxEntryState::ChangedOnDesk)],
            theirs,
        ),
        (false, None, vec![], DESK_BYTES),
        (true, None, vec![], b"0123456789AB"),
    ] {
        let desk = OfflineDesk::open();
        desk.link_relay.take_link_down();
        desk.rename("notes.md", "moved.md");
        if is_edited {
            desk.append("moved.md", b"AB");
        }
        let desk_path = desk.subject_folder.join("notes.md");
        match new_desk_bytes {
            Some(new_desk_bytes) => write_file(&desk_path, new_desk_bytes),
            None => std::fs::remove_file(&desk_path).expect("the file goes"),
        }

        desk.link_relay.bring_link_up();
        desk.wait_for_states(&moved_states);

        desk.assert_desk_holds(&[("moved.md", moved_bytes), ("other.md", b"other")]);
        if is_edited {
            assert_eq!(desk.read_shown("moved.md"), b"0123456789AB");
        }
        desk.folder.close();
    }
}

/// Put another file with `content_bytes` at the path of `entry_name` on desk.
fn replace_desk_file(desk: &OfflineDesk, entry_name: &str, content_bytes: &[u8]) {
    let new_file_path = desk.subject_folder.join("replacement");
    write_file(&new_file_path, content_bytes);
    std::fs::rename(&new_file_path, desk.subject_folder.join(entry_name))
        .expect("the new file takes the name");
}

#[test]
fn a_rename_while_the_link_is_down_leaves_a_file_that_replaced_the_source_on_desk() {
    let theirs: &[u8] = b"theirs";
    for (is_edited, moved_bytes) in [(false, DESK_BYTES), (true, b"0123456789AB")] {
        let desk = OfflineDesk::open();
        desk.link_relay.take_link_down();
        desk.rename("notes.md", "moved.md");
        if is_edited {
            desk.append("moved.md", b"AB");
        }
        replace_desk_file(&desk, "notes.md", theirs);

        desk.reconnect_and_send_all();

        desk.assert_desk_holds(&[
            ("moved.md", moved_bytes),
            ("notes.md", theirs),
            ("other.md", b"other"),
        ]);
        assert_eq!(desk.list_names(), ["moved.md", "notes.md", "other.md"]);
        assert_eq!(desk.read_shown("notes.md"), theirs);
        desk.folder.close();
    }
}

#[test]
fn a_time_set_while_the_link_is_down_asks_when_another_file_took_the_name_on_desk() {
    let desk = OfflineDesk::open();
    let entry_id = desk.lookup("notes.md");
    desk.link_relay.take_link_down();
    desk.folder
        .set_attributes(
            entry_id,
            None,
            EntryTimes {
                accessed_time: None,
                modified_time: Some(EntryTime::UnixNanoseconds(1_600_000_000_000_000_000)),
            },
            None,
        )
        .expect("the time is set");
    replace_desk_file(&desk, "notes.md", b"theirs");
    let read_desk_time = || {
        std::fs::metadata(desk.subject_folder.join("notes.md"))
            .and_then(|metadata| metadata.modified())
            .expect("desk reads the time")
    };
    let desk_time_before = read_desk_time();

    desk.link_relay.bring_link_up();
    desk.wait_for_states(&[("notes.md", OutboxEntryState::ChangedOnDesk)]);

    assert_eq!(read_desk_time(), desk_time_before);
    desk.assert_desk_holds(&[("notes.md", b"theirs"), ("other.md", b"other")]);
    desk.folder.close();
}

#[test]
fn a_new_file_whose_folder_went_on_desk_comes_back_with_its_folder() {
    let desk = OfflineDesk::open();
    desk.link_relay.take_link_down();
    desk.create("new.md", b"new");
    std::fs::remove_dir_all(&desk.subject_folder).expect("the folder goes");
    desk.link_relay.bring_link_up();
    desk.wait_for_states(&[("new.md", OutboxEntryState::GoneFromDesk)]);

    answer_change(&desk, "new.md", &WaitingEditAnswer::CreateAgain);
    desk.wait_for_states(&[]);

    desk.assert_desk_holds(&[("new.md", b"new")]);
    desk.folder.close();
}

#[test]
fn a_folder_with_a_change_that_waits_for_an_answer_is_renamed_with_it_and_not_deleted() {
    for (waiting_edit_answer, moved_bytes, is_notes_kept) in [
        (WaitingEditAnswer::Overwrite, DESK_BYTES, false),
        (WaitingEditAnswer::Discard, &b"theirs"[..], true),
    ] {
        let desk = OfflineDesk::open();
        desk.link_relay.take_link_down();
        desk.rename("notes.md", "moved.md");
        write_file(&desk.subject_folder.join("moved.md"), b"theirs");
        desk.link_relay.bring_link_up();
        let waiting_states = [
            ("moved.md", OutboxEntryState::ChangedOnDesk),
            ("notes.md", OutboxEntryState::WaitingToSend),
        ];
        desk.wait_for_states(&waiting_states);
        let parent_entry_id = desk
            .folder
            .parent_entry_id(desk.subject_entry_id)
            .expect("the folder has a parent");

        let delete_result = desk.folder.delete_entry(desk.subject_entry_id, None);
        assert!(
            matches!(
                delete_result,
                Err(SessionFolderError::Refused(FileServiceRefusal::NotEmpty))
            ),
            "{delete_result:?}"
        );
        desk.folder
            .rename_entry(desk.subject_entry_id, parent_entry_id, "subject-2", None)
            .expect("the folder is renamed");
        desk.wait_for_states(&waiting_states);
        answer_change(&desk, "moved.md", &waiting_edit_answer);
        desk.wait_for_states(&[]);

        let renamed_folder = desk.subject_folder.with_file_name("subject-2");
        assert_eq!(
            std::fs::read(renamed_folder.join("moved.md")).expect("desk reads the file"),
            moved_bytes
        );
        assert_eq!(
            std::fs::read(renamed_folder.join("notes.md")).ok(),
            is_notes_kept.then(|| DESK_BYTES.to_vec())
        );
        desk.folder.close();
    }
}

#[test]
fn a_folder_with_a_new_file_that_desk_does_not_have_is_not_deleted() {
    let mut desk = OfflineDesk::open();
    let folder_entry_id = desk
        .folder
        .create_folder(desk.subject_entry_id, "inner", 0o755)
        .expect("the folder is created")
        .entry_id;
    desk.folder
        .list_folder(folder_entry_id)
        .expect("the folder lists");
    desk.link_relay.take_link_down();
    desk.folder
        .create_file(folder_entry_id, "new.md", 0o640)
        .expect("the file is created");
    desk.folder.close();
    (desk.folder, desk.signal_receiver) = open_folder(&desk.test_session);
    desk.link_relay.bring_link_up();
    let waiting_states = [("new.md", OutboxEntryState::NeedsChoice)];
    desk.wait_for_states(&waiting_states);

    let delete_result = desk.folder.delete_entry(desk.lookup("inner"), None);

    assert!(
        matches!(
            delete_result,
            Err(SessionFolderError::Refused(FileServiceRefusal::NotEmpty))
        ),
        "{delete_result:?}"
    );
    assert!(desk.subject_folder.join("inner").exists());
    desk.wait_for_states(&waiting_states);
    desk.folder.close();
}

#[test]
fn a_folder_is_deleted_after_desk_has_the_deletions_in_it() {
    let desk = OfflineDesk::open();
    let folder_path = desk.subject_folder.join("inner");
    let folder_entry_id = desk
        .folder
        .create_folder(desk.subject_entry_id, "inner", 0o755)
        .expect("the folder is created")
        .entry_id;
    let created_file = desk
        .folder
        .create_file(folder_entry_id, "file.md", 0o640)
        .expect("the file is created");
    assert_eq!(
        sorted_entry_names(
            &desk
                .folder
                .list_folder(folder_entry_id)
                .expect("the folder lists")
        ),
        ["file.md"]
    );
    desk.link_relay.take_link_down();
    desk.folder
        .delete_entry(created_file.entry_id, None)
        .expect("the file is deleted");
    assert!(folder_path.join("file.md").exists());

    desk.link_relay.bring_link_up();
    let wait_start = Instant::now();
    while let Err(delete_error) = desk.folder.delete_entry(folder_entry_id, None) {
        assert!(
            matches!(
                delete_error,
                SessionFolderError::Unreachable | SessionFolderError::EditIncomplete
            ) && wait_start.elapsed() < WAIT_DURATION,
            "{delete_error}"
        );
        thread::sleep(Duration::from_millis(10));
    }

    assert!(!folder_path.exists());
    assert_eq!(desk.list_waiting_states(), []);
    desk.folder.close();
}

#[test]
fn a_deletion_that_waits_after_a_new_start_asks_and_takes_either_answer() {
    for (waiting_edit_answer, is_kept) in [
        (WaitingEditAnswer::Send, false),
        (WaitingEditAnswer::Discard, true),
    ] {
        let mut desk = OfflineDesk::open();
        desk.link_relay.take_link_down();
        desk.delete("notes.md");
        desk.folder.close();
        (desk.folder, desk.signal_receiver) = open_folder(&desk.test_session);
        desk.link_relay.bring_link_up();
        assert_eq!(
            build_waiting_edits(desk.folder.list_outbox_entries(), "laptop")
                .into_iter()
                .map(|waiting_edit| waiting_edit.edit_state)
                .collect::<Vec<_>>(),
            [WaitingEditState::DeletionNeedsChoice]
        );
        assert_eq!(desk.list_names(), ["other.md"]);

        answer_change(&desk, "notes.md", &waiting_edit_answer);
        desk.wait_for_states(&[]);

        assert_eq!(desk.subject_folder.join("notes.md").exists(), is_kept);
        let shown_names = desk.list_names();
        assert_eq!(shown_names.contains(&"notes.md".to_string()), is_kept);
        desk.folder.close();
    }
}

#[test]
fn a_mode_and_a_time_set_while_the_link_is_down_reach_desk() {
    const MODIFIED_TIME_UNIX_NS: i64 = 1_600_000_000_123_456_700;
    let desk = OfflineDesk::open();
    let entry_id = desk.lookup("notes.md");
    desk.link_relay.take_link_down();

    let shown_attributes = run_offline_call("set attributes", || {
        desk.folder
            .set_attributes(
                entry_id,
                Some(0o600),
                EntryTimes {
                    accessed_time: None,
                    modified_time: Some(EntryTime::UnixNanoseconds(MODIFIED_TIME_UNIX_NS)),
                },
                None,
            )
            .expect("the attributes are set")
    });
    assert_eq!(shown_attributes.unix_mode & 0o777, 0o600);
    assert_eq!(
        shown_attributes.modified_time_unix_ns,
        MODIFIED_TIME_UNIX_NS
    );

    desk.reconnect_and_send_all();

    let desk_metadata =
        std::fs::metadata(desk.subject_folder.join("notes.md")).expect("desk reads the file");
    assert_eq!(
        desk_metadata.modified().expect("the time reads"),
        std::time::UNIX_EPOCH
            + Duration::from_nanos(u64::try_from(MODIFIED_TIME_UNIX_NS).expect("a late time"))
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(desk_metadata.permissions().mode() & 0o777, 0o600);
    }
    desk.assert_desk_holds(&[("notes.md", DESK_BYTES), ("other.md", b"other")]);
    desk.folder.close();
}

/// Save, create and rename a file while the link is down, then close the folder.
fn close_with_waiting_changes(desk: &OfflineDesk) {
    desk.link_relay.take_link_down();
    desk.append("notes.md", b"AB");
    desk.create("new.md", b"new");
    desk.rename("other.md", "moved.md");
    desk.folder.close();
}

const DESK_FILES_AFTER_WAITING_CHANGES: [(&str, &[u8]); 3] = [
    ("moved.md", b"other"),
    ("new.md", b"new"),
    ("notes.md", b"0123456789AB"),
];

#[test]
fn changes_that_wait_reach_desk_after_the_router_of_the_viewer_restarts() {
    let mut desk = OfflineDesk::open();
    close_with_waiting_changes(&desk);

    let resumed_folder = SessionFolder::open_resumed(
        desk.test_session.viewer_state_directory.path(),
        &desk.test_session.build_saved_desk(),
    )
    .expect("the folder opens again");
    desk.folder = Arc::new(resumed_folder);
    desk.reconnect_and_send_all();

    desk.assert_desk_holds(&DESK_FILES_AFTER_WAITING_CHANGES);
    desk.folder.close();
}

#[test]
fn changes_that_wait_ask_once_each_after_the_viewer_starts_again() {
    let mut desk = OfflineDesk::open();
    close_with_waiting_changes(&desk);

    (desk.folder, desk.signal_receiver) = open_folder(&desk.test_session);
    desk.link_relay.bring_link_up();
    desk.wait_for_states(&[
        ("notes.md", OutboxEntryState::NeedsChoice),
        ("new.md", OutboxEntryState::NeedsChoice),
        ("moved.md", OutboxEntryState::NeedsChoice),
        ("other.md", OutboxEntryState::WaitingToSend),
    ]);
    assert_eq!(desk.list_names(), ["moved.md", "new.md", "notes.md"]);
    for waiting_edit in build_waiting_edits(desk.folder.list_outbox_entries(), "laptop") {
        if waiting_edit.edit_state != WaitingEditState::NeedsChoice {
            continue;
        }
        desk.folder
            .answer_waiting_edit(
                waiting_edit.entry_number,
                &waiting_edit.path_names,
                waiting_edit.edit_revision,
                &WaitingEditAnswer::Send,
                "laptop",
            )
            .expect("the answer is taken");
    }
    desk.wait_for_states(&[]);

    desk.assert_desk_holds(&DESK_FILES_AFTER_WAITING_CHANGES);
    desk.folder.close();
}

#[test]
fn a_grant_that_ends_while_the_link_is_down_keeps_every_change() {
    let mut desk = OfflineDesk::open();
    desk.link_relay.take_link_down();
    desk.append("notes.md", b"AB");
    desk.delete("other.md");
    let waiting_states = desk.list_waiting_states();
    let revoke_result = send_router_request(
        &mut desk.test_session.router_connection,
        RouterRequestKind::RevokeToken {
            identity: "viewer".to_string(),
            scope: None,
        },
    );
    assert_eq!(
        revoke_result,
        RouterResult::Revoked(vec![TokenScope::HostWide])
    );

    desk.link_relay.bring_link_up();

    let wait_start = Instant::now();
    while !desk.folder.has_refused_grant() {
        assert!(wait_start.elapsed() < WAIT_DURATION);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(desk.list_waiting_states(), waiting_states);
    desk.assert_desk_holds(&[("notes.md", DESK_BYTES), ("other.md", b"other")]);
    desk.folder.close();
}

#[test]
fn content_never_held_and_changes_of_folders_fail_at_once_while_desk_is_unreachable() {
    let desk = OfflineDesk::open_with(&[("unread.md", &UNREAD_BYTES)], Duration::ZERO);
    let unread_entry_id = desk.lookup("unread.md");
    let other_entry_id = desk.lookup("other.md");
    let waiting_states = [("other.md", OutboxEntryState::GoneFromDesk)];
    // The file goes from desk while the viewer cannot hear of it.
    desk.link_relay.take_link_down();
    std::fs::remove_file(desk.subject_folder.join("other.md")).expect("the file goes");
    desk.folder
        .write_file_range(other_entry_id, 5, b"mine")
        .expect("the file is written");
    desk.folder
        .sync_file(other_entry_id)
        .expect("the file is saved");
    desk.link_relay.bring_link_up();
    desk.wait_for_states(&waiting_states);
    desk.link_relay.take_link_down();
    let wait_start = Instant::now();
    while desk.folder.is_server_reachable() {
        assert!(wait_start.elapsed() < WAIT_DURATION);
        thread::sleep(Duration::from_millis(10));
    }

    let read_result = run_offline_call("read", || {
        desk.folder
            .read_file_range(unread_entry_id, 0, 100, &mut Vec::new())
    });
    let folder_result = run_offline_call("create a folder", || {
        desk.folder
            .create_folder(desk.subject_entry_id, "made", 0o755)
    });
    let rename_result = run_offline_call("rename a file not held", || {
        desk.folder
            .rename_entry(unread_entry_id, desk.subject_entry_id, "renamed.md", None)
    });
    let open_result = run_offline_call("open to read", || {
        desk.folder.open_file(unread_entry_id, true)
    });
    run_offline_call("open to write", || {
        desk.folder
            .open_file(unread_entry_id, false)
            .expect("the file opens to be written");
    });
    let create_result = run_offline_call("create a file whose old edit waits", || {
        desk.folder
            .create_file(desk.subject_entry_id, "other.md", 0o640)
    });

    for call_error in [
        read_result.err(),
        open_result.err(),
        folder_result.err(),
        rename_result.err(),
        create_result.err(),
    ] {
        assert!(
            matches!(call_error, Some(SessionFolderError::Unreachable)),
            "{call_error:?}"
        );
    }
    desk.wait_for_states(&waiting_states);
    answer_change(&desk, "other.md", &WaitingEditAnswer::Discard);
    desk.reconnect_and_send_all();
    desk.folder.close();
}

/// The time that an answer of desk is on its way in
/// [`run_with_lost_answer`].
const ANSWER_DELAY: Duration = Duration::from_millis(100);

/// Run `change_folder` on a link that passes each byte after [`ANSWER_DELAY`].
/// The link ends once desk made the change, as `is_changed` says, while the
/// answer is on its way, and comes back at once.
fn run_with_lost_answer(
    desk: &OfflineDesk,
    change_folder: impl FnOnce() + Send,
    is_changed: impl Fn(&Path) -> bool,
) {
    thread::scope(|scope| {
        let change_thread = scope.spawn(change_folder);
        let wait_start = Instant::now();
        while !is_changed(&desk.subject_folder) {
            assert!(wait_start.elapsed() < WAIT_DURATION);
            thread::sleep(Duration::from_millis(1));
        }
        desk.link_relay.cut_every_connection();
        change_thread.join().expect("the change ends");
    });
}

#[test]
fn a_link_that_ends_after_desk_made_a_change_gives_no_error_and_no_second_change() {
    let desk = OfflineDesk::open_with(&[], ANSWER_DELAY);

    run_with_lost_answer(
        &desk,
        || {
            desk.folder
                .create_file(desk.subject_entry_id, "made.md", 0o640)
                .expect("the file is created");
        },
        |subject_folder| subject_folder.join("made.md").exists(),
    );
    run_with_lost_answer(
        &desk,
        || {
            desk.folder
                .create_folder(desk.subject_entry_id, "made", 0o755)
                .expect("the folder is created");
        },
        |subject_folder| subject_folder.join("made").exists(),
    );
    std::fs::remove_dir(desk.subject_folder.join("made")).expect("desk removes the folder");
    let other_entry_id = desk.lookup("other.md");
    run_with_lost_answer(
        &desk,
        || {
            desk.folder
                .delete_entry(other_entry_id, None)
                .expect("the file is deleted");
        },
        |subject_folder| !subject_folder.join("other.md").exists(),
    );
    let notes_entry_id = desk.lookup("notes.md");
    run_with_lost_answer(
        &desk,
        || {
            desk.folder
                .rename_entry(notes_entry_id, desk.subject_entry_id, "moved.md", None)
                .expect("the file is renamed");
        },
        |subject_folder| subject_folder.join("moved.md").exists(),
    );
    run_with_lost_answer(
        &desk,
        || {
            desk.folder
                .write_file_range(notes_entry_id, 10, b"AB")
                .expect("the file is written");
            desk.folder
                .sync_file(notes_entry_id)
                .expect("the file is saved");
        },
        |subject_folder| {
            std::fs::read(subject_folder.join("moved.md")).is_ok_and(|bytes| bytes.len() == 12)
        },
    );

    desk.wait_for_states(&[]);
    desk.assert_desk_holds(&[("made.md", b""), ("moved.md", b"0123456789AB")]);
    desk.folder.close();
}

#[test]
fn a_file_deleted_after_a_save_whose_answer_was_lost_is_deleted_on_desk() {
    let desk = OfflineDesk::open_with(&[], ANSWER_DELAY);
    desk.append("notes.md", b"AB");
    let desk_path = desk.subject_folder.join("notes.md");
    let wait_start = Instant::now();
    while std::fs::read(&desk_path).is_ok_and(|desk_bytes| desk_bytes.len() != 12) {
        assert!(wait_start.elapsed() < WAIT_DURATION);
        thread::sleep(Duration::from_millis(1));
    }
    desk.link_relay.take_link_down();
    desk.delete("notes.md");

    desk.reconnect_and_send_all();

    desk.assert_desk_holds(&[("other.md", b"other")]);
    desk.folder.close();
}

#[test]
fn a_hard_reset_before_a_call_gives_no_error_when_the_link_is_back() {
    let desk = OfflineDesk::open_with(&[("unread.md", &UNREAD_BYTES)], Duration::ZERO);
    let calls: [(&str, &dyn Fn()); 9] = [
        ("list", &|| {
            desk.list_names();
        }),
        ("read", &|| {
            assert_eq!(desk.read_shown("unread.md"), UNREAD_BYTES[..1000])
        }),
        ("append", &|| desk.append("notes.md", b"AB")),
        ("create", &|| desk.create("made.md", b"made")),
        ("rename", &|| desk.rename("made.md", "moved.md")),
        ("delete", &|| desk.delete("moved.md")),
        ("create a folder", &|| {
            desk.folder
                .create_folder(desk.subject_entry_id, "folder", 0o755)
                .expect("the folder is created");
        }),
        ("rename a folder", &|| desk.rename("folder", "renamed")),
        ("delete a folder", &|| desk.delete("renamed")),
    ];
    for (call_name, folder_call) in calls {
        println!("{call_name}");
        desk.link_relay.cut_every_connection();
        folder_call();
    }

    desk.wait_for_states(&[]);
    desk.assert_desk_holds(&[
        ("notes.md", b"0123456789AB"),
        ("other.md", b"other"),
        ("unread.md", &UNREAD_BYTES),
    ]);
    desk.folder.close();
}

#[test]
fn a_name_that_another_file_has_is_refused_while_the_link_is_down() {
    let desk = OfflineDesk::open();
    desk.link_relay.take_link_down();

    let create_result = desk
        .folder
        .create_file(desk.subject_entry_id, "notes.md", 0o640);

    assert!(
        matches!(
            create_result,
            Err(SessionFolderError::Refused(FileServiceRefusal::Exists))
        ),
        "{create_result:?}"
    );
    assert_eq!(desk.list_waiting_states(), []);
    desk.folder.close();
}

/// Close the folder of `desk` and open its state folder again, as a router does
/// after a restart of the machine.
fn restart_folder(desk: &mut OfflineDesk) {
    desk.folder.close();
    let (folder, signal_receiver) = open_folder(&desk.test_session);
    desk.folder = folder;
    desk.signal_receiver = signal_receiver;
    desk.subject_entry_id = lookup_subject_entry(&desk.folder, &desk.subject_folder);
}

#[test]
fn after_a_restart_with_no_link_each_waiting_edit_and_read_file_opens() {
    let mut desk = OfflineDesk::open_with(&[("unread.bin", &UNREAD_BYTES)], Duration::ZERO);
    desk.link_relay.take_link_down();
    desk.append("notes.md", b"!");
    desk.create("new.md", b"new");

    restart_folder(&mut desk);

    assert_eq!(desk.list_names(), ["new.md", "notes.md", "other.md"]);
    assert!(
        desk.folder
            .list_folder(desk.subject_entry_id)
            .expect("the folder lists")
            .is_partial
    );
    assert_eq!(desk.read_shown("notes.md"), b"0123456789!");
    assert_eq!(desk.read_shown("new.md"), b"new");
    assert_eq!(desk.read_shown("other.md"), b"other");
    for unheld_name in ["unread.bin", "never.md"] {
        let lookup_result = desk.folder.lookup_entry(desk.subject_entry_id, unheld_name);
        assert!(
            matches!(lookup_result, Err(SessionFolderError::Unreachable)),
            "{unheld_name}: {lookup_result:?}"
        );
    }
    desk.folder.close();
}

#[test]
fn send_all_sends_each_unchanged_file_and_keeps_the_question_of_each_changed_one() {
    const FILE_COUNT: usize = 30;
    const CHANGED_FILE_COUNT: usize = 3;
    let file_names: Vec<String> = (0..FILE_COUNT)
        .map(|file_number| format!("file-{file_number:02}.md"))
        .collect();
    let unread_files: Vec<(&str, &[u8])> = file_names
        .iter()
        .map(|file_name| (file_name.as_str(), DESK_BYTES))
        .collect();
    let mut desk = OfflineDesk::open_with(&unread_files, Duration::ZERO);
    for file_name in &file_names {
        assert_eq!(desk.read_shown(file_name), DESK_BYTES);
    }
    desk.link_relay.take_link_down();
    for file_name in &file_names {
        desk.append(file_name, b"!");
    }
    for file_name in &file_names[..CHANGED_FILE_COUNT] {
        write_file(&desk.subject_folder.join(file_name), b"another person");
    }
    restart_folder(&mut desk);
    let waiting_edits = build_waiting_edits(desk.folder.list_outbox_entries(), "laptop");
    let sent_edits: Vec<SentWaitingEdit> = waiting_edits
        .iter()
        .map(|waiting_edit| SentWaitingEdit {
            entry_number: waiting_edit.entry_number,
            edit_revision: waiting_edit.edit_revision,
        })
        .collect();
    assert_eq!(sent_edits.len(), FILE_COUNT);
    desk.link_relay.bring_link_up();

    for _ in 0..2 {
        let send_result = desk.folder.send_waiting_edits(&sent_edits);
        assert!(
            matches!(send_result, Ok(WaitingEditOutcome::Applied)),
            "{send_result:?}"
        );
    }

    let expected_states: Vec<(&str, OutboxEntryState)> = file_names[..CHANGED_FILE_COUNT]
        .iter()
        .map(|file_name| (file_name.as_str(), OutboxEntryState::ChangedOnDesk))
        .collect();
    desk.wait_for_states(&expected_states);
    for (file_number, file_name) in file_names.iter().enumerate() {
        let expected_bytes: &[u8] = if file_number < CHANGED_FILE_COUNT {
            b"another person"
        } else {
            b"0123456789!"
        };
        assert_eq!(
            std::fs::read(desk.subject_folder.join(file_name)).expect("desk reads the file"),
            expected_bytes,
            "{file_name}"
        );
    }
    let ended_answer = desk.folder.answer_waiting_edit(
        waiting_edits[CHANGED_FILE_COUNT].entry_number,
        &waiting_edits[CHANGED_FILE_COUNT].path_names,
        waiting_edits[CHANGED_FILE_COUNT].edit_revision,
        &WaitingEditAnswer::Discard,
        "laptop",
    );
    assert!(
        matches!(ended_answer, Ok(WaitingEditOutcome::AnsweredElsewhere)),
        "{ended_answer:?}"
    );
    let stale_answer = desk.folder.answer_waiting_edit(
        waiting_edits[0].entry_number,
        &waiting_edits[0].path_names,
        waiting_edits[0].edit_revision,
        &WaitingEditAnswer::Discard,
        "laptop",
    );
    assert!(
        matches!(stale_answer, Err(SessionFolderError::EditChanged)),
        "{stale_answer:?}"
    );
    desk.wait_for_states(&expected_states);
    desk.folder.close();
}

#[test]
fn a_second_answer_after_send_changes_nothing_and_says_so() {
    let mut desk = OfflineDesk::open();
    desk.link_relay.take_link_down();
    desk.append("notes.md", b"!");
    restart_folder(&mut desk);
    let waiting_edit = build_waiting_edits(desk.folder.list_outbox_entries(), "laptop").remove(0);
    let answer = |waiting_edit_answer| {
        desk.folder.answer_waiting_edit(
            waiting_edit.entry_number,
            &waiting_edit.path_names,
            waiting_edit.edit_revision,
            &waiting_edit_answer,
            "laptop",
        )
    };

    assert!(matches!(
        answer(WaitingEditAnswer::Send),
        Ok(WaitingEditOutcome::Applied)
    ));
    for second_answer in [WaitingEditAnswer::Send, WaitingEditAnswer::Discard] {
        let answer_result = answer(second_answer);
        assert!(
            matches!(answer_result, Ok(WaitingEditOutcome::AnsweredElsewhere)),
            "{answer_result:?}"
        );
    }
    assert_eq!(
        desk.list_waiting_states(),
        [("notes.md".to_string(), OutboxEntryState::WaitingToSend)]
    );
    desk.reconnect_and_send_all();
    desk.assert_desk_holds(&[("notes.md", b"0123456789!"), ("other.md", b"other")]);
    desk.folder.close();
}

#[test]
fn the_copies_of_waiting_files_hold_the_whole_edit_and_every_edit_keeps_waiting() {
    let desk = OfflineDesk::open();
    desk.link_relay.take_link_down();
    desk.append("notes.md", b"!");
    desk.create("new.md", b"new");
    desk.folder.close();
    let copies_folder = tempfile::tempdir().expect("the temp folder makes");

    let folder = desk.test_session.open_to_keep_copies();
    let mut copied_files: Vec<(String, Vec<u8>)> = folder
        .keep_waiting_copies(copies_folder.path())
        .into_iter()
        .map(|kept_copy| {
            let kept_path = kept_copy.copy_result.expect("the copy is made");
            (
                kept_path
                    .file_name()
                    .expect("a file name")
                    .to_string_lossy()
                    .into_owned(),
                std::fs::read(&kept_path).expect("the copy reads"),
            )
        })
        .collect();
    copied_files.sort();

    assert_eq!(
        copied_files,
        [
            ("new.md".to_string(), b"new".to_vec()),
            ("notes.md".to_string(), b"0123456789!".to_vec()),
        ]
    );
    assert_eq!(folder.list_outbox_entries().len(), 2);
    folder.close();
}

/// The content of a file of two blocks of the read cache and one byte.
static TWO_BLOCK_BYTES: [u8; 2 * 256 * 1024 + 1] = [b't'; 2 * 256 * 1024 + 1];

#[test]
fn after_a_restart_with_no_link_a_block_that_the_viewer_holds_none_of_is_an_error() {
    let mut desk = OfflineDesk::open_with(&[("long.bin", &TWO_BLOCK_BYTES)], Duration::ZERO);
    assert_eq!(desk.read_shown("long.bin"), [b't'; 1000]);
    desk.link_relay.take_link_down();

    restart_folder(&mut desk);

    assert_eq!(desk.read_shown("long.bin"), [b't'; 1000]);
    let mut read_bytes = Vec::new();
    let read_result =
        desk.folder
            .read_file_range(desk.lookup("long.bin"), 2 * 256 * 1024, 1, &mut read_bytes);
    assert!(
        matches!(read_result, Err(SessionFolderError::Unreachable)),
        "{read_result:?}"
    );
    assert_eq!(read_bytes, Vec::<u8>::new());
    desk.folder.close();
}

#[test]
fn after_a_restart_with_no_link_a_folder_that_the_viewer_holds_nothing_of_never_lists_as_empty() {
    let mut desk = OfflineDesk::open();
    std::fs::create_dir(desk.subject_folder.join("closed")).expect("the folder is made");
    write_file(&desk.subject_folder.join("closed/unread.md"), b"unread");
    restart_folder(&mut desk);
    let closed_entry_id = desk.lookup("closed");
    desk.link_relay.take_link_down();
    desk.folder.close();
    let (folder, _signal_receiver) = open_folder(&desk.test_session);
    desk.folder = folder;

    let listing_result = desk.folder.list_folder(closed_entry_id);

    assert!(
        matches!(listing_result, Err(SessionFolderError::Unreachable)),
        "{listing_result:?}"
    );
    desk.folder.close();
}

#[test]
fn send_all_sends_no_deletion_and_no_edit_that_changed_since_the_count() {
    let mut desk = OfflineDesk::open();
    desk.link_relay.take_link_down();
    desk.append("notes.md", b"!");
    desk.create("new.md", b"new");
    desk.folder
        .delete_entry(desk.lookup("other.md"), None)
        .expect("the deletion waits");
    restart_folder(&mut desk);
    let waiting_edits = build_waiting_edits(desk.folder.list_outbox_entries(), "laptop");
    let sent_edits: Vec<SentWaitingEdit> = waiting_edits
        .iter()
        .map(|waiting_edit| SentWaitingEdit {
            entry_number: waiting_edit.entry_number,
            edit_revision: waiting_edit.edit_revision
                + u64::from(
                    waiting_edit
                        .path_names
                        .last()
                        .is_some_and(|name| name == "new.md"),
                ),
        })
        .collect();
    desk.link_relay.bring_link_up();

    let send_result = desk.folder.send_waiting_edits(&sent_edits);

    assert!(
        matches!(send_result, Ok(WaitingEditOutcome::Applied)),
        "{send_result:?}"
    );
    let wait_start = Instant::now();
    while desk.folder.list_outbox_entries().len() > 2 && wait_start.elapsed() < WAIT_DURATION {
        thread::sleep(Duration::from_millis(10));
    }
    let left_edits: Vec<(Vec<String>, WaitingEditState)> =
        build_waiting_edits(desk.folder.list_outbox_entries(), "laptop")
            .into_iter()
            .map(|waiting_edit| (waiting_edit.path_names, waiting_edit.edit_state))
            .collect();
    assert_eq!(
        left_edits,
        [
            (
                path_names_of(&desk.subject_folder.join("new.md")),
                WaitingEditState::NeedsChoice
            ),
            (
                path_names_of(&desk.subject_folder.join("other.md")),
                WaitingEditState::DeletionNeedsChoice
            ),
        ]
    );
    assert_eq!(
        std::fs::read(desk.subject_folder.join("notes.md")).expect("desk holds the file"),
        b"0123456789!"
    );
    assert_eq!(
        std::fs::read(desk.subject_folder.join("other.md")).expect("desk holds the file"),
        b"other"
    );
    assert!(!desk.subject_folder.join("new.md").exists());
    desk.folder.close();
}

#[test]
fn after_a_restart_with_no_link_a_folder_with_only_a_waiting_deletion_never_lists_as_empty() {
    let mut desk = OfflineDesk::open();
    desk.link_relay.take_link_down();
    for file_name in ["notes.md", "other.md"] {
        desk.folder
            .delete_entry(desk.lookup(file_name), None)
            .expect("the deletion waits");
    }
    let subject_entry_id = desk.subject_entry_id;
    desk.folder.close();
    let (folder, _signal_receiver) = open_folder(&desk.test_session);
    desk.folder = folder;

    let listing_result = desk.folder.list_folder(subject_entry_id);

    assert!(
        matches!(listing_result, Err(SessionFolderError::Unreachable)),
        "{listing_result:?}"
    );
    desk.folder.close();
}

#[test]
fn a_copy_that_fails_after_its_first_bytes_leaves_no_file_in_the_folder() {
    let desk = OfflineDesk::open_with(&[("long.bin", &TWO_BLOCK_BYTES)], Duration::ZERO);
    assert_eq!(desk.read_shown("long.bin"), [b't'; 1000]);
    desk.link_relay.take_link_down();
    desk.folder
        .write_file_range(desk.lookup("long.bin"), 0, b"new")
        .expect("the file is written");
    desk.folder
        .sync_file(desk.lookup("long.bin"))
        .expect("the file is saved");
    desk.folder.close();
    let copies_folder = tempfile::tempdir().expect("the temp folder makes");

    let folder = desk.test_session.open_to_keep_copies();
    let kept_copies = folder.keep_waiting_copies(copies_folder.path());

    assert_eq!(kept_copies.len(), 1);
    assert!(kept_copies[0].copy_result.is_err(), "{kept_copies:?}");
    assert_eq!(
        std::fs::read_dir(copies_folder.path())
            .expect("the folder lists")
            .count(),
        0
    );
    assert_eq!(folder.list_outbox_entries().len(), 1);
    folder.close();
}

#[test]
fn a_stop_between_any_two_marks_of_send_all_loses_nothing_and_the_next_open_asks_again() {
    let file_names = ["notes.md", "other.md", "third.md"];
    let mut desk = OfflineDesk::open_with(&[("third.md", b"third")], Duration::ZERO);
    assert_eq!(desk.read_shown("third.md"), b"third");
    desk.link_relay.take_link_down();
    for file_name in file_names {
        desk.append(file_name, b"!");
    }
    restart_folder(&mut desk);
    let asked_states: Vec<(String, OutboxEntryState)> = file_names
        .map(|file_name| (file_name.to_string(), OutboxEntryState::NeedsChoice))
        .to_vec();
    let build_sent_edits = |desk: &OfflineDesk| -> Vec<SentWaitingEdit> {
        build_waiting_edits(desk.folder.list_outbox_entries(), "laptop")
            .iter()
            .map(|waiting_edit| SentWaitingEdit {
                entry_number: waiting_edit.entry_number,
                edit_revision: waiting_edit.edit_revision,
            })
            .collect()
    };

    for marked_count in 0..=file_names.len() {
        let sent_edits = build_sent_edits(&desk);
        let send_result = desk.folder.send_waiting_edits(&sent_edits[..marked_count]);
        assert!(
            matches!(send_result, Ok(WaitingEditOutcome::Applied)),
            "{send_result:?}"
        );

        restart_folder(&mut desk);

        assert_eq!(desk.list_waiting_states(), asked_states, "{marked_count}");
    }

    desk.link_relay.bring_link_up();
    let send_result = desk.folder.send_waiting_edits(&build_sent_edits(&desk));
    assert!(
        matches!(send_result, Ok(WaitingEditOutcome::Applied)),
        "{send_result:?}"
    );
    desk.wait_for_states(&[]);
    desk.assert_desk_holds(&[
        ("notes.md", b"0123456789!"),
        ("other.md", b"other!"),
        ("third.md", b"third!"),
    ]);
    desk.folder.close();
}
