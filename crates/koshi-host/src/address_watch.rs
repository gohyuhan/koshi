//! Following the addresses of this machine: a notice each time the system
//! reports a change of one address or of any, and whether a socket can bind an
//! address now.
//!
//! [`AddressWatch`] waits for the reports of the system and sends an
//! [`AddressNotice`] when they can be about the followed addresses. The reports
//! come from
//! a `NETLINK_ROUTE` socket on Linux, from a kernel event socket for each address
//! family on macOS, with a `PF_ROUTE` socket beside it for IPv6, and from
//! `NotifyUnicastIpAddressChange` on Windows. [`is_address_usable`] binds a
//! socket to the address and closes it.

use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};

#[cfg(unix)]
use unix_watch::PlatformWatch;
#[cfg(windows)]
use windows_watch::PlatformWatch;

#[cfg(test)]
mod tests;

/// Which addresses of this machine an [`AddressWatch`] follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowedAddresses {
    /// Every IPv4 and IPv6 address.
    Every,
    /// This address. An IPv4-mapped IPv6 address names its IPv4 address:
    /// `::ffff:192.0.2.20` follows `192.0.2.20`.
    One(IpAddr),
}

/// What an [`AddressWatch`] tells of the addresses it follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddressNotice {
    /// The system added, changed or removed a followed address, or dropped
    /// reports. On macOS every other event of its address family gives this
    /// notice too, such as the removal of another address. One notice can stand
    /// for several reports, and does not tell whether the machine has the
    /// address now: [`is_address_usable`] does, as it is after the change.
    AddressesChanged,
    /// The watch ended with `watch_error`. No notice comes after this one.
    WatchEnded {
        /// The error of the system, such as `Bad file descriptor (os error 9)`.
        watch_error: String,
    },
}

/// Follows addresses of this machine until it drops.
///
/// Dropping it waits for a running `send_notice` call to return. No notice
/// comes after the drop.
pub struct AddressWatch {
    _platform_watch: PlatformWatch,
}

impl AddressWatch {
    /// Follow `followed_addresses`, and call `send_notice` with each notice, from
    /// a thread other than the caller's.
    ///
    /// `send_notice` must not drop this watch, and must not wait for the
    /// thread that drops it.
    ///
    /// # Errors
    /// The error of the system socket, registration or thread that could not
    /// be made. [`io::ErrorKind::Unsupported`] on a system other than Linux,
    /// macOS and Windows.
    pub fn start(
        followed_addresses: FollowedAddresses,
        send_notice: impl Fn(AddressNotice) + Send + Sync + 'static,
    ) -> io::Result<AddressWatch> {
        let followed_addresses = match followed_addresses {
            FollowedAddresses::One(ip_address) => FollowedAddresses::One(ip_address.to_canonical()),
            FollowedAddresses::Every => FollowedAddresses::Every,
        };
        Ok(AddressWatch {
            _platform_watch: PlatformWatch::start(followed_addresses, send_notice)?,
        })
    }
}

/// Whether a socket can bind the address of `socket_address` now. `false` when
/// the system answers that the address is not available. `true` for every other
/// answer. The port of `socket_address` is not read.
///
/// Example: `127.0.0.1:7654` gives `true` also while another program holds port
/// 7654, and `192.0.2.1:7654` gives `false` on a machine without that address.
#[must_use]
pub fn is_address_usable(socket_address: SocketAddr) -> bool {
    let mut probe_address = socket_address;
    probe_address.set_port(0);
    match UdpSocket::bind(probe_address) {
        Ok(_) => true,
        Err(bind_error) => bind_error.kind() != io::ErrorKind::AddrNotAvailable,
    }
}

/// The `BYTE_COUNT` bytes of `message_bytes` from `byte_offset` on. `None` when
/// the message ends before them.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn read_byte_array<const BYTE_COUNT: usize>(
    message_bytes: &[u8],
    byte_offset: usize,
) -> Option<[u8; BYTE_COUNT]> {
    message_bytes.get(byte_offset..)?.first_chunk().copied()
}

