//! The session folder of a real desk router, mounted by a real viewer router:
//! what an app reads and saves in it, and what stands at the mount path after a
//! revoke, a router restart and a killed router.
//!
//! Each test mounts a file system: FUSE with `fusermount3` on Linux, and
//! NFSv3 with `mount_nfs` on macOS.
#![cfg(any(target_os = "linux", target_os = "macos"))]

mod common;

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use koshi_ipc::endpoint::EndpointFile;
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::router::{resolve_router_endpoint_path, RouterRequestKind, RouterResult};
use koshi_ipc::session_folder::{SessionFolderChange, SessionFolderEvent, WaitingEditsChange};
use koshi_link::router_client::follow_session_folder;

use common::link_relay::start_link_relay;
use common::session_folder_desk::{
    make_subject_folder, start_session_folder_test_session, write_file, SessionFolderTestSession,
};
use common::{
    build_koshi_command_at, build_short_test_directory, connect_to_router,
    resolve_log_directory_under_home, resolve_runtime_directory_under_home, send_router_request,
    start_router_process, write_saved_server_store, write_test_config, RunningRouter,
    WAIT_DURATION,
};

/// How long a change of a program may take while the link passes no byte.
const SILENT_CHANGE_LIMIT: Duration = Duration::from_secs(5);

/// A viewer machine whose router saved the test desk as `desk`.
///
/// Dropping it unmounts the folder while the router still serves it, then ends
/// the router. It deletes the home folder only after `rmdir` removed the mount
/// path, which the system refuses while a file system is mounted there. The
/// mounted folder shows every file of this machine.
struct Laptop {
    home_directory: PathBuf,
    runtime_directory: PathBuf,
    router: Option<RunningRouter>,
}

impl Laptop {
    fn start(test_session: &SessionFolderTestSession) -> Self {
        let home_directory = std::fs::canonicalize(build_short_test_directory().keep())
            .expect("the home folder reads");
        write_saved_server_store(&home_directory, vec![test_session.build_saved_desk()]);
        let runtime_directory = resolve_runtime_directory_under_home(&home_directory);
        let router = start_router_process(&home_directory, &runtime_directory);
        drop(connect_to_router(&runtime_directory));
        Laptop {
            home_directory,
            runtime_directory,
            router: Some(router),
        }
    }

    fn get_mount_path(&self) -> PathBuf {
        self.home_directory.join("koshi/desk")
    }

    /// Ask the router to open the folder of desk.
    fn open_folder(&self) -> RouterResult {
        send_router_request(
            &mut connect_to_router(&self.runtime_directory),
            RouterRequestKind::OpenSessionFolder {
                server_reference: "desk".to_string(),
            },
        )
    }

    fn assert_folder_opens(&self) {
        self.assert_folder_opens_with_waiting_edits(0);
    }

    /// Ask the router to open the folder of desk, and check that it answers
    /// with the mount path and `waiting_edit_count`.
    fn assert_folder_opens_with_waiting_edits(&self, waiting_edit_count: u32) {
        assert_eq!(
            self.open_folder(),
            RouterResult::SessionFolderOpened {
                mount_path: self.get_mount_path(),
                waiting_edit_count,
            }
        );
    }

    /// Run `koshi folder desk --keep <keep_directory>` on this machine.
    fn run_keep_command(&self, keep_directory: &Path) -> std::process::Output {
        build_koshi_command_at(Path::new(env!("CARGO_BIN_EXE_koshi")), &self.home_directory)
            .args(["folder", "desk", "--keep"])
            .arg(keep_directory)
            .output()
            .expect("koshi runs")
    }

    /// `desk_path`, a path on desk, as an app of this machine names it.
    fn resolve_mounted_path(&self, desk_path: &Path) -> PathBuf {
        let real_folder =
            std::fs::canonicalize(desk_path.parent().expect("the desk path names a folder"))
                .expect("the desk folder reads");
        self.get_mount_path()
            .join(real_folder.strip_prefix("/").expect("the path is absolute"))
            .join(desk_path.file_name().expect("the desk path names a file"))
    }

    /// Kill the router, start another one, and wait until that one takes
    /// requests.
    fn replace_killed_router(&mut self) {
        drop(self.router.take());
        self.router = Some(start_router_process(
            &self.home_directory,
            &self.runtime_directory,
        ));
        let mut router_connection = connect_to_router(&self.runtime_directory);
        let hello_answered_at = Instant::now();
        assert_eq!(
            send_router_request(&mut router_connection, RouterRequestKind::ListForwards),
            RouterResult::ForwardsListed {
                forward_rows: Vec::new()
            }
        );
        assert!(
            hello_answered_at.elapsed() < Duration::from_secs(1),
            "the router answered after {} ms",
            hello_answered_at.elapsed().as_millis()
        );
    }

    /// Unmount whatever is mounted at the mount path and remove that path. The
    /// call tries again until the path is gone, for `WAIT_DURATION` at most.
    /// Returns whether the path is gone. The system refuses to remove a path
    /// where a file system is mounted.
    fn remove_mount_path(&self) -> bool {
        let deadline = Instant::now() + WAIT_DURATION;
        loop {
            self.unmount_by_force();
            match std::fs::remove_dir(self.get_mount_path()) {
                Ok(()) => return true,
                Err(remove_error) if remove_error.kind() == std::io::ErrorKind::NotFound => {
                    return true;
                }
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(remove_error) => {
                    eprintln!("{}: {remove_error}", self.get_mount_path().display());
                    return false;
                }
            }
        }
    }

    /// Unmount whatever is mounted at the mount path.
    fn unmount_by_force(&self) {
        let mut unmount_command = if cfg!(target_os = "linux") {
            let mut unmount_command = Command::new("fusermount3");
            unmount_command.arg("-uz");
            unmount_command
        } else {
            let mut unmount_command = Command::new("/sbin/umount");
            unmount_command.arg("-f");
            unmount_command
        };
        let _ = unmount_command.arg(self.get_mount_path()).output();
    }
}

impl Drop for Laptop {
    fn drop(&mut self) {
        self.remove_mount_path();
        drop(self.router.take());
        if self.remove_mount_path() {
            let _ = std::fs::remove_dir_all(&self.home_directory);
        } else {
            eprintln!("{} was not removed", self.home_directory.display());
        }
    }
}

