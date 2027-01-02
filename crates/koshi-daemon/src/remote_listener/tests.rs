//! Tests for the remote listener's connection-attempt table: how many
//! connections one address may have unadmitted inside a window, which of them
//! an admission takes out of the count, that an address crossing its limit is
//! logged once rather than once per attempt, that a window ends on its own,
//! and that the table cannot grow past the count it is bounded at.
//!
//! Also [`RemoteConnectionEndReport`], which reports a bridged connection ended once, the two
//! functions that read and write one frame, the frames an admitted connection
//! sends, what [`bind_remote_listener`] refuses, the refusal of a caller
//! offering TLS 1.2 alone, the check of the router's program file that
//! each accepted connection runs, and the open of a session's bridge while
//! that session replaces its process image.
//!
//! [`serve_remote_connection`] is served over real TLS on loopback in two places: the
//! answers a caller reads before it is admitted, and one admitted client held
//! open while its session keeps emitting events.

use std::io::Cursor;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use koshi_ipc::remote_wire::RemoteSessionRow;

use super::*;

use koshi_core::ids::SessionId;
use koshi_ipc::machine_uptime::MachineUptime;
use koshi_ipc::protocol::{ClientRequest, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION};
use koshi_ipc::remote_state::CERTIFICATE_FILE_FORMAT;
use koshi_test_support::fixtures::{build_test_runtime_directory, write_printing_program};

/// The address `192.0.2.<last_ipv4_octet>`, for naming distinct callers in a test.
fn build_test_caller_ip_address(last_ipv4_octet: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(192, 0, 2, last_ipv4_octet))
}

/// A self-signed certificate naming `koshi`, generated fresh for one test
/// listener.
fn build_test_certificate() -> CertificateFile {
    let generated_certificate = rcgen::generate_simple_self_signed(vec!["koshi".to_string()])
        .expect("the test certificate generates");
    CertificateFile {
        file_format: CERTIFICATE_FILE_FORMAT,
        cert_der: generated_certificate.cert.der().to_vec(),
        key_der: generated_certificate.signing_key.serialize_der(),
    }
}

/// A moment `offset_seconds` after `start_time`.
fn add_seconds_to_instant(start_time: Instant, offset_seconds: u64) -> Instant {
    start_time + Duration::from_secs(offset_seconds)
}

#[test]
fn an_address_inside_its_limit_is_served_every_time() {
    let mut counted_address_rate_table = CountedAddressRateTable::new();
    let current_time = Instant::now();

    for attempt_index in 1..=MAX_UNADMITTED_ATTEMPT_COUNT {
        assert_eq!(
            counted_address_rate_table
                .decide_attempt(build_test_caller_ip_address(1), current_time),
            CountedAddressAttemptDecision::Serve {
                window_started_at: current_time,
                verified_connection_count: 0,
            },
            "attempt {attempt_index} of {MAX_UNADMITTED_ATTEMPT_COUNT} is inside the limit"
        );
    }
}

#[test]
fn crossing_the_limit_is_logged_once_and_then_dropped_in_silence() {
    // One log line per address per window, not one per attempt.
    let mut counted_address_rate_table = CountedAddressRateTable::new();
    let current_time = Instant::now();

    for _ in 1..=MAX_UNADMITTED_ATTEMPT_COUNT {
        assert_eq!(
            counted_address_rate_table
                .decide_attempt(build_test_caller_ip_address(1), current_time),
            CountedAddressAttemptDecision::Serve {
                window_started_at: current_time,
                verified_connection_count: 0,
            }
        );
    }

    assert_eq!(
        counted_address_rate_table.decide_attempt(build_test_caller_ip_address(1), current_time),
        CountedAddressAttemptDecision::DropAndSay,
        "the attempt that crosses the limit is the one that says so"
    );
    for refusal_index in 0..50 {
        assert_eq!(
            counted_address_rate_table
                .decide_attempt(build_test_caller_ip_address(1), current_time),
            CountedAddressAttemptDecision::DropInSilence,
            "attempt {refusal_index} past the limit is dropped without a log line"
        );
    }
}

/// Serve one connection of `counted_address` and count it as a version
/// refusal.
fn refuse_one_version(
    counted_address_rate_table: &mut CountedAddressRateTable,
    counted_address: IpAddr,
    window_started_at: Instant,
) {
    assert_eq!(
        counted_address_rate_table.decide_attempt(counted_address, window_started_at),
        CountedAddressAttemptDecision::Serve {
            window_started_at,
            verified_connection_count: 0,
        }
    );
    counted_address_rate_table.mark_attempt_failed(counted_address, window_started_at, 0);
    counted_address_rate_table.mark_version_refused(counted_address, window_started_at);
}

#[test]
fn an_address_with_more_than_sixty_version_refusals_is_dropped() {
    let mut counted_address_rate_table = CountedAddressRateTable::new();
    let window_started_at = Instant::now();
    let counted_address = build_test_caller_ip_address(1);

    for _ in 1..=MAX_VERSION_REFUSAL_COUNT + 1 {
        refuse_one_version(
            &mut counted_address_rate_table,
            counted_address,
            window_started_at,
        );
    }

    assert_eq!(
        counted_address_rate_table.decide_attempt(counted_address, window_started_at),
        CountedAddressAttemptDecision::DropAndSay
    );
}

#[test]
fn a_window_that_has_passed_lets_the_same_address_back_in() {
    let mut counted_address_rate_table = CountedAddressRateTable::new();
    let window_started_at = Instant::now();

    for _ in 1..=MAX_UNADMITTED_ATTEMPT_COUNT {
        assert_eq!(
            counted_address_rate_table
                .decide_attempt(build_test_caller_ip_address(1), window_started_at),
            CountedAddressAttemptDecision::Serve {
                window_started_at,
                verified_connection_count: 0,
            }
        );
    }
    assert_eq!(
        counted_address_rate_table
            .decide_attempt(build_test_caller_ip_address(1), window_started_at),
        CountedAddressAttemptDecision::DropAndSay
    );

    // One second before the window ends the address is still shut out.
    let before_window_end =
        add_seconds_to_instant(window_started_at, RATE_WINDOW_DURATION.as_secs() - 1);
    assert_eq!(
        counted_address_rate_table
            .decide_attempt(build_test_caller_ip_address(1), before_window_end),
        CountedAddressAttemptDecision::DropInSilence
    );

    // Once the window has passed the address starts a fresh one.
    let after_window_end =
        add_seconds_to_instant(window_started_at, RATE_WINDOW_DURATION.as_secs() + 1);
    assert_eq!(
        counted_address_rate_table
            .decide_attempt(build_test_caller_ip_address(1), after_window_end),
        CountedAddressAttemptDecision::Serve {
            window_started_at: after_window_end,
            verified_connection_count: 0,
        }
    );
}

#[test]
fn each_address_is_counted_on_its_own() {
    let mut counted_address_rate_table = CountedAddressRateTable::new();
    let current_time = Instant::now();

    for _ in 1..=MAX_UNADMITTED_ATTEMPT_COUNT {
        assert_eq!(
            counted_address_rate_table
                .decide_attempt(build_test_caller_ip_address(1), current_time),
            CountedAddressAttemptDecision::Serve {
                window_started_at: current_time,
                verified_connection_count: 0,
            }
        );
    }
    assert_eq!(
        counted_address_rate_table.decide_attempt(build_test_caller_ip_address(1), current_time),
        CountedAddressAttemptDecision::DropAndSay
    );

    // A second address has opened nothing: its first attempt is served.
    assert_eq!(
        counted_address_rate_table.decide_attempt(build_test_caller_ip_address(2), current_time),
        CountedAddressAttemptDecision::Serve {
            window_started_at: current_time,
            verified_connection_count: 0,
        }
    );
}

#[test]
fn counted_address_rate_table_never_exceeds_its_entry_limit() {
    // Every address gets one attempt: only the bound keeps the table down.
    let mut counted_address_rate_table = CountedAddressRateTable::new();
    let current_time = Instant::now();

    for address_index in 0..u32::try_from(MAX_RATE_TABLE_ENTRY_COUNT).expect("the bound fits") + 500
    {
        let counted_address = IpAddr::V4(Ipv4Addr::from(address_index));
        counted_address_rate_table.decide_attempt(counted_address, current_time);
        assert!(
            counted_address_rate_table.window_by_counted_address.len() <= MAX_RATE_TABLE_ENTRY_COUNT,
            "the table holds {} addresses after {address_index} of them, past the {MAX_RATE_TABLE_ENTRY_COUNT} bound",
            counted_address_rate_table.window_by_counted_address.len()
        );
    }
    assert_eq!(
        counted_address_rate_table.window_by_counted_address.len(),
        MAX_RATE_TABLE_ENTRY_COUNT
    );
}

#[test]
fn a_full_table_drops_the_address_whose_window_opened_first() {
    let mut counted_address_rate_table = CountedAddressRateTable::new();
    let window_started_at = Instant::now();

    // Fill the table, each address one second after the one before it, so the
    // first one in is plainly the oldest.
    for address_index in 0..u32::try_from(MAX_RATE_TABLE_ENTRY_COUNT).expect("the bound fits") {
        let attempt_time = add_seconds_to_instant(
            window_started_at,
            u64::from(address_index) % (RATE_WINDOW_DURATION.as_secs() - 1),
        );
        counted_address_rate_table
            .decide_attempt(IpAddr::V4(Ipv4Addr::from(address_index)), attempt_time);
    }
    assert_eq!(
        counted_address_rate_table.window_by_counted_address.len(),
        MAX_RATE_TABLE_ENTRY_COUNT
    );
    let oldest_counted_address = counted_address_rate_table
        .window_by_counted_address
        .iter()
        .min_by_key(|(_, counted_address_rate_window)| {
            counted_address_rate_window.window_started_at
        })
        .map(|(counted_address, _)| *counted_address)
        .expect("a full table holds an oldest address");

    counted_address_rate_table.decide_attempt(build_test_caller_ip_address(200), window_started_at);

    assert!(
        !counted_address_rate_table
            .window_by_counted_address
            .contains_key(&oldest_counted_address),
        "the address whose window opened first left to make room"
    );
    assert!(
        counted_address_rate_table
            .window_by_counted_address
            .contains_key(&build_test_caller_ip_address(200)),
        "the address that arrived took the room it made"
    );
    assert_eq!(
        counted_address_rate_table.window_by_counted_address.len(),
        MAX_RATE_TABLE_ENTRY_COUNT
    );
}

/// One connection from `::1` counted in a fresh [`CountedAddressRateTable`].
fn build_test_counted_attempt() -> CountedAttempt {
    let counted_address_rate_table = Arc::new(Mutex::new(CountedAddressRateTable::new()));
    serve_test_attempt(
        &counted_address_rate_table,
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        Instant::now(),
    )
}

/// The connection that `counted_address_rate_table` serves for `counted_address`
/// at `current_time`, counted as silent.
///
/// # Panics
/// When the address is at its limit.
fn serve_test_attempt(
    counted_address_rate_table: &Arc<Mutex<CountedAddressRateTable>>,
    counted_address: IpAddr,
    current_time: Instant,
) -> CountedAttempt {
    let attempt_decision = counted_address_rate_table
        .lock()
        .expect("counted address rate table")
        .decide_attempt(counted_address, current_time);
    let CountedAddressAttemptDecision::Serve {
        window_started_at,
        verified_connection_count,
    } = attempt_decision
    else {
        panic!("the address is inside its limit, and the table answered {attempt_decision:?}");
    };
    CountedAttempt {
        counted_address_rate_table: Arc::clone(counted_address_rate_table),
        counted_address,
        window_started_at,
        verified_connection_count,
    }
}

/// The silent count and the failed count of `counted_address`, in that order.
fn get_attempt_counts(
    counted_address_rate_table: &Arc<Mutex<CountedAddressRateTable>>,
    counted_address: IpAddr,
) -> (u32, u32) {
    let counted_address_rate_table = counted_address_rate_table
        .lock()
        .expect("counted address rate table");
    let counted_address_rate_window =
        &counted_address_rate_table.window_by_counted_address[&counted_address];
    (
        counted_address_rate_window.silent_attempt_count,
        counted_address_rate_window.failed_attempt_count,
    )
}

#[test]
fn an_admission_takes_out_itself_and_the_silent_connections_and_leaves_the_failed_ones() {
    let counted_address_rate_table = Arc::new(Mutex::new(CountedAddressRateTable::new()));
    let counted_address = build_test_caller_ip_address(1);
    let current_time = Instant::now();
    let serve_attempt =
        || serve_test_attempt(&counted_address_rate_table, counted_address, current_time);
    for _ in 1..=4 {
        serve_attempt().mark_failed();
    }
    for _ in 1..=3 {
        serve_attempt();
    }
    let admitted_attempt = serve_attempt();
    assert_eq!(
        get_attempt_counts(&counted_address_rate_table, counted_address),
        (4, 4)
    );

    admitted_attempt.mark_failed();
    admitted_attempt.record_verified_caller();

    assert_eq!(
        get_attempt_counts(&counted_address_rate_table, counted_address),
        (0, 4)
    );
}

#[test]
fn a_connection_served_before_an_admission_that_fails_after_it_is_counted_once() {
    let counted_address_rate_table = Arc::new(Mutex::new(CountedAddressRateTable::new()));
    let counted_address = build_test_caller_ip_address(1);
    let current_time = Instant::now();
    let serve_attempt =
        || serve_test_attempt(&counted_address_rate_table, counted_address, current_time);
    let attempt_that_fails_later = serve_attempt();
    let admitted_attempt = serve_attempt();
    admitted_attempt.mark_failed();
    admitted_attempt.record_verified_caller();
    serve_attempt();

    attempt_that_fails_later.mark_failed();

    assert_eq!(
        get_attempt_counts(&counted_address_rate_table, counted_address),
        (1, 1),
        "the connection served after the admission stays in the silent count"
    );
}

#[test]
fn silent_and_failed_connections_reach_the_limit_together_and_a_dropped_one_is_not_counted() {
    let counted_address_rate_table = Arc::new(Mutex::new(CountedAddressRateTable::new()));
    let counted_address = build_test_caller_ip_address(1);
    let current_time = Instant::now();
    let serve_attempt =
        || serve_test_attempt(&counted_address_rate_table, counted_address, current_time);
    let decide_attempt = || {
        counted_address_rate_table
            .lock()
            .expect("counted address rate table")
            .decide_attempt(counted_address, current_time)
    };
    let admitted_attempt = serve_attempt();
    admitted_attempt.mark_failed();
    for _ in 1..=4 {
        serve_attempt().mark_failed();
    }
    for _ in 1..=MAX_UNADMITTED_ATTEMPT_COUNT - 5 {
        serve_attempt();
    }
    assert_eq!(decide_attempt(), CountedAddressAttemptDecision::DropAndSay);
    for _ in 0..5 {
        assert_eq!(
            decide_attempt(),
            CountedAddressAttemptDecision::DropInSilence
        );
    }

    admitted_attempt.record_verified_caller();

    for attempt_index in 1..=MAX_UNADMITTED_ATTEMPT_COUNT - 4 {
        assert_eq!(
            decide_attempt(),
            CountedAddressAttemptDecision::Serve {
                window_started_at: current_time,
                verified_connection_count: 1,
            },
            "attempt {attempt_index} after the admission"
        );
    }
    assert_eq!(
        decide_attempt(),
        CountedAddressAttemptDecision::DropInSilence,
        "the four failed connections still count, and this window already logged its limit"
    );
}

#[test]
fn a_connection_counted_in_a_window_that_has_passed_changes_nothing_in_the_next_one() {
    let counted_address_rate_table = Arc::new(Mutex::new(CountedAddressRateTable::new()));
    let counted_address = build_test_caller_ip_address(1);
    let first_window_started_at = Instant::now();
    let serve_first_window_attempt = || {
        serve_test_attempt(
            &counted_address_rate_table,
            counted_address,
            first_window_started_at,
        )
    };
    let failed_attempt = serve_first_window_attempt();
    let admitted_attempt = serve_first_window_attempt();
    admitted_attempt.mark_failed();
    let next_window_started_at = first_window_started_at + RATE_WINDOW_DURATION;
    let serve_next_window_attempt = || {
        serve_test_attempt(
            &counted_address_rate_table,
            counted_address,
            next_window_started_at,
        )
    };
    serve_next_window_attempt();
    serve_next_window_attempt().mark_failed();

    failed_attempt.mark_failed();
    admitted_attempt.record_verified_caller();

    assert_eq!(
        get_attempt_counts(&counted_address_rate_table, counted_address),
        (1, 1)
    );
}

#[test]
fn a_failure_and_an_admission_of_an_address_the_table_does_not_hold_change_nothing() {
    let mut counted_address_rate_table = CountedAddressRateTable::new();
    let current_time = Instant::now();

    counted_address_rate_table.mark_attempt_failed(
        build_test_caller_ip_address(1),
        current_time,
        0,
    );
    counted_address_rate_table
        .record_verified_caller(build_test_caller_ip_address(1), current_time);

    assert_eq!(
        counted_address_rate_table.window_by_counted_address.len(),
        0
    );
}

#[test]
fn a_bridged_connection_is_reported_ended_once_however_many_directions_get_there() {
    // Both directions end the connection and either may end first.
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let remote_connection_end_report =
        RemoteConnectionEndReport::from_sender_and_connection_id(router_events_sender, 7);

    remote_connection_end_report.report_once();
    remote_connection_end_report.report_once();
    remote_connection_end_report.report_once();

    let end_report_event = router_events_receiver
        .try_recv()
        .expect("the first report arrives");
    let RouterEvent::Admission(AdmissionAsk::RemoveConnection {
        remote_connection_id,
    }) = end_report_event
    else {
        panic!("a bridged connection ending sends RemoveConnection");
    };
    assert_eq!(remote_connection_id, 7);
    assert_eq!(
        router_events_receiver.try_recv().err(),
        Some(mpsc::TryRecvError::Empty),
        "and nothing follows it, however many directions reported"
    );
}

#[test]
fn a_connection_reported_ended_by_the_direction_that_finished_first_needs_no_second() {
    // One direction reporting is enough; the other may still be blocked.
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let remote_connection_end_report = Arc::new(
        RemoteConnectionEndReport::from_sender_and_connection_id(router_events_sender, 3),
    );

    let inbound_end_report = Arc::clone(&remote_connection_end_report);
    std::thread::spawn(move || inbound_end_report.report_once())
        .join()
        .expect("the direction that finished first reports");

    let end_report_event = router_events_receiver.recv().expect("the report arrives");
    let RouterEvent::Admission(AdmissionAsk::RemoveConnection {
        remote_connection_id,
    }) = end_report_event
    else {
        panic!("a bridged connection ending sends RemoveConnection");
    };
    assert_eq!(
        remote_connection_id, 3,
        "without waiting for the other direction"
    );
}

#[test]
fn concurrent_end_reports_send_one_admission() {
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let remote_connection_end_report = Arc::new(
        RemoteConnectionEndReport::from_sender_and_connection_id(router_events_sender, 8),
    );
    let mut report_threads = Vec::new();

    for _ in 0..8 {
        let remote_connection_end_report = Arc::clone(&remote_connection_end_report);
        report_threads.push(std::thread::spawn(move || {
            remote_connection_end_report.report_once()
        }));
    }
    for report_thread in report_threads {
        report_thread.join().expect("the report thread ends");
    }

    let end_report_events: Vec<_> = router_events_receiver.try_iter().collect();
    assert_eq!(
        end_report_events.len(),
        1,
        "concurrent directions report the end once"
    );
    let RouterEvent::Admission(AdmissionAsk::RemoveConnection {
        remote_connection_id,
    }) = &end_report_events[0]
    else {
        panic!("the report is a RemoveConnection admission");
    };
    assert_eq!(*remote_connection_id, 8);
}

/// A place in a fresh admission window for `accepted_socket`.
fn enter_fresh_admission_window(accepted_socket: &TcpStream) -> AdmissionSlot {
    let peer_address = accepted_socket.peer_addr().expect("the socket has a peer");
    AdmissionSlot::enter_admission(
        &Arc::new(Mutex::new(WaitingAdmissions::default())),
        compute_counted_address(peer_address.ip()),
        accepted_socket,
    )
    .expect("the socket copies")
    .admission_slot
}

/// A connected loopback pair: the client end and the accepted end.
fn build_loopback_socket_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("the loopback listener binds");
    let client_socket =
        TcpStream::connect(listener.local_addr().expect("the listener has an address"))
            .expect("the client connects");
    let (accepted_socket, _) = listener.accept().expect("the listener accepts");
    (client_socket, accepted_socket)
}

/// The number of connections inside `waiting_admissions`.
fn count_waiting_connections(waiting_admissions: &Mutex<WaitingAdmissions>) -> usize {
    waiting_admissions
        .lock()
        .expect("the admission window")
        .waiting_connections
        .len()
}

#[test]
fn an_ipv6_address_counts_as_its_64_network_and_an_ipv4_address_as_itself() {
    let counted_address = |address_text: &str| {
        compute_counted_address(address_text.parse().expect("the address parses")).to_string()
    };

    assert_eq!(counted_address("2001:db8:1:2:aaaa::1"), "2001:db8:1:2::");
    assert_eq!(counted_address("2001:db8:1:2:bbbb::9"), "2001:db8:1:2::");
    assert_eq!(counted_address("2001:db8:1:3::1"), "2001:db8:1:3::");
    assert_eq!(counted_address("192.0.2.7"), "192.0.2.7");
    assert_eq!(counted_address("::ffff:192.0.2.7"), "192.0.2.7");
}

#[test]
fn a_full_admission_window_closes_the_oldest_connection_of_the_address_that_holds_the_most() {
    let waiting_admissions = Arc::new(Mutex::new(WaitingAdmissions::default()));
    let lone_address: IpAddr = "192.0.2.7".parse().expect("the address parses");
    let crowded_address: IpAddr = "2001:db8:1:2::".parse().expect("the address parses");
    let newcomer_address: IpAddr = "198.51.100.4".parse().expect("the address parses");
    let mut client_sockets = Vec::new();
    let mut admission_slots = Vec::new();
    for entry_index in 0..MAX_ADMISSION_COUNT {
        let (client_socket, accepted_socket) = build_loopback_socket_pair();
        let counted_address = if entry_index == 0 {
            lone_address
        } else {
            crowded_address
        };
        let admission_entry =
            AdmissionSlot::enter_admission(&waiting_admissions, counted_address, &accepted_socket)
                .expect("the socket copies");
        assert_eq!(admission_entry.closed_counted_address, None);
        admission_slots.push((admission_entry.admission_slot, accepted_socket));
        client_sockets.push(client_socket);
    }

    let (_newcomer_client_socket, newcomer_socket) = build_loopback_socket_pair();
    let newcomer_entry =
        AdmissionSlot::enter_admission(&waiting_admissions, newcomer_address, &newcomer_socket)
            .expect("the socket copies");

    assert_eq!(newcomer_entry.closed_counted_address, Some(crowded_address));
    assert_eq!(
        count_waiting_connections(&waiting_admissions),
        MAX_ADMISSION_COUNT
    );
    let waiting_addresses: Vec<IpAddr> = waiting_admissions
        .lock()
        .expect("the admission window")
        .waiting_connections
        .iter()
        .map(|waiting_connection| waiting_connection.counted_address)
        .collect();
    assert_eq!(waiting_addresses[0], lone_address);
    assert_eq!(waiting_addresses[MAX_ADMISSION_COUNT - 1], newcomer_address);
    client_sockets[1]
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("the read timeout sets");
    let mut closed_bytes = [0u8; 1];
    assert_eq!(
        client_sockets[1]
            .read(&mut closed_bytes)
            .expect("the closed connection reads its end"),
        0
    );

    drop(admission_slots.remove(1));
    assert_eq!(
        count_waiting_connections(&waiting_admissions),
        MAX_ADMISSION_COUNT
    );
}

#[test]
fn a_place_in_the_admission_window_is_given_back_however_the_caller_left() {
    let waiting_admissions = Arc::new(Mutex::new(WaitingAdmissions::default()));
    let counted_address: IpAddr = "192.0.2.7".parse().expect("the address parses");
    let mut socket_pairs = Vec::new();
    let mut admission_slots: Vec<AdmissionSlot> = Vec::new();
    for _ in 0..MAX_ADMISSION_COUNT {
        let (client_socket, accepted_socket) = build_loopback_socket_pair();
        admission_slots.push(
            AdmissionSlot::enter_admission(&waiting_admissions, counted_address, &accepted_socket)
                .expect("the socket copies")
                .admission_slot,
        );
        socket_pairs.push((client_socket, accepted_socket));
    }

    admission_slots.pop();
    assert_eq!(
        count_waiting_connections(&waiting_admissions),
        MAX_ADMISSION_COUNT - 1
    );
    let (_client_socket, accepted_socket) = build_loopback_socket_pair();
    let replacement_entry =
        AdmissionSlot::enter_admission(&waiting_admissions, counted_address, &accepted_socket)
            .expect("the socket copies");
    assert_eq!(replacement_entry.closed_counted_address, None);
    assert_eq!(
        count_waiting_connections(&waiting_admissions),
        MAX_ADMISSION_COUNT
    );

    drop(replacement_entry);
    drop(admission_slots);
    assert_eq!(count_waiting_connections(&waiting_admissions), 0);
}

