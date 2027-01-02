//! The forwards that a pane asks this terminal to carry: the rule for each kind
//! of forward, each answer of a question, a question that nobody answers, a
//! permission that ends, and a link that drops.

use std::fs;
use std::io::{Read, Write};
use std::sync::mpsc::Receiver;
#[cfg(unix)]
use std::sync::{Arc, Mutex};

#[cfg(unix)]
use koshi_core::action::ClientActionKind;
use koshi_core::notification::NotificationSubject;
use koshi_ipc::protocol::{ConnectionToken, IpcRequest};

use super::*;
use crate::attach::forward_worker::ForwardWorkerJob;
use crate::attach::tests::{
    build_local_home, build_saved_remote_home, build_test_uplink, TestRemoteHome,
};
#[cfg(unix)]
use crate::input::tests::build_client_viewing;
#[cfg(unix)]
use crate::mouse::tests::{build_mouse_frame, build_plain_mouse_pane};
#[cfg(unix)]
use koshi_renderer::notification::QuestionKind;

/// The longest a test waits for the config write.
const SAVE_WAIT_DURATION: Duration = Duration::from_secs(5);

/// The pane every test forward comes from, shown as `pane …a1b2`.
fn build_test_pane_id() -> PaneId {
    PaneId::from_uuid(uuid::Uuid::from_u128(0xa1b2))
}

/// A TCP listen end on `bind_address` and port 8055.
fn build_tcp_listen_end(bind_address: Option<&str>) -> ForwardListenEnd {
    ForwardListenEnd::Tcp {
        bind_address: bind_address.map(str::to_string),
        port: 8055,
    }
}

/// A TCP connect end.
fn build_tcp_connect_end(host: &str, port: u16) -> ForwardConnectEnd {
    ForwardConnectEnd::Tcp {
        host: host.to_string(),
        port,
    }
}

/// The path names of `socket_path` from the root.
fn split_socket_path(socket_path: &str) -> Vec<String> {
    socket_path
        .trim_start_matches('/')
        .split('/')
        .map(str::to_string)
        .collect()
}

/// A `-L` forward that listens on `listen_end` and connects to port 22 of the
/// session machine.
fn build_viewer_listen_forward(listen_end: ForwardListenEnd) -> RequestedForward {
    RequestedForward {
        forward_start_request_id: 7,
        pane_id: build_test_pane_id(),
        direction: ForwardDirection::ViewerListen,
        listen_end,
        connect_end: build_tcp_connect_end("localhost", 22),
    }
}

/// A `-R` forward numbered `forward_start_request_id` that connects to
/// `connect_end` on this machine.
fn build_router_listen_forward(
    forward_start_request_id: u64,
    connect_end: ForwardConnectEnd,
) -> RequestedForward {
    RequestedForward {
        forward_start_request_id,
        pane_id: build_test_pane_id(),
        direction: ForwardDirection::RouterListen,
        listen_end: build_tcp_listen_end(None),
        connect_end,
    }
}

/// The rule for `requested_forward` from `desk`, which may connect to
/// `localhost:3000` with no question.
fn resolve_test_rule(requested_forward: &RequestedForward) -> ForwardStartRule {
    resolve_forward_start_rule(requested_forward, "desk", &["localhost:3000".to_string()])
}

/// The rule that asks `request_text`, with `Always` for `rememberable_target`.
fn build_ask_rule(request_text: &str, rememberable_target: Option<&str>) -> ForwardStartRule {
    ForwardStartRule::Ask {
        request_text: request_text.to_string(),
        rememberable_target: rememberable_target.map(str::to_string),
    }
}

#[test]
fn a_listen_address_decides_whether_a_forward_starts_or_asks() {
    for loopback_address in [
        None,
        Some("localhost"),
        Some("127.0.0.1"),
        Some("::1"),
        Some("[::1]"),
    ] {
        assert_eq!(
            resolve_test_rule(&build_viewer_listen_forward(build_tcp_listen_end(
                loopback_address
            ))),
            ForwardStartRule::Start,
            "{loopback_address:?}"
        );
    }
    for network_address in ["*", "0.0.0.0", "[::]", "192.168.1.20", "desk.lan"] {
        assert_eq!(
            resolve_test_rule(&build_viewer_listen_forward(build_tcp_listen_end(Some(
                network_address
            )))),
            build_ask_rule(
                &format!(
                    "asks to open port 8055 of this machine to the whole network, on address \
                     {network_address}"
                ),
                None
            )
        );
    }
    for hidden_address in ["", "0.0.0.0 ", "\u{202e}1.0.0.0", "дом.lan"] {
        assert_eq!(
            resolve_test_rule(&build_viewer_listen_forward(build_tcp_listen_end(Some(
                hidden_address
            )))),
            ForwardStartRule::Refuse {
                message: UNSHOWN_NAME_TEXT.to_string()
            },
            "{hidden_address:?}"
        );
    }
}

#[test]
fn a_socket_or_a_pipe_that_listens_on_this_machine_asks() {
    assert_eq!(
        resolve_test_rule(&build_viewer_listen_forward(ForwardListenEnd::UnixSocket {
            socket_path_names: split_socket_path("/home/user/x.sock"),
        })),
        build_ask_rule(
            "asks to make the socket /home/user/x.sock on this machine",
            None
        )
    );
    assert_eq!(
        resolve_test_rule(&build_viewer_listen_forward(ForwardListenEnd::NamedPipe {
            pipe_name: "app".to_string(),
        })),
        build_ask_rule(r"asks to make the pipe \\.\pipe\app on this machine", None)
    );
    assert_eq!(
        resolve_test_rule(&build_viewer_listen_forward(ForwardListenEnd::UnixSocket {
            socket_path_names: vec!["tmp".to_string(), "a\u{1b}[2J.sock".to_string()],
        })),
        ForwardStartRule::Refuse {
            message: UNSHOWN_NAME_TEXT.to_string()
        }
    );
}

