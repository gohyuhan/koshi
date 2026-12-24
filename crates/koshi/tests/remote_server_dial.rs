//! `--remote <server>` on the commands that reach another machine.
//!
//! Each test starts the real `koshi` binary under a temporary home directory
//! against a TLS server that the test runs on a loopback port, or against a
//! loopback address that no test dials. No connection leaves this machine.
//! A server this machine has not saved, a secret where a server goes, and a
//! session that names a folder of this machine's shared directory are each
//! refused before any dial.

mod common;

use std::io::Write;
use std::process::Stdio;

use common::{
    build_koshi_command_under_home, build_saved_server, build_short_test_directory,
    list_saved_server_records, spawn_scripted_remote_server, spawn_stand_in_remote_server,
    write_saved_server_store,
};
use koshi_core::command::CliExitCode;
use koshi_core::ids::SessionId;
use koshi_ipc::remote_servers::SavedServer;
use koshi_ipc::remote_wire::{
    RemoteServerFrame, RemoteSessionRow, REMOTE_PROTOCOL_VERSION, REMOTE_REFUSED,
};

/// The answers of a server that admits the secret and lists `session_rows`.
fn build_listing_answer_frames(session_rows: Vec<RemoteSessionRow>) -> Vec<RemoteServerFrame> {
    vec![
        RemoteServerFrame::Welcome {
            remote_protocol_version: REMOTE_PROTOCOL_VERSION,
        },
        RemoteServerFrame::Sessions { session_rows },
    ]
}

#[test]
fn a_server_that_is_not_saved_is_refused_by_every_remote_command_with_the_way_to_save_it() {
    for command_arguments in [&["join"][..], &["list-sessions"][..], &["new-pane"][..]] {
        for (server_reference, expected_stderr) in [
            (
                "192.0.2.20:7654",
                "koshi: invalid arguments: 192.0.2.20:7654 is not saved; run `koshi invite` on that \
                 machine, then `koshi join --invite` on this one\n",
            ),
            (
                "work",
                "koshi: invalid arguments: no saved server is named work; run `koshi remote list`\n",
            ),
        ] {
            let home_directory = build_short_test_directory();

            let refused_output = build_koshi_command_under_home(home_directory.path())
                .args(command_arguments)
                .args(["--remote", server_reference])
                .output()
                .expect("the koshi binary runs");

            assert_eq!(
                String::from_utf8_lossy(&refused_output.stderr),
                expected_stderr,
                "{command_arguments:?}"
            );
            assert_eq!(String::from_utf8_lossy(&refused_output.stdout), "");
            assert_eq!(
                refused_output.status.code(),
                Some(CliExitCode::UsageOrConfig.get_exit_code()),
                "{command_arguments:?}"
            );
            assert_eq!(list_saved_server_records(home_directory.path()), Vec::new());
        }
    }
}

#[test]
fn an_action_verb_reaches_a_saved_server_by_its_address() {
    // The stand-in server lists no session: `new-pane` finds no session to
    // open a pane in.
    let (server_address, certificate_fingerprint) =
        spawn_stand_in_remote_server(build_listing_answer_frames(Vec::new()));
    let home_directory = build_short_test_directory();
    write_saved_server_store(
        home_directory.path(),
        vec![build_saved_server(
            "work",
            server_address.clone(),
            Some(certificate_fingerprint),
        )],
    );

    let verb_output = build_koshi_command_under_home(home_directory.path())
        .args(["new-pane", "--remote", &server_address])
        .output()
        .expect("the koshi binary runs");

    assert_eq!(
        String::from_utf8_lossy(&verb_output.stderr),
        "koshi: no koshi session is running\n"
    );
    assert_eq!(String::from_utf8_lossy(&verb_output.stdout), "");
    assert_eq!(
        verb_output.status.code(),
        Some(CliExitCode::SessionNotFound.get_exit_code())
    );
}

