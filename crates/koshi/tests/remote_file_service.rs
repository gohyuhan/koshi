//! A file service connection against a real router and its TLS listener:
//! admission by grant, the read calls, the call gates, revoke and
//! takeover, and a router restart. The router runs under one test home.
//!
//! The viewer client under test is the production client in
//! `koshi_link::file_service_client`.

mod common;

use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use koshi_core::ids::SessionId;
use koshi_ipc::endpoint::EndpointFile;
use koshi_ipc::file_service::{
    read_file_service_record, CreateRequestId, CreatedLinkTarget, EntryChangeKind, EntryTimes,
    FileEntryKind, FileServiceCall, FileServiceEntry, FileServiceRefusal, FileServiceWatchRecord,
    WrittenRange,
};
use koshi_ipc::forward_stream::{
    split_stream_socket, StreamOpenRefusal, StreamSocket, StreamUrgency,
};
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::remote_wire::{
    format_version_refusal, open_remote_connection, RemoteClientFrame, RemoteServerFrame,
};
use koshi_ipc::router::{resolve_router_endpoint_path, RouterRequestKind, RouterResult};
use koshi_ipc::transport::{is_io_timeout, Connection};
use koshi_link::error::CliError;
use koshi_link::file_service_client::{
    dial_file_service_connection, CallNotSentReason, FileServiceCallError, FileServiceConnection,
    FileServiceDialError,
};
use koshi_test_support::timed_stream_socket::TimedStreamSocket;

use common::session_folder_desk::{path_names_of, write_file};
use common::{
    build_short_test_directory, connect_to_router, create_session, grant_device_access,
    resolve_log_directory_under_home, resolve_runtime_directory_under_home, send_router_request,
    start_router_with_remote_access, RunningRouter, RunningSessions, WAIT_DURATION,
};

/// How long one client-side call read waits for its answer: 10 seconds.
const CLIENT_CALL_READ_TIMEOUT_DURATION: Duration = Duration::from_secs(10);

/// One pair of connected stream sockets for one call stream.
fn create_client_socket_pair() -> io::Result<(StreamSocket, StreamSocket)> {
    #[cfg(unix)]
    {
        let (first_end, second_end) = std::os::unix::net::UnixStream::pair()?;
        Ok((
            StreamSocket::from_unix_stream(first_end),
            StreamSocket::from_unix_stream(second_end),
        ))
    }
    #[cfg(windows)]
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let listener_address = listener.local_addr()?;
        let client_end = std::net::TcpStream::connect(listener_address)?;
        let write_end_address = client_end.local_addr()?;
        let server_end = loop {
            let (accepted_stream, peer_address) = listener.accept()?;
            if peer_address == write_end_address {
                break accepted_stream;
            }
        };
        Ok((
            StreamSocket::from_tcp_stream(server_end),
            StreamSocket::from_tcp_stream(client_end),
        ))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no socket pair on this platform",
        ))
    }
}

/// Open one call stream on `connection` for `call` and write none of its
/// range bytes: a `WriteSessionFile` call waits for them. Built on the
/// connection's public engine.
fn open_idle_call_stream(
    connection: &FileServiceConnection,
    call: FileServiceCall,
) -> Result<TimedStreamSocket, FileServiceCallError> {
    let build_connection_ended =
        |_| FileServiceCallError::NotSent(CallNotSentReason::ConnectionEnded);
    let (engine_end_socket, client_end_socket) =
        create_client_socket_pair().map_err(build_connection_ended)?;
    let split_socket = split_stream_socket(engine_end_socket).map_err(build_connection_ended)?;
    match connection
        .get_engine()
        .open_call_stream(split_socket, StreamUrgency::Foreground, call)
    {
        Ok(_) => {}
        Err(StreamOpenRefusal::StreamLimitReached) => {
            return Err(FileServiceCallError::NotSent(
                CallNotSentReason::StreamLimitReached,
            ));
        }
        Err(StreamOpenRefusal::NotReady { .. } | StreamOpenRefusal::EngineClosed { .. }) => {
            return Err(FileServiceCallError::NotSent(
                CallNotSentReason::ConnectionEnded,
            ));
        }
    }
    Ok(TimedStreamSocket::from_stream_socket(
        client_end_socket,
        CLIENT_CALL_READ_TIMEOUT_DURATION,
    ))
}

/// Whether a read reached the end of its stream: no byte, or a failure other
/// than a timeout.
fn has_stream_ended(read_result: &io::Result<usize>) -> bool {
    match read_result {
        Ok(read_byte_count) => *read_byte_count == 0,
        Err(read_error) => !is_io_timeout(read_error),
    }
}

/// Every entry of one listing answer, across its folders.
fn list_folder_entries(
    connection: &FileServiceConnection,
    path_names: &[String],
) -> Result<Vec<FileServiceEntry>, FileServiceCallError> {
    let listed_folders = connection.list_folder(path_names, cfg!(windows))?;
    let mut collected_entries: Vec<FileServiceEntry> = Vec::new();
    for listed_folder in listed_folders {
        collected_entries.extend(listed_folder.entries);
    }
    Ok(collected_entries)
}

/// One router with remote access on and one running session.
struct FileServiceTestSession {
    _session_processes: RunningSessions,
    _router: RunningRouter,
    router_connection: Connection,
    listener_address: SocketAddr,
    certificate_fingerprint: String,
    session_id: SessionId,
    runtime_directory: PathBuf,
    server_home_directory: tempfile::TempDir,
}

