//! The viewer's open floating pane tray: its floating chrome, its top border,
//! and one tile per slot, drawn over the floating panes.

use ratatui::buffer::Buffer;
use ratatui::style::{Modifier, Style};

use koshi_core::geometry::{Point, Rect, Size};

use crate::floating_chrome::FLOATING_PANE_TRAY_FRAME_KEYS;
use crate::floating_pane_tray::{
    compute_tray_tile_count, select_toggle_minimize_all_label_text, FloatingPaneTrayLayout,
};
use crate::pane_label::fit_pane_label;
use crate::snapshot::{FloatingPane, FloatingPaneTray, KeymapHints, RenderSnapshot};
use crate::theme::Theme;

use super::floating::{draw_floating_frame, draw_frame_keys, write_frame_label};
use super::style::{
    compute_attention_border_style, compute_focused_border_style, compute_hover_border_style,
    compute_placement_hover_border_style, compute_unfocused_border_style,
};
use super::{
    draw_pane_border, get_text_width, mark_waiting_name, place_screen_rect, write_text_clipped,
    DrawnRows,
};

/// The text of the tile that creates a floating pane.
const NEW_FLOATING_PANE_TILE_TEXT: &str = "+ new";

/// The tray's title while the hovered or selected tile has no name.
const TRAY_TITLE_TEXT: &str = "Floating panes";

/// The tray's name in a top border too narrow for [`TRAY_TITLE_TEXT`] and the
/// tile's name.
const TRAY_SHORT_TITLE_TEXT: &str = "Panes";

/// The mark before the name of the selected tile.
pub(super) const SELECTED_MARK_TEXT: &str = "▌";

/// The tray's title in `column_count` cells: `Floating panes · htop` for the
/// tile `tile_index` of a floating pane with the name `htop`, and
/// `Floating panes` for a tile with no name. Cells too few for the whole text
/// give `Panes · htop`, and then cut the pane's name.
fn format_tray_title(
    render_snapshot: &RenderSnapshot,
    tile_index: usize,
    column_count: u16,
) -> String {
    let find_pane_label = |label_column_count: u16| {
        render_snapshot
            .session_snapshot
            .floating_panes
            .get(tile_index)
            .map(|floating_pane| {
                format_floating_pane_label(render_snapshot, floating_pane, label_column_count)
            })
            .filter(|pane_label| !pane_label.is_empty())
    };
    let Some(whole_pane_label) = find_pane_label(u16::MAX) else {
        return TRAY_TITLE_TEXT.to_owned();
    };
    let whole_title_text = format!("{TRAY_TITLE_TEXT} · {whole_pane_label}");
    if get_text_width(&whole_title_text) <= column_count {
        return whole_title_text;
    }
    let short_title_head = format!("{TRAY_SHORT_TITLE_TEXT} · ");
    let label_column_count = column_count.saturating_sub(get_text_width(&short_title_head));
    match find_pane_label(label_column_count) {
        Some(pane_label) => format!("{short_title_head}{pane_label}"),
        None => TRAY_SHORT_TITLE_TEXT.to_owned(),
    }
}

