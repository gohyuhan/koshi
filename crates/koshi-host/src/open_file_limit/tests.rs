//! Tests for the open file limit of this process and of the programs it starts.

use super::*;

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

    let raised_limit = starting_limit.rlim_max.min(32_768);
    assert_eq!(read_open_file_limit(), Some(raised_limit));
    assert_eq!(get_original_open_file_limit(), Some(256));
    assert_eq!(read_child_open_file_limit(false), raised_limit);
    assert_eq!(read_child_open_file_limit(true), 256);

    // A second raise keeps the recorded limit, also with a limit handed over.
    raise_open_file_limit(Some(512));
    assert_eq!(read_open_file_limit(), Some(raised_limit));
    assert_eq!(get_original_open_file_limit(), Some(256));
}
