//! Resolves the directories where koshi stores configuration, data, state, and
//! runtime files.
//!
//! The resolvers use platform conventions and return per-user paths, except
//! `resolve_shared_sessions_directory`, which returns a machine-wide path on Linux and macOS
//! and does not exist on Windows. `KOSHI_RUNTIME_DIR`
//! is the only `KOSHI_*` variable that changes a path; it names [`resolve_runtime_directory`]
//! when it holds an absolute path. Other `KOSHI_*` variables are ignored:
//!
//! | Function | Linux | macOS | Windows |
//! |---|---|---|---|
//! | [`resolve_config_directory`] | `~/.config/koshi` | `~/Library/Application Support/koshi` | `%APPDATA%\koshi\config` |
//! | [`resolve_data_directory`] | `~/.local/share/koshi` | `~/Library/Application Support/koshi` | `%APPDATA%\koshi\data` |
//! | [`resolve_state_directory`] | `~/.local/state/koshi` | `~/Library/Application Support/koshi` | `%LOCALAPPDATA%\koshi\data` |
//! | [`resolve_uploads_directory`] | `~/.local/state/koshi/uploads` | `~/Library/Application Support/koshi/uploads` | `%LOCALAPPDATA%\koshi\data\uploads` |
//! | [`resolve_runtime_directory`] | `/tmp/koshi-<uid>` | `/tmp/koshi-<uid>` | `<data_directory>\run` |
//! | `resolve_shared_sessions_directory` | `/tmp/koshi` | `/tmp/koshi` | none |
//! | [`resolve_download_directory`] | `XDG_DOWNLOAD_DIR`, or `~/Downloads` | `~/Downloads` | `FOLDERID_Downloads` |
//! | [`resolve_previous_release_runtime_directories`] | `$XDG_RUNTIME_DIR/koshi` or `/run/user/<uid>/koshi`, `~/.local/share/koshi/run` | `~/Library/Application Support/koshi/run` | `%APPDATA%\koshi\data\run` |
//!
//! The [`directories`] crate resolves [`resolve_config_directory`], [`resolve_data_directory`], and
//! [`resolve_state_directory`]. On Linux, an absolute `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, or
//! `XDG_STATE_HOME` replaces its matching base; a relative value is ignored. On Windows, an
//! absolute `APPDATA` replaces the `%APPDATA%` known folder and an absolute `LOCALAPPDATA`
//! replaces the `%LOCALAPPDATA%` known folder; a relative or empty value is ignored.
//! [`resolve_runtime_directory`] reads no `XDG_*` variable.
//!
//! A per-user resolver returns `None` when the platform cannot provide the
//! required base directories. On Linux and macOS, `HOME` must be set and
//! non-empty, or the passwd database must provide a home directory. On
//! Windows, the matching variable must hold an absolute path, or the `%APPDATA%` and
//! `%LOCALAPPDATA%` known folders must resolve.
//!
//! Resolvers do not inspect the filesystem or create directories, except that
//! `resolve_session_folders_directory` resolves the symbolic links of `~/koshi`. Startup uses
//! [`ensure_private_directory`] to create the directories it needs, and on Linux and macOS
//! `ensure_shared_base` and `ensure_shared_user_directory`.

use std::io;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;

pub mod download_mark;
pub mod file_lock;
pub mod name_lock;

/// The environment variable naming [`resolve_runtime_directory`]. Its value is used only
/// when it is an absolute path.
const RUNTIME_DIRECTORY_ENVIRONMENT_VARIABLE: &str = "KOSHI_RUNTIME_DIR";

/// The Windows environment variable naming the `%APPDATA%` folder, which holds
/// [`resolve_config_directory`] and [`resolve_data_directory`].
#[cfg(windows)]
const ROAMING_APP_DATA_ENVIRONMENT_VARIABLE: &str = "APPDATA";

/// The Windows environment variable naming the `%LOCALAPPDATA%` folder, which holds
/// [`resolve_state_directory`].
#[cfg(windows)]
const LOCAL_APP_DATA_ENVIRONMENT_VARIABLE: &str = "LOCALAPPDATA";