#[test]
fn an_address_whose_window_is_exactly_over_starts_a_fresh_one() {
    // The window ends at RATE_WINDOW_DURATION, not one moment after it: an
    // attempt arriving at exactly that reading opens a new window and is served.
    let mut counted_address_rate_table = CountedAddressRateTable::new();
    let window_started_at = Instant::now();
    for _ in 1..=MAX_UNADMITTED_ATTEMPT_COUNT {
        assert_eq!(
            counted_address_rate_table
                .decide_attempt(build_test_caller_ip_address(1), window_started_at),
            CountedAddressAttemptDecision::Serve {
                window_started_at,
                verified_connection_count: 0,
            }
        );
    }
    assert_eq!(
        counted_address_rate_table
            .decide_attempt(build_test_caller_ip_address(1), window_started_at),
        CountedAddressAttemptDecision::DropAndSay
    );

    assert_eq!(
        counted_address_rate_table.decide_attempt(
            build_test_caller_ip_address(1),
            window_started_at + RATE_WINDOW_DURATION - Duration::from_millis(1),
        ),
        CountedAddressAttemptDecision::DropInSilence,
        "one millisecond before the window ends the address is still shut out"
    );
    assert_eq!(
        counted_address_rate_table.decide_attempt(
            build_test_caller_ip_address(1),
            window_started_at + RATE_WINDOW_DURATION,
        ),
        CountedAddressAttemptDecision::Serve {
            window_started_at: window_started_at + RATE_WINDOW_DURATION,
            verified_connection_count: 0,
        },
        "at exactly {RATE_WINDOW_DURATION:?} the window is over"
    );
}

/// One frame's bytes as a caller sends them: a 4-byte big-endian length, then
/// the JSON.
fn build_remote_client_frame_bytes(remote_client_frame: &impl serde::Serialize) -> Vec<u8> {
    let payload_bytes = serde_json::to_vec(remote_client_frame).expect("the frame encodes");
    let frame_byte_count =
        u32::try_from(payload_bytes.len()).expect("a test frame fits in a length prefix");
    let mut frame_bytes = frame_byte_count.to_be_bytes().to_vec();
    frame_bytes.extend_from_slice(&payload_bytes);
    frame_bytes
}

#[test]
fn remote_client_frame_at_the_cap_is_read_and_one_byte_over_is_closed() {
    // A frame whose payload length equals the cap is read. One byte over the
    // cap closes the connection before the payload is read.
    let sent_remote_client_frame = RemoteClientFrame::Attach {
        session_selector: SessionSelector::SessionName("S-quiet-lake".to_string()),
        link_timeout_ms: Some(30_000),
    };
    let remote_client_frame_bytes = build_remote_client_frame_bytes(&sent_remote_client_frame);
    let payload_byte_count =
        u32::try_from(remote_client_frame_bytes.len() - 4).expect("the payload fits");

    let mut exact_limit_frame_stream = Cursor::new(remote_client_frame_bytes.clone());
    assert_eq!(
        read_client_frame(&mut exact_limit_frame_stream, payload_byte_count),
        RemoteClientFrameRead::Frame(sent_remote_client_frame)
    );
    assert_eq!(
        exact_limit_frame_stream.position(),
        u64::try_from(remote_client_frame_bytes.len()).expect("the frame fits"),
        "and the whole frame was taken off the stream"
    );

    let mut over_cap_frame_stream = Cursor::new(remote_client_frame_bytes);
    assert_eq!(
        read_client_frame(&mut over_cap_frame_stream, payload_byte_count - 1),
        RemoteClientFrameRead::Closed,
        "a length one byte over the cap closes the connection"
    );
    assert_eq!(
        over_cap_frame_stream.position(),
        4,
        "and its payload is never read"
    );
}

#[test]
fn unreadable_remote_client_json_is_refused_and_truncated_frame_is_closed() {
    // Unreadable bytes read as `Unreadable`, and the caller gets a refusal. A
    // stream that ends early reads as `Closed`, and nothing is written back.
    let unrecognized_remote_client_json = br#"{"Nonsense":1}"#.to_vec();
    let mut unreadable_json_frame_bytes = u32::try_from(unrecognized_remote_client_json.len())
        .expect("the unrecognized JSON fits")
        .to_be_bytes()
        .to_vec();
    unreadable_json_frame_bytes.extend_from_slice(&unrecognized_remote_client_json);
    assert_eq!(
        read_client_frame(
            &mut Cursor::new(unreadable_json_frame_bytes),
            REMOTE_HELLO_MAX_BYTE_COUNT
        ),
        RemoteClientFrameRead::Unreadable,
        "a whole frame carrying JSON this build has no frame for is refused"
    );

    // The length says ten bytes and three follow.
    let mut truncated_remote_client_frame_bytes = 10u32.to_be_bytes().to_vec();
    truncated_remote_client_frame_bytes.extend_from_slice(b"abc");
    assert_eq!(
        read_client_frame(
            &mut Cursor::new(truncated_remote_client_frame_bytes),
            REMOTE_HELLO_MAX_BYTE_COUNT,
        ),
        RemoteClientFrameRead::Closed,
        "a payload that ends early closes the connection"
    );

    assert_eq!(
        read_client_frame(
            &mut Cursor::new(vec![0u8, 0, 1]),
            REMOTE_HELLO_MAX_BYTE_COUNT
        ),
        RemoteClientFrameRead::Closed,
        "and so does a length prefix that ends early"
    );
}

/// A reader whose every read runs out of time.
struct TimedOutReader;

impl Read for TimedOutReader {
    fn read(&mut self, _read_buffer: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::TimedOut.into())
    }
}

#[test]
fn a_stream_that_ends_before_its_first_byte_hung_up_and_one_that_times_out_is_closed() {
    assert_eq!(
        read_client_frame(&mut Cursor::new(Vec::new()), REMOTE_HELLO_MAX_BYTE_COUNT),
        RemoteClientFrameRead::HungUp
    );
    assert_eq!(
        read_client_frame(&mut TimedOutReader, REMOTE_HELLO_MAX_BYTE_COUNT),
        RemoteClientFrameRead::Closed
    );
}

/// The Hello koshi 0.3.0 and 0.4.0 open with: remote protocol version 1 only,
/// under the field names those releases send.
fn build_previous_release_remote_hello_json() -> serde_json::Value {
    serde_json::json!({
        "Hello": {
            "min_remote_version": 1,
            "max_remote_version": 1,
            "min_protocol_version": 2,
            "max_protocol_version": 3,
            "token": "k7QxSecret",
        }
    })
}

#[test]
fn the_hello_of_koshi_0_4_0_reads_as_the_remote_protocol_range_it_names() {
    let previous_release_hello_frame_bytes =
        build_remote_client_frame_bytes(&build_previous_release_remote_hello_json());

    assert_eq!(
        read_client_frame(
            &mut Cursor::new(previous_release_hello_frame_bytes),
            REMOTE_HELLO_MAX_BYTE_COUNT
        ),
        RemoteClientFrameRead::PreviousReleaseHello {
            minimum_remote_version: 1,
            maximum_remote_version: 1,
        }
    );
}

#[test]
fn empty_remote_client_payload_is_unreadable() {
    // A length of zero is inside every cap. The four length bytes come off the
    // stream and the empty payload fails to decode.
    let mut empty_payload_frame_stream = Cursor::new(0u32.to_be_bytes().to_vec());

    assert_eq!(
        read_client_frame(&mut empty_payload_frame_stream, REMOTE_HELLO_MAX_BYTE_COUNT),
        RemoteClientFrameRead::Unreadable,
        "a frame naming no payload is refused rather than read"
    );
    assert_eq!(
        empty_payload_frame_stream.position(),
        4,
        "and its four length bytes were taken"
    );
}

#[test]
fn remote_server_frame_uses_a_big_endian_length_prefix() {
    // The length prefix is big-endian: its four bytes differ from the
    // little-endian bytes of the same length.
    let remote_server_frame = RemoteServerFrame::Refused {
        message: REMOTE_REFUSED.to_string(),
        remote_protocol_version: None,
        server_remote_protocol_versions: None,
    };
    let payload_bytes = serde_json::to_vec(&remote_server_frame).expect("the frame encodes");
    let frame_byte_count = u32::try_from(payload_bytes.len()).expect("the answer fits");
    let mut expected_frame_bytes = frame_byte_count.to_be_bytes().to_vec();
    expected_frame_bytes.extend_from_slice(&payload_bytes);

    let mut written_frame_bytes = Vec::new();
    send_remote_frame(&mut written_frame_bytes, &remote_server_frame)
        .expect("the answer is written");

    assert_eq!(written_frame_bytes, expected_frame_bytes);
    assert_ne!(
        written_frame_bytes[..4],
        frame_byte_count.to_le_bytes(),
        "a {} byte payload names different bytes each way round",
        payload_bytes.len()
    );
}

/// A `Vec`-backed writing half standing in for the TLS one: bytes are
/// recorded, and a deadline and an idle timeout are taken and ignored.
struct RecordedWriter {
    written_frame_bytes: Vec<u8>,
}