/// Run `read_value` until it gives `expected_value`.
fn wait_for_value<Value: PartialEq + std::fmt::Debug>(
    expected_value: &Value,
    read_value: impl Fn() -> Value,
) {
    let deadline = Instant::now() + WAIT_DURATION;
    loop {
        let current_value = read_value();
        if current_value == *expected_value {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{current_value:?} is not {expected_value:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The names in `folder_path`, sorted.
fn list_entry_names(folder_path: &Path) -> Vec<String> {
    let mut entry_names: Vec<String> = std::fs::read_dir(folder_path)
        .expect("the folder lists")
        .map(|folder_entry| {
            folder_entry
                .expect("the entry reads")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entry_names.sort();
    entry_names
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn an_app_reads_lists_and_saves_in_the_mounted_folder_and_sees_what_desk_changes() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    let desk_file = subject_folder.join("notes.txt");
    write_file(&desk_file, b"hello notes");
    std::os::unix::fs::symlink("notes.txt", subject_folder.join("link.txt"))
        .expect("the link is made");
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    laptop.assert_folder_opens();

    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);
    assert_eq!(list_entry_names(&mounted_folder), ["link.txt", "notes.txt"]);
    for file_name in ["notes.txt", "link.txt"] {
        assert_eq!(
            std::fs::read(mounted_folder.join(file_name)).expect("the file reads"),
            b"hello notes"
        );
    }

    std::fs::write(mounted_folder.join("notes.txt"), b"saved on the laptop")
        .expect("the save is taken");
    wait_for_value(&b"saved on the laptop".to_vec(), || {
        std::fs::read(&desk_file).expect("the desk file reads")
    });
    std::fs::write(mounted_folder.join("new.txt"), b"new").expect("the new file is taken");
    wait_for_value(&Some(b"new".to_vec()), || {
        std::fs::read(subject_folder.join("new.txt")).ok()
    });

    write_file(&desk_file, b"changed on desk, and longer");
    wait_for_value(&b"changed on desk, and longer".to_vec(), || {
        std::fs::read(mounted_folder.join("notes.txt")).expect("the file reads")
    });
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn a_tool_that_walks_the_folder_lists_a_link_to_a_parent_folder_and_ends() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    std::os::unix::fs::symlink("..", subject_folder.join("up")).expect("the link is made");
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);

    let walk = std::process::Command::new("/usr/bin/find")
        .arg(&mounted_folder)
        .args(["-type", "l"])
        .output()
        .expect("find runs");

    assert!(walk.status.success(), "{walk:?}");
    assert_eq!(
        String::from_utf8_lossy(&walk.stdout),
        format!("{}\n", mounted_folder.join("up").display())
    );
    assert_eq!(
        std::fs::read_link(mounted_folder.join("up")).expect("the link reads"),
        Path::new("..")
    );
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn a_program_of_desk_does_not_run_from_the_mounted_folder() {
    use std::os::unix::fs::PermissionsExt;

    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    let desk_program = subject_folder.join("run.sh");
    write_file(&desk_program, b"#!/bin/sh\nexit 7\n");
    std::fs::set_permissions(&desk_program, std::fs::Permissions::from_mode(0o755))
        .expect("the program is made executable");
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    if cfg!(target_os = "linux") {
        let mount_table =
            std::fs::read_to_string("/proc/self/mounts").expect("the mount table reads");
        let mount_line = mount_table
            .lines()
            .find(|line| {
                line.split(' ').nth(1).map(Path::new) == Some(laptop.get_mount_path().as_ref())
            })
            .expect("the folder stands in the mount table");
        assert_eq!(
            mount_line.split(' ').nth(2),
            Some("fuse.koshi"),
            "{mount_line}"
        );
        assert!(!mount_line.contains("allow_other"), "{mount_line}");
    }
    let mounted_program = laptop.resolve_mounted_path(&desk_program);
    assert_eq!(
        std::fs::read(&mounted_program).expect("the program reads"),
        b"#!/bin/sh\nexit 7\n"
    );

    let run_error = std::process::Command::new(&mounted_program)
        .status()
        .expect_err("the system runs no program of the folder");

    assert_eq!(run_error.kind(), std::io::ErrorKind::PermissionDenied);
    let desk_exit_status = std::process::Command::new(&desk_program)
        .status()
        .expect("the program runs on desk");
    assert_eq!(desk_exit_status.code(), Some(7));
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn a_revoked_grant_unmounts_the_folder_and_the_attached_terminal_hears_it() {
    let mut test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("notes.txt"), b"hello notes");
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_file = laptop.resolve_mounted_path(&subject_folder.join("notes.txt"));
    assert_eq!(
        std::fs::read(&mounted_file).expect("the file reads"),
        b"hello notes"
    );
    let (change_sender, change_receiver) = mpsc::channel::<SessionFolderChange>();
    let followed_directory = laptop.runtime_directory.clone();
    std::thread::spawn(move || {
        follow_session_folder(
            &followed_directory,
            "desk",
            |_| true,
            |session_folder_change| change_sender.send(session_folder_change).is_ok(),
        )
        .map_err(|follow_error| follow_error.to_string())
    });
    assert_eq!(
        change_receiver.recv_timeout(WAIT_DURATION),
        Ok(SessionFolderChange {
            mount_path: Some(laptop.get_mount_path()),
            waiting_edits_change: WaitingEditsChange::Every {
                waiting_edits: Vec::new()
            },
            is_server_reachable: true,
            folder_event: None,
        })
    );

    assert_eq!(
        send_router_request(
            &mut test_session.router_connection,
            RouterRequestKind::RevokeToken {
                identity: "viewer".to_string(),
                scope: None,
            },
        ),
        RouterResult::Revoked(vec![TokenScope::HostWide])
    );

    let deadline = Instant::now() + WAIT_DURATION;
    let grant_ended_change = loop {
        let session_folder_change = change_receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("the terminal hears the end of the grant");
        if session_folder_change.folder_event.is_some() {
            break session_folder_change;
        }
    };
    assert_eq!(
        grant_ended_change,
        SessionFolderChange {
            mount_path: None,
            waiting_edits_change: WaitingEditsChange::Every {
                waiting_edits: Vec::new()
            },
            is_server_reachable: true,
            folder_event: Some(SessionFolderEvent::GrantEnded {
                waiting_edit_count: 0
            }),
        }
    );
    assert!(!mounted_file.exists());
    assert_eq!(
        list_entry_names(&laptop.get_mount_path()),
        Vec::<String>::new()
    );
    assert!(matches!(laptop.open_folder(), RouterResult::Error(_)));
}

#[test]
fn a_terminal_that_follows_a_closed_folder_does_not_hold_back_a_router_restart() {
    let test_session = start_session_folder_test_session();
    let laptop = Laptop::start(&test_session);
    let (change_sender, change_receiver) = mpsc::channel::<SessionFolderChange>();
    let followed_directory = laptop.runtime_directory.clone();
    let follow_thread = std::thread::spawn(move || {
        follow_session_folder(
            &followed_directory,
            "desk",
            |_| true,
            |session_folder_change| change_sender.send(session_folder_change).is_ok(),
        )
        .is_err()
    });
    assert_eq!(
        change_receiver.recv_timeout(WAIT_DURATION),
        Ok(SessionFolderChange {
            mount_path: None,
            waiting_edits_change: WaitingEditsChange::Every {
                waiting_edits: Vec::new()
            },
            is_server_reachable: true,
            folder_event: None,
        })
    );

    assert_eq!(
        send_router_request(
            &mut connect_to_router(&laptop.runtime_directory),
            RouterRequestKind::Restart,
        ),
        RouterResult::Restarting
    );

    assert_eq!(
        change_receiver.recv_timeout(WAIT_DURATION),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    assert!(follow_thread.join().expect("the follow ends"));
}

/// A measurement: the time until an app reads a file when the viewer's router
/// restarts right before the read. On Linux the restart mounts the folder
/// again, a read in that time ends with an error, and the app here reads again.
/// Run it on a release build with `--nocapture`.
#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn the_time_a_read_waits_across_a_router_restart() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    for run in 1..=3 {
        write_file(
            &subject_folder.join(format!("notes-{run}.txt")),
            b"hello notes",
        );
    }
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    for run in 1..=3 {
        let mounted_file =
            laptop.resolve_mounted_path(&subject_folder.join(format!("notes-{run}.txt")));
        let restart_started_at = Instant::now();
        assert_eq!(
            send_router_request(
                &mut connect_to_router(&laptop.runtime_directory),
                RouterRequestKind::Restart,
            ),
            RouterResult::Restarting
        );

        wait_for_value(&Some(b"hello notes".to_vec()), || {
            std::fs::read(&mounted_file).ok()
        });

        eprintln!(
            "read across a router restart, run {run}: {:?}",
            restart_started_at.elapsed()
        );
        // The next restart is asked of the router that this one started.
        std::thread::sleep(Duration::from_secs(3));
    }
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn a_killed_router_leaves_no_dead_mount_for_the_next_router() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("notes.txt"), b"hello notes");
    let mut laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();

    laptop.replace_killed_router();

    laptop.assert_folder_opens();
    assert_eq!(
        std::fs::read(laptop.resolve_mounted_path(&subject_folder.join("notes.txt")))
            .expect("the file reads"),
        b"hello notes"
    );
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn a_restarted_viewer_router_serves_the_same_folder_again() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("notes.txt"), b"hello notes");
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_file = laptop.resolve_mounted_path(&subject_folder.join("notes.txt"));
    let mut held_file = std::fs::File::open(&mounted_file).expect("the file opens");

    let endpoint_path = resolve_router_endpoint_path(&laptop.runtime_directory);
    let load_router_token = || {
        EndpointFile::load_from_path(&endpoint_path)
            .ok()
            .map(|endpoint| endpoint.connection_token.expose_secret().to_string())
    };
    let earlier_token = load_router_token();
    let restart_started_at = Instant::now();
    assert_eq!(
        send_router_request(
            &mut connect_to_router(&laptop.runtime_directory),
            RouterRequestKind::Restart,
        ),
        RouterResult::Restarting
    );
    wait_for_value(&Some(b"hello notes".to_vec()), || {
        let has_new_router =
            load_router_token().is_some_and(|router_token| Some(router_token) != earlier_token);
        if has_new_router {
            std::fs::read(&mounted_file).ok()
        } else {
            None
        }
    });
    eprintln!(
        "an app waits {} ms for the folder across a router restart",
        restart_started_at.elapsed().as_millis()
    );

    let mut held_bytes = Vec::new();
    let held_read = held_file
        .seek(SeekFrom::Start(0))
        .and_then(|_| held_file.read_to_end(&mut held_bytes));
    if cfg!(target_os = "macos") {
        held_read.expect("a file that was open before the restart still reads");
        assert_eq!(held_bytes, b"hello notes");
    }
    laptop.assert_folder_opens();
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn an_app_makes_renames_and_deletes_files_and_folders_on_desk() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    let desk_file = subject_folder.join("notes.txt");
    write_file(&desk_file, b"hello notes");
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);

    let new_file_path = mounted_folder.join(".notes.txt.new");
    std::fs::write(&new_file_path, b"a save by rename").expect("the new file is taken");
    std::fs::rename(&new_file_path, mounted_folder.join("notes.txt")).expect("the rename is taken");
    wait_for_value(&b"a save by rename".to_vec(), || {
        std::fs::read(&desk_file).expect("the desk file reads")
    });

    std::fs::create_dir(mounted_folder.join("drafts")).expect("the folder is made");
    std::fs::rename(
        mounted_folder.join("notes.txt"),
        mounted_folder.join("drafts/notes.txt"),
    )
    .expect("the file moves");
    std::os::unix::fs::symlink("drafts/notes.txt", mounted_folder.join("latest"))
        .expect("the link is made");
    assert_eq!(list_entry_names(&subject_folder), ["drafts", "latest"]);
    assert_eq!(
        std::fs::read_link(subject_folder.join("latest")).expect("desk holds the link"),
        Path::new("drafts/notes.txt")
    );
    assert_eq!(
        std::fs::read(mounted_folder.join("latest")).expect("the link reads"),
        b"a save by rename"
    );

    std::fs::remove_file(mounted_folder.join("latest")).expect("the link goes");
    std::fs::remove_file(mounted_folder.join("drafts/notes.txt")).expect("the file goes");
    std::fs::remove_dir(mounted_folder.join("drafts")).expect("the folder goes");
    assert_eq!(list_entry_names(&subject_folder), Vec::<String>::new());
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn an_app_sees_and_sets_the_real_mode_and_the_system_runs_no_program_of_the_folder() {
    use std::os::unix::fs::PermissionsExt;
    let set_mode = |entry_path: &Path, unix_mode: u32| {
        std::fs::set_permissions(entry_path, std::fs::Permissions::from_mode(unix_mode))
            .expect("the mode is set");
    };
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    let desk_file = subject_folder.join("run.sh");
    write_file(&desk_file, b"#!/bin/sh\nexit 0\n");
    set_mode(&desk_file, 0o755);
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);
    let mounted_file = mounted_folder.join("run.sh");
    assert_eq!(read_permission_bits(&mounted_file), 0o755);
    let run_error = Command::new(&mounted_file)
        .status()
        .expect_err("the system starts no program of the folder");
    assert_eq!(run_error.kind(), std::io::ErrorKind::PermissionDenied);

    for unix_mode in [0o600, 0o755, 0o644] {
        set_mode(&mounted_file, unix_mode);
        assert_eq!(read_permission_bits(&desk_file), unix_mode);
        assert_eq!(read_permission_bits(&mounted_file), unix_mode);
    }

    let deleted_file_path = mounted_folder.join("deleted.txt");
    let deleted_file = std::fs::File::create(&deleted_file_path).expect("the file is made");
    std::fs::remove_file(&deleted_file_path).expect("the file goes");
    deleted_file
        .set_permissions(std::fs::Permissions::from_mode(0o600))
        .expect("the mode of the open file is set");

    let new_file_path = mounted_folder.join("run.sh.new");
    std::fs::write(&new_file_path, b"exit 1").expect("the new file is taken");
    set_mode(&new_file_path, 0o755);
    std::fs::rename(&new_file_path, &mounted_file).expect("the rename is taken");
    wait_for_value(&b"exit 1".to_vec(), || {
        std::fs::read(&desk_file).expect("the desk file reads")
    });
    assert_eq!(read_permission_bits(&desk_file), 0o755);
}

/// The modification time of `entry_path`. A link is not followed.
fn read_modified_time(entry_path: &Path) -> std::time::SystemTime {
    std::fs::symlink_metadata(entry_path)
        .expect("the metadata reads")
        .modified()
        .expect("the entry has a modification time")
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn a_copy_that_keeps_its_times_and_its_mode_has_them_on_desk() {
    use std::os::unix::fs::PermissionsExt;
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);

    let laptop_folder = tempfile::tempdir().expect("a folder of the laptop");
    let source_folder = laptop_folder.path().join("tree");
    std::fs::create_dir(&source_folder).expect("the folder is made");
    let source_file = source_folder.join("run.sh");
    let old_time = std::time::UNIX_EPOCH + Duration::from_nanos(1_000_000_000_123_456_000);
    write_file(&source_file, b"exit 0");
    std::fs::set_permissions(&source_file, std::fs::Permissions::from_mode(0o755))
        .expect("the mode is set");
    for source_path in [&source_file, &source_folder] {
        std::fs::File::open(source_path)
            .and_then(|opened_source| opened_source.set_modified(old_time))
            .expect("the time is set");
    }
    let archive_path = laptop_folder.path().join("tree.tar");
    run_program(
        "tar",
        &[
            "-cf".as_ref(),
            archive_path.as_os_str(),
            "-C".as_ref(),
            laptop_folder.path().as_os_str(),
            "tree".as_ref(),
        ],
    );

    run_program(
        "cp",
        &[
            "-p".as_ref(),
            source_file.as_os_str(),
            mounted_folder.join("copied.sh").as_os_str(),
        ],
    );
    run_program(
        "cp",
        &[
            "-a".as_ref(),
            source_folder.as_os_str(),
            mounted_folder.join("copied").as_os_str(),
        ],
    );
    run_program(
        "tar",
        &[
            "-xf".as_ref(),
            archive_path.as_os_str(),
            "-C".as_ref(),
            mounted_folder.as_os_str(),
        ],
    );
    run_program(
        "python3",
        &[
            "-c".as_ref(),
            "import shutil, sys; shutil.copy2(sys.argv[1], sys.argv[2])".as_ref(),
            source_file.as_os_str(),
            mounted_folder.join("copied-by-python.sh").as_os_str(),
        ],
    );

    for (file_name, kept_time) in [
        ("copied.sh", old_time),
        ("copied/run.sh", old_time),
        ("copied-by-python.sh", old_time),
        // The archive holds whole seconds.
        (
            "tree/run.sh",
            std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000),
        ),
    ] {
        let desk_path = subject_folder.join(file_name);
        let read_kept_file = || {
            (
                std::fs::read(&desk_path).expect("the desk file reads"),
                read_modified_time(&desk_path),
                read_permission_bits(&desk_path),
            )
        };
        wait_for_value(&(b"exit 0".to_vec(), kept_time, 0o755), read_kept_file);
        assert_eq!(
            read_modified_time(&mounted_folder.join(file_name)),
            kept_time,
            "{file_name}"
        );
    }
    assert_eq!(read_modified_time(&subject_folder.join("copied")), old_time);
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn an_app_reads_and_saves_read_files_while_the_link_is_down_and_desk_gets_the_saves() {
    use std::io::Write;
    let mut test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("notes.md"), b"notes");
    write_file(&subject_folder.join("unread.md"), &[b'u'; 4096]);
    let link_relay = start_link_relay(test_session.listener_address, Duration::ZERO);
    test_session.listener_address = link_relay.relay_address;
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_file = laptop.resolve_mounted_path(&subject_folder.join("notes.md"));
    let mounted_folder = mounted_file.parent().expect("the file has a folder");
    assert_eq!(list_entry_names(mounted_folder), ["notes.md", "unread.md"]);
    assert_eq!(
        std::fs::read(&mounted_file).expect("the file reads"),
        b"notes"
    );

    link_relay.take_link_down();
    let offline_start = Instant::now();
    assert_eq!(list_entry_names(mounted_folder), ["notes.md", "unread.md"]);
    assert_eq!(
        std::fs::read(&mounted_file).expect("the file reads"),
        b"notes"
    );
    std::fs::OpenOptions::new()
        .append(true)
        .open(&mounted_file)
        .and_then(|mut opened_file| {
            opened_file.write_all(b" and more")?;
            opened_file.sync_all()
        })
        .expect("the file is saved");
    let temporary_file = mounted_folder.join("list.md.tmp");
    std::fs::write(&temporary_file, b"list").expect("the new file is written");
    std::fs::rename(&temporary_file, mounted_folder.join("list.md"))
        .expect("the new file is renamed");
    assert_eq!(
        list_entry_names(mounted_folder),
        ["list.md", "notes.md", "unread.md"]
    );
    assert_eq!(
        std::fs::read(&mounted_file).expect("the file reads"),
        b"notes and more"
    );
    let offline_duration = offline_start.elapsed();
    assert!(
        offline_duration < Duration::from_secs(3),
        "{offline_duration:?}"
    );
    let read_error =
        std::fs::read(mounted_folder.join("unread.md")).expect_err("the bytes are not held");
    assert_eq!(read_error.raw_os_error(), Some(libc::EHOSTDOWN));
    let folder_error =
        std::fs::create_dir(mounted_folder.join("made")).expect_err("the folder is not made");
    assert_eq!(folder_error.raw_os_error(), Some(libc::EHOSTDOWN));

    link_relay.bring_link_up();
    wait_for_value(&b"notes and more".to_vec(), || {
        std::fs::read(subject_folder.join("notes.md")).expect("desk reads the file")
    });
    wait_for_value(&Some(b"list".to_vec()), || {
        std::fs::read(subject_folder.join("list.md")).ok()
    });
    assert_eq!(
        list_entry_names(&subject_folder),
        ["list.md", "notes.md", "unread.md"]
    );
    wait_for_value(&Some(vec![b'u'; 4096]), || {
        std::fs::read(mounted_folder.join("unread.md")).ok()
    });
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn an_app_sets_a_time_before_1970_and_a_present_time() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    let desk_path = subject_folder.join("notes.txt");
    write_file(&desk_path, b"bytes");
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_file = laptop.resolve_mounted_path(&desk_path);
    let old_time = std::time::UNIX_EPOCH - Duration::from_millis(1_500);

    std::fs::File::open(&mounted_file)
        .and_then(|opened_file| opened_file.set_modified(old_time))
        .expect("the time is set");
    assert_eq!(read_modified_time(&desk_path), old_time);

    run_program("touch", &[mounted_file.as_os_str()]);
    let age_after_touch = std::time::SystemTime::now()
        .duration_since(read_modified_time(&desk_path))
        .unwrap_or_default();
    assert!(age_after_touch < Duration::from_secs(60));
    assert_eq!(std::fs::read(&desk_path).expect("the file reads"), b"bytes");
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn a_file_keeps_its_owner_and_takes_no_second_name() {
    use std::os::unix::fs::MetadataExt;
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    let desk_path = subject_folder.join("notes.txt");
    write_file(&desk_path, b"bytes");
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_file = laptop.resolve_mounted_path(&desk_path);
    let shown_metadata = std::fs::metadata(&mounted_file).expect("the metadata reads");
    let (own_user_id, own_group_id) = (shown_metadata.uid(), shown_metadata.gid());

    std::os::unix::fs::chown(&mounted_file, Some(own_user_id), Some(own_group_id))
        .expect("the shown owner is taken");
    for (user_id, group_id) in [
        (Some(own_user_id + 1), None),
        (None, Some(own_group_id + 1)),
    ] {
        let chown_error = std::os::unix::fs::chown(&mounted_file, user_id, group_id)
            .expect_err("another owner is refused");
        assert_eq!(chown_error.kind(), std::io::ErrorKind::PermissionDenied);
    }
    let link_error = std::fs::hard_link(&mounted_file, mounted_file.with_file_name("second.txt"))
        .expect_err("a second name is refused");
    assert_eq!(link_error.raw_os_error(), Some(libc::ENOTSUP));
    assert_eq!(list_entry_names(&subject_folder), ["notes.txt"]);
}

/// The permission bits of `entry_path`.
fn read_permission_bits(entry_path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(entry_path)
        .expect("the metadata reads")
        .permissions()
        .mode()
        & 0o777
}

/// The error kind of an open of `file_path` for writing. `None` when it opens.
fn find_write_open_error(file_path: &Path) -> Option<std::io::ErrorKind> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(file_path)
        .err()
        .map(|open_error| open_error.kind())
}

