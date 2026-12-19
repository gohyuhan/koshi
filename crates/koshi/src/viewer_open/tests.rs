//! `koshi open` target classification and local opener behavior.

use super::*;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[test]
fn urls_keep_their_text_and_single_letter_schemes_are_paths() {
    assert_eq!(
        build_viewer_open_target("https://example.com/report.pdf"),
        Ok(ViewerOpenTarget::Url {
            url: "https://example.com/report.pdf".to_string(),
        })
    );
    assert!(find_url_scheme("C:\\folder").is_none());
}

#[cfg(unix)]
#[test]
fn the_root_folder_has_no_path_names() {
    assert_eq!(
        build_viewer_open_target("/"),
        Ok(ViewerOpenTarget::Folder {
            path_names: Vec::new(),
        })
    );
}

#[cfg(unix)]
#[test]
fn a_file_symlink_and_dot_dot_open_the_canonical_file() {
    let test_directory = tempfile::tempdir().expect("a temporary folder");
    let report_path = test_directory.path().join("report.pdf");
    std::fs::write(&report_path, b"report").expect("the report file");
    let nested_directory = test_directory.path().join("nested");
    std::fs::create_dir(&nested_directory).expect("the nested folder");
    let link_path = test_directory.path().join("link.pdf");
    std::os::unix::fs::symlink(&report_path, &link_path).expect("the report link");
    let canonical_report_path = std::fs::canonicalize(&report_path).expect("canonical report");
    let expected_target = ViewerOpenTarget::File {
        path_names: build_path_names(&canonical_report_path).expect("path names"),
    };

    assert_eq!(
        build_viewer_open_target(link_path.to_str().expect("a UTF-8 link path")),
        Ok(expected_target.clone())
    );
    let dot_dot_path = nested_directory.join("..").join("report.pdf");
    assert_eq!(
        build_viewer_open_target(dot_dot_path.to_str().expect("a UTF-8 path")),
        Ok(expected_target.clone())
    );
    assert_eq!(
        build_viewer_open_target_from_path(&report_path),
        Ok(expected_target)
    );
}

#[cfg(unix)]
#[test]
fn a_non_utf8_folder_is_refused() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let test_directory = tempfile::tempdir().expect("a temporary folder");
    let non_utf8_path = test_directory
        .path()
        .join(OsString::from_vec(b"bad\xff".to_vec()))
        .join("report.pdf");

    let refusal = build_path_names(&non_utf8_path).expect_err("a refusal");
    assert!(refusal.contains("is not valid UTF-8"), "{refusal}");
}

#[cfg(unix)]
#[test]
fn a_local_open_runs_the_host_opener_for_urls_and_files() {
    let test_directory = tempfile::tempdir().expect("a temporary folder");
    let opener_path = test_directory.path().join(if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    });
    std::fs::write(
        &opener_path,
        "#!/bin/sh\nfor argument in \"$@\"; do\n  case \"$argument\" in\n    -u|https://example.com|*/report.pdf) ;;\n    *) exit 7;;\n  esac\ndone\nexit 0\n",
    )
    .expect("the opener script");
    let mut permissions = std::fs::metadata(&opener_path)
        .expect("the opener metadata")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&opener_path, permissions).expect("the opener permissions");
    let path_entries = test_directory.path().as_os_str();

    let outcome = run_local_opener_with_path(
        &[
            ViewerOpenTarget::Url {
                url: "https://example.com".to_string(),
            },
            ViewerOpenTarget::File {
                path_names: vec!["tmp".to_string(), "report.pdf".to_string()],
            },
        ],
        &ViewerOpenOptions::default(),
        Some(path_entries),
    );
    assert!(outcome.is_ok(), "{outcome:?}");
}

#[cfg(unix)]
#[test]
fn a_failing_local_opener_reports_the_tool_failure() {
    let test_directory = tempfile::tempdir().expect("a temporary folder");
    let tool_name = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let opener_path = test_directory.path().join(tool_name);
    std::fs::write(&opener_path, "#!/bin/sh\nexit 3\n").expect("the opener script");
    let mut permissions = std::fs::metadata(&opener_path)
        .expect("the opener metadata")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&opener_path, permissions).expect("the opener permissions");
    let path_entries = test_directory.path().as_os_str();

    let outcome = run_local_opener_with_path(
        &[ViewerOpenTarget::Url {
            url: "https://example.com".to_string(),
        }],
        &ViewerOpenOptions::default(),
        Some(path_entries),
    );
    match outcome {
        Err(CliError::Runtime { detail }) => {
            assert_eq!(detail, format!("{tool_name} failed: exit status: 3"));
        }
        other => panic!("expected a runtime error, got {other:?}"),
    }
}

#[test]
fn refusals_use_the_documented_text() {
    assert_eq!(
        format_viewer_open_refusal(&ViewerOpenRefusal::MissingOpener),
        "the receiving terminal has no program that opens links (xdg-open)"
    );
    assert_eq!(
        format_viewer_open_refusal(&ViewerOpenRefusal::WrongTargetKind),
        "the receiving terminal cannot open a file or a folder; run koshi download to bring a copy"
    );
    assert_eq!(
        format_viewer_open_refusal(&ViewerOpenRefusal::UnsupportedOption {
            option_name: "is_new_instance".to_string(),
        }),
        "the receiving terminal cannot apply the open option is_new_instance"
    );
    assert_eq!(
        format_viewer_open_refusal(&ViewerOpenRefusal::OpenFailed),
        "the receiving terminal could not open the target"
    );
    assert_eq!(
        format_viewer_open_refusal(&ViewerOpenRefusal::InvalidUrl),
        "the receiving terminal opens no such link; a file:// link opens with its path"
    );
    assert_eq!(
        format_viewer_open_refusal(&ViewerOpenRefusal::DeclinedByViewer),
        "the person at the receiving terminal denied the open"
    );
}

