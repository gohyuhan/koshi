//! Tests for the held prefixes a resumed download keeps, for the restart
//! frame that names several files, for the receiver failure a sender reads
//! after a write fails, for a receiver that closes its end or goes silent
//! while a chunk write waits on it, for a set stop flag, for a stop while a
//! chunk write waits, and for when the sender is marked waiting for the
//! receiver.

use std::io::Write;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use koshi_ipc::transfer::decode_transfer_chunk_frame;
use koshi_ipc::transport::{build_frame_halves, Deadlined, ReceivedFrame};
use sha2::Digest;

use super::*;
use crate::transfer_inventory::{build_held_bytes_inventory, build_transfer_inventory};

/// The prefix of the entry `entry_index` whose bytes are `prefix_bytes`.
fn build_held_prefix(entry_index: u32, prefix_bytes: &[u8]) -> HeldPrefix {
    HeldPrefix {
        entry_index,
        held_byte_count: prefix_bytes.len() as u64,
        prefix_sha256: Sha256Digest::from_hasher(sha2::Sha256::new().chain_update(prefix_bytes)),
    }
}

#[test]
fn a_held_prefix_counts_only_when_its_bytes_match_the_file() {
    let transfer_inventory =
        build_held_bytes_inventory("report.pdf", b"report".to_vec()).expect("an inventory");

    let cases: [(Vec<HeldPrefix>, Vec<u64>); 8] = [
        (vec![build_held_prefix(0, b"rep")], vec![3]),
        (vec![build_held_prefix(0, b"report")], vec![6]),
        (vec![build_held_prefix(0, b"")], vec![0]),
        (vec![build_held_prefix(0, b"xyz")], vec![0]),
        (vec![build_held_prefix(0, b"report!")], vec![0]),
        (vec![build_held_prefix(1, b"rep")], vec![0]),
        (
            vec![build_held_prefix(0, b"xyz"), build_held_prefix(0, b"rep")],
            vec![0],
        ),
        (
            vec![build_held_prefix(1, b"rep"), build_held_prefix(0, b"rep")],
            vec![3],
        ),
    ];
    for (held_prefixes, expected_held_byte_counts) in cases {
        assert_eq!(
            compute_held_byte_count_by_entry(
                &transfer_inventory,
                &held_prefixes,
                &WorkProgress::default()
            ),
            expected_held_byte_counts,
            "{held_prefixes:?}"
        );
    }
}

#[test]
fn a_folder_or_a_file_that_shrank_after_the_walk_holds_nothing() {
    let source_folder = tempfile::tempdir().expect("a temporary folder");
    let docs_folder = source_folder.path().join("docs");
    std::fs::create_dir(&docs_folder).expect("make docs");
    std::fs::write(docs_folder.join("a.txt"), b"abcdef").expect("write a.txt");
    let transfer_inventory = build_transfer_inventory(
        std::slice::from_ref(&docs_folder),
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("an inventory");
    std::fs::write(docs_folder.join("a.txt"), b"ab").expect("shrink a.txt");

    assert_eq!(
        compute_held_byte_count_by_entry(
            &transfer_inventory,
            &[build_held_prefix(0, b""), build_held_prefix(1, b"abc"),],
            &WorkProgress::default(),
        ),
        vec![0, 0]
    );
    std::fs::write(docs_folder.join("a.txt"), b"abcdef").expect("restore a.txt");
    assert_eq!(
        compute_held_byte_count_by_entry(
            &transfer_inventory,
            &[build_held_prefix(1, b"abc")],
            &WorkProgress::default(),
        ),
        vec![0, 3]
    );
}

#[test]
fn the_check_and_the_send_of_held_bytes_record_a_step_for_each_block_read() {
    let file_bytes = vec![7u8; MAX_TRANSFER_CHUNK_BYTE_COUNT * 5 / 2];
    let transfer_inventory =
        build_held_bytes_inventory("report.bin", file_bytes.clone()).expect("an inventory");
    let check_progress = WorkProgress::default();

    let held_byte_count_by_entry = compute_held_byte_count_by_entry(
        &transfer_inventory,
        &[build_held_prefix(0, &file_bytes)],
        &check_progress,
    );

    assert_eq!(held_byte_count_by_entry, vec![file_bytes.len() as u64]);
    assert_eq!(check_progress.get_finished_step_count(), 3);
    let (mut receiver_connection, sender_connection) =
        koshi_test_support::fixtures::connect_test_socket_pair();
    let receiving_thread = std::thread::spawn(move || {
        let Ok(ReceivedFrame::Message(TransferSenderFrame::EntryDone { .. })) =
            receiver_connection.recv_message_or_binary::<TransferSenderFrame>()
        else {
            panic!("the sender writes the EntryDone of the held file");
        };
        receiver_connection
            .send(&TransferReceiverFrame::DownloadFinished {
                saved_names: vec!["report.bin".to_string()],
            })
            .expect("write the finish frame");
        receiver_connection
    });
    let sender_read_closer = sender_connection
        .create_read_closer()
        .expect("take the read direction");
    let (mut frame_reader, mut frame_writer) = sender_connection.split();
    let send_progress = WorkProgress::default();

    let send_result = send_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &transfer_inventory,
        held_byte_count_by_entry,
        &AtomicBool::new(false),
        &|| sender_read_closer.close(),
        &send_progress,
        |_| {},
    );
    drop(receiving_thread.join().expect("the receiver ends"));

    assert_eq!(
        send_result,
        Ok(FinishedTransfer::Download {
            saved_names: vec!["report.bin".to_string()]
        })
    );
    assert_eq!(send_progress.get_finished_step_count(), 3);
}

