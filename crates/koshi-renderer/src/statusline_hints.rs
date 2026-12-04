//! The statusline: the bottom keybinding row, with modifier groups and action
//! ribbons.
//!
//! Idle view groups every top-level hint under one human modifier header such
//! as `Ctrl +` or `Alt +`; keys with the same action label fold into one ribbon.
//! Every two key names in a ribbon are separated by `|`: `h|j|k|l`, `←|→`,
//! `ENTER|f`. A modifier-less key (bare `Tab`) is its own opener and wears the
//! header style itself.
//! Groups read no modifier, `Ctrl`, `Alt`, `Ctrl+Shift`, `Shift`, `Super`,
//! then every other set; a group holding a pinned hint reads first. Inside a
//! group, keys read pinned first, then by hint tier (`Essential`,
//! `Navigation`, `Other`), then arrows `←`, `↓`, `↑`, `→`, then by key name. A prefix
//! key takes the first tier among the bindings under it: `<C-p>` reads
//! `Essential` because `<C-p> n` fires `core:new-pane`.
//! Pending view paints the pressed prefix as an accent breadcrumb, then shows
//! only its next chords. Internal config spellings such as `C-` and `A-` never
//! leak into user-facing text. The row is filled with the theme's bar
//! background (black by default) before anything is painted, and each modifier
//! group takes one stop on the theme's chrome ramp (light-purple → light-blue
//! by default), matching the tab list above; hints that don't fit are dropped
//! whole with a trailing `…` marker. The button `[?]` sits in the row's last
//! three cells, and a click on it opens or closes the keybinding hint popup.
//! While a pane of the session waits for a person, ` 2 waiting ` sits left
//! of the button and the hints stop before it.

use std::collections::BTreeMap;

use koshi_core::action::HintTier;
use koshi_core::key::{BindingModifierFlags, Key, KeyChord, KeySequence, NamedKey};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect as RatatuiRect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Widget};

use crate::region::StatuslineInputs;
use crate::render::{
    compute_attention_border_style, compute_bar_style, compute_mode_style, get_line_width,
    set_line_clipped,
};
use crate::snapshot::KeymapHints;
use crate::theme::Theme;

/// The statusline's keybinding hint popup button.
pub(crate) const KEYBINDING_HINT_POPUP_BUTTON_TEXT: &str = "[?]";

/// The cells [`KEYBINDING_HINT_POPUP_BUTTON_TEXT`] takes.
pub(crate) const KEYBINDING_HINT_POPUP_BUTTON_COLUMN_COUNT: u16 = 3;

/// The column where the button `[?]` starts on the statusline row
/// `statusline_area`: its last three cells. `None` when the row is narrower
/// than three cells. An `80`-column row from column `0` gives `77`.
pub(crate) fn find_keybinding_hint_popup_button_column(
    statusline_area: RatatuiRect,
) -> Option<u16> {
    (statusline_area.width >= KEYBINDING_HINT_POPUP_BUTTON_COLUMN_COUNT)
        .then(|| statusline_area.right() - KEYBINDING_HINT_POPUP_BUTTON_COLUMN_COUNT)
}

