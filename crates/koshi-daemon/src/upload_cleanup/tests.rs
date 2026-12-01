//! Tests for the router's deletion of old uploads: which names a pass deletes,
//! which it keeps, and when it runs next.

use super::*;

use koshi_core::utc_time::format_utc_basic_stamp;
use tempfile::TempDir;

/// The moment every pass in these tests runs at: 2027-01-15 08:00:00 UTC.
fn build_test_current_time() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000)
}

/// `day_count` days of 86 400 seconds.
fn build_day_duration(day_count: f64) -> Duration {
    Duration::from_secs_f64(day_count * 86_400.0)
}

/// Make a finished upload folder in `uploads_directory` that arrived at
/// `arrived_at`, holding `shot.png`. Hands back its path.
fn create_finished_upload(
    uploads_directory: &Path,
    arrived_at: SystemTime,
    short_hex: &str,
) -> PathBuf {
    let finished_directory = uploads_directory.join(format!(
        "{}-{short_hex}",
        format_utc_basic_stamp(arrived_at)
    ));
    std::fs::create_dir(&finished_directory).expect("make the upload folder");
    std::fs::write(finished_directory.join("shot.png"), b"png").expect("write the upload");
    finished_directory
}

/// Make the staging folder and the record of the upload of 32 bytes
/// `upload_id_byte`, the record written at `written_at`. Hands back the
/// folder and the record paths.
fn create_staged_upload(
    uploads_directory: &Path,
    upload_id_byte: u8,
    written_at: SystemTime,
) -> (PathBuf, PathBuf) {
    let upload_id = TransferId::from_bytes([upload_id_byte; 32]);
    let staging_directory = uploads_directory.join(format_staging_folder_name(upload_id));
    let record_path = uploads_directory.join(format_staging_record_name(upload_id));
    std::fs::create_dir(&staging_directory).expect("make the staging folder");
    std::fs::write(staging_directory.join("a.txt"), b"a").expect("write a staged file");
    std::fs::write(&record_path, b"{}").expect("write the record");
    OpenOptions::new()
        .write(true)
        .open(&record_path)
        .expect("open the record")
        .set_modified(written_at)
        .expect("set the record's modification time");
    (staging_directory, record_path)
}

/// Write the finished record of the upload of 32 bytes `upload_id_byte`,
/// naming the finished folder `finished_folder_name`, written at
/// `written_at`. Hands back the record's path.
fn create_finished_record(
    uploads_directory: &Path,
    upload_id_byte: u8,
    finished_folder_name: &str,
    written_at: SystemTime,
) -> PathBuf {
    let record_path = uploads_directory.join(format_staging_record_name(TransferId::from_bytes(
        [upload_id_byte; 32],
    )));
    let record_text = format!(
        r#"{{"Finished":{{"upload_credential":"uid:5000","transfer_entries":[],"finished_folder_name":"{finished_folder_name}","remote_paths":[]}}}}"#
    );
    std::fs::write(&record_path, record_text).expect("write the record");
    OpenOptions::new()
        .write(true)
        .open(&record_path)
        .expect("open the record")
        .set_modified(written_at)
        .expect("set the record's modification time");
    record_path
}

/// The name of the folder at `folder_path`.
fn read_folder_name(folder_path: &Path) -> String {
    folder_path
        .file_name()
        .expect("a folder name")
        .to_string_lossy()
        .into_owned()
}

/// The names in `directory`, sorted.
fn list_directory_names(directory: &Path) -> Vec<String> {
    let mut directory_names: Vec<String> = std::fs::read_dir(directory)
        .expect("read the folder")
        .map(|directory_entry| {
            directory_entry
                .expect("read a folder entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    directory_names.sort();
    directory_names
}

#[test]
fn a_pass_deletes_an_upload_past_its_days_and_wakes_exactly_when_the_next_one_falls_due() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path();
    let current_time = build_test_current_time();
    let thirty_one_days_old = create_finished_upload(
        uploads_directory,
        current_time - build_day_duration(31.0),
        "00000001",
    );
    let kept_arrived_at = current_time - build_day_duration(29.5);
    let twenty_nine_days_old =
        create_finished_upload(uploads_directory, kept_arrived_at, "00000002");

    let next_pass_at = run_upload_cleanup_pass(uploads_directory, Some(30), current_time);

    assert!(!thirty_one_days_old.exists());
    assert!(twenty_nine_days_old.join("shot.png").exists());
    assert_eq!(next_pass_at, kept_arrived_at + build_day_duration(30.0));
}

#[test]
fn an_upload_that_arrived_today_stays_whatever_the_times_of_its_files() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path();
    let current_time = build_test_current_time();
    let arrived_today = create_finished_upload(uploads_directory, current_time, "00000003");
    OpenOptions::new()
        .write(true)
        .open(arrived_today.join("shot.png"))
        .expect("open the upload")
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_704_067_200))
        .expect("set a 2024 modification time");

    let next_pass_at = run_upload_cleanup_pass(uploads_directory, Some(30), current_time);

    assert!(arrived_today.join("shot.png").exists());
    assert_eq!(
        next_pass_at,
        current_time + STAGING_FOLDER_LIFETIME_DURATION
    );
}