impl Write for RecordedWriter {
    fn write(&mut self, source_bytes: &[u8]) -> io::Result<usize> {
        self.written_frame_bytes.extend_from_slice(source_bytes);
        Ok(source_bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Deadlined for RecordedWriter {
    fn set_deadline(&mut self, _write_deadline: Option<Instant>) {}

    fn set_idle_timeout(&mut self, _idle_timeout: Option<Duration>) {}
}

/// A writing half that takes one byte per call, standing in for a socket that
/// accepts a little at a time.
struct OneByteWriter {
    written_frame_bytes: Vec<u8>,
}

impl Write for OneByteWriter {
    fn write(&mut self, source_bytes: &[u8]) -> io::Result<usize> {
        match source_bytes.first() {
            Some(first_byte) => {
                self.written_frame_bytes.push(*first_byte);
                Ok(1)
            }
            None => Ok(0),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A writing half that answers every write with [`io::ErrorKind::BrokenPipe`]
/// and the text `the caller hung up`.
struct BrokenWriter;

impl Write for BrokenWriter {
    fn write(&mut self, _source_bytes: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "the caller hung up",
        ))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A connected pair of TCP sockets on the loopback address: the client's
/// end and the served end.
fn connect_waiting_socket_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let client_stream = TcpStream::connect(listener.local_addr().expect("read the bound address"))
        .expect("dial the loopback port");
    let (served_stream, _) = listener.accept().expect("accept the dial");
    (client_stream, served_stream)
}

/// Run [`wait_for_transfer_place`] for the connection numbered `7` on a
/// thread, over `served_stream`, with `transfer_place_receiver`. Hands back
/// the thread, which yields the result and the bytes written, and the
/// receiver of what the wait reports to the dispatcher.
fn start_transfer_place_wait(
    served_stream: TcpStream,
    transfer_place_receiver: Receiver<()>,
) -> (
    std::thread::JoinHandle<(bool, Vec<u8>)>,
    Receiver<RouterEvent>,
) {
    let (dispatcher_events_sender, dispatcher_events_receiver) = mpsc::channel();
    let waiting_thread = std::thread::spawn(move || {
        let mut written_bytes = Vec::new();
        let is_place_held = wait_for_transfer_place(
            &mut written_bytes,
            Some(transfer_place_receiver),
            &served_stream,
            &dispatcher_events_sender,
            7,
        );
        (is_place_held, written_bytes)
    });
    (waiting_thread, dispatcher_events_receiver)
}

#[test]
fn a_client_that_closes_while_it_waits_for_a_place_is_reported_ended() {
    let (client_stream, served_stream) = connect_waiting_socket_pair();
    let (transfer_place_sender, transfer_place_receiver) = mpsc::channel();
    let (waiting_thread, dispatcher_events_receiver) =
        start_transfer_place_wait(served_stream, transfer_place_receiver);

    drop(client_stream);

    let reported_event = dispatcher_events_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the wait reports the connection ended");
    assert!(matches!(
        reported_event,
        RouterEvent::Admission(AdmissionAsk::RemoveConnection {
            remote_connection_id: 7
        })
    ));
    drop(transfer_place_sender);
    let (is_place_held, written_bytes) = waiting_thread.join().expect("the wait ends");
    assert!(!is_place_held);
    let mut expected_bytes = Vec::new();
    send_remote_frame(
        &mut expected_bytes,
        &RemoteServerFrame::TransferWaiting {
            live_transfer_connection_count: MAX_LIVE_TRANSFER_CONNECTION_COUNT,
        },
    )
    .expect("encode the waiting frame");
    assert_eq!(written_bytes, expected_bytes);
}

#[test]
fn a_place_handed_over_ends_the_wait_and_a_later_close_reports_nothing() {
    let (client_stream, served_stream) = connect_waiting_socket_pair();
    let (transfer_place_sender, transfer_place_receiver) = mpsc::channel();
    let (waiting_thread, dispatcher_events_receiver) =
        start_transfer_place_wait(served_stream, transfer_place_receiver);

    transfer_place_sender.send(()).expect("hand the place over");

    let (is_place_held, _) = waiting_thread.join().expect("the wait ends");
    assert!(is_place_held);
    drop(client_stream);
    assert!(matches!(
        dispatcher_events_receiver.recv_timeout(Duration::from_millis(500)),
        Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn send_remote_frame_writes_every_byte_to_a_one_byte_writer() {
    // Every byte of the frame goes out, however little the socket takes per
    // call.
    let remote_server_frame = RemoteServerFrame::Welcome {
        remote_protocol_version: REMOTE_PROTOCOL_VERSION,
        access_term: None,
    };
    let payload_bytes = serde_json::to_vec(&remote_server_frame).expect("the frame encodes");
    let frame_byte_count = u32::try_from(payload_bytes.len()).expect("the answer fits");
    let mut expected_frame_bytes = frame_byte_count.to_be_bytes().to_vec();
    expected_frame_bytes.extend_from_slice(&payload_bytes);

    let mut one_byte_writer = OneByteWriter {
        written_frame_bytes: Vec::new(),
    };
    send_remote_frame(&mut one_byte_writer, &remote_server_frame).expect("the answer is written");

    assert_eq!(one_byte_writer.written_frame_bytes, expected_frame_bytes);
}

#[test]
fn send_remote_frame_returns_a_broken_pipe_error() {
    let remote_server_frame = RemoteServerFrame::Refused {
        message: REMOTE_REFUSED.to_string(),
        remote_protocol_version: None,
        server_remote_protocol_versions: None,
    };

    let frame_write_error = send_remote_frame(&mut BrokenWriter, &remote_server_frame)
        .expect_err("a refused write is reported");

    assert_eq!(frame_write_error.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(frame_write_error.to_string(), "the caller hung up");
}

/// The server frames `frame_bytes` holds, each read as a 4-byte big-endian length
/// and then its JSON.
fn parse_remote_server_frames(mut frame_bytes: &[u8]) -> Vec<RemoteServerFrame> {
    let mut remote_server_frames = Vec::new();
    while !frame_bytes.is_empty() {
        let (length_bytes, remaining_frame_bytes) = frame_bytes.split_at(4);
        let payload_byte_count =
            u32::from_be_bytes(length_bytes.try_into().expect("a 4-byte length")) as usize;
        let (payload_bytes, remaining_frame_bytes) =
            remaining_frame_bytes.split_at(payload_byte_count);
        remote_server_frames
            .push(serde_json::from_slice(payload_bytes).expect("a server frame decodes"));
        frame_bytes = remaining_frame_bytes;
    }
    remote_server_frames
}

#[test]
fn one_admitted_connection_lists_and_then_attaches() {
    // The frame loop answers a `List` and reads the next frame: one connection
    // lists the sessions and then attaches to one.
    let session_id = SessionId::new();
    let located_session = LocatedSession {
        runtime_directory: PathBuf::from("/home/user/.koshi"),
        session_id,
    };
    let held_located_session = located_session.clone();
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let dispatcher_thread = std::thread::spawn(move || loop {
        match router_events_receiver.recv() {
            Ok(RouterEvent::Admission(AdmissionAsk::ListRows {
                scope,
                response_sender,
            })) => {
                assert_eq!(scope, TokenScope::HostWide);
                let _ = response_sender.send(RemoteSessionListing {
                    session_rows: vec![RemoteSessionRow {
                        session_id,
                        session_name: "S-quiet-lake".to_string(),
                        started_by: None,
                    }],
                    ..build_empty_session_listing()
                });
            }
            Ok(RouterEvent::Admission(AdmissionAsk::Locate {
                scope,
                remote_connection_id,
                session_selector,
                locate_purpose,
                link_timeout_ms,
                response_sender,
            })) => {
                assert_eq!(scope, TokenScope::HostWide);
                assert_eq!(remote_connection_id, 7);
                assert_eq!(session_selector, SessionSelector::SessionId(session_id));
                assert_eq!(locate_purpose, RemoteLocatePurpose::Attach);
                assert_eq!(link_timeout_ms, Some(30_000));
                let _ = response_sender
                    .send(Ok(build_test_session_opening(held_located_session.clone())));
            }
            _ => return,
        }
    });

    let mut request_frame_bytes = build_remote_client_frame_bytes(&RemoteClientFrame::List);
    request_frame_bytes.extend(build_remote_client_frame_bytes(
        &RemoteClientFrame::Attach {
            session_selector: SessionSelector::SessionId(session_id),
            link_timeout_ms: Some(30_000),
        },
    ));
    let mut reader = Cursor::new(request_frame_bytes);
    let mut writer = RecordedWriter {
        written_frame_bytes: Vec::new(),
    };
    let admitted_connection = RemoteConnectionAdmission {
        scope: TokenScope::HostWide,
        granted_identity: "ada".to_string(),
        remote_connection_id: 7,
        access_term: None,
    };

    let attached_session = process_admitted_remote_frames(
        &mut reader,
        &mut writer,
        &admitted_connection,
        &router_events_sender,
    );

    assert_eq!(
        summarize_attached_session(attached_session),
        SummarizedFramesEnd::SessionReached(
            located_session,
            build_test_remote_caller(),
            Some(30_000)
        )
    );
    assert_eq!(
        parse_remote_server_frames(&writer.written_frame_bytes),
        vec![RemoteServerFrame::Sessions(RemoteSessionListing {
            session_rows: vec![RemoteSessionRow {
                session_id,
                session_name: "S-quiet-lake".to_string(),
                started_by: None,
            }],
            has_whole_machine_grant: true,
            unanswered_session_count: 0
        })],
        "the list was answered and the attach wrote nothing itself"
    );
    drop(router_events_sender);
    dispatcher_thread
        .join()
        .expect("the stand-in dispatcher ended");
}

#[test]
fn a_second_hello_on_an_admitted_connection_is_refused() {
    // The Hello belongs to admission; an admitted connection sending another
    // one is refused and the connection ends unattached.
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let mut reader = Cursor::new(build_remote_client_frame_bytes(&RemoteClientFrame::Hello {
        minimum_remote_version: 1,
        maximum_remote_version: 1,
        minimum_protocol_version: 1,
        maximum_protocol_version: 1,
        connection_token: ConnectionToken::from_secret("alreadyAdmitted"),
    }));
    let mut writer = RecordedWriter {
        written_frame_bytes: Vec::new(),
    };
    let admitted_connection = RemoteConnectionAdmission {
        scope: TokenScope::HostWide,
        granted_identity: "ada".to_string(),
        remote_connection_id: 3,
        access_term: None,
    };

    let attached_session = process_admitted_remote_frames(
        &mut reader,
        &mut writer,
        &admitted_connection,
        &router_events_sender,
    );

    assert_eq!(
        summarize_attached_session(attached_session),
        SummarizedFramesEnd::Refused
    );
    assert_eq!(
        parse_remote_server_frames(&writer.written_frame_bytes),
        vec![RemoteServerFrame::Refused {
            message: REMOTE_REFUSED.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        }],
    );
}

#[test]
fn the_hello_of_koshi_0_4_0_on_an_admitted_connection_is_refused() {
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let mut reader = Cursor::new(build_remote_client_frame_bytes(
        &build_previous_release_remote_hello_json(),
    ));
    let mut writer = RecordedWriter {
        written_frame_bytes: Vec::new(),
    };
    let admitted_connection = RemoteConnectionAdmission {
        scope: TokenScope::HostWide,
        granted_identity: "ada".to_string(),
        remote_connection_id: 3,
        access_term: None,
    };

    let attached_session = process_admitted_remote_frames(
        &mut reader,
        &mut writer,
        &admitted_connection,
        &router_events_sender,
    );

    assert_eq!(
        summarize_attached_session(attached_session),
        SummarizedFramesEnd::Refused
    );
    assert_eq!(
        parse_remote_server_frames(&writer.written_frame_bytes),
        vec![RemoteServerFrame::Refused {
            message: REMOTE_REFUSED.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        }],
    );
}

/// A located session under `/home/user/.koshi`, with a fresh session id.
fn build_located_session() -> LocatedSession {
    LocatedSession {
        runtime_directory: PathBuf::from("/home/user/.koshi"),
        session_id: SessionId::new(),
    }
}

/// The caller the stand-in dispatchers of these tests name: a grant handed to
/// `bob` that reaches one session, holding the ticket `ticket`.
fn build_test_remote_caller() -> RemoteCaller {
    RemoteCaller {
        granted_identity: "bob".to_string(),
        grant_token_hash: "a".repeat(64),
        has_whole_machine_grant: false,
        transfer_ticket: Some(ConnectionToken::from_secret("ticket")),
        grant_expires_at: None,
    }
}

/// An opening of `located_session` for [`build_test_remote_caller`], with no
/// transfer place to wait for.
fn build_test_session_opening(located_session: LocatedSession) -> RemoteSessionOpening {
    RemoteSessionOpening {
        located_session,
        remote_caller: build_test_remote_caller(),
        transfer_place_wait: None,
    }
}

/// What [`process_admitted_remote_frames`] returned, with an opening read as
/// its session, its caller and its link timeout.
#[derive(Debug, PartialEq)]
enum SummarizedFramesEnd {
    /// [`AdmittedFramesEnd::SessionReached`].
    SessionReached(LocatedSession, RemoteCaller, Option<u32>),
    /// [`AdmittedFramesEnd::Refused`].
    Refused,
    /// [`AdmittedFramesEnd::Ended`].
    Ended,
}

/// `frames_end` as a [`SummarizedFramesEnd`]. Panics on an opening that
/// holds a transfer place wait: no stand-in dispatcher of these tests answers
/// with one.
fn summarize_attached_session(frames_end: AdmittedFramesEnd) -> SummarizedFramesEnd {
    match frames_end {
        AdmittedFramesEnd::SessionReached(remote_session_opening, link_timeout_ms) => {
            assert!(
                remote_session_opening.transfer_place_wait.is_none(),
                "no stand-in answer holds a transfer place wait"
            );
            SummarizedFramesEnd::SessionReached(
                remote_session_opening.located_session,
                remote_session_opening.remote_caller,
                link_timeout_ms,
            )
        }
        AdmittedFramesEnd::Refused => SummarizedFramesEnd::Refused,
        AdmittedFramesEnd::Ended => SummarizedFramesEnd::Ended,
    }
}

/// What [`process_admitted_remote_frames`] did with one admitted Attach.
struct ServedAttach {
    /// What the frame loop returned, as [`summarize_attached_session`] gives it.
    attached_session: SummarizedFramesEnd,
    /// Every frame the frame loop wrote.
    written_server_frames: Vec<RemoteServerFrame>,
    /// How many times the frame loop asked the dispatcher where the session
    /// listens.
    locate_ask_count: usize,
}

/// Run one admitted Attach naming `link_timeout_ms` for a fresh session id
/// against a stand-in dispatcher that answers its Locate with
/// `locate_answer`, and hand back what the frame loop did.
fn serve_attach_against_locate_answer(
    locate_answer: Result<LocatedSession, LocateRefusal>,
    link_timeout_ms: Option<u32>,
) -> ServedAttach {
    let session_id = SessionId::new();
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    let dispatcher_thread = std::thread::spawn(move || {
        let mut locate_answer = Some(locate_answer);
        let mut locate_ask_count = 0;
        for router_event in router_events_receiver {
            let RouterEvent::Admission(AdmissionAsk::Locate {
                session_selector,
                response_sender,
                ..
            }) = router_event
            else {
                panic!("an attach asks the dispatcher only where the session listens");
            };
            assert_eq!(session_selector, SessionSelector::SessionId(session_id));
            locate_ask_count += 1;
            let _ = response_sender.send(
                locate_answer
                    .take()
                    .expect("one Locate per attach")
                    .map(build_test_session_opening),
            );
        }
        locate_ask_count
    });

    let mut reader = Cursor::new(build_remote_client_frame_bytes(
        &RemoteClientFrame::Attach {
            session_selector: SessionSelector::SessionId(session_id),
            link_timeout_ms,
        },
    ));
    let mut writer = RecordedWriter {
        written_frame_bytes: Vec::new(),
    };
    let admitted_connection = RemoteConnectionAdmission {
        scope: TokenScope::HostWide,
        granted_identity: "ada".to_string(),
        remote_connection_id: 11,
        access_term: None,
    };

    let attached_session = process_admitted_remote_frames(
        &mut reader,
        &mut writer,
        &admitted_connection,
        &router_events_sender,
    );
    drop(router_events_sender);
    let locate_ask_count = dispatcher_thread
        .join()
        .expect("the stand-in dispatcher ended");
    ServedAttach {
        attached_session: summarize_attached_session(attached_session),
        written_server_frames: parse_remote_server_frames(&writer.written_frame_bytes),
        locate_ask_count,
    }
}

/// The listing of a secret of the whole machine on a server that runs no
/// session.
fn build_empty_session_listing() -> RemoteSessionListing {
    RemoteSessionListing {
        session_rows: Vec::new(),
        has_whole_machine_grant: true,
        unanswered_session_count: 0,
    }
}

#[test]
fn an_attach_that_reaches_no_session_is_answered_with_the_sessions_the_scope_covers() {
    let reached_sessions = RemoteSessionListing {
        session_rows: vec![RemoteSessionRow {
            session_id: SessionId::new(),
            session_name: "S-quiet-lake".to_string(),
            started_by: None,
        }],
        ..build_empty_session_listing()
    };

    let served_attach = serve_attach_against_locate_answer(
        Err(LocateRefusal::SessionNotReached(reached_sessions.clone())),
        Some(30_000),
    );

    assert_eq!(served_attach.attached_session, SummarizedFramesEnd::Refused);
    assert_eq!(
        served_attach.written_server_frames,
        vec![RemoteServerFrame::SessionNotReached(reached_sessions)],
    );
    assert_eq!(served_attach.locate_ask_count, 1);
}

#[test]
fn an_attach_whose_connection_was_revoked_ends_unattached() {
    let served_attach =
        serve_attach_against_locate_answer(Err(LocateRefusal::ConnectionDropped), Some(30_000));

    assert_eq!(served_attach.attached_session, SummarizedFramesEnd::Refused);
    assert_eq!(
        served_attach.written_server_frames,
        vec![RemoteServerFrame::Refused {
            message: REMOTE_REFUSED.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        }],
    );
    assert_eq!(served_attach.locate_ask_count, 1);
}

#[test]
fn an_attach_arriving_while_the_router_restarts_is_refused_with_the_restarting_sentence() {
    let served_attach =
        serve_attach_against_locate_answer(Err(LocateRefusal::RouterRestarting), Some(30_000));

    assert_eq!(served_attach.attached_session, SummarizedFramesEnd::Refused);
    assert_eq!(
        served_attach.written_server_frames,
        vec![RemoteServerFrame::Refused {
            message: ROUTER_RESTARTING_MESSAGE.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        }],
    );
    assert_eq!(served_attach.locate_ask_count, 1);
}

#[test]
fn an_attach_the_dispatcher_locates_hands_back_the_located_session_and_its_link_timeout() {
    let located_session = build_located_session();

    let served_attach =
        serve_attach_against_locate_answer(Ok(located_session.clone()), Some(MIN_LINK_TIMEOUT_MS));

    assert_eq!(
        served_attach.attached_session,
        SummarizedFramesEnd::SessionReached(
            located_session,
            build_test_remote_caller(),
            Some(MIN_LINK_TIMEOUT_MS)
        )
    );
    assert_eq!(served_attach.written_server_frames, Vec::new());
    assert_eq!(served_attach.locate_ask_count, 1);
}

#[test]
fn an_attach_naming_a_link_timeout_below_the_minimum_is_refused_before_the_dispatcher_is_asked() {
    let served_attach = serve_attach_against_locate_answer(
        Ok(build_located_session()),
        Some(MIN_LINK_TIMEOUT_MS - 1),
    );

    assert_eq!(served_attach.attached_session, SummarizedFramesEnd::Refused);
    assert_eq!(
        served_attach.written_server_frames,
        vec![RemoteServerFrame::Refused {
            message: REMOTE_REFUSED.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        }],
    );
    assert_eq!(
        served_attach.locate_ask_count, 0,
        "the dispatcher is never asked"
    );
}

#[test]
fn an_attach_naming_no_link_timeout_hands_back_none_for_it() {
    let located_session = build_located_session();

    let served_attach = serve_attach_against_locate_answer(Ok(located_session.clone()), None);

    assert_eq!(
        served_attach.attached_session,
        SummarizedFramesEnd::SessionReached(located_session, build_test_remote_caller(), None)
    );
    assert_eq!(served_attach.written_server_frames, Vec::new());
    assert_eq!(served_attach.locate_ask_count, 1);
}

#[test]
fn bytes_an_admitted_connection_sends_that_are_not_a_frame_are_refused() {
    // After admission, JSON this build has no frame for reads as a refusal.
    let unrecognized_remote_client_json = br#"{"Nonsense":1}"#.to_vec();
    let mut request_frame_bytes = u32::try_from(unrecognized_remote_client_json.len())
        .expect("the unrecognized JSON fits")
        .to_be_bytes()
        .to_vec();
    request_frame_bytes.extend_from_slice(&unrecognized_remote_client_json);
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let mut reader = Cursor::new(request_frame_bytes);
    let mut writer = RecordedWriter {
        written_frame_bytes: Vec::new(),
    };
    let admitted_connection = RemoteConnectionAdmission {
        scope: TokenScope::HostWide,
        granted_identity: "ada".to_string(),
        remote_connection_id: 5,
        access_term: None,
    };

    let attached_session = process_admitted_remote_frames(
        &mut reader,
        &mut writer,
        &admitted_connection,
        &router_events_sender,
    );

    assert_eq!(
        summarize_attached_session(attached_session),
        SummarizedFramesEnd::Refused
    );
    assert_eq!(
        parse_remote_server_frames(&writer.written_frame_bytes),
        vec![RemoteServerFrame::Refused {
            message: REMOTE_REFUSED.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        }],
    );
}

#[test]
fn an_admitted_connection_that_hangs_up_is_answered_with_nothing() {
    let (router_events_sender, _router_events_receiver) = mpsc::channel();
    let mut reader = Cursor::new(Vec::new());
    let mut writer = RecordedWriter {
        written_frame_bytes: Vec::new(),
    };
    let admitted_connection = RemoteConnectionAdmission {
        scope: TokenScope::HostWide,
        granted_identity: "ada".to_string(),
        remote_connection_id: 9,
        access_term: None,
    };

    let attached_session = process_admitted_remote_frames(
        &mut reader,
        &mut writer,
        &admitted_connection,
        &router_events_sender,
    );

    assert_eq!(
        summarize_attached_session(attached_session),
        SummarizedFramesEnd::Ended
    );
    assert_eq!(
        writer.written_frame_bytes,
        Vec::<u8>::new(),
        "a caller that has left is written nothing"
    );
}

#[test]
fn an_admitted_connection_ends_unanswered_when_the_dispatcher_is_gone() {
    // The dispatcher hung up before the list could be answered. The connection
    // finishes with nothing written.
    let (router_events_sender, router_events_receiver) = mpsc::channel::<RouterEvent>();
    drop(router_events_receiver);
    let mut reader = Cursor::new(build_remote_client_frame_bytes(&RemoteClientFrame::List));
    let mut writer = RecordedWriter {
        written_frame_bytes: Vec::new(),
    };
    let admitted_connection = RemoteConnectionAdmission {
        scope: TokenScope::HostWide,
        granted_identity: "ada".to_string(),
        remote_connection_id: 4,
        access_term: None,
    };

    let attached_session = process_admitted_remote_frames(
        &mut reader,
        &mut writer,
        &admitted_connection,
        &router_events_sender,
    );

    assert_eq!(
        summarize_attached_session(attached_session),
        SummarizedFramesEnd::Ended
    );
    assert_eq!(writer.written_frame_bytes, Vec::<u8>::new());
}

#[test]
fn the_hello_the_router_sends_for_a_remote_caller_says_so_and_names_its_grant() {
    let hello_request = build_bridged_hello(
        ConnectionToken::from_secret("endpointSecret"),
        (1, 4),
        &build_test_remote_caller(),
    );

    assert_eq!(
        hello_request,
        IpcRequest {
            request_id: 1,
            request_kind: IpcRequestKind::Hello {
                minimum_protocol_version: 1,
                maximum_protocol_version: 4,
                connection_token: ConnectionToken::from_secret("endpointSecret"),
                remote_caller: Some(build_test_remote_caller()),
            },
        }
    );
}

/// `listener` as the accept loop takes it, with no stop kept.
fn build_accepting_listener(listener: TcpListener) -> StoppableTcpListener {
    let (stoppable_listener, _accept_stop) = StoppableTcpListener::from_tcp_listener(listener)
        .expect("the listener becomes non-blocking");
    stoppable_listener
}

#[test]
fn bytes_that_are_no_certificate_give_no_listener_identity() {
    let certificate_file = CertificateFile {
        file_format: CERTIFICATE_FILE_FORMAT,
        cert_der: vec![1, 2, 3],
        key_der: vec![4, 5, 6],
    };

    let Err(identity_error) =
        RemoteListenerIdentity::from_certificate_file(&certificate_file, "a".repeat(64))
    else {
        panic!("bytes that are not a certificate build no TLS configuration");
    };

    assert_eq!(identity_error.kind(), io::ErrorKind::Other);
}

/// The bytes of one TLS record carrying a ClientHello that offers TLS 1.2
/// alone: its `supported_versions` extension lists `0x0303` only, beside one
/// cipher suite, null compression and one signature algorithm.
fn build_tls_1_2_only_client_hello_record() -> Vec<u8> {
    let mut client_hello_bytes = Vec::new();
    client_hello_bytes.extend_from_slice(&[0x03, 0x03]); // legacy_version: TLS 1.2
    client_hello_bytes.extend_from_slice(&[0u8; 32]); // random
    client_hello_bytes.push(0); // legacy_session_id: empty
    client_hello_bytes.extend_from_slice(&[0x00, 0x02, 0xc0, 0x2b]); // one cipher suite
    client_hello_bytes.extend_from_slice(&[0x01, 0x00]); // compression: null only
    let mut extension_bytes = Vec::new();
    // signature_algorithms: ecdsa_secp256r1_sha256 alone
    extension_bytes.extend_from_slice(&[0x00, 0x0d, 0x00, 0x04, 0x00, 0x02, 0x04, 0x03]);
    // supported_versions: TLS 1.2 alone
    extension_bytes.extend_from_slice(&[0x00, 0x2b, 0x00, 0x03, 0x02, 0x03, 0x03]);
    let extension_byte_count = u16::try_from(extension_bytes.len()).expect("a short list");
    client_hello_bytes.extend_from_slice(&extension_byte_count.to_be_bytes());
    client_hello_bytes.extend_from_slice(&extension_bytes);

    let client_hello_byte_count = u32::try_from(client_hello_bytes.len()).expect("a short hello");
    let mut handshake_bytes = vec![0x01]; // handshake type: client_hello
    handshake_bytes.extend_from_slice(&client_hello_byte_count.to_be_bytes()[1..]);
    handshake_bytes.extend_from_slice(&client_hello_bytes);

    let handshake_byte_count = u16::try_from(handshake_bytes.len()).expect("a short record");
    let mut record_bytes = vec![0x16, 0x03, 0x01]; // record type: handshake
    record_bytes.extend_from_slice(&handshake_byte_count.to_be_bytes());
    record_bytes.extend_from_slice(&handshake_bytes);
    record_bytes
}

#[test]
fn a_caller_offering_tls_1_2_alone_is_refused_by_the_server_configuration() {
    let tls_config = Arc::new(
        build_remote_server_tls_config(&build_test_certificate()).expect("the TLS config builds"),
    );
    let mut server_connection =
        ServerConnection::new(tls_config).expect("a server connection starts");

    server_connection
        .read_tls(&mut Cursor::new(build_tls_1_2_only_client_hello_record()))
        .expect("the record is read");
    let handshake_error = server_connection
        .process_new_packets()
        .expect_err("a TLS 1.2 caller is refused");

    assert_eq!(
        handshake_error,
        rustls::Error::PeerIncompatible(rustls::PeerIncompatible::Tls12NotOfferedOrEnabled)
    );
}

#[test]
fn a_remote_connection_makes_the_restart_due_when_the_program_file_holds_another_version() {
    // The accept loop serves on a loopback port and is left running on its
    // thread when the test ends.
    let program_directory = build_test_runtime_directory();
    let program_path = write_printing_program(
        program_directory.path(),
        "koshi",
        &program_directory.path().join("started_runs"),
        "koshi 1.0.0",
    );
    let executable_watch = Arc::new(ExecutableWatch::from_executable_path(
        program_path.clone(),
        "1.0.0",
    ));
    let replacement_path = write_printing_program(
        program_directory.path(),
        "replacement",
        &program_directory.path().join("runs"),
        "koshi 9.9.9",
    );
    std::fs::rename(&replacement_path, &program_path).expect("the program file is replaced");
    let tls_config = Arc::new(
        build_remote_server_tls_config(&build_test_certificate()).expect("the TLS config builds"),
    );
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the test listener");
    let remote_listen_address = listener.local_addr().expect("read the bound address");
    let (router_events_sender, router_events_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        run_remote_accept_loop(
            &build_accepting_listener(listener),
            &tls_config,
            &router_events_sender,
            &executable_watch,
            &AdmissionLimits::new(),
        );
    });

    let _caller_stream =
        TcpStream::connect(remote_listen_address).expect("the caller reaches the remote port");

    let router_event = router_events_receiver.recv_timeout(Duration::from_secs(10));
    let Ok(RouterEvent::RestartDue) = router_event else {
        panic!("the dispatcher was not told the restart is due");
    };
}

mod admission_answers {
    //! What [`serve_remote_connection`] answers a caller before it is admitted,
    //! read by a real client over real TLS on loopback: a caller speaking no
    //! remote protocol version this build speaks, a caller opening with the
    //! Hello of koshi 0.3.0 or 0.4.0, a secret the dispatcher refuses, an
    //! opening frame that is not a Hello, and a caller the dispatcher admits.

    use super::*;

    use koshi_ipc::error::IpcError;
    use koshi_ipc::remote_wire;

    /// How long the client gives the whole dial: the connect, the TLS
    /// handshake, the opening frame and the one frame answering it.
    const REMOTE_DIAL_TIMEOUT_DURATION: Duration = Duration::from_secs(10);

    /// Start a stand-in dispatcher and hand back the sender its events go to.
    ///
    /// `should_admit_connection` says what it answers an
    /// [`AdmissionAsk::Admit`] with: a host-wide scope numbered 7 when it is
    /// true, and a refusal when it is false. An [`AdmissionAsk::RedeemInvite`]
    /// gets a grant when it is true, and [`InviteRefusal::UnknownCode`] when it
    /// is false. An [`AdmissionAsk::CheckSecret`] gets `true` for the secret
    /// `testSecret` when it is true, and `false` otherwise. No invite for a
    /// Tailscale device waits. Every listing is empty and every locate is
    /// refused.
    fn spawn_test_admission_dispatcher(should_admit_connection: bool) -> Sender<RouterEvent> {
        let (dispatcher_events_sender, dispatcher_events_receiver) = mpsc::channel::<RouterEvent>();
        std::thread::spawn(move || {
            while let Ok(RouterEvent::Admission(admission_ask)) = dispatcher_events_receiver.recv()
            {
                match admission_ask {
                    AdmissionAsk::StartSession { start_waiter, .. } => {
                        let _ = start_waiter.send(Err(LocateRefusal::ConnectionDropped));
                    }
                    AdmissionAsk::CheckSecret {
                        connection_token,
                        response_sender,
                    } => {
                        let _ = response_sender.send(
                            should_admit_connection
                                && connection_token == ConnectionToken::from_secret("testSecret"),
                        );
                    }
                    AdmissionAsk::Admit {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(
                            should_admit_connection
                                .then_some(RemoteConnectionAdmission {
                                    scope: TokenScope::HostWide,
                                    granted_identity: "ada".to_string(),
                                    remote_connection_id: 7,
                                    access_term: None,
                                })
                                .ok_or(AdmissionRefusal::NotAdmitted),
                        );
                    }
                    AdmissionAsk::ListRows {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(build_empty_session_listing());
                    }
                    AdmissionAsk::Locate {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(LocateRefusal::ConnectionDropped));
                    }
                    AdmissionAsk::AdmitTransfer {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(AdmissionRefusal::NotAdmitted));
                    }
                    AdmissionAsk::AdmitForward {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(AdmissionRefusal::NotAdmitted));
                    }
                    AdmissionAsk::StartRequest {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(LocateRefusal::ConnectionDropped));
                    }
                    AdmissionAsk::StartInviteCollect { response_sender } => {
                        let _ = response_sender.send(Err(CollectRefusal::NoInvite));
                    }
                    AdmissionAsk::CollectInvite {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(CollectRefusal::NoInvite));
                    }
                    AdmissionAsk::RedeemInvite {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(
                            should_admit_connection
                                .then_some(())
                                .ok_or(InviteRefusal::UnknownCode),
                        );
                    }
                    AdmissionAsk::AdmitFileService {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(AdmissionRefusal::NotAdmitted));
                    }
                    AdmissionAsk::RegisterForward {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(
                            koshi_ipc::forward_stream::ForwardControlAnswer::RegisterRefused(
                                koshi_ipc::forward_stream::ForwardRegisterRefusal::EndKindNotSupported,
                            ),
                        );
                    }
                    AdmissionAsk::ListForwards {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(
                            koshi_ipc::forward_stream::ForwardControlAnswer::Listed(Vec::new()),
                        );
                    }
                    AdmissionAsk::CloseForward {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(
                            koshi_ipc::forward_stream::ForwardControlAnswer::Closed(Vec::new()),
                        );
                    }
                    AdmissionAsk::ForwardConnectionEnded { .. } => {}
                    AdmissionAsk::RemoveConnection { .. } => {}
                }
            }
        });
        dispatcher_events_sender
    }

    /// A loopback listener presenting a fresh test certificate, the TLS
    /// configuration it serves with, and the fingerprint of that certificate.
    fn bind_test_tls_listener() -> (TcpListener, Arc<ServerConfig>, String) {
        let certificate_file = build_test_certificate();
        let certificate_fingerprint =
            tls::compute_certificate_fingerprint(&certificate_file.cert_der);
        let tls_config = Arc::new(
            build_remote_server_tls_config(&certificate_file).expect("the TLS config builds"),
        );
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the test listener");
        (listener, tls_config, certificate_fingerprint)
    }

    /// Serve exactly one TLS connection on loopback with the real
    /// [`serve_remote_connection`] and the stand-in dispatcher
    /// [`spawn_test_admission_dispatcher`] starts for `should_admit_connection`.
    ///
    /// Returns the address the client dials and the fingerprint of the
    /// certificate the listener presents.
    fn start_test_remote_listener(should_admit_connection: bool) -> TestRemoteListener {
        start_test_remote_listener_with_dispatcher(spawn_test_admission_dispatcher(
            should_admit_connection,
        ))
    }

    /// [`start_test_remote_listener`], with the dispatcher that
    /// `dispatcher_events_sender` leads to.
    fn start_test_remote_listener_with_dispatcher(
        dispatcher_events_sender: Sender<RouterEvent>,
    ) -> TestRemoteListener {
        let (listener, tls_config, certificate_fingerprint) = bind_test_tls_listener();
        let remote_listen_address = listener
            .local_addr()
            .expect("read the bound address")
            .to_string();

        std::thread::spawn(move || {
            let (accepted_socket, _) = listener.accept().expect("the listener accepts the client");
            let admission_slot = enter_fresh_admission_window(&accepted_socket);
            serve_remote_connection(
                accepted_socket,
                &tls_config,
                &dispatcher_events_sender,
                admission_slot,
                build_test_counted_attempt(),
            );
        });

        TestRemoteListener {
            remote_listen_address,
            certificate_fingerprint,
            _program_directory: None,
        }
    }

    /// Serve every TLS connection on loopback with the real
    /// [`run_remote_accept_loop`] and the stand-in dispatcher
    /// [`spawn_test_admission_dispatcher`] starts for `should_admit_connection`.
    /// The program file the accept loop watches does not exist.
    fn start_test_remote_accept_loop(should_admit_connection: bool) -> TestRemoteListener {
        start_test_remote_accept_loop_with_dispatcher(spawn_test_admission_dispatcher(
            should_admit_connection,
        ))
    }

    /// Serve every TLS connection on loopback with the real
    /// [`run_remote_accept_loop`] and the dispatcher that reads what
    /// `dispatcher_events_sender` sends. The program file the accept loop
    /// watches does not exist.
    fn start_test_remote_accept_loop_with_dispatcher(
        dispatcher_events_sender: Sender<RouterEvent>,
    ) -> TestRemoteListener {
        let (listener, tls_config, certificate_fingerprint) = bind_test_tls_listener();
        let remote_listen_address = listener
            .local_addr()
            .expect("read the bound address")
            .to_string();
        let program_directory = build_test_runtime_directory();
        let executable_watch = Arc::new(ExecutableWatch::from_executable_path(
            program_directory.path().join("koshi-that-is-not-there"),
            "1.0.0",
        ));

        std::thread::spawn(move || {
            run_remote_accept_loop(
                &build_accepting_listener(listener),
                &tls_config,
                &dispatcher_events_sender,
                &executable_watch,
                &AdmissionLimits::new(),
            );
        });

        TestRemoteListener {
            remote_listen_address,
            certificate_fingerprint,
            _program_directory: Some(program_directory),
        }
    }

    /// The listener one test serves, and what a client needs to dial it.
    struct TestRemoteListener {
        /// The address the client dials.
        remote_listen_address: String,
        /// The fingerprint of the certificate the listener presents.
        certificate_fingerprint: String,
        /// The empty directory of the program path an accept loop watches,
        /// removed when the test drops this listener. `None` for a listener
        /// that serves one connection.
        _program_directory: Option<tempfile::TempDir>,
    }

    /// Dial `test_remote_listener`, expecting the certificate it presents,
    /// send `opening_frame`, and hand back the one frame it answers with.
    fn request_test_remote_listener(
        test_remote_listener: &TestRemoteListener,
        opening_frame: &RemoteClientFrame,
    ) -> RemoteServerFrame {
        remote_wire::open_remote_connection(
            std::slice::from_ref(&test_remote_listener.remote_listen_address),
            &test_remote_listener.certificate_fingerprint,
            opening_frame,
            REMOTE_DIAL_TIMEOUT_DURATION,
            None,
            None,
            || {},
        )
        .expect("the listener answers the opening frame")
        .opening_answer
    }

    /// A Hello naming the remote protocol versions `minimum_remote_version` to
    /// `maximum_remote_version`, the session protocol versions this build
    /// speaks, and the secret `connection_token_text`.
    fn build_remote_hello(
        minimum_remote_version: u32,
        maximum_remote_version: u32,
        connection_token_text: &str,
    ) -> RemoteClientFrame {
        RemoteClientFrame::Hello {
            minimum_remote_version,
            maximum_remote_version,
            minimum_protocol_version: MIN_PROTOCOL_VERSION,
            maximum_protocol_version: PROTOCOL_VERSION,
            connection_token: ConnectionToken::from_secret(connection_token_text),
        }
    }

    /// A `TransferHello` naming the remote protocol versions
    /// `minimum_remote_version` to `maximum_remote_version`, the session
    /// protocol versions this build speaks, and the ticket
    /// `transfer_ticket_text`.
    fn build_transfer_hello(
        minimum_remote_version: u32,
        maximum_remote_version: u32,
        transfer_ticket_text: &str,
    ) -> RemoteClientFrame {
        RemoteClientFrame::TransferHello {
            minimum_remote_version,
            maximum_remote_version,
            minimum_protocol_version: MIN_PROTOCOL_VERSION,
            maximum_protocol_version: PROTOCOL_VERSION,
            transfer_ticket: ConnectionToken::from_secret(transfer_ticket_text),
        }
    }

    /// A `ForwardHello` naming the remote protocol versions
    /// `minimum_remote_version` to `maximum_remote_version`, a credential of
    /// `forward_credential_text`, and no return.
    fn build_forward_hello(
        minimum_remote_version: u32,
        maximum_remote_version: u32,
        forward_credential_text: &str,
    ) -> RemoteClientFrame {
        RemoteClientFrame::ForwardHello {
            minimum_remote_version,
            maximum_remote_version,
            forward_credential: koshi_ipc::remote_wire::ForwardCredential::GrantSecret(
                ConnectionToken::from_secret(forward_credential_text),
            ),
            forward_return: None,
        }
    }

    /// A dispatcher that answers every admission question with
    /// `admission_refusal`, or one that is gone for `None`.
    fn spawn_refusing_test_dispatcher(
        admission_refusal: Option<AdmissionRefusal>,
    ) -> Sender<RouterEvent> {
        let (dispatcher_events_sender, dispatcher_events_receiver) = mpsc::channel::<RouterEvent>();
        let Some(admission_refusal) = admission_refusal else {
            return dispatcher_events_sender;
        };
        std::thread::spawn(move || {
            while let Ok(RouterEvent::Admission(admission_ask)) = dispatcher_events_receiver.recv()
            {
                match admission_ask {
                    AdmissionAsk::Admit {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(admission_refusal));
                    }
                    AdmissionAsk::AdmitTransfer {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(admission_refusal));
                    }
                    AdmissionAsk::AdmitForward {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(admission_refusal));
                    }
                    AdmissionAsk::AdmitFileService {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(admission_refusal));
                    }
                    _ => panic!("only an admission is asked for"),
                }
            }
        });
        dispatcher_events_sender
    }

    /// The four opening frames that ask for an admission: a Hello, a
    /// `TransferHello`, a `ForwardHello` and a `FileServiceHello`.
    fn build_admission_opening_frames() -> [RemoteClientFrame; 4] {
        [
            build_remote_hello(REMOTE_PROTOCOL_VERSION, REMOTE_PROTOCOL_VERSION, "secret"),
            build_transfer_hello(REMOTE_PROTOCOL_VERSION, REMOTE_PROTOCOL_VERSION, "ticket"),
            build_forward_hello(REMOTE_PROTOCOL_VERSION, REMOTE_PROTOCOL_VERSION, "secret"),
            RemoteClientFrame::FileServiceHello {
                minimum_remote_version: REMOTE_PROTOCOL_VERSION,
                maximum_remote_version: REMOTE_PROTOCOL_VERSION,
                connection_token: ConnectionToken::from_secret("secret"),
            },
        ]
    }

    /// Dial `test_remote_listener` with `opening_frame` and check that the
    /// connection is closed in its TLS handshake.
    fn assert_dial_is_dropped(
        test_remote_listener: &TestRemoteListener,
        opening_frame: &RemoteClientFrame,
    ) {
        let dropped_dial_error = remote_wire::open_remote_connection(
            std::slice::from_ref(&test_remote_listener.remote_listen_address),
            &test_remote_listener.certificate_fingerprint,
            opening_frame,
            REMOTE_DIAL_TIMEOUT_DURATION,
            None,
            None,
            || {},
        )
        .expect_err("the dial past the limit gets no answer");
        let IpcError::TlsHandshakeClosed { server_address } = dropped_dial_error else {
            panic!("the dial past the limit is closed in its handshake: {dropped_dial_error:?}");
        };
        assert_eq!(server_address, test_remote_listener.remote_listen_address);
    }

    #[test]
    fn verified_callers_that_are_refused_never_use_up_an_address_limit() {
        for (admission_refusal, message) in [
            (
                AdmissionRefusal::ConnectionLimitReached,
                CONNECTION_LIMIT_MESSAGE,
            ),
            (AdmissionRefusal::NotServed, CONNECTION_NOT_SERVED_MESSAGE),
            (
                AdmissionRefusal::RouterRestarting,
                ROUTER_RESTARTING_MESSAGE,
            ),
        ] {
            for opening_frame in &build_admission_opening_frames() {
                let refusing_listener = start_test_remote_accept_loop_with_dispatcher(
                    spawn_refusing_test_dispatcher(Some(admission_refusal)),
                );
                for dial_index in 1..=MAX_UNADMITTED_ATTEMPT_COUNT + 1 {
                    assert_eq!(
                        request_test_remote_listener(&refusing_listener, opening_frame),
                        RemoteServerFrame::Refused {
                            message: message.to_string(),
                            remote_protocol_version: None,
                            server_remote_protocol_versions: None,
                        },
                        "dial {dial_index} for {admission_refusal:?} with {opening_frame:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn callers_that_are_not_verified_use_up_an_address_limit() {
        for (admission_refusal, message, remote_protocol_version) in [
            (
                Some(AdmissionRefusal::NotAdmitted),
                REMOTE_REFUSED,
                Some(REMOTE_PROTOCOL_VERSION),
            ),
            (
                Some(AdmissionRefusal::NotChecked),
                CONNECTION_NOT_SERVED_MESSAGE,
                None,
            ),
            (None, CONNECTION_NOT_SERVED_MESSAGE, None),
        ] {
            for opening_frame in &build_admission_opening_frames() {
                let refusing_listener = start_test_remote_accept_loop_with_dispatcher(
                    spawn_refusing_test_dispatcher(admission_refusal),
                );
                for dial_index in 1..=MAX_UNADMITTED_ATTEMPT_COUNT {
                    assert_eq!(
                        request_test_remote_listener(&refusing_listener, opening_frame),
                        RemoteServerFrame::Refused {
                            message: message.to_string(),
                            remote_protocol_version,
                            server_remote_protocol_versions: None,
                        },
                        "dial {dial_index} for {admission_refusal:?} with {opening_frame:?}"
                    );
                }
                assert_dial_is_dropped(&refusing_listener, opening_frame);
            }
        }
    }

    #[test]
    fn every_opening_frame_gets_the_sentence_of_its_refusal() {
        let opening_frames = build_admission_opening_frames();
        for (admission_refusal, message, remote_protocol_version) in [
            (
                Some(AdmissionRefusal::NotAdmitted),
                REMOTE_REFUSED,
                Some(REMOTE_PROTOCOL_VERSION),
            ),
            (
                Some(AdmissionRefusal::ConnectionLimitReached),
                CONNECTION_LIMIT_MESSAGE,
                None,
            ),
            (
                Some(AdmissionRefusal::NotChecked),
                CONNECTION_NOT_SERVED_MESSAGE,
                None,
            ),
            (
                Some(AdmissionRefusal::NotServed),
                CONNECTION_NOT_SERVED_MESSAGE,
                None,
            ),
            (
                Some(AdmissionRefusal::RouterRestarting),
                ROUTER_RESTARTING_MESSAGE,
                None,
            ),
            (None, CONNECTION_NOT_SERVED_MESSAGE, None),
        ] {
            for opening_frame in &opening_frames {
                assert_eq!(
                    request_test_remote_listener(
                        &start_test_remote_listener_with_dispatcher(
                            spawn_refusing_test_dispatcher(admission_refusal),
                        ),
                        opening_frame,
                    ),
                    RemoteServerFrame::Refused {
                        message: message.to_string(),
                        remote_protocol_version,
                        server_remote_protocol_versions: None,
                    },
                    "{admission_refusal:?} for {opening_frame:?}"
                );
            }
        }
    }

    #[test]
    fn an_invite_presented_to_a_router_that_stops_can_be_used_again() {
        assert_eq!(
            request_test_remote_listener(
                &start_test_remote_listener_with_dispatcher(spawn_refusing_test_dispatcher(None)),
                &build_redeem_invite(REMOTE_PROTOCOL_VERSION, TEST_TOKEN_HASH, None),
            ),
            RemoteServerFrame::Refused {
                message: CONNECTION_NOT_SERVED_MESSAGE.to_string(),
                remote_protocol_version: None,
                server_remote_protocol_versions: None,
            }
        );
    }

    #[test]
    fn a_forward_hello_with_an_unknown_credential_gets_the_refusal_an_unknown_secret_gets() {
        let unknown_secret_answer = request_test_remote_listener(
            &start_test_remote_listener(false),
            &build_remote_hello(
                REMOTE_PROTOCOL_VERSION,
                REMOTE_PROTOCOL_VERSION,
                "unknownSecret",
            ),
        );

        let unknown_forward_answer = request_test_remote_listener(
            &start_test_remote_listener(false),
            &build_forward_hello(
                REMOTE_PROTOCOL_VERSION,
                REMOTE_PROTOCOL_VERSION,
                "unknownSecret",
            ),
        );

        assert_eq!(
            unknown_forward_answer,
            RemoteServerFrame::Refused {
                message: REMOTE_REFUSED.to_string(),
                remote_protocol_version: Some(REMOTE_PROTOCOL_VERSION),
                server_remote_protocol_versions: None,
            }
        );
        assert_eq!(
            serde_json::to_vec(&unknown_forward_answer).expect("the answer encodes"),
            serde_json::to_vec(&unknown_secret_answer).expect("the answer encodes"),
        );
    }

    #[test]
    fn a_return_taking_over_a_live_forward_connection_leaves_the_new_link_serving_streams() {
        use koshi_ipc::forward_stream::{
            ForwardConnectEnd, ForwardControlFrame, ForwardStreamEngine, ForwardStreamRole,
        };
        use koshi_ipc::remote_tokens::hash_connection_token;
        use koshi_ipc::remote_wire::{ForwardReturn, StreamResumeCount};

        let echo_listener = TcpListener::bind("127.0.0.1:0").expect("bind the echo listener");
        let echo_port = echo_listener
            .local_addr()
            .expect("read the echo address")
            .port();
        let tcp_connect_end = ForwardConnectEnd::Tcp {
            host: "127.0.0.1".to_string(),
            port: echo_port,
        };

        let (listener, tls_config, certificate_fingerprint) = bind_test_tls_listener();
        let remote_listen_address = listener
            .local_addr()
            .expect("read the bound address")
            .to_string();
        let (dispatcher_events_sender, dispatcher_events_receiver) = mpsc::channel::<RouterEvent>();
        let (ended_sender, ended_receiver) = mpsc::channel::<u64>();
        std::thread::spawn(move || {
            let mut live_forward: Option<(ForwardStreamEngine, String, TcpStream)> = None;
            let mut next_connection_id = 1u64;
            while let Ok(RouterEvent::Admission(admission_ask)) = dispatcher_events_receiver.recv()
            {
                match admission_ask {
                    AdmissionAsk::StartSession { start_waiter, .. } => {
                        let _ = start_waiter.send(Err(LocateRefusal::ConnectionDropped));
                    }
                    AdmissionAsk::CheckSecret {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(false);
                    }
                    AdmissionAsk::StartRequest {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(LocateRefusal::ConnectionDropped));
                    }
                    AdmissionAsk::StartInviteCollect { response_sender } => {
                        let _ = response_sender.send(Err(CollectRefusal::NoInvite));
                    }
                    AdmissionAsk::CollectInvite {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(CollectRefusal::NoInvite));
                    }
                    AdmissionAsk::RedeemInvite {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(InviteRefusal::UnknownCode));
                    }
                    AdmissionAsk::AdmitFileService {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(AdmissionRefusal::NotAdmitted));
                    }
                    AdmissionAsk::AdmitForward {
                        forward_return,
                        remote_connection_stream,
                        response_sender,
                        ..
                    } => {
                        let admission = match forward_return {
                            None => {
                                let forward_engine = ForwardStreamEngine::try_new(
                                    ForwardStreamRole::Router,
                                    crate::forward_service::connect_forward_end,
                                )
                                .expect("the engine wake sockets create");
                                let claimed_link_generation = forward_engine
                                    .claim_link_generation()
                                    .expect("the fresh engine claims a generation");
                                let forward_resume_token = ConnectionToken::generate();
                                let current_resume_token_hash =
                                    hash_connection_token(&forward_resume_token);
                                live_forward = Some((
                                    forward_engine.clone(),
                                    current_resume_token_hash.clone(),
                                    remote_connection_stream,
                                ));
                                Some(ForwardAdmission {
                                    remote_connection_id: next_connection_id,
                                    current_resume_token_hash,
                                    forward_resume_token,
                                    forward_engine,
                                    claimed_link_generation,
                                    has_matching_resume_entry: false,
                                    grant_token_hash: "grant".to_string(),
                                    has_whole_machine_grant: true,
                                })
                            }
                            Some(forward_return) => {
                                let presented_hash =
                                    hash_connection_token(&forward_return.forward_resume_token);
                                let is_live_matching = live_forward.as_ref().is_some_and(
                                    |(_, current_resume_token_hash, _)| {
                                        koshi_ipc::remote_tokens::is_token_hash_matching(
                                            current_resume_token_hash,
                                            &presented_hash,
                                        )
                                    },
                                );
                                if is_live_matching {
                                    let (forward_engine, _, _previous_stream) =
                                        live_forward.take().expect("the live forward stands");
                                    let forward_resume_token = ConnectionToken::generate();
                                    let current_resume_token_hash =
                                        hash_connection_token(&forward_resume_token);
                                    live_forward = Some((
                                        forward_engine.clone(),
                                        current_resume_token_hash.clone(),
                                        remote_connection_stream,
                                    ));
                                    let claimed_link_generation = forward_engine
                                        .claim_link_generation()
                                        .expect("the taken engine claims a generation");
                                    Some(ForwardAdmission {
                                        remote_connection_id: next_connection_id,
                                        current_resume_token_hash,
                                        forward_resume_token,
                                        forward_engine,
                                        claimed_link_generation,
                                        has_matching_resume_entry: true,
                                        grant_token_hash: "grant".to_string(),
                                        has_whole_machine_grant: true,
                                    })
                                } else {
                                    None
                                }
                            }
                        };
                        let _ = response_sender.send(match admission {
                            Some(forward_admission) => Ok(forward_admission),
                            None => Err(AdmissionRefusal::NotAdmitted),
                        });
                        next_connection_id += 1;
                    }
                    AdmissionAsk::RegisterForward {
                        ask,
                        response_sender,
                        ..
                    } => {
                        let koshi_ipc::forward_stream::ForwardControlAskRequest::Register {
                            listen_end,
                            ..
                        } = ask
                        else {
                            panic!("a register forward ask carries a register request");
                        };
                        let _ = response_sender.send(
                            koshi_ipc::forward_stream::ForwardControlAnswer::Registered {
                                forward_id: 1,
                                bound_listen_end: listen_end,
                            },
                        );
                    }
                    AdmissionAsk::ListForwards {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(
                            koshi_ipc::forward_stream::ForwardControlAnswer::Listed(Vec::new()),
                        );
                    }
                    AdmissionAsk::CloseForward {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(
                            koshi_ipc::forward_stream::ForwardControlAnswer::Closed(Vec::new()),
                        );
                    }
                    AdmissionAsk::ForwardConnectionEnded {
                        remote_connection_id,
                        ..
                    } => {
                        let _ = ended_sender.send(remote_connection_id);
                    }
                    AdmissionAsk::Admit {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(AdmissionRefusal::NotAdmitted));
                    }
                    AdmissionAsk::AdmitTransfer {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(AdmissionRefusal::NotAdmitted));
                    }
                    AdmissionAsk::ListRows {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(build_empty_session_listing());
                    }
                    AdmissionAsk::Locate {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(LocateRefusal::ConnectionDropped));
                    }
                    AdmissionAsk::RemoveConnection { .. } => {}
                }
            }
        });
        let program_directory = build_test_runtime_directory();
        let executable_watch = Arc::new(ExecutableWatch::from_executable_path(
            program_directory.path().join("koshi-that-is-not-there"),
            "1.0.0",
        ));
        std::thread::spawn(move || {
            run_remote_accept_loop(
                &build_accepting_listener(listener),
                &tls_config,
                &dispatcher_events_sender,
                &executable_watch,
                &AdmissionLimits::new(),
            );
        });

        let remote_wire::OpenedRemoteConnection {
            frame_reader: mut first_reader,
            frame_writer: mut first_writer,
            opening_answer: first_answer,
            ..
        } = remote_wire::open_remote_connection(
            std::slice::from_ref(&remote_listen_address),
            &certificate_fingerprint,
            &build_forward_hello(
                REMOTE_PROTOCOL_VERSION,
                REMOTE_PROTOCOL_VERSION,
                "testSecret",
            ),
            REMOTE_DIAL_TIMEOUT_DURATION,
            None,
            None,
            || {},
        )
        .expect("the first forward connection dials");
        let first_resume_token = match first_answer {
            RemoteServerFrame::ForwardAdmitted {
                forward_resume_token,
                ..
            } => forward_resume_token,
            other_answer => panic!("want ForwardAdmitted, got {other_answer:?}"),
        };
        let registered_listen_end = koshi_ipc::forward_stream::ForwardListenEnd::Tcp {
            bind_address: None,
            port: 0,
        };
        first_writer
            .send(&ForwardControlFrame::RegisterForward {
                registration_id: 1,
                direction: koshi_ipc::forward_stream::ForwardDirection::ViewerListen,
                listen_end: registered_listen_end.clone(),
                connect_end: tcp_connect_end,
            })
            .expect("the register ask goes out");
        first_reader.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
        assert_eq!(
            first_reader
                .recv::<ForwardControlFrame>()
                .expect("the forward registers"),
            ForwardControlFrame::ForwardRegistered {
                registration_id: 1,
                forward_id: 1,
                bound_listen_end: registered_listen_end,
            }
        );
        first_writer
            .send(&ForwardControlFrame::OpenStream {
                stream_id: 1,
                forward_id: 1,
            })
            .expect("the first open goes out");
        assert_eq!(
            first_reader
                .recv::<ForwardControlFrame>()
                .expect("the first stream opens"),
            ForwardControlFrame::StreamOpened { stream_id: 1 }
        );

        let return_hello = RemoteClientFrame::ForwardHello {
            minimum_remote_version: REMOTE_PROTOCOL_VERSION,
            maximum_remote_version: REMOTE_PROTOCOL_VERSION,
            forward_credential: koshi_ipc::remote_wire::ForwardCredential::GrantSecret(
                ConnectionToken::from_secret("testSecret"),
            ),
            forward_return: Some(ForwardReturn {
                forward_resume_token: first_resume_token,
                stream_resume: koshi_ipc::remote_wire::StreamResume {
                    stream_resume_counts: vec![StreamResumeCount {
                        stream_id: 1,
                        written_byte_count: 0,
                        received_byte_count: 0,
                        is_open: true,
                    }],
                    highest_seen_peer_stream_id: 0,
                },
            }),
        };
        let remote_wire::OpenedRemoteConnection {
            frame_reader: mut second_reader,
            frame_writer: mut second_writer,
            opening_answer: second_answer,
            ..
        } = remote_wire::open_remote_connection(
            std::slice::from_ref(&remote_listen_address),
            &certificate_fingerprint,
            &return_hello,
            REMOTE_DIAL_TIMEOUT_DURATION,
            None,
            None,
            || {},
        )
        .expect("the return dials");
        assert!(
            matches!(second_answer, RemoteServerFrame::ForwardAdmitted { .. }),
            "want ForwardAdmitted, got {second_answer:?}"
        );

        let ended_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let ended_connection_id = ended_receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("the first serve thread reports its end");
            if ended_connection_id == 1 {
                break;
            }
            assert!(
                Instant::now() < ended_deadline,
                "the first serve thread never reported its end"
            );
        }

        second_writer
            .send(&ForwardControlFrame::OpenStream {
                stream_id: 3,
                forward_id: 1,
            })
            .expect("the second open goes out on the returned link");
        second_reader.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
        assert_eq!(
            second_reader
                .recv::<ForwardControlFrame>()
                .expect("the returned link opens the second stream"),
            ForwardControlFrame::StreamOpened { stream_id: 3 }
        );
    }

    #[test]
    fn a_forward_hello_speaking_no_remote_protocol_version_this_build_speaks_is_told_both_ranges() {
        let response_frame = request_test_remote_listener(
            &start_test_remote_listener(false),
            &build_forward_hello(
                REMOTE_PROTOCOL_VERSION - 1,
                REMOTE_PROTOCOL_VERSION - 1,
                "neverReadSecret",
            ),
        );

        assert_eq!(
            response_frame,
            RemoteServerFrame::Refused {
                message: format_version_refusal(
                    REMOTE_PROTOCOL_VERSION - 1,
                    REMOTE_PROTOCOL_VERSION - 1,
                ),
                remote_protocol_version: None,
                server_remote_protocol_versions: Some((
                    MIN_REMOTE_PROTOCOL_VERSION,
                    REMOTE_PROTOCOL_VERSION,
                )),
            }
        );
    }

    #[test]
    fn a_ticket_no_attach_holds_gets_the_refusal_an_unknown_secret_gets() {
        let unknown_secret_answer = request_test_remote_listener(
            &start_test_remote_listener(false),
            &build_remote_hello(
                REMOTE_PROTOCOL_VERSION,
                REMOTE_PROTOCOL_VERSION,
                "unknownSecret",
            ),
        );

        let unknown_ticket_answer = request_test_remote_listener(
            &start_test_remote_listener(false),
            &build_transfer_hello(
                REMOTE_PROTOCOL_VERSION,
                REMOTE_PROTOCOL_VERSION,
                "unknownTicket",
            ),
        );

        assert_eq!(
            unknown_ticket_answer,
            RemoteServerFrame::Refused {
                message: REMOTE_REFUSED.to_string(),
                remote_protocol_version: Some(REMOTE_PROTOCOL_VERSION),
                server_remote_protocol_versions: None,
            }
        );
        assert_eq!(
            serde_json::to_vec(&unknown_ticket_answer).expect("the answer encodes"),
            serde_json::to_vec(&unknown_secret_answer).expect("the answer encodes"),
        );
    }

    #[test]
    fn a_transfer_hello_speaking_no_remote_protocol_version_this_build_speaks_is_told_both_ranges()
    {
        let response_frame = request_test_remote_listener(
            &start_test_remote_listener(true),
            &build_transfer_hello(
                REMOTE_PROTOCOL_VERSION + 1,
                REMOTE_PROTOCOL_VERSION + 2,
                "neverReadTicket",
            ),
        );

        assert_eq!(
            response_frame,
            RemoteServerFrame::Refused {
                message: format_version_refusal(
                    REMOTE_PROTOCOL_VERSION + 1,
                    REMOTE_PROTOCOL_VERSION + 2,
                ),
                remote_protocol_version: None,
                server_remote_protocol_versions: Some((
                    MIN_REMOTE_PROTOCOL_VERSION,
                    REMOTE_PROTOCOL_VERSION,
                )),
            }
        );
    }

    #[test]
    fn a_caller_speaking_no_remote_protocol_version_this_build_speaks_is_told_both_ranges() {
        // This dispatcher refuses every secret, and the answer still names the
        // ranges: the version is checked before the secret.
        let test_remote_listener = start_test_remote_listener(false);

        let response_frame = request_test_remote_listener(
            &test_remote_listener,
            &build_remote_hello(
                REMOTE_PROTOCOL_VERSION + 1,
                REMOTE_PROTOCOL_VERSION + 2,
                "neverReadSecret",
            ),
        );

        assert_eq!(
            response_frame,
            RemoteServerFrame::Refused {
                message: format_version_refusal(
                    REMOTE_PROTOCOL_VERSION + 1,
                    REMOTE_PROTOCOL_VERSION + 2,
                ),
                remote_protocol_version: None,
                server_remote_protocol_versions: Some((
                    MIN_REMOTE_PROTOCOL_VERSION,
                    REMOTE_PROTOCOL_VERSION,
                )),
            }
        );
    }

    #[test]
    fn a_caller_opening_with_the_hello_of_koshi_0_4_0_is_told_both_ranges() {
        // This dispatcher admits every secret, and the answer is still the
        // version refusal: no secret is read from that Hello.
        let test_remote_listener = start_test_remote_listener(true);
        let tls::ReachedTlsStream {
            mut tls_reader,
            mut tls_writer,
            ..
        } = tls::connect_first_tls_stream(
            std::slice::from_ref(&test_remote_listener.remote_listen_address),
            &test_remote_listener.certificate_fingerprint,
            REMOTE_DIAL_TIMEOUT_DURATION,
        )
        .expect("the listener finishes the TLS handshake");

        tls_writer
            .write_all(&build_remote_client_frame_bytes(
                &build_previous_release_remote_hello_json(),
            ))
            .expect("the Hello is written");
        let mut answer_frame_bytes = vec![0u8; 4];
        tls_reader
            .read_exact(&mut answer_frame_bytes)
            .expect("the listener answers with a length");
        let payload_byte_count =
            u32::from_be_bytes(answer_frame_bytes[..4].try_into().expect("a 4-byte length"))
                as usize;
        answer_frame_bytes.resize(4 + payload_byte_count, 0);
        tls_reader
            .read_exact(&mut answer_frame_bytes[4..])
            .expect("the listener answers with a whole frame");

        assert_eq!(
            parse_remote_server_frames(&answer_frame_bytes),
            vec![RemoteServerFrame::Refused {
                message:
                    "this server speaks remote protocol versions 4 to 4 and your koshi speaks \
                          1 to 1. Install the same koshi version on both machines."
                        .to_string(),
                remote_protocol_version: None,
                server_remote_protocol_versions: Some((
                    MIN_REMOTE_PROTOCOL_VERSION,
                    REMOTE_PROTOCOL_VERSION,
                )),
            }]
        );
    }

    #[test]
    fn a_secret_the_dispatcher_refuses_reads_as_the_sentence_and_the_settled_version() {
        let test_remote_listener = start_test_remote_listener(false);

        let response_frame = request_test_remote_listener(
            &test_remote_listener,
            &build_remote_hello(
                MIN_REMOTE_PROTOCOL_VERSION,
                REMOTE_PROTOCOL_VERSION,
                "wrongSecret",
            ),
        );

        assert_eq!(
            response_frame,
            RemoteServerFrame::Refused {
                message: REMOTE_REFUSED.to_string(),
                remote_protocol_version: Some(REMOTE_PROTOCOL_VERSION),
                server_remote_protocol_versions: None,
            }
        );
    }

    #[test]
    fn an_opening_frame_that_is_not_a_hello_is_refused_with_no_secret_presented() {
        // This dispatcher admits every secret; a List arriving first is still
        // refused.
        let test_remote_listener = start_test_remote_listener(true);

        let response_frame =
            request_test_remote_listener(&test_remote_listener, &RemoteClientFrame::List);

        assert_eq!(
            response_frame,
            RemoteServerFrame::Refused {
                message: REMOTE_REFUSED.to_string(),
                remote_protocol_version: None,
                server_remote_protocol_versions: None,
            }
        );
    }

    #[test]
    fn admitted_callers_from_one_address_never_use_up_its_limit() {
        let test_remote_listener = start_test_remote_accept_loop(true);

        for dial_index in 1..=2 * MAX_UNADMITTED_ATTEMPT_COUNT {
            let response_frame = request_test_remote_listener(
                &test_remote_listener,
                &build_remote_hello(
                    MIN_REMOTE_PROTOCOL_VERSION,
                    REMOTE_PROTOCOL_VERSION,
                    "testSecret",
                ),
            );
            assert_eq!(
                response_frame,
                RemoteServerFrame::Welcome {
                    remote_protocol_version: REMOTE_PROTOCOL_VERSION,
                    access_term: None,
                },
                "dial {dial_index} is welcomed"
            );
        }
    }

    #[test]
    fn the_accept_loop_asks_to_admit_a_socket_with_tcp_nodelay_set() {
        let (listener, tls_config, certificate_fingerprint) = bind_test_tls_listener();
        let remote_listen_address = listener
            .local_addr()
            .expect("read the bound address")
            .to_string();
        let program_directory = build_test_runtime_directory();
        let executable_watch = Arc::new(ExecutableWatch::from_executable_path(
            program_directory.path().join("koshi-that-is-not-there"),
            "1.0.0",
        ));
        let (dispatcher_events_sender, dispatcher_events_receiver) = mpsc::channel::<RouterEvent>();
        std::thread::spawn(move || {
            run_remote_accept_loop(
                &build_accepting_listener(listener),
                &tls_config,
                &dispatcher_events_sender,
                &executable_watch,
                &AdmissionLimits::new(),
            );
        });
        let client_thread = std::thread::spawn(move || {
            remote_wire::open_remote_connection(
                std::slice::from_ref(&remote_listen_address),
                &certificate_fingerprint,
                &build_remote_hello(
                    MIN_REMOTE_PROTOCOL_VERSION,
                    REMOTE_PROTOCOL_VERSION,
                    "testSecret",
                ),
                REMOTE_DIAL_TIMEOUT_DURATION,
                None,
                None,
                || {},
            )
        });

        let Ok(RouterEvent::Admission(AdmissionAsk::Admit {
            remote_connection_stream,
            response_sender,
            ..
        })) = dispatcher_events_receiver.recv_timeout(REMOTE_DIAL_TIMEOUT_DURATION)
        else {
            panic!("the dispatcher was not asked to admit the caller");
        };

        assert!(remote_connection_stream
            .nodelay()
            .expect("read TCP_NODELAY"));
        let _ = response_sender.send(Err(AdmissionRefusal::NotAdmitted));
        let _ = client_thread.join();
    }

    /// The hash text a device sends for a lasting secret.
    const TEST_TOKEN_HASH: &str =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// The use of an invite by `laptop` naming the remote protocol version
    /// `remote_protocol_version` only, with the hashes `granted_token_hash` and
    /// `previous_token_hash`.
    fn build_redeem_invite(
        remote_protocol_version: u32,
        granted_token_hash: &str,
        previous_token_hash: Option<&str>,
    ) -> RemoteClientFrame {
        RemoteClientFrame::RedeemInvite {
            minimum_remote_version: remote_protocol_version,
            maximum_remote_version: remote_protocol_version,
            invite_secret: ConnectionToken::from_secret("inviteSecret"),
            device_name: "laptop".to_string(),
            granted_token_hash: granted_token_hash.to_string(),
            previous_token_hash: previous_token_hash.map(str::to_string),
        }
    }

    #[test]
    fn a_redeemed_invite_is_answered_with_the_settled_version_and_the_connection_closes() {
        let test_remote_listener = start_test_remote_listener(true);

        let mut redeem_connection = remote_wire::open_remote_connection(
            std::slice::from_ref(&test_remote_listener.remote_listen_address),
            &test_remote_listener.certificate_fingerprint,
            &build_redeem_invite(REMOTE_PROTOCOL_VERSION, TEST_TOKEN_HASH, None),
            REMOTE_DIAL_TIMEOUT_DURATION,
            None,
            None,
            || {},
        )
        .expect("the listener answers the opening frame");

        assert_eq!(
            redeem_connection.opening_answer,
            RemoteServerFrame::InviteRedeemed {
                remote_protocol_version: REMOTE_PROTOCOL_VERSION,
            }
        );
        redeem_connection
            .frame_reader
            .recv::<RemoteServerFrame>()
            .expect_err("the connection closes after the answer");
    }

    #[test]
    fn a_refused_invite_is_answered_with_the_reason_the_dispatcher_gives() {
        assert_eq!(
            request_test_remote_listener(
                &start_test_remote_listener(false),
                &build_redeem_invite(
                    REMOTE_PROTOCOL_VERSION,
                    TEST_TOKEN_HASH,
                    Some(TEST_TOKEN_HASH)
                ),
            ),
            RemoteServerFrame::InviteRefused {
                invite_refusal: InviteRefusal::UnknownCode,
            }
        );
    }

    #[test]
    fn an_invite_use_with_a_hash_that_is_no_hash_gets_the_refusal_an_unknown_secret_gets() {
        // This dispatcher grants every invite use it is asked about.
        let upper_case_token_hash = TEST_TOKEN_HASH.to_uppercase();
        for redeem_invite_frame in [
            build_redeem_invite(REMOTE_PROTOCOL_VERSION, "ab12", None),
            build_redeem_invite(REMOTE_PROTOCOL_VERSION, &upper_case_token_hash, None),
            build_redeem_invite(REMOTE_PROTOCOL_VERSION, TEST_TOKEN_HASH, Some("")),
        ] {
            assert_eq!(
                request_test_remote_listener(
                    &start_test_remote_listener(true),
                    &redeem_invite_frame
                ),
                RemoteServerFrame::Refused {
                    message: REMOTE_REFUSED.to_string(),
                    remote_protocol_version: Some(REMOTE_PROTOCOL_VERSION),
                    server_remote_protocol_versions: None,
                },
                "{redeem_invite_frame:?}"
            );
        }
    }

    #[test]
    fn an_invite_use_speaking_no_remote_protocol_version_this_build_speaks_is_told_both_ranges() {
        assert_eq!(
            request_test_remote_listener(
                &start_test_remote_listener(true),
                &build_redeem_invite(REMOTE_PROTOCOL_VERSION + 1, TEST_TOKEN_HASH, None),
            ),
            RemoteServerFrame::Refused {
                message: format_version_refusal(
                    REMOTE_PROTOCOL_VERSION + 1,
                    REMOTE_PROTOCOL_VERSION + 1,
                ),
                remote_protocol_version: None,
                server_remote_protocol_versions: Some((
                    MIN_REMOTE_PROTOCOL_VERSION,
                    REMOTE_PROTOCOL_VERSION,
                )),
            }
        );
    }

    #[test]
    fn the_dispatcher_is_asked_with_every_field_the_device_sent() {
        let (listener, tls_config, certificate_fingerprint) = bind_test_tls_listener();
        let test_remote_listener = TestRemoteListener {
            remote_listen_address: listener
                .local_addr()
                .expect("read the bound address")
                .to_string(),
            certificate_fingerprint,
            _program_directory: None,
        };
        let (dispatcher_events_sender, dispatcher_events_receiver) = mpsc::channel::<RouterEvent>();
        std::thread::spawn(move || {
            let (accepted_socket, _) = listener.accept().expect("the listener accepts the client");
            let admission_slot = enter_fresh_admission_window(&accepted_socket);
            serve_remote_connection(
                accepted_socket,
                &tls_config,
                &dispatcher_events_sender,
                admission_slot,
                build_test_counted_attempt(),
            );
        });
        let previous_token_hash = "f".repeat(64);
        let redeem_invite_frame = build_redeem_invite(
            REMOTE_PROTOCOL_VERSION,
            TEST_TOKEN_HASH,
            Some(&previous_token_hash),
        );
        let client_thread = std::thread::spawn(move || {
            request_test_remote_listener(&test_remote_listener, &redeem_invite_frame)
        });

        let Ok(RouterEvent::Admission(AdmissionAsk::RedeemInvite {
            redeem_request,
            response_sender,
        })) = dispatcher_events_receiver.recv_timeout(REMOTE_DIAL_TIMEOUT_DURATION)
        else {
            panic!("the dispatcher was not asked to turn the invite into a grant");
        };

        assert_eq!(
            redeem_request,
            InviteRedeemRequest {
                invite_secret: ConnectionToken::from_secret("inviteSecret"),
                device_name: "laptop".to_string(),
                granted_token_hash: TEST_TOKEN_HASH.to_string(),
                previous_token_hash: Some(previous_token_hash),
            }
        );
        let used_by_other_device = InviteRefusal::UsedByOtherDevice {
            device_name: "phone".to_string(),
        };
        let _ = response_sender.send(Err(used_by_other_device.clone()));
        assert_eq!(
            client_thread.join().expect("the client ends"),
            RemoteServerFrame::InviteRefused {
                invite_refusal: used_by_other_device,
            }
        );
    }

    #[test]
    fn redeemed_invites_never_use_up_an_address_limit_and_refused_ones_do() {
        let redeem_invite_frame =
            build_redeem_invite(REMOTE_PROTOCOL_VERSION, TEST_TOKEN_HASH, None);
        let granting_listener = start_test_remote_accept_loop(true);
        for dial_index in 1..=2 * MAX_UNADMITTED_ATTEMPT_COUNT {
            assert_eq!(
                request_test_remote_listener(&granting_listener, &redeem_invite_frame),
                RemoteServerFrame::InviteRedeemed {
                    remote_protocol_version: REMOTE_PROTOCOL_VERSION,
                },
                "dial {dial_index} is answered"
            );
        }

        let refusing_listener = start_test_remote_accept_loop(false);
        for dial_index in 1..=MAX_UNADMITTED_ATTEMPT_COUNT {
            assert_eq!(
                request_test_remote_listener(&refusing_listener, &redeem_invite_frame),
                RemoteServerFrame::InviteRefused {
                    invite_refusal: InviteRefusal::UnknownCode,
                },
                "dial {dial_index} is answered"
            );
        }
        assert_dial_is_dropped(&refusing_listener, &redeem_invite_frame);
    }

    /// The collect of an invite naming the remote protocol version
    /// `remote_protocol_version` only, with the hash `previous_token_hash`.
    fn build_collect_invite(
        remote_protocol_version: u32,
        previous_token_hash: Option<&str>,
    ) -> RemoteClientFrame {
        RemoteClientFrame::CollectInvite {
            minimum_remote_version: remote_protocol_version,
            maximum_remote_version: remote_protocol_version,
            previous_token_hash: previous_token_hash.map(str::to_string),
        }
    }

    #[test]
    fn a_collect_with_no_invite_for_a_tailscale_device_gets_no_invite_and_the_connection_closes() {
        for previous_token_hash in [None, Some(TEST_TOKEN_HASH)] {
            let test_remote_listener = start_test_remote_listener(true);
            let mut collect_connection = remote_wire::open_remote_connection(
                std::slice::from_ref(&test_remote_listener.remote_listen_address),
                &test_remote_listener.certificate_fingerprint,
                &build_collect_invite(REMOTE_PROTOCOL_VERSION, previous_token_hash),
                REMOTE_DIAL_TIMEOUT_DURATION,
                None,
                None,
                || {},
            )
            .expect("the listener answers the opening frame");

            assert_eq!(
                collect_connection.opening_answer,
                RemoteServerFrame::CollectRefused {
                    collect_refusal: CollectRefusal::NoInvite,
                }
            );
            collect_connection
                .frame_reader
                .recv::<RemoteServerFrame>()
                .expect_err("the connection closes after the answer");
        }
    }

    #[test]
    fn a_collect_with_a_hash_that_is_no_hash_gets_the_refusal_an_unknown_secret_gets() {
        for previous_token_hash in ["", "ab12", &TEST_TOKEN_HASH.to_uppercase()] {
            assert_eq!(
                request_test_remote_listener(
                    &start_test_remote_listener(true),
                    &build_collect_invite(REMOTE_PROTOCOL_VERSION, Some(previous_token_hash)),
                ),
                RemoteServerFrame::Refused {
                    message: REMOTE_REFUSED.to_string(),
                    remote_protocol_version: Some(REMOTE_PROTOCOL_VERSION),
                    server_remote_protocol_versions: None,
                },
                "{previous_token_hash:?}"
            );
        }
    }

    #[test]
    fn a_collect_speaking_no_remote_protocol_version_this_build_speaks_is_told_both_ranges() {
        assert_eq!(
            request_test_remote_listener(
                &start_test_remote_listener(true),
                &build_collect_invite(REMOTE_PROTOCOL_VERSION + 1, None),
            ),
            RemoteServerFrame::Refused {
                message: format_version_refusal(
                    REMOTE_PROTOCOL_VERSION + 1,
                    REMOTE_PROTOCOL_VERSION + 1,
                ),
                remote_protocol_version: None,
                server_remote_protocol_versions: Some((
                    MIN_REMOTE_PROTOCOL_VERSION,
                    REMOTE_PROTOCOL_VERSION,
                )),
            }
        );
    }

    #[test]
    fn refused_collects_use_up_their_address_limit() {
        let test_remote_listener = start_test_remote_accept_loop(true);
        let collect_invite_frame = build_collect_invite(REMOTE_PROTOCOL_VERSION, None);
        for dial_index in 1..=MAX_UNADMITTED_ATTEMPT_COUNT {
            assert_eq!(
                request_test_remote_listener(&test_remote_listener, &collect_invite_frame),
                RemoteServerFrame::CollectRefused {
                    collect_refusal: CollectRefusal::NoInvite,
                },
                "dial {dial_index} is answered"
            );
        }
        assert_dial_is_dropped(&test_remote_listener, &collect_invite_frame);
    }

    #[test]
    fn callers_refused_admission_use_up_their_address_limit() {
        let test_remote_listener = start_test_remote_accept_loop(false);
        let wrong_secret_hello = build_remote_hello(
            MIN_REMOTE_PROTOCOL_VERSION,
            REMOTE_PROTOCOL_VERSION,
            "wrongSecret",
        );
        for _ in 1..=MAX_UNADMITTED_ATTEMPT_COUNT {
            assert_eq!(
                request_test_remote_listener(&test_remote_listener, &wrong_secret_hello),
                RemoteServerFrame::Refused {
                    message: REMOTE_REFUSED.to_string(),
                    remote_protocol_version: Some(REMOTE_PROTOCOL_VERSION),
                    server_remote_protocol_versions: None,
                }
            );
        }

        let dropped_dial = remote_wire::open_remote_connection(
            std::slice::from_ref(&test_remote_listener.remote_listen_address),
            &test_remote_listener.certificate_fingerprint,
            &wrong_secret_hello,
            REMOTE_DIAL_TIMEOUT_DURATION,
            None,
            None,
            || {},
        );

        let server_address = match dropped_dial {
            Err(IpcError::TlsHandshakeClosed { server_address }) => server_address,
            Err(dial_error) => panic!(
                "the dial past the limit is closed before its TLS handshake finishes, \
                 not refused with: {dial_error:?}"
            ),
            Ok(opened_connection) => panic!(
                "the dial past the limit is closed before its TLS handshake finishes, \
                 not answered with {:?}",
                opened_connection.opening_answer
            ),
        };
        assert_eq!(server_address, test_remote_listener.remote_listen_address);
    }

    /// A Hello of a koshi that speaks only remote protocol version 1.
    fn build_old_release_hello() -> RemoteClientFrame {
        build_remote_hello(1, 1, "unknownSecret")
    }

    /// Dial with a version range this build does not speak, and check that the
    /// answer is the refusal that names both ranges.
    fn request_version_refusal(test_remote_listener: &TestRemoteListener) {
        assert_eq!(
            request_test_remote_listener(test_remote_listener, &build_old_release_hello()),
            RemoteServerFrame::Refused {
                message: format_version_refusal(1, 1),
                remote_protocol_version: None,
                server_remote_protocol_versions: Some((
                    MIN_REMOTE_PROTOCOL_VERSION,
                    REMOTE_PROTOCOL_VERSION,
                )),
            }
        );
    }

    #[test]
    fn a_good_secret_is_welcomed_after_sixty_version_refusals_and_the_next_one_drops_the_address() {
        let test_remote_listener = start_test_remote_accept_loop(true);
        let good_hello = build_remote_hello(
            MIN_REMOTE_PROTOCOL_VERSION,
            REMOTE_PROTOCOL_VERSION,
            "testSecret",
        );
        for _ in 1..=MAX_VERSION_REFUSAL_COUNT {
            request_version_refusal(&test_remote_listener);
        }
        assert_eq!(
            request_test_remote_listener(&test_remote_listener, &good_hello),
            RemoteServerFrame::Welcome {
                remote_protocol_version: REMOTE_PROTOCOL_VERSION,
                access_term: None,
            }
        );

        request_version_refusal(&test_remote_listener);

        assert_dial_is_dropped(&test_remote_listener, &good_hello);
    }

    #[test]
    fn a_terminal_of_an_older_version_with_a_good_secret_never_drops_its_address() {
        let test_remote_listener = start_test_remote_accept_loop(true);
        let older_version = MIN_REMOTE_PROTOCOL_VERSION - 1;
        let older_hello = build_remote_hello(older_version, older_version, "testSecret");
        let good_hello = build_remote_hello(
            MIN_REMOTE_PROTOCOL_VERSION,
            REMOTE_PROTOCOL_VERSION,
            "testSecret",
        );

        for _ in 1..=3 * MAX_VERSION_REFUSAL_COUNT {
            assert_eq!(
                request_test_remote_listener(&test_remote_listener, &older_hello),
                RemoteServerFrame::Refused {
                    message: format_version_refusal(older_version, older_version),
                    remote_protocol_version: None,
                    server_remote_protocol_versions: Some((
                        MIN_REMOTE_PROTOCOL_VERSION,
                        REMOTE_PROTOCOL_VERSION,
                    )),
                }
            );
        }

        assert_eq!(
            request_test_remote_listener(&test_remote_listener, &good_hello),
            RemoteServerFrame::Welcome {
                remote_protocol_version: REMOTE_PROTOCOL_VERSION,
                access_term: None,
            }
        );
    }

    #[test]
    fn a_terminal_of_an_older_version_with_a_wrong_secret_counts_as_a_version_refusal() {
        let test_remote_listener = start_test_remote_accept_loop(false);
        let older_version = MIN_REMOTE_PROTOCOL_VERSION - 1;
        let older_hello = build_remote_hello(older_version, older_version, "wrongSecret");

        for _ in 1..=MAX_VERSION_REFUSAL_COUNT + 1 {
            assert_eq!(
                request_test_remote_listener(&test_remote_listener, &older_hello),
                RemoteServerFrame::Refused {
                    message: format_version_refusal(older_version, older_version),
                    remote_protocol_version: None,
                    server_remote_protocol_versions: Some((
                        MIN_REMOTE_PROTOCOL_VERSION,
                        REMOTE_PROTOCOL_VERSION,
                    )),
                }
            );
        }

        assert_dial_is_dropped(&test_remote_listener, &older_hello);
    }

    #[test]
    fn version_refusals_between_wrong_secrets_give_no_more_guesses() {
        let test_remote_listener = start_test_remote_accept_loop(false);
        let wrong_secret_hello = build_remote_hello(
            MIN_REMOTE_PROTOCOL_VERSION,
            REMOTE_PROTOCOL_VERSION,
            "wrongSecret",
        );
        for _ in 1..=MAX_UNADMITTED_ATTEMPT_COUNT {
            request_version_refusal(&test_remote_listener);
            assert_eq!(
                request_test_remote_listener(&test_remote_listener, &wrong_secret_hello),
                RemoteServerFrame::Refused {
                    message: REMOTE_REFUSED.to_string(),
                    remote_protocol_version: Some(REMOTE_PROTOCOL_VERSION),
                    server_remote_protocol_versions: None,
                }
            );
        }

        assert_dial_is_dropped(&test_remote_listener, &wrong_secret_hello);
    }

    #[test]
    fn callers_that_send_nothing_never_use_up_the_limit_of_an_address_that_is_admitted() {
        // A dial of a server with four addresses is admitted on one connection
        // and closes three: one before its TLS handshake, one inside it, and one
        // after it.
        let test_remote_listener = start_test_remote_accept_loop(true);
        for round_index in 0..=MAX_UNADMITTED_ATTEMPT_COUNT {
            drop(
                TcpStream::connect(&test_remote_listener.remote_listen_address)
                    .expect("the listener takes the connection"),
            );
            let mut handshaking_stream =
                TcpStream::connect(&test_remote_listener.remote_listen_address)
                    .expect("the listener takes the connection");
            // The first bytes of a TLS handshake record.
            handshaking_stream
                .write_all(&[22, 3, 1])
                .expect("the bytes go out");
            drop(handshaking_stream);
            drop(
                tls::connect_first_tls_stream(
                    std::slice::from_ref(&test_remote_listener.remote_listen_address),
                    &test_remote_listener.certificate_fingerprint,
                    REMOTE_DIAL_TIMEOUT_DURATION,
                )
                .expect("the TLS handshake finishes"),
            );
            assert_eq!(
                request_test_remote_listener(
                    &test_remote_listener,
                    &build_remote_hello(
                        MIN_REMOTE_PROTOCOL_VERSION,
                        REMOTE_PROTOCOL_VERSION,
                        "testSecret",
                    ),
                ),
                RemoteServerFrame::Welcome {
                    remote_protocol_version: REMOTE_PROTOCOL_VERSION,
                    access_term: None,
                },
                "round {round_index}"
            );
        }
    }

    #[test]
    fn an_admission_leaves_the_broken_tls_handshakes_of_its_address_in_the_count() {
        let test_remote_listener = start_test_remote_accept_loop(true);
        for _ in 1..=MAX_UNADMITTED_ATTEMPT_COUNT - 1 {
            let mut caller_stream = TcpStream::connect(&test_remote_listener.remote_listen_address)
                .expect("the listener takes the connection");
            caller_stream
                .write_all(b"these bytes are no TLS record")
                .expect("the bytes go out");
            // The listener closes the connection once it is counted.
            let _ = caller_stream.read_to_end(&mut Vec::new());
        }
        let hello = build_remote_hello(
            MIN_REMOTE_PROTOCOL_VERSION,
            REMOTE_PROTOCOL_VERSION,
            "testSecret",
        );
        assert_eq!(
            request_test_remote_listener(&test_remote_listener, &hello),
            RemoteServerFrame::Welcome {
                remote_protocol_version: REMOTE_PROTOCOL_VERSION,
                access_term: None,
            }
        );
        assert_eq!(
            request_test_remote_listener(&test_remote_listener, &RemoteClientFrame::List),
            RemoteServerFrame::Refused {
                message: REMOTE_REFUSED.to_string(),
                remote_protocol_version: None,
                server_remote_protocol_versions: None,
            }
        );

        let dropped_dial = tls::connect_first_tls_stream(
            std::slice::from_ref(&test_remote_listener.remote_listen_address),
            &test_remote_listener.certificate_fingerprint,
            REMOTE_DIAL_TIMEOUT_DURATION,
        );

        let Err(IpcError::TlsHandshakeClosed { server_address }) = dropped_dial else {
            panic!("the dial past the limit is closed before its TLS handshake finishes");
        };
        assert_eq!(server_address, test_remote_listener.remote_listen_address);
    }

    #[test]
    fn an_admission_leaves_the_refused_connections_of_its_address_in_the_count() {
        // This dispatcher admits every secret. A List arriving first is refused.
        let test_remote_listener = start_test_remote_accept_loop(true);
        let request_refusal = || {
            assert_eq!(
                request_test_remote_listener(&test_remote_listener, &RemoteClientFrame::List),
                RemoteServerFrame::Refused {
                    message: REMOTE_REFUSED.to_string(),
                    remote_protocol_version: None,
                    server_remote_protocol_versions: None,
                }
            );
        };
        for _ in 1..MAX_UNADMITTED_ATTEMPT_COUNT {
            request_refusal();
        }
        assert_eq!(
            request_test_remote_listener(
                &test_remote_listener,
                &build_remote_hello(
                    MIN_REMOTE_PROTOCOL_VERSION,
                    REMOTE_PROTOCOL_VERSION,
                    "testSecret",
                ),
            ),
            RemoteServerFrame::Welcome {
                remote_protocol_version: REMOTE_PROTOCOL_VERSION,
                access_term: None,
            }
        );
        request_refusal();

        let dropped_dial = tls::connect_first_tls_stream(
            std::slice::from_ref(&test_remote_listener.remote_listen_address),
            &test_remote_listener.certificate_fingerprint,
            REMOTE_DIAL_TIMEOUT_DURATION,
        );

        let Err(IpcError::TlsHandshakeClosed { server_address }) = dropped_dial else {
            panic!("the dial past the limit is closed before its TLS handshake finishes");
        };
        assert_eq!(server_address, test_remote_listener.remote_listen_address);
    }

    #[test]
    fn an_admitted_caller_is_welcomed_with_the_remote_protocol_version_both_ends_speak() {
        let test_remote_listener = start_test_remote_listener(true);

        let response_frame = request_test_remote_listener(
            &test_remote_listener,
            &build_remote_hello(
                MIN_REMOTE_PROTOCOL_VERSION,
                REMOTE_PROTOCOL_VERSION,
                "testSecret",
            ),
        );

        assert_eq!(
            response_frame,
            RemoteServerFrame::Welcome {
                remote_protocol_version: REMOTE_PROTOCOL_VERSION,
                access_term: None,
            }
        );
    }
}

