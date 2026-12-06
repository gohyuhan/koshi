//! [`vte::Perform`] implementation that drives [`TerminalState`] from parsed
//! PTY output: printable glyphs land in the active grid at the cursor, and
//! control sequences move the cursor, style text, and switch modes. `vte`
//! decodes UTF-8 upstream; `print` receives a `char`.
//!
//! What each callback does:
//!
//! - `print` — printable glyphs. Each is translated through the active GL
//!   charset (whichever of the `G0`–`G3` slots is selected for printing: DEC
//!   line-drawing, UK), then placed display-width aware: wide CJK and emoji
//!   span two cells, and grapheme continuations — combining marks, ZWJ
//!   (zero-width joiner) emoji sequences, variation selectors, skin tones,
//!   flags — fold onto the base cell.
//! - `execute` — C0 and C1 control bytes: newline, tab, backspace, line
//!   movement, tab-stop setup, the `SI`/`SO` charset shifts, and BEL, which
//!   adds a [`ProgramFact::Bell`].
//! - `csi_dispatch` — CSI sequences (Control Sequence Introducer, `ESC [ …`):
//!   cursor moves (relative, absolute, line-relative), tab stops, erase in
//!   display/line and erase-char, including active image placement clearing
//!   for whole-screen erase, SGR text attributes (Select Graphic
//!   Rendition: color, bold, underline, …), insert/delete char and line,
//!   scroll up/down, the DECSTBM scroll region, the DEC private modes
//!   (alternate screen, cursor visibility, …), the Kitty keyboard flag stack
//!   sequences, and the device queries (DA1/DA2/DA3, the DSR family, DECRQM),
//!   whose replies land on the state's reply queue.
//! - `esc_dispatch` — plain ESC sequences: cursor save/restore, line movement,
//!   tab-stop setup, terminal reset, the DECALN screen alignment test
//!   (`ESC # 8`), and `G0`–`G3` charset designation.
//! - `osc_dispatch` — OSC sequences (Operating System Command, `ESC ] …`,
//!   carrying a text payload): the OSC 133 shell markers, read from the
//!   parser's parameters, and the OSC 0/1/2 window title, OSC 7
//!   working-directory report, and OSC 9, OSC 777 and OSC 99 desktop
//!   notifications, read from the whole text the engine's OSC reader queued.
//!   The notifications and the OSC 133 `A`, `C` and `D` markers add program
//!   facts. OSC 7501 is ignored here: the engine applies each program status
//!   sequence that its OSC reader finishes.
//! - `hook`/`unhook` — start/end of a DCS (device control string,
//!   `ESC P … ST`). They clear the in-progress grapheme cluster and the last
//!   printed character (a DCS ends a text run like any non-printing event);
//!   the payload and `put` change nothing.
//!
//! The performer's helpers are split across submodules by concern — charset
//! translation ([`charset`]), device-query replies ([`device`]), grapheme
//! clustering and wide-glyph placement ([`glyph`]), the Kitty keyboard flag
//! stacks ([`keyboard`]), cursor motion / scrolling
//! / the scroll region ([`motion`]), alternate-screen entry/exit
//! ([`alt_screen`]), hard/soft reset ([`reset`]), SGR ([`sgr`]), OSC parsing
//! ([`osc`]), desktop notification parsing ([`notification`]), program
//! status reports and the query reply ([`program_status`]), and CSI
//! parameter accessors ([`params`]) — while the
//! [`vte::Perform`] trait impl itself stays here as the dispatch surface.

use koshi_core::display_width::{compute_character_display_width, compute_text_display_width};
use koshi_core::text::sanitize_reported_text;

use crate::grid::state::{Cell, ImagePlaceholder, RowEnd, MAX_GRAPHEME_CONTINUATION_COUNT};
use crate::state::{
    CursorShape, MouseEncoding, MouseTracking, ProgramFact, ProgramStatusFact, Screen,
    ShellIntegrationState, TerminalState,
};

use self::glyph::is_character_continuing_text;
use self::motion::{find_next_tab_stop, find_previous_tab_stop};
use self::notification::{
    apply_osc99_sequence, parse_osc777_notification, parse_osc9_notification,
};
use self::osc::{parse_osc133, parse_osc7_working_directory, Osc133, OscTextCommand};
use self::params::{
    get_cursor_coordinate, get_cursor_move_count, get_first_parameter_number,
    get_parameter_number_at,
};
use self::sgr::apply_sgr;

mod alt_screen;
mod charset;
mod device;
mod glyph;
mod keyboard;
mod motion;
pub(super) mod notification;
pub(super) mod osc;
mod params;
mod program_status;
mod reset;
mod sgr;

impl vte::Perform for TerminalState {
    /// Print a displayable character to the active grid. Translates the
    /// character through the active GL charset (DEC line-drawing, UK, or
    /// passthrough), folds continuations (combining marks, ZWJ emoji parts,
    /// variation selectors) onto the preceding base, handles display width
    /// (narrow single-column or wide CJK/emoji two-column), and respects
    /// autowrap at the effective horizontal right bound. A halfwidth katakana
    /// sound mark (`U+FF9E`, `U+FF9F`) is a narrow glyph of its own, and
    /// `U+17D8` is a narrow glyph. The character is kept as the last printed
    /// character for REP (`CSI Ps b`).
    fn print(&mut self, character: char) {
        self.last_printed_character = Some(character);
        // Translate through the active GL charset (DEC line drawing, UK). The
        // cell stores the remapped glyph and width is computed on it; the
        // result is always a narrow, non-combining char.
        let character = self.map_charset(character);

        // A continuation (combining mark, ZWJ-joined emoji part, variation
        // selector, skin-tone modifier, flag half) folds onto the current
        // cluster's base without occupying a cell of its own.
        if !self.cluster.is_empty() && self.is_character_continuing_cluster(character) {
            self.extend_cluster(character);
            return;
        }

        // `character` starts a new grapheme. A control char that slipped past `execute`
        // has no display width (`None`) → ignore it. A zero-width char with no
        // cluster to join (e.g. a combining mark at the very start of a line)
        // has no base to attach to → drop it. Every other glyph is narrow (1)
        // or wide (2, e.g. CJK / emoji); `compute_character_display_width`
        // treats ambiguous-width characters as narrow.
        let Some(raw_width) = compute_character_display_width(character) else {
            // The reset ends the text run: a continuation that follows starts
            // fresh.
            self.reset_cluster();
            return;
        };
        if raw_width == 0 {
            // A zero-width char that did not continue the cluster is a grapheme
            // boundary (e.g. ZWSP `U+200B`). The reset ends the text run: a
            // combining mark or VS16 that follows starts fresh.
            self.reset_cluster();
            return;
        }
        let glyph_width: u16 = if raw_width >= 2 { 2 } else { 1 };

        // Deferred wrap: a prior print parked on the effective right bound.
        // Under autowrap (DECAWM `?7`, the default) the cursor wraps to the
        // next line before this glyph is placed (a row that exactly fills the
        // width scrolls only when the next glyph arrives). With autowrap off
        // the cursor stays on the bound and this glyph overwrites in place.
        // Either way the latch clears.
        if self.get_active_cursor().is_wrap_pending {
            if self.modes.is_autowrap_enabled {
                // The row the cursor leaves soft-wraps into the next, including
                // when a bottom-margin scroll moves it above a fresh blank row.
                let (first_wrap_column_index, _) = self.get_horizontal_wrap_bounds();
                self.wrap_linefeed(RowEnd::Soft);
                self.get_active_cursor_mut().column = first_wrap_column_index;
            }
            self.clear_wrap_latch();
        }

        let (first_column_index, last_column_index) = self.get_horizontal_wrap_bounds();
        let style = self.get_active_render().style;

        // A wide glyph at the effective right bound of a multi-column region:
        // blank that bound and wrap, and the glyph begins the next line as one
        // whole cell. In a 1-column region (`last_column_index == 0`) this is
        // skipped and `place_glyph` stores the glyph narrow in place.
        if glyph_width == 2
            && self.get_active_cursor().column == last_column_index
            && first_column_index < last_column_index
        {
            // With autowrap off the glyph is dropped: the cursor rests on the
            // effective right bound with no wrap armed, and the next glyph
            // overwrites there. The cluster resets: a combining mark that
            // follows does not fold onto the previous cell.
            if !self.modes.is_autowrap_enabled {
                self.reset_cluster();
                return;
            }
            let cursor_row_index = self.get_active_cursor().row;
            // When the effective right bound is the continuation of a wide glyph,
            // its base one column to the left is cleared too.
            self.clear_wide_glyph_at(cursor_row_index, last_column_index);
            if let Some(cell) = self
                .get_active_grid_mut()
                .get_cell_mut(cursor_row_index, last_column_index)
            {
                *cell = Cell::build_blank_with_style(style.get_background_fill_style());
            }
            // The freed right bound is a wide-glyph spacer; `SoftWide` marks the
            // row so a reflow re-joins the rows and drops the spacer.
            self.wrap_linefeed(RowEnd::SoftWide);
            self.get_active_cursor_mut().column = first_column_index;
            self.clear_wrap_latch();
        }

        let cursor_row_index = self.get_active_cursor().row;
        let cursor_column_index = self.get_active_cursor().column;

        // Install the base glyph (and, when wide, its continuation), clearing any
        // wide pair the write would split — see `place_glyph`.
        let mut cell = Cell::from_character(
            if character == '\u{10EEEE}' {
                ' '
            } else {
                character
            },
            glyph_width as u8,
            style,
        );
        if character == '\u{10EEEE}' {
            cell.set_image_placeholder(ImagePlaceholder::from_placeholder_style(style));
        }
        // Insert mode (IRM) shifts the cells from the cursor to the right
        // margin right by the glyph's width before the glyph is written.
        if self.modes.is_insert_mode_enabled {
            self.edit_cells_at_cursor(glyph_width, CellEdit::InsertBlanks);
        }
        self.place_glyph(cursor_row_index, cursor_column_index, cell);

        // Anchor a new cluster at this base; continuations that follow
        // (combining marks, ZWJ emoji parts, …) fold onto it.
        self.cluster.clear();
        self.cluster.push(character);
        self.cluster_base = Some((cursor_row_index, cursor_column_index));

        // Advance past the glyph: park on the last column when the glyph reached
        // it (under autowrap with the wrap latch armed), else step to the first
        // free column after it.
        let end_column_index = cursor_column_index + glyph_width - 1;
        if end_column_index >= last_column_index {
            self.arm_wrap_latch();
        } else {
            self.get_active_cursor_mut().column = end_column_index + 1;
        }
    }

