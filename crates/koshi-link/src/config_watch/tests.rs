//! Tests for the config watch: which events count, and the reads a real
//! watch makes for writes, creations and renames of the files it watches.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError};

use notify::event::{AccessKind, AccessMode, CreateKind, DataChange, RemoveKind};

use super::*;

/// The longest a test waits for a read that a change must cause.
const READ_WAIT_LIMIT: Duration = Duration::from_secs(60);

/// How long a test watches for a read that a change must not cause.
const QUIET_WINDOW: Duration = Duration::from_millis(1500);

/// Config files whose list a closure gives, and whose every read sends the
/// failure texts it was handed on a channel.
struct RecordedConfigFiles<ListFilePaths: Fn() -> Vec<PathBuf> + Send + 'static> {
    /// Gives the list of files.
    list_file_paths: ListFilePaths,
    /// Takes one message per read.
    read_sender: mpsc::Sender<Vec<String>>,
}

impl<ListFilePaths: Fn() -> Vec<PathBuf> + Send + 'static> WatchedConfigFiles
    for RecordedConfigFiles<ListFilePaths>
{
    fn list_watched_file_paths(&self) -> Vec<PathBuf> {
        (self.list_file_paths)()
    }

    fn reload_config_files(&mut self, watch_failure_texts: Vec<String>) -> bool {
        self.read_sender.send(watch_failure_texts).is_ok()
    }
}

/// A watch on the files `list_file_paths` gives, and the channel of its reads,
/// after the read it makes when it starts.
fn start_recorded_watch(
    list_file_paths: impl Fn() -> Vec<PathBuf> + Send + 'static,
) -> (ConfigFileWatch, Receiver<Vec<String>>) {
    let (read_sender, read_receiver) = mpsc::channel();
    let config_file_watch = ConfigFileWatch::start(RecordedConfigFiles {
        list_file_paths,
        read_sender,
    })
    .expect("the watch thread starts");
    assert_eq!(
        read_receiver.recv_timeout(READ_WAIT_LIMIT),
        Ok(Vec::new()),
        "the watch reads the files once when it starts"
    );
    (config_file_watch, read_receiver)
}

/// Wait out the settle time of the start read, so a write that follows is
/// not merged into it.
fn wait_past_settle() {
    thread::sleep(CONFIG_CHANGE_SETTLE_DURATION * 3);
}

fn build_event(event_kind: EventKind, event_paths: &[&str]) -> Event {
    let mut event = Event::new(event_kind);
    for event_path in event_paths {
        event = event.add_path(PathBuf::from(event_path));
    }
    event
}

#[test]
fn an_event_counts_for_a_listed_file_or_a_folder_above_it_and_never_for_an_access_or_a_neighbor() {
    let counted_paths = vec![PathBuf::from("/home/user/.config/koshi/koshi.kdl")];
    let data_write = EventKind::Modify(ModifyKind::Data(DataChange::Content));

    assert!(is_counted_event(
        &build_event(data_write, &["/home/user/.config/koshi/koshi.kdl"]),
        &counted_paths
    ));
    assert!(is_counted_event(
        &build_event(
            EventKind::Create(CreateKind::Folder),
            &["/home/user/.config/koshi"]
        ),
        &counted_paths
    ));
    assert!(is_counted_event(
        &build_event(
            EventKind::Remove(RemoveKind::File),
            &["/home/user/.config/koshi/koshi.kdl"]
        ),
        &counted_paths
    ));
    assert!(is_counted_event(
        &build_event(EventKind::Other, &[]),
        &counted_paths
    ));

    assert!(!is_counted_event(
        &build_event(data_write, &["/home/user/.config/koshi/logs/koshi.log"]),
        &counted_paths
    ));
    assert!(!is_counted_event(
        &build_event(data_write, &["/home/user/.config/koshi/koshi.kdl.swp"]),
        &counted_paths
    ));
    assert!(!is_counted_event(
        &build_event(
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            &["/home/user/.config/koshi/koshi.kdl"]
        ),
        &counted_paths
    ));
    assert!(!is_counted_event(
        &build_event(
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime)),
            &["/home/user/.config/koshi/koshi.kdl"]
        ),
        &counted_paths
    ));
}

