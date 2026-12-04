//! Tests for the keybinding hint popup's layout and rows: the 80% by 90%
//! centered box and its parts, the smallest box drawn and the boxes too small
//! for it, the sections of the current mode first, the prefix sections in
//! binding order and the row each one starts on, the nested prefix section, the folded ribbon, the modifier
//! group order, the prefix keys, the skipped mode with no binding, the binding
//! kept off the hint bar that the popup still lists, the columns filled top to
//! bottom, the one-column section wrapped to a narrow text width, and the mode
//! title.

use super::*;

use std::collections::BTreeMap;
use std::sync::Arc;

use koshi_core::action::{ActionReference, HintTier};
use koshi_core::geometry::Point;
use koshi_core::key::{BindingModifierFlags, Key, KeySequence, NamedKey};

use crate::snapshot::HintBinding;

/// A text width that fits every row of these tests on one row.
const WIDE_TEXT_COLUMN_COUNT: u16 = 76;

/// A default binding of `key_chords` in press order that fires
/// `core:new-pane`, labeled `action_label`, in the [`HintTier::Other`] hint
/// tier.
fn build_hint_binding(key_chords: &[KeyChord], action_label: &str) -> HintBinding {
    HintBinding {
        key_sequence: KeySequence::from_first_and_rest(key_chords[0], key_chords[1..].to_vec()),
        action_reference: ActionReference::from_core_action_name("new-pane")
            .expect("valid core action name"),
        action_label: action_label.to_owned(),
        hint_tier: HintTier::Other,
        is_user_authored: false,
        is_pinned: false,
        is_shown_in_hint_bar: true,
    }
}

/// The hint data of `hint_bindings`, with `prefix_labels` and no removal.
fn build_keymap_hints(
    hint_bindings: Vec<HintBinding>,
    prefix_labels: &[(KeyChord, &str)],
) -> KeymapHints {
    KeymapHints {
        hint_bindings: Arc::new(hint_bindings),
        prefix_labels: Arc::new(
            prefix_labels
                .iter()
                .map(|(key_chord, prefix_label)| (*key_chord, (*prefix_label).to_owned()))
                .collect::<BTreeMap<KeyChord, String>>(),
        ),
        removed_key_sequences: Arc::default(),
    }
}

/// A chord of `modifier_flags` and the character `key_character`.
fn build_chord(modifier_flags: BindingModifierFlags, key_character: char) -> KeyChord {
    KeyChord::from_parts(modifier_flags, Key::Char(key_character))
}

/// A chord of `modifier_flags` and the named key `named_key`.
fn build_named_chord(modifier_flags: BindingModifierFlags, named_key: NamedKey) -> KeyChord {
    KeyChord::from_parts(modifier_flags, Key::Named(named_key))
}

/// A mode heading row of `heading_text`, of the current mode when
/// `is_current_mode`.
fn build_mode_heading_row(heading_text: &str, is_current_mode: bool) -> KeybindingHintPopupRow {
    KeybindingHintPopupRow::ModeHeading {
        heading_text: heading_text.to_owned(),
        is_current_mode,
    }
}

/// A prefix heading row of `heading_text`.
fn build_prefix_heading_row(heading_text: &str) -> KeybindingHintPopupRow {
    KeybindingHintPopupRow::PrefixHeading {
        heading_text: heading_text.to_owned(),
    }
}

/// A binding of `key_text` and `action_label` whose keys open no longer
/// binding.
fn build_binding_cell(key_text: &str, action_label: &str) -> BindingCell {
    BindingCell {
        key_text: key_text.to_owned(),
        action_label: action_label.to_owned(),
        is_prefix_key: false,
    }
}

/// A binding of `key_text` and `action_label` whose key opens longer
/// bindings.
fn build_prefix_binding_cell(key_text: &str, action_label: &str) -> BindingCell {
    BindingCell {
        is_prefix_key: true,
        ..build_binding_cell(key_text, action_label)
    }
}

/// A binding row of `binding_cells` with a `key_column_count`-cell key column
/// in bindings `binding_column_count` cells wide.
fn build_bindings_row(
    key_column_count: u16,
    binding_column_count: u16,
    binding_cells: Vec<BindingCell>,
) -> KeybindingHintPopupRow {
    KeybindingHintPopupRow::Bindings {
        binding_columns: BindingColumns {
            key_column_count,
            binding_column_count,
        },
        binding_cells,
    }
}

