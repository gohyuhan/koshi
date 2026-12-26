//! Tests for the URL or the file path that covers one cell of printed text.

use super::*;

use koshi_core::process::PtySize;

use crate::engine::TerminalEngine;

/// An engine of `column_count` columns and `row_count` rows that printed
/// `printed_text`.
fn build_engine(printed_text: &str, column_count: u16, row_count: u16) -> TerminalEngine {
    let mut terminal_engine = TerminalEngine::from_pty_size(PtySize {
        column_count,
        row_count,
    });
    let _ = terminal_engine.process_pty_output(printed_text.as_bytes());
    terminal_engine
}

/// The link at `row_index`/`column_index` of the engine's text.
fn find_link(
    terminal_engine: &TerminalEngine,
    row_index: u64,
    column_index: u16,
    has_windows_paths: bool,
) -> Option<LinkText> {
    terminal_engine
        .get_terminal_state()
        .get_text_view()
        .find_link_text(row_index, column_index, has_windows_paths)
}

/// The link of each cell of `printed_text`, an ASCII text on one row.
fn list_links(printed_text: &str, has_windows_paths: bool) -> Vec<Option<LinkText>> {
    let terminal_engine = build_engine(printed_text, 80, 4);
    (0..printed_text.len())
        .map(|column_index| {
            let column_index = u16::try_from(column_index).expect("a column of one row");
            find_link(&terminal_engine, 0, column_index, has_windows_paths)
        })
        .collect()
}

/// One reading of a path, with `0` for a number that is missing.
fn build_file_path(path_text: &str, line_number: u32, column_number: u32) -> FilePathText {
    FilePathText {
        path_text: path_text.to_string(),
        line_number: NonZeroU32::new(line_number),
        column_number: NonZeroU32::new(column_number),
    }
}

/// Asserts that every cell of `link_text` in `printed_text` gives
/// `expected_link`, and that every other cell gives `None`.
fn assert_link_covers(printed_text: &str, link_text: &str, expected_link: &LinkText) {
    let link_start = printed_text.find(link_text).expect("the link is printed");
    let link_columns = link_start..link_start + link_text.len();
    for (column_index, found_link) in list_links(printed_text, false).iter().enumerate() {
        let expected_cell_link = link_columns
            .contains(&column_index)
            .then_some(expected_link);
        assert_eq!(
            found_link.as_ref(),
            expected_cell_link,
            "column {column_index} of {printed_text}"
        );
    }
}

#[test]
fn every_cell_of_a_plain_url_gives_the_url_without_the_sentence_around_it() {
    for (printed_text, url) in [
        ("https://example.com", "https://example.com"),
        (
            "http://example.com/a?b=c&d=e#f",
            "http://example.com/a?b=c&d=e#f",
        ),
        (
            "(see https://example.com/a_(b)).",
            "https://example.com/a_(b)",
        ),
        ("<https://example.com/a>", "https://example.com/a"),
        ("'https://example.com/a';", "https://example.com/a"),
        ("[https://example.com/a]", "https://example.com/a"),
        ("at https://example.com/a, ok", "https://example.com/a"),
        ("file:///home/user/a.txt", "file:///home/user/a.txt"),
    ] {
        let expected_link = LinkText::Url(url.to_string());
        let url_start = printed_text.find(url).expect("the URL is printed");
        let found_links = list_links(printed_text, false);
        assert!(
            found_links[url_start..url_start + url.len()]
                .iter()
                .all(|found_link| found_link.as_ref() == Some(&expected_link)),
            "{printed_text}: {found_links:?}"
        );
        assert!(
            found_links
                .iter()
                .enumerate()
                .filter(|(column_index, _)| {
                    !(url_start..url_start + url.len()).contains(column_index)
                })
                .all(|(_, found_link)| found_link.as_ref() != Some(&expected_link)),
            "{printed_text}: {found_links:?}"
        );
    }
}

