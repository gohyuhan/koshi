//! Tests for opening viewer targets on this terminal.

use super::*;

fn refused_outcome(target: &ViewerOpenTarget, refusal: ViewerOpenRefusal) -> ViewerOpenOutcome {
    ViewerOpenOutcome::Refused {
        failed_target: target.clone(),
        refusal,
    }
}

#[cfg(unix)]
fn install_fake_opener(temporary_directory: &tempfile::TempDir) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let record_path = temporary_directory.path().join("arguments");
    let tool_name = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let opener_path = temporary_directory.path().join(tool_name);
    std::fs::write(
        &opener_path,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\ncase \"$*\" in *failing*) exit 1;; esac\n",
            record_path.display()
        ),
    )
    .expect("the fake opener is written");
    std::fs::set_permissions(&opener_path, std::fs::Permissions::from_mode(0o755))
        .expect("the fake opener is executable");
    record_path
}

#[test]
fn a_file_path_starts_at_the_session_folder_mount_root() {
    assert_eq!(
        build_viewer_path(
            Path::new("/home/user/koshi/laptop"),
            &[
                "home".to_string(),
                "user".to_string(),
                "report.pdf".to_string()
            ]
        ),
        PathBuf::from("/home/user/koshi/laptop/home/user/report.pdf")
    );
    assert_eq!(
        build_viewer_path(Path::new("/home/user/koshi/laptop"), &[]),
        PathBuf::from("/home/user/koshi/laptop")
    );
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn a_missing_xdg_open_refuses_the_target() {
    let temporary_directory = tempfile::tempdir().expect("a test directory");
    let target = ViewerOpenTarget::Url {
        url: "https://example.com".to_string(),
    };
    assert_eq!(
        open_on_viewer_with_path(
            std::slice::from_ref(&target),
            &ViewerOpenOptions::default(),
            None,
            Some(temporary_directory.path().as_os_str()),
            &|_| Err(ViewerOpenRefusal::SessionFolderUnavailable),
        ),
        refused_outcome(&target, ViewerOpenRefusal::MissingOpener)
    );
}

#[cfg(unix)]
#[test]
fn the_first_failing_target_is_refused_after_the_earlier_target_opens() {
    let temporary_directory = tempfile::tempdir().expect("a test directory");
    let record_path = install_fake_opener(&temporary_directory);

    let opening_target = ViewerOpenTarget::Url {
        url: "https://example.com".to_string(),
    };
    let failing_target = ViewerOpenTarget::Url {
        url: "https://failing.example.com".to_string(),
    };
    assert_eq!(
        open_on_viewer_with_path(
            &[opening_target.clone(), failing_target.clone()],
            &ViewerOpenOptions::default(),
            None,
            Some(temporary_directory.path().as_os_str()),
            &|_| Err(ViewerOpenRefusal::SessionFolderUnavailable),
        ),
        refused_outcome(&failing_target, ViewerOpenRefusal::OpenFailed)
    );
    let recorded_arguments =
        std::fs::read_to_string(&record_path).expect("the opener arguments are recorded");
    assert!(recorded_arguments.contains("https://example.com"));
    assert_eq!(
        recorded_arguments
            .matches("https://failing.example.com")
            .count(),
        1
    );
}

#[cfg(unix)]
#[test]
fn a_remote_file_and_folder_open_under_the_session_folder_mount_root() {
    let temporary_directory = tempfile::tempdir().expect("a test directory");
    let record_path = install_fake_opener(&temporary_directory);
    let file_target = ViewerOpenTarget::File {
        path_names: vec![
            "home".to_string(),
            "user".to_string(),
            "report.pdf".to_string(),
        ],
    };
    let folder_target = ViewerOpenTarget::Folder {
        path_names: vec![
            "home".to_string(),
            "user".to_string(),
            "documents".to_string(),
        ],
    };
    let resolution_count = std::cell::Cell::new(0);
    let outcome = open_on_viewer_with_path(
        &[file_target.clone(), folder_target.clone()],
        &ViewerOpenOptions::default(),
        Some("host:7654"),
        Some(temporary_directory.path().as_os_str()),
        &|server_address| {
            assert_eq!(server_address, "host:7654");
            resolution_count.set(resolution_count.get() + 1);
            Ok(PathBuf::from("/home/user/koshi/laptop"))
        },
    );

    assert_eq!(outcome, ViewerOpenOutcome::Opened);
    assert_eq!(resolution_count.get(), 1);
    let recorded_arguments =
        std::fs::read_to_string(&record_path).expect("the opener arguments are recorded");
    assert_eq!(
        recorded_arguments
            .matches("/home/user/koshi/laptop/home/user/report.pdf")
            .count(),
        1
    );
    assert_eq!(
        recorded_arguments
            .matches("/home/user/koshi/laptop/home/user/documents")
            .count(),
        1
    );
}

#[cfg(unix)]
#[test]
fn a_remote_file_target_without_a_server_address_is_refused_as_session_folder_unavailable() {
    let target = ViewerOpenTarget::File {
        path_names: vec![
            "home".to_string(),
            "user".to_string(),
            "report.pdf".to_string(),
        ],
    };
    assert_eq!(
        open_on_viewer_with_path(
            std::slice::from_ref(&target),
            &ViewerOpenOptions::default(),
            None,
            None,
            &|_| Ok(PathBuf::from("/home/user/koshi/laptop")),
        ),
        refused_outcome(&target, ViewerOpenRefusal::SessionFolderUnavailable)
    );
}

#[cfg(unix)]
#[test]
fn a_remote_folder_without_a_mounted_session_folder_is_refused_as_session_folder_unavailable() {
    let target = ViewerOpenTarget::Folder {
        path_names: vec![
            "home".to_string(),
            "user".to_string(),
            "documents".to_string(),
        ],
    };
    assert_eq!(
        open_on_viewer_with_path(
            std::slice::from_ref(&target),
            &ViewerOpenOptions::default(),
            Some("host:7654"),
            None,
            &|server_address| {
                assert_eq!(server_address, "host:7654");
                Err(ViewerOpenRefusal::SessionFolderUnavailable)
            },
        ),
        refused_outcome(&target, ViewerOpenRefusal::SessionFolderUnavailable)
    );
}

#[cfg(windows)]
#[test]
fn a_windows_viewer_refuses_a_file_or_folder_target() {
    let temporary_directory = tempfile::tempdir().expect("a test directory");
    let file_target = ViewerOpenTarget::File {
        path_names: vec![
            "Users".to_string(),
            "user".to_string(),
            "report.pdf".to_string(),
        ],
    };
    assert_eq!(
        open_on_viewer_with_path(
            std::slice::from_ref(&file_target),
            &ViewerOpenOptions::default(),
            Some("host:7654"),
            Some(temporary_directory.path().as_os_str()),
            &|_| Ok(PathBuf::from("/home/user/koshi/laptop")),
        ),
        refused_outcome(&file_target, ViewerOpenRefusal::WrongTargetKind)
    );
}