#[test]
fn layout_takes_eighty_percent_of_the_columns_and_ninety_percent_of_the_rows_centered() {
    let popup_layout = find_keybinding_hint_popup_layout(Size {
        column_count: 100,
        row_count: 30,
    })
    .expect("a 100x30 viewer fits the popup");

    let popup_rect = Rect::from_origin_and_size(
        Point { column: 10, row: 1 },
        Size {
            column_count: 80,
            row_count: 27,
        },
    );
    assert_eq!(
        popup_layout,
        KeybindingHintPopupLayout {
            popup_rect,
            title_rect: Some(Rect::from_origin_and_size(
                Point { column: 12, row: 2 },
                Size {
                    column_count: 72,
                    row_count: 1,
                },
            )),
            close_button_rect: Some(Rect::from_origin_and_size(
                Point { column: 86, row: 2 },
                Size {
                    column_count: 1,
                    row_count: 1,
                },
            )),
            body_rect: Rect::from_origin_and_size(
                Point { column: 11, row: 4 },
                Size {
                    column_count: 78,
                    row_count: 23,
                },
            ),
        }
    );
}

#[test]
fn layout_rounds_each_share_down() {
    let popup_layout = find_keybinding_hint_popup_layout(Size {
        column_count: 41,
        row_count: 13,
    })
    .expect("a 41x13 viewer fits the popup");

    assert_eq!(
        popup_layout.popup_rect,
        Rect::from_origin_and_size(
            Point { column: 4, row: 1 },
            Size {
                column_count: 32,
                row_count: 11,
            },
        )
    );
}

#[test]
fn the_smallest_layout_is_ten_columns_by_five_rows_with_one_body_row() {
    let popup_layout = find_keybinding_hint_popup_layout(Size {
        column_count: 13,
        row_count: 6,
    })
    .expect("a 13x6 viewer fits a 10x5 popup");

    assert_eq!(
        popup_layout.popup_rect,
        Rect::from_origin_and_size(
            Point { column: 1, row: 0 },
            Size {
                column_count: 10,
                row_count: 5,
            },
        )
    );
    assert_eq!(
        popup_layout.body_rect,
        Rect::from_origin_and_size(
            Point { column: 2, row: 3 },
            Size {
                column_count: 8,
                row_count: 1,
            },
        )
    );
}

#[test]
fn a_viewer_too_narrow_or_too_short_gives_no_layout() {
    for viewport_size in [
        Size {
            column_count: 12,
            row_count: 30,
        },
        Size {
            column_count: 100,
            row_count: 5,
        },
        Size {
            column_count: 0,
            row_count: 0,
        },
    ] {
        assert_eq!(
            find_keybinding_hint_popup_layout(viewport_size),
            None,
            "{viewport_size:?}"
        );
    }
}

#[test]
fn content_lists_the_current_mode_first_then_its_prefix_sections_then_every_other_mode_and_records_each_prefix_section_row(
) {
    let ctrl_p = build_chord(BindingModifierFlags::CTRL, 'p');
    let plain_s = build_chord(BindingModifierFlags::NONE, 's');
    let normal_keymap_hints = build_keymap_hints(
        vec![
            build_hint_binding(&[build_chord(BindingModifierFlags::ALT, '/')], "Toggle"),
            build_hint_binding(
                &[
                    ctrl_p,
                    build_named_chord(BindingModifierFlags::NONE, NamedKey::Left),
                ],
                "Focus Pane",
            ),
            build_hint_binding(
                &[
                    ctrl_p,
                    build_named_chord(BindingModifierFlags::NONE, NamedKey::Right),
                ],
                "Focus Pane",
            ),
            build_hint_binding(
                &[ctrl_p, build_chord(BindingModifierFlags::NONE, 'n')],
                "New Pane",
            ),
            build_hint_binding(
                &[
                    ctrl_p,
                    plain_s,
                    build_chord(BindingModifierFlags::NONE, 'h'),
                ],
                "Split Left",
            ),
            build_hint_binding(&[build_chord(BindingModifierFlags::CTRL, 'q')], "Quit"),
        ],
        &[(ctrl_p, "PANE")],
    );
    let locked_keymap_hints = build_keymap_hints(
        vec![build_hint_binding(
            &[build_chord(BindingModifierFlags::CTRL, 'g')],
            "Unlock",
        )],
        &[],
    );

    let popup_content = build_keybinding_hint_popup_content(
        &[
            ("normal", &normal_keymap_hints),
            ("pane-placement", &KeymapHints::default()),
            ("locked", &locked_keymap_hints),
        ],
        WIDE_TEXT_COLUMN_COUNT,
    );

    assert_eq!(
        popup_content,
        KeybindingHintPopupContent {
            rows: vec![
                build_mode_heading_row("Normal (current)", true),
                build_bindings_row(
                    6,
                    14,
                    vec![
                        build_prefix_binding_cell("Ctrl+p", "PANE"),
                        build_binding_cell("Ctrl+q", "Quit"),
                        build_binding_cell("Alt+/", "Toggle"),
                    ],
                ),
                KeybindingHintPopupRow::Blank,
                build_prefix_heading_row("Normal › Ctrl+p PANE"),
                build_bindings_row(
                    3,
                    15,
                    vec![
                        build_binding_cell("←|→", "Focus Pane"),
                        build_binding_cell("n", "New Pane"),
                        build_prefix_binding_cell("s", "+1"),
                    ],
                ),
                KeybindingHintPopupRow::Blank,
                build_prefix_heading_row("Normal › Ctrl+p s +1"),
                build_bindings_row(1, 13, vec![build_binding_cell("h", "Split Left")]),
                KeybindingHintPopupRow::Blank,
                build_mode_heading_row("Locked", false),
                build_bindings_row(6, 14, vec![build_binding_cell("Ctrl+g", "Unlock")]),
            ],
            prefix_section_starts: vec![
                PrefixSectionStart {
                    mode_keymap_name: "normal".to_owned(),
                    prefix_chords: vec![ctrl_p],
                    heading_row_index: 3,
                },
                PrefixSectionStart {
                    mode_keymap_name: "normal".to_owned(),
                    prefix_chords: vec![ctrl_p, plain_s],
                    heading_row_index: 6,
                },
            ],
        }
    );
    assert_eq!(
        popup_content.find_prefix_section_row_index("normal", &[ctrl_p, plain_s]),
        Some(6)
    );
    assert_eq!(
        popup_content.find_prefix_section_row_index("locked", &[ctrl_p]),
        None
    );
}

