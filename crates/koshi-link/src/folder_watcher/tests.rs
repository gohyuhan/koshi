//! Tests for the watches of single macOS folders.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};

use tempfile::TempDir;

use super::*;

/// How long a test waits for an event that comes.
const EVENT_WAIT: Duration = Duration::from_secs(10);

/// How long a test waits before it states that no more event comes.
const SILENCE_WAIT: Duration = Duration::from_millis(500);

const CREATED: EventKind = EventKind::Create(CreateKind::Any);
const REMOVED: EventKind = EventKind::Remove(RemoveKind::Any);

fn start_test_watcher(maximum_followed_count: usize) -> (FolderWatcher, Receiver<Event>) {
    let (event_sender, event_receiver) = channel();
    let folder_watcher = FolderWatcher::start(maximum_followed_count, move |event| {
        let _ = event_sender.send(event);
    })
    .expect("the watcher starts");
    (folder_watcher, event_receiver)
}

fn name_entries(entry_names: &[&str]) -> FollowedNames {
    FollowedNames::Named(entry_names.iter().map(Into::into).collect())
}

fn watch_folder(
    folder_watcher: &FolderWatcher,
    folder_path: &Path,
    followed_names: &FollowedNames,
) -> Result<(), FolderWatchError> {
    let mut opened_entries =
        folder_watcher.open_entries(folder_path, followed_names, usize::MAX, || false)?;
    folder_watcher.watch(folder_path, followed_names, &mut opened_entries)
}

/// Every event until none comes for [`SILENCE_WAIT`]. An event equal to the one
/// before it is left out: the kernel can report one write in two parts.
fn drain_events(event_receiver: &Receiver<Event>) -> Vec<(EventKind, PathBuf)> {
    let mut events = Vec::new();
    while let Ok(event) = event_receiver.recv_timeout(SILENCE_WAIT) {
        let [event_path] = event.paths.as_slice() else {
            panic!("an event has not one path: {event:?}");
        };
        events.push((event.kind, event_path.clone()));
    }
    events.dedup();
    events
}

/// The first event, which must come, and every one after it.
fn wait_for_events(event_receiver: &Receiver<Event>) -> Vec<(EventKind, PathBuf)> {
    let first_event = event_receiver
        .recv_timeout(EVENT_WAIT)
        .expect("an event comes");
    let mut events = vec![(first_event.kind, first_event.paths[0].clone())];
    events.extend(drain_events(event_receiver));
    events.dedup();
    events
}

#[test]
fn each_change_of_an_entry_right_in_the_folder_is_reported() {
    let directory = TempDir::new().expect("the directory is made");
    let path_of = |entry_name: &str| directory.path().join(entry_name);
    let (folder_watcher, event_receiver) = start_test_watcher(64);
    watch_folder(&folder_watcher, directory.path(), &FollowedNames::Every)
        .expect("the folder is watched");

    let mut open_file = File::create(path_of("log")).expect("the file is made");
    assert_eq!(drain_events(&event_receiver), [(CREATED, path_of("log"))]);
    for _ in 0..2 {
        open_file.write_all(b"line").expect("the file is written");
        assert_eq!(
            drain_events(&event_receiver),
            [(CONTENT_CHANGED, path_of("log"))]
        );
    }
    open_file.set_len(2).expect("the file is cut");
    assert_eq!(
        drain_events(&event_receiver),
        [(CONTENT_CHANGED, path_of("log"))]
    );
    std::fs::read(path_of("log")).expect("the file reads");
    assert_eq!(drain_events(&event_receiver), []);
    open_file
        .set_permissions(PermissionsExt::from_mode(0o600))
        .expect("the mode is set");
    assert_eq!(
        drain_events(&event_receiver),
        [(ATTRIBUTES_CHANGED, path_of("log"))]
    );

    std::fs::rename(path_of("log"), path_of("old")).expect("the file is renamed");
    assert_eq!(
        drain_events(&event_receiver),
        [(RENAMED, path_of("log")), (RENAMED, path_of("old"))]
    );
    open_file.write_all(b"line").expect("the file is written");
    assert_eq!(
        drain_events(&event_receiver),
        [(CONTENT_CHANGED, path_of("old"))]
    );
    File::create(path_of("new")).expect("the new file is made");
    assert_eq!(drain_events(&event_receiver), [(CREATED, path_of("new"))]);
    std::fs::rename(path_of("new"), path_of("old")).expect("the file is replaced");
    assert_eq!(
        drain_events(&event_receiver),
        [(RENAMED, path_of("new")), (RENAMED, path_of("old"))]
    );
    open_file
        .write_all(b"line")
        .expect("the replaced file is written");
    assert_eq!(drain_events(&event_receiver), []);
    std::fs::remove_file(path_of("old")).expect("the file is deleted");
    assert_eq!(drain_events(&event_receiver), [(REMOVED, path_of("old"))]);
}

