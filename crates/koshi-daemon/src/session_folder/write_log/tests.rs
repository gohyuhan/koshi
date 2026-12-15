//! Tests for the append-only write log.

use super::*;

#[test]
fn write_log_appends_writes_and_truncates_and_replays_after_reopen() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    {
        let mut log = WriteLog::create(data_file_path.clone()).expect("the log creates");
        log.append_write(2, b"abc", 10, temp_directory.path())
            .expect("the write lands");
        log.append_write(4, b"XY", 10, temp_directory.path())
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
    log.append_write(0, b"one", 0, temp_directory.path())
        .expect("the write lands");
    let end_offset = log.snapshot().log_end_offset;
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
        log.append_write(0, b"abcdefghij", 10, temp_directory.path())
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

#[test]
fn write_log_truncate_to_zero_then_extend_snapshots_and_reads_zero_range() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    {
        let mut log = WriteLog::create(data_file_path.clone()).expect("the log creates");
        log.append_truncate(0, 10, temp_directory.path())
            .expect("the shrink lands");
        log.append_truncate(10, 10, temp_directory.path())
            .expect("the extension lands");
        let snapshot = log.snapshot();
        assert_eq!(snapshot.file_length_bytes, 10);
        assert_eq!(
            snapshot.ranges,
            vec![SnapshotRange {
                start_offset_byte_count: 0,
                byte_count: 10,
                data_offset_in_log: None,
            }]
        );
        let mut output = [9u8; 10];
        log.overlay_into(0, 10, &mut output)
            .expect("the overlay reads");
        assert_eq!(output, [0; 10]);
    }
    let log = WriteLog::open(data_file_path).expect("the log reopens");
    let snapshot = log.snapshot();
    assert_eq!(snapshot.file_length_bytes, 10);
    assert_eq!(
        snapshot.ranges,
        vec![SnapshotRange {
            start_offset_byte_count: 0,
            byte_count: 10,
            data_offset_in_log: None,
        }]
    );
}

#[test]
fn write_log_write_after_truncate_fills_the_hole_with_zeros() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    {
        let mut log = WriteLog::create(data_file_path.clone()).expect("the log creates");
        log.append_truncate(0, 10, temp_directory.path())
            .expect("the shrink lands");
        log.append_write(7, b"abc", 10, temp_directory.path())
            .expect("the write lands");
        assert_eq!(log.effective_file_length(10), 10);
        let mut output = [9u8; 10];
        log.overlay_into(0, 10, &mut output)
            .expect("the overlay reads");
        assert_eq!(output, [0, 0, 0, 0, 0, 0, 0, b'a', b'b', b'c']);
        let snapshot = log.snapshot();
        assert_eq!(
            snapshot.ranges,
            vec![
                SnapshotRange {
                    start_offset_byte_count: 0,
                    byte_count: 7,
                    data_offset_in_log: None,
                },
                SnapshotRange {
                    start_offset_byte_count: 7,
                    byte_count: 3,
                    data_offset_in_log: Some(55),
                },
            ]
        );
    }
    let log = WriteLog::open(data_file_path).expect("the log reopens");
    let mut output = [9u8; 10];
    log.overlay_into(0, 10, &mut output)
        .expect("the overlay reads after reopen");
    assert_eq!(output, [0, 0, 0, 0, 0, 0, 0, b'a', b'b', b'c']);
}

#[test]
fn write_log_write_past_the_base_length_fills_the_hole_with_zeros() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    let mut log = WriteLog::create(data_file_path).expect("the log creates");
    log.append_write(12, b"xy", 10, temp_directory.path())
        .expect("the write lands");
    assert_eq!(log.effective_file_length(10), 14);
    let mut output = [9u8; 4];
    log.overlay_into(10, 14, &mut output)
        .expect("the overlay reads");
    assert_eq!(output, [0, 0, b'x', b'y']);
}

#[test]
fn write_log_rejects_a_write_past_the_offset_space_without_changing_state() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    let mut log = WriteLog::create(data_file_path.clone()).expect("the log creates");
    let error = log
        .append_write(u64::MAX - 1, b"ab", 0, temp_directory.path())
        .expect_err("the write refuses");
    assert!(matches!(
        error,
        WriteLogError::Io(ref io_error)
            if io_error.kind() == io::ErrorKind::InvalidInput
    ));
    assert_eq!(log.effective_file_length(3), 3);
    assert!(log.snapshot().ranges.is_empty());
    assert_eq!(log.snapshot().log_end_offset, 0);
}

#[test]
fn write_log_rebase_after_save_keeps_later_write_offsets_and_replays() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    {
        let mut log = WriteLog::create(data_file_path.clone()).expect("the log creates");
        log.append_write(0, b"one", 0, temp_directory.path())
            .expect("the first write lands");
        let sent_end = log.snapshot().log_end_offset;
        log.append_write(0, b"NEW", 0, temp_directory.path())
            .expect("the second write lands");
        assert!(log
            .rebase_after_save(sent_end, 3)
            .expect("the rebase lands"));
        let (written_ranges, range_bytes) =
            log.snapshot_ranges_and_bytes().expect("snapshot reads");
        assert_eq!(
            written_ranges,
            vec![WrittenRange {
                start_offset_byte_count: 0,
                byte_count: 3,
            }]
        );
        assert_eq!(range_bytes, b"NEW");
    }
    let log = WriteLog::open(data_file_path).expect("the log reopens");
    let (written_ranges, range_bytes) = log.snapshot_ranges_and_bytes().expect("snapshot reads");
    assert_eq!(
        written_ranges,
        vec![WrittenRange {
            start_offset_byte_count: 0,
            byte_count: 3,
        }]
    );
    assert_eq!(range_bytes, b"NEW");
}

#[test]
fn write_log_failed_chunk_rolls_back_written_bytes_and_ranges() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    let mut log = WriteLog::create(data_file_path).expect("the log creates");
    let byte_count = (COPY_CHUNK_BYTE_COUNT + 10) as u64;
    let mut fill_call_count = 0u32;
    let append_result = log.append_write_streamed(
        0,
        byte_count,
        0,
        temp_directory.path(),
        |_offset, output| {
            fill_call_count += 1;
            if fill_call_count == 2 {
                return Err(io::Error::other("the source stopped"));
            }
            output.fill(0x61);
            Ok(())
        },
    );
    assert!(append_result.is_err());
    let snapshot = log.snapshot();
    assert_eq!(snapshot.log_end_offset, 0);
    assert!(snapshot.ranges.is_empty());
    assert_eq!(log.effective_file_length(0), 0);
}

#[test]
fn write_log_clone_handle_starts_at_the_file_beginning() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("write-log.data");
    let mut log = WriteLog::create(data_file_path).expect("the log creates");
    log.append_write(0, b"abcd", 0, temp_directory.path())
        .expect("the write lands");
    std::io::Seek::seek(&mut log.data_file, std::io::SeekFrom::End(0)).expect("the log seek lands");
    let mut cloned_handle = log.try_clone_data_file().expect("the clone opens");
    let mut first_byte = [0u8; 1];
    std::io::Read::read_exact(&mut cloned_handle, &mut first_byte)
        .expect("the clone reads the first log byte");
    assert_eq!(first_byte[0], b'W');
}