#[test]
fn a_key_that_fires_an_action_and_opens_longer_bindings_gets_its_own_section() {
    let ctrl_t = build_chord(BindingModifierFlags::CTRL, 't');
    let keymap_hints = build_keymap_hints(
        vec![
            build_hint_binding(&[ctrl_t], "New Tab"),
            build_hint_binding(
                &[ctrl_t, build_chord(BindingModifierFlags::NONE, 'x')],
                "Close Tab",
            ),
        ],
        &[],
    );

    let popup_content =
        build_keybinding_hint_popup_content(&[("normal", &keymap_hints)], WIDE_TEXT_COLUMN_COUNT);

    assert_eq!(
        popup_content.rows,
        vec![
            build_mode_heading_row("Normal (current)", true),
            build_bindings_row(
                6,
                18,
                vec![build_prefix_binding_cell("Ctrl+t", "New Tab +1")],
            ),
            KeybindingHintPopupRow::Blank,
            build_prefix_heading_row("Normal › Ctrl+t New Tab +1"),
            build_bindings_row(1, 12, vec![build_binding_cell("x", "Close Tab")]),
        ]
    );
}

#[test]
fn no_mode_with_a_binding_gives_no_row() {
    let popup_content = build_keybinding_hint_popup_content(
        &[
            ("normal", &KeymapHints::default()),
            ("locked", &KeymapHints::default()),
        ],
        WIDE_TEXT_COLUMN_COUNT,
    );

    assert_eq!(popup_content, KeybindingHintPopupContent::default());
}

#[test]
fn a_current_mode_with_no_binding_leaves_the_current_heading_unshown() {
    let locked_keymap_hints = build_keymap_hints(
        vec![build_hint_binding(
            &[build_chord(BindingModifierFlags::CTRL, 'g')],
            "Unlock",
        )],
        &[],
    );

    let popup_content = build_keybinding_hint_popup_content(
        &[
            ("pane-placement", &KeymapHints::default()),
            ("locked", &locked_keymap_hints),
        ],
        WIDE_TEXT_COLUMN_COUNT,
    );

    assert_eq!(
        popup_content.rows,
        vec![
            build_mode_heading_row("Locked", false),
            build_bindings_row(6, 14, vec![build_binding_cell("Ctrl+g", "Unlock")]),
        ]
    );
}

#[test]
fn a_binding_kept_off_the_hint_bar_is_listed() {
    let mut toggle_hint_binding = build_hint_binding(
        &[build_chord(BindingModifierFlags::ALT, '/')],
        "Toggle Keybinding Hint Popup",
    );
    toggle_hint_binding.is_shown_in_hint_bar = false;
    let keymap_hints = build_keymap_hints(vec![toggle_hint_binding], &[]);

    let popup_content =
        build_keybinding_hint_popup_content(&[("locked", &keymap_hints)], WIDE_TEXT_COLUMN_COUNT);

    assert_eq!(
        popup_content.rows,
        vec![
            build_mode_heading_row("Locked (current)", true),
            build_bindings_row(
                5,
                35,
                vec![build_binding_cell("Alt+/", "Toggle Keybinding Hint Popup")],
            ),
        ]
    );
}

