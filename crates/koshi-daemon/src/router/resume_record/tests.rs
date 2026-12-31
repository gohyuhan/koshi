//! Tests for the router resume record's session folder descriptors.

use super::*;

fn empty_body_with_session_folder() -> RouterResumeBody {
    RouterResumeBody {
        next_forward_id: 1,
        records: Vec::new(),
        connections: Vec::new(),
        listeners: Vec::new(),
        session_folders: vec![RecordedSessionFolder {
            state_folder_key: "0123456789abcdef".to_string(),
            server_reference: "desk".to_string(),
            mount_key: "desk".to_string(),
            idle_minutes: 30,
            mount: RecordedSessionFolderMount::Nfs { socket_index: 0 },
        }],
    }
}

#[test]
fn a_resume_record_that_cannot_be_read_is_rejected_and_deleted() {
    let test_directory = tempfile::tempdir().expect("a test folder");
    let record_path = test_directory.path().join(ROUTER_RESUME_FILE_NAME);
    std::fs::write(&record_path, b"{\"reader_process_id\":").expect("the cut record is written");

    let resume_read = read_router_resume_record(&record_path);

    assert!(matches!(
        resume_read.outcome,
        RouterResumeReadOutcome::Rejected
    ));
    assert!(!record_path.exists());
}

#[test]
fn session_folder_descriptor_round_trips_through_json() {
    let body = empty_body_with_session_folder();
    let body_bytes = serde_json::to_vec(&body).expect("the body encodes");
    let decoded: RouterResumeBody = serde_json::from_slice(&body_bytes).expect("the body decodes");
    assert_eq!(decoded, body);
    assert_eq!(
        decoded.session_folders[0].mount,
        RecordedSessionFolderMount::Nfs { socket_index: 0 }
    );
    let mount_bytes =
        serde_json::to_string(&decoded.session_folders[0].mount).expect("the mount encodes");
    assert_eq!(mount_bytes, "{\"kind\":\"Nfs\",\"socket_index\":0}");
}

#[test]
fn taking_a_session_folder_without_its_socket_drops_it() {
    let mut parsed_router_resume = ParsedRouterResume {
        carried_sockets: Vec::new(),
        body: empty_body_with_session_folder(),
    };
    assert!(parsed_router_resume.take_session_folders().is_empty());
    assert!(parsed_router_resume.body.session_folders.is_empty());
}

#[cfg(unix)]
#[test]
fn taking_a_session_folder_returns_its_mount_kind_and_carried_socket() {
    use koshi_ipc::forward_stream::CarriedSocketKind;
    let mut parsed_router_resume = ParsedRouterResume {
        carried_sockets: vec![Some(OwnedCarriedSocket {
            socket: Some(CarriedSocket::UnixStream {
                descriptor: -1,
                socket_kind: CarriedSocketKind::Tcp,
            }),
        })],
        body: empty_body_with_session_folder(),
    };
    let mut session_folders = parsed_router_resume.take_session_folders();
    assert_eq!(session_folders.len(), 1);
    let session_folder = session_folders.remove(0);
    assert_eq!(session_folder.state_folder_key, "0123456789abcdef");
    assert_eq!(session_folder.server_reference, "desk");
    assert_eq!(session_folder.mount_key, "desk");
    assert_eq!(session_folder.idle_minutes, 30);
    assert_eq!(session_folder.mount_kind, SessionFolderMountKind::Nfs);
    assert_eq!(
        session_folder.carried_socket,
        CarriedSocket::UnixStream {
            descriptor: -1,
            socket_kind: CarriedSocketKind::Tcp,
        }
    );
}
