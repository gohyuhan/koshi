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
