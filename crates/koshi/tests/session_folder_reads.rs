//! A production `SessionFolder` against a real router and its TLS
//! listener: shared dialing, kept listings, watched changes, a
//! router restart, an unreachable desk, and a revoked grant.

mod common;

use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(unix)]
use koshi_daemon::session_folder::SessionFolderSignal;
use koshi_daemon::session_folder::{SessionFolderError, ROOT_ENTRY_ID};
use koshi_ipc::endpoint::EndpointFile;
use koshi_ipc::file_service::FileEntryKind;
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::router::{resolve_router_endpoint_path, RouterRequestKind, RouterResult};
#[cfg(unix)]
use koshi_ipc::session_folder::HiddenNames;

use common::session_folder_desk::{
    lookup_subject_entry, make_subject_folder, path_names_of, sorted_entry_names,
    start_session_folder_test_session, write_file,
};
use common::{connect_to_router, send_router_request, WAIT_DURATION};

#[test]
fn two_threads_listing_a_fresh_folder_both_answer_the_same_root_listing() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _subject_name) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("notes.txt"), b"hello notes");
    let _ = path_names_of(&subject_folder);
    let folder = Arc::new(test_session.open_session_folder());
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let mut listing_threads = Vec::new();
    for _ in 0..2 {
        let folder = Arc::clone(&folder);
        let barrier = Arc::clone(&barrier);
        listing_threads.push(std::thread::spawn(move || {
            barrier.wait();
            folder.list_folder(ROOT_ENTRY_ID)
        }));
    }
    let mut listings: Vec<Vec<String>> = Vec::new();
    for listing_thread in listing_threads {
        let listing = listing_thread
            .join()
            .expect("the listing thread ends")
            .expect("the root listing answers");
        listings.push(sorted_entry_names(&listing));
    }
    assert_eq!(listings.len(), 2);
    assert_eq!(listings[0], listings[1]);
    let first_path_name = path_names_of(&subject_folder)[0].clone();
    assert!(
        listings[0].contains(&first_path_name),
        "the root listing holds the first path name: {:?}",
        listings[0]
    );
    // A call after the two listings answers on the same live connection.
    let subject_listing = folder.list_folder(lookup_subject_entry(&folder, &subject_folder));
    assert!(subject_listing.is_ok());
    folder.close();
}