#[test]
fn nothing_below_a_subfolder_is_reported() {
    let directory = TempDir::new().expect("the directory is made");
    let nested_path = directory.path().join("nested");
    std::fs::create_dir_all(nested_path.join("deep")).expect("the folders are made");
    let (folder_watcher, event_receiver) = start_test_watcher(64);
    watch_folder(&folder_watcher, directory.path(), &FollowedNames::Every)
        .expect("the folder is watched");

    for file_number in 0..100 {
        std::fs::write(nested_path.join(format!("{file_number}.o")), b"x")
            .expect("the nested file is written");
        std::fs::write(nested_path.join(format!("deep/{file_number}.o")), b"x")
            .expect("the deep file is written");
    }
    std::fs::create_dir(nested_path.join("other")).expect("the nested folder is made");
    std::fs::remove_dir_all(nested_path.join("deep")).expect("the deep folder is deleted");
    assert_eq!(drain_events(&event_receiver), []);

    std::fs::set_permissions(&nested_path, PermissionsExt::from_mode(0o700))
        .expect("the mode is set");
    assert_eq!(
        drain_events(&event_receiver),
        [(ATTRIBUTES_CHANGED, nested_path)]
    );
}

#[test]
fn a_watch_of_named_entries_reports_only_these_and_that_other_names_changed() {
    let directory = TempDir::new().expect("the directory is made");
    let wanted_path = directory.path().join("wanted");
    let (folder_watcher, event_receiver) = start_test_watcher(64);
    watch_folder(
        &folder_watcher,
        directory.path(),
        &name_entries(&["wanted"]),
    )
    .expect("the folder is watched");
    let other_names_changed = [(OTHER_NAMES_CHANGED, directory.path().to_path_buf())];

    // A name in another letter case is another name.
    for other_name in ["other", "WANTED"] {
        let other_path = directory.path().join(other_name);
        File::create(&other_path).expect("the other file is made");
        assert_eq!(drain_events(&event_receiver), other_names_changed);
        std::fs::remove_file(&other_path).expect("the other file is deleted");
        assert_eq!(drain_events(&event_receiver), other_names_changed);
    }
    File::create(&wanted_path).expect("the wanted file is made");
    assert_eq!(
        drain_events(&event_receiver),
        [(CREATED, wanted_path.clone())]
    );
    std::fs::remove_file(&wanted_path).expect("the wanted file is deleted");
    assert_eq!(drain_events(&event_receiver), [(REMOVED, wanted_path)]);
}