/// The path the environment variable `variable_name` holds, or `None` when it is
/// unset or not absolute. An empty value is not absolute.
fn find_absolute_path_variable(variable_name: &str) -> Option<PathBuf> {
    std::env::var_os(variable_name)
        .map(PathBuf::from)
        .filter(|variable_path| variable_path.is_absolute())
}

/// On Windows, `koshi\<project_directory_name>` under the folder an absolute
/// `variable_name` names, such as `C:\Users\user\AppData\Roaming\koshi\config` for
/// `APPDATA` and `config`. `None` when the variable is unset or not absolute.
#[cfg(windows)]
fn find_windows_project_directory(
    variable_name: &str,
    project_directory_name: &str,
) -> Option<PathBuf> {
    find_absolute_path_variable(variable_name).map(|app_data_directory| {
        app_data_directory
            .join("koshi")
            .join(project_directory_name)
    })
}

/// Returns the platform directory set for the `koshi` project, or `None` when
/// the required platform base directories cannot be resolved.
fn resolve_project_directories() -> Option<ProjectDirs> {
    ProjectDirs::from("", "", "koshi")
}

/// This process's effective user id. It names [`resolve_runtime_directory`] and this user's
/// directory under [`resolve_shared_sessions_directory`].
#[cfg(unix)]
#[must_use]
pub fn get_effective_user_id() -> u32 {
    // SAFETY: `geteuid` reads this process's own identity, takes no argument,
    // and cannot fail.
    unsafe { libc::geteuid() }
}

/// Returns the directory for `koshi.kdl`, `keybinding.kdl`, `themes/`, and
/// `profile/`. On Linux this is `~/.config/koshi`; see the [module table](self)
/// for every platform.
#[must_use]
pub fn resolve_config_directory() -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(config_directory) =
        find_windows_project_directory(ROAMING_APP_DATA_ENVIRONMENT_VARIABLE, "config")
    {
        return Some(config_directory);
    }
    resolve_project_directories().map(|project| project.config_dir().to_path_buf())
}

/// Returns the directory for durable data, including session persistence and
/// crash reports. On Linux this is `~/.local/share/koshi`; see the [module
/// table](self).
#[must_use]
pub fn resolve_data_directory() -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(data_directory) =
        find_windows_project_directory(ROAMING_APP_DATA_ENVIRONMENT_VARIABLE, "data")
    {
        return Some(data_directory);
    }
    resolve_project_directories().map(|project| project.data_dir().to_path_buf())
}

/// Returns the directory for machine-local mutable state, including logs.
/// Linux uses `~/.local/state/koshi`. macOS uses
/// `~/Library/Application Support/koshi`; Windows uses
/// `%LOCALAPPDATA%\koshi\data`.
#[must_use]
pub fn resolve_state_directory() -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(state_directory) =
        find_windows_project_directory(LOCAL_APP_DATA_ENVIRONMENT_VARIABLE, "data")
    {
        return Some(state_directory);
    }
    resolve_project_directories().map(|project| {
        project
            .state_dir()
            .unwrap_or_else(|| project.data_local_dir())
            .to_path_buf()
    })
}

/// Returns the folder that holds every file uploaded to this machine: `uploads` under
/// [`resolve_state_directory`], such as `~/.local/state/koshi/uploads` on Linux. `None`
/// when [`resolve_state_directory`] gives `None`.
#[must_use]
pub fn resolve_uploads_directory() -> Option<PathBuf> {
    resolve_state_directory().map(|state_directory| state_directory.join("uploads"))
}

/// Identifies how [`resolve_runtime_directory_with_rule`] selected its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeDirectoryRule {
    /// `KOSHI_RUNTIME_DIR` held an absolute path.
    EnvironmentVariable,
    /// The Unix path is `/tmp/koshi-<effective user id>`.
    UserId,
    /// The Windows path is `run/` under [`resolve_data_directory`].
    DataDirectory,
}