fn start_file_service_test_session() -> FileServiceTestSession {
    let server_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(server_home_directory.path());
    let (router, mut router_connection, listener_address, certificate_fingerprint) =
        start_router_with_remote_access(server_home_directory.path(), &runtime_directory, "");
    let created_session = create_session(&mut router_connection);
    let session_id = created_session.session_id;
    FileServiceTestSession {
        server_home_directory,
        _router: router,
        router_connection,
        _session_processes: RunningSessions {
            runtime_directory: runtime_directory.clone(),
            session_addresses: vec![created_session],
        },
        listener_address,
        certificate_fingerprint,
        session_id,
        runtime_directory,
    }
}

fn grant_token(router_connection: &mut Connection, scope: TokenScope) -> ConnectionToken {
    grant_device_access(router_connection, "viewer", scope, None)
}

fn dial(
    test_session: &FileServiceTestSession,
    connection_token: &ConnectionToken,
) -> Result<FileServiceConnection, FileServiceDialError> {
    dial_file_service_connection(
        &[test_session.listener_address.to_string()],
        &test_session.certificate_fingerprint,
        connection_token,
    )
}

/// Poll calls on `connection` until one ends with a connection error.
fn wait_until_call_ends(connection: &FileServiceConnection, file_names: &[String]) {
    let deadline = Instant::now() + WAIT_DURATION;
    loop {
        match connection.read_entry_attributes(file_names) {
            Err(
                FileServiceCallError::ConnectionEnded
                | FileServiceCallError::NotSent(CallNotSentReason::ConnectionEnded),
            ) => return,
            Err(call_timed_out @ FileServiceCallError::CallTimedOut) => {
                panic!("the call timed out: {call_timed_out:?}")
            }
            Ok(_) => {
                assert!(Instant::now() < deadline, "the connection never ended");
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(other_error) => panic!("the call error is {other_error:?}"),
        }
    }
}

fn try_create_file_symlink(target: &str, link_path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link_path).expect("the symlink makes");
        true
    }
    #[cfg(windows)]
    {
        match std::os::windows::fs::symlink_file(target, link_path) {
            Ok(()) => true,
            Err(symlink_error) if symlink_error.raw_os_error() == Some(1314) => {
                eprintln!("skipping the symlink case: SeCreateSymbolicLinkPrivilege is not held");
                false
            }
            Err(symlink_error) => panic!("the symlink makes: {symlink_error}"),
        }
    }
}

#[test]
fn a_file_service_connection_admitted_by_a_whole_machine_grant_answers_read_calls() {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(&mut test_session.router_connection, TokenScope::HostWide);
    let subject_folder = test_session.server_home_directory.path().join("subject");
    std::fs::create_dir(&subject_folder).expect("the subject folder makes");
    let file_path = subject_folder.join("notes.txt");
    write_file(&file_path, b"hello notes");
    let has_link = try_create_file_symlink("notes.txt", &subject_folder.join("link.txt"));

    let connection = dial(&test_session, &granted_token).expect("the connection dials");

    let root_lists = connection
        .list_root_path_name_lists()
        .expect("the roots list");
    #[cfg(unix)]
    assert_eq!(root_lists, vec![Vec::<String>::new()]);
    #[cfg(windows)]
    assert!(!root_lists.is_empty());

    let file_names = path_names_of(&file_path);
    let attributes_answer = connection
        .read_entry_attributes(&file_names)
        .expect("the attributes read");
    let entry_name = attributes_answer.entry_name;
    let file_attributes = attributes_answer.attributes;
    assert_eq!(entry_name, "notes.txt");
    assert_eq!(file_attributes.entry_kind, FileEntryKind::RegularFile);
    assert_eq!(file_attributes.file_length_bytes, 11);

    let folder_entries = list_folder_entries(&connection, &path_names_of(&subject_folder))
        .expect("the folder lists");
    let entry_names: Vec<&str> = folder_entries
        .iter()
        .map(|entry| entry.entry_name.as_str())
        .collect();
    let mut sorted_entry_names = entry_names.clone();
    sorted_entry_names.sort_unstable();
    if has_link {
        assert_eq!(sorted_entry_names, ["link.txt", "notes.txt"]);
    } else {
        assert_eq!(sorted_entry_names, ["notes.txt"]);
    }

    let mut range_bytes: Vec<u8> = Vec::new();
    let range_answer = connection
        .read_byte_range(&file_names, 6, 5, &mut range_bytes)
        .expect("the range reads");
    assert_eq!(range_bytes, b"notes");
    assert_eq!(
        range_answer.head_file_version,
        range_answer.trailer_file_version
    );
    assert_eq!(range_answer.byte_count_read, 5);

    if has_link {
        let link_names = path_names_of(&subject_folder.join("link.txt"));
        let contained_target = connection
            .read_link_target_names(&link_names)
            .expect("the link target reads");
        assert_eq!(contained_target, Some(vec!["notes.txt".to_string()]));
    }

    connection.close();
}

#[test]
fn a_file_service_hello_with_a_one_session_grant_is_not_admitted() {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(
        &mut test_session.router_connection,
        TokenScope::Session(test_session.session_id),
    );
    match dial(&test_session, &granted_token) {
        Err(FileServiceDialError::NotAdmitted(CliError::AccessRefused { .. })) => {}
        other => panic!("the dial outcome is {other:?}"),
    }
}

