//! Repeated scans of the listening TCP ports of a changing set of
//! processes. [`ListeningPortScanner`] holds the owner it resolved for
//! each socket identity at first sight. On Linux and Windows a scan
//! with no new socket and unchanged pane roots reads only the system
//! socket table. On macOS every scan reads the descriptors of the
//! indexed processes. A scan whose table does not read answers the
//! error that names the table.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::IpAddr;

use super::{should_replace_listening_port, ListeningTcpPort};

#[cfg(test)]
mod tests;

/// Why one scan could not read its system table: the table its
/// variant names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListeningPortScanError {
    /// `/proc/net/tcp` did not read.
    #[cfg(target_os = "linux")]
    TcpTableReadFailed,
    /// `/proc/net/tcp6` did not read.
    #[cfg(target_os = "linux")]
    Tcp6TableReadFailed,
    /// The IPv4 owner-pid table did not read.
    #[cfg(windows)]
    Ipv4TcpTableReadFailed,
    /// The IPv6 owner-pid table did not read.
    #[cfg(windows)]
    Ipv6TcpTableReadFailed,
    /// The process table did not read, so no socket could be given its
    /// owner.
    ProcessTableReadFailed,
    /// This operating system has no listening-port table source.
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    UnsupportedPlatform,
}

impl std::fmt::Display for ListeningPortScanError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let table_name = match self {
            #[cfg(target_os = "linux")]
            ListeningPortScanError::TcpTableReadFailed => "/proc/net/tcp",
            #[cfg(target_os = "linux")]
            ListeningPortScanError::Tcp6TableReadFailed => "/proc/net/tcp6",
            #[cfg(windows)]
            ListeningPortScanError::Ipv4TcpTableReadFailed => "the IPv4 TCP table",
            #[cfg(windows)]
            ListeningPortScanError::Ipv6TcpTableReadFailed => "the IPv6 TCP table",
            ListeningPortScanError::ProcessTableReadFailed => "the process table",
            #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
            ListeningPortScanError::UnsupportedPlatform => "this platform's socket table",
        };
        write!(formatter, "{table_name} did not read")
    }
}

impl std::error::Error for ListeningPortScanError {}

/// What one scan found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListeningPortScan<Owner> {
    /// The listening ports of the indexed processes, in port order, each
    /// with its owner.
    pub pane_ports: Vec<(ListeningTcpPort, Owner)>,
    /// For each asked port that a process of the current user listens on, on
    /// a loopback or an unspecified address: that address. A port of another
    /// account, and a port whose account the system does not tell, is absent.
    pub hinted_address_by_port: BTreeMap<u16, IpAddr>,
}

/// A scanner over the listening sockets of a changing set of pane
/// roots. The caller loads the owner of each indexed process through
/// the callback a scan takes, keyed by process id; the callback runs
/// at most once per scan, and only when the scan meets a socket the
/// last scan did not hold or the pane roots changed since the last
/// load — on macOS, on every scan. The owner a load gives a socket is
/// the owner the scanner keeps for that socket identity until the
/// roots change.
#[derive(Debug)]
pub struct ListeningPortScanner<Owner: Clone> {
    /// The owner type this scanner carries, unused on platforms whose
    /// scans read no cached owner.
    owner_type: std::marker::PhantomData<Owner>,
    /// The owning process id and owner resolved for each socket inode
    /// of the last scan. `None` when the owner is not an indexed
    /// process. Linux only.
    #[cfg(target_os = "linux")]
    owner_by_socket_inode: HashMap<u64, Option<(u32, Owner)>>,
    /// The owner resolved for each listening row of the last scan, by
    /// row identity. `None` when the owner is not an indexed process.
    /// Windows only.
    #[cfg(windows)]
    owner_by_listening_row: HashMap<WindowsListeningRowKey, Option<Owner>>,
    /// The pane root process ids of the last owner load. Linux and
    /// Windows only: macOS loads on every scan.
    #[cfg(any(target_os = "linux", windows))]
    last_loaded_root_process_ids: Option<HashSet<u32>>,
    /// The process that held each asked port at the last scan. macOS only.
    #[cfg(target_os = "macos")]
    holder_process_id_by_hinted_port: HashMap<u16, u32>,
}

