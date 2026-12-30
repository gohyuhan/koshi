//! Tests for the append-only write log.

use std::io::Write;

use super::*;

fn commit_edit(
    log: &mut WriteLog,
    append: impl FnOnce(&mut LogCommit<'_>) -> Result<(), WriteLogError>,
) {
    log.commit_append(append, || Ok(()))
        .expect("the edit commits");
}

#[test]
fn write_log_appends_writes_and_truncates_and_replays_after_reopen() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    {
        let mut log = WriteLog::create(data_file_path.clone()).expect("the log creates");
        commit_edit(&mut log, |log| {
            log.append_write(2, b"abc", 10, temp_directory.path())
        });
        commit_edit(&mut log, |log| {
            log.append_write(4, b"XY", 10, temp_directory.path())
        });
        commit_edit(&mut log, |log| {
            log.append_truncate(7, 10, temp_directory.path())
        });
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
fn write_log_times_replay_after_reopen_and_a_change_of_bytes_ends_the_modified_time() {
    type LaterEdit = fn(&mut LogCommit<'_>, &Path) -> Result<(), WriteLogError>;
    let old_times = EntryTimes {
        accessed_time: Some(EntryTime::Now),
        modified_time: Some(EntryTime::UnixNanoseconds(-1_500_000_000)),
    };
    let access_time_alone = EntryTimes {
        modified_time: None,
        ..old_times
    };
    let later_edits: [(LaterEdit, EntryTimes); 5] = [
        (|_, _| Ok(()), old_times),
        (
            |log, folder_path| log.append_times(EntryTimes::default(), folder_path),
            old_times,
        ),
        (
            |log, folder_path| log.append_write(0, b"a", 10, folder_path),
            access_time_alone,
        ),
        (
            |log, folder_path| log.append_truncate(3, 10, folder_path),
            access_time_alone,
        ),
        (
            |log, folder_path| log.append_truncate(12, 10, folder_path),
            access_time_alone,
        ),
    ];
    for (edit_index, (later_edit, kept_times)) in later_edits.into_iter().enumerate() {
        let temp_directory = tempfile::tempdir().expect("the temp folder makes");
        let data_file_path = temp_directory.path().join("spool.data");
        {
            let mut log = WriteLog::create(data_file_path.clone()).expect("the log creates");
            commit_edit(&mut log, |log| {
                log.append_times(old_times, temp_directory.path())
            });
            commit_edit(&mut log, |log| later_edit(log, temp_directory.path()));
            assert_eq!(log.snapshot().entry_times, kept_times, "{edit_index}");
        }
        let log = WriteLog::open(data_file_path).expect("the log reopens");
        assert_eq!(log.snapshot().entry_times, kept_times, "{edit_index}");
    }
}

#[test]
fn write_log_extension_after_shortening_reads_zero_and_replays() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    {
        let mut log = WriteLog::create(data_file_path.clone()).expect("the log creates");
        commit_edit(&mut log, |log| {
            log.append_write(0, b"abcdefghij", 10, temp_directory.path())
        });
        commit_edit(&mut log, |log| {
            log.append_truncate(2, 10, temp_directory.path())
        });
        commit_edit(&mut log, |log| {
            log.append_truncate(6, 10, temp_directory.path())
        });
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
        commit_edit(&mut log, |log| {
            log.append_truncate(0, 10, temp_directory.path())
        });
        commit_edit(&mut log, |log| {
            log.append_truncate(10, 10, temp_directory.path())
        });
        let snapshot = log.snapshot();
        assert_eq!(log.effective_file_length(10), 10);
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
    assert_eq!(log.effective_file_length(10), 10);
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
        commit_edit(&mut log, |log| {
            log.append_truncate(0, 10, temp_directory.path())
        });
        commit_edit(&mut log, |log| {
            log.append_write(7, b"abc", 10, temp_directory.path())
        });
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
                    data_offset_in_log: Some(68),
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
    commit_edit(&mut log, |log| {
        log.append_write(12, b"xy", 10, temp_directory.path())
    });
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
        .commit_append(
            |log| log.append_write(u64::MAX - 1, b"ab", 0, temp_directory.path()),
            || Ok(()),
        )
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
    commit_edit(&mut log, |log| {
        log.append_write(0, b"abcd", 0, temp_directory.path())
    });
    std::io::Seek::seek(&mut log.data_file, std::io::SeekFrom::End(0)).expect("the log seek lands");
    let mut cloned_handle = log.try_clone_data_file().expect("the clone opens");
    let mut first_byte = [0u8; 1];
    std::io::Read::read_exact(&mut cloned_handle, &mut first_byte)
        .expect("the clone reads the first log byte");
    assert_eq!(first_byte[0], b'W');
}

#[test]
fn open_cuts_an_unfinished_commit_after_the_last_commit() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    let mut log = WriteLog::create(data_file_path.clone()).expect("the log creates");
    commit_edit(&mut log, |log| {
        log.append_write(2, b"abc", 10, temp_directory.path())
    });
    let committed_file_bytes = std::fs::read(&data_file_path).expect("the log reads");
    drop(log);
    let mut unfinished_record = Vec::new();
    unfinished_record.push(WRITE_RECORD_KIND);
    unfinished_record.extend_from_slice(&4u64.to_le_bytes());
    unfinished_record.extend_from_slice(&3u32.to_le_bytes());
    unfinished_record.extend_from_slice(b"xyz");
    let mut data_file = std::fs::OpenOptions::new()
        .append(true)
        .open(&data_file_path)
        .expect("the log opens for append");
    data_file
        .write_all(&unfinished_record)
        .expect("the unfinished record writes");
    drop(data_file);
    let reopened = WriteLog::open(data_file_path.clone()).expect("the log reopens");
    assert_eq!(
        std::fs::metadata(&data_file_path)
            .expect("the log metadata reads")
            .len(),
        committed_file_bytes.len() as u64
    );
    assert_eq!(
        std::fs::read(&data_file_path).expect("the log reads"),
        committed_file_bytes
    );
    assert_eq!(reopened.effective_file_length(10), 10);
    assert_eq!(
        reopened
            .snapshot_ranges_and_bytes()
            .expect("the snapshot reads"),
        (
            vec![WrittenRange {
                start_offset_byte_count: 2,
                byte_count: 3
            }],
            b"abc".to_vec()
        )
    );
}

#[test]
fn open_cuts_a_zero_filled_tail() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    let mut log = WriteLog::create(data_file_path.clone()).expect("the log creates");
    commit_edit(&mut log, |log| {
        log.append_write(0, b"abcd", 4, temp_directory.path())
    });
    let committed_file_bytes = std::fs::read(&data_file_path).expect("the log reads");
    let committed_byte_count = committed_file_bytes.len() as u64;
    drop(log);
    let data_file = std::fs::OpenOptions::new()
        .write(true)
        .open(&data_file_path)
        .expect("the log opens for extend");
    data_file
        .set_len(committed_byte_count + 40)
        .expect("the zero tail extends");
    drop(data_file);
    let reopened = WriteLog::open(data_file_path.clone()).expect("the log reopens");
    assert_eq!(
        std::fs::metadata(&data_file_path)
            .expect("the log metadata reads")
            .len(),
        committed_byte_count
    );
    assert_eq!(
        std::fs::read(&data_file_path).expect("the log reads"),
        committed_file_bytes
    );
    assert_eq!(
        reopened
            .snapshot_ranges_and_bytes()
            .expect("the snapshot reads"),
        (
            vec![WrittenRange {
                start_offset_byte_count: 0,
                byte_count: 4
            }],
            b"abcd".to_vec()
        )
    );
}

#[test]
fn open_cuts_a_last_commit_whose_bytes_do_not_match_its_crc() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    let mut log = WriteLog::create(data_file_path.clone()).expect("the log creates");
    commit_edit(&mut log, |log| {
        log.append_write(0, b"abc", 4, temp_directory.path())
    });
    let second_commit_start = std::fs::metadata(&data_file_path)
        .expect("the log metadata reads")
        .len();
    commit_edit(&mut log, |log| {
        log.append_write(3, b"de", 4, temp_directory.path())
    });
    drop(log);
    let mut file_bytes = std::fs::read(&data_file_path).expect("the log reads");
    let payload_byte_index = second_commit_start as usize + WRITE_RECORD_HEADER_BYTE_COUNT as usize;
    file_bytes[payload_byte_index] ^= 0xff;
    std::fs::write(&data_file_path, &file_bytes).expect("the damaged log writes");
    let reopened = WriteLog::open(data_file_path.clone()).expect("the log reopens");
    assert_eq!(
        std::fs::metadata(&data_file_path)
            .expect("the log metadata reads")
            .len(),
        second_commit_start
    );
    assert_eq!(
        std::fs::read(&data_file_path).expect("the log reads"),
        file_bytes[..second_commit_start as usize]
    );
    assert_eq!(reopened.effective_file_length(4), 4);
    assert_eq!(
        reopened
            .snapshot_ranges_and_bytes()
            .expect("the snapshot reads"),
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
fn open_refuses_a_damaged_payload_in_an_earlier_commit() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    let mut log = WriteLog::create(data_file_path.clone()).expect("the log creates");
    commit_edit(&mut log, |log| {
        log.append_write(0, b"abc", 4, temp_directory.path())
    });
    commit_edit(&mut log, |log| {
        log.append_write(3, b"d", 4, temp_directory.path())
    });
    drop(log);
    let mut file_bytes = std::fs::read(&data_file_path).expect("the log reads");
    let payload_byte_index = WRITE_RECORD_HEADER_BYTE_COUNT as usize;
    file_bytes[payload_byte_index] ^= 0xff;
    std::fs::write(&data_file_path, &file_bytes).expect("the damaged log writes");
    let open_error = WriteLog::open(data_file_path.clone()).expect_err("the damaged log refuses");
    assert_eq!(open_error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        open_error.to_string(),
        "the write log is damaged before its last commit"
    );
    assert_eq!(
        std::fs::read(&data_file_path).expect("the log reads"),
        file_bytes
    );
}

#[test]
fn open_refuses_a_damaged_kind_byte_and_keeps_the_file() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    let mut log = WriteLog::create(data_file_path.clone()).expect("the log creates");
    commit_edit(&mut log, |log| {
        log.append_write(0, b"abc", 3, temp_directory.path())
    });
    commit_edit(&mut log, |log| {
        log.append_write(3, b"de", 3, temp_directory.path())
    });
    drop(log);
    let mut file_bytes = std::fs::read(&data_file_path).expect("the log reads");
    file_bytes[0] = b'X';
    std::fs::write(&data_file_path, &file_bytes).expect("the damaged log writes");
    let open_error = WriteLog::open(data_file_path.clone()).expect_err("the damaged log refuses");
    assert_eq!(open_error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        open_error.to_string(),
        "the write log is damaged before its last commit"
    );
    assert_eq!(
        std::fs::read(&data_file_path).expect("the log reads"),
        file_bytes
    );
}

