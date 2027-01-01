//! The environment that a login on this machine gives, for a session that a
//! command from another machine starts.
//!
//! The login shell of the account runs `koshi print-environment`, which writes
//! its environment between two marker entries on standard output. Text that the
//! shell prints before or after them is not read.

use std::ffi::OsString;
use std::io::{self, Write};

/// The subcommand that writes the environment of its own process to standard
/// output, as [`write_environment`] writes it.
pub const PRINT_ENVIRONMENT_SUBCOMMAND: &str = "print-environment";

/// The entry that stands before the variables. It holds no `=`, so no
/// variable equals it.
const ENVIRONMENT_START_ENTRY: &[u8] = b"koshi-environment-start";

/// The entry that stands after the variables.
const ENVIRONMENT_END_ENTRY: &[u8] = b"koshi-environment-end";

/// Write `variables` to `environment_writer` as NUL-ended entries: the start
/// marker, one `name=value` entry per variable, then the end marker. A NUL
/// stands before the start marker, so text already on `environment_writer`
/// does not join it.
///
/// # Errors
/// The first failure of a write.
pub fn write_environment(
    environment_writer: &mut impl Write,
    variables: impl IntoIterator<Item = (OsString, OsString)>,
) -> io::Result<()> {
    environment_writer.write_all(b"\0")?;
    environment_writer.write_all(ENVIRONMENT_START_ENTRY)?;
    environment_writer.write_all(b"\0")?;
    for (variable_name, variable_value) in variables {
        environment_writer.write_all(variable_name.as_encoded_bytes())?;
        environment_writer.write_all(b"=")?;
        environment_writer.write_all(variable_value.as_encoded_bytes())?;
        environment_writer.write_all(b"\0")?;
    }
    environment_writer.write_all(ENVIRONMENT_END_ENTRY)?;
    environment_writer.write_all(b"\0")?;
    environment_writer.flush()
}

#[cfg(unix)]
pub(crate) use unix::{find_login_account, read_login_environment};