#[test]
fn a_watch_that_follows_more_names_reports_no_entry_that_stood_before() {
    let directory = TempDir::new().expect("the directory is made");
    let path_of = |entry_name: &str| directory.path().join(entry_name);
    for entry_name in ["first", "second", "third"] {
        File::create(path_of(entry_name)).expect("the file is made");
    }
    let (folder_watcher, event_receiver) = start_test_watcher(64);
    for followed_names in [
        name_entries(&["first"]),
        name_entries(&["second"]),
        FollowedNames::Every,
    ] {
        assert!(!folder_watcher.is_following(directory.path(), &followed_names));
        watch_folder(&folder_watcher, directory.path(), &followed_names)
            .expect("the folder is watched");
        assert!(folder_watcher.is_following(directory.path(), &followed_names));
        assert!(folder_watcher.is_following(directory.path(), &name_entries(&["first"])));
    }
    assert_eq!(drain_events(&event_receiver), []);

    for entry_name in ["first", "second", "third"] {
        std::fs::remove_file(path_of(entry_name)).expect("the file is deleted");
        assert_eq!(
            drain_events(&event_receiver),
            [(REMOVED, path_of(entry_name))]
        );
    }
}

#[test]
fn a_file_is_followed_after_another_name_of_it_is_deleted() {
    let directory = TempDir::new().expect("the directory is made");
    let file_path = directory.path().join("file");
    let link_path = directory.path().join("link");
    std::fs::write(&file_path, b"x").expect("the file is written");
    std::fs::hard_link(&file_path, &link_path).expect("the second name is made");
    let (folder_watcher, event_receiver) = start_test_watcher(64);
    watch_folder(&folder_watcher, directory.path(), &FollowedNames::Every)
        .expect("the folder is watched");

    std::fs::remove_file(&link_path).expect("the second name is deleted");
    assert_eq!(drain_events(&event_receiver), [(REMOVED, link_path)]);
    std::fs::write(&file_path, b"longer").expect("the file is written");
    let events = drain_events(&event_receiver);
    assert!(!events.is_empty());
    for event in events {
        assert_eq!(event, (CONTENT_CHANGED, file_path.clone()));
    }
}

#[test]
fn an_entry_with_no_kernel_events_is_checked_and_a_fifo_is_not_opened() {
    use std::os::unix::ffi::OsStrExt;
    let directory = TempDir::new().expect("the directory is made");
    let locked_path = directory.path().join("locked");
    let socket_path = directory.path().join("socket");
    let fifo_path = directory.path().join("fifo");
    let mut locked_file = File::create(&locked_path).expect("the file is made");
    locked_file
        .set_permissions(PermissionsExt::from_mode(0o000))
        .expect("the mode is set");
    let _socket = std::os::unix::net::UnixListener::bind(&socket_path).expect("the socket binds");
    let fifo_path_text =
        CString::new(fifo_path.as_os_str().as_bytes()).expect("the path has no NUL");
    // SAFETY: the path ends at its NUL.
    assert_eq!(unsafe { libc::mkfifo(fifo_path_text.as_ptr(), 0o600) }, 0);
    let (folder_watcher, event_receiver) = start_test_watcher(64);
    watch_folder(&folder_watcher, directory.path(), &FollowedNames::Every)
        .expect("the folder is watched");

    // With no reader, a writer that does not wait cannot open a FIFO.
    let open_error = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo_path)
        .expect_err("the FIFO has no reader");
    assert_eq!(open_error.raw_os_error(), Some(libc::ENXIO));
    for entry_path in [&locked_path, &socket_path, &fifo_path] {
        std::fs::set_permissions(entry_path, PermissionsExt::from_mode(0o200))
            .expect("the mode is set");
        assert_eq!(
            wait_for_events(&event_receiver),
            [(ATTRIBUTES_CHANGED, entry_path.clone())]
        );
    }
    locked_file.write_all(b"line").expect("the file is written");
    assert_eq!(
        wait_for_events(&event_receiver),
        [(CONTENT_CHANGED, locked_path)]
    );
    folder_watcher.unwatch(directory.path());
    assert!(lock(&folder_watcher.watched_folders)
        .checked_entries
        .is_empty());
}

