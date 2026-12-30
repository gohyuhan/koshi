//! Tests for the macOS attribute reads: every value against `fstatat` and
//! `faccessat`, an entry with an ACL or a flag, a folder with no search right, and
//! an answer that ends too early.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

use super::super::entry_stat_from_unix_stat;
use super::super::{format_file_version_of_metadata, identity_key_of_metadata};
use super::*;

/// The names and the stats of the entries of `folder_path`.
fn read_bulk_entries(folder_path: &Path) -> Vec<(CString, io::Result<UnixEntryStat>)> {
    let folder_file = File::open(folder_path).expect("the folder opens");
    let mut bulk_entries = BulkFolderEntries::new(folder_file);
    let mut read_entries = Vec::new();
    while let Some((entry_name_bytes, entry_stat)) =
        bulk_entries.read_next_entry().expect("the folder reads")
    {
        let entry_name = CString::new(entry_name_bytes).expect("the name holds no NUL");
        read_entries.push((entry_name, entry_stat));
    }
    read_entries
}

/// The `access(2)` answers for one name, as owner bits.
fn ask_access_bits(folder_file: &File, entry_name: &CString) -> libc::mode_t {
    [
        (libc::R_OK, libc::S_IRUSR),
        (libc::W_OK, libc::S_IWUSR),
        (libc::X_OK, libc::S_IXUSR),
    ]
    .into_iter()
    .filter(|(access_mode, _)| {
        // SAFETY: the folder is open and the name ends at a NUL.
        let access_result = unsafe {
            libc::faccessat(
                folder_file.as_raw_fd(),
                entry_name.as_ptr(),
                *access_mode,
                libc::AT_EACCESS,
            )
        };
        access_result == 0
    })
    .fold(0, |access_bits, (_, owner_bit)| access_bits | owner_bit)
}

/// Assert that `entry_stat` holds what `symlink_metadata` answers for
/// `entry_path`.
fn assert_stat_equals_metadata(entry_path: &Path, entry_stat: &UnixEntryStat) {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(entry_path).expect("the metadata reads");
    let read_stat = entry_stat_from_unix_stat(entry_stat);
    assert_eq!(u32::from(entry_stat.mode), metadata.mode());
    assert_eq!(
        (read_stat.file_version, read_stat.identity_key),
        (
            format_file_version_of_metadata(&metadata),
            identity_key_of_metadata(&metadata)
        )
    );
}

fn run_command(program: &str, arguments: &[&str], entry_path: &Path) {
    let command_status = Command::new(program)
        .args(arguments)
        .arg(entry_path)
        .status()
        .expect("the command starts");
    assert!(command_status.success(), "{program} {arguments:?}");
}

#[test]
fn each_read_answers_the_stat_and_the_access_of_every_entry_kind_and_mode() {
    let directory = TempDir::new().expect("the directory makes");
    for (file_name, unix_mode) in [
        ("plain", 0o644),
        ("read-only", 0o444),
        ("program", 0o755),
        ("write-only", 0o200),
        ("locked", 0o000),
        ("set-user", 0o4755),
    ] {
        let file_path = directory.path().join(file_name);
        std::fs::write(&file_path, file_name).expect("the file writes");
        std::fs::set_permissions(&file_path, PermissionsExt::from_mode(unix_mode))
            .expect("the mode sets");
    }
    std::fs::create_dir(directory.path().join("folder")).expect("the folder makes");
    std::os::unix::fs::symlink("absent", directory.path().join("link")).expect("the link makes");
    let _listener = std::os::unix::net::UnixListener::bind(directory.path().join("socket"))
        .expect("the socket binds");

    let folder_file = File::open(directory.path()).expect("the folder opens");
    let bulk_entries = read_bulk_entries(directory.path());
    assert_eq!(bulk_entries.len(), 9);
    for (entry_name, bulk_stat) in bulk_entries {
        let entry_path = directory
            .path()
            .join(std::ffi::OsStr::from_bytes(entry_name.as_bytes()));
        let bulk_stat = bulk_stat.expect("the entry reads");
        let named_stat =
            stat_named_entry(folder_file.as_raw_fd(), entry_name.as_ptr()).expect("the name reads");
        assert_stat_equals_metadata(&entry_path, &bulk_stat);
        assert_stat_equals_metadata(&entry_path, &named_stat);
        let expected_access_bits = if bulk_stat.mode & libc::S_IFMT == libc::S_IFLNK {
            bulk_stat.mode & OWNER_ACCESS_BITS
        } else {
            ask_access_bits(&folder_file, &entry_name)
        };
        assert_eq!(
            (
                bulk_stat.account_access_bits,
                named_stat.account_access_bits
            ),
            (expected_access_bits, expected_access_bits),
            "{entry_name:?}"
        );
    }
    let held_stat = stat_held_entry(folder_file.as_raw_fd()).expect("the folder reads");
    assert_stat_equals_metadata(directory.path(), &held_stat);
    assert_eq!(held_stat.account_access_bits, 0o700);
}