/// Run [`send_transfer_files`] for the files `a.log` (`ab`) and `b.log`
/// (`cd`) against a receiver that answers each chunk and, once both
/// `EntryDone` frames arrived, writes `restarted_frame`, then answers each
/// chunk again and writes `UploadFinished`. Hands back the send result and
/// the entry index of every chunk the receiver read, in order.
fn run_send_with_restart(
    restarted_frame: TransferReceiverFrame,
) -> (Result<FinishedTransfer, TransferSendError>, Vec<u32>) {
    let source_folder = tempfile::tempdir().expect("a temporary folder");
    let first_path = source_folder.path().join("a.log");
    let second_path = source_folder.path().join("b.log");
    std::fs::write(&first_path, b"ab").expect("write a.log");
    std::fs::write(&second_path, b"cd").expect("write b.log");
    let transfer_inventory = build_transfer_inventory(
        &[first_path, second_path],
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("an inventory");
    let (receiver_connection, sender_connection) =
        koshi_test_support::fixtures::connect_test_socket_pair();
    let receiving_thread = std::thread::spawn(move || {
        let (mut receiver_reader, mut receiver_writer) = receiver_connection.split();
        receiver_reader.set_deadline(Some(std::time::Instant::now() + Duration::from_secs(10)));
        let mut chunk_entry_indexes = Vec::new();
        let mut entry_done_count = 0;
        let mut is_restart_sent = false;
        loop {
            let Ok(sender_frame) = receiver_reader.recv_message_or_binary::<TransferSenderFrame>()
            else {
                return chunk_entry_indexes;
            };
            match sender_frame {
                ReceivedFrame::Binary(frame_payload) => {
                    let chunk_frame =
                        decode_transfer_chunk_frame(frame_payload).expect("a chunk frame");
                    chunk_entry_indexes.push(chunk_frame.get_entry_index());
                    receiver_writer
                        .send(&TransferReceiverFrame::ChunkTaken {
                            entry_index: chunk_frame.get_entry_index(),
                            held_byte_count: 2,
                        })
                        .expect("answer the chunk");
                }
                ReceivedFrame::Message(TransferSenderFrame::EntryDone { .. }) => {
                    entry_done_count += 1;
                    if entry_done_count == 2 && !is_restart_sent {
                        is_restart_sent = true;
                        entry_done_count = 0;
                        receiver_writer
                            .send(&restarted_frame)
                            .expect("write the restart");
                    } else if entry_done_count == 2 {
                        let _ = receiver_writer.send(&TransferReceiverFrame::UploadFinished {
                            remote_paths: vec!["/home/user/a.log".to_string()],
                        });
                    }
                }
                ReceivedFrame::Message(_) => return chunk_entry_indexes,
            }
        }
    });
    let sender_read_closer = sender_connection
        .create_read_closer()
        .expect("take the read direction");
    let (mut frame_reader, mut frame_writer) = sender_connection.split();

    let send_result = send_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &transfer_inventory,
        vec![0, 0],
        &AtomicBool::new(false),
        &|| sender_read_closer.close(),
        &WorkProgress::default(),
        |_| {},
    );
    drop(frame_writer);
    drop(frame_reader);
    drop(sender_read_closer);
    (
        send_result,
        receiving_thread.join().expect("the receiver ends"),
    )
}

