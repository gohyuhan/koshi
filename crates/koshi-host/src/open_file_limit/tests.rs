//! Tests for the open file limit of this process and of the programs it starts.

use super::*;

use std::sync::{Mutex, PoisonError};

/// Held by each test that sets the limits of this process.
static PROCESS_LIMIT_LOCK: Mutex<()> = Mutex::new(());

/// The soft limit that a shell started by `command_change` prints.
fn read_child_open_file_limit(should_restore_limit: bool) -> u64 {
    let mut shell_command = Command::new("/bin/sh");
    shell_command.args(["-c", "ulimit -n"]);
    if should_restore_limit {
        restore_open_file_limit_in_child(&mut shell_command);
    }
    let shell_output = shell_command.output().expect("the shell runs");
    String::from_utf8(shell_output.stdout)
        .expect("the shell prints text")
        .trim()
        .parse()
        .expect("the shell prints a number")
}

#[test]
fn a_raise_lifts_this_process_and_a_restored_child_gets_the_limit_from_before_it() {
    let _process_limit_guard = PROCESS_LIMIT_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    // This process starts at a soft limit of 256, below every hard limit.
    let mut starting_limit = read_resource_limit().expect("the limit reads");
    assert!(starting_limit.rlim_max > 256);
    starting_limit.rlim_cur = 256;
    // SAFETY: `setrlimit` reads one `rlimit`, which lives for the call.
    let set_status = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &starting_limit) };
    assert_eq!(set_status, 0);
    assert_eq!(get_original_open_file_limit(), None);
    assert_eq!(read_child_open_file_limit(true), 256);

    raise_open_file_limit(None);

    let raised_limit = match read_kernel_open_file_cap() {
        Some(kernel_cap) => starting_limit.rlim_max.min(32_768).min(kernel_cap),
        None => starting_limit.rlim_max.min(32_768),
    };
    assert_eq!(read_open_file_limit(), Some(raised_limit));
    assert_eq!(get_original_open_file_limit(), Some(256));
    assert_eq!(read_child_open_file_limit(false), raised_limit);
    assert_eq!(read_child_open_file_limit(true), 256);

    // A second raise keeps the recorded limit, also with a limit handed over.
    raise_open_file_limit(Some(512));
    assert_eq!(read_open_file_limit(), Some(raised_limit));
    assert_eq!(get_original_open_file_limit(), Some(256));
}

#[cfg(target_os = "macos")]
#[test]
fn a_soft_limit_above_kern_maxfilesperproc_reads_as_kern_maxfilesperproc() {
    let _process_limit_guard = PROCESS_LIMIT_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let kernel_cap = read_kernel_open_file_cap().expect("macOS gives kern.maxfilesperproc");
    let starting_limit = read_resource_limit().expect("the limit reads");
    assert!(starting_limit.rlim_max > kernel_cap);
    let mut above_cap_limit = starting_limit;
    above_cap_limit.rlim_cur = kernel_cap + 1;
    // SAFETY: `setrlimit` reads one `rlimit`, which lives for the call.
    let set_status = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &above_cap_limit) };
    assert_eq!(set_status, 0);

    let open_file_limit = read_open_file_limit();

    // SAFETY: `setrlimit` reads one `rlimit`, which lives for the call.
    let restore_status = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &starting_limit) };
    assert_eq!(restore_status, 0);
    assert_eq!(open_file_limit, Some(kernel_cap));
}

#[cfg(target_os = "macos")]
#[test]
fn kern_maxfilesperproc_reads_as_the_sysctl_value() {
    let sysctl_output = Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.maxfilesperproc"])
        .output()
        .expect("sysctl runs");
    let sysctl_value: u64 = String::from_utf8(sysctl_output.stdout)
        .expect("sysctl prints text")
        .trim()
        .parse()
        .expect("sysctl prints a number");
    assert_eq!(read_kernel_open_file_cap(), Some(sysctl_value));
}