/// Run `program` with `arguments`, and assert that it succeeds.
fn run_program(program: &str, arguments: &[&std::ffi::OsStr]) {
    let program_output = Command::new(program)
        .args(arguments)
        .output()
        .expect("the program starts");
    assert!(
        program_output.status.success(),
        "{program} {arguments:?}: {}",
        String::from_utf8_lossy(&program_output.stderr)
    );
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn a_read_only_file_that_an_app_makes_copies_or_moves_into_the_folder_reaches_desk() {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);

    let mut made_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o444)
        .open(mounted_folder.join("made"))
        .expect("the file is made");
    made_file
        .write_all(b"a cut and longer text")
        .expect("the bytes are taken");
    made_file.set_len(5).expect("the length is taken");
    made_file.sync_all().expect("the sync is taken");
    drop(made_file);

    let laptop_folder = tempfile::tempdir().expect("a folder of the laptop");
    let copied_path = laptop_folder.path().join("copied");
    let moved_path = laptop_folder.path().join("moved");
    for laptop_path in [&copied_path, &moved_path] {
        write_file(laptop_path, b"from the laptop");
        std::fs::set_permissions(laptop_path, std::fs::Permissions::from_mode(0o444))
            .expect("the mode is set");
    }
    run_program("cp", &[copied_path.as_os_str(), mounted_folder.as_os_str()]);
    run_program("mv", &[moved_path.as_os_str(), mounted_folder.as_os_str()]);
    assert!(!moved_path.exists());

    for (file_name, file_bytes) in [
        ("made", b"a cut".as_slice()),
        ("copied", b"from the laptop"),
        ("moved", b"from the laptop"),
    ] {
        let desk_path = subject_folder.join(file_name);
        wait_for_value(&file_bytes.to_vec(), || {
            std::fs::read(&desk_path).expect("the desk file reads")
        });
        assert_eq!(read_permission_bits(&desk_path), 0o444, "{file_name}");
        assert_eq!(
            find_write_open_error(&mounted_folder.join(file_name)),
            Some(std::io::ErrorKind::PermissionDenied),
            "{file_name}"
        );
    }
    assert_eq!(
        std::fs::File::create(mounted_folder.join("made"))
            .map(|_| ())
            .map_err(|create_error| create_error.kind()),
        Err(std::io::ErrorKind::PermissionDenied)
    );
    assert_eq!(
        std::fs::read(mounted_folder.join("made")).expect("the file reads"),
        b"a cut"
    );

    std::fs::set_permissions(
        mounted_folder.join("made"),
        std::fs::Permissions::from_mode(0o644),
    )
    .expect("the mode is set");
    std::fs::write(mounted_folder.join("made"), b"writable again").expect("the save is taken");
    wait_for_value(&b"writable again".to_vec(), || {
        std::fs::read(subject_folder.join("made")).expect("the desk file reads")
    });
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn a_file_that_the_desk_account_cannot_write_does_not_open_for_writing() {
    let test_session = start_session_folder_test_session();
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_file = laptop.resolve_mounted_path(Path::new("/etc/hosts"));

    assert_eq!(read_permission_bits(&mounted_file) & 0o200, 0);
    assert_eq!(
        find_write_open_error(&mounted_file),
        Some(std::io::ErrorKind::PermissionDenied)
    );
    assert_eq!(
        std::fs::read(&mounted_file).expect("the file reads"),
        std::fs::read("/etc/hosts").expect("the desk file reads")
    );
    let new_path = mounted_file.with_file_name("koshi-new-file");
    assert_eq!(
        std::fs::File::create_new(new_path)
            .map(|_| ())
            .map_err(|create_error| create_error.kind()),
        Err(std::io::ErrorKind::PermissionDenied)
    );
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn an_app_changes_no_name_in_a_folder_that_it_cannot_write_and_an_open_file_still_saves() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let denied = Some(std::io::ErrorKind::PermissionDenied);
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    let closed_folder = subject_folder.join("closed");
    std::fs::create_dir(&closed_folder).expect("the folder is made");
    write_file(&closed_folder.join("inside"), b"bytes");
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);
    let mounted_closed_folder = mounted_folder.join("closed");
    let mut open_file = std::fs::OpenOptions::new()
        .write(true)
        .open(mounted_closed_folder.join("inside"))
        .expect("the file opens");
    std::fs::set_permissions(
        &mounted_closed_folder,
        std::fs::Permissions::from_mode(0o555),
    )
    .expect("the mode is set");

    let find_error_kind = |change_result: std::io::Result<()>| {
        change_result.err().map(|change_error| change_error.kind())
    };
    for file_name in ["new", ".DS_Store", "desktop.ini"] {
        let make_result = std::fs::File::create_new(mounted_closed_folder.join(file_name));
        assert_eq!(
            find_error_kind(make_result.map(|_| ())),
            denied,
            "{file_name}"
        );
    }
    let inside_path = mounted_closed_folder.join("inside");
    for (change_name, change_result) in [
        (
            "a folder",
            std::fs::create_dir(mounted_closed_folder.join("new")),
        ),
        (
            "a link",
            std::os::unix::fs::symlink("inside", mounted_closed_folder.join("new")),
        ),
        ("a delete", std::fs::remove_file(&inside_path)),
        (
            "a rename out",
            std::fs::rename(&inside_path, mounted_folder.join("moved")),
        ),
    ] {
        assert_eq!(find_error_kind(change_result), denied, "{change_name}");
    }
    assert_eq!(list_entry_names(&mounted_closed_folder), ["inside"]);

    open_file.write_all(b"SAVED").expect("the bytes are taken");
    drop(open_file);
    wait_for_value(&b"SAVED".to_vec(), || {
        std::fs::read(closed_folder.join("inside")).expect("the desk file reads")
    });
    std::fs::set_permissions(&closed_folder, std::fs::Permissions::from_mode(0o700))
        .expect("the mode is set");
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn an_app_that_asks_for_its_access_gets_what_the_folder_shows() {
    use std::os::unix::fs::PermissionsExt;
    let set_mode = |desk_path: &Path, unix_mode| {
        std::fs::set_permissions(desk_path, std::fs::Permissions::from_mode(unix_mode))
            .expect("the mode is set");
    };
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    for (file_name, unix_mode) in [("writable", 0o644), ("read-only", 0o444)] {
        write_file(&subject_folder.join(file_name), b"bytes");
        set_mode(&subject_folder.join(file_name), unix_mode);
    }
    let closed_folder = subject_folder.join("closed");
    std::fs::create_dir(&closed_folder).expect("the folder is made");
    write_file(&closed_folder.join("inside"), b"bytes");
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);

    for (file_name, asked_access, exit_code) in [
        ("writable", "-r", 0),
        ("writable", "-w", 0),
        ("writable", "-x", 1),
        ("read-only", "-r", 0),
        ("read-only", "-w", 1),
    ] {
        let test_status = Command::new("test")
            .arg(asked_access)
            .arg(mounted_folder.join(file_name))
            .status()
            .expect("the program starts");
        assert_eq!(
            test_status.code(),
            Some(exit_code),
            "{file_name} {asked_access}"
        );
    }

    let mounted_closed_folder = mounted_folder.join("closed");
    assert_eq!(list_entry_names(&mounted_closed_folder), ["inside"]);
    set_mode(&closed_folder, 0o300);
    wait_for_value(&Some(std::io::ErrorKind::PermissionDenied), || {
        std::fs::read_dir(&mounted_closed_folder)
            .err()
            .map(|list_error| list_error.kind())
    });
    set_mode(&closed_folder, 0o700);
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn an_app_that_syncs_a_file_hears_that_desk_refused_its_last_save() {
    use std::io::Write;
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    let desk_path = subject_folder.join("report.txt");
    write_file(&desk_path, b"old bytes");
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_file = laptop.resolve_mounted_path(&desk_path);
    let save_and_sync = |file_bytes: &[u8]| {
        let mut app_file = std::fs::OpenOptions::new()
            .write(true)
            .open(&mounted_file)
            .expect("the file opens");
        app_file.write_all(file_bytes).expect("the bytes are taken");
        app_file
            .sync_all()
            .err()
            .map(|sync_error| sync_error.kind())
    };

    test_session.set_desk_refusing_saves(true);
    assert_eq!(save_and_sync(b"new bytes"), None);
    wait_for_value(&Some(std::io::ErrorKind::PermissionDenied), || {
        save_and_sync(b"new bytes")
    });
    test_session.set_desk_refusing_saves(false);
    wait_for_value(&b"new bytes".to_vec(), || {
        let _ = save_and_sync(b"new bytes");
        std::fs::read(&desk_path).expect("the desk file reads")
    });
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn an_app_reads_many_small_files_over_a_slow_link_without_one_round_trip_for_each() {
    let mut test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    let list_file_paths = |folder_path: &Path| -> Vec<PathBuf> {
        list_entry_names(folder_path)
            .iter()
            .flat_map(|folder_name| {
                let inner_folder = folder_path.join(folder_name);
                list_entry_names(&inner_folder)
                    .into_iter()
                    .map(move |file_name| inner_folder.join(file_name))
            })
            .collect()
    };
    for folder_number in 0..20 {
        let folder_path = subject_folder.join(format!("d{folder_number:02}"));
        std::fs::create_dir(&folder_path).expect("the folder is made");
        for file_number in 0..20 {
            write_file(
                &folder_path.join(format!("{file_number:02}.txt")),
                format!("{folder_number} {file_number}").as_bytes(),
            );
        }
    }
    let link_relay = start_link_relay(test_session.listener_address, Duration::from_millis(50));
    test_session.listener_address = link_relay.relay_address;
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);

    let walk_start = Instant::now();
    let read_texts: Vec<String> = list_file_paths(&mounted_folder)
        .iter()
        .map(|file_path| std::fs::read_to_string(file_path).expect("the file reads"))
        .collect();
    let walk_duration = walk_start.elapsed();

    let expected_texts: Vec<String> = (0..20)
        .flat_map(|folder_number| {
            (0..20).map(move |file_number| format!("{folder_number} {file_number}"))
        })
        .collect();
    assert_eq!(read_texts, expected_texts);
    // One round trip of 100 ms for each of the 400 files takes 40 s at least.
    assert!(walk_duration < Duration::from_secs(40), "{walk_duration:?}");
}