#[test]
fn a_port_of_this_machine_asks_unless_the_config_lists_that_exact_target() {
    assert_eq!(
        resolve_test_rule(&build_router_listen_forward(
            7,
            build_tcp_connect_end("LOCALHOST", 3000)
        )),
        ForwardStartRule::Start
    );
    for (host, port, forward_target) in [
        ("localhost", 3001, "localhost:3001"),
        ("127.0.0.1", 3000, "127.0.0.1:3000"),
        ("::1", 3000, "[::1]:3000"),
        ("192.168.1.20", 80, "192.168.1.20:80"),
    ] {
        assert_eq!(
            resolve_test_rule(&build_router_listen_forward(
                7,
                build_tcp_connect_end(host, port)
            )),
            build_ask_rule(
                &format!("asks to connect to {forward_target} from this machine"),
                Some(forward_target)
            )
        );
    }
    for (host, port) in [
        ("", 80),
        ("localhost", 0),
        ("localhost\u{202e}", 80),
        ("a b", 80),
    ] {
        assert_eq!(
            resolve_test_rule(&build_router_listen_forward(
                7,
                build_tcp_connect_end(host, port)
            )),
            ForwardStartRule::Refuse {
                message: UNSHOWN_NAME_TEXT.to_string()
            },
            "{host:?}:{port}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_socket_of_this_machine_asks_with_no_always() {
    let socket_directory = tempfile::tempdir().expect("create the socket folder");
    let socket_path = socket_directory.path().join("app.sock");
    let _listener =
        std::os::unix::net::UnixListener::bind(&socket_path).expect("the test socket binds");
    let socket_path_text = socket_path.to_str().expect("the path is text");
    assert_eq!(
        resolve_test_rule(&build_router_listen_forward(
            7,
            ForwardConnectEnd::UnixSocket {
                socket_path_names: split_socket_path(socket_path_text),
            }
        )),
        build_ask_rule(
            &format!("asks to connect to the socket {socket_path_text} on this machine"),
            None
        )
    );
}

#[cfg(unix)]
#[test]
fn every_path_that_leads_to_the_ssh_agent_is_refused() {
    let socket_directory = tempfile::tempdir().expect("create the socket folder");
    let build_path_text = |file_name: &str| {
        socket_directory
            .path()
            .join(file_name)
            .to_str()
            .expect("the path is text")
            .to_string()
    };
    let agent_path = build_path_text("agent.sock");
    let _agent_listener =
        std::os::unix::net::UnixListener::bind(&agent_path).expect("the agent socket binds");
    let link_path = build_path_text("link.sock");
    std::os::unix::fs::symlink(&agent_path, &link_path).expect("the link is made");
    let other_path = build_path_text("other.sock");
    let _other_listener =
        std::os::unix::net::UnixListener::bind(&other_path).expect("the other socket binds");
    let missing_path = build_path_text("missing.sock");
    let find_refusal = |connect_path: &str, agent_address: Option<&str>| {
        find_ssh_agent_refusal(
            &ForwardConnectEnd::UnixSocket {
                socket_path_names: split_socket_path(connect_path),
            },
            agent_address,
            "desk",
        )
    };
    let agent_refusal = Some(
        "A forward never connects to the ssh agent. To share it, run `koshi forward ssh-agent --remote desk` on the machine of that terminal."
            .to_string(),
    );

    assert_eq!(
        find_refusal(&agent_path, Some(&agent_path)),
        agent_refusal.clone()
    );
    assert_eq!(
        find_refusal(&link_path, Some(&agent_path)),
        agent_refusal.clone()
    );
    assert_eq!(find_refusal(&agent_path, Some(&link_path)), agent_refusal);
    assert_eq!(find_refusal(&other_path, Some(&agent_path)), None);
    assert_eq!(find_refusal(&other_path, Some(&missing_path)), None);
    assert_eq!(find_refusal(&other_path, None), None);
    assert_eq!(
        find_refusal(&missing_path, Some(&agent_path)),
        Some(format!(
            "{missing_path} on the machine of that terminal cannot be read: No such file or \
             directory (os error 2)"
        ))
    );
    assert_eq!(
        find_ssh_agent_refusal(
            &ForwardConnectEnd::NamedPipe {
                pipe_name: "app".to_string()
            },
            None,
            "desk"
        ),
        Some("the machine of that terminal has no named pipes".to_string())
    );
}

#[cfg(unix)]
#[test]
fn a_socket_path_resolves_to_the_file_its_links_lead_to_outside_every_session_folder() {
    let test_directory = tempfile::tempdir().expect("create the test folder");
    let real_directory = fs::canonicalize(test_directory.path()).expect("the folder resolves");
    let session_folders_directory = real_directory.join("koshi");
    let mounted_path = session_folders_directory.join("desk").join("app.sock");
    fs::create_dir_all(mounted_path.parent().expect("the path has a folder"))
        .expect("create the session folder");
    let local_path = real_directory.join("local.sock");
    let local_link_path = real_directory.join("local-link.sock");
    let mounted_link_path = real_directory.join("mounted-link.sock");
    let link_in_mount_path = session_folders_directory.join("desk").join("link.sock");
    fs::write(&mounted_path, "").expect("the mounted file is made");
    fs::write(&local_path, "").expect("the local file is made");
    for (target_path, link_path) in [
        (&local_path, &local_link_path),
        (&mounted_path, &mounted_link_path),
        (&local_path, &link_in_mount_path),
    ] {
        std::os::unix::fs::symlink(target_path, link_path).expect("the link is made");
    }
    let get_path_text =
        |path: &std::path::Path| path.to_str().expect("the path is text").to_string();
    let local_names = split_socket_path(&get_path_text(&local_path));

    for resolved_path in [&local_path, &local_link_path, &link_in_mount_path] {
        assert_eq!(
            list_real_path_names(&get_path_text(resolved_path), &session_folders_directory),
            Ok(local_names.clone())
        );
    }
    for refused_path in [&mounted_path, &mounted_link_path] {
        let refused_text = get_path_text(refused_path);
        assert_eq!(
            list_real_path_names(&refused_text, &session_folders_directory),
            Err(format!(
                "{refused_text} is in a session folder. A forward connects only to a socket that a program on the machine of that terminal made."
            ))
        );
    }
}

#[cfg(windows)]
#[test]
fn every_name_of_an_ssh_agent_pipe_is_refused() {
    let find_refusal = |pipe_name: &str, agent_address: Option<&str>| {
        find_ssh_agent_refusal(
            &ForwardConnectEnd::NamedPipe {
                pipe_name: pipe_name.to_string(),
            },
            agent_address,
            "desk",
        )
    };
    let agent_refusal = Some(
        "A forward never connects to the ssh agent. To share it, run `koshi forward ssh-agent --remote desk` on the machine of that terminal."
            .to_string(),
    );
    assert_eq!(
        find_refusal("OpenSSH-ssh-agent", None),
        agent_refusal.clone()
    );
    assert_eq!(
        find_refusal("My-Agent", Some(r"\\.\pipe\my-agent")),
        agent_refusal.clone()
    );
    assert_eq!(
        find_refusal("my-agent", Some("//./pipe/my-agent")),
        agent_refusal
    );
    assert_eq!(find_refusal("app", Some(r"\\.\pipe\my-agent")), None);
    assert_eq!(
        find_ssh_agent_refusal(
            &ForwardConnectEnd::UnixSocket {
                socket_path_names: split_socket_path("/tmp/a.sock")
            },
            None,
            "desk"
        ),
        Some("the machine of that terminal has no Unix sockets".to_string())
    );
}

/// One attachment to `desk` that lets the server act on this machine, with a
/// forward worker whose jobs the test reads.
struct TestForwardViewer {
    client: Client,
    uplink: Uplink,
    remote_home: TestRemoteHome,
    config_directory: tempfile::TempDir,
    forward_start_requests: ForwardStartRequests,
    request_receiver: Receiver<IpcRequest>,
    forward_job_receiver: Receiver<ForwardWorkerJob>,
    incoming_receiver: Receiver<Incoming>,
}

impl TestForwardViewer {
    fn new() -> Self {
        let config_directory = tempfile::tempdir().expect("create the config folder");
        let (request_sender, request_receiver) = mpsc::channel();
        let mut uplink = build_test_uplink(request_sender);
        uplink.sent_viewer_consent.can_server_act_on_viewer = true;
        uplink.transfer_ticket = Some(ConnectionToken::generate());
        let (forward_job_sender, forward_job_receiver) = mpsc::channel();
        uplink.forward_job_sender = Some(forward_job_sender);
        let (incoming_sender, incoming_receiver) = mpsc::sync_channel(16);
        TestForwardViewer {
            client: crate::tests::build_test_client(),
            uplink,
            remote_home: build_saved_remote_home(Some("desk"), &["desk.invalid:7654"], "ab"),
            forward_start_requests: ForwardStartRequests::new(
                Some(config_directory.path().to_path_buf()),
                incoming_sender,
            ),
            config_directory,
            request_receiver,
            forward_job_receiver,
            incoming_receiver,
        }
    }

    /// Take a request to connect to port `port` of `localhost`.
    fn take_request(&mut self, forward_start_request_id: u64, port: u16) {
        self.forward_start_requests.take_forward_start_request(
            &mut self.uplink,
            &mut self.client,
            &self.remote_home.home,
            build_router_listen_forward(
                forward_start_request_id,
                build_tcp_connect_end("localhost", port),
            ),
        );
    }

    /// Give `forward_start_answer` to the question of
    /// `forward_start_request_id`, as its card does.
    fn answer(&mut self, forward_start_request_id: u64, forward_start_answer: ForwardStartAnswer) {
        self.client
            .queued_forward_start_answers
            .push((forward_start_request_id, forward_start_answer));
        self.client
            .remove_forward_start_request_notification(forward_start_request_id);
        self.forward_start_requests.apply_forward_start_answers(
            &mut self.uplink,
            &mut self.client,
            &self.remote_home.home,
        );
    }

    /// The text and the request number of every forward question that shows.
    fn list_questions(&self) -> Vec<(String, u64)> {
        self.client
            .get_notification_history()
            .list_merged_entries()
            .filter_map(|notification_entry| match notification_entry.subject {
                Some(NotificationSubject::ForwardStartRequest {
                    forward_start_request_id,
                    ..
                }) => Some((notification_entry.text.clone(), forward_start_request_id)),
                _ => None,
            })
            .collect()
    }

    /// The answers sent to the session since the last call: the request number
    /// and the refusal.
    fn take_refusals(&self) -> Vec<(u64, String)> {
        self.request_receiver
            .try_iter()
            .map(|request| match request.request_kind {
                IpcRequestKind::ForwardStartAnswer {
                    forward_start_request_id,
                    outcome: ForwardStartOutcome::Refused { message },
                } => (forward_start_request_id, message),
                other => panic!("the viewer sent an unexpected request: {other:?}"),
            })
            .collect()
    }

    /// Wait for the next probe to end, and take its answer as the
    /// attachment's loop does.
    #[cfg(unix)]
    fn settle_probe(&mut self) {
        let Ok(Incoming::SshAgentProbeEnded) =
            self.incoming_receiver.recv_timeout(SAVE_WAIT_DURATION)
        else {
            panic!("a probe ends");
        };
        self.forward_start_requests.take_ssh_agent_probe_answers(
            &mut self.uplink,
            &mut self.client,
            &self.remote_home.home,
        );
    }

    /// Take a request to connect to the Unix socket at `socket_path`.
    #[cfg(unix)]
    fn take_socket_request(&mut self, forward_start_request_id: u64, socket_path: &str) {
        self.forward_start_requests.take_forward_start_request(
            &mut self.uplink,
            &mut self.client,
            &self.remote_home.home,
            build_router_listen_forward(
                forward_start_request_id,
                ForwardConnectEnd::UnixSocket {
                    socket_path_names: split_socket_path(socket_path),
                },
            ),
        );
    }

    /// The number and the connect end of each forward that started since the
    /// last call.
    fn take_started_forwards(&self) -> Vec<(u64, ForwardConnectEnd)> {
        self.forward_job_receiver
            .try_iter()
            .map(|forward_worker_job| match forward_worker_job {
                ForwardWorkerJob::StartPaneForward {
                    forward_start_request_id,
                    connect_end,
                    ..
                } => (forward_start_request_id, connect_end),
                other => panic!("the viewer queued an unexpected job: {other:?}"),
            })
            .collect()
    }
}

#[test]
fn a_question_names_the_pane_the_server_and_the_target_and_starts_nothing() {
    let mut viewer = TestForwardViewer::new();
    viewer.take_request(7, 3000);
    viewer.take_request(8, 3001);
    viewer.take_request(7, 3002);
    assert_eq!(
        viewer.list_questions(),
        vec![
            (
                "pane …a1b2 on desk asks to connect to localhost:3000 from this machine."
                    .to_string(),
                7
            ),
            (
                "pane …a1b2 on desk asks to connect to localhost:3001 from this machine."
                    .to_string(),
                8
            ),
        ]
    );
    assert_eq!(viewer.take_started_forwards(), vec![]);
    assert_eq!(viewer.take_refusals(), vec![]);
}

#[test]
fn allow_once_starts_the_forward_and_the_next_request_asks_again() {
    let mut viewer = TestForwardViewer::new();
    viewer.take_request(7, 3000);
    viewer.answer(7, ForwardStartAnswer::AllowOnce);
    assert_eq!(
        viewer.take_started_forwards(),
        vec![(7, build_tcp_connect_end("localhost", 3000))]
    );
    viewer.take_request(8, 3000);
    assert_eq!(viewer.take_started_forwards(), vec![]);
    assert_eq!(viewer.list_questions().len(), 1);
    assert_eq!(viewer.take_refusals(), vec![]);
    assert!(!viewer.config_directory.path().join("koshi.kdl").exists());
}

#[cfg(unix)]
#[test]
fn a_link_that_changes_after_the_question_changes_nothing_and_a_socket_that_goes_is_refused() {
    let socket_directory = tempfile::tempdir().expect("create the socket folder");
    let real_directory = fs::canonicalize(socket_directory.path()).expect("the folder resolves");
    let app_path = real_directory.join("app.sock");
    let other_path = real_directory.join("other.sock");
    let link_path = real_directory.join("link.sock");
    let _app_socket = TestSocket::bind(&app_path, b"HTTP/");
    let _other_socket = TestSocket::bind(&other_path, b"HTTP/");
    std::os::unix::fs::symlink(&app_path, &link_path).expect("the link is made");
    let app_path_text = app_path.to_str().expect("the path is text");
    let build_link_forward = |forward_start_request_id| {
        build_router_listen_forward(
            forward_start_request_id,
            ForwardConnectEnd::UnixSocket {
                socket_path_names: split_socket_path(link_path.to_str().expect("text")),
            },
        )
    };
    let mut viewer = TestForwardViewer::new();
    for forward_start_request_id in [7, 8] {
        viewer.forward_start_requests.take_forward_start_request(
            &mut viewer.uplink,
            &mut viewer.client,
            &viewer.remote_home.home,
            build_link_forward(forward_start_request_id),
        );
    }
    let question_text = format!(
        "pane …a1b2 on desk asks to connect to the socket {app_path_text} on this machine."
    );
    assert_eq!(
        viewer.list_questions(),
        vec![(question_text.clone(), 7), (question_text, 8)]
    );

    fs::remove_file(&link_path).expect("the link goes");
    std::os::unix::fs::symlink(&other_path, &link_path).expect("the link leads elsewhere");
    viewer.answer(7, ForwardStartAnswer::AllowOnce);
    viewer.settle_probe();
    assert_eq!(
        viewer.take_started_forwards(),
        vec![(
            7,
            ForwardConnectEnd::UnixSocket {
                socket_path_names: split_socket_path(app_path_text)
            }
        )]
    );

    fs::remove_file(&app_path).expect("the socket goes");
    viewer.answer(8, ForwardStartAnswer::AllowOnce);
    assert_eq!(viewer.take_started_forwards(), vec![]);
    assert_eq!(
        viewer.take_refusals(),
        vec![(
            8,
            format!(
                "{app_path_text} on the machine of that terminal cannot be read: No such file or \
                 directory (os error 2)"
            )
        )]
    );
}

#[test]
fn always_starts_the_forward_and_allows_that_target_alone() {
    let mut viewer = TestForwardViewer::new();
    viewer.take_request(7, 3000);
    viewer.answer(7, ForwardStartAnswer::AlwaysAllowTarget);
    viewer.take_request(8, 3000);
    assert_eq!(
        viewer.take_started_forwards(),
        vec![
            (7, build_tcp_connect_end("localhost", 3000)),
            (8, build_tcp_connect_end("localhost", 3000)),
        ]
    );
    viewer.take_request(9, 3001);
    assert_eq!(viewer.take_started_forwards(), vec![]);
    assert_eq!(viewer.list_questions().len(), 1);

    let Ok(Incoming::RemoteServerListSaveFinished {
        list_key: RemoteServerListKey::AllowForwardTargets,
        save_failure_detail: None,
    }) = viewer.incoming_receiver.recv_timeout(SAVE_WAIT_DURATION)
    else {
        panic!("the target is saved");
    };
    let config_text = fs::read_to_string(viewer.config_directory.path().join("koshi.kdl"))
        .expect("Always writes the viewer config");
    assert!(
        config_text.ends_with(
            "\nremote-server \"desk\" {\n    allow-forward-targets \"localhost:3000\"\n}\n"
        ),
        "{config_text}"
    );
}

#[test]
fn deny_and_no_answer_refuse_the_forward() {
    let mut viewer = TestForwardViewer::new();
    viewer.take_request(7, 3000);
    viewer.answer(7, ForwardStartAnswer::Deny);
    assert_eq!(
        viewer.take_refusals(),
        vec![(
            7,
            "the person at that terminal denied the forward".to_string()
        )]
    );

    let asked_at = Instant::now();
    viewer.take_request(8, 3000);
    let wakeup_duration = viewer
        .forward_start_requests
        .compute_next_wakeup(asked_at)
        .expect("a question waits");
    assert!(wakeup_duration >= FORWARD_START_ANSWER_TIMEOUT);
    viewer
        .forward_start_requests
        .expire_forward_start_questions(
            &mut viewer.uplink,
            &mut viewer.client,
            asked_at + FORWARD_START_ANSWER_TIMEOUT - Duration::from_secs(1),
        );
    assert_eq!(viewer.take_refusals(), vec![]);
    viewer
        .forward_start_requests
        .expire_forward_start_questions(
            &mut viewer.uplink,
            &mut viewer.client,
            asked_at + wakeup_duration,
        );
    assert_eq!(
        viewer.take_refusals(),
        vec![(8, "nobody answered the question in 30 seconds".to_string())]
    );
    assert_eq!(viewer.list_questions(), vec![]);
    assert_eq!(viewer.take_started_forwards(), vec![]);
    assert_eq!(
        viewer
            .forward_start_requests
            .compute_next_wakeup(Instant::now()),
        None
    );
}

#[test]
fn a_permission_that_ends_refuses_each_waiting_forward_and_every_new_one() {
    let mut viewer = TestForwardViewer::new();
    viewer.take_request(7, 3000);
    viewer
        .forward_start_requests
        .refuse_without_permission(&mut viewer.uplink, &mut viewer.client);
    assert_eq!(viewer.take_refusals(), vec![]);

    viewer.uplink.sent_viewer_consent.can_server_act_on_viewer = false;
    viewer
        .forward_start_requests
        .refuse_without_permission(&mut viewer.uplink, &mut viewer.client);
    viewer.take_request(8, 3000);
    assert_eq!(
        viewer.take_refusals(),
        vec![
            (7, REMOTE_ACTIONS_OFF_TEXT.to_string()),
            (8, REMOTE_ACTIONS_OFF_TEXT.to_string()),
        ]
    );
    assert_eq!(viewer.list_questions(), vec![]);
}

#[test]
fn a_command_that_ends_takes_its_question_away_and_nothing_starts() {
    let mut viewer = TestForwardViewer::new();
    viewer.take_request(7, 3000);
    viewer.take_request(8, 3001);

    viewer
        .forward_start_requests
        .withdraw_forward_start(&mut viewer.client, 7);

    let list_question_ids = |viewer: &TestForwardViewer| -> Vec<u64> {
        viewer
            .list_questions()
            .into_iter()
            .map(|(_, forward_start_request_id)| forward_start_request_id)
            .collect()
    };
    assert_eq!(list_question_ids(&viewer), [8]);
    viewer.answer(7, ForwardStartAnswer::AlwaysAllowTarget);
    assert_eq!(viewer.take_started_forwards(), vec![]);

    // A resync names the requests that still wait in the session.
    viewer
        .forward_start_requests
        .withdraw_unlisted_forward_starts(
            &mut viewer.client,
            &[ViewerRequest::ForwardStart {
                forward_start_request_id: 8,
            }],
        );
    assert_eq!(list_question_ids(&viewer), [8]);
    viewer
        .forward_start_requests
        .withdraw_unlisted_forward_starts(
            &mut viewer.client,
            &[ViewerRequest::OpenOnViewer {
                open_on_viewer_request_id: 8,
            }],
        );
    assert_eq!(list_question_ids(&viewer), Vec::<u64>::new());
    assert_eq!(viewer.take_refusals(), vec![]);
}

#[test]
fn a_link_that_drops_takes_the_question_and_its_answer_with_it() {
    let mut viewer = TestForwardViewer::new();
    viewer.take_request(7, 3000);
    viewer
        .client
        .queued_forward_start_answers
        .push((7, ForwardStartAnswer::AllowOnce));
    viewer
        .forward_start_requests
        .drop_forward_start_questions(&mut viewer.client);
    assert_eq!(viewer.list_questions(), vec![]);

    // The restarted session numbers its requests from the start again.
    viewer.take_request(7, 3001);
    viewer.forward_start_requests.apply_forward_start_answers(
        &mut viewer.uplink,
        &mut viewer.client,
        &viewer.remote_home.home,
    );
    assert_eq!(viewer.take_started_forwards(), vec![]);
    assert_eq!(viewer.take_refusals(), vec![]);
    assert_eq!(viewer.list_questions().len(), 1);
}

#[test]
fn a_terminal_of_this_machine_carries_no_forward() {
    let mut viewer = TestForwardViewer::new();
    viewer.forward_start_requests.take_forward_start_request(
        &mut viewer.uplink,
        &mut viewer.client,
        &build_local_home(),
        build_viewer_listen_forward(build_tcp_listen_end(None)),
    );
    assert_eq!(
        viewer.take_refusals(),
        vec![(7, "the terminal has no server to forward to".to_string())]
    );
    assert_eq!(viewer.take_started_forwards(), vec![]);
}

/// A Unix socket that reads the key list request of each connection and sends
/// its current answer, or nothing for an empty one, with the connection held
/// open.
#[cfg(unix)]
struct TestSocket {
    answer_bytes: Arc<Mutex<Vec<u8>>>,
    /// The request each connection sent.
    requests: Receiver<[u8; 5]>,
}

#[cfg(unix)]
impl TestSocket {
    fn bind(socket_path: &std::path::Path, answer_bytes: &[u8]) -> Self {
        let listener =
            std::os::unix::net::UnixListener::bind(socket_path).expect("the socket binds");
        let answer_bytes = Arc::new(Mutex::new(answer_bytes.to_vec()));
        let current_answer_bytes = Arc::clone(&answer_bytes);
        let (request_sender, requests) = mpsc::channel();
        std::thread::spawn(move || {
            let mut silent_streams = Vec::new();
            for stream in listener.incoming() {
                let mut stream = stream.expect("a connection arrives");
                let mut request_bytes = [0_u8; 5];
                stream
                    .read_exact(&mut request_bytes)
                    .expect("the request arrives");
                let _ = request_sender.send(request_bytes);
                let answer_bytes = current_answer_bytes.lock().expect("the answer").clone();
                if answer_bytes.is_empty() {
                    silent_streams.push(stream);
                } else {
                    stream
                        .write_all(&answer_bytes)
                        .expect("the answer goes out");
                }
            }
        });
        TestSocket {
            answer_bytes,
            requests,
        }
    }
}

/// A folder for test sockets, with no link in its path.
#[cfg(unix)]
fn create_socket_folder() -> (tempfile::TempDir, std::path::PathBuf) {
    let socket_directory = tempfile::tempdir().expect("create the socket folder");
    let real_directory = fs::canonicalize(socket_directory.path()).expect("the folder resolves");
    (socket_directory, real_directory)
}

/// The connect end of the Unix socket at `socket_path`.
#[cfg(unix)]
fn build_socket_connect_end(socket_path: &str) -> ForwardConnectEnd {
    ForwardConnectEnd::UnixSocket {
        socket_path_names: split_socket_path(socket_path),
    }
}

/// The question about the socket at `socket_path`.
#[cfg(unix)]
fn build_socket_question_text(socket_path: &str) -> String {
    format!("pane …a1b2 on desk asks to connect to the socket {socket_path} on this machine.")
}

#[cfg(unix)]
#[test]
fn nothing_reaches_a_socket_before_the_person_allows_its_forward() {
    let (_socket_directory, real_directory) = create_socket_folder();
    let socket_path = real_directory.join("agent.sock");
    let test_socket = TestSocket::bind(&socket_path, &[0, 0, 0, 5, 12]);
    let socket_path = socket_path.to_str().expect("text");
    let mut viewer = TestForwardViewer::new();

    viewer.take_socket_request(7, socket_path);
    assert_eq!(
        viewer.list_questions(),
        vec![(build_socket_question_text(socket_path), 7)]
    );
    viewer.answer(7, ForwardStartAnswer::Deny);

    assert!(viewer
        .incoming_receiver
        .recv_timeout(Duration::from_millis(200))
        .is_err());
    assert!(test_socket.requests.try_recv().is_err());
    assert_eq!(
        viewer.take_refusals(),
        vec![(
            7,
            "the person at that terminal denied the forward".to_string()
        )]
    );
}

#[cfg(unix)]
#[test]
fn an_allowed_socket_that_answers_as_an_ssh_agent_is_refused() {
    let (_socket_directory, real_directory) = create_socket_folder();
    // SSH_AGENT_IDENTITIES_ANSWER with no key, and SSH_AGENT_FAILURE.
    for (forward_start_request_id, answer_bytes) in
        [(7, &[0, 0, 0, 5, 12][..]), (8, &[0, 0, 0, 1, 5][..])]
    {
        let socket_path = real_directory.join(format!("agent-{forward_start_request_id}.sock"));
        let test_socket = TestSocket::bind(&socket_path, answer_bytes);
        let mut viewer = TestForwardViewer::new();
        viewer.take_socket_request(
            forward_start_request_id,
            socket_path.to_str().expect("text"),
        );
        viewer.answer(forward_start_request_id, ForwardStartAnswer::AllowOnce);
        viewer.settle_probe();

        assert_eq!(test_socket.requests.try_recv(), Ok([0, 0, 0, 1, 11]));
        assert_eq!(viewer.list_questions(), vec![]);
        assert_eq!(viewer.take_started_forwards(), vec![]);
        assert_eq!(
            viewer.take_refusals(),
            vec![(forward_start_request_id, format_ssh_agent_refusal("desk"))]
        );
    }
}

#[cfg(unix)]
#[test]
fn an_allowed_socket_that_is_no_agent_starts() {
    let (_socket_directory, real_directory) = create_socket_folder();
    let socket_path = real_directory.join("app.sock");
    let _test_socket = TestSocket::bind(&socket_path, b"HTTP/");
    let socket_path = socket_path.to_str().expect("text");
    let mut viewer = TestForwardViewer::new();

    viewer.take_socket_request(7, socket_path);
    viewer.answer(7, ForwardStartAnswer::AllowOnce);
    viewer.settle_probe();

    assert_eq!(
        viewer.take_started_forwards(),
        vec![(7, build_socket_connect_end(socket_path))]
    );
    assert_eq!(viewer.list_questions(), vec![]);
    assert_eq!(viewer.take_refusals(), vec![]);
}

#[cfg(unix)]
#[test]
fn a_socket_that_is_not_proven_either_way_asks_again_and_then_starts() {
    let (_socket_directory, real_directory) = create_socket_folder();
    let silent_path = real_directory.join("silent.sock");
    let _silent_socket = TestSocket::bind(&silent_path, b"");
    // The file of a socket that nothing listens on.
    let closed_path = real_directory.join("closed.sock");
    drop(std::os::unix::net::UnixListener::bind(&closed_path).expect("the socket binds"));

    for socket_path in [&silent_path, &closed_path] {
        let socket_path = socket_path.to_str().expect("text");
        let mut viewer = TestForwardViewer::new();
        viewer.take_socket_request(7, socket_path);
        viewer.answer(7, ForwardStartAnswer::AllowOnce);
        viewer.settle_probe();
        assert_eq!(
            viewer.list_questions(),
            vec![(
                format!(
                    "{} koshi could not tell whether this is an ssh agent.",
                    build_socket_question_text(socket_path)
                ),
                7
            )]
        );
        assert_eq!(viewer.take_started_forwards(), vec![]);

        viewer.answer(7, ForwardStartAnswer::AllowOnce);
        viewer.settle_probe();

        assert_eq!(
            viewer.take_started_forwards(),
            vec![(7, build_socket_connect_end(socket_path))]
        );
        assert_eq!(viewer.list_questions(), vec![]);
        assert_eq!(viewer.take_refusals(), vec![]);
    }
}

#[cfg(unix)]
#[test]
fn a_socket_that_answers_as_an_agent_after_the_second_question_is_refused() {
    let (_socket_directory, real_directory) = create_socket_folder();
    let socket_path = real_directory.join("app.sock");
    let test_socket = TestSocket::bind(&socket_path, b"");
    let socket_path = socket_path.to_str().expect("text");
    let mut viewer = TestForwardViewer::new();
    viewer.take_socket_request(7, socket_path);
    viewer.answer(7, ForwardStartAnswer::AllowOnce);
    viewer.settle_probe();

    *test_socket.answer_bytes.lock().expect("the answer") = vec![0, 0, 0, 5, 12];
    viewer.answer(7, ForwardStartAnswer::AllowOnce);
    viewer.settle_probe();

    assert_eq!(viewer.take_started_forwards(), vec![]);
    assert_eq!(
        viewer.take_refusals(),
        vec![(7, format_ssh_agent_refusal("desk"))]
    );
}

/// Where a forward to a socket waits.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
enum HeldStage {
    FirstQuestion,
    RunningProbe,
    SecondQuestion,
}

/// What ends a forward that waits, other than an answer of `Allow once`.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
enum ForwardEnd {
    Deny,
    Expiry,
    PermissionOff,
    Withdrawal,
    Resync,
    LinkDrop,
}

#[cfg(unix)]
#[test]
fn a_forward_ends_the_same_way_at_every_stage_it_waits_at() {
    let (_socket_directory, real_directory) = create_socket_folder();
    let app_path = real_directory.join("app.sock");
    let _app_socket = TestSocket::bind(&app_path, b"HTTP/");
    // Nothing listens on this file: its probe asks the second question.
    let closed_path = real_directory.join("closed.sock");
    drop(std::os::unix::net::UnixListener::bind(&closed_path).expect("the socket binds"));

    for held_stage in [
        HeldStage::FirstQuestion,
        HeldStage::RunningProbe,
        HeldStage::SecondQuestion,
    ] {
        for forward_end in [
            ForwardEnd::Deny,
            ForwardEnd::Expiry,
            ForwardEnd::PermissionOff,
            ForwardEnd::Withdrawal,
            ForwardEnd::Resync,
            ForwardEnd::LinkDrop,
        ] {
            // A running probe has no question to deny.
            if matches!(
                (held_stage, forward_end),
                (HeldStage::RunningProbe, ForwardEnd::Deny)
            ) {
                continue;
            }
            let socket_path = match held_stage {
                HeldStage::SecondQuestion => &closed_path,
                HeldStage::FirstQuestion | HeldStage::RunningProbe => &app_path,
            };
            let mut viewer = TestForwardViewer::new();
            viewer.take_socket_request(7, socket_path.to_str().expect("text"));
            if !matches!(held_stage, HeldStage::FirstQuestion) {
                viewer.answer(7, ForwardStartAnswer::AllowOnce);
            }
            if matches!(held_stage, HeldStage::SecondQuestion) {
                viewer.settle_probe();
            }

            let requests = &mut viewer.forward_start_requests;
            let expected_refusal = match forward_end {
                ForwardEnd::Deny => {
                    viewer.answer(7, ForwardStartAnswer::Deny);
                    Some("the person at that terminal denied the forward")
                }
                ForwardEnd::Expiry => {
                    requests.expire_forward_start_questions(
                        &mut viewer.uplink,
                        &mut viewer.client,
                        Instant::now() + FORWARD_START_ANSWER_TIMEOUT,
                    );
                    Some("nobody answered the question in 30 seconds")
                }
                ForwardEnd::PermissionOff => {
                    viewer.uplink.sent_viewer_consent.can_server_act_on_viewer = false;
                    requests.refuse_without_permission(&mut viewer.uplink, &mut viewer.client);
                    Some(REMOTE_ACTIONS_OFF_TEXT)
                }
                ForwardEnd::Withdrawal => {
                    requests.withdraw_forward_start(&mut viewer.client, 7);
                    None
                }
                ForwardEnd::Resync => {
                    requests.withdraw_unlisted_forward_starts(&mut viewer.client, &[]);
                    None
                }
                ForwardEnd::LinkDrop => {
                    requests.drop_forward_start_questions(&mut viewer.client);
                    None
                }
            };
            if matches!(held_stage, HeldStage::RunningProbe) {
                viewer.settle_probe();
            }

            let stage = format!("{held_stage:?} {forward_end:?}");
            let expected_refusals: Vec<(u64, String)> = expected_refusal
                .map(|refusal| (7, refusal.to_string()))
                .into_iter()
                .collect();
            assert_eq!(viewer.take_refusals(), expected_refusals, "{stage}");
            assert_eq!(viewer.list_questions(), vec![], "{stage}");
            assert_eq!(viewer.take_started_forwards(), vec![], "{stage}");
        }
    }
}

#[cfg(unix)]
#[test]
fn the_probe_of_a_request_that_is_gone_starts_no_newer_request_of_its_socket() {
    let (_socket_directory, real_directory) = create_socket_folder();
    let socket_path = real_directory.join("app.sock");
    let _test_socket = TestSocket::bind(&socket_path, b"HTTP/");
    let socket_path = socket_path.to_str().expect("text");
    let mut viewer = TestForwardViewer::new();
    viewer.take_socket_request(7, socket_path);
    viewer.answer(7, ForwardStartAnswer::AllowOnce);
    viewer
        .forward_start_requests
        .drop_forward_start_questions(&mut viewer.client);

    // The restarted session numbers its requests from the start again.
    viewer.take_socket_request(7, socket_path);
    viewer.settle_probe();

    assert_eq!(viewer.take_started_forwards(), vec![]);
    assert_eq!(viewer.take_refusals(), vec![]);
    assert_eq!(viewer.list_questions().len(), 1);
}

#[cfg(unix)]
#[test]
fn the_second_question_shows_a_toast_after_the_center_of_the_first_one_closed() {
    let (_socket_directory, real_directory) = create_socket_folder();
    let closed_path = real_directory.join("closed.sock");
    drop(std::os::unix::net::UnixListener::bind(&closed_path).expect("the socket binds"));
    let pane_id = PaneId::new();
    let mouse_frame = build_mouse_frame(&[build_plain_mouse_pane(pane_id)], Some(pane_id));
    let mut viewer = TestForwardViewer::new();
    viewer.client = build_client_viewing(&mouse_frame);
    viewer.client.client_config.should_reduce_motion = true;
    viewer.take_socket_request(7, closed_path.to_str().expect("text"));
    viewer.client.apply_client_action(
        ClientActionKind::ToggleNotificationCenter,
        Some(&mouse_frame),
    );

    // The path of the socket makes the card's rows depend on the temporary
    // directory: each `y` shows its next rows, and the one after its last row
    // answers.
    for _ in 0..8 {
        let mouse_frame = crate::notification_center::tests::paint_center_frame(&mut viewer.client);
        viewer
            .client
            .apply_client_action(ClientActionKind::AcceptSelectedQuestion, Some(&mouse_frame));
    }
    assert!(!viewer
        .client
        .get_notification_history()
        .is_notification_center_open());
    viewer.forward_start_requests.apply_forward_start_answers(
        &mut viewer.uplink,
        &mut viewer.client,
        &viewer.remote_home.home,
    );
    viewer.settle_probe();

    assert_eq!(
        viewer
            .client
            .get_notification_history()
            .find_toast_question_kind(),
        Some(QuestionKind::ForwardStart)
    );
}

/// What [`probe_ssh_agent`] gives for a local socket or pipe that reads the
/// request, sends `answer_bytes` and closes.
fn probe_answering_socket(answer_bytes: &'static [u8]) -> SshAgentProbeAnswer {
    let socket_directory = tempfile::tempdir().expect("create the socket folder");
    #[cfg(unix)]
    let socket_address = socket_directory
        .path()
        .join("probe.sock")
        .to_str()
        .expect("the path is text")
        .to_string();
    #[cfg(windows)]
    let socket_address = format!(
        "koshi-probe-test-{}",
        socket_directory
            .path()
            .file_name()
            .expect("the folder has a name")
            .to_string_lossy()
    );
    let listener = koshi_ipc::transport::Listener::bind(&socket_address).expect("it binds");
    let server_thread = std::thread::spawn(move || {
        let (mut reader, mut writer) = listener.accept().expect("the probe connects").split_raw();
        let mut request_bytes = [0_u8; 5];
        reader
            .read_exact(&mut request_bytes)
            .expect("the request arrives");
        writer.write_all(answer_bytes).expect("the answer goes out");
    });
    let probe_answer = probe_ssh_agent(&socket_address);
    server_thread.join().expect("the server ends");
    probe_answer
}

#[test]
fn only_an_answer_of_the_agent_protocol_with_its_length_is_an_agent() {
    let answer_table: [(&'static [u8], SshAgentProbeAnswer); 8] = [
        (&[0, 0, 0, 5, 12], SshAgentProbeAnswer::Agent),
        (&[0, 0, 1, 0, 12], SshAgentProbeAnswer::Agent),
        (&[0, 0, 0, 1, 5], SshAgentProbeAnswer::Agent),
        (&[0, 0, 0, 4, 12], SshAgentProbeAnswer::NotAgent),
        (&[0, 0, 0, 2, 5], SshAgentProbeAnswer::NotAgent),
        (b"HTTP/1.1 400", SshAgentProbeAnswer::NotAgent),
        (&[0, 0, 0], SshAgentProbeAnswer::NotAgent),
        (&[], SshAgentProbeAnswer::NotAgent),
    ];
    for (answer_bytes, probe_answer) in answer_table {
        assert_eq!(
            probe_answering_socket(answer_bytes),
            probe_answer,
            "{answer_bytes:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_socket_path_that_cannot_be_read_asks_first_and_is_refused_once_allowed() {
    let (_socket_directory, real_directory) = create_socket_folder();
    let missing_path = real_directory.join("missing.sock");
    let missing_path = missing_path.to_str().expect("text");
    let plain_file_path = real_directory.join("notes.txt");
    fs::write(&plain_file_path, b"notes").expect("the plain file writes");
    let under_file_path = plain_file_path.join("x");
    let under_file_path = under_file_path.to_str().expect("text");
    let mut viewer = TestForwardViewer::new();

    viewer.take_socket_request(7, missing_path);
    viewer.take_socket_request(8, under_file_path);
    assert_eq!(
        viewer.list_questions(),
        vec![
            (build_socket_question_text(missing_path), 7),
            (build_socket_question_text(under_file_path), 8),
        ]
    );
    assert_eq!(viewer.take_refusals(), vec![]);

    viewer.answer(7, ForwardStartAnswer::AllowOnce);
    viewer.answer(8, ForwardStartAnswer::Deny);
    assert_eq!(viewer.take_started_forwards(), vec![]);
    assert_eq!(
        viewer.take_refusals(),
        vec![
            (
                7,
                format!(
                    "{missing_path} on the machine of that terminal cannot be read: No such file \
                     or directory (os error 2)"
                )
            ),
            (
                8,
                "the person at that terminal denied the forward".to_string()
            ),
        ]
    );
}