#[test]
fn a_setting_shorter_than_a_day_bounds_the_wait_to_the_setting() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let current_time = build_test_current_time();

    assert_eq!(
        run_upload_cleanup_pass(uploads_root.path(), Some(1), current_time),
        current_time + build_day_duration(1.0)
    );
    assert_eq!(
        run_upload_cleanup_pass(uploads_root.path(), None, current_time),
        current_time + STAGING_FOLDER_LIFETIME_DURATION
    );
}

#[test]
fn keeping_every_upload_still_deletes_an_unlocked_staging_folder_older_than_a_day() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path();
    let current_time = build_test_current_time();
    let years_old = create_finished_upload(
        uploads_directory,
        current_time - build_day_duration(900.0),
        "00000004",
    );
    let (staging_directory, record_path) =
        create_staged_upload(uploads_directory, 5, current_time - build_day_duration(1.0));

    let next_pass_at = run_upload_cleanup_pass(uploads_directory, None, current_time);

    assert!(years_old.join("shot.png").exists());
    assert!(!staging_directory.exists());
    assert!(!record_path.exists());
    assert_eq!(
        next_pass_at,
        current_time + STAGING_FOLDER_LIFETIME_DURATION
    );
}

#[test]
fn a_staging_folder_a_connection_locks_stays_whatever_its_age() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path();
    let current_time = build_test_current_time();
    let (staging_directory, record_path) =
        create_staged_upload(uploads_directory, 6, current_time - build_day_duration(3.0));
    let held_record = File::open(&record_path).expect("open the record");
    FileExt::try_lock(&held_record).expect("lock the record");

    run_upload_cleanup_pass(uploads_directory, Some(30), current_time);

    assert!(staging_directory.join("a.txt").exists());
    assert!(record_path.exists());
    drop(held_record);
}

#[test]
fn a_staging_folder_younger_than_a_day_stays_and_sets_the_next_wake() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path();
    let current_time = build_test_current_time();
    let written_at = current_time - build_day_duration(0.25);
    let (staging_directory, record_path) = create_staged_upload(uploads_directory, 7, written_at);

    let next_pass_at = run_upload_cleanup_pass(uploads_directory, Some(30), current_time);

    assert!(staging_directory.join("a.txt").exists());
    assert!(record_path.exists());
    assert_eq!(next_pass_at, written_at + STAGING_FOLDER_LIFETIME_DURATION);
}

#[test]
fn a_staging_record_with_no_folder_is_deleted_once_a_day_old() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path();
    let current_time = build_test_current_time();
    let (staging_directory, _) =
        create_staged_upload(uploads_directory, 8, current_time - build_day_duration(2.0));
    std::fs::remove_dir_all(&staging_directory).expect("remove the staging folder");

    run_upload_cleanup_pass(uploads_directory, Some(30), current_time);

    assert_eq!(
        list_directory_names(uploads_directory),
        Vec::<String>::new()
    );
}

#[cfg(unix)]
#[test]
fn a_staging_folder_with_no_record_ages_from_its_own_time_and_leaves_no_record() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path();
    let current_time = build_test_current_time();
    let (old_staging_directory, old_record_path) =
        create_staged_upload(uploads_directory, 9, current_time);
    std::fs::remove_file(&old_record_path).expect("remove the record");
    File::open(&old_staging_directory)
        .expect("open the staging folder")
        .set_modified(current_time - build_day_duration(2.0))
        .expect("set the folder's modification time");
    let young_written_at = current_time - build_day_duration(0.5);
    let (young_staging_directory, young_record_path) =
        create_staged_upload(uploads_directory, 10, current_time);
    std::fs::remove_file(&young_record_path).expect("remove the record");
    File::open(&young_staging_directory)
        .expect("open the staging folder")
        .set_modified(young_written_at)
        .expect("set the folder's modification time");

    let next_pass_at = run_upload_cleanup_pass(uploads_directory, Some(30), current_time);

    assert_eq!(
        list_directory_names(uploads_directory),
        vec![format_staging_folder_name(TransferId::from_bytes([10; 32]))]
    );
    assert_eq!(
        next_pass_at,
        young_written_at + STAGING_FOLDER_LIFETIME_DURATION
    );
}