/// Draw the open tray `tray_layout` over every cell drawn before it, in this
/// order:
///
/// 1. Draws the floating chrome ([`draw_floating_frame`]) in the focused
///    border style.
/// 2. Writes the title of the tile under the pointer
///    (`floating_pane_tray.hovered_tile_index`), else of the selected tile
///    ([`format_floating_pane_label`]), in the top border's tile title cells, and
///    the label ([`select_toggle_minimize_all_label_text`]) in the label's
///    cells, each fitted to its cells ([`write_text_fitted`]) in the focused
///    border style. The `+ new` tile has no title.
/// 3. Draws each slot's border ring. Slot `i` shows the session's floating
///    pane `i`: its number `i + 1` on the top border as ` <number> `, and its
///    label on the row under it ([`format_floating_pane_label`]), each in the
///    eight cells inside the ring. A floating pane that holds `n` panes, `n`
///    of 2 or more, shows `[n]` at the right end of that row and its title cut
///    to the cells before it ([`write_counted_tile_label`]): the panes of the
///    layout area of its slot while the viewer shows it, and the count
///    [`FloatingPane::Minimized`] carries while the viewer minimized it. A
///    tile whose pane has no title shows its number alone, and `[n]` while it
///    holds 2 panes or more. The slot right after the last floating pane,
///    while a slot is free ([`compute_tray_tile_count`]), is the `+ new`
///    tile: no number, and ` + new` on the row under the top border. Every
///    other slot draws its ring alone.
///
/// A tile is lit while the viewer did not minimize its pane, and gray while
/// the viewer minimized it ([`FloatingPane::is_minimized`]). The `+ new` tile
/// is lit. The text of a tile whose floating pane holds a pane that waits for
/// a person ([`is_floating_pane_waiting`]) takes the attention style, lit or
/// gray. Every other lit tile's text takes the placement hover style, and a
/// gray tile's text and an empty slot's ring the unfocused border style. The
/// selected tile's ring takes the hover border style, and every other tile's
/// ring its text style.
///
/// Every step runs only over the rows `drawn_rows` draws. A tray on no drawn
/// row is not drawn.
///
/// Example: tile `0` of `htop`, lit and selected, at `(7, 2)` reads
/// `╭ 1 ─────╮`, `│▌htop   │` and `╰────────╯`. Tile `1` of `logserver`
/// reads `╭ 2 ─────╮`, `│ logser…│` and `╰────────╯`, and reads `│log… [3]│`
/// on its title row while its floating pane holds 3 panes.
pub(super) fn draw_floating_pane_tray(
    render_snapshot: &RenderSnapshot,
    tray_layout: &FloatingPaneTrayLayout,
    floating_pane_tray: FloatingPaneTray,
    keymap_hints: &KeymapHints,
    theme: &Theme,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    let tray_area = place_screen_rect(tray_layout.tray_rect);
    if !drawn_rows.is_area_drawn(tray_area) {
        return;
    }
    let session_snapshot = &render_snapshot.session_snapshot;
    let tray_style = compute_focused_border_style(theme);
    draw_floating_frame(
        tray_area,
        tray_style,
        theme.border_glyph_set,
        drawn_rows,
        screen_buffer,
    );
    let tile_count = compute_tray_tile_count(session_snapshot.floating_panes.len());
    // The selected tile's place among the tiles, while a tile does not show.
    let position_text = tray_layout.slot_rects[..tile_count]
        .iter()
        .any(|slot_rect| slot_rect.size.row_count == 0)
        .then(|| {
            format!(
                " {}/{tile_count} ",
                floating_pane_tray.selected_tile_index + 1
            )
        });
    draw_frame_keys(
        tray_area,
        FLOATING_PANE_TRAY_FRAME_KEYS,
        keymap_hints,
        position_text.as_deref(),
        tray_style,
        drawn_rows,
        screen_buffer,
    );

    if drawn_rows.is_row_drawn(tray_area.y) {
        let header_tile_index = floating_pane_tray
            .hovered_tile_index
            .unwrap_or(floating_pane_tray.selected_tile_index);
        if let Some(tile_title_rect) = tray_layout.tile_title_rect {
            let title_text = format_tray_title(
                render_snapshot,
                header_tile_index,
                tile_title_rect.size.column_count,
            );
            write_frame_label(screen_buffer, tile_title_rect, &title_text, tray_style);
        }
        if let (Some(toggle_minimize_all_rect), Some(label_text)) = (
            tray_layout.toggle_minimize_all_rect,
            select_toggle_minimize_all_label_text(session_snapshot),
        ) {
            write_frame_label(
                screen_buffer,
                toggle_minimize_all_rect,
                label_text,
                tray_style,
            );
        }
    }

    for (slot_index, slot_rect) in tray_layout.slot_rects.iter().enumerate() {
        if slot_rect.size.row_count == 0 {
            continue;
        }
        let slot_area = place_screen_rect(*slot_rect);
        if slot_index >= tile_count {
            draw_pane_border(
                slot_area,
                compute_unfocused_border_style(theme),
                theme.border_glyph_set,
                drawn_rows,
                screen_buffer,
            );
            continue;
        }
        let floating_pane = session_snapshot.floating_panes.get(slot_index);
        let tile_text_style = if floating_pane
            .is_some_and(|floating_pane| is_floating_pane_waiting(render_snapshot, floating_pane))
        {
            compute_attention_border_style(theme)
        } else if floating_pane.is_some_and(FloatingPane::is_minimized) {
            compute_unfocused_border_style(theme)
        } else {
            compute_placement_hover_border_style(theme)
        };
        let tile_border_style = if slot_index == floating_pane_tray.selected_tile_index {
            compute_hover_border_style(theme)
        } else {
            tile_text_style
        };
        draw_pane_border(
            slot_area,
            tile_border_style,
            theme.border_glyph_set,
            drawn_rows,
            screen_buffer,
        );
        let number_rect = Rect::from_origin_and_size(
            Point {
                column: slot_rect.origin.column + 1,
                row: slot_rect.origin.row,
            },
            Size {
                column_count: slot_rect.size.column_count - 2,
                row_count: 1,
            },
        );
        if floating_pane.is_some() && drawn_rows.is_row_drawn(slot_area.y) {
            write_text_clipped(
                screen_buffer,
                number_rect,
                &format!(" {} ", slot_index + 1),
                tile_border_style,
            );
        }
        let title_row_rect = Rect::from_origin_and_size(
            Point {
                column: number_rect.origin.column,
                row: number_rect.origin.row + 1,
            },
            number_rect.size,
        );
        if !drawn_rows.is_row_drawn(slot_area.y + 1) {
            continue;
        }
        let pane_count = match floating_pane {
            Some(FloatingPane::Shown {
                floating_pane_id, ..
            }) => session_snapshot
                .floating_pane_slots
                .iter()
                .find(|floating_pane_slot| floating_pane_slot.floating_pane_id == *floating_pane_id)
                .map_or(0, |floating_pane_slot| {
                    floating_pane_slot.layout_area.pane_slots.len()
                }),
            Some(FloatingPane::Minimized { pane_count, .. }) => pane_count.get(),
            None => 0,
        };
        let pane_count_text = (pane_count >= 2).then(|| format!("[{pane_count}]"));
        // The label leaves one cell before it, and one cell and the pane count
        // after it.
        let label_cell_count = match &pane_count_text {
            Some(pane_count_text) => title_row_rect
                .size
                .column_count
                .saturating_sub(get_text_width(pane_count_text) + 1),
            None => title_row_rect.size.column_count - 1,
        };
        let tile_label = match floating_pane {
            Some(floating_pane) => {
                format_floating_pane_label(render_snapshot, floating_pane, label_cell_count)
            }
            None => NEW_FLOATING_PANE_TILE_TEXT.to_string(),
        };
        if let Some(pane_count_text) = pane_count_text {
            write_counted_tile_label(
                screen_buffer,
                title_row_rect,
                &tile_label,
                &pane_count_text,
                tile_text_style,
            );
        } else if !tile_label.is_empty() {
            write_text_clipped(
                screen_buffer,
                title_row_rect,
                &format!(" {tile_label} "),
                tile_text_style,
            );
        }
        if slot_index == floating_pane_tray.selected_tile_index {
            let title_row_area = place_screen_rect(title_row_rect);
            screen_buffer.set_style(
                title_row_area,
                Style::default().add_modifier(Modifier::BOLD),
            );
            write_text_clipped(
                screen_buffer,
                Rect::from_origin_and_size(
                    title_row_rect.origin,
                    Size {
                        column_count: 1,
                        row_count: 1,
                    },
                ),
                SELECTED_MARK_TEXT,
                tile_border_style,
            );
        }
    }
}

