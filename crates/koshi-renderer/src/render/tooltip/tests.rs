//! Tests for the tooltip of a chrome button: the hover each button gives at
//! the first column it is drawn at, the text row with the shortest key of the
//! button's toggle action or the name alone, the box placed under a tabline
//! button and over the statusline's button at the right edge, and the box
//! drawn over the open keybinding hint popup.

use super::*;
use crate::pane_buttons::PaneButton;
use koshi_core::ids::PaneId;

use std::sync::Arc;

use koshi_core::action::HintTier;
use koshi_core::geometry::Size;
use koshi_core::key::{BindingModifierFlags, Key, KeyChord, KeySequence};

use crate::floating_pane_tray::tests::build_tray_test_render_snapshot;
use crate::hit_test::resolve_hit_region;
use crate::images::ImageRenderMode;
use crate::keybinding_hint_popup::KeybindingHintPopupContent;
use crate::notification::tests::build_test_notification_view;
use crate::notification::NotificationCenterEntries;
use crate::render::tests::{build_viewport_area, format_rendered_cells};
use crate::render::{build_frame_geometry, render_frame, solve_painted_client_chip_groups};
use crate::snapshot::{CommittedRegions, HintBinding, KeybindingHintPopup, ViewerChrome};

/// A `40x12` viewport: the tabline draws the notification button on columns
/// 28 to 30 and the tray button on columns 31 to 33 of row 0, and the
/// statusline draws `[?]` on columns 37 to 39 of row 11.
const FORTY_BY_TWELVE_SIZE: Size = Size {
    column_count: 40,
    row_count: 12,
};

/// The whole `40x12` viewport.
const FORTY_BY_TWELVE_AREA: RatatuiRect = RatatuiRect {
    x: 0,
    y: 0,
    width: 40,
    height: 12,
};

/// The hint data of one binding per `(key_sequence, action_name)`, each
/// firing `core:<action_name>`, in that order.
fn build_toggle_keymap_hints(toggle_bindings: &[(KeySequence, &str)]) -> KeymapHints {
    KeymapHints {
        hint_bindings: Arc::new(
            toggle_bindings
                .iter()
                .map(|(key_sequence, action_name)| HintBinding {
                    key_sequence: key_sequence.clone(),
                    action_reference: ActionReference::from_core_action_name(action_name)
                        .expect("valid core action name"),
                    action_label: "Toggle".to_owned(),
                    hint_tier: HintTier::Other,
                    is_user_authored: false,
                    is_pinned: false,
                    is_shown_in_hint_bar: true,
                })
                .collect(),
        ),
        ..KeymapHints::default()
    }
}

/// The one-chord sequence of `modifier_flags` and `key_character`.
fn build_chord_sequence(modifier_flags: BindingModifierFlags, key_character: char) -> KeySequence {
    KeySequence::from(KeyChord::from_parts(
        modifier_flags,
        Key::Char(key_character),
    ))
}

/// `Alt+/` bound to `core:toggle-keybinding-hint-popup`.
fn build_popup_toggle_keymap_hints() -> KeymapHints {
    build_toggle_keymap_hints(&[(
        build_chord_sequence(BindingModifierFlags::ALT, '/'),
        "toggle-keybinding-hint-popup",
    )])
}

/// The tooltip hover at `pointer_position` over a `40x12` frame with no
/// open surface.
fn find_frame_tooltip_hover(pointer_position: Point) -> Option<TooltipHover> {
    let render_snapshot = build_tray_test_render_snapshot(FORTY_BY_TWELVE_SIZE, &[]);
    let committed_regions = CommittedRegions::build_core(FORTY_BY_TWELVE_SIZE, 0);
    let frame_layout =
        render_snapshot.build_painted_frame_layout(ViewerChrome::default(), &committed_regions);
    let client_chip_groups = solve_painted_client_chip_groups(
        &render_snapshot,
        &committed_regions,
        &ViewerChrome::default(),
        build_viewport_area(&render_snapshot),
        &Theme::default(),
    );
    find_tooltip_hover(
        frame_layout.clone(),
        &client_chip_groups,
        resolve_hit_region(frame_layout, pointer_position),
        pointer_position,
    )
}

