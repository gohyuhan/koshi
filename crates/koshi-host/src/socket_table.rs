//! Which TCP ports a set of processes listens on, and whether the peer
//! of one accepted socket runs as the current user.
//!
//! One adapter per operating system. Every failure — a missing table
//! row, a process that ended, a token the caller may not read — answers
//! `false` or an empty list. A check that cannot get its answer refuses.

use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, TcpStream};

mod listening_port_scanner;

pub use listening_port_scanner::{ListeningPortScan, ListeningPortScanError, ListeningPortScanner};

#[cfg(test)]
mod tests;

/// Serializes the tests that bind listeners in this test process: a
/// scanner test reads every socket of this process, so no other such
/// test may bind or close one while it runs.
#[cfg(test)]
pub(crate) static LISTENING_PORT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// One listening TCP socket: the port it listens on and the process that
/// owns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListeningTcpPort {
    /// The port the socket listens on.
    pub port: u16,
    /// The process that owns the socket.
    pub process_id: u32,
    /// The local address the socket listens on.
    pub listen_address: IpAddr,
}

/// The address a connection to a socket on `listen_address` dials:
/// `127.0.0.1` for `0.0.0.0`, `::1` for `::`, and the address itself for
/// every other address. Example: `192.0.2.7` gives `192.0.2.7`.
#[must_use]
pub fn compute_listening_port_connect_host(listen_address: IpAddr) -> IpAddr {
    match listen_address {
        IpAddr::V4(address_v4) if address_v4.is_unspecified() => IpAddr::from([127, 0, 0, 1]),
        IpAddr::V6(address_v6) if address_v6.is_unspecified() => {
            IpAddr::from([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
        }
        other_address => other_address,
    }
}

/// Whether `candidate` stands over `standing` for one port. The lower owning
/// process id stands; within one process an IPv4 socket stands over an IPv6
/// one; within one family the lower address stands. Every two distinct
/// sockets of one port compare one way, whatever order a scan reads them in.
/// Example: process 5000 on `127.0.0.2:5173` and `127.0.0.1:5173` gives
/// `127.0.0.1`.
pub(crate) fn should_replace_listening_port(
    candidate: &ListeningTcpPort,
    standing: &ListeningTcpPort,
) -> bool {
    let candidate_rank = (
        candidate.process_id,
        candidate.listen_address.is_ipv6(),
        candidate.listen_address,
    );
    let standing_rank = (
        standing.process_id,
        standing.listen_address.is_ipv6(),
        standing.listen_address,
    );
    candidate_rank < standing_rank
}

/// Whether the peer of `peer_socket` runs as the current user.
#[must_use]
pub fn is_tcp_peer_owned_by_current_user(peer_socket: &TcpStream) -> bool {
    #[cfg(target_os = "linux")]
    {
        linux_adapter::is_tcp_peer_owned_by_current_user(peer_socket)
    }
    #[cfg(target_os = "macos")]
    {
        macos_adapter::is_tcp_peer_owned_by_current_user(peer_socket)
    }
    #[cfg(windows)]
    {
        windows_adapter::is_tcp_peer_owned_by_current_user(peer_socket)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = peer_socket;
        false
    }
}

/// Whether the peer of `peer_socket` is the system account, user id `0`. The
/// kernel connects as this account. macOS only.
#[cfg(target_os = "macos")]
#[must_use]
pub fn is_unix_peer_owned_by_system_account(peer_socket: &std::os::unix::net::UnixStream) -> bool {
    macos_adapter::read_unix_peer_user_id(peer_socket) == Some(0)
}

/// Whether the peer of `peer_socket` runs as the current user. Unix only.
#[cfg(unix)]
#[must_use]
pub fn is_unix_peer_owned_by_current_user(peer_socket: &std::os::unix::net::UnixStream) -> bool {
    #[cfg(target_os = "linux")]
    {
        linux_adapter::is_unix_peer_owned_by_current_user(peer_socket)
    }
    #[cfg(target_os = "macos")]
    {
        macos_adapter::is_unix_peer_owned_by_current_user(peer_socket)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = peer_socket;
        false
    }
}

/// The listening TCP ports of the processes in `process_ids`, in port
/// order. When several of the processes listen on one port, the lowest
/// owning process id stands. A process the socket table does not know
/// contributes nothing.
#[must_use]
pub fn list_listening_tcp_ports_of_processes(process_ids: &HashSet<u32>) -> Vec<ListeningTcpPort> {
    dedupe_listening_ports(list_listening_tcp_ports(process_ids))
}

/// One entry per port in port order: the lowest owning process id
/// stands, and among that process's sockets an IPv4 one stands over
/// an IPv6 one.
pub(crate) fn dedupe_listening_ports(
    listening_ports: Vec<ListeningTcpPort>,
) -> Vec<ListeningTcpPort> {
    let mut standing_port_by_port: BTreeMap<u16, ListeningTcpPort> = BTreeMap::new();
    for listening_port in listening_ports {
        match standing_port_by_port.entry(listening_port.port) {
            std::collections::btree_map::Entry::Vacant(vacant_entry) => {
                vacant_entry.insert(listening_port);
            }
            std::collections::btree_map::Entry::Occupied(mut occupied_entry) => {
                if should_replace_listening_port(&listening_port, occupied_entry.get()) {
                    occupied_entry.insert(listening_port);
                }
            }
        }
    }
    standing_port_by_port.into_values().collect()
}

/// The listening TCP ports of `process_ids`, before the lowest-owner
/// dedupe of [`list_listening_tcp_ports_of_processes`].
fn list_listening_tcp_ports(process_ids: &HashSet<u32>) -> Vec<ListeningTcpPort> {
    #[cfg(target_os = "linux")]
    {
        linux_adapter::list_listening_tcp_ports_of_processes(process_ids)
    }
    #[cfg(target_os = "macos")]
    {
        macos_adapter::list_listening_tcp_ports_of_processes(process_ids)
    }
    #[cfg(windows)]
    {
        windows_adapter::list_listening_tcp_ports_of_processes(process_ids)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = process_ids;
        Vec::new()
    }
}

/// One TCP socket address in table-normalized form: the address bytes
/// (IPv4 in the first four bytes) and the port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) struct TcpSocketTuple {
    /// Whether the address is IPv6.
    pub(crate) is_ipv6: bool,
    /// The address bytes: sixteen for IPv6, the first four for IPv4.
    pub(crate) address: [u8; 16],
    /// The port.
    pub(crate) port: u16,
}

/// One row of an operating system's TCP table: a socket, its two ends,
/// and the process that owns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) struct TcpTableRow {
    /// The socket's local end.
    pub(crate) local_end: TcpSocketTuple,
    /// The socket's remote end.
    pub(crate) remote_end: TcpSocketTuple,
    /// The process that owns the socket.
    pub(crate) process_id: u32,
}