    /// Handle C0 and C1 controls that move the cursor, manage tab stops,
    /// select a charset slot, or ring the bell.
    fn execute(&mut self, control_byte: u8) {
        // A control byte ends any text run, so no following glyph folds into it,
        // and a following REP repeats nothing.
        self.reset_cluster();
        self.last_printed_character = None;
        match control_byte {
            // LF, VT, FF, IND: move down one line, scrolling at the bottom
            // margin (VT and FF act as LF).
            0x0A..=0x0C | 0x84 => {
                self.apply_linefeed();
                self.clear_wrap_latch();
            }
            // CR: carriage return to the active left horizontal margin.
            0x0D => {
                let (minimum_column_index, _) = self.get_horizontal_margin_bounds();
                self.get_active_cursor_mut().column = minimum_column_index;
                self.clear_wrap_latch();
            }
            // BS: backspace one column (no erase), clamped to the active left
            // horizontal margin.
            0x08 => {
                let (minimum_column_index, _) = self.get_horizontal_margin_bounds();
                self.get_active_cursor_mut().column = self
                    .get_active_cursor()
                    .column
                    .saturating_sub(1)
                    .max(minimum_column_index);
                self.clear_wrap_latch();
            }
            // HT: advance to the next stored tab stop, clamped to the active
            // horizontal margins.
            0x09 => {
                let (minimum_column_index, maximum_column_index) =
                    self.get_horizontal_margin_bounds();
                let cursor_column_index = self
                    .get_active_cursor()
                    .column
                    .max(minimum_column_index)
                    .min(maximum_column_index);
                let next_column_index =
                    find_next_tab_stop(&self.tab_stops, cursor_column_index, maximum_column_index);
                self.get_active_cursor_mut().column = next_column_index;
                self.clear_wrap_latch();
            }
            // NEL: move down one line, then return to the active left
            // horizontal margin.
            0x85 => {
                self.apply_linefeed();
                let (minimum_column_index, _) = self.get_horizontal_margin_bounds();
                self.get_active_cursor_mut().column = minimum_column_index;
                self.clear_wrap_latch();
            }
            // HTS: set a horizontal tab stop at the cursor.
            0x88 => self.set_tab_stop(),
            // RI: move up one line, scrolling at the top margin.
            0x8D => self.apply_reverse_index(),
            // SO (shift out): select G1 into the GL range for printing.
            0x0E => self.get_active_render_mut().gl = 1,
            // SI (shift in): select G0 into the GL range for printing.
            0x0F => self.get_active_render_mut().gl = 0,
            // BEL: a bell fact. A BEL that ends an OSC sequence reaches
            // `osc_dispatch` and never this arm.
            0x07 => self.push_program_fact(ProgramFact::Bell),
            // Any other control byte: discarded, never rendered.
            _ => {}
        }
    }