mod bridge_round_trip {
    //! One remote client served by [`serve_remote_connection`] over real TLS on
    //! loopback, bridged to a real session server, held open while the session
    //! keeps changing. The painted update that shows each change reaches the
    //! remote client inside `EVENT_DELIVERY_TIMEOUT_DURATION`, and the
    //! connection stays up the whole time.
    //!
    //! Also the time limits on a served connection: an admitted client that
    //! sends nothing is cut after `ADMITTED_FRAME_TIMEOUT_DURATION`, and a
    //! bridged client that sends nothing, or takes no byte, for the bridge
    //! timeout its Attach names is cut. An Attach naming the largest bridge
    //! timeout is bridged, and a bridge whose Attach names none still answers
    //! after a silence past `ADMITTED_FRAME_TIMEOUT_DURATION`.

    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread::JoinHandle;
    use std::time::SystemTime;

    use super::*;

    use koshi_core::action::ActionReference;
    use koshi_core::command::{
        Command, CommandEnvelope, CommandResult, CommandSource, FocusTabArgs, NewTabArgs, TabTarget,
    };
    use koshi_core::event::Event;
    use koshi_core::geometry::Size;
    use koshi_core::ids::{CommandId, PaneId};
    use koshi_core::key::{Key, KeyEventKind, KeyIdentity, KeyInput, KeyModifierFlags};
    use koshi_ipc::endpoint::compute_socket_address;
    use koshi_ipc::error::IpcError;
    use koshi_ipc::event::SessionEvent;
    use koshi_ipc::protocol::{IpcResponse, IpcResult};
    use koshi_ipc::router::SessionSelector;
    use koshi_ipc::transport::{FrameReader, FrameWriter, Listener};
    use koshi_link::remote_client;
    use koshi_pty::backend::state::PtyBackend;
    use koshi_runtime::ipc_server::IpcServer;
    use koshi_runtime::runtime::driver::DispatchPassOutcome;
    use koshi_runtime::runtime::event::RuntimeEvent;
    use koshi_runtime::runtime::painted_update::{PaintedUpdateReceiver, SessionFrame};
    use koshi_runtime::runtime::pty_inbox::InboxSink;
    use koshi_runtime::server::Server;
    use koshi_test_support::fake_pty::FakePtyBackend;
    use koshi_test_support::fixtures::{
        build_paint_report_request, build_test_runtime_directory,
        send_attach_answer_received_through_halves, send_committed_request,
        send_committed_request_through_halves,
    };
    use koshi_test_support::throttle::pump_throttled;
    use tempfile::TempDir;

