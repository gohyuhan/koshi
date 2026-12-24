//! `koshi invite` prints one code, and the code lets one device in.
//!
//! Each test runs the real binary under a fresh test home, then uses the code as
//! a device does: over TLS, against the certificate the code names. The port is
//! on every IPv4 address, and the device dials it on loopback.
//!
//! The port is a free one found by binding port `0` and releasing it. Another
//! program can take it before the router binds it: a scene that meets the
//! refusal naming its port tries a new one.

mod common;

use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::time::Duration;

use koshi::cli::Expiry;
use koshi_ipc::invite_code::{parse_invite_code, InviteCode};
use koshi_ipc::protocol::{ConnectionToken, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION};
use koshi_ipc::remote_invites::InviteRefusal;
use koshi_ipc::remote_tokens::hash_connection_token;
use koshi_ipc::remote_wire::{
    open_remote_connection, RemoteClientFrame, RemoteServerFrame, MIN_REMOTE_PROTOCOL_VERSION,
    REMOTE_PROTOCOL_VERSION, REMOTE_REFUSED,
};
use tempfile::TempDir;

use common::{
    build_koshi_command_under_home, build_short_test_directory,
    resolve_runtime_directory_under_home, run_koshi_under_home, write_test_config, KoshiRunOutput,
    RouterStartedByClient,
};

/// How many free ports a scene tries before it gives up.
const MAX_ADDRESS_ATTEMPT_COUNT: usize = 8;

/// How long the device gives one whole dial.
const REMOTE_DIAL_TIMEOUT_DURATION: Duration = Duration::from_secs(10);

/// The exit code of a command that ends with `CliError::Runtime` or
/// `CliError::CommandRejected`: `CliExitCode::RuntimeAction`.
const RUNTIME_ACTION_EXIT_CODE: i32 = 1;

/// A test home whose `koshi.kdl` names a remote listen address. The router the
/// first command starts ends before the home is removed.
struct InviteScene {
    /// Ends the router when it drops.
    _router: RouterStartedByClient,
    test_home_directory: TempDir,
    /// The address `koshi.kdl` names.
    remote_listen_address: SocketAddr,
}

impl InviteScene {
    /// Write a fresh test home that names a free port of `listen_ip_address`.
    fn with_free_port_on(listen_ip_address: Ipv4Addr) -> InviteScene {
        let test_home_directory = build_short_test_directory();
        let remote_listen_address = TcpListener::bind((listen_ip_address, 0))
            .expect("a free port")
            .local_addr()
            .expect("the free port's address can be read");
        write_test_config(
            test_home_directory.path(),
            &format!("version 2\nremote-listen \"{remote_listen_address}\"\n"),
        );
        InviteScene {
            _router: RouterStartedByClient {
                runtime_directory: resolve_runtime_directory_under_home(test_home_directory.path()),
            },
            test_home_directory,
            remote_listen_address,
        }
    }

    /// Run `koshi <invite_arguments>` in a fresh test home whose port is on
    /// `listen_ip_address`, on a new port each time another program took it.
    fn start_with(
        listen_ip_address: Ipv4Addr,
        invite_arguments: &[&str],
    ) -> (InviteScene, KoshiRunOutput) {
        for _ in 0..MAX_ADDRESS_ATTEMPT_COUNT {
            let scene = InviteScene::with_free_port_on(listen_ip_address);
            let invite_output = scene.run_koshi(invite_arguments);
            let is_port_taken = invite_output.standard_error.contains(&format!(
                "the remote listener could not open {}: ",
                scene.remote_listen_address
            ));
            if !is_port_taken {
                return (scene, invite_output);
            }
        }
        panic!("no free port opened in {MAX_ADDRESS_ATTEMPT_COUNT} tries");
    }

    /// Run `koshi <arguments>` under the test home.
    fn run_koshi(&self, arguments: &[&str]) -> KoshiRunOutput {
        run_koshi_under_home(self.test_home_directory.path(), arguments)
    }

    /// Make one more code with `koshi <invite_arguments>`.
    fn create_invite_code(&self, invite_arguments: &[&str]) -> InviteCode {
        read_invite_code(&self.run_koshi(invite_arguments))
    }

    /// Send `opening_frame` to the port as another machine does, checking the
    /// certificate `invite_code` names, and give the answer.
    fn send_as_device(
        &self,
        invite_code: &InviteCode,
        opening_frame: &RemoteClientFrame,
    ) -> RemoteServerFrame {
        open_remote_connection(
            &[format!("127.0.0.1:{}", invite_code.port)],
            &invite_code.certificate_fingerprint,
            opening_frame,
            REMOTE_DIAL_TIMEOUT_DURATION,
            None,
            None,
            || {},
        )
        .expect("the port answers with the certificate the code names")
        .opening_answer
    }

