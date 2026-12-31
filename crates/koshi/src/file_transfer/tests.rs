//! Tests for the text the file transfer verbs print, for the check of the
//! paths a pane download offers, and for the end of an upload on Ctrl+C.

use super::*;

#[test]
fn format_transfer_subject_names_one_path_alone_and_counts_the_others() {
    assert_eq!(format_transfer_subject(&[]), "");
    assert_eq!(
        format_transfer_subject(&["report.pdf".to_string()]),
        "report.pdf"
    );
    assert_eq!(
        format_transfer_subject(&[
            "report.pdf".to_string(),
            "notes".to_string(),
            "shot.png".to_string(),
        ]),
        "report.pdf and 2 more"
    );
}

#[test]
fn resolve_path_name_takes_the_last_component_and_keeps_a_path_that_has_none() {
    assert_eq!(resolve_path_name("/home/user/report.pdf"), "report.pdf");
    assert_eq!(resolve_path_name("/home/user/notes/"), "notes");
    assert_eq!(resolve_path_name("db.dump"), "db.dump");
    assert_eq!(resolve_path_name("/"), "/");
}

#[test]
fn format_progress_text_writes_a_percentage_of_a_known_total() {
    assert_eq!(
        format_progress_text("report.pdf → alice (laptop)", 945_000, 2_100_000, 2_100_000),
        "report.pdf → alice (laptop): 45% · 2.1 MB/s"
    );
    assert_eq!(
        format_progress_text("report.pdf → alice (laptop)", 2_100_000, 2_100_000, 0),
        "report.pdf → alice (laptop): 100% · 0 B/s"
    );
}

#[test]
fn format_progress_text_caps_held_bytes_at_the_total() {
    assert_eq!(
        format_progress_text("report.pdf", 3_000, 2_000, 1_000),
        "report.pdf: 100% · 1.0 kB/s"
    );
}

#[test]
fn format_progress_text_names_the_held_bytes_of_an_unknown_total() {
    assert_eq!(
        format_progress_text("db.dump", 2_100_000, 0, 2_100_000),
        "db.dump: 2.1 MB · 2.1 MB/s"
    );
}

#[test]
fn resolve_source_paths_makes_each_path_absolute() {
    let report_folder = tempfile::tempdir().expect("a temporary folder");
    let report_path = report_folder.path().join("report.pdf");
    std::fs::write(&report_path, b"report").expect("write report.pdf");
    let notes_path = report_folder.path().join("notes");
    std::fs::create_dir(&notes_path).expect("create notes");
    let report_path_text = report_path.display().to_string();
    let notes_path_text = notes_path.display().to_string();

    assert_eq!(
        resolve_source_paths(&[report_path_text.clone(), notes_path_text.clone()])
            .expect("a file and a folder are offered"),
        vec![report_path_text, notes_path_text]
    );
}

#[test]
fn resolve_source_paths_refuses_a_path_that_names_nothing() {
    let report_folder = tempfile::tempdir().expect("a temporary folder");
    let missing_path_text = report_folder
        .path()
        .join("missing.pdf")
        .display()
        .to_string();

    let Err(CliError::InvalidArgs { detail }) =
        resolve_source_paths(std::slice::from_ref(&missing_path_text))
    else {
        panic!("a path that names nothing is refused as an invalid argument");
    };
    assert_eq!(detail, format!("{missing_path_text} is no file or folder"));
}

/// The [`CliError::Runtime`] carrying `detail`.
fn build_runtime_error(detail: &str) -> CliError {
    CliError::Runtime {
        detail: detail.to_string(),
    }
}

/// The dials of a run whose connection ended `elapsed_duration` ago, with its first
/// dial running.
fn build_running_transfer_redial(elapsed_duration: Duration) -> TransferRedial {
    let link_dropped_at = Instant::now()
        .checked_sub(elapsed_duration)
        .expect("the clock reads past the duration");
    let mut transfer_redial = TransferRedial::from_connection_end_at(link_dropped_at);
    assert!(transfer_redial
        .redial_schedule
        .start_due_dial(Instant::now()));
    transfer_redial
}