#[test]
fn a_restart_frame_naming_two_files_sends_both_again_in_list_order() {
    let (send_result, chunk_entry_indexes) =
        run_send_with_restart(TransferReceiverFrame::EntriesRestarted {
            entry_indexes: vec![1, 0],
        });

    assert_eq!(
        send_result,
        Ok(FinishedTransfer::Upload {
            remote_paths: vec!["/home/user/a.log".to_string()]
        })
    );
    assert_eq!(chunk_entry_indexes, vec![0, 1, 1, 0]);
}

#[test]
fn a_restart_frame_naming_one_file_twice_fails_as_a_malformed_answer() {
    let (send_result, chunk_entry_indexes) =
        run_send_with_restart(TransferReceiverFrame::EntriesRestarted {
            entry_indexes: vec![0, 0],
        });

    assert_eq!(
        send_result,
        Err(TransferSendError::Failed {
            transfer_failure: TransferFailure::MalformedFrame {
                error_detail: "the receiver restarted a file that it cannot restart".to_string(),
            }
        })
    );
    assert_eq!(chunk_entry_indexes, vec![0, 1]);
}

#[test]
fn a_receiver_that_failed_and_closed_before_the_chunk_gives_its_failure_not_a_link_end() {
    let transfer_inventory =
        build_held_bytes_inventory("report.pdf", b"abc".to_vec()).expect("an inventory");
    let (mut receiver_connection, sender_connection) =
        koshi_test_support::fixtures::connect_test_socket_pair();
    receiver_connection
        .send(&TransferReceiverFrame::TransferFailed {
            transfer_failure: TransferFailure::NoDownloadFolder,
        })
        .expect("write the failure");
    drop(receiver_connection);
    let sender_read_closer = sender_connection
        .create_read_closer()
        .expect("take the read direction");
    let (mut frame_reader, mut frame_writer) = sender_connection.split();

    let send_result = send_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &transfer_inventory,
        vec![0],
        &AtomicBool::new(false),
        &|| sender_read_closer.close(),
        &WorkProgress::default(),
        |_| {},
    );

    assert_eq!(
        send_result,
        Err(TransferSendError::Failed {
            transfer_failure: TransferFailure::NoDownloadFolder
        })
    );
}

#[test]
fn two_readers_of_one_held_file_each_read_their_own_bytes() {
    let drop_root = tempfile::TempDir::new().expect("make a temporary folder");
    let file_path = drop_root.path().join("report.log");
    std::fs::write(&file_path, b"abcdef").expect("write the file");
    let transfer_inventory = build_transfer_inventory(
        std::slice::from_ref(&file_path),
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("the inventory");
    let mut first_reader = open_entry_source(&transfer_inventory.entry_sources[0])
        .expect("the first reader")
        .expect("a file");
    let mut second_reader = open_entry_source(&transfer_inventory.entry_sources[0])
        .expect("the second reader")
        .expect("a file");
    let mut first_bytes = [0; 2];
    let mut second_bytes = [0; 3];
    let mut next_first_bytes = [0; 2];

    first_reader
        .read_exact(&mut first_bytes)
        .expect("read 2 bytes");
    second_reader
        .read_exact(&mut second_bytes)
        .expect("read 3 bytes");
    first_reader
        .read_exact(&mut next_first_bytes)
        .expect("read 2 more bytes");

    assert_eq!(&first_bytes, b"ab");
    assert_eq!(&second_bytes, b"abc");
    assert_eq!(&next_first_bytes, b"cd");
}

#[test]
fn a_chunk_write_that_runs_out_of_time_ends_the_transfer_without_reading_the_receiver() {
    let transfer_inventory = build_held_bytes_inventory("report.bin", vec![7u8; 32 * 1024 * 1024])
        .expect("an inventory");
    let (_receiver_connection, sender_connection) =
        koshi_test_support::fixtures::connect_test_socket_pair();
    let sender_read_closer = sender_connection
        .create_read_closer()
        .expect("take the read direction");
    let (mut frame_reader, mut frame_writer) = sender_connection.split();
    frame_writer.set_idle_timeout(Some(Duration::from_millis(300)));
    let receiver_read_timeout_duration = Duration::from_secs(5);
    frame_reader.set_idle_timeout(Some(receiver_read_timeout_duration));

    let send_started_at = Instant::now();
    let send_result = send_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &transfer_inventory,
        vec![0],
        &AtomicBool::new(false),
        &|| sender_read_closer.close(),
        &WorkProgress::default(),
        |_| {},
    );
    let send_duration = send_started_at.elapsed();

    assert_eq!(
        send_result,
        Err(TransferSendError::LinkEnded {
            error_detail: "ipc transport error: this step ran out of time".to_string(),
        })
    );
    assert!(
        send_duration < receiver_read_timeout_duration,
        "the send returned after {send_duration:?}"
    );
}

