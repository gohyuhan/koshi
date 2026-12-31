//! The question about a forward that a pane asks the viewer machine to carry,
//! answered on a real terminal, and the end of that forward when the viewer
//! takes its permission away. A link to a port that is forwarded already opens
//! with no question.
//!
//! A `koshi join --remote desk` client on a pseudo terminal runs
//! `koshi forward -R` in its pane. The forward reaches an echo server that
//! stands for a server on the viewer machine.

mod common;

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use koshi_ipc::remote_tokens::TokenScope;
use koshi_test_support::tcp_port::find_unassigned_port;

use common::saved_desk::{
    format_screen, wait_for_screen, SavedDesk, CENTER_RIGHT_CORNER, CLEAR_ALL_LABEL,
    OPEN_CENTER_KEY,
};
use common::terminal_client::TerminalKoshiCommand;
use common::{start_echo_server, write_test_config, POLL_INTERVAL_DURATION, WAIT_DURATION};

/// The last two answers in the top border of the question's toast and card. The
/// answer before them is `Yes` or `Allow once`, by the width of the terminal.
const QUESTION_ANSWERS: &str = " Always Deny";

/// A line that makes the pane's shell print `COMMAND-ENDED`. The typed line does
/// not hold that text.
const PRINT_COMMAND_ENDED_LINE: &str = if cfg!(windows) {
    "echo COMMAND-^ENDED\r"
} else {
    "echo COMMAND-\"ENDED\"\r"
};

/// The longest a tunnel stands after the config takes the permission away.
const TUNNEL_END_LIMIT_DURATION: Duration = Duration::from_secs(2);

/// Start a session on `desk`, which may act on this machine, join it with
/// `environment_variables` set for the client, and wait until the pane's shell
/// shows what is typed.
fn join_desk_that_may_act(
    environment_variables: &[(&str, &OsStr)],
) -> (SavedDesk, TerminalKoshiCommand) {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    write_test_config(
        saved_desk.home_directory.path(),
        &format!(
            "{}\nremote-server \"desk\" {{\n    allow-remote-actions #true\n}}\n",
            saved_desk.read_config_text()
        ),
    );
    let mut terminal_client = saved_desk.join_with_environment(environment_variables);
    wait_for_screen(&terminal_client, "showed the session", |screen_text| {
        screen_text.contains("[?]")
    });
    type_until_shown(&mut terminal_client, "echo PANE-READY\r", "PANE-READY");
    (saved_desk, terminal_client)
}

/// Type `typed_line` in the pane again and again until the screen shows
/// `shown_text`.
///
/// # Panics
/// When [`WAIT_DURATION`] passes first.
fn type_until_shown(
    terminal_client: &mut TerminalKoshiCommand,
    typed_line: &str,
    shown_text: &str,
) {
    let shown_deadline = Instant::now() + WAIT_DURATION;
    while !format_screen(terminal_client).contains(shown_text) {
        assert!(
            Instant::now() < shown_deadline,
            "the pane never showed {shown_text}; the screen shows:\n{}",
            format_screen(terminal_client)
        );
        terminal_client.type_text(typed_line);
        thread::sleep(POLL_INTERVAL_DURATION * 20);
    }
}

/// Run `koshi forward -R <router_port>:127.0.0.1:<viewer_port>` in the pane,
/// wait for its question, and open the notification center on it.
fn ask_for_forward(terminal_client: &mut TerminalKoshiCommand, router_port: u16, viewer_port: u16) {
    terminal_client.type_text(&format!(
        "\"{}\" forward -R {router_port}:127.0.0.1:{viewer_port}\r",
        env!("CARGO_BIN_EXE_koshi")
    ));
    wait_for_screen(terminal_client, "showed the question", |screen_text| {
        screen_text.contains(QUESTION_ANSWERS)
    });
    assert!(
        TcpStream::connect((Ipv4Addr::LOCALHOST, router_port)).is_err(),
        "nothing listens on desk before the answer"
    );
    terminal_client.type_text(OPEN_CENTER_KEY);
    wait_for_screen(
        terminal_client,
        "showed the question in the center",
        |screen_text| {
            screen_text.contains(CENTER_RIGHT_CORNER) && screen_text.contains(QUESTION_ANSWERS)
        },
    );
}