/// The output of git in `folder_path`, with no configuration of this machine.
fn run_git(folder_path: &Path, git_arguments: &[&str]) -> String {
    let git_output = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=user", "-c", "user.email=user@example.com"])
        .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false", "-C"])
        .arg(folder_path)
        .args(git_arguments)
        .output()
        .expect("git starts");
    assert!(
        git_output.status.success(),
        "git {git_arguments:?}: {}",
        String::from_utf8_lossy(&git_output.stderr)
    );
    String::from_utf8_lossy(&git_output.stdout).into_owned()
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn a_repository_with_a_program_is_clean_in_the_mounted_folder_and_on_desk() {
    use std::os::unix::fs::PermissionsExt;
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    let laptop_folder = tempfile::tempdir().expect("a folder of the laptop");
    let source_folder = laptop_folder.path().join("source");
    std::fs::create_dir(&source_folder).expect("the folder is made");
    run_git(&source_folder, &["init", "--quiet"]);
    let program_path = source_folder.join("run.sh");
    write_file(&program_path, b"exit 0");
    std::fs::set_permissions(&program_path, std::fs::Permissions::from_mode(0o755))
        .expect("the mode is set");
    write_file(&source_folder.join("notes.txt"), b"notes");
    run_git(&source_folder, &["add", "."]);
    run_git(
        &source_folder,
        &["commit", "--quiet", "--message", "a program"],
    );
    let source_text = source_folder.to_str().expect("the path is text");
    run_git(
        &subject_folder,
        &["clone", "--quiet", source_text, "made-on-desk"],
    );

    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);
    run_git(
        &mounted_folder,
        &["clone", "--quiet", source_text, "made-on-laptop"],
    );

    for clone_name in ["made-on-desk", "made-on-laptop"] {
        for clones_folder in [&mounted_folder, &subject_folder] {
            wait_for_value(&String::new(), || {
                run_git(&clones_folder.join(clone_name), &["status", "--porcelain"])
            });
        }
        assert_eq!(
            run_git(
                &subject_folder.join(clone_name),
                &["config", "core.fileMode"]
            ),
            "true\n",
            "{clone_name}"
        );
    }
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn git_commits_in_the_mounted_folder_and_desk_holds_every_object() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);
    run_git(&mounted_folder, &["init", "--quiet"]);
    for commit_number in 1..=20 {
        std::fs::write(
            mounted_folder.join("notes.txt"),
            format!("the text of commit {commit_number}"),
        )
        .expect("the save is taken");
        run_git(&mounted_folder, &["add", "notes.txt"]);
        let commit_message = format!("commit {commit_number}");
        run_git(
            &mounted_folder,
            &["commit", "--quiet", "--message", &commit_message],
        );
    }

    let count_desk_objects = || {
        let object_count = run_git(&subject_folder, &["count-objects"]);
        object_count.split(' ').next().map(str::to_string)
    };
    wait_for_value(&Some("60".to_string()), count_desk_objects);
    wait_for_value(&true, || {
        Command::new("git")
            .arg("-C")
            .arg(&subject_folder)
            .args(["fsck", "--full", "--strict"])
            .output()
            .expect("git starts")
            .status
            .success()
    });
    assert_eq!(
        run_git(&subject_folder, &["rev-list", "--count", "HEAD"]),
        "20\n"
    );
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn an_app_hears_new_bytes_of_a_file_that_it_cannot_write() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    let desk_path = subject_folder.join("log.txt");
    let mut desk_file = std::fs::File::create(&desk_path).expect("the desk file is made");
    desk_file
        .write_all(b"line 1\n")
        .expect("the desk file is written");
    std::fs::set_permissions(&desk_path, std::fs::Permissions::from_mode(0o444))
        .expect("the mode is set");
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);
    assert_eq!(list_entry_names(&mounted_folder), ["log.txt"]);
    let read_mounted_log =
        || std::fs::read(mounted_folder.join("log.txt")).expect("the file reads");
    assert_eq!(read_mounted_log(), b"line 1\n");
    let (event_sender, event_receiver) = mpsc::channel();
    let mut app_watcher = notify::recommended_watcher(move |watch_result: notify::Result<_>| {
        let _ = event_sender.send(watch_result);
    })
    .expect("the app can watch");
    notify::Watcher::watch(
        &mut app_watcher,
        &mounted_folder,
        notify::RecursiveMode::NonRecursive,
    )
    .expect("the app watches the folder");
    while event_receiver.try_recv().is_ok() {}

    // The desk program does not close its file.
    desk_file
        .write_all(b"line 2\n")
        .expect("the desk file is written");

    let deadline = Instant::now() + WAIT_DURATION;
    loop {
        let watch_event: notify::Event = event_receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("the app hears of the change")
            .expect("the watch works");
        let is_naming_file = watch_event
            .paths
            .iter()
            .any(|event_path| event_path.ends_with("log.txt"));
        if is_naming_file && !watch_event.kind.is_access() {
            break;
        }
    }
    wait_for_value(&b"line 1\nline 2\n".to_vec(), read_mounted_log);
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn a_large_file_reads_and_saves_with_the_same_bytes() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    let large_bytes: Vec<u8> = (0..5_000_003u32)
        .map(|byte_index| (byte_index.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    write_file(&subject_folder.join("large.bin"), &large_bytes);
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);

    assert!(
        std::fs::read(mounted_folder.join("large.bin")).expect("the file reads") == large_bytes,
        "the file reads with other bytes"
    );
    std::fs::write(mounted_folder.join("copy.bin"), &large_bytes).expect("the copy is taken");
    wait_for_value(&true, || {
        std::fs::read(subject_folder.join("copy.bin"))
            .is_ok_and(|copy_bytes| copy_bytes == large_bytes)
    });
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn a_file_with_the_name_of_another_system_s_own_file_reaches_desk() {
    let file_names: &[&str] = if cfg!(target_os = "macos") {
        &["Thumbs.db", "desktop.ini"]
    } else {
        &["._notes.txt", ".DS_Store", "Thumbs.db", "desktop.ini"]
    };
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);

    for file_name in file_names {
        std::fs::write(mounted_folder.join(file_name), b"for desk").expect("the file is taken");
    }

    for file_name in file_names {
        wait_for_value(&Some(b"for desk".to_vec()), || {
            std::fs::read(subject_folder.join(file_name)).ok()
        });
    }
}

