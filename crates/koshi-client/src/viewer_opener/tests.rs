//! Tests for opening viewer targets on this terminal.

use super::*;

fn refused_outcome(target: &ViewerOpenTarget, refusal: ViewerOpenRefusal) -> ViewerOpenOutcome {
    ViewerOpenOutcome::Refused {
        failed_target: target.clone(),
        refusal,
    }
}

#[test]
fn a_file_path_starts_at_the_filesystem_root() {
    assert_eq!(
        build_viewer_path(&[
            "home".to_string(),
            "user".to_string(),
            "report.pdf".to_string()
        ]),
        PathBuf::from("/home/user/report.pdf")
    );
    assert_eq!(build_viewer_path(&[]), PathBuf::from("/"));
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
            Some(temporary_directory.path().as_os_str()),
        ),
        refused_outcome(&target, ViewerOpenRefusal::MissingOpener)
    );
}

#[cfg(unix)]
#[test]
fn the_first_failing_target_is_refused_after_the_earlier_target_opens() {
    use std::os::unix::fs::PermissionsExt as _;

    let temporary_directory = tempfile::tempdir().expect("a test directory");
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
            Some(temporary_directory.path().as_os_str()),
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
            Some(temporary_directory.path().as_os_str()),
        ),
        refused_outcome(&file_target, ViewerOpenRefusal::WrongTargetKind)
    );
}