/// The process that owns the peer's socket: the row whose local end is
/// `peer_end` and whose remote end is `local_end`. This process's own
/// accepted socket is the row whose local end is `local_end`; it names
/// this process, never the peer.
#[must_use]
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn find_tcp_peer_process_id(
    table_rows: &[TcpTableRow],
    local_end: TcpSocketTuple,
    peer_end: TcpSocketTuple,
) -> Option<u32> {
    table_rows
        .iter()
        .find(|row| row.local_end == peer_end && row.remote_end == local_end)
        .map(|row| row.process_id)
}

/// The name `socket:[<inode>]` a `/proc/<pid>/fd` link reads for one
/// socket file descriptor of process `process_id`.
#[cfg(target_os = "linux")]
fn read_socket_inode(process_id: u32, file_descriptor_number: i32) -> Option<u64> {
    let fd_link_path = format!("/proc/{process_id}/fd/{file_descriptor_number}");
    let link_target = std::fs::read_link(&fd_link_path).ok()?;
    parse_socket_inode_link(&link_target.to_string_lossy())
}

/// Read the inode number a socket link names: `socket:[<inode>]`.
#[cfg(target_os = "linux")]
fn parse_socket_inode_link(link_target: &str) -> Option<u64> {
    let inode_text = link_target.strip_prefix("socket:[")?.strip_suffix(']')?;
    inode_text.parse().ok()
}

/// One row of `/proc/net/tcp` or `/proc/net/tcp6`: the columns the
/// adapters read, found by header name.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcNetTcpRow {
    /// The local address column, such as `0100007F:1F90`.
    pub(crate) local_address: String,
    /// The remote address column, such as `0100007F:9C40`.
    pub(crate) remote_address: String,
    /// The state column: `0A` listens.
    pub(crate) state: String,
    /// The user id of the socket's owner.
    pub(crate) user_id: u32,
    /// The socket inode.
    pub(crate) inode: u64,
}

/// The listen state `/proc/net/tcp` prints.
#[cfg(target_os = "linux")]
const PROC_NET_TCP_LISTEN_STATE: &str = "0A";

/// Field positions in one `/proc/net/tcp` data row, in the order the
/// kernel prints them (`get_tcp4_sock`/`get_tcp6_sock` in
/// `net/ipv4/tcp_ipv4.c` and `net/ipv6/tcp_ipv6.c`): index 0 is the
/// row number, 1 the local address, 2 the remote address, 3 the state,
/// 4 `tx_queue:rx_queue` as one field, 5 `tr:tm->when` as one field,
/// 6 retrnsmt, 7 the user id, 8 timeout, 9 the inode. The header
/// line's words do not line up with these fields, because the two
/// colon pairs print as one field each while the header names them
/// as two words apiece.
#[cfg(target_os = "linux")]
const PROC_NET_TCP_LOCAL_ADDRESS_FIELD_INDEX: usize = 1;
#[cfg(target_os = "linux")]
const PROC_NET_TCP_REMOTE_ADDRESS_FIELD_INDEX: usize = 2;
#[cfg(target_os = "linux")]
const PROC_NET_TCP_STATE_FIELD_INDEX: usize = 3;
#[cfg(target_os = "linux")]
const PROC_NET_TCP_USER_ID_FIELD_INDEX: usize = 7;
#[cfg(target_os = "linux")]
const PROC_NET_TCP_INODE_FIELD_INDEX: usize = 9;

/// Parse the text of `/proc/net/tcp` or `/proc/net/tcp6`: skip the
/// header line, then read each row's fields by the positions above.
/// A row with fewer fields than the inode position, or with an
/// unparsable user id or inode, is skipped.
#[cfg(target_os = "linux")]
pub(crate) fn parse_proc_net_tcp(table_text: &str) -> Vec<ProcNetTcpRow> {
    let mut lines = table_text.lines();
    let _header_line = lines.next();
    let mut rows = Vec::new();
    for row_line in lines {
        let columns: Vec<&str> = row_line.split_whitespace().collect();
        let (
            Some(&local_address),
            Some(&remote_address),
            Some(&state),
            Some(&user_id_text),
            Some(&inode_text),
        ) = (
            columns.get(PROC_NET_TCP_LOCAL_ADDRESS_FIELD_INDEX),
            columns.get(PROC_NET_TCP_REMOTE_ADDRESS_FIELD_INDEX),
            columns.get(PROC_NET_TCP_STATE_FIELD_INDEX),
            columns.get(PROC_NET_TCP_USER_ID_FIELD_INDEX),
            columns.get(PROC_NET_TCP_INODE_FIELD_INDEX),
        )
        else {
            continue;
        };
        let (Ok(user_id), Ok(inode)) = (user_id_text.parse(), inode_text.parse()) else {
            continue;
        };
        rows.push(ProcNetTcpRow {
            local_address: local_address.to_string(),
            remote_address: remote_address.to_string(),
            state: state.to_string(),
            user_id,
            inode,
        });
    }
    rows
}

/// The port a `/proc/net/tcp` local address names: the hex port after
/// the colon.
#[cfg(target_os = "linux")]
pub(crate) fn parse_proc_net_tcp_local_port(local_address: &str) -> Option<u16> {
    let port_text = local_address.rsplit(':').next()?;
    u32::from_str_radix(port_text, 16).ok()?.try_into().ok()
}