#[test]
#[cfg(target_os = "macos")]
#[ignore = "mounts a folder"]
fn a_file_that_desk_has_under_a_macos_system_name_shows_desk_s_file() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    write_file(&subject_folder.join(".DS_Store"), b"tracked by git");
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);

    assert_eq!(
        std::fs::read(mounted_folder.join(".DS_Store")).expect("the file of desk reads"),
        b"tracked by git"
    );
}

#[test]
#[cfg(target_os = "macos")]
#[ignore = "mounts a folder"]
fn a_file_of_the_viewer_s_own_system_stays_on_the_viewer() {
    let system_file_names: &[&str] = &["._notes.txt", ".DS_Store"];
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);

    for file_name in system_file_names {
        std::fs::write(mounted_folder.join(file_name), b"for this machine")
            .expect("the file is taken");
    }
    std::fs::write(mounted_folder.join("report.txt"), b"for desk").expect("the file is taken");
    wait_for_value(&Some(b"for desk".to_vec()), || {
        std::fs::read(subject_folder.join("report.txt")).ok()
    });

    for file_name in system_file_names {
        assert_eq!(
            std::fs::read(mounted_folder.join(file_name)).expect("the file reads"),
            b"for this machine"
        );
    }
    assert_eq!(list_entry_names(&subject_folder), ["report.txt"]);
    assert!(laptop
        .get_mount_path()
        .join(".metadata_never_index")
        .exists());
}

