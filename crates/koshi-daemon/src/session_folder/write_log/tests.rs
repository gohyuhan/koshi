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
        vec![WrittenRange {
            start_offset_byte_count: 2,
            byte_count: 4
        }]
    );
    assert_eq!(range_bytes, b"abXY");
    let mut read_bytes = [0u8; 7];
    log.overlay_into(0, 7, &mut read_bytes)
        .expect("the overlay reads");
    assert_eq!(read_bytes, [0, 0, b'a', b'b', b'X', b'Y', 0]);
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
        let mut read_bytes = [9u8; 6];
        log.overlay_into(0, 6, &mut read_bytes)
            .expect("the overlay reads");
        assert_eq!(read_bytes, [b'a', b'b', 0, 0, 0, 0]);
    }
    let log = WriteLog::open(data_file_path).expect("the log reopens");
    assert_eq!(log.effective_file_length(10), 6);
    let (written_ranges, range_bytes) =
        log.snapshot_ranges_and_bytes().expect("the snapshot reads");
    assert_eq!(
        written_ranges,
        vec![WrittenRange {
            start_offset_byte_count: 0,
            byte_count: 6
        }]
    );
    assert_eq!(range_bytes, [b'a', b'b', 0, 0, 0, 0]);
    let mut read_bytes = [9u8; 6];
    log.overlay_into(0, 6, &mut read_bytes)
        .expect("the overlay reads");
    assert_eq!(read_bytes, [b'a', b'b', 0, 0, 0, 0]);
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
        let mut read_bytes = [9u8; 10];
        log.overlay_into(0, 10, &mut read_bytes)
            .expect("the overlay reads");
        assert_eq!(read_bytes, [0; 10]);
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
        let mut read_bytes = [9u8; 10];
        log.overlay_into(0, 10, &mut read_bytes)
            .expect("the overlay reads");
        assert_eq!(read_bytes, [0, 0, 0, 0, 0, 0, 0, b'a', b'b', b'c']);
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
    let mut read_bytes = [9u8; 10];
    log.overlay_into(0, 10, &mut read_bytes)
        .expect("the overlay reads after reopen");
    assert_eq!(read_bytes, [0, 0, 0, 0, 0, 0, 0, b'a', b'b', b'c']);
}

#[test]
fn write_log_write_past_the_base_length_fills_the_hole_with_zeros() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    let mut log = WriteLog::create(data_file_path).expect("the log creates");
    log.append_write(12, b"xy", 10, temp_directory.path())
        .expect("the write lands");
    assert_eq!(log.effective_file_length(10), 14);
    let mut read_bytes = [9u8; 4];
    log.overlay_into(10, 14, &mut read_bytes)
        .expect("the overlay reads");
    assert_eq!(read_bytes, [0, 0, b'x', b'y']);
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
    assert_eq!(log.log_end_offset, 0);
}

#[test]
fn failed_edit_restores_the_previous_length_and_bytes_after_reopen() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("spool.data");
    let mut log = WriteLog::create(path.clone()).unwrap();
    log.commit_append(
        |log| log.append_write(0, b"abc", 10, folder.path()),
        || Ok(()),
    )
    .unwrap();
    let original = std::fs::read(&path).unwrap();
    let failed_edit = log.commit_append(
        |log| {
            log.append_zero_range(10, 10, folder.path())?;
            Err(WriteLogError::NoSpace)
        },
        || Ok(()),
    );
    assert!(matches!(failed_edit, Err(WriteLogError::NoSpace)));
    assert_eq!(log.effective_file_length(10), 10);
    assert_eq!(std::fs::read(&path).unwrap(), original);
    let failed_publish = log.commit_append(
        |log| log.append_truncate(1, 10, folder.path()),
        || Err(io::Error::other("metadata unavailable")),
    );
    assert!(
        matches!(failed_publish, Err(WriteLogError::Io(ref failure)) if failure.to_string() == "metadata unavailable")
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);
    let reopened = WriteLog::open(path).unwrap();
    assert_eq!(reopened.effective_file_length(10), 10);
    assert_eq!(
        reopened.snapshot_ranges_and_bytes().unwrap(),
        (
            vec![WrittenRange {
                start_offset_byte_count: 0,
                byte_count: 3
            }],
            b"abc".to_vec()
        )
    );
}

#[test]
fn write_log_failed_chunk_rolls_back_written_bytes_and_ranges() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    let mut log = WriteLog::create(data_file_path).expect("the log creates");
    let byte_count = (COPY_CHUNK_BYTE_COUNT + 10) as u64;
    let mut fill_call_count = 0u32;
    let append_result = log.commit_append(
        |log| {
            log.append_write_streamed(
                20,
                byte_count,
                10,
                temp_directory.path(),
                |_offset, chunk_bytes| {
                    fill_call_count += 1;
                    if fill_call_count == 2 {
                        return Err(io::Error::other("the source stopped"));
                    }
                    chunk_bytes.fill(0x61);
                    Ok(())
                },
            )
        },
        || Ok(()),
    );
    assert!(
        matches!(append_result, Err(WriteLogError::Io(ref failure)) if failure.to_string() == "the source stopped")
    );
    let snapshot = log.snapshot();
    assert_eq!(log.log_end_offset, 0);
    assert!(snapshot.ranges.is_empty());
    assert_eq!(log.effective_file_length(10), 10);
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