/// Returns the runtime directory for sockets and other per-boot files together
/// with the rule that selected it.
///
/// An absolute `KOSHI_RUNTIME_DIR` gives [`RuntimeDirectoryRule::EnvironmentVariable`]. Without it,
/// Unix returns `/tmp/koshi-<effective uid>` with [`RuntimeDirectoryRule::UserId`] and never
/// returns `None`. Windows returns `run/` under [`resolve_data_directory`] with
/// [`RuntimeDirectoryRule::DataDirectory`], or `None` when the project data directory cannot be
/// resolved. Create the directory with [`ensure_private_directory`]; runtime files are per-user
/// private.
#[must_use]
pub fn resolve_runtime_directory_with_rule() -> Option<(PathBuf, RuntimeDirectoryRule)> {
    if let Some(runtime_directory) =
        find_absolute_path_variable(RUNTIME_DIRECTORY_ENVIRONMENT_VARIABLE)
    {
        return Some((runtime_directory, RuntimeDirectoryRule::EnvironmentVariable));
    }
    #[cfg(unix)]
    {
        Some((
            PathBuf::from(format!("/tmp/koshi-{}", get_effective_user_id())),
            RuntimeDirectoryRule::UserId,
        ))
    }
    #[cfg(windows)]
    {
        Some((
            resolve_data_directory()?.join("run"),
            RuntimeDirectoryRule::DataDirectory,
        ))
    }
}

/// Returns the runtime directory for sockets and other per-boot files.
///
/// An absolute `KOSHI_RUNTIME_DIR` names the directory. Without it, Unix
/// returns `/tmp/koshi-<effective uid>` and Windows returns `run/` under
/// [`resolve_data_directory`]. Unix never returns `None`; Windows returns `None` when the
/// project data directory cannot be resolved. Create it with
/// [`ensure_private_directory`]. [`resolve_runtime_directory_with_rule`] returns the same path with
/// its selection rule.
#[must_use]
pub fn resolve_runtime_directory() -> Option<PathBuf> {
    resolve_runtime_directory_with_rule().map(|(runtime_directory, _)| runtime_directory)
}

/// Returns the runtime directories that koshi 0.1.0 and 0.2.0 used, in this
/// order:
///
/// 1. On Linux only: `koshi` under `XDG_RUNTIME_DIR` when that variable holds
///    an absolute path. Otherwise `/run/user/<effective uid>/koshi`, which is
///    `koshi` under the `XDG_RUNTIME_DIR` that `pam_systemd` sets.
/// 2. `run` under [`resolve_data_directory`]. This entry is left out when
///    [`resolve_data_directory`] gives `None`.
///
/// Example: on Linux with `XDG_RUNTIME_DIR` set to `/run/user/1000`, the
/// result is `/run/user/1000/koshi` and `~/.local/share/koshi/run`. With
/// `XDG_RUNTIME_DIR` unset for user id `1000`, the result is the same. On
/// macOS, the result is `~/Library/Application Support/koshi/run`.
///
/// On Windows, the one directory is the one [`resolve_runtime_directory`]
/// gives when no absolute `KOSHI_RUNTIME_DIR` is set. koshi 0.2.0 read the
/// `%APPDATA%` known folder. If an absolute `APPDATA` names another folder,
/// the directory is not the one koshi 0.2.0 used.
#[must_use]
pub fn resolve_previous_release_runtime_directories() -> Vec<PathBuf> {
    let mut previous_release_runtime_directories = Vec::new();
    match resolve_project_directories()
        .and_then(|project_directories| project_directories.runtime_dir().map(Path::to_path_buf))
    {
        Some(xdg_runtime_directory) => {
            previous_release_runtime_directories.push(xdg_runtime_directory)
        }
        #[cfg(target_os = "linux")]
        None => previous_release_runtime_directories.push(PathBuf::from(format!(
            "/run/user/{}/koshi",
            get_effective_user_id()
        ))),
        #[cfg(not(target_os = "linux"))]
        None => {}
    }
    previous_release_runtime_directories
        .extend(resolve_data_directory().map(|data_directory| data_directory.join("run")));
    previous_release_runtime_directories
}