#[test]
fn a_pass_leaves_every_name_the_uploads_folder_format_does_not_write() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path();
    let current_time = build_test_current_time();
    let old_stamp = format_utc_basic_stamp(current_time - build_day_duration(400.0));
    let kept_names = [
        "notes.txt".to_string(),
        format!("{old_stamp}-3F9A0C1D"),
        format!("{old_stamp}-3f9a0c1"),
        ".staging-short".to_string(),
    ];
    for kept_name in &kept_names {
        std::fs::create_dir(uploads_directory.join(kept_name)).expect("make the folder");
    }

    run_upload_cleanup_pass(uploads_directory, Some(30), current_time);

    let mut expected_names = kept_names.to_vec();
    expected_names.sort();
    assert_eq!(list_directory_names(uploads_directory), expected_names);
}

#[test]
fn a_missing_uploads_folder_runs_the_next_pass_at_the_longest_wait() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let current_time = build_test_current_time();

    assert_eq!(
        run_upload_cleanup_pass(&uploads_root.path().join("uploads"), Some(30), current_time),
        current_time + STAGING_FOLDER_LIFETIME_DURATION
    );
}

#[cfg(unix)]
#[test]
fn a_symbolic_link_with_the_name_of_an_old_upload_is_removed_and_its_target_kept() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path().join("uploads");
    std::fs::create_dir(&uploads_directory).expect("make the uploads folder");
    let target_directory = uploads_root.path().join("kept");
    std::fs::create_dir(&target_directory).expect("make the link target");
    std::fs::write(target_directory.join("keep.txt"), b"keep").expect("write the target file");
    let current_time = build_test_current_time();
    let link_path = uploads_directory.join(format!(
        "{}-00000005",
        format_utc_basic_stamp(current_time - build_day_duration(40.0))
    ));
    std::os::unix::fs::symlink(&target_directory, &link_path).expect("make the link");

    run_upload_cleanup_pass(&uploads_directory, Some(30), current_time);

    assert!(link_path.symlink_metadata().is_err());
    assert!(target_directory.join("keep.txt").exists());
}

#[test]
fn a_finished_record_stays_while_its_folder_stays_and_goes_in_the_pass_that_deletes_the_folder() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path();
    let current_time = build_test_current_time();
    let old_upload = create_finished_upload(
        uploads_directory,
        current_time - build_day_duration(31.0),
        "0b0b0b0b",
    );
    let old_record_path = create_finished_record(
        uploads_directory,
        11,
        &read_folder_name(&old_upload),
        current_time - build_day_duration(31.0),
    );
    let young_upload = create_finished_upload(uploads_directory, current_time, "0c0c0c0c");
    let young_record_path = create_finished_record(
        uploads_directory,
        12,
        &read_folder_name(&young_upload),
        current_time - build_day_duration(3.0),
    );

    run_upload_cleanup_pass(uploads_directory, Some(30), current_time);

    assert!(!old_upload.exists());
    assert!(!old_record_path.exists());
    assert!(young_upload.join("shot.png").exists());
    assert!(young_record_path.exists());
}

#[test]
fn a_finished_record_whose_folder_keeps_the_staging_name_moves_the_folder_to_its_name() {
    let uploads_root = TempDir::new().expect("make a temporary folder");
    let uploads_directory = uploads_root.path();
    let current_time = build_test_current_time();
    let (staging_directory, _) = create_staged_upload(
        uploads_directory,
        13,
        current_time - build_day_duration(3.0),
    );
    let finished_folder_name = format!("{}-0d0d0d0d", format_utc_basic_stamp(current_time));
    let record_path = create_finished_record(
        uploads_directory,
        13,
        &finished_folder_name,
        current_time - build_day_duration(3.0),
    );

    run_upload_cleanup_pass(uploads_directory, Some(30), current_time);

    assert!(!staging_directory.exists());
    assert_eq!(
        std::fs::read(uploads_directory.join(&finished_folder_name).join("a.txt"))
            .expect("read the moved file"),
        b"a"
    );
    assert!(record_path.exists());
}
