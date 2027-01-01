//! Loopback addresses that pane programs print, read from raw pane output.
//! [`PortHintReader`] reads one pane's bytes, and [`PortHints`] holds the
//! ports the session still looks for. A hint names a port to check and grants
//! nothing by itself.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use koshi_core::ids::PaneId;

#[cfg(test)]
mod tests;

/// The most ports a session looks for at one time.
const MAXIMUM_PORT_HINT_COUNT: usize = 64;

/// How many scans in a row look for a hinted port that no listener answers,
/// before the hint is dropped.
const UNCONFIRMED_SCAN_COUNT: u8 = 30;

/// The printed text that stands before a port number.
const HOST_PREFIXES: [&[u8]; 4] = [b"localhost:", b"127.0.0.1:", b"0.0.0.0:", b"[::1]:"];

/// The most bytes of earlier output an address may start in: 64.
const CARRIED_BYTE_COUNT: usize = 64;

/// Reads one pane's output for printed loopback addresses, across a split of
/// the bytes. Color and character set sequences between the colon and the
/// port are passed over: `localhost:` `ESC[1m` `5173` reads as port 5173.
#[derive(Debug, Clone, Default)]
pub(crate) struct PortHintReader {
    /// The last [`CARRIED_BYTE_COUNT`] bytes of the output read so far.
    carried_bytes: Vec<u8>,
}

impl PortHintReader {
    /// Read `output_bytes` and give `note_port` each port that a printed
    /// loopback address names, once the byte after its digits arrives. Port
    /// 0 and a number over 65535 name no port.
    pub(crate) fn read_pane_output(&mut self, output_bytes: &[u8], mut note_port: impl FnMut(u16)) {
        let carried_count = self.carried_bytes.len();
        let head_count = output_bytes.len().min(CARRIED_BYTE_COUNT);
        if carried_count > 0 {
            // The addresses that start in the earlier output and end in this.
            let mut joined_bytes = [0u8; 2 * CARRIED_BYTE_COUNT];
            let joined_count = carried_count + head_count;
            joined_bytes[..carried_count].copy_from_slice(&self.carried_bytes);
            joined_bytes[carried_count..joined_count].copy_from_slice(&output_bytes[..head_count]);
            note_printed_ports(
                &joined_bytes[..joined_count],
                |start, end| start <= carried_count && end >= carried_count,
                &mut note_port,
            );
        }
        note_printed_ports(
            output_bytes,
            |start, _| start > 0 || carried_count == 0,
            &mut note_port,
        );
        if output_bytes.len() >= CARRIED_BYTE_COUNT {
            self.carried_bytes.clear();
            self.carried_bytes
                .extend_from_slice(&output_bytes[output_bytes.len() - CARRIED_BYTE_COUNT..]);
        } else {
            self.carried_bytes.extend_from_slice(output_bytes);
            let excess_count = self.carried_bytes.len().saturating_sub(CARRIED_BYTE_COUNT);
            self.carried_bytes.drain(..excess_count);
        }
    }
}

/// Give `note_port` the port of each address in `bytes` for which
/// `is_wanted` takes the index of its first byte and of the byte after its
/// digits.
fn note_printed_ports(
    bytes: &[u8],
    is_wanted: impl Fn(usize, usize) -> bool,
    note_port: &mut impl FnMut(u16),
) {
    for colon_index in memchr::memchr_iter(b':', bytes) {
        // The two bytes before the colon rule out most colons at once.
        let is_after_host_end = matches!(
            bytes[..colon_index],
            [.., b's', b't'] | [.., b'.', b'0' | b'1'] | [.., b'1', b']']
        );
        if !is_after_host_end {
            continue;
        }
        let Some(prefix) = HOST_PREFIXES
            .iter()
            .find(|prefix| bytes[..=colon_index].ends_with(prefix))
        else {
            continue;
        };
        let start = colon_index + 1 - prefix.len();
        // A byte of a longer host name before the prefix names another host.
        let is_longer_host_name = start.checked_sub(1).is_some_and(|before| {
            bytes[before].is_ascii_alphanumeric() || matches!(bytes[before], b'.' | b'-')
        });
        if is_longer_host_name {
            continue;
        }
        match read_port(bytes, colon_index + 1) {
            Some((port, end)) if is_wanted(start, end) => note_port(port),
            _ => {}
        }
    }
}

