//! Tests for the append-only write log.

use super::*;

#[test]
fn write_log_appends_writes_and_truncates_and_replays_after_reopen() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    {
        let mut log = WriteLog::create(data_file_path.clone()).expect("the log creates");
        log.append_write(2, b"abc", temp_directory.path())
            .expect("the write lands");
        log.append_write(4, b"XY", temp_directory.path())
            .expect("the second write lands");
        log.append_truncate(7, 10, temp_directory.path())
            .expect("the truncate lands");
        assert_eq!(log.effective_file_length(10), 7);
    }
    let log = WriteLog::open(data_file_path).expect("the log reopens");
    assert_eq!(log.effective_file_length(10), 7);
    let (written_ranges, range_bytes) =
        log.snapshot_ranges_and_bytes().expect("the snapshot reads");
    assert_eq!(
        written_ranges,
        vec![
            koshi_ipc::file_service::WrittenRange {
                start_offset_byte_count: 2,
                byte_count: 2,
            },
            koshi_ipc::file_service::WrittenRange {
                start_offset_byte_count: 4,
                byte_count: 2,
            },
        ]
    );
    assert_eq!(range_bytes, b"abXY");
    let mut output = [0u8; 7];
    log.overlay_into(0, 7, &mut output)
        .expect("the overlay reads");
    assert_eq!(output, [0, 0, b'a', b'b', b'X', b'Y', 0]);
}

#[test]
fn write_log_rebase_after_save_removes_nothing_when_empty_source() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    let mut log = WriteLog::create(data_file_path.clone()).expect("the log creates");
    log.append_write(0, b"one", temp_directory.path())
        .expect("the write lands");
    let end_offset = log.log_end_offset();
    assert!(!log
        .rebase_after_save(end_offset, 3)
        .expect("the rebase lands"));
    assert_eq!(log.effective_file_length(3), 3);
    assert_eq!(
        log.snapshot_ranges_and_bytes()
            .expect("the snapshot reads")
            .0,
        Vec::new()
    );
}

#[test]
fn write_log_extension_after_shortening_reads_zero_and_replays() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    {
        let mut log = WriteLog::create(data_file_path.clone()).expect("the log creates");
        log.append_write(0, b"abcdefghij", temp_directory.path())
            .expect("the write lands");
        log.append_truncate(2, 10, temp_directory.path())
            .expect("the shortening lands");
        log.append_truncate(6, 10, temp_directory.path())
            .expect("the extension lands");
        assert_eq!(log.effective_file_length(10), 6);
        let mut output = [9u8; 6];
        log.overlay_into(0, 6, &mut output)
            .expect("the overlay reads");
        assert_eq!(output, [b'a', b'b', 0, 0, 0, 0]);
    }
    let log = WriteLog::open(data_file_path).expect("the log reopens");
    assert_eq!(log.effective_file_length(10), 6);
    let (written_ranges, range_bytes) =
        log.snapshot_ranges_and_bytes().expect("the snapshot reads");
    assert_eq!(
        written_ranges,
        vec![
            koshi_ipc::file_service::WrittenRange {
                start_offset_byte_count: 0,
                byte_count: 2,
            },
            koshi_ipc::file_service::WrittenRange {
                start_offset_byte_count: 2,
                byte_count: 4,
            },
        ]
    );
    assert_eq!(range_bytes, [b'a', b'b', 0, 0, 0, 0]);
    let mut output = [9u8; 6];
    log.overlay_into(0, 6, &mut output)
        .expect("the overlay reads");
    assert_eq!(output, [b'a', b'b', 0, 0, 0, 0]);
}
