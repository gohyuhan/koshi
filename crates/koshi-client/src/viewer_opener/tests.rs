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
        Some(&build_test_server_handle("host:7654")),
        Some(temporary_directory.path().as_os_str()),
        &|saved_server_handle| {
            assert_eq!(saved_server_handle.refresh_server_reference(), "host:7654");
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
fn a_remote_file_target_without_a_saved_server_is_refused_as_session_folder_unavailable() {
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
            Some(&build_test_server_handle("host:7654")),
            None,
            &|saved_server_handle| {
                assert_eq!(saved_server_handle.refresh_server_reference(), "host:7654");
                Err(ViewerOpenRefusal::SessionFolderUnavailable)
            },
        ),
        refused_outcome(&target, ViewerOpenRefusal::SessionFolderUnavailable)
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
                trusted_url_scheme: None,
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
                    trusted_url_scheme: None,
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
            trusted_url_scheme: None,
        })
    );
    assert_eq!(
        plan_after(5, &[build_url_target("zoommtg://join?id=1")]),
        Some(ViewerOpenQuestion {
            question_text: "pane …a1b2 asks to open zoommtg://join?id=1. That makes more than 5 \
                            in 10 seconds"
                .to_string(),
            trusted_url_scheme: None,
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
                trusted_url_scheme: None,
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
                trusted_url_scheme: Some("zoommtg".to_string()),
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
                trusted_url_scheme: None,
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
                trusted_url_scheme: None,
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
                    trusted_url_scheme: None,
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
                trusted_url_scheme: None,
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
