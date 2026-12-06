//! Tests for the keybinding hint popup's layout and rows: the box fitted to
//! its content and centered, the 80% by 90% largest box and the widest text
//! in it, the smallest box drawn and the boxes too small for it, the sections
//! of the current mode first, the prefix sections in binding order and the row
//! each one starts on, the nested prefix section, the key column shared by
//! every section, the folded ribbon, the modifier group order, the prefix
//! keys, the skipped mode with no binding, the binding kept off the hint bar
//! that the popup still lists, the keys and labels wrapped in a narrow text
//! width, the current mode mark on a row of its own, the prefix heading
//! wrapped with its mode name split from the rest on every row, and the mode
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

/// Content wider and taller than every viewer of these tests.
const OVERSIZED_CONTENT_SIZE: Size = Size {
    column_count: 200,
    row_count: 80,
};

/// A mode heading row of `heading_text`, followed by `current_mode_mark_text`.
fn build_mode_heading_row(
    heading_text: &str,
    current_mode_mark_text: &str,
) -> KeybindingHintPopupRow {
    KeybindingHintPopupRow::ModeHeading {
        heading_text: heading_text.to_owned(),
        current_mode_mark_text: current_mode_mark_text.to_owned(),
    }
}

/// A prefix heading row of `path_text`, the mode's name and `›`, then
/// `heading_text`.
fn build_prefix_heading_row(path_text: &str, heading_text: &str) -> KeybindingHintPopupRow {
    KeybindingHintPopupRow::PrefixHeading {
        path_text: path_text.to_owned(),
        heading_text: heading_text.to_owned(),
    }
}

/// A binding row of `key_text` and `action_label` whose keys open no longer
/// binding.
fn build_binding_row(key_text: &str, action_label: &str) -> KeybindingHintPopupRow {
    KeybindingHintPopupRow::Binding {
        key_text: key_text.to_owned(),
        action_label: action_label.to_owned(),
        is_prefix_key: false,
    }
}

/// A binding row of `key_text` and `action_label` whose key opens longer
/// bindings.
fn build_prefix_binding_row(key_text: &str, action_label: &str) -> KeybindingHintPopupRow {
    KeybindingHintPopupRow::Binding {
        key_text: key_text.to_owned(),
        action_label: action_label.to_owned(),
        is_prefix_key: true,
    }
}

#[test]
fn layout_fits_the_content_and_centers_it() {
    let popup_layout = find_keybinding_hint_popup_layout(
        Size {
            column_count: 100,
            row_count: 30,
        },
        Size {
            column_count: 40,
            row_count: 12,
        },
    )
    .expect("a 100x30 viewer fits the popup");

    assert_eq!(
        popup_layout,
        KeybindingHintPopupLayout {
            popup_rect: Rect::from_origin_and_size(
                Point { column: 28, row: 7 },
                Size {
                    column_count: 44,
                    row_count: 16,
                },
            ),
            title_rect: Some(Rect::from_origin_and_size(
                Point { column: 30, row: 8 },
                Size {
                    column_count: 36,
                    row_count: 1,
                },
            )),
            close_button_rect: Some(Rect::from_origin_and_size(
                Point { column: 68, row: 8 },
                Size {
                    column_count: 1,
                    row_count: 1,
                },
            )),
            body_rect: Rect::from_origin_and_size(
                Point {
                    column: 29,
                    row: 10
                },
                Size {
                    column_count: 42,
                    row_count: 12,
                },
            ),
        }
    );
    assert_eq!(popup_layout.get_text_column_count(), 40);
}