#[test]
fn a_file_service_dial_reaches_the_second_address_when_nothing_listens_at_the_first() {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(&mut test_session.router_connection, TokenScope::HostWide);
    let file_path = test_session.server_home_directory.path().join("notes.txt");
    write_file(&file_path, b"notes");

    let connection = dial_file_service_connection(
        &[
            "127.0.0.1:1".to_string(),
            test_session.listener_address.to_string(),
        ],
        &test_session.certificate_fingerprint,
        &granted_token,
    )
    .expect("the second address answers");

    connection
        .read_entry_attributes(&path_names_of(&file_path))
        .expect("the connection answers a call");
}

#[test]
fn a_file_service_hello_with_a_wrong_secret_is_not_admitted() {
    let test_session = start_file_service_test_session();
    let wrong_token = ConnectionToken::generate();
    match dial(&test_session, &wrong_token) {
        Err(FileServiceDialError::NotAdmitted(CliError::AccessRefused { .. })) => {}
        other => panic!("the dial outcome is {other:?}"),
    }
}

#[test]
fn a_file_service_hello_with_a_disjoint_version_range_gets_the_version_refusal() {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(&mut test_session.router_connection, TokenScope::HostWide);
    let hello_frame = RemoteClientFrame::FileServiceHello {
        minimum_remote_version: 2,
        maximum_remote_version: 2,
        connection_token: granted_token,
    };
    let opened_connection = open_remote_connection(
        &[test_session.listener_address.to_string()],
        &test_session.certificate_fingerprint,
        &hello_frame,
        Duration::from_secs(10),
        None,
        None,
        || {},
    )
    .expect("the hello exchange completes");
    assert_eq!(
        opened_connection.opening_answer,
        RemoteServerFrame::Refused {
            message: format_version_refusal(2, 2),
            remote_protocol_version: None,
            server_remote_protocol_versions: Some((4, 4)),
        }
    );
}

#[test]
fn a_revoked_grant_ends_the_file_service_connection() {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(&mut test_session.router_connection, TokenScope::HostWide);
    let file_path = test_session.server_home_directory.path().join("notes.txt");
    write_file(&file_path, b"notes");
    let file_names = path_names_of(&file_path);
    let connection = dial(&test_session, &granted_token).expect("the connection dials");
    connection
        .read_entry_attributes(&file_names)
        .expect("the attributes read before the revoke");

    let revoke_answer = send_router_request(
        &mut test_session.router_connection,
        RouterRequestKind::RevokeToken {
            identity: "viewer".to_string(),
            scope: None,
        },
    );
    assert_eq!(
        revoke_answer,
        RouterResult::Revoked(vec![TokenScope::HostWide])
    );

    wait_until_call_ends(&connection, &file_names);
    match dial(&test_session, &granted_token) {
        Err(FileServiceDialError::NotAdmitted(CliError::AccessRefused { .. })) => {}
        other => panic!("the redial outcome is {other:?}"),
    }
}

#[test]
fn a_second_file_service_dial_under_one_grant_ends_the_first() {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(&mut test_session.router_connection, TokenScope::HostWide);
    let file_path = test_session.server_home_directory.path().join("notes.txt");
    write_file(&file_path, b"notes");
    let file_names = path_names_of(&file_path);

    let first_connection = dial(&test_session, &granted_token).expect("the first dials");
    let second_connection = dial(&test_session, &granted_token).expect("the second dials");
    wait_until_call_ends(&first_connection, &file_names);
    second_connection
        .read_entry_attributes(&file_names)
        .expect("the second connection answers");
    second_connection.close();
}

#[test]
fn a_file_service_connection_dials_again_after_the_viewer_closes_it() {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(&mut test_session.router_connection, TokenScope::HostWide);
    let file_path = test_session.server_home_directory.path().join("notes.txt");
    write_file(&file_path, b"notes");
    let file_names = path_names_of(&file_path);

    let first_connection = dial(&test_session, &granted_token).expect("the first dials");
    first_connection.close();
    let second_connection = dial(&test_session, &granted_token).expect("the second dials");
    let attributes_answer = second_connection
        .read_entry_attributes(&file_names)
        .expect("the attributes read");
    let entry_name = attributes_answer.entry_name;
    assert_eq!(entry_name, "notes.txt");
    second_connection.close();
}

/// A writer for range reads: the first write of each writer counts the
/// writer as entered and waits for the release. Each write after
/// the first passes without waiting.
struct GateWriter {
    entered_count: Arc<AtomicUsize>,
    has_entered: bool,
    release: Arc<(Mutex<bool>, Condvar)>,
    total_byte_count: Arc<AtomicUsize>,
}

