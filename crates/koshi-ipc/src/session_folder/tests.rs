//! Tests for the session folder messages and the state folder paths.

use super::*;

#[test]
fn compute_fnv1a_64_hex_gives_the_published_test_values() {
    assert_eq!(compute_fnv1a_64_hex(b""), "cbf29ce484222325");
    assert_eq!(compute_fnv1a_64_hex(b"a"), "af63dc4c8601ec8c");
    assert_eq!(compute_fnv1a_64_hex(b"foobar"), "85944171f73967e8");
}

#[test]
fn the_state_folder_of_a_server_is_named_by_its_fingerprint() {
    assert_eq!(
        resolve_session_folder_state_path(Path::new("/home/user/.local/share/koshi"), "a"),
        Path::new("/home/user/.local/share/koshi/session-folders/af63dc4c8601ec8c")
    );
}

#[test]
fn has_stored_edits_finds_a_meta_file_in_the_outbox_or_the_spool() {
    let state_folder = tempfile::tempdir().expect("the temp folder makes");
    let state_folder_path = state_folder.path();
    assert!(!has_stored_edits(&state_folder_path.join("missing")));
    assert!(!has_stored_edits(state_folder_path));
    for folder_name in ["outbox", "spool"] {
        let folder_path = state_folder_path.join(folder_name);
        std::fs::create_dir(&folder_path).expect("the folder makes");
        assert!(!has_stored_edits(state_folder_path));
        std::fs::write(folder_path.join("1.data"), b"").expect("the data file writes");
        assert!(!has_stored_edits(state_folder_path));
        std::fs::write(folder_path.join("1.meta"), b"").expect("the meta file writes");
        assert!(has_stored_edits(state_folder_path));
        std::fs::remove_file(folder_path.join("1.meta")).expect("the meta file goes");
    }
}

#[test]
fn a_saved_server_has_stored_edits_only_with_a_fingerprint_whose_state_folder_holds_one() {
    let data_directory = tempfile::tempdir().expect("the temp folder makes");
    let mut saved_server = crate::remote_servers::SavedServer {
        server_name: Some("desk".to_string()),
        server_addresses: crate::remote_servers::ServerAddresses::from_single_address(
            "192.0.2.20:7654".to_string(),
        ),
        last_reached_address: None,
        connection_token: crate::protocol::ConnectionToken::from_secret("a secret"),
        certificate_fingerprint: Some("ab".repeat(32)),
        added_at: std::time::SystemTime::UNIX_EPOCH,
        last_used_at: None,
        access_end: None,
        pending_join: None,
    };
    assert!(!has_saved_server_stored_edits(
        data_directory.path(),
        &saved_server
    ));
    let outbox_path =
        resolve_session_folder_state_path(data_directory.path(), &"ab".repeat(32)).join("outbox");
    std::fs::create_dir_all(&outbox_path).expect("the outbox makes");
    std::fs::write(outbox_path.join("1.meta"), b"").expect("the meta file writes");
    assert!(has_saved_server_stored_edits(
        data_directory.path(),
        &saved_server
    ));
    saved_server.certificate_fingerprint = None;
    assert!(!has_saved_server_stored_edits(
        data_directory.path(),
        &saved_server
    ));
}

#[test]
fn has_stored_edits_is_true_for_a_folder_that_does_not_read() {
    let state_folder = tempfile::tempdir().expect("the temp folder makes");
    std::fs::write(state_folder.path().join("outbox"), b"").expect("the file writes");
    assert!(has_stored_edits(state_folder.path()));
}

#[test]
fn a_change_with_every_edit_state_reads_back_as_it_was() {
    let edit_states = [
        WaitingEditState::WaitingToSend,
        WaitingEditState::NeedsChoice,
        WaitingEditState::ChangedOnServer {
            copy_file_name: "report (laptop).pdf".to_string(),
        },
        WaitingEditState::GoneFromServer,
        WaitingEditState::Refused {
            reason_text: "no space left on device".to_string(),
            can_send_again: true,
        },
        WaitingEditState::Unreadable {
            reason_text: "the write log is damaged".to_string(),
        },
    ];
    let folder_change = SessionFolderChange {
        mount_path: Some(PathBuf::from("/home/user/koshi/desk")),
        waiting_edits_change: WaitingEditsChange::Every {
            waiting_edits: edit_states
                .into_iter()
                .zip(1..)
                .map(|(edit_state, entry_number)| WaitingEdit {
                    entry_number,
                    edit_revision: u64::MAX,
                    path_names: vec!["home".to_string(), "report.pdf".to_string()],
                    edit_state,
                })
                .collect(),
        },
        is_server_reachable: false,
        folder_event: Some(SessionFolderEvent::GrantEnded {
            waiting_edit_count: 6,
        }),
    };
    let change_json = serde_json::to_string(&folder_change).expect("the change writes");
    assert_eq!(
        serde_json::from_str::<SessionFolderChange>(&change_json).expect("the change reads"),
        folder_change
    );
}

