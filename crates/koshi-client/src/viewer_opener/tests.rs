//! Tests for opening viewer targets on this terminal.

use super::*;
#[cfg(unix)]
use crate::attach::tests::build_test_server_handle;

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
            &[],
            Some(temporary_directory.path().as_os_str()),
            &|_| Err(ViewerOpenRefusal::SessionFolderUnavailable),
        ),
        ViewerOpenAttempt::Finished(refused_outcome(&target, ViewerOpenRefusal::MissingOpener))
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
            &[],
            Some(temporary_directory.path().as_os_str()),
            &|_| Err(ViewerOpenRefusal::SessionFolderUnavailable),
        ),
        ViewerOpenAttempt::Finished(refused_outcome(
            &failing_target,
            ViewerOpenRefusal::OpenFailed
        ))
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
    let mount_path = temporary_directory
        .path()
        .canonicalize()
        .expect("the mount path")
        .join("laptop");
    std::fs::create_dir_all(mount_path.join("home/user/documents")).expect("the folder");
    std::fs::write(mount_path.join("home/user/report.pdf"), "").expect("the file");
    let resolution_count = std::cell::Cell::new(0);
    let outcome = open_on_viewer_with_path(
        &[file_target.clone(), folder_target.clone()],
        &ViewerOpenOptions::default(),
        Some(&build_test_server_handle("host:7654")),
        &[],
        Some(temporary_directory.path().as_os_str()),
        &|saved_server_handle| {
            assert_eq!(saved_server_handle.refresh_server_reference(), "host:7654");
            resolution_count.set(resolution_count.get() + 1);
            Ok(mount_path.clone())
        },
    );

    assert_eq!(
        outcome,
        ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened)
    );
    assert_eq!(resolution_count.get(), 1);
    let recorded_arguments =
        std::fs::read_to_string(&record_path).expect("the opener arguments are recorded");
    assert_eq!(
        recorded_arguments,
        format!(
            "{}\n{}\n",
            mount_path.join("home/user/report.pdf").display(),
            mount_path.join("home/user/documents").display()
        )
    );
}

#[cfg(unix)]
#[test]
fn a_file_target_with_no_saved_server_is_refused_as_session_folder_unavailable() {
    let temporary_directory = tempfile::tempdir().expect("a test directory");
    let record_path = install_fake_opener(&temporary_directory);
    let (_, target) = write_target(&temporary_directory, "report.pdf", 0o644);

    assert_eq!(
        open_on_viewer_with_path(
            std::slice::from_ref(&target),
            &ViewerOpenOptions::default(),
            None,
            &[],
            Some(temporary_directory.path().as_os_str()),
            &|_| Ok(PathBuf::from("/")),
        ),
        ViewerOpenAttempt::Finished(refused_outcome(
            &target,
            ViewerOpenRefusal::SessionFolderUnavailable
        ))
    );
    assert!(!record_path.exists());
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
            Some(&build_test_server_handle("host:7654")),
            &[],
            None,
            &|saved_server_handle| {
                assert_eq!(saved_server_handle.refresh_server_reference(), "host:7654");
                Err(ViewerOpenRefusal::SessionFolderUnavailable)
            },
        ),
        ViewerOpenAttempt::Finished(refused_outcome(
            &target,
            ViewerOpenRefusal::SessionFolderUnavailable
        ))
    );
}

/// A URL target of `url`.
fn build_url_target(url: &str) -> ViewerOpenTarget {
    ViewerOpenTarget::Url {
        url: url.to_string(),
    }
}

/// A file target of `/home/user/<file_name>`.
fn build_file_target(file_name: &str) -> ViewerOpenTarget {
    ViewerOpenTarget::File {
        path_names: vec![
            "home".to_string(),
            "user".to_string(),
            file_name.to_string(),
        ],
    }
}

/// The pane whose label reads `pane …a1b2`.
fn build_asking_pane_id() -> PaneId {
    PaneId::from_uuid(uuid::Uuid::from_u128(0xa1b2))
}

