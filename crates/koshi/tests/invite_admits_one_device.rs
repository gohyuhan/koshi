//! `koshi invite` prints one code, and the code lets one device in. `koshi invite
//! --tailscale` prints none, and one Tailscale device collects its invite.
//!
//! Each test runs the real binary under a fresh test home, then uses the code as
//! a device does: over TLS, against the certificate the code names. The port is
//! on every IPv4 address, and the device dials it on loopback.
//!
//! The `tailscale` that koshi runs is a stand-in, which prints the status that the
//! test writes. That status gives loopback as the address of both devices.
//!
//! No other test takes the port of a scene. Another program can take it before
//! the router binds it: a scene that meets the refusal naming its port tries a
//! new one.

mod common;

use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use koshi::cli::Expiry;
use koshi_ipc::invite_code::{parse_invite_code, InviteCode};
use koshi_ipc::protocol::{ConnectionToken, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION};
use koshi_ipc::remote_invites::{CollectRefusal, InviteRefusal};
use koshi_ipc::remote_tokens::hash_connection_token;
use koshi_ipc::remote_wire::{
    open_remote_connection, RemoteClientFrame, RemoteServerFrame, MAX_UNADMITTED_ATTEMPT_COUNT,
    MIN_REMOTE_PROTOCOL_VERSION, REMOTE_PROTOCOL_VERSION, REMOTE_REFUSED,
};
use koshi_ipc::router::{RouterRequestKind, RouterResult};
use koshi_test_support::fixtures::count_program_runs;
use koshi_test_support::tcp_port::find_unassigned_port;
use serde_json::json;
use tempfile::TempDir;

use common::{
    build_koshi_command_under_home, build_short_test_directory, connect_to_router,
    resolve_runtime_directory_under_home, run_koshi_under_home, send_router_request,
    write_test_config, KoshiRunOutput, RouterStartedByClient, POLL_INTERVAL_DURATION,
    WAIT_DURATION,
};

/// How many free ports a scene tries before it gives up.
const MAX_ADDRESS_ATTEMPT_COUNT: usize = 8;

/// How long the device gives one whole dial.
const REMOTE_DIAL_TIMEOUT_DURATION: Duration = Duration::from_secs(10);

/// The exit code of a command that ends with `CliError::Runtime` or
/// `CliError::CommandRejected`: `CliExitCode::RuntimeAction`.
const RUNTIME_ACTION_EXIT_CODE: i32 = 1;