#[test]
#[cfg(target_os = "macos")]
#[ignore = "mounts a folder"]
fn a_name_that_differs_from_the_stored_one_in_case_alone_names_no_file() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("README.md"), b"the stored name");
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let other_case_path = laptop.resolve_mounted_path(&subject_folder.join("readme.md"));

    assert_eq!(
        std::fs::read(&other_case_path).map_err(|read_error| read_error.kind()),
        Err(std::io::ErrorKind::NotFound)
    );
    assert_eq!(
        std::fs::File::create_new(&other_case_path)
            .map(|_| ())
            .map_err(|create_error| create_error.kind()),
        Err(std::io::ErrorKind::AlreadyExists)
    );
    assert_eq!(list_entry_names(&subject_folder), ["README.md"]);
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn an_app_that_waits_for_change_events_hears_each_change_on_desk() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("notes.txt"), b"hello notes");
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);
    assert_eq!(list_entry_names(&mounted_folder), ["notes.txt"]);

    let (event_sender, event_receiver) = mpsc::channel();
    let mut app_watcher = notify::recommended_watcher(move |watch_result: notify::Result<_>| {
        let _ = event_sender.send(watch_result);
    })
    .expect("the app can watch");
    notify::Watcher::watch(
        &mut app_watcher,
        &mounted_folder,
        notify::RecursiveMode::NonRecursive,
    )
    .expect("the app watches the folder");

    type DeskChange = fn(&Path);
    let desk_changes: [(&str, DeskChange); 8] = [
        ("notes.txt", |folder| {
            write_file(&folder.join("notes.txt"), b"alice wrote this")
        }),
        ("new.txt", |folder| {
            write_file(&folder.join("new.txt"), b"a new file here.")
        }),
        ("made", |folder| {
            std::fs::create_dir(folder.join("made")).expect("the desk folder is made");
        }),
        ("link", |folder| {
            std::os::unix::fs::symlink("new.txt", folder.join("link"))
                .expect("the desk link is made");
        }),
        ("new.txt", |folder| {
            let read_only = std::os::unix::fs::PermissionsExt::from_mode(0o400);
            std::fs::set_permissions(folder.join("new.txt"), read_only)
                .expect("the desk mode changes");
        }),
        ("moved.txt", |folder| {
            std::fs::rename(folder.join("new.txt"), folder.join("moved.txt"))
                .expect("the desk file moves");
        }),
        ("notes.txt", |folder| {
            std::fs::remove_file(folder.join("notes.txt")).expect("the desk file goes");
        }),
        ("made", |folder| {
            std::fs::remove_dir(folder.join("made")).expect("the desk folder goes");
        }),
    ];
    for (change_index, (entry_name, change_on_desk)) in desk_changes.into_iter().enumerate() {
        while event_receiver.try_recv().is_ok() {}
        change_on_desk(&subject_folder);
        let deadline = Instant::now() + WAIT_DURATION;
        loop {
            let watch_event: notify::Event = event_receiver
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| {
                    panic!("the app hears no event of change {change_index}, about {entry_name}")
                })
                .expect("the watch works");
            let is_naming_entry = watch_event
                .paths
                .iter()
                .any(|event_path| event_path.ends_with(entry_name));
            if is_naming_entry && !watch_event.kind.is_access() {
                break;
            }
        }
    }
    wait_for_value(&vec!["link".to_string(), "moved.txt".to_string()], || {
        list_entry_names(&mounted_folder)
    });
}