#[test]
fn a_secret_where_a_saved_server_goes_is_refused_before_any_dial_and_not_printed() {
    let secret_text = "f00d".repeat(16);
    let padded_secret_text = format!(" {secret_text}");
    // Nothing listens on this address: a dial would end in a refusal of its
    // own.
    let saved_server_address = "127.0.0.1:1".to_string();
    let saved_certificate_fingerprint = "0".repeat(64);
    let secret_shaped_server_stderr = "koshi: invalid arguments: no saved server is named by \
                                       the 64 hex characters given, the shape of a secret, and \
                                       a secret is never given here; run `koshi remote list`\n";
    let refused_argument_cases: [(Vec<&str>, &str); 4] = [
        (
            vec!["join", "--remote", &secret_text],
            secret_shaped_server_stderr,
        ),
        (
            vec!["list-sessions", "--remote", &padded_secret_text],
            secret_shaped_server_stderr,
        ),
        (
            vec!["remote", "edit", &secret_text],
            secret_shaped_server_stderr,
        ),
        (
            vec!["remote", "forget", &secret_text],
            secret_shaped_server_stderr,
        ),
    ];

    for (command_arguments, expected_stderr) in refused_argument_cases {
        let home_directory = build_short_test_directory();
        write_saved_server_store(
            home_directory.path(),
            vec![build_saved_server(
                "work",
                saved_server_address.clone(),
                Some(saved_certificate_fingerprint.clone()),
            )],
        );

        let refused_output = build_koshi_command_under_home(home_directory.path())
            .args(&command_arguments)
            .output()
            .expect("the koshi binary runs");

        let refused_stderr = String::from_utf8_lossy(&refused_output.stderr);
        assert_eq!(refused_stderr, expected_stderr, "{command_arguments:?}");
        assert!(
            !refused_stderr.contains(&secret_text),
            "{command_arguments:?}"
        );
        assert_eq!(String::from_utf8_lossy(&refused_output.stdout), "");
        assert_eq!(
            refused_output.status.code(),
            Some(CliExitCode::UsageOrConfig.get_exit_code()),
            "{command_arguments:?}"
        );
        assert_eq!(
            list_saved_server_records(home_directory.path()),
            vec![(
                Some("work".to_string()),
                saved_server_address.clone(),
                Some(saved_certificate_fingerprint.clone())
            )],
            "{command_arguments:?}"
        );
    }
}

#[test]
fn a_session_in_this_machines_shared_directory_is_refused_with_the_remote_flag() {
    let owned_session_text = format!("1001/{}", SessionId::new());
    let home_directory = build_short_test_directory();
    let refused_argument_cases: [(Vec<&str>, String); 3] = [
        (
            vec!["join", "--remote", "some-other-box", &owned_session_text],
            format!(
                "koshi: invalid arguments: --remote takes a session id or name, not \
                 `{owned_session_text}`, which names a folder of this machine's shared directory\n"
            ),
        ),
        (
            vec![
                "close-tab",
                "--remote",
                "some-other-box",
                "--session",
                &owned_session_text,
            ],
            format!(
                "koshi: invalid arguments: --remote takes a session id or name, not \
                 `{owned_session_text}`, which names a folder of this machine's shared directory\n"
            ),
        ),
        (
            vec!["join", "--remote", "some-other-box", "1001/quiet-lake"],
            "koshi: invalid arguments: expected `<user id>/session-<uuid>`, such as \
             `1001/session-<uuid>`\n"
                .to_string(),
        ),
    ];

    for (command_arguments, expected_stderr) in refused_argument_cases {
        let refused_output = build_koshi_command_under_home(home_directory.path())
            .args(&command_arguments)
            .output()
            .expect("the koshi binary runs");

        assert_eq!(
            String::from_utf8_lossy(&refused_output.stderr),
            expected_stderr,
            "{command_arguments:?}"
        );
        assert_eq!(String::from_utf8_lossy(&refused_output.stdout), "");
        assert_eq!(
            refused_output.status.code(),
            Some(CliExitCode::UsageOrConfig.get_exit_code()),
            "{command_arguments:?}"
        );
        assert_eq!(list_saved_server_records(home_directory.path()), Vec::new());
    }
}