/// Returns the machine-wide directory for shared session sockets: `/tmp/koshi`.
///
/// Create the directory with [`ensure_shared_base`], then use
/// [`ensure_shared_user_directory`] to get this user's directory. A
/// `shared-sessions-dir` in `koshi.kdl` uses its own path instead.
#[cfg(unix)]
#[must_use]
pub fn resolve_shared_sessions_directory() -> PathBuf {
    PathBuf::from("/tmp/koshi")
}

/// Returns a [`io::ErrorKind::PermissionDenied`] error with the message
/// `<path> <reason>`, such as `/tmp/koshi-501 is not a directory`.
#[cfg(unix)]
fn build_directory_refused_error(refused_path: &Path, refusal_reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{} {refusal_reason}", refused_path.display()),
    )
}

/// Opens `directory_path` itself as a directory, never the target of a
/// symbolic link at that path.
///
/// A symbolic link, a regular file, or anything else that is not a directory
/// returns [`io::ErrorKind::PermissionDenied`] with `<path> is not a
/// directory`. Every other open error, such as a directory its owner may not
/// read, is returned unchanged.
#[cfg(unix)]
fn open_directory_without_following(directory_path: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(directory_path)
        .map_err(|open_error| match open_error.raw_os_error() {
            Some(libc::ELOOP | libc::ENOTDIR) => {
                build_directory_refused_error(directory_path, "is not a directory")
            }
            _ => open_error,
        })
}

/// Confirms that the effective user id owns `opened_directory`, the directory
/// [`open_directory_without_following`] opened at `directory_path`.
///
/// A different owner returns [`io::ErrorKind::PermissionDenied`] with both
/// user ids, such as `/tmp/koshi-501 is owned by uid 0, expected 501`. A
/// metadata read error is returned unchanged.
#[cfg(unix)]
fn verify_owner_is_this_user(
    opened_directory: &std::fs::File,
    directory_path: &Path,
) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    let expected_user_id = get_effective_user_id();
    let owner_user_id = opened_directory.metadata()?.uid();
    if owner_user_id != expected_user_id {
        return Err(build_directory_refused_error(
            directory_path,
            &format!("is owned by uid {owner_user_id}, expected {expected_user_id}"),
        ));
    }
    Ok(())
}

/// Creates `directory_path` without creating its parents. A directory, regular
/// file, or symbolic link already at `directory_path` is success. A missing
/// parent returns [`io::ErrorKind::NotFound`].
#[cfg(unix)]
fn create_directory_if_absent(directory_path: &Path) -> io::Result<()> {
    match std::fs::create_dir(directory_path) {
        Err(filesystem_error) if filesystem_error.kind() != io::ErrorKind::AlreadyExists => {
            Err(filesystem_error)
        }
        _ => Ok(()),
    }
}

/// Confirms that `opened_directory`, the directory
/// [`open_directory_without_following`] opened at `directory_path`, has
/// exactly `directory_mode`, and sets that mode when it differs.
///
/// The mode is read and set through `opened_directory`: a symbolic link
/// planted at `directory_path` after the open is never followed. A mode-change
/// failure returns [`io::ErrorKind::PermissionDenied`] with `<path> mode could
/// not be set: <error>`. A different mode after the change returns the same
/// error kind with `<path> mode is <found:04o>, expected <mode:04o>`. Metadata
/// read errors are returned unchanged.
#[cfg(unix)]
fn verify_directory_mode(
    opened_directory: &std::fs::File,
    directory_path: &Path,
    directory_mode: u32,
) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if opened_directory.metadata()?.permissions().mode() & 0o7777 != directory_mode {
        opened_directory
            .set_permissions(std::fs::Permissions::from_mode(directory_mode))
            .map_err(|permission_error| {
                build_directory_refused_error(
                    directory_path,
                    &format!("mode could not be set: {permission_error}"),
                )
            })?;
        let observed_mode = opened_directory.metadata()?.permissions().mode() & 0o7777;
        if observed_mode != directory_mode {
            return Err(build_directory_refused_error(
                directory_path,
                &format!("mode is {observed_mode:04o}, expected {directory_mode:04o}"),
            ));
        }
    }
    Ok(())
}