/// Write `allow-remote-actions #false` for `desk` into the viewer's config.
fn end_permission(saved_desk: &SavedDesk) {
    write_test_config(
        saved_desk.home_directory.path(),
        &saved_desk
            .read_config_text()
            .replace("allow-remote-actions #true", "allow-remote-actions #false"),
    );
}

/// Connect to `router_port` once it listens, and send `hello` through it and
/// back.
fn connect_through_forward(router_port: u16) -> TcpStream {
    let connect_deadline = Instant::now() + WAIT_DURATION;
    let mut forwarded_stream = loop {
        match TcpStream::connect((Ipv4Addr::LOCALHOST, router_port)) {
            Ok(forwarded_stream) => break forwarded_stream,
            Err(connect_error) => assert!(
                Instant::now() < connect_deadline,
                "the forward never listened: {connect_error}"
            ),
        }
        thread::sleep(POLL_INTERVAL_DURATION);
    };
    forwarded_stream
        .set_read_timeout(Some(WAIT_DURATION))
        .expect("set the read timeout");
    forwarded_stream
        .write_all(b"hello")
        .expect("the forward takes bytes");
    let mut echoed_bytes = [0u8; 5];
    forwarded_stream
        .read_exact(&mut echoed_bytes)
        .expect("the bytes come back");
    assert_eq!(&echoed_bytes, b"hello");
    forwarded_stream
}

#[test]
fn y_starts_the_forward_and_a_permission_that_ends_closes_its_connections() {
    let (saved_desk, mut terminal_client) = join_desk_that_may_act(&[]);
    let viewer_port = start_echo_server();
    let router_port = find_unassigned_port(&[Ipv4Addr::LOCALHOST.into()]);
    ask_for_forward(&mut terminal_client, router_port, viewer_port);
    terminal_client.type_text("y");
    let mut forwarded_stream = connect_through_forward(router_port);

    end_permission(&saved_desk);
    let permission_ended_at = Instant::now();
    let end_read_result = forwarded_stream.read(&mut [0u8; 1]);
    let tunnel_end_duration = permission_ended_at.elapsed();
    assert!(
        matches!(end_read_result, Ok(0))
            || end_read_result
                .as_ref()
                .is_err_and(|read_error| read_error.kind() == std::io::ErrorKind::ConnectionReset),
        "the connection ends: {end_read_result:?}"
    );
    assert!(
        tunnel_end_duration <= TUNNEL_END_LIMIT_DURATION,
        "the connection stood for {tunnel_end_duration:?}"
    );
    wait_for_screen(
        &terminal_client,
        "said that the forward ended",
        |screen_text| screen_text.contains("The forwards of"),
    );
    let close_deadline = Instant::now() + WAIT_DURATION;
    while TcpStream::connect((Ipv4Addr::LOCALHOST, router_port)).is_ok() {
        assert!(
            Instant::now() < close_deadline,
            "desk still listens for the ended forward"
        );
        thread::sleep(POLL_INTERVAL_DURATION);
    }
}

#[test]
fn a_permission_that_ends_refuses_the_forward_whose_question_waits() {
    let (saved_desk, mut terminal_client) = join_desk_that_may_act(&[]);
    let viewer_port = start_echo_server();
    let router_port = find_unassigned_port(&[Ipv4Addr::LOCALHOST.into()]);
    ask_for_forward(&mut terminal_client, router_port, viewer_port);
    end_permission(&saved_desk);
    terminal_client.type_text("\x1b");
    wait_for_screen(&terminal_client, "showed the refusal", |screen_text| {
        !screen_text.contains(QUESTION_ANSWERS)
            && screen_text
                .replace('\n', "")
                .contains("viewer did not start the forward: allow-remote-actions is off")
    });
    assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, router_port)).is_err());
}