#[test]
fn a_mount_point_and_a_firmlink_give_the_entry_that_the_name_opens() {
    for folder_path in ["/", "/System/Volumes"] {
        let folder_path = Path::new(folder_path);
        let bulk_entries = read_bulk_entries(folder_path);
        let read_names: BTreeSet<CString> = bulk_entries
            .iter()
            .map(|(entry_name, _)| entry_name.clone())
            .collect();
        let listed_names: BTreeSet<CString> = std::fs::read_dir(folder_path)
            .expect("the folder lists")
            .map(|folder_entry| {
                let file_name = folder_entry.expect("the entry lists").file_name();
                CString::new(file_name.as_bytes()).expect("the name holds no NUL")
            })
            .collect();
        assert_eq!(read_names, listed_names);
        for (entry_name, bulk_stat) in bulk_entries {
            use std::os::unix::fs::MetadataExt;
            let entry_path = folder_path.join(std::ffi::OsStr::from_bytes(entry_name.as_bytes()));
            let (Ok(bulk_stat), Ok(metadata)) = (bulk_stat, std::fs::symlink_metadata(&entry_path))
            else {
                continue;
            };
            assert_eq!(
                (bulk_stat.device_number, bulk_stat.file_number),
                (metadata.dev(), metadata.ino()),
                "{entry_path:?}"
            );
        }
    }
}

#[test]
fn an_acl_and_a_flag_change_what_the_account_may_do_and_not_the_mode() {
    let directory = TempDir::new().expect("the directory makes");
    let folder_file = File::open(directory.path()).expect("the folder opens");
    for (file_name, unix_mode, program, set_argument, clear_argument, account_access_bits) in [
        (
            "denied",
            0o644,
            "/bin/chmod",
            "+a everyone deny write",
            "-N",
            0o400,
        ),
        (
            "allowed",
            0o444,
            "/bin/chmod",
            "+a everyone allow write",
            "-N",
            0o600,
        ),
        (
            "immutable",
            0o644,
            "/usr/bin/chflags",
            "uchg",
            "nouchg",
            0o400,
        ),
        (
            "append-only",
            0o644,
            "/usr/bin/chflags",
            "uappnd",
            "nouappnd",
            0o400,
        ),
    ] {
        let file_path = directory.path().join(file_name);
        std::fs::write(&file_path, file_name).expect("the file writes");
        std::fs::set_permissions(&file_path, PermissionsExt::from_mode(unix_mode))
            .expect("the mode sets");
        let set_arguments: Vec<&str> = match set_argument.split_once(' ') {
            Some((acl_action, acl_entry)) => vec![acl_action, acl_entry],
            None => vec![set_argument],
        };
        run_command(program, &set_arguments, &file_path);
        let entry_name = CString::new(file_name).expect("the name holds no NUL");
        let named_stat = stat_named_entry(folder_file.as_raw_fd(), entry_name.as_ptr());
        let bulk_stat = read_bulk_entries(directory.path())
            .into_iter()
            .find(|(read_name, _)| *read_name == entry_name)
            .map(|(_, bulk_stat)| bulk_stat);
        run_command(program, &[clear_argument], &file_path);
        for entry_stat in [named_stat, bulk_stat.expect("the entry lists")] {
            let entry_stat = entry_stat.expect("the entry reads");
            assert_eq!(
                (
                    u32::from(entry_stat.mode & 0o7777),
                    entry_stat.account_access_bits
                ),
                (unix_mode, account_access_bits),
                "{file_name}"
            );
        }
    }
}