/// The plan for `targets` with `options` from a pane on `desk`, for a viewer
/// that trusts `open_url_schemes`, forwards port 3000 and opened nothing
/// lately.
fn plan_open(
    targets: &[ViewerOpenTarget],
    options: &ViewerOpenOptions,
    open_url_schemes: &[String],
) -> Result<ViewerOpenPlan, ViewerOpenOutcome> {
    build_viewer_open_plan(
        &ViewerOpenSituation {
            pane_id: build_asking_pane_id(),
            server_reference: Some("desk"),
            open_url_schemes,
            is_port_forwarded: &|port| port == 3000,
            recent_open_count: 0,
            clicked_target: None,
        },
        targets,
        options,
    )
}

#[test]
fn a_port_that_is_forwarded_already_asks_nothing() {
    assert_eq!(
        plan_open(
            &[build_url_target("http://localhost:3000/")],
            &ViewerOpenOptions::default(),
            &[],
        ),
        Ok(ViewerOpenPlan {
            open_question: None,
            unforwarded_ports: Vec::new(),
        })
    );
    assert_eq!(
        plan_open(
            &[
                build_url_target("http://localhost:3000/"),
                build_url_target("http://localhost:5173/"),
            ],
            &ViewerOpenOptions::default(),
            &[],
        ),
        Ok(ViewerOpenPlan {
            open_question: Some(ViewerOpenQuestion {
                question_text: "pane …a1b2 on desk asks to open http://localhost:3000/, \
                                http://localhost:5173/ and forward localhost port 5173 on this \
                                machine"
                    .to_string(),
                ask_reason: ViewerOpenAskReason::UnforwardedPorts,
            }),
            unforwarded_ports: vec![5173],
        })
    );
}

#[test]
fn a_misleading_url_asks_and_offers_no_always() {
    for (url, shown_text) in [
        ("javascript:alert(1)", "javascript:alert(1)"),
        (
            "https://user:pw@evil.test@good.test/",
            "https://user:pw@evil.test@good.test/ (host good.test)",
        ),
        ("zoommtg://join\u{202e}?id=1", "zoommtg://join<U+202E>?id=1"),
    ] {
        assert_eq!(
            plan_open(
                &[build_url_target(url)],
                &ViewerOpenOptions::default(),
                &["javascript".to_string()],
            ),
            Ok(ViewerOpenPlan {
                open_question: Some(ViewerOpenQuestion {
                    question_text: format!("pane …a1b2 on desk asks to open {shown_text}"),
                    ask_reason: ViewerOpenAskReason::Other,
                }),
                unforwarded_ports: Vec::new(),
            }),
            "{url}"
        );
    }
}

#[test]
fn the_sixth_target_in_ten_seconds_asks_with_no_always() {
    let plan_after = |recent_open_count: usize, targets: &[ViewerOpenTarget]| {
        build_viewer_open_plan(
            &ViewerOpenSituation {
                pane_id: build_asking_pane_id(),
                server_reference: None,
                open_url_schemes: &[],
                is_port_forwarded: &|_| false,
                recent_open_count,
                clicked_target: None,
            },
            targets,
            &ViewerOpenOptions::default(),
        )
        .expect("the plan refuses nothing")
        .open_question
    };
    let page = build_url_target("https://example.com");

    assert_eq!(plan_after(4, std::slice::from_ref(&page)), None);
    assert_eq!(
        plan_after(5, &[page]),
        Some(ViewerOpenQuestion {
            question_text: "pane …a1b2 asks to open https://example.com. That makes more than 5 \
                            in 10 seconds"
                .to_string(),
            ask_reason: ViewerOpenAskReason::Other,
        })
    );
    assert_eq!(
        plan_after(5, &[build_url_target("zoommtg://join?id=1")]),
        Some(ViewerOpenQuestion {
            question_text: "pane …a1b2 asks to open zoommtg://join?id=1. That makes more than 5 \
                            in 10 seconds"
                .to_string(),
            ask_reason: ViewerOpenAskReason::Other,
        })
    );
}

