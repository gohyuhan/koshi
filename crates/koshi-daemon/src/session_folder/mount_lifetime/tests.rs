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
    lifetime.attach_terminal(start);
    assert!(!lifetime.should_attempt_unmount(start + Duration::from_secs(601), true));
    lifetime.detach_terminal(start + Duration::from_secs(10));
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
fn grant_end_forces_unmount_of_mounted_folder() {
    let start = Instant::now();
    let mut lifetime = SessionFolderMountLifetime::new(10);
    lifetime.attach_terminal(start);
    assert!(lifetime.should_force_unmount_on_grant_end());
    lifetime.note_unmounted();
    assert!(!lifetime.should_force_unmount_on_grant_end());
}
