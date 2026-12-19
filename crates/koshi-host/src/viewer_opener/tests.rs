//! Tests for the desktop opener of this machine.

#[cfg(unix)]
use super::*;

#[cfg(unix)]
fn build_fake_opener(
    temporary_directory: &std::path::Path,
    tool_name: &str,
    script_body: &str,
) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let opener_path = temporary_directory.join(tool_name);
    std::fs::write(&opener_path, script_body).expect("the fake opener is written");
    std::fs::set_permissions(&opener_path, std::fs::Permissions::from_mode(0o755))
        .expect("the fake opener is executable");
    opener_path
}

#[cfg(unix)]
#[test]
fn a_url_and_a_path_reach_the_real_opener_in_order() {
    let temporary_directory = tempfile::tempdir().expect("a test directory");
    let record_path = temporary_directory.path().join("arguments");
    let tool_name = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    build_fake_opener(
        temporary_directory.path(),
        tool_name,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n",
            record_path.display()
        ),
    );
    let path_entries = temporary_directory.path().as_os_str();

    open_target_with_system_viewer(
        &SystemViewerTarget::Url("https://example.com".to_string()),
        &SystemViewerOpenOptions::default(),
        Some(path_entries),
    )
    .expect("the URL opens");
    let url_arguments =
        std::fs::read_to_string(&record_path).expect("the URL arguments are recorded");
    if cfg!(target_os = "macos") {
        assert_eq!(url_arguments, "-u\nhttps://example.com\n");
    } else {
        assert_eq!(url_arguments, "https://example.com\n");
    }

    open_target_with_system_viewer(
        &SystemViewerTarget::Path(PathBuf::from("/home/user/report.pdf")),
        &SystemViewerOpenOptions::default(),
        Some(path_entries),
    )
    .expect("the path opens");
    let path_arguments =
        std::fs::read_to_string(&record_path).expect("the path arguments are recorded");
    assert_eq!(path_arguments, "/home/user/report.pdf\n");
}

#[cfg(target_os = "macos")]
#[test]
fn every_open_option_reaches_macos_open() {
    let temporary_directory = tempfile::tempdir().expect("a test directory");
    let record_path = temporary_directory.path().join("arguments");
    build_fake_opener(
        temporary_directory.path(),
        "open",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n",
            record_path.display()
        ),
    );
    open_target_with_system_viewer(
        &SystemViewerTarget::Path(PathBuf::from("/home/user/report.pdf")),
        &SystemViewerOpenOptions {
            application_name: Some("Preview".to_string()),
            is_revealed: true,
            is_new_instance: true,
            is_in_background: true,
        },
        Some(temporary_directory.path().as_os_str()),
    )
    .expect("the path opens");
    assert_eq!(
        std::fs::read_to_string(&record_path).expect("the arguments are recorded"),
        "-a\nPreview\n-R\n-n\n-g\n/home/user/report.pdf\n"
    );
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn reveal_opens_the_parent_folder_on_linux() {
    let temporary_directory = tempfile::tempdir().expect("a test directory");
    let record_path = temporary_directory.path().join("arguments");
    build_fake_opener(
        temporary_directory.path(),
        "xdg-open",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n",
            record_path.display()
        ),
    );
    open_target_with_system_viewer(
        &SystemViewerTarget::Path(PathBuf::from("/home/user/report.pdf")),
        &SystemViewerOpenOptions {
            is_revealed: true,
            ..SystemViewerOpenOptions::default()
        },
        Some(temporary_directory.path().as_os_str()),
    )
    .expect("the folder opens");
    assert_eq!(
        std::fs::read_to_string(&record_path).expect("the arguments are recorded"),
        "/home/user\n"
    );
}

#[cfg(unix)]
#[test]
fn a_missing_opener_names_the_program_it_looked_for() {
    let temporary_directory = tempfile::tempdir().expect("a test directory");
    let tool_name = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    assert_eq!(
        open_target_with_system_viewer(
            &SystemViewerTarget::Url("https://example.com".to_string()),
            &SystemViewerOpenOptions::default(),
            Some(temporary_directory.path().as_os_str()),
        ),
        Err(SystemViewerOpenError::MissingOpener { tool_name })
    );
}

#[cfg(unix)]
#[test]
fn a_failing_opener_reports_its_exit_status() {
    let temporary_directory = tempfile::tempdir().expect("a test directory");
    let tool_name = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    build_fake_opener(temporary_directory.path(), tool_name, "#!/bin/sh\nexit 7\n");
    assert_eq!(
        open_target_with_system_viewer(
            &SystemViewerTarget::Url("https://example.com".to_string()),
            &SystemViewerOpenOptions::default(),
            Some(temporary_directory.path().as_os_str()),
        ),
        Err(SystemViewerOpenError::OpenFailed {
            tool_name,
            detail: format!("{tool_name} failed: exit status: 7"),
        })
    );
}

#[cfg(target_os = "macos")]
#[test]
fn macos_supports_every_open_option() {
    assert_eq!(
        super::find_unsupported_viewer_open_option(&super::SystemViewerOpenOptions {
            application_name: Some("Preview".to_string()),
            is_revealed: true,
            is_new_instance: true,
            is_in_background: true,
        }),
        None
    );
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn unix_supports_is_revealed_and_names_each_other_option() {
    assert_eq!(
        super::find_unsupported_viewer_open_option(&super::SystemViewerOpenOptions {
            is_revealed: true,
            ..super::SystemViewerOpenOptions::default()
        }),
        None
    );
    assert_eq!(
        super::find_unsupported_viewer_open_option(&super::SystemViewerOpenOptions {
            application_name: Some("Preview".to_string()),
            ..super::SystemViewerOpenOptions::default()
        }),
        Some("application_name")
    );
    assert_eq!(
        super::find_unsupported_viewer_open_option(&super::SystemViewerOpenOptions {
            is_new_instance: true,
            ..super::SystemViewerOpenOptions::default()
        }),
        Some("is_new_instance")
    );
    assert_eq!(
        super::find_unsupported_viewer_open_option(&super::SystemViewerOpenOptions {
            is_in_background: true,
            ..super::SystemViewerOpenOptions::default()
        }),
        Some("is_in_background")
    );
}

#[cfg(windows)]
#[test]
fn windows_supports_no_open_option() {
    assert_eq!(
        super::find_unsupported_viewer_open_option(&super::SystemViewerOpenOptions::default()),
        None
    );
    assert_eq!(
        super::find_unsupported_viewer_open_option(&super::SystemViewerOpenOptions {
            application_name: Some("Preview".to_string()),
            ..super::SystemViewerOpenOptions::default()
        }),
        Some("application_name")
    );
    assert_eq!(
        super::find_unsupported_viewer_open_option(&super::SystemViewerOpenOptions {
            is_revealed: true,
            ..super::SystemViewerOpenOptions::default()
        }),
        Some("is_revealed")
    );
    assert_eq!(
        super::find_unsupported_viewer_open_option(&super::SystemViewerOpenOptions {
            is_new_instance: true,
            ..super::SystemViewerOpenOptions::default()
        }),
        Some("is_new_instance")
    );
    assert_eq!(
        super::find_unsupported_viewer_open_option(&super::SystemViewerOpenOptions {
            is_in_background: true,
            ..super::SystemViewerOpenOptions::default()
        }),
        Some("is_in_background")
    );
}
