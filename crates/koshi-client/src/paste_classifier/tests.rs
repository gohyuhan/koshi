//! Tests for reading a paste as a drop of paths, and for writing the paste
//! again with the paths of the session machine.

use super::*;

/// The paths `find_pasted_paths` reads from `pasted_text`, as text.
fn list_pasted_path_texts(pasted_text: &str, os_family: OsFamily) -> Option<Vec<String>> {
    find_pasted_paths(pasted_text, os_family).map(|pasted_paths| {
        pasted_paths
            .into_iter()
            .map(|pasted_path| pasted_path.local_path.to_string_lossy().into_owned())
            .collect()
    })
}

#[test]
fn a_posix_paste_of_escaped_and_quoted_absolute_paths_reads_as_paths() {
    assert_eq!(
        list_pasted_path_texts("/Users/user/shot\\ 1.png", OsFamily::Posix),
        Some(vec!["/Users/user/shot 1.png".to_string()])
    );
    assert_eq!(
        list_pasted_path_texts("'/Users/user/My Docs' /Users/user/a.log ", OsFamily::Posix),
        Some(vec![
            "/Users/user/My Docs".to_string(),
            "/Users/user/a.log".to_string()
        ])
    );
    assert_eq!(
        list_pasted_path_texts("\"/tmp/a \\\"b\\\" \\$HOME\"", OsFamily::Posix),
        Some(vec!["/tmp/a \"b\" $HOME".to_string()])
    );
    assert_eq!(
        list_pasted_path_texts(
            "file:///Users/user/My%20Docs\nfile://localhost/tmp/x",
            OsFamily::Posix
        ),
        Some(vec![
            "/Users/user/My Docs".to_string(),
            "/tmp/x".to_string()
        ])
    );
}

#[test]
fn a_paste_with_a_word_that_is_no_absolute_path_reads_as_text() {
    for text_paste in [
        "see /etc/hosts",
        "~/shot.png",
        "shot.png",
        "",
        "   \n",
        "'/tmp/unclosed",
        "\"/tmp/unclosed",
        "/tmp/trailing\\",
        "file://desk/home/user/a.png",
        "file:///tmp/bad%zz",
        "file:///tmp/%ff",
        "https://example.com/a.png",
    ] {
        assert_eq!(
            find_pasted_paths(text_paste, OsFamily::Posix),
            None,
            "{text_paste:?}"
        );
    }
}

#[test]
fn a_paste_over_the_size_or_word_limit_reads_as_text() {
    let many_words = vec!["/tmp/a"; MAX_CLASSIFIED_PASTE_WORD_COUNT + 1].join(" ");
    let most_words = vec!["/tmp/a"; MAX_CLASSIFIED_PASTE_WORD_COUNT].join(" ");
    let long_word = format!("/{}", "a".repeat(MAX_CLASSIFIED_PASTE_BYTE_COUNT));

    assert_eq!(find_pasted_paths(&many_words, OsFamily::Posix), None);
    assert_eq!(
        find_pasted_paths(&most_words, OsFamily::Posix).map(|pasted_paths| pasted_paths.len()),
        Some(MAX_CLASSIFIED_PASTE_WORD_COUNT)
    );
    assert_eq!(find_pasted_paths(&long_word, OsFamily::Posix), None);
}

#[test]
fn split_posix_words_records_each_word_range_and_its_first_quote() {
    assert_eq!(
        split_posix_words(" /a\\ b '/c d'/e \"/f\" file:///g"),
        Some(vec![
            PastedWord {
                paste_byte_range: 1..6,
                word_text: "/a b".to_string(),
                word_quoting: WordQuoting::Bare,
            },
            PastedWord {
                paste_byte_range: 7..15,
                word_text: "/c d/e".to_string(),
                word_quoting: WordQuoting::SingleQuotes,
            },
            PastedWord {
                paste_byte_range: 16..20,
                word_text: "/f".to_string(),
                word_quoting: WordQuoting::DoubleQuotes,
            },
            PastedWord {
                paste_byte_range: 21..30,
                word_text: "file:///g".to_string(),
                word_quoting: WordQuoting::FileUrl,
            },
        ])
    );
}

#[test]
fn split_windows_words_keeps_backslashes_and_groups_double_quoted_runs() {
    assert_eq!(
        split_windows_words("\"C:\\Users\\user\\my file.png\" C:\\a.txt"),
        Some(vec![
            PastedWord {
                paste_byte_range: 0..27,
                word_text: "C:\\Users\\user\\my file.png".to_string(),
                word_quoting: WordQuoting::DoubleQuotes,
            },
            PastedWord {
                paste_byte_range: 28..36,
                word_text: "C:\\a.txt".to_string(),
                word_quoting: WordQuoting::Bare,
            },
        ])
    );
    assert_eq!(split_windows_words("\"C:\\unclosed"), None);
}