/// Creates and validates the machine-wide shared directory at
/// `shared_base_path`.
///
/// It creates `shared_base_path` without creating its parents. A missing parent
/// returns [`io::ErrorKind::NotFound`]. `shared_base_path` must be a directory with mode
/// `1777`; another mode is replaced and checked. A symbolic link, regular
/// file, failed mode change, or different mode returns
/// [`io::ErrorKind::PermissionDenied`] with the path. An existing directory
/// owned by another user is accepted when its mode is `1777` or can be changed
/// to `1777`. Open and metadata read errors are returned unchanged.
#[cfg(unix)]
pub fn ensure_shared_base(shared_base_path: &Path) -> io::Result<()> {
    create_directory_if_absent(shared_base_path)?;
    let shared_base_directory = open_directory_without_following(shared_base_path)?;
    verify_directory_mode(&shared_base_directory, shared_base_path, 0o1777)
}

/// Creates and validates this user's directory under `shared_base_path`, then returns its
/// path.
///
/// The path is named after the effective user id, such as `/tmp/koshi/1001`,
/// and must be owned by that user with mode `0755`. It creates no parents; a
/// missing `shared_base_path` returns [`io::ErrorKind::NotFound`] and remains
/// uncreated. A different owner, symbolic link, or regular file at the user
/// path returns [`io::ErrorKind::PermissionDenied`] with the path. Another mode
/// is replaced and checked.
#[cfg(unix)]
pub fn ensure_shared_user_directory(shared_base_path: &Path) -> io::Result<PathBuf> {
    let user_directory_path = shared_base_path.join(get_effective_user_id().to_string());
    create_directory_if_absent(&user_directory_path)?;
    let user_directory = open_directory_without_following(&user_directory_path)?;
    verify_owner_is_this_user(&user_directory, &user_directory_path)?;
    verify_directory_mode(&user_directory, &user_directory_path, 0o755)?;
    Ok(user_directory_path)
}

/// Creates `directory_path` and missing parents, then validates the final
/// directory as this user's private runtime directory.
///
/// On Unix the final path must be owned by the effective user id and must be a
/// directory, not a symbolic link. Ownership, file-type, mode-change, and
/// mode-readback refusals return [`io::ErrorKind::PermissionDenied`] with the
/// path and reason. The final directory is set to and checked for mode `0700`.
/// A regular file at the final path returns
/// [`io::ErrorKind::AlreadyExists`]; a dangling symbolic link returns the same
/// error on Unix. On Windows it creates the directory with ACLs inherited from
/// its parent.
pub fn ensure_private_directory(directory_path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(directory_path)?;
    #[cfg(unix)]
    {
        let private_directory = open_directory_without_following(directory_path)?;
        verify_owner_is_this_user(&private_directory, directory_path)?;
        verify_directory_mode(&private_directory, directory_path, 0o700)?;
    }
    Ok(())
}

/// The download folder of the OS: `$HOME/Downloads` on macOS, the
/// `XDG_DOWNLOAD_DIR` of `user-dirs.dirs` on Linux, and the known folder
/// `FOLDERID_Downloads` on Windows. An account with none of these, such as a
/// Linux account with no `user-dirs.dirs`, gets `Downloads` in its home folder.
/// The folder may be missing. `None` for an account with no home folder.
#[must_use]
pub fn resolve_download_directory() -> Option<PathBuf> {
    let user_directories = directories::UserDirs::new()?;
    match user_directories.download_dir() {
        Some(download_directory) => Some(download_directory.to_path_buf()),
        None => Some(user_directories.home_dir().join("Downloads")),
    }
}

