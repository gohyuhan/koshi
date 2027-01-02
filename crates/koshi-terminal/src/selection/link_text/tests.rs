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

/// The link at `row_index`/`column_index` of the engine's text. Each file path
/// holds the printed path, the line and the column that were found, and
/// [`build_file_path`]'s value in every other field.
fn find_link(
    terminal_engine: &TerminalEngine,
    row_index: u64,
    column_index: u16,
    has_windows_paths: bool,
) -> Option<LinkText> {
    let link_text = terminal_engine
        .get_terminal_state()
        .get_text_view()
        .find_link_text(row_index, column_index, has_windows_paths)?;
    Some(match link_text {
        LinkText::Url(url) => LinkText::Url(url),
        LinkText::FilePaths(file_paths) => LinkText::FilePaths(
            file_paths
                .into_iter()
                .map(|file_path| FilePathText {
                    line_number: file_path.line_number,
                    column_number: file_path.column_number,
                    ..build_file_path(&file_path.path_text, 0, 0)
                })
                .collect(),
        ),
    })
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

/// One reading of a path at the start of a line, with `0` for a number that is
/// missing.
fn build_file_path(path_text: &str, line_number: u32, column_number: u32) -> FilePathText {
    FilePathText {
        path_text: path_text.to_string(),
        path_range: 0..path_text.len(),
        named_path: path_text.to_string(),
        is_in_home_folder: false,
        line_number: NonZeroU32::new(line_number),
        column_number: NonZeroU32::new(column_number),
        is_part_of_longer_text: false,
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

/// Each reading of the click on `clicked_text` in `line_text`: the path it names,
/// `~/` before a path in the home folder, its line and its column with `0` for a
/// missing number, and whether it is part of a longer text. `path_range` must hold
/// `path_text`.
fn list_named_readings(
    line_text: &str,
    clicked_text: &str,
    has_windows_paths: bool,
) -> Vec<(String, u32, u32, bool)> {
    let clicked_byte_index = line_text.find(clicked_text).expect("the text is there");
    list_file_paths_at(line_text, clicked_byte_index, has_windows_paths)
        .into_iter()
        .map(|file_path| {
            assert_eq!(line_text[file_path.path_range.clone()], file_path.path_text);
            let home_prefix = if file_path.is_in_home_folder {
                "~/"
            } else {
                ""
            };
            (
                format!("{home_prefix}{}", file_path.named_path),
                file_path.line_number.map_or(0, NonZeroU32::get),
                file_path.column_number.map_or(0, NonZeroU32::get),
                file_path.is_part_of_longer_text,
            )
        })
        .collect()
}

/// The named path, the line, the column, and whether it is a part of a longer
/// text. A missing line or column is `0`.
type NamedReading<'text> = (&'text str, u32, u32, bool);

/// Asserts the readings of [`list_named_readings`] for each row: the line text,
/// the clicked text and the readings.
#[track_caller]
fn assert_named_readings(has_windows_paths: bool, rows: &[(&str, &str, &[NamedReading])]) {
    for (line_text, clicked_text, expected_readings) in rows {
        let expected_readings: Vec<(String, u32, u32, bool)> = expected_readings
            .iter()
            .map(|(named_path, line_number, column_number, is_part)| {
                (
                    (*named_path).to_string(),
                    *line_number,
                    *column_number,
                    *is_part,
                )
            })
            .collect();
        assert_eq!(
            list_named_readings(line_text, clicked_text, has_windows_paths),
            expected_readings,
            "{clicked_text} in {line_text}"
        );
    }
}

#[test]
fn every_character_between_quotes_is_part_of_the_path() {
    assert_named_readings(
        false,
        &[
            (
                "'/tmp/my\\ folder/report.pdf'",
                "report",
                &[
                    ("/tmp/my\\ folder/report.pdf", 0, 0, false),
                    ("folder/report.pdf", 0, 0, true),
                ],
            ),
            (
                "'my\\ report.pdf'",
                " report",
                &[("my\\ report.pdf", 0, 0, false)],
            ),
            (
                "\"/tmp/report.pdf \"",
                "report",
                &[
                    ("/tmp/report.pdf ", 0, 0, false),
                    ("/tmp/report.pdf", 0, 0, true),
                ],
            ),
            (
                "' report.pdf'",
                "report",
                &[(" report.pdf", 0, 0, false), ("report.pdf", 0, 0, true)],
            ),
            (
                "'report.pdf.'",
                "report",
                &[("report.pdf.", 0, 0, false), ("report.pdf", 0, 0, true)],
            ),
            (
                "'a: b.pdf'",
                "a:",
                &[("a: b.pdf", 0, 0, false), ("a", 0, 0, true)],
            ),
            ("\"it's my.pdf\"", " my", &[("it's my.pdf", 0, 0, false)]),
            (
                "'~/my notes.md'",
                " notes",
                &[("~/my notes.md", 0, 0, false)],
            ),
            ("''", "''", &[]),
        ],
    );
}

#[test]
fn a_blank_inside_quotes_gives_the_quoted_path_and_a_quote_gives_none() {
    let printed_text = "'/work/my report.pdf' x";
    let blank_index = printed_text.find(" report").expect("the blank is printed");
    let links = list_links(printed_text, false);
    assert_eq!(
        links[blank_index],
        Some(LinkText::FilePaths(vec![build_file_path(
            "/work/my report.pdf",
            0,
            0
        )]))
    );
    assert_eq!(links[0], None);
    assert_eq!(links[printed_text.len() - 3], None);
    assert_eq!(links[printed_text.len() - 2], None);
    assert_eq!(
        list_reading_texts("\"/tmp/report.pdf \"", 5, false),
        vec!["/tmp/report.pdf ", "/tmp/report.pdf"]
    );
    assert_eq!(
        list_reading_texts("\"report.pdf \"", 5, false),
        vec!["report.pdf ", "report.pdf"]
    );
}

#[test]
fn a_location_after_the_closing_quote_belongs_to_the_quoted_path() {
    let line_text = "\"/tmp/my report.pdf\":42:7: error";
    for clicked_text in ["/tmp", " report", ":42", "42", "7"] {
        assert_eq!(
            list_named_readings(line_text, clicked_text, false)[0],
            ("/tmp/my report.pdf".to_string(), 42, 7, false),
            "{clicked_text}"
        );
    }
    assert_named_readings(
        false,
        &[
            (line_text, "42", &[("/tmp/my report.pdf", 42, 7, false)]),
            (line_text, ": error", &[]),
            ("'src/main.rs':42", "42", &[("src/main.rs", 42, 0, false)]),
            ("'src/main.rs':42", "main", &[("src/main.rs", 42, 0, false)]),
            // `42fn` is no line number.
            ("'my a.rs':42fn", " a", &[("my a.rs", 0, 0, false)]),
            (
                "'my a.rs:3':42",
                " a",
                &[("my a.rs", 3, 0, false), ("my a.rs:3", 42, 0, false)],
            ),
        ],
    );
}

#[test]
fn a_word_inside_a_quoted_text_is_part_of_a_longer_text() {
    assert_named_readings(
        false,
        &[
            (
                "\"my report.pdf draft\"",
                "report",
                &[
                    ("my report.pdf draft", 0, 0, false),
                    ("report.pdf", 0, 0, true),
                ],
            ),
            (
                "\"at 'my report.pdf' x\"",
                "report",
                &[
                    ("at 'my report.pdf' x", 0, 0, false),
                    ("my report.pdf", 0, 0, true),
                    ("report.pdf", 0, 0, true),
                ],
            ),
            (
                "b'my report.pdf draft'",
                "report",
                &[
                    ("my report.pdf draft", 0, 0, false),
                    ("report.pdf", 0, 0, true),
                ],
            ),
            // A quote with no partner stands on one side of the word.
            ("'my report.pdf", "report", &[("report.pdf", 0, 0, true)]),
            ("my report.pdf'", "report", &[("report.pdf", 0, 0, true)]),
            (
                "my report.pdf old'",
                "report",
                &[("report.pdf", 0, 0, true)],
            ),
            (
                "my report.pdf (old)\" and \"b c\"",
                "report",
                &[("report.pdf", 0, 0, true)],
            ),
            ("'report.pdf old", "report", &[("report.pdf", 0, 0, true)]),
            // These quotes do not reach the word.
            (
                "don't open report.pdf, it's bad",
                "report",
                &[("report.pdf", 0, 0, false)],
            ),
            (
                "'a b' report.pdf 'c d'",
                "report",
                &[("report.pdf", 0, 0, false)],
            ),
            (
                "the users' report.pdf",
                "report",
                &[("report.pdf", 0, 0, false)],
            ),
            (
                "path=\"my report.pdf\",",
                " report",
                &[("my report.pdf", 0, 0, false)],
            ),
        ],
    );
}

#[test]
fn a_quote_that_touches_more_of_a_path_makes_its_text_part_of_a_longer_text() {
    for line_text in [
        "/tmp/'my report.pdf'",
        "~/'my report.pdf'",
        "'my report.pdf'/x",
        "'my report.pdf'.bak",
        "'my report.pdf'_old",
        "'a b''my report.pdf'",
        "'it'\\''my report.pdf'",
    ] {
        assert_eq!(
            list_named_readings(line_text, " report", false),
            vec![("my report.pdf".to_string(), 0, 0, true)],
            "{line_text}"
        );
    }
    for line_text in [
        "'my report.pdf'.",
        "('my report.pdf')",
        "'my report.pdf': gone",
        "'my report.pdf',",
    ] {
        assert_eq!(
            list_named_readings(line_text, " report", false),
            vec![("my report.pdf".to_string(), 0, 0, false)],
            "{line_text}"
        );
    }
    assert_named_readings(
        false,
        &[("'my '/report.pdf", "report", &[("/report.pdf", 0, 0, true)])],
    );
}

#[test]
fn an_apostrophe_between_two_letters_is_part_of_the_word() {
    for clicked_text in ["it", "'", "s."] {
        assert_eq!(
            list_named_readings("cat it's.pdf now", clicked_text, false),
            vec![("it's.pdf".to_string(), 0, 0, false)],
            "{clicked_text}"
        );
    }
}

#[test]
fn a_backslash_outside_quotes_takes_the_character_after_it() {
    assert_named_readings(
        false,
        &[
            // Each `\\` pair is one backslash, and the blank after it ends the word.
            (
                "/tmp/old\\\\ /tmp/report.pdf",
                "report",
                &[("/tmp/report.pdf", 0, 0, false)],
            ),
            (
                "/tmp/old\\\\ /tmp/report.pdf",
                "old",
                &[("/tmp/old\\\\", 0, 0, false), ("/tmp/old\\", 0, 0, false)],
            ),
            (
                "/tmp/old\\\\\\ report.pdf",
                "report",
                &[("/tmp/old\\ report.pdf", 0, 0, false)],
            ),
            (
                "/tmp/my\\ notes\\!",
                "notes",
                &[("/tmp/my notes!", 0, 0, false)],
            ),
            (
                "/tmp/my\\ notes\\!!",
                "notes",
                &[("/tmp/my notes!", 0, 0, false)],
            ),
            (
                "/tmp/my\\ a\\(1\\).md:3",
                " a",
                &[
                    ("/tmp/my a(1).md", 3, 0, false),
                    ("/tmp/my a(1).md:3", 0, 0, false),
                ],
            ),
            (
                "my\\ a\\:b.md:3",
                " a",
                &[("my a:b.md", 3, 0, false), ("my a:b.md:3", 0, 0, false)],
            ),
            ("my\\ \\'a\\'.md", " ", &[("my 'a'.md", 0, 0, false)]),
            // A `\` with no character after it takes none.
            (
                "/tmp/my\\ notes\\",
                "notes",
                &[("/tmp/my\\ notes\\", 0, 0, false)],
            ),
            // With no taken blank, the `\` may also be a character of the name.
            (
                "a\\(1\\).md",
                "a",
                &[("a\\(1\\).md", 0, 0, false), ("a(1).md", 0, 0, false)],
            ),
        ],
    );
}

#[test]
fn a_backslash_between_double_quotes_takes_a_quote() {
    assert_named_readings(
        false,
        &[
            (
                "\"my \\\"big\\\" report.pdf\"",
                " report",
                &[
                    ("my \\\"big\\\" report.pdf", 0, 0, false),
                    ("my \"big\" report.pdf", 0, 0, false),
                ],
            ),
            (
                "\"my\\ report.pdf\"",
                " report",
                &[("my\\ report.pdf", 0, 0, false)],
            ),
        ],
    );
    assert_named_readings(
        true,
        &[(
            "\"C:\\my dir\\\" x",
            " dir",
            &[("C:\\my dir\\", 0, 0, false)],
        )],
    );
}

#[test]
fn a_path_is_in_the_home_folder_only_when_the_printed_text_starts_with_the_tilde() {
    assert_named_readings(
        false,
        &[
            (
                "~/my\\ notes.txt",
                "notes",
                &[("~/my notes.txt", 0, 0, false)],
            ),
            ("~//notes.txt", "notes", &[("~/notes.txt", 0, 0, false)]),
        ],
    );
    let file_paths = list_file_paths_at("\\~/my\\ notes.txt", 4, false);
    assert_eq!(file_paths.len(), 1);
    assert_eq!(file_paths[0].named_path, "~/my notes.txt");
    assert!(!file_paths[0].is_in_home_folder);
}

#[test]
fn a_range_is_part_of_a_longer_text_when_quotes_reach_past_it() {
    for (line_text, range_text, is_part) in [
        ("my report.pdf", "my report.pdf", false),
        ("'my report.pdf'", "my report.pdf", false),
        ("'my report.pdf old'", "my report.pdf", true),
        ("/tmp/'my report.pdf'", "my report.pdf", true),
        ("'x my report.pdf", "my report.pdf", true),
    ] {
        let range_start = line_text.find(range_text).expect("the text is there");
        assert_eq!(
            is_part_of_longer_text(
                line_text,
                &(range_start..range_start + range_text.len()),
                false
            ),
            is_part,
            "{range_text} in {line_text}"
        );
    }
}

#[test]
fn hidden_text_extends_a_name_that_no_sure_word_end_parts_from_the_cut() {
    const NO_CUT: (bool, bool) = (false, false);
    const START_CUT: (bool, bool) = (true, false);
    const END_CUT: (bool, bool) = (false, true);
    const BOTH_CUT: (bool, bool) = (true, true);
    for (line_text, range_text, (is_start_cut, is_end_cut), has_windows_paths, can_extend) in [
        ("run.sh", "run.sh", NO_CUT, false, false),
        // A cut end.
        ("run.sh", "run.sh", END_CUT, false, true),
        ("run.sh.", "run.sh", END_CUT, false, true),
        ("run.sh:42", "run.sh", END_CUT, false, true),
        ("'my run.sh'", "my run.sh", END_CUT, false, true),
        ("run.sh ", "run.sh", END_CUT, false, false),
        ("run.sh:42: error", "run.sh", END_CUT, false, false),
        ("<run.sh>", "run.sh", END_CUT, false, false),
        ("run.sh\\ ", "run.sh", END_CUT, false, true),
        ("run.sh\\ ", "run.sh", END_CUT, true, false),
        ("a 'b' run.sh 4 KB", "run.sh", END_CUT, false, false),
        // A cut start.
        ("run.sh", "run.sh", START_CUT, false, true),
        ("(run.sh", "run.sh", START_CUT, false, true),
        ("a run.sh", "run.sh", START_CUT, false, false),
        ("a|run.sh", "run.sh", START_CUT, false, false),
        // The hidden text may end in the `\` that takes the first blank.
        (" run.sh", "run.sh", START_CUT, false, true),
        (" run.sh", "run.sh", START_CUT, true, false),
        ("\\\\ run.sh", "run.sh", START_CUT, false, true),
        ("a\\ run.sh", "run.sh", START_CUT, false, true),
        ("a\\\\ run.sh", "run.sh", START_CUT, false, false),
        // A hidden quote may open the text that a shown quote closes.
        ("a run.sh old'", "run.sh", START_CUT, false, true),
        ("a run.sh 'b c'", "run.sh", START_CUT, false, true),
        ("a 'my run.sh'", "my run.sh", START_CUT, false, false),
        (
            "a 'my run.sh': it's gone",
            "my run.sh",
            START_CUT,
            false,
            false,
        ),
        ("a 'my run.sh' or 'b'", "my run.sh", START_CUT, false, true),
        // A hidden quote may stand on each side.
        ("a run.sh b", "run.sh", BOTH_CUT, false, true),
        ("a run.sh b", "run.sh", NO_CUT, false, false),
    ] {
        let range_start = line_text.find(range_text).expect("the text is there");
        assert_eq!(
            can_hidden_text_extend(
                line_text,
                &(range_start..range_start + range_text.len()),
                LineCuts {
                    is_start_cut,
                    is_end_cut,
                },
                has_windows_paths,
            ),
            can_extend,
            "{range_text:?} in {line_text:?}, cut at the start {is_start_cut}, at the end \
             {is_end_cut}, Windows {has_windows_paths}"
        );
    }
}

#[test]
fn a_plain_url_is_cut_only_by_a_character_that_is_neither_ascii_nor_a_blank() {
    for (line_text, is_cut) in [
        ("https://evil.test/\u{430}pple", true),
        ("https://good.test/caf\u{e9}", true),
        ("https://good.test/a b", false),
        ("https://good.test/a\u{3000}b", false),
        ("https://good.test/a\"", false),
        ("https://good.test/a", false),
    ] {
        assert_eq!(
            is_url_cut_by_non_ascii_character(line_text, 0),
            is_cut,
            "{line_text:?}"
        );
    }
}