impl Write for GateWriter {
    fn write(&mut self, write_buffer: &[u8]) -> io::Result<usize> {
        if !self.has_entered {
            self.has_entered = true;
            self.entered_count.fetch_add(1, Ordering::SeqCst);
            let (release_lock, release_condvar) = &*self.release;
            let mut is_released = release_lock
                .lock()
                .unwrap_or_else(|poison_error| poison_error.into_inner());
            while !*is_released {
                is_released = release_condvar
                    .wait(is_released)
                    .unwrap_or_else(|poison_error| poison_error.into_inner());
            }
        }
        self.total_byte_count
            .fetch_add(write_buffer.len(), Ordering::SeqCst);
        Ok(write_buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn wait_for_entered_count(entered_count: &AtomicUsize, expected_count: usize) {
    let deadline = Instant::now() + WAIT_DURATION;
    while entered_count.load(Ordering::SeqCst) != expected_count {
        assert!(
            Instant::now() < deadline,
            "the writers never reached {expected_count}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn seventeen_calls_run_at_most_sixteen_at_once_and_all_finish() {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(&mut test_session.router_connection, TokenScope::HostWide);
    let file_byte_count = 1024 * 1024;
    let file_path = test_session.server_home_directory.path().join("data.bin");
    write_file(&file_path, &vec![b'x'; file_byte_count]);
    let file_names = path_names_of(&file_path);

    let connection = Arc::new(dial(&test_session, &granted_token).expect("the connection dials"));
    let entered_count = Arc::new(AtomicUsize::new(0));
    let total_byte_count = Arc::new(AtomicUsize::new(0));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let mut reader_threads = Vec::new();
    for _ in 0..17 {
        let connection = Arc::clone(&connection);
        let thread_entered_count = Arc::clone(&entered_count);
        let thread_total_byte_count = Arc::clone(&total_byte_count);
        let thread_release = Arc::clone(&release);
        let thread_file_names = file_names.clone();
        reader_threads.push(std::thread::spawn(move || {
            let mut writer = GateWriter {
                entered_count: thread_entered_count,
                has_entered: false,
                release: thread_release,
                total_byte_count: thread_total_byte_count,
            };
            match connection.read_byte_range(&thread_file_names, 0, u64::MAX, &mut writer) {
                Ok(range_answer)
                    if range_answer.head_file_version == range_answer.trailer_file_version =>
                {
                    Ok(range_answer.byte_count_read)
                }
                Ok(range_answer) => Err(format!(
                    "the read tore: {} against {}",
                    range_answer.head_file_version, range_answer.trailer_file_version
                )),
                Err(call_error) => Err(call_error.to_string()),
            }
        }));
    }
    wait_for_entered_count(&entered_count, 16);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(entered_count.load(Ordering::SeqCst), 16);

    {
        let (release_lock, release_condvar) = &*release;
        *release_lock
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner()) = true;
        release_condvar.notify_all();
    }
    for reader_thread in reader_threads {
        assert_eq!(
            reader_thread.join().expect("the reader ends"),
            Ok(file_byte_count as u64)
        );
    }
    assert_eq!(
        total_byte_count.load(Ordering::SeqCst),
        17 * file_byte_count
    );
    connection.close();
}

#[test]
fn a_one_gib_sparse_read_beside_a_listing_answers_both() {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(&mut test_session.router_connection, TokenScope::HostWide);
    let subject_folder = test_session.server_home_directory.path().join("subject");
    std::fs::create_dir(&subject_folder).expect("the subject folder makes");
    let sparse_file_path = subject_folder.join("big.bin");
    let sparse_file = std::fs::File::create(&sparse_file_path).expect("the sparse file makes");
    let sparse_byte_count: u64 = 1024 * 1024 * 1024;
    sparse_file
        .set_len(sparse_byte_count)
        .expect("the sparse length sets");
    drop(sparse_file);
    write_file(&subject_folder.join("marker.txt"), b"marker");

    let connection = Arc::new(dial(&test_session, &granted_token).expect("the connection dials"));
    let entered_count = Arc::new(AtomicUsize::new(0));
    let total_byte_count = Arc::new(AtomicUsize::new(0));
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let reader_connection = Arc::clone(&connection);
    let reader_release = Arc::clone(&release);
    let reader_entered = Arc::clone(&entered_count);
    let reader_total = Arc::clone(&total_byte_count);
    let sparse_names = path_names_of(&sparse_file_path);
    let reader_thread = std::thread::spawn(move || {
        let mut writer = GateWriter {
            entered_count: reader_entered,
            has_entered: false,
            release: reader_release,
            total_byte_count: reader_total,
        };
        match reader_connection.read_byte_range(&sparse_names, 0, u64::MAX, &mut writer) {
            Ok(range_answer)
                if range_answer.head_file_version == range_answer.trailer_file_version =>
            {
                Ok(range_answer.byte_count_read)
            }
            Ok(range_answer) => Err(format!(
                "the read tore: {} against {}",
                range_answer.head_file_version, range_answer.trailer_file_version
            )),
            Err(call_error) => Err(call_error.to_string()),
        }
    });
    wait_for_entered_count(&entered_count, 1);

    let folder_entries = list_folder_entries(&connection, &path_names_of(&subject_folder))
        .expect("the listing answers beside the read");
    assert!(folder_entries
        .iter()
        .any(|entry| entry.entry_name == "marker.txt"));

    {
        let (release_lock, release_condvar) = &*release;
        *release_lock
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner()) = true;
        release_condvar.notify_all();
    }
    assert_eq!(
        reader_thread.join().expect("the reader ends"),
        Ok(sparse_byte_count)
    );
    assert_eq!(
        total_byte_count.load(Ordering::SeqCst),
        sparse_byte_count as usize
    );
    connection.close();
}

#[test]
fn a_router_restart_ends_file_service_connections() {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(&mut test_session.router_connection, TokenScope::HostWide);
    let file_path = test_session.server_home_directory.path().join("notes.txt");
    write_file(&file_path, b"notes");
    let file_names = path_names_of(&file_path);
    let connection = dial(&test_session, &granted_token).expect("the connection dials");
    connection
        .read_entry_attributes(&file_names)
        .expect("the attributes read before the restart");

    let endpoint_before_restart = EndpointFile::load_from_path(&resolve_router_endpoint_path(
        &test_session.runtime_directory,
    ))
    .expect("the router advertises its socket");
    assert_eq!(
        send_router_request(
            &mut test_session.router_connection,
            RouterRequestKind::Restart
        ),
        RouterResult::Restarting
    );
    let endpoint_deadline = Instant::now() + WAIT_DURATION;
    let restarted_endpoint = loop {
        match EndpointFile::load_from_path(&resolve_router_endpoint_path(
            &test_session.runtime_directory,
        )) {
            Ok(advertised_endpoint)
                if advertised_endpoint.connection_token.expose_secret()
                    != endpoint_before_restart.connection_token.expose_secret() =>
            {
                break advertised_endpoint;
            }
            _ => {
                assert!(
                    Instant::now() < endpoint_deadline,
                    "the restarted router never advertised itself"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    };
    #[cfg(windows)]
    let _restarted_router_process = {
        assert_ne!(
            restarted_endpoint.process_id, endpoint_before_restart.process_id,
            "the restart handed over to a new process"
        );
        common::RunningProcess {
            process_id: restarted_endpoint.process_id,
        }
    };
    #[cfg(unix)]
    assert_eq!(
        restarted_endpoint.process_id, endpoint_before_restart.process_id,
        "the restart replaced the image in place"
    );
    drop(connect_to_router(&test_session.runtime_directory));

    wait_until_call_ends(&connection, &file_names);
    let redial_deadline = Instant::now() + WAIT_DURATION;
    let redialed_connection = loop {
        match dial(&test_session, &granted_token) {
            Ok(redialed_connection) => break redialed_connection,
            Err(dial_error) => {
                assert!(
                    Instant::now() < redial_deadline,
                    "the connection never redialed after the restart: {dial_error:?}"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };
    redialed_connection
        .read_entry_attributes(&file_names)
        .expect("the attributes read after the restart");
    redialed_connection.close();
}

#[cfg(unix)]
#[test]
fn a_fifo_in_a_listed_folder_holds_no_file_service_thread() {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(&mut test_session.router_connection, TokenScope::HostWide);
    let subject_folder = test_session.server_home_directory.path().join("subject");
    std::fs::create_dir(&subject_folder).expect("the subject folder makes");
    let fifo_path = subject_folder.join("pipe");
    {
        use std::os::unix::ffi::OsStrExt;
        let path_bytes = fifo_path.as_os_str().as_bytes().to_vec();
        let path_cstring = std::ffi::CString::new(path_bytes).expect("the fifo path is a string");
        // SAFETY: `path_cstring` holds the path bytes with a trailing NUL.
        let make_result = unsafe { libc::mkfifo(path_cstring.as_ptr(), 0o600) };
        assert_eq!(make_result, 0, "the fifo makes");
    }
    let connection = Arc::new(dial(&test_session, &granted_token).expect("the connection dials"));
    let folder_entries = list_folder_entries(&connection, &path_names_of(&subject_folder))
        .expect("the folder lists");
    let fifo_entry = folder_entries
        .iter()
        .find(|entry| entry.entry_name == "pipe")
        .expect("the fifo entry lists");
    assert_eq!(fifo_entry.attributes.entry_kind, FileEntryKind::Fifo);

    let fifo_names = path_names_of(&fifo_path);
    let (result_sender, result_receiver) = std::sync::mpsc::channel();
    let fifo_connection = Arc::clone(&connection);
    std::thread::spawn(move || {
        let mut discard_bytes: Vec<u8> = Vec::new();
        let range_result = fifo_connection.read_byte_range(&fifo_names, 0, 4, &mut discard_bytes);
        let _ = result_sender.send(match range_result {
            Ok(_) => "answered".to_string(),
            Err(call_error) => call_error.to_string(),
        });
    });
    let range_outcome = result_receiver
        .recv_timeout(WAIT_DURATION)
        .expect("the fifo read answers promptly");
    assert!(range_outcome.contains("NotRegularFile"), "{range_outcome}");
    connection.close();
}

fn end_last_session(test_session: &mut FileServiceTestSession) {
    let session_processes = std::mem::replace(
        &mut test_session._session_processes,
        RunningSessions {
            runtime_directory: test_session.runtime_directory.clone(),
            session_addresses: Vec::new(),
        },
    );
    drop(session_processes);
}

#[test]
fn a_save_arrives_after_the_last_session_ended() {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(&mut test_session.router_connection, TokenScope::HostWide);
    let file_path = test_session.server_home_directory.path().join("notes.txt");
    write_file(&file_path, b"abcdefghij");
    let file_names = path_names_of(&file_path);
    let connection = dial(&test_session, &granted_token).expect("the connection dials");
    let attributes_answer = connection
        .read_entry_attributes(&file_names)
        .expect("the attributes read");
    let _entry_name = attributes_answer.entry_name;
    let attributes_before = attributes_answer.attributes;
    end_last_session(&mut test_session);
    let saved_attributes = connection
        .write_session_file(
            &file_names,
            &attributes_before.file_version,
            10,
            &[WrittenRange {
                start_offset_byte_count: 0,
                byte_count: 4,
            }],
            b"WXYZ",
        )
        .expect("the save arrives with no session running");
    let attributes_answer = connection
        .read_entry_attributes(&file_names)
        .expect("the attributes read after the save");
    let _entry_name = attributes_answer.entry_name;
    let attributes_after = attributes_answer.attributes;
    assert_eq!(attributes_after, saved_attributes);
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"WXYZefghij"
    );
    connection.close();
}

#[test]
fn a_file_service_call_after_the_last_session_ended_answers() {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(&mut test_session.router_connection, TokenScope::HostWide);
    let file_path = test_session.server_home_directory.path().join("notes.txt");
    write_file(&file_path, b"abcdefghij");
    let file_names = path_names_of(&file_path);
    let connection = dial(&test_session, &granted_token).expect("the connection dials");
    end_last_session(&mut test_session);
    let attributes_answer = connection
        .read_entry_attributes(&file_names)
        .expect("the attributes read with no session running");
    let entry_name = attributes_answer.entry_name;
    let attributes = attributes_answer.attributes;
    assert_eq!(entry_name, "notes.txt");
    assert_eq!(attributes.file_length_bytes, 10);
    connection.close();
}

#[test]
fn a_touch_between_read_and_save_answers_changed_over_tls() {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(&mut test_session.router_connection, TokenScope::HostWide);
    let file_path = test_session.server_home_directory.path().join("notes.txt");
    write_file(&file_path, b"abcdefghij");
    let file_names = path_names_of(&file_path);
    let connection = dial(&test_session, &granted_token).expect("the connection dials");
    let attributes_answer = connection
        .read_entry_attributes(&file_names)
        .expect("the attributes read");
    let _entry_name = attributes_answer.entry_name;
    let attributes_before = attributes_answer.attributes;
    write_file(&file_path, b"ABCDEFGHIJKL");
    let write_error = connection
        .write_session_file(
            &file_names,
            &attributes_before.file_version,
            10,
            &[WrittenRange {
                start_offset_byte_count: 0,
                byte_count: 4,
            }],
            b"WXYZ",
        )
        .expect_err("the touched write is refused");
    assert_eq!(
        write_error,
        FileServiceCallError::Refused(FileServiceRefusal::Changed)
    );
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"ABCDEFGHIJKL"
    );
    connection.close();
}

#[test]
fn an_early_refusal_of_a_large_write_answers_changed_over_tls() {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(&mut test_session.router_connection, TokenScope::HostWide);
    let file_path = test_session.server_home_directory.path().join("notes.txt");
    write_file(&file_path, b"abcdefghij");
    let file_names = path_names_of(&file_path);
    let connection = dial(&test_session, &granted_token).expect("the connection dials");
    let range_byte_count: u64 = 8 * 1024 * 1024;
    let range_bytes = vec![b'W'; usize::try_from(range_byte_count).expect("the count fits")];
    let write_error = connection
        .write_session_file(
            &file_names,
            "stale-base-version",
            range_byte_count,
            &[WrittenRange {
                start_offset_byte_count: 0,
                byte_count: range_byte_count,
            }],
            &range_bytes,
        )
        .expect_err("the stale write is refused");
    assert_eq!(
        write_error,
        FileServiceCallError::Refused(FileServiceRefusal::Changed)
    );
    assert_eq!(
        std::fs::read(&file_path).expect("the file reads"),
        b"abcdefghij"
    );
    connection.close();
}

#[test]
fn a_name_change_round_trip_over_tls() {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(&mut test_session.router_connection, TokenScope::HostWide);
    let folder_path = test_session
        .server_home_directory
        .path()
        .join("made-by-call");
    let connection = dial(&test_session, &granted_token).expect("the connection dials");
    let created_folder = connection
        .create_folder(
            &path_names_of(&folder_path),
            0o777,
            CreateRequestId([1; 16]),
        )
        .expect("the folder creates");
    assert_eq!(
        created_folder.folder_attributes.entry_kind,
        FileEntryKind::Directory
    );
    let created_folder_again = connection
        .create_folder(
            &path_names_of(&folder_path),
            0o777,
            CreateRequestId([1; 16]),
        )
        .expect("the same create answers the created folder");
    assert_eq!(
        created_folder_again.folder_attributes.entry_identity_key,
        created_folder.folder_attributes.entry_identity_key
    );
    let file_path = folder_path.join("new.txt");
    let file_attributes = connection
        .create_file(&path_names_of(&file_path), 0o666, CreateRequestId([2; 16]))
        .expect("the file creates");
    assert_eq!(file_attributes.entry_kind, FileEntryKind::RegularFile);
    assert_eq!(
        connection
            .create_file(&path_names_of(&file_path), 0o666, CreateRequestId([2; 16]))
            .expect("the same create answers the created file"),
        file_attributes
    );
    assert_eq!(
        connection
            .find_created_file(&path_names_of(&file_path), CreateRequestId([2; 16]))
            .expect("the created file is found"),
        Some(file_attributes.clone())
    );
    assert!(matches!(
        connection.create_file(&path_names_of(&file_path), 0o666, CreateRequestId([3; 16])),
        Err(FileServiceCallError::Refused(FileServiceRefusal::Exists))
    ));
    assert_eq!(
        connection
            .find_created_file(&path_names_of(&file_path), CreateRequestId([3; 16]))
            .expect("the find answers"),
        None
    );
    let renamed_path = folder_path.join("renamed.txt");
    let renamed_attributes = connection
        .rename_entry(
            &path_names_of(&file_path),
            &path_names_of(&renamed_path),
            None,
            Some(&file_attributes.entry_identity_key),
        )
        .expect("the file renames");
    assert_eq!(renamed_attributes.entry_kind, FileEntryKind::RegularFile);
    let link_path = folder_path.join("link.txt");
    let link_answer = connection.create_link(
        &path_names_of(&link_path),
        &CreatedLinkTarget::Relative {
            target_names: vec!["renamed.txt".to_string()],
        },
        CreateRequestId([4; 16]),
    );
    match link_answer {
        Ok(link_attributes) => assert_eq!(link_attributes.entry_kind, FileEntryKind::SymbolicLink),
        #[cfg(windows)]
        Err(FileServiceCallError::Refused(FileServiceRefusal::PermissionDenied)) => {
            eprintln!("skipping the link case: SeCreateSymbolicLinkPrivilege is not held");
        }
        Err(link_error) => panic!("the link creates: {link_error:?}"),
    }
    let attributes_answer = connection
        .read_entry_attributes(&path_names_of(&renamed_path))
        .expect("the attributes read");
    let _entry_name = attributes_answer.entry_name;
    let current_attributes = attributes_answer.attributes;
    connection
        .delete_entry(
            &path_names_of(&renamed_path),
            Some(&current_attributes.file_version),
        )
        .expect("the file deletes");
    assert!(!renamed_path.exists());
    connection.close();
}

#[test]
fn a_revoked_grant_ends_the_watch_stream_and_every_call() {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(&mut test_session.router_connection, TokenScope::HostWide);
    let file_path = test_session.server_home_directory.path().join("notes.txt");
    write_file(&file_path, b"notes");
    let connection = dial(&test_session, &granted_token).expect("the connection dials");
    let watch_client = connection
        .open_watch_stream()
        .expect("the watch stream opens");
    let mut watch_client =
        TimedStreamSocket::from_stream_socket(watch_client, Duration::from_secs(15));
    let file_version = connection
        .read_entry_attributes(&path_names_of(&file_path))
        .expect("the attributes read")
        .attributes
        .file_version;
    let waiting_write = FileServiceCall::WriteSessionFile {
        path_names: path_names_of(&file_path),
        base_version: file_version,
        file_length_bytes: 5,
        written_ranges: vec![WrittenRange {
            start_offset_byte_count: 0,
            byte_count: 4,
        }],
        entry_times: EntryTimes::default(),
    };
    let mut waiting_call =
        open_idle_call_stream(&connection, waiting_write).expect("the waiting call opens");
    let revoke_answer = send_router_request(
        &mut test_session.router_connection,
        RouterRequestKind::RevokeToken {
            identity: "viewer".to_string(),
            scope: None,
        },
    );
    assert_eq!(
        revoke_answer,
        RouterResult::Revoked(vec![TokenScope::HostWide])
    );
    let mut end_buffer = [0u8; 1];
    let watch_read = watch_client.read(&mut end_buffer);
    assert!(
        has_stream_ended(&watch_read),
        "the watch stream ends at the revoke: {watch_read:?}"
    );
    let call_read = waiting_call.read(&mut end_buffer);
    assert!(
        has_stream_ended(&call_read),
        "the waiting call ends at the revoke: {call_read:?}"
    );
    assert_eq!(
        connection.open_watch_stream().err(),
        Some(FileServiceCallError::NotSent(
            CallNotSentReason::ConnectionEnded
        ))
    );
    connection.close();
}

#[test]
fn a_listing_with_a_watch_stream_carries_a_watch_number_and_a_created_file_arrives_as_entry_changed(
) {
    let mut test_session = start_file_service_test_session();
    let granted_token = grant_token(&mut test_session.router_connection, TokenScope::HostWide);
    let folder_path = test_session.server_home_directory.path().join("watched");
    std::fs::create_dir(&folder_path).expect("the folder makes");
    let folder_names = path_names_of(&folder_path);
    let connection = dial(&test_session, &granted_token).expect("the connection dials");
    let watch_client = connection
        .open_watch_stream()
        .expect("the watch stream opens");
    let mut watch_client =
        TimedStreamSocket::from_stream_socket(watch_client, Duration::from_secs(15));
    let listed_folders = connection
        .list_folder(&folder_names, cfg!(windows))
        .expect("the listing answers");
    assert_eq!(listed_folders.len(), 1);
    assert_eq!(listed_folders[0].folder_path_names, folder_names);
    let watch_number = listed_folders[0]
        .folder
        .change_watch_number
        .expect("the listing carries a watch number");
    write_file(&folder_path.join("made.txt"), b"hi");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let record: FileServiceWatchRecord =
            read_file_service_record(&mut watch_client).expect("the watch record reads");
        if let FileServiceWatchRecord::EntryChanged {
            watch_number: seen_number,
            folder_path_names: seen_folder,
            entry_name,
            change_kind,
            attributes,
            ..
        } = record
        {
            if entry_name == "made.txt" && change_kind == EntryChangeKind::Created {
                assert_eq!(seen_number, watch_number);
                assert_eq!(seen_folder, folder_names);
                assert!(attributes.is_some());
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "no created entry arrived on the watch stream"
        );
    }
    connection.close();
}

#[test]
fn a_router_start_restores_a_half_written_file_from_an_abandoned_journal_folder() {
    let server_home_directory = build_short_test_directory();
    let runtime_directory = resolve_runtime_directory_under_home(server_home_directory.path());
    let state_directory = resolve_log_directory_under_home(server_home_directory.path())
        .parent()
        .expect("the state directory stands")
        .to_path_buf();
    let journal_folder = state_directory
        .join("file-service-writes")
        .join("0000000000000000");
    std::fs::create_dir_all(&journal_folder).expect("the journal folder makes");
    let file_path = server_home_directory.path().join("notes.txt");
    write_file(&file_path, b"WXYZefghijZZZZ");
    let (volume_number, file_number, birth_time) =
        read_volume_number_file_number_and_birth_time(&file_path);
    let write_id = "0123456789abcdef";
    std::fs::write(
        journal_folder.join(format!("{write_id}.staging")),
        b"WXYZZZZZabcd",
    )
    .expect("the staging file writes");
    let birth_time_text = match birth_time {
        Some((birth_seconds, birth_nanoseconds)) => {
            format!("[{birth_seconds},{birth_nanoseconds}]")
        }
        None => "null".to_string(),
    };
    let record_text = format!(
        "{{\"journal_format\":1,\"write_step\":{{\"WritingInPlace\":{{\"target_path_names\":{},\"target_identity\":{{\"volume_number\":{},\"file_number\":{},\"birth_time\":{}}},\"base_version\":\"stale-base-version\",\"old_file_length_bytes\":10,\"file_length_bytes\":14,\"written_ranges\":[{{\"start_offset_byte_count\":0,\"byte_count\":4}},{{\"start_offset_byte_count\":10,\"byte_count\":4}}],\"backed_up_ranges\":[{{\"start_offset_byte_count\":0,\"byte_count\":4}}]}}}}}}",
        serde_json::to_string(&path_names_of(&file_path)).expect("the names encode"),
        serde_json::to_string(&volume_number).expect("the volume number encodes"),
        serde_json::to_string(&file_number).expect("the file number encodes"),
        birth_time_text,
    );
    std::fs::write(
        journal_folder.join(format!("{write_id}.journal")),
        record_text,
    )
    .expect("the record writes");
    let (_router, _router_connection, _listener_address, _fingerprint) =
        start_router_with_remote_access(server_home_directory.path(), &runtime_directory, "");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let restored_bytes = std::fs::read(&file_path).expect("the file reads");
        if restored_bytes == b"abcdefghij" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the router start never restored the file"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!journal_folder.join(format!("{write_id}.journal")).exists());
    assert!(!journal_folder.join(format!("{write_id}.staging")).exists());
}

/// The device number, file number and birth time of the file at
/// `file_path` on Unix. The birth time is `None` where the file system
/// reports none.
#[cfg(unix)]
fn read_volume_number_file_number_and_birth_time(
    file_path: &Path,
) -> (String, String, Option<(i64, u32)>) {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(file_path).expect("the metadata reads");
    let birth_time = metadata.created().ok().and_then(|created_time| {
        created_time
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|elapsed_duration| {
                (
                    elapsed_duration.as_secs() as i64,
                    elapsed_duration.subsec_nanos(),
                )
            })
    });
    (
        metadata.dev().to_string(),
        metadata.ino().to_string(),
        birth_time,
    )
}

/// The volume serial number, file number and birth time of the file at
/// `file_path` on Windows: the serial number in decimal, the file id as
/// 32 lowercase hex digits, and the creation time as Unix epoch seconds
/// and nanoseconds.
#[cfg(windows)]
fn read_volume_number_file_number_and_birth_time(
    file_path: &Path,
) -> (String, String, Option<(i64, u32)>) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO, FILE_ID_INFO,
    };
    let opened_file = std::fs::File::open(file_path).expect("the file opens");
    let mut id_info = FILE_ID_INFO::default();
    // SAFETY: the handle is open for as long as `opened_file` lives, and
    // `id_info` is writable storage of the size given.
    let is_id_read = unsafe {
        GetFileInformationByHandleEx(
            opened_file.as_raw_handle(),
            FileIdInfo,
            (&raw mut id_info).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    assert_ne!(is_id_read, 0, "the file id reads");
    let file_id_hex: String = id_info
        .FileId
        .Identifier
        .iter()
        .map(|identifier_byte| format!("{identifier_byte:02x}"))
        .collect();
    let mut basic_info = FILE_BASIC_INFO::default();
    // SAFETY: the handle is open for as long as `opened_file` lives, and
    // `basic_info` is writable storage of the size given.
    let is_basic_read = unsafe {
        GetFileInformationByHandleEx(
            opened_file.as_raw_handle(),
            FileBasicInfo,
            (&raw mut basic_info).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    assert_ne!(is_basic_read, 0, "the basic info reads");
    let birth_time = if basic_info.CreationTime == 0 {
        None
    } else {
        let unix_time_ticks = basic_info.CreationTime - 116_444_736_000_000_000;
        Some((
            unix_time_ticks.div_euclid(10_000_000),
            unix_time_ticks.rem_euclid(10_000_000) as u32 * 100,
        ))
    };
    (
        id_info.VolumeSerialNumber.to_string(),
        file_id_hex,
        birth_time,
    )
}
