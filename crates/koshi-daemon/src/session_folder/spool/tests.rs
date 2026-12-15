//! Tests for the write spool.

use koshi_ipc::file_service::WrittenRange;

use super::*;

fn stored_path() -> Vec<String> {
    vec![
        "home".to_string(),
        "user".to_string(),
        "report.pdf".to_string(),
    ]
}

#[test]
fn spool_write_truncate_overlay_and_snapshot() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let spool = Spool::open(temp_directory.path()).expect("the spool opens");
    let path_names = stored_path();
    spool
        .write(&path_names, "version-1", 10, 2, b"abc")
        .expect("the write lands");
    spool
        .write(&path_names, "version-1", 10, 4, b"XY")
        .expect("the second write lands");
    spool
        .truncate(&path_names, "version-1", 10, 8)
        .expect("the truncate lands");

    let description = spool.describe(&path_names).expect("the spool stands");
    assert_eq!(description.base_version, "version-1");
    assert_eq!(description.base_file_length_bytes, 10);
    assert_eq!(description.logical_length_bytes, 8);

    let mut output = [b'.'; 8];
    assert!(spool
        .overlay_into(&path_names, 0, 8, &mut output)
        .expect("the overlay reads"));
    assert_eq!(&output, b"..abXY..");

    let (finished_write, _) = spool
        .snapshot(&path_names)
        .expect("the spool stands")
        .expect("the snapshot reads");
    assert_eq!(
        finished_write.snapshot.written_ranges(),
        vec![
            WrittenRange {
                start_offset_byte_count: 2,
                byte_count: 2,
            },
            WrittenRange {
                start_offset_byte_count: 4,
                byte_count: 2,
            },
        ]
    );
    assert_eq!(
        finished_write.range_bytes().expect("the source bytes read"),
        b"abXY"
    );
    assert_eq!(finished_write.file_length_bytes, 8);
}

#[test]
fn spool_survives_reopen_and_clear_removes_files() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let path_names = stored_path();
    {
        let spool = Spool::open(temp_directory.path()).expect("the spool opens");
        spool
            .write(&path_names, "version-1", 10, 0, b"hello")
            .expect("the write lands");
    }
    let spool = Spool::open(temp_directory.path()).expect("the spool reopens");
    let mut output = [0u8; 5];
    assert!(spool
        .overlay_into(&path_names, 0, 5, &mut output)
        .expect("the overlay reads"));
    assert_eq!(&output, b"hello");
    let mut finished_writes = Vec::new();
    spool
        .drain(|finished_write| {
            finished_writes.push(finished_write);
            Ok::<(), ()>(())
        })
        .expect("the drain finishes");
    assert_eq!(finished_writes.len(), 1);
    assert_eq!(
        finished_writes[0]
            .range_bytes()
            .expect("the source bytes read"),
        b"hello"
    );
    assert!(spool.describe(&path_names).is_none());
    assert_eq!(
        std::fs::read_dir(temp_directory.path())
            .expect("the spool folder reads")
            .count(),
        0
    );
}

#[test]
fn spool_rebase_after_save_drops_sent_writes_and_keeps_newer_ones() {
    let temp_directory = tempfile::tempdir().expect("the temp folder makes");
    let spool = Spool::open(temp_directory.path()).expect("the spool opens");
    let path_names = stored_path();
    spool
        .write(&path_names, "version-1", 10, 0, b"sent")
        .expect("the first write lands");
    let (_, sent_log_end_offset) = spool
        .snapshot(&path_names)
        .expect("the spool stands")
        .expect("the snapshot reads");
    spool
        .write(&path_names, "version-1", 10, 6, b"new")
        .expect("the second write lands");
    spool
        .rebase_after_save(&path_names, sent_log_end_offset, 9, "version-2")
        .expect("the rebase lands");
    let description = spool.describe(&path_names).expect("the spool stands");
    assert_eq!(description.base_version, "version-2");
    assert_eq!(description.base_file_length_bytes, 9);
    assert_eq!(description.logical_length_bytes, 9);
    let (finished_write, _) = spool
        .snapshot(&path_names)
        .expect("the spool stands")
        .expect("the snapshot reads");
    assert_eq!(
        finished_write.snapshot.written_ranges(),
        vec![WrittenRange {
            start_offset_byte_count: 6,
            byte_count: 3,
        }]
    );
    assert_eq!(
        finished_write.range_bytes().expect("the source bytes read"),
        b"new"
    );
    assert_eq!(finished_write.base_version, "version-2");
}
