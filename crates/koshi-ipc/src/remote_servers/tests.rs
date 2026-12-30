//! Tests for the saved-server store: where the file lives, the write/read
//! roundtrip through the atomic writer, the private mode of the file, where
//! the lock guarding a change lives, and looking a server up by its name or
//! its address.

use std::time::Duration;

use tempfile::TempDir;

use super::*;
use crate::invite_code::InviteAddress;

/// Finds the one saved server a selector names, or returns `None` when it names
/// none or names more than one.
fn find_saved_server<'a>(store: &'a ServerStore, server_selector: &str) -> Option<&'a SavedServer> {
    match store.find_saved_server(server_selector) {
        SavedServerLookup::Saved(saved_server_record) => Some(saved_server_record),
        SavedServerLookup::NotSaved | SavedServerLookup::Ambiguous => None,
    }
}

/// A fixed point on the clock, `elapsed_seconds` seconds after the epoch.
fn build_timestamp(elapsed_seconds: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(elapsed_seconds)
}

/// A saved server at `server_address`, named `server_name`.
fn build_saved_server(server_name: Option<&str>, server_address: &str) -> SavedServer {
    SavedServer {
        server_name: server_name.map(str::to_string),
        server_addresses: ServerAddresses::from_single_address(server_address.to_string()),
        last_reached_address: None,
        connection_token: ConnectionToken::from_secret("a secret"),
        certificate_fingerprint: Some("ab".repeat(32)),
        added_at: build_timestamp(100),
        last_used_at: None,
        access_end: None,
        pending_join: None,
    }
}

/// The addresses `server_addresses` names, in that order.
fn build_server_addresses(server_addresses: &[&str]) -> ServerAddresses {
    ServerAddresses::try_from(
        server_addresses
            .iter()
            .map(|server_address| (*server_address).to_string())
            .collect::<Vec<String>>(),
    )
    .expect("the addresses follow the rules")
}

/// A saved server at every address of `server_addresses`, named `server_name`.
fn build_server_at(server_name: Option<&str>, server_addresses: &[&str]) -> SavedServer {
    SavedServer {
        server_addresses: build_server_addresses(server_addresses),
        ..build_saved_server(server_name, server_addresses[0])
    }
}

/// A store holding one server named `work` at `laptop.local:7654`.
fn build_single_server_store() -> ServerStore {
    let mut store = ServerStore::new();
    store
        .save_server(build_saved_server(Some("work"), "laptop.local:7654"))
        .expect("a store with nothing in it takes any name");
    store
}

#[test]
fn the_store_path_is_remote_servers_under_the_data_dir() {
    assert_eq!(
        resolve_server_store_path(Path::new("/home/ada/.local/share/koshi")),
        Path::new("/home/ada/.local/share/koshi/remote/servers")
    );
}

/// The lock sits beside the store, not on it. The store file is replaced by a
/// rename; a lock held on the store path guards the file the rename removed.
#[test]
fn the_lock_path_sits_beside_the_store_and_is_not_the_store() {
    let data_directory = Path::new("/home/ada/.local/share/koshi");

    assert_eq!(
        resolve_server_store_lock_path(data_directory),
        Path::new("/home/ada/.local/share/koshi/remote/servers.lock")
    );
    assert_ne!(
        resolve_server_store_lock_path(data_directory),
        resolve_server_store_path(data_directory)
    );
}

#[test]
fn a_path_with_no_file_reads_as_an_empty_store() {
    let test_directory = TempDir::new().expect("make a test directory");
    let store =
        ServerStore::load_server_store_from_path(&resolve_server_store_path(test_directory.path()))
            .expect("read a missing store");
    assert_eq!(store, ServerStore::new());
}

#[test]
fn a_written_store_reads_back_the_same() {
    let test_directory = TempDir::new().expect("make a test directory");
    let server_store_path = resolve_server_store_path(test_directory.path());
    let store = build_single_server_store();
    store
        .write_server_store_to_path(&server_store_path)
        .expect("write the store");
    assert_eq!(
        ServerStore::load_server_store_from_path(&server_store_path).expect("read the store"),
        store
    );
}

