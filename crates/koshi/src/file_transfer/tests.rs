//! Tests for the text the file transfer verbs print, and for the check of
//! the paths a pane download offers.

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
fn find_path_name_takes_the_last_component_and_keeps_a_path_that_has_none() {
    assert_eq!(find_path_name("/home/user/report.pdf"), "report.pdf");
    assert_eq!(find_path_name("/home/user/notes/"), "notes");
    assert_eq!(find_path_name("db.dump"), "db.dump");
    assert_eq!(find_path_name("/"), "/");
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
