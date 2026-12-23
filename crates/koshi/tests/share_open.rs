//! `koshi share open` opens the remote listener on the address `koshi.kdl`
//! names, or on one it saves there after a yes, mints no token, and prints the
//! commands that connect.
//!
//! Each test runs the real binary under a fresh test home, against a router
//! the test starts or the one the command starts. A listen address a test names
//! is a loopback port found by binding port `0` and releasing it, and another
//! program can take it before the router binds it: a test that meets the
//! refusal naming its port tries a new one.

mod common;

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Output;

use koshi_ipc::endpoint::EndpointFile;
use koshi_ipc::router::{resolve_router_endpoint_path, RouterRequestKind, RouterResult};
use koshi_pty::working_directory::get_local_hostname;

use common::{
    build_koshi_command_under_home, build_short_test_directory, connect_to_router,
    read_router_process_image_id, resolve_config_directory_under_home,
    resolve_runtime_directory_under_home, send_router_request, start_router_process,
    start_router_with_remote_access, terminate_process, write_test_config,
};

/// How many free ports a test tries before it gives up.
const MAX_ADDRESS_ATTEMPT_COUNT: usize = 8;

/// The exit code a failed `koshi share open` ends with:
/// `CliExitCode::RuntimeAction`.
const RUNTIME_ACTION_EXIT_CODE: i32 = 1;

/// A loopback address whose port was free a moment ago.
fn find_free_loopback_address() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .expect("a free loopback port")
        .local_addr()
        .expect("the free port's address can be read")
}

/// Write a `koshi.kdl` under `home_directory` whose `remote-listen` names
/// `remote_listen_address`, or that names none for `None`.
fn write_remote_listen_config(home_directory: &Path, remote_listen_address: Option<SocketAddr>) {
    let config_text = match remote_listen_address {
        Some(remote_listen_address) => {
            format!("version 2\nremote-listen \"{remote_listen_address}\"\n")
        }
        None => "version 2\n".to_string(),
    };
    write_test_config(home_directory, &config_text);
}

/// The `koshi.kdl` a koshi run under `home_directory` reads.
fn resolve_config_file_path(home_directory: &Path) -> PathBuf {
    resolve_config_directory_under_home(home_directory).join("koshi.kdl")
}

/// Run `koshi <arguments>` under `home_directory` and hand back its output.
fn run_koshi(home_directory: &Path, arguments: &[&str]) -> Output {
    build_koshi_command_under_home(home_directory)
        .args(arguments)
        .output()
        .expect("the koshi binary runs")
}

/// The fingerprint of the certificate the router serving `runtime_directory`
/// presents, as its status names it.
fn read_served_certificate_fingerprint(runtime_directory: &Path) -> String {
    let mut router_connection = connect_to_router(runtime_directory);
    match send_router_request(&mut router_connection, RouterRequestKind::RemoteStatus) {
        RouterResult::RemoteStatus {
            certificate_fingerprint: Some(certificate_fingerprint),
            ..
        } => certificate_fingerprint,
        unexpected_router_result => {
            panic!("the router names the certificate it serves, got {unexpected_router_result:?}")
        }
    }
}

/// End the router `runtime_directory` advertises, when one does.
fn end_advertised_router(runtime_directory: &Path) {
    if let Ok(router_endpoint) =
        EndpointFile::load_from_path(&resolve_router_endpoint_path(runtime_directory))
    {
        terminate_process(router_endpoint.process_id);
    }
}

/// What `koshi share open` prints on standard output once the router serves
/// `remote_listen_address`, a loopback address, with the certificate
/// `certificate_fingerprint`: the block
/// [`render_remote_ready`](koshi::output::render_remote_ready) renders after
/// no grant, for no other address of this machine and the host name
/// [`get_local_hostname`] reads. The text of that block is pinned in
/// `crates/koshi/src/share/tests.rs`.
fn build_expected_loopback_block(
    remote_listen_address: SocketAddr,
    certificate_fingerprint: &str,
) -> String {
    koshi::output::render_remote_ready(
        None,
        &koshi::output::RemoteReady::On {
            connect_target: koshi::output::ConnectTarget {
                remote_listen_address,
                host_addresses: Vec::new(),
                host_name: get_local_hostname(),
                certificate_fingerprint: certificate_fingerprint.to_string(),
            },
            remote_listen_notes: Vec::new(),
        },
    )
}

