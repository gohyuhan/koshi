//! Tests for the mount lifetime of a session folder.

use super::*;

#[test]
fn folder_unmounts_only_when_idle_with_empty_outbox() {
    let start = Instant::now();
    let mut lifetime = SessionFolderMountLifetime::new(10);
    assert!(!lifetime.is_mounted());
    lifetime.note_first_use(start);
    assert!(lifetime.is_mounted());
    assert!(lifetime.should_attempt_unmount(start + Duration::from_secs(600), true));
    lifetime.set_attached_terminal_count(1, start);
    assert!(!lifetime.should_attempt_unmount(start + Duration::from_secs(601), true));
    lifetime.set_attached_terminal_count(0, start + Duration::from_secs(10));
    assert!(!lifetime.should_attempt_unmount(start + Duration::from_secs(609), true));
    assert!(!lifetime.should_attempt_unmount(start + Duration::from_secs(610), false));
    assert!(lifetime.should_attempt_unmount(start + Duration::from_secs(610), true));
    lifetime.note_unmount_refused(start + Duration::from_secs(610));
    assert!(!lifetime.should_attempt_unmount(start + Duration::from_secs(611), true));
    assert!(lifetime.should_attempt_unmount(start + Duration::from_secs(1210), true));
    lifetime.note_unmounted();
    assert!(!lifetime.is_mounted());
}

#[test]
fn the_idle_time_starts_when_the_last_of_two_terminals_detaches() {
    let start = Instant::now();
    let mut lifetime = SessionFolderMountLifetime::new(10);
    lifetime.note_first_use(start);
    lifetime.set_attached_terminal_count(2, start);
    lifetime.set_attached_terminal_count(1, start + Duration::from_secs(5));
    assert_eq!(lifetime.next_idle_unmount_at(true), None);
    lifetime.set_attached_terminal_count(0, start + Duration::from_secs(20));
    assert_eq!(
        lifetime.next_idle_unmount_at(true),
        Some(start + Duration::from_secs(620))
    );
    lifetime.set_attached_terminal_count(0, start + Duration::from_secs(300));
    assert_eq!(
        lifetime.next_idle_unmount_at(true),
        Some(start + Duration::from_secs(620))
    );
}