impl<Owner: Clone> Default for ListeningPortScanner<Owner> {
    fn default() -> ListeningPortScanner<Owner> {
        ListeningPortScanner::new()
    }
}

impl<Owner: Clone> ListeningPortScanner<Owner> {
    /// A scanner that holds no socket of any earlier scan.
    #[must_use]
    pub fn new() -> ListeningPortScanner<Owner> {
        ListeningPortScanner {
            owner_type: std::marker::PhantomData,
            #[cfg(target_os = "linux")]
            owner_by_socket_inode: HashMap::new(),
            #[cfg(windows)]
            owner_by_listening_row: HashMap::new(),
            #[cfg(any(target_os = "linux", windows))]
            last_loaded_root_process_ids: None,
            #[cfg(target_os = "macos")]
            holder_process_id_by_hinted_port: HashMap::new(),
        }
    }

    /// Scan the listening TCP ports whose owner is one of the indexed
    /// processes, in port order, each with its owner. One entry stands
    /// per port: the lowest owning process id stands, and among that
    /// process's sockets an IPv4 one stands over an IPv6 one.
    ///
    /// `pane_root_process_ids` names the roots the indexed processes
    /// hang under. When it differs from the roots of the last load,
    /// every socket resolves again in this scan. `load_owners` reads
    /// the process table and returns each indexed process's owner by
    /// process id, or `None` when the process table did not read.
    ///
    /// `hinted_ports` names ports to look for in every process of the
    /// current user, indexed or not; [`ListeningPortScan::hinted_address_by_port`]
    /// holds the ones found.
    ///
    /// # Errors
    /// [`ListeningPortScanError`] naming the table that did not read. A
    /// process table that did not read leaves every owner the scanner
    /// holds as it was, and the next scan loads again.
    pub fn scan_listening_ports(
        &mut self,
        pane_root_process_ids: &HashSet<u32>,
        hinted_ports: &BTreeSet<u16>,
        load_owners: &mut dyn FnMut() -> Option<HashMap<u32, Owner>>,
    ) -> Result<ListeningPortScan<Owner>, ListeningPortScanError> {
        #[cfg(target_os = "linux")]
        {
            self.scan_listening_ports_linux(pane_root_process_ids, hinted_ports, load_owners)
        }
        #[cfg(windows)]
        {
            self.scan_listening_ports_windows(pane_root_process_ids, hinted_ports, load_owners)
        }
        #[cfg(target_os = "macos")]
        {
            let _ = pane_root_process_ids;
            self.scan_listening_ports_macos(hinted_ports, load_owners)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = pane_root_process_ids;
            let _ = hinted_ports;
            let _ = load_owners;
            Err(ListeningPortScanError::UnsupportedPlatform)
        }
    }

    /// Whether the pane roots changed since the last owner load, or no
    /// load ran yet.
    #[cfg(any(target_os = "linux", windows))]
    fn has_pane_root_change(&self, pane_root_process_ids: &HashSet<u32>) -> bool {
        self.last_loaded_root_process_ids.as_ref() != Some(pane_root_process_ids)
    }

    /// Record `pane_root_process_ids` as the roots of the next load.
    #[cfg(any(target_os = "linux", windows))]
    fn note_pane_roots_loaded(&mut self, pane_root_process_ids: &HashSet<u32>) {
        self.last_loaded_root_process_ids = Some(pane_root_process_ids.clone());
    }