#[test]
fn a_saved_server_with_no_name_and_another_certificate_is_named_by_its_address() {
    let (server_address, presented_certificate_fingerprint) =
        spawn_stand_in_remote_server(build_listing_answer_frames(Vec::new()));
    let saved_certificate_fingerprint = "0".repeat(64);
    let home_directory = build_short_test_directory();
    write_saved_server_store(
        home_directory.path(),
        vec![SavedServer {
            server_name: None,
            ..build_saved_server(
                "work",
                server_address.clone(),
                Some(saved_certificate_fingerprint.clone()),
            )
        }],
    );

    let join_output = build_koshi_command_under_home(home_directory.path())
        .args(["join", "--remote", &server_address])
        .output()
        .expect("the koshi binary runs");

    assert_eq!(
        String::from_utf8_lossy(&join_output.stderr),
        format!(
            "koshi: IPC unavailable: the certificate {server_address} presented is not the \
             expected one: expected sha256:{saved_certificate_fingerprint}, presented \
             sha256:{presented_certificate_fingerprint}. the secret was not sent. if that machine \
             was installed again, run `koshi remote forget {server_address}` here and `koshi \
             invite` there, then `koshi join --invite` here\n"
        )
    );
    assert_eq!(String::from_utf8_lossy(&join_output.stdout), "");
    assert_eq!(
        join_output.status.code(),
        Some(CliExitCode::IpcUnavailable.get_exit_code())
    );
}

#[test]
fn a_saved_server_that_refuses_its_secret_names_the_commands_that_let_this_machine_in_again() {
    let (server_address, certificate_fingerprint) =
        spawn_stand_in_remote_server(vec![RemoteServerFrame::Refused {
            message: REMOTE_REFUSED.to_string(),
            remote_protocol_version: Some(REMOTE_PROTOCOL_VERSION),
            server_remote_protocol_versions: None,
        }]);
    let home_directory = build_short_test_directory();
    write_saved_server_store(
        home_directory.path(),
        vec![build_saved_server(
            "work",
            server_address.clone(),
            Some(certificate_fingerprint),
        )],
    );

    let listing_output = build_koshi_command_under_home(home_directory.path())
        .args(["list-sessions", "--remote", "work"])
        .output()
        .expect("the koshi binary runs");

    assert_eq!(
        String::from_utf8_lossy(&listing_output.stderr),
        format!(
            "koshi: the server {server_address} did not admit the connection: the token \
             expired, was revoked, or was never granted on that machine, or that machine already \
             serves as many remote connections as it admits. `koshi invite --list` on that \
             machine shows when each grant expires or was revoked. to get access again, run \
             `koshi invite` there, then `koshi join --invite` on this machine\n"
        )
    );
    assert_eq!(String::from_utf8_lossy(&listing_output.stdout), "");
    assert_eq!(
        listing_output.status.code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
}

#[test]
fn a_session_picked_from_a_bare_join_is_dialled_with_the_secret_its_server_holds() {
    let session_id = SessionId::new();
    // The first connection is the sweep, which lists one session. The second
    // is the join of the picked session: the server admits the secret, then
    // refuses the session.
    let (server_address, certificate_fingerprint) = spawn_scripted_remote_server(
        vec![
            build_listing_answer_frames(vec![RemoteSessionRow {
                session_id,
                session_name: "quiet-lake".to_string(),
            }]),
            vec![
                RemoteServerFrame::Welcome {
                    remote_protocol_version: REMOTE_PROTOCOL_VERSION,
                },
                RemoteServerFrame::Refused {
                    message: "that session is not granted".to_string(),
                    remote_protocol_version: None,
                    server_remote_protocol_versions: None,
                },
            ],
        ]
        .into_iter(),
    );
    let home_directory = build_short_test_directory();
    write_saved_server_store(
        home_directory.path(),
        vec![build_saved_server(
            "work",
            server_address.clone(),
            Some(certificate_fingerprint),
        )],
    );

    let mut join_process = build_koshi_command_under_home(home_directory.path())
        .arg("join")
        .stdin(Stdio::piped())
        .spawn()
        .expect("the koshi binary starts");
    join_process
        .stdin
        .take()
        .expect("the join reads a pipe")
        .write_all(b"1\n")
        .expect("the answer is written");
    let join_output = join_process
        .wait_with_output()
        .expect("the koshi binary ends");

    assert_eq!(
        String::from_utf8_lossy(&join_output.stderr),
        format!(
            "koshi: the token saved for the server {server_address} does not reach session \
             {session_id}\n"
        )
    );
    assert_eq!(
        String::from_utf8_lossy(&join_output.stdout),
        format!("1) quiet-lake {session_id} (remote: work)\nattach to which session? [1] ")
    );
    assert_eq!(
        join_output.status.code(),
        Some(CliExitCode::RuntimeAction.get_exit_code())
    );
}