#[test]
fn bindings_fill_every_column_that_fits_top_to_bottom_then_left_to_right() {
    let keymap_hints = build_keymap_hints(
        ['a', 'b', 'c', 'd', 'e']
            .into_iter()
            .map(|key_character| {
                build_hint_binding(
                    &[build_chord(BindingModifierFlags::NONE, key_character)],
                    &key_character.to_uppercase().to_string(),
                )
            })
            .collect(),
        &[],
    );

    // One binding takes 4 cells: 18 cells fit 3 of them with 3 cells between
    // two, and 5 bindings in 3 columns take 2 rows.
    let popup_content = build_keybinding_hint_popup_content(&[("normal", &keymap_hints)], 18);

    assert_eq!(
        popup_content.rows,
        vec![
            build_mode_heading_row("Normal (current)", true),
            build_bindings_row(
                1,
                4,
                vec![
                    build_binding_cell("a", "A"),
                    build_binding_cell("c", "C"),
                    build_binding_cell("e", "E"),
                ],
            ),
            build_bindings_row(
                1,
                4,
                vec![build_binding_cell("b", "B"), build_binding_cell("d", "D")],
            ),
        ]
    );
}

#[test]
fn each_key_of_a_ribbon_shows_its_own_modifiers() {
    let keymap_hints = build_keymap_hints(
        vec![
            build_hint_binding(&[build_chord(BindingModifierFlags::ALT, '/')], "Toggle"),
            build_hint_binding(&[build_chord(BindingModifierFlags::ALT, 'h')], "Toggle"),
        ],
        &[],
    );

    let popup_content = build_keybinding_hint_popup_content(&[("normal", &keymap_hints)], 40);

    assert_eq!(
        popup_content.rows,
        vec![
            build_mode_heading_row("Normal (current)", true),
            build_bindings_row(11, 19, vec![build_binding_cell("Alt+/|Alt+h", "Toggle")]),
        ]
    );
}

#[test]
fn a_binding_wider_than_the_text_width_puts_its_section_in_one_wrapped_column() {
    let keymap_hints = build_keymap_hints(
        vec![
            build_hint_binding(
                &[build_named_chord(
                    BindingModifierFlags::CTRL,
                    NamedKey::Backspace,
                )],
                "Delete Word",
            ),
            build_hint_binding(&[build_chord(BindingModifierFlags::ALT, 'h')], "Focus"),
            build_hint_binding(&[build_chord(BindingModifierFlags::ALT, 'l')], "Focus"),
        ],
        &[],
    );

    let popup_content = build_keybinding_hint_popup_content(&[("normal", &keymap_hints)], 12);

    assert_eq!(
        popup_content.rows,
        vec![
            build_mode_heading_row("Normal", true),
            build_mode_heading_row("(current)", true),
            build_bindings_row(5, 12, vec![build_binding_cell("Ctrl+", "Delet")]),
            build_bindings_row(5, 12, vec![build_binding_cell("Backs", "e")]),
            build_bindings_row(5, 12, vec![build_binding_cell("pace", "Word")]),
            build_bindings_row(5, 12, vec![build_binding_cell("Alt+", "Focus")]),
            build_bindings_row(5, 12, vec![build_binding_cell("h|", "")]),
            build_bindings_row(5, 12, vec![build_binding_cell("Alt+l", "")]),
        ]
    );
}

#[test]
fn a_prefix_heading_wraps_at_its_spaces_in_the_whole_text_width() {
    let ctrl_p = build_chord(BindingModifierFlags::CTRL, 'p');
    let keymap_hints = build_keymap_hints(
        vec![build_hint_binding(
            &[ctrl_p, build_chord(BindingModifierFlags::NONE, 'n')],
            "New",
        )],
        &[(ctrl_p, "PANE")],
    );

    let popup_content = build_keybinding_hint_popup_content(&[("locked", &keymap_hints)], 15);

    assert_eq!(
        popup_content.rows,
        vec![
            build_mode_heading_row("Locked", true),
            build_mode_heading_row("(current)", true),
            build_bindings_row(6, 12, vec![build_prefix_binding_cell("Ctrl+p", "PANE")]),
            KeybindingHintPopupRow::Blank,
            build_prefix_heading_row("Locked › Ctrl+p"),
            build_prefix_heading_row("PANE"),
            build_bindings_row(1, 6, vec![build_binding_cell("n", "New")]),
        ]
    );
}

#[test]
fn mode_title_capitalizes_each_dash_separated_word() {
    assert_eq!(format_mode_title("normal"), "Normal");
    assert_eq!(format_mode_title("pane-placement"), "Pane Placement");
    assert_eq!(
        format_mode_title("keybinding-hint-popup"),
        "Keybinding Hint Popup"
    );
}
