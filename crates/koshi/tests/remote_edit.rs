//! `koshi remote edit`, answered on standard input. The command asks for the name
//! and the addresses, one question at a time.
//!
//! Each test starts the real `koshi` binary under a temporary home directory,
//! with no controlling terminal on Unix and no console on Windows: every
//! question reads one line of standard input. The check the command makes dials
//! a TLS server that the test runs on a loopback port. No connection leaves this
//! machine.

mod common;

use std::io::Write;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Output, Stdio};

use common::{
    build_koshi_command_under_home, build_saved_server, build_short_test_directory,
    list_saved_server_records, resolve_data_directory_under_home, write_saved_server_store,
};
use koshi_core::command::CliExitCode;
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::{
    resolve_server_store_path, PendingInvite, PendingJoin, SavedServer, ServerAddresses,
    ServerStore,
};
use koshi_ipc::remote_wire::{RemoteServerFrame, REMOTE_PROTOCOL_VERSION};
use koshi_test_support::stand_in_remote_server::spawn_stand_in_remote_server;

/// The first line `koshi remote edit` prints on standard output.
const EDIT_OPENING_LINE: &str =
    "press Enter to keep the value in brackets. Ctrl-C stops without saving.\n";

/// A stand-in server that admits the one check dial the command makes. Returns
/// its address and the fingerprint of its certificate.
fn spawn_admitting_remote_server() -> (String, String) {
    spawn_stand_in_remote_server(vec![RemoteServerFrame::Welcome {
        remote_protocol_version: REMOTE_PROTOCOL_VERSION,
        access_term: None,
    }])
}

