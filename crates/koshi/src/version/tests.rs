//! Tests for the build this program reports.

use super::*;

#[test]
fn the_reported_build_is_the_one_this_program_was_compiled_at() {
    assert_eq!(
        ClientVersion::build_client_version(),
        ClientVersion {
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    );
}
