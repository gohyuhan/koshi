//! Tests of the address watch: the message parser of each system over
//! invented messages, the watch thread over socket pairs, and a real watch
//! that starts and stops. The ignored tests add an address to the loopback
//! interface and remove it.

use super::*;

use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

/// How long a test waits for a notice.
const NOTICE_WAIT_DURATION: Duration = Duration::from_secs(10);

fn parse_ip_address(address_text: &str) -> IpAddr {
    address_text.parse().expect("an IP address")
}

#[test]
fn an_address_of_this_machine_is_usable_while_its_port_is_held() {
    let tcp_listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let held_address = tcp_listener.local_addr().expect("the listener address");
    let udp_socket = UdpSocket::bind(held_address).expect("bind the same UDP port");
    assert!(is_address_usable(held_address));
    drop(udp_socket);
    assert!(is_address_usable(held_address));
}

#[test]
fn an_address_of_no_interface_is_not_usable() {
    let absent_address = SocketAddr::new(parse_ip_address("192.0.2.1"), 7654);
    assert!(!is_address_usable(absent_address));
}

#[test]
fn dropping_a_watch_on_another_thread_ends_its_notices() {
    for address_text in ["192.0.2.78", "2001:db8::78", "::ffff:192.0.2.78"] {
        let (notice_sender, notice_receiver) = mpsc::channel();
        let address_watch =
            AddressWatch::start(parse_ip_address(address_text), move |address_notice| {
                let _ = notice_sender.send(address_notice);
            })
            .expect("start the watch");
        std::thread::spawn(move || drop(address_watch))
            .join()
            .expect("the watch ends");
        let last_answer = loop {
            match notice_receiver.try_recv() {
                Ok(AddressNotice::WatchEnded { watch_error }) => {
                    panic!("the watch of {address_text} ended: {watch_error}")
                }
                Ok(_) => {}
                Err(receive_error) => break receive_error,
            }
        };
        assert_eq!(
            last_answer,
            mpsc::TryRecvError::Disconnected,
            "the watch of {address_text} still holds its callback"
        );
    }
}

#[cfg(unix)]
mod unix_tests {
    use super::*;

    use std::cell::RefCell;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::{UnixDatagram, UnixStream};

    use nix::errno::Errno;

    use crate::address_watch::unix_watch::{send_waiting_notices, NoticeSocket, PlatformWatch};

    /// The notice of an invented message: `removed` and `changed` give theirs, and
    /// every other text gives none.
    fn read_text_notice(message_bytes: &[u8]) -> Option<AddressNotice> {
        match message_bytes {
            b"removed" => Some(AddressNotice::AddressRemoved),
            b"changed" => Some(AddressNotice::AddressesChanged),
            _ => None,
        }
    }

    /// Run [`send_waiting_notices`] over `receive_answers`, one for each receive.
    /// Gives its result, the notices it sent, and how many answers it left.
    fn send_scripted_notices(
        receive_answers: &[nix::Result<&[u8]>],
    ) -> (io::Result<()>, Vec<AddressNotice>, usize) {
        let mut remaining_answers = receive_answers.iter();
        let sent_notices = RefCell::new(Vec::new());
        let send_result = send_waiting_notices(
            |message_buffer| {
                let message_bytes = (*remaining_answers.next().expect("a receive answer"))?;
                message_buffer[..message_bytes.len()].copy_from_slice(message_bytes);
                Ok(message_bytes.len())
            },
            read_text_notice,
            &|address_notice| sent_notices.borrow_mut().push(address_notice),
        );
        (
            send_result,
            sent_notices.into_inner(),
            remaining_answers.len(),
        )
    }

    /// Start a watch that reads `socket` with [`read_text_notice`].
    fn start_text_watch(socket: OwnedFd) -> (PlatformWatch, Receiver<AddressNotice>) {
        let (notice_sender, notice_receiver) = mpsc::channel();
        let platform_watch = PlatformWatch::from_notice_sockets(
            vec![NoticeSocket {
                socket,
                read_notice: |message_bytes, _| read_text_notice(message_bytes),
            }],
            parse_ip_address("192.0.2.77"),
            move |address_notice| {
                let _ = notice_sender.send(address_notice);
            },
        )
        .expect("start the watch");
        (platform_watch, notice_receiver)
    }