/// One handle on a loopback TCP socket, read or written as one half of a
/// framed connection. `set_idle_timeout` sets the one socket timeout
/// `set_socket_timeout` names, and a socket call that runs out of time fails
/// with [`io::ErrorKind::TimedOut`] and the text `this step ran out of time`.
/// `set_deadline` sets nothing.
struct TestTcpHalf {
    /// The socket handle this half reads or writes.
    tcp_stream: TcpStream,
    /// [`TcpStream::set_read_timeout`] for the reading half, and
    /// [`TcpStream::set_write_timeout`] for the writing half.
    set_socket_timeout: fn(&TcpStream, Option<Duration>) -> io::Result<()>,
}

impl TestTcpHalf {
    /// The [`io::ErrorKind::TimedOut`] error for a socket call that ran out of
    /// time, and every other error as it is.
    fn convert_socket_error(socket_error: io::Error) -> io::Error {
        if matches!(
            socket_error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ) {
            return io::Error::new(io::ErrorKind::TimedOut, "this step ran out of time");
        }
        socket_error
    }
}

impl Read for TestTcpHalf {
    fn read(&mut self, read_bytes: &mut [u8]) -> io::Result<usize> {
        self.tcp_stream
            .read(read_bytes)
            .map_err(TestTcpHalf::convert_socket_error)
    }
}

impl Write for TestTcpHalf {
    fn write(&mut self, written_bytes: &[u8]) -> io::Result<usize> {
        self.tcp_stream
            .write(written_bytes)
            .map_err(TestTcpHalf::convert_socket_error)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp_stream.flush()
    }
}

impl Deadlined for TestTcpHalf {
    fn set_deadline(&mut self, _deadline: Option<Instant>) {}

    fn set_idle_timeout(&mut self, idle_timeout: Option<Duration>) {
        let _ = (self.set_socket_timeout)(&self.tcp_stream, idle_timeout);
    }
}

/// A loopback TCP connection: the sender's two framed halves, with each
/// socket call of the reading half waiting at most `read_idle_timeout` and
/// each of the writing half at most 30 seconds; a handle on the sender's
/// socket; and the receiver's socket.
fn connect_test_tcp_transfer(
    read_idle_timeout: Duration,
) -> (FrameReader, FrameWriter, TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let sender_socket = TcpStream::connect(listener.local_addr().expect("read the bound address"))
        .expect("connect the sender");
    let (receiver_socket, _) = listener.accept().expect("accept the sender");
    let (mut frame_reader, mut frame_writer) = build_frame_halves(
        Box::new(TestTcpHalf {
            tcp_stream: sender_socket.try_clone().expect("clone the socket"),
            set_socket_timeout: TcpStream::set_read_timeout,
        }),
        Box::new(TestTcpHalf {
            tcp_stream: sender_socket.try_clone().expect("clone the socket"),
            set_socket_timeout: TcpStream::set_write_timeout,
        }),
    );
    frame_reader.set_idle_timeout(Some(read_idle_timeout));
    frame_writer.set_idle_timeout(Some(Duration::from_secs(30)));
    (frame_reader, frame_writer, sender_socket, receiver_socket)
}