#[test]
fn a_full_watcher_takes_no_folder_and_a_folder_that_outgrows_it_loses_its_watch() {
    let directory = TempDir::new().expect("the directory is made");
    let first_path = directory.path().join("first");
    let second_path = directory.path().join("second");
    let large_path = directory.path().join("large");
    for (folder_path, file_count) in [(&first_path, 3), (&second_path, 1), (&large_path, 4)] {
        std::fs::create_dir(folder_path).expect("the folder is made");
        for file_number in 0..file_count {
            File::create(folder_path.join(file_number.to_string())).expect("the file is made");
        }
    }
    let (folder_watcher, event_receiver) = start_test_watcher(4);
    watch_folder(&folder_watcher, &first_path, &FollowedNames::Every)
        .expect("a folder with 3 files fits");
    assert!(matches!(
        watch_folder(&folder_watcher, &second_path, &FollowedNames::Every),
        Err(FolderWatchError::NoRoom)
    ));
    assert!(matches!(
        watch_folder(&folder_watcher, &large_path, &FollowedNames::Every),
        Err(FolderWatchError::TooManyEntries)
    ));
    assert!(!folder_watcher.is_following(&second_path, &name_entries(&[])));

    File::create(first_path.join("3")).expect("the file is made");
    assert_eq!(drain_events(&event_receiver), [(RENAMED, first_path)]);
    let watched_folders = lock(&folder_watcher.watched_folders);
    assert_eq!(watched_folders.folder_by_path.len(), 0);
    assert_eq!(watched_folders.target_by_follow_number.len(), 0);
}

/// The path of each new folder of `directory`, with the files `0`, `1` and so on, up
/// to its count of `file_counts`.
fn make_folders<const FOLDER_COUNT: usize>(
    directory: &TempDir,
    file_counts: [usize; FOLDER_COUNT],
) -> [PathBuf; FOLDER_COUNT] {
    let mut folder_number = 0;
    file_counts.map(|file_count| {
        let folder_path = directory.path().join(format!("folder{folder_number}"));
        folder_number += 1;
        std::fs::create_dir(&folder_path).expect("the folder is made");
        for file_number in 0..file_count {
            File::create(folder_path.join(file_number.to_string())).expect("the file is made");
        }
        folder_path
    })
}

fn count_taken(folder_watcher: &FolderWatcher) -> usize {
    lock(&folder_watcher.watched_folders).count_taken()
}

#[test]
fn opened_entries_take_room_until_they_are_dropped() {
    let directory = TempDir::new().expect("the directory is made");
    let [first_path, second_path, third_path] = make_folders(&directory, [2, 2, 2]);
    let (folder_watcher, _event_receiver) = start_test_watcher(6);
    let open_every = |folder_path: &Path| {
        folder_watcher.open_entries(folder_path, &FollowedNames::Every, usize::MAX, || false)
    };

    let first_entries = open_every(&first_path).expect("the first folder fits");
    let mut second_entries = open_every(&second_path).expect("the second folder fits");
    assert_eq!(count_taken(&folder_watcher), 6);
    assert!(matches!(
        open_every(&third_path),
        Err(FolderWatchError::NoRoom)
    ));

    folder_watcher
        .watch(&second_path, &FollowedNames::Every, &mut second_entries)
        .expect("the second folder is watched in the room that it holds");
    drop(second_entries);
    assert_eq!(count_taken(&folder_watcher), 6);
    drop(first_entries);
    assert_eq!(count_taken(&folder_watcher), 3);
    let third_entries = open_every(&third_path).expect("the third folder fits");
    assert_eq!(count_taken(&folder_watcher), 6);
    drop(third_entries);
    folder_watcher.unwatch(&second_path);
    assert_eq!(count_taken(&folder_watcher), 0);
}

