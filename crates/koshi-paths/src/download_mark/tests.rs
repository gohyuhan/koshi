//! Tests for the download mark of each operating system.

use super::*;

#[cfg(target_os = "macos")]
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFURLCopyResourcePropertyForKey(
        url: CoreFoundationObject,
        property_key: CoreFoundationObject,
        property_value: *mut CoreFoundationObject,
        copy_error: *mut CoreFoundationObject,
    ) -> u8;
    fn CFDictionaryGetValue(
        dictionary: CoreFoundationObject,
        dictionary_key: CoreFoundationObject,
    ) -> CoreFoundationObject;
    fn CFEqual(first_object: CoreFoundationObject, second_object: CoreFoundationObject) -> u8;
}

/// Whether `entry_path` carries the quarantine type
/// `kLSQuarantineTypeOtherDownload`, read back through
/// `kCFURLQuarantinePropertiesKey`.
#[cfg(target_os = "macos")]
fn is_marked_as_other_download(entry_path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;

    let path_bytes = entry_path.as_os_str().as_bytes();
    // SAFETY: `path_bytes` is a live slice of `path_bytes.len()` bytes.
    let entry_url = unsafe {
        CFURLCreateFromFileSystemRepresentation(
            std::ptr::null(),
            path_bytes.as_ptr(),
            path_bytes.len() as isize,
            u8::from(entry_path.is_dir()),
        )
    };
    assert!(!entry_url.is_null(), "the path gives a URL");
    let mut quarantine_properties: CoreFoundationObject = std::ptr::null();
    // SAFETY: `entry_url` is live, the out pointer is valid, and no error is
    // requested.
    let is_copied = unsafe {
        CFURLCopyResourcePropertyForKey(
            entry_url,
            kCFURLQuarantinePropertiesKey,
            &mut quarantine_properties,
            std::ptr::null_mut(),
        )
    } != 0;
    // SAFETY: this function created `entry_url` and releases it once.
    unsafe { CFRelease(entry_url) };
    if !is_copied || quarantine_properties.is_null() {
        return false;
    }
    // SAFETY: `quarantine_properties` is a live dictionary this function owns,
    // and both strings live for the whole process.
    let is_other_download = unsafe {
        let quarantine_type = CFDictionaryGetValue(quarantine_properties, kLSQuarantineTypeKey);
        !quarantine_type.is_null() && CFEqual(quarantine_type, kLSQuarantineTypeOtherDownload) != 0
    };
    // SAFETY: this function owns `quarantine_properties` and releases it once.
    unsafe { CFRelease(quarantine_properties) };
    is_other_download
}

/// The bytes of the `Zone.Identifier` stream of `entry_path`.
#[cfg(windows)]
fn read_zone_identifier_stream(entry_path: &Path) -> Vec<u8> {
    let mut stream_path = entry_path.as_os_str().to_os_string();
    stream_path.push(":Zone.Identifier");
    std::fs::read(stream_path).expect("the Zone.Identifier stream")
}

#[test]
fn set_download_mark_marks_a_file_and_a_folder_and_keeps_the_file_bytes() {
    let mark_directory = tempfile::tempdir().expect("a folder");
    let file_path = mark_directory.path().join("report.pdf");
    std::fs::write(&file_path, b"report").expect("a file");
    let folder_path = mark_directory.path().join("photos");
    std::fs::create_dir(&folder_path).expect("a folder");
    #[cfg(not(any(target_os = "macos", windows)))]
    let file_mode_before = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(&file_path)
            .expect("the file")
            .permissions()
            .mode()
    };

    set_download_mark(&file_path).expect("the file takes the mark");
    set_download_mark(&folder_path).expect("the folder takes the mark");

    assert_eq!(std::fs::read(&file_path).expect("the file"), b"report");
    #[cfg(target_os = "macos")]
    {
        assert!(is_marked_as_other_download(&file_path));
        assert!(is_marked_as_other_download(&folder_path));
    }
    #[cfg(windows)]
    {
        assert_eq!(
            read_zone_identifier_stream(&file_path),
            b"[ZoneTransfer]\r\nZoneId=3\r\n"
        );
        assert_eq!(
            read_zone_identifier_stream(&folder_path),
            b"[ZoneTransfer]\r\nZoneId=3\r\n"
        );
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&file_path)
                .expect("the file")
                .permissions()
                .mode(),
            file_mode_before
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn set_download_mark_twice_keeps_the_other_download_type() {
    let mark_directory = tempfile::tempdir().expect("a folder");
    let file_path = mark_directory.path().join("report.pdf");
    std::fs::write(&file_path, b"report").expect("a file");

    set_download_mark(&file_path).expect("the first mark");
    set_download_mark(&file_path).expect("the second mark");

    assert!(is_marked_as_other_download(&file_path));
}

#[cfg(windows)]
#[test]
fn set_download_mark_replaces_a_longer_zone_identifier_stream() {
    let mark_directory = tempfile::tempdir().expect("a folder");
    let file_path = mark_directory.path().join("report.pdf");
    std::fs::write(&file_path, b"report").expect("a file");
    let mut stream_path = file_path.as_os_str().to_os_string();
    stream_path.push(":Zone.Identifier");
    std::fs::write(
        &stream_path,
        b"[ZoneTransfer]\r\nZoneId=2\r\nHostUrl=about:internet\r\n",
    )
    .expect("an older stream");

    set_download_mark(&file_path).expect("the mark");

    assert_eq!(
        read_zone_identifier_stream(&file_path),
        b"[ZoneTransfer]\r\nZoneId=3\r\n"
    );
}

#[cfg(windows)]
#[test]
fn set_download_mark_fails_on_a_read_only_folder() {
    let mark_directory = tempfile::tempdir().expect("a folder");
    let folder_path = mark_directory.path().join("photos");
    std::fs::create_dir(&folder_path).expect("a folder");
    let mut folder_permissions = std::fs::metadata(&folder_path)
        .expect("the folder")
        .permissions();
    folder_permissions.set_readonly(true);
    std::fs::set_permissions(&folder_path, folder_permissions).expect("make it read-only");

    let mark_error = set_download_mark(&folder_path).expect_err("a read-only folder refuses");

    assert_eq!(mark_error.raw_os_error(), Some(5));
}

#[cfg(target_os = "macos")]
#[test]
fn set_download_mark_fails_for_a_path_that_names_nothing_and_creates_nothing() {
    let mark_directory = tempfile::tempdir().expect("a folder");
    let missing_path = mark_directory.path().join("missing.pdf");

    let mark_error = set_download_mark(&missing_path).expect_err("nothing to mark");

    assert_eq!(mark_error.kind(), io::ErrorKind::Other);
    assert!(!missing_path.exists());
}
