//! Tests for macOS NFS session folder mount helpers.

use super::*;

#[test]
fn parse_mounted_session_folder_paths_keeps_only_koshi_mounts() {
    let mount_text = "127.0.0.1:/ on /home/user/koshi/desk (nfs, nodev, nosuid)\n/dev/disk1 on / (apfs, local)\nother on /home/user/projects (nfs, local)\n127.0.0.1:/ on /home/user/koshi/other (nfs, nodev)\n";
    let mount_paths = parse_mounted_session_folder_paths(mount_text, Path::new("/home/user"));
    assert_eq!(
        mount_paths,
        vec![
            PathBuf::from("/home/user/koshi/desk"),
            PathBuf::from("/home/user/koshi/other"),
        ]
    );
}