#[test]
fn a_url_longer_than_the_limit_is_no_url() {
    let url_of_byte_count = |byte_count: usize| {
        let url_start = "https://example.com/";
        format!("{url_start}{}", "a".repeat(byte_count - url_start.len()))
    };
    let longest_url = url_of_byte_count(MAX_HYPERLINK_URI_BYTE_COUNT);
    assert_eq!(find_url_at(&longest_url, 0), Some(longest_url.as_str()));
    assert_eq!(
        find_url_at(&url_of_byte_count(MAX_HYPERLINK_URI_BYTE_COUNT + 1), 0),
        None
    );
}

#[test]
fn a_file_path_is_read_without_the_punctuation_around_it() {
    for (printed_text, path_text) in [
        ("src/main.rs", "src/main.rs"),
        ("see src/main.rs, then", "src/main.rs"),
        ("'src/main.rs'", "src/main.rs"),
        ("(src/main.rs)", "src/main.rs"),
        ("[src/main.rs]", "src/main.rs"),
        ("(group)/page.tsx", "(group)/page.tsx"),
        ("main.rs", "main.rs"),
        ("clip.mp4", "clip.mp4"),
        ("src/lib", "src/lib"),
        ("./run", "./run"),
        ("~/notes", "~/notes"),
        ("/etc/hosts", "/etc/hosts"),
        ("../up/a.txt", "../up/a.txt"),
    ] {
        assert_link_covers(
            printed_text,
            path_text,
            &LinkText::FilePaths(vec![build_file_path(path_text, 0, 0)]),
        );
    }
}

#[test]
fn a_location_after_a_path_is_read_and_the_whole_text_stays_a_second_reading() {
    for (printed_text, whole_text, first_reading) in [
        (
            "src/main.rs:42: error",
            "src/main.rs:42",
            build_file_path("src/main.rs", 42, 0),
        ),
        (
            "src/main.rs:42:7: error",
            "src/main.rs:42:7",
            build_file_path("src/main.rs", 42, 7),
        ),
        (
            "(src/main.rs:42)",
            "src/main.rs:42",
            build_file_path("src/main.rs", 42, 0),
        ),
        (
            "main.rs:4294967295",
            "main.rs:4294967295",
            build_file_path("main.rs", u32::MAX, 0),
        ),
    ] {
        // `main.rs:42` alone is no path: its extension holds a `:`.
        let mut readings = vec![first_reading];
        if whole_text.contains('/') {
            readings.push(build_file_path(whole_text, 0, 0));
        }
        assert_link_covers(printed_text, whole_text, &LinkText::FilePaths(readings));
    }
}

#[test]
fn a_text_after_the_path_that_is_no_location_belongs_to_the_whole_text_alone() {
    for (printed_text, path_text, line_number, covered_byte_count) in [
        ("src/main.rs:0", "src/main.rs", 0, 11),
        ("src/main.rs:4294967296", "src/main.rs", 0, 11),
        ("src/main.rs:+5", "src/main.rs", 0, 11),
        ("src/main.rs::run", "src/main.rs", 0, 11),
        ("src/main.rs:42:fn", "src/main.rs", 42, 14),
    ] {
        let whole_reading = build_file_path(printed_text, 0, 0);
        for (column_index, found_link) in list_links(printed_text, false).iter().enumerate() {
            let expected_readings = if column_index < covered_byte_count {
                vec![
                    build_file_path(path_text, line_number, 0),
                    whole_reading.clone(),
                ]
            } else {
                vec![whole_reading.clone()]
            };
            assert_eq!(
                found_link.as_ref(),
                Some(&LinkText::FilePaths(expected_readings)),
                "column {column_index} of {printed_text}"
            );
        }
    }
}

#[test]
fn a_word_that_is_no_path_gives_no_link() {
    for printed_text in ["main", "1.5", "etc.", "error:", "a.b-c", "...", "()"] {
        assert_eq!(
            list_links(printed_text, false),
            vec![None; printed_text.len()],
            "{printed_text}"
        );
    }
}

