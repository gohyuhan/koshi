//! Tests for the session folder mount table parser.

use super::*;

#[test]
fn parse_mounted_session_folder_paths_keeps_only_koshi_mounts() {
    let mount_text = "</run/koshi/folder-1f.sock>:/ on /home/user/koshi/desk (nfs, nodev, nosuid)\n/dev/disk1 on / (apfs, local)\n</run/koshi/folder-2f.sock>:/ on /home/user/projects (nfs)\n127.0.0.1:/ on /home/user/koshi/share (nfs, nodev)\n</run/koshi/folder-3f.sock>:/ on /home/user/koshi/other (nfs, nodev)\n";
    let mount_paths = parse_mounted_session_folder_paths(mount_text, Path::new("/home/user/koshi"));
    assert_eq!(
        mount_paths,
        vec![
            PathBuf::from("/home/user/koshi/desk"),
            PathBuf::from("/home/user/koshi/other"),
        ]
    );
}