#[test]
fn layout_of_oversized_content_takes_eighty_percent_of_the_columns_and_ninety_percent_of_the_rows_centered(
) {
    let popup_layout = find_keybinding_hint_popup_layout(
        Size {
            column_count: 100,
            row_count: 30,
        },
        OVERSIZED_CONTENT_SIZE,
    )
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
    let popup_layout = find_keybinding_hint_popup_layout(
        Size {
            column_count: 41,
            row_count: 13,
        },
        OVERSIZED_CONTENT_SIZE,
    )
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
    let popup_layout = find_keybinding_hint_popup_layout(
        Size {
            column_count: 13,
            row_count: 6,
        },
        Size {
            column_count: 0,
            row_count: 0,
        },
    )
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
fn a_viewer_too_narrow_or_too_short_gives_no_layout_and_no_text_width() {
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
            find_keybinding_hint_popup_layout(viewport_size, OVERSIZED_CONTENT_SIZE),
            None,
            "{viewport_size:?}"
        );
        assert_eq!(
            compute_keybinding_hint_popup_text_column_count(viewport_size),
            None,
            "{viewport_size:?}"
        );
    }
}

#[test]
fn the_widest_text_is_the_text_width_of_the_largest_popup() {
    for (viewport_size, text_column_count) in [
        (
            Size {
                column_count: 100,
                row_count: 30,
            },
            76,
        ),
        (
            Size {
                column_count: 41,
                row_count: 13,
            },
            28,
        ),
        (
            Size {
                column_count: 13,
                row_count: 6,
            },
            6,
        ),
    ] {
        assert_eq!(
            compute_keybinding_hint_popup_text_column_count(viewport_size),
            Some(text_column_count),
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
                build_mode_heading_row("Normal", "● current"),
                KeybindingHintPopupRow::HeadingRule,
                build_prefix_binding_row("Ctrl+p", "PANE"),
                build_binding_row("Ctrl+q", "Quit"),
                build_binding_row("Alt+/", "Toggle"),
                KeybindingHintPopupRow::Blank,
                build_prefix_heading_row("Normal ›", " Ctrl+p PANE"),
                build_binding_row("←|→", "Focus Pane"),
                build_binding_row("n", "New Pane"),
                build_prefix_binding_row("s", "+1"),
                KeybindingHintPopupRow::Blank,
                build_prefix_heading_row("Normal ›", " Ctrl+p s +1"),
                build_binding_row("h", "Split Left"),
                KeybindingHintPopupRow::Blank,
                build_mode_heading_row("Locked", ""),
                KeybindingHintPopupRow::HeadingRule,
                build_binding_row("Ctrl+g", "Unlock"),
            ],
            prefix_section_starts: vec![
                PrefixSectionStart {
                    mode_keymap_name: "normal".to_owned(),
                    prefix_chords: vec![ctrl_p],
                    heading_row_index: 6,
                },
                PrefixSectionStart {
                    mode_keymap_name: "normal".to_owned(),
                    prefix_chords: vec![ctrl_p, plain_s],
                    heading_row_index: 11,
                },
            ],
            key_column_count: 6,
            content_column_count: 20,
        }
    );
    assert_eq!(
        popup_content.find_prefix_section_row_index("normal", &[ctrl_p, plain_s]),
        Some(11)
    );
    assert_eq!(
        popup_content.find_prefix_section_row_index("locked", &[ctrl_p]),
        None
    );
    assert_eq!(
        popup_content.get_content_size(),
        Size {
            column_count: 20,
            row_count: 17,
        }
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
            build_mode_heading_row("Normal", "● current"),
            KeybindingHintPopupRow::HeadingRule,
            build_prefix_binding_row("Ctrl+t", "New Tab +1"),
            KeybindingHintPopupRow::Blank,
            build_prefix_heading_row("Normal ›", " Ctrl+t New Tab +1"),
            build_binding_row("x", "Close Tab"),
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
fn a_current_mode_with_no_binding_leaves_the_current_mode_mark_unshown() {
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
            build_mode_heading_row("Locked", ""),
            KeybindingHintPopupRow::HeadingRule,
            build_binding_row("Ctrl+g", "Unlock"),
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
            build_mode_heading_row("Locked", "● current"),
            KeybindingHintPopupRow::HeadingRule,
            build_binding_row("Alt+/", "Toggle Keybinding Hint Popup"),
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
            build_mode_heading_row("Normal", "● current"),
            KeybindingHintPopupRow::HeadingRule,
            build_binding_row("Alt+/|Alt+h", "Toggle"),
        ]
    );
    assert_eq!(popup_content.key_column_count, 11);
}