#[test]
fn a_windows_paste_of_a_double_quoted_path_and_a_drive_url_reads_as_paths() {
    assert_eq!(
        list_pasted_path_texts("\"C:\\Users\\user\\my file.png\"", OsFamily::Windows),
        Some(vec!["C:\\Users\\user\\my file.png".to_string()])
    );
    assert_eq!(
        list_pasted_path_texts("file:///C:/Users/user/a%20b.txt", OsFamily::Windows),
        Some(vec!["C:\\Users\\user\\a b.txt".to_string()])
    );
    assert_eq!(
        list_pasted_path_texts("C:/a.txt \\\\server\\share\\b.txt", OsFamily::Windows),
        Some(vec![
            "C:/a.txt".to_string(),
            "\\\\server\\share\\b.txt".to_string()
        ])
    );
    for text_paste in ["\\Users\\user\\a.txt", "C:a.txt", "/tmp/a", "file:///tmp/a"] {
        assert_eq!(
            find_pasted_paths(text_paste, OsFamily::Windows),
            None,
            "{text_paste:?}"
        );
    }
}

#[test]
fn a_drive_path_reads_as_text_on_posix() {
    assert_eq!(find_pasted_paths("C:\\Users\\a.txt", OsFamily::Posix), None);
}

#[test]
fn a_paste_equal_to_the_clipboard_text_up_to_line_ends_and_trailing_blanks_is_that_text() {
    assert!(is_paste_the_clipboard_text("/etc/hosts", "/etc/hosts\n"));
    assert!(is_paste_the_clipboard_text("/a\r\n/b", "/a\n/b"));
    assert!(is_paste_the_clipboard_text("/a\r/b ", "/a\n/b"));
    assert!(!is_paste_the_clipboard_text("/etc/hosts", "/etc/hostname"));
    assert!(!is_paste_the_clipboard_text(" /etc/hosts", "/etc/hosts"));
}

#[test]
fn format_quoted_path_writes_each_quoting_of_each_family() {
    let posix_path = "/a b/it's $x.txt";
    assert_eq!(
        format_quoted_path(posix_path, WordQuoting::Bare, OsFamily::Posix),
        "/a\\ b/it\\'s\\ \\$x.txt"
    );
    assert_eq!(
        format_quoted_path(posix_path, WordQuoting::SingleQuotes, OsFamily::Posix),
        "'/a b/it'\\''s $x.txt'"
    );
    assert_eq!(
        format_quoted_path(posix_path, WordQuoting::DoubleQuotes, OsFamily::Posix),
        "\"/a b/it's \\$x.txt\""
    );
    assert_eq!(
        format_quoted_path(posix_path, WordQuoting::FileUrl, OsFamily::Posix),
        "file:///a%20b/it%27s%20%24x.txt"
    );
    let windows_path = "C:\\a b\\x.txt";
    assert_eq!(
        format_quoted_path(windows_path, WordQuoting::Bare, OsFamily::Windows),
        "\"C:\\a b\\x.txt\""
    );
    assert_eq!(
        format_quoted_path("C:\\ab\\x.txt", WordQuoting::Bare, OsFamily::Windows),
        "C:\\ab\\x.txt"
    );
    for special_path in [
        "C:\\ab\\report&whoami&x.txt",
        "C:\\ab\\a(1).txt",
        "C:\\ab\\a;b.txt",
        "C:\\ab\\it's.txt",
        "C:\\ab\\50%off.txt",
        "C:\\ab\\a^b|c<d>e.txt",
    ] {
        assert_eq!(
            format_quoted_path(special_path, WordQuoting::Bare, OsFamily::Windows),
            format!("\"{special_path}\""),
            "{special_path:?}"
        );
    }
    assert_eq!(
        format_quoted_path(
            "C:\\ab\\日本-1_x~.txt",
            WordQuoting::Bare,
            OsFamily::Windows
        ),
        "C:\\ab\\日本-1_x~.txt"
    );
    assert_eq!(
        format_quoted_path(
            "C:\\ab\\x.txt",
            WordQuoting::DoubleQuotes,
            OsFamily::Windows
        ),
        "\"C:\\ab\\x.txt\""
    );
    assert_eq!(
        format_quoted_path(windows_path, WordQuoting::FileUrl, OsFamily::Windows),
        "file:///C:/a%20b/x.txt"
    );
}