#[test]
fn files_that_a_watch_took_count_once_and_end_no_other_watch() {
    let directory = TempDir::new().expect("the directory is made");
    let [first_path, second_path] = make_folders(&directory, [2, 2]);
    // The two folders take each of the 6 places.
    let (folder_watcher, event_receiver) = start_test_watcher(6);
    watch_folder(&folder_watcher, &first_path, &FollowedNames::Every)
        .expect("the first folder is watched");
    let mut second_entries = folder_watcher
        .open_entries(&second_path, &FollowedNames::Every, usize::MAX, || false)
        .expect("the second folder fits");
    assert_eq!(count_taken(&folder_watcher), 6);
    folder_watcher
        .watch(&second_path, &FollowedNames::Every, &mut second_entries)
        .expect("the second folder is watched");
    assert_eq!(count_taken(&folder_watcher), 6);

    std::fs::rename(first_path.join("0"), first_path.join("renamed")).expect("the file is renamed");
    assert_eq!(
        drain_events(&event_receiver),
        [
            (RENAMED, first_path.join("0")),
            (RENAMED, first_path.join("renamed"))
        ]
    );
    assert!(folder_watcher.is_following(&first_path, &FollowedNames::Every));
    drop(second_entries);
    assert_eq!(count_taken(&folder_watcher), 6);
}

#[test]
fn a_call_with_no_room_ends_watches_only_until_its_entries_fit() {
    let directory = TempDir::new().expect("the directory is made");
    let [first_path, second_path, new_path] = make_folders(&directory, [1, 1, 2]);
    let (folder_watcher, _event_receiver) = start_test_watcher(5);
    for folder_path in [&first_path, &second_path] {
        watch_folder(&folder_watcher, folder_path, &FollowedNames::Every)
            .expect("the folder is watched");
    }

    let mut standing_paths = vec![second_path.clone(), first_path];
    let opened_entries = folder_watcher
        .open_entries(&new_path, &FollowedNames::Every, usize::MAX, || {
            let ended_path = standing_paths.pop().expect("a watch stands");
            folder_watcher.unwatch(&ended_path);
            true
        })
        .expect("the entries open");
    assert_eq!(opened_entries.entry_by_name.len(), 2);
    assert_eq!(standing_paths, [second_path]);
    assert_eq!(count_taken(&folder_watcher), 5);
}

#[test]
fn a_folder_with_too_many_entries_opens_none_and_ends_no_watch() {
    let directory = TempDir::new().expect("the directory is made");
    let [folder_path] = make_folders(&directory, [3]);
    for (maximum_followed_count, maximum_entry_count) in [(64, 2), (3, usize::MAX)] {
        let (folder_watcher, _event_receiver) = start_test_watcher(maximum_followed_count);
        let open_result = folder_watcher.open_entries(
            &folder_path,
            &FollowedNames::Every,
            maximum_entry_count,
            || panic!("a watch ends"),
        );
        assert!(matches!(open_result, Err(FolderWatchError::TooManyEntries)));
        assert_eq!(count_taken(&folder_watcher), 0);
    }
}

#[test]
fn entries_that_a_watch_follows_are_not_opened_again() {
    let directory = TempDir::new().expect("the directory is made");
    let [folder_path] = make_folders(&directory, [3]);
    // The folder takes 4 places when each of its files is followed.
    let (folder_watcher, _event_receiver) = start_test_watcher(4);
    watch_folder(&folder_watcher, &folder_path, &name_entries(&["0"]))
        .expect("the folder is watched");

    let mut opened_entries = folder_watcher
        .open_entries(&folder_path, &FollowedNames::Every, usize::MAX, || {
            panic!("a watch ends")
        })
        .expect("the other entries open");
    let opened_names: BTreeSet<OsString> = opened_entries.entry_by_name.keys().cloned().collect();
    assert_eq!(
        FollowedNames::Named(opened_names),
        name_entries(&["1", "2"])
    );
    folder_watcher
        .watch(&folder_path, &FollowedNames::Every, &mut opened_entries)
        .expect("the folder is watched");
    drop(opened_entries);
    assert_eq!(count_taken(&folder_watcher), 4);
    assert!(folder_watcher.is_following(&folder_path, &FollowedNames::Every));
}