#[test]
fn the_names_of_a_folder_with_no_search_right_read_and_their_stats_are_refused() {
    let directory = TempDir::new().expect("the directory makes");
    std::fs::write(directory.path().join("inside"), "x").expect("the file writes");
    std::fs::set_permissions(directory.path(), PermissionsExt::from_mode(0o400))
        .expect("the mode sets");
    let bulk_entries = read_bulk_entries(directory.path());
    std::fs::set_permissions(directory.path(), PermissionsExt::from_mode(0o700))
        .expect("the mode restores");
    let read_entries: Vec<(CString, Option<i32>)> = bulk_entries
        .into_iter()
        .map(|(entry_name, entry_stat)| {
            let stat_error = entry_stat
                .err()
                .and_then(|stat_error| stat_error.raw_os_error());
            (entry_name, stat_error)
        })
        .collect();
    assert_eq!(read_entries, [(c"inside".into(), Some(libc::EACCES))]);
}

#[test]
fn a_folder_that_needs_more_than_one_buffer_gives_every_name_once() {
    let directory = TempDir::new().expect("the directory makes");
    let mut expected_names = BTreeSet::new();
    for file_index in 0..1500 {
        let file_name = format!("{file_index:04}-{}", "n".repeat(120));
        std::fs::write(directory.path().join(&file_name), "").expect("the file writes");
        expected_names.insert(CString::new(file_name).expect("the name holds no NUL"));
    }
    let read_names: Vec<CString> = read_bulk_entries(directory.path())
        .into_iter()
        .map(|(entry_name, _)| entry_name)
        .collect();
    assert_eq!(read_names.len(), 1500);
    assert_eq!(BTreeSet::from_iter(read_names), expected_names);
}

#[test]
fn a_device_number_with_the_highest_bit_reads_as_the_metadata_gives_it() {
    let device_number = i32::MIN + 7;
    let mut attribute_bytes = Vec::new();
    attribute_bytes.extend_from_slice(&28u32.to_ne_bytes());
    for attribute_group in [libc::ATTR_CMN_DEVID, 0, 0, 0, 0] {
        attribute_bytes.extend_from_slice(&attribute_group.to_ne_bytes());
    }
    attribute_bytes.extend_from_slice(&device_number.to_ne_bytes());
    let entry_stat = parse_entry_attributes(&attribute_bytes).expect("the answer is whole");
    assert_eq!(entry_stat.device_number, 0xffff_ffff_8000_0007);
}

#[test]
fn an_answer_that_ends_inside_the_attributes_is_an_unexpected_end() {
    let mut attribute_bytes = Vec::new();
    attribute_bytes.extend_from_slice(&36u32.to_ne_bytes());
    for attribute_group in [libc::ATTR_CMN_DEVID | libc::ATTR_CMN_FILEID, 0, 0, 0, 0] {
        attribute_bytes.extend_from_slice(&attribute_group.to_ne_bytes());
    }
    attribute_bytes.extend_from_slice(&7u32.to_ne_bytes());
    attribute_bytes.extend_from_slice(&9u64.to_ne_bytes());
    let entry_stat = parse_entry_attributes(&attribute_bytes).expect("the answer is whole");
    assert_eq!((entry_stat.device_number, entry_stat.file_number), (7, 9));
    assert_eq!((entry_stat.mode, entry_stat.account_access_bits), (0, 0));

    for byte_count in 0..attribute_bytes.len() {
        assert_eq!(
            parse_entry_attributes(&attribute_bytes[..byte_count])
                .err()
                .map(|parse_error| parse_error.kind()),
            Some(io::ErrorKind::UnexpectedEof),
            "{byte_count} bytes"
        );
    }
}