#[test]
fn desk_change_to_watched_file_makes_next_range_read_return_new_bytes() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _subject_name) = make_subject_folder(&test_session);
    let file_path = subject_folder.join("notes.txt");
    write_file(&file_path, b"hello notes");
    let folder = test_session.open_session_folder();
    let subject_entry_id = lookup_subject_entry(&folder, &subject_folder);
    let subject_listing = folder
        .list_folder(subject_entry_id)
        .expect("the subject folder lists");
    assert_eq!(sorted_entry_names(&subject_listing), ["notes.txt"]);
    let notes_entry_id = folder
        .lookup_entry(subject_entry_id, "notes.txt")
        .expect("the notes file looks up")
        .entry_id;
    let mut first_bytes: Vec<u8> = Vec::new();
    folder
        .read_file_range(notes_entry_id, 0, 100, &mut first_bytes)
        .expect("the first read answers");
    assert_eq!(first_bytes, b"hello notes");
    write_file(&file_path, b"HELLO NOTES v2");
    let deadline = Instant::now() + WAIT_DURATION;
    let final_bytes = loop {
        let mut read_bytes: Vec<u8> = Vec::new();
        folder
            .read_file_range(notes_entry_id, 0, 100, &mut read_bytes)
            .expect("the range read answers");
        if read_bytes == b"HELLO NOTES v2" {
            break read_bytes;
        }
        assert!(
            Instant::now() < deadline,
            "the watched change never arrived: {:?}",
            String::from_utf8_lossy(&read_bytes)
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(final_bytes, b"HELLO NOTES v2");
    let current_attributes = folder
        .read_entry_attributes(notes_entry_id)
        .expect("the attributes read");
    assert_eq!(current_attributes.file_length_bytes, 14);
    assert_eq!(current_attributes.entry_kind, FileEntryKind::RegularFile);
    folder.close();
}

#[test]
fn second_list_folder_of_watched_folder_shows_the_added_file() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _subject_name) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("notes.txt"), b"hello notes");
    let folder = test_session.open_session_folder();
    let subject_entry_id = lookup_subject_entry(&folder, &subject_folder);
    let first_listing = folder
        .list_folder(subject_entry_id)
        .expect("the first listing answers");
    assert_eq!(sorted_entry_names(&first_listing), ["notes.txt"]);
    write_file(&subject_folder.join("added.txt"), b"new");
    let deadline = Instant::now() + WAIT_DURATION;
    let final_listing = loop {
        let listing = folder
            .list_folder(subject_entry_id)
            .expect("the folder lists");
        if sorted_entry_names(&listing) == ["added.txt", "notes.txt"] {
            break listing;
        }
        assert!(
            Instant::now() < deadline,
            "the added file never showed: {:?}",
            sorted_entry_names(&listing)
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(
        sorted_entry_names(&final_listing),
        ["added.txt", "notes.txt"]
    );
    folder.close();
}

#[test]
fn router_restart_makes_next_listing_ask_desk_again_and_answer() {
    let mut test_session = start_session_folder_test_session();
    let (subject_folder, _subject_name) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("notes.txt"), b"hello notes");
    let folder = test_session.open_session_folder();
    let root_listing = folder.list_folder(ROOT_ENTRY_ID).expect("the root lists");
    let first_path_name = path_names_of(&subject_folder)[0].clone();
    assert!(sorted_entry_names(&root_listing).contains(&first_path_name));
    let subject_entry_id = lookup_subject_entry(&folder, &subject_folder);
    let subject_listing = folder
        .list_folder(subject_entry_id)
        .expect("the subject lists");
    assert_eq!(sorted_entry_names(&subject_listing), ["notes.txt"]);

    let endpoint_before_restart = EndpointFile::load_from_path(&resolve_router_endpoint_path(
        &test_session.runtime_directory,
    ))
    .expect("the router advertises its socket");
    assert_eq!(
        send_router_request(
            &mut test_session.router_connection,
            RouterRequestKind::Restart,
        ),
        RouterResult::Restarting
    );
    let endpoint_deadline = Instant::now() + WAIT_DURATION;
    loop {
        match EndpointFile::load_from_path(&resolve_router_endpoint_path(
            &test_session.runtime_directory,
        )) {
            Ok(advertised_endpoint)
                if advertised_endpoint.connection_token.expose_secret()
                    != endpoint_before_restart.connection_token.expose_secret() =>
            {
                break;
            }
            _ => {
                assert!(
                    Instant::now() < endpoint_deadline,
                    "the restarted router never advertised itself"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }
    drop(connect_to_router(&test_session.runtime_directory));

    write_file(&subject_folder.join("after-restart.txt"), b"back");
    // The kept listing answers until the watch reader processes
    // the ended link; poll until the re-listing carries the file.
    let restart_deadline = Instant::now() + WAIT_DURATION;
    let restarted_listing = loop {
        let listing = folder
            .list_folder(subject_entry_id)
            .expect("the subject lists after the restart");
        if sorted_entry_names(&listing) == ["after-restart.txt", "notes.txt"] {
            break listing;
        }
        assert!(
            Instant::now() < restart_deadline,
            "the restarted listing never arrived: {:?}",
            sorted_entry_names(&listing)
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(
        sorted_entry_names(&restarted_listing),
        ["after-restart.txt", "notes.txt"]
    );
    folder.close();
}

#[test]
fn router_gone_unheld_range_read_answers_unreachable_after_ten_seconds() {
    let mut test_session = start_session_folder_test_session();
    let folder = test_session.open_session_folder();
    test_session.end_router();
    let call_start = Instant::now();
    let lookup_outcome = folder.lookup_entry(ROOT_ENTRY_ID, "anything.txt");
    let elapsed = call_start.elapsed();
    match lookup_outcome {
        Err(SessionFolderError::Unreachable) => {}
        other => panic!("the lookup outcome is {other:?}"),
    }
    assert!(elapsed >= Duration::from_secs(10), "elapsed is {elapsed:?}");
    assert!(elapsed < Duration::from_secs(13), "elapsed is {elapsed:?}");
    folder.close();
}

#[test]
fn router_gone_held_attributes_answer_from_the_viewer() {
    let mut test_session = start_session_folder_test_session();
    let (subject_folder, _subject_name) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("notes.txt"), b"hello notes");
    let folder = test_session.open_session_folder();
    let subject_entry_id = lookup_subject_entry(&folder, &subject_folder);
    folder
        .list_folder(subject_entry_id)
        .expect("the subject lists");
    let found_notes = folder
        .lookup_entry(subject_entry_id, "notes.txt")
        .expect("the notes file looks up");
    test_session.end_router();
    // The end of this call says that no connection stands.
    let unheld_outcome = folder.lookup_entry(ROOT_ENTRY_ID, "anything.txt");
    assert!(
        matches!(unheld_outcome, Err(SessionFolderError::Unreachable)),
        "{unheld_outcome:?}"
    );
    let call_start = Instant::now();
    assert_eq!(
        folder
            .read_entry_attributes(found_notes.entry_id)
            .expect("the held attributes answer"),
        found_notes.attributes
    );
    let elapsed = call_start.elapsed();
    assert!(elapsed < Duration::from_secs(1), "elapsed is {elapsed:?}");
    folder.close();
}

#[test]
fn revoked_grant_answers_grant_refused_without_another_dial() {
    let mut test_session = start_session_folder_test_session();
    let (subject_folder, _subject_name) = make_subject_folder(&test_session);
    write_file(&subject_folder.join("notes.txt"), b"hello notes");
    let folder = test_session.open_session_folder();
    let subject_entry_id = lookup_subject_entry(&folder, &subject_folder);
    folder
        .list_folder(subject_entry_id)
        .expect("the subject lists");
    let found_notes = folder
        .lookup_entry(subject_entry_id, "notes.txt")
        .expect("the notes file looks up");
    let revoke_answer = send_router_request(
        &mut test_session.router_connection,
        RouterRequestKind::RevokeToken {
            identity: "viewer".to_string(),
            scope: None,
        },
    );
    assert_eq!(
        revoke_answer,
        RouterResult::Revoked(vec![TokenScope::HostWide])
    );
    // A call that needs desk redials once, is refused, and latches.
    let first_outcome = folder.lookup_entry(ROOT_ENTRY_ID, "unheld-name.txt");
    match first_outcome {
        Err(SessionFolderError::GrantRefused { message }) => {
            assert!(
                message.contains("the token expired, was revoked"),
                "{message}"
            );
        }
        other => panic!("the first outcome is {other:?}"),
    }
    let second_call_start = Instant::now();
    let second_outcome = folder.read_entry_attributes(found_notes.entry_id);
    let second_elapsed = second_call_start.elapsed();
    match second_outcome {
        Err(SessionFolderError::GrantRefused { message }) => {
            assert!(
                message.contains("the token expired, was revoked"),
                "{message}"
            );
        }
        other => panic!("the second outcome is {other:?}"),
    }
    assert!(
        second_elapsed < Duration::from_secs(2),
        "elapsed is {second_elapsed:?}"
    );
    folder.close();
}

fn try_create_file_symlink(target: &str, link_path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link_path).expect("the symlink makes");
        true
    }
    #[cfg(windows)]
    {
        match std::os::windows::fs::symlink_file(target, link_path) {
            Ok(()) => true,
            Err(symlink_error) if symlink_error.raw_os_error() == Some(1314) => {
                eprintln!("skipping the symlink case: SeCreateSymbolicLinkPrivilege is not held");
                false
            }
            Err(symlink_error) => panic!("the symlink makes: {symlink_error}"),
        }
    }
}

#[test]
fn read_link_and_range_of_a_file_answer_over_tls() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _subject_name) = make_subject_folder(&test_session);
    let file_path = subject_folder.join("notes.txt");
    write_file(&file_path, b"hello notes");
    if !try_create_file_symlink("notes.txt", &subject_folder.join("link.txt")) {
        return;
    }
    let folder = test_session.open_session_folder();
    let subject_entry_id = lookup_subject_entry(&folder, &subject_folder);
    let notes_entry_id = folder
        .lookup_entry(subject_entry_id, "notes.txt")
        .expect("the notes file looks up")
        .entry_id;
    let mut range_bytes: Vec<u8> = Vec::new();
    folder
        .read_file_range(notes_entry_id, 6, 5, &mut range_bytes)
        .expect("the range reads");
    assert_eq!(range_bytes, b"notes");
    let link_entry_id = folder
        .lookup_entry(subject_entry_id, "link.txt")
        .expect("the link looks up")
        .entry_id;
    let link_target = folder
        .read_link(link_entry_id)
        .expect("the link target reads");
    assert_eq!(link_target, Some(vec!["notes.txt".to_string()]));
    // A second range read of the kept bytes answers the same slice.
    let mut second_range_bytes: Vec<u8> = Vec::new();
    folder
        .read_file_range(notes_entry_id, 0, 11, &mut second_range_bytes)
        .expect("the second range reads");
    assert_eq!(second_range_bytes, b"hello notes");
    let mut stream_reader = std::io::Cursor::new(second_range_bytes.clone());
    let mut first_byte = [0u8; 1];
    stream_reader
        .read_exact(&mut first_byte)
        .expect("the byte reads");
    assert_eq!(first_byte, [b'h']);
    folder.close();
}