#[test]
fn a_refused_dial_and_a_first_unreachable_dial_end_the_run_at_once() {
    let mut transfer_redial = None;
    let started_at = Instant::now();

    let refused_result = wait_after_dial_failure(
        &mut transfer_redial,
        "download",
        DialError::Refused(build_runtime_error("the token is revoked")),
    );
    let unreachable_result = wait_after_dial_failure(
        &mut transfer_redial,
        "download",
        DialError::Unreachable(build_runtime_error("the server did not answer")),
    );

    assert_eq!(
        refused_result.map_err(|refusal| refusal.to_string()),
        Err("the token is revoked".to_string())
    );
    assert_eq!(
        unreachable_result.map_err(|dial_failure| dial_failure.to_string()),
        Err("the server did not answer".to_string())
    );
    assert_eq!(transfer_redial, None);
    assert!(started_at.elapsed() < Duration::from_secs(1));
}

#[test]
fn a_restarting_first_dial_waits_one_second_then_dials_again() {
    let mut transfer_redial = None;
    let started_at = Instant::now();

    let wait_result = wait_after_dial_failure(
        &mut transfer_redial,
        "upload",
        DialError::Restarting(build_runtime_error("the server is restarting")),
    );

    let waited_duration = started_at.elapsed();
    assert_eq!(
        wait_result.map_err(|dial_failure| dial_failure.to_string()),
        Ok(())
    );
    assert!(
        waited_duration >= Duration::from_secs(1) && waited_duration < Duration::from_secs(2),
        "{waited_duration:?}"
    );
    assert_eq!(
        transfer_redial.map(|transfer_redial| transfer_redial
            .redial_schedule
            .compute_next_wakeup(Instant::now())),
        Some(None)
    );
}

#[test]
fn an_unreachable_dial_after_a_link_ended_waits_the_widened_pause() {
    let mut transfer_redial = Some(build_running_transfer_redial(Duration::from_secs(1)));
    let started_at = Instant::now();

    let wait_result = wait_after_dial_failure(
        &mut transfer_redial,
        "download",
        DialError::Unreachable(build_runtime_error("the server did not answer")),
    );

    let waited_duration = started_at.elapsed();
    assert_eq!(
        wait_result.map_err(|dial_failure| dial_failure.to_string()),
        Ok(())
    );
    assert!(
        waited_duration >= Duration::from_secs(2) && waited_duration < Duration::from_secs(3),
        "{waited_duration:?}"
    );
}

#[test]
fn an_attempt_that_moved_no_bytes_past_the_redial_window_ends_the_run_with_its_error() {
    let running_transfer_redial = build_running_transfer_redial(Duration::from_secs(119));
    let mut transfer_redial = Some(running_transfer_redial);
    let started_at = Instant::now();

    let wait_result = wait_for_redial(
        &mut transfer_redial,
        false,
        "upload",
        build_runtime_error("the connection to The session ended."),
    );

    assert_eq!(
        wait_result.map_err(|attempt_error| attempt_error.to_string()),
        Err("the connection to The session ended.".to_string())
    );
    assert_eq!(transfer_redial, Some(running_transfer_redial));
    assert!(started_at.elapsed() < Duration::from_secs(1));
}

#[test]
fn an_attempt_that_moved_bytes_starts_a_new_schedule_past_the_redial_window() {
    let running_transfer_redial = build_running_transfer_redial(Duration::from_secs(119));
    let mut transfer_redial = Some(running_transfer_redial);
    let started_at = Instant::now();

    let wait_result = wait_for_redial(
        &mut transfer_redial,
        true,
        "upload",
        build_runtime_error("the connection to The session ended."),
    );

    let waited_duration = started_at.elapsed();
    assert_eq!(
        wait_result.map_err(|attempt_error| attempt_error.to_string()),
        Ok(())
    );
    assert!(
        waited_duration >= Duration::from_secs(1) && waited_duration < Duration::from_secs(2),
        "{waited_duration:?}"
    );
    let new_transfer_redial = transfer_redial.expect("a new schedule");
    assert!(new_transfer_redial.started_at >= started_at);
}