/// The folder that holds the stand-in `tailscale`, compiled once for all tests of
/// this file.
fn get_tailscale_program_directory() -> &'static Path {
    static PROGRAM_DIRECTORY: OnceLock<PathBuf> = OnceLock::new();
    PROGRAM_DIRECTORY.get_or_init(|| {
        let program_directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fake-tailscale");
        std::fs::create_dir_all(&program_directory).expect("the program folder is made");
        let compile_status = Command::new("rustc")
            .args(["--edition", "2021", "-o"])
            .arg(program_directory.join(format!("tailscale{}", std::env::consts::EXE_SUFFIX)))
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/stand_ins/fake_tailscale.rs"))
            .status()
            .expect("rustc runs");
        assert!(compile_status.success(), "the stand-in compiles");
        program_directory
    })
}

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
    /// Write a fresh test home that names a free port of `listen_ip_address`, and
    /// the status of a Tailscale where this machine and its owner's `laptop` are
    /// both at loopback.
    fn with_free_port_on(listen_ip_address: Ipv4Addr) -> InviteScene {
        let test_home_directory = build_short_test_directory();
        let remote_listen_address = SocketAddr::from((
            listen_ip_address,
            find_unassigned_port(&[listen_ip_address.into()]),
        ));
        write_test_config(
            test_home_directory.path(),
            &format!("version 2\nremote-listen \"{remote_listen_address}\"\n"),
        );
        let scene = InviteScene {
            _router: RouterStartedByClient {
                runtime_directory: resolve_runtime_directory_under_home(test_home_directory.path()),
            },
            test_home_directory,
            remote_listen_address,
        };
        scene.write_tailscale_status(Ipv4Addr::LOCALHOST, "nLaptop", "bob@example.com");
        scene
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

    /// Run `koshi <arguments>` under the test home, with the stand-in `tailscale`
    /// first on `PATH`. The router that the first run starts keeps that `PATH`.
    fn run_koshi(&self, arguments: &[&str]) -> KoshiRunOutput {
        let test_search_path = std::env::var_os("PATH").expect("the test has a PATH");
        let program_directories = std::iter::once(get_tailscale_program_directory().to_path_buf())
            .chain(std::env::split_paths(&test_search_path));
        let process_output = build_koshi_command_under_home(self.test_home_directory.path())
            .env(
                "PATH",
                std::env::join_paths(program_directories).expect("no folder holds the separator"),
            )
            .env(
                "KOSHI_TEST_TAILSCALE_DIRECTORY",
                self.test_home_directory.path(),
            )
            .args(arguments)
            .output()
            .expect("run koshi");
        KoshiRunOutput {
            standard_output: String::from_utf8(process_output.stdout).expect("UTF-8 stdout"),
            standard_error: String::from_utf8(process_output.stderr).expect("UTF-8 stderr"),
            exit_code: process_output.status.code(),
        }
    }

    /// Write the status of Tailscale: this machine is `desk` of bob at
    /// `server_ip_address`, and `laptop` of the owner `device_owner_login_name`,
    /// with the node id `device_node_id`, is at loopback.
    fn write_tailscale_status(
        &self,
        server_ip_address: Ipv4Addr,
        device_node_id: &str,
        device_owner_login_name: &str,
    ) {
        let device_owner_user_id = if device_owner_login_name == "bob@example.com" {
            11
        } else {
            22
        };
        let status_json = json!({
            "Version": "1.90.1",
            "TUN": true,
            "BackendState": "Running",
            "Self": {
                "ID": "nDesk",
                "DNSName": "desk.example-tailnet.ts.net.",
                "TailscaleIPs": [server_ip_address],
                "UserID": 11,
            },
            "Peer": {
                "nodekey:01": {
                    "ID": device_node_id,
                    "DNSName": "laptop.example-tailnet.ts.net.",
                    "TailscaleIPs": [Ipv4Addr::LOCALHOST],
                    "UserID": device_owner_user_id,
                },
            },
            "User": {
                "11": { "ID": 11, "LoginName": "bob@example.com" },
                "22": { "ID": 22, "LoginName": "eve@example.com" },
            },
        });
        std::fs::write(
            self.test_home_directory
                .path()
                .join("tailscale-status.json"),
            status_json.to_string(),
        )
        .expect("the status is written");
    }

    /// The name of this machine in what koshi prints.
    fn read_host_name(&self) -> String {
        koshi_pty::working_directory::get_local_hostname()
            .unwrap_or_else(|| "this machine".to_string())
    }

    /// How many times koshi ran the stand-in `tailscale`.
    fn count_tailscale_runs(&self) -> usize {
        count_program_runs(&self.test_home_directory.path().join("tailscale-runs.txt"))
    }

    /// The fingerprint of the certificate that the open port presents.
    fn read_certificate_fingerprint(&self) -> String {
        let router_result = send_router_request(
            &mut connect_to_router(&resolve_runtime_directory_under_home(
                self.test_home_directory.path(),
            )),
            RouterRequestKind::RemoteStatus,
        );
        match router_result {
            RouterResult::RemoteStatus {
                certificate_fingerprint: Some(certificate_fingerprint),
                ..
            } => certificate_fingerprint,
            unexpected_router_result => panic!("no port is open: {unexpected_router_result:?}"),
        }
    }

    /// Ask for the invite of the Tailscale device at loopback, which holds the
    /// lasting secret `held_secret`, and give the answer.
    fn collect_invite(&self, held_secret: Option<&ConnectionToken>) -> RemoteServerFrame {
        open_remote_connection(
            &[format!("127.0.0.1:{}", self.remote_listen_address.port())],
            &self.read_certificate_fingerprint(),
            &RemoteClientFrame::CollectInvite {
                minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
                maximum_remote_version: REMOTE_PROTOCOL_VERSION,
                previous_token_hash: held_secret.map(hash_connection_token),
            },
            REMOTE_DIAL_TIMEOUT_DURATION,
            None,
            None,
            || {},
        )
        .expect("the port answers with its certificate")
        .opening_answer
    }

    /// The code that [`collect_invite`](Self::collect_invite) gives.
    fn collect_invite_code(&self) -> InviteCode {
        match self.collect_invite(None) {
            RemoteServerFrame::InviteCollected { invite_code } => invite_code,
            unexpected_answer => panic!("no invite was collected: {unexpected_answer:?}"),
        }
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

/// The answer to a collect that got no invite.
fn build_collect_refused(collect_refusal: CollectRefusal) -> RemoteServerFrame {
    RemoteServerFrame::CollectRefused { collect_refusal }
}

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

    let list_output = scene.run_koshi(&["invite", "--list"]);
    assert!(
        list_output.standard_output.contains("laptop"),
        "{list_output:?}"
    );
    let revoke_output = scene.run_koshi(&["invite", "--revoke", "laptop"]);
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
             Add `remote-listen \"0.0.0.0:7654\"` to {}, then run `koshi invite`. No invite was \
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
    TcpStream::connect((Ipv4Addr::LOCALHOST, scene.remote_listen_address.port()))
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

#[test]
fn a_tailscale_device_collects_its_invite_and_gets_in_also_across_a_restart() {
    let (scene, invite_output) = InviteScene::start_with(
        Ipv4Addr::UNSPECIFIED,
        &["invite", "--tailscale", "laptop", "--expires", "never"],
    );
    let machine_name = scene.read_host_name();
    let port = scene.remote_listen_address.port();
    assert_eq!(
        invite_output,
        KoshiRunOutput {
            standard_output: format!(
                "This invite is for laptop, a device of bob@example.com. It can run anything you \
                 can on {machine_name}.\n\
                 On laptop, run `koshi join --remote desk:{port}` within 10 minutes. Cancel the \
                 invite with `koshi invite --cancel`.\n\
                 The device then keeps access until `koshi invite --revoke` stops it. `koshi \
                 invite --list` names it.\n"
            ),
            standard_error: String::new(),
            exit_code: Some(0),
        }
    );
    let restart_output = scene.run_koshi(&["restart-servers"]);
    assert_eq!(restart_output.exit_code, Some(0), "{restart_output:?}");

    let first_code = scene.collect_invite_code();
    let second_code = scene.collect_invite_code();

    assert_eq!(second_code.port, port);
    assert_eq!(
        second_code.certificate_fingerprint,
        scene.read_certificate_fingerprint()
    );
    let laptop_secret = ConnectionToken::generate();
    assert_eq!(
        scene.use_invite_code(&first_code, "laptop", &laptop_secret),
        build_invite_refused(InviteRefusal::UnknownCode),
        "the second collect ended the first code"
    );
    assert_eq!(
        scene.use_invite_code(&second_code, "laptop", &laptop_secret),
        INVITE_REDEEMED
    );
    assert_eq!(
        scene.connect_with_secret(&second_code, &laptop_secret),
        WELCOME
    );
    assert_eq!(
        scene.collect_invite(None),
        build_collect_refused(CollectRefusal::InviteUsed)
    );
    assert_eq!(
        scene.collect_invite(Some(&laptop_secret)),
        build_collect_refused(CollectRefusal::NoInvite)
    );
    assert_eq!(
        scene.count_tailscale_runs(),
        5,
        "one run for the invite and one for each collect"
    );
}

#[test]
fn collected_invites_never_use_up_the_limit_of_the_device_address() {
    let (scene, invite_output) =
        InviteScene::start_with(Ipv4Addr::UNSPECIFIED, &["invite", "--tailscale", "laptop"]);
    assert_eq!(invite_output.exit_code, Some(0), "{invite_output:?}");

    for _ in 0..=MAX_UNADMITTED_ATTEMPT_COUNT {
        scene.collect_invite_code();
    }
}

#[test]
fn another_tailscale_device_collects_nothing_and_a_cancel_stops_the_reads() {
    let (scene, invite_output) =
        InviteScene::start_with(Ipv4Addr::UNSPECIFIED, &["invite", "--tailscale", "laptop"]);
    assert_eq!(invite_output.exit_code, Some(0), "{invite_output:?}");

    scene.write_tailscale_status(Ipv4Addr::LOCALHOST, "nPhone", "bob@example.com");
    assert_eq!(
        scene.collect_invite(None),
        build_collect_refused(CollectRefusal::NoInvite)
    );
    scene.write_tailscale_status(
        Ipv4Addr::new(100, 101, 102, 103),
        "nLaptop",
        "bob@example.com",
    );
    assert_eq!(
        scene.collect_invite(None),
        build_collect_refused(CollectRefusal::NotOverTailscale)
    );
    std::fs::write(
        scene
            .test_home_directory
            .path()
            .join("tailscale-status.json"),
        "no status",
    )
    .expect("the status is damaged");
    assert_eq!(
        scene.collect_invite(None),
        build_collect_refused(CollectRefusal::TailscaleNotReadable)
    );
    assert_eq!(scene.count_tailscale_runs(), 4);

    assert_eq!(
        scene.run_koshi(&["invite", "--cancel"]).standard_output,
        "1 invite was cancelled.\n"
    );
    assert_eq!(
        scene.collect_invite(None),
        build_collect_refused(CollectRefusal::NoInvite)
    );
    assert_eq!(
        scene.count_tailscale_runs(),
        4,
        "with no invite for a Tailscale device, the router does not ask Tailscale"
    );
}

#[test]
fn a_device_that_cannot_be_invited_opens_no_port() {
    let (scene, invite_output) =
        InviteScene::start_with(Ipv4Addr::UNSPECIFIED, &["invite", "--tailscale", "tablet"]);
    assert_eq!(
        invite_output,
        KoshiRunOutput {
            standard_output: String::new(),
            standard_error: "koshi: no Tailscale device is named tablet; `tailscale status` lists \
                             the devices. To let the device in with a code instead, run `koshi \
                             invite`\n"
                .to_string(),
            exit_code: Some(RUNTIME_ACTION_EXIT_CODE),
        }
    );

    scene.write_tailscale_status(Ipv4Addr::LOCALHOST, "nLaptop", "eve@example.com");
    let machine_name = scene.read_host_name();
    assert_eq!(
        scene.run_koshi(&["invite", "--tailscale", "laptop"]),
        KoshiRunOutput {
            standard_output: String::new(),
            standard_error: format!(
                "koshi: laptop (eve@example.com) and {machine_name} do not have the same owner in \
                 Tailscale. To let it in, give its whole name: `--tailscale \
                 laptop.example-tailnet.ts.net`\n"
            ),
            exit_code: Some(RUNTIME_ACTION_EXIT_CODE),
        }
    );
    TcpStream::connect((Ipv4Addr::LOCALHOST, scene.remote_listen_address.port()))
        .expect_err("the port stays closed");
}

#[test]
fn a_port_outside_tailscale_makes_no_invite_and_names_the_addresses_that_work() {
    let scene = InviteScene::with_free_port_on(Ipv4Addr::LOCALHOST);
    scene.write_tailscale_status(
        Ipv4Addr::new(100, 101, 102, 103),
        "nLaptop",
        "bob@example.com",
    );
    let listen_address = scene.remote_listen_address;
    let port = listen_address.port();

    assert_eq!(
        scene.run_koshi(&["invite", "--tailscale", "laptop"]),
        KoshiRunOutput {
            standard_output: String::new(),
            standard_error: format!(
                "koshi: the router listens on {listen_address}, which is not a Tailscale address \
                 of this machine. Set remote-listen in koshi.kdl to 100.101.102.103:{port} or \
                 0.0.0.0:{port}, then run this command again\n"
            ),
            exit_code: Some(RUNTIME_ACTION_EXIT_CODE),
        }
    );
    assert_eq!(
        scene.run_koshi(&["invite", "--cancel"]).standard_output,
        "no invite was waiting.\n"
    );
}

#[test]
fn the_router_answers_others_while_tailscale_is_slow() {
    let (scene, invite_output) =
        InviteScene::start_with(Ipv4Addr::UNSPECIFIED, &["invite", "--tailscale", "laptop"]);
    assert_eq!(invite_output.exit_code, Some(0), "{invite_output:?}");
    let hold_file_path = scene.test_home_directory.path().join("tailscale-hold");
    std::fs::write(&hold_file_path, "").expect("the hold file is written");

    let collect_answer = std::thread::scope(|scope| {
        let collecting_device = scope.spawn(|| scene.collect_invite(None));
        let wait_deadline = Instant::now() + WAIT_DURATION;
        while scene.count_tailscale_runs() < 2 {
            assert!(Instant::now() < wait_deadline, "the collect runs tailscale");
            std::thread::sleep(POLL_INTERVAL_DURATION);
        }

        // The router ends the stand-in after 5 seconds. A router that waits for it
        // gives this answer after that, and the device then gets no code.
        scene.read_certificate_fingerprint();
        std::fs::remove_file(&hold_file_path).expect("the hold file goes");
        collecting_device.join().expect("the device ends")
    });

    assert!(
        matches!(collect_answer, RemoteServerFrame::InviteCollected { .. }),
        "{collect_answer:?}"
    );
}