    /// Handle a CSI sequence: cursor movement (CUU/CUD/CUF/CUB/CUP/HVP/HPA/VPA/
    /// CNL/CPL/CHT/CBT/REP), erase in display/line/character (ED/EL/ECH), with
    /// whole-screen erase also clearing active image placements, graphics
    /// rendition (SGR), cell/line operations (ICH/DCH/IL/DL), scroll (SU/SD),
    /// scroll region setup (DECSTBM), DEC private modes including alternate
    /// screen (`?47`/`?1047`/`?1049`), cursor visibility (`?25`/DECTCEM), mouse
    /// tracking/encoding, bracketed paste, autowrap (`?7`/DECAWM), and the
    /// device queries (DA1/DA2/DA3, the DSR family, DECRQM/RQM) that queue
    /// reply bytes for the app.
    fn csi_dispatch(
        &mut self,
        csi_parameters: &vte::Params,
        intermediates: &[u8],
        should_ignore: bool,
        action: char,
    ) {
        // Every CSI clears the last printed character; REP reads the value
        // taken here.
        let last_printed_character = self.last_printed_character.take();
        // Every CSI but a style-only SGR ends the text run. A style-only SGR
        // (`CSI Pm m`: no intermediates, without `should_ignore` — the same
        // condition the SGR arm below applies) changes only the pen: a combining
        // mark or variation selector after it still folds onto the preceding
        // base (`e \x1b[31m \u{0301}` → an accented `e`). An overlong CSI
        // with `should_ignore` breaks the cluster even when it ends in `m`.
        let is_style_only_sgr = action == 'm' && intermediates.is_empty() && !should_ignore;
        if !is_style_only_sgr {
            self.reset_cluster();
        }
        // `should_ignore` flags a sequence with more params or intermediates than vte
        // keeps; it is dropped.
        if should_ignore {
            return;
        }

        // Device queries (DA1/DA2/DA3, DSR, DECRQM/RQM), DECSCUSR and the
        // Kitty keyboard sequences, matched on the exact (intermediates,
        // action) pair. Each query queues its reply bytes for the runtime to
        // write back into the PTY. This match runs first: the `?`
        // private-mode block below also matches the `?` intermediate of
        // `CSI ? Ps n`, `CSI ? Ps $ p` and `CSI ? u`. `CSI ! p` falls through
        // to the soft-reset check.
        match (intermediates, action) {
            // DA1 — primary device attributes.
            (b"", 'c') => return self.report_primary_device_attributes(csi_parameters),
            // DA2 — secondary device attributes.
            (b">", 'c') => return self.report_secondary_device_attributes(csi_parameters),
            // DA3 — tertiary device attributes (unit id).
            (b"=", 'c') => return self.report_tertiary_device_attributes(csi_parameters),
            // DSR — operating status (5) / cursor position report (6).
            (b"", 'n') => return self.report_device_status(csi_parameters),
            // DEC-form DSR — cursor position, printer, UDK, keyboard,
            // locator, macro space, checksum, data integrity, multi-session.
            (b"?", 'n') => return self.report_dec_device_status(csi_parameters),
            // DECRQM — request DEC private mode state.
            (b"?$", 'p') => return self.report_dec_mode(csi_parameters),
            // RQM, ANSI form — request ANSI mode state.
            (b"$", 'p') => return self.report_ansi_mode(csi_parameters),
            // DECSCUSR — set the cursor style. The SPACE intermediate is part
            // of the sequence (`CSI Ps SP q`), not padding.
            (b" ", 'q') => return self.set_cursor_style(csi_parameters),
            // Kitty keyboard protocol — push, pop and set the active screen's
            // flag stack, and report its current flags. `CSI u` with no
            // intermediate is SCORC and stays with the cursor arms below.
            (b">", 'u') => return self.push_keyboard_flags(csi_parameters),
            (b"<", 'u') => return self.pop_keyboard_flags(csi_parameters),
            (b"=", 'u') => return self.set_keyboard_flags(csi_parameters),
            (b"?", 'u') => return self.report_keyboard_flags(),
            _ => {}
        }

        // DECSTR — soft terminal reset. `vte` represents its absent parameter
        // as one zero value; any nonzero or additional parameter is not DECSTR.
        if intermediates == b"!"
            && action == 'p'
            && csi_parameters.len() <= 1
            && get_first_parameter_number(csi_parameters).unwrap_or(0) == 0
        {
            self.apply_soft_reset();
            return;
        }

        // DEC private modes: vte collects the `?` marker into `intermediates`.
        // DECSET/DECRST take a parameter list (`CSI ? Pm h/l`); every mode in
        // the list is applied, and a mode with no arm changes nothing.
        if intermediates == b"?" {
            // Modes in one list apply left to right, each taking effect at once:
            // per-screen state like `?25` visibility lands on whichever screen
            // is active at that point in the list. Screen switches read the
            // live `self.active_screen`: a second swap in the same list is a no-op once
            // the first has flipped — a trailing `?1047 l` after `?1049 l` does
            // not re-clear. `?1049 h` entry reads `screen_at_start` instead: it
            // saves the primary cursor and freshens the alternate whenever the
            // list began on the primary, even after an earlier `?47` in the
            // same list already swapped. A repeated `?1049 h` in one list
            // re-runs the entry with the same result.
            let screen_at_start = self.active_screen;
            for csi_parameter_numbers in csi_parameters.iter() {
                let dec_private_mode_number = csi_parameter_numbers.first().copied().unwrap_or(0);
                self.apply_dec_private_mode(action, dec_private_mode_number, screen_at_start);
            }
            return;
        }

        // Any other intermediate (DECSCA `"q`, a non-DECSTR `!p`, …) is
        // ignored.
        if !intermediates.is_empty() {
            return;
        }

        let (row_count, column_count) = self.get_active_grid().get_grid_dimensions();
        let last_row_index = row_count.saturating_sub(1);

        match action {
            // CUU — cursor up; absent/zero count means one.
            'A' => {
                let (minimum_row_index, maximum_row_index) = self.get_cursor_row_bounds();
                self.get_active_cursor_mut().row = self
                    .get_active_cursor()
                    .row
                    .saturating_sub(get_cursor_move_count(csi_parameters))
                    .max(minimum_row_index)
                    .min(maximum_row_index);
                self.clear_wrap_latch();
            }
            // CUD / VPR — cursor down, clamped to the active row bounds (VPR
            // `e` is the same vertical move as CUD).
            'B' | 'e' => {
                let movement_count = get_cursor_move_count(csi_parameters);
                let (minimum_row_index, maximum_row_index) = self.get_cursor_row_bounds();
                self.get_active_cursor_mut().row = self
                    .get_active_cursor()
                    .row
                    .saturating_add(movement_count)
                    .max(minimum_row_index)
                    .min(maximum_row_index);
                self.clear_wrap_latch();
            }
            // CUF / HPR — cursor forward, clamped to the active column bounds
            // (HPR `a` is the same horizontal move as CUF).
            'C' | 'a' => {
                let movement_count = get_cursor_move_count(csi_parameters);
                let (minimum_column_index, maximum_column_index) = self.get_cursor_column_bounds();
                self.get_active_cursor_mut().column = self
                    .get_active_cursor()
                    .column
                    .saturating_add(movement_count)
                    .max(minimum_column_index)
                    .min(maximum_column_index);
                self.clear_wrap_latch();
            }
            // CUB — cursor back.
            'D' => {
                let (minimum_column_index, maximum_column_index) = self.get_cursor_column_bounds();
                self.get_active_cursor_mut().column = self
                    .get_active_cursor()
                    .column
                    .saturating_sub(get_cursor_move_count(csi_parameters))
                    .max(minimum_column_index)
                    .min(maximum_column_index);
                self.clear_wrap_latch();
            }
            // CUP / HVP — absolute position; 1-based row;col arguments mapped to
            // 0-based coordinates and clamped into the grid (via `move_cursor_to`).
            'H' | 'f' => {
                let (row_offset, column_offset) = self.get_cursor_origin_offsets();
                self.move_cursor_to(
                    get_cursor_coordinate(csi_parameters, 0).saturating_add(row_offset),
                    get_cursor_coordinate(csi_parameters, 1).saturating_add(column_offset),
                );
            }
            // CHA / HPA — absolute column on the current row; 1-based → 0-based.
            'G' | '`' => {
                let cursor_row_index = self.get_active_cursor().row;
                self.move_cursor_to(cursor_row_index, get_cursor_coordinate(csi_parameters, 0));
            }
            // VPA — absolute row in the current column; 1-based → 0-based.
            'd' => {
                let cursor_column_index = self.get_active_cursor().column;
                let (row_offset, _) = self.get_cursor_origin_offsets();
                self.move_cursor_to(
                    get_cursor_coordinate(csi_parameters, 0).saturating_add(row_offset),
                    cursor_column_index,
                );
            }
            // CNL — cursor next line: n rows down (clamped, no scroll) to col 0.
            'E' => {
                let cursor_row_index = self
                    .get_active_cursor()
                    .row
                    .saturating_add(get_cursor_move_count(csi_parameters));
                self.move_cursor_to(cursor_row_index, 0);
            }
            // CPL — cursor previous line: n rows up (clamped, no scroll) to col 0.
            'F' => {
                let cursor_row_index = self
                    .get_active_cursor()
                    .row
                    .saturating_sub(get_cursor_move_count(csi_parameters));
                self.move_cursor_to(cursor_row_index, 0);
            }
            // CHT — advance n stored tab stops, clamped to the active column
            // bounds.
            'I' => {
                let (minimum_column_index, maximum_column_index) = self.get_cursor_column_bounds();
                let mut cursor_column_index = self
                    .get_active_cursor()
                    .column
                    .max(minimum_column_index)
                    .min(maximum_column_index);
                for _ in 0..get_cursor_move_count(csi_parameters) {
                    if cursor_column_index >= maximum_column_index {
                        break;
                    }
                    cursor_column_index = find_next_tab_stop(
                        &self.tab_stops,
                        cursor_column_index,
                        maximum_column_index,
                    );
                }
                self.get_active_cursor_mut().column = cursor_column_index;
                self.clear_wrap_latch();
            }
            // CBT — retreat n stored tab stops, clamped to the active column
            // bounds.
            'Z' => {
                let (minimum_column_index, maximum_column_index) = self.get_cursor_column_bounds();
                let mut cursor_column_index = self
                    .get_active_cursor()
                    .column
                    .max(minimum_column_index)
                    .min(maximum_column_index);
                for _ in 0..get_cursor_move_count(csi_parameters) {
                    if cursor_column_index <= minimum_column_index {
                        break;
                    }
                    cursor_column_index =
                        find_previous_tab_stop(&self.tab_stops, cursor_column_index)
                            .max(minimum_column_index)
                            .min(maximum_column_index);
                }
                self.get_active_cursor_mut().column = cursor_column_index;
                self.clear_wrap_latch();
            }
            // REP — repeat the preceding graphic character Ps times, cut to a
            // count that leaves the same screen and the same cursor.
            'b' => {
                let Some(repeated_character) = last_printed_character else {
                    return;
                };
                if compute_character_display_width(repeated_character)
                    .is_none_or(|character_width| character_width == 0)
                {
                    return;
                }
                let requested_print_count = usize::from(get_cursor_move_count(csi_parameters));
                let repeat_print_count =
                    self.compute_repeat_print_count(requested_print_count, repeated_character);
                // An ASCII character is written a row at a time through the ASCII
                // run; any other character prints once per row and repeats the
                // placed glyph for the rest of the row.
                let repeated_ascii_bytes =
                    u8::try_from(repeated_character).map(|repeated_byte| [repeated_byte; 256]);
                let mut remaining_print_count = repeat_print_count;
                while remaining_print_count > 0 {
                    if let Ok(repeated_ascii_bytes) = &repeated_ascii_bytes {
                        let ascii_print_count = self.print_ascii_run(
                            &repeated_ascii_bytes
                                [..remaining_print_count.min(repeated_ascii_bytes.len())],
                        );
                        if ascii_print_count > 0 {
                            remaining_print_count -= ascii_print_count;
                            continue;
                        }
                    }
                    self.print(repeated_character);
                    remaining_print_count -= 1;
                    remaining_print_count -= self.repeat_placed_glyph_in_row(remaining_print_count);
                }
                // The prints above store the character again.
                self.last_printed_character = None;
            }
            // TBC — clear the current tab stop (default/0) or every stop (3).
            // Only the first parameter applies.
            'g' => match get_first_parameter_number(csi_parameters).unwrap_or(0) {
                0 => self.clear_tab_stop(),
                3 => self.clear_all_tab_stops(),
                _ => {}
            },
            // ED — erase in display (cursor unmoved; an erasing mode clears the
            // wrap latch, see below).
            'J' => {
                let background_fill_style =
                    self.get_active_render().style.get_background_fill_style();
                let cursor_row_index = self.get_active_cursor().row;
                let cursor_column_index = self.get_active_cursor().column;
                let erase_display_mode = get_first_parameter_number(csi_parameters).unwrap_or(0);
                let mut has_removed_image_fragments = false;
                match erase_display_mode {
                    // Cursor to end of screen: rest of this row, then every row
                    // below. A row erased end to end also loses its prompt
                    // mark; the partly erased cursor row keeps its own.
                    0 => {
                        has_removed_image_fragments |= self.clear_image_fragments_at_cells(
                            cursor_row_index,
                            cursor_column_index,
                            column_count,
                        );
                        for row_index in cursor_row_index.saturating_add(1)..row_count {
                            has_removed_image_fragments |=
                                self.clear_image_fragments_at_cells(row_index, 0, column_count);
                        }
                        let grid = self.get_active_grid_mut();
                        grid.clear_line(
                            cursor_row_index,
                            cursor_column_index,
                            column_count,
                            background_fill_style,
                        );
                        for row_index in cursor_row_index.saturating_add(1)..row_count {
                            grid.clear_line(row_index, 0, column_count, background_fill_style);
                            grid.set_prompt_mark(row_index, false);
                        }
                    }
                    // Start of screen to cursor: every row above, then this row
                    // through the cursor column inclusive.
                    1 => {
                        for row_index in 0..cursor_row_index {
                            has_removed_image_fragments |=
                                self.clear_image_fragments_at_cells(row_index, 0, column_count);
                        }
                        has_removed_image_fragments |= self.clear_image_fragments_at_cells(
                            cursor_row_index,
                            0,
                            cursor_column_index.saturating_add(1),
                        );
                        let grid = self.get_active_grid_mut();
                        for row_index in 0..cursor_row_index {
                            grid.clear_line(row_index, 0, column_count, background_fill_style);
                            grid.set_prompt_mark(row_index, false);
                        }
                        grid.clear_line(
                            cursor_row_index,
                            0,
                            cursor_column_index.saturating_add(1),
                            background_fill_style,
                        );
                    }
                    // Whole screen.
                    2 => {
                        for row_index in 0..row_count {
                            has_removed_image_fragments |=
                                self.clear_image_fragments_at_cells(row_index, 0, column_count);
                        }
                        let grid = self.get_active_grid_mut();
                        for row_index in 0..row_count {
                            grid.clear_line(row_index, 0, column_count, background_fill_style);
                            grid.set_prompt_mark(row_index, false);
                        }
                        self.clear_active_image_placements();
                    }
                    // Erase scrollback only (xterm "erase saved lines"): drop
                    // the retained history and its primary image placements,
                    // leaving the visible screen as it is. Primary screen
                    // only: on the alternate screen ED 3 falls through to the
                    // `_` arm and changes nothing.
                    3 if self.active_screen == Screen::Primary => {
                        self.clear_scrollback_with_images();
                        self.clear_primary_image_history();
                    }
                    // Unknown ED mode: ignored.
                    _ => {}
                }
                // ED 0/1/2 erase the cursor's cell and clear the wrap latch. ED 3
                // and unknown modes leave the grid and the latch as they are.
                if matches!(erase_display_mode, 0..=2) {
                    self.clear_wrap_latch();
                }
                self.finish_native_fragment_removal(has_removed_image_fragments);
                // Only the cursor row can be partially cleared; repair its wide
                // pairs.
                self.normalize_wide_pairs(cursor_row_index);
            }
            // EL — erase in line (cursor unmoved; an erasing mode clears the wrap
            // latch, see below).
            'K' => {
                let background_fill_style =
                    self.get_active_render().style.get_background_fill_style();
                let cursor_row_index = self.get_active_cursor().row;
                let cursor_column_index = self.get_active_cursor().column;
                let erase_line_mode = get_first_parameter_number(csi_parameters).unwrap_or(0);
                let has_removed_image_fragments = match erase_line_mode {
                    0 => self.clear_image_fragments_at_cells(
                        cursor_row_index,
                        cursor_column_index,
                        column_count,
                    ),
                    1 => self.clear_image_fragments_at_cells(
                        cursor_row_index,
                        0,
                        cursor_column_index.saturating_add(1),
                    ),
                    2 => self.clear_image_fragments_at_cells(cursor_row_index, 0, column_count),
                    _ => false,
                };
                match erase_line_mode {
                    // Cursor to end of line.
                    0 => self.get_active_grid_mut().clear_line(
                        cursor_row_index,
                        cursor_column_index,
                        column_count,
                        background_fill_style,
                    ),
                    // Start of line through the cursor column inclusive.
                    1 => self.get_active_grid_mut().clear_line(
                        cursor_row_index,
                        0,
                        cursor_column_index.saturating_add(1),
                        background_fill_style,
                    ),
                    // Whole line: the row is erased end to end and loses its
                    // prompt mark.
                    2 => {
                        let grid = self.get_active_grid_mut();
                        grid.clear_line(cursor_row_index, 0, column_count, background_fill_style);
                        grid.set_prompt_mark(cursor_row_index, false);
                    }
                    // Unknown EL mode: ignored.
                    _ => {}
                }
                // EL 0/1/2 erase the cursor's cell and clear the wrap latch; the
                // next print writes that cell with no wrap pending. An unknown
                // mode erases nothing and leaves the latch as it is.
                if matches!(erase_line_mode, 0..=2) {
                    self.clear_wrap_latch();
                }
                self.finish_native_fragment_removal(has_removed_image_fragments);
                self.normalize_wide_pairs(cursor_row_index);
            }
            // ECH — erase n cells in place from the cursor (BCE, background color
            // erase: the vacated cells take the pen's current background), no
            // shift of the rest of the line, then repair any wide-glyph pair the
            // erase split. Clears the wrap latch.
            'X' => {
                let requested_cell_count = get_cursor_move_count(csi_parameters);
                let background_fill_style =
                    self.get_active_render().style.get_background_fill_style();
                let cursor_row_index = self.get_active_cursor().row;
                let cursor_column_index = self.get_active_cursor().column;
                let end_column_index = cursor_column_index
                    .saturating_add(requested_cell_count)
                    .min(column_count);
                let has_removed_image_fragments = self.clear_image_fragments_at_cells(
                    cursor_row_index,
                    cursor_column_index,
                    end_column_index,
                );
                self.get_active_grid_mut().clear_line(
                    cursor_row_index,
                    cursor_column_index,
                    end_column_index,
                    background_fill_style,
                );
                self.finish_native_fragment_removal(has_removed_image_fragments);
                self.clear_wrap_latch();
                self.normalize_wide_pairs(cursor_row_index);
            }
            // SGR — set graphic rendition: update the pen colors and text
            // attributes applied to subsequently printed cells.
            'm' => apply_sgr(&mut self.get_active_render_mut().style, csi_parameters),
            't' => self.report_window_size(csi_parameters),
            // ICH — insert n blank cells at the cursor, shifting the rest of the
            // line right; cells pushed past the right margin fall off.
            '@' => self.edit_cells_at_cursor(
                get_cursor_move_count(csi_parameters),
                CellEdit::InsertBlanks,
            ),
            // DCH — delete n cells at the cursor, pulling the rest of the line
            // left; the right end is refilled with blanks.
            'P' => {
                self.edit_cells_at_cursor(get_cursor_move_count(csi_parameters), CellEdit::Delete)
            }
            // DECSLRM — set the left/right margins and home the cursor when
            // DECLRMM (`?69`) is enabled. With the mode off, the same final
            // byte remains SCOSC.
            's' if self.modes.is_left_right_margin_mode_enabled => {
                let last_column_index = column_count.saturating_sub(1);
                let left_column_index =
                    get_cursor_coordinate(csi_parameters, 0).min(last_column_index);
                let right_column_index = get_parameter_number_at(csi_parameters, 1)
                    .filter(|&parameter_number| parameter_number != 0)
                    .map_or(last_column_index, |parameter_number| parameter_number - 1)
                    .min(last_column_index);
                if left_column_index < right_column_index {
                    let horizontal_margins =
                        if left_column_index == 0 && right_column_index == last_column_index {
                            None
                        } else {
                            Some((left_column_index, right_column_index))
                        };
                    *self.get_horizontal_margins_mut() = horizontal_margins;
                    self.move_cursor_to(0, 0);
                }
            }
            // SCOSC — save cursor (ANSI.SYS), companion to DECSC.
            's' => self.save_cursor(),
            // SCORC — restore cursor (ANSI.SYS), companion to DECRC.
            'u' => self.restore_cursor(),
            // IL — insert n blank lines at the cursor row, scrolling the rest of
            // the region down. Ignored when the cursor is outside the region.
            // The cursor (row, column, wrap latch) is left unchanged.
            'L' => {
                let (top_row_index, bottom_row_index) = self.get_scroll_region_bounds();
                if (top_row_index..=bottom_row_index).contains(&self.get_active_cursor().row) {
                    let requested_line_count = get_cursor_move_count(csi_parameters);
                    let background_fill_style =
                        self.get_active_render().style.get_background_fill_style();
                    let cursor_row_index = self.get_active_cursor().row;
                    self.insert_lines_preserving_images(
                        cursor_row_index,
                        bottom_row_index,
                        requested_line_count,
                        background_fill_style,
                    );
                }
            }
            // DL — delete n lines at the cursor row, scrolling the rest of the
            // region up. Same region guard and cursor handling as IL.
            'M' => {
                let (top_row_index, bottom_row_index) = self.get_scroll_region_bounds();
                if (top_row_index..=bottom_row_index).contains(&self.get_active_cursor().row) {
                    let requested_line_count = get_cursor_move_count(csi_parameters);
                    let background_fill_style =
                        self.get_active_render().style.get_background_fill_style();
                    let cursor_row_index = self.get_active_cursor().row;
                    self.delete_lines_into_scrollback(
                        cursor_row_index,
                        bottom_row_index,
                        requested_line_count,
                        background_fill_style,
                    );
                }
            }
            // SU — scroll the region up by n (`CSI Ps S`); the cursor stays put.
            'S' => {
                let requested_line_count = get_cursor_move_count(csi_parameters);
                let background_fill_style =
                    self.get_active_render().style.get_background_fill_style();
                let (top_row_index, bottom_row_index) = self.get_scroll_region_bounds();
                self.delete_lines_into_scrollback(
                    top_row_index,
                    bottom_row_index,
                    requested_line_count,
                    background_fill_style,
                );
            }
            // SD — scroll the region down by n; the cursor stays put. `CSI Ps T`
            // scrolls only with 0 or 1 parameter (`CSI <5 params> T` is xterm
            // highlight mouse tracking); `CSI Ps ^` (ECMA-48) always scrolls.
            'T' | '^' => {
                if action == '^' || csi_parameters.len() <= 1 {
                    let requested_line_count = get_cursor_move_count(csi_parameters);
                    let background_fill_style =
                        self.get_active_render().style.get_background_fill_style();
                    let (top_row_index, bottom_row_index) = self.get_scroll_region_bounds();
                    self.insert_lines_preserving_images(
                        top_row_index,
                        bottom_row_index,
                        requested_line_count,
                        background_fill_style,
                    );
                }
            }
            // SM / RM — set or reset ANSI modes, each mode of the list in turn.
            // IRM (`4`) is the only stored one; every other mode changes nothing.
            'h' | 'l' => {
                for csi_parameter_numbers in csi_parameters.iter() {
                    if csi_parameter_numbers.first() == Some(&4) {
                        self.modes.is_insert_mode_enabled = action == 'h';
                    }
                }
            }
            // DECSTBM — set the top/bottom scroll margins (1-based; defaults are
            // the full screen). An invalid range (top not above bottom) is
            // ignored; a full-screen span clears the region to `None`. The cursor
            // is homed to the top-left.
            'r' => {
                let top_row_index = get_cursor_coordinate(csi_parameters, 0).min(last_row_index);
                let bottom_row_index = get_parameter_number_at(csi_parameters, 1)
                    .filter(|&parameter_number| parameter_number != 0)
                    .map_or(last_row_index, |parameter_number| parameter_number - 1)
                    .min(last_row_index);
                if top_row_index < bottom_row_index {
                    let scroll_region = if top_row_index == 0 && bottom_row_index == last_row_index
                    {
                        None
                    } else {
                        Some((top_row_index, bottom_row_index))
                    };
                    match self.active_screen {
                        Screen::Primary => self.primary_scroll_region = scroll_region,
                        Screen::Alternate => self.alternate_scroll_region = scroll_region,
                    }
                    self.move_cursor_to(0, 0);
                }
            }
            // Any other CSI final byte is ignored.
            _ => {}
        }
    }