/// The port whose digits stand at `index` of `bytes`, after any color and
/// character set sequences, with the index of the byte after the digits.
/// `None` when no byte follows the digits yet, and when no port from 1 to
/// 65535 stands there.
fn read_port(bytes: &[u8], mut index: usize) -> Option<(u16, usize)> {
    while bytes.get(index) == Some(&0x1B) {
        match bytes.get(index + 1)? {
            b'(' | b')' => index += 3,
            b'[' => {
                let parameter_count = bytes[index + 2..]
                    .iter()
                    .position(|byte| !(0x20..=0x3F).contains(byte))?;
                index += 2 + parameter_count;
                if bytes[index] != b'm' {
                    return None;
                }
                index += 1;
            }
            _ => return None,
        }
    }
    let digit_count = bytes
        .get(index..)?
        .iter()
        .position(|byte| !byte.is_ascii_digit())?;
    let digits = std::str::from_utf8(&bytes[index..index + digit_count]).ok()?;
    let port: u16 = digits.parse().ok()?;
    (port != 0).then_some((port, index + digit_count))
}

/// One port the session looks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PortHint {
    /// The pane that printed the port last.
    pane_id: PaneId,
    /// How many more scans look for the port while no listener answers.
    remaining_scan_count: u8,
    /// The place of the port's last print in the session's prints, counted
    /// from 0 in print order.
    print_sequence_number: u64,
}

/// The printed ports a session looks for, at most
/// [`MAXIMUM_PORT_HINT_COUNT`]. A new port beyond that takes the place of the
/// port with the fewest scans left, and of the port printed first among those.
#[derive(Debug, Default)]
pub(crate) struct PortHints {
    reader_by_pane_id: HashMap<PaneId, PortHintReader>,
    hint_by_port: BTreeMap<u16, PortHint>,
    /// The sequence number the next print takes.
    next_print_sequence_number: u64,
}

impl PortHints {
    /// Read one chunk of the output of `pane_id`.
    pub(crate) fn read_pane_output(&mut self, pane_id: PaneId, output_bytes: &[u8]) {
        let hint_by_port = &mut self.hint_by_port;
        let next_print_sequence_number = &mut self.next_print_sequence_number;
        self.reader_by_pane_id
            .entry(pane_id)
            .or_default()
            .read_pane_output(output_bytes, |port| {
                insert_port_hint(hint_by_port, port, pane_id, *next_print_sequence_number);
                *next_print_sequence_number += 1;
            });
    }

    /// Forget the reader of `pane_id` and the ports it printed.
    pub(crate) fn remove_pane(&mut self, pane_id: PaneId) {
        self.reader_by_pane_id.remove(&pane_id);
        self.hint_by_port.retain(|_, hint| hint.pane_id != pane_id);
    }

    /// The ports to look for.
    pub(crate) fn list_ports(&self) -> BTreeSet<u16> {
        self.hint_by_port.keys().copied().collect()
    }

    /// The pane that printed `port` last, when the port is still looked for.
    pub(crate) fn find_pane_id(&self, port: u16) -> Option<PaneId> {
        self.hint_by_port.get(&port).map(|hint| hint.pane_id)
    }

    /// Count one finished scan that looked for `scanned_ports`: a port that a
    /// listener answered starts its count again, and every other scanned
    /// port loses one scan and is dropped at none.
    pub(crate) fn note_scan(
        &mut self,
        scanned_ports: &BTreeSet<u16>,
        answered_ports: &BTreeSet<u16>,
    ) {
        self.hint_by_port.retain(|port, hint| {
            if answered_ports.contains(port) {
                hint.remaining_scan_count = UNCONFIRMED_SCAN_COUNT;
            } else if scanned_ports.contains(port) {
                hint.remaining_scan_count -= 1;
            }
            hint.remaining_scan_count > 0
        });
    }
}

/// Hold `port` as printed last by `pane_id` at `print_sequence_number`, with
/// every scan left. A new port over [`MAXIMUM_PORT_HINT_COUNT`] takes the place
/// of the port with the fewest scans left, and of the port printed first among
/// those.
fn insert_port_hint(
    hint_by_port: &mut BTreeMap<u16, PortHint>,
    port: u16,
    pane_id: PaneId,
    print_sequence_number: u64,
) {
    if hint_by_port.len() >= MAXIMUM_PORT_HINT_COUNT && !hint_by_port.contains_key(&port) {
        let oldest_port = hint_by_port
            .iter()
            .min_by_key(|(_, hint)| (hint.remaining_scan_count, hint.print_sequence_number))
            .map(|(&port, _)| port);
        if let Some(oldest_port) = oldest_port {
            hint_by_port.remove(&oldest_port);
        }
    }
    hint_by_port.insert(
        port,
        PortHint {
            pane_id,
            remaining_scan_count: UNCONFIRMED_SCAN_COUNT,
            print_sequence_number,
        },
    );
}
