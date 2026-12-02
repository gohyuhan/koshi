//! A file whose single bytes stand for names. A process that holds the lock
//! of a name's byte owns that name until it closes the file. The OS releases
//! every lock when the file closes, also when the process ends.
//!
//! On Unix the locks are `fcntl` record locks, which belong to the process:
//! a second open of the same file in the same process does not see them as
//! taken. On Windows they are `LockFileEx` locks, which belong to the open
//! file.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// An open lock file and the name bytes this process locked in it.
pub struct NameLockFile {
    /// The lock file, open for reading and writing.
    lock_file: File,
}

impl NameLockFile {
    /// Open the lock file at `lock_path`, created empty when it is missing,
    /// with mode `0600` on Unix. Its folder must exist.
    ///
    /// # Errors
    /// The open's error.
    pub fn open(lock_path: &Path) -> io::Result<NameLockFile> {
        let mut lock_options = OpenOptions::new();
        lock_options
            .read(true)
            .write(true)
            .create(true)
            .truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut lock_options, 0o600);
        Ok(NameLockFile {
            lock_file: lock_options.open(lock_path)?,
        })
    }

    /// Take the lock of the byte at `name_offset` without waiting: `true`
    /// once this process holds it, and `false` when another process holds
    /// it. The caller locks each byte once per open file.
    ///
    /// # Errors
    /// [`io::ErrorKind::InvalidInput`] for an offset of `2^63` or more, and
    /// the lock call's own error.
    pub fn try_lock_name_byte(&self, name_offset: u64) -> io::Result<bool> {
        if i64::try_from(name_offset).is_err() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a name byte lies past the last offset a lock reaches",
            ));
        }
        try_lock_byte(&self.lock_file, name_offset)
    }
}

/// Take a write lock of the one byte at `byte_offset` of `lock_file` with
/// `fcntl(F_SETLK)`: `false` for `EAGAIN` and `EACCES`, which mean another
/// process holds it.
#[cfg(unix)]
fn try_lock_byte(lock_file: &File, byte_offset: u64) -> io::Result<bool> {
    use std::os::unix::io::AsRawFd;

    // SAFETY: `libc::flock` is a plain C struct, and all zero bytes is a valid
    // value of it.
    let mut byte_lock: libc::flock = unsafe { std::mem::zeroed() };
    byte_lock.l_type = libc::F_WRLCK as libc::c_short;
    byte_lock.l_whence = libc::SEEK_SET as libc::c_short;
    byte_lock.l_start = byte_offset as libc::off_t;
    byte_lock.l_len = 1;
    // SAFETY: the descriptor is open for as long as `lock_file` lives, and
    // `byte_lock` is a valid `flock` that `fcntl` only reads.
    let lock_status = unsafe { libc::fcntl(lock_file.as_raw_fd(), libc::F_SETLK, &byte_lock) };
    if lock_status == 0 {
        return Ok(true);
    }
    let lock_error = io::Error::last_os_error();
    match lock_error.raw_os_error() {
        Some(libc::EAGAIN | libc::EACCES) => Ok(false),
        _ => Err(lock_error),
    }
}

/// Take an exclusive lock of the one byte at `byte_offset` of `lock_file`
/// with `LockFileEx`, failing at once: `false` for
/// `ERROR_LOCK_VIOLATION`, which means another open of the file holds it.
#[cfg(windows)]
fn try_lock_byte(lock_file: &File, byte_offset: u64) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    // SAFETY: `OVERLAPPED` is a plain C struct, and all zero bytes is a valid
    // value of it.
    let mut byte_range: OVERLAPPED = unsafe { std::mem::zeroed() };
    byte_range.Anonymous.Anonymous.Offset = byte_offset as u32;
    byte_range.Anonymous.Anonymous.OffsetHigh = (byte_offset >> 32) as u32;
    // SAFETY: the handle is open for as long as `lock_file` lives, and
    // `byte_range` outlives the call, which fails at once instead of waiting.
    let is_locked = unsafe {
        LockFileEx(
            lock_file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut byte_range,
        )
    };
    if is_locked != 0 {
        return Ok(true);
    }
    let lock_error = io::Error::last_os_error();
    if lock_error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        return Ok(false);
    }
    Err(lock_error)
}

#[cfg(test)]
mod tests;
