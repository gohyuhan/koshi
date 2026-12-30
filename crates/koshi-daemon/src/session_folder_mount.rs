//! Platform session folder mount selection.

#[cfg(target_os = "linux")]
pub use crate::session_folder_fuse::{
    has_mount_tool, list_mounted_session_folder_paths, mount_session_folder, unmount_carried_mount,
    MountedFolderIdentity, MountedSessionFolder, MISSING_MOUNT_TOOL_TEXT,
};

#[cfg(target_os = "macos")]
pub use crate::session_folder_nfs::{
    has_mount_tool, list_mounted_session_folder_paths, mount_session_folder,
    mount_session_folder_with_descriptor, unmount_carried_mount, MountedFolderIdentity,
    MountedSessionFolder, MISSING_MOUNT_TOOL_TEXT,
};

/// Export the mount's listener descriptor for the next router process.
pub fn export_carried_descriptor(
    mounted_folder: &MountedSessionFolder,
    reader_process_id: u32,
) -> std::io::Result<koshi_ipc::forward_stream::CarriedSocket> {
    #[cfg(target_os = "linux")]
    {
        mounted_folder.export_carried_fuse_descriptor(reader_process_id)
    }
    #[cfg(target_os = "macos")]
    {
        mounted_folder.export_carried_nfs_descriptor(reader_process_id)
    }
}