    /// Handle charset designation, cursor save/restore, line movement,
    /// tab-stop setup, the DECALN screen alignment test (`ESC # 8`), and
    /// terminal reset ESC sequences.
    fn esc_dispatch(&mut self, intermediates: &[u8], should_ignore: bool, final_byte: u8) {
        // Any ESC sequence ends a text run, so no following glyph folds into it,
        // and a following REP repeats nothing.
        self.reset_cluster();
        self.last_printed_character = None;
        if should_ignore {
            return;
        }
        // Charset designation: `ESC (`/`)`/`*`/`+` Fc designates G0/G1/G2/G3.
        // vte collects the `(`/`)`/`*`/`+` into `intermediates`; `final_byte`
        // names the set. The plain-ESC match below runs only with no
        // intermediate.
        match intermediates {
            b"(" => return self.designate_charset(0, final_byte),
            b")" => return self.designate_charset(1, final_byte),
            b"*" => return self.designate_charset(2, final_byte),
            b"+" => return self.designate_charset(3, final_byte),
            // DECALN — fill the screen with `E` (`ESC # 8`).
            b"#" if final_byte == b'8' => return self.apply_screen_alignment_test(),
            // Any other intermediate is ignored, `ESC # 3` to `ESC # 6` among them.
            [_, ..] => return,
            // No intermediate: fall through to the plain-ESC finals below.
            [] => {}
        }
        match final_byte {
            // DECSC — save cursor and pen.
            b'7' => self.save_cursor(),
            // DECRC — restore cursor and pen.
            b'8' => self.restore_cursor(),
            // IND — move down one line, scrolling at the bottom margin.
            b'D' => {
                self.apply_linefeed();
                self.clear_wrap_latch();
            }
            // NEL — move down one line, then return to the active left
            // horizontal margin.
            b'E' => {
                self.apply_linefeed();
                let (minimum_column_index, _) = self.get_horizontal_margin_bounds();
                self.get_active_cursor_mut().column = minimum_column_index;
                self.clear_wrap_latch();
            }
            // HTS — set a horizontal tab stop at the cursor.
            b'H' => self.set_tab_stop(),
            // RI — reverse index (reverse line feed).
            b'M' => self.apply_reverse_index(),
            // RIS — restore terminal display state to its initial values.
            b'c' => self.apply_hard_reset(),
            // Any other ESC final is ignored.
            _ => {}
        }
    }