/// Paint the statusline from [`StatuslineInputs`] in `theme`'s colors.
/// `statusline_area` is the row to paint into `screen_buffer`.
///
/// Does nothing for a zero-size area. Otherwise paints in this order:
///
/// 1. Blanks the row, then fills it with the theme's bar background.
/// 2. Draws the button `[?]` in the row's last three cells
///    ([`find_keybinding_hint_popup_button_column`]), in the mode tag's
///    style, in reverse video while `is_keybinding_hint_popup_open`. A row
///    narrower than three cells draws no button. Every later step ends before
///    the button.
/// 3. While `waiting_pane_count` is above `0`, draws ` N waiting ` in the
///    theme's attention color right before the button, when the row has
///    room for all of it. Every later step ends before it: 3 waiting panes on
///    an 80-column row draw ` 3 waiting ` on columns 66 to 76 and the button
///    on columns 77 to 79, and the hints end by column 65. When the count
///    takes the rest of the row, no later step draws.
/// 4. Draws one accent ribbon per already-pressed chord of `pending_key_sequence`, left to
///    right, then a ` ▶ ` arrow. Only the first chord's ribbon carries that
///    chord's prefix label, and only when bindings sit under it.
/// 5. Draws each modifier group left to right: its ` Ctrl + ` header, then one
///    two-block ribbon per action.
/// 6. Draws a `…` marker where the row ran out of room, and stops there.
pub(crate) fn draw_statusline(
    statusline_inputs: StatuslineInputs<'_>,
    theme: &Theme,
    statusline_area: RatatuiRect,
    screen_buffer: &mut Buffer,
) {
    if statusline_area.width == 0 || statusline_area.height == 0 {
        return;
    }
    let StatuslineInputs {
        keymap_hints,
        pending_key_sequence,
        waiting_pane_count,
        is_keybinding_hint_popup_open,
    } = statusline_inputs;
    // Clear drops stale cells, then the bar background fills the row whole.
    // Ribbons painted after this set their own background; plain text such as
    // a `Ctrl +` header sets only a foreground and keeps this fill.
    Clear.render(statusline_area, screen_buffer);
    screen_buffer.set_style(statusline_area, compute_bar_style(theme));

    let pending_chords = pending_key_sequence.map_or(&[][..], KeySequence::list_chords);
    let mut right_edge_column = statusline_area.right();
    if let Some(button_column) = find_keybinding_hint_popup_button_column(statusline_area) {
        let mut button_style = compute_mode_style(theme);
        if is_keybinding_hint_popup_open {
            button_style = button_style.add_modifier(Modifier::REVERSED);
        }
        set_line_clipped(
            screen_buffer,
            button_column,
            statusline_area.y,
            &Line::from(Span::styled(
                KEYBINDING_HINT_POPUP_BUTTON_TEXT,
                button_style,
            )),
            KEYBINDING_HINT_POPUP_BUTTON_COLUMN_COUNT,
        );
        right_edge_column = button_column;
    }
    if waiting_pane_count > 0 {
        let waiting_count_line = Line::from(Span::styled(
            format!(" {waiting_pane_count} waiting "),
            compute_attention_border_style(theme),
        ));
        let waiting_count_width = get_line_width(&waiting_count_line);
        if waiting_count_width <= right_edge_column - statusline_area.x {
            right_edge_column -= waiting_count_width;
            set_line_clipped(
                screen_buffer,
                right_edge_column,
                statusline_area.y,
                &waiting_count_line,
                waiting_count_width,
            );
        }
    }
    if right_edge_column == statusline_area.x {
        return;
    }

    let mut current_column = statusline_area.x;
    if !pending_chords.is_empty() {
        for (pending_chord_index, pending_chord) in pending_chords.iter().enumerate() {
            let prefix_label = if pending_chord_index == 0 {
                find_prefix_label(keymap_hints, *pending_chord)
            } else {
                None
            };
            let chord_line = build_chord_ribbon(theme, *pending_chord, prefix_label.as_deref());
            if !paint_line_if_fits(
                screen_buffer,
                &mut current_column,
                statusline_area.y,
                right_edge_column,
                &chord_line,
            ) {
                draw_overflow_marker(
                    screen_buffer,
                    theme,
                    current_column,
                    statusline_area.y,
                    right_edge_column,
                );
                return;
            }
        }
        let breadcrumb_arrow_line =
            Line::from(Span::styled(" ▶ ", compute_breadcrumb_text_style(theme)));
        if !paint_line_if_fits(
            screen_buffer,
            &mut current_column,
            statusline_area.y,
            right_edge_column,
            &breadcrumb_arrow_line,
        ) {
            draw_overflow_marker(
                screen_buffer,
                theme,
                current_column,
                statusline_area.y,
                right_edge_column,
            );
            return;
        }
    }

    let modifier_groups = group_hint_entries(list_hint_entries(
        keymap_hints,
        pending_chords,
        HintListing::HintBar,
    ));
    let modifier_group_count = modifier_groups.len();
    for (modifier_group_index, modifier_group) in modifier_groups.into_iter().enumerate() {
        // A modifier-less group has no header: its key takes the header's
        // plain-text style instead of a key block.
        let key_style = if modifier_group.modifier_flags.is_empty() {
            compute_ramp_header_style(theme, modifier_group_index, modifier_group_count)
        } else {
            compute_ramp_key_style(theme, modifier_group_index, modifier_group_count)
        };
        let label_style =
            compute_ramp_label_style(theme, modifier_group_index, modifier_group_count);
        let header_line = (!modifier_group.modifier_flags.is_empty()).then(|| {
            Line::from(Span::styled(
                format!(
                    " {} + ",
                    format_modifier_names(modifier_group.modifier_flags)
                ),
                compute_ramp_header_style(theme, modifier_group_index, modifier_group_count),
            ))
        });
        let first_ribbon_width = modifier_group
            .action_ribbons
            .first()
            .map_or(0, |action_ribbon| {
                get_line_width(&build_action_ribbon(action_ribbon, key_style, label_style))
            });
        let header_width = header_line.as_ref().map_or(0, get_line_width);
        if current_column
            .saturating_add(header_width)
            .saturating_add(first_ribbon_width)
            > right_edge_column
        {
            draw_overflow_marker(
                screen_buffer,
                theme,
                current_column,
                statusline_area.y,
                right_edge_column,
            );
            return;
        }
        if let Some(header_line) = header_line {
            let _ = paint_line_if_fits(
                screen_buffer,
                &mut current_column,
                statusline_area.y,
                right_edge_column,
                &header_line,
            );
        }
        for action_ribbon in modifier_group.action_ribbons {
            let action_line = build_action_ribbon(&action_ribbon, key_style, label_style);
            if !paint_line_if_fits(
                screen_buffer,
                &mut current_column,
                statusline_area.y,
                right_edge_column,
                &action_line,
            ) {
                draw_overflow_marker(
                    screen_buffer,
                    theme,
                    current_column,
                    statusline_area.y,
                    right_edge_column,
                );
                return;
            }
        }
    }
}