/// Give the mounted file `file_path` the content `content_bytes` in place.
fn save_in_place(file_path: &Path, content_bytes: &[u8]) {
    std::fs::write(file_path, content_bytes).expect("the file is saved");
}

/// Give the mounted file `file_path` the content `content_bytes` in place, and
/// wait until the folder holds it.
fn save_and_sync(file_path: &Path, content_bytes: &[u8]) {
    use std::io::Write;
    std::fs::File::create(file_path)
        .and_then(|mut saved_file| {
            saved_file.write_all(content_bytes)?;
            saved_file.sync_all()
        })
        .expect("the file is saved");
}

/// One way a program changes `notes.md` in the mounted folder, the name it
/// leaves the change in on desk, and the bytes of that name. `None` for a name
/// that desk no longer has.
struct MountedChange {
    change_name: &'static str,
    run: fn(&Path),
    desk_name: &'static str,
    desk_bytes: Option<&'static [u8]>,
}

const MOUNTED_CHANGES: &[MountedChange] = &[
    MountedChange {
        change_name: "append",
        run: |folder| {
            use std::io::Write;
            std::fs::OpenOptions::new()
                .append(true)
                .open(folder.join("notes.md"))
                .and_then(|mut opened_file| {
                    opened_file.write_all(b"!")?;
                    opened_file.sync_all()
                })
                .expect("the bytes are added");
        },
        desk_name: "notes.md",
        desk_bytes: Some(b"notes!"),
    },
    MountedChange {
        change_name: "save by rename",
        run: |folder| {
            save_in_place(&folder.join("notes.tmp"), b"renamed over");
            std::fs::rename(folder.join("notes.tmp"), folder.join("notes.md"))
                .expect("the file is renamed");
        },
        desk_name: "notes.md",
        desk_bytes: Some(b"renamed over"),
    },
    MountedChange {
        change_name: "vim :wq",
        run: |folder| {
            use std::os::unix::fs::PermissionsExt;
            let file_path = folder.join("notes.md");
            let backup_path = folder.join("notes.md~");
            std::fs::rename(&file_path, &backup_path).expect("the backup is made");
            save_in_place(&file_path, b"saved by vim");
            std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o644))
                .expect("the mode is set");
            std::fs::remove_file(&backup_path).expect("the backup is deleted");
        },
        desk_name: "notes.md",
        desk_bytes: Some(b"saved by vim"),
    },
    MountedChange {
        change_name: "sed -i",
        run: |folder| {
            let script = std::ffi::OsStr::new("s/saved by vim/saved by sed/");
            let file_path = folder.join("notes.md");
            let mut arguments = vec![std::ffi::OsStr::new("-i")];
            if cfg!(target_os = "macos") {
                arguments.push(std::ffi::OsStr::new(""));
            }
            arguments.extend([script, file_path.as_os_str()]);
            run_program("sed", &arguments);
        },
        desk_name: "notes.md",
        desk_bytes: Some(b"saved by sed"),
    },
    MountedChange {
        change_name: "new file",
        run: |folder| save_in_place(&folder.join("new.md"), b"new"),
        desk_name: "new.md",
        desk_bytes: Some(b"new"),
    },
    MountedChange {
        change_name: "chmod",
        run: |folder| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                folder.join("new.md"),
                std::fs::Permissions::from_mode(0o600),
            )
            .expect("the mode is set");
        },
        desk_name: "new.md",
        desk_bytes: Some(b"new"),
    },
    MountedChange {
        change_name: "delete",
        run: |folder| {
            std::fs::remove_file(folder.join("new.md")).expect("the file is deleted");
        },
        desk_name: "new.md",
        desk_bytes: None,
    },
];

/// The link passes no byte and closes no connection. Each change of a program in
/// the mounted folder ends inside [`SILENT_CHANGE_LIMIT`], and desk has it after
/// the link returns.
#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn a_program_saves_in_the_mounted_folder_soon_on_a_silent_link() {
    let mut test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("notes.md"), b"notes");
    let link_relay = start_link_relay(test_session.listener_address, Duration::ZERO);
    test_session.listener_address = link_relay.relay_address;
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);

    for mounted_change in MOUNTED_CHANGES {
        let change_name = mounted_change.change_name;
        // The viewer holds the listing and the bytes that the change needs.
        for entry_name in list_entry_names(&mounted_folder) {
            std::fs::read(mounted_folder.join(entry_name)).expect("the file reads");
        }

        link_relay.drop_every_byte();
        let change_start = Instant::now();
        (mounted_change.run)(&mounted_folder);
        let elapsed = change_start.elapsed();
        assert!(
            elapsed < SILENT_CHANGE_LIMIT,
            "{change_name} took {elapsed:?}"
        );

        link_relay.restore_every_byte();
        wait_for_value(&mounted_change.desk_bytes.map(<[u8]>::to_vec), || {
            std::fs::read(subject_folder.join(mounted_change.desk_name)).ok()
        });
        wait_for_value(&Some(list_entry_names(&subject_folder).len()), || {
            std::fs::read_dir(&mounted_folder).ok().map(Iterator::count)
        });
    }
}

/// The calls of a program that failed with an input/output error, while another
/// thread lists, stats and reads everything in `mounted_folder` until
/// `run_outage` returns. Each entry is the call and its error.
///
/// Linux 6.19 gives a program an input/output error for every failed read of a
/// file, whatever error koshi answers. On Linux the list leaves reads out.
fn list_io_errors_during(mounted_folder: &Path, run_outage: impl FnOnce()) -> Vec<String> {
    let is_done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let mut io_errors = Vec::new();
            let mut note = |call_name: &str, call_error: std::io::Error| {
                if call_error.raw_os_error() == Some(libc::EIO) {
                    io_errors.push(format!("{call_name}: {call_error}"));
                }
            };
            while !is_done.load(Ordering::SeqCst) {
                if let Err(call_error) = std::fs::metadata(mounted_folder) {
                    note("stat of the folder", call_error);
                }
                match std::fs::read_dir(mounted_folder) {
                    Ok(folder_entries) => {
                        for folder_entry in folder_entries {
                            match folder_entry {
                                Ok(folder_entry) => match std::fs::read(folder_entry.path()) {
                                    Err(call_error) if !cfg!(target_os = "linux") => {
                                        note("read", call_error);
                                    }
                                    _ => {}
                                },
                                Err(call_error) => note("next name", call_error),
                            }
                        }
                    }
                    Err(call_error) => note("list", call_error),
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            io_errors
        });
        // A failed step of the outage ends the reader too.
        let outage_outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run_outage));
        is_done.store(true, Ordering::SeqCst);
        if let Err(outage_panic) = outage_outcome {
            std::panic::resume_unwind(outage_panic);
        }
        reader.join().expect("the reader ends")
    })
}

