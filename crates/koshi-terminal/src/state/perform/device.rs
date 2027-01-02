//! Device-query replies: the handlers for Device Attributes (DA1 `CSI c`,
//! DA2 `CSI > c`, DA3 `CSI = c`), the terminal name and version (XTVERSION
//! `CSI > q`), Device Status Report (DSR `CSI 5/6 n` and
//! the DEC forms `CSI ? Ps n` — cursor position, printer, UDK, keyboard,
//! locator, macro space, checksum, data integrity, multi-session), and mode
//! reports (DECRQM `CSI ? Ps $ p`, ANSI RQM `CSI Ps $ p`).
//!
//! Each handler builds its reply bytes and appends them to the state's reply
//! queue; the runtime drains the queue and writes it back into the pane's
//! PTY. Reply formats follow the xterm control-sequence reference (DECRPM
//! values, the DA parameter lists, the page-less DECXCPR form, the DECRPTUI
//! unit-id report, the XTVERSION report) and, for the printer status, the DEC VT510 manual's "no
//! printer" report.

use crate::state::{MouseEncoding, MouseTracking, Screen, TerminalState};

use super::params::{get_first_parameter_number, get_parameter_number_at};

/// DECRPM's value for a stored mode: `1` when the mode is set, `2` when it is
/// reset.
fn compute_mode_state_number(is_set: bool) -> u16 {
    if is_set {
        1
    } else {
        2
    }
}

/// A version string (`MAJOR.MINOR.PATCH`) packed into one number, two
/// decimal digits per component: `MAJOR * 10_000 + MINOR * 100 + PATCH`.
/// A component that fails to parse counts as `0`.
///
/// The suffix from the first `-` or `+` on (prerelease or build metadata) is
/// cut before packing: a prerelease packs as the version it precedes.
///
/// `"1.16.2"` → `11602`; `"0.2.0-pr.1"` → `200`.
fn compute_version_number(version_text: &str) -> u32 {
    let version_core_text = match version_text.find(['-', '+']) {
        Some(version_suffix_byte_index) => &version_text[..version_suffix_byte_index],
        None => version_text,
    };
    let mut packed_version_number: u32 = 0;
    for version_component_text in version_core_text.split('.') {
        packed_version_number = packed_version_number
            .saturating_mul(100)
            .saturating_add(version_component_text.parse::<u32>().unwrap_or(0));
    }
    packed_version_number
}

impl TerminalState {
    /// Answer character and pixel size queries for the active pane.
    pub(super) fn report_window_size(&mut self, csi_parameters: &vte::Params) {
        if csi_parameters.len() != 1 {
            return;
        }
        let (row_count, column_count) = self.get_active_grid().get_grid_dimensions();
        let device_reply_bytes = match get_first_parameter_number(csi_parameters) {
            Some(18) => format!("\x1b[8;{row_count};{column_count}t"),
            Some(14) => {
                let Some(pixel_cell_size) = self.cell_size else {
                    return;
                };
                format!(
                    "\x1b[4;{};{}t",
                    u32::from(row_count) * u32::from(pixel_cell_size.get_pixel_height()),
                    u32::from(column_count) * u32::from(pixel_cell_size.get_pixel_width())
                )
            }
            Some(16) => {
                let Some(pixel_cell_size) = self.cell_size else {
                    return;
                };
                format!(
                    "\x1b[6;{};{}t",
                    pixel_cell_size.get_pixel_height(),
                    pixel_cell_size.get_pixel_width()
                )
            }
            _ => return,
        };
        self.device_query_replies
            .extend_from_slice(device_reply_bytes.as_bytes());
    }

    /// Set whether pane clipboard copies are allowed. The primary device
    /// attributes answer and XTGETTCAP `Ms` answer advertise `OSC 52` only while
    /// this is true.
    pub fn set_clipboard_copy_allowed(&mut self, is_allowed: bool) {
        self.is_clipboard_copy_allowed = is_allowed;
    }

    /// Reply to Primary Device Attributes (DA1, `CSI c` / `CSI 0 c`): queue
    /// `CSI ? 62 ; 22 ; 52 c` while clipboard copies are allowed, and
    /// `CSI ? 62 ; 22 c` otherwise. A nonzero parameter gets no reply.
    pub(super) fn report_primary_device_attributes(&mut self, csi_parameters: &vte::Params) {
        if get_first_parameter_number(csi_parameters).unwrap_or(0) != 0 {
            return;
        }
        if self.is_clipboard_copy_allowed {
            self.device_query_replies
                .extend_from_slice(b"\x1b[?62;22;52c");
        } else {
            self.device_query_replies.extend_from_slice(b"\x1b[?62;22c");
        }
    }

