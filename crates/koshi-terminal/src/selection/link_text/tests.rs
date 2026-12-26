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

/// The link of the cell at `column_index` of `printed_text`, as the texts of its
/// readings.
fn list_reading_texts(
    printed_text: &str,
    column_index: u16,
    has_windows_paths: bool,
) -> Vec<String> {
    let terminal_engine = build_engine(printed_text, 80, 4);
    match find_link(&terminal_engine, 0, column_index, has_windows_paths) {
        Some(LinkText::FilePaths(file_paths)) => file_paths
            .into_iter()
            .map(|file_path| file_path.path_text)
            .collect(),
        Some(LinkText::Url(url)) => panic!("{printed_text} gives the URL {url}"),
        None => Vec::new(),
    }
}

#[test]
fn a_quoted_path_with_blanks_is_read_whole_before_the_word_at_the_click() {
    for (printed_text, clicked_text, expected_readings) in [
        (
            "\"/work/my report.pdf\"",
            "report",
            vec!["/work/my report.pdf", "report.pdf"],
        ),
        (
            "\"/work/my report.pdf\"",
            "/work",
            vec!["/work/my report.pdf", "/work/my"],
        ),
        (
            "ls: cannot access 'my report.pdf': No such file",
            "report",
            vec!["my report.pdf", "report.pdf"],
        ),
        (
            "File `/my app/main.py:42`, ok",
            "main",
            vec![
                "/my app/main.py",
                "/my app/main.py:42",
                "app/main.py",
                "app/main.py:42",
            ],
        ),
        // Two apostrophes inside words quote nothing.
        (
            "don't open report.pdf, it's bad",
            "report",
            vec!["report.pdf"],
        ),
        // The text between two quoted texts is not quoted.
        ("'a b' report.pdf 'c d'", "report", vec!["report.pdf"]),
        ("'my report.pdf", "report", vec!["report.pdf"]),
        ("'report.pdf'", "report", vec!["report.pdf"]),
    ] {
        let column_index = printed_text
            .find(clicked_text)
            .expect("the text is printed");
        assert_eq!(
            list_reading_texts(
                printed_text,
                u16::try_from(column_index).expect("a column of one row"),
                false
            ),
            expected_readings,
            "{clicked_text} in {printed_text}"
        );
    }
}

#[test]
fn a_quoted_path_with_blanks_is_read_across_a_soft_wrap() {
    let wrapped_engine = build_engine("'/work/my report.pdf'", 10, 4);
    for (row_index, column_index) in [(0, 1), (1, 0), (1, 8)] {
        let Some(LinkText::FilePaths(file_paths)) =
            find_link(&wrapped_engine, row_index, column_index, false)
        else {
            panic!("row {row_index} names a path");
        };
        assert_eq!(file_paths[0], build_file_path("/work/my report.pdf", 0, 0));
    }
}

#[test]
fn a_backslash_before_a_blank_keeps_the_word_whole_where_paths_are_posix_paths() {
    let printed_text = "cat /work/my\\ report.pdf x";
    for column_index in [4, 12, 13, 20] {
        assert_eq!(
            list_reading_texts(printed_text, column_index, false),
            vec!["/work/my\\ report.pdf"],
            "column {column_index}"
        );
    }
    assert_eq!(
        list_reading_texts(printed_text, 14, true),
        vec!["report.pdf"]
    );
    assert_eq!(
        list_reading_texts(printed_text, 13, true),
        Vec::<String>::new()
    );
}