#[test]
fn open_refuses_damage_before_an_intact_last_commit() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let data_file_path = temp_directory.path().join("spool.data");
    let mut log = WriteLog::create(data_file_path.clone()).expect("the log creates");
    commit_edit(&mut log, |log| {
        log.append_write(0, b"abc", 3, temp_directory.path())
    });
    let middle_commit_start = std::fs::metadata(&data_file_path)
        .expect("the log metadata reads")
        .len() as usize;
    commit_edit(&mut log, |log| {
        log.append_write(3, b"def", 3, temp_directory.path())
    });
    commit_edit(&mut log, |log| {
        log.append_write(6, b"ghi", 3, temp_directory.path())
    });
    drop(log);
    let mut file_bytes = std::fs::read(&data_file_path).expect("the log reads");
    file_bytes[middle_commit_start + 9..middle_commit_start + 13]
        .copy_from_slice(&u32::MAX.to_le_bytes());
    std::fs::write(&data_file_path, &file_bytes).expect("the damaged log writes");
    let open_error = WriteLog::open(data_file_path.clone()).expect_err("the damaged log refuses");
    assert_eq!(open_error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        open_error.to_string(),
        "the write log is damaged before its last commit"
    );
    assert_eq!(
        std::fs::read(&data_file_path).expect("the log reads"),
        file_bytes
    );
}

#[test]
fn a_snapshot_names_the_file_parts_that_hold_a_dirty_byte() {
    let build_range = |start_offset_byte_count, byte_count| SnapshotRange {
        start_offset_byte_count,
        byte_count,
        data_offset_in_log: None,
    };
    let snapshot = LogSnapshot {
        ranges: vec![build_range(10, 5), build_range(20, 1)],
        entry_times: EntryTimes::default(),
    };

    for (start, end, has_bytes) in [
        (0, 10, false),
        (0, 11, true),
        (12, 13, true),
        (14, 15, true),
        (15, 20, false),
        (15, 21, true),
        (21, 90, false),
    ] {
        assert_eq!(
            snapshot.has_bytes_between(start, end),
            has_bytes,
            "{start}..{end}"
        );
    }
}