#[test]
fn http_and_https_urls_open_with_no_question() {
    assert_eq!(
        plan_open(
            &[
                build_url_target("https://example.com"),
                build_url_target("HTTP://example.com/a")
            ],
            &ViewerOpenOptions::default(),
            &[],
        ),
        Ok(ViewerOpenPlan {
            open_question: None,
            unforwarded_ports: Vec::new(),
        })
    );
}

#[test]
fn a_loopback_url_and_a_loopback_redirect_uri_name_their_ports() {
    assert_eq!(
        plan_open(&[
                build_url_target(
                    "https://github.com/login?redirect_uri=http%3A%2F%2F127.0.0.1%3A8080%2Fcb&x=1"
                ),
                build_url_target("http://localhost:5173/app"),
                build_url_target("http://[::1]:8080/again"),
            ],
            &ViewerOpenOptions::default(),
            &[],
        ),
        Ok(ViewerOpenPlan {
            open_question: Some(ViewerOpenQuestion {
                question_text: "pane …a1b2 on desk asks to open https://github.com/login?redirect_uri=http%3A%2F%2F127.0.0.1%3A8080%2Fcb&x=1, http://localhost:5173/app, http://[::1]:8080/again and forward localhost ports 5173, 8080 on this machine".to_string(),
                ask_reason: ViewerOpenAskReason::UnforwardedPorts,
            }),
            unforwarded_ports: vec![5173, 8080],
        })
    );
}

#[test]
fn a_trusted_scheme_opens_with_no_question() {
    assert_eq!(
        plan_open(
            &[build_url_target("ZoomMtg://join?id=1")],
            &ViewerOpenOptions::default(),
            &["zoommtg".to_string()],
        ),
        Ok(ViewerOpenPlan {
            open_question: None,
            unforwarded_ports: Vec::new(),
        })
    );
}

#[test]
fn an_untrusted_scheme_asks_and_offers_to_trust_it() {
    assert_eq!(
        plan_open(&[
                build_url_target("https://example.com"),
                build_url_target("zoommtg://join?id=1"),
                build_url_target("ZOOMMTG://join?id=2"),
            ],
            &ViewerOpenOptions::default(),
            &["vscode".to_string()],
        ),
        Ok(ViewerOpenPlan {
            open_question: Some(ViewerOpenQuestion {
                question_text: "pane …a1b2 on desk asks to open https://example.com, zoommtg://join?id=1, ZOOMMTG://join?id=2".to_string(),
                ask_reason: ViewerOpenAskReason::UntrustedUrlScheme("zoommtg".to_string()),
            }),
            unforwarded_ports: Vec::new(),
        })
    );
}

#[test]
fn two_untrusted_schemes_ask_with_no_offer_to_trust() {
    assert_eq!(
        plan_open(
            &[
                build_url_target("zoommtg://join?id=1"),
                build_url_target("vscode://file/x"),
            ],
            &ViewerOpenOptions::default(),
            &[],
        ),
        Ok(ViewerOpenPlan {
            open_question: Some(ViewerOpenQuestion {
                question_text:
                    "pane …a1b2 on desk asks to open zoommtg://join?id=1, vscode://file/x"
                        .to_string(),
                ask_reason: ViewerOpenAskReason::Other,
            }),
            unforwarded_ports: Vec::new(),
        })
    );
}

#[cfg(target_os = "macos")]
#[test]
fn a_file_with_an_application_asks_and_names_the_application() {
    assert_eq!(
        plan_open(&[build_file_target("run.sh"), build_url_target("zoommtg://x")],
            &ViewerOpenOptions {
                application_name: Some("Terminal".to_string()),
                ..ViewerOpenOptions::default()
            },
            &[],
        ),
        Ok(ViewerOpenPlan {
            open_question: Some(ViewerOpenQuestion {
                question_text: "pane …a1b2 on desk asks to open desk's file /home/user/run.sh, zoommtg://x in Terminal"
                    .to_string(),
                ask_reason: ViewerOpenAskReason::Other,
            }),
            unforwarded_ports: Vec::new(),
        })
    );
}