#[test]
fn a_receiver_that_closes_its_end_and_stops_reading_ends_the_send_at_once() {
    // 32 MiB is past every loopback socket buffer, so a chunk write waits on
    // the receiver that never reads. The write's own idle timeout is 30
    // seconds.
    let transfer_inventory = build_held_bytes_inventory("report.bin", vec![7u8; 32 * 1024 * 1024])
        .expect("an inventory");
    let (mut frame_reader, mut frame_writer, sender_socket, receiver_socket) =
        connect_test_tcp_transfer(Duration::from_secs(30));
    receiver_socket
        .shutdown(Shutdown::Write)
        .expect("close the receiver's end");

    let send_started_at = Instant::now();
    let send_result = send_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &transfer_inventory,
        vec![0],
        &AtomicBool::new(false),
        &|| koshi_ipc::tls::shut_down_tcp_stream(&sender_socket),
        &WorkProgress::default(),
        |_| {},
    );
    let send_duration = send_started_at.elapsed();

    assert_eq!(
        send_result,
        Err(TransferSendError::LinkEnded {
            error_detail: "ipc peer disconnected".to_string(),
        })
    );
    assert!(
        send_duration < Duration::from_secs(5),
        "the send returned after {send_duration:?}"
    );
}

#[test]
fn a_receiver_that_sends_nothing_ends_the_send_after_one_read_idle_timeout() {
    // The receiver neither reads nor closes. The reading half gives up after
    // 1 second of silence; the waiting chunk write would wait 30 seconds.
    let transfer_inventory = build_held_bytes_inventory("report.bin", vec![7u8; 32 * 1024 * 1024])
        .expect("an inventory");
    let (mut frame_reader, mut frame_writer, sender_socket, _receiver_socket) =
        connect_test_tcp_transfer(Duration::from_secs(1));

    let send_started_at = Instant::now();
    let send_result = send_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &transfer_inventory,
        vec![0],
        &AtomicBool::new(false),
        &|| koshi_ipc::tls::shut_down_tcp_stream(&sender_socket),
        &WorkProgress::default(),
        |_| {},
    );
    let send_duration = send_started_at.elapsed();

    assert_eq!(
        send_result,
        Err(TransferSendError::LinkEnded {
            error_detail: "ipc transport error: this step ran out of time".to_string(),
        })
    );
    assert!(
        send_duration < Duration::from_secs(5),
        "the send returned after {send_duration:?}"
    );
}

#[test]
fn a_write_that_runs_out_of_time_after_the_receiver_closed_its_end_reports_the_closed_end() {
    // `end_connection` does nothing here, so the waiting chunk write ends by
    // its own 1-second idle timeout with an error that is not a hang-up, as a
    // Windows write after a shutdown fails with `WSAESHUTDOWN`. The reading
    // thread queued the receiver's end of the stream before that.
    let transfer_inventory = build_held_bytes_inventory("report.bin", vec![7u8; 32 * 1024 * 1024])
        .expect("an inventory");
    let (mut frame_reader, mut frame_writer, _sender_socket, receiver_socket) =
        connect_test_tcp_transfer(Duration::from_secs(30));
    frame_writer.set_idle_timeout(Some(Duration::from_secs(1)));
    receiver_socket
        .shutdown(Shutdown::Write)
        .expect("close the receiver's end");

    let send_result = send_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &transfer_inventory,
        vec![0],
        &AtomicBool::new(false),
        &|| {},
        &WorkProgress::default(),
        |_| {},
    );

    assert_eq!(
        send_result,
        Err(TransferSendError::LinkEnded {
            error_detail: "ipc peer disconnected".to_string(),
        })
    );
}