/// Mark dropped trailing hints with `…`. Painted at the current cursor, or
/// over the row's last cell when the hints consumed the full width.
fn draw_overflow_marker(
    screen_buffer: &mut Buffer,
    theme: &Theme,
    current_column: u16,
    row_index: u16,
    right_edge_column: u16,
) {
    let marker_start_column = current_column.min(right_edge_column.saturating_sub(1));
    let overflow_marker_line = Line::from(Span::styled("…", compute_overflow_style(theme)));
    set_line_clipped(
        screen_buffer,
        marker_start_column,
        row_index,
        &overflow_marker_line,
        1,
    );
}

/// One chord the hint bar can show after the pressed chords, and its label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HintEntry {
    chord: KeyChord,
    action_label: String,
    is_pinned: bool,
    hint_tier: HintTier,
}

#[derive(Default)]
struct ChordSummary {
    leaf_action: Option<LeafAction>,
    deeper_binding_count: usize,
    has_user_binding: bool,
    /// The first tier, in [`HintTier`] order, among every binding this chord
    /// fires or starts.
    hint_tier: HintTier,
}

/// The hints of one modifier set, in the order the hint bar draws them.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ModifierGroup {
    /// The modifiers every key of the group holds.
    pub(crate) modifier_flags: BindingModifierFlags,
    /// The group's ribbons, in draw order.
    pub(crate) action_ribbons: Vec<ActionRibbon>,
}

/// The keys of one modifier group that show one action label.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ActionRibbon {
    /// The keys, in draw order, without their modifiers.
    pub(crate) keys: Vec<Key>,
    /// The label every key of the ribbon shows.
    pub(crate) action_label: String,
    is_pinned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LeafAction {
    action_label: String,
    is_pinned: bool,
}

/// Which bindings [`list_hint_entries`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HintListing {
    /// The bindings whose `is_shown_in_hint_bar` is `true`: the hint bar.
    HintBar,
    /// Every binding: the keybinding hint popup.
    EveryBinding,
}