#[test]
fn keys_wider_than_a_third_of_the_text_width_wrap_in_the_key_column_and_labels_wrap_after_it() {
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

    // The key column takes a third of 15 cells, 5, and the label the 8 cells
    // after the two-cell gap. `Normal`, the gap and `● current` take 17
    // cells, so the mark takes a row of its own.
    let popup_content = build_keybinding_hint_popup_content(&[("normal", &keymap_hints)], 15);

    assert_eq!(
        popup_content,
        KeybindingHintPopupContent {
            rows: vec![
                build_mode_heading_row("Normal", ""),
                build_mode_heading_row("", "● current"),
                KeybindingHintPopupRow::HeadingRule,
                build_binding_row("Ctrl+", "Delete"),
                build_binding_row("Backs", "Word"),
                build_binding_row("pace", ""),
                build_binding_row("Alt+", "Focus"),
                build_binding_row("h|", ""),
                build_binding_row("Alt+l", ""),
            ],
            prefix_section_starts: Vec::new(),
            key_column_count: 5,
            content_column_count: 13,
        }
    );
}

#[test]
fn a_prefix_heading_wraps_at_its_spaces_and_splits_the_mode_name_from_the_rest_on_every_row() {
    let ctrl_p = build_chord(BindingModifierFlags::CTRL, 'p');
    let keymap_hints = build_keymap_hints(
        vec![build_hint_binding(
            &[ctrl_p, build_chord(BindingModifierFlags::NONE, 'n')],
            "New",
        )],
        &[(ctrl_p, "PANE")],
    );

    let popup_content =
        build_keybinding_hint_popup_content(&[("pane-placement", &keymap_hints)], 10);

    assert_eq!(
        popup_content.rows,
        vec![
            build_mode_heading_row("Pane", ""),
            build_mode_heading_row("Placement", ""),
            build_mode_heading_row("", "● current"),
            KeybindingHintPopupRow::HeadingRule,
            build_prefix_binding_row("Ctr", "PANE"),
            build_prefix_binding_row("l+p", ""),
            KeybindingHintPopupRow::Blank,
            build_prefix_heading_row("Pane", ""),
            build_prefix_heading_row("Placement", ""),
            build_prefix_heading_row("›", " Ctrl+p"),
            build_prefix_heading_row("", "PANE"),
            build_binding_row("n", "New"),
        ]
    );
}

#[test]
fn a_current_mode_mark_wider_than_the_text_width_wraps_at_its_space() {
    let keymap_hints = build_keymap_hints(
        vec![build_hint_binding(
            &[build_chord(BindingModifierFlags::NONE, 'g')],
            "Unlock",
        )],
        &[],
    );

    // A 13x6 viewer gives the narrowest text, 6 cells: `● current` takes 9.
    let popup_content = build_keybinding_hint_popup_content(
        &[("normal", &keymap_hints)],
        compute_keybinding_hint_popup_text_column_count(Size {
            column_count: 13,
            row_count: 6,
        })
        .expect("a 13x6 viewer fits the popup"),
    );

    assert_eq!(
        popup_content.rows,
        vec![
            build_mode_heading_row("Normal", ""),
            build_mode_heading_row("", "●"),
            build_mode_heading_row("", "curren"),
            build_mode_heading_row("", "t"),
            KeybindingHintPopupRow::HeadingRule,
            build_binding_row("g", "Unl"),
            build_binding_row("", "ock"),
        ]
    );
    assert_eq!(popup_content.content_column_count, 6);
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