/// The local address a `/proc/net/tcp` local address names: eight hex digits
/// for IPv4, thirty-two for IPv6, each four-byte word in little-endian byte
/// order. Example: `0100007F:1F90` gives `127.0.0.1`.
#[cfg(target_os = "linux")]
pub(crate) fn parse_proc_net_tcp_local_address(local_address: &str) -> Option<IpAddr> {
    let address_text = local_address.rsplit_once(':')?.0;
    let mut address_bytes = [0u8; 16];
    if address_text.len() == 8 {
        let mut reversed_bytes = [0u8; 4];
        parse_proc_net_tcp_address_word(address_text, &mut reversed_bytes)?;
        address_bytes[..4].copy_from_slice(&reversed_bytes);
        return Some(IpAddr::from([
            address_bytes[0],
            address_bytes[1],
            address_bytes[2],
            address_bytes[3],
        ]));
    }
    if address_text.len() != 32 {
        return None;
    }
    for word_index in 0..4 {
        let mut reversed_bytes = [0u8; 4];
        parse_proc_net_tcp_address_word(
            &address_text[word_index * 8..word_index * 8 + 8],
            &mut reversed_bytes,
        )?;
        address_bytes[word_index * 4..word_index * 4 + 4].copy_from_slice(&reversed_bytes);
    }
    Some(IpAddr::from(address_bytes))
}

/// Read one eight-digit `/proc/net/tcp` address word into `reversed_bytes` in
/// network byte order.
#[cfg(target_os = "linux")]
fn parse_proc_net_tcp_address_word(address_word: &str, reversed_bytes: &mut [u8; 4]) -> Option<()> {
    for byte_index in 0..4 {
        let byte_text = &address_word[byte_index * 2..byte_index * 2 + 2];
        reversed_bytes[byte_index] = u8::from_str_radix(byte_text, 16).ok()?;
    }
    reversed_bytes.reverse();
    Some(())
}