/// One entry per chord that continues `pending_chords` in the bindings of
/// `keymap_hints` that `hint_listing` reads, sorted pinned first, then by
/// hint tier, then by key. A chord that only opens longer bindings shows its
/// prefix label (`PANE`) or `+N`; a chord that fires an action and opens
/// longer bindings shows `<label> +N`. A binding `hint_listing` does not
/// read counts in no `+N`.
pub(crate) fn list_hint_entries(
    keymap_hints: &KeymapHints,
    pending_chords: &[KeyChord],
    hint_listing: HintListing,
) -> Vec<HintEntry> {
    let mut summary_by_chord: BTreeMap<KeyChord, ChordSummary> = BTreeMap::new();
    for hint_binding in keymap_hints.hint_bindings.iter() {
        if hint_listing == HintListing::HintBar && !hint_binding.is_shown_in_hint_bar {
            continue;
        }
        let binding_chords = hint_binding.key_sequence.list_chords();
        if binding_chords.len() <= pending_chords.len()
            || &binding_chords[..pending_chords.len()] != pending_chords
        {
            continue;
        }
        let next_chord = binding_chords[pending_chords.len()];
        let chord_summary = summary_by_chord.entry(next_chord).or_default();
        if binding_chords.len() == pending_chords.len() + 1 {
            chord_summary.leaf_action = Some(LeafAction {
                action_label: hint_binding.action_label.clone(),
                is_pinned: hint_binding.is_pinned,
            });
        } else {
            chord_summary.deeper_binding_count += 1;
        }
        chord_summary.has_user_binding |= hint_binding.is_user_authored;
        chord_summary.hint_tier = chord_summary.hint_tier.min(hint_binding.hint_tier);
    }

    let mut hint_entries: Vec<HintEntry> = summary_by_chord
        .into_iter()
        .map(|(chord, chord_summary)| {
            let hint_tier = chord_summary.hint_tier;
            let (action_label, is_pinned) = match (
                chord_summary.leaf_action,
                chord_summary.deeper_binding_count,
            ) {
                (Some(leaf_action), 0) => (leaf_action.action_label, leaf_action.is_pinned),
                (Some(leaf_action), deeper_binding_count) => (
                    format!("{} +{deeper_binding_count}", leaf_action.action_label),
                    leaf_action.is_pinned,
                ),
                (None, deeper_binding_count) => (
                    format_prefix_label(
                        keymap_hints,
                        pending_chords,
                        chord,
                        deeper_binding_count,
                        chord_summary.has_user_binding,
                    ),
                    false,
                ),
            };
            HintEntry {
                chord,
                action_label,
                is_pinned,
                hint_tier,
            }
        })
        .collect();
    // Pinned hints first, then by hint tier, then by key. `group_hint_entries`
    // orders the groups.
    hint_entries.sort_by_cached_key(|hint_entry| {
        (
            !hint_entry.is_pinned,
            hint_entry.hint_tier,
            compute_key_sort_rank(hint_entry.chord.key),
        )
    });
    hint_entries
}

/// `hint_entries` grouped by modifier set, each group's entries with one
/// label folded into one ribbon. A group holding a pinned hint comes first,
/// then the groups in modifier order (`compute_modifier_sort_rank`).
pub(crate) fn group_hint_entries(hint_entries: Vec<HintEntry>) -> Vec<ModifierGroup> {
    let mut modifier_groups: Vec<ModifierGroup> = Vec::new();
    for hint_entry in hint_entries {
        let modifier_flags = hint_entry.chord.modifier_flags;
        let modifier_group_index = match modifier_groups
            .iter()
            .position(|modifier_group| modifier_group.modifier_flags == modifier_flags)
        {
            Some(modifier_group_index) => modifier_group_index,
            None => {
                modifier_groups.push(ModifierGroup {
                    modifier_flags,
                    action_ribbons: Vec::new(),
                });
                modifier_groups.len() - 1
            }
        };
        let modifier_group = &mut modifier_groups[modifier_group_index];
        if let Some(action_ribbon) =
            modifier_group
                .action_ribbons
                .iter_mut()
                .find(|action_ribbon| {
                    action_ribbon.action_label == hint_entry.action_label
                        && action_ribbon.is_pinned == hint_entry.is_pinned
                })
        {
            action_ribbon.keys.push(hint_entry.chord.key);
        } else {
            modifier_group.action_ribbons.push(ActionRibbon {
                keys: vec![hint_entry.chord.key],
                action_label: hint_entry.action_label,
                is_pinned: hint_entry.is_pinned,
            });
        }
    }
    // A group holding a pinned hint first, then by modifier set.
    modifier_groups.sort_by_key(|modifier_group| {
        let has_pinned_ribbon = modifier_group
            .action_ribbons
            .iter()
            .any(|action_ribbon| action_ribbon.is_pinned);
        (
            !has_pinned_ribbon,
            compute_modifier_sort_rank(modifier_group.modifier_flags),
        )
    });
    modifier_groups
}