#[test]
fn a_set_stop_flag_ends_the_send_before_its_first_chunk_and_ends_the_reading_thread() {
    // The receiver keeps its end open and sends nothing: the reading thread
    // ends only through the read direction the send closes.
    let transfer_inventory =
        build_held_bytes_inventory("report.pdf", b"abc".to_vec()).expect("an inventory");
    let (receiver_connection, sender_connection) =
        koshi_test_support::fixtures::connect_test_socket_pair();
    let sender_read_closer = sender_connection
        .create_read_closer()
        .expect("take the read direction");
    let (mut frame_reader, mut frame_writer) = sender_connection.split();
    frame_reader.set_idle_timeout(Some(Duration::from_secs(5)));
    let (mut receiver_reader, _receiver_writer) = receiver_connection.split();
    receiver_reader.set_deadline(Some(Instant::now() + Duration::from_secs(10)));

    let send_started_at = Instant::now();
    let send_result = send_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &transfer_inventory,
        vec![0],
        &AtomicBool::new(true),
        &|| sender_read_closer.close(),
        &WorkProgress::default(),
        |_| {},
    );
    let send_duration = send_started_at.elapsed();
    drop(frame_writer);
    drop(frame_reader);
    drop(sender_read_closer);

    assert_eq!(send_result, Err(TransferSendError::Stopped));
    assert!(
        send_duration < Duration::from_secs(5),
        "the send returned after {send_duration:?}"
    );
    let Err(IpcError::Disconnected) =
        receiver_reader.recv_message_or_binary::<TransferSenderFrame>()
    else {
        panic!("a chunk went out after the stop");
    };
}

#[test]
fn a_receiver_that_closes_its_end_while_held_bytes_are_hashed_ends_the_send_before_the_next_chunk()
{
    // 1 GiB, all of it held: the send only hashes it. The receiver closed its
    // end before the send started.
    let source_root = tempfile::TempDir::new().expect("make a temporary folder");
    let source_path = source_root.path().join("disk.img");
    let source_byte_count: u64 = 1024 * 1024 * 1024;
    std::fs::File::create(&source_path)
        .and_then(|source_file| source_file.set_len(source_byte_count))
        .expect("write the source file");
    let transfer_inventory = build_transfer_inventory(
        std::slice::from_ref(&source_path),
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("an inventory");
    let (mut frame_reader, mut frame_writer, sender_socket, receiver_socket) =
        connect_test_tcp_transfer(Duration::from_secs(30));
    receiver_socket
        .shutdown(Shutdown::Write)
        .expect("close the receiver's end");
    let send_work_progress = WorkProgress::default();

    let send_result = send_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &transfer_inventory,
        vec![source_byte_count],
        &AtomicBool::new(false),
        &|| koshi_ipc::tls::shut_down_tcp_stream(&sender_socket),
        &send_work_progress,
        |_| {},
    );

    assert_eq!(
        send_result,
        Err(TransferSendError::LinkEnded {
            error_detail: "ipc peer disconnected".to_string(),
        })
    );
    let source_chunk_count = source_byte_count / MAX_TRANSFER_CHUNK_BYTE_COUNT as u64;
    let hashed_chunk_count = send_work_progress.get_finished_step_count();
    assert!(
        hashed_chunk_count < source_chunk_count,
        "the send hashed {hashed_chunk_count} of {source_chunk_count} chunks"
    );
}

#[test]
fn a_set_stop_flag_ends_the_send_before_it_hashes_a_held_chunk() {
    let transfer_inventory =
        build_held_bytes_inventory("report.pdf", b"abc".to_vec()).expect("an inventory");
    let (_receiver_connection, sender_connection) =
        koshi_test_support::fixtures::connect_test_socket_pair();
    let sender_read_closer = sender_connection
        .create_read_closer()
        .expect("take the read direction");
    let (mut frame_reader, mut frame_writer) = sender_connection.split();
    frame_reader.set_idle_timeout(Some(Duration::from_secs(5)));
    let send_work_progress = WorkProgress::default();

    let send_result = send_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &transfer_inventory,
        vec![3],
        &AtomicBool::new(true),
        &|| sender_read_closer.close(),
        &send_work_progress,
        |_| {},
    );
    drop(frame_writer);
    drop(frame_reader);
    drop(sender_read_closer);

    assert_eq!(send_result, Err(TransferSendError::Stopped));
    assert_eq!(send_work_progress.get_finished_step_count(), 0);
}