/// Whether `share_open_output` is the refusal of a port another program took
/// between the test finding it free and the router binding it.
fn is_port_taken_refusal(share_open_output: &Output, remote_listen_address: SocketAddr) -> bool {
    share_open_output.status.code() == Some(RUNTIME_ACTION_EXIT_CODE)
        && String::from_utf8_lossy(&share_open_output.stderr).contains(&format!(
            "the port did not open: the remote listener could not open {remote_listen_address}: "
        ))
}

#[test]
fn a_remote_listen_added_or_changed_after_the_router_started_opens_with_no_restart() {
    let test_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(test_home_directory.path());
    write_remote_listen_config(test_home_directory.path(), None);
    let _router = start_router_process(test_home_directory.path(), &runtime_directory);
    let first_process_image_id = read_router_process_image_id(&runtime_directory);

    let mut opened_addresses: Vec<SocketAddr> = Vec::new();
    for _ in 0..MAX_ADDRESS_ATTEMPT_COUNT {
        let remote_listen_address = find_free_loopback_address();
        write_remote_listen_config(test_home_directory.path(), Some(remote_listen_address));

        let open_output = run_koshi(test_home_directory.path(), &["share", "open"]);
        if String::from_utf8_lossy(&open_output.stderr).contains(&format!(
            "the remote listener could not open {remote_listen_address}: "
        )) {
            continue;
        }
        let certificate_fingerprint = read_served_certificate_fingerprint(&runtime_directory);
        assert_eq!(String::from_utf8_lossy(&open_output.stderr), "");
        assert_eq!(
            String::from_utf8_lossy(&open_output.stdout),
            build_expected_loopback_block(remote_listen_address, &certificate_fingerprint)
        );
        assert_eq!(open_output.status.code(), Some(0));
        TcpStream::connect(remote_listen_address).expect("the named port answers");
        opened_addresses.push(remote_listen_address);
        if let [first_address, _] = opened_addresses[..] {
            TcpStream::connect(first_address).expect_err("the port that moved is closed");
            assert_eq!(
                read_router_process_image_id(&runtime_directory),
                first_process_image_id,
                "one router opened both ports with no restart"
            );
            return;
        }
    }
    panic!("no two free ports opened in {MAX_ADDRESS_ATTEMPT_COUNT} tries");
}

#[test]
fn share_open_with_no_router_running_starts_one_opens_the_port_and_prints_it_again() {
    let test_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(test_home_directory.path());

    for _ in 0..MAX_ADDRESS_ATTEMPT_COUNT {
        let remote_listen_address = find_free_loopback_address();
        write_remote_listen_config(test_home_directory.path(), Some(remote_listen_address));

        let first_open_output = run_koshi(test_home_directory.path(), &["share", "open"]);
        if is_port_taken_refusal(&first_open_output, remote_listen_address) {
            end_advertised_router(&runtime_directory);
            continue;
        }
        let second_open_output = run_koshi(test_home_directory.path(), &["share", "open"]);
        let certificate_fingerprint = read_served_certificate_fingerprint(&runtime_directory);
        end_advertised_router(&runtime_directory);

        let expected_block =
            build_expected_loopback_block(remote_listen_address, &certificate_fingerprint);
        assert_eq!(String::from_utf8_lossy(&first_open_output.stderr), "");
        assert_eq!(
            String::from_utf8_lossy(&first_open_output.stdout),
            expected_block
        );
        assert_eq!(first_open_output.status.code(), Some(0));
        assert_eq!(
            String::from_utf8_lossy(&second_open_output.stdout),
            expected_block,
            "a router already serving prints the same block"
        );
        assert_eq!(second_open_output.status.code(), Some(0));
        return;
    }
    panic!("no free port opened in {MAX_ADDRESS_ATTEMPT_COUNT} tries");
}