/// A signal whose events count for `koshi.kdl`.
fn build_test_signal() -> WatchSignal {
    let watch_signal = WatchSignal::default();
    watch_signal.set_counted_paths(vec![PathBuf::from("/home/user/.config/koshi/koshi.kdl")]);
    watch_signal
}

/// Note a write to the file `file_name` of the config folder.
fn note_test_write(watch_signal: &WatchSignal, file_name: &str) {
    watch_signal.note_event_result(&Ok(build_event(
        EventKind::Modify(ModifyKind::Data(DataChange::Content)),
        &[&format!("/home/user/.config/koshi/{file_name}")],
    )));
}

#[test]
fn events_that_come_while_the_thread_is_busy_leave_one_mark() {
    let watch_signal = build_test_signal();
    note_test_write(&watch_signal, "koshi.kdl.swp");
    assert!(!watch_signal.lock_state().has_counted_event);

    for _ in 0..3 {
        note_test_write(&watch_signal, "koshi.kdl");
    }

    assert!(watch_signal.wait_for_counted_event());
    assert!(!watch_signal.lock_state().has_counted_event);
    assert!(watch_signal.wait_for_settle());
}

#[test]
fn a_stopped_signal_ends_each_wait_also_while_an_event_is_marked() {
    let watch_signal = build_test_signal();
    note_test_write(&watch_signal, "koshi.kdl");
    watch_signal.stop();

    assert!(!watch_signal.wait_for_settle());
    assert!(!watch_signal.wait_for_counted_event());
}

#[cfg(target_os = "macos")]
#[test]
fn a_watch_follows_the_next_name_of_the_path_in_the_nearest_folder_that_exists() {
    let config_directory = tempfile::tempdir().expect("a temporary folder");
    let config_folder_path = config_directory.path();
    let parent_path = config_folder_path
        .parent()
        .expect("the temporary folder has a parent");
    let config_folder_name = config_folder_path
        .file_name()
        .expect("the temporary folder has a name");

    assert_eq!(
        list_followed_names(&config_folder_path.join("koshi.kdl")),
        [
            (config_folder_path.to_path_buf(), "koshi.kdl".into()),
            (parent_path.to_path_buf(), config_folder_name.to_os_string()),
        ]
    );
    assert_eq!(
        list_followed_names(&config_folder_path.join("themes").join("nord.kdl")),
        [(config_folder_path.to_path_buf(), "themes".into())]
    );
    assert_eq!(
        list_followed_names(Path::new("/koshi.kdl")),
        [(PathBuf::from("/"), "koshi.kdl".into())]
    );
    assert_eq!(list_followed_names(Path::new("koshi.kdl")), []);
}

#[cfg(unix)]
#[test]
fn a_write_to_the_file_behind_a_linked_config_file_is_read() {
    let config_directory = tempfile::tempdir().expect("a temporary folder");
    let real_directory = tempfile::tempdir().expect("a temporary folder");
    let real_file_path = real_directory.path().join("shared.kdl");
    fs::write(&real_file_path, "pane {}\n").expect("the file is written");
    let config_file_path = config_directory.path().join("koshi.kdl");
    std::os::unix::fs::symlink(&real_file_path, &config_file_path).expect("the link is made");
    let (_config_file_watch, read_receiver) =
        start_recorded_watch(move || vec![config_file_path.clone()]);
    wait_past_settle();

    fs::write(&real_file_path, "pane { min-columns 20; }\n").expect("the file is written");

    assert_eq!(read_receiver.recv_timeout(READ_WAIT_LIMIT), Ok(Vec::new()));
}

#[cfg(not(target_os = "macos"))]
#[test]
fn a_watch_goes_on_the_file_and_the_nearest_folder_above_it_that_exists() {
    let config_directory = tempfile::tempdir().expect("a temporary folder");
    let config_file_path = config_directory.path().join("koshi.kdl");
    let missing_theme_path = config_directory.path().join("themes").join("nord.kdl");

    assert_eq!(
        list_watch_targets(&config_file_path),
        vec![
            config_directory.path().to_path_buf(),
            config_directory
                .path()
                .parent()
                .expect("the temporary folder has a parent")
                .to_path_buf(),
        ]
    );
    assert_eq!(
        list_watch_targets(&missing_theme_path),
        vec![config_directory.path().to_path_buf()]
    );
    fs::write(&config_file_path, "").expect("the file is written");
    assert_eq!(
        list_watch_targets(&config_file_path),
        vec![
            config_file_path.clone(),
            config_directory.path().to_path_buf(),
            config_directory
                .path()
                .parent()
                .expect("the temporary folder has a parent")
                .to_path_buf(),
        ]
    );
}