    #[cfg(target_os = "linux")]
    fn scan_listening_ports_linux(
        &mut self,
        pane_root_process_ids: &HashSet<u32>,
        hinted_ports: &BTreeSet<u16>,
        load_owners: &mut dyn FnMut() -> Option<HashMap<u32, Owner>>,
    ) -> Result<ListeningPortScan<Owner>, ListeningPortScanError> {
        use super::linux_adapter;

        let current_user_id = linux_adapter::read_current_user_id();
        let mut socket_by_inode: HashMap<u64, (IpAddr, u16)> = HashMap::new();
        for row in linux_adapter::read_proc_net_tcp_rows_checked()? {
            if row.state != super::PROC_NET_TCP_LISTEN_STATE || row.user_id != current_user_id {
                continue;
            }
            let (Some(listen_address), Some(port)) = (
                super::parse_proc_net_tcp_local_address(&row.local_address),
                super::parse_proc_net_tcp_local_port(&row.local_address),
            ) else {
                continue;
            };
            socket_by_inode.insert(row.inode, (listen_address, port));
        }
        self.owner_by_socket_inode
            .retain(|socket_inode, _| socket_by_inode.contains_key(socket_inode));
        let has_unresolved_socket = socket_by_inode
            .keys()
            .any(|socket_inode| !self.owner_by_socket_inode.contains_key(socket_inode));
        if has_unresolved_socket || self.has_pane_root_change(pane_root_process_ids) {
            let Some(owners_by_process_id) = load_owners() else {
                return Err(ListeningPortScanError::ProcessTableReadFailed);
            };
            self.note_pane_roots_loaded(pane_root_process_ids);
            let mut owner_process_id_by_socket_inode: HashMap<u64, u32> = HashMap::new();
            for &process_id in owners_by_process_id.keys() {
                let Ok(fd_directory) = std::fs::read_dir(format!("/proc/{process_id}/fd")) else {
                    continue;
                };
                for fd_entry in fd_directory.flatten() {
                    let Some(file_name) = fd_entry.file_name().to_str().map(ToString::to_string)
                    else {
                        continue;
                    };
                    let Ok(file_descriptor_number) = file_name.parse::<i32>() else {
                        continue;
                    };
                    if let Some(socket_inode) =
                        super::read_socket_inode(process_id, file_descriptor_number)
                    {
                        owner_process_id_by_socket_inode
                            .entry(socket_inode)
                            .or_insert(process_id);
                    }
                }
            }
            for socket_inode in socket_by_inode.keys() {
                let resolved_owner =
                    owner_process_id_by_socket_inode
                        .get(socket_inode)
                        .and_then(|&process_id| {
                            owners_by_process_id
                                .get(&process_id)
                                .map(|owner| (process_id, owner.clone()))
                        });
                self.owner_by_socket_inode
                    .insert(*socket_inode, resolved_owner);
            }
        }
        let mut listening_ports = Vec::new();
        for (socket_inode, &(listen_address, port)) in &socket_by_inode {
            if let Some(Some((process_id, owner))) = self.owner_by_socket_inode.get(socket_inode) {
                listening_ports.push((
                    ListeningTcpPort {
                        port,
                        process_id: *process_id,
                        listen_address,
                    },
                    owner.clone(),
                ));
            }
        }
        Ok(ListeningPortScan {
            pane_ports: dedupe_listening_port_owners(listening_ports),
            hinted_address_by_port: collect_hinted_addresses(
                hinted_ports,
                socket_by_inode
                    .values()
                    .map(|&(listen_address, port)| (port, listen_address)),
            ),
        })
    }