/// The folder that holds every session folder mount: `~/koshi`, with each
/// symbolic link in its path resolved, as the mount table of the system names
/// it. Example: with `/home` a link to `/var/home`, the home folder
/// `/home/user` gives `/var/home/user/koshi`. The folder may be missing.
///
/// # Errors
/// `HOME is not set`, or a sentence that names the folder that cannot be read.
#[cfg(unix)]
pub fn resolve_session_folders_directory() -> Result<PathBuf, String> {
    let home_directory = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".to_string())?;
    let session_folders_directory = home_directory.join("koshi");
    match std::fs::canonicalize(&session_folders_directory) {
        Ok(real_directory) => Ok(real_directory),
        Err(resolve_error) if resolve_error.kind() == io::ErrorKind::NotFound => {
            std::fs::canonicalize(&home_directory)
                .map(|real_home_directory| real_home_directory.join("koshi"))
        }
        Err(resolve_error) => Err(resolve_error),
    }
    .map_err(|resolve_error| {
        format!(
            "the folder {} could not be read: {resolve_error}",
            session_folders_directory.display()
        )
    })
}

/// Moves the file or folder at `source_path` to `destination_path` in one
/// step when nothing is at `destination_path`. An entry already there stays
/// as it is, and the move returns [`io::ErrorKind::AlreadyExists`].
///
/// Linux uses `renameat2` with `RENAME_NOREPLACE`, macOS uses `renamex_np`
/// with `RENAME_EXCL`, and Windows uses `MoveFileExW` with no flag. On a
/// Linux or macOS file system that refuses that flag (`EINVAL` or
/// `ENOTSUP`), a file moves through a hard link at `destination_path` and
/// the removal of `source_path`, and a folder moves through an empty folder
/// created at `destination_path` and a rename over it.
///
/// Example: `report.pdf` exists, and moving `.report.pdf.koshi-partial`
/// to `report.pdf` returns `AlreadyExists` and changes neither file.
///
/// # Errors
/// [`io::ErrorKind::AlreadyExists`] as above, and every other error of the
/// move.
pub fn rename_without_replacing(source_path: &Path, destination_path: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let rename_result = rename_without_replacing_by_flag(source_path, destination_path);
        match rename_result {
            Err(rename_error)
                if matches!(
                    rename_error.raw_os_error(),
                    Some(libc::EINVAL | libc::ENOTSUP)
                ) =>
            {
                rename_without_replacing_by_reservation(source_path, destination_path)
            }
            rename_result => rename_result,
        }
    }
    #[cfg(windows)]
    {
        rename_without_replacing_by_flag(source_path, destination_path)
    }
}