    #[test]
    fn every_waiting_message_gives_its_notice_until_none_waits() {
        let (send_result, sent_notices, remaining_answer_count) = send_scripted_notices(&[
            Ok(b"changed"),
            Err(Errno::EINTR),
            Ok(b"another address"),
            Ok(b"removed"),
            Err(Errno::EAGAIN),
            Ok(b"changed"),
        ]);
        send_result.expect("the messages are read");
        assert_eq!(
            sent_notices,
            [
                AddressNotice::AddressesChanged,
                AddressNotice::AddressRemoved
            ]
        );
        assert_eq!(remaining_answer_count, 1);
    }

    #[test]
    fn dropped_messages_give_one_removal_after_the_last_waiting_message() {
        let (send_result, sent_notices, remaining_answer_count) = send_scripted_notices(&[
            Err(Errno::ENOBUFS),
            Ok(b"changed"),
            Err(Errno::ENOBUFS),
            Ok(b"changed"),
            Err(Errno::EAGAIN),
        ]);
        send_result.expect("the messages are read");
        assert_eq!(
            sent_notices,
            [
                AddressNotice::AddressesChanged,
                AddressNotice::AddressesChanged,
                AddressNotice::AddressRemoved
            ]
        );
        assert_eq!(remaining_answer_count, 0);
    }

    #[test]
    fn another_receive_error_ends_the_read() {
        let (send_result, sent_notices, remaining_answer_count) =
            send_scripted_notices(&[Ok(b"changed"), Err(Errno::EBADF), Ok(b"changed")]);
        assert_eq!(
            send_result.expect_err("the socket failed").raw_os_error(),
            Some(libc::EBADF)
        );
        assert_eq!(sent_notices, [AddressNotice::AddressesChanged]);
        assert_eq!(remaining_answer_count, 1);
    }

