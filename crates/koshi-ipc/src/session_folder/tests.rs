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
        waiting_edits: edit_states
            .into_iter()
            .zip(1..)
            .map(|(edit_state, entry_number)| WaitingEdit {
                entry_number,
                path_names: vec!["home".to_string(), "report.pdf".to_string()],
                edit_state,
            })
            .collect(),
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
