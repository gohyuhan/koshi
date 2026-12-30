//! Tests for reading the stored name of a macOS entry.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;

use super::*;

#[test]
fn the_stored_name_of_a_link_is_its_own_and_a_missing_entry_is_not_found() {
    let directory = tempfile::tempdir().expect("a temporary folder");
    let link_path = directory.path().join("link");
    std::os::unix::fs::symlink("nowhere", &link_path).expect("the link is made");
    let read_name_of = |entry_name: &str| {
        let entry_path = directory.path().join(entry_name);
        let entry_path_text =
            CString::new(entry_path.as_os_str().as_bytes()).expect("the path has no NUL");
        read_stored_name(libc::AT_FDCWD, &entry_path_text)
    };

    assert_eq!(read_name_of("link").expect("the name reads"), "link");
    assert_eq!(
        read_name_of("missing").expect_err("no entry stands").kind(),
        io::ErrorKind::NotFound
    );
}

/// A reply with the length word `reply_length`, the name offset `name_offset`, the
/// name length `name_length` and the bytes `name\0`.
fn build_reply(reply_length: u32, name_offset: i32, name_length: u32) -> Vec<u8> {
    [
        &reply_length.to_ne_bytes()[..],
        &name_offset.to_ne_bytes(),
        &name_length.to_ne_bytes(),
        b"name\0",
    ]
    .concat()
}

#[test]
fn a_reply_whose_name_lies_outside_it_has_no_name() {
    assert_eq!(
        parse_name_reply(&build_reply(17, 8, 5)),
        Some("name".into())
    );
    assert_eq!(
        parse_name_reply(&build_reply(17, 8, 4)),
        Some("name".into())
    );
    for malformed_reply in [
        build_reply(16, 8, 5),
        build_reply(18, 8, 5),
        build_reply(17, 9, 5),
        build_reply(17, -8, 5),
        build_reply(17, 8, u32::MAX),
        vec![0; 11],
        Vec::new(),
    ] {
        assert_eq!(parse_name_reply(&malformed_reply), None);
    }
}