#[test]
fn a_stop_while_a_local_chunk_write_waits_ends_the_write_at_once_and_gives_stopped() {
    use std::io::Read as _;

    // 4 MiB, nothing held. The receiver reads the first 4 bytes of the first
    // chunk frame, then reads nothing more.
    let transfer_inventory =
        build_held_bytes_inventory("disk.img", vec![7; 4 * MAX_TRANSFER_CHUNK_BYTE_COUNT])
            .expect("an inventory");
    let (receiver_connection, sender_connection) =
        koshi_test_support::fixtures::connect_test_socket_pair();
    let sender_connection_closer = sender_connection
        .create_connection_closer()
        .expect("take the connection closer");
    let (mut frame_reader, mut frame_writer) = sender_connection.split();
    frame_reader.set_idle_timeout(Some(Duration::from_secs(10)));
    frame_writer.set_idle_timeout(Some(Duration::from_secs(10)));
    let (mut receiver_reader, _receiver_writer) = receiver_connection.split_raw();
    let should_stop = AtomicBool::new(false);

    let send_started_at = Instant::now();
    let send_result = std::thread::scope(|thread_scope| {
        thread_scope.spawn(|| {
            let mut frame_head_bytes = [0u8; 4];
            receiver_reader
                .read_exact(&mut frame_head_bytes)
                .expect("the first chunk frame starts");
            should_stop.store(true, Ordering::SeqCst);
            sender_connection_closer.close();
        });
        send_transfer_files(
            &mut frame_reader,
            &mut frame_writer,
            &transfer_inventory,
            vec![0],
            &should_stop,
            &|| sender_connection_closer.close(),
            &WorkProgress::default(),
            |_| {},
        )
    });
    let send_duration = send_started_at.elapsed();

    assert_eq!(send_result, Err(TransferSendError::Stopped));
    assert!(
        send_duration < Duration::from_secs(5),
        "the send returned after {send_duration:?}"
    );
}

#[test]
fn the_sender_is_marked_waiting_only_while_it_waits_for_a_receiver_frame() {
    // The receiver reads nothing while the first chunk write waits on it, then
    // reads every frame and answers the last one.
    let transfer_inventory =
        build_held_bytes_inventory("report.bin", vec![7u8; 4 * 1024 * 1024]).expect("an inventory");
    let (receiver_connection, sender_connection) =
        koshi_test_support::fixtures::connect_test_socket_pair();
    let sender_read_closer = sender_connection
        .create_read_closer()
        .expect("take the read direction");
    let (mut frame_reader, mut frame_writer) = sender_connection.split();
    let send_progress = WorkProgress::default();
    frame_reader.skip_keepalive_frames(&send_progress);
    let observed_progress = send_progress.clone();
    let receiving_thread = std::thread::spawn(move || {
        let observation_deadline = Instant::now() + Duration::from_secs(10);
        while observed_progress.get_finished_step_count() == 0 {
            assert!(Instant::now() < observation_deadline, "no chunk was read");
            std::thread::yield_now();
        }
        let sending_window_end = Instant::now() + Duration::from_millis(300);
        let mut is_marked_waiting_while_sending = false;
        while Instant::now() < sending_window_end {
            is_marked_waiting_while_sending |= observed_progress.is_reader_waiting();
        }
        let (mut receiver_reader, mut receiver_writer) = receiver_connection.split();
        receiver_reader.set_deadline(Some(observation_deadline));
        let mut chunk_count = 0;
        loop {
            match receiver_reader
                .recv_message_or_binary::<TransferSenderFrame>()
                .expect("read the sender's next frame")
            {
                ReceivedFrame::Binary(_) => chunk_count += 1,
                ReceivedFrame::Message(TransferSenderFrame::EntryDone { .. }) => break,
                ReceivedFrame::Message(_) => panic!("a chunk or an EntryDone"),
            }
        }
        while !observed_progress.is_reader_waiting() {
            assert!(
                Instant::now() < observation_deadline,
                "the sender was never marked waiting for the answer"
            );
            std::thread::yield_now();
        }
        for _ in 0..chunk_count {
            receiver_writer
                .send(&TransferReceiverFrame::ChunkTaken {
                    entry_index: 0,
                    held_byte_count: 0,
                })
                .expect("answer a chunk");
        }
        receiver_writer
            .send(&TransferReceiverFrame::UploadFinished {
                remote_paths: vec!["/home/user/report.bin".to_string()],
            })
            .expect("finish the upload");
        is_marked_waiting_while_sending
    });

    let send_result = send_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &transfer_inventory,
        vec![0],
        &AtomicBool::new(false),
        &|| sender_read_closer.close(),
        &send_progress,
        |_| {},
    );

    assert_eq!(
        send_result,
        Ok(FinishedTransfer::Upload {
            remote_paths: vec!["/home/user/report.bin".to_string()]
        })
    );
    assert!(
        !receiving_thread.join().expect("the receiver ends"),
        "the sender was marked waiting while its first chunk write waited"
    );
    assert!(!send_progress.is_reader_waiting());
}