    /// How long a test waits for the session server to advertise its socket,
    /// and for the session to spawn its pane: 20 s.
    const SESSION_SERVER_START_TIMEOUT_DURATION: Duration = Duration::from_secs(20);

    /// How long a test sleeps between two checks while it waits: 10 ms.
    const SESSION_SERVER_POLL_INTERVAL_DURATION: Duration = Duration::from_millis(10);

    /// The viewport the test session starts with and attaches at: 80 columns
    /// by 24 rows.
    const TEST_VIEWPORT_SIZE: Size = Size {
        column_count: 80,
        row_count: 24,
    };

    /// The shortest time the link is held open and driven: 4 s.
    const LINK_HOLD_DURATION: Duration = Duration::from_secs(4);

    /// The fewest focus changes that a held link carries: 12.
    const MIN_FOCUS_ROUND_COUNT: u32 = 12;

    /// How long one frame the session sends has to reach the remote client: 3 s.
    const EVENT_DELIVERY_TIMEOUT_DURATION: Duration = Duration::from_secs(3);

    /// How long the pane's writes stay unchanged before they are read: 300 ms.
    const PANE_WRITE_SETTLE_DURATION: Duration = Duration::from_millis(300);

    /// The link timeout a test client names when the bridge must outlive the
    /// test: 30 s, the default link timeout of a viewer.
    const VIEWER_LINK_TIMEOUT_DURATION: Duration = Duration::from_secs(30);

