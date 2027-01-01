//! The text that names a pane, the name then the folder, fitted to a width.

use ratatui::style::Style;
use ratatui::text::Span;

use crate::render::get_text_width;

#[cfg(test)]
mod tests;

/// The blank cells between a pane's name and its folder.
const FOLDER_GAP_TEXT: &str = "  ";

/// The two parts of a pane's label as they are drawn. An empty part draws
/// nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FittedPaneLabel {
    /// The name, cut to the width with `…` when it does not fit.
    pub name_text: String,
    /// The folder: whole after the name, or alone when the pane has no name.
    pub folder_text: String,
}

impl FittedPaneLabel {
    /// The label as one string: the name, two blank cells, then the folder.
    #[must_use]
    pub fn into_text(self) -> String {
        match (self.name_text.is_empty(), self.folder_text.is_empty()) {
            (_, true) => self.name_text,
            (true, false) => self.folder_text,
            (false, false) => format!("{}{FOLDER_GAP_TEXT}{}", self.name_text, self.folder_text),
        }
    }
}

/// Lay out `pane_name` and `pane_folder` in `maximum_cell_count` cells.
///
/// The folder is left out when the name already holds its text between blank
/// cells, `:`, or the ends of the name, and when both do not fit. A name that
/// does not fit alone keeps the characters that fit in one cell less, then
/// `…`, and a folder with no name is cut the same way. A name or a folder that
/// takes no cell, such as a lone zero-width space, counts as absent. `0` cells
/// give two empty parts.
///
/// Example: `zsh` and `~/code/api` give `zsh` and `~/code/api` in 15 cells,
/// `zsh` alone in 14 cells, and `z…` in 2 cells.
#[must_use]
pub fn fit_pane_label(
    pane_name: Option<&str>,
    pane_folder: Option<&str>,
    maximum_cell_count: u16,
) -> FittedPaneLabel {
    let mut label = FittedPaneLabel::default();
    if maximum_cell_count == 0 {
        return label;
    }
    let takes_cells = |text: &&str| get_text_width(text) > 0;
    let pane_name = pane_name.filter(takes_cells);
    let pane_folder = pane_folder.filter(takes_cells).filter(|pane_folder| {
        !pane_name.is_some_and(|pane_name| is_folder_in_name(pane_name, pane_folder))
    });
    match (pane_name, pane_folder) {
        (Some(pane_name), pane_folder) => {
            label.name_text = shorten_to_cell_count(pane_name, maximum_cell_count);
            if let Some(pane_folder) = pane_folder {
                let both_cell_count = get_text_width(pane_name)
                    .saturating_add(get_text_width(FOLDER_GAP_TEXT))
                    .saturating_add(get_text_width(pane_folder));
                if both_cell_count <= maximum_cell_count {
                    label.folder_text = pane_folder.to_string();
                }
            }
        }
        (None, Some(pane_folder)) => {
            label.folder_text = shorten_to_cell_count(pane_folder, maximum_cell_count);
        }
        (None, None) => {}
    }
    label
}

/// Whether `pane_name` holds `pane_folder` as a whole word: each side of it is
/// an end of the name, a blank, or `:`. `user@host:~/api` holds `~/api`, and
/// `vim src/a.rs` does not hold `/`.
fn is_folder_in_name(pane_name: &str, pane_folder: &str) -> bool {
    let is_word_end = |neighbor: Option<char>| {
        neighbor.is_none_or(|neighbor| neighbor.is_whitespace() || neighbor == ':')
    };
    pane_name.match_indices(pane_folder).any(|(start, _)| {
        is_word_end(pane_name[..start].chars().next_back())
            && is_word_end(pane_name[start + pane_folder.len()..].chars().next())
    })
}

/// `text` when it takes at most `max_cell_count` cells, else the graphemes that
/// fit in one cell less, then `…`. `abcdef` in 4 cells gives `abc…`.
pub(crate) fn shorten_to_cell_count(text: &str, max_cell_count: u16) -> String {
    if get_text_width(text) <= max_cell_count {
        return text.to_string();
    }
    let mut shortened_text = String::new();
    let mut cell_count: u16 = 1;
    for styled_grapheme in Span::raw(text).styled_graphemes(Style::default()) {
        cell_count = cell_count.saturating_add(get_text_width(styled_grapheme.symbol));
        if cell_count > max_cell_count {
            break;
        }
        shortened_text.push_str(styled_grapheme.symbol);
    }
    shortened_text.push('…');
    shortened_text
}