#[test]
fn unwatched_range_read_returns_only_the_new_version_across_cached_blocks() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _subject_name) = make_subject_folder(&test_session);
    let file_path = subject_folder.join("notes.bin");
    let block_byte_count = 256 * 1024usize;
    let patterned_file = |first_block_seed: u8| -> Vec<u8> {
        let mut file_bytes: Vec<u8> = Vec::new();
        for block_index in 0..3u8 {
            file_bytes.extend(std::iter::repeat_n(
                first_block_seed + block_index,
                block_byte_count,
            ));
        }
        file_bytes
    };
    write_file(&file_path, &patterned_file(0xA0));
    let folder = test_session.open_session_folder();
    let subject_entry_id = lookup_subject_entry(&folder, &subject_folder);
    let notes_entry_id = folder
        .lookup_entry(subject_entry_id, "notes.bin")
        .expect("the notes file looks up")
        .entry_id;
    // Cache blocks zero and two without a watch.
    let mut block_zero_bytes: Vec<u8> = Vec::new();
    folder
        .read_file_range(
            notes_entry_id,
            0,
            block_byte_count as u64,
            &mut block_zero_bytes,
        )
        .expect("block zero reads");
    assert_eq!(block_zero_bytes.len(), block_byte_count);
    assert!(block_zero_bytes.iter().all(|byte| *byte == 0xA0));
    let mut block_two_bytes: Vec<u8> = Vec::new();
    folder
        .read_file_range(
            notes_entry_id,
            (2 * block_byte_count) as u64,
            block_byte_count as u64,
            &mut block_two_bytes,
        )
        .expect("block two reads");
    assert_eq!(block_two_bytes.len(), block_byte_count);
    assert!(block_two_bytes.iter().all(|byte| *byte == 0xA2));
    let old_version = folder
        .read_entry_attributes(notes_entry_id)
        .expect("the attributes read")
        .file_version;
    write_file(&file_path, &patterned_file(0xB0));
    let deadline = Instant::now() + WAIT_DURATION;
    loop {
        let attributes = folder
            .read_entry_attributes(notes_entry_id)
            .expect("the attributes read");
        if attributes.file_version != old_version
            && attributes.file_length_bytes == (3 * block_byte_count) as u64
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the new file never showed: {attributes:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let mut full_bytes: Vec<u8> = Vec::new();
    folder
        .read_file_range(
            notes_entry_id,
            0,
            (3 * block_byte_count) as u64,
            &mut full_bytes,
        )
        .expect("the full read answers");
    assert_eq!(full_bytes, patterned_file(0xB0));
    let mut second_bytes: Vec<u8> = Vec::new();
    folder
        .read_file_range(
            notes_entry_id,
            0,
            (3 * block_byte_count) as u64,
            &mut second_bytes,
        )
        .expect("the second full read answers");
    assert_eq!(second_bytes, full_bytes);
    folder.close();
}

/// Three names with a backslash stand in `proj` of the subject folder, and five
/// in `more`.
#[cfg(unix)]
#[test]
fn a_folder_with_names_this_machine_cannot_show_is_named_once_to_an_attached_terminal() {
    let test_session = start_session_folder_test_session();
    let (subject_folder, _subject_name) = make_subject_folder(&test_session);
    let further_folder_names: Vec<String> = (1..=19)
        .map(|folder_number| format!("further-{folder_number}"))
        .collect();
    let counted_folder_names = [("proj", 3), ("more", 5)]
        .into_iter()
        .chain(further_folder_names.iter().map(|name| (name.as_str(), 1)));
    for (folder_name, hidden_name_count) in counted_folder_names {
        let folder_path = subject_folder.join(folder_name);
        std::fs::create_dir(&folder_path).expect("the folder makes");
        write_file(&folder_path.join("notes.txt"), b"hello notes");
        for hidden_name_number in 1..=hidden_name_count {
            write_file(
                &folder_path.join(format!("a\\{hidden_name_number}")),
                b"hidden",
            );
        }
    }
    let folder = test_session.open_session_folder();
    let (signal_sender, signal_receiver) = std::sync::mpsc::channel();
    folder.set_signal_listener(Arc::new(move |session_folder_signal| {
        let _ = signal_sender.send(session_folder_signal);
    }));
    let subject_entry_id = lookup_subject_entry(&folder, &subject_folder);
    let list_shown_names = |folder_name: &str| {
        let folder_entry_id = folder
            .lookup_entry(subject_entry_id, folder_name)
            .expect("the folder looks up")
            .entry_id;
        sorted_entry_names(
            &folder
                .list_folder(folder_entry_id)
                .expect("the folder lists"),
        )
    };
    let list_hidden_names = || -> Vec<HiddenNames> {
        signal_receiver
            .try_iter()
            .filter_map(|session_folder_signal| match session_folder_signal {
                SessionFolderSignal::NamesHidden { hidden_names } => Some(hidden_names),
                _ => None,
            })
            .collect()
    };

    assert_eq!(list_shown_names("proj"), ["notes.txt"]);
    assert_eq!(list_hidden_names(), []);

    folder.set_attached_terminal_count(1, Instant::now());
    for _ in 0..2 {
        assert_eq!(list_shown_names("proj"), ["notes.txt"]);
        assert_eq!(list_shown_names("more"), ["notes.txt"]);
    }

    let told_hidden_names = list_hidden_names();
    assert_eq!(
        told_hidden_names
            .iter()
            .map(|hidden_names| (
                hidden_names.folder_path.clone(),
                hidden_names.hidden_name_count,
                hidden_names.first_hidden_names.len(),
            ))
            .collect::<Vec<_>>(),
        [("proj", 3), ("more", 5)].map(|(folder_name, hidden_name_count)| (
            format!(
                "/{}",
                path_names_of(&subject_folder.join(folder_name)).join("/")
            ),
            hidden_name_count,
            3,
        ))
    );
    let mut first_hidden_names = told_hidden_names[0].first_hidden_names.clone();
    first_hidden_names.sort();
    assert_eq!(first_hidden_names, ["a\\1", "a\\2", "a\\3"]);

    for further_folder_name in &further_folder_names {
        assert_eq!(list_shown_names(further_folder_name), ["notes.txt"]);
    }
    // The mount names 20 folders at most.
    assert_eq!(list_hidden_names().len(), 18);
    folder.close();
}

/// Measurements on a release build over a link with a round trip of 180 ms.
/// Run with `cargo test --release -p koshi --test session_folder_reads --
/// --ignored --nocapture`.
mod measurements {
    use std::sync::mpsc;

    use koshi_daemon::session_folder::SessionFolder;
    use koshi_ipc::remote_servers::{SavedServer, ServerAddresses};

    use common::link_relay::start_link_relay;
    use common::session_folder_desk::lookup_subject_entry_in;

    use super::*;

    const ONE_WAY_DELAY: Duration = Duration::from_millis(90);
    const TEN_MEBIBYTES: u64 = 10 << 20;
    const ONE_GIBIBYTE: u64 = 1 << 30;
    /// The bytes one read of an app asks for.
    const READ_BYTE_COUNT: u64 = 128 * 1024;

    /// A desk file of `byte_count` bytes in which no two blocks are equal.
    fn write_desk_file(file_path: &std::path::Path, byte_count: u64) {
        use std::io::Write;
        let mut desk_file =
            std::io::BufWriter::new(std::fs::File::create(file_path).expect("the file makes"));
        for block_number in 0..byte_count / 1024 {
            let mut block = [0x41_u8; 1024];
            block[..8].copy_from_slice(&block_number.to_le_bytes());
            desk_file.write_all(&block).expect("the block writes");
        }
    }

    /// Open the file and read it whole, as an app does.
    fn time_open(folder: &SessionFolder, entry_id: u64, byte_count: u64) -> Duration {
        let started_at = Instant::now();
        folder.open_file(entry_id, true).expect("the file opens");
        let mut read_bytes = Vec::new();
        let mut offset = 0;
        while offset < byte_count {
            read_bytes.clear();
            folder
                .read_file_range(entry_id, offset, READ_BYTE_COUNT, &mut read_bytes)
                .expect("the range reads");
            offset += read_bytes.len() as u64;
        }
        started_at.elapsed()
    }

    fn print_times(setup: &str, mut times: Vec<Duration>) {
        times.sort_unstable();
        eprintln!(
            "{setup}: median {:?}, worst {:?}, {} samples",
            times[times.len() / 2],
            times[times.len() - 1],
            times.len()
        );
    }

    #[test]
    #[ignore = "a measurement"]
    fn file_times_over_a_slow_link() {
        let test_session = start_session_folder_test_session();
        let (subject_folder, _) = make_subject_folder(&test_session);
        write_desk_file(&subject_folder.join("ten.bin"), TEN_MEBIBYTES);
        write_desk_file(&subject_folder.join("large.bin"), ONE_GIBIBYTE);
        let group_count = 12;
        for group_number in 0..group_count * 3 {
            let listed_folder = subject_folder.join(format!("group-{group_number}/listed"));
            std::fs::create_dir_all(&listed_folder).expect("the folders make");
            write_file(&listed_folder.join("one.txt"), b"one");
        }
        let link_relay = start_link_relay(test_session.listener_address, ONE_WAY_DELAY);
        let saved_desk = SavedServer {
            server_addresses: ServerAddresses::from_single_address(
                link_relay.relay_address.to_string(),
            ),
            ..test_session.build_saved_desk()
        };

        let mut uncached_open_times = Vec::new();
        let mut cached_open_times = Vec::new();
        let mut first_read_times = Vec::new();
        let mut save_times = Vec::new();
        for run in 0..3 {
            let state_directory = tempfile::tempdir().expect("the viewer state folder");
            let folder = std::sync::Arc::new(
                SessionFolder::open(state_directory.path(), &saved_desk).expect("the folder opens"),
            );
            let (signal_sender, signal_receiver) = mpsc::channel();
            folder.set_signal_listener(std::sync::Arc::new(move |session_folder_signal| {
                let _ = signal_sender.send(session_folder_signal);
            }));
            let subject_entry_id = lookup_subject_entry_in(&folder, &subject_folder);
            let find_entry = |name: &str| {
                folder
                    .lookup_entry(subject_entry_id, name)
                    .expect("the file looks up")
                    .entry_id
            };
            let ten_entry_id = find_entry("ten.bin");
            uncached_open_times.push(time_open(&folder, ten_entry_id, TEN_MEBIBYTES));
            cached_open_times.push(time_open(&folder, ten_entry_id, TEN_MEBIBYTES));

            // Listings 2.1 s apart, each of a folder under its own parent.
            // No listing brings the next one with it.
            let group_entry_ids: Vec<u64> = (run * group_count..(run + 1) * group_count)
                .map(|group_number| find_entry(&format!("group-{group_number}")))
                .collect();
            let time_listing = |group_entry_id: u64| {
                std::thread::sleep(Duration::from_millis(2100));
                let started_at = Instant::now();
                let listed_entry_id = folder
                    .lookup_entry(group_entry_id, "listed")
                    .expect("the folder looks up")
                    .entry_id;
                folder
                    .list_folder(listed_entry_id)
                    .expect("the folder lists");
                started_at.elapsed()
            };
            let (idle_ids, busy_ids) = group_entry_ids.split_at(6);
            print_times(
                &format!("run {}, listing with no read", run + 1),
                idle_ids
                    .iter()
                    .map(|entry_id| time_listing(*entry_id))
                    .collect(),
            );
            let large_entry_id = find_entry("large.bin");
            let reading_folder = std::sync::Arc::clone(&folder);
            let read_thread = std::thread::spawn(move || {
                time_open(&reading_folder, large_entry_id, ONE_GIBIBYTE)
            });
            let mut busy_listing_times = Vec::new();
            for entry_id in busy_ids {
                if read_thread.is_finished() {
                    break;
                }
                busy_listing_times.push(time_listing(*entry_id));
            }
            print_times(
                &format!("run {}, listing while 1 GiB is read", run + 1),
                busy_listing_times,
            );
            first_read_times.push(read_thread.join().expect("the read ends"));

            let started_at = Instant::now();
            folder
                .write_file_range(large_entry_id, ONE_GIBIBYTE / 2, &[run as u8; 4096])
                .expect("the block writes");
            folder.sync_file(large_entry_id).expect("the file syncs");
            while !matches!(
                signal_receiver
                    .recv_timeout(WAIT_DURATION)
                    .expect("desk saves the edit"),
                SessionFolderSignal::EditSaved { .. }
            ) {}
            save_times.push(started_at.elapsed());
            folder.close();
        }
        print_times("10 MiB open, not cached", uncached_open_times);
        print_times("10 MiB open, cached", cached_open_times);
        print_times("1 GiB first read", first_read_times);
        print_times("1 GiB save with one changed block", save_times);
    }
}