#[cfg(unix)]
mod unix {
    use std::ffi::{CStr, OsStr, OsString};
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, ChildStdout, Command, Stdio};
    use std::time::{Duration, Instant};

    use super::{ENVIRONMENT_END_ENTRY, ENVIRONMENT_START_ENTRY, PRINT_ENVIRONMENT_SUBCOMMAND};

    /// The most bytes read from a login shell before the read is given up.
    const MAX_ENVIRONMENT_OUTPUT_BYTE_COUNT: usize = 1 << 20;

    /// The variables of the running process that a login starts from. Every
    /// other variable comes from the login shell. A variable whose name starts
    /// with `LC_` is kept too.
    const KEPT_VARIABLE_NAMES: [&str; 13] = [
        "DBUS_SESSION_BUS_ADDRESS",
        "KOSHI_RUNTIME_DIR",
        "LANG",
        "TMPDIR",
        "TZ",
        "XDG_CACHE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_RUNTIME_DIR",
        "XDG_STATE_HOME",
        "HOME",
        "USER",
        "LOGNAME",
    ];

    /// The search path a login starts with, before the login shell sets its
    /// own.
    const LOGIN_SEARCH_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

    /// The record of this account in the system's account database.
    pub(crate) struct LoginAccount {
        /// The login shell, `/bin/sh` when the record names none.
        pub(crate) login_shell: PathBuf,
        /// The account name.
        pub(crate) user_name: OsString,
    }

    /// The account of this process, or `None` when the database gives no
    /// record for it.
    pub(crate) fn find_login_account() -> Option<LoginAccount> {
        let mut field_bytes = vec![0 as libc::c_char; 16 * 1024];
        // SAFETY: `passwd` is a C struct of integers and pointers, for which
        // zero bytes are a valid value.
        let mut account_record: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found_record: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: every pointer is valid for the call, and the length is the
        // length of `field_bytes`.
        let lookup_status = unsafe {
            libc::getpwuid_r(
                libc::geteuid(),
                &mut account_record,
                field_bytes.as_mut_ptr(),
                field_bytes.len(),
                &mut found_record,
            )
        };
        if lookup_status != 0 || found_record.is_null() {
            return None;
        }
        // SAFETY: a found record points `pw_shell` and `pw_name` at
        // NUL-ended text inside `field_bytes`, which lives to this return.
        let (shell_text, name_text) = unsafe {
            (
                CStr::from_ptr(account_record.pw_shell),
                CStr::from_ptr(account_record.pw_name),
            )
        };
        let login_shell = match shell_text.to_bytes() {
            [] => PathBuf::from("/bin/sh"),
            shell_bytes => PathBuf::from(OsStr::from_bytes(shell_bytes)),
        };
        Some(LoginAccount {
            login_shell,
            user_name: OsStr::from_bytes(name_text.to_bytes()).to_os_string(),
        })
    }

    /// The environment that `login_account`'s shell gives in
    /// `home_directory`, run as a login shell that runs `program_path`
    /// `print-environment`. The shell's name starts with `-`, and every shell
    /// but `csh` and `tcsh` also gets `-l`. The shell starts from `inherited_variables`
    /// narrowed to [`KEPT_VARIABLE_NAMES`], with `HOME`, `SHELL`, `USER`,
    /// `LOGNAME` and `PATH` of the login.
    ///
    /// `None` for a shell that cannot start, that ends without the whole
    /// environment, or that gives none within `time_limit`. A shell still
    /// running then is ended with its whole process group.
    pub(crate) fn read_login_environment(
        login_account: &LoginAccount,
        home_directory: &Path,
        program_path: &Path,
        inherited_variables: impl IntoIterator<Item = (OsString, OsString)>,
        time_limit: Duration,
    ) -> Option<Vec<(OsString, OsString)>> {
        let read_deadline = Instant::now() + time_limit;
        let login_shell = &login_account.login_shell;
        let shell_name = login_shell.file_name()?;
        let mut login_argument_zero = OsString::from("-");
        login_argument_zero.push(shell_name);
        let mut shell_command = Command::new(login_shell);
        shell_command.arg0(login_argument_zero);
        // `csh` and `tcsh` read the login files from the leading `-` of their
        // name alone, and refuse `-l` beside another argument.
        if shell_name != "csh" && shell_name != "tcsh" {
            shell_command.arg("-l");
        }
        shell_command
            .arg("-c")
            .arg(build_print_command(program_path))
            .env_clear()
            .envs(build_login_base_variables(
                login_account,
                home_directory,
                inherited_variables,
            ))
            .current_dir(home_directory);
        // A session of its own gives the shell no controlling terminal.
        // SAFETY: `setsid` is async-signal-safe and runs in the child only.
        unsafe {
            shell_command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut shell_process = shell_command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let environment = shell_process
            .stdout
            .take()
            .and_then(|shell_output| read_environment_output(shell_output, read_deadline));
        if environment.is_none() {
            end_process_group(&shell_process);
        }
        let _ = shell_process.wait();
        environment
    }

    /// The shell command that replaces the shell with `program_path`
    /// `print-environment`. The path is single-quoted.
    fn build_print_command(program_path: &Path) -> OsString {
        let mut command_bytes = b"exec '".to_vec();
        for path_byte in program_path.as_os_str().as_bytes() {
            match path_byte {
                b'\'' => command_bytes.extend_from_slice(b"'\\''"),
                path_byte => command_bytes.push(*path_byte),
            }
        }
        command_bytes.extend_from_slice(b"' ");
        command_bytes.extend_from_slice(PRINT_ENVIRONMENT_SUBCOMMAND.as_bytes());
        OsString::from_vec(command_bytes)
    }

    /// The variables the login shell starts with.
    fn build_login_base_variables(
        login_account: &LoginAccount,
        home_directory: &Path,
        inherited_variables: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Vec<(OsString, OsString)> {
        let mut base_variables: Vec<(OsString, OsString)> = inherited_variables
            .into_iter()
            .filter(|(variable_name, _)| {
                KEPT_VARIABLE_NAMES
                    .iter()
                    .any(|kept_name| variable_name == kept_name)
                    || variable_name.as_bytes().starts_with(b"LC_")
            })
            .collect();
        // `Command` keeps the last value of a name, so these replace the kept
        // ones.
        base_variables.extend([
            ("HOME".into(), home_directory.into()),
            ("SHELL".into(), login_account.login_shell.clone().into()),
            ("USER".into(), login_account.user_name.clone()),
            ("LOGNAME".into(), login_account.user_name.clone()),
            ("PATH".into(), LOGIN_SEARCH_PATH.into()),
        ]);
        base_variables
    }

    /// The environment that `shell_output` holds, or `None` when it ends, or
    /// `read_deadline` passes, or it holds more than
    /// [`MAX_ENVIRONMENT_OUTPUT_BYTE_COUNT`] bytes, before the whole
    /// environment is read.
    fn read_environment_output(
        mut shell_output: ChildStdout,
        read_deadline: Instant,
    ) -> Option<Vec<(OsString, OsString)>> {
        let mut output_bytes = Vec::new();
        let mut chunk_bytes = [0u8; 4096];
        loop {
            let time_left = read_deadline.saturating_duration_since(Instant::now());
            if time_left.is_zero() || output_bytes.len() > MAX_ENVIRONMENT_OUTPUT_BYTE_COUNT {
                return None;
            }
            let mut poll_entry = libc::pollfd {
                fd: shell_output.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let time_left_ms = i32::try_from(time_left.as_millis()).unwrap_or(i32::MAX);
            // SAFETY: `poll_entry` is one valid entry, and the count is 1.
            if unsafe { libc::poll(&mut poll_entry, 1, time_left_ms.max(1)) } <= 0 {
                continue;
            }
            let read_byte_count = shell_output.read(&mut chunk_bytes).ok()?;
            output_bytes.extend_from_slice(&chunk_bytes[..read_byte_count]);
            if let Some(environment) = parse_environment_output(&output_bytes) {
                return Some(environment);
            }
            if read_byte_count == 0 {
                return None;
            }
        }
    }

    /// The variables between the markers in `output_bytes`, or `None` before
    /// the end marker is there. An entry with no `=` after its first byte is
    /// left out.
    pub(super) fn parse_environment_output(
        output_bytes: &[u8],
    ) -> Option<Vec<(OsString, OsString)>> {
        // Every entry before the last NUL is whole.
        let whole_byte_count = output_bytes.iter().rposition(|byte| *byte == 0)?;
        let mut environment_entries = output_bytes[..whole_byte_count].split(|byte| *byte == 0);
        environment_entries
            .find(|environment_entry| *environment_entry == ENVIRONMENT_START_ENTRY)?;
        let mut variables = Vec::new();
        for environment_entry in environment_entries {
            if environment_entry == ENVIRONMENT_END_ENTRY {
                return Some(variables);
            }
            let Some(separator_index) = environment_entry
                .iter()
                .skip(1)
                .position(|byte| *byte == b'=')
                .map(|position_after_first_byte| position_after_first_byte + 1)
            else {
                continue;
            };
            variables.push((
                OsStr::from_bytes(&environment_entry[..separator_index]).to_os_string(),
                OsStr::from_bytes(&environment_entry[separator_index + 1..]).to_os_string(),
            ));
        }
        None
    }

    /// Kill every process of the group that `group_leader` leads.
    fn end_process_group(group_leader: &Child) {
        if let Ok(process_group_id) = libc::pid_t::try_from(group_leader.id()) {
            // SAFETY: `kill` takes its arguments by value.
            unsafe {
                libc::kill(-process_group_id, libc::SIGKILL);
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests;