#[test]
fn a_receiver_that_restarts_many_held_files_then_closes_ends_the_send_before_a_held_file_is_hashed()
{
    // 20 one-byte files and 1 GiB, all of them held. The receiver answers the
    // `EntryDone` of each one-byte file with `EntriesRestarted`, 2 more frames
    // than the queue holds, then closes its end.
    let restarted_file_count: u32 = 20;
    let source_root = tempfile::TempDir::new().expect("make a temporary folder");
    let mut source_paths = Vec::new();
    for file_index in 0..restarted_file_count {
        let small_path = source_root.path().join(format!("note-{file_index}.txt"));
        std::fs::write(&small_path, b"a").expect("write a one-byte file");
        source_paths.push(small_path);
    }
    let large_path = source_root.path().join("disk.img");
    let large_byte_count: u64 = 1024 * 1024 * 1024;
    std::fs::File::create(&large_path)
        .and_then(|large_file| large_file.set_len(large_byte_count))
        .expect("write the large file");
    source_paths.push(large_path);
    let transfer_inventory = build_transfer_inventory(
        &source_paths,
        &AtomicBool::new(false),
        &WorkProgress::default(),
    )
    .expect("an inventory");
    let held_byte_count_by_entry: Vec<u64> = transfer_inventory
        .transfer_entries
        .iter()
        .map(|transfer_entry| transfer_entry.byte_count)
        .collect();
    let (receiver_connection, sender_connection) =
        koshi_test_support::fixtures::connect_test_socket_pair();
    let receiving_thread = std::thread::spawn(move || {
        let (mut receiver_reader, mut receiver_writer) = receiver_connection.split();
        receiver_reader.set_deadline(Some(Instant::now() + Duration::from_secs(30)));
        let mut restarted_count = 0;
        while restarted_count < restarted_file_count {
            let Ok(ReceivedFrame::Message(TransferSenderFrame::EntryDone { entry_index, .. })) =
                receiver_reader.recv_message_or_binary::<TransferSenderFrame>()
            else {
                panic!("the sender writes an EntryDone for each held one-byte file");
            };
            receiver_writer
                .send(&TransferReceiverFrame::EntriesRestarted {
                    entry_indexes: vec![entry_index],
                })
                .expect("restart the file");
            restarted_count += 1;
        }
    });
    let sender_connection_closer = sender_connection
        .create_connection_closer()
        .expect("take the connection closer");
    let (mut frame_reader, mut frame_writer) = sender_connection.split();
    frame_reader.set_idle_timeout(Some(Duration::from_secs(30)));
    let send_work_progress = WorkProgress::default();

    let send_result = send_transfer_files(
        &mut frame_reader,
        &mut frame_writer,
        &transfer_inventory,
        held_byte_count_by_entry,
        &AtomicBool::new(false),
        &|| sender_connection_closer.close(),
        &send_work_progress,
        |_| {},
    );
    receiving_thread.join().expect("the receiver ends");

    assert_eq!(
        send_result,
        Err(TransferSendError::LinkEnded {
            error_detail: "ipc peer disconnected".to_string(),
        })
    );
    let large_chunk_count = large_byte_count / MAX_TRANSFER_CHUNK_BYTE_COUNT as u64;
    let hashed_chunk_count = send_work_progress.get_finished_step_count();
    assert!(
        hashed_chunk_count < u64::from(restarted_file_count) + large_chunk_count,
        "the send hashed {hashed_chunk_count} chunks"
    );
}