#[test]
fn share_open_with_no_address_and_no_terminal_names_the_line_to_add_and_opens_nothing() {
    let test_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(test_home_directory.path());
    write_remote_listen_config(test_home_directory.path(), None);

    let open_output = run_koshi(test_home_directory.path(), &["share", "open"]);
    end_advertised_router(&runtime_directory);

    assert_eq!(
        String::from_utf8_lossy(&open_output.stderr),
        format!(
            "koshi: koshi.kdl names no remote listen address, and there is no terminal to ask in. \
             Add `remote-listen \"0.0.0.0:7654\"` to {}, then run `koshi share open`.\n",
            resolve_config_file_path(test_home_directory.path()).display()
        )
    );
    assert_eq!(String::from_utf8_lossy(&open_output.stdout), "");
    assert_eq!(open_output.status.code(), Some(RUNTIME_ACTION_EXIT_CODE));
}

#[test]
fn share_open_on_a_port_another_program_holds_prints_the_routers_reason() {
    let test_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(test_home_directory.path());
    let holding_listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port to hold");
    let held_address = holding_listener
        .local_addr()
        .expect("the held port's address can be read");
    let bind_error = TcpListener::bind(held_address)
        .expect_err("a second bind of the held port is refused")
        .to_string();
    write_remote_listen_config(test_home_directory.path(), Some(held_address));

    let open_output = run_koshi(test_home_directory.path(), &["share", "open"]);
    end_advertised_router(&runtime_directory);
    drop(holding_listener);

    assert_eq!(
        String::from_utf8_lossy(&open_output.stderr),
        format!(
            "koshi: remote access stays off, and the port did not open: the remote listener could \
             not open {held_address}: {bind_error}. Run `koshi share open` once that is fixed.\n"
        )
    );
    assert_eq!(String::from_utf8_lossy(&open_output.stdout), "");
    assert_eq!(open_output.status.code(), Some(RUNTIME_ACTION_EXIT_CODE));
}

#[test]
fn share_open_after_the_line_was_deleted_keeps_the_port_and_does_not_write_the_line_back() {
    let test_home_directory = build_short_test_directory();
    let (_router, _router_connection, remote_listen_address, certificate_fingerprint) =
        start_router_with_remote_access(
            test_home_directory.path(),
            &resolve_runtime_directory_under_home(test_home_directory.path()),
            "",
        );
    write_remote_listen_config(test_home_directory.path(), None);
    let config_file_path = resolve_config_file_path(test_home_directory.path());

    let open_output = run_koshi(test_home_directory.path(), &["share", "open"]);

    assert_eq!(
        String::from_utf8_lossy(&open_output.stdout),
        format!(
            "{}{} names no remote listen address, and the running router listens on the remote \
             listen address {remote_listen_address}. Add `remote-listen \
             \"{remote_listen_address}\"` to that file to open the port each time koshi starts, or \
             run `koshi restart-servers` to close it.\n",
            build_expected_loopback_block(remote_listen_address, &certificate_fingerprint),
            config_file_path.display()
        )
    );
    assert_eq!(open_output.status.code(), Some(0));
    assert_eq!(
        std::fs::read_to_string(&config_file_path).expect("the koshi.kdl reads"),
        "version 2\n"
    );
}