#[test]
fn a_drive_path_with_a_line_is_read_where_paths_are_windows_paths() {
    let printed_text = "C:\\src\\main.rs:42";
    let windows_link = LinkText::FilePaths(vec![
        build_file_path("C:\\src\\main.rs", 42, 0),
        build_file_path(printed_text, 0, 0),
    ]);
    assert_eq!(
        list_links(printed_text, true),
        vec![Some(windows_link); printed_text.len()]
    );
    assert_eq!(
        list_links(printed_text, false),
        vec![None; printed_text.len()]
    );
}

#[test]
fn a_blank_cell_a_cell_past_the_text_and_a_missing_row_give_no_link() {
    let terminal_engine = build_engine("src/a.rs src/b.rs", 80, 4);
    assert_eq!(find_link(&terminal_engine, 0, 8, false), None);
    assert_eq!(find_link(&terminal_engine, 0, 40, false), None);
    assert_eq!(find_link(&terminal_engine, 0, 80, false), None);
    assert_eq!(find_link(&terminal_engine, 4, 0, false), None);
    assert_eq!(find_link(&terminal_engine, u64::MAX, 0, false), None);
}

#[test]
fn a_path_over_a_soft_wrap_is_one_path_and_a_line_break_ends_it() {
    let wrapped_engine = build_engine("src/deep/main.rs:42", 10, 4);
    let wrapped_link = Some(LinkText::FilePaths(vec![
        build_file_path("src/deep/main.rs", 42, 0),
        build_file_path("src/deep/main.rs:42", 0, 0),
    ]));
    assert_eq!(find_link(&wrapped_engine, 0, 0, false), wrapped_link);
    assert_eq!(find_link(&wrapped_engine, 1, 8, false), wrapped_link);

    let broken_engine = build_engine("src/\r\nmain.rs", 10, 4);
    assert_eq!(
        find_link(&broken_engine, 1, 0, false),
        Some(LinkText::FilePaths(vec![build_file_path("main.rs", 0, 0)]))
    );
}

#[test]
fn both_halves_of_a_wide_glyph_give_the_path_it_stands_in() {
    let terminal_engine = build_engine("日本/メモ.txt", 80, 4);
    let expected_link = Some(LinkText::FilePaths(vec![build_file_path(
        "日本/メモ.txt",
        0,
        0,
    )]));
    for column_index in 0..13 {
        assert_eq!(
            find_link(&terminal_engine, 0, column_index, false),
            expected_link,
            "column {column_index}"
        );
    }
}

#[test]
fn a_path_that_scrolled_off_the_screen_is_still_found_at_its_row() {
    let terminal_engine = build_engine("src/old.rs\r\n1\r\n2\r\n3\r\nsrc/new.rs", 80, 2);
    assert_eq!(
        find_link(&terminal_engine, 0, 4, false),
        Some(LinkText::FilePaths(vec![build_file_path(
            "src/old.rs",
            0,
            0
        )]))
    );
    assert_eq!(
        find_link(&terminal_engine, 4, 4, false),
        Some(LinkText::FilePaths(vec![build_file_path(
            "src/new.rs",
            0,
            0
        )]))
    );
}

/// Whether a click on `row_index`/`column_index` of the engine's text shows
/// `file_name`.
fn has_clicked_file_name(
    terminal_engine: &TerminalEngine,
    row_index: u64,
    column_index: u16,
    file_name: &str,
) -> bool {
    terminal_engine
        .get_terminal_state()
        .get_text_view()
        .read_clicked_text(row_index, column_index)
        .expect("the row holds the cell")
        .has_file_name(file_name)
}

#[test]
fn a_click_on_a_path_shows_the_name_from_its_first_folder_to_its_column() {
    let terminal_engine = build_engine("at src/main.rs:42:7: error", 80, 4);
    let shown_columns: Vec<u16> = (0..26)
        .filter(|column_index| has_clicked_file_name(&terminal_engine, 0, *column_index, "main.rs"))
        .collect();
    assert_eq!(shown_columns, (3..20).collect::<Vec<u16>>());
}