    /// Use `invite_code` as the device `device_name` that made
    /// `lasting_secret`, and give the answer.
    fn use_invite_code(
        &self,
        invite_code: &InviteCode,
        device_name: &str,
        lasting_secret: &ConnectionToken,
    ) -> RemoteServerFrame {
        self.send_as_device(
            invite_code,
            &RemoteClientFrame::RedeemInvite {
                minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
                maximum_remote_version: REMOTE_PROTOCOL_VERSION,
                invite_secret: invite_code.invite_secret.clone(),
                device_name: device_name.to_string(),
                granted_token_hash: hash_connection_token(lasting_secret),
                previous_token_hash: None,
            },
        )
    }

    /// Connect with `connection_token` as a saved server's client does, and
    /// give the answer.
    fn connect_with_secret(
        &self,
        invite_code: &InviteCode,
        connection_token: &ConnectionToken,
    ) -> RemoteServerFrame {
        self.send_as_device(
            invite_code,
            &RemoteClientFrame::Hello {
                minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
                maximum_remote_version: REMOTE_PROTOCOL_VERSION,
                minimum_protocol_version: MIN_PROTOCOL_VERSION,
                maximum_protocol_version: PROTOCOL_VERSION,
                connection_token: connection_token.clone(),
            },
        )
    }
}

/// The code `invite_output` printed. Standard output holds the code and one line
/// break, and nothing else.
fn read_invite_code(invite_output: &KoshiRunOutput) -> InviteCode {
    assert_eq!(invite_output.exit_code, Some(0), "{invite_output:?}");
    let code_text = invite_output
        .standard_output
        .strip_suffix('\n')
        .expect("the code ends its line");
    assert!(
        !code_text.contains(char::is_whitespace),
        "the code is one unbroken word"
    );
    parse_invite_code(code_text).expect("the printed code reads")
}

/// The answer to a use of an invite that got its grant.
const INVITE_REDEEMED: RemoteServerFrame = RemoteServerFrame::InviteRedeemed {
    remote_protocol_version: REMOTE_PROTOCOL_VERSION,
};

/// The answer to a connection whose secret is admitted.
const WELCOME: RemoteServerFrame = RemoteServerFrame::Welcome {
    remote_protocol_version: REMOTE_PROTOCOL_VERSION,
};

/// The answer to a use of an invite that got no grant.
fn build_invite_refused(invite_refusal: InviteRefusal) -> RemoteServerFrame {
    RemoteServerFrame::InviteRefused { invite_refusal }
}

#[test]
fn a_code_lets_one_device_in_until_a_revoke_also_across_a_restart() {
    let (scene, invite_output) = InviteScene::start_with(Ipv4Addr::UNSPECIFIED, &["invite"]);
    let invite_code = read_invite_code(&invite_output);
    assert_eq!(invite_code.port, scene.remote_listen_address.port());
    assert_eq!(
        invite_output.standard_error,
        format!(
            "{}{}",
            koshi::output::render_invite_warning(invite_code.host_name.as_deref()),
            koshi::output::render_invite_steps(None, Expiry::After(Duration::from_secs(86_400)))
        )
    );
    let laptop_secret = ConnectionToken::generate();
    let phone_secret = ConnectionToken::generate();
    assert_eq!(
        scene.connect_with_secret(&invite_code, &invite_code.invite_secret),
        RemoteServerFrame::Refused {
            message: REMOTE_REFUSED.to_string(),
            remote_protocol_version: Some(REMOTE_PROTOCOL_VERSION),
            server_remote_protocol_versions: None,
        },
        "the one-time secret opens no session"
    );

    let restart_output = scene.run_koshi(&["restart-servers"]);
    assert_eq!(restart_output.exit_code, Some(0), "{restart_output:?}");

    assert_eq!(
        scene.use_invite_code(&invite_code, "laptop", &laptop_secret),
        INVITE_REDEEMED,
        "a waiting code works after the router restarted"
    );
    assert_eq!(
        scene.use_invite_code(&invite_code, "phone", &phone_secret),
        build_invite_refused(InviteRefusal::UsedByOtherDevice {
            device_name: "laptop".to_string(),
        })
    );
    assert_eq!(
        scene.use_invite_code(&invite_code, "laptop", &laptop_secret),
        INVITE_REDEEMED,
        "the same device can ask again"
    );
    assert_eq!(
        scene.connect_with_secret(&invite_code, &laptop_secret),
        WELCOME
    );

    let list_output = scene.run_koshi(&["share", "list"]);
    assert!(
        list_output.standard_output.contains("laptop"),
        "{list_output:?}"
    );
    let revoke_output = scene.run_koshi(&["share", "revoke", "laptop"]);
    assert_eq!(revoke_output.exit_code, Some(0), "{revoke_output:?}");

    assert_eq!(
        scene.connect_with_secret(&invite_code, &laptop_secret),
        RemoteServerFrame::Refused {
            message: REMOTE_REFUSED.to_string(),
            remote_protocol_version: Some(REMOTE_PROTOCOL_VERSION),
            server_remote_protocol_versions: None,
        }
    );
    assert_eq!(
        scene.use_invite_code(&invite_code, "laptop", &laptop_secret),
        build_invite_refused(InviteRefusal::GrantEnded)
    );
}