#[test]
fn a_call_with_no_room_waits_for_the_call_that_opens_the_same_folder() {
    let directory = TempDir::new().expect("the directory is made");
    let [folder_path] = make_folders(&directory, [3]);
    let (folder_watcher, _event_receiver) = start_test_watcher(4);
    let mut first_entries = folder_watcher
        .open_entries(&folder_path, &FollowedNames::Every, usize::MAX, || false)
        .expect("the entries open");

    std::thread::scope(|scope| {
        let second_call = scope.spawn(|| {
            folder_watcher.open_entries(&folder_path, &FollowedNames::Every, usize::MAX, || {
                panic!("a watch ends")
            })
        });
        std::thread::sleep(SILENCE_WAIT);
        assert!(!second_call.is_finished());
        folder_watcher
            .watch(&folder_path, &FollowedNames::Every, &mut first_entries)
            .expect("the folder is watched");
        drop(first_entries);
        let second_entries = second_call
            .join()
            .expect("the second call ends")
            .expect("the folder is watched already");
        assert_eq!(second_entries.entry_by_name.len(), 0);
    });
    assert_eq!(count_taken(&folder_watcher), 4);
}

#[test]
fn a_watch_ends_with_its_folder_and_with_an_unwatch() {
    let directory = TempDir::new().expect("the directory is made");
    let path_of = |entry_name: &str| directory.path().join(entry_name);
    for folder_name in ["moved", "deleted", "unwatched"] {
        std::fs::create_dir(path_of(folder_name)).expect("the folder is made");
    }
    let (folder_watcher, event_receiver) = start_test_watcher(64);
    for folder_name in ["moved", "deleted", "unwatched"] {
        watch_folder(
            &folder_watcher,
            &path_of(folder_name),
            &FollowedNames::Every,
        )
        .expect("the folder is watched");
    }

    std::fs::rename(path_of("moved"), path_of("elsewhere")).expect("the folder moves");
    assert_eq!(drain_events(&event_receiver), [(RENAMED, path_of("moved"))]);
    std::fs::remove_dir(path_of("deleted")).expect("the folder is deleted");
    assert_eq!(
        drain_events(&event_receiver),
        [(EventKind::Remove(RemoveKind::Folder), path_of("deleted"))]
    );
    folder_watcher.unwatch(&path_of("unwatched"));
    File::create(path_of("unwatched").join("file")).expect("the file is made");
    File::create(path_of("elsewhere").join("file")).expect("the file is made");
    assert_eq!(drain_events(&event_receiver), []);
    assert_eq!(
        lock(&folder_watcher.watched_folders)
            .target_by_follow_number
            .len(),
        0
    );
    assert!(matches!(
        watch_folder(&folder_watcher, &path_of("missing"), &FollowedNames::Every),
        Err(FolderWatchError::Io(io_error)) if io_error.kind() == io::ErrorKind::NotFound
    ));
}

#[test]
fn a_drop_ends_the_thread() {
    let (folder_watcher, event_receiver) = start_test_watcher(64);
    drop(folder_watcher);
    assert_eq!(
        event_receiver.recv_timeout(EVENT_WAIT),
        Err(RecvTimeoutError::Disconnected)
    );
}

/// The processor time that this process used until now.
fn read_process_time() -> Duration {
    let mut usage: libc::timespec = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `usage` is writable storage for the call.
    let read_result = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut usage) };
    assert_eq!(read_result, 0);
    Duration::new(usage.tv_sec as u64, usage.tv_nsec as u32)
}