    /// Handle an Operating System Command (OSC) sequence. A shell marker
    /// (OSC 133) is read from `osc_parameters`; `OSC 133 ; A` adds a
    /// [`ProgramStatusFact::PromptStarted`]. The window/icon title (OSC
    /// 0/1/2), the working-directory report (OSC 7) and the desktop
    /// notifications (OSC 9, OSC 777, OSC 99) take the oldest queued OSC text
    /// (`apply_next_osc_text`). Any other OSC command, `OSC 7501` among
    /// them, is ignored.
    fn osc_dispatch(&mut self, osc_parameters: &[&[u8]], _is_bell_terminated: bool) {
        // Any OSC ends a text run, so no following glyph folds into it, and a
        // following REP repeats nothing.
        self.reset_cluster();
        self.last_printed_character = None;
        if let Some(marker) = parse_osc133(osc_parameters) {
            match marker {
                Osc133::Prompt => {
                    let prompt_row_index = self.get_active_cursor().row;
                    self.get_active_grid_mut()
                        .set_prompt_mark(prompt_row_index, true);
                    self.shell_integration_state = ShellIntegrationState::Prompt;
                    self.push_program_fact(ProgramFact::ProgramStatus(
                        ProgramStatusFact::PromptStarted,
                    ));
                }
                Osc133::Input => {
                    self.shell_integration_state = ShellIntegrationState::Input;
                }
                Osc133::CommandStart => {
                    if self.shell_integration_state != ShellIntegrationState::Running {
                        self.shell_integration_state = ShellIntegrationState::Running;
                        self.push_program_fact(ProgramFact::CommandStarted);
                    }
                }
                Osc133::CommandFinished(exit_code) => {
                    if self.shell_integration_state == ShellIntegrationState::Running {
                        self.shell_integration_state = ShellIntegrationState::Prompt;
                        self.push_program_fact(ProgramFact::CommandFinished { exit_code });
                    }
                }
            }
            return;
        }
        let is_osc_text_command = osc_parameters.first().is_some_and(|command_number_bytes| {
            OscTextCommand::from_command_number(command_number_bytes).is_some()
        });
        if is_osc_text_command {
            self.apply_next_osc_text();
        }
    }

    /// Begin a device control string (DCS, `ESC P … ST`): clear any
    /// in-progress grapheme cluster and the last printed character. A
    /// combining mark or variation selector after the DCS does not fold onto
    /// the glyph before it, and a following REP repeats nothing. The body
    /// bytes arrive through `put` and print nothing; the DCS payload changes
    /// nothing.
    fn hook(
        &mut self,
        _dcs_parameters: &vte::Params,
        _intermediates: &[u8],
        _should_ignore: bool,
        _action: char,
    ) {
        self.reset_cluster();
        self.last_printed_character = None;
    }

    /// End a device control string (DCS): clear any in-progress grapheme
    /// cluster and the last printed character. A DCS closed by the 8-bit C1
    /// ST (`0x9C`) reaches no other callback — neither `esc_dispatch` nor
    /// `execute`.
    fn unhook(&mut self) {
        self.reset_cluster();
        self.last_printed_character = None;
    }
}