/// The one-step move of [`rename_without_replacing`] on Linux.
#[cfg(target_os = "linux")]
fn rename_without_replacing_by_flag(source_path: &Path, destination_path: &Path) -> io::Result<()> {
    let source_text = build_path_c_string(source_path)?;
    let destination_text = build_path_c_string(destination_path)?;
    // SAFETY: both pointers name NUL-terminated strings that outlive the call.
    let rename_status = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source_text.as_ptr(),
            libc::AT_FDCWD,
            destination_text.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rename_status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The one-step move of [`rename_without_replacing`] on macOS.
#[cfg(target_os = "macos")]
fn rename_without_replacing_by_flag(source_path: &Path, destination_path: &Path) -> io::Result<()> {
    let source_text = build_path_c_string(source_path)?;
    let destination_text = build_path_c_string(destination_path)?;
    // SAFETY: both pointers name NUL-terminated strings that outlive the call.
    let rename_status = unsafe {
        libc::renamex_np(
            source_text.as_ptr(),
            destination_text.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    if rename_status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The one-step move of [`rename_without_replacing`] on Windows.
#[cfg(windows)]
fn rename_without_replacing_by_flag(source_path: &Path, destination_path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    let build_wide_text = |path: &Path| -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let source_text = build_wide_text(source_path);
    let destination_text = build_wide_text(destination_path);
    // SAFETY: both pointers name NUL-terminated wide strings that outlive the
    // call.
    let is_moved = unsafe {
        windows_sys::Win32::Storage::FileSystem::MoveFileExW(
            source_text.as_ptr(),
            destination_text.as_ptr(),
            0,
        )
    };
    if is_moved != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The move of [`rename_without_replacing`] on a file system that refuses
/// the one-step flag: a hard link and a removal for a file, an empty folder
/// and a rename over it for a folder.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_without_replacing_by_reservation(
    source_path: &Path,
    destination_path: &Path,
) -> io::Result<()> {
    if !std::fs::symlink_metadata(source_path)?.is_dir() {
        std::fs::hard_link(source_path, destination_path)?;
        return std::fs::remove_file(source_path);
    }
    std::fs::create_dir(destination_path)?;
    match std::fs::rename(source_path, destination_path) {
        Ok(()) => Ok(()),
        Err(rename_error) if rename_error.raw_os_error() == Some(libc::ENOTEMPTY) => {
            Err(io::Error::from(io::ErrorKind::AlreadyExists))
        }
        Err(rename_error) => {
            let _ = std::fs::remove_dir(destination_path);
            Err(rename_error)
        }
    }
}

/// `path` as a C string.
///
/// # Errors
/// [`io::ErrorKind::InvalidInput`] for a path holding a NUL byte.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn build_path_c_string(path: &Path) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;

    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a path holds a NUL byte"))
}

/// Opens `file_path` with `open_options` when the path itself is a regular
/// file. A symbolic link at `file_path` is not followed.
///
/// A symbolic link, a folder, a device, a FIFO, a socket and every other
/// entry that is not a regular file return
/// [`io::ErrorKind::InvalidInput`] with `<path> is not a regular file`. On
/// Unix the open uses `O_NOFOLLOW | O_NONBLOCK`, so a FIFO does not block the
/// open. On Windows it uses `FILE_FLAG_OPEN_REPARSE_POINT`, which opens a
/// link or a junction itself, and `FILE_FLAG_BACKUP_SEMANTICS`, which opens a
/// folder. Every other open error is returned unchanged.
///
/// # Errors
/// The open's error, or the refusal above.
pub fn open_regular_file_without_following(
    file_path: &Path,
    mut open_options: std::fs::OpenOptions,
) -> io::Result<std::fs::File> {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut open_options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(
        &mut open_options,
        windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT
            | windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS,
    );
    let build_not_regular_file_error = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", file_path.display()),
        )
    };
    let opened_file = match open_options.open(file_path) {
        Ok(opened_file) => opened_file,
        #[cfg(unix)]
        Err(open_error) if open_error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(build_not_regular_file_error());
        }
        Err(open_error) => return Err(open_error),
    };
    if !opened_file.metadata()?.is_file() {
        return Err(build_not_regular_file_error());
    }
    Ok(opened_file)
}

/// Report whether `opened_file` has no name left in its folder: on Unix its
/// link count is `0`, and on Windows its link count is `0` or a delete of
/// it waits for its last handle to close.
///
/// Example: a file whose path another process removed while this process
/// holds it open reports `true`.
///
/// # Errors
/// The error of reading the file's information.
pub fn is_file_deleted(opened_file: &std::fs::File) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        Ok(opened_file.metadata()?.nlink() == 0)
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::Storage::FileSystem::{
            FileStandardInfo, GetFileInformationByHandleEx, FILE_STANDARD_INFO,
        };

        let mut standard_info = FILE_STANDARD_INFO::default();
        // SAFETY: the handle is open for as long as `opened_file` lives, and
        // `standard_info` is a writable `FILE_STANDARD_INFO` of the size the
        // call is given.
        let is_read = unsafe {
            GetFileInformationByHandleEx(
                opened_file.as_raw_handle(),
                FileStandardInfo,
                (&raw mut standard_info).cast(),
                std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
            )
        };
        if is_read == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(standard_info.NumberOfLinks == 0 || standard_info.DeletePending != 0)
    }
}

#[cfg(test)]
mod tests;
