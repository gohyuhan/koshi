//! The download mark: the mark of a file or a folder that came from another
//! machine. macOS and Windows check a script or an app that carries it before
//! it runs.
//!
//! | OS | Mark |
//! |---|---|
//! | macOS | the `com.apple.quarantine` attribute, with the quarantine type `kLSQuarantineTypeOtherDownload` |
//! | Windows | the `Zone.Identifier` stream, `[ZoneTransfer]\r\nZoneId=3\r\n` |
//! | Linux and other Unix systems | none: a downloaded file is created with mode `0600` |

use std::io;
use std::path::Path;

/// A Core Foundation object: a string, a URL, a dictionary or an error.
#[cfg(target_os = "macos")]
type CoreFoundationObject = *const std::ffi::c_void;

/// `kCFStringEncodingUTF8`.
#[cfg(target_os = "macos")]
const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

/// The bytes of the `Zone.Identifier` stream: the Internet zone, `3`.
#[cfg(windows)]
const ZONE_IDENTIFIER_BYTES: &[u8] = b"[ZoneTransfer]\r\nZoneId=3\r\n";

#[cfg(target_os = "macos")]
#[allow(non_upper_case_globals)]
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFURLQuarantinePropertiesKey: CoreFoundationObject;
    static kCFTypeDictionaryKeyCallBacks: std::ffi::c_void;
    static kCFTypeDictionaryValueCallBacks: std::ffi::c_void;
    fn CFURLCreateFromFileSystemRepresentation(
        allocator: CoreFoundationObject,
        path_bytes: *const u8,
        path_byte_count: isize,
        is_directory: u8,
    ) -> CoreFoundationObject;
    fn CFDictionaryCreate(
        allocator: CoreFoundationObject,
        dictionary_keys: *const CoreFoundationObject,
        dictionary_values: *const CoreFoundationObject,
        entry_count: isize,
        key_callbacks: *const std::ffi::c_void,
        value_callbacks: *const std::ffi::c_void,
    ) -> CoreFoundationObject;
    fn CFURLSetResourcePropertyForKey(
        url: CoreFoundationObject,
        property_key: CoreFoundationObject,
        property_value: CoreFoundationObject,
        set_error: *mut CoreFoundationObject,
    ) -> u8;
    fn CFErrorCopyDescription(core_foundation_error: CoreFoundationObject) -> CoreFoundationObject;
    fn CFStringGetLength(core_foundation_string: CoreFoundationObject) -> isize;
    fn CFStringGetMaximumSizeForEncoding(character_count: isize, string_encoding: u32) -> isize;
    fn CFStringGetCString(
        core_foundation_string: CoreFoundationObject,
        text_buffer: *mut u8,
        text_buffer_size: isize,
        string_encoding: u32,
    ) -> u8;
    fn CFRelease(core_foundation_object: CoreFoundationObject);
}

#[cfg(target_os = "macos")]
#[allow(non_upper_case_globals)]
#[link(name = "CoreServices", kind = "framework")]
extern "C" {
    static kLSQuarantineTypeKey: CoreFoundationObject;
    static kLSQuarantineTypeOtherDownload: CoreFoundationObject;
}