    /// The link timeout a test client names when the test waits for the
    /// bridge to end: 1 s, the least link timeout the listener takes.
    const SHORT_LINK_TIMEOUT_DURATION: Duration = Duration::from_secs(1);

    /// How long a test waits for a bridge to end once its timeout can pass:
    /// 10 s.
    const BRIDGE_END_TIMEOUT_DURATION: Duration = Duration::from_secs(10);

    /// The pause between two pings a test client sends: 100 ms.
    const TEST_PING_PAUSE_DURATION: Duration = Duration::from_millis(100);

    /// The most bytes the throttled relay carries from the client per
    /// [`THROTTLED_TIME_SLICE_DURATION`]: 1 KiB, so a 16 KiB TLS record takes
    /// 1.6 s to cross.
    const THROTTLED_SLICE_BYTE_COUNT: usize = 1024;

    /// One time slice of the throttled relay: 100 ms.
    const THROTTLED_TIME_SLICE_DURATION: Duration = Duration::from_millis(100);

    /// The most bytes the throttled relay carries back to the client per read,
    /// with no pause between reads: 64 KiB.
    const UNTHROTTLED_SLICE_BYTE_COUNT: usize = 64 * 1024;

    /// The size of the paste a test client sends over the throttled relay:
    /// 32 KiB, two whole TLS records and part of a third.
    const SLOW_PASTE_BYTE_COUNT: usize = 32 * 1024;

    /// How much sooner than its socket timeout a test accepts that a timed
    /// socket call ended: 100 ms. A timed socket call on Windows can end
    /// before its timeout.
    const MAX_EARLY_TIMEOUT_DURATION: Duration = Duration::from_millis(100);

    /// How much longer than a socket timeout a test client stays silent: 1 s.
    const SILENCE_PAST_TIMEOUT_DURATION: Duration = Duration::from_secs(1);

    /// How many bytes [`FloodingSession`] writes in one write: 64 KiB.
    const FLOOD_CHUNK_BYTE_COUNT: usize = 64 * 1024;

    /// One session server on its own thread, serving a real control socket in
    /// its own runtime directory over a fake PTY backend.
    struct RunningSession {
        runtime_directory: TempDir,
        session_id: SessionId,
        runtime_event_sender: mpsc::Sender<RuntimeEvent>,
        session_server_thread: Option<JoinHandle<()>>,
        fake_pty_backend: Arc<FakePtyBackend>,
    }

    impl RunningSession {
        fn start_running_session() -> RunningSession {
            let runtime_directory = build_test_runtime_directory();
            let session_id = SessionId::new();
            let (runtime_event_sender, runtime_event_receiver) = mpsc::channel();
            let fake_pty_backend = Arc::new(FakePtyBackend::with_pty_sink(Arc::new(
                InboxSink::from_event_sender(runtime_event_sender.clone()),
            )));

            let session_server_runtime_directory = runtime_directory.path().to_path_buf();
            let session_server_event_sender = runtime_event_sender.clone();
            let session_server_pty_backend = Arc::clone(&fake_pty_backend);
            let session_server_thread = std::thread::spawn(move || {
                run_test_session_server(
                    &session_server_runtime_directory,
                    session_id,
                    session_server_pty_backend,
                    runtime_event_receiver,
                    session_server_event_sender,
                );
            });

            let running_session = RunningSession {
                runtime_directory,
                session_id,
                runtime_event_sender,
                session_server_thread: Some(session_server_thread),
                fake_pty_backend,
            };
            let session_server_start_deadline =
                Instant::now() + SESSION_SERVER_START_TIMEOUT_DURATION;
            while EndpointFile::load_from_path(&EndpointFile::resolve_endpoint_file_path(
                running_session.runtime_directory.path(),
                running_session.session_id,
            ))
            .is_err()
            {
                assert!(
                    Instant::now() < session_server_start_deadline,
                    "the session server never advertised its socket"
                );
                std::thread::sleep(SESSION_SERVER_POLL_INTERVAL_DURATION);
            }
            running_session
        }

        fn get_session_endpoint_path(&self) -> PathBuf {
            EndpointFile::resolve_endpoint_file_path(self.runtime_directory.path(), self.session_id)
        }

        /// This session as a remote attach locates it: its runtime directory and
        /// its id.
        fn get_located_session(&self) -> LocatedSession {
            LocatedSession {
                runtime_directory: self.runtime_directory.path().to_path_buf(),
                session_id: self.session_id,
            }
        }

        /// The id of the session's first pane, once the session has spawned it.
        ///
        /// # Panics
        ///
        /// Panics when the session has not spawned its pane within
        /// [`SESSION_SERVER_START_TIMEOUT_DURATION`].
        fn wait_for_spawned_pane_id(&self) -> PaneId {
            let wait_deadline = Instant::now() + SESSION_SERVER_START_TIMEOUT_DURATION;
            loop {
                if let Some(pane_id) = self.fake_pty_backend.list_spawned_pane_ids().first() {
                    return *pane_id;
                }
                assert!(
                    Instant::now() < wait_deadline,
                    "the session never spawned a pane"
                );
                std::thread::sleep(SESSION_SERVER_POLL_INTERVAL_DURATION);
            }
        }

        /// The bytes the session's only pane has been written, once the pane
        /// has had at least one write and the writes stop changing for
        /// `PANE_WRITE_SETTLE_DURATION`.
        ///
        /// # Panics
        ///
        /// Panics when the session has not spawned its pane, or the pane has
        /// had no write, within [`SESSION_SERVER_START_TIMEOUT_DURATION`].
        fn wait_for_settled_pane_write_bytes(&self) -> Vec<Vec<u8>> {
            let wait_deadline = Instant::now() + SESSION_SERVER_START_TIMEOUT_DURATION;
            let pane_id = self.wait_for_spawned_pane_id();
            let mut settled_write_bytes = Vec::new();
            loop {
                std::thread::sleep(PANE_WRITE_SETTLE_DURATION);
                let write_bytes = self
                    .fake_pty_backend
                    .list_pane_write_bytes(pane_id)
                    .expect("the pane is spawned");
                if !write_bytes.is_empty() && write_bytes == settled_write_bytes {
                    return settled_write_bytes;
                }
                assert!(Instant::now() < wait_deadline, "the pane had no write");
                settled_write_bytes = write_bytes;
            }
        }
    }

    impl Drop for RunningSession {
        fn drop(&mut self) {
            let _ = self.runtime_event_sender.send(RuntimeEvent::Quit);
            if let Some(session_server_thread) = self.session_server_thread.take() {
                let _ = session_server_thread.join();
            }
        }
    }

    /// A stand-in session server in its own runtime directory, behind the
    /// bridge. It accepts the one connection the router's bridge opens, reads
    /// and drops every byte that connection carries, and writes
    /// [`FLOOD_CHUNK_BYTE_COUNT`] bytes of `*` to it at a time until a write
    /// fails.
    struct FloodingSession {
        runtime_directory: TempDir,
        session_id: SessionId,
    }

    impl FloodingSession {
        fn start_flooding_session() -> FloodingSession {
            let runtime_directory = build_test_runtime_directory();
            let session_id = SessionId::new();
            let socket_address = compute_socket_address(runtime_directory.path(), session_id);
            let listener = Listener::bind(&socket_address).expect("bind the stand-in session");
            EndpointFile {
                socket_address,
                connection_token: ConnectionToken::generate(),
                process_id: 5000,
            }
            .write_to_path(&EndpointFile::resolve_endpoint_file_path(
                runtime_directory.path(),
                session_id,
            ))
            .expect("the endpoint file is written");
            std::thread::spawn(move || {
                let bridge_connection = listener.accept().expect("accept the router's bridge");
                let (mut bridge_reader, mut bridge_writer) = bridge_connection.split_raw();
                std::thread::spawn(move || {
                    let _ = io::copy(&mut bridge_reader, &mut io::sink());
                });
                let flood_chunk_bytes = vec![b'*'; FLOOD_CHUNK_BYTE_COUNT];
                while bridge_writer.write_all(&flood_chunk_bytes).is_ok() {}
            });
            FloodingSession {
                runtime_directory,
                session_id,
            }
        }

        /// This session as a remote attach locates it: its runtime directory and
        /// its id.
        fn get_located_session(&self) -> LocatedSession {
            LocatedSession {
                runtime_directory: self.runtime_directory.path().to_path_buf(),
                session_id: self.session_id,
            }
        }
    }

    /// Run one session server over `fake_pty_backend` until it quits: seed
    /// session `session_id` named `quiet-lake`, bind its control socket in
    /// `runtime_directory`, then serve runtime events and push frames.
    fn run_test_session_server(
        runtime_directory: &Path,
        session_id: SessionId,
        fake_pty_backend: Arc<FakePtyBackend>,
        runtime_event_receiver: mpsc::Receiver<RuntimeEvent>,
        runtime_event_sender: mpsc::Sender<RuntimeEvent>,
    ) {
        let pty_backend: Arc<dyn PtyBackend> = fake_pty_backend;
        let mut session_server =
            Server::from_runtime_parts(pty_backend, runtime_event_receiver, Arc::default());
        session_server.load_startup_config(None);
        session_server
            .bootstrap_session(
                session_id,
                "quiet-lake".to_string(),
                TEST_VIEWPORT_SIZE,
                SystemTime::now(),
            )
            .expect("the session is seeded");

        let ipc_server = IpcServer::start(
            runtime_directory,
            session_id,
            runtime_event_sender,
            Arc::clone(session_server.get_recent_event_ring()),
            None,
            None,
            None,
        )
        .expect("the control socket binds");
        session_server.attach_ipc_server(ipc_server);

        while session_server.run_dispatch_pass() == DispatchPassOutcome::Served
            && !session_server.is_quit_requested()
            && session_server.has_active_panes()
        {}
        session_server.shutdown();
    }

    /// The real remote listener one test serves, and what it reports.
    struct TestRemoteListener {
        /// The address the client dials.
        remote_listen_address: String,
        /// The fingerprint of the certificate the listener presents.
        certificate_fingerprint: String,
        /// The id of each connection the listener reports ended.
        ended_connection_id_receiver: mpsc::Receiver<u64>,
    }

