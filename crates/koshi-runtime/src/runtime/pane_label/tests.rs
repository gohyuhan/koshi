//! The name and the folder of a pane, and the reads of the folder of its
//! process.

use std::sync::Arc;
use std::time::SystemTime;

use koshi_core::geometry::Size;
use koshi_core::ids::{PaneId, SessionId};
use koshi_test_support::fake_pty::FakePtyBackend;

use super::*;
use crate::runtime::command::tests::{
    build_runtime_with_fake, create_session_with_attached_client, get_only_session_slot,
};

/// A session whose one pane runs the default shell `/usr/bin/fish`.
fn build_shell_pane() -> (Server, Arc<FakePtyBackend>, SessionId, PaneId) {
    let (mut server, fake_pty_backend, _runtime_event_sender) = build_runtime_with_fake();
    server.config.terminal.default_shell = Some("/usr/bin/fish".to_string());
    create_session_with_attached_client(
        &mut server,
        SessionId::new(),
        Size {
            column_count: 80,
            row_count: 24,
        },
        SystemTime::UNIX_EPOCH,
    )
    .expect("a session");
    let (session_id, _tab_id, pane_id) = get_only_session_slot(&server);
    (server, fake_pty_backend, session_id, pane_id)
}

fn write_pane_output(server: &mut Server, pane_id: PaneId, output_bytes: &[u8], read_at: Instant) {
    server.handle_pty_output(pane_id, output_bytes, SystemTime::UNIX_EPOCH, read_at);
}

fn build_label(pane_name: &str, pane_folder: Option<&str>) -> PaneLabel {
    PaneLabel {
        pane_name: Some(pane_name.to_string()),
        pane_folder: pane_folder.map(str::to_string),
    }
}

#[test]
fn a_shell_pane_is_named_after_the_program_it_was_started_with() {
    let (server, _fake_pty_backend, _session_id, pane_id) = build_shell_pane();

    assert_eq!(
        server.resolve_pane_label(pane_id),
        build_label("fish", None)
    );
}

#[test]
fn a_title_names_a_pane_until_its_command_ends() {
    let (mut server, _fake_pty_backend, _session_id, pane_id) = build_shell_pane();
    let read_at = Instant::now();
    let mut find_name = |output_bytes: &[u8]| {
        write_pane_output(&mut server, pane_id, output_bytes, read_at);
        server.resolve_pane_label(pane_id).pane_name
    };
    let fish = Some("fish".to_string());
    let vim = Some("vim".to_string());

    assert_eq!(find_name(b"\x1b]133;C\x07\x1b]2;vim\x07"), vim);
    assert_eq!(find_name(b"\x1b]133;D;0\x07"), fish);
    // A title the shell sets after the command end stays over the next prompt.
    assert_eq!(find_name(b"\x1b]2;vim\x07\x1b]133;A\x07"), vim);
    // A prompt ends a command whose end the shell did not report.
    assert_eq!(
        find_name(b"\x1b]133;C\x07\x1b]2;vim\x07\x1b]133;A\x07"),
        fish
    );
    assert_eq!(find_name(b"\x1b]2;vim\x07"), vim);
    assert_eq!(find_name(b"\x1b]2;\x07"), fish);
}

#[test]
fn a_title_that_starts_with_the_path_of_the_program_shows_the_rest() {
    let (mut server, _fake_pty_backend, _session_id, pane_id) = build_shell_pane();
    let mut find_name = |title: &str| {
        let output_bytes = format!("\x1b]2;{title}\x07");
        write_pane_output(
            &mut server,
            pane_id,
            output_bytes.as_bytes(),
            Instant::now(),
        );
        server
            .resolve_pane_label(pane_id)
            .pane_name
            .expect("a name")
    };

    for (title, expected_name) in [
        (r"C:\tools\fish.exe", "fish"),
        (r"c:\Tools\FISH.EXE", "fish"),
        (r"C:\tools\fish.exe - ping  host", "ping  host"),
        (r"C:\tools\fish.exe - a - b", "a - b"),
        (r"C:\tools\top.exe", r"C:\tools\top.exe"),
        (r"C:\tools\fish.exe.txt", r"C:\tools\fish.exe.txt"),
        (r"\\host\tools\fish.exe", r"\\host\tools\fish.exe"),
        ("fish.exe - ping host", "fish.exe - ping host"),
        ("notes - fish", "notes - fish"),
    ] {
        assert_eq!(find_name(title), expected_name, "{title}");
    }
}