/// A waiting edit whose path holds one name of `name_byte_count` bytes.
fn build_sized_edit(entry_number: u64, name_byte_count: usize) -> WaitingEdit {
    WaitingEdit {
        entry_number,
        edit_revision: 1,
        path_names: vec!["n".repeat(name_byte_count)],
        edit_state: WaitingEditState::NeedsChoice,
    }
}

fn build_change_of(waiting_edits_change: WaitingEditsChange) -> SessionFolderChange {
    SessionFolderChange {
        mount_path: None,
        waiting_edits_change,
        is_server_reachable: true,
        folder_event: None,
    }
}

/// 6,000 edits with paths of 3,500 bytes take more than one 16 MiB frame. Each
/// part and the change fit in one, and the parts in front of the change give
/// the edits in their order.
#[test]
fn a_change_larger_than_one_frame_goes_out_in_parts_that_each_fit() {
    let waiting_edits: Vec<WaitingEdit> = (1..=6_000)
        .map(|entry_number| build_sized_edit(entry_number, 3_500))
        .collect();
    for whole_change in [
        build_change_of(WaitingEditsChange::Every {
            waiting_edits: waiting_edits.clone(),
        }),
        build_change_of(WaitingEditsChange::Changed {
            waiting_edits: waiting_edits.clone(),
        }),
    ] {
        assert!(count_json_bytes(&whole_change) > crate::transport::MAX_FRAME_BYTE_COUNT as usize);

        let mut last_change = whole_change.clone();
        let waiting_edits_parts = last_change.take_waiting_edits_parts();

        assert_eq!(waiting_edits_parts.len(), 20);
        for waiting_edits_part in &waiting_edits_parts {
            assert!(count_json_bytes(waiting_edits_part) < 2 * MAX_WAITING_EDITS_BYTE_COUNT);
        }
        assert!(count_json_bytes(&last_change) < 2 * MAX_WAITING_EDITS_BYTE_COUNT);
        last_change.add_leading_waiting_edits(waiting_edits_parts.concat());
        assert_eq!(last_change, whole_change);
    }
}

#[test]
fn a_change_that_fits_in_one_frame_has_no_part() {
    for waiting_edits_change in [
        WaitingEditsChange::Every {
            waiting_edits: Vec::new(),
        },
        WaitingEditsChange::Changed {
            waiting_edits: vec![build_sized_edit(1, 10), build_sized_edit(2, 10)],
        },
        WaitingEditsChange::Changed {
            waiting_edits: vec![build_sized_edit(1, 2 * MAX_WAITING_EDITS_BYTE_COUNT)],
        },
        WaitingEditsChange::Removed { entry_number: 1 },
        WaitingEditsChange::Unchanged,
    ] {
        let whole_change = build_change_of(waiting_edits_change);
        let mut last_change = whole_change.clone();
        assert_eq!(
            last_change.take_waiting_edits_parts(),
            Vec::<Vec<WaitingEdit>>::new()
        );
        assert_eq!(last_change, whole_change);
    }
}

#[test]
fn each_change_applies_to_the_edits_that_waited_before_it() {
    let mut waiting_edit_by_entry_number = BTreeMap::new();
    let list_entry_sizes = |waiting_edit_by_entry_number: &BTreeMap<u64, WaitingEdit>| {
        waiting_edit_by_entry_number
            .iter()
            .map(|(entry_number, waiting_edit)| (*entry_number, waiting_edit.path_names[0].len()))
            .collect::<Vec<_>>()
    };
    for (waiting_edits_change, expected_entry_sizes) in [
        (
            WaitingEditsChange::Every {
                waiting_edits: vec![build_sized_edit(1, 1), build_sized_edit(2, 1)],
            },
            vec![(1, 1), (2, 1)],
        ),
        (
            WaitingEditsChange::Changed {
                waiting_edits: vec![build_sized_edit(2, 5), build_sized_edit(3, 1)],
            },
            vec![(1, 1), (2, 5), (3, 1)],
        ),
        (
            WaitingEditsChange::Removed { entry_number: 1 },
            vec![(2, 5), (3, 1)],
        ),
        (
            WaitingEditsChange::Removed { entry_number: 9 },
            vec![(2, 5), (3, 1)],
        ),
        (WaitingEditsChange::Unchanged, vec![(2, 5), (3, 1)]),
        (
            WaitingEditsChange::Every {
                waiting_edits: vec![build_sized_edit(4, 1)],
            },
            vec![(4, 1)],
        ),
    ] {
        waiting_edits_change.apply_to(&mut waiting_edit_by_entry_number);
        assert_eq!(
            list_entry_sizes(&waiting_edit_by_entry_number),
            expected_entry_sizes
        );
    }
}