#[test]
fn a_stopped_upload_names_what_it_sent_of_the_total_and_that_a_new_run_starts_over() {
    assert_eq!(
        format_upload_stop_text("shot.png", 1_000_000, 2_100_000),
        "stopped uploading shot.png after 1.0 MB of 2.1 MB. Run it again to start over"
    );
}

/// The line the child process of
/// `a_ctrl_c_during_an_upload_prints_what_the_server_holds_and_ends_with_code_130`
/// prints once it watches for Ctrl+C.
const UPLOAD_INTERRUPT_WATCHED_MARKER: &str = "upload interrupt watched";

/// How long the child process waits for the Ctrl+C before it ends with code
/// `0`.
const UPLOAD_INTERRUPT_WAIT_LIMIT: Duration = Duration::from_secs(60);

/// Run in a child process by
/// `a_ctrl_c_during_an_upload_prints_what_the_server_holds_and_ends_with_code_130`:
/// watch for Ctrl+C for an upload of `shot.png` whose server holds
/// 1000000 of 2100000 bytes, print [`UPLOAD_INTERRUPT_WATCHED_MARKER`], and
/// wait [`UPLOAD_INTERRUPT_WAIT_LIMIT`].
#[test]
#[ignore = "runs only as the child process of another test"]
fn wait_for_ctrl_c_during_an_upload_for_the_parent_process() {
    watch_for_upload_interrupt(UploadInterrupt {
        upload_subject: "shot.png".to_string(),
        total_byte_count: 2_100_000,
        held_byte_count: Arc::new(AtomicU64::new(1_000_000)),
        transfer_stop: Arc::new(TransferStop::default()),
    })
    .expect("the Ctrl+C watch starts");
    println!("{UPLOAD_INTERRUPT_WATCHED_MARKER}");
    std::io::stdout().flush().expect("flush the marker");
    std::thread::sleep(UPLOAD_INTERRUPT_WAIT_LIMIT);
}

#[test]
fn a_ctrl_c_during_an_upload_prints_what_the_server_holds_and_ends_with_code_130() {
    let mut child_command =
        std::process::Command::new(std::env::current_exe().expect("this test binary"));
    child_command
        .args([
            "--ignored",
            "--exact",
            "file_transfer::tests::wait_for_ctrl_c_during_an_upload_for_the_parent_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        child_command
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP);
    }
    let mut child_process = child_command.spawn().expect("start the child process");
    let child_output =
        std::io::BufReader::new(child_process.stdout.take().expect("the output pipe"));
    let mut child_lines = std::io::BufRead::lines(child_output);
    while !child_lines
        .next()
        .expect("the child prints its marker")
        .expect("a line")
        .ends_with(UPLOAD_INTERRUPT_WATCHED_MARKER)
    {}

    #[cfg(unix)]
    {
        let child_process_id = libc::pid_t::try_from(child_process.id()).expect("a process id");
        // SAFETY: `kill` reads only its two integer arguments.
        let kill_status = unsafe { libc::kill(child_process_id, libc::SIGINT) };
        assert_eq!(kill_status, 0, "SIGINT reaches the child");
    }
    #[cfg(windows)]
    {
        // SAFETY: `GenerateConsoleCtrlEvent` reads only its two integer
        // arguments.
        let is_sent = unsafe {
            windows_sys::Win32::System::Console::GenerateConsoleCtrlEvent(
                windows_sys::Win32::System::Console::CTRL_BREAK_EVENT,
                child_process.id(),
            )
        };
        assert_ne!(is_sent, 0, "Ctrl+Break reaches the child's process group");
    }

    let child_result = child_process.wait_with_output().expect("the child ends");
    assert_eq!(child_result.status.code(), Some(130));
    assert_eq!(
        String::from_utf8(child_result.stderr).expect("UTF-8 standard error"),
        "koshi: stopped uploading shot.png after 1.0 MB of 2.1 MB. Run it again to start over.\n"
    );
}
