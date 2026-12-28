//! Hard and soft terminal reset state changes, and the DECALN screen alignment test.

use koshi_sixel::SixelPalette;

use crate::grid::state::{Grid, RowEnd};
use crate::state::{
    build_default_tab_stops, AlternateScreen, Cursor, ProgramFact, ProgramStatusFact, RenderState,
    Screen, ShellIntegrationState, TerminalModes, TerminalState,
};
use crate::style::Style;

impl TerminalState {
    /// DECSTR (`CSI ! p`). On the active screen: shows the cursor, clears the
    /// deferred-wrap latch, drops the saved cursor, resets the pen, charsets, and
    /// GL slot, clears origin mode and the scroll region, and clears both screens'
    /// horizontal margins and DECLRMM. Turns off insert mode (`4`) and
    /// application cursor keys (`?1`), and turns autowrap (`?7`) on. Ends the
    /// in-progress grapheme cluster. Cells, image placements, the cursor
    /// position, tab stops, the title, the reported cwd, scrollback, both
    /// screens' Kitty keyboard flag stacks, and every other mode stay.
    pub(super) fn apply_soft_reset(&mut self) {
        let active_cursor = self.get_active_cursor_mut();
        active_cursor.is_visible = true;
        active_cursor.is_wrap_pending = false;
        active_cursor.is_origin_mode_enabled = false;
        active_cursor.saved = None;

        *self.get_active_render_mut() = RenderState::new();
        *self.scroll_region_mut() = None;
        self.clear_left_right_margin_mode();
        self.modes.is_insert_mode_enabled = false;
        self.modes.is_application_cursor_keys_enabled = false;
        self.modes.is_autowrap_enabled = true;
        self.reset_cluster();
    }

    /// RIS (`ESC c`). Blanks the primary screen at its current size with the
    /// default style, frees the alternate grid ([`AlternateScreen::Blank`] in
    /// the default style), makes the primary screen active, clears scrollback,
    /// homes and shows both cursors with no wrap latch and no saved cursor, clears both
    /// image-placement lists, resets both render states, every mode, both
    /// vertical and horizontal margin pairs, both Kitty keyboard flag stacks,
    /// the tab stops (every eighth column), the
    /// title, the OSC 133 shell state and the link table, ends the in-progress
    /// grapheme cluster, and adds a [`ProgramStatusFact::TerminalReset`] fact.
    /// The next link number keeps counting. The reported cwd, queued device
    /// replies, the program facts not yet taken, and the scrollback's total
    /// pushed line count stay.
    pub(super) fn apply_hard_reset(&mut self) {
        self.last_printed_character = None;
        let (row_count, column_count) = self.primary.get_grid_dimensions();
        self.primary = Grid::build_blank(row_count, column_count, Style::default());
        self.alternate = AlternateScreen::Blank {
            fill_style: Style::default(),
        };
        self.active_screen = Screen::Primary;
        self.clear_all_image_placements();
        self.scrollback.clear_scrollback();
        self.hyperlink_table.clear_entries();

        let reset_cursor = Cursor {
            row: 0,
            column: 0,
            is_visible: true,
            is_wrap_pending: false,
            is_origin_mode_enabled: false,
            saved: None,
        };
        self.primary_cursor = reset_cursor;
        self.alternate_cursor = reset_cursor;
        self.primary_render = RenderState::new();
        self.alternate_render = RenderState::new();
        self.modes = TerminalModes::default();
        self.end_synchronized_update();
        self.sixel_palette = SixelPalette::default();
        self.primary_scroll_region = None;
        self.alternate_scroll_region = None;
        self.primary_horizontal_margins = None;
        self.alternate_horizontal_margins = None;
        self.primary_keyboard_stack.clear_keyboard_flag_entries();
        self.alternate_keyboard_stack.clear_keyboard_flag_entries();
        self.tab_stops = build_default_tab_stops(column_count);
        if self.title.take().is_some() {
            self.is_title_changed = true;
        }
        self.shell_integration_state = ShellIntegrationState::default();
        self.reset_cluster();
        self.push_program_fact(ProgramFact::ProgramStatus(ProgramStatusFact::TerminalReset));
    }

    /// DECALN (`ESC # 8`), the screen alignment test, on the active screen:
    /// removes every image placement and native image fragment of the active
    /// screen, turns origin mode off, clears the deferred-wrap latch, resets the
    /// pen to the default style, removes the scroll region and the horizontal
    /// margins, moves the cursor to row 0, column 0, and fills every cell with
    /// `E` in the default style. Every row ends hard and has no prompt mark.
    /// The charsets, the GL slot, DECLRMM, the saved cursor, the tab stops,
    /// scrollback and the other screen stay.
    ///
    /// Example — a 3×2 screen holding a red `ab` with the cursor at (0, 2)
    /// reads `EEE` and `EEE` in the default style, with the cursor at (0, 0).
    pub(super) fn apply_screen_alignment_test(&mut self) {
        let (row_count, column_count) = self.get_active_grid().get_grid_dimensions();
        let mut has_removed_image_fragments = false;
        for row_index in 0..row_count {
            has_removed_image_fragments |=
                self.clear_image_fragments_at_cells(row_index, 0, column_count);
        }
        self.clear_active_image_placements();
        self.finish_native_fragment_removal(has_removed_image_fragments);

        let active_cursor = self.get_active_cursor_mut();
        active_cursor.is_origin_mode_enabled = false;
        active_cursor.is_wrap_pending = false;
        active_cursor.row = 0;
        active_cursor.column = 0;
        self.get_active_render_mut().style = Style::default();
        *self.scroll_region_mut() = None;
        *self.get_horizontal_margins_mut() = None;

        let alignment_row_bytes = vec![b'E'; usize::from(column_count)];
        let active_grid = self.get_active_grid_mut();
        for row_index in 0..row_count {
            active_grid.write_ascii_cells(row_index, 0, &alignment_row_bytes, Style::default());
            active_grid.set_row_end(row_index, RowEnd::Hard);
            active_grid.set_prompt_mark(row_index, false);
        }
    }
}