/// The label of `opening_chord`, the first chord of the open sequence:
/// [`format_prefix_label`] over the bindings under it whose
/// `is_shown_in_hint_bar` is `true`, or `None` when no such binding is under
/// it.
fn find_prefix_label(keymap_hints: &KeymapHints, opening_chord: KeyChord) -> Option<String> {
    let mut deeper_binding_count = 0;
    let mut has_user_binding = false;
    for hint_binding in keymap_hints.hint_bindings.iter() {
        if !hint_binding.is_shown_in_hint_bar {
            continue;
        }
        let binding_chords = hint_binding.key_sequence.list_chords();
        if binding_chords.len() > 1 && binding_chords[0] == opening_chord {
            deeper_binding_count += 1;
            has_user_binding |= hint_binding.is_user_authored;
        }
    }
    if deeper_binding_count == 0 {
        return None;
    }
    Some(format_prefix_label(
        keymap_hints,
        &[],
        opening_chord,
        deeper_binding_count,
        has_user_binding,
    ))
}

/// The text a prefix chord shows: its shipped label, a `+N` marker counting
/// the `deeper_binding_count` bindings under it, or both.
///
/// The shipped label comes from `keymap_hints.prefix_labels`. A prefix with no
/// entry there shows `+N`. A prefix with an entry shows the label alone,
/// and `<label> +N` when `has_user_binding` says a user surface authored a
/// binding under the prefix, or when [`has_removed_binding_under_prefix`]
/// says one was removed there. Example: `PANE` with a user binding and 7
/// bindings under it reads `PANE +7`.
fn format_prefix_label(
    keymap_hints: &KeymapHints,
    pending_chords: &[KeyChord],
    opening_chord: KeyChord,
    deeper_binding_count: usize,
    has_user_binding: bool,
) -> String {
    let Some(prefix_label) = keymap_hints.prefix_labels.get(&opening_chord) else {
        return format!("+{deeper_binding_count}");
    };
    if has_user_binding
        || has_removed_binding_under_prefix(keymap_hints, pending_chords, opening_chord)
    {
        return format!("{prefix_label} +{deeper_binding_count}");
    }
    prefix_label.clone()
}

/// Whether `keymap_hints.removed_key_sequences` holds a sequence that starts
/// with `pending_chords` then `opening_chord`, and has a chord after them.
/// Example: a removed `<C-p> x` with no chord pending and `<C-p>` opening
/// gives `true`.
fn has_removed_binding_under_prefix(
    keymap_hints: &KeymapHints,
    pending_chords: &[KeyChord],
    opening_chord: KeyChord,
) -> bool {
    keymap_hints
        .removed_key_sequences
        .iter()
        .any(|removed_key_sequence| {
            let removed_chords = removed_key_sequence.list_chords();
            removed_chords.len() > pending_chords.len()
                && &removed_chords[..pending_chords.len()] == pending_chords
                && removed_chords[pending_chords.len()] == opening_chord
        })
}