impl TerminalState {
    /// The print count REP runs for `requested_print_count` prints of
    /// `repeated_character`: the requested count, cut to a count that leaves
    /// the same screen, cursor and grapheme cluster.
    ///
    /// The first print starts a cell, and each next print joins that cell while
    /// the cluster rule lets it ([`count_repeat_prints_per_cell`]); the next
    /// print that does not join starts the next cell. The cells before the last
    /// one are cut by [`Self::compute_repeat_cell_count`] at the width a joined
    /// cell ends at, and every print of the last cell stays. Example: `A`
    /// takes one print per cell, so 100 prints are 99 cells and one more print.
    /// A regional indicator takes two prints per flag cell, so 5 prints are 2
    /// flag cells and one more print.
    fn compute_repeat_print_count(
        &self,
        requested_print_count: usize,
        repeated_character: char,
    ) -> usize {
        let mapped_character = self.map_charset(repeated_character);
        let Some((prints_per_cell, cell_width)) = count_repeat_prints_per_cell(mapped_character)
        else {
            return requested_print_count.min(MAX_GRAPHEME_CONTINUATION_COUNT + 1);
        };
        let requested_cell_count = requested_print_count.div_ceil(prints_per_cell);
        if requested_cell_count == 0 {
            return 0;
        }
        let last_cell_print_count =
            requested_print_count - (requested_cell_count - 1) * prints_per_cell;
        let complete_cell_count =
            self.compute_repeat_cell_count(requested_cell_count - 1, cell_width);
        complete_cell_count * prints_per_cell + last_cell_print_count
    }

    /// The cell count REP fills for `requested_cell_count` cells of width
    /// `character_cell_count`, each started by one print: the requested count,
    /// cut to a count that leaves the same screen and the same cursor.
    ///
    /// Each print uses the wrap bounds of the cursor column, and those bounds
    /// change when the cursor enters the left and right margins. The column
    /// and wrap latch after each wrap repeat in a cycle. The cap is the cells
    /// before that cycle, plus the grid row count times the cycle's cells,
    /// plus the remainder of the requested count past the cells before the
    /// cycle. On a 6x2 grid with margins on columns 2 to 5 and the cursor at
    /// column 0, the first row takes 5 cells to run into the margins, every
    /// later row takes 4, and 100 requested cells are cut to 16.
    fn compute_repeat_cell_count(
        &self,
        requested_cell_count: usize,
        character_cell_count: usize,
    ) -> usize {
        let Some((transient_cell_count, cycle_cell_count)) =
            self.compute_repeat_cell_cycle(requested_cell_count, character_cell_count)
        else {
            return requested_cell_count;
        };
        let (grid_row_count, _) = self.get_active_grid().get_grid_dimensions();
        let screen_cell_count =
            transient_cell_count + usize::from(grid_row_count) * cycle_cell_count;
        if requested_cell_count <= screen_cell_count {
            return requested_cell_count;
        }
        screen_cell_count + (requested_cell_count - transient_cell_count) % cycle_cell_count
    }

    /// The cells before the repeat cycle and the cells in one cycle, for REP,
    /// or `None` when `requested_cell_count` cells end before the cycle
    /// closes. A cell that wraps ends a segment; the column and wrap latch at
    /// the start of each segment repeat, so the cycle closes within two grid
    /// widths of cells. A count that ends inside the first segment counts only
    /// its own cells and allocates nothing.
    fn compute_repeat_cell_cycle(
        &self,
        requested_cell_count: usize,
        character_cell_count: usize,
    ) -> Option<(usize, usize)> {
        let cursor = self.get_active_cursor();
        let mut segment_start = (cursor.column, cursor.is_wrap_pending);
        let mut counted_cell_count = 0;
        let mut segment_start_states: Vec<(u16, bool)> = Vec::new();
        let mut segment_cell_counts: Vec<usize> = Vec::new();
        loop {
            if let Some(cycle_start_index) = segment_start_states
                .iter()
                .position(|segment_start_state| *segment_start_state == segment_start)
            {
                let transient_cell_count = segment_cell_counts[..cycle_start_index].iter().sum();
                let cycle_cell_count = segment_cell_counts[cycle_start_index..]
                    .iter()
                    .sum::<usize>()
                    .max(1);
                return Some((transient_cell_count, cycle_cell_count));
            }
            let (cell_count, next_segment_start) = self.count_repeat_cells_until_wrap(
                segment_start,
                character_cell_count,
                requested_cell_count - counted_cell_count,
            )?;
            counted_cell_count += cell_count;
            segment_start_states.push(segment_start);
            segment_cell_counts.push(cell_count);
            segment_start = next_segment_start;
        }
    }

    /// The cells from `segment_start` until the cell that wraps, and the cursor
    /// it leaves behind: the column and wrap latch of the next segment. `None`
    /// when `cell_limit` cells are counted before that cell.
    fn count_repeat_cells_until_wrap(
        &self,
        mut segment_start: (u16, bool),
        character_cell_count: usize,
        cell_limit: usize,
    ) -> Option<(usize, (u16, bool))> {
        let character_cell_count = character_cell_count as u16;
        let mut cell_count = 0;
        loop {
            if cell_count >= cell_limit {
                return None;
            }
            let (mut column_index, is_wrap_pending) = segment_start;
            if is_wrap_pending {
                column_index = self.get_horizontal_wrap_bounds_for_column(column_index).0;
            }
            let (first_column_index, last_column_index) =
                self.get_horizontal_wrap_bounds_for_column(column_index);
            cell_count += 1;
            // A wide glyph at the right bound: with autowrap off it is dropped,
            // and with autowrap on the bound is blanked and the glyph begins
            // the next row.
            if character_cell_count == 2
                && column_index == last_column_index
                && first_column_index < last_column_index
            {
                if !self.modes.is_autowrap_enabled {
                    return Some((cell_count, (column_index, false)));
                }
                let end_column_index = first_column_index + 1;
                if end_column_index >= last_column_index {
                    return Some((cell_count, (last_column_index, true)));
                }
                return Some((cell_count, (end_column_index + 1, false)));
            }
            let end_column_index = column_index + character_cell_count - 1;
            if end_column_index >= last_column_index {
                return Some((
                    cell_count,
                    (last_column_index, self.modes.is_autowrap_enabled),
                ));
            }
            segment_start = (end_column_index + 1, false);
        }
    }

    /// Write the glyph the last print placed at the cluster base again at each
    /// next column of the cursor row, for at most `print_limit` prints, and
    /// return how many it wrote. The row, the cursor and the cluster base end as
    /// the same prints leave them: in insert mode the cells from the cursor to
    /// the right margin first move right by the run's width, then
    /// [`Self::place_glyph_run`] writes the run. The writes stop before the
    /// print that reaches the wrap bound, and before a column whose wrap bounds
    /// differ from the first column's: a run that starts left of the left
    /// margin ends at the column before it. Nothing is written while the wrap
    /// latch is armed, when the cursor is not just past the cluster base, or
    /// when a further print of the glyph joins its cell. Example: a print of
    /// `A` at column 0 of an 8-column row leaves the cursor at column 1; with
    /// `print_limit` 10 this writes `A` at columns 1 to 6, returns 6, and
    /// leaves the cursor at column 7.
    fn repeat_placed_glyph_in_row(&mut self, print_limit: usize) -> usize {
        if print_limit == 0 || self.get_active_cursor().is_wrap_pending {
            return 0;
        }
        let Some((base_row_index, base_column_index)) = self.cluster_base else {
            return 0;
        };
        let mut cluster_characters = self.cluster.chars();
        let (Some(base_character), None) = (cluster_characters.next(), cluster_characters.next())
        else {
            return 0;
        };
        if self.is_character_continuing_cluster(base_character) {
            return 0;
        }
        let Some(base_cell) = self
            .get_active_grid()
            .get_cell(base_row_index, base_column_index)
            .cloned()
        else {
            return 0;
        };
        let glyph_width = u16::from(base_cell.get_display_width());
        let cursor = self.get_active_cursor();
        if glyph_width == 0
            || cursor.row != base_row_index
            || cursor.column != base_column_index + glyph_width
        {
            return 0;
        }
        let first_column_index = cursor.column;
        let run_wrap_bounds = self.get_horizontal_wrap_bounds_for_column(first_column_index);
        let mut next_column_index = first_column_index;
        let mut glyph_count: u16 = 0;
        while usize::from(glyph_count) < print_limit
            && next_column_index + glyph_width - 1 < run_wrap_bounds.1
            && self.get_horizontal_wrap_bounds_for_column(next_column_index) == run_wrap_bounds
        {
            next_column_index += glyph_width;
            glyph_count += 1;
        }
        if glyph_count == 0 {
            return 0;
        }
        if self.modes.is_insert_mode_enabled {
            self.edit_cells_at_cursor(glyph_count * glyph_width, CellEdit::InsertBlanks);
        }
        self.place_glyph_run(base_row_index, first_column_index, base_cell, glyph_count);
        self.cluster_base = Some((base_row_index, next_column_index - glyph_width));
        self.get_active_cursor_mut().column = next_column_index;
        usize::from(glyph_count)
    }