#[cfg(not(windows))]
#[test]
fn a_file_or_a_folder_always_asks() {
    let folder_target = ViewerOpenTarget::Folder {
        path_names: vec!["home".to_string(), "user".to_string()],
    };
    for (target, question_text) in [
        (
            build_file_target("report.pdf"),
            "pane …a1b2 on desk asks to open desk's file /home/user/report.pdf",
        ),
        (
            folder_target,
            "pane …a1b2 on desk asks to open desk's folder /home/user",
        ),
    ] {
        assert_eq!(
            plan_open(&[target], &ViewerOpenOptions::default(), &[]),
            Ok(ViewerOpenPlan {
                open_question: Some(ViewerOpenQuestion {
                    question_text: question_text.to_string(),
                    ask_reason: ViewerOpenAskReason::Other,
                }),
                unforwarded_ports: Vec::new(),
            })
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn an_https_url_with_an_application_asks() {
    assert_eq!(
        plan_open(&[build_url_target("https://example.com")],
            &ViewerOpenOptions {
                application_name: Some("Script\u{1b}[2J Editor".to_string()),
                ..ViewerOpenOptions::default()
            },
            &[],
        ),
        Ok(ViewerOpenPlan {
            open_question: Some(ViewerOpenQuestion {
                question_text: "pane …a1b2 on desk asks to open https://example.com in Script<U+001B>[2J Editor"
                    .to_string(),
                ask_reason: ViewerOpenAskReason::Other,
            }),
            unforwarded_ports: Vec::new(),
        })
    );
}

#[test]
fn a_text_with_no_scheme_and_a_file_url_are_refused_before_anything_opens() {
    for url in [
        "C:\\Windows\\System32\\cmd.exe",
        "calc.exe",
        "\\\\host\\share\\run.exe",
        "file:///System/Applications/Calculator.app",
        "FILE:///bin/sh",
    ] {
        let target = build_url_target(url);
        assert_eq!(
            plan_open(
                &[build_url_target("https://example.com"), target.clone()],
                &ViewerOpenOptions::default(),
                &["file".to_string()],
            ),
            Err(refused_outcome(&target, ViewerOpenRefusal::InvalidUrl)),
            "{url}"
        );
    }
}

#[cfg(windows)]
#[test]
fn a_windows_viewer_refuses_a_file_or_folder_target() {
    let file_target = build_file_target("report.pdf");
    assert_eq!(
        plan_open(
            &[build_url_target("https://example.com"), file_target.clone()],
            &ViewerOpenOptions::default(),
            &[],
        ),
        Err(refused_outcome(
            &file_target,
            ViewerOpenRefusal::WrongTargetKind
        ))
    );
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn options_this_platform_cannot_apply_are_refused() {
    let url_target = build_url_target("https://example.com");
    let options = [
        (
            ViewerOpenOptions {
                application_name: Some("Preview".to_string()),
                ..ViewerOpenOptions::default()
            },
            "application_name",
        ),
        (
            ViewerOpenOptions {
                is_new_instance: true,
                ..ViewerOpenOptions::default()
            },
            "is_new_instance",
        ),
        (
            ViewerOpenOptions {
                is_in_background: true,
                ..ViewerOpenOptions::default()
            },
            "is_in_background",
        ),
    ];
    for (open_options, option_name) in options {
        assert_eq!(
            plan_open(std::slice::from_ref(&url_target), &open_options, &[]),
            Err(refused_outcome(
                &url_target,
                ViewerOpenRefusal::UnsupportedOption {
                    option_name: option_name.to_string(),
                },
            )),
            "{option_name}"
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_open_options_are_refused() {
    let url_target = build_url_target("https://example.com");
    let options = [
        (
            ViewerOpenOptions {
                application_name: Some("Preview".to_string()),
                ..ViewerOpenOptions::default()
            },
            "application_name",
        ),
        (
            ViewerOpenOptions {
                is_revealed: true,
                ..ViewerOpenOptions::default()
            },
            "is_revealed",
        ),
        (
            ViewerOpenOptions {
                is_new_instance: true,
                ..ViewerOpenOptions::default()
            },
            "is_new_instance",
        ),
        (
            ViewerOpenOptions {
                is_in_background: true,
                ..ViewerOpenOptions::default()
            },
            "is_in_background",
        ),
    ];
    for (open_options, option_name) in options {
        assert_eq!(
            plan_open(std::slice::from_ref(&url_target), &open_options, &[]),
            Err(refused_outcome(
                &url_target,
                ViewerOpenRefusal::UnsupportedOption {
                    option_name: option_name.to_string(),
                },
            )),
            "{option_name}"
        );
    }
}

/// The question, or `None`, for a clicked `path_names` file of the server
/// that `facts` names.
#[cfg(unix)]
fn find_clicked_question(path_names: &[&str], facts: &ClickedTargetFacts) -> Option<String> {
    let target = ViewerOpenTarget::File {
        path_names: path_names.iter().map(ToString::to_string).collect(),
    };
    build_viewer_open_plan(
        &ViewerOpenSituation {
            pane_id: build_asking_pane_id(),
            server_reference: Some(&facts.server_reference),
            open_url_schemes: &[],
            is_port_forwarded: &|_| false,
            recent_open_count: 0,
            clicked_target: Some(facts),
        },
        std::slice::from_ref(&target),
        &ViewerOpenOptions::default(),
    )
    .expect("the file is not refused")
    .open_question
    .map(|open_question| open_question.question_text)
}

#[cfg(unix)]
#[test]
fn the_plan_asks_about_a_clicked_file_only_for_what_the_screen_and_the_name_show() {
    let facts = ClickedTargetFacts {
        server_reference: "desk".to_string(),
        is_named_on_screen: true,
        session_path: None,
        session_os_family: OsFamily::Posix,
    };
    for file_name in ["setup.command", "notes.md"] {
        assert_eq!(
            find_clicked_question(&["home", file_name], &facts),
            None,
            "{file_name}"
        );
    }
    // A hidden character in a folder's name asks.
    assert_eq!(
        find_clicked_question(&["a\u{202E}b", "notes.md"], &facts),
        Some("Open notes.md of desk? Its path holds a hidden character.".to_string())
    );
}

/// The file `file_name` with `mode` in `temporary_directory`, and the target
/// that names it.
#[cfg(unix)]
fn write_target(
    temporary_directory: &tempfile::TempDir,
    file_name: &str,
    mode: u32,
) -> (PathBuf, ViewerOpenTarget) {
    use std::os::unix::fs::PermissionsExt as _;

    let folder = temporary_directory
        .path()
        .canonicalize()
        .expect("the test directory");
    let file_path = folder.join(file_name);
    std::fs::write(&file_path, "").expect("the file is written");
    std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(mode))
        .expect("the mode is set");
    let target = build_target_of(&file_path);
    (file_path, target)
}

/// The file target that names `file_path` of this machine.
#[cfg(unix)]
fn build_target_of(file_path: &Path) -> ViewerOpenTarget {
    ViewerOpenTarget::File {
        path_names: file_path
            .components()
            .skip(1)
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect(),
    }
}

/// The folder `mount` of `temporary_directory`, which plays the mounted
/// session folder of the server.
#[cfg(unix)]
fn build_session_folder_path(temporary_directory: &tempfile::TempDir) -> PathBuf {
    temporary_directory
        .path()
        .canonicalize()
        .expect("the test directory")
        .join("mount")
}

/// A link named `link_name` to `file_path` in the session folder of
/// `temporary_directory`, and the target that names the link.
#[cfg(unix)]
fn link_into_session_folder(
    temporary_directory: &tempfile::TempDir,
    link_name: &str,
    file_path: &Path,
) -> ViewerOpenTarget {
    let session_folder_path = build_session_folder_path(temporary_directory);
    std::fs::create_dir_all(&session_folder_path).expect("the session folder");
    let link_path = session_folder_path.join(link_name);
    let _ = std::fs::remove_file(&link_path);
    std::os::unix::fs::symlink(file_path, &link_path).expect("the link");
    ViewerOpenTarget::File {
        path_names: vec![link_name.to_string()],
    }
}

/// Open `targets` of the session folder of `temporary_directory` with the fake
/// opener there.
#[cfg(unix)]
fn open_in_session_folder(
    temporary_directory: &tempfile::TempDir,
    targets: &[ViewerOpenTarget],
    approved_program_paths: &[PathBuf],
) -> ViewerOpenAttempt {
    let session_folder_path = build_session_folder_path(temporary_directory);
    std::fs::create_dir_all(&session_folder_path).expect("the session folder");
    open_on_viewer_with_path(
        targets,
        &ViewerOpenOptions::default(),
        Some(&build_test_server_handle("host:7654")),
        approved_program_paths,
        Some(temporary_directory.path().as_os_str()),
        &|_| Ok(session_folder_path.clone()),
    )
}

#[cfg(unix)]
fn needs_consent(target: &ViewerOpenTarget, real_path: &Path) -> ViewerOpenAttempt {
    ViewerOpenAttempt::NeedsProgramConsent(vec![ProgramTarget {
        target: target.clone(),
        real_path: real_path.to_path_buf(),
    }])
}

#[cfg(unix)]
#[test]
fn a_program_opens_nothing_until_its_real_path_is_approved() {
    let temporary_directory = tempfile::tempdir().expect("a test directory");
    let record_path = install_fake_opener(&temporary_directory);
    for (file_name, mode) in [
        ("run", 0o700),
        ("notes.md", 0o611),
        ("setup.command", 0o644),
        ("Notes.APP", 0o644),
        ("x.desktop", 0o644),
        ("tool.exe", 0o644),
        ("profile.mobileconfig", 0o644),
        ("disk.iso", 0o644),
        ("screen.saver", 0o644),
        ("app.msix", 0o644),
        ("package.deb", 0o644),
    ] {
        let (file_path, _) = write_target(&temporary_directory, file_name, mode);
        let target = link_into_session_folder(&temporary_directory, file_name, &file_path);
        let (document_path, _) = write_target(&temporary_directory, "read-me.txt", 0o644);
        let document_target =
            link_into_session_folder(&temporary_directory, "read-me.txt", &document_path);
        let targets = [document_target, target.clone()];

        assert_eq!(
            open_in_session_folder(&temporary_directory, &targets, &[]),
            needs_consent(&target, &file_path),
            "{file_name}"
        );
        assert!(!record_path.exists(), "{file_name}");

        assert_eq!(
            open_in_session_folder(
                &temporary_directory,
                &targets,
                std::slice::from_ref(&file_path)
            ),
            ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened)
        );
        assert_eq!(
            std::fs::read_to_string(&record_path).expect("the opener ran"),
            format!("{}\n{}\n", document_path.display(), file_path.display())
        );
        std::fs::remove_file(&record_path).expect("the record is removed");
    }
}

#[cfg(unix)]
#[test]
fn a_document_opens_with_no_approval() {
    let temporary_directory = tempfile::tempdir().expect("a test directory");
    install_fake_opener(&temporary_directory);
    for file_name in [
        "notes.md",
        "main.rs",
        "report.pdf",
        "Makefile",
        "app",
        "run.sh",
    ] {
        let (file_path, _) = write_target(&temporary_directory, file_name, 0o644);
        let target = link_into_session_folder(&temporary_directory, file_name, &file_path);
        assert_eq!(
            open_in_session_folder(&temporary_directory, &[target], &[]),
            ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened),
            "{file_name}"
        );
    }
}

/// A link is read as what it leads to, and an approval names that path only.
#[cfg(unix)]
#[test]
fn a_link_to_a_program_needs_an_approval_of_the_program() {
    let temporary_directory = tempfile::tempdir().expect("a test directory");
    let record_path = install_fake_opener(&temporary_directory);
    let (run_path, _) = write_target(&temporary_directory, "run", 0o755);
    let (command_path, _) = write_target(&temporary_directory, "setup.command", 0o644);
    for program_path in [&run_path, &command_path] {
        let target = link_into_session_folder(&temporary_directory, "notes.txt", program_path);
        assert_eq!(
            open_in_session_folder(&temporary_directory, std::slice::from_ref(&target), &[]),
            needs_consent(&target, program_path)
        );
    }
    let target = link_into_session_folder(&temporary_directory, "notes.txt", &command_path);
    assert_eq!(
        open_in_session_folder(
            &temporary_directory,
            std::slice::from_ref(&target),
            std::slice::from_ref(&run_path)
        ),
        needs_consent(&target, &command_path)
    );
    assert!(!record_path.exists());
}

#[cfg(unix)]
#[test]
fn a_file_that_becomes_a_program_needs_an_approval() {
    use std::os::unix::fs::PermissionsExt as _;

    let temporary_directory = tempfile::tempdir().expect("a test directory");
    install_fake_opener(&temporary_directory);
    let (file_path, _) = write_target(&temporary_directory, "notes", 0o644);
    let target = link_into_session_folder(&temporary_directory, "notes", &file_path);
    assert_eq!(
        open_in_session_folder(&temporary_directory, std::slice::from_ref(&target), &[]),
        ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened)
    );

    std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o755))
        .expect("the mode is set");

    assert_eq!(
        open_in_session_folder(&temporary_directory, std::slice::from_ref(&target), &[]),
        needs_consent(&target, &file_path)
    );
}

#[cfg(unix)]
#[test]
fn a_target_that_cannot_be_read_is_refused_and_does_not_open() {
    let temporary_directory = tempfile::tempdir().expect("a test directory");
    let record_path = install_fake_opener(&temporary_directory);
    let session_folder_path = build_session_folder_path(&temporary_directory);
    let loop_path = session_folder_path.join("loop");
    let loop_target = link_into_session_folder(&temporary_directory, "loop", &loop_path);
    let gone_target = ViewerOpenTarget::File {
        path_names: vec!["gone".to_string()],
    };
    for target in [loop_target, gone_target] {
        assert_eq!(
            open_in_session_folder(&temporary_directory, std::slice::from_ref(&target), &[]),
            ViewerOpenAttempt::Finished(refused_outcome(&target, ViewerOpenRefusal::OpenFailed))
        );
    }
    assert!(!record_path.exists());
}

/// A revealed file is shown in its folder and does not run.
#[cfg(unix)]
#[test]
fn a_revealed_program_needs_no_approval() {
    let temporary_directory = tempfile::tempdir().expect("a test directory");
    install_fake_opener(&temporary_directory);
    let (run_path, _) = write_target(&temporary_directory, "run", 0o755);
    let target = link_into_session_folder(&temporary_directory, "run", &run_path);
    let session_folder_path = build_session_folder_path(&temporary_directory);
    let attempt = open_on_viewer_with_path(
        std::slice::from_ref(&target),
        &ViewerOpenOptions {
            is_revealed: true,
            ..ViewerOpenOptions::default()
        },
        Some(&build_test_server_handle("host:7654")),
        &[],
        Some(temporary_directory.path().as_os_str()),
        &|_| Ok(session_folder_path.clone()),
    );
    assert_eq!(
        attempt,
        ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened)
    );
}