/// The accent ribbon for one already-pressed chord of the pending sequence.
fn build_chord_ribbon(theme: &Theme, chord: KeyChord, prefix_label: Option<&str>) -> Line<'static> {
    let mut ribbon_spans = Vec::new();
    if !chord.modifier_flags.is_empty() {
        ribbon_spans.push(Span::styled(
            format!(" {} + ", format_modifier_names(chord.modifier_flags)),
            compute_breadcrumb_text_style(theme),
        ));
    }
    ribbon_spans.push(Span::styled(
        format!(" {} ", format_key_name(chord.key)),
        compute_breadcrumb_key_style(theme),
    ));
    if let Some(prefix_label) = prefix_label {
        ribbon_spans.push(Span::styled(
            format!(" {prefix_label} "),
            compute_breadcrumb_key_style(theme),
        ));
    }
    Line::from(ribbon_spans)
}

/// The key block, then the label block, of one action ribbon. The key block
/// holds [`format_ribbon_key_text`] of the ribbon's keys.
fn build_action_ribbon(
    action_ribbon: &ActionRibbon,
    key_style: Style,
    label_style: Style,
) -> Line<'static> {
    let key_text = format_ribbon_key_text(&action_ribbon.keys);
    Line::from(vec![
        Span::styled(format!(" {key_text} "), key_style),
        Span::styled(format!(" {} ", action_ribbon.action_label), label_style),
    ])
}

/// Every key name of a ribbon in one text, with `|` between every two names.
/// `h`, `j`, `k` and `l` give `h|j|k|l`; `←` and `→` give `←|→`; `/` and `h`
/// give `/|h`; `PageUp` and `PageDown` give `PageUp|PageDown`.
pub(crate) fn format_ribbon_key_text(keys: &[Key]) -> String {
    list_ribbon_key_text_pieces("", keys).concat()
}

/// The key names of `keys`, joined as [`format_ribbon_key_text`] joins them,
/// each after its own `<modifier_names>+` piece when `modifier_names` is not
/// empty. Each key name but the last ends in `|`. No modifier, `PageUp` and
/// `PageDown` give `PageUp|` and `PageDown`; `Alt`, `/` and `h` give
/// `Alt+`, `/|`, `Alt+` and `h`.
pub(crate) fn list_ribbon_key_text_pieces(modifier_names: &str, keys: &[Key]) -> Vec<String> {
    let last_key_index = keys.len().saturating_sub(1);
    let mut key_text_pieces = Vec::new();
    for (key_index, key) in keys.iter().enumerate() {
        if !modifier_names.is_empty() {
            key_text_pieces.push(format!("{modifier_names}+"));
        }
        let key_name = format_key_name(*key);
        if key_index == last_key_index {
            key_text_pieces.push(key_name);
        } else {
            key_text_pieces.push(format!("{key_name}|"));
        }
    }
    key_text_pieces
}

/// The modifier names of `modifier_flags` joined by `+`, in the order
/// `Ctrl`, `Alt`, `Shift`, `Super`: `Ctrl+Shift`. Empty for no modifier.
pub(crate) fn format_modifier_names(modifier_flags: BindingModifierFlags) -> String {
    let mut modifier_names = Vec::new();
    if modifier_flags.has_all_modifiers(BindingModifierFlags::CTRL) {
        modifier_names.push("Ctrl");
    }
    if modifier_flags.has_all_modifiers(BindingModifierFlags::ALT) {
        modifier_names.push("Alt");
    }
    if modifier_flags.has_all_modifiers(BindingModifierFlags::SHIFT) {
        modifier_names.push("Shift");
    }
    if modifier_flags.has_all_modifiers(BindingModifierFlags::SUPER) {
        modifier_names.push("Super");
    }
    modifier_names.join("+")
}