/// Write `pane_count_text` in `text_style` at the right end of the one-row
/// `text_rect`, and `tile_title` in the cells before it less one blank cell,
/// whole when it fits and ending in `…` when it is wider
/// ([`write_text_fitted`]). With no title, or no cell left for it, the count
/// alone.
///
/// In 8 cells with `[3]`, `htop` reads `htop [3]`, `vim` reads `vim  [3]`,
/// `logserver` reads `log… [3]`, and no title reads `     [3]`.
fn write_counted_tile_label(
    screen_buffer: &mut Buffer,
    text_rect: Rect,
    tile_label: &str,
    pane_count_text: &str,
    text_style: Style,
) {
    let column_count = text_rect.size.column_count;
    let count_start_offset = column_count.saturating_sub(get_text_width(pane_count_text));
    let title_column_count = count_start_offset.saturating_sub(1);
    if title_column_count > 0 {
        write_text_clipped(
            screen_buffer,
            Rect::from_origin_and_size(
                text_rect.origin,
                Size {
                    column_count: title_column_count,
                    row_count: 1,
                },
            ),
            tile_label,
            text_style,
        );
    }
    write_text_clipped(
        screen_buffer,
        Rect::from_origin_and_size(
            Point {
                column: text_rect.origin.column + count_start_offset,
                row: text_rect.origin.row,
            },
            Size {
                column_count: column_count - count_start_offset,
                row_count: 1,
            },
        ),
        pane_count_text,
        text_style,
    );
}

