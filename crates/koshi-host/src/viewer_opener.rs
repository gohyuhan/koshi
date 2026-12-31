//! Open one URL or path with the desktop opener of this machine.

use std::ffi::OsStr;
use std::path::PathBuf;

/// One target the desktop opener opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemViewerTarget {
    /// A URL in any scheme.
    Url(String),
    /// An absolute path on this machine.
    Path(PathBuf),
}

/// How the desktop opener opens a target.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemViewerOpenOptions {
    /// The application to open the target with, when the caller named one.
    pub application_name: Option<String>,
    /// Whether the opener reveals the target in the file manager.
    pub is_revealed: bool,
    /// Whether the opener starts a new application instance.
    pub is_new_instance: bool,
    /// Whether the opener leaves the application in the background.
    pub is_in_background: bool,
}

/// Name of the first option in `options` this platform's opener cannot apply.
///
/// macOS supports every option. Unix openers other than macOS support
/// `is_revealed` alone. Windows supports none of the options.
#[must_use]
pub fn find_unsupported_viewer_open_option(
    options: &SystemViewerOpenOptions,
) -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    {
        let _ = options;
        None
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if options.application_name.is_some() {
            Some("application_name")
        } else if options.is_new_instance {
            Some("is_new_instance")
        } else if options.is_in_background {
            Some("is_in_background")
        } else {
            None
        }
    }
    #[cfg(windows)]
    {
        if options.application_name.is_some() {
            Some("application_name")
        } else if options.is_revealed {
            Some("is_revealed")
        } else if options.is_new_instance {
            Some("is_new_instance")
        } else if options.is_in_background {
            Some("is_in_background")
        } else {
            None
        }
    }
}

/// Why this machine did not open a target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemViewerOpenError {
    /// No desktop opener program exists on `PATH`.
    MissingOpener {
        /// The program name looked up.
        tool_name: &'static str,
    },
    /// The desktop opener program failed to start or exited unsuccessfully.
    OpenFailed {
        /// The program name or API that failed.
        tool_name: &'static str,
        /// What the failure reported.
        detail: String,
    },
}

/// Open `target` on this machine's desktop with `options`.
///
/// `path_entries` is the `PATH` the opener program is searched in.
///
/// # Errors
/// [`SystemViewerOpenError::MissingOpener`] when no opener program is on
/// `path_entries`, and [`SystemViewerOpenError::OpenFailed`] when the opener
/// cannot start or reports failure.
#[cfg(target_os = "macos")]
pub fn open_target_with_system_viewer(
    target: &SystemViewerTarget,
    options: &SystemViewerOpenOptions,
    path_entries: Option<&OsStr>,
) -> Result<(), SystemViewerOpenError> {
    let tool_name = "open";
    let opener_path = crate::viewer_tools::find_real_viewer_tool(tool_name, path_entries)
        .ok_or(SystemViewerOpenError::MissingOpener { tool_name })?;
    let mut opener_command = std::process::Command::new(&opener_path);
    if let Some(application_name) = options.application_name.as_deref() {
        opener_command.arg("-a").arg(application_name);
    }
    if options.is_revealed {
        opener_command.arg("-R");
    }
    if options.is_new_instance {
        opener_command.arg("-n");
    }
    if options.is_in_background {
        opener_command.arg("-g");
    }
    match target {
        SystemViewerTarget::Url(url) => {
            opener_command.arg("-u").arg(url);
        }
        SystemViewerTarget::Path(path) => {
            opener_command.arg(path);
        }
    }
    run_opener_command(&mut opener_command, tool_name)
}

/// Open `target` on this machine's desktop with `options`.
///
/// `path_entries` is the `PATH` the opener program is searched in.
///
/// # Errors
/// [`SystemViewerOpenError::MissingOpener`] when no opener program is on
/// `path_entries`, and [`SystemViewerOpenError::OpenFailed`] when the opener
/// cannot start or reports failure.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn open_target_with_system_viewer(
    target: &SystemViewerTarget,
    options: &SystemViewerOpenOptions,
    path_entries: Option<&OsStr>,
) -> Result<(), SystemViewerOpenError> {
    let tool_name = "xdg-open";
    let opener_path = crate::viewer_tools::find_real_viewer_tool(tool_name, path_entries)
        .ok_or(SystemViewerOpenError::MissingOpener { tool_name })?;
    let mut opener_command = std::process::Command::new(&opener_path);
    match target {
        SystemViewerTarget::Url(url) => {
            opener_command.arg(url);
        }
        SystemViewerTarget::Path(path) => {
            let opened_path = if options.is_revealed {
                path.parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or(path)
            } else {
                path.as_path()
            };
            opener_command.arg(opened_path);
        }
    }
    run_opener_command(&mut opener_command, tool_name)
}

/// Open `target` on this machine's desktop with `options`.
///
/// `path_entries` is unused on Windows, because the system desktop API opens
/// every target.
///
/// # Errors
/// [`SystemViewerOpenError::OpenFailed`] when the system desktop API reports
/// that it could not open the target.
#[cfg(windows)]
pub fn open_target_with_system_viewer(
    target: &SystemViewerTarget,
    _options: &SystemViewerOpenOptions,
    _path_entries: Option<&OsStr>,
) -> Result<(), SystemViewerOpenError> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let operation: Vec<u16> = "open\0".encode_utf16().collect();
    let target_wide: Vec<u16> = match target {
        SystemViewerTarget::Url(url) => OsStr::new(url)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect(),
        SystemViewerTarget::Path(path) => path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect(),
    };
    // SAFETY: the operation and target buffers are NUL-terminated UTF-16
    // strings that live through this call.
    let shell_execute_result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            target_wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    let shell_execute_code = shell_execute_result as isize;
    if shell_execute_code > 32 {
        return Ok(());
    }
    Err(SystemViewerOpenError::OpenFailed {
        tool_name: "ShellExecuteW",
        detail: format!("ShellExecuteW returned {shell_execute_code}"),
    })
}

#[cfg(unix)]
fn run_opener_command(
    opener_command: &mut std::process::Command,
    tool_name: &'static str,
) -> Result<(), SystemViewerOpenError> {
    use std::process::Stdio;

    let status = crate::open_file_limit::restore_open_file_limit_in_child(opener_command)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|start_error| SystemViewerOpenError::OpenFailed {
            tool_name,
            detail: format!("could not start {tool_name}: {start_error}"),
        })?;
    if status.success() {
        return Ok(());
    }
    Err(SystemViewerOpenError::OpenFailed {
        tool_name,
        detail: format!("{tool_name} failed: {status}"),
    })
}

#[cfg(test)]
mod tests;