#[test]
fn a_cancelled_code_lets_no_device_in() {
    let (scene, invite_output) = InviteScene::start_with(Ipv4Addr::UNSPECIFIED, &["invite", "bob"]);
    let invite_code = read_invite_code(&invite_output);
    let other_invite_code = scene.create_invite_code(&["invite"]);
    assert_ne!(
        invite_code.invite_secret.expose_secret(),
        other_invite_code.invite_secret.expose_secret()
    );

    assert_eq!(
        scene.run_koshi(&["invite", "--cancel"]),
        KoshiRunOutput {
            standard_output: "2 invites were cancelled.\n".to_string(),
            standard_error: String::new(),
            exit_code: Some(0),
        }
    );
    assert_eq!(
        scene.run_koshi(&["invite", "--cancel"]),
        KoshiRunOutput {
            standard_output: "no invite was waiting.\n".to_string(),
            standard_error: String::new(),
            exit_code: Some(0),
        }
    );
    assert_eq!(
        scene.use_invite_code(&invite_code, "laptop", &ConnectionToken::generate()),
        build_invite_refused(InviteRefusal::UnknownCode)
    );
}

#[test]
fn a_loopback_port_makes_no_code() {
    let (scene, invite_output) = InviteScene::start_with(Ipv4Addr::LOCALHOST, &["invite"]);

    assert_eq!(invite_output.standard_output, "");
    assert_eq!(
        invite_output.standard_error,
        format!(
            "koshi: the router listens on {}, a loopback address, so no other machine can use a \
             code. Set remote-listen in koshi.kdl to an address of this machine, such as \
             0.0.0.0:{}, then run `koshi invite` again\n",
            scene.remote_listen_address,
            scene.remote_listen_address.port()
        )
    );
    assert_eq!(invite_output.exit_code, Some(RUNTIME_ACTION_EXIT_CODE));
    assert_eq!(
        scene.run_koshi(&["invite", "--cancel"]).standard_output,
        "no invite was waiting.\n"
    );
}

#[test]
fn no_listen_address_and_no_terminal_makes_no_code_and_names_the_line_to_add() {
    let test_home_directory = build_short_test_directory();
    let _router = RouterStartedByClient {
        runtime_directory: resolve_runtime_directory_under_home(test_home_directory.path()),
    };

    let invite_output = run_koshi_under_home(test_home_directory.path(), &["invite"]);

    let config_file_path: PathBuf =
        common::resolve_config_directory_under_home(test_home_directory.path()).join("koshi.kdl");
    assert_eq!(invite_output.standard_output, "");
    assert_eq!(
        invite_output.standard_error,
        format!(
            "koshi: koshi.kdl names no remote listen address, and there is no terminal to ask in. \
             Add `remote-listen \"0.0.0.0:7654\"` to {}, then run `koshi invite`. No code was \
             made.\n",
            config_file_path.display()
        )
    );
    assert_eq!(invite_output.exit_code, Some(RUNTIME_ACTION_EXIT_CODE));
}

#[test]
fn a_session_no_server_runs_opens_no_port_and_makes_no_code() {
    let (scene, invite_output) = InviteScene::start_with(
        Ipv4Addr::UNSPECIFIED,
        &["invite", "--session", "ghost-session"],
    );

    assert_eq!(
        invite_output,
        KoshiRunOutput {
            standard_output: String::new(),
            standard_error: "koshi: session ghost-session is not running\n".to_string(),
            exit_code: Some(3),
        }
    );
    std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, scene.remote_listen_address.port()))
        .expect_err("the port stays closed");
}

#[test]
fn a_pane_whose_session_does_not_answer_makes_no_code_and_cancels_none() {
    let test_home_directory = build_short_test_directory();
    for invite_arguments in [&["invite"][..], &["invite", "--cancel"][..]] {
        let process_output = build_koshi_command_under_home(test_home_directory.path())
            .args(invite_arguments)
            .env("KOSHI", "1")
            .env("KOSHI_SESSION_ID", "11111111-1111-4111-8111-111111111111")
            .env("KOSHI_PANE_ID", "22222222-2222-4222-8222-222222222222")
            .output()
            .expect("the koshi binary runs");

        assert_eq!(process_output.status.code(), Some(RUNTIME_ACTION_EXIT_CODE));
        assert_eq!(String::from_utf8_lossy(&process_output.stdout), "");
        let error_text = String::from_utf8_lossy(&process_output.stderr).into_owned();
        assert!(
            error_text.contains("this session could not say who is attached to it"),
            "{error_text}"
        );
        assert!(
            error_text.contains("Run `koshi invite` from a terminal outside koshi."),
            "{error_text}"
        );
    }
}
