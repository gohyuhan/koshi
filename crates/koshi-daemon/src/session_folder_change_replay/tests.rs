//! Tests for the calls that repeat a change: the folder and the name they use,
//! and the entries that they open.

use super::*;

#[test]
fn a_change_is_repeated_in_the_folder_of_its_entry_and_the_root_in_itself() {
    let path_names = ["srv", "docs", "notes.md"].map(str::to_string);
    assert_eq!(
        split_replay_path(&path_names),
        (&path_names[..2], "notes.md")
    );
    assert_eq!(split_replay_path(&path_names[..1]), (&[][..], "srv"));
    assert_eq!(split_replay_path(&[]), (&[][..], "."));
}

#[test]
fn only_a_regular_file_opens_and_a_program_that_waits_on_a_pipe_waits_on() {
    let test_directory = tempfile::tempdir().expect("the temp folder makes");
    let test_path = test_directory.path();
    let folder_descriptor = open_replay_folder(test_path, &[]).expect("the folder opens");
    fs::write(test_path.join("notes.md"), b"notes").expect("the file writes");
    fs::create_dir(test_path.join("docs")).expect("the folder makes");
    std::os::unix::fs::symlink("notes.md", test_path.join("link")).expect("the link makes");
    let pipe_path = test_path.join("pipe");
    let pipe_c_path =
        to_c_name(pipe_path.to_str().expect("the path is UTF-8")).expect("the path has no NUL");
    // SAFETY: the path is NUL-terminated.
    check_call(unsafe { libc::mkfifo(pipe_c_path.as_ptr(), 0o600) }).expect("the pipe makes");
    let (reader_end_sender, reader_end_receiver) = std::sync::mpsc::channel();
    let reader_pipe_path = pipe_path.clone();
    let reader_thread = std::thread::spawn(move || {
        let _ = reader_end_sender.send(fs::read(reader_pipe_path).expect("the pipe reads"));
    });

    let (_, metadata) =
        open_replay_file(&folder_descriptor, "notes.md").expect("the regular file opens");
    assert_eq!(metadata.len(), 5);
    for (entry_name, expected_error_kind) in [
        ("pipe", io::ErrorKind::InvalidInput),
        ("docs", io::ErrorKind::InvalidInput),
        ("link", io::ErrorKind::InvalidInput),
        ("missing.md", io::ErrorKind::NotFound),
    ] {
        let open_error = open_replay_file(&folder_descriptor, entry_name)
            .map(|_| ())
            .expect_err("the entry does not open");
        assert_eq!(open_error.kind(), expected_error_kind, "{entry_name}");
    }
    assert_eq!(
        reader_end_receiver.recv_timeout(std::time::Duration::from_millis(200)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    );

    fs::write(&pipe_path, b"from the app").expect("the pipe writes");
    reader_thread.join().expect("the reader ends");
    assert_eq!(reader_end_receiver.recv(), Ok(b"from the app".to_vec()));
}
