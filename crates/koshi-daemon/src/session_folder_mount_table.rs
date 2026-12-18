//! The koshi session folder mounts in the text of the macOS mount table.

use std::path::{Path, PathBuf};

/// List the mount paths of the loopback NFS mounts in `mount_text`, the
/// output of `/sbin/mount`, that lie under `home_directory/koshi`.
///
/// `127.0.0.1:/ on /home/user/koshi/desk (nfs, nodev)` with home
/// directory `/home/user` gives `/home/user/koshi/desk`. A line with
/// another mount source, no ` (` options part, or a path outside
/// `home_directory/koshi` gives nothing.
pub(crate) fn parse_mounted_session_folder_paths(
    mount_text: &str,
    home_directory: &Path,
) -> Vec<PathBuf> {
    let koshi_mount_root = home_directory.join("koshi");
    let mount_source = "127.0.0.1:/ on ";
    let mut mount_paths = Vec::new();
    for mount_line in mount_text.lines() {
        let Some(source_start) = mount_line.find(mount_source) else {
            continue;
        };
        let mount_description = &mount_line[source_start + mount_source.len()..];
        let Some(options_start) = mount_description.rfind(" (") else {
            continue;
        };
        let mount_path = PathBuf::from(&mount_description[..options_start]);
        if mount_path.starts_with(&koshi_mount_root) {
            mount_paths.push(mount_path);
        }
    }
    mount_paths
}

#[cfg(test)]
mod tests;