    #[cfg(windows)]
    fn scan_listening_ports_windows(
        &mut self,
        pane_root_process_ids: &HashSet<u32>,
        hinted_ports: &BTreeSet<u16>,
        load_owners: &mut dyn FnMut() -> Option<HashMap<u32, Owner>>,
    ) -> Result<ListeningPortScan<Owner>, ListeningPortScanError> {
        use super::windows_adapter;

        let mut listening_rows: Vec<WindowsListeningRow> = Vec::new();
        for row in windows_adapter::read_ipv4_tcp_rows_checked()? {
            if row.dwState != windows_adapter::TCP_STATE_LISTEN {
                continue;
            }
            let mut address_bytes = [0u8; 16];
            address_bytes[..4].copy_from_slice(&row.dwLocalAddr.to_le_bytes());
            listening_rows.push(WindowsListeningRow {
                identity: WindowsListeningRowKey {
                    is_ipv6: false,
                    address_bytes,
                    port: windows_adapter::read_table_port(row.dwLocalPort),
                    process_id: row.dwOwningPid,
                },
                listen_address: IpAddr::from(row.dwLocalAddr.to_le_bytes()),
            });
        }
        for row in windows_adapter::read_ipv6_tcp_rows_checked()? {
            if row.dwState != windows_adapter::TCP_STATE_LISTEN {
                continue;
            }
            listening_rows.push(WindowsListeningRow {
                identity: WindowsListeningRowKey {
                    is_ipv6: true,
                    address_bytes: row.ucLocalAddr,
                    port: windows_adapter::read_table_port(row.dwLocalPort),
                    process_id: row.dwOwningPid,
                },
                listen_address: IpAddr::from(row.ucLocalAddr),
            });
        }
        let current_identities: HashSet<WindowsListeningRowKey> = listening_rows
            .iter()
            .map(|listening_row| listening_row.identity)
            .collect();
        self.owner_by_listening_row
            .retain(|identity, _| current_identities.contains(identity));
        let has_unresolved_row = current_identities
            .iter()
            .any(|identity| !self.owner_by_listening_row.contains_key(identity));
        if has_unresolved_row || self.has_pane_root_change(pane_root_process_ids) {
            let Some(owners_by_process_id) = load_owners() else {
                return Err(ListeningPortScanError::ProcessTableReadFailed);
            };
            self.note_pane_roots_loaded(pane_root_process_ids);
            for identity in &current_identities {
                let resolved_owner = owners_by_process_id.get(&identity.process_id).cloned();
                self.owner_by_listening_row
                    .insert(*identity, resolved_owner);
            }
        }
        let mut listening_ports = Vec::new();
        for listening_row in &listening_rows {
            if let Some(Some(owner)) = self.owner_by_listening_row.get(&listening_row.identity) {
                listening_ports.push((
                    ListeningTcpPort {
                        port: listening_row.identity.port,
                        process_id: listening_row.identity.process_id,
                        listen_address: listening_row.listen_address,
                    },
                    owner.clone(),
                ));
            }
        }
        let current_user_sid_bytes = if hinted_ports.is_empty() {
            None
        } else {
            windows_adapter::read_current_user_sid_bytes()
        };
        let hinted_address_by_port = match current_user_sid_bytes {
            Some(current_user_sid_bytes) => collect_hinted_addresses(
                hinted_ports,
                listening_rows
                    .iter()
                    .filter(|listening_row| {
                        hinted_ports.contains(&listening_row.identity.port)
                            && windows_adapter::is_process_owned_by_sid(
                                listening_row.identity.process_id,
                                &current_user_sid_bytes,
                            )
                    })
                    .map(|listening_row| {
                        (listening_row.identity.port, listening_row.listen_address)
                    }),
            ),
            None => BTreeMap::new(),
        };
        Ok(ListeningPortScan {
            pane_ports: dedupe_listening_port_owners(listening_ports),
            hinted_address_by_port,
        })
    }

    #[cfg(target_os = "macos")]
    fn scan_listening_ports_macos(
        &mut self,
        hinted_ports: &BTreeSet<u16>,
        load_owners: &mut dyn FnMut() -> Option<HashMap<u32, Owner>>,
    ) -> Result<ListeningPortScan<Owner>, ListeningPortScanError> {
        let Some(owners_by_process_id) = load_owners() else {
            return Err(ListeningPortScanError::ProcessTableReadFailed);
        };
        let mut listening_ports = Vec::new();
        for (&process_id, owner) in &owners_by_process_id {
            for (port, listen_address) in
                super::macos_adapter::list_listening_sockets_of_process(process_id as i32)
            {
                listening_ports.push((
                    ListeningTcpPort {
                        port,
                        process_id,
                        listen_address,
                    },
                    owner.clone(),
                ));
            }
        }
        let hinted_address_by_port = self.find_hinted_addresses_macos(hinted_ports);
        Ok(ListeningPortScan {
            pane_ports: dedupe_listening_port_owners(listening_ports),
            hinted_address_by_port,
        })
    }