/// Whether a pane of `floating_pane` waits for a person: the `is_waiting` that
/// [`FloatingPane::Minimized`] carries while the viewer minimized it, and
/// while the viewer shows it, whether the [`PaneSnapshot`](crate::snapshot::PaneSnapshot)
/// of a pane of its slot in `render_snapshot` waits.
fn is_floating_pane_waiting(
    render_snapshot: &RenderSnapshot,
    floating_pane: &FloatingPane,
) -> bool {
    match floating_pane {
        FloatingPane::Minimized { is_waiting, .. } => *is_waiting,
        FloatingPane::Shown {
            floating_pane_id, ..
        } => render_snapshot
            .session_snapshot
            .floating_pane_slots
            .iter()
            .find(|floating_pane_slot| floating_pane_slot.floating_pane_id == *floating_pane_id)
            .is_some_and(|floating_pane_slot| {
                floating_pane_slot
                    .layout_area
                    .pane_slots
                    .iter()
                    .any(|pane_slot| {
                        render_snapshot
                            .find_pane_snapshot(pane_slot.pane_id)
                            .is_some_and(|pane_snapshot| pane_snapshot.is_waiting)
                    })
            }),
    }
}

/// The label of `floating_pane` in `maximum_cell_count` cells
/// ([`fit_pane_label`]): the name and the folder of the pane's
/// [`PaneSnapshot`](crate::snapshot::PaneSnapshot) while the viewer shows it,
/// and those [`FloatingPane::Minimized`] carries while the viewer minimized
/// it. `● ` stands before the name of a floating pane that holds a waiting
/// pane. Empty when there is nothing to write.
fn format_floating_pane_label(
    render_snapshot: &RenderSnapshot,
    floating_pane: &FloatingPane,
    maximum_cell_count: u16,
) -> String {
    let (pane_name, pane_folder) =
        match floating_pane {
            FloatingPane::Shown { pane_id, .. } => render_snapshot
                .find_pane_snapshot(*pane_id)
                .map_or((None, None), |pane_snapshot| {
                    (
                        pane_snapshot.pane_name.as_deref(),
                        pane_snapshot.pane_folder.as_deref(),
                    )
                }),
            FloatingPane::Minimized {
                pane_name,
                pane_folder,
                ..
            } => (pane_name.as_deref(), pane_folder.as_deref()),
        };
    let marked_name = mark_waiting_name(
        pane_name,
        is_floating_pane_waiting(render_snapshot, floating_pane),
    );
    fit_pane_label(marked_name.as_deref(), pane_folder, maximum_cell_count).into_text()
}

#[cfg(test)]
mod tests;