/// Over 200 outages, with a delete on each side, a rename and an edit in each
/// one, koshi answers no list, stat or read in the mounted folder with an
/// input/output error. The log of the router has one line for each such answer.
/// Every second link goes silent, and the others close.
#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn no_call_in_the_mounted_folder_fails_with_an_io_error_over_200_outages() {
    let mut test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("kept.md"), b"kept");
    let link_relay = start_link_relay(test_session.listener_address, Duration::ZERO);
    test_session.listener_address = link_relay.relay_address;
    let mut laptop = Laptop::start(&test_session);
    // The run lasts longer than the default idle time of a folder with no terminal.
    write_test_config(
        &laptop.home_directory,
        "version 2\nremote-server \"desk\" {\n    session-folder-idle-minutes 10080\n}\n\
         logging {\n    enabled #true\n    level \"error\"\n}\n",
    );
    // The router reads the `logging` block at its start.
    laptop.replace_killed_router();
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);
    let router_log_path =
        resolve_log_directory_under_home(&laptop.home_directory).join("koshi-log-router.log");

    for outage_number in 0..200 {
        let is_silent = outage_number % 2 == 1;
        for entry_name in ["desk-gone.md", "laptop-gone.md", "moved.md", "edited.md"] {
            write_file(&subject_folder.join(entry_name), b"before");
        }
        let _ = std::fs::remove_file(subject_folder.join("moved-to.md"));
        let desk_names = list_entry_names(&subject_folder);
        wait_for_value(&Some(desk_names.clone()), || {
            std::fs::read_dir(&mounted_folder)
                .ok()
                .map(|_| list_entry_names(&mounted_folder))
        });
        // `before` has the same bytes in each outage, so the time of the file
        // alone shows that the folder has the file that desk has now.
        for entry_name in &desk_names {
            wait_for_value(
                &read_modified_time(&subject_folder.join(entry_name)),
                || read_modified_time(&mounted_folder.join(entry_name)),
            );
            std::fs::read(mounted_folder.join(entry_name)).expect("the file reads");
        }

        let io_errors = list_io_errors_during(&mounted_folder, || {
            if is_silent {
                link_relay.drop_every_byte();
            } else {
                link_relay.take_link_down();
            }
            std::fs::remove_file(subject_folder.join("desk-gone.md")).expect("desk deletes");
            std::fs::remove_file(mounted_folder.join("laptop-gone.md")).expect("laptop deletes");
            std::fs::rename(
                mounted_folder.join("moved.md"),
                mounted_folder.join("moved-to.md"),
            )
            .expect("laptop renames");
            save_in_place(&mounted_folder.join("edited.md"), b"after");
            std::thread::sleep(Duration::from_millis(outage_number * 37 % 2500));
            if is_silent {
                link_relay.restore_every_byte();
            } else {
                link_relay.bring_link_up();
            }
            wait_for_value(&(Some(b"after".to_vec()), false, false, true), || {
                (
                    std::fs::read(subject_folder.join("edited.md")).ok(),
                    subject_folder.join("laptop-gone.md").exists(),
                    subject_folder.join("moved.md").exists(),
                    subject_folder.join("moved-to.md").exists(),
                )
            });
            std::thread::sleep(Duration::from_millis(500));
        });
        let router_log_text = std::fs::read_to_string(&router_log_path).unwrap_or_default();
        let logged_io_errors: Vec<&str> = router_log_text
            .lines()
            .filter(|log_line| log_line.contains("the session folder gave an input/output error"))
            .collect();
        assert_eq!(
            (io_errors, logged_io_errors),
            (Vec::<String>::new(), Vec::<&str>::new()),
            "outage {outage_number}; the log of the router:\n{router_log_text}"
        );
        if outage_number % 20 == 0 {
            eprintln!("outage {outage_number} gave no input/output error");
        }
    }
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn a_new_router_opens_the_folder_of_a_saved_file_that_waits_with_desk_away() {
    let mut test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("notes.md"), b"notes");
    let link_relay = start_link_relay(test_session.listener_address, Duration::ZERO);
    test_session.listener_address = link_relay.relay_address;
    let mut laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_file = laptop.resolve_mounted_path(&subject_folder.join("notes.md"));
    assert_eq!(
        std::fs::read(&mounted_file).expect("the file reads"),
        b"notes"
    );
    link_relay.take_link_down();
    save_and_sync(&mounted_file, b"saved with desk away");

    laptop.replace_killed_router();

    wait_for_value(&Some(b"saved with desk away".to_vec()), || {
        std::fs::read(&mounted_file).ok()
    });
    laptop.assert_folder_opens_with_waiting_edits(1);
    let RouterResult::RemoteStatus {
        waiting_edit_counts,
        ..
    } = send_router_request(
        &mut connect_to_router(&laptop.runtime_directory),
        RouterRequestKind::RemoteStatus,
    )
    else {
        panic!("the router answers its remote status");
    };
    assert_eq!(
        waiting_edit_counts,
        Some(Box::from([
            koshi_ipc::session_folder::FolderWaitingEditCount {
                folder_name: "desk".to_string(),
                waiting_edit_count: 1,
            }
        ]))
    );
    let folder_output = build_koshi_command_at(
        Path::new(env!("CARGO_BIN_EXE_koshi")),
        &laptop.home_directory,
    )
    .args(["folder", "desk"])
    .output()
    .expect("koshi runs");
    assert_eq!(
        String::from_utf8_lossy(&folder_output.stdout),
        format!("{}\n", laptop.get_mount_path().display())
    );
    assert_eq!(
        String::from_utf8_lossy(&folder_output.stderr),
        "1 edit waits for desk. Each terminal attached to desk shows a card for it.\n"
    );
}

/// The names of `folder_path` are refused when the folder opens.
fn assert_folder_does_not_open(folder_path: &Path) {
    let open_error = std::fs::read_dir(folder_path).expect_err("the folder does not open");
    assert_eq!(open_error.kind(), std::io::ErrorKind::PermissionDenied);
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn a_folder_of_a_new_router_with_desk_away_is_never_taken_for_a_whole_folder() {
    let mut test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    for file_name in ["held.md", "unread.md"] {
        write_file(&subject_folder.join(file_name), &[b'x'; 300 * 1024]);
    }
    let link_relay = start_link_relay(test_session.listener_address, Duration::ZERO);
    test_session.listener_address = link_relay.relay_address;
    let mut laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_folder = laptop.resolve_mounted_path(&subject_folder);
    let held_file = mounted_folder.join("held.md");
    std::fs::read(&held_file).expect("the file reads");
    link_relay.take_link_down();
    save_and_sync(&held_file, b"saved with desk away");
    laptop.replace_killed_router();
    wait_for_value(&Some(b"saved with desk away".to_vec()), || {
        std::fs::read(&held_file).ok()
    });
    let copy_folder = tempfile::tempdir().expect("the temp folder makes");
    write_file(
        &copy_folder.path().join("unread.md"),
        b"the only other copy",
    );

    if cfg!(target_os = "macos") {
        assert_folder_does_not_open(&mounted_folder);
    } else {
        let listed: Vec<Option<i32>> = std::fs::read_dir(&mounted_folder)
            .expect("the folder opens")
            .map(|folder_entry| {
                folder_entry
                    .err()
                    .and_then(|read_error| read_error.raw_os_error())
            })
            .collect();
        assert_eq!(listed, [None, Some(libc::EHOSTDOWN)]);
    }
    let mut source_path = mounted_folder.into_os_string();
    source_path.push("/");
    let rsync_status = Command::new("rsync")
        .args(["-a", "--delete"])
        .arg(&source_path)
        .arg(copy_folder.path())
        .status()
        .expect("rsync runs");

    assert!(!rsync_status.success());
    assert_eq!(
        std::fs::read(copy_folder.path().join("unread.md")).expect("the copy stays"),
        b"the only other copy"
    );
}

#[test]
#[ignore = "mounts a folder: needs fusermount3 on Linux"]
fn after_a_grant_ends_the_folder_command_names_the_copy_command_and_that_command_copies_the_edit() {
    let mut test_session = start_session_folder_test_session();
    let (subject_folder, _) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("no\u{1b}tes.md"), b"notes");
    let link_relay = start_link_relay(test_session.listener_address, Duration::ZERO);
    test_session.listener_address = link_relay.relay_address;
    let laptop = Laptop::start(&test_session);
    laptop.assert_folder_opens();
    let mounted_file = laptop.resolve_mounted_path(&subject_folder.join("no\u{1b}tes.md"));
    assert_eq!(
        std::fs::read(&mounted_file).expect("the file reads"),
        b"notes"
    );
    link_relay.take_link_down();
    save_and_sync(&mounted_file, b"saved with desk away");
    assert_eq!(
        send_router_request(
            &mut test_session.router_connection,
            RouterRequestKind::RevokeToken {
                identity: "viewer".to_string(),
                scope: None,
            },
        ),
        RouterResult::Revoked(vec![TokenScope::HostWide])
    );
    link_relay.bring_link_up();
    wait_for_value(&false, || std::fs::read(&mounted_file).is_ok());

    let RouterResult::Error(open_refusal) = laptop.open_folder() else {
        panic!("a folder of an ended grant does not open");
    };
    assert!(
        open_refusal.message.ends_with(
            ". 1 waiting edits stay on this machine; `koshi folder desk --keep <folder>` saves \
             copies"
        ),
        "{}",
        open_refusal.message
    );

    let keep_folder = tempfile::tempdir().expect("the temp folder makes");
    let keep_path = std::fs::canonicalize(keep_folder.path()).expect("the temp folder reads");
    for _ in 0..2 {
        let keep_output = laptop.run_keep_command(&keep_path);
        assert!(keep_output.status.success(), "{keep_output:?}");
        let printed_path = String::from_utf8(keep_output.stdout).expect("the path is UTF-8");
        assert!(
            printed_path.contains("notes") && !printed_path.contains('\u{1b}'),
            "{printed_path:?}"
        );
    }
    let kept_names = list_entry_names(&keep_path);
    assert_eq!(kept_names.len(), 2, "{kept_names:?}");
    for kept_name in kept_names {
        assert_eq!(
            std::fs::read(keep_path.join(kept_name)).expect("the copy reads"),
            b"saved with desk away"
        );
    }
}