#[test]
fn a_config_folder_moved_away_and_recreated_is_read_again() {
    let config_directory = tempfile::tempdir().expect("a temporary folder");
    let config_folder_path = config_directory.path().join("koshi");
    fs::create_dir(&config_folder_path).expect("the config folder is made");
    let config_file_path = config_folder_path.join("koshi.kdl");
    fs::write(&config_file_path, "pane {}\n").expect("the file is written");
    let listed_file_path = config_file_path.clone();
    let (_config_file_watch, read_receiver) =
        start_recorded_watch(move || vec![listed_file_path.clone()]);
    wait_past_settle();

    let moved_folder_path = config_directory.path().join("koshi.gone");
    fs::rename(&config_folder_path, &moved_folder_path).expect("the folder is moved");
    assert_eq!(
        read_receiver.recv_timeout(READ_WAIT_LIMIT),
        Ok(Vec::new()),
        "the moved folder is read"
    );

    fs::create_dir(&config_folder_path).expect("the folder is made again");
    assert_eq!(
        read_receiver.recv_timeout(READ_WAIT_LIMIT),
        Ok(Vec::new()),
        "the recreated folder is read"
    );

    wait_past_settle();
    fs::write(&config_file_path, "pane { min-columns 20; }\n").expect("the file is written");
    assert_eq!(
        read_receiver.recv_timeout(READ_WAIT_LIMIT),
        Ok(Vec::new()),
        "the file in the recreated folder is read"
    );
}

#[test]
fn a_write_to_a_watched_file_reads_the_files_again() {
    let config_directory = tempfile::tempdir().expect("a temporary folder");
    let config_file_path = config_directory.path().join("koshi.kdl");
    fs::write(&config_file_path, "pane {}\n").expect("the file is written");
    let listed_file_path = config_file_path.clone();
    let (_config_file_watch, read_receiver) =
        start_recorded_watch(move || vec![listed_file_path.clone()]);
    wait_past_settle();

    fs::write(&config_file_path, "pane { min-columns 20; }\n").expect("the file is written");

    assert_eq!(read_receiver.recv_timeout(READ_WAIT_LIMIT), Ok(Vec::new()));
}

#[test]
fn a_file_created_where_none_was_is_read() {
    let config_directory = tempfile::tempdir().expect("a temporary folder");
    let config_file_path = config_directory.path().join("koshi").join("koshi.kdl");
    let listed_file_path = config_file_path.clone();
    let (_config_file_watch, read_receiver) =
        start_recorded_watch(move || vec![listed_file_path.clone()]);
    wait_past_settle();

    fs::create_dir(config_directory.path().join("koshi")).expect("the folder is made");
    fs::write(&config_file_path, "pane {}\n").expect("the file is written");

    assert_eq!(read_receiver.recv_timeout(READ_WAIT_LIMIT), Ok(Vec::new()));
}

#[test]
fn a_file_replaced_by_a_rename_is_read_after_each_replacement() {
    let config_directory = tempfile::tempdir().expect("a temporary folder");
    let config_file_path = config_directory.path().join("koshi.kdl");
    fs::write(&config_file_path, "pane {}\n").expect("the file is written");
    let listed_file_path = config_file_path.clone();
    let (_config_file_watch, read_receiver) =
        start_recorded_watch(move || vec![listed_file_path.clone()]);

    for replacement_index in 0..2 {
        wait_past_settle();
        let replacement_path = config_directory.path().join("koshi.kdl.new");
        fs::write(
            &replacement_path,
            format!("// replacement {replacement_index}\n"),
        )
        .expect("the replacement is written");
        fs::rename(&replacement_path, &config_file_path).expect("the replacement is renamed");

        assert_eq!(
            read_receiver.recv_timeout(READ_WAIT_LIMIT),
            Ok(Vec::new()),
            "replacement {replacement_index} is read"
        );
    }
}