/// The cost of a watched `/` while another process makes and deletes 30000 files
/// below it, and of a watch of a folder with 10000 files. Run it with
/// `cargo test --release -p koshi-link -- --ignored --nocapture watch_cost`.
#[test]
#[ignore = "release performance benchmark"]
fn watch_cost_of_the_root_and_of_a_large_folder() {
    let directory = TempDir::new().expect("the directory is made");
    let (folder_watcher, event_receiver) = start_test_watcher(16_384);
    watch_folder(&folder_watcher, Path::new("/"), &name_entries(&["Users"]))
        .expect("the root is watched");
    let time_before = read_process_time();
    let make_status = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "i=0; while [ $i -lt 30000 ]; do : > f$i; i=$((i+1)); done; find . -type f -delete",
        ])
        .current_dir(directory.path())
        .status()
        .expect("the shell runs");
    assert!(make_status.success());
    let event_count = drain_events(&event_receiver).len();
    println!(
        "a watched root: {event_count} events, {:?} of processor time",
        read_process_time() - time_before
    );

    for file_number in 0..10_000 {
        File::create(directory.path().join(file_number.to_string())).expect("the file is made");
    }
    let open_start = Instant::now();
    let mut opened_entries = folder_watcher
        .open_entries(directory.path(), &FollowedNames::Every, usize::MAX, || {
            false
        })
        .expect("the entries open");
    let open_duration = open_start.elapsed();
    let watch_start = Instant::now();
    folder_watcher
        .watch(directory.path(), &FollowedNames::Every, &mut opened_entries)
        .expect("the folder is watched");
    let watch_duration = watch_start.elapsed();
    let time_before = read_process_time();
    std::thread::sleep(Duration::from_secs(5));
    println!(
        "10000 files: opened in {open_duration:?}, watched in {watch_duration:?}, {:?} of \
         processor time in 5 idle seconds",
        read_process_time() - time_before
    );
}

#[test]
fn the_wait_after_a_pass_and_between_checks_has_a_longest_value() {
    let milliseconds = Duration::from_millis;
    for (pass_duration, pass_wait) in [
        (Duration::ZERO, milliseconds(100)),
        (milliseconds(5), milliseconds(100)),
        (milliseconds(30), milliseconds(600)),
        (milliseconds(100), milliseconds(2000)),
        (milliseconds(750), milliseconds(2000)),
        (Duration::MAX, milliseconds(2000)),
    ] {
        assert_eq!(
            compute_pass_wait(pass_duration),
            pass_wait,
            "{pass_duration:?}"
        );
    }
    for (check_duration, check_wait) in [
        (Duration::ZERO, milliseconds(1000)),
        (milliseconds(50), milliseconds(5000)),
        (milliseconds(750), milliseconds(10_000)),
        (Duration::MAX, milliseconds(10_000)),
    ] {
        assert_eq!(
            compute_check_wait(check_duration),
            check_wait,
            "{check_duration:?}"
        );
    }
}

#[test]
fn one_wait_takes_every_event_that_waits_up_to_the_registered_count() {
    let event_count = 3 * MAX_QUEUE_EVENT_COUNT + 1;
    for (registered_count, taken_count) in [
        (event_count, event_count),
        (usize::MAX, event_count),
        (MAX_QUEUE_EVENT_COUNT, MAX_QUEUE_EVENT_COUNT),
    ] {
        // SAFETY: `kqueue` takes no argument and gives a new descriptor, which
        // nothing else owns.
        let kernel_queue = unsafe { OwnedFd::from_raw_fd(libc::kqueue()) };
        for event_number in 0..event_count {
            for (flags, notes) in [(libc::EV_ADD | libc::EV_CLEAR, 0), (0, libc::NOTE_TRIGGER)] {
                let mut user_event = build_wake_event(flags, notes);
                user_event.ident = event_number;
                add_queue_events(&kernel_queue, &[user_event]).expect("the event is added");
            }
        }
        let queue_events =
            wait_for_every_queue_event(&kernel_queue, Some(Duration::ZERO), || registered_count)
                .expect("the queue gives its events");
        assert_eq!(queue_events.len(), taken_count, "{registered_count}");
    }
}