#[cfg(unix)]
#[test]
fn the_written_file_and_its_directory_are_private_to_the_owner() {
    use std::os::unix::fs::PermissionsExt;

    let test_directory = TempDir::new().expect("make a test directory");
    let server_store_path = resolve_server_store_path(test_directory.path());
    build_single_server_store()
        .write_server_store_to_path(&server_store_path)
        .expect("write the store");

    let compute_file_mode = |file_path: &Path| {
        std::fs::metadata(file_path)
            .expect("stat file path")
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(compute_file_mode(&server_store_path), 0o600);
    assert_eq!(
        compute_file_mode(server_store_path.parent().expect("the remote directory")),
        0o700
    );
}

#[test]
fn a_file_at_an_older_format_number_is_refused() {
    let test_directory = TempDir::new().expect("make a test directory");
    let server_store_path = resolve_server_store_path(test_directory.path());
    let mut store = build_single_server_store();
    store.store_format = SERVER_STORE_FORMAT - 1;
    store
        .write_server_store_to_path(&server_store_path)
        .expect("write the store");
    let unsupported_format_error = ServerStore::load_server_store_from_path(&server_store_path)
        .expect_err("another format number is refused");
    assert_eq!(
        unsupported_format_error.to_string(),
        format!(
            "the saved servers file at {} is unreadable: format {} is not the \
             {SERVER_STORE_FORMAT} this build reads",
            server_store_path.display(),
            SERVER_STORE_FORMAT - 1
        )
    );
}

#[test]
fn a_store_from_a_newer_koshi_is_refused_by_its_format_number_whatever_its_other_fields() {
    let test_directory = TempDir::new().expect("make a test directory");
    let server_store_path = resolve_server_store_path(test_directory.path());
    let newer_format = SERVER_STORE_FORMAT + 1;
    std::fs::create_dir_all(server_store_path.parent().expect("the store's directory"))
        .expect("make the store's directory");
    for newer_store_json in [
        format!(r#"{{"store_format":{newer_format},"saved_servers":[]}}"#),
        format!(r#"{{"servers":{{"work":1}},"store_format":{newer_format}}}"#),
    ] {
        std::fs::write(&server_store_path, &newer_store_json).expect("write the store");
        let IpcError::RemoteFileFromNewerKoshi {
            remote_file,
            remote_file_path,
            found_format,
            readable_format,
        } = ServerStore::load_server_store_from_path(&server_store_path)
            .expect_err("a newer format is refused")
        else {
            panic!("{newer_store_json} is a store from a newer koshi");
        };
        assert_eq!(remote_file, RemoteFile::SavedServers);
        assert_eq!(remote_file_path, server_store_path.display().to_string());
        assert_eq!(
            (found_format, readable_format),
            (newer_format, SERVER_STORE_FORMAT)
        );
    }
}

#[test]
fn a_server_is_found_by_its_name_and_by_its_address() {
    let store = build_single_server_store();
    assert_eq!(
        find_saved_server(&store, "work")
            .map(|saved_server| saved_server.server_addresses.get_first_address()),
        Some("laptop.local:7654")
    );
    assert_eq!(
        find_saved_server(&store, "laptop.local:7654")
            .map(|saved_server| saved_server.server_addresses.get_first_address()),
        Some("laptop.local:7654")
    );
    assert_eq!(store.find_saved_server("desk"), SavedServerLookup::NotSaved);
}

#[test]
fn a_selector_that_is_one_record_s_name_and_another_s_address_is_neither() {
    // `work` is the second record's name and the first record's address.
    // Pushed rather than saved: `save_server` refuses this pair — see
    // `a_name_another_machine_already_answers_to_by_address_is_refused`.
    let mut store = ServerStore::new();
    store.saved_servers.push(build_saved_server(None, "work"));
    store
        .saved_servers
        .push(build_saved_server(Some("work"), "laptop.local:7654"));
    assert_eq!(
        find_saved_server(&store, "work")
            .map(|saved_server| saved_server.server_addresses.get_first_address()),
        None
    );
}

#[test]
fn saving_the_same_address_again_takes_the_place_of_the_old_record() {
    let mut store = build_single_server_store();
    store
        .save_server(build_saved_server(Some("home"), "laptop.local:7654"))
        .expect("the name is free");
    assert_eq!(store.saved_servers.len(), 1);
    assert_eq!(store.saved_servers[0].server_name.as_deref(), Some("home"));
}

#[test]
fn forgetting_a_server_returns_its_record_and_drops_it() {
    let mut store = build_single_server_store();
    assert_eq!(
        store.forget_saved_server("work"),
        Some(build_saved_server(Some("work"), "laptop.local:7654"))
    );
    assert!(store.saved_servers.is_empty());
    assert_eq!(store.forget_saved_server("work"), None);
}

#[test]
fn marking_a_server_used_stamps_the_time_and_the_address_it_was_reached_at() {
    let mut store = ServerStore::new();
    let saved_server = build_server_at(Some("work"), &["192.0.2.20:7654", "laptop.local:7654"]);
    store
        .save_server(saved_server.clone())
        .expect("a store with nothing in it takes any name");

    store.mark_server_used(&"ab".repeat(32), "laptop.local:7654", build_timestamp(500));
    let stamped_server = SavedServer {
        last_used_at: Some(build_timestamp(500)),
        last_reached_address: Some("laptop.local:7654".to_string()),
        ..saved_server
    };
    assert_eq!(store.saved_servers, vec![stamped_server.clone()]);

    store.mark_server_used(&"ab".repeat(32), "desk.local:7654", build_timestamp(900));
    store.mark_server_used(&"cd".repeat(32), "laptop.local:7654", build_timestamp(900));
    assert_eq!(store.saved_servers, vec![stamped_server]);
}

#[test]
fn describing_a_saved_server_writes_its_secret_redacted() {
    let mut saved_server = build_saved_server(Some("work"), "laptop.local:7654");
    saved_server.connection_token =
        ConnectionToken::from_secret("the secret the operator handed out");

    let described_server = format!("{saved_server:?}");
    assert!(
        !described_server.contains("the secret the operator handed out"),
        "a described record carries no secret: {described_server}"
    );
    assert!(
        described_server.contains("ConnectionToken(***)"),
        "a described record writes its secret redacted: {described_server}"
    );
    assert_eq!(format!("{}", saved_server.connection_token), "***");
}

#[test]
fn a_record_carries_the_four_fields_a_listing_reports_and_the_secret_it_leaves_behind() {
    let saved_server = build_saved_server(Some("work"), "laptop.local:7654");
    let encoded_saved_server = serde_json::to_value(&saved_server).expect("a record encodes");
    let saved_server_fields = encoded_saved_server
        .as_object()
        .expect("a record encodes as an object");

    let mut field_names: Vec<&str> = saved_server_fields.keys().map(String::as_str).collect();
    field_names.sort_unstable();
    assert_eq!(
        field_names,
        [
            "added_at",
            "certificate_fingerprint",
            "connection_token",
            "last_used_at",
            "server_addresses",
            "server_name"
        ]
    );
    assert_eq!(
        saved_server_fields["connection_token"],
        serde_json::Value::String("a secret".to_string()),
        "the secret travels in the file, so the next connection presents it"
    );
}

#[test]
fn a_record_with_no_fingerprint_travels_without_the_field_and_reads_back() {
    let mut saved_server = build_saved_server(Some("work"), "laptop.local:7654");
    saved_server.certificate_fingerprint = None;

    let encoded_saved_server = serde_json::to_value(&saved_server).expect("a record encodes");
    let saved_server_fields = encoded_saved_server
        .as_object()
        .expect("a record encodes as an object");
    assert!(
        !saved_server_fields.contains_key("certificate_fingerprint"),
        "no fingerprint leaves the file without the field: {saved_server_fields:?}"
    );

    let decoded_saved_server: SavedServer =
        serde_json::from_value(encoded_saved_server).expect("the record reads back");
    assert_eq!(decoded_saved_server, saved_server);
}

#[test]
fn a_file_written_when_every_record_carried_a_fingerprint_still_reads() {
    let previous_saved_server_json = serde_json::json!({
        "server_name": "work",
        "server_addresses": ["laptop.local:7654"],
        "connection_token": "a secret",
        "certificate_fingerprint": "ab".repeat(32),
        "added_at": SystemTime::UNIX_EPOCH,
        "last_used_at": null,
    });

    let decoded_saved_server: SavedServer =
        serde_json::from_value(previous_saved_server_json).expect("the old shape reads");
    assert_eq!(
        decoded_saved_server.certificate_fingerprint,
        Some("ab".repeat(32))
    );
}

#[test]
fn a_selector_naming_one_record_and_addressing_another_names_neither() {
    // A hand-written file can hold what `save` refuses under rule 3.
    let mut store = ServerStore::new();
    store.saved_servers.push(SavedServer {
        server_name: Some("target.example:7654".to_string()),
        server_addresses: ServerAddresses::from_single_address("other.example:7654".to_string()),
        last_reached_address: None,
        connection_token: ConnectionToken::generate(),
        certificate_fingerprint: Some("aa".repeat(32)),
        added_at: SystemTime::UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: None,
    });
    store.saved_servers.push(SavedServer {
        server_name: None,
        server_addresses: ServerAddresses::from_single_address("target.example:7654".to_string()),
        last_reached_address: None,
        connection_token: ConnectionToken::generate(),
        certificate_fingerprint: Some("bb".repeat(32)),
        added_at: SystemTime::UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: None,
    });

    assert_eq!(
        store.find_saved_server("target.example:7654"),
        SavedServerLookup::Ambiguous,
        "the selector answers for two different saved_servers, so it answers for neither"
    );
    assert_eq!(store.forget_saved_server("target.example:7654"), None);
    assert_eq!(store.saved_servers.len(), 2, "and it removed nothing");
}

#[test]
fn a_selector_matching_one_record_by_both_its_name_and_its_address_is_that_record() {
    // Both matches are the same record, so it is one answer.
    let mut store = ServerStore::new();
    store.saved_servers.push(SavedServer {
        server_name: Some("desk.local:7654".to_string()),
        server_addresses: ServerAddresses::from_single_address("desk.local:7654".to_string()),
        last_reached_address: None,
        connection_token: ConnectionToken::generate(),
        certificate_fingerprint: Some("cc".repeat(32)),
        added_at: SystemTime::UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: None,
    });

    let found_saved_server =
        find_saved_server(&store, "desk.local:7654").expect("one record answers both ways");
    assert_eq!(
        found_saved_server.server_addresses.get_first_address(),
        "desk.local:7654"
    );
}

#[test]
fn an_unambiguous_name_and_an_unambiguous_address_each_find_their_own_record() {
    let mut store = ServerStore::new();
    store.saved_servers.push(SavedServer {
        server_name: Some("work".to_string()),
        server_addresses: ServerAddresses::from_single_address("desk.local:7654".to_string()),
        last_reached_address: None,
        connection_token: ConnectionToken::generate(),
        certificate_fingerprint: Some("dd".repeat(32)),
        added_at: SystemTime::UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: None,
    });
    store.saved_servers.push(SavedServer {
        server_name: None,
        server_addresses: ServerAddresses::from_single_address("laptop.local:7654".to_string()),
        last_reached_address: None,
        connection_token: ConnectionToken::generate(),
        certificate_fingerprint: Some("ee".repeat(32)),
        added_at: SystemTime::UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: None,
    });

    assert_eq!(
        find_saved_server(&store, "work")
            .expect("the named record")
            .server_addresses
            .get_first_address(),
        "desk.local:7654"
    );
    assert_eq!(
        find_saved_server(&store, "laptop.local:7654")
            .expect("the addressed record")
            .server_addresses
            .get_first_address(),
        "laptop.local:7654"
    );
}

// `save_server` keeps three things true, and the tests from here down pin all three:
//   1. one address appears once among the records of one fingerprint,
//   2. one name appears once,
//   3. no name is another record's address.
// A selector that matches more than one record matches none, which is what
// keeps a store this build did not write from resolving to the wrong machine.

#[test]
fn saving_an_address_again_replaces_that_machine_s_record() {
    let mut store = ServerStore::new();
    store
        .save_server(build_saved_server(Some("work"), "desk.local:7654"))
        .expect("the first save");
    let mut replacement_saved_server = build_saved_server(Some("work"), "desk.local:7654");
    replacement_saved_server.connection_token = ConnectionToken::from_secret("a rotated secret");
    store
        .save_server(replacement_saved_server)
        .expect("the same machine saves again");

    assert_eq!(store.saved_servers.len(), 1, "one address is one record");
    assert_eq!(
        store.saved_servers[0].connection_token,
        ConnectionToken::from_secret("a rotated secret")
    );
}

#[test]
fn a_name_another_machine_holds_is_refused_rather_than_doubled() {
    // Rule 2: one name appears once.
    let mut store = ServerStore::new();
    store
        .save_server(build_saved_server(Some("work"), "desk.local:7654"))
        .expect("the first save");

    let save_refusal = store
        .save_server(build_saved_server(Some("work"), "laptop.local:7654"))
        .expect_err("a second machine cannot take the name");

    assert_eq!(save_refusal.server_name, "work");
    assert_eq!(
        save_refusal.server_addresses.get_first_address(),
        "desk.local:7654"
    );
    assert_eq!(
        save_refusal.to_string(),
        "the name work already belongs to desk.local:7654; run `koshi remote forget work` \
         first, or pick another name"
    );
    assert_eq!(store.saved_servers.len(), 1, "and nothing was added");
    assert_eq!(
        find_saved_server(&store, "work")
            .expect("the name still answers")
            .server_addresses
            .get_first_address(),
        "desk.local:7654",
        "for the machine that had it"
    );
}

#[test]
fn a_name_another_machine_already_answers_to_by_address_is_refused() {
    // Rule 3, reached by a name: `work` is already one record's address.
    let mut store = ServerStore::new();
    store
        .save_server(build_saved_server(None, "work"))
        .expect("the first save");

    let save_refusal = store
        .save_server(build_saved_server(Some("work"), "laptop.local:7654"))
        .expect_err("a word another record answers to cannot be taken as a name");

    assert_eq!(save_refusal.server_name, "work");
    assert_eq!(save_refusal.server_addresses.get_first_address(), "work");
    assert_eq!(store.saved_servers.len(), 1, "and nothing was added");
    assert_eq!(
        find_saved_server(&store, "work")
            .expect("the word still answers")
            .server_addresses
            .get_first_address(),
        "work",
        "for the machine that had it"
    );
}

#[test]
fn an_address_another_machine_already_answers_to_by_name_is_refused() {
    // Rule 3, reached by an address: `work` is already one record's name.
    let mut store = ServerStore::new();
    store
        .save_server(build_saved_server(Some("work"), "laptop.local:7654"))
        .expect("the first save");

    let save_refusal = store
        .save_server(build_saved_server(None, "work"))
        .expect_err("a word another record answers to cannot be taken as an address");

    assert_eq!(save_refusal.server_name, "work");
    assert_eq!(
        save_refusal.server_addresses.get_first_address(),
        "laptop.local:7654"
    );
    assert_eq!(store.saved_servers.len(), 1, "and nothing was added");
    assert_eq!(
        find_saved_server(&store, "work")
            .expect("the word still answers")
            .server_addresses
            .get_first_address(),
        "laptop.local:7654"
    );
}

#[test]
fn a_machine_keeps_its_own_name_when_it_saves_again() {
    // The three rules compare against other saved_servers only.
    let mut store = ServerStore::new();
    store
        .save_server(build_saved_server(Some("work"), "desk.local:7654"))
        .expect("the first save");

    let mut replacement_saved_server = build_saved_server(Some("work"), "desk.local:7654");
    replacement_saved_server.connection_token = ConnectionToken::from_secret("a rotated secret");
    store
        .save_server(replacement_saved_server)
        .expect("the machine that holds the name may keep it");

    assert_eq!(store.saved_servers.len(), 1);
    assert_eq!(
        store.saved_servers[0].connection_token,
        ConnectionToken::from_secret("a rotated secret")
    );
}

#[test]
fn a_selector_matching_two_records_matches_neither_however_they_match() {
    // A store written by hand can hold what save refuses. Whichever way two
    // saved_servers answer to one word, the answer is none.
    let mut store = ServerStore::new();
    store
        .saved_servers
        .push(build_saved_server(Some("work"), "desk.local:7654"));
    store
        .saved_servers
        .push(build_saved_server(Some("work"), "laptop.local:7654"));

    assert_eq!(
        store.find_saved_server("work"),
        SavedServerLookup::Ambiguous,
        "two names, no answer"
    );
    assert_eq!(store.forget_saved_server("work"), None);
    assert_eq!(store.saved_servers.len(), 2, "and nothing was removed");
}

#[test]
fn each_machine_still_answers_to_its_own_name_and_its_own_address() {
    let mut store = ServerStore::new();
    store
        .save_server(build_saved_server(Some("work"), "desk.local:7654"))
        .expect("save the first");
    store
        .save_server(build_saved_server(Some("home"), "laptop.local:7654"))
        .expect("save the second");

    for (server_selector, expected_server_address) in [
        ("work", "desk.local:7654"),
        ("home", "laptop.local:7654"),
        ("desk.local:7654", "desk.local:7654"),
        ("laptop.local:7654", "laptop.local:7654"),
    ] {
        assert_eq!(
            find_saved_server(&store, server_selector)
                .expect("one record answers")
                .server_addresses
                .get_first_address(),
            expected_server_address,
            "the selector {server_selector}"
        );
    }
}

#[test]
fn an_ambiguous_selector_says_so_and_never_reads_as_nothing_saved() {
    // `Ambiguous`, never `NotSaved`.
    let mut store = ServerStore::new();
    store.saved_servers.push(build_saved_server(
        Some("laptop.local:7654"),
        "desk.local:7654",
    ));
    store
        .saved_servers
        .push(build_saved_server(None, "laptop.local:7654"));

    assert_eq!(
        store.find_saved_server("laptop.local:7654"),
        SavedServerLookup::Ambiguous
    );
    assert_eq!(
        store.find_saved_server("nothing-is-saved-here"),
        SavedServerLookup::NotSaved
    );
    assert_eq!(
        store.find_saved_server("desk.local:7654"),
        SavedServerLookup::Saved(&store.saved_servers[0])
    );
}

#[test]
fn a_record_with_no_fingerprint_survives_the_file_it_is_written_to() {
    let test_directory = TempDir::new().expect("make a test directory");
    let server_store_path = resolve_server_store_path(test_directory.path());
    let mut store = build_single_server_store();
    store.saved_servers[0].certificate_fingerprint = None;

    store
        .write_server_store_to_path(&server_store_path)
        .expect("write the store");

    assert_eq!(
        ServerStore::load_server_store_from_path(&server_store_path).expect("read it back"),
        store
    );
}

#[test]
fn an_empty_store_answers_to_nothing_and_forgets_nothing() {
    let mut store = ServerStore::new();

    assert_eq!(store.find_saved_server("work"), SavedServerLookup::NotSaved);
    assert_eq!(store.find_saved_server(""), SavedServerLookup::NotSaved);
    assert_eq!(store.forget_saved_server("work"), None);
    assert_eq!(store.saved_servers, Vec::new());
}

#[test]
fn a_store_holding_one_record_is_written_as_these_exact_bytes() {
    let test_directory = TempDir::new().expect("make a test directory");
    let server_store_path = resolve_server_store_path(test_directory.path());
    build_single_server_store()
        .write_server_store_to_path(&server_store_path)
        .expect("write the store");

    let serialized_store_text = std::fs::read_to_string(&server_store_path).expect("read the file");
    assert_eq!(
        serialized_store_text,
        format!(
            r#"{{"store_format":{SERVER_STORE_FORMAT},"saved_servers":[{{"server_name":"work","server_addresses":["laptop.local:7654"],"connection_token":"a secret","certificate_fingerprint":"{}","added_at":{{"secs_since_epoch":100,"nanos_since_epoch":0}},"last_used_at":null}}]}}"#,
            "ab".repeat(32)
        )
    );
}

#[test]
fn junk_bytes_are_an_unreadable_saved_servers_file() {
    let test_directory = TempDir::new().expect("make a test directory");
    let server_store_path = resolve_server_store_path(test_directory.path());
    std::fs::create_dir_all(server_store_path.parent().expect("the remote directory"))
        .expect("make it");
    std::fs::write(&server_store_path, b"not a store").expect("write junk");

    let unreadable_store_error =
        ServerStore::load_server_store_from_path(&server_store_path).expect_err("junk is refused");
    let error_detail = serde_json::from_slice::<ServerStore>(b"not a store")
        .expect_err("junk does not decode")
        .to_string();
    assert_eq!(
        unreadable_store_error.to_string(),
        format!(
            "the saved servers file at {} is unreadable: {error_detail}",
            server_store_path.display()
        )
    );
}

#[test]
fn a_store_whose_bytes_stop_part_way_is_unreadable() {
    let test_directory = TempDir::new().expect("make a test directory");
    let server_store_path = resolve_server_store_path(test_directory.path());
    build_single_server_store()
        .write_server_store_to_path(&server_store_path)
        .expect("write the store");
    let serialized_store_bytes = std::fs::read(&server_store_path).expect("read the file");
    let truncated_store_bytes = &serialized_store_bytes[..serialized_store_bytes.len() / 2];
    std::fs::write(&server_store_path, truncated_store_bytes).expect("write the first half");

    let truncated_store_error = ServerStore::load_server_store_from_path(&server_store_path)
        .expect_err("a cut file is refused");
    let error_detail = serde_json::from_slice::<ServerStore>(truncated_store_bytes)
        .expect_err("half a store does not decode")
        .to_string();
    assert_eq!(
        truncated_store_error.to_string(),
        format!(
            "the saved servers file at {} is unreadable: {error_detail}",
            server_store_path.display()
        )
    );
}

#[test]
fn a_record_carrying_an_unknown_field_makes_the_store_unreadable() {
    let test_directory = TempDir::new().expect("make a test directory");
    let server_store_path = resolve_server_store_path(test_directory.path());
    let serialized_store_json = format!(
        r#"{{"store_format":{SERVER_STORE_FORMAT},"saved_servers":[{{"server_name":"work","server_addresses":["laptop.local:7654"],"connection_token":"a secret","colour":"red","added_at":{{"secs_since_epoch":100,"nanos_since_epoch":0}},"last_used_at":null}}]}}"#
    );
    std::fs::create_dir_all(server_store_path.parent().expect("the remote directory"))
        .expect("make it");
    std::fs::write(&server_store_path, &serialized_store_json).expect("write the store by hand");

    let unknown_field_store_error = ServerStore::load_server_store_from_path(&server_store_path)
        .expect_err("an unknown field is refused");
    let error_detail = serde_json::from_str::<ServerStore>(&serialized_store_json)
        .expect_err("an unknown field does not decode")
        .to_string();
    assert_eq!(
        unknown_field_store_error.to_string(),
        format!(
            "the saved servers file at {} is unreadable: {error_detail}",
            server_store_path.display()
        )
    );
}

#[test]
fn a_store_carrying_an_unknown_top_level_field_is_unreadable() {
    let serialized_store_json =
        format!(r#"{{"owner":"ada","store_format":{SERVER_STORE_FORMAT},"saved_servers":[]}}"#);

    let unknown_field_store_error =
        serde_json::from_str::<ServerStore>(&serialized_store_json).expect_err("refused");
    assert_eq!(
        unknown_field_store_error.to_string(),
        "unknown field `owner`, expected `store_format` or `saved_servers` at line 1 column 8"
    );
}

#[test]
fn a_fingerprint_written_as_null_reads_back_as_none() {
    let saved_server_json = serde_json::json!({
        "server_name": "work",
        "server_addresses": ["laptop.local:7654"],
        "connection_token": "a secret",
        "certificate_fingerprint": null,
        "added_at": SystemTime::UNIX_EPOCH,
        "last_used_at": null,
    });

    let decoded_saved_server: SavedServer =
        serde_json::from_value(saved_server_json).expect("null reads");
    assert_eq!(decoded_saved_server.certificate_fingerprint, None);
}

#[test]
fn a_directory_where_the_store_belongs_is_refused_rather_than_read_as_empty() {
    let test_directory = TempDir::new().expect("make a test directory");
    let server_store_path = resolve_server_store_path(test_directory.path());
    std::fs::create_dir_all(&server_store_path).expect("make a directory at the store path");

    let directory_store_error = ServerStore::load_server_store_from_path(&server_store_path)
        .expect_err("a directory is not a store");
    let IpcError::RemoteFileUnreadable {
        remote_file,
        remote_file_path: reported_file_path,
        ..
    } = directory_store_error
    else {
        panic!(
            "a directory at the store path names the saved servers file: {directory_store_error}"
        );
    };
    assert_eq!(remote_file, RemoteFile::SavedServers);
    assert_eq!(reported_file_path, server_store_path.display().to_string());
}

#[test]
fn writing_where_the_directory_cannot_exist_is_a_saved_servers_write_failure() {
    let test_directory = TempDir::new().expect("make a test directory");
    std::fs::write(
        test_directory.path().join("remote"),
        b"a file, not a directory",
    )
    .expect("write it");
    let server_store_path = resolve_server_store_path(test_directory.path());

    let write_store_error = build_single_server_store()
        .write_server_store_to_path(&server_store_path)
        .expect_err("a file in the directory's place stops the write");
    let IpcError::RemoteFileWrite {
        remote_file,
        remote_file_path: reported_file_path,
        ..
    } = write_store_error
    else {
        panic!("a failed write names the saved servers file: {write_store_error}");
    };
    assert_eq!(remote_file, RemoteFile::SavedServers);
    assert_eq!(reported_file_path, server_store_path.display().to_string());
    assert!(
        !server_store_path.exists(),
        "and nothing was written at {}",
        server_store_path.display()
    );
}

#[cfg(unix)]
#[test]
fn a_store_file_that_was_group_readable_is_private_after_the_write() {
    use std::os::unix::fs::PermissionsExt;

    let test_directory = TempDir::new().expect("make a test directory");
    let server_store_path = resolve_server_store_path(test_directory.path());
    build_single_server_store()
        .write_server_store_to_path(&server_store_path)
        .expect("write the store");
    std::fs::set_permissions(&server_store_path, std::fs::Permissions::from_mode(0o644))
        .expect("open the file up");

    build_single_server_store()
        .write_server_store_to_path(&server_store_path)
        .expect("write the store again");

    let file_mode = std::fs::metadata(&server_store_path)
        .expect("stat the store")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(file_mode, 0o600);
}

#[test]
fn saving_an_address_again_moves_its_record_to_the_end() {
    let mut store = ServerStore::new();
    store
        .save_server(build_saved_server(Some("work"), "desk.local:7654"))
        .expect("save the first");
    store
        .save_server(build_saved_server(Some("home"), "laptop.local:7654"))
        .expect("save the second");

    let mut replacement_saved_server = build_saved_server(Some("work"), "desk.local:7654");
    replacement_saved_server.connection_token = ConnectionToken::from_secret("a rotated secret");
    store
        .save_server(replacement_saved_server.clone())
        .expect("the same machine saves again");

    assert_eq!(
        store.saved_servers,
        vec![
            build_saved_server(Some("home"), "laptop.local:7654"),
            replacement_saved_server
        ]
    );
}

#[test]
fn a_server_may_be_named_by_its_own_address() {
    let mut store = ServerStore::new();
    store
        .save_server(build_saved_server(
            Some("desk.local:7654"),
            "desk.local:7654",
        ))
        .expect("a record may answer to one word both ways");

    assert_eq!(
        store.find_saved_server("desk.local:7654"),
        SavedServerLookup::Saved(&store.saved_servers[0])
    );
}

#[test]
fn a_name_several_records_hold_is_refused_naming_the_first_holder() {
    // A hand-written file can hold what `save_server` refuses under rule 2.
    let mut store = ServerStore::new();
    store
        .saved_servers
        .push(build_saved_server(Some("work"), "desk.local:7654"));
    store
        .saved_servers
        .push(build_saved_server(Some("work"), "laptop.local:7654"));

    let save_refusal = store
        .save_server(build_saved_server(Some("work"), "phone.local:7654"))
        .expect_err("the name is held");

    assert_eq!(save_refusal.server_name, "work");
    assert_eq!(
        save_refusal.server_addresses.get_first_address(),
        "desk.local:7654"
    );
    assert_eq!(store.saved_servers.len(), 2, "and nothing was added");
}

#[test]
fn forgetting_one_of_two_servers_leaves_the_other_where_it_was() {
    let mut store = ServerStore::new();
    store
        .save_server(build_saved_server(Some("work"), "desk.local:7654"))
        .expect("save the first");
    store
        .save_server(build_saved_server(Some("home"), "laptop.local:7654"))
        .expect("save the second");

    assert_eq!(
        store.forget_saved_server("desk.local:7654"),
        Some(build_saved_server(Some("work"), "desk.local:7654"))
    );

    assert_eq!(
        store.saved_servers,
        vec![build_saved_server(Some("home"), "laptop.local:7654")]
    );
    assert_eq!(store.find_saved_server("work"), SavedServerLookup::NotSaved);
    assert_eq!(
        store.find_saved_server("home"),
        SavedServerLookup::Saved(&store.saved_servers[0])
    );
}

#[test]
fn a_refusal_over_an_address_held_as_a_name_says_how_to_free_it() {
    let mut store = ServerStore::new();
    store
        .save_server(build_saved_server(
            Some("laptop.local:7654"),
            "desk.local:7654",
        ))
        .expect("the first save");

    let save_refusal = store
        .save_server(build_saved_server(None, "laptop.local:7654"))
        .expect_err("the address is another record's name");

    assert_eq!(
        save_refusal.to_string(),
        "the name laptop.local:7654 already belongs to desk.local:7654; run \
         `koshi remote forget laptop.local:7654` first, or pick another name"
    );
    assert_eq!(
        store.forget_saved_server("laptop.local:7654"),
        Some(build_saved_server(
            Some("laptop.local:7654"),
            "desk.local:7654"
        )),
        "the forget the message names drops the holder"
    );
}

#[test]
fn an_address_list_refuses_none_too_many_and_a_repeat() {
    let build_numbered_addresses = |address_count: usize| -> Vec<String> {
        (1..=address_count)
            .map(|address_number| format!("192.0.2.{address_number}:7654"))
            .collect()
    };

    assert_eq!(
        ServerAddresses::try_from(Vec::new()),
        Err(ServerAddressesError::NoAddress)
    );
    assert_eq!(
        ServerAddresses::try_from(build_numbered_addresses(16)).map(Vec::from),
        Ok(build_numbered_addresses(16))
    );
    let too_many_error = ServerAddresses::try_from(build_numbered_addresses(17))
        .expect_err("a server holds at most 16 addresses");
    assert_eq!(
        too_many_error,
        ServerAddressesError::TooManyAddresses { address_count: 17 }
    );
    assert_eq!(
        too_many_error.to_string(),
        "a server holds at most 16 addresses, and 17 were given"
    );
    let repeated_error = ServerAddresses::try_from(vec![
        "desk.local:7654".to_string(),
        "192.0.2.20:7654".to_string(),
        "desk.local:7654".to_string(),
    ])
    .expect_err("one address is given twice");
    assert_eq!(
        repeated_error.to_string(),
        "the address desk.local:7654 is given twice"
    );
}

#[test]
fn a_file_whose_server_has_no_address_or_a_repeated_one_is_refused() {
    for (addresses_json, expected_detail) in [
        ("[]", "a server needs at least one address"),
        (
            r#"["desk.local:7654","desk.local:7654"]"#,
            "the address desk.local:7654 is given twice",
        ),
    ] {
        let decode_error = serde_json::from_str::<ServerAddresses>(addresses_json)
            .expect_err("the list breaks a rule");
        assert_eq!(decode_error.to_string(), expected_detail);
    }
}

#[test]
fn a_server_with_several_addresses_survives_the_file_it_is_written_to() {
    let test_directory = TempDir::new().expect("make a test directory");
    let server_store_path = resolve_server_store_path(test_directory.path());
    let mut store = ServerStore::new();
    store
        .save_server(SavedServer {
            last_reached_address: Some("desk.local:7654".to_string()),
            ..build_server_at(Some("work"), &["192.0.2.20:7654", "desk.local:7654"])
        })
        .expect("the first save");

    store
        .write_server_store_to_path(&server_store_path)
        .expect("write the store");

    assert_eq!(
        std::fs::read_to_string(&server_store_path).expect("read the file"),
        format!(
            r#"{{"store_format":3,"saved_servers":[{{"server_name":"work","server_addresses":["192.0.2.20:7654","desk.local:7654"],"last_reached_address":"desk.local:7654","connection_token":"a secret","certificate_fingerprint":"{}","added_at":{{"secs_since_epoch":100,"nanos_since_epoch":0}},"last_used_at":null}}]}}"#,
            "ab".repeat(32)
        )
    );
    assert_eq!(
        ServerStore::load_server_store_from_path(&server_store_path).expect("read it back"),
        store
    );
}

#[test]
fn a_dial_starts_with_the_last_reached_address_and_keeps_the_order_of_the_others() {
    let mut saved_server = build_server_at(
        None,
        &["192.0.2.20:7654", "desk.local:7654", "100.101.102.103:7654"],
    );
    for (last_reached_address, expected_dial_addresses) in [
        (
            None,
            ["192.0.2.20:7654", "desk.local:7654", "100.101.102.103:7654"],
        ),
        (
            Some("100.101.102.103:7654"),
            ["100.101.102.103:7654", "192.0.2.20:7654", "desk.local:7654"],
        ),
        (
            Some("gone.local:7654"),
            ["192.0.2.20:7654", "desk.local:7654", "100.101.102.103:7654"],
        ),
    ] {
        saved_server.last_reached_address = last_reached_address.map(str::to_string);
        assert_eq!(
            saved_server.list_addresses_in_dial_order(),
            expected_dial_addresses,
            "last reached at {last_reached_address:?}"
        );
    }
}

#[test]
fn a_server_is_found_by_every_one_of_its_addresses() {
    let mut store = ServerStore::new();
    store
        .save_server(build_server_at(
            Some("work"),
            &["192.0.2.20:7654", "desk.local:7654"],
        ))
        .expect("the first save");

    for server_selector in ["work", "192.0.2.20:7654", "desk.local:7654"] {
        assert_eq!(
            store.find_saved_server(server_selector),
            SavedServerLookup::Saved(&store.saved_servers[0]),
            "the selector {server_selector}"
        );
    }
    assert_eq!(store.saved_servers[0].get_server_reference(), "work");
    assert_eq!(
        build_server_at(None, &["192.0.2.20:7654", "desk.local:7654"]).get_server_reference(),
        "192.0.2.20:7654"
    );
}

#[test]
fn saving_a_server_replaces_the_records_it_covers_and_refuses_one_it_shares_an_address_with() {
    let mut store = ServerStore::new();
    store
        .save_server(build_saved_server(Some("work"), "192.0.2.20:7654"))
        .expect("the first save");
    let covering_server = build_server_at(Some("work"), &["192.0.2.20:7654", "desk.local:7654"]);
    store
        .save_server(covering_server.clone())
        .expect("every address of the old record is in the new one");
    assert_eq!(store.saved_servers, vec![covering_server.clone()]);

    let save_refusal = store
        .save_server(build_server_at(
            Some("home"),
            &["laptop.local:7654", "desk.local:7654"],
        ))
        .expect_err("one address belongs to another server");
    assert_eq!(
        save_refusal.to_string(),
        "the name desk.local:7654 already belongs to 192.0.2.20:7654, desk.local:7654; run \
         `koshi remote forget desk.local:7654` first, or pick another name"
    );
    assert_eq!(store.saved_servers, vec![covering_server]);
}

/// The invite code of the machine with the fingerprint 32 `ab`, named
/// `host_name`, at `invite_hosts` and port 7654, with the one-time secret
/// `invite_secret`.
fn build_invite_code(
    host_name: Option<&str>,
    invite_hosts: &[&str],
    invite_secret: &str,
) -> InviteCode {
    InviteCode {
        certificate_fingerprint: "ab".repeat(32),
        invite_secret: ConnectionToken::from_secret(invite_secret),
        port: 7654,
        host_name: host_name.map(str::to_string),
        invite_addresses: invite_hosts
            .iter()
            .map(|invite_host| match invite_host.parse() {
                Ok(ip_address) => InviteAddress::IpAddress(ip_address),
                Err(_) => InviteAddress::HostName((*invite_host).to_string()),
            })
            .collect(),
    }
}

/// The code with `invite_secret` that brings `invite_addresses`.
fn build_pending_invite(invite_secret: &str, invite_addresses: &[&str]) -> PendingInvite {
    PendingInvite {
        invite_secret: ConnectionToken::from_secret(invite_secret),
        invite_addresses: invite_addresses
            .iter()
            .map(|invite_address| (*invite_address).to_string())
            .collect(),
    }
}

/// The join that is pending in `saved_server`.
fn get_pending_join(saved_server: &SavedServer) -> PendingJoin {
    saved_server
        .pending_join
        .clone()
        .expect("a join is pending in the record")
}

/// Apply `join_settlement`, which came from `reached_address`, as the answer to the
/// code used last in the pending join of `waiting_server`.
fn settle_newest_code(
    store: &mut ServerStore,
    waiting_server: &SavedServer,
    reached_address: &str,
    join_settlement: JoinSettlement,
) -> Option<SavedServer> {
    let pending_join = get_pending_join(waiting_server);
    store.settle_pending_join(
        &pending_join.granted_token,
        InviteAnswer {
            invite_secret: pending_join.newest_invite.invite_secret,
            reached_address: reached_address.to_string(),
            join_settlement,
        },
    )
}

/// A grant given 701 seconds after the epoch.
fn build_grant() -> JoinSettlement {
    JoinSettlement::Granted {
        granted_at: build_timestamp(701),
    }
}

#[test]
fn a_join_of_an_unknown_machine_saves_a_new_server_that_waits_for_its_answer() {
    let mut store = ServerStore::new();

    let saved_server = store.save_pending_join(
        &build_invite_code(
            Some("desk"),
            &["192.0.2.20", "2001:db8::20", "desk.local"],
            "code",
        ),
        None,
        build_timestamp(700),
    );

    let granted_token = get_pending_join(&saved_server).granted_token;
    assert_eq!(granted_token.expose_secret().len(), 64);
    assert_eq!(
        saved_server,
        SavedServer {
            server_name: Some("desk".to_string()),
            server_addresses: build_server_addresses(&[
                "192.0.2.20:7654",
                "[2001:db8::20]:7654",
                "desk.local:7654",
            ]),
            last_reached_address: None,
            connection_token: granted_token.clone(),
            certificate_fingerprint: Some("ab".repeat(32)),
            added_at: build_timestamp(700),
            last_used_at: None,
            access_end: None,
            pending_join: Some(PendingJoin {
                newest_invite: build_pending_invite("code", &[]),
                earlier_invites: Vec::new(),
                granted_token,
            }),
        }
    );
    assert!(saved_server.is_saved_by_pending_join());
    assert_eq!(store.saved_servers, vec![saved_server]);
}

#[test]
fn a_join_of_a_saved_machine_adds_the_addresses_of_the_code_once_it_is_granted() {
    let mut store = ServerStore::new();
    let known_server = SavedServer {
        last_reached_address: Some("old.local:7654".to_string()),
        last_used_at: Some(build_timestamp(300)),
        ..build_server_at(Some("work"), &["192.0.2.99:7654", "old.local:7654"])
    };
    store
        .save_server(known_server.clone())
        .expect("a store with nothing in it takes any name");

    let saved_server = store.save_pending_join(
        &build_invite_code(Some("desk"), &["192.0.2.20", "192.0.2.99"], "code"),
        None,
        build_timestamp(700),
    );

    let pending_join = get_pending_join(&saved_server);
    assert_eq!(
        saved_server,
        SavedServer {
            pending_join: Some(PendingJoin {
                newest_invite: build_pending_invite(
                    "code",
                    &["192.0.2.20:7654", "192.0.2.99:7654"]
                ),
                earlier_invites: Vec::new(),
                granted_token: pending_join.granted_token.clone(),
            }),
            ..known_server.clone()
        }
    );
    assert!(!saved_server.is_saved_by_pending_join());
    assert_eq!(store.saved_servers, vec![saved_server.clone()]);
    assert_eq!(
        saved_server.list_addresses_in_dial_order(),
        ["old.local:7654", "192.0.2.20:7654", "192.0.2.99:7654"]
    );

    let settled_server =
        settle_newest_code(&mut store, &saved_server, "192.0.2.20:7654", build_grant());

    let expected_server = SavedServer {
        server_addresses: build_server_addresses(&[
            "old.local:7654",
            "192.0.2.20:7654",
            "192.0.2.99:7654",
        ]),
        connection_token: pending_join.granted_token,
        last_reached_address: Some("192.0.2.20:7654".to_string()),
        last_used_at: Some(build_timestamp(701)),
        ..known_server
    };
    assert_eq!(settled_server, Some(expected_server.clone()));
    assert_eq!(store.saved_servers, vec![expected_server]);
}

#[test]
fn a_join_gives_its_fingerprint_to_a_record_that_holds_none_and_has_an_address_of_the_code() {
    for (typed_address, record_address) in [
        (None, "192.0.2.20:7654"),
        (Some("desk.example.com:7654"), "desk.example.com:7654"),
    ] {
        let mut store = ServerStore::new();
        let unchecked_server = SavedServer {
            certificate_fingerprint: None,
            ..build_saved_server(Some("work"), record_address)
        };
        let other_unchecked_server = SavedServer {
            certificate_fingerprint: None,
            ..build_saved_server(Some("other"), "192.0.2.40:7654")
        };
        store.saved_servers = vec![unchecked_server.clone(), other_unchecked_server.clone()];
        let invite_code = build_invite_code(Some("desk"), &["192.0.2.20"], "code");

        let saved_server =
            store.save_pending_join(&invite_code, typed_address, build_timestamp(700));

        assert_eq!(
            saved_server,
            SavedServer {
                certificate_fingerprint: Some(invite_code.certificate_fingerprint),
                pending_join: saved_server.pending_join.clone(),
                ..unchecked_server
            }
        );
        let mut expected_addresses = vec![record_address.to_string()];
        expected_addresses.extend(typed_address.map(|_| "192.0.2.20:7654".to_string()));
        assert_eq!(
            saved_server.list_addresses_in_dial_order(),
            expected_addresses
        );
        assert!(!saved_server.is_saved_by_pending_join());
        assert_eq!(
            store.saved_servers,
            vec![other_unchecked_server, saved_server]
        );
    }
}

#[test]
fn a_join_of_a_saved_machine_with_no_name_leaves_it_with_no_name() {
    let mut store = ServerStore::new();
    store
        .save_server(build_saved_server(None, "192.0.2.20:7654"))
        .expect("a store with nothing in it takes any name");

    let saved_server = store.save_pending_join(
        &build_invite_code(Some("desk"), &["192.0.2.20"], "code"),
        None,
        build_timestamp(700),
    );

    assert_eq!(saved_server.server_name, None);
}

/// Three records of the machine of [`build_invite_code`], the first one used
/// last, and one record of another machine at an address of the second one.
fn build_store_with_three_records_of_one_machine() -> ServerStore {
    ServerStore {
        saved_servers: vec![
            SavedServer {
                last_used_at: Some(build_timestamp(900)),
                ..build_saved_server(Some("desk-tailnet"), "100.101.102.103:7654")
            },
            build_saved_server(Some("desk-home"), "192.0.2.20:7654"),
            SavedServer {
                last_used_at: Some(build_timestamp(400)),
                ..build_server_at(Some("desk-office"), &["192.0.2.30:7654", "192.0.2.40:7654"])
            },
            SavedServer {
                certificate_fingerprint: Some("cd".repeat(32)),
                ..build_saved_server(Some("other"), "192.0.2.20:7654")
            },
        ],
        ..ServerStore::new()
    }
}

#[test]
fn a_granted_join_makes_the_records_of_one_machine_one_record_with_every_address() {
    for join_settlement in [build_grant(), JoinSettlement::EarlierSecretStands] {
        let mut store = build_store_with_three_records_of_one_machine();
        let other_machine = store.saved_servers[3].clone();
        let waiting_server = store.save_pending_join(
            &build_invite_code(Some("desk"), &["192.0.2.20"], "code"),
            None,
            build_timestamp(1_000),
        );

        let settled_server = settle_newest_code(
            &mut store,
            &waiting_server,
            "192.0.2.20:7654",
            join_settlement,
        )
        .expect("the record is still saved");

        assert_eq!(settled_server.server_name.as_deref(), Some("desk-tailnet"));
        assert_eq!(
            settled_server.server_addresses,
            build_server_addresses(&[
                "192.0.2.20:7654",
                "100.101.102.103:7654",
                "192.0.2.30:7654",
                "192.0.2.40:7654",
            ])
        );
        assert_eq!(settled_server.pending_join, None);
        assert_eq!(store.saved_servers, vec![other_machine, settled_server]);
    }
}

#[test]
fn a_refused_join_leaves_every_record_of_the_machine_with_its_secret_and_its_addresses() {
    let mut store = build_store_with_three_records_of_one_machine();
    let mut expected_servers = store.saved_servers.clone();
    // The record of the join moves to the end.
    expected_servers.rotate_left(1);
    let waiting_server = store.save_pending_join(
        &build_invite_code(
            Some("desk"),
            &["192.0.2.20", "192.0.2.30", "192.0.2.40"],
            "code",
        ),
        None,
        build_timestamp(1_000),
    );

    settle_newest_code(
        &mut store,
        &waiting_server,
        "laptop.local:7654",
        JoinSettlement::Refused,
    );

    assert_eq!(store.saved_servers, expected_servers);
}

#[test]
fn a_second_code_goes_to_the_record_whose_join_is_pending_and_not_to_the_last_used_one() {
    let mut store = build_store_with_three_records_of_one_machine();
    store.save_pending_join(
        &build_invite_code(Some("desk"), &["192.0.2.20"], "first code"),
        None,
        build_timestamp(1_000),
    );
    store.mark_server_used(&"ab".repeat(32), "192.0.2.30:7654", build_timestamp(2_000));

    let waiting_server = store.save_pending_join(
        &build_invite_code(Some("desk"), &["192.0.2.20"], "second code"),
        None,
        build_timestamp(3_000),
    );

    assert_eq!(waiting_server.server_name.as_deref(), Some("desk-tailnet"));
    assert_eq!(
        store
            .saved_servers
            .iter()
            .filter(|saved_server| saved_server.pending_join.is_some())
            .count(),
        1
    );
}

#[test]
fn a_granted_join_cuts_the_address_list_to_sixteen_and_drops_the_oldest_ones() {
    let mut store = ServerStore::new();
    let old_addresses: Vec<String> = (0..16)
        .map(|address_number| format!("192.0.2.{address_number}:7654"))
        .collect();
    store.saved_servers.push(SavedServer {
        server_addresses: ServerAddresses::try_from(old_addresses.clone())
            .expect("sixteen addresses are allowed"),
        last_reached_address: Some("192.0.2.15:7654".to_string()),
        ..build_saved_server(Some("desk"), "192.0.2.0:7654")
    });
    let waiting_server = store.save_pending_join(
        &build_invite_code(None, &["198.51.100.1", "198.51.100.2"], "code"),
        None,
        build_timestamp(700),
    );
    let mut expected_addresses = vec![
        "192.0.2.15:7654".to_string(),
        "198.51.100.1:7654".to_string(),
        "198.51.100.2:7654".to_string(),
    ];
    expected_addresses.extend_from_slice(&old_addresses[..15]);
    assert_eq!(
        waiting_server.list_addresses_in_dial_order(),
        expected_addresses,
        "a dial of a pending join tries every address"
    );
    expected_addresses.truncate(16);

    let settled_server = settle_newest_code(
        &mut store,
        &waiting_server,
        "198.51.100.1:7654",
        build_grant(),
    )
    .expect("the record is still saved");

    assert_eq!(
        settled_server.server_addresses.list_addresses(),
        expected_addresses
    );
}

#[test]
fn a_join_does_not_bring_back_an_address_the_user_removed() {
    let mut store = ServerStore::new();
    store.saved_servers.push(SavedServer {
        last_reached_address: Some("192.0.2.99:7654".to_string()),
        ..build_server_at(Some("desk"), &["old.local:7654"])
    });
    let waiting_server = store.save_pending_join(
        &build_invite_code(None, &["192.0.2.20"], "code"),
        None,
        build_timestamp(700),
    );

    let settled_server = settle_newest_code(
        &mut store,
        &waiting_server,
        "192.0.2.20:7654",
        build_grant(),
    )
    .expect("the record is still saved");

    assert_eq!(
        settled_server.server_addresses.list_addresses(),
        ["192.0.2.20:7654", "old.local:7654"]
    );
}

#[test]
fn a_new_code_for_a_waiting_join_keeps_its_lasting_secret_and_its_earlier_code() {
    let mut store = ServerStore::new();
    let first_join = get_pending_join(&store.save_pending_join(
        &build_invite_code(Some("desk"), &["192.0.2.20"], "first code"),
        None,
        build_timestamp(700),
    ));

    for _ in 0..2 {
        let saved_server = store.save_pending_join(
            &build_invite_code(Some("desk"), &["192.0.2.30"], "second code"),
            None,
            build_timestamp(800),
        );

        assert_eq!(
            get_pending_join(&saved_server),
            PendingJoin {
                newest_invite: build_pending_invite("second code", &["192.0.2.30:7654"]),
                earlier_invites: vec![build_pending_invite("first code", &[])],
                granted_token: first_join.granted_token.clone(),
            }
        );
        assert!(saved_server.is_saved_by_pending_join());
        assert_eq!(saved_server.server_name.as_deref(), Some("desk"));
        assert_eq!(
            saved_server.list_addresses_in_dial_order(),
            ["192.0.2.30:7654", "192.0.2.20:7654"]
        );
        assert_eq!(store.saved_servers, vec![saved_server]);
    }
}

#[test]
fn a_pending_join_holds_the_sixteen_newest_codes() {
    let mut store = ServerStore::new();
    for code_number in 0..=MAX_PENDING_INVITE_COUNT {
        store.save_pending_join(
            &build_invite_code(
                Some("desk"),
                &["192.0.2.20"],
                &format!("code {code_number}"),
            ),
            None,
            build_timestamp(700),
        );
    }

    let expected_secrets: Vec<ConnectionToken> = (1..=MAX_PENDING_INVITE_COUNT)
        .rev()
        .map(|code_number| ConnectionToken::from_secret(format!("code {code_number}")))
        .collect();
    assert_eq!(
        get_pending_join(&store.saved_servers[0])
            .list_invite_secrets()
            .cloned()
            .collect::<Vec<ConnectionToken>>(),
        expected_secrets
    );
}

/// Two koshi join one machine at the same moment with two codes. The server
/// refuses the second code, then takes the first one.
#[test]
fn a_refused_code_leaves_the_grant_of_another_code_that_is_still_sent() {
    for known_servers in [
        Vec::new(),
        vec![build_saved_server(Some("work"), "192.0.2.20:7654")],
    ] {
        let mut store = ServerStore::new();
        store.saved_servers = known_servers;
        let first_waiting_server = store.save_pending_join(
            &build_invite_code(Some("desk"), &["192.0.2.20"], "first code"),
            None,
            build_timestamp(700),
        );
        let second_waiting_server = store.save_pending_join(
            &build_invite_code(Some("desk"), &["192.0.2.20"], "second code"),
            None,
            build_timestamp(700),
        );

        let refused_server = settle_newest_code(
            &mut store,
            &second_waiting_server,
            "laptop.local:7654",
            JoinSettlement::Refused,
        )
        .expect("the first code is still pending");
        assert_eq!(
            get_pending_join(&refused_server)
                .list_invite_secrets()
                .collect::<Vec<&ConnectionToken>>(),
            [&ConnectionToken::from_secret("first code")]
        );
        assert_eq!(
            refused_server.connection_token,
            first_waiting_server.connection_token
        );
        let settled_server = settle_newest_code(
            &mut store,
            &first_waiting_server,
            "192.0.2.20:7654",
            build_grant(),
        )
        .expect("the record is still saved");

        assert_eq!(
            settled_server.connection_token,
            get_pending_join(&first_waiting_server).granted_token
        );
        assert_eq!(settled_server.pending_join, None);
        assert_eq!(store.saved_servers, vec![settled_server]);
    }
}

#[test]
fn the_refusal_of_an_earlier_code_keeps_the_code_used_last() {
    let mut store = ServerStore::new();
    let first_waiting_server = store.save_pending_join(
        &build_invite_code(Some("desk"), &["192.0.2.20"], "first code"),
        None,
        build_timestamp(700),
    );
    store.save_pending_join(
        &build_invite_code(Some("desk"), &["192.0.2.20"], "second code"),
        None,
        build_timestamp(700),
    );

    settle_newest_code(
        &mut store,
        &first_waiting_server,
        "laptop.local:7654",
        JoinSettlement::Refused,
    );

    assert_eq!(
        get_pending_join(&store.saved_servers[0])
            .list_invite_secrets()
            .collect::<Vec<&ConnectionToken>>(),
        [&ConnectionToken::from_secret("second code")]
    );
}

#[test]
fn a_joined_server_gets_the_first_name_no_other_record_answers_to() {
    let other_fingerprint = Some("cd".repeat(32));
    for (held_names, host_name, invite_hosts, expected_name) in [
        (vec![], Some("desk"), vec!["192.0.2.20"], "desk"),
        (vec!["desk"], Some("desk"), vec!["192.0.2.20"], "desk-2"),
        (vec!["DESK"], Some("desk"), vec!["192.0.2.20"], "desk-2"),
        (
            vec!["desk", "desk-2"],
            Some("desk"),
            vec!["192.0.2.20"],
            "desk-3",
        ),
        (vec![], None, vec!["192.0.2.20", "desk.local"], "192.0.2.20"),
        (vec![], None, vec!["2001:db8::20"], "2001:db8::20"),
        (vec![], None, vec!["desk.local"], "desk.local"),
    ] {
        let mut store = ServerStore::new();
        for (name_index, held_name) in held_names.iter().enumerate() {
            store
                .save_server(SavedServer {
                    certificate_fingerprint: other_fingerprint.clone(),
                    ..build_saved_server(Some(held_name), &format!("192.0.2.{name_index}:7654"))
                })
                .expect("the names and the addresses are free");
        }

        let saved_server = store.save_pending_join(
            &build_invite_code(host_name, &invite_hosts, "code"),
            None,
            build_timestamp(700),
        );

        assert_eq!(saved_server.server_name.as_deref(), Some(expected_name));
    }
}

#[test]
fn a_granted_join_puts_its_secret_and_the_address_that_answered_in_the_record() {
    for known_servers in [
        Vec::new(),
        vec![build_saved_server(Some("work"), "192.0.2.20:7654")],
    ] {
        let mut store = ServerStore::new();
        store.saved_servers = known_servers;
        let waiting_server = store.save_pending_join(
            &build_invite_code(Some("desk"), &["192.0.2.20", "desk.local"], "code"),
            None,
            build_timestamp(700),
        );
        let pending_join = get_pending_join(&waiting_server);

        let settled_server = settle_newest_code(
            &mut store,
            &waiting_server,
            "desk.local:7654",
            build_grant(),
        );

        let expected_server = SavedServer {
            server_addresses: build_server_addresses(&["192.0.2.20:7654", "desk.local:7654"]),
            connection_token: pending_join.granted_token.clone(),
            last_reached_address: Some("desk.local:7654".to_string()),
            last_used_at: Some(build_timestamp(701)),
            pending_join: None,
            ..waiting_server.clone()
        };
        assert_eq!(settled_server, Some(expected_server.clone()));
        assert_eq!(store.saved_servers, vec![expected_server.clone()]);

        assert_eq!(
            settle_newest_code(
                &mut store,
                &waiting_server,
                "laptop.local:7654",
                JoinSettlement::Refused
            ),
            Some(expected_server.clone()),
            "another koshi settled this join"
        );
        assert_eq!(store.saved_servers, vec![expected_server]);
    }
}

#[test]
fn a_join_whose_earlier_secret_stands_leaves_the_record_as_it_was_before_the_join() {
    let mut store = build_single_server_store();
    let waiting_server = store.save_pending_join(
        &build_invite_code(Some("desk"), &["laptop.local"], "code"),
        None,
        build_timestamp(700),
    );

    let settled_server = settle_newest_code(
        &mut store,
        &waiting_server,
        "laptop.local:7654",
        JoinSettlement::EarlierSecretStands,
    );

    let expected_server = build_saved_server(Some("work"), "laptop.local:7654");
    assert_eq!(settled_server, Some(expected_server.clone()));
    assert_eq!(store.saved_servers, vec![expected_server]);
}

#[test]
fn a_refused_join_removes_the_server_it_saved_and_keeps_a_server_with_an_earlier_secret() {
    let invite_code = build_invite_code(Some("desk"), &["laptop.local"], "code");
    let mut empty_store = ServerStore::new();
    let new_server = empty_store.save_pending_join(&invite_code, None, build_timestamp(700));
    assert_eq!(
        settle_newest_code(
            &mut empty_store,
            &new_server,
            "laptop.local:7654",
            JoinSettlement::Refused
        ),
        None
    );
    assert_eq!(empty_store.saved_servers, Vec::new());

    let mut known_store = build_single_server_store();
    let known_server = known_store.save_pending_join(&invite_code, None, build_timestamp(700));
    let expected_server = build_saved_server(Some("work"), "laptop.local:7654");
    assert_eq!(
        settle_newest_code(
            &mut known_store,
            &known_server,
            "laptop.local:7654",
            JoinSettlement::Refused
        ),
        Some(expected_server.clone())
    );
    assert_eq!(known_store.saved_servers, vec![expected_server]);
}

#[test]
fn the_answer_to_a_join_that_left_the_store_changes_nothing() {
    let mut store = ServerStore::new();
    let waiting_server = store.save_pending_join(
        &build_invite_code(Some("desk"), &["192.0.2.20"], "code"),
        None,
        build_timestamp(700),
    );
    store.forget_saved_server("desk");

    assert_eq!(
        settle_newest_code(
            &mut store,
            &waiting_server,
            "192.0.2.20:7654",
            build_grant(),
        ),
        None
    );
    assert_eq!(store.saved_servers, Vec::new());
}

#[test]
fn a_waiting_join_reads_back_from_the_file_and_prints_no_secret() {
    let test_directory = TempDir::new().expect("make a test directory");
    let server_store_path = resolve_server_store_path(test_directory.path());
    let mut store = ServerStore::new();
    let waiting_server = store.save_pending_join(
        &build_invite_code(Some("desk"), &["192.0.2.20"], "the one-time secret"),
        None,
        build_timestamp(700),
    );
    store
        .write_server_store_to_path(&server_store_path)
        .expect("write the store");

    assert_eq!(
        ServerStore::load_server_store_from_path(&server_store_path).expect("read the store"),
        store
    );
    let described_server = format!("{waiting_server:?}");
    let granted_token = get_pending_join(&waiting_server).granted_token;
    assert!(!described_server.contains("the one-time secret"));
    assert!(!described_server.contains(granted_token.expose_secret()));
}

/// The addresses `192.0.2.0:7654` to `192.0.2.15:7654`.
fn list_sixteen_addresses() -> Vec<String> {
    (0..16)
        .map(|address_number| format!("192.0.2.{address_number}:7654"))
        .collect()
}

/// A code with the sixteen addresses of [`list_sixteen_addresses`].
fn build_sixteen_address_code(invite_secret: &str) -> InviteCode {
    let invite_hosts: Vec<String> = (0..16)
        .map(|address_number| format!("192.0.2.{address_number}"))
        .collect();
    let invite_hosts: Vec<&str> = invite_hosts.iter().map(String::as_str).collect();
    build_invite_code(None, &invite_hosts, invite_secret)
}

#[test]
fn a_refused_code_takes_its_addresses_away_and_the_other_code_keeps_its_own() {
    let mut store = ServerStore::new();
    store.saved_servers = vec![build_saved_server(Some("desk"), "old.local:7654")];
    let first_waiting_server = store.save_pending_join(
        &build_invite_code(None, &["100.101.102.103"], "first code"),
        None,
        build_timestamp(700),
    );
    let second_waiting_server = store.save_pending_join(
        &build_sixteen_address_code("second code"),
        None,
        build_timestamp(700),
    );
    let mut expected_dial_addresses = list_sixteen_addresses();
    expected_dial_addresses.push("100.101.102.103:7654".to_string());
    expected_dial_addresses.push("old.local:7654".to_string());
    assert_eq!(
        second_waiting_server.list_addresses_in_dial_order(),
        expected_dial_addresses
    );

    settle_newest_code(
        &mut store,
        &second_waiting_server,
        "old.local:7654",
        JoinSettlement::Refused,
    );
    let settled_server = settle_newest_code(
        &mut store,
        &first_waiting_server,
        "old.local:7654",
        build_grant(),
    )
    .expect("the record is still saved");

    assert_eq!(
        settled_server.server_addresses.list_addresses(),
        ["100.101.102.103:7654", "old.local:7654"]
    );
}

/// Only the refused code has `desk.local:7654`, and the machine answers there.
#[test]
fn the_address_that_refused_a_code_stays_with_the_code_that_still_waits() {
    for (first_settlement, expected_addresses) in [
        (
            build_grant(),
            vec!["desk.local:7654", "192.0.2.30:7654", "192.0.2.99:7654"],
        ),
        (JoinSettlement::Refused, vec!["192.0.2.99:7654"]),
    ] {
        let mut store = ServerStore::new();
        store.saved_servers = vec![build_saved_server(Some("desk"), "192.0.2.99:7654")];
        let first_waiting_server = store.save_pending_join(
            &build_invite_code(None, &["192.0.2.30"], "first code"),
            None,
            build_timestamp(700),
        );
        let second_waiting_server = store.save_pending_join(
            &build_invite_code(None, &["192.0.2.40", "desk.local"], "second code"),
            None,
            build_timestamp(700),
        );

        let refused_server = settle_newest_code(
            &mut store,
            &second_waiting_server,
            "desk.local:7654",
            JoinSettlement::Refused,
        )
        .expect("the first code is still pending");
        assert_eq!(
            get_pending_join(&refused_server).newest_invite,
            build_pending_invite("first code", &["desk.local:7654", "192.0.2.30:7654"])
        );
        let settled_server = settle_newest_code(
            &mut store,
            &first_waiting_server,
            "desk.local:7654",
            first_settlement,
        )
        .expect("the record is still saved");

        assert_eq!(
            settled_server.server_addresses.list_addresses(),
            expected_addresses
        );
        assert_eq!(settled_server.pending_join, None);
    }
}

#[test]
fn a_grant_puts_the_addresses_of_the_codes_that_still_waited_last() {
    let mut store = ServerStore::new();
    store.saved_servers = vec![build_saved_server(Some("desk"), "old.local:7654")];
    let first_waiting_server = store.save_pending_join(
        &build_invite_code(None, &["100.101.102.103"], "first code"),
        None,
        build_timestamp(700),
    );
    store.save_pending_join(
        &build_sixteen_address_code("second code"),
        None,
        build_timestamp(700),
    );

    let settled_server = settle_newest_code(
        &mut store,
        &first_waiting_server,
        "old.local:7654",
        build_grant(),
    )
    .expect("the record is still saved");

    let mut expected_addresses = vec![
        "100.101.102.103:7654".to_string(),
        "old.local:7654".to_string(),
    ];
    expected_addresses.extend_from_slice(&list_sixteen_addresses()[..14]);
    assert_eq!(
        settled_server.server_addresses.list_addresses(),
        expected_addresses
    );
    assert_eq!(settled_server.pending_join, None);
}

#[test]
fn the_cut_to_sixteen_addresses_keeps_the_one_the_grant_came_from() {
    let mut store = ServerStore::new();
    store.saved_servers.push(SavedServer {
        server_addresses: ServerAddresses::try_from(list_sixteen_addresses())
            .expect("sixteen addresses are allowed"),
        ..build_saved_server(Some("desk"), "192.0.2.0:7654")
    });
    let waiting_server = store.save_pending_join(
        &build_invite_code(None, &["198.51.100.1", "198.51.100.2"], "code"),
        None,
        build_timestamp(700),
    );

    let settled_server = settle_newest_code(
        &mut store,
        &waiting_server,
        "192.0.2.15:7654",
        build_grant(),
    )
    .expect("the record is still saved");

    let mut expected_addresses = vec![
        "198.51.100.1:7654".to_string(),
        "198.51.100.2:7654".to_string(),
    ];
    expected_addresses.extend_from_slice(&list_sixteen_addresses()[..13]);
    expected_addresses.push("192.0.2.15:7654".to_string());
    assert_eq!(
        settled_server.server_addresses.list_addresses(),
        expected_addresses
    );
}

#[test]
fn a_code_whose_earlier_secret_stands_leaves_the_addresses_of_the_other_code_pending() {
    let mut store = ServerStore::new();
    store.saved_servers = vec![build_saved_server(Some("desk"), "old.local:7654")];
    store.save_pending_join(
        &build_invite_code(None, &["192.0.2.30", "192.0.2.31"], "first code"),
        None,
        build_timestamp(700),
    );
    let second_waiting_server = store.save_pending_join(
        &build_invite_code(None, &["192.0.2.40"], "second code"),
        None,
        build_timestamp(700),
    );

    let settled_server = settle_newest_code(
        &mut store,
        &second_waiting_server,
        "192.0.2.31:7654",
        JoinSettlement::EarlierSecretStands,
    )
    .expect("the record is still saved");

    assert_eq!(
        settled_server.server_addresses.list_addresses(),
        ["192.0.2.40:7654", "old.local:7654", "192.0.2.31:7654"]
    );
    assert_eq!(
        get_pending_join(&settled_server).newest_invite,
        build_pending_invite("first code", &["192.0.2.30:7654", "192.0.2.31:7654"])
    );
}

#[test]
fn a_code_used_again_keeps_the_address_typed_with_it_before() {
    let mut store = ServerStore::new();
    store.saved_servers = vec![build_saved_server(Some("desk"), "old.local:7654")];
    let invite_code = build_invite_code(None, &["192.0.2.20"], "code");
    store.save_pending_join(
        &invite_code,
        Some("desk.example.com:7654"),
        build_timestamp(700),
    );

    let waiting_server = store.save_pending_join(&invite_code, None, build_timestamp(800));

    let pending_join = get_pending_join(&waiting_server);
    assert_eq!(
        pending_join.newest_invite,
        build_pending_invite("code", &["192.0.2.20:7654", "desk.example.com:7654"])
    );
    assert_eq!(pending_join.earlier_invites, Vec::new());
}

/// The user replaces `192.0.2.20:7654` in one of two records of one machine. The
/// other record has the pending codes.
#[test]
fn a_replaced_address_leaves_every_code_of_its_machine_and_a_grant_from_it_does_not_save_it() {
    let mut store = ServerStore::new();
    let previous_server = build_server_at(Some("home"), &["192.0.2.20:7654", "home.local:7654"]);
    store.saved_servers = vec![
        previous_server.clone(),
        SavedServer {
            last_used_at: Some(build_timestamp(400)),
            ..build_saved_server(Some("desk"), "old.local:7654")
        },
    ];
    for invite_secret in ["first code", "second code"] {
        store.save_pending_join(
            &build_invite_code(
                None,
                &["192.0.2.20", "home.local", "192.0.2.30"],
                invite_secret,
            ),
            None,
            build_timestamp(700),
        );
    }
    let updated_server =
        build_server_at(Some("home"), &["100.101.102.103:7654", "home.local:7654"]);
    store.saved_servers[0] = updated_server.clone();

    store.remove_replaced_invite_addresses(&previous_server, &updated_server);

    let waiting_server = store.saved_servers[1].clone();
    let pending_join = get_pending_join(&waiting_server);
    let kept_addresses = ["home.local:7654", "192.0.2.30:7654"];
    assert_eq!(
        pending_join.newest_invite,
        build_pending_invite("second code", &kept_addresses)
    );
    assert_eq!(
        pending_join.earlier_invites,
        [build_pending_invite("first code", &kept_addresses)]
    );
    let settled_server = settle_newest_code(
        &mut store,
        &waiting_server,
        "192.0.2.20:7654",
        build_grant(),
    )
    .expect("the record is still saved");
    let expected_addresses = [
        "home.local:7654",
        "192.0.2.30:7654",
        "old.local:7654",
        "100.101.102.103:7654",
    ];
    assert_eq!(
        settled_server.server_addresses.list_addresses(),
        expected_addresses
    );
    assert_eq!(
        settled_server.list_addresses_in_dial_order(),
        expected_addresses
    );
    assert_eq!(store.saved_servers, vec![settled_server]);
}

#[test]
fn a_replaced_address_stays_in_a_code_of_another_machine() {
    let mut store = ServerStore::new();
    store.saved_servers = vec![build_saved_server(Some("desk"), "old.local:7654")];
    let waiting_server = store.save_pending_join(
        &build_invite_code(None, &["192.0.2.20"], "code"),
        None,
        build_timestamp(700),
    );
    let build_other_machine = |server_address: &str| SavedServer {
        certificate_fingerprint: Some("cd".repeat(32)),
        ..build_saved_server(Some("office"), server_address)
    };

    store.remove_replaced_invite_addresses(
        &build_other_machine("192.0.2.20:7654"),
        &build_other_machine("192.0.2.21:7654"),
    );

    assert_eq!(store.saved_servers, vec![waiting_server]);
}

#[test]
fn an_access_term_ends_as_much_later_as_it_has_time_left() {
    assert_eq!(
        AccessEnd::from_access_term(
            Some(AccessTerm {
                time_left_ms: 3_600_000,
                lifetime_ms: 86_400_000,
            }),
            build_timestamp(500),
        ),
        AccessEnd::At(build_timestamp(4_100))
    );
    assert_eq!(
        AccessEnd::from_access_term(None, build_timestamp(500)),
        AccessEnd::Never
    );
}

#[test]
fn an_access_term_past_the_longest_lifetime_ends_after_that_lifetime() {
    assert_eq!(
        AccessEnd::from_access_term(
            Some(AccessTerm {
                time_left_ms: u64::MAX,
                lifetime_ms: u64::MAX,
            }),
            build_timestamp(500),
        ),
        AccessEnd::At(build_timestamp(500) + MAX_TOKEN_LIFETIME_DURATION)
    );
}

#[test]
fn the_access_end_goes_only_to_the_server_that_holds_the_admitted_secret() {
    let mut store = ServerStore::new();
    let admitted_server = build_server_at(Some("work"), &["192.0.2.20:7654"]);
    let other_server = SavedServer {
        connection_token: ConnectionToken::from_secret("another secret"),
        certificate_fingerprint: Some("cd".repeat(32)),
        ..build_server_at(Some("home"), &["192.0.2.30:7654"])
    };
    store.saved_servers = vec![admitted_server.clone(), other_server.clone()];

    store.set_access_end(
        &admitted_server.connection_token,
        AccessEnd::At(build_timestamp(900)),
    );

    assert_eq!(
        store.saved_servers,
        vec![
            SavedServer {
                access_end: Some(AccessEnd::At(build_timestamp(900))),
                ..admitted_server
            },
            other_server,
        ]
    );
}