#[test]
fn a_name_is_shown_only_whole_and_at_the_click() {
    for (printed_text, column_index, file_name, is_shown) in [
        ("Makefile", 0, "Makefile", true),
        ("my notes.md", 0, "my notes.md", true),
        ("'my notes.md'", 4, "my notes.md", true),
        ("run.sh*", 0, "run.sh", true),
        ("(main.rs).", 1, "main.rs", true),
        ("report.pdf", 0, "run.sh", false),
        ("report.pdf", 7, "pdf", false),
        ("report.pdf", 0, "report", false),
        ("report.pdf", 0, "report.pd", false),
        ("a_run.sh", 2, "run.sh", false),
        (".profile", 1, "profile", false),
        ("report.pdf run.sh", 0, "run.sh", false),
        ("report.pdf,/run.sh", 0, "run.sh", false),
        ("report.pdf", 0, "", false),
        ("report.pdf  .sh", 0, "report.pdf  .sh", false),
    ] {
        let terminal_engine = build_engine(printed_text, 80, 4);
        assert_eq!(
            has_clicked_file_name(&terminal_engine, 0, column_index, file_name),
            is_shown,
            "{file_name:?} at column {column_index} of {printed_text:?}"
        );
    }
}

#[test]
fn a_name_in_another_style_than_the_click_is_not_shown() {
    // `/run.sh` is concealed, then black on black.
    for hidden_style in ["\x1b[8m", "\x1b[30;40m"] {
        let terminal_engine = build_engine(&format!("report.pdf{hidden_style}/run.sh"), 80, 4);
        assert!(!has_clicked_file_name(&terminal_engine, 0, 0, "run.sh"));
    }
    // The ending is drawn in another style than the start of the name.
    let terminal_engine = build_engine("report.pdf\x1b[8m.sh", 80, 4);
    assert!(!has_clicked_file_name(
        &terminal_engine,
        0,
        0,
        "report.pdf.sh"
    ));
    assert!(!has_clicked_file_name(&terminal_engine, 0, 11, "sh"));
    let terminal_engine = build_engine("report.\x1b[1msh", 80, 4);
    assert!(!has_clicked_file_name(&terminal_engine, 0, 7, "sh"));
    // A name in one color stands apart from the text around it.
    let terminal_engine = build_engine("in \x1b[31mmain.rs\x1b[0m:42", 80, 4);
    assert!(has_clicked_file_name(&terminal_engine, 0, 3, "main.rs"));
}

#[test]
fn a_name_with_a_character_that_no_reported_text_keeps_is_not_shown() {
    for refused_character in [
        '\u{202a}',
        '\u{202e}',
        '\u{2066}',
        '\u{2069}',
        '\u{200e}',
        '\u{200f}',
        '\u{61c}',
        '\u{2028}',
        '\u{2029}',
        '\u{fff9}',
        '\u{fffb}',
        '\u{fffe}',
        '\u{ffff}',
        '\u{e0001}',
        '\u{e007f}',
    ] {
        let file_name = format!("report{refused_character}fdp.sh");
        let terminal_engine = build_engine(&file_name, 80, 4);
        assert!(
            !has_clicked_file_name(&terminal_engine, 0, 0, &file_name),
            "{refused_character:?}"
        );
    }
}

#[test]
fn a_name_over_a_soft_wrap_and_a_name_of_wide_glyphs_are_shown() {
    let wrapped_engine = build_engine("src/deep/main.rs:42", 10, 4);
    assert!(has_clicked_file_name(&wrapped_engine, 0, 0, "main.rs"));
    assert!(has_clicked_file_name(&wrapped_engine, 1, 8, "main.rs"));

    let wide_engine = build_engine("メモ.txt", 80, 4);
    for column_index in 0..8 {
        assert!(has_clicked_file_name(
            &wide_engine,
            0,
            column_index,
            "メモ.txt"
        ));
    }
}