/// The session folder runs no program, so only a name asks there, and a link
/// that leaves the folder is read as a file of this machine.
#[cfg(unix)]
#[test]
fn an_execute_bit_in_the_session_folder_does_not_count() {
    let temporary_directory = tempfile::tempdir().expect("a test directory");
    install_fake_opener(&temporary_directory);
    let folder = temporary_directory
        .path()
        .canonicalize()
        .expect("the test directory");
    let mount_path = folder.join("mount");
    std::fs::create_dir(&mount_path).expect("the mount path");
    let (run_path, _) = write_target(&temporary_directory, "run", 0o755);
    std::fs::copy(&run_path, mount_path.join("run")).expect("the file in the folder");
    std::fs::write(mount_path.join("setup.command"), "").expect("the file in the folder");
    std::os::unix::fs::symlink(&run_path, mount_path.join("notes.txt")).expect("the link");
    let target_of = |file_name: &str| ViewerOpenTarget::File {
        path_names: vec![file_name.to_string()],
    };
    let open_remote = |file_name: &str| {
        open_on_viewer_with_path(
            &[target_of(file_name)],
            &ViewerOpenOptions::default(),
            Some(&build_test_server_handle("host:7654")),
            &[],
            Some(temporary_directory.path().as_os_str()),
            &|_| Ok(mount_path.clone()),
        )
    };

    assert_eq!(
        open_remote("run"),
        ViewerOpenAttempt::Finished(ViewerOpenOutcome::Opened)
    );
    assert_eq!(
        open_remote("setup.command"),
        needs_consent(
            &target_of("setup.command"),
            &mount_path.join("setup.command")
        )
    );
    assert_eq!(
        open_remote("notes.txt"),
        needs_consent(&target_of("notes.txt"), &run_path)
    );
}