#[test]
fn share_open_opens_the_port_of_the_routers_file_whatever_the_commands_file_says() {
    let router_home_directory = build_short_test_directory();
    let command_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(router_home_directory.path());
    let router_config_file_path = resolve_config_file_path(router_home_directory.path());
    let command_config_file_path = resolve_config_file_path(command_home_directory.path());
    write_remote_listen_config(router_home_directory.path(), None);
    write_remote_listen_config(
        command_home_directory.path(),
        Some(find_free_loopback_address()),
    );
    let _router = start_router_process(router_home_directory.path(), &runtime_directory);
    let run_share_open = || {
        build_koshi_command_under_home(command_home_directory.path())
            .env("KOSHI_RUNTIME_DIR", &runtime_directory)
            .args(["share", "open"])
            .output()
            .expect("the koshi binary runs")
    };
    let other_file_line = format!(
        "koshi: the running router reads {}, not {}, and only the router's file sets the remote \
         port\n",
        router_config_file_path.display(),
        command_config_file_path.display()
    );

    // The router's file has no line, and there is no terminal to ask in.
    let unasked_output = run_share_open();
    assert_eq!(
        String::from_utf8_lossy(&unasked_output.stderr),
        format!(
            "{other_file_line}koshi: koshi.kdl names no remote listen address, and there is no \
             terminal to ask in. Add `remote-listen \"0.0.0.0:7654\"` to {}, then run `koshi \
             share open`.\n",
            router_config_file_path.display()
        )
    );
    assert_eq!(unasked_output.status.code(), Some(RUNTIME_ACTION_EXIT_CODE));
    let router_status = send_router_request(
        &mut connect_to_router(&runtime_directory),
        RouterRequestKind::RemoteStatus,
    );
    assert!(
        matches!(
            router_status,
            RouterResult::RemoteStatus {
                is_listening: false,
                ..
            }
        ),
        "{router_status:?}"
    );

    for _ in 0..MAX_ADDRESS_ATTEMPT_COUNT {
        let router_address = find_free_loopback_address();
        write_remote_listen_config(router_home_directory.path(), Some(router_address));
        let open_output = run_share_open();
        if is_port_taken_refusal(&open_output, router_address) {
            continue;
        }
        let connect_block = build_expected_loopback_block(
            router_address,
            &read_served_certificate_fingerprint(&runtime_directory),
        );
        assert_eq!(
            String::from_utf8_lossy(&open_output.stderr),
            other_file_line
        );
        assert_eq!(String::from_utf8_lossy(&open_output.stdout), connect_block);
        assert_eq!(open_output.status.code(), Some(0));

        // The line of the router's file is deleted: the port stays open, and
        // the message names the command that closes it.
        write_remote_listen_config(router_home_directory.path(), None);
        let kept_output = run_share_open();
        assert_eq!(
            String::from_utf8_lossy(&kept_output.stderr),
            other_file_line
        );
        assert_eq!(
            String::from_utf8_lossy(&kept_output.stdout),
            format!(
                "{connect_block}{} names no remote listen address, and the running router \
                 listens on the remote listen address {router_address}. Add `remote-listen \
                 \"{router_address}\"` to that file to open the port each time koshi starts, or \
                 run `koshi restart-servers` to close it.\n",
                router_config_file_path.display()
            )
        );
        assert_eq!(kept_output.status.code(), Some(0));
        return;
    }
    panic!("no free port opened in {MAX_ADDRESS_ATTEMPT_COUNT} tries");
}

#[test]
fn share_open_with_a_line_that_is_not_valid_names_the_line_and_opens_nothing() {
    let test_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(test_home_directory.path());
    let config_text = "version 2\nremote-listen \"desk:7654\"\n";
    write_test_config(test_home_directory.path(), config_text);
    let config_file_path = resolve_config_file_path(test_home_directory.path());

    let open_output = run_koshi(test_home_directory.path(), &["share", "open"]);
    end_advertised_router(&runtime_directory);

    let error_text = String::from_utf8_lossy(&open_output.stderr).into_owned();
    assert!(
        error_text.ends_with(&format!(
            "koshi: remote access stays off, and the port did not open: {} gives no remote listen \
             address that can be used: its `remote-listen` line is not valid: `desk:7654` is \
             not an IP address and port, such as `192.0.2.20:7654`; fix or delete that line. Run \
             `koshi share open` once that is fixed.\n",
            config_file_path.display()
        )),
        "{error_text}"
    );
    assert_eq!(open_output.status.code(), Some(RUNTIME_ACTION_EXIT_CODE));
    assert_eq!(
        std::fs::read_to_string(&config_file_path).expect("the koshi.kdl reads"),
        config_text
    );
}