/// Format one address as a `/proc/net/tcp` column value: the address
/// hex with each four-byte word in little-endian byte order, a colon,
/// and the port as four hex digits.
#[cfg(target_os = "linux")]
fn format_proc_net_tcp_address(socket_address: std::net::SocketAddr) -> Option<String> {
    match socket_address {
        std::net::SocketAddr::V4(address_v4) => {
            let octets = address_v4.ip().octets();
            Some(format!(
                "{:02X}{:02X}{:02X}{:02X}:{:04X}",
                octets[3],
                octets[2],
                octets[1],
                octets[0],
                address_v4.port()
            ))
        }
        std::net::SocketAddr::V6(address_v6) => {
            let octets = address_v6.ip().octets();
            let mut address_text = String::with_capacity(37);
            for word in octets.chunks_exact(4) {
                address_text.push_str(&format!(
                    "{:02X}{:02X}{:02X}{:02X}",
                    word[3], word[2], word[1], word[0]
                ));
            }
            address_text.push(':');
            address_text.push_str(&format!("{:04X}", address_v6.port()));
            Some(address_text)
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_adapter {
    use super::*;
    use std::os::unix::io::AsRawFd;

    /// Read `/proc/net/tcp` and `/proc/net/tcp6` as rows.
    pub(super) fn read_proc_net_tcp_rows() -> Vec<ProcNetTcpRow> {
        read_proc_net_tcp_rows_checked().unwrap_or_default()
    }

    /// Read `/proc/net/tcp` and `/proc/net/tcp6` as rows. A missing
    /// `/proc/net/tcp6` (a kernel with no IPv6) reads as an empty
    /// table; any other failure names its table.
    pub(super) fn read_proc_net_tcp_rows_checked(
    ) -> Result<Vec<ProcNetTcpRow>, super::listening_port_scanner::ListeningPortScanError> {
        use super::listening_port_scanner::ListeningPortScanError;
        let tcp_table_text = std::fs::read_to_string("/proc/net/tcp")
            .map_err(|_| ListeningPortScanError::TcpTableReadFailed)?;
        let mut rows = parse_proc_net_tcp(&tcp_table_text);
        match std::fs::read_to_string("/proc/net/tcp6") {
            Ok(tcp6_table_text) => rows.extend(parse_proc_net_tcp(&tcp6_table_text)),
            Err(read_error) if read_error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(ListeningPortScanError::Tcp6TableReadFailed),
        }
        Ok(rows)
    }

    /// The current effective user id.
    pub(super) fn read_current_user_id() -> u32 {
        // SAFETY: `geteuid` reads no memory and takes no arguments.
        unsafe { libc::geteuid() }
    }

    pub(super) fn is_tcp_peer_owned_by_current_user(peer_socket: &TcpStream) -> bool {
        let (Ok(local_address), Ok(peer_address)) =
            (peer_socket.local_addr(), peer_socket.peer_addr())
        else {
            return false;
        };
        let (Some(peer_tuple), Some(own_tuple)) = (
            format_proc_net_tcp_address(peer_address),
            format_proc_net_tcp_address(local_address),
        ) else {
            return false;
        };
        // SAFETY: `geteuid` reads no memory and takes no arguments.
        let current_user_id = unsafe { libc::geteuid() };
        read_proc_net_tcp_rows().iter().any(|row| {
            row.local_address == peer_tuple
                && row.remote_address == own_tuple
                && row.user_id == current_user_id
        })
    }

    pub(super) fn is_unix_peer_owned_by_current_user(
        peer_socket: &std::os::unix::net::UnixStream,
    ) -> bool {
        let mut peer_credentials = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut credentials_byte_count = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `peer_credentials` outlives the call, holds `size_of::<ucred>()` bytes, and the length word names that size.
        let getsockopt_result = unsafe {
            libc::getsockopt(
                peer_socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut peer_credentials as *mut libc::ucred).cast::<std::ffi::c_void>(),
                &mut credentials_byte_count,
            )
        };
        // SAFETY: `geteuid` reads no memory and takes no arguments.
        getsockopt_result == 0 && peer_credentials.uid == unsafe { libc::geteuid() }
    }

    pub(super) fn list_listening_tcp_ports_of_processes(
        process_ids: &HashSet<u32>,
    ) -> Vec<ListeningTcpPort> {
        let mut inode_by_process_id: std::collections::HashMap<u64, u32> =
            std::collections::HashMap::new();
        for &process_id in process_ids {
            let fd_directory = match std::fs::read_dir(format!("/proc/{process_id}/fd")) {
                Ok(fd_directory) => fd_directory,
                Err(_) => continue,
            };
            for fd_entry in fd_directory.flatten() {
                let Some(file_name) = fd_entry.file_name().to_str().map(ToString::to_string) else {
                    continue;
                };
                let Ok(file_descriptor_number) = file_name.parse::<i32>() else {
                    continue;
                };
                if let Some(socket_inode) = read_socket_inode(process_id, file_descriptor_number) {
                    inode_by_process_id
                        .entry(socket_inode)
                        .or_insert(process_id);
                }
            }
        }
        let mut listening_ports = Vec::new();
        for row in read_proc_net_tcp_rows() {
            if row.state != PROC_NET_TCP_LISTEN_STATE {
                continue;
            }
            let Some(&process_id) = inode_by_process_id.get(&row.inode) else {
                continue;
            };
            let Some(port) = parse_proc_net_tcp_local_port(&row.local_address) else {
                continue;
            };
            let Some(listen_address) = parse_proc_net_tcp_local_address(&row.local_address) else {
                continue;
            };
            listening_ports.push(ListeningTcpPort {
                port,
                process_id,
                listen_address,
            });
        }
        listening_ports
    }
}

/// The `proc_pidfdinfo` flavor that answers socket information.
#[cfg(target_os = "macos")]
const PROC_PIDFDSOCKETINFO_FLAVOR: libc::c_int = 3;

/// The `proc_pidinfo` flavor that lists a process's file descriptors.
#[cfg(target_os = "macos")]
const PROC_PIDLISTFDS_FLAVOR: libc::c_int = 1;

/// The `proc_pidinfo` flavor that answers a process's BSD information.
#[cfg(target_os = "macos")]
const PROC_PIDTBSDINFO_FLAVOR: libc::c_int = 3;

/// The `proc_listpids` type that lists one user's processes.
#[cfg(target_os = "macos")]
const PROC_UID_ONLY_TYPE: u32 = 4;

/// The file type of a socket descriptor in a `proc_fdinfo` list.
#[cfg(target_os = "macos")]
const PROC_FDTYPE_SOCKET: u32 = 2;

/// The TCP state that listens, from `<netinet/tcp_fsm.h>`.
#[cfg(target_os = "macos")]
const TCP_STATE_LISTEN: i32 = 1;

/// The socket protocols whose info carries `in_sockinfo` addresses.
#[cfg(target_os = "macos")]
const SOCKET_INFO_TCP: i32 = 2;

/// How many bytes one `proc_pidfdinfo` socket answer may occupy. The
/// answer struct holds a union whose largest arm is a Unix socket
/// address; 8192 bytes covers every arm the current headers define.
#[cfg(target_os = "macos")]
const MACOS_SOCKET_INFO_BUFFER_BYTE_COUNT: usize = 8192;

/// The header fields of `struct socket_fdinfo` before its protocol
/// union, mirroring `<sys/proc_info.h>`. Only sizes and the offsets of
/// the fields after the union matter; the union's bytes follow.
#[cfg(target_os = "macos")]
#[repr(C)]
struct MacosSocketFdInfoHead {
    file_info: MacosProcFileInfo,
    socket_info: MacosSocketInfoHead,
}

/// `struct proc_fileinfo` from `<sys/proc_info.h>`.
#[cfg(target_os = "macos")]
#[repr(C)]
struct MacosProcFileInfo {
    open_flags: u32,
    status: u32,
    offset: i64,
    file_type: i32,
    guard_flags: u32,
}

/// `struct vinfo_stat` from `<sys/proc_info.h>`, size and alignment
/// only: no field of it is read.
#[cfg(target_os = "macos")]
#[repr(C)]
struct MacosVinfoStat {
    device: u32,
    mode: u16,
    link_count: u16,
    inode: u64,
    user_id: u32,
    group_id: u32,
    access_time: i64,
    access_time_nanoseconds: i64,
    modification_time: i64,
    modification_time_nanoseconds: i64,
    status_change_time: i64,
    status_change_time_nanoseconds: i64,
    birth_time: i64,
    birth_time_nanoseconds: i64,
    size: i64,
    block_count: i64,
    block_size: i32,
    flags: u32,
    generation: u32,
    device_number: u32,
    reserved: [i64; 2],
}

/// `struct sockbuf_info` from `<sys/proc_info.h>`.
#[cfg(target_os = "macos")]
#[repr(C)]
struct MacosSockbufInfo {
    byte_count: u32,
    high_water_mark: u32,
    memory_byte_count: u32,
    memory_maximum: u32,
    low_water_mark: u32,
    flags: i16,
    timeout: i16,
}

/// `struct socket_info` before its protocol union, from
/// `<sys/proc_info.h>`.
#[cfg(target_os = "macos")]
#[repr(C)]
struct MacosSocketInfoHead {
    stat: MacosVinfoStat,
    socket_handle: u64,
    protocol_control_block: u64,
    socket_type: i32,
    protocol: i32,
    family: i32,
    options: i16,
    linger: i16,
    state: i16,
    queue_length: i16,
    incomplete_queue_length: i16,
    queue_limit: i16,
    timeout: i16,
    error: u16,
    out_of_band_mark: u32,
    receive_buffer: MacosSockbufInfo,
    send_buffer: MacosSockbufInfo,
    kind: i32,
    reserved: u32,
}

/// The start of `struct in_sockinfo` up to and including both
/// addresses, from `<sys/proc_info.h>`.
#[cfg(target_os = "macos")]
#[repr(C)]
struct MacosInSockInfoHead {
    foreign_port: i32,
    local_port: i32,
    generation_count: u64,
    flags: u32,
    flow: u32,
    version_flag: u8,
    time_to_live: u8,
    reserved: u32,
    foreign_address: [u8; 16],
    local_address: [u8; 16],
}

/// The TCP state inside `struct tcp_sockinfo`: after the
/// `in_sockinfo` head and its version-specific tail (16 bytes).
#[cfg(target_os = "macos")]
const MACOS_TCP_STATE_OFFSET_IN_PROTOCOL_UNION: usize =
    std::mem::size_of::<MacosInSockInfoHead>() + 16;

/// One socket's addresses and listen state, as the macOS adapter reads
/// them.
#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MacosSocketAddresses {
    /// The version flag: 1 for IPv4, 2 for IPv6.
    pub(super) version_flag: u8,
    /// The local address bytes as the kernel reports them.
    pub(super) local_address: [u8; 16],
    /// The local port.
    pub(super) local_port: u16,
    /// The foreign address bytes as the kernel reports them.
    pub(super) foreign_address: [u8; 16],
    /// The foreign port.
    pub(super) foreign_port: u16,
    /// The TCP state, or -1 when the socket is not a TCP socket.
    pub(super) tcp_state: i32,
}

/// The listen address `MacosSocketAddresses` names: the last four bytes for
/// version 1 (`in4in6_addr` pads the address4 with three words before it),
/// all sixteen for version 2, in network byte order.
#[cfg(target_os = "macos")]
pub(super) fn macos_listen_address(addresses: &MacosSocketAddresses) -> Option<IpAddr> {
    match addresses.version_flag {
        1 => Some(IpAddr::from([
            addresses.local_address[12],
            addresses.local_address[13],
            addresses.local_address[14],
            addresses.local_address[15],
        ])),
        2 => Some(IpAddr::from(addresses.local_address)),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
mod macos_adapter {
    use super::MacosInSockInfoHead;
    use super::*;
    use std::os::unix::io::AsRawFd;

    /// Read socket information with its kind word: the kind decides
    /// whether the protocol union holds TCP addresses.
    pub(super) fn read_tcp_socket_addresses(
        process_id: i32,
        file_descriptor_number: i32,
    ) -> Option<MacosSocketAddresses> {
        let mut answer_buffer = vec![0u8; MACOS_SOCKET_INFO_BUFFER_BYTE_COUNT];
        // SAFETY: `answer_buffer` is the 8192 bytes the length argument names, and it outlives the call.
        let answer_byte_count = unsafe {
            libc::proc_pidfdinfo(
                process_id,
                file_descriptor_number,
                PROC_PIDFDSOCKETINFO_FLAVOR,
                answer_buffer.as_mut_ptr().cast::<std::ffi::c_void>(),
                MACOS_SOCKET_INFO_BUFFER_BYTE_COUNT as libc::c_int,
            )
        };
        if answer_byte_count < 0 {
            return None;
        }
        let kind_byte_offset = std::mem::size_of::<MacosProcFileInfo>()
            + std::mem::offset_of!(MacosSocketInfoHead, kind);
        let kind_bytes: [u8; 4] = answer_buffer
            .get(kind_byte_offset..kind_byte_offset + 4)?
            .try_into()
            .ok()?;
        if i32::from_ne_bytes(kind_bytes) != SOCKET_INFO_TCP {
            return None;
        }
        let head_byte_count = std::mem::size_of::<MacosSocketFdInfoHead>();
        let protocol_union = answer_buffer.get(head_byte_count..)?;
        // SAFETY: `protocol_union` is the filled `answer_buffer` past the socket-info head; the head struct reads only its first bytes, inside that buffer.
        let in_head: &MacosInSockInfoHead =
            unsafe { &*(protocol_union.as_ptr().cast::<MacosInSockInfoHead>()) };
        let tcp_state_offset = head_byte_count + MACOS_TCP_STATE_OFFSET_IN_PROTOCOL_UNION;
        let tcp_state_bytes: [u8; 4] = answer_buffer
            .get(tcp_state_offset..tcp_state_offset + 4)?
            .try_into()
            .ok()?;
        Some(MacosSocketAddresses {
            version_flag: in_head.version_flag,
            local_address: in_head.local_address,
            local_port: u16::try_from(in_head.local_port)
                .map(|port_word| port_word.swap_bytes())
                .ok()?,
            foreign_address: in_head.foreign_address,
            foreign_port: u16::try_from(in_head.foreign_port)
                .map(|port_word| port_word.swap_bytes())
                .ok()?,
            tcp_state: i32::from_ne_bytes(tcp_state_bytes),
        })
    }

    /// The port and listen address of each listening TCP socket of one
    /// process. Empty when the system does not tell its descriptors.
    pub(super) fn list_listening_sockets_of_process(process_id: i32) -> Vec<(u16, IpAddr)> {
        let mut listening_sockets = Vec::new();
        for (file_descriptor_number, file_type) in list_process_file_descriptors(process_id) {
            if file_type != PROC_FDTYPE_SOCKET {
                continue;
            }
            let Some(addresses) = read_tcp_socket_addresses(process_id, file_descriptor_number)
            else {
                continue;
            };
            if addresses.tcp_state != TCP_STATE_LISTEN {
                continue;
            }
            if let Some(listen_address) = super::macos_listen_address(&addresses) {
                listening_sockets.push((addresses.local_port, listen_address));
            }
        }
        listening_sockets
    }

    /// The process ids of the current user. `None` when the system does not
    /// tell them.
    pub(super) fn list_current_user_process_ids() -> Option<Vec<i32>> {
        // SAFETY: `geteuid` reads no memory and takes no arguments.
        let effective_user_id = unsafe { libc::geteuid() };
        // SAFETY: `proc_listpids` with a null buffer reports the byte count the pid list needs.
        let pid_buffer_byte_count = unsafe {
            libc::proc_listpids(
                PROC_UID_ONLY_TYPE,
                effective_user_id,
                std::ptr::null_mut(),
                0,
            )
        };
        if pid_buffer_byte_count <= 0 {
            return None;
        }
        let pid_count = pid_buffer_byte_count as usize / std::mem::size_of::<i32>();
        let mut pid_buffer = vec![0i32; pid_count];
        // SAFETY: `pid_buffer` holds `pid_buffer_byte_count` bytes of pids, the size the call reported.
        let answer_byte_count = unsafe {
            libc::proc_listpids(
                PROC_UID_ONLY_TYPE,
                effective_user_id,
                pid_buffer.as_mut_ptr().cast::<std::ffi::c_void>(),
                pid_buffer_byte_count,
            )
        };
        if answer_byte_count < 0 {
            return None;
        }
        pid_buffer.retain(|&process_id| process_id > 0);
        Some(pid_buffer)
    }

    /// The file descriptors of one process and their types.
    pub(super) fn list_process_file_descriptors(process_id: i32) -> Vec<(i32, u32)> {
        // SAFETY: `proc_pidinfo` with a null buffer reports the byte count the descriptor list needs.
        let needed_byte_count = unsafe {
            libc::proc_pidinfo(
                process_id,
                PROC_PIDLISTFDS_FLAVOR,
                0,
                std::ptr::null_mut(),
                0,
            )
        };
        if needed_byte_count <= 0 {
            return Vec::new();
        }
        let descriptor_count =
            (needed_byte_count as usize) / std::mem::size_of::<libc::proc_fdinfo>();
        // SAFETY: `descriptors` holds the byte count the sizing call reported, as `proc_fdinfo` values.
        let mut descriptors =
            vec![unsafe { std::mem::zeroed::<libc::proc_fdinfo>() }; descriptor_count];
        // SAFETY: `descriptors` is the byte count the sizing call reported, so the list fits it whole.
        let answer_byte_count = unsafe {
            libc::proc_pidinfo(
                process_id,
                PROC_PIDLISTFDS_FLAVOR,
                0,
                descriptors.as_mut_ptr().cast::<std::ffi::c_void>(),
                needed_byte_count,
            )
        };
        if answer_byte_count < 0 {
            return Vec::new();
        }
        descriptors
            .iter()
            .map(|descriptor| (descriptor.proc_fd, descriptor.proc_fdtype))
            .collect()
    }

    /// The user id one process runs as.
    fn read_process_user_id(process_id: i32) -> Option<u32> {
        let mut bsd_info =
            // SAFETY: `proc_bsdinfo` is plain data with no padding requirement beyond its own alignment.
            unsafe { std::mem::zeroed::<libc::proc_bsdinfo>() };
        // SAFETY: `bsd_info` holds `size_of::<proc_bsdinfo>()` bytes and outlives the call, as the length argument names.
        let answer_byte_count = unsafe {
            libc::proc_pidinfo(
                process_id,
                PROC_PIDTBSDINFO_FLAVOR,
                0,
                (&mut bsd_info as *mut libc::proc_bsdinfo).cast::<std::ffi::c_void>(),
                std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int,
            )
        };
        if answer_byte_count < 0 {
            return None;
        }
        Some(bsd_info.pbi_uid)
    }

    pub(super) fn is_tcp_peer_owned_by_current_user(peer_socket: &TcpStream) -> bool {
        let own_process_id = std::process::id() as i32;
        let Some(own_addresses) =
            read_tcp_socket_addresses(own_process_id, peer_socket.as_raw_fd())
        else {
            return false;
        };
        let Some(peer_owner_process_id) = find_peer_process_id(own_process_id, &own_addresses)
        else {
            return false;
        };
        let Some(peer_user_id) = read_process_user_id(peer_owner_process_id) else {
            return false;
        };
        // SAFETY: `geteuid` reads no memory and takes no arguments.
        peer_user_id == unsafe { libc::geteuid() }
    }

    /// The process of the current user that holds the other end of the
    /// same connection: the socket whose local tuple is this socket's
    /// foreign tuple and whose foreign tuple is this socket's local
    /// tuple. A peer socket no process of this user holds gives
    /// `None`, and the check refuses.
    fn find_peer_process_id(
        _own_process_id: i32,
        own_addresses: &MacosSocketAddresses,
    ) -> Option<i32> {
        for candidate_pid in list_current_user_process_ids()? {
            for (file_descriptor_number, file_type) in list_process_file_descriptors(candidate_pid)
            {
                if file_type != PROC_FDTYPE_SOCKET {
                    continue;
                }
                let Some(candidate_addresses) =
                    read_tcp_socket_addresses(candidate_pid, file_descriptor_number)
                else {
                    continue;
                };
                let is_reciprocal = candidate_addresses.version_flag == own_addresses.version_flag
                    && candidate_addresses.local_address == own_addresses.foreign_address
                    && candidate_addresses.local_port == own_addresses.foreign_port
                    && candidate_addresses.foreign_address == own_addresses.local_address
                    && candidate_addresses.foreign_port == own_addresses.local_port;
                if is_reciprocal {
                    return Some(candidate_pid);
                }
            }
        }
        None
    }

    pub(super) fn is_unix_peer_owned_by_current_user(
        peer_socket: &std::os::unix::net::UnixStream,
    ) -> bool {
        // SAFETY: `geteuid` reads no memory and takes no arguments.
        read_unix_peer_user_id(peer_socket) == Some(unsafe { libc::geteuid() })
    }

    /// The effective user id of the peer when it connected. `None` when the
    /// socket reports none.
    pub(super) fn read_unix_peer_user_id(
        peer_socket: &std::os::unix::net::UnixStream,
    ) -> Option<u32> {
        let mut peer_credentials = libc::xucred {
            cr_version: 0,
            cr_uid: 0,
            cr_ngroups: 0,
            cr_groups: [0; 16],
        };
        let mut credentials_byte_count = std::mem::size_of::<libc::xucred>() as libc::socklen_t;
        // SAFETY: `peer_credentials` outlives the call, holds `size_of::<xucred>()` bytes, and the length word names that size.
        let getsockopt_result = unsafe {
            libc::getsockopt(
                peer_socket.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERCRED,
                (&mut peer_credentials as *mut libc::xucred).cast::<std::ffi::c_void>(),
                &mut credentials_byte_count,
            )
        };
        (getsockopt_result == 0).then_some(peer_credentials.cr_uid)
    }

    pub(super) fn list_listening_tcp_ports_of_processes(
        process_ids: &HashSet<u32>,
    ) -> Vec<ListeningTcpPort> {
        let mut listening_ports = Vec::new();
        for &process_id in process_ids {
            for (port, listen_address) in list_listening_sockets_of_process(process_id as i32) {
                listening_ports.push(ListeningTcpPort {
                    port,
                    process_id,
                    listen_address,
                });
            }
        }
        listening_ports
    }
}

#[cfg(windows)]
mod windows_adapter {
    use super::*;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCP6TABLE_OWNER_PID, MIB_TCPROW_OWNER_PID,
        MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_ALL,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    use windows_sys::Win32::Security::{GetLengthSid, GetTokenInformation, TokenUser, TOKEN_QUERY};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    /// The TCP state that listens.
    pub(super) const TCP_STATE_LISTEN: u32 = 2;

    /// Read the IPv4 owner-pid table rows, or an empty list when the table
    /// does not read.
    pub(super) fn read_ipv4_tcp_rows() -> Vec<MIB_TCPROW_OWNER_PID> {
        read_ipv4_tcp_rows_checked().unwrap_or_default()
    }

    /// Read the IPv4 owner-pid table rows.
    ///
    /// # Errors
    /// The scan error naming this table when it does not read.
    pub(super) fn read_ipv4_tcp_rows_checked(
    ) -> Result<Vec<MIB_TCPROW_OWNER_PID>, super::listening_port_scanner::ListeningPortScanError>
    {
        let mut needed_byte_count: u32 = 0;
        // SAFETY: A null table pointer makes the call report the needed byte count in `needed_byte_count`.
        let first_call_result = unsafe {
            GetExtendedTcpTable(
                std::ptr::null_mut(),
                &mut needed_byte_count,
                0,
                AF_INET as u32,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if first_call_result != 0 && needed_byte_count == 0 {
            return Err(
                super::listening_port_scanner::ListeningPortScanError::Ipv4TcpTableReadFailed,
            );
        }
        let mut table_buffer = vec![0u8; needed_byte_count as usize];
        // SAFETY: `table_buffer` is `needed_byte_count` bytes, the size the sizing call reported.
        let second_call_result = unsafe {
            GetExtendedTcpTable(
                table_buffer.as_mut_ptr().cast::<std::ffi::c_void>(),
                &mut needed_byte_count,
                0,
                AF_INET as u32,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if second_call_result != 0 {
            return Err(
                super::listening_port_scanner::ListeningPortScanError::Ipv4TcpTableReadFailed,
            );
        }
        // SAFETY: `table_buffer` was filled by the call above with `dwNumEntries` rows past its count word.
        let table = unsafe { &*(table_buffer.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>()) };
        let row_count = table.dwNumEntries as usize;
        let first_row_offset = std::mem::size_of::<u32>();
        let row_byte_count = std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
        let mut rows = Vec::with_capacity(row_count);
        for row_index in 0..row_count {
            let row_offset = first_row_offset + row_index * row_byte_count;
            let Some(row_bytes) = table_buffer.get(row_offset..row_offset + row_byte_count) else {
                break;
            };
            // SAFETY: `row_bytes` is one row of the filled table, at the row size the table header implies.
            rows.push(unsafe {
                std::ptr::read_unaligned(row_bytes.as_ptr().cast::<MIB_TCPROW_OWNER_PID>())
            });
        }
        Ok(rows)
    }

    /// Read the IPv6 owner-pid table rows, or an empty list when the table
    /// does not read.
    pub(super) fn read_ipv6_tcp_rows() -> Vec<MIB_TCP6ROW_OWNER_PID> {
        read_ipv6_tcp_rows_checked().unwrap_or_default()
    }

    /// Read the IPv6 owner-pid table rows.
    ///
    /// # Errors
    /// The scan error naming this table when it does not read.
    pub(super) fn read_ipv6_tcp_rows_checked(
    ) -> Result<Vec<MIB_TCP6ROW_OWNER_PID>, super::listening_port_scanner::ListeningPortScanError>
    {
        let mut needed_byte_count: u32 = 0;
        // SAFETY: A null table pointer makes the call report the needed byte count in `needed_byte_count`.
        let first_call_result = unsafe {
            GetExtendedTcpTable(
                std::ptr::null_mut(),
                &mut needed_byte_count,
                0,
                AF_INET6 as u32,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if first_call_result != 0 && needed_byte_count == 0 {
            return Err(
                super::listening_port_scanner::ListeningPortScanError::Ipv6TcpTableReadFailed,
            );
        }
        let mut table_buffer = vec![0u8; needed_byte_count as usize];
        // SAFETY: `table_buffer` is `needed_byte_count` bytes, the size the sizing call reported.
        let second_call_result = unsafe {
            GetExtendedTcpTable(
                table_buffer.as_mut_ptr().cast::<std::ffi::c_void>(),
                &mut needed_byte_count,
                0,
                AF_INET6 as u32,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            )
        };
        if second_call_result != 0 {
            return Err(
                super::listening_port_scanner::ListeningPortScanError::Ipv6TcpTableReadFailed,
            );
        }
        // SAFETY: `table_buffer` was filled by the call above with `dwNumEntries` rows past its count word.
        let table = unsafe { &*(table_buffer.as_ptr().cast::<MIB_TCP6TABLE_OWNER_PID>()) };
        let row_count = table.dwNumEntries as usize;
        let first_row_offset = std::mem::size_of::<u32>();
        let row_byte_count = std::mem::size_of::<MIB_TCP6ROW_OWNER_PID>();
        let mut rows = Vec::with_capacity(row_count);
        for row_index in 0..row_count {
            let row_offset = first_row_offset + row_index * row_byte_count;
            let Some(row_bytes) = table_buffer.get(row_offset..row_offset + row_byte_count) else {
                break;
            };
            // SAFETY: `row_bytes` is one row of the filled table, at the row size the table header implies.
            rows.push(unsafe {
                std::ptr::read_unaligned(row_bytes.as_ptr().cast::<MIB_TCP6ROW_OWNER_PID>())
            });
        }
        Ok(rows)
    }

    /// The port a table row's port word names: the port in network
    /// byte order in the low sixteen bits.
    pub(super) fn read_table_port(port_word: u32) -> u16 {
        u16::from_be(port_word as u16)
    }

    /// The normalized tuple of one IPv4 table end. `dwLocalAddr` and
    /// `dwRemoteAddr` hold the address with its first octet in the low
    /// byte.
    fn ipv4_table_tuple(address_word: u32, port_word: u32) -> TcpSocketTuple {
        let mut address = [0u8; 16];
        address[..4].copy_from_slice(&address_word.to_le_bytes());
        TcpSocketTuple {
            is_ipv6: false,
            address,
            port: read_table_port(port_word),
        }
    }

    /// The normalized tuple of one socket address.
    fn socket_address_tuple(socket_address: std::net::SocketAddr) -> TcpSocketTuple {
        match socket_address {
            std::net::SocketAddr::V4(address_v4) => {
                let mut address = [0u8; 16];
                address[..4].copy_from_slice(&address_v4.ip().octets());
                TcpSocketTuple {
                    is_ipv6: false,
                    address,
                    port: address_v4.port(),
                }
            }
            std::net::SocketAddr::V6(address_v6) => TcpSocketTuple {
                is_ipv6: true,
                address: address_v6.ip().octets(),
                port: address_v6.port(),
            },
        }
    }

    /// The user SID bytes of one process token.
    fn read_token_user_sid_bytes(
        token_handle: windows_sys::Win32::Foundation::HANDLE,
    ) -> Option<Vec<u8>> {
        let mut needed_byte_count: u32 = 0;
        // SAFETY: `needed_byte_count` is 0, so the call reports the size the token information needs.
        let first_call_result = unsafe {
            GetTokenInformation(
                token_handle,
                TokenUser,
                std::ptr::null_mut(),
                0,
                &mut needed_byte_count,
            )
        };
        if first_call_result == 0 && needed_byte_count == 0 {
            return None;
        }
        let mut token_information_buffer = vec![0u8; needed_byte_count as usize];
        // SAFETY: `token_information_buffer` is `needed_byte_count` bytes, the size the sizing call reported.
        let second_call_result = unsafe {
            GetTokenInformation(
                token_handle,
                TokenUser,
                token_information_buffer
                    .as_mut_ptr()
                    .cast::<std::ffi::c_void>(),
                needed_byte_count,
                &mut needed_byte_count,
            )
        };
        if second_call_result == 0 {
            return None;
        }
        // SAFETY: `token_information_buffer` was filled for `TokenUser` at the reported size.
        let token_user = unsafe {
            &*(token_information_buffer
                .as_ptr()
                .cast::<windows_sys::Win32::Security::TOKEN_USER>())
        };
        // SAFETY: `token_user.User.Sid` points into that filled buffer, and `GetLengthSid` reads only the SID it names.
        let sid_length = unsafe { GetLengthSid(token_user.User.Sid) };
        if sid_length == 0 {
            return None;
        }
        // SAFETY: `sid_length` is the byte length `GetLengthSid` reported for the SID in the filled buffer.
        let sid_bytes = unsafe {
            std::slice::from_raw_parts(token_user.User.Sid.cast::<u8>(), sid_length as usize)
        };
        Some(sid_bytes.to_vec())
    }

    /// The user SID bytes of the current process.
    pub(super) fn read_current_user_sid_bytes() -> Option<Vec<u8>> {
        let mut token_handle: windows_sys::Win32::Foundation::HANDLE = std::ptr::null_mut();
        // SAFETY: `GetCurrentProcess` takes no arguments and gives a pseudo handle that needs no closing.
        let open_result =
            unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token_handle) };
        if open_result == 0 {
            return None;
        }
        let sid_bytes = read_token_user_sid_bytes(token_handle);
        // SAFETY: `token_handle` is the handle `OpenProcessToken` returned above, closed here alone.
        unsafe {
            CloseHandle(token_handle);
        }
        sid_bytes
    }

    /// Whether `process_id` runs as the user whose SID bytes are
    /// `current_user_sid_bytes`.
    pub(super) fn is_process_owned_by_sid(process_id: u32, current_user_sid_bytes: &[u8]) -> bool {
        // SAFETY: `OpenProcess` returns a handle this function closes, or null on failure.
        let process_handle =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id) };
        if process_handle.is_null() {
            return false;
        }
        let mut token_handle: windows_sys::Win32::Foundation::HANDLE = std::ptr::null_mut();
        // SAFETY: `process_handle` is the handle `OpenProcess` returned above; its token is read, then both handles close here.
        let open_result =
            unsafe { OpenProcessToken(process_handle, TOKEN_QUERY, &mut token_handle) };
        // SAFETY: `process_handle` is the handle `OpenProcess` returned above, closed here alone.
        unsafe {
            CloseHandle(process_handle);
        }
        if open_result == 0 {
            return false;
        }
        let sid_bytes = read_token_user_sid_bytes(token_handle);
        // SAFETY: `token_handle` is the handle `OpenProcessToken` returned above, closed here alone.
        unsafe {
            CloseHandle(token_handle);
        }
        sid_bytes.is_some_and(|peer_sid_bytes| peer_sid_bytes == current_user_sid_bytes)
    }

    pub(super) fn is_tcp_peer_owned_by_current_user(peer_socket: &TcpStream) -> bool {
        let Ok(local_address) = peer_socket.local_addr() else {
            return false;
        };
        let Ok(peer_address) = peer_socket.peer_addr() else {
            return false;
        };
        let local_end = socket_address_tuple(local_address);
        let peer_end = socket_address_tuple(peer_address);
        let mut table_rows: Vec<TcpTableRow> = Vec::new();
        for row in read_ipv4_tcp_rows() {
            table_rows.push(TcpTableRow {
                local_end: ipv4_table_tuple(row.dwLocalAddr, row.dwLocalPort),
                remote_end: ipv4_table_tuple(row.dwRemoteAddr, row.dwRemotePort),
                process_id: row.dwOwningPid,
            });
        }
        for row in read_ipv6_tcp_rows() {
            table_rows.push(TcpTableRow {
                local_end: TcpSocketTuple {
                    is_ipv6: true,
                    address: row.ucLocalAddr,
                    port: read_table_port(row.dwLocalPort),
                },
                remote_end: TcpSocketTuple {
                    is_ipv6: true,
                    address: row.ucRemoteAddr,
                    port: read_table_port(row.dwRemotePort),
                },
                process_id: row.dwOwningPid,
            });
        }
        let Some(owning_process_id) = find_tcp_peer_process_id(&table_rows, local_end, peer_end)
        else {
            return false;
        };
        let Some(current_user_sid_bytes) = read_current_user_sid_bytes() else {
            return false;
        };
        is_process_owned_by_sid(owning_process_id, &current_user_sid_bytes)
    }

    pub(super) fn list_listening_tcp_ports_of_processes(
        process_ids: &HashSet<u32>,
    ) -> Vec<ListeningTcpPort> {
        let mut listening_ports = Vec::new();
        for row in read_ipv4_tcp_rows() {
            if row.dwState == TCP_STATE_LISTEN && process_ids.contains(&row.dwOwningPid) {
                listening_ports.push(ListeningTcpPort {
                    port: read_table_port(row.dwLocalPort),
                    process_id: row.dwOwningPid,
                    listen_address: IpAddr::from(row.dwLocalAddr.to_le_bytes()),
                });
            }
        }
        for row in read_ipv6_tcp_rows() {
            if row.dwState == TCP_STATE_LISTEN && process_ids.contains(&row.dwOwningPid) {
                listening_ports.push(ListeningTcpPort {
                    port: read_table_port(row.dwLocalPort),
                    process_id: row.dwOwningPid,
                    listen_address: IpAddr::from(row.ucLocalAddr),
                });
            }
        }
        listening_ports
    }
}