/// The hover of `chrome_button` drawn from `start_column` on `row_index`.
fn build_chrome_button_hover(
    chrome_button: ChromeButton,
    row_index: u16,
    start_column: u16,
) -> ChromeButtonHover {
    ChromeButtonHover {
        chrome_button,
        row_index,
        start_column,
    }
}

/// The text row `button_name`, then two blank cells and `key_text` in bold.
fn build_keyed_text_row(button_name: &'static str, key_text: &str) -> Line<'static> {
    Line::from(vec![
        Span::raw(button_name),
        Span::raw("  "),
        Span::styled(
            key_text.to_owned(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
    ])
}

/// The tooltip of a button: its text row from `keymap_hints`, solved over
/// `viewport_area`.
fn solve_button_tooltip(
    keymap_hints: &KeymapHints,
    viewport_area: RatatuiRect,
    chrome_button_hover: ChromeButtonHover,
) -> Option<Tooltip> {
    let text_row = build_chrome_button_text_row(keymap_hints, chrome_button_hover.chrome_button)
        .expect("a button with a toggle action");
    solve_chrome_button_tooltip(text_row, viewport_area, chrome_button_hover)
}

#[test]
fn each_chrome_button_gives_its_hover_at_the_first_column_it_is_drawn_at() {
    for (pointer_columns, row_index, chrome_button, start_column) in [
        (28..31, 0, ChromeButton::NotificationCenter, 28),
        (31..34, 0, ChromeButton::FloatingPaneTray, 31),
        (37..40, 11, ChromeButton::KeybindingHintPopup, 37),
    ] {
        for pointer_column in pointer_columns {
            assert_eq!(
                find_frame_tooltip_hover(Point {
                    column: pointer_column,
                    row: row_index,
                }),
                Some(TooltipHover::ChromeButton(build_chrome_button_hover(
                    chrome_button,
                    row_index,
                    start_column,
                ))),
                "column {pointer_column}, row {row_index}"
            );
        }
    }
}

#[test]
fn a_statusline_cell_off_the_button_and_the_mode_tag_give_no_hover() {
    assert_eq!(
        find_frame_tooltip_hover(Point {
            column: 36,
            row: 11
        }),
        None
    );
    assert_eq!(find_frame_tooltip_hover(Point { column: 35, row: 0 }), None);
}

#[test]
fn a_button_whose_toggle_has_a_key_names_the_key_after_its_name() {
    assert_eq!(
        build_chrome_button_text_row(
            &build_popup_toggle_keymap_hints(),
            ChromeButton::KeybindingHintPopup
        ),
        Some(build_keyed_text_row("Keybindings", "Alt+/"))
    );
    assert_eq!(
        build_chrome_button_text_row(
            &build_toggle_keymap_hints(&[(
                build_chord_sequence(BindingModifierFlags::ALT, 'n'),
                "toggle-notification-center",
            )]),
            ChromeButton::NotificationCenter
        ),
        Some(build_keyed_text_row("Notifications", "Alt+n"))
    );
}

#[test]
fn a_button_whose_toggle_has_no_key_shows_its_name_alone() {
    assert_eq!(
        build_chrome_button_text_row(
            &build_popup_toggle_keymap_hints(),
            ChromeButton::FloatingPaneTray
        ),
        Some(Line::from(vec![Span::raw("Floating panes")]))
    );
}

#[test]
fn the_shortest_key_of_the_toggle_wins_and_the_first_one_among_equals() {
    let keymap_hints = build_toggle_keymap_hints(&[
        (
            KeySequence::from_first_and_rest(
                KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('p')),
                vec![KeyChord::from_parts(
                    BindingModifierFlags::NONE,
                    Key::Char('w'),
                )],
            ),
            "toggle-floating-pane-tray",
        ),
        (
            build_chord_sequence(BindingModifierFlags::ALT, 't'),
            "toggle-floating-pane-tray",
        ),
        (
            build_chord_sequence(BindingModifierFlags::ALT, 'u'),
            "toggle-floating-pane-tray",
        ),
    ]);

    assert_eq!(
        build_chrome_button_text_row(&keymap_hints, ChromeButton::FloatingPaneTray),
        Some(build_keyed_text_row("Floating panes", "Alt+t"))
    );
}

#[test]
fn a_multi_chord_toggle_key_reads_each_chord_apart() {
    let keymap_hints = build_toggle_keymap_hints(&[(
        KeySequence::from_first_and_rest(
            KeyChord::from_parts(BindingModifierFlags::CTRL, Key::Char('p')),
            vec![KeyChord::from_parts(
                BindingModifierFlags::NONE,
                Key::Char('w'),
            )],
        ),
        "toggle-floating-pane-tray",
    )]);

    assert_eq!(
        build_chrome_button_text_row(&keymap_hints, ChromeButton::FloatingPaneTray),
        Some(build_keyed_text_row("Floating panes", "Ctrl+p w"))
    );
}

#[test]
fn the_statusline_buttons_box_opens_over_its_row_and_moves_left_at_the_right_edge() {
    // `Keybindings  Alt+/` takes 18 cells, and the box 22: it ends on the
    // viewport's last column and its last row sits right over row 11.
    assert_eq!(
        solve_button_tooltip(
            &build_popup_toggle_keymap_hints(),
            FORTY_BY_TWELVE_AREA,
            build_chrome_button_hover(ChromeButton::KeybindingHintPopup, 11, 37),
        ),
        Some(Tooltip {
            rect: RatatuiRect {
                x: 18,
                y: 8,
                width: 22,
                height: 3,
            },
            title: Line::default(),
            text_rows: vec![build_keyed_text_row("Keybindings", "Alt+/")],
        })
    );
}

#[test]
fn a_tabline_buttons_box_opens_under_its_row() {
    // `Floating panes` takes 14 cells, and the box 18: it ends on the
    // viewport's last column.
    assert_eq!(
        solve_button_tooltip(
            &KeymapHints::default(),
            FORTY_BY_TWELVE_AREA,
            build_chrome_button_hover(ChromeButton::FloatingPaneTray, 0, 31),
        ),
        Some(Tooltip {
            rect: RatatuiRect {
                x: 22,
                y: 1,
                width: 18,
                height: 3,
            },
            title: Line::default(),
            text_rows: vec![Line::from(vec![Span::raw("Floating panes")])],
        })
    );
}

#[test]
fn a_viewport_with_no_room_over_or_under_the_button_gives_no_box() {
    assert_eq!(
        solve_button_tooltip(
            &KeymapHints::default(),
            RatatuiRect {
                x: 0,
                y: 0,
                width: 40,
                height: 2,
            },
            build_chrome_button_hover(ChromeButton::KeybindingHintPopup, 1, 37),
        ),
        None
    );
}

#[test]
fn the_tooltip_draws_over_the_open_keybinding_hint_popup() {
    let render_snapshot = build_tray_test_render_snapshot(FORTY_BY_TWELVE_SIZE, &[]);
    let committed_regions = CommittedRegions::build_core(FORTY_BY_TWELVE_SIZE, 0);
    let keymap_hints = build_popup_toggle_keymap_hints();
    let viewer_chrome = ViewerChrome {
        keybinding_hint_popup: Some(KeybindingHintPopup {
            first_shown_row_index: 0,
            // Content wider and taller than the largest popup on the viewer.
            content_size: Size {
                column_count: 200,
                row_count: 80,
            },
        }),
        tooltip_hover: Some(TooltipHover::ChromeButton(build_chrome_button_hover(
            ChromeButton::KeybindingHintPopup,
            11,
            37,
        ))),
        ..ViewerChrome::default()
    };
    let mut render_buffer = Buffer::empty(FORTY_BY_TWELVE_AREA);

    render_frame(
        &build_frame_geometry(
            &render_snapshot,
            &committed_regions,
            &viewer_chrome,
            FORTY_BY_TWELVE_AREA,
            &Theme::default(),
            &keymap_hints,
        ),
        None,
        ImageRenderMode::Placeholder,
        &[],
        None,
        None,
        build_test_notification_view(&NotificationCenterEntries::default()),
        Some(&KeybindingHintPopupContent::default()),
        None,
        DrawnRows::Every,
        &mut render_buffer,
    );

    // The popup takes rows 1 to 10 and columns 4 to 35. The box takes rows 8
    // to 10 and columns 18 to 39, over the popup's last body rows and its
    // bottom border.
    assert_eq!(
        (8..11)
            .map(|row_index| format_rendered_cells(&render_buffer, row_index, 18..40))
            .collect::<Vec<String>>(),
        vec![
            format!("╭{}╮", "─".repeat(20)),
            "│ Keybindings  Alt+/ │".to_owned(),
            format!("╰{}╯", "─".repeat(20)),
        ]
    );
}

#[test]
fn a_pane_buttons_box_names_its_action_and_its_key() {
    for (pane_button, button_name, action_name) in [
        (PaneButton::SplitRight, "Split right", "new-pane-right"),
        (PaneButton::SplitDown, "Split down", "new-pane-down"),
        (PaneButton::Float, "Float", "toggle-pane-floating"),
        (PaneButton::Zoom, "Zoom", "toggle-pane-fullscreen"),
        (PaneButton::Unzoom, "Unzoom", "toggle-pane-fullscreen"),
        (PaneButton::Close, "Close", "close-pane"),
    ] {
        let keymap_hints = build_toggle_keymap_hints(&[(
            build_chord_sequence(BindingModifierFlags::ALT, 'k'),
            action_name,
        )]);
        let chrome_button = ChromeButton::Pane {
            pane_id: PaneId::new(),
            pane_button,
        };
        let tooltip = solve_button_tooltip(
            &keymap_hints,
            FORTY_BY_TWELVE_AREA,
            build_chrome_button_hover(chrome_button, 1, 5),
        )
        .expect("the box fits under row 1");
        assert_eq!(
            tooltip.text_rows,
            vec![build_keyed_text_row(button_name, "Alt+k")],
            "{button_name}"
        );
    }
}

#[test]
fn a_tabs_box_holds_the_generated_name_of_the_tab() {
    let render_snapshot = build_tray_test_render_snapshot(FORTY_BY_TWELVE_SIZE, &[]);
    let committed_regions = CommittedRegions::build_core(FORTY_BY_TWELVE_SIZE, 0);
    let tab_metadata = &render_snapshot.session_snapshot.tabs_metadata[0];
    let tab_column = (0..FORTY_BY_TWELVE_SIZE.column_count)
        .find(|&column| {
            resolve_hit_region(
                render_snapshot
                    .build_painted_frame_layout(ViewerChrome::default(), &committed_regions),
                Point { column, row: 0 },
            ) == HitRegion::Tab {
                tab_id: tab_metadata.tab_id,
            }
        })
        .expect("the tab is drawn");

    let client_chip_groups = solve_painted_client_chip_groups(
        &render_snapshot,
        &committed_regions,
        &ViewerChrome::default(),
        build_viewport_area(&render_snapshot),
        &Theme::default(),
    );
    let tab_hover = find_tooltip_hover(
        render_snapshot.build_painted_frame_layout(ViewerChrome::default(), &committed_regions),
        &client_chip_groups,
        HitRegion::Tab {
            tab_id: tab_metadata.tab_id,
        },
        Point {
            column: tab_column + 1,
            row: 0,
        },
    )
    .expect("a drawn tab has a box");
    assert_eq!(
        tab_hover,
        TooltipHover::ChromeButton(build_chrome_button_hover(
            ChromeButton::Tab {
                tab_id: tab_metadata.tab_id
            },
            0,
            tab_column,
        ))
    );
    let tooltip = solve_tooltip(
        &render_snapshot,
        FORTY_BY_TWELVE_AREA,
        &Theme::default(),
        &KeymapHints::default(),
        &client_chip_groups,
        tab_hover,
    )
    .expect("the box fits under row 0");
    assert_eq!(
        tooltip.text_rows,
        vec![Line::from(tab_metadata.tab_name.clone())]
    );
}