/// The watch thread of Linux and macOS, and the sockets it reads.
#[cfg(unix)]
mod unix_watch {
    use std::io;
    use std::os::fd::{AsFd, AsRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::thread::JoinHandle;

    use nix::errno::Errno;
    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
    use nix::sys::socket::{recv, MsgFlags};

    use super::{platform, AddressNotice, FollowedAddresses};

    /// The byte count of the buffer that holds one message. A longer message
    /// is cut to it.
    const MESSAGE_BUFFER_BYTE_COUNT: usize = 8 * 1024;

    /// Whether one message can be about a change of a followed address.
    pub(super) type AddressChangeCheck = Box<dyn Fn(&[u8]) -> bool + Send>;

    /// A socket that gives one message for each change the system reports.
    pub(super) struct NoticeSocket {
        /// The socket.
        pub(super) socket: OwnedFd,
        /// The check that each message of the socket runs through.
        pub(super) is_address_change: AddressChangeCheck,
    }

    /// The running watch thread. Dropping it ends and joins the thread.
    pub(super) struct PlatformWatch {
        /// The thread ends when this end of the stream closes.
        stop_stream: Option<UnixStream>,
        watch_thread: Option<JoinHandle<()>>,
    }

    impl PlatformWatch {
        /// Open the notice sockets of `followed_addresses` and start the thread
        /// that reads them.
        pub(super) fn start(
            followed_addresses: FollowedAddresses,
            send_notice: impl Fn(AddressNotice) + Send + 'static,
        ) -> io::Result<PlatformWatch> {
            PlatformWatch::from_notice_sockets(
                platform::open_notice_sockets(followed_addresses)?,
                send_notice,
            )
        }

        /// Start the thread that reads `notice_sockets`.
        pub(super) fn from_notice_sockets(
            notice_sockets: Vec<NoticeSocket>,
            send_notice: impl Fn(AddressNotice) + Send + 'static,
        ) -> io::Result<PlatformWatch> {
            let (stop_stream, thread_stop_stream) = UnixStream::pair()?;
            let watch_thread = std::thread::Builder::new()
                .name("koshi-address-watch".to_string())
                .spawn(move || {
                    if let Err(watch_error) =
                        run_watch_loop(&notice_sockets, &thread_stop_stream, &send_notice)
                    {
                        send_notice(AddressNotice::WatchEnded {
                            watch_error: watch_error.to_string(),
                        });
                    }
                })?;
            Ok(PlatformWatch {
                stop_stream: Some(stop_stream),
                watch_thread: Some(watch_thread),
            })
        }
    }

    impl Drop for PlatformWatch {
        fn drop(&mut self) {
            drop(self.stop_stream.take());
            if let Some(watch_thread) = self.watch_thread.take() {
                let _ = watch_thread.join();
            }
        }
    }

    /// Wait for messages on `notice_sockets`, until the other end of
    /// `thread_stop_stream` closes. Send one [`AddressNotice::AddressesChanged`]
    /// for the waiting messages of a socket when [`read_waiting_messages`] finds
    /// a change in them. On Linux, the notice goes out once the change is
    /// complete.
    ///
    /// # Errors
    /// The error of the wait, or of a socket that gives no more messages.
    fn run_watch_loop(
        notice_sockets: &[NoticeSocket],
        thread_stop_stream: &UnixStream,
        send_notice: &impl Fn(AddressNotice),
    ) -> io::Result<()> {
        let mut poll_fds = vec![PollFd::new(thread_stop_stream.as_fd(), PollFlags::POLLIN)];
        for notice_socket in notice_sockets {
            poll_fds.push(PollFd::new(notice_socket.socket.as_fd(), PollFlags::POLLIN));
        }
        loop {
            match poll(&mut poll_fds, PollTimeout::NONE) {
                Ok(_) => {}
                Err(Errno::EINTR) => continue,
                Err(poll_error) => return Err(poll_error.into()),
            }
            if poll_fds[0].any() != Some(false) {
                return Ok(());
            }
            for notice_socket in notice_sockets {
                let has_address_change = read_waiting_messages(
                    |message_buffer| {
                        recv(
                            notice_socket.socket.as_raw_fd(),
                            message_buffer,
                            MsgFlags::MSG_DONTWAIT,
                        )
                    },
                    |message_bytes| (notice_socket.is_address_change)(message_bytes),
                )?;
                if has_address_change {
                    #[cfg(target_os = "linux")]
                    platform::wait_for_address_change_end();
                    send_notice(AddressNotice::AddressesChanged);
                }
            }
        }
    }

    /// Read each message that `receive_message` gives, until it answers `EAGAIN`:
    /// no message waits. `EINTR` receives again.
    ///
    /// Returns `true` when `is_address_change` holds for a message, or when
    /// `ENOBUFS` says that the system dropped messages.
    ///
    /// # Errors
    /// Every other error of `receive_message`, and
    /// [`io::ErrorKind::UnexpectedEof`] when it gives 0 bytes.
    pub(super) fn read_waiting_messages(
        mut receive_message: impl FnMut(&mut [u8]) -> nix::Result<usize>,
        is_address_change: impl Fn(&[u8]) -> bool,
    ) -> io::Result<bool> {
        let mut message_buffer = [0; MESSAGE_BUFFER_BYTE_COUNT];
        let mut has_address_change = false;
        loop {
            match receive_message(&mut message_buffer) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(message_byte_count) => {
                    if is_address_change(&message_buffer[..message_byte_count]) {
                        has_address_change = true;
                    }
                }
                Err(Errno::EINTR) => {}
                Err(Errno::ENOBUFS) => has_address_change = true,
                Err(Errno::EAGAIN) => return Ok(has_address_change),
                Err(receive_error) => return Err(receive_error.into()),
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::io;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::os::fd::{AsRawFd, OwnedFd};

    use nix::sys::socket::{
        bind, socket, AddressFamily, NetlinkAddr, SockFlag, SockProtocol, SockType,
    };

    use super::unix_watch::NoticeSocket;
    use super::{read_byte_array, FollowedAddresses};

    /// The byte count of `struct nlmsghdr`: the message length (4 bytes), the
    /// type (2), the flags (2), the sequence number (4) and the port id (4).
    const NETLINK_HEADER_BYTE_COUNT: usize = 16;

    /// Where `nlmsg_type`, the type of the message, sits in a netlink message.
    const MESSAGE_TYPE_BYTE_OFFSET: usize = 4;

    /// The byte count of `struct rtmsg`, which starts the body of a route
    /// message. Its second byte is the prefix length of the destination.
    const ROUTE_HEADER_BYTE_COUNT: usize = 12;

    /// Where `rtm_type`, the type of the route, sits in a route message.
    const ROUTE_TYPE_BYTE_OFFSET: u32 = 23;

    /// The byte count of `struct ifaddrmsg`, which starts the body of an
    /// address message.
    const ADDRESS_HEADER_BYTE_COUNT: usize = 8;

    /// The byte count of `struct rtattr`, which starts an attribute: its
    /// length with this header (2 bytes) and its type (2).
    const ATTRIBUTE_HEADER_BYTE_COUNT: usize = 4;

    /// Each attribute starts at a multiple of this many bytes.
    const ATTRIBUTE_ALIGNMENT_BYTE_COUNT: usize = 4;

    /// The `NETLINK_ROUTE` socket that reports the changes of
    /// `followed_addresses`. It gives the local routes for one IPv4 address, the
    /// IPv6 addresses for one IPv6 address, and the addresses of both families
    /// for every address.
    pub(super) fn open_notice_sockets(
        followed_addresses: FollowedAddresses,
    ) -> io::Result<Vec<NoticeSocket>> {
        let netlink_socket = socket(
            AddressFamily::Netlink,
            SockType::Raw,
            SockFlag::SOCK_CLOEXEC,
            SockProtocol::NetlinkRoute,
        )?;
        let notice_group = match followed_addresses {
            FollowedAddresses::Every => libc::RTMGRP_IPV4_IFADDR | libc::RTMGRP_IPV6_IFADDR,
            FollowedAddresses::One(IpAddr::V4(_)) => {
                attach_local_route_filter(&netlink_socket)?;
                libc::RTMGRP_IPV4_ROUTE
            }
            FollowedAddresses::One(IpAddr::V6(_)) => libc::RTMGRP_IPV6_IFADDR,
        };
        bind(
            netlink_socket.as_raw_fd(),
            &NetlinkAddr::new(0, notice_group as u32),
        )?;
        Ok(vec![NoticeSocket {
            socket: netlink_socket,
            is_address_change: match followed_addresses {
                FollowedAddresses::Every => Box::new(|_| true),
                FollowedAddresses::One(ip_address) => Box::new(move |message_bytes| {
                    is_netlink_address_change(message_bytes, ip_address)
                }),
            },
        }])
    }

    /// Wait until the change that the kernel reported last is complete. A bind
    /// after this call sees the change. The kernel sends an IPv4 address message before it changes
    /// the local route, and both under its network configuration lock.
    /// `SIOCGIFADDR` takes the same lock. Its answer is not read.
    pub(super) fn wait_for_address_change_end() {
        let Ok(query_socket) = socket(
            AddressFamily::Inet,
            SockType::Datagram,
            SockFlag::SOCK_CLOEXEC,
            None,
        ) else {
            return;
        };
        // SAFETY: all zero bytes are a valid `ifreq`.
        let mut address_query: libc::ifreq = unsafe { std::mem::zeroed() };
        for (name_character, name_byte) in address_query.ifr_name.iter_mut().zip(b"lo") {
            *name_character = *name_byte as libc::c_char;
        }
        // SAFETY: `address_query` is an `ifreq` with a name that ends in a zero
        // byte, live and writable for the call.
        unsafe {
            libc::ioctl(
                query_socket.as_raw_fd(),
                libc::SIOCGIFADDR as _,
                &raw mut address_query,
            );
        }
    }

    /// Make the kernel drop each message for `route_socket` whose route type is
    /// not `RTN_LOCAL`, before it wakes a reader.
    pub(super) fn attach_local_route_filter(route_socket: &OwnedFd) -> io::Result<()> {
        let build_instruction =
            |operation_code: u32, unequal_skip_count: u8, operand: u32| libc::sock_filter {
                code: operation_code as u16,
                jt: 0,
                jf: unequal_skip_count,
                k: operand,
            };
        let mut filter_instructions = [
            // Load the route type.
            build_instruction(
                libc::BPF_LD | libc::BPF_B | libc::BPF_ABS,
                0,
                ROUTE_TYPE_BYTE_OFFSET,
            ),
            // Go on when it is RTN_LOCAL. Skip 1 instruction when it is not.
            build_instruction(
                libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
                1,
                u32::from(libc::RTN_LOCAL),
            ),
            // Keep the whole message.
            build_instruction(libc::BPF_RET | libc::BPF_K, 0, u32::MAX),
            // Drop the message.
            build_instruction(libc::BPF_RET | libc::BPF_K, 0, 0),
        ];
        let filter_program = libc::sock_fprog {
            len: filter_instructions.len() as libc::c_ushort,
            filter: filter_instructions.as_mut_ptr(),
        };
        // SAFETY: `filter_program` holds the pointer and the length of
        // `filter_instructions`, both live for the call, and the length word names
        // the size of `sock_fprog`. The kernel copies the program.
        let attach_answer = unsafe {
            libc::setsockopt(
                route_socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_ATTACH_FILTER,
                (&raw const filter_program).cast(),
                std::mem::size_of::<libc::sock_fprog>() as libc::socklen_t,
            )
        };
        if attach_answer == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Whether one `NETLINK_ROUTE` message is about `followed_ip_address`.
    ///
    /// For an IPv4 address, a route message counts when its destination covers
    /// the address. For an IPv6 address, an address message counts when it
    /// names the address. A message that ends before its type or its address
    /// counts too. Every other message does not.
    pub(super) fn is_netlink_address_change(
        message_bytes: &[u8],
        followed_ip_address: IpAddr,
    ) -> bool {
        let (Some(message_type), Some(message_body)) = (
            read_byte_array(message_bytes, MESSAGE_TYPE_BYTE_OFFSET).map(u16::from_ne_bytes),
            message_bytes.get(NETLINK_HEADER_BYTE_COUNT..),
        ) else {
            return true;
        };
        let is_followed_address = match (message_type, followed_ip_address) {
            (libc::RTM_NEWROUTE | libc::RTM_DELROUTE, IpAddr::V4(followed_ipv4_address)) => {
                is_address_in_route(message_body, followed_ipv4_address)
            }
            (libc::RTM_NEWADDR | libc::RTM_DELADDR, IpAddr::V6(followed_ipv6_address)) => {
                is_address_in_message(message_body, followed_ipv6_address)
            }
            _ => return false,
        };
        is_followed_address.unwrap_or(true)
    }

    /// Whether the destination of the IPv4 route in `route_body` covers
    /// `ipv4_address`. A prefix length of 0 covers every address. `None` when the
    /// message does not hold the destination, or its prefix length is over 32.
    ///
    /// Example: the route `127.0.0.0/8` covers `127.0.0.2`.
    fn is_address_in_route(route_body: &[u8], ipv4_address: Ipv4Addr) -> Option<bool> {
        let prefix_length = u32::from(*route_body.get(1)?);
        if prefix_length == 0 {
            return Some(true);
        }
        let host_bit_count = Ipv4Addr::BITS.checked_sub(prefix_length)?;
        let route_attributes = route_body.get(ROUTE_HEADER_BYTE_COUNT..)?;
        let route_destination = u32::from_be_bytes(read_byte_array(
            find_attribute(route_attributes, libc::RTA_DST)?,
            0,
        )?);
        Some(route_destination >> host_bit_count == ipv4_address.to_bits() >> host_bit_count)
    }

    /// Whether the IPv6 address message in `address_body` is about
    /// `ipv6_address`. The address of the interface is `IFA_LOCAL` when the message
    /// has it, and `IFA_ADDRESS` when it has not. `None` when it has neither.
    fn is_address_in_message(address_body: &[u8], ipv6_address: Ipv6Addr) -> Option<bool> {
        let address_attributes = address_body.get(ADDRESS_HEADER_BYTE_COUNT..)?;
        let interface_address = find_attribute(address_attributes, libc::IFA_LOCAL)
            .or_else(|| find_attribute(address_attributes, libc::IFA_ADDRESS))?;
        Some(read_byte_array(interface_address, 0)? == ipv6_address.octets())
    }

    /// The value of the first attribute of `attribute_type` in
    /// `attribute_bytes`. `None` when there is none, or an attribute before it
    /// ends too early.
    fn find_attribute(attribute_bytes: &[u8], attribute_type: u16) -> Option<&[u8]> {
        let mut remaining_bytes = attribute_bytes;
        loop {
            let attribute_byte_count =
                usize::from(u16::from_ne_bytes(read_byte_array(remaining_bytes, 0)?));
            let found_type = u16::from_ne_bytes(read_byte_array(remaining_bytes, 2)?);
            let attribute_value =
                remaining_bytes.get(ATTRIBUTE_HEADER_BYTE_COUNT..attribute_byte_count)?;
            if found_type == attribute_type {
                return Some(attribute_value);
            }
            remaining_bytes = remaining_bytes
                .get(attribute_byte_count.next_multiple_of(ATTRIBUTE_ALIGNMENT_BYTE_COUNT)..)?;
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    use super::unix_watch::NoticeSocket;
    use super::{read_byte_array, FollowedAddresses};

    /// `KEV_VENDOR_APPLE`: the events of the macOS kernel itself.
    const APPLE_EVENT_VENDOR: u32 = 1;

    /// `KEV_NETWORK_CLASS`: the network events.
    const NETWORK_EVENT_CLASS: u32 = 1;

    /// `KEV_INET_SUBCLASS`: the events of IPv4.
    const IPV4_EVENT_SUBCLASS: u32 = 1;

    /// `KEV_INET6_SUBCLASS`: the events of IPv6.
    const IPV6_EVENT_SUBCLASS: u32 = 6;

    /// `KEV_INET_PORTINUSE`: a program asked for a port that another one holds.
    const IPV4_PORT_IN_USE_EVENT_CODE: u32 = 8;

    /// Where `event_code` sits in `struct kern_event_msg`.
    const EVENT_CODE_BYTE_OFFSET: usize = 20;

    /// Where the message type sits in a `PF_ROUTE` message: after the length (2
    /// bytes) and the version (1).
    const ROUTE_MESSAGE_TYPE_BYTE_OFFSET: usize = 3;

    /// `struct kev_request`: which events a kernel event socket gives.
    #[repr(C)]
    pub(super) struct KernelEventFilter {
        vendor_code: u32,
        event_class: u32,
        event_subclass: u32,
    }

    nix::ioctl_write_ptr!(
        /// `SIOCSKEVFILT`: set which events a kernel event socket gives.
        set_kernel_event_filter,
        b'e',
        2,
        KernelEventFilter
    );

    /// The sockets that report the changes of the addresses of each family that
    /// `followed_addresses` holds: a kernel event socket for each, and a
    /// `PF_ROUTE` socket for IPv6.
    pub(super) fn open_notice_sockets(
        followed_addresses: FollowedAddresses,
    ) -> io::Result<Vec<NoticeSocket>> {
        let (has_ipv4, has_ipv6) = match followed_addresses {
            FollowedAddresses::Every => (true, true),
            FollowedAddresses::One(ip_address) => (ip_address.is_ipv4(), ip_address.is_ipv6()),
        };
        let mut notice_sockets = Vec::new();
        if has_ipv4 {
            notice_sockets.push(NoticeSocket {
                socket: open_kernel_event_socket(IPV4_EVENT_SUBCLASS)?,
                is_address_change: Box::new(is_ipv4_event_address_change),
            });
        }
        if has_ipv6 {
            notice_sockets.push(NoticeSocket {
                socket: open_kernel_event_socket(IPV6_EVENT_SUBCLASS)?,
                is_address_change: Box::new(|_| true),
            });
            notice_sockets.push(NoticeSocket {
                socket: open_raw_socket(libc::PF_ROUTE, libc::AF_INET6)?,
                is_address_change: Box::new(is_route_message_address_change),
            });
        }
        Ok(notice_sockets)
    }

    /// A kernel event socket that gives the network events of `event_subclass`.
    fn open_kernel_event_socket(event_subclass: u32) -> io::Result<OwnedFd> {
        let event_socket = open_raw_socket(libc::PF_SYSTEM, libc::SYSPROTO_EVENT)?;
        let event_filter = KernelEventFilter {
            vendor_code: APPLE_EVENT_VENDOR,
            event_class: NETWORK_EVENT_CLASS,
            event_subclass,
        };
        // SAFETY: `event_filter` has the layout of `struct kev_request` and lives
        // for the call.
        unsafe { set_kernel_event_filter(event_socket.as_raw_fd(), &event_filter) }?;
        Ok(event_socket)
    }

    /// A raw socket of `protocol_family` and `protocol` that closes when this
    /// process runs another program.
    fn open_raw_socket(protocol_family: libc::c_int, protocol: libc::c_int) -> io::Result<OwnedFd> {
        // SAFETY: `socket` takes three numbers and reads no memory of this
        // process.
        let socket_number = unsafe { libc::socket(protocol_family, libc::SOCK_RAW, protocol) };
        if socket_number == -1 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `socket_number` is the open descriptor the call above returned,
        // owned here alone.
        let raw_socket = unsafe { OwnedFd::from_raw_fd(socket_number) };
        // SAFETY: `F_SETFD` takes one number and reads no memory of this process.
        let set_flag_answer =
            unsafe { libc::fcntl(raw_socket.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        if set_flag_answer == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(raw_socket)
    }

    /// Whether one IPv4 kernel event can be about a change of an address: every
    /// event but the one that a port is in use.
    pub(super) fn is_ipv4_event_address_change(event_bytes: &[u8]) -> bool {
        let event_code =
            read_byte_array(event_bytes, EVENT_CODE_BYTE_OFFSET).map(u32::from_ne_bytes);
        event_code != Some(IPV4_PORT_IN_USE_EVENT_CODE)
    }

    /// Whether one `PF_ROUTE` message is an `RTM_NEWADDR`.
    pub(super) fn is_route_message_address_change(message_bytes: &[u8]) -> bool {
        let message_type = message_bytes.get(ROUTE_MESSAGE_TYPE_BYTE_OFFSET);
        message_type
            .is_some_and(|message_type| libc::c_int::from(*message_type) == libc::RTM_NEWADDR)
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
mod platform {
    use std::io;

    use super::unix_watch::NoticeSocket;
    use super::FollowedAddresses;

    pub(super) fn open_notice_sockets(
        _followed_addresses: FollowedAddresses,
    ) -> io::Result<Vec<NoticeSocket>> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// The address change registration of Windows.
#[cfg(windows)]
mod windows_watch {
    use std::ffi::c_void;
    use std::io;
    use std::net::IpAddr;
    use std::sync::Arc;

    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        CancelMibChangeNotify2, NotifyUnicastIpAddressChange, MIB_NOTIFICATION_TYPE,
        MIB_UNICASTIPADDRESS_ROW,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_INET};

    use super::{AddressNotice, FollowedAddresses};
    use crate::host_addresses::decode_socket_address;

    /// What [`receive_address_change`] reads on each call.
    struct WatchContext {
        followed_addresses: FollowedAddresses,
        send_notice: Box<dyn Fn(AddressNotice) + Send + Sync>,
    }

    /// One registration for address changes. Dropping it cancels the
    /// registration, and waits for a running callback to return.
    pub(super) struct PlatformWatch {
        notification_handle: HANDLE,
        watch_context: Arc<WatchContext>,
    }

    // SAFETY: any thread but the one that runs the callback can cancel the
    // registration that the handle names, and the callback never holds the watch.
    unsafe impl Send for PlatformWatch {}
    // SAFETY: a shared watch gives no access to the handle.
    unsafe impl Sync for PlatformWatch {}

    impl PlatformWatch {
        /// Register for the changes of the addresses of each family that
        /// `followed_addresses` holds.
        pub(super) fn start(
            followed_addresses: FollowedAddresses,
            send_notice: impl Fn(AddressNotice) + Send + Sync + 'static,
        ) -> io::Result<PlatformWatch> {
            let address_family = match followed_addresses {
                FollowedAddresses::Every => AF_UNSPEC,
                FollowedAddresses::One(IpAddr::V4(_)) => AF_INET,
                FollowedAddresses::One(IpAddr::V6(_)) => AF_INET6,
            };
            let watch_context = Arc::new(WatchContext {
                followed_addresses,
                send_notice: Box::new(send_notice),
            });
            let mut notification_handle: HANDLE = std::ptr::null_mut();
            // SAFETY: `watch_context` lives until the registration is canceled,
            // and `notification_handle` lives for the call.
            let register_answer = unsafe {
                NotifyUnicastIpAddressChange(
                    address_family,
                    Some(receive_address_change),
                    Arc::as_ptr(&watch_context).cast(),
                    0,
                    &mut notification_handle,
                )
            };
            if register_answer != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(register_answer as i32));
            }
            Ok(PlatformWatch {
                notification_handle,
                watch_context,
            })
        }
    }

    impl Drop for PlatformWatch {
        fn drop(&mut self) {
            // SAFETY: `notification_handle` is the handle that
            // `NotifyUnicastIpAddressChange` gave, canceled here alone.
            let cancel_answer = unsafe { CancelMibChangeNotify2(self.notification_handle) };
            if cancel_answer != ERROR_SUCCESS {
                // The registration can still call back: its context stays
                // allocated.
                std::mem::forget(Arc::clone(&self.watch_context));
            }
        }
    }

    /// The callback of the registration: send
    /// [`AddressNotice::AddressesChanged`] when a followed address was added,
    /// changed or removed.
    ///
    /// # Safety
    /// `caller_context` points at a live [`WatchContext`]. `address_row` is null or
    /// points at a row that lives for the call.
    unsafe extern "system" fn receive_address_change(
        caller_context: *const c_void,
        address_row: *const MIB_UNICASTIPADDRESS_ROW,
        _notification_type: MIB_NOTIFICATION_TYPE,
    ) {
        // SAFETY: the caller promises a live `WatchContext`.
        let watch_context = unsafe { &*caller_context.cast::<WatchContext>() };
        // SAFETY: the caller promises null or a row that lives for the call.
        let Some(address_row) = (unsafe { address_row.as_ref() }) else {
            return;
        };
        let is_followed = match watch_context.followed_addresses {
            FollowedAddresses::Every => true,
            FollowedAddresses::One(ip_address) => is_row_of_address(address_row, ip_address),
        };
        if is_followed {
            (watch_context.send_notice)(AddressNotice::AddressesChanged);
        }
    }

    /// Whether `address_row` holds `ip_address`.
    pub(super) fn is_row_of_address(
        address_row: &MIB_UNICASTIPADDRESS_ROW,
        ip_address: IpAddr,
    ) -> bool {
        // SAFETY: `SOCKADDR_INET` is a union of the socket addresses of both
        // families, and the length is its size.
        let row_ip_address = unsafe {
            decode_socket_address(
                (&raw const address_row.Address).cast(),
                std::mem::size_of::<SOCKADDR_INET>() as i32,
            )
        };
        row_ip_address == Some(ip_address)
    }
}