    /// Take the oldest queued [`OscText`](self::osc::OscText) and apply it. An empty queue and a
    /// text with `argument_bytes: None` change nothing.
    ///
    /// - `Title`: the text, decoded lossily (a non-UTF-8 byte becomes U+FFFD)
    ///   and passed through `sanitize_reported_text`, becomes the title.
    /// - `WorkingDirectory`: the text, parsed by
    ///   `parse_osc7_working_directory`, becomes the reported working
    ///   directory. A text that does not parse leaves the last one in place.
    /// - `Osc9Notification`, `Osc777Notification` and `Osc99Notification`:
    ///   the notification fact the text completes, if any, is added.
    ///
    /// `Title` with `a;b;c` sets the title `a;b;c`.
    fn apply_next_osc_text(&mut self) {
        let Some(osc_text) = self.osc_texts.pop_front() else {
            return;
        };
        let Some(argument_bytes) = osc_text.argument_bytes else {
            return;
        };
        let program_fact = match osc_text.osc_text_command {
            OscTextCommand::Title => {
                let title = Some(sanitize_reported_text(&String::from_utf8_lossy(
                    &argument_bytes,
                )));
                if self.title != title {
                    self.title = title;
                    self.is_title_changed = true;
                }
                None
            }
            OscTextCommand::WorkingDirectory => {
                if let Some(reported_working_directory) =
                    parse_osc7_working_directory(&argument_bytes)
                {
                    if self.reported_working_directory.as_ref() != Some(&reported_working_directory)
                    {
                        self.reported_working_directory = Some(reported_working_directory);
                        self.is_working_directory_changed = true;
                    }
                }
                None
            }
            OscTextCommand::Osc9Notification => parse_osc9_notification(&argument_bytes),
            OscTextCommand::Osc777Notification => parse_osc777_notification(&argument_bytes),
            OscTextCommand::Osc99Notification => {
                apply_osc99_sequence(&mut self.open_osc99_notification, &argument_bytes)
            }
        };
        if let Some(program_fact) = program_fact {
            self.push_program_fact(program_fact);
        }
    }
}

impl TerminalState {
    /// Apply one DEC private mode from a DECSET (`h`) / DECRST (`l`) list — the
    /// `25` in `CSI ? 25 h`, for instance. `screen_at_start` is the screen that
    /// was active when the list began: `?1049` entry runs when it is not the
    /// alternate, even after an earlier `?47` in the same list swapped; every
    /// other switch reads the live `self.active_screen`. An unrecognized mode changes
    /// nothing.
    ///
    /// `apply_dec_private_mode('h', 25, Primary)` shows the cursor on the active
    /// screen; `apply_dec_private_mode('l', 1000, _)` turns Normal mouse
    /// tracking off only when Normal is the level currently set, and changes
    /// nothing when another level is set.
    fn apply_dec_private_mode(
        &mut self,
        mode_action: char,
        dec_private_mode_number: u16,
        screen_at_start: Screen,
    ) {
        match (mode_action, dec_private_mode_number) {
            // DECSET `?47`/`?1047` — switch to the alternate buffer, leaving
            // its cells and cursor untouched. Crossing from the primary gives
            // an alternate with no grid its blank grid, then clones the
            // primary's render state (pen, charsets, GL slot) into the
            // alternate.
            ('h', 47 | 1047) => {
                if self.active_screen == Screen::Primary {
                    self.allocate_alternate_grid();
                    self.alternate_render = self.primary_render;
                }
                self.active_screen = Screen::Alternate;
            }
            // DECSET `?1049` — DECSC the primary cursor (the primary fields
            // directly, whichever screen is live), clone the primary's render
            // state into the alternate, reset the alternate to a fresh buffer,
            // give it a blank grid, seed its cursor position from the primary,
            // then switch. Runs when the list began off the alternate, even
            // after an earlier `?47` in the same list swapped. The alternate
            // inherits no cells, cursor, wrap latch, saved cursor, or scroll
            // region from a previous session.
            ('h', 1049) => {
                if screen_at_start != Screen::Alternate {
                    self.save_primary_cursor();
                    // Clone the primary's render state into the alternate.
                    self.alternate_render = self.primary_render;
                    self.reset_alternate_buffer();
                    self.allocate_alternate_grid();
                    self.seed_alternate_cursor();
                    self.active_screen = Screen::Alternate;
                }
            }
            // DECSET `?1048` — save the active screen's cursor only.
            ('h', 1048) => self.save_cursor(),
            // DECSET `?25` (DECTCEM) — show the cursor. Visibility is per
            // screen: this sets only the active screen's.
            ('h', 25) => self.get_active_cursor_mut().is_visible = true,
            // DECRST `?47` — switch back to the primary buffer, leaving the
            // alternate's cells and cursor as they are.
            ('l', 47) => self.active_screen = Screen::Primary,
            // DECRST `?1047` — reset the alternate buffer (free its grid +
            // scroll region + cursor), then switch back to the primary. Only
            // while the alternate is live: after an earlier exit in the same
            // list, a no-op.
            ('l', 1047) => {
                if self.active_screen == Screen::Alternate {
                    self.reset_alternate_buffer();
                    self.active_screen = Screen::Primary;
                }
            }
            // DECRST `?1049` — `?1047 l` then `?1048 l`: the clear and the
            // switch to the primary run only while the alternate is live (a
            // second clearing exit is a no-op); the DECRC cursor restore
            // always runs, on the screen that is live after the switch.
            ('l', 1049) => {
                if self.active_screen == Screen::Alternate {
                    self.reset_alternate_buffer();
                    self.active_screen = Screen::Primary;
                }
                self.restore_cursor();
            }
            // DECRST `?1048` — restore the active screen's cursor only.
            ('l', 1048) => self.restore_cursor(),
            // DECRST `?25` (DECTCEM) — hide the cursor.
            ('l', 25) => self.get_active_cursor_mut().is_visible = false,
            // `?2004` — bracketed paste: the input layer wraps pasted text in
            // `ESC[200~`…`ESC[201~`.
            ('h', 2004) => self.modes.is_bracketed_paste_enabled = true,
            ('l', 2004) => self.modes.is_bracketed_paste_enabled = false,
            // `?69` (DECLRMM) gates DECSLRM. Resetting the gate also clears
            // both screens' horizontal margins and their stale wrap latches.
            ('h', 69) => self.modes.is_left_right_margin_mode_enabled = true,
            ('l', 69) => self.clear_left_right_margin_mode(),
            // `?6` (DECOM) makes cursor coordinates relative to the active
            // vertical and horizontal margins and homes the cursor on each
            // toggle.
            ('h', 6) => {
                self.get_active_cursor_mut().is_origin_mode_enabled = true;
                self.move_cursor_to(0, 0);
            }
            ('l', 6) => {
                self.get_active_cursor_mut().is_origin_mode_enabled = false;
                self.move_cursor_to(0, 0);
            }
            // Mouse tracking level (`?9`/`?1000`/`?1002`/`?1003`): the four
            // levels are mutually exclusive, and each enable replaces the
            // prior one. A reset turns reporting off only when it names the
            // active level; a reset naming another level falls through to `_`
            // and changes nothing.
            ('h', 9) => self.modes.mouse_tracking = MouseTracking::X10,
            ('h', 1000) => self.modes.mouse_tracking = MouseTracking::Normal,
            ('h', 1002) => self.modes.mouse_tracking = MouseTracking::ButtonMotion,
            ('h', 1003) => self.modes.mouse_tracking = MouseTracking::AnyMotion,
            ('l', 9) if self.modes.mouse_tracking == MouseTracking::X10 => {
                self.modes.mouse_tracking = MouseTracking::Off;
            }
            ('l', 1000) if self.modes.mouse_tracking == MouseTracking::Normal => {
                self.modes.mouse_tracking = MouseTracking::Off;
            }
            ('l', 1002) if self.modes.mouse_tracking == MouseTracking::ButtonMotion => {
                self.modes.mouse_tracking = MouseTracking::Off;
            }
            ('l', 1003) if self.modes.mouse_tracking == MouseTracking::AnyMotion => {
                self.modes.mouse_tracking = MouseTracking::Off;
            }
            // Mouse report encoding (`?1005`/`?1006`/`?1015`), independent of
            // the tracking level and mutually exclusive among themselves: each
            // enable replaces the prior one. A reset returns to the default
            // encoding only when it names the active encoding; a reset naming
            // another encoding falls through to `_` and changes nothing.
            ('h', 1005) => self.modes.mouse_encoding = MouseEncoding::Utf8,
            ('h', 1006) => self.modes.mouse_encoding = MouseEncoding::Sgr,
            ('h', 1015) => self.modes.mouse_encoding = MouseEncoding::Urxvt,
            ('l', 1005) if self.modes.mouse_encoding == MouseEncoding::Utf8 => {
                self.modes.mouse_encoding = MouseEncoding::Default;
            }
            ('l', 1006) if self.modes.mouse_encoding == MouseEncoding::Sgr => {
                self.modes.mouse_encoding = MouseEncoding::Default;
            }
            ('l', 1015) if self.modes.mouse_encoding == MouseEncoding::Urxvt => {
                self.modes.mouse_encoding = MouseEncoding::Default;
            }
            // `?1007` — alternate-screen scroll: wheel motion becomes
            // cursor arrow keys on the alternate screen.
            ('h', 1007) => self.modes.is_alternate_scroll_enabled = true,
            ('l', 1007) => self.modes.is_alternate_scroll_enabled = false,
            // `?80` — Sixel scrolling: a graphic may move the primary screen
            // content into scrollback when it reaches the bottom.
            ('h', 80) => self.modes.is_sixel_scrolling_enabled = false,
            ('l', 80) => self.modes.is_sixel_scrolling_enabled = true,
            // `?1070` — Sixel color registers: each graphic starts with
            // private registers when enabled and uses shared registers when
            // disabled.
            ('h', 1070) => self.modes.is_sixel_private_color_registers_enabled = true,
            ('l', 1070) => self.modes.is_sixel_private_color_registers_enabled = false,
            // `?8452` — Sixel cursor movement: leave the cursor to the right
            // of the graphic when enabled.
            ('h', 8452) => self.modes.is_sixel_cursor_right_enabled = true,
            ('l', 8452) => self.modes.is_sixel_cursor_right_enabled = false,
            // `?7` (DECAWM) — autowrap. On (the default): a glyph at the
            // last column parks there and the next glyph wraps to a new
            // line. Off: the cursor stays pinned and further glyphs
            // overwrite the last column in place.
            ('h', 7) => self.modes.is_autowrap_enabled = true,
            ('l', 7) => self.modes.is_autowrap_enabled = false,
            // `?1` (DECCKM) — application cursor keys. The input layer reads
            // this to pick the arrow-key byte form (`ESC O A` vs `ESC [ A`).
            ('h', 1) => self.modes.is_application_cursor_keys_enabled = true,
            ('l', 1) => self.modes.is_application_cursor_keys_enabled = false,
            // `?5` (DECSCNM) — reverse video. The renderer reads this to
            // swap foreground and background across the whole screen.
            ('h', 5) => self.modes.is_reverse_video_enabled = true,
            ('l', 5) => self.modes.is_reverse_video_enabled = false,
            // `?12` (att610) — cursor blink. The renderer reads this to
            // blink the cursor cell.
            ('h', 12) => self.modes.is_cursor_blink_enabled = true,
            ('l', 12) => self.modes.is_cursor_blink_enabled = false,
            // `?2` (DECANM, VT52), `?3` (DECCOLM, 132-column), `?8` (DECARM,
            // keyboard auto-repeat), and every other DEC private mode: not
            // implemented, ignored.
            _ => {}
        }
    }