#[test]
fn a_forward_command_that_ends_takes_its_question_away() {
    let (_saved_desk, mut terminal_client) = join_desk_that_may_act(&[]);
    let viewer_port = start_echo_server();
    let router_port = find_unassigned_port(&[Ipv4Addr::LOCALHOST.into()]);
    ask_for_forward(&mut terminal_client, router_port, viewer_port);

    // `Esc` closes the center and answers nothing. `Ctrl+C` then ends the
    // command in the pane.
    terminal_client.type_text("\x1b");
    wait_for_screen(&terminal_client, "closed the center", |screen_text| {
        !screen_text.contains(CLEAR_ALL_LABEL)
    });
    terminal_client.type_text("\x03");
    type_until_shown(
        &mut terminal_client,
        PRINT_COMMAND_ENDED_LINE,
        "COMMAND-ENDED",
    );
    terminal_client.type_text(OPEN_CENTER_KEY);
    wait_for_screen(
        &terminal_client,
        "showed the center with no question",
        |screen_text| {
            screen_text.contains(CLEAR_ALL_LABEL) && !screen_text.contains(QUESTION_ANSWERS)
        },
    );
    assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, router_port)).is_err());
}

#[test]
fn n_refuses_the_forward_and_the_command_says_so() {
    let (_saved_desk, mut terminal_client) = join_desk_that_may_act(&[]);
    let viewer_port = start_echo_server();
    let router_port = find_unassigned_port(&[Ipv4Addr::LOCALHOST.into()]);
    ask_for_forward(&mut terminal_client, router_port, viewer_port);
    terminal_client.type_text("n");
    wait_for_screen(&terminal_client, "showed the refusal", |screen_text| {
        screen_text
            .replace('\n', "")
            .contains("the person at that terminal denied")
    });
    assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, router_port)).is_err());
}

/// Write a stand-in for the tool that opens a link on this machine into
/// `tool_directory`. It appends its last argument to the returned file.
#[cfg(unix)]
fn write_link_opener(tool_directory: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let tool_name = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let opened_links_path = tool_directory.join("opened-links");
    let tool_path = tool_directory.join(tool_name);
    std::fs::write(
        &tool_path,
        format!(
            "#!/bin/sh\nfor link in \"$@\"; do :; done\necho \"$link\" >> '{}'\n",
            opened_links_path.display()
        ),
    )
    .expect("the stand-in is written");
    std::fs::set_permissions(&tool_path, std::fs::Permissions::from_mode(0o755))
        .expect("the stand-in runs");
    opened_links_path
}

/// Wait until the stand-in wrote `link_count` links, and return them.
#[cfg(unix)]
fn wait_for_opened_links(
    terminal_client: &TerminalKoshiCommand,
    opened_links_path: &std::path::Path,
    link_count: usize,
) -> String {
    let open_deadline = Instant::now() + WAIT_DURATION;
    loop {
        let opened_links = std::fs::read_to_string(opened_links_path).unwrap_or_default();
        if opened_links.matches('\n').count() >= link_count {
            return opened_links;
        }
        assert!(
            Instant::now() < open_deadline,
            "the link never opened; the screen shows:\n{}",
            format_screen(terminal_client)
        );
        thread::sleep(POLL_INTERVAL_DURATION);
    }
}

#[cfg(unix)]
#[test]
fn a_port_in_use_on_this_machine_forwards_from_a_next_port_that_the_link_opens_with() {
    let tool_directory = tempfile::tempdir().expect("a folder for the stand-in");
    let opened_links_path = write_link_opener(tool_directory.path());
    let mut viewer_path = tool_directory.path().as_os_str().to_owned();
    viewer_path.push(":/usr/bin:/bin");
    let (_saved_desk, mut terminal_client) =
        join_desk_that_may_act(&[("PATH", viewer_path.as_os_str())]);
    // The server stands on both machines of the test, so the port is in use
    // on the viewer machine.
    let desk_port = start_echo_server();
    terminal_client.type_text(&format!(
        "\"{}\" open http://localhost:{desk_port}/page\r",
        env!("CARGO_BIN_EXE_koshi")
    ));
    wait_for_screen(&terminal_client, "asked about the port", |screen_text| {
        screen_text.contains("Open Deny")
    });
    terminal_client.type_text(OPEN_CENTER_KEY);
    wait_for_screen(
        &terminal_client,
        "showed the question in the center",
        |screen_text| screen_text.contains(CENTER_RIGHT_CORNER),
    );
    terminal_client.type_text("y");

    let opened_links = wait_for_opened_links(&terminal_client, &opened_links_path, 1);

    let opened_port: u16 = opened_links
        .strip_prefix("http://localhost:")
        .and_then(|rest| rest.strip_suffix("/page\n"))
        .and_then(|port_text| port_text.parse().ok())
        .unwrap_or_else(|| panic!("the opened link names a port: {opened_links:?}"));
    assert!(
        (desk_port + 1..desk_port + 20).contains(&opened_port),
        "{opened_port} is one of the ports after {desk_port}"
    );
    drop(connect_through_forward(opened_port));
}