    #[test]
    fn a_message_of_no_bytes_ends_the_read() {
        let (send_result, sent_notices, _) = send_scripted_notices(&[Ok(b"")]);
        assert_eq!(
            send_result.expect_err("the socket closed").kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(sent_notices, []);
    }

    #[test]
    fn a_watch_sends_the_notice_of_each_message_until_it_drops() {
        let (watched_socket, system_socket) = UnixDatagram::pair().expect("a socket pair");
        let (platform_watch, notice_receiver) = start_text_watch(watched_socket.into());
        for (message_text, expected_notice) in [
            ("removed", AddressNotice::AddressRemoved),
            ("changed", AddressNotice::AddressesChanged),
        ] {
            system_socket
                .send(message_text.as_bytes())
                .expect("send the message");
            assert_eq!(
                notice_receiver.recv_timeout(NOTICE_WAIT_DURATION),
                Ok(expected_notice)
            );
        }
        drop(platform_watch);
        assert_eq!(
            notice_receiver.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        );
    }

    #[test]
    fn a_watch_whose_socket_closes_sends_its_end_as_the_last_notice() {
        let (watched_socket, system_socket) = UnixStream::pair().expect("a socket pair");
        let (platform_watch, notice_receiver) = start_text_watch(watched_socket.into());
        drop(system_socket);
        assert_eq!(
            notice_receiver.recv_timeout(NOTICE_WAIT_DURATION),
            Ok(AddressNotice::WatchEnded {
                watch_error: "unexpected end of file".to_string()
            })
        );
        assert_eq!(
            notice_receiver.recv_timeout(NOTICE_WAIT_DURATION),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        drop(platform_watch);
    }
}

#[cfg(target_os = "linux")]
mod linux_tests {
    use super::*;

    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixDatagram;

    use crate::address_watch::platform::{attach_local_route_filter, read_netlink_notice};

    /// One netlink attribute with its padding.
    fn build_attribute(attribute_type: u16, attribute_value: &[u8]) -> Vec<u8> {
        let attribute_byte_count =
            u16::try_from(4 + attribute_value.len()).expect("a short attribute");
        let mut attribute_bytes = Vec::new();
        attribute_bytes.extend(attribute_byte_count.to_ne_bytes());
        attribute_bytes.extend(attribute_type.to_ne_bytes());
        attribute_bytes.extend(attribute_value);
        attribute_bytes.resize(attribute_bytes.len().next_multiple_of(4), 0);
        attribute_bytes
    }

    /// One netlink message: its header, then `message_body`.
    fn build_message(message_type: u16, message_body: &[u8]) -> Vec<u8> {
        let message_byte_count = u32::try_from(16 + message_body.len()).expect("a short message");
        let mut message_bytes = Vec::new();
        message_bytes.extend(message_byte_count.to_ne_bytes());
        message_bytes.extend(message_type.to_ne_bytes());
        message_bytes.extend([0; 10]);
        message_bytes.extend(message_body);
        message_bytes
    }

    /// One IPv4 route message with the route type `route_type`. The destination
    /// is left out for a prefix length of 0.
    fn build_route_message(
        message_type: u16,
        route_type: u8,
        destination: [u8; 4],
        prefix_length: u8,
    ) -> Vec<u8> {
        let mut route_body = vec![
            libc::AF_INET as u8,
            prefix_length,
            0,
            0,
            libc::RT_TABLE_LOCAL,
            libc::RTPROT_KERNEL,
            libc::RT_SCOPE_HOST,
            route_type,
            0,
            0,
            0,
            0,
        ];
        route_body.extend(build_attribute(
            libc::RTA_TABLE,
            &u32::from(libc::RT_TABLE_LOCAL).to_ne_bytes(),
        ));
        if prefix_length > 0 {
            route_body.extend(build_attribute(libc::RTA_DST, &destination));
        }
        build_message(message_type, &route_body)
    }

    /// One IPv6 address message that holds `address_attributes` in order.
    fn build_address_message(message_type: u16, address_attributes: &[(u16, &str)]) -> Vec<u8> {
        let mut address_body = vec![libc::AF_INET6 as u8, 128, 0, 0, 1, 0, 0, 0];
        address_body.extend(build_attribute(libc::IFA_LABEL, b"lo\0"));
        for (attribute_type, address_text) in address_attributes {
            let IpAddr::V6(ipv6_address) = parse_ip_address(address_text) else {
                panic!("{address_text} is not an IPv6 address");
            };
            address_body.extend(build_attribute(*attribute_type, &ipv6_address.octets()));
        }
        build_message(message_type, &address_body)
    }

    #[test]
    fn a_local_route_that_covers_the_address_gives_its_notice() {
        for (destination, prefix_length, followed_address) in [
            ([192, 0, 2, 77], 32, "192.0.2.77"),
            ([127, 0, 0, 0], 8, "127.0.0.2"),
            ([192, 0, 2, 76], 31, "192.0.2.77"),
            ([0, 0, 0, 0], 0, "192.0.2.77"),
        ] {
            for (message_type, expected_notice) in [
                (libc::RTM_NEWROUTE, AddressNotice::AddressesChanged),
                (libc::RTM_DELROUTE, AddressNotice::AddressRemoved),
            ] {
                let route_message =
                    build_route_message(message_type, libc::RTN_LOCAL, destination, prefix_length);
                assert_eq!(
                    read_netlink_notice(&route_message, parse_ip_address(followed_address)),
                    Some(expected_notice),
                    "{destination:?}/{prefix_length} and {followed_address}"
                );
            }
        }
    }

    #[test]
    fn a_local_route_of_another_address_gives_no_notice() {
        for (destination, prefix_length) in [
            ([192, 0, 2, 78], 32),
            ([192, 0, 2, 78], 31),
            ([127, 0, 0, 0], 8),
        ] {
            for message_type in [libc::RTM_NEWROUTE, libc::RTM_DELROUTE] {
                let route_message =
                    build_route_message(message_type, libc::RTN_LOCAL, destination, prefix_length);
                assert_eq!(
                    read_netlink_notice(&route_message, parse_ip_address("192.0.2.77")),
                    None,
                    "{destination:?}/{prefix_length}"
                );
            }
        }
    }

    #[test]
    fn an_ipv6_address_message_gives_the_notice_of_the_interface_address() {
        let followed_ip_address = parse_ip_address("2001:db8::77");
        for (message_type, expected_notice) in [
            (libc::RTM_NEWADDR, AddressNotice::AddressesChanged),
            (libc::RTM_DELADDR, AddressNotice::AddressRemoved),
        ] {
            for (address_attributes, is_followed_address) in [
                (vec![(libc::IFA_ADDRESS, "2001:db8::77")], true),
                (vec![(libc::IFA_ADDRESS, "2001:db8::78")], false),
                (
                    vec![
                        (libc::IFA_LOCAL, "2001:db8::77"),
                        (libc::IFA_ADDRESS, "2001:db8::1"),
                    ],
                    true,
                ),
                (
                    vec![
                        (libc::IFA_LOCAL, "2001:db8::1"),
                        (libc::IFA_ADDRESS, "2001:db8::77"),
                    ],
                    false,
                ),
            ] {
                assert_eq!(
                    read_netlink_notice(
                        &build_address_message(message_type, &address_attributes),
                        followed_ip_address
                    ),
                    is_followed_address.then(|| expected_notice.clone()),
                    "{address_attributes:?}"
                );
            }
        }
    }

    #[test]
    fn a_message_of_another_type_or_family_gives_no_notice() {
        let route_message =
            build_route_message(libc::RTM_DELROUTE, libc::RTN_LOCAL, [192, 0, 2, 77], 32);
        assert_eq!(
            read_netlink_notice(&route_message, parse_ip_address("2001:db8::77")),
            None
        );
        let address_message =
            build_address_message(libc::RTM_DELADDR, &[(libc::IFA_ADDRESS, "2001:db8::77")]);
        assert_eq!(
            read_netlink_notice(&address_message, parse_ip_address("192.0.2.77")),
            None
        );
        assert_eq!(
            read_netlink_notice(
                &build_message(libc::RTM_NEWLINK, &[0; 16]),
                parse_ip_address("192.0.2.77")
            ),
            None
        );
    }

    #[test]
    fn a_message_cut_at_any_byte_gives_a_removal() {
        for (whole_message, followed_address) in [
            (
                build_route_message(libc::RTM_NEWROUTE, libc::RTN_LOCAL, [192, 0, 2, 77], 32),
                "192.0.2.77",
            ),
            (
                build_address_message(libc::RTM_NEWADDR, &[(libc::IFA_ADDRESS, "2001:db8::77")]),
                "2001:db8::77",
            ),
        ] {
            let followed_ip_address = parse_ip_address(followed_address);
            assert_eq!(
                read_netlink_notice(&whole_message, followed_ip_address),
                Some(AddressNotice::AddressesChanged)
            );
            for byte_count in 0..whole_message.len() {
                assert_eq!(
                    read_netlink_notice(&whole_message[..byte_count], followed_ip_address),
                    Some(AddressNotice::AddressRemoved),
                    "{followed_address} cut to {byte_count} bytes"
                );
            }
        }
    }

    #[test]
    fn a_message_whose_fields_do_not_fit_gives_a_removal() {
        let followed_ip_address = parse_ip_address("192.0.2.77");
        let mut long_prefix_message =
            build_route_message(libc::RTM_NEWROUTE, libc::RTN_LOCAL, [192, 0, 2, 77], 32);
        long_prefix_message[17] = 33;
        let mut empty_attribute_message =
            build_route_message(libc::RTM_NEWROUTE, libc::RTN_LOCAL, [192, 0, 2, 77], 32);
        empty_attribute_message[28..30].copy_from_slice(&0u16.to_ne_bytes());
        let mut no_destination_message =
            build_route_message(libc::RTM_NEWROUTE, libc::RTN_LOCAL, [0; 4], 0);
        no_destination_message[17] = 32;
        for malformed_message in [
            long_prefix_message,
            empty_attribute_message,
            no_destination_message,
        ] {
            assert_eq!(
                read_netlink_notice(&malformed_message, followed_ip_address),
                Some(AddressNotice::AddressRemoved),
                "{malformed_message:?}"
            );
        }
    }

    #[test]
    fn the_route_filter_passes_local_routes_alone() {
        let (watched_socket, system_socket) = UnixDatagram::pair().expect("a socket pair");
        let filtered_socket = OwnedFd::from(watched_socket);
        attach_local_route_filter(&filtered_socket).expect("attach the filter");
        let filtered_socket = UnixDatagram::from(filtered_socket);
        filtered_socket
            .set_nonblocking(true)
            .expect("read without waiting");
        let local_message =
            build_route_message(libc::RTM_NEWROUTE, libc::RTN_LOCAL, [192, 0, 2, 77], 32);
        for route_message in [
            build_route_message(libc::RTM_NEWROUTE, libc::RTN_UNICAST, [192, 0, 2, 0], 24),
            local_message.clone(),
            build_route_message(
                libc::RTM_NEWROUTE,
                libc::RTN_BROADCAST,
                [192, 0, 2, 255],
                32,
            ),
        ] {
            system_socket
                .send(&route_message)
                .expect("send the message");
        }
        let mut message_buffer = [0; 256];
        let message_byte_count = filtered_socket
            .recv(&mut message_buffer)
            .expect("the local route message");
        assert_eq!(message_buffer[..message_byte_count], local_message);
        assert_eq!(
            filtered_socket
                .recv(&mut message_buffer)
                .expect_err("no other message waits")
                .kind(),
            io::ErrorKind::WouldBlock
        );
    }
}

#[cfg(target_os = "macos")]
mod macos_tests {
    use super::*;

    use crate::address_watch::platform::{read_kernel_event_notice, read_route_message_notice};

    /// One kernel event with the code `event_code` about `event_address`: the
    /// event header, the interface `lo0`, then the address as the family of
    /// `event_address` holds it.
    fn build_kernel_event(event_code: u32, event_address: &str) -> Vec<u8> {
        let (event_subclass, address_bytes) = match parse_ip_address(event_address) {
            IpAddr::V4(ipv4_address) => (1u32, ipv4_address.octets().to_vec()),
            IpAddr::V6(ipv6_address) => {
                let mut socket_address_bytes = vec![28, 30, 0, 0, 0, 0, 0, 0];
                socket_address_bytes.extend(ipv6_address.octets());
                socket_address_bytes.extend([0; 4]);
                (6, socket_address_bytes)
            }
        };
        let mut event_bytes = Vec::new();
        for header_field in [0, 1, 1, event_subclass, 5, event_code] {
            event_bytes.extend(header_field.to_ne_bytes());
        }
        event_bytes.extend(24u32.to_ne_bytes());
        event_bytes.extend(0u32.to_ne_bytes());
        event_bytes.extend(b"lo\0\0\0\0\0\0\0\0\0\0\0\0\0\0");
        event_bytes.extend(address_bytes);
        event_bytes.resize(event_bytes.len() + 24, 0);
        let event_byte_count = u32::try_from(event_bytes.len()).expect("a short event");
        event_bytes[..4].copy_from_slice(&event_byte_count.to_ne_bytes());
        event_bytes
    }

    #[test]
    fn a_deleted_address_gives_a_removal_only_for_the_followed_address() {
        for (followed_address, other_address) in [
            ("192.0.2.77", "192.0.2.78"),
            ("2001:db8::77", "2001:db8::78"),
        ] {
            let followed_ip_address = parse_ip_address(followed_address);
            assert_eq!(
                read_kernel_event_notice(
                    &build_kernel_event(3, followed_address),
                    followed_ip_address
                ),
                Some(AddressNotice::AddressRemoved)
            );
            assert_eq!(
                read_kernel_event_notice(
                    &build_kernel_event(3, other_address),
                    followed_ip_address
                ),
                Some(AddressNotice::AddressesChanged)
            );
        }
    }

    #[test]
    fn an_added_address_gives_a_change() {
        for followed_address in ["192.0.2.77", "2001:db8::77"] {
            assert_eq!(
                read_kernel_event_notice(
                    &build_kernel_event(1, followed_address),
                    parse_ip_address(followed_address)
                ),
                Some(AddressNotice::AddressesChanged)
            );
        }
    }

    #[test]
    fn the_port_in_use_event_gives_no_notice_for_ipv4_alone() {
        assert_eq!(
            read_kernel_event_notice(
                &build_kernel_event(8, "192.0.2.77"),
                parse_ip_address("192.0.2.77")
            ),
            None
        );
        assert_eq!(
            read_kernel_event_notice(
                &build_kernel_event(8, "2001:db8::77"),
                parse_ip_address("2001:db8::77")
            ),
            Some(AddressNotice::AddressesChanged)
        );
    }

    #[test]
    fn an_event_that_ends_too_early_gives_a_change() {
        for followed_address in ["192.0.2.77", "2001:db8::77"] {
            let whole_event = build_kernel_event(3, followed_address);
            for byte_count in [0, 23, 24, 51] {
                assert_eq!(
                    read_kernel_event_notice(
                        &whole_event[..byte_count],
                        parse_ip_address(followed_address)
                    ),
                    Some(AddressNotice::AddressesChanged),
                    "{followed_address} cut to {byte_count} bytes"
                );
            }
        }
    }

    #[test]
    fn a_route_message_gives_a_change_for_a_new_address_alone() {
        let followed_ip_address = parse_ip_address("2001:db8::77");
        for (message_type, expected_notice) in [
            (libc::RTM_NEWADDR, Some(AddressNotice::AddressesChanged)),
            (libc::RTM_DELADDR, None),
            (libc::RTM_ADD, None),
        ] {
            let message_type = u8::try_from(message_type).expect("a one-byte type");
            assert_eq!(
                read_route_message_notice(&[20, 0, 5, message_type, 0, 0], followed_ip_address),
                expected_notice
            );
        }
        assert_eq!(
            read_route_message_notice(&[20, 0, 5], followed_ip_address),
            None
        );
    }
}

#[cfg(windows)]
mod windows_tests {
    use super::*;

    use windows_sys::Win32::NetworkManagement::IpHelper::{
        MibAddInstance, MibDeleteInstance, MibParameterNotification, MIB_UNICASTIPADDRESS_ROW,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};

    use crate::address_watch::windows_watch::read_row_notice;

    /// One address row that holds `row_address` and no other field.
    fn build_address_row(row_address: &str) -> MIB_UNICASTIPADDRESS_ROW {
        let mut address_row = MIB_UNICASTIPADDRESS_ROW::default();
        match parse_ip_address(row_address) {
            IpAddr::V4(ipv4_address) => {
                address_row.Address.Ipv4.sin_family = AF_INET;
                address_row.Address.Ipv4.sin_addr.S_un.S_addr =
                    u32::from_ne_bytes(ipv4_address.octets());
            }
            IpAddr::V6(ipv6_address) => {
                address_row.Address.Ipv6.sin6_family = AF_INET6;
                address_row.Address.Ipv6.sin6_addr.u.Byte = ipv6_address.octets();
            }
        }
        address_row
    }

    #[test]
    fn a_row_of_the_followed_address_gives_the_notice_of_its_type() {
        for followed_address in ["192.0.2.77", "2001:db8::77"] {
            for (notification_type, expected_notice) in [
                (MibParameterNotification, AddressNotice::AddressesChanged),
                (MibAddInstance, AddressNotice::AddressesChanged),
                (MibDeleteInstance, AddressNotice::AddressRemoved),
            ] {
                assert_eq!(
                    read_row_notice(
                        &build_address_row(followed_address),
                        notification_type,
                        parse_ip_address(followed_address)
                    ),
                    Some(expected_notice),
                    "{followed_address} and type {notification_type}"
                );
            }
        }
    }

    #[test]
    fn a_row_of_another_address_gives_no_notice() {
        for (row_address, followed_address) in [
            ("192.0.2.78", "192.0.2.77"),
            ("2001:db8::78", "2001:db8::77"),
        ] {
            assert_eq!(
                read_row_notice(
                    &build_address_row(row_address),
                    MibDeleteInstance,
                    parse_ip_address(followed_address)
                ),
                None
            );
        }
        assert_eq!(
            read_row_notice(
                &MIB_UNICASTIPADDRESS_ROW::default(),
                MibDeleteInstance,
                parse_ip_address("192.0.2.77")
            ),
            None
        );
    }
}

/// An address on the loopback interface. Dropping it removes the address.
struct LoopbackAddress {
    ip_address: IpAddr,
}

impl LoopbackAddress {
    /// Add `ip_address` to the loopback interface.
    fn add(ip_address: IpAddr) -> LoopbackAddress {
        let command_output = run_loopback_address_command(ip_address, true);
        assert!(
            command_output.status.success(),
            "{ip_address} was not added: {command_output:?}"
        );
        LoopbackAddress { ip_address }
    }
}

impl Drop for LoopbackAddress {
    fn drop(&mut self) {
        let command_output = run_loopback_address_command(self.ip_address, false);
        if !command_output.status.success() {
            eprintln!("{} was not removed: {command_output:?}", self.ip_address);
        }
    }
}

/// Run the command of this system that adds `ip_address` to the loopback
/// interface, or removes it when `is_added` is `false`.
fn run_loopback_address_command(ip_address: IpAddr, is_added: bool) -> Output {
    let prefix_length = if ip_address.is_ipv4() { 32 } else { 128 };
    let command_line = if cfg!(target_os = "macos") {
        match (ip_address, is_added) {
            (IpAddr::V4(_), true) => {
                format!("ifconfig lo0 inet {ip_address} netmask 255.255.255.255 alias")
            }
            (IpAddr::V6(_), true) => {
                format!("ifconfig lo0 inet6 {ip_address} prefixlen 128 alias")
            }
            (IpAddr::V4(_), false) => format!("ifconfig lo0 inet {ip_address} -alias"),
            (IpAddr::V6(_), false) => format!("ifconfig lo0 inet6 {ip_address} -alias"),
        }
    } else if cfg!(windows) {
        let address_family = if ip_address.is_ipv4() { "ipv4" } else { "ipv6" };
        if is_added {
            format!(
                "netsh interface {address_family} add address 1 {ip_address}/{prefix_length} store=active"
            )
        } else {
            format!("netsh interface {address_family} delete address 1 {ip_address} store=active")
        }
    } else {
        let address_action = if is_added { "add" } else { "del" };
        format!("ip address {address_action} {ip_address}/{prefix_length} dev lo")
    };
    let mut command_words = command_line.split(' ');
    Command::new(command_words.next().expect("a program name"))
        .args(command_words)
        .output()
        .expect("run the address command")
}

/// Wait for `expected_notice`, sent while the address was usable when
/// `is_usable_address_required` is `true`. Every other notice is passed over.
fn wait_for_notice(
    notice_receiver: &Receiver<(AddressNotice, bool)>,
    expected_notice: &AddressNotice,
    is_usable_address_required: bool,
) {
    let wait_end = Instant::now() + NOTICE_WAIT_DURATION;
    loop {
        let (address_notice, is_usable) = notice_receiver
            .recv_timeout(wait_end.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|receive_error| panic!("no {expected_notice:?} came: {receive_error}"));
        if address_notice == *expected_notice && (is_usable || !is_usable_address_required) {
            return;
        }
    }
}

/// Start a watch of `watched_ip_address` while its address `ip_address` comes to
/// the loopback interface, goes, and comes again. Each time it comes, a notice
/// arrives while a socket can bind it.
fn check_watch_follows_loopback_address(watched_ip_address: IpAddr, ip_address: IpAddr) {
    let socket_address = SocketAddr::new(ip_address, 0);
    assert!(
        !is_address_usable(socket_address),
        "{ip_address} is an address of this machine before the test"
    );
    let (notice_sender, notice_receiver) = mpsc::channel();
    let _address_watch = AddressWatch::start(watched_ip_address, move |address_notice| {
        let _ = notice_sender.send((address_notice, is_address_usable(socket_address)));
    })
    .expect("start the watch");

    let loopback_address = LoopbackAddress::add(ip_address);
    wait_for_notice(&notice_receiver, &AddressNotice::AddressesChanged, true);

    drop(loopback_address);
    wait_for_notice(&notice_receiver, &AddressNotice::AddressRemoved, false);
    assert!(!is_address_usable(socket_address));

    let _loopback_address = LoopbackAddress::add(ip_address);
    wait_for_notice(&notice_receiver, &AddressNotice::AddressesChanged, true);
}

#[test]
#[ignore = "adds 192.0.2.77 to the loopback interface: run it as root or administrator"]
fn a_watch_follows_an_ipv4_address_that_comes_and_goes() {
    let ip_address = parse_ip_address("192.0.2.77");
    for watched_address in ["192.0.2.77", "::ffff:192.0.2.77"] {
        check_watch_follows_loopback_address(parse_ip_address(watched_address), ip_address);
    }
}

#[test]
#[ignore = "adds 2001:db8::77 to the loopback interface: run it as root or administrator"]
fn a_watch_follows_an_ipv6_address_that_comes_and_goes() {
    let ip_address = parse_ip_address("2001:db8::77");
    check_watch_follows_loopback_address(ip_address, ip_address);
}