    /// The listen address of each port of `hinted_ports` that a process of
    /// the current user listens on. The process that held a port at the last
    /// scan is read first; every process of the user is read only while a
    /// port is not found there.
    #[cfg(target_os = "macos")]
    fn find_hinted_addresses_macos(
        &mut self,
        hinted_ports: &BTreeSet<u16>,
    ) -> BTreeMap<u16, IpAddr> {
        let mut hinted_address_by_port = BTreeMap::new();
        self.holder_process_id_by_hinted_port
            .retain(|port, _| hinted_ports.contains(port));
        if hinted_ports.is_empty() {
            return hinted_address_by_port;
        }
        let Some(user_process_ids) = super::macos_adapter::list_current_user_process_ids() else {
            return hinted_address_by_port;
        };
        let user_process_ids: BTreeSet<u32> = user_process_ids
            .into_iter()
            .filter_map(|process_id| u32::try_from(process_id).ok())
            .collect();
        let holder_process_ids: BTreeSet<u32> = self
            .holder_process_id_by_hinted_port
            .values()
            .copied()
            .filter(|process_id| user_process_ids.contains(process_id))
            .collect();
        let other_process_ids = user_process_ids.difference(&holder_process_ids);
        for (read_count, &process_id) in holder_process_ids
            .iter()
            .chain(other_process_ids)
            .enumerate()
        {
            if read_count >= holder_process_ids.len()
                && hinted_address_by_port.len() == hinted_ports.len()
            {
                break;
            }
            let found_addresses = collect_hinted_addresses(
                hinted_ports,
                super::macos_adapter::list_listening_sockets_of_process(process_id as i32)
                    .into_iter(),
            );
            for (port, listen_address) in found_addresses {
                self.holder_process_id_by_hinted_port
                    .insert(port, process_id);
                hinted_address_by_port
                    .entry(port)
                    .and_modify(|standing_address| {
                        *standing_address = listen_address.min(*standing_address);
                    })
                    .or_insert(listen_address);
            }
        }
        hinted_address_by_port
    }
}

/// One listening row of the Windows owner-pid tables, as the scanner
/// holds it between scans.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct WindowsListeningRowKey {
    /// Whether the row is IPv6.
    is_ipv6: bool,
    /// The local address bytes: sixteen for IPv6, the first four for IPv4.
    address_bytes: [u8; 16],
    /// The local port.
    port: u16,
    /// The owning process id the row names.
    process_id: u32,
}

/// One listening row with its address as an `IpAddr`.
#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
struct WindowsListeningRow {
    /// The row identity the scanner caches.
    identity: WindowsListeningRowKey,
    /// The local listen address.
    listen_address: IpAddr,
}

/// The address of each port of `hinted_ports` among `listening_sockets` that
/// a connection from this machine reaches: a loopback or an unspecified
/// address. Among several, the lowest stands, so IPv4 stands over IPv6.
fn collect_hinted_addresses(
    hinted_ports: &BTreeSet<u16>,
    listening_sockets: impl Iterator<Item = (u16, IpAddr)>,
) -> BTreeMap<u16, IpAddr> {
    let mut address_by_port: BTreeMap<u16, IpAddr> = BTreeMap::new();
    for (port, listen_address) in listening_sockets {
        let is_local_address =
            listen_address.is_unspecified() || listen_address.to_canonical().is_loopback();
        if !is_local_address || !hinted_ports.contains(&port) {
            continue;
        }
        address_by_port
            .entry(port)
            .and_modify(|standing_address| {
                *standing_address = listen_address.min(*standing_address);
            })
            .or_insert(listen_address);
    }
    address_by_port
}

/// One entry per port in port order, each with its owner: the lowest
/// owning process id stands, and among that process's sockets an IPv4
/// one stands over an IPv6 one.
fn dedupe_listening_port_owners<Owner: Clone>(
    listening_port_owners: Vec<(ListeningTcpPort, Owner)>,
) -> Vec<(ListeningTcpPort, Owner)> {
    let mut standing_port_owner_by_port: std::collections::BTreeMap<
        u16,
        (ListeningTcpPort, Owner),
    > = std::collections::BTreeMap::new();
    for listening_port_owner in listening_port_owners {
        match standing_port_owner_by_port.entry(listening_port_owner.0.port) {
            std::collections::btree_map::Entry::Vacant(vacant_entry) => {
                vacant_entry.insert(listening_port_owner);
            }
            std::collections::btree_map::Entry::Occupied(mut occupied_entry) => {
                if should_replace_listening_port(&listening_port_owner.0, &occupied_entry.get().0) {
                    occupied_entry.insert(listening_port_owner);
                }
            }
        }
    }
    standing_port_owner_by_port.into_values().collect()
}