#[test]
fn writes_to_the_log_and_upload_folders_read_no_file() {
    let config_directory = tempfile::tempdir().expect("a temporary folder");
    let config_file_path = config_directory.path().join("koshi.kdl");
    let logs_directory = config_directory.path().join("logs");
    let uploads_directory = config_directory.path().join("uploads");
    fs::create_dir(&logs_directory).expect("the log folder is made");
    fs::create_dir(&uploads_directory).expect("the upload folder is made");
    let listed_file_path = config_file_path.clone();
    let (_config_file_watch, read_receiver) =
        start_recorded_watch(move || vec![listed_file_path.clone()]);
    wait_past_settle();

    fs::write(logs_directory.join("koshi-log-router.log"), "line\n").expect("the log is written");
    fs::write(uploads_directory.join("report.pdf"), "bytes").expect("the upload is written");
    fs::write(logs_directory.join("koshi-log-router.log"), "line\nline\n")
        .expect("the log is written");
    fs::write(config_directory.path().join("koshi.kdl.swp"), "swap")
        .expect("the neighbor is written");

    assert_eq!(
        read_receiver.recv_timeout(QUIET_WINDOW),
        Err(RecvTimeoutError::Timeout),
        "a write to the log or upload folder or to a neighbor reads no file"
    );
    fs::write(&config_file_path, "pane {}\n").expect("the file is written");
    assert_eq!(
        read_receiver.recv_timeout(READ_WAIT_LIMIT),
        Ok(Vec::new()),
        "the watch still reads the config file"
    );
}

#[test]
fn a_list_that_changes_after_a_read_moves_the_watch_to_the_new_file() {
    let config_directory = tempfile::tempdir().expect("a temporary folder");
    let selector_path = config_directory.path().join("koshi.kdl");
    let first_theme_path = config_directory.path().join("first.kdl");
    let second_theme_path = config_directory.path().join("second.kdl");
    fs::write(&selector_path, "first").expect("the selector is written");
    fs::write(&first_theme_path, "").expect("the first theme is written");
    fs::write(&second_theme_path, "").expect("the second theme is written");
    let listed_directory = config_directory.path().to_path_buf();
    let listed_selector_path = selector_path.clone();
    let (_config_file_watch, read_receiver) = start_recorded_watch(move || {
        let theme_name = fs::read_to_string(&listed_selector_path).unwrap_or_default();
        vec![
            listed_selector_path.clone(),
            listed_directory.join(format!("{}.kdl", theme_name.trim())),
        ]
    });
    wait_past_settle();

    fs::write(&selector_path, "second").expect("the selector is written");
    assert_eq!(read_receiver.recv_timeout(READ_WAIT_LIMIT), Ok(Vec::new()));
    assert_eq!(
        read_receiver.recv_timeout(READ_WAIT_LIMIT),
        Ok(Vec::new()),
        "the new list is read once more after the watches move to it"
    );
    wait_past_settle();
    fs::write(&second_theme_path, "changed").expect("the second theme is written");

    assert_eq!(
        read_receiver.recv_timeout(READ_WAIT_LIMIT),
        Ok(Vec::new()),
        "a write to the newly listed file is read"
    );
}

#[test]
fn a_dropped_watch_ends_its_thread_and_reads_nothing_more() {
    let config_directory = tempfile::tempdir().expect("a temporary folder");
    let config_file_path = config_directory.path().join("koshi.kdl");
    fs::write(&config_file_path, "").expect("the file is written");
    let listed_file_path = config_file_path.clone();
    let (config_file_watch, read_receiver) =
        start_recorded_watch(move || vec![listed_file_path.clone()]);

    drop(config_file_watch);

    assert_eq!(
        read_receiver.recv_timeout(READ_WAIT_LIMIT),
        Err(RecvTimeoutError::Disconnected),
        "the thread ends and drops its read channel"
    );
}

#[test]
fn new_warnings_are_the_ones_the_previous_reading_did_not_give_in_order() {
    let previous_config_warnings = vec!["a".to_string(), "c".to_string()];
    let config_warnings = vec!["b".to_string(), "c".to_string(), "d".to_string()];

    assert_eq!(
        list_new_config_warnings(&previous_config_warnings, &config_warnings),
        vec!["b".to_string(), "d".to_string()]
    );
    assert_eq!(
        list_new_config_warnings(&config_warnings, &config_warnings),
        Vec::<String>::new()
    );
}