    /// Answer the finished XTGETTCAP request in `xtgettcap_request_bytes`.
    ///
    /// While clipboard copies are allowed, each `Ms` name (hex `4d73`) is
    /// answered with a `4d73=<OSC 52 template hex>` pair. An invalid or
    /// unknown name ends the list. When at least one pair is produced, queues
    /// `DCS 1 + r`, the pairs separated by `;`, then `ST`. Otherwise queues
    /// `DCS 0 + r ST`, including for a disabled request, an empty body, an
    /// overflowing body, a malformed name, and an unknown first name.
    pub(super) fn respond_to_xtgettcap_request(&mut self) {
        const OSC52_CAPABILITY_VALUE_HEX: &[u8] = b"1b5d35323b25703125733b257032257307";

        let mut matched_pairs: Vec<Vec<u8>> = Vec::new();
        if self.is_clipboard_copy_allowed
            && !self.is_xtgettcap_request_overflowed
            && !self.xtgettcap_request_bytes.is_empty()
        {
            for name_segment in self.xtgettcap_request_bytes.split(|byte| *byte == b';') {
                if Self::decode_xtgettcap_name_hex(name_segment).as_deref()
                    != Some(b"Ms".as_slice())
                {
                    break;
                }
                let mut pair =
                    Vec::with_capacity(name_segment.len() + 1 + OSC52_CAPABILITY_VALUE_HEX.len());
                pair.extend_from_slice(name_segment);
                pair.push(b'=');
                pair.extend_from_slice(OSC52_CAPABILITY_VALUE_HEX);
                matched_pairs.push(pair);
            }
        }
        if matched_pairs.is_empty() {
            self.device_query_replies
                .extend_from_slice(b"\x1bP0+r\x1b\\");
            return;
        }
        let mut reply_bytes = b"\x1bP1+r".to_vec();
        for (pair_index, pair) in matched_pairs.iter().enumerate() {
            if pair_index > 0 {
                reply_bytes.push(b';');
            }
            reply_bytes.extend_from_slice(pair);
        }
        reply_bytes.extend_from_slice(b"\x1b\\");
        self.device_query_replies.extend_from_slice(&reply_bytes);
    }

    /// Decode a hex-encoded XTGETTCAP capability name. Returns `None` when the
    /// segment is empty, has an odd length, or holds a byte that is not an
    /// ASCII hexadecimal digit.
    fn decode_xtgettcap_name_hex(name_hex_bytes: &[u8]) -> Option<Vec<u8>> {
        if name_hex_bytes.is_empty() || !name_hex_bytes.len().is_multiple_of(2) {
            return None;
        }
        let mut decoded_name_bytes = Vec::with_capacity(name_hex_bytes.len() / 2);
        for hex_pair in name_hex_bytes.chunks_exact(2) {
            let high_digit = Self::decode_hex_digit(hex_pair[0])?;
            let low_digit = Self::decode_hex_digit(hex_pair[1])?;
            decoded_name_bytes.push((high_digit << 4) | low_digit);
        }
        Some(decoded_name_bytes)
    }

    fn decode_hex_digit(hex_byte: u8) -> Option<u8> {
        match hex_byte {
            b'0'..=b'9' => Some(hex_byte - b'0'),
            b'a'..=b'f' => Some(hex_byte - b'a' + 10),
            b'A'..=b'F' => Some(hex_byte - b'A' + 10),
            _ => None,
        }
    }

    /// Reply to Secondary Device Attributes (DA2, `CSI > c` / `CSI > 0 c`):
    /// queue `CSI > 1 ; Pv ; 0 c` — terminal type 1 (VT220), firmware version
    /// `Pv` packed from this crate's version by [`compute_version_number`], and ROM
    /// cartridge number 0. A nonzero parameter gets no reply.
    pub(super) fn report_secondary_device_attributes(&mut self, csi_parameters: &vte::Params) {
        if get_first_parameter_number(csi_parameters).unwrap_or(0) != 0 {
            return;
        }
        let package_version_number = compute_version_number(env!("CARGO_PKG_VERSION"));
        let device_reply_bytes = format!("\x1b[>1;{package_version_number};0c");
        self.device_query_replies
            .extend_from_slice(device_reply_bytes.as_bytes());
    }

    /// Return the cursor coordinates used by CPR and DECXCPR. DECOM reports
    /// coordinates relative to the active vertical and horizontal margins.
    fn get_reported_cursor_position(&self) -> (u16, u16) {
        let (cursor_row_index, cursor_column_index) = self.get_active_cursor_position();
        if !self.get_active_cursor().is_origin_mode_enabled {
            return (cursor_row_index, cursor_column_index);
        }
        let top_row_index = self
            .get_scroll_region()
            .map_or(0, |(top_margin_row_index, _)| top_margin_row_index);
        let left_column_index = self
            .get_horizontal_margins()
            .map_or(0, |(left_margin_column_index, _)| left_margin_column_index);
        (
            cursor_row_index.saturating_sub(top_row_index),
            cursor_column_index.saturating_sub(left_column_index),
        )
    }

