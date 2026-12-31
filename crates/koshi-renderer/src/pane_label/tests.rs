//! The layout of a pane's name and folder in a width.

use super::*;

fn build_label(name_text: &str, folder_text: &str) -> FittedPaneLabel {
    FittedPaneLabel {
        name_text: name_text.to_string(),
        folder_text: folder_text.to_string(),
    }
}

#[test]
fn fit_pane_label_drops_the_folder_before_it_cuts_the_name() {
    let name = Some("zsh");
    let folder = Some("~/code/api");
    assert_eq!(
        fit_pane_label(name, folder, 15),
        build_label("zsh", "~/code/api")
    );
    assert_eq!(fit_pane_label(name, folder, 14), build_label("zsh", ""));
    assert_eq!(fit_pane_label(name, folder, 3), build_label("zsh", ""));
    assert_eq!(fit_pane_label(name, folder, 2), build_label("z…", ""));
    assert_eq!(fit_pane_label(name, folder, 1), build_label("…", ""));
    assert_eq!(fit_pane_label(name, folder, 0), build_label("", ""));
}

#[test]
fn fit_pane_label_cuts_wide_characters_on_cells() {
    assert_eq!(
        fit_pane_label(Some("漢字漢字"), None, 8),
        build_label("漢字漢字", "")
    );
    assert_eq!(
        fit_pane_label(Some("漢字漢字"), None, 6),
        build_label("漢字…", "")
    );
}

#[test]
fn fit_pane_label_cuts_a_500_character_name() {
    let long_name = "n".repeat(500);
    assert_eq!(
        fit_pane_label(Some(&long_name), Some("~"), 5),
        build_label("nnnn…", "")
    );
}

#[test]
fn fit_pane_label_shows_a_folder_alone_when_the_pane_has_no_name() {
    assert_eq!(
        fit_pane_label(None, Some("~/api"), 10),
        build_label("", "~/api")
    );
    assert_eq!(
        fit_pane_label(Some(""), Some("~/api"), 4),
        build_label("", "~/a…")
    );
    assert_eq!(fit_pane_label(None, Some(""), 10), build_label("", ""));
}

#[test]
fn fit_pane_label_leaves_out_a_folder_the_name_already_holds() {
    for name in ["~/api", "user@host:~/api", "~/api - fish"] {
        assert_eq!(
            fit_pane_label(Some(name), Some("~/api"), 80),
            build_label(name, "")
        );
    }
    assert_eq!(
        fit_pane_label(Some("vim src/a.rs"), Some("/"), 80),
        build_label("vim src/a.rs", "/")
    );
    assert_eq!(
        fit_pane_label(Some("~/api-old"), Some("~/api"), 80),
        build_label("~/api-old", "~/api")
    );
}

#[test]
fn into_text_joins_the_name_and_the_folder_with_two_blanks() {
    assert_eq!(build_label("zsh", "~/api").into_text(), "zsh  ~/api");
    assert_eq!(build_label("zsh", "").into_text(), "zsh");
    assert_eq!(build_label("", "~/api").into_text(), "~/api");
    assert_eq!(build_label("", "").into_text(), "");
}

#[test]
fn fit_pane_label_counts_text_that_takes_no_cell_as_absent() {
    assert_eq!(
        fit_pane_label(Some("\u{200b}\u{200b}"), Some("~/api"), 20),
        build_label("", "~/api")
    );
    assert_eq!(
        fit_pane_label(Some("zsh"), Some("\u{200b}"), 20),
        build_label("zsh", "")
    );
}
