//! Tests for the router's session folder service.

#[cfg(target_os = "linux")]
use super::*;

#[cfg(target_os = "linux")]
#[test]
fn a_machine_without_fusermount3_reads_the_install_text() {
    assert_eq!(
        missing_fusermount3_message("desk"),
        "this machine has no fusermount3, so desk's folder does not show here"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn waiters_for_one_mount_are_answered_together() {
    let mut service = SessionFolderService::default();
    let (first_sender, first_receiver) =
        std::sync::mpsc::channel::<koshi_ipc::router::RouterResult>();
    let (second_sender, second_receiver) =
        std::sync::mpsc::channel::<koshi_ipc::router::RouterResult>();
    service.add_open_waiter("desk", first_sender);
    service.add_open_waiter("desk", second_sender);
    assert!(service.has_open_in_progress("desk"));
    let (open_waiters, close_waiters) = service.take_folder_waiters("desk");
    assert_eq!(open_waiters.len(), 2);
    assert!(close_waiters.is_empty());
    assert!(!service.has_open_in_progress("desk"));
    let opened = koshi_ipc::router::RouterResult::SessionFolderOpened {
        mount_path: std::path::PathBuf::from("/home/user/koshi/desk"),
    };
    for response_sender in open_waiters {
        response_sender
            .send(opened.clone())
            .expect("the waiter is listening");
    }
    assert_eq!(
        first_receiver.try_recv().expect("the first waiter answers"),
        opened
    );
    assert_eq!(
        second_receiver
            .try_recv()
            .expect("the second waiter answers"),
        opened
    );
}

#[cfg(target_os = "linux")]
#[test]
fn close_waiters_are_taken_with_open_waiters() {
    let mut service = SessionFolderService::default();
    let (open_sender, _open_receiver) =
        std::sync::mpsc::channel::<koshi_ipc::router::RouterResult>();
    let (close_sender, _close_receiver) =
        std::sync::mpsc::channel::<koshi_ipc::router::RouterResult>();
    service.add_open_waiter("desk", open_sender);
    service.add_close_waiter("desk", close_sender);
    let (open_waiters, close_waiters) = service.take_folder_waiters("desk");
    assert_eq!(open_waiters.len(), 1);
    assert_eq!(close_waiters.len(), 1);
}