#[test]
fn a_printed_port_of_a_server_outside_the_panes_forwards_by_itself() {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    write_test_config(
        saved_desk.home_directory.path(),
        &format!(
            "{}\nremote-server \"desk\" {{\n    allow-remote-actions #true\n    auto-forward-ports #true\n}}\n",
            saved_desk.read_config_text()
        ),
    );
    let mut terminal_client = saved_desk.join_with_environment(&[]);
    wait_for_screen(&terminal_client, "showed the session", |screen_text| {
        screen_text.contains("[?]")
    });
    // The test process listens, so no process under a pane owns the port.
    let desk_port = start_echo_server();

    type_until_shown(
        &mut terminal_client,
        &format!("echo http://localhost:{desk_port}/\r"),
        &format!("http://localhost:{desk_port}/"),
    );
    terminal_client.type_text(OPEN_CENTER_KEY);
    wait_for_screen(&terminal_client, "listed the forward", |screen_text| {
        screen_text.contains(&format!("desk port {desk_port}"))
    });
}

#[cfg(unix)]
#[test]
fn a_link_to_a_forwarded_port_opens_with_no_question_and_another_port_asks() {
    let tool_directory = tempfile::tempdir().expect("a folder for the stand-in");
    let opened_links_path = write_link_opener(tool_directory.path());
    let mut viewer_path = tool_directory.path().as_os_str().to_owned();
    viewer_path.push(":/usr/bin:/bin");
    let (_saved_desk, mut terminal_client) =
        join_desk_that_may_act(&[("PATH", viewer_path.as_os_str())]);
    let desk_port = start_echo_server();
    let forwarded_port = find_unassigned_port(&[Ipv4Addr::LOCALHOST.into()]);
    let koshi_path = env!("CARGO_BIN_EXE_koshi");
    terminal_client.type_text(&format!(
        "\"{koshi_path}\" forward -L {forwarded_port}:127.0.0.1:{desk_port} &\r"
    ));
    drop(connect_through_forward(forwarded_port));

    terminal_client.type_text(&format!(
        "\"{koshi_path}\" open http://localhost:{forwarded_port}/page\r"
    ));
    let open_deadline = Instant::now() + WAIT_DURATION;
    while !opened_links_path.exists() {
        assert!(
            Instant::now() < open_deadline,
            "the link never opened; the screen shows:\n{}",
            format_screen(&terminal_client)
        );
        thread::sleep(POLL_INTERVAL_DURATION);
    }

    // The session machine's port of the forward opens the forward's own port.
    terminal_client.type_text(&format!(
        "\"{koshi_path}\" open http://localhost:{desk_port}/moved\r"
    ));
    assert_eq!(
        wait_for_opened_links(&terminal_client, &opened_links_path, 2),
        format!(
            "http://localhost:{forwarded_port}/page\nhttp://localhost:{forwarded_port}/moved\n"
        )
    );

    let unforwarded_port = find_unassigned_port(&[Ipv4Addr::LOCALHOST.into()]);
    terminal_client.type_text(&format!(
        "\"{koshi_path}\" open http://localhost:{unforwarded_port}/page\r"
    ));
    wait_for_screen(
        &terminal_client,
        "asked about the other port",
        |screen_text| screen_text.contains("Open Deny"),
    );
    assert_eq!(
        std::fs::read_to_string(&opened_links_path).expect("the stand-in wrote the link"),
        format!(
            "http://localhost:{forwarded_port}/page\nhttp://localhost:{forwarded_port}/moved\n"
        ),
        "the link to the other port waits for its answer"
    );
}