#[test]
fn a_file_url_of_this_machine_gives_its_decoded_path() {
    for file_url in [
        "file:///home/user/my%20notes.md",
        "file://localhost/home/user/my%20notes.md",
        "file://desk/home/user/my%20notes.md",
        "file://DESK/home/user/my%20notes.md",
    ] {
        assert_eq!(
            parse_local_file_url_path(file_url, Some("desk")),
            Ok("/home/user/my notes.md".to_string()),
            "{file_url}"
        );
    }
}

#[test]
fn a_file_url_of_another_machine_or_with_no_path_is_refused() {
    assert_eq!(
        parse_local_file_url_path("file://laptop/home/user/notes.md", Some("desk")),
        Err(
            "file://laptop/home/user/notes.md names the machine laptop; koshi open opens files \
             of this machine"
                .to_string()
        )
    );
    assert_eq!(
        parse_local_file_url_path("file://desk", Some("desk")),
        Err("file://desk is not a file URL".to_string())
    );
    assert_eq!(
        parse_local_file_url_path("file:///bad%2", None),
        Err("file:///bad%2 is not a file URL".to_string())
    );
}

#[cfg(unix)]
#[test]
fn a_file_url_target_names_the_file_it_points_at() {
    let target_directory = tempfile::tempdir().expect("a test directory");
    let file_path = target_directory.path().join("my notes.md");
    std::fs::write(&file_path, "notes").expect("the file is written");
    let canonical_file_path = std::fs::canonicalize(&file_path).expect("the file resolves");
    let file_url = format!(
        "file://{}",
        canonical_file_path
            .display()
            .to_string()
            .replace(' ', "%20")
    );

    assert_eq!(
        build_viewer_open_target(&file_url),
        Ok(ViewerOpenTarget::File {
            path_names: build_expected_viewer_path_names(&canonical_file_path),
        })
    );
}

fn build_expected_viewer_path_names(path: &std::path::Path) -> Vec<String> {
    let mut path_names = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::Prefix(prefix) => {
                let prefix_text = prefix.as_os_str().to_string_lossy();
                let drive_text = prefix_text.strip_prefix("\\\\?\\").unwrap_or(&prefix_text);
                if let Some(drive_letter) = drive_text.strip_suffix(':') {
                    path_names.push(drive_letter.to_ascii_uppercase());
                }
            }
            std::path::Component::Normal(name) => {
                path_names.push(name.to_string_lossy().into_owned());
            }
            _ => {}
        }
    }
    path_names
}

#[test]
fn a_file_a_folder_and_a_url_become_viewer_open_targets() {
    let test_root = tempfile::tempdir().expect("a test folder");
    let file_path = test_root.path().join("report.pdf");
    std::fs::write(&file_path, b"report").expect("the file is written");
    let folder_path = test_root.path().join("folder");
    std::fs::create_dir(&folder_path).expect("the folder is made");

    assert_eq!(
        build_viewer_open_target("https://example.com"),
        Ok(ViewerOpenTarget::Url {
            url: "https://example.com".to_string(),
        })
    );
    let canonical_file_path = std::fs::canonicalize(&file_path).expect("canonical file path");
    assert_eq!(
        build_viewer_open_target(file_path.to_str().expect("the path is UTF-8")),
        Ok(ViewerOpenTarget::File {
            path_names: build_expected_viewer_path_names(&canonical_file_path),
        })
    );
    let canonical_folder_path = std::fs::canonicalize(&folder_path).expect("canonical folder path");
    assert_eq!(
        build_viewer_open_target(folder_path.to_str().expect("the path is UTF-8")),
        Ok(ViewerOpenTarget::Folder {
            path_names: build_expected_viewer_path_names(&canonical_folder_path),
        })
    );
}

#[test]
fn a_missing_target_is_not_a_file_or_a_folder() {
    let test_root = tempfile::tempdir().expect("a test folder");
    let missing_path = test_root.path().join("missing");
    let failure_detail =
        build_viewer_open_target(missing_path.to_str().expect("the path is UTF-8"))
            .expect_err("a missing path is refused");
    assert!(
        failure_detail.contains("is not a file or a folder"),
        "{failure_detail}"
    );
}

#[cfg(unix)]
#[test]
fn a_socket_target_is_not_a_file_or_a_folder() {
    let test_root = tempfile::tempdir().expect("a test folder");
    let socket_path = test_root.path().join("app.sock");
    let _socket = std::os::unix::net::UnixListener::bind(&socket_path).expect("the socket binds");
    let failure_detail = build_viewer_open_target(socket_path.to_str().expect("the path is UTF-8"))
        .expect_err("a socket is refused");
    assert_eq!(
        failure_detail,
        format!("{} is not a file or a folder", socket_path.display())
    );
}

#[cfg(windows)]
#[test]
fn a_windows_path_with_a_prefix_other_than_a_drive_name_is_refused() {
    let path = Path::new("\\\\server\\share\\report.pdf");
    assert_eq!(
        build_path_names(path),
        Err(format!("{} has an unsupported path prefix", path.display()))
    );
}