#[test]
fn a_folder_on_another_host_keeps_its_host_and_its_whole_path() {
    let (mut server, _fake_pty_backend, _session_id, pane_id) = build_shell_pane();

    write_pane_output(
        &mut server,
        pane_id,
        b"\x1b]7;file://elsewhere.invalid/srv/app\x07",
        Instant::now(),
    );

    assert_eq!(
        server.resolve_pane_label(pane_id),
        build_label("fish", Some("elsewhere.invalid:/srv/app"))
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn the_process_folder_is_read_on_output_and_at_most_once_a_second() {
    let (mut server, fake_pty_backend, _session_id, pane_id) = build_shell_pane();
    let first_read_at = Instant::now();
    fake_pty_backend.set_live_working_directory(pane_id, "/srv/first");
    assert_eq!(server.compute_next_render_wakeup(first_read_at), None);

    write_pane_output(&mut server, pane_id, b"$ ", first_read_at);
    assert_eq!(
        server.resolve_pane_label(pane_id),
        build_label("fish", Some("/srv/first"))
    );
    assert_eq!(server.compute_next_render_wakeup(first_read_at), None);

    fake_pty_backend.set_live_working_directory(pane_id, "/srv/second");
    let early_read_at = first_read_at + Duration::from_millis(400);
    write_pane_output(&mut server, pane_id, b"$ ", early_read_at);
    assert_eq!(
        server.resolve_pane_label(pane_id),
        build_label("fish", Some("/srv/first"))
    );
    assert_eq!(
        server.compute_next_render_wakeup(early_read_at),
        Some(Duration::from_millis(600))
    );

    server.advance_due_pane_renders(first_read_at + PROCESS_FOLDER_READ_INTERVAL);
    assert_eq!(
        server.resolve_pane_label(pane_id),
        build_label("fish", Some("/srv/second"))
    );
    assert_eq!(server.compute_next_render_wakeup(first_read_at), None);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_reported_folder_wins_over_the_process_folder() {
    let (mut server, fake_pty_backend, _session_id, pane_id) = build_shell_pane();
    fake_pty_backend.set_live_working_directory(pane_id, "/srv/process");

    write_pane_output(
        &mut server,
        pane_id,
        b"\x1b]7;file://localhost/srv/reported\x07",
        Instant::now(),
    );

    assert_eq!(
        server.resolve_pane_label(pane_id),
        build_label("fish", Some("/srv/reported"))
    );
    assert_eq!(server.process_folder_by_pane_id.get(&pane_id), None);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_removed_pane_keeps_no_folder_read() {
    let (mut server, fake_pty_backend, session_id, pane_id) = build_shell_pane();
    fake_pty_backend.set_live_working_directory(pane_id, "/srv/first");
    let read_at = Instant::now();
    write_pane_output(&mut server, pane_id, b"$ ", read_at);
    write_pane_output(&mut server, pane_id, b"$ ", read_at);

    server.release_pane_bookkeeping(session_id, pane_id);

    assert_eq!(server.process_folder_by_pane_id.get(&pane_id), None);
    assert_eq!(server.compute_next_render_wakeup(read_at), None);
}

#[test]
fn shorten_home_replaces_the_prefix_only_on_a_path_boundary() {
    use std::path::Path;
    let home_path = Some("/home/user");
    assert_eq!(shorten_home_path(Path::new("/home/user"), home_path), "~");
    assert_eq!(
        shorten_home_path(Path::new("/home/user/koshi"), home_path),
        "~/koshi"
    );
    // A sibling directory sharing the prefix text is NOT under home.
    assert_eq!(
        shorten_home_path(Path::new("/home/user2/x"), home_path),
        "/home/user2/x"
    );
    assert_eq!(shorten_home_path(Path::new("/tmp"), None), "/tmp");
}

#[test]
fn format_display_path_is_bounded_and_filtered() {
    let long_path = std::path::PathBuf::from(format!("/{}", "a".repeat(4_000)));
    assert_eq!(
        format_display_path(&long_path),
        format!(
            "/{}",
            "a".repeat(koshi_core::text::MAX_REPORTED_TEXT_BYTE_COUNT - 1)
        )
    );

    let hostile_path = std::path::PathBuf::from("/tmp/a\u{7f}b\u{202e}c");
    assert_eq!(format_display_path(&hostile_path), "/tmp/abc");
}