#[test]
fn a_program_question_names_the_server_the_session_path_and_where_a_link_leads() {
    let target = ViewerOpenTarget::File {
        path_names: vec!["home".to_string(), "user".to_string(), "run".to_string()],
    };
    let program = |real_path: &str| ProgramTarget {
        target: target.clone(),
        real_path: PathBuf::from(real_path),
    };
    let facts = ClickedTargetFacts {
        server_reference: "desk".to_string(),
        is_named_on_screen: true,
        session_path: Some("/home/user/run".to_string()),
        session_os_family: OsFamily::Posix,
    };
    assert_eq!(
        format_program_question_text(
            build_asking_pane_id(),
            Some("desk"),
            Some(&facts),
            &[program("/home/user/koshi/desk/home/user/run")],
        ),
        "Open run of desk? Opening it can run a program. The file is /home/user/run"
    );
    assert_eq!(
        format_program_question_text(
            build_asking_pane_id(),
            Some("desk"),
            None,
            &[program("/home/user/koshi/desk/home/user/setup.command")],
        ),
        "pane …a1b2 on desk asks to open desk's file /home/user/run. Opening it can run a \
         program. It leads to /home/user/koshi/desk/home/user/setup.command"
    );
}

#[test]
fn a_clicked_address_takes_the_checks_of_an_address_a_pane_opens() {
    let plan_for = |url: &str, is_named_on_screen: bool| {
        let facts = ClickedTargetFacts {
            server_reference: "desk".to_string(),
            is_named_on_screen,
            session_path: None,
            session_os_family: OsFamily::Posix,
        };
        build_viewer_open_plan(
            &ViewerOpenSituation {
                pane_id: build_asking_pane_id(),
                server_reference: Some("desk"),
                open_url_schemes: &[],
                is_port_forwarded: &|_| false,
                recent_open_count: 0,
                clicked_target: Some(&facts),
            },
            &[ViewerOpenTarget::Url {
                url: url.to_string(),
            }],
            &ViewerOpenOptions::default(),
        )
        .map(|viewer_open_plan| {
            viewer_open_plan
                .open_question
                .map(|open_question| open_question.question_text)
        })
    };
    assert_eq!(plan_for("https://good.test/a", true), Ok(None));
    assert_eq!(
        plan_for("https://good.test/a", false),
        Ok(Some(
            "Open https://good.test/a? The text you clicked may name another address.".to_string()
        ))
    );
    assert_eq!(
        plan_for("http://localhost:5173/", true),
        Ok(Some(
            "Open http://localhost:5173/? This forwards localhost port 5173 on this machine."
                .to_string()
        ))
    );
    assert!(plan_for("file:///etc/passwd", true).is_err());
}
