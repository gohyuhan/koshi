//! The end of this process while other threads of it still run.

use std::io::Write;

/// Write out what standard output still holds, then end this process with
/// `exit_code`. Every other thread stops where it is, and no exit handler that
/// a library registered with the C runtime runs.
///
/// Example: a dial thread that starts a TLS handshake at this moment stops, and
/// the process ends with `exit_code`.
pub fn end_process(exit_code: i32) -> ! {
    let _ = std::io::stdout().flush();
    // SAFETY: `_exit` reads no memory of this process.
    #[cfg(unix)]
    unsafe {
        libc::_exit(exit_code)
    }
    // On Windows this is `ExitProcess`.
    #[cfg(windows)]
    std::process::exit(exit_code)
}