/// Run `koshi remote edit <server_reference>` under `home_directory`, with
/// `answer_text` on standard input, and return what it printed and its exit
/// status.
///
/// On Unix the binary starts in a session of its own, with no controlling
/// terminal. On Windows it starts with no console.
fn run_edit_with_answers(
    home_directory: &Path,
    server_reference: &str,
    answer_text: &str,
) -> Output {
    let mut edit_command = build_koshi_command_under_home(home_directory);
    edit_command
        .args(["remote", "edit", server_reference])
        .stdin(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: the closure runs in the child between `fork` and `exec`. It
        // calls `setsid` and, when that fails, reads `errno`. Both are
        // async-signal-safe, and neither allocates.
        unsafe {
            edit_command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        edit_command.creation_flags(windows_sys::Win32::System::Threading::DETACHED_PROCESS);
    }
    let mut edit_process = edit_command.spawn().expect("the koshi binary starts");
    edit_process
        .stdin
        .take()
        .expect("the command's input is a pipe")
        .write_all(answer_text.as_bytes())
        .expect("the answers are written");
    edit_process
        .wait_with_output()
        .expect("the koshi binary runs")
}

#[test]
fn remote_edit_keeps_the_name_and_the_addresses_on_empty_answers() {
    let (server_address, certificate_fingerprint) = spawn_admitting_remote_server();
    let home_directory = build_short_test_directory();
    write_saved_server_store(
        home_directory.path(),
        vec![build_saved_server(
            "work",
            server_address.clone(),
            Some(certificate_fingerprint.clone()),
        )],
    );

    let edit_output = run_edit_with_answers(home_directory.path(), "work", "\n\n");

    assert_eq!(
        String::from_utf8_lossy(&edit_output.stdout),
        format!(
            "{EDIT_OPENING_LINE}checking {server_address} …\nupdated work at {server_address}.\n"
        )
    );
    assert_eq!(
        String::from_utf8_lossy(&edit_output.stderr),
        format!("name [work]: addresses, separated by commas [{server_address}]: ")
    );
    assert_eq!(
        edit_output.status.code(),
        Some(CliExitCode::Success.get_exit_code())
    );
    assert_eq!(
        list_saved_server_records(home_directory.path()),
        vec![(
            Some("work".to_string()),
            server_address,
            Some(certificate_fingerprint)
        )]
    );
}

#[test]
fn remote_edit_adds_an_address_offers_every_saved_one_and_starts_at_the_one_that_answered() {
    let (server_address, certificate_fingerprint) = spawn_admitting_remote_server();
    let home_directory = build_short_test_directory();
    write_saved_server_store(
        home_directory.path(),
        vec![SavedServer {
            server_addresses: ServerAddresses::try_from(vec![
                "127.0.0.1:1".to_string(),
                "127.0.0.1:2".to_string(),
            ])
            .expect("two addresses"),
            ..build_saved_server(
                "work",
                "127.0.0.1:1".to_string(),
                Some(certificate_fingerprint),
            )
        }],
    );

    let edit_output = run_edit_with_answers(
        home_directory.path(),
        "127.0.0.1:2",
        &format!("\n 127.0.0.1:2 ,{server_address}\n"),
    );

    assert_eq!(
        String::from_utf8_lossy(&edit_output.stderr),
        "name [work]: addresses, separated by commas [127.0.0.1:1, 127.0.0.1:2]: "
    );
    assert_eq!(
        String::from_utf8_lossy(&edit_output.stdout),
        format!(
            "{EDIT_OPENING_LINE}checking 127.0.0.1:2, {server_address} …\n\
             {server_address} answered.\n\
             updated work at 127.0.0.1:2, {server_address}.\n"
        )
    );
    assert_eq!(
        load_dial_order(home_directory.path()),
        vec![server_address, "127.0.0.1:2".to_string()]
    );
}

#[test]
fn remote_edit_asks_again_for_each_answer_it_cannot_take_and_never_prints_a_secret() {
    let (server_address, certificate_fingerprint) = spawn_admitting_remote_server();
    let secret_text = "f00d".repeat(16);
    let home_directory = build_short_test_directory();
    write_saved_server_store(
        home_directory.path(),
        vec![build_saved_server(
            "work",
            server_address.clone(),
            Some(certificate_fingerprint.clone()),
        )],
    );
    let seventeen_addresses = (1..=17)
        .map(|port| format!("127.0.0.1:{port}"))
        .collect::<Vec<_>>()
        .join(",");

    let edit_output = run_edit_with_answers(
        home_directory.path(),
        "work",
        &format!(
            "{secret_text}\nlab\n{secret_text}\n127.0.0.1:1,127.0.0.1:1\n{server_address},desk\n\
             {server_address},\n{seventeen_addresses}\n{server_address}\n"
        ),
    );

    let malformed_address_line =
        "koshi: invalid arguments: an address is host:port, such as laptop.local:7654.\n";
    let addresses_question = format!("addresses, separated by commas [{server_address}]: ");
    assert_eq!(
        String::from_utf8_lossy(&edit_output.stderr),
        format!(
            "name [work]: koshi: invalid arguments: a saved name must not be 64 hex characters, \
             the shape of a secret. Pick a plain name.\n\
             name [work]: {addresses_question}{malformed_address_line}\
             {addresses_question}koshi: invalid arguments: the address 127.0.0.1:1 is given twice.\n\
             {addresses_question}{malformed_address_line}\
             {addresses_question}{malformed_address_line}\
             {addresses_question}koshi: invalid arguments: a server holds at most 16 addresses, \
             and 17 were given.\n\
             {addresses_question}"
        )
    );
    assert_eq!(
        list_saved_server_records(home_directory.path()),
        vec![(
            Some("lab".to_string()),
            server_address,
            Some(certificate_fingerprint)
        )]
    );
}

#[test]
fn remote_edit_names_every_address_that_failed_and_saves_only_after_a_yes() {
    let closing_listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let closing_address = closing_listener
        .local_addr()
        .expect("the bound loopback address")
        .to_string();
    std::thread::spawn(move || {
        for accepted_connection in closing_listener.incoming() {
            drop(accepted_connection);
        }
    });
    let (server_address, presented_certificate_fingerprint) = spawn_admitting_remote_server();
    let saved_certificate_fingerprint = "0".repeat(64);

    for (typed_answer, expected_last_line, is_saved) in [
        ("n", "nothing was saved.\n".to_string(), false),
        (
            "y",
            format!("updated work at {closing_address}, {server_address}.\n"),
            true,
        ),
    ] {
        let home_directory = build_short_test_directory();
        write_saved_server_store(
            home_directory.path(),
            vec![build_saved_server(
                "work",
                server_address.clone(),
                Some(saved_certificate_fingerprint.clone()),
            )],
        );

        let edit_output = run_edit_with_answers(
            home_directory.path(),
            "work",
            &format!("\n{closing_address},{server_address}\n{typed_answer}\n"),
        );

        assert_eq!(
            String::from_utf8_lossy(&edit_output.stderr),
            format!(
                "name [work]: addresses, separated by commas [{server_address}]: koshi: IPC \
                 unavailable: work could not be reached: {closing_address} closed the connection \
                 during the TLS handshake; {server_address} presented another certificate, \
                 sha256:{presented_certificate_fingerprint}. an address with another certificate \
                 got no secret. if that machine was installed again, run `koshi remote forget \
                 work` here and `koshi invite` there, then `koshi join --invite` here\n\
                 save the change anyway? [y/N]: "
            ),
            "{typed_answer}"
        );
        assert_eq!(
            String::from_utf8_lossy(&edit_output.stdout),
            format!(
                "{EDIT_OPENING_LINE}checking {closing_address}, {server_address} …\n\
                 {expected_last_line}"
            )
        );
        let expected_addresses = if is_saved {
            vec![closing_address.clone(), server_address.clone()]
        } else {
            vec![server_address.clone()]
        };
        assert_eq!(load_dial_order(home_directory.path()), expected_addresses);
    }
}

#[test]
fn remote_edit_of_a_server_whose_join_is_pending_changes_the_addresses_and_dials_nothing() {
    let home_directory = build_short_test_directory();
    let build_pending_server = |server_address: &str, invite_addresses: &[&str]| SavedServer {
        pending_join: Some(PendingJoin {
            newest_invite: PendingInvite {
                invite_secret: ConnectionToken::from_secret("ab".repeat(32)),
                invite_addresses: invite_addresses
                    .iter()
                    .map(|invite_address| (*invite_address).to_string())
                    .collect(),
            },
            earlier_invites: Vec::new(),
            granted_token: ConnectionToken::from_secret("cd".repeat(32)),
        }),
        ..build_saved_server("work", server_address.to_string(), Some("0".repeat(64)))
    };
    write_saved_server_store(
        home_directory.path(),
        vec![build_pending_server(
            "127.0.0.1:1",
            &["127.0.0.1:1", "127.0.0.1:3"],
        )],
    );

    let edit_output = run_edit_with_answers(home_directory.path(), "work", "\n127.0.0.1:2\n");

    assert_eq!(
        String::from_utf8_lossy(&edit_output.stdout),
        format!(
            "{EDIT_OPENING_LINE}that machine has not answered the join yet. The next connection finishes it.\nupdated work at 127.0.0.1:2.\n"
        )
    );
    assert_eq!(
        String::from_utf8_lossy(&edit_output.stderr),
        "name [work]: addresses, separated by commas [127.0.0.1:1]: "
    );
    assert_eq!(
        load_saved_servers(home_directory.path()),
        vec![build_pending_server("127.0.0.1:2", &["127.0.0.1:3"])],
        "the code loses the replaced address and keeps the other one"
    );
}

#[test]
fn remote_edit_of_a_server_with_no_fingerprint_asks_nothing_and_names_the_way_back_in() {
    let home_directory = build_short_test_directory();
    write_saved_server_store(
        home_directory.path(),
        vec![build_saved_server("work", "127.0.0.1:1".to_string(), None)],
    );

    let edit_output = run_edit_with_answers(home_directory.path(), "work", "");

    assert_eq!(String::from_utf8_lossy(&edit_output.stdout), "");
    assert_eq!(
        String::from_utf8_lossy(&edit_output.stderr),
        "koshi: invalid arguments: work holds no certificate fingerprint, so it is not dialled. Run `koshi invite` on that machine, then `koshi join --invite` on this one.\n"
    );
    assert_eq!(
        edit_output.status.code(),
        Some(CliExitCode::UsageOrConfig.get_exit_code())
    );
}

/// The saved servers under `home_directory`.
fn load_saved_servers(home_directory: &Path) -> Vec<SavedServer> {
    ServerStore::load_server_store_from_path(&resolve_server_store_path(
        &resolve_data_directory_under_home(home_directory),
    ))
    .expect("the saved-server store is read")
    .saved_servers
}

/// The addresses of the one saved server under `home_directory`, in the order
/// the next dial tries them.
fn load_dial_order(home_directory: &Path) -> Vec<String> {
    let saved_servers = load_saved_servers(home_directory);
    assert_eq!(saved_servers.len(), 1);
    saved_servers[0].list_addresses_in_dial_order()
}