/// Set the download mark on the file or the folder at `entry_path`, which
/// exists: the `com.apple.quarantine` attribute, through
/// `CFURLSetResourcePropertyForKey` with `kCFURLQuarantinePropertiesKey` and
/// the quarantine type `kLSQuarantineTypeOtherDownload`. The system adds the
/// time, the agent name and an id:
/// `0081;6b17eaaf;koshi;B4424398-A54A-4E30-ADE2-8984EFB29850`. A mark already
/// there is replaced.
///
/// # Errors
/// The system's description of the failure, such as
/// `The file “report.pdf” doesn’t exist.`, and
/// [`io::ErrorKind::InvalidInput`] for a path that gives no URL.
#[cfg(target_os = "macos")]
pub fn set_download_mark(entry_path: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    let path_bytes = entry_path.as_os_str().as_bytes();
    let is_folder = entry_path.is_dir();
    // SAFETY: `path_bytes` is a live slice of `path_bytes.len()` bytes, and a
    // null allocator selects the default allocator.
    let entry_url = unsafe {
        CFURLCreateFromFileSystemRepresentation(
            std::ptr::null(),
            path_bytes.as_ptr(),
            path_bytes.len() as isize,
            u8::from(is_folder),
        )
    };
    if entry_url.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} gives no file URL", entry_path.display()),
        ));
    }
    // SAFETY: each array holds one string that lives for the whole process,
    // and the type callbacks retain the key and the value.
    let quarantine_properties = unsafe {
        let property_keys = [kLSQuarantineTypeKey];
        let property_values = [kLSQuarantineTypeOtherDownload];
        CFDictionaryCreate(
            std::ptr::null(),
            property_keys.as_ptr(),
            property_values.as_ptr(),
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    };
    if quarantine_properties.is_null() {
        // SAFETY: this function created `entry_url` and releases it once.
        unsafe { CFRelease(entry_url) };
        return Err(io::Error::other("macOS created no quarantine properties"));
    }
    let mut set_error: CoreFoundationObject = std::ptr::null();
    // SAFETY: `entry_url` and `quarantine_properties` are live objects this
    // function created, the key lives for the whole process, and `set_error`
    // receives an error this function owns, or stays null.
    let is_set = unsafe {
        CFURLSetResourcePropertyForKey(
            entry_url,
            kCFURLQuarantinePropertiesKey,
            quarantine_properties,
            &mut set_error,
        )
    } != 0;
    // SAFETY: this function created both objects and releases each once.
    unsafe {
        CFRelease(quarantine_properties);
        CFRelease(entry_url);
    }
    if is_set {
        return Ok(());
    }
    if set_error.is_null() {
        return Err(io::Error::other(
            "macOS set no quarantine attribute and named no reason",
        ));
    }
    let error_description = copy_error_description(set_error);
    // SAFETY: `set_error` is the error the call handed to this function,
    // released once.
    unsafe { CFRelease(set_error) };
    Err(io::Error::other(error_description))
}

/// The description of `core_foundation_error`, in UTF-8, such as
/// `The file “report.pdf” doesn’t exist.`, or `macOS named no reason` when
/// the system gives none.
#[cfg(target_os = "macos")]
fn copy_error_description(core_foundation_error: CoreFoundationObject) -> String {
    // SAFETY: `core_foundation_error` is a live error; the description is a
    // new string this function owns.
    let error_description = unsafe { CFErrorCopyDescription(core_foundation_error) };
    if error_description.is_null() {
        return "macOS named no reason".to_string();
    }
    // SAFETY: `error_description` is a live string.
    let character_count = unsafe { CFStringGetLength(error_description) };
    // SAFETY: a size computation that reads no memory.
    let text_buffer_size =
        unsafe { CFStringGetMaximumSizeForEncoding(character_count, CF_STRING_ENCODING_UTF8) } + 1;
    let mut text_buffer = vec![0u8; text_buffer_size.max(1) as usize];
    // SAFETY: `text_buffer` holds `text_buffer_size` writable bytes, and
    // `error_description` is a live string.
    let is_copied = unsafe {
        CFStringGetCString(
            error_description,
            text_buffer.as_mut_ptr(),
            text_buffer_size,
            CF_STRING_ENCODING_UTF8,
        )
    } != 0;
    // SAFETY: this function owns `error_description` and releases it once.
    unsafe { CFRelease(error_description) };
    if !is_copied {
        return "macOS named no reason".to_string();
    }
    let text_end = text_buffer
        .iter()
        .position(|text_byte| *text_byte == 0)
        .unwrap_or(text_buffer.len());
    String::from_utf8_lossy(&text_buffer[..text_end]).into_owned()
}

/// Set the download mark on the file or the folder at `entry_path`, which
/// exists: the stream `<entry_path>:Zone.Identifier` holds
/// `[ZoneTransfer]\r\nZoneId=3\r\n`. A stream already there is replaced.
///
/// # Errors
/// The error of the stream write, such as `Access is denied. (os error 5)`
/// for a folder with the read-only attribute, and the error of a file system
/// that holds no streams, such as FAT32.
#[cfg(windows)]
pub fn set_download_mark(entry_path: &Path) -> io::Result<()> {
    let mut stream_path = entry_path.as_os_str().to_os_string();
    stream_path.push(":Zone.Identifier");
    std::fs::write(stream_path, ZONE_IDENTIFIER_BYTES)
}

/// Return `Ok(())` and change nothing: on this system the mark of a
/// downloaded file is its mode, `0600`, which the download sets.
///
/// # Errors
/// None.
#[cfg(not(any(target_os = "macos", windows)))]
pub fn set_download_mark(_entry_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests;