    /// Reply to a Device Status Report (DSR, `CSI Ps n`): `Ps = 5` (operating
    /// status) queues the all-good `CSI 0 n`; `Ps = 6` (CPR, cursor position
    /// report) queues `CSI row ; column R` with the active cursor's 1-based
    /// position. Any other `Ps` gets no reply.
    pub(super) fn report_device_status(&mut self, csi_parameters: &vte::Params) {
        match get_first_parameter_number(csi_parameters).unwrap_or(0) {
            5 => self.device_query_replies.extend_from_slice(b"\x1b[0n"),
            6 => {
                let (cursor_row_index, cursor_column_index) = self.get_reported_cursor_position();
                let device_reply_bytes =
                    format!("\x1b[{};{}R", cursor_row_index + 1, cursor_column_index + 1);
                self.device_query_replies
                    .extend_from_slice(device_reply_bytes.as_bytes());
            }
            _ => {}
        }
    }

    /// Reply to Tertiary Device Attributes (DA3, `CSI = c` / `CSI = 0 c`):
    /// queue the DECRPTUI unit-id report `DCS ! | 00000000 ST` — all-zero
    /// site code and serial number. A nonzero parameter gets no reply.
    pub(super) fn report_tertiary_device_attributes(&mut self, csi_parameters: &vte::Params) {
        if get_first_parameter_number(csi_parameters).unwrap_or(0) != 0 {
            return;
        }
        self.device_query_replies
            .extend_from_slice(b"\x1bP!|00000000\x1b\\");
    }

    /// Reply to XTVERSION (`CSI > q` / `CSI > 0 q`): queue
    /// `DCS > | koshi VERSION ST`, where `VERSION` is this crate's version.
    /// Version `0.7.0` queues `ESC P > | koshi 0.7.0 ESC \`. A nonzero
    /// parameter gets no reply.
    pub(super) fn report_terminal_version(&mut self, csi_parameters: &vte::Params) {
        if get_first_parameter_number(csi_parameters).unwrap_or(0) != 0 {
            return;
        }
        let device_reply_bytes = format!("\x1bP>|koshi {}\x1b\\", env!("CARGO_PKG_VERSION"));
        self.device_query_replies
            .extend_from_slice(device_reply_bytes.as_bytes());
    }

    /// Reply to a DEC-form Device Status Report (`CSI ? Ps n`):
    ///
    /// - `6` (DECXCPR) — `CSI ? row ; column R`, the active cursor's 1-based
    ///   position, no page parameter.
    /// - `15` (printer) — `CSI ? 13 n`, "no printer".
    /// - `25` (UDK) — `CSI ? 21 n`, "locked": no user-defined keys.
    /// - `26` (keyboard) — `CSI ? 27 ; 1 ; 0 ; 0 n`, North American, ready.
    /// - `53`/`55` (locator status) — `CSI ? 53 n`, "no locator".
    /// - `56` (locator type) — `CSI ? 57 ; 0 n`, "cannot identify".
    /// - `62` (DECMSR, macro space) — `CSI 0 * {`, zero space.
    /// - `63` (DECCKSR, memory checksum) — `DCS Pid ! ~ 0000 ST`: `Pid` is
    ///   the second parameter (`0` when absent), the checksum is zero.
    /// - `75` (data integrity) — `CSI ? 70 n`, ready, no errors.
    /// - `85` (multi-session) — `CSI ? 83 n`, not configured for
    ///   multiple-session operation.
    ///
    /// Any other `Ps` gets no reply.
    pub(super) fn report_dec_device_status(&mut self, csi_parameters: &vte::Params) {
        match get_first_parameter_number(csi_parameters).unwrap_or(0) {
            6 => {
                let (cursor_row_index, cursor_column_index) = self.get_reported_cursor_position();
                let device_reply_bytes = format!(
                    "\x1b[?{};{}R",
                    cursor_row_index + 1,
                    cursor_column_index + 1
                );
                self.device_query_replies
                    .extend_from_slice(device_reply_bytes.as_bytes());
            }
            15 => self.device_query_replies.extend_from_slice(b"\x1b[?13n"),
            25 => self.device_query_replies.extend_from_slice(b"\x1b[?21n"),
            26 => self
                .device_query_replies
                .extend_from_slice(b"\x1b[?27;1;0;0n"),
            53 | 55 => self.device_query_replies.extend_from_slice(b"\x1b[?53n"),
            56 => self.device_query_replies.extend_from_slice(b"\x1b[?57;0n"),
            62 => self.device_query_replies.extend_from_slice(b"\x1b[0*{"),
            63 => {
                let checksum_request_id = get_parameter_number_at(csi_parameters, 1).unwrap_or(0);
                let device_reply_bytes = format!("\x1bP{checksum_request_id}!~0000\x1b\\");
                self.device_query_replies
                    .extend_from_slice(device_reply_bytes.as_bytes());
            }
            75 => self.device_query_replies.extend_from_slice(b"\x1b[?70n"),
            85 => self.device_query_replies.extend_from_slice(b"\x1b[?83n"),
            _ => {}
        }
    }