    /// Serve one TLS connection on loopback with the real [`serve_remote_connection`],
    /// answering its admission questions the way the router does: the secret
    /// is admitted host-wide as connection `7`, every locate answers
    /// `located_session`, and every transfer ticket is admitted as connection
    /// `8` to `located_session`, with no transfer place to wait for.
    fn start_test_remote_listener(located_session: LocatedSession) -> TestRemoteListener {
        let certificate_file = build_test_certificate();
        let certificate_fingerprint =
            tls::compute_certificate_fingerprint(&certificate_file.cert_der);
        let tls_config = Arc::new(
            build_remote_server_tls_config(&certificate_file).expect("the TLS config builds"),
        );

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the test listener");
        let remote_listen_address = listener
            .local_addr()
            .expect("read the bound address")
            .to_string();

        let (dispatcher_events_sender, dispatcher_events_receiver) = mpsc::channel::<RouterEvent>();
        let (ended_connection_id_sender, ended_connection_id_receiver) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(router_event) = dispatcher_events_receiver.recv() {
                let RouterEvent::Admission(admission_ask) = router_event else {
                    continue;
                };
                match admission_ask {
                    AdmissionAsk::StartSession { start_waiter, .. } => {
                        let _ = start_waiter.send(Err(LocateRefusal::ConnectionDropped));
                    }
                    AdmissionAsk::CheckSecret {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(true);
                    }
                    AdmissionAsk::Admit {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Ok(RemoteConnectionAdmission {
                            scope: TokenScope::HostWide,
                            granted_identity: "ada".to_string(),
                            remote_connection_id: 7,
                            access_term: None,
                        }));
                    }
                    AdmissionAsk::ListRows {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(build_empty_session_listing());
                    }
                    AdmissionAsk::Locate {
                        response_sender, ..
                    } => {
                        let _ = response_sender
                            .send(Ok(build_test_session_opening(located_session.clone())));
                    }
                    AdmissionAsk::AdmitTransfer {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Ok(TransferAdmission {
                            remote_connection_id: 8,
                            remote_session_opening: build_test_session_opening(
                                located_session.clone(),
                            ),
                            link_timeout_ms: None,
                            access_term: None,
                        }));
                    }
                    AdmissionAsk::AdmitForward {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(AdmissionRefusal::NotAdmitted));
                    }
                    AdmissionAsk::StartRequest {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(LocateRefusal::ConnectionDropped));
                    }
                    AdmissionAsk::StartInviteCollect { response_sender } => {
                        let _ = response_sender.send(Err(CollectRefusal::NoInvite));
                    }
                    AdmissionAsk::CollectInvite {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(CollectRefusal::NoInvite));
                    }
                    AdmissionAsk::RedeemInvite {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(InviteRefusal::UnknownCode));
                    }
                    AdmissionAsk::AdmitFileService {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(Err(AdmissionRefusal::NotAdmitted));
                    }
                    AdmissionAsk::RegisterForward {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(
                            koshi_ipc::forward_stream::ForwardControlAnswer::RegisterRefused(
                                koshi_ipc::forward_stream::ForwardRegisterRefusal::EndKindNotSupported,
                            ),
                        );
                    }
                    AdmissionAsk::ListForwards {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(
                            koshi_ipc::forward_stream::ForwardControlAnswer::Listed(Vec::new()),
                        );
                    }
                    AdmissionAsk::CloseForward {
                        response_sender, ..
                    } => {
                        let _ = response_sender.send(
                            koshi_ipc::forward_stream::ForwardControlAnswer::Closed(Vec::new()),
                        );
                    }
                    AdmissionAsk::ForwardConnectionEnded { .. } => {}
                    AdmissionAsk::RemoveConnection {
                        remote_connection_id,
                    } => {
                        let _ = ended_connection_id_sender.send(remote_connection_id);
                    }
                }
            }
        });

        std::thread::spawn(move || {
            let (accepted_socket, _) = listener.accept().expect("the listener accepts the client");
            let admission_slot = enter_fresh_admission_window(&accepted_socket);
            serve_remote_connection(
                accepted_socket,
                &tls_config,
                &dispatcher_events_sender,
                admission_slot,
                build_test_counted_attempt(),
            );
        });

        TestRemoteListener {
            remote_listen_address,
            certificate_fingerprint,
            ended_connection_id_receiver,
        }
    }

    /// Dial `test_remote_listener` with the test secret, expecting the
    /// certificate it presents, the way `koshi join --remote` does, and hand
    /// back the admitted link.
    fn connect_test_remote_client(
        test_remote_listener: &TestRemoteListener,
    ) -> remote_client::RemoteLink {
        connect_test_remote_client_at(
            &test_remote_listener.remote_listen_address,
            test_remote_listener,
        )
    }

    /// Dial `server_address`, a relay in front of `test_remote_listener` or the
    /// listener itself, as [`connect_test_remote_client`] does.
    fn connect_test_remote_client_at(
        server_address: &str,
        test_remote_listener: &TestRemoteListener,
    ) -> remote_client::RemoteLink {
        remote_client::connect_remote_server(
            &[server_address.to_string()],
            &ConnectionToken::from_secret("testSecret"),
            "desk",
            &test_remote_listener.certificate_fingerprint,
            None,
            Duration::from_secs(5),
            None,
            None,
            || {},
        )
        .expect("the listener admits the client")
    }

    /// Relay one connection from a loopback port to `listener_address`, and
    /// return the address the client dials. The bytes from the client go on
    /// at most [`THROTTLED_SLICE_BYTE_COUNT`] per
    /// [`THROTTLED_TIME_SLICE_DURATION`]; the bytes back go on as they come.
    fn start_throttled_relay(listener_address: &str) -> String {
        let relay_listener =
            TcpListener::bind("127.0.0.1:0").expect("a loopback port for the relay");
        let relay_address = relay_listener
            .local_addr()
            .expect("read the relay's address")
            .to_string();
        let listener_address = listener_address.to_string();
        std::thread::spawn(move || {
            let (client_stream, _) = relay_listener
                .accept()
                .expect("the relay accepts the client");
            let listener_stream =
                TcpStream::connect(&listener_address).expect("the relay reaches the listener");
            let relay_deadline = Instant::now() + SESSION_SERVER_START_TIMEOUT_DURATION;
            pump_throttled(
                client_stream
                    .try_clone()
                    .expect("the client stream is shared"),
                listener_stream
                    .try_clone()
                    .expect("the listener stream is shared"),
                THROTTLED_SLICE_BYTE_COUNT,
                THROTTLED_TIME_SLICE_DURATION,
                relay_deadline,
            );
            pump_throttled(
                listener_stream,
                client_stream,
                UNTHROTTLED_SLICE_BYTE_COUNT,
                Duration::ZERO,
                relay_deadline,
            );
        });
        relay_address
    }

    /// A connection that opens with a `TransferHello` is welcomed, then
    /// bridged to the session with no `Bridged` frame: the next frame is the
    /// session's own answer to the Hello. Its end is reported under the number
    /// its ticket was admitted with.
    #[test]
    fn a_transfer_hello_is_welcomed_and_bridged_to_the_session_of_its_ticket() {
        let running_session = RunningSession::start_running_session();
        let test_remote_listener =
            start_test_remote_listener(running_session.get_located_session());

        let koshi_ipc::remote_wire::OpenedRemoteConnection {
            mut frame_reader,
            frame_writer,
            opening_answer: response_frame,
            ..
        } = koshi_ipc::remote_wire::open_remote_connection(
            std::slice::from_ref(&test_remote_listener.remote_listen_address),
            &test_remote_listener.certificate_fingerprint,
            &RemoteClientFrame::TransferHello {
                minimum_remote_version: REMOTE_PROTOCOL_VERSION,
                maximum_remote_version: REMOTE_PROTOCOL_VERSION,
                minimum_protocol_version: MIN_PROTOCOL_VERSION,
                maximum_protocol_version: PROTOCOL_VERSION,
                transfer_ticket: ConnectionToken::from_secret("ticket"),
            },
            Duration::from_secs(10),
            None,
            None,
            || {},
        )
        .expect("the listener answers the TransferHello");

        assert_eq!(
            response_frame,
            RemoteServerFrame::Welcome {
                remote_protocol_version: REMOTE_PROTOCOL_VERSION,
                access_term: None,
            }
        );
        let hello_response: IpcResponse =
            frame_reader.recv().expect("the session answers the Hello");
        assert_eq!(hello_response.request_id, Some(1));
        match hello_response.answer_result {
            IpcResult::Hello {
                protocol_version, ..
            } => assert_eq!(protocol_version, PROTOCOL_VERSION),
            unexpected_response => panic!("the Hello was answered with {unexpected_response:?}"),
        }

        drop(frame_reader);
        drop(frame_writer);
        assert_eq!(
            test_remote_listener
                .ended_connection_id_receiver
                .recv_timeout(Duration::from_secs(10)),
            Ok(8)
        );
    }

    /// Read the serving machine's `Bridged` frame from `reader`, check that
    /// it carries the ticket `ticket` of [`build_test_remote_caller`], then
    /// read the session's answer to the Hello.
    ///
    /// # Panics
    ///
    /// Panics when either frame cannot be read, or the first frame is not that
    /// `Bridged`.
    fn read_bridged_hello_answer(reader: &mut FrameReader) -> IpcResponse {
        let bridged_frame: RemoteServerFrame = reader.recv().expect("the Bridged frame arrives");
        assert_eq!(
            bridged_frame,
            RemoteServerFrame::Bridged {
                transfer_ticket: Some(ConnectionToken::from_secret("ticket")),
            }
        );
        reader.recv().expect("the session answers the Hello")
    }

    /// Send the session Attach numbered 2, at [`TEST_VIEWPORT_SIZE`] and
    /// naming `link_timeout_ms`, through `writer` with
    /// [`send_committed_request_through_halves`], then the attach answer
    /// receipt numbered 3 ([`send_attach_answer_received_through_halves`]).
    /// The Attach answer is the next frame `reader` reads.
    ///
    /// # Panics
    ///
    /// Panics as those two functions state.
    fn send_committed_attach(
        reader: &mut FrameReader,
        writer: &mut FrameWriter,
        link_timeout_ms: Option<u32>,
        graphics_capabilities: koshi_ipc::protocol::GraphicsCapabilities,
    ) {
        send_committed_request_through_halves(
            reader,
            writer,
            IpcRequest {
                request_id: 2,
                request_kind: IpcRequestKind::Attach {
                    viewport_size: TEST_VIEWPORT_SIZE,
                    resume_client_id: None,
                    resume_token: None,
                    pane_area: None,
                    can_pan_panes: false,
                    graphics_capabilities,
                    cell_size: None,
                    link_timeout_ms,
                    max_frames_per_second: 60,
                    placement_preview_target: None,
                    painted_input_view: None,
                    is_viewer_local_input_mode_on: false,
                    viewer_consent: koshi_ipc::protocol::ViewerConsent {
                        can_server_act_on_viewer: false,
                        should_auto_forward_ports: false,
                        can_server_write_clipboard: true,
                        should_show_system_notifications: false,
                    },
                },
            },
        );
        send_attach_answer_received_through_halves(writer, 3);
    }

    /// Submit `command` to the session over its own control connection, the
    /// way `koshi <verb>` does from outside every pane.
    fn submit_session_command(running_session: &RunningSession, command: Command) -> CommandResult {
        let session_endpoint =
            EndpointFile::load_from_path(&running_session.get_session_endpoint_path())
                .expect("the session server advertises its socket");
        let command_envelope = CommandEnvelope::from_parts(
            CommandId::new(),
            CommandSource::from_external_cli(Some(running_session.session_id), None),
            command,
        );
        submit_committed_session_request(
            &session_endpoint,
            IpcRequestKind::SubmitCommand {
                command_envelope: Box::new(command_envelope),
                fired_action: None,
            },
        )
    }

    /// Send `prepared_request_kind` to the session at `session_endpoint` over
    /// a control connection of its own: the Hello, then the request inside a
    /// `Prepare` and its `Commit`. Returns the command result that answers
    /// it.
    fn submit_committed_session_request(
        session_endpoint: &EndpointFile,
        prepared_request_kind: IpcRequestKind,
    ) -> CommandResult {
        let mut connection = Connection::connect(&session_endpoint.socket_address)
            .expect("the control socket answers");
        connection
            .send(&IpcRequest {
                request_id: 1,
                request_kind: IpcRequestKind::Hello {
                    minimum_protocol_version: koshi_ipc::protocol::MIN_PROTOCOL_VERSION,
                    maximum_protocol_version: koshi_ipc::protocol::PROTOCOL_VERSION,
                    connection_token: session_endpoint.connection_token.clone(),
                    remote_caller: None,
                },
            })
            .expect("the server reads the Hello");
        let hello_response: IpcResponse = connection.recv().expect("the server answers the Hello");
        match hello_response.answer_result {
            IpcResult::Hello {
                protocol_version, ..
            } => assert_eq!(protocol_version, koshi_ipc::protocol::PROTOCOL_VERSION),
            unexpected_response => panic!("the Hello was answered with {unexpected_response:?}"),
        }

        send_committed_request(
            &mut connection,
            IpcRequest {
                request_id: 2,
                request_kind: prepared_request_kind,
            },
        );
        let command_response: IpcResponse =
            connection.recv().expect("the server answers the command");
        match command_response.answer_result {
            IpcResult::CommandResult(command_result) => command_result,
            unexpected_response => panic!("the command was answered with {unexpected_response:?}"),
        }
    }

    /// A key the remote client's keymap does not bind crosses the TLS
    /// listener, the router's bridge and the session's control socket with
    /// every field the terminal reported. The shifted key is one of those
    /// fields, and it alone decides the byte the pane reads: key `1` with
    /// Shift and shifted key `!` writes `!`, never `1`.
    #[test]
    fn a_bridged_keyboard_request_reaches_the_pane_with_the_field_that_decides_its_byte() {
        let running_session = RunningSession::start_running_session();
        let test_remote_listener =
            start_test_remote_listener(running_session.get_located_session());

        let remote_link = connect_test_remote_client(&test_remote_listener);
        let (mut reader, mut writer) = remote_client::attach_remote_session(
            remote_link,
            SessionSelector::SessionId(running_session.session_id),
            VIEWER_LINK_TIMEOUT_DURATION,
        )
        .expect("the attach request is written");

        let hello_response: IpcResponse = read_bridged_hello_answer(&mut reader);
        match hello_response.answer_result {
            IpcResult::Hello {
                protocol_version, ..
            } => assert_eq!(protocol_version, koshi_ipc::protocol::PROTOCOL_VERSION),
            unexpected_response => panic!("the Hello was answered with {unexpected_response:?}"),
        }

        send_committed_attach(
            &mut reader,
            &mut writer,
            None,
            koshi_ipc::protocol::GraphicsCapabilities::default(),
        );
        let attach_response: IpcResponse = reader.recv().expect("the session answers the attach");
        let IpcResult::Attached { .. } = attach_response.answer_result else {
            panic!(
                "expected an attach reply, got {:?}",
                attach_response.answer_result
            );
        };

        let shifted_digit = KeyInput {
            key: KeyIdentity::Key(Key::Char('1')),
            key_event_kind: KeyEventKind::Press,
            shifted_key: Some('!'),
            base_layout_key: Some('1'),
            associated_text: "!".to_string(),
            modifier_flags: KeyModifierFlags::SHIFT,
            input_sequence: None,
        };
        writer
            .send(&ClientRequest {
                request_id: 3,
                typed_at: MachineUptime::read(),
                request_kind: IpcRequestKind::Keyboard {
                    key_inputs: vec![shifted_digit.clone()],
                    painted_input_pane_moved_by_others_count: 0,
                },
            })
            .expect("the keyboard request is written");

        assert_eq!(
            running_session.wait_for_settled_pane_write_bytes(),
            vec![b"!".to_vec()],
            "the shifted key crossed the bridge and decided the byte"
        );

        // The release of the same key crosses too, and legacy pane delivery
        // writes nothing for it.
        writer
            .send(&ClientRequest {
                request_id: 4,
                typed_at: MachineUptime::read(),
                request_kind: IpcRequestKind::Keyboard {
                    key_inputs: vec![KeyInput {
                        key_event_kind: KeyEventKind::Release,
                        ..shifted_digit
                    }],
                    painted_input_pane_moved_by_others_count: 0,
                },
            })
            .expect("the release is written");

        assert_eq!(
            running_session.wait_for_settled_pane_write_bytes(),
            vec![b"!".to_vec()],
            "the release added no byte"
        );
    }

    #[test]
    fn an_image_reaches_a_remote_client_over_tls_as_raw_chunks() {
        let running_session = RunningSession::start_running_session();
        let test_remote_listener =
            start_test_remote_listener(running_session.get_located_session());
        let remote_link = connect_test_remote_client(&test_remote_listener);
        let (mut reader, mut writer) = remote_client::attach_remote_session(
            remote_link,
            SessionSelector::SessionId(running_session.session_id),
            VIEWER_LINK_TIMEOUT_DURATION,
        )
        .expect("the attach request is written");
        let _hello_response: IpcResponse = read_bridged_hello_answer(&mut reader);
        send_committed_attach(
            &mut reader,
            &mut writer,
            None,
            koshi_ipc::protocol::GraphicsCapabilities {
                supports_kitty: true,
                supports_iterm: false,
                supports_sixel: false,
            },
        );
        let attach_response: IpcResponse = reader.recv().expect("the session answers the attach");
        let IpcResult::Attached { .. } = attach_response.answer_result else {
            panic!(
                "expected an attach reply, got {:?}",
                attach_response.answer_result
            );
        };
        let pane_id = running_session.wait_for_spawned_pane_id();

        // A 2x1 Kitty image of one red pixel and one blue pixel, in one cell.
        running_session
            .fake_pty_backend
            .push_output(
                pane_id,
                b"\x1b_Ga=T,i=7,f=32,s=2,v=1,c=1,r=1,C=1,q=2;/wAA/wAA//8=\x1b\\".to_vec(),
            )
            .expect("the pane is spawned");

        // Each painted update is reported painted, as a viewer reports each
        // update it paints, until the image's last chunk arrives.
        let mut painted_update_receiver = PaintedUpdateReceiver::new();
        let image_read_deadline = Instant::now() + EVENT_DELIVERY_TIMEOUT_DURATION;
        let mut received_rgba_bytes = Vec::new();
        loop {
            reader.set_deadline(Some(image_read_deadline));
            let received_frame = reader
                .recv_message_or_binary::<SessionEvent>()
                .expect("the image reaches the remote client in time");
            match painted_update_receiver
                .accept_session_frame(received_frame)
                .expect("a painted update part that applies")
            {
                Some(SessionFrame::Painted(received_painted_frame)) => {
                    let update_sequence = received_painted_frame.update_sequence;
                    writer
                        .send(&build_paint_report_request(update_sequence))
                        .expect("the paint report is written");
                }
                Some(SessionFrame::ImageChunk(image_chunk_frame)) => {
                    assert_eq!(
                        image_chunk_frame.get_byte_offset(),
                        received_rgba_bytes.len() as u64
                    );
                    received_rgba_bytes.extend_from_slice(image_chunk_frame.get_chunk_bytes());
                    if image_chunk_frame.is_last_chunk() {
                        break;
                    }
                }
                Some(SessionFrame::Event(_) | SessionFrame::ViewerSocket(_)) | None => {}
            }
        }

        assert_eq!(received_rgba_bytes, [255, 0, 0, 255, 0, 0, 255, 255]);
    }

    #[test]
    fn a_bridged_client_keeps_receiving_updates_while_the_link_is_held_open() {
        let running_session = RunningSession::start_running_session();
        let test_remote_listener =
            start_test_remote_listener(running_session.get_located_session());

        // Dial through the real TLS listener and attach, the way
        // `koshi join --remote` does.
        let remote_link = connect_test_remote_client(&test_remote_listener);
        let (mut reader, mut writer) = remote_client::attach_remote_session(
            remote_link,
            SessionSelector::SessionId(running_session.session_id),
            VIEWER_LINK_TIMEOUT_DURATION,
        )
        .expect("the attach request is written");

        // The session server's own Hello answer arrives through the bridge.
        let hello_response: IpcResponse = read_bridged_hello_answer(&mut reader);
        match hello_response.answer_result {
            IpcResult::Hello {
                protocol_version, ..
            } => assert_eq!(protocol_version, koshi_ipc::protocol::PROTOCOL_VERSION),
            unexpected_response => panic!("the Hello was answered with {unexpected_response:?}"),
        }

        send_committed_attach(
            &mut reader,
            &mut writer,
            None,
            koshi_ipc::protocol::GraphicsCapabilities::default(),
        );
        let attach_response: IpcResponse = reader.recv().expect("the session answers the attach");
        let IpcResult::Attached { client_id, .. } = attach_response.answer_result else {
            panic!(
                "expected an attach reply, got {:?}",
                attach_response.answer_result
            );
        };

        // A second tab: each focus change below moves the client to the other
        // tab, and the client's next painted update shows that tab.
        let new_tab_command_response =
            submit_session_command(&running_session, Command::NewTab(NewTabArgs::default()));
        let CommandResult::Ok { .. } = new_tab_command_response else {
            panic!("the second tab was refused: {new_tab_command_response:?}");
        };

        // Drive the session for the whole hold and at least
        // `MIN_FOCUS_ROUND_COUNT` rounds, one focus change at a time, and
        // read the painted update that shows each one off the remote
        // connection inside `EVENT_DELIVERY_TIMEOUT_DURATION`. Each painted
        // update is applied and reported painted, as a viewer reports each
        // update it paints.
        let mut painted_update_receiver = PaintedUpdateReceiver::new();
        let hold_end_time = Instant::now() + LINK_HOLD_DURATION;
        let mut focus_round_count: u32 = 0;
        while Instant::now() < hold_end_time || focus_round_count < MIN_FOCUS_ROUND_COUNT {
            let focus_command_response = submit_session_command(
                &running_session,
                Command::FocusTab(FocusTabArgs {
                    focus_target: TabTarget::Next,
                    client_id: Some(client_id),
                }),
            );
            let focused_tab_id = match &focus_command_response {
                CommandResult::Ok { emitted_events, .. } => match emitted_events.as_slice() {
                    [Event::TabFocused(tab_focused_event), ..] => tab_focused_event.tab_id,
                    unexpected_events => {
                        panic!("expected a focus event, got {unexpected_events:?}")
                    }
                },
                refused_focus_command_response => {
                    panic!("the focus change was refused: {refused_focus_command_response:?}")
                }
            };

            // Read frames until a painted update shows this round's tab. The
            // frames before it are read past.
            let session_event_deadline = Instant::now() + EVENT_DELIVERY_TIMEOUT_DURATION;
            loop {
                reader.set_deadline(Some(session_event_deadline));
                let received_frame = match reader.recv_message_or_binary::<SessionEvent>() {
                    Ok(received_frame) => received_frame,
                    Err(receive_error) => panic!(
                        "round {focus_round_count}: the remote stream gave no frame within \
                         {EVENT_DELIVERY_TIMEOUT_DURATION:?}: {receive_error}"
                    ),
                };
                match painted_update_receiver
                    .accept_session_frame(received_frame)
                    .expect("a painted update part that applies")
                {
                    Some(SessionFrame::Painted(received_painted_frame)) => {
                        let update_sequence = received_painted_frame.update_sequence;
                        writer
                            .send(&build_paint_report_request(update_sequence))
                            .expect("the paint report is written");
                        if received_painted_frame
                            .painted_frame
                            .client_snapshot
                            .active_tab_id
                            == focused_tab_id
                        {
                            break;
                        }
                    }
                    Some(
                        SessionFrame::Event(_)
                        | SessionFrame::ImageChunk(_)
                        | SessionFrame::ViewerSocket(_),
                    )
                    | None => {}
                }
            }
            focus_round_count += 1;
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// A viewer action that `koshi actions run` asks for crosses the session's
    /// control socket, reaches the remote viewer it names as a
    /// `ClientActionRequested` frame through the TLS listener and the
    /// router's bridge, and the viewer's `ClientActionAnswer` comes back to
    /// the caller as `Ok` under the caller's command id.
    #[test]
    fn a_viewer_action_from_the_cli_reaches_a_remote_viewer_and_its_answer_reaches_the_cli() {
        let running_session = RunningSession::start_running_session();
        let test_remote_listener =
            start_test_remote_listener(running_session.get_located_session());
        let remote_link = connect_test_remote_client(&test_remote_listener);
        let (mut reader, mut writer) = remote_client::attach_remote_session(
            remote_link,
            SessionSelector::SessionId(running_session.session_id),
            VIEWER_LINK_TIMEOUT_DURATION,
        )
        .expect("the attach request is written");
        let _hello_response: IpcResponse = read_bridged_hello_answer(&mut reader);
        send_committed_attach(
            &mut reader,
            &mut writer,
            None,
            koshi_ipc::protocol::GraphicsCapabilities::default(),
        );
        let attach_response: IpcResponse = reader.recv().expect("the session answers the attach");
        let IpcResult::Attached { client_id, .. } = attach_response.answer_result else {
            panic!(
                "expected an attach reply, got {:?}",
                attach_response.answer_result
            );
        };
        let notification_center_toggle =
            ActionReference::from_core_action_name("toggle-notification-center")
                .expect("valid name");
        let command_id = CommandId::new();
        let run_client_action_kind = IpcRequestKind::RunClientAction {
            command_id,
            command_source: CommandSource::from_external_cli(
                Some(running_session.session_id),
                Some(client_id),
            ),
            action_reference: notification_center_toggle.clone(),
        };
        let session_endpoint =
            EndpointFile::load_from_path(&running_session.get_session_endpoint_path())
                .expect("the session server advertises its socket");
        let caller_thread = std::thread::spawn(move || {
            submit_committed_session_request(&session_endpoint, run_client_action_kind)
        });

        let mut painted_update_receiver = PaintedUpdateReceiver::new();
        let session_event_deadline = Instant::now() + EVENT_DELIVERY_TIMEOUT_DURATION;
        let client_action_request_id = loop {
            reader.set_deadline(Some(session_event_deadline));
            let received_frame = reader
                .recv_message_or_binary::<SessionEvent>()
                .expect("the request reaches the remote viewer in time");
            match painted_update_receiver
                .accept_session_frame(received_frame)
                .expect("a painted update part that applies")
            {
                Some(SessionFrame::Event(SessionEvent::ClientActionRequested {
                    client_action_request_id,
                    action_reference,
                })) => {
                    assert_eq!(action_reference, notification_center_toggle);
                    break client_action_request_id;
                }
                Some(SessionFrame::Painted(received_painted_frame)) => {
                    writer
                        .send(&build_paint_report_request(
                            received_painted_frame.update_sequence,
                        ))
                        .expect("the paint report is written");
                }
                Some(
                    SessionFrame::Event(_)
                    | SessionFrame::ImageChunk(_)
                    | SessionFrame::ViewerSocket(_),
                )
                | None => {}
            }
        };
        writer
            .send(&IpcRequest {
                request_id: 3,
                request_kind: IpcRequestKind::ClientActionAnswer {
                    client_action_request_id,
                    refusal: None,
                },
            })
            .expect("the answer is written");

        assert_eq!(
            caller_thread.join().expect("the caller thread ends"),
            CommandResult::Ok {
                command_id,
                emitted_events: Vec::new(),
            }
        );
    }

    #[test]
    fn a_silent_admitted_client_is_cut_after_the_admitted_frame_timeout_and_reported_ended() {
        // The client sends nothing after the Welcome. The connection is
        // reported ended no sooner than `ADMITTED_FRAME_TIMEOUT_DURATION`, less
        // `MAX_EARLY_TIMEOUT_DURATION`, after the dial started, and the
        // client's link reads the end of the stream.
        let test_remote_listener = start_test_remote_listener(build_located_session());

        let dial_started_at = Instant::now();
        let mut remote_link = connect_test_remote_client(&test_remote_listener);

        assert_eq!(
            test_remote_listener
                .ended_connection_id_receiver
                .recv_timeout(ADMITTED_FRAME_TIMEOUT_DURATION + BRIDGE_END_TIMEOUT_DURATION)
                .expect("the silent admitted connection is reported ended"),
            7
        );
        let connection_lifetime = dial_started_at.elapsed();
        assert!(
            connection_lifetime >= ADMITTED_FRAME_TIMEOUT_DURATION - MAX_EARLY_TIMEOUT_DURATION,
            "the connection ended {connection_lifetime:?} after the dial, before its timeout"
        );
        match remote_link.frame_reader.recv::<RemoteServerFrame>() {
            Err(IpcError::Disconnected) => {}
            unexpected_read_result => {
                panic!("the cut link read {unexpected_read_result:?}")
            }
        }
    }

    #[test]
    fn an_attach_naming_the_largest_link_timeout_is_bridged() {
        // An Attach naming 4294967295 ms, the largest a viewer names: the
        // session's Hello answer arrives through the bridge.
        let running_session = RunningSession::start_running_session();
        let test_remote_listener =
            start_test_remote_listener(running_session.get_located_session());
        let remote_link = connect_test_remote_client(&test_remote_listener);

        let (mut reader, _writer) = remote_client::attach_remote_session(
            remote_link,
            SessionSelector::SessionId(running_session.session_id),
            Duration::from_millis(u64::from(u32::MAX)),
        )
        .expect("the attach request is written");

        let hello_response: IpcResponse = read_bridged_hello_answer(&mut reader);
        match hello_response.answer_result {
            IpcResult::Hello {
                protocol_version, ..
            } => assert_eq!(protocol_version, koshi_ipc::protocol::PROTOCOL_VERSION),
            unexpected_response => panic!("the Hello was answered with {unexpected_response:?}"),
        }
    }

    #[test]
    fn an_attach_whose_prepare_arrives_with_it_reaches_the_session_after_the_hello() {
        let runtime_directory = build_test_runtime_directory();
        let session_id = SessionId::new();
        let socket_address = compute_socket_address(runtime_directory.path(), session_id);
        let listener = Listener::bind(&socket_address).expect("bind the stand-in session");
        EndpointFile {
            socket_address,
            connection_token: ConnectionToken::generate(),
            process_id: 5000,
        }
        .write_to_path(&EndpointFile::resolve_endpoint_file_path(
            runtime_directory.path(),
            session_id,
        ))
        .expect("the endpoint file is written");
        let (received_frame_sender, received_frame_receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let session_connection = listener.accept().expect("accept the router's bridge");
            let (mut session_reader, _session_writer) = session_connection.split();
            session_reader.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
            let mut received_frames = Vec::new();
            for _ in 0..2 {
                received_frames.push(
                    session_reader
                        .recv::<IpcRequest>()
                        .expect("a frame arrives"),
                );
            }
            let _ = received_frame_sender.send(received_frames);
        });
        let test_remote_listener = start_test_remote_listener(LocatedSession {
            runtime_directory: runtime_directory.path().to_path_buf(),
            session_id,
        });
        let remote_client::RemoteLink {
            frame_reader: _frame_reader,
            mut frame_writer,
            ..
        } = connect_test_remote_client(&test_remote_listener);
        let expected_prepare = IpcRequest {
            request_id: 2,
            request_kind: IpcRequestKind::Prepare(Box::new(IpcRequestKind::Discovery)),
        };
        frame_writer
            .send(&RemoteClientFrame::Attach {
                session_selector: SessionSelector::SessionId(session_id),
                link_timeout_ms: Some(30_000),
            })
            .expect("the Attach is written");
        frame_writer
            .send(&expected_prepare)
            .expect("the Prepare follows at once");

        let received_frames = received_frame_receiver
            .recv_timeout(BRIDGE_END_TIMEOUT_DURATION)
            .expect("the session reads the Hello and the Prepare");
        assert_eq!(received_frames.len(), 2);
        assert_eq!(received_frames[0].request_id, 1);
        let IpcRequestKind::Hello { .. } = received_frames[0].request_kind else {
            panic!("the first frame is not the router's Hello");
        };
        assert_eq!(received_frames[1], expected_prepare);
    }

    #[test]
    fn an_attach_to_a_session_that_cannot_be_opened_reads_as_that_session_not_answering() {
        // The located session advertises no endpoint file and is not replacing
        // its image. The caller sends its Prepare with the Attach, and the
        // Prepare is never read: the caller still reads that the session did
        // not answer, and the connection is reported ended once the caller
        // closes it.
        let runtime_directory = build_test_runtime_directory();
        let session_id = SessionId::new();
        let test_remote_listener = start_test_remote_listener(LocatedSession {
            runtime_directory: runtime_directory.path().to_path_buf(),
            session_id,
        });
        let remote_link = connect_test_remote_client(&test_remote_listener);

        let (mut reader, mut writer) = remote_client::attach_remote_session(
            remote_link,
            SessionSelector::SessionId(session_id),
            Duration::from_secs(30),
        )
        .expect("the attach request is written");
        writer
            .send(&IpcRequest {
                request_id: 2,
                request_kind: IpcRequestKind::Prepare(Box::new(IpcRequestKind::Discovery)),
            })
            .expect("the Prepare follows the Attach at once");
        let forwarded_answer_result = remote_client::read_forwarded_hello_answer(
            &mut reader,
            &test_remote_listener.remote_listen_address,
            &SessionSelector::SessionId(session_id),
        );

        let Err(remote_client::DialError::Refused(koshi_link::error::CliError::Runtime { detail })) =
            forwarded_answer_result
        else {
            panic!("expected a refusal, got {forwarded_answer_result:?}");
        };
        assert_eq!(
            detail,
            format!(
                "session {session_id} did not answer on {}",
                test_remote_listener.remote_listen_address
            )
        );
        drop(reader);
        drop(writer);
        assert_eq!(
            test_remote_listener
                .ended_connection_id_receiver
                .recv_timeout(BRIDGE_END_TIMEOUT_DURATION),
            Ok(7),
            "the connection is reported ended"
        );
    }

    /// Attach to a running session through a listener with an Attach naming
    /// `link_timeout_ms`, read the session's Hello answer, send no byte for
    /// `SILENCE_PAST_TIMEOUT_DURATION` past `ADMITTED_FRAME_TIMEOUT_DURATION`,
    /// then send a Discovery.
    ///
    /// # Panics
    ///
    /// Panics unless the session answers that Discovery, through the bridge,
    /// with its own overview.
    fn assert_discovery_after_admitted_frame_silence_is_answered(link_timeout_ms: Option<u32>) {
        let running_session = RunningSession::start_running_session();
        let test_remote_listener =
            start_test_remote_listener(running_session.get_located_session());
        let remote_client::RemoteLink {
            mut frame_reader,
            mut frame_writer,
            ..
        } = connect_test_remote_client(&test_remote_listener);
        frame_writer
            .send(&RemoteClientFrame::Attach {
                session_selector: SessionSelector::SessionId(running_session.session_id),
                link_timeout_ms,
            })
            .expect("the attach request is written");
        let _hello_response: IpcResponse = read_bridged_hello_answer(&mut frame_reader);

        std::thread::sleep(ADMITTED_FRAME_TIMEOUT_DURATION + SILENCE_PAST_TIMEOUT_DURATION);
        frame_writer
            .send(&IpcRequest {
                request_id: 2,
                request_kind: IpcRequestKind::Discovery,
            })
            .expect("the Discovery request is written");
        frame_reader.set_deadline(Some(Instant::now() + BRIDGE_END_TIMEOUT_DURATION));

        let discovery_response: IpcResponse = frame_reader
            .recv()
            .expect("the session answers the Discovery");
        assert_eq!(discovery_response.request_id, Some(2));
        match discovery_response.answer_result {
            IpcResult::Overview(session_overview) => assert_eq!(
                session_overview.session.session_id,
                running_session.session_id
            ),
            unexpected_response => {
                panic!("the Discovery was answered with {unexpected_response:?}")
            }
        }
    }

    #[test]
    fn a_bridge_whose_attach_names_no_timeout_answers_after_the_admitted_frame_timeout() {
        assert_discovery_after_admitted_frame_silence_is_answered(None);
    }

    #[test]
    fn a_first_request_inside_a_link_timeout_longer_than_the_admitted_frame_timeout_is_answered() {
        // 30000 ms, longer than the 20 s admitted-frame timeout.
        assert_discovery_after_admitted_frame_silence_is_answered(Some(30_000));
    }

    #[test]
    fn a_first_request_sent_past_the_link_timeout_after_the_hello_answer_reaches_the_session() {
        // The client reads the session's Hello answer, then sends its session
        // Attach `SILENCE_PAST_TIMEOUT_DURATION` past its 1 s link timeout, as a
        // client whose round trip to the server takes that long does. The
        // session's answer to that Attach arrives through the bridge.
        let running_session = RunningSession::start_running_session();
        let test_remote_listener =
            start_test_remote_listener(running_session.get_located_session());
        let remote_link = connect_test_remote_client(&test_remote_listener);
        let (mut reader, mut writer) = remote_client::attach_remote_session(
            remote_link,
            SessionSelector::SessionId(running_session.session_id),
            SHORT_LINK_TIMEOUT_DURATION,
        )
        .expect("the attach request is written");
        let _hello_response: IpcResponse = read_bridged_hello_answer(&mut reader);

        std::thread::sleep(SHORT_LINK_TIMEOUT_DURATION + SILENCE_PAST_TIMEOUT_DURATION);
        reader.set_deadline(Some(Instant::now() + BRIDGE_END_TIMEOUT_DURATION));
        send_committed_attach(
            &mut reader,
            &mut writer,
            Some(MIN_LINK_TIMEOUT_MS),
            koshi_ipc::protocol::GraphicsCapabilities::default(),
        );

        let attach_response: IpcResponse = reader.recv().expect("the session answers the attach");
        assert_eq!(attach_response.request_id, Some(2));
        match attach_response.answer_result {
            IpcResult::Attached { session_id, .. } => {
                assert_eq!(session_id, running_session.session_id);
            }
            unexpected_response => panic!("the Attach was answered with {unexpected_response:?}"),
        }
    }

    #[test]
    fn an_attach_naming_a_link_timeout_below_the_minimum_is_refused() {
        // The session is up and reachable: the link timeout of 999 ms is the
        // only reason left for the refusal.
        let running_session = RunningSession::start_running_session();
        let test_remote_listener =
            start_test_remote_listener(running_session.get_located_session());
        let remote_client::RemoteLink {
            mut frame_reader,
            mut frame_writer,
            ..
        } = connect_test_remote_client(&test_remote_listener);

        frame_writer
            .send(&RemoteClientFrame::Attach {
                session_selector: SessionSelector::SessionId(running_session.session_id),
                link_timeout_ms: Some(MIN_LINK_TIMEOUT_MS - 1),
            })
            .expect("the attach request is written");

        let refusal_frame: RemoteServerFrame = frame_reader
            .recv()
            .expect("the listener answers the attach");
        assert_eq!(
            refusal_frame,
            RemoteServerFrame::Refused {
                message: REMOTE_REFUSED.to_string(),
                remote_protocol_version: None,
                server_remote_protocol_versions: None,
            }
        );
        drop(frame_reader);
        drop(frame_writer);
        assert_eq!(
            test_remote_listener
                .ended_connection_id_receiver
                .recv_timeout(BRIDGE_END_TIMEOUT_DURATION)
                .expect("the refused connection is reported ended"),
            7
        );
    }

    #[test]
    fn a_bridged_client_that_sends_nothing_for_its_link_timeout_is_cut_and_reported_ended() {
        // The client sends one Discovery after the session's Hello answer, then
        // nothing, and the session sends nothing after its Discovery answer.
        // The connection is reported ended no sooner than the link timeout,
        // less `MAX_EARLY_TIMEOUT_DURATION`, after the Discovery was sent, and
        // the client's link reads the end of the stream.
        let running_session = RunningSession::start_running_session();
        let test_remote_listener =
            start_test_remote_listener(running_session.get_located_session());
        let remote_link = connect_test_remote_client(&test_remote_listener);
        let (mut reader, mut writer) = remote_client::attach_remote_session(
            remote_link,
            SessionSelector::SessionId(running_session.session_id),
            SHORT_LINK_TIMEOUT_DURATION,
        )
        .expect("the attach request is written");
        let _hello_response: IpcResponse = read_bridged_hello_answer(&mut reader);

        let discovery_sent_at = Instant::now();
        writer
            .send(&IpcRequest {
                request_id: 2,
                request_kind: IpcRequestKind::Discovery,
            })
            .expect("the Discovery request is written");
        let discovery_response: IpcResponse =
            reader.recv().expect("the session answers the Discovery");

        assert_eq!(discovery_response.request_id, Some(2));
        assert_eq!(
            test_remote_listener
                .ended_connection_id_receiver
                .recv_timeout(BRIDGE_END_TIMEOUT_DURATION)
                .expect("the silent bridge is reported ended"),
            7
        );
        let bridge_lifetime = discovery_sent_at.elapsed();
        assert!(
            bridge_lifetime >= SHORT_LINK_TIMEOUT_DURATION - MAX_EARLY_TIMEOUT_DURATION,
            "the bridge ended {bridge_lifetime:?} after the Discovery, before its timeout"
        );
        match reader.recv::<IpcResponse>() {
            Err(IpcError::Disconnected) => {}
            unexpected_read_result => {
                panic!("the cut link read {unexpected_read_result:?}")
            }
        }
    }

    #[test]
    fn a_bridged_client_that_takes_no_byte_for_its_link_timeout_is_cut_while_it_keeps_sending() {
        // The session floods the bridge, and the client reads nothing while it
        // sends a ping every `TEST_PING_PAUSE_DURATION`. The connection is
        // reported ended, and the client's next ping fails.
        let flooding_session = FloodingSession::start_flooding_session();
        let test_remote_listener =
            start_test_remote_listener(flooding_session.get_located_session());
        let remote_link = connect_test_remote_client(&test_remote_listener);
        let (_reader, mut writer) = remote_client::attach_remote_session(
            remote_link,
            SessionSelector::SessionId(flooding_session.session_id),
            SHORT_LINK_TIMEOUT_DURATION,
        )
        .expect("the attach request is written");

        let (failed_ping_sender, failed_ping_receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut ping_request_id: u64 = 1;
            loop {
                ping_request_id += 1;
                let ping_request = IpcRequest {
                    request_id: ping_request_id,
                    request_kind: IpcRequestKind::Ping,
                };
                if writer.send(&ping_request).is_err() {
                    let _ = failed_ping_sender.send(());
                    return;
                }
                std::thread::sleep(TEST_PING_PAUSE_DURATION);
            }
        });

        assert_eq!(
            test_remote_listener
                .ended_connection_id_receiver
                .recv_timeout(BRIDGE_END_TIMEOUT_DURATION)
                .expect("the bridge that takes no byte is reported ended"),
            7
        );
        failed_ping_receiver
            .recv_timeout(BRIDGE_END_TIMEOUT_DURATION)
            .expect("a ping after the cut fails");
    }

    #[test]
    fn a_paste_whose_bytes_keep_moving_keeps_the_link_past_its_link_timeout() {
        // The relay carries the client's bytes at 1 KiB every 100 ms. Each
        // 16 KiB TLS record of the paste takes 1.6 s to cross, longer than
        // the 1 s link timeout, while some bytes cross every 100 ms.
        let running_session = RunningSession::start_running_session();
        let test_remote_listener =
            start_test_remote_listener(running_session.get_located_session());
        let relay_address = start_throttled_relay(&test_remote_listener.remote_listen_address);
        let remote_link = connect_test_remote_client_at(&relay_address, &test_remote_listener);
        let (mut reader, mut writer) = remote_client::attach_remote_session(
            remote_link,
            SessionSelector::SessionId(running_session.session_id),
            SHORT_LINK_TIMEOUT_DURATION,
        )
        .expect("the attach request is written");
        let _hello_response: IpcResponse = read_bridged_hello_answer(&mut reader);
        send_committed_attach(
            &mut reader,
            &mut writer,
            Some(MIN_LINK_TIMEOUT_MS),
            koshi_ipc::protocol::GraphicsCapabilities::default(),
        );
        let attach_response: IpcResponse = reader.recv().expect("the session answers the attach");
        let IpcResult::Attached { .. } = attach_response.answer_result else {
            panic!(
                "expected an attach reply, got {:?}",
                attach_response.answer_result
            );
        };
        // The client reads every frame the session writes, as a viewer does.
        std::thread::spawn(
            move || while reader.recv_message_or_binary::<SessionEvent>().is_ok() {},
        );

        let pasted_text = "x".repeat(SLOW_PASTE_BYTE_COUNT);
        let paste_started_at = Instant::now();
        writer
            .send(&ClientRequest {
                request_id: 3,
                typed_at: MachineUptime::read(),
                request_kind: IpcRequestKind::Paste {
                    pasted_text: pasted_text.clone(),
                    painted_input_pane_moved_by_others_count: 0,
                    input_sequence: None,
                },
            })
            .expect("the paste is written");
        // The client then sends a ping every `TEST_PING_PAUSE_DURATION`, as a
        // viewer does.
        std::thread::spawn(move || {
            let ping_request = IpcRequest {
                request_id: 4,
                request_kind: IpcRequestKind::Ping,
            };
            while writer.send(&ping_request).is_ok() {
                std::thread::sleep(TEST_PING_PAUSE_DURATION);
            }
        });
        let pane_write_bytes = running_session.wait_for_settled_pane_write_bytes();
        let paste_duration = paste_started_at.elapsed();

        assert_eq!(pane_write_bytes, vec![pasted_text.into_bytes()]);
        assert!(
            paste_duration > SHORT_LINK_TIMEOUT_DURATION * 2,
            "the paste took {paste_duration:?}, not longer than two link timeouts"
        );
        assert_eq!(
            test_remote_listener.ended_connection_id_receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty),
            "the link stayed up through the paste"
        );
    }
}

