//! Replacing the running koshi program with another program.

use std::process::Command;

use koshi_host::open_file_limit::{get_original_open_file_limit, raise_open_file_limit};

#[cfg(test)]
mod tests;

/// Replace this process's running image with `command`. The call returns only
/// when the exec failed, and hands back that error.
///
/// Before it calls `execvp`, `exec` resets SIGPIPE to `SIG_DFL` in this
/// process, even with no setup step configured on the command, and runs the
/// command's `pre_exec` closures after that reset (the standard library's
/// `sys/process/unix/unix.rs`, in `do_exec`). After a failed exec this
/// function sets SIGPIPE back to `SIG_IGN` before it returns. It also raises the
/// open file limit again when this process raised it before
/// ([`raise_open_file_limit`]).
///
/// The caller undoes every other setup step it adds to `command`.
///
/// A successful exec closes every descriptor the standard library opened
/// close-on-exec at the instant the old image ends, and keeps the process id.
pub fn exec_and_keep_ignoring_sigpipe(command: &mut Command) -> std::io::Error {
    use std::os::unix::process::CommandExt;

    let exec_error = command.exec();
    // SAFETY: `SIG_IGN` installs no handler code, and `SIGPIPE` is a signal
    // that can be ignored.
    let _ = unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    if get_original_open_file_limit().is_some() {
        raise_open_file_limit(None);
    }
    exec_error
}