    /// Reply to Request Mode, DEC form (DECRQM, `CSI ? Ps $ p`): queue the
    /// DECRPM report `CSI ? Ps ; Pm $ y`, where `Pm` is the mode's state from
    /// [`get_dec_mode_state_number`](Self::get_dec_mode_state_number).
    pub(super) fn report_dec_mode(&mut self, csi_parameters: &vte::Params) {
        let dec_private_mode_number = get_first_parameter_number(csi_parameters).unwrap_or(0);
        let dec_mode_state_number = self.get_dec_mode_state_number(dec_private_mode_number);
        let device_reply_bytes =
            format!("\x1b[?{dec_private_mode_number};{dec_mode_state_number}$y");
        self.device_query_replies
            .extend_from_slice(device_reply_bytes.as_bytes());
    }

    /// Reply to Request Mode, ANSI form (`CSI Ps $ p`): queue the report
    /// `CSI Ps ; Pm $ y`. Insert mode (IRM, `4`) reports `1` (set) or `2`
    /// (reset); every other ANSI (non-`?`) mode is not stored and reports `0`,
    /// "not recognized".
    pub(super) fn report_ansi_mode(&mut self, csi_parameters: &vte::Params) {
        let ansi_mode_number = get_first_parameter_number(csi_parameters).unwrap_or(0);
        let ansi_mode_state_number = match ansi_mode_number {
            4 => compute_mode_state_number(self.modes.is_insert_mode_enabled),
            _ => 0,
        };
        let device_reply_bytes = format!("\x1b[{ansi_mode_number};{ansi_mode_state_number}$y");
        self.device_query_replies
            .extend_from_slice(device_reply_bytes.as_bytes());
    }

    /// The DECRPM value for DEC private mode `dec_private_mode_number`: `1` (set) or `2` (reset)
    /// read from the stored mode state, and `0` ("not recognized") for every
    /// mode that is not stored — including the ignored `?2`/`?3`/`?8` and the
    /// save/restore action `?1048`, which keeps no queryable state.
    ///
    /// The mutually exclusive families report per member: each mouse tracking
    /// level (`?9`/`?1000`/`?1002`/`?1003`) and encoding (`?1005`/`?1006`/
    /// `?1015`) is set exactly when it is the active one, and the alternate
    /// screen modes (`?47`/`?1047`/`?1049`) are set exactly while the
    /// alternate screen is active. `?25` reports the active screen's cursor
    /// visibility. `?2026` is set exactly while a synchronized update is open at
    /// the query: `CSI ? 2026 h`, then `CSI ? 2026 $ p`, reports `1`.
    fn get_dec_mode_state_number(&self, dec_private_mode_number: u16) -> u16 {
        match dec_private_mode_number {
            1 => compute_mode_state_number(self.modes.is_application_cursor_keys_enabled),
            5 => compute_mode_state_number(self.modes.is_reverse_video_enabled),
            6 => compute_mode_state_number(self.get_active_cursor().is_origin_mode_enabled),
            7 => compute_mode_state_number(self.modes.is_autowrap_enabled),
            69 => compute_mode_state_number(self.modes.is_left_right_margin_mode_enabled),
            9 => compute_mode_state_number(self.modes.mouse_tracking == MouseTracking::X10),
            12 => compute_mode_state_number(self.modes.is_cursor_blink_enabled),
            25 => compute_mode_state_number(self.get_active_cursor().is_visible),
            47 | 1047 | 1049 => compute_mode_state_number(self.active_screen == Screen::Alternate),
            1000 => compute_mode_state_number(self.modes.mouse_tracking == MouseTracking::Normal),
            1002 => {
                compute_mode_state_number(self.modes.mouse_tracking == MouseTracking::ButtonMotion)
            }
            1003 => {
                compute_mode_state_number(self.modes.mouse_tracking == MouseTracking::AnyMotion)
            }
            1005 => compute_mode_state_number(self.modes.mouse_encoding == MouseEncoding::Utf8),
            1006 => compute_mode_state_number(self.modes.mouse_encoding == MouseEncoding::Sgr),
            1007 => compute_mode_state_number(self.modes.is_alternate_scroll_enabled),
            1015 => compute_mode_state_number(self.modes.mouse_encoding == MouseEncoding::Urxvt),
            2004 => compute_mode_state_number(self.modes.is_bracketed_paste_enabled),
            2026 => compute_mode_state_number(self.is_synchronized_update_open),
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests;