/// A writer that records what it was given and the deadline it was handed.
/// An idle timeout is taken and ignored.
struct DeadlineWriter {
    /// Every byte written, in order.
    written_frame_bytes: Vec<u8>,
    /// The deadline last set on this writer.
    deadline: Option<Instant>,
}

impl Write for DeadlineWriter {
    fn write(&mut self, source_bytes: &[u8]) -> io::Result<usize> {
        self.written_frame_bytes.extend_from_slice(source_bytes);
        Ok(source_bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Deadlined for DeadlineWriter {
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    fn set_idle_timeout(&mut self, _idle_timeout: Option<Duration>) {}
}

#[test]
fn a_refusal_written_before_admission_never_outlives_the_admission_window() {
    // A refusal written before admission keeps the admission deadline when
    // that deadline comes first.
    let admission_deadline = Instant::now() + Duration::from_millis(1);
    let mut deadline_writer = DeadlineWriter {
        written_frame_bytes: Vec::new(),
        deadline: Some(admission_deadline),
    };

    send_refusal_with_deadline(
        &mut deadline_writer,
        compute_refusal_deadline(admission_deadline),
    );

    assert_eq!(deadline_writer.deadline, Some(admission_deadline));
    assert_eq!(
        parse_remote_server_frames(&deadline_writer.written_frame_bytes),
        vec![RemoteServerFrame::Refused {
            message: REMOTE_REFUSED.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        }],
        "the refusal frame is written"
    );
}

#[test]
fn a_refusal_after_admission_gets_the_whole_refusal_window() {
    let mut deadline_writer = DeadlineWriter {
        written_frame_bytes: Vec::new(),
        deadline: None,
    };
    let refusal_start_time = Instant::now();

    send_refusal(&mut deadline_writer);

    let assigned_deadline = deadline_writer
        .deadline
        .expect("a refusal is given a deadline");
    assert!(assigned_deadline >= refusal_start_time + REFUSAL_WINDOW_DURATION);
    assert!(assigned_deadline <= Instant::now() + REFUSAL_WINDOW_DURATION);
    assert_eq!(
        parse_remote_server_frames(&deadline_writer.written_frame_bytes),
        vec![RemoteServerFrame::Refused {
            message: REMOTE_REFUSED.to_string(),
            remote_protocol_version: None,
            server_remote_protocol_versions: None,
        }]
    );
}

/// Write an empty resume file for `session_id` in `runtime_directory`, stamped
/// `age_duration` old.
fn write_aged_resume_file(runtime_directory: &Path, session_id: SessionId, age_duration: Duration) {
    std::fs::File::create(koshi_ipc::endpoint::resolve_resume_file_path(
        runtime_directory,
        session_id,
    ))
    .expect("write the resume file")
    .set_modified(std::time::SystemTime::now() - age_duration)
    .expect("age the resume file");
}

#[test]
fn a_bridge_to_a_session_replacing_its_image_opens_once_the_new_image_advertises_its_socket() {
    let runtime_directory = build_test_runtime_directory();
    let located_session = LocatedSession {
        runtime_directory: runtime_directory.path().to_path_buf(),
        session_id: SessionId::new(),
    };
    write_aged_resume_file(
        runtime_directory.path(),
        located_session.session_id,
        Duration::ZERO,
    );
    let new_image_located_session = located_session.clone();
    let new_image_thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        let socket_address = koshi_ipc::endpoint::compute_socket_address(
            &new_image_located_session.runtime_directory,
            new_image_located_session.session_id,
        );
        let session_listener =
            koshi_ipc::transport::Listener::bind(&socket_address).expect("bind the new image");
        let connection_token = ConnectionToken::generate();
        EndpointFile {
            socket_address,
            connection_token: connection_token.clone(),
            process_id: std::process::id(),
        }
        .write_to_path(&EndpointFile::resolve_endpoint_file_path(
            &new_image_located_session.runtime_directory,
            new_image_located_session.session_id,
        ))
        .expect("advertise the new image");
        let mut bridged_connection = session_listener.accept().expect("accept the bridge");
        let bridged_hello: IpcRequest = bridged_connection.recv().expect("read the Hello");
        let (_new_image_reader, mut new_image_writer) = bridged_connection.split_raw();
        new_image_writer
            .write_all(b"new image")
            .expect("write to the bridge");
        (connection_token, bridged_hello, new_image_writer)
    });

    let session_bridge = open_local_session_bridge_across_restart(
        &located_session,
        (MIN_PROTOCOL_VERSION, PROTOCOL_VERSION),
        &build_test_remote_caller(),
    );

    let (connection_token, bridged_hello, _new_image_writer) =
        new_image_thread.join().expect("the new image thread exits");
    let (mut bridge_reader, _bridge_writer, _bridge_read_closer) =
        session_bridge.expect("the bridge opens to the new image");
    let mut bridged_bytes = [0; 9];
    bridge_reader
        .read_exact(&mut bridged_bytes)
        .expect("read from the bridge");
    assert_eq!(&bridged_bytes, b"new image");
    assert_eq!(
        bridged_hello,
        build_bridged_hello(
            connection_token,
            (MIN_PROTOCOL_VERSION, PROTOCOL_VERSION),
            &build_test_remote_caller()
        )
    );
}

#[test]
fn a_bridge_to_a_session_whose_swap_window_passes_with_nothing_advertised_does_not_open() {
    let runtime_directory = build_test_runtime_directory();
    let located_session = LocatedSession {
        runtime_directory: runtime_directory.path().to_path_buf(),
        session_id: SessionId::new(),
    };
    let remaining_window_duration = Duration::from_millis(300);
    let open_started_at = Instant::now();
    write_aged_resume_file(
        runtime_directory.path(),
        located_session.session_id,
        koshi_ipc::endpoint::RESTART_WINDOW_DURATION - remaining_window_duration,
    );

    let session_bridge = open_local_session_bridge_across_restart(
        &located_session,
        (MIN_PROTOCOL_VERSION, PROTOCOL_VERSION),
        &build_test_remote_caller(),
    );

    let open_duration = open_started_at.elapsed();
    assert!(session_bridge.is_none(), "nothing is advertised");
    assert!(
        open_duration >= remaining_window_duration,
        "the open waited {open_duration:?}, less than the window left"
    );
    assert!(
        open_duration < remaining_window_duration + Duration::from_secs(5),
        "the open waited {open_duration:?}, past the window"
    );
}

#[test]
fn a_bridge_to_a_session_that_is_not_replacing_its_image_and_advertises_nothing_does_not_open() {
    let runtime_directory = build_test_runtime_directory();
    let located_session = LocatedSession {
        runtime_directory: runtime_directory.path().to_path_buf(),
        session_id: SessionId::new(),
    };

    let session_bridge = open_local_session_bridge_across_restart(
        &located_session,
        (MIN_PROTOCOL_VERSION, PROTOCOL_VERSION),
        &build_test_remote_caller(),
    );

    assert!(session_bridge.is_none(), "nothing is advertised");
}

#[test]
fn the_remote_server_offers_the_hybrid_post_quantum_key_exchange_alone() {
    let server_config =
        build_remote_server_tls_config(&build_test_certificate()).expect("the TLS config builds");

    let offered_key_exchange_groups: Vec<rustls::NamedGroup> = server_config
        .crypto_provider()
        .kx_groups
        .iter()
        .map(|key_exchange_group| key_exchange_group.name())
        .collect();

    assert_eq!(
        offered_key_exchange_groups,
        [rustls::NamedGroup::X25519MLKEM768]
    );
}

#[test]
fn ending_a_file_service_connection_ends_its_running_call_handler_and_reports_the_end() {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use koshi_ipc::forward_stream::{
        split_stream_socket, CallStreamHandler, ForwardStreamRole, StreamSocket, StreamUrgency,
    };
    use koshi_test_support::tcp_link::build_tcp_link_halves;

    let wait_duration = Duration::from_secs(15);
    let handler_started_count = Arc::new(AtomicUsize::new(0));
    let handler_ended_count = Arc::new(AtomicUsize::new(0));
    let started_for_handler = Arc::clone(&handler_started_count);
    let ended_for_handler = Arc::clone(&handler_ended_count);
    let call_handler: CallStreamHandler =
        Arc::new(move |stream_socket: StreamSocket, _stream_kind| {
            started_for_handler.fetch_add(1, Ordering::SeqCst);
            let ended_in_thread = Arc::clone(&ended_for_handler);
            let spawn_result = std::thread::Builder::new()
                .name("koshi-test-remote-call".to_string())
                .spawn(move || {
                    let mut stream_socket = stream_socket;
                    let mut read_bytes = [0u8; 64];
                    while let Ok(read_byte_count) = stream_socket.read(&mut read_bytes) {
                        if read_byte_count == 0 {
                            break;
                        }
                    }
                    ended_in_thread.fetch_add(1, Ordering::SeqCst);
                });
            spawn_result.is_ok()
        });
    let viewer_engine = ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Viewer, None)
        .expect("the viewer engine is created");
    let router_engine =
        ForwardStreamEngine::try_new_file_service(ForwardStreamRole::Router, Some(call_handler))
            .expect("the router engine is created");
    let link_listener = TcpListener::bind("127.0.0.1:0").expect("bind the link listener");
    let viewer_link_stream = TcpStream::connect(
        link_listener
            .local_addr()
            .expect("the link listener address"),
    )
    .expect("connect the link");
    let (router_link_stream, _) = link_listener.accept().expect("accept the link");
    for (engine, link_stream) in [
        (&viewer_engine, &viewer_link_stream),
        (&router_engine, &router_link_stream),
    ] {
        let claimed_link_generation = engine
            .claim_link_generation()
            .expect("the engine claims a link generation");
        let (frame_reader, frame_writer) = build_tcp_link_halves(link_stream);
        engine
            .attach_link(claimed_link_generation, frame_reader, frame_writer)
            .expect("the link attaches");
    }

    let call_listener = TcpListener::bind("127.0.0.1:0").expect("bind the call listener");
    let mut client_stream = TcpStream::connect(
        call_listener
            .local_addr()
            .expect("the call listener address"),
    )
    .expect("connect the call end");
    let (engine_call_stream, _) = call_listener.accept().expect("accept the call end");
    let split_call_socket = split_stream_socket(StreamSocket::from_tcp_stream(engine_call_stream))
        .expect("the call socket splits");
    viewer_engine
        .open_call_stream(
            split_call_socket,
            StreamUrgency::Foreground,
            koshi_ipc::file_service::FileServiceCall::ListRoots,
        )
        .expect("the call stream opens");
    client_stream.write_all(b"x").expect("the call byte writes");
    let start_deadline = Instant::now() + wait_duration;
    while handler_started_count.load(Ordering::SeqCst) != 1 {
        assert!(
            Instant::now() < start_deadline,
            "the call handler never started"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    let (dispatcher_events_sender, dispatcher_events_receiver) = mpsc::channel::<RouterEvent>();
    end_file_service_connection(&router_engine, &dispatcher_events_sender, 7);

    let end_deadline = Instant::now() + wait_duration;
    while handler_ended_count.load(Ordering::SeqCst) != 1 {
        assert!(
            Instant::now() < end_deadline,
            "the call handler never ended"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    match dispatcher_events_receiver
        .recv_timeout(wait_duration)
        .expect("the end is reported")
    {
        RouterEvent::Admission(AdmissionAsk::RemoveConnection {
            remote_connection_id,
        }) => assert_eq!(remote_connection_id, 7),
        _ => panic!("the reported event is not the connection removal"),
    }
    viewer_engine.close_all();
}