/// The name the hint bar shows for `key`: the character itself, an arrow for
/// an arrow key, `Enter`, `Backspace`, `Esc` or `Space`, else the named
/// key's own name (`Tab`).
pub(crate) fn format_key_name(key: Key) -> String {
    match key {
        Key::Char(character) => character.to_string(),
        Key::Named(NamedKey::Left) => "←".to_owned(),
        Key::Named(NamedKey::Down) => "↓".to_owned(),
        Key::Named(NamedKey::Up) => "↑".to_owned(),
        Key::Named(NamedKey::Right) => "→".to_owned(),
        Key::Named(NamedKey::Enter) => "Enter".to_owned(),
        Key::Named(NamedKey::Backspace) => "Backspace".to_owned(),
        Key::Named(NamedKey::Esc) => "Esc".to_owned(),
        Key::Named(NamedKey::Space) => "Space".to_owned(),
        Key::Named(named_key) => named_key.to_string(),
    }
}

/// Orders modifier groups: no modifier, `Ctrl`, `Alt`, `Ctrl+Shift`, `Shift`,
/// `Super`, then every other set by its bit pattern.
fn compute_modifier_sort_rank(modifier_flags: BindingModifierFlags) -> u16 {
    const CTRL_SHIFT: BindingModifierFlags =
        BindingModifierFlags::CTRL.union(BindingModifierFlags::SHIFT);
    match modifier_flags {
        BindingModifierFlags::NONE => 0,
        BindingModifierFlags::CTRL => 1,
        BindingModifierFlags::ALT => 2,
        CTRL_SHIFT => 3,
        BindingModifierFlags::SHIFT => 4,
        BindingModifierFlags::SUPER => 5,
        _ => 6 + u16::from(modifier_flags.get_bits()),
    }
}

fn compute_key_sort_rank(key: Key) -> (u8, String) {
    let arrow_order = match key {
        Key::Named(NamedKey::Left) => 0,
        Key::Named(NamedKey::Down) => 1,
        Key::Named(NamedKey::Up) => 2,
        Key::Named(NamedKey::Right) => 3,
        _ => 4,
    };
    (arrow_order, format_key_name(key))
}

fn paint_line_if_fits(
    screen_buffer: &mut Buffer,
    current_column: &mut u16,
    row_index: u16,
    right_edge_column: u16,
    line: &Line<'_>,
) -> bool {
    let line_width = get_line_width(line);
    if current_column.saturating_add(line_width) > right_edge_column {
        return false;
    }
    set_line_clipped(screen_buffer, *current_column, row_index, line, line_width);
    *current_column += line_width;
    true
}

/// A modifier group's `Ctrl +` header: its ramp stop as plain colored text.
fn compute_ramp_header_style(
    theme: &Theme,
    modifier_group_index: usize,
    modifier_group_count: usize,
) -> Style {
    Style::default()
        .fg(theme.get_ramp_color(modifier_group_index, modifier_group_count))
        .add_modifier(Modifier::BOLD)
}

/// A group's key block: light text on the group's ramp stop.
fn compute_ramp_key_style(
    theme: &Theme,
    modifier_group_index: usize,
    modifier_group_count: usize,
) -> Style {
    Style::default()
        .fg(theme.ramp_block_text_color)
        .bg(theme.get_ramp_color(modifier_group_index, modifier_group_count))
        .add_modifier(Modifier::BOLD)
}

/// A group's action-label block: the same stop dimmed, quiet text.
fn compute_ramp_label_style(
    theme: &Theme,
    modifier_group_index: usize,
    modifier_group_count: usize,
) -> Style {
    Style::default()
        .fg(theme.dimmed_ramp_text_color)
        .bg(theme.get_dimmed_ramp_color(modifier_group_index, modifier_group_count))
}

/// The pressed-prefix breadcrumb's plain text, its modifier names and its ` ▶ `
/// arrow: accent on the bar.
fn compute_breadcrumb_text_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.accent_color)
        .add_modifier(Modifier::BOLD)
}

/// The pressed-prefix breadcrumb's key/label blocks: dark text on the accent.
fn compute_breadcrumb_key_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.accent_block_text_color)
        .bg(theme.accent_color)
        .add_modifier(Modifier::BOLD)
}

/// The `…` marking hints dropped for width.
fn compute_overflow_style(theme: &Theme) -> Style {
    Style::default()
        .fg(theme.dimmed_ramp_text_color)
        .add_modifier(Modifier::BOLD)
}

#[cfg(test)]
mod tests;