#[test]
fn a_paste_rewritten_for_a_session_of_the_same_family_keeps_each_word_quoting_and_every_other_byte()
{
    let pasted_text = "cp '/Users/user/My Docs' /Users/user/a\\ b.log done";
    let pasted_paths = vec![
        PastedPath {
            paste_byte_range: 3..24,
            local_path: PathBuf::from("/Users/user/My Docs"),
            word_quoting: WordQuoting::SingleQuotes,
        },
        PastedPath {
            paste_byte_range: 25..45,
            local_path: PathBuf::from("/Users/user/a b.log"),
            word_quoting: WordQuoting::Bare,
        },
    ];
    let remote_paths = vec![
        "/home/user/uploads/x/My Docs".to_string(),
        "/home/user/uploads/x/a b.log".to_string(),
    ];

    assert_eq!(
        rewrite_paste_with_remote_paths(
            pasted_text,
            &pasted_paths,
            &remote_paths,
            OsFamily::Posix,
            OsFamily::Posix
        ),
        "cp '/home/user/uploads/x/My Docs' /home/user/uploads/x/a\\ b.log done"
    );
}

#[test]
fn a_paste_rewritten_for_a_session_of_another_family_takes_the_session_quoting() {
    let pasted_text = "\"C:\\Users\\user\\my file.png\"";
    let pasted_paths = vec![PastedPath {
        paste_byte_range: 0..27,
        local_path: PathBuf::from("C:\\Users\\user\\my file.png"),
        word_quoting: WordQuoting::DoubleQuotes,
    }];
    let remote_paths = vec![
        "/home/user/.local/state/koshi/uploads/20261127T100000Z-3f9a0c1d/my file.png".to_string(),
    ];

    assert_eq!(
        rewrite_paste_with_remote_paths(
            pasted_text,
            &pasted_paths,
            &remote_paths,
            OsFamily::Windows,
            OsFamily::Posix
        ),
        "/home/user/.local/state/koshi/uploads/20261127T100000Z-3f9a0c1d/my\\ file.png"
    );
}

#[test]
fn a_rewritten_path_holding_the_end_of_a_bracketed_paste_cannot_end_it() {
    let pasted_paths = vec![PastedPath {
        paste_byte_range: 0..6,
        local_path: PathBuf::from("/tmp/a"),
        word_quoting: WordQuoting::Bare,
    }];
    let remote_paths = vec!["/home/user/x_[201~".to_string()];

    let rewritten_text = rewrite_paste_with_remote_paths(
        "/tmp/a",
        &pasted_paths,
        &remote_paths,
        OsFamily::Posix,
        OsFamily::Posix,
    );

    assert_eq!(rewritten_text, "/home/user/x_\\[201\\~");
    assert!(!rewritten_text.contains('\u{1b}'));
}

#[test]
fn a_shell_expanded_character_is_found_only_in_a_path_of_a_windows_session() {
    for expanded_path in [
        "C:\\up\\50%off.txt",
        "C:\\up\\a%PATH%b.txt",
        "C:\\up\\$(x).txt",
        "C:\\up\\a`b.txt",
        "\\\\server\\share\\$x.txt",
    ] {
        assert!(
            has_windows_shell_expanded_character(expanded_path, OsFamily::Windows),
            "{expanded_path:?}"
        );
    }
    for plain_path in ["C:\\up\\report&whoami.txt", "C:\\up\\a b.txt"] {
        assert!(
            !has_windows_shell_expanded_character(plain_path, OsFamily::Windows),
            "{plain_path:?}"
        );
    }
    for posix_path in [
        "/home/user/50%off.txt",
        "/home/user/$x.txt",
        "C:\\up\\50%off.txt",
    ] {
        assert!(
            !has_windows_shell_expanded_character(posix_path, OsFamily::Posix),
            "{posix_path:?}"
        );
    }
}

#[test]
fn a_bare_posix_path_holding_a_newline_is_single_quoted_and_reads_back_whole() {
    let newline_path = "/tmp/a\nb";

    let quoted_path = format_quoted_path(newline_path, WordQuoting::Bare, OsFamily::Posix);

    assert_eq!(quoted_path, "'/tmp/a\nb'");
    let pasted_paths = find_pasted_paths(&quoted_path, OsFamily::Posix).expect("one word");
    assert_eq!(
        pasted_paths
            .iter()
            .map(|pasted_path| pasted_path.local_path.clone())
            .collect::<Vec<_>>(),
        vec![std::path::PathBuf::from(newline_path)]
    );
}