    /// Turn DECLRMM (`?69`) off and clear both screens' horizontal margins. A
    /// screen that had margins also loses its cursor's deferred-wrap latch.
    fn clear_left_right_margin_mode(&mut self) {
        if self.primary_horizontal_margins.is_some() {
            self.primary_cursor.is_wrap_pending = false;
        }
        if self.alternate_horizontal_margins.is_some() {
            self.alternate_cursor.is_wrap_pending = false;
        }
        self.primary_horizontal_margins = None;
        self.alternate_horizontal_margins = None;
        self.modes.is_left_right_margin_mode_enabled = false;
    }

    /// Insert or delete `requested_cell_count` cells at the cursor, as ICH
    /// (`CSI Ps @`), DCH (`CSI Ps P`) and a glyph printed in insert mode do.
    /// [`CellEdit::InsertBlanks`] shifts the cells from the cursor to the
    /// right margin right and fills the gap with blanks in the pen background;
    /// cells shifted past the right margin are lost, with their image
    /// fragments. [`CellEdit::Delete`] removes the cells at the cursor, with
    /// their image fragments, shifts the rest up to the right margin left, and
    /// fills the right end with blanks in the pen background. The cursor stays
    /// and its deferred-wrap latch clears. A cursor outside the left/right
    /// margins changes nothing and keeps its latch.
    ///
    /// Example — in a 5-column row `abcde` with the cursor on `b`, inserting
    /// 2 cells gives `a  bc`, and deleting 2 cells gives `ade  `.
    fn edit_cells_at_cursor(&mut self, requested_cell_count: u16, cell_edit: CellEdit) {
        let cursor_row_index = self.get_active_cursor().row;
        let cursor_column_index = self.get_active_cursor().column;
        let (left_column_index, right_column_index) = self.get_horizontal_margin_bounds();
        if !(left_column_index..=right_column_index).contains(&cursor_column_index) {
            return;
        }
        let background_fill_style = self.get_active_render().style.get_background_fill_style();
        let edited_cell_count =
            requested_cell_count.min(right_column_index - cursor_column_index + 1);
        let first_removed_column_index = match cell_edit {
            CellEdit::InsertBlanks => right_column_index
                .saturating_add(1)
                .saturating_sub(edited_cell_count),
            CellEdit::Delete => cursor_column_index,
        };
        let has_removed_image_fragments = self.discard_active_image_fragments(
            cursor_row_index,
            cursor_row_index.saturating_add(1),
            first_removed_column_index,
            first_removed_column_index.saturating_add(edited_cell_count),
        );
        let active_grid = self.get_active_grid_mut();
        match cell_edit {
            CellEdit::InsertBlanks => active_grid.insert_cells_in_columns(
                cursor_row_index,
                cursor_column_index,
                right_column_index,
                requested_cell_count,
                background_fill_style,
            ),
            CellEdit::Delete => active_grid.delete_cells_in_columns(
                cursor_row_index,
                cursor_column_index,
                right_column_index,
                requested_cell_count,
                background_fill_style,
            ),
        }
        self.finish_native_fragment_removal(has_removed_image_fragments);
        self.normalize_wide_pairs(cursor_row_index);
        self.clear_wrap_latch();
    }

    /// Apply DECSCUSR (`CSI Ps SP q`) — the sequence an editor sends to change
    /// the cursor's look as it changes mode: vim sends `CSI 2 SP q` (steady
    /// block) for normal mode and `CSI 5 SP q` (blinking bar) for insert.
    ///
    /// One value carries both the shape and whether it blinks. Values `1`–`6`
    /// name a style: the odd ones blink, the even ones are steady. The blink
    /// half is written into `modes.is_cursor_blink_enabled`, the same field `?12` writes:
    /// `CSI 2 SP q` ("steady block") stops a blink an earlier `CSI ? 12 h`
    /// started.
    ///
    /// `0` clears the shape to `None` and blink to off: the pane asks for no
    /// style, and the renderer keeps the user's own configured cursor.
    ///
    /// An unknown value (`CSI 9 SP q`) changes nothing; the style already set
    /// stands.
    fn set_cursor_style(&mut self, csi_parameters: &vte::Params) {
        let (cursor_shape, is_blinking) =
            match get_first_parameter_number(csi_parameters).unwrap_or(0) {
                0 => (None, false),
                1 => (Some(CursorShape::Block), true),
                2 => (Some(CursorShape::Block), false),
                3 => (Some(CursorShape::Underline), true),
                4 => (Some(CursorShape::Underline), false),
                5 => (Some(CursorShape::Bar), true),
                6 => (Some(CursorShape::Bar), false),
                _ => return,
            };
        self.modes.cursor_shape = cursor_shape;
        self.modes.is_cursor_blink_enabled = is_blinking;
    }
}

/// What [`TerminalState::edit_cells_at_cursor`] does to the cells at the
/// cursor.
#[derive(Clone, Copy)]
enum CellEdit {
    /// Shift the cells right and fill the gap with blanks (ICH).
    InsertBlanks,
    /// Remove the cells and shift the rest left (DCH).
    Delete,
}

/// The prints REP takes per cell for `repeated_character`, already mapped
/// through the charset, and the width that cell ends at, or `None` when every
/// print after the first joins the first cell. The first print starts the
/// cell, and each next print joins it while [`is_character_continuing_text`]
/// says so; the cell takes at most [`MAX_GRAPHEME_CONTINUATION_COUNT`] joined
/// prints. Example: `A` gives `Some((1, 1))`, `你` gives `Some((1, 2))`, and
/// a regional indicator gives `Some((2, 2))`: two make one flag cell.
fn count_repeat_prints_per_cell(repeated_character: char) -> Option<(usize, usize)> {
    let mut cluster_text = String::from(repeated_character);
    let mut joined_print_count = 0;
    while is_character_continuing_text(&mut cluster_text, repeated_character) {
        if joined_print_count == MAX_GRAPHEME_CONTINUATION_COUNT {
            return None;
        }
        cluster_text.push(repeated_character);
        joined_print_count += 1;
    }
    let cell_width = compute_text_display_width(&cluster_text).clamp(1, 2);
    Some((joined_print_count + 1, cell_width))
}

#[cfg(test)]
mod tests;
