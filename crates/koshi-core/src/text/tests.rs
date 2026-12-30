//! Tests for `sanitize_reported_text`, `sanitize_text_to_byte_count`,
//! `MAX_REPORTED_TEXT_BYTE_COUNT`, `remove_refused_characters`,
//! `is_shareable_host_name`, `format_counted_noun`, `format_file_url` and
//! `find_drive_path_in_url_path`.
//!
//! Every refused character is asserted from a literal in the test.

use super::*;

/// Asserts that `sanitize_reported_text("a{c}b")` is `"ab"`.
#[track_caller]
fn assert_refused_character(character: char) {
    let reported_text_sample = format!("a{character}b");
    assert_eq!(
        sanitize_reported_text(&reported_text_sample),
        "ab",
        "U+{:04X} survived sanitizing",
        character as u32
    );
}

/// Asserts that `sanitize_reported_text("a{c}b")` is `"a{c}b"`.
#[track_caller]
fn assert_kept_character(character: char) {
    let reported_text_sample = format!("a{character}b");
    assert_eq!(
        sanitize_reported_text(&reported_text_sample),
        reported_text_sample,
        "U+{:04X} was removed",
        character as u32
    );
}

#[test]
fn ordinary_text_passes_through_unchanged() {
    assert_eq!(
        sanitize_reported_text("/home/user/project"),
        "/home/user/project"
    );
    assert_eq!(sanitize_reported_text(""), "");
    assert_eq!(sanitize_reported_text("日本語"), "日本語");
}

#[test]
fn every_c0_control_and_del_is_removed() {
    for unicode_code_point in 0x00u32..=0x1F {
        assert_refused_character(char::from_u32(unicode_code_point).expect("C0 is a scalar value"));
    }
    assert_refused_character('\u{7F}');
}

#[test]
fn every_c1_control_is_removed() {
    for unicode_code_point in 0x80u32..=0x9F {
        assert_refused_character(char::from_u32(unicode_code_point).expect("C1 is a scalar value"));
    }
}

#[test]
fn every_bidi_control_is_removed_named_one_by_one() {
    // Unicode `Bidi_Control` is exactly twelve characters: nine explicit
    // formatting characters and three implicit marks.
    assert_refused_character('\u{202A}'); // LEFT-TO-RIGHT EMBEDDING
    assert_refused_character('\u{202B}'); // RIGHT-TO-LEFT EMBEDDING
    assert_refused_character('\u{202C}'); // POP DIRECTIONAL FORMATTING
    assert_refused_character('\u{202D}'); // LEFT-TO-RIGHT OVERRIDE
    assert_refused_character('\u{202E}'); // RIGHT-TO-LEFT OVERRIDE
    assert_refused_character('\u{2066}'); // LEFT-TO-RIGHT ISOLATE
    assert_refused_character('\u{2067}'); // RIGHT-TO-LEFT ISOLATE
    assert_refused_character('\u{2068}'); // FIRST STRONG ISOLATE
    assert_refused_character('\u{2069}'); // POP DIRECTIONAL ISOLATE
    assert_refused_character('\u{200E}'); // LEFT-TO-RIGHT MARK
    assert_refused_character('\u{200F}'); // RIGHT-TO-LEFT MARK
    assert_refused_character('\u{061C}'); // ARABIC LETTER MARK
    assert_eq!(sanitize_reported_text("\u{202E}gpj.exe"), "gpj.exe");
}

#[test]
fn line_and_paragraph_separators_are_removed() {
    assert_refused_character('\u{2028}');
    assert_refused_character('\u{2029}');
}

#[test]
fn noncharacters_and_annotation_marks_are_removed() {
    assert_refused_character('\u{FFFE}');
    assert_refused_character('\u{FFFF}');
    assert_refused_character('\u{FFF9}');
    assert_refused_character('\u{FFFA}');
    assert_refused_character('\u{FFFB}');
}

#[test]
fn tag_characters_are_removed() {
    assert_refused_character('\u{E0001}');
    assert_refused_character('\u{E0020}');
    assert_refused_character('\u{E0072}');
    assert_refused_character('\u{E007F}');
    // `hidden_tag_sequence` is `rm -rf /` spelled in tag characters: readable text that
    // takes zero display columns.
    let hidden_tag_sequence: String = "rm -rf /"
        .chars()
        .map(|character| char::from_u32(0xE0000 + character as u32).expect("tag is a scalar value"))
        .collect();
    assert_eq!(
        sanitize_reported_text(&format!("bash{hidden_tag_sequence}")),
        "bash"
    );
}

#[test]
fn joiners_marks_and_variation_selectors_are_kept() {
    assert_kept_character('\u{200D}'); // ZERO WIDTH JOINER
    assert_kept_character('\u{200C}'); // ZERO WIDTH NON-JOINER
    assert_kept_character('\u{0301}'); // COMBINING ACUTE ACCENT
    assert_kept_character('\u{FE0F}'); // VARIATION SELECTOR-16
    assert_eq!(sanitize_reported_text("👩‍💻"), "👩‍💻");
}

#[test]
fn the_character_on_each_side_of_every_refused_range_is_kept() {
    assert_kept_character('\u{0020}'); // SPACE, after C0
    assert_kept_character('\u{007E}'); // TILDE, before DEL
    assert_kept_character('\u{00A0}'); // NO-BREAK SPACE, after C1
    assert_kept_character('\u{061B}'); // ARABIC SEMICOLON, before ARABIC LETTER MARK
    assert_kept_character('\u{061D}'); // ARABIC END OF TEXT MARK, after ARABIC LETTER MARK
    assert_kept_character('\u{200D}'); // ZERO WIDTH JOINER, before the implicit marks
    assert_kept_character('\u{2010}'); // HYPHEN, after the implicit marks
    assert_kept_character('\u{2027}'); // HYPHENATION POINT, before the separators
    assert_kept_character('\u{202F}'); // NARROW NO-BREAK SPACE, after the embeddings
    assert_kept_character('\u{2065}'); // unassigned, before the isolates
    assert_kept_character('\u{206A}'); // INHIBIT SYMMETRIC SWAPPING, after the isolates
    assert_kept_character('\u{FFF8}'); // unassigned, before the annotation marks
    assert_kept_character('\u{FFFC}'); // OBJECT REPLACEMENT CHARACTER, after the annotation marks
    assert_kept_character('\u{FFFD}'); // REPLACEMENT CHARACTER, before U+FFFE
    assert_kept_character('\u{10000}'); // LINEAR B SYLLABLE B008 A, after U+FFFF
    assert_kept_character('\u{DFFFF}'); // unassigned, before the tags
    assert_kept_character('\u{E0080}'); // unassigned, after the tags
    assert_kept_character('\u{E0100}'); // VARIATION SELECTOR-17
    assert_kept_character('\u{10FFFF}'); // the last scalar value
}

#[test]
fn right_to_left_letters_are_kept_and_only_the_control_is_removed() {
    assert_eq!(sanitize_reported_text("שלום"), "שלום");
    // HEBREW LETTER ALEF, ARABIC LETTER MARK, ARABIC LETTER ALEF.
    assert_eq!(
        sanitize_reported_text("\u{05D0}\u{061C}\u{0627}"),
        "\u{05D0}\u{0627}"
    );
}

#[test]
fn an_escape_sequence_loses_only_its_escape_byte() {
    assert_eq!(
        sanitize_reported_text("\u{1b}[31mred\u{1b}[0m"),
        "[31mred[0m"
    );
}

#[test]
fn the_reported_text_byte_cap_is_exactly_512_bytes() {
    assert_eq!(MAX_REPORTED_TEXT_BYTE_COUNT, 512);
    // One byte under, exactly at, and one over.
    assert_eq!(sanitize_reported_text(&"a".repeat(511)), "a".repeat(511));
    assert_eq!(sanitize_reported_text(&"a".repeat(512)), "a".repeat(512));
    assert_eq!(sanitize_reported_text(&"a".repeat(513)), "a".repeat(512));
}

#[test]
fn long_reported_text_is_cut_to_the_byte_cap() {
    assert_eq!(
        sanitize_reported_text(&"a".repeat(5_000_000)),
        "a".repeat(MAX_REPORTED_TEXT_BYTE_COUNT)
    );
}

#[test]
fn the_cut_keeps_the_start_and_not_the_end() {
    assert_eq!(
        sanitize_reported_text(&format!("head{}", "x".repeat(1_000))),
        format!("head{}", "x".repeat(508))
    );
}

#[test]
fn the_cut_never_splits_a_character() {
    // Three bytes each: 170 fit in 510 bytes, the 171st does not.
    assert_eq!(
        sanitize_reported_text(&"日".repeat(1_000)),
        "日".repeat(170)
    );
    // Four bytes each: 128 fill 512 bytes exactly.
    assert_eq!(
        sanitize_reported_text(&"🙂".repeat(1_000)),
        "🙂".repeat(128)
    );
    // Two bytes each: 256 fill 512 bytes exactly.
    assert_eq!(sanitize_reported_text(&"é".repeat(1_000)), "é".repeat(256));
}

#[test]
fn the_cut_stops_at_the_first_character_that_does_not_fit() {
    // 510 bytes, then a four-byte character that does not fit, then a
    // one-byte character that would fit.
    let reported_text = format!("{}🙂b", "a".repeat(510));
    assert_eq!(sanitize_reported_text(&reported_text), "a".repeat(510));
}

#[test]
fn removed_characters_do_not_count_toward_the_cap() {
    let reported_text = format!("{}{}", "\u{7f}".repeat(1_000), "shell");
    assert_eq!(sanitize_reported_text(&reported_text), "shell");
}

#[test]
fn reported_text_with_only_refused_characters_becomes_empty() {
    assert_eq!(
        sanitize_reported_text("\u{1b}\u{7f}\u{9b}\u{202e}\u{2028}"),
        ""
    );
}

#[test]
fn sanitized_reported_text_is_stable_under_a_second_pass() {
    for reported_text in [
        "/home/user/project",
        "a\u{7f}b",
        &"日".repeat(1_000),
        "👩‍💻",
        "\u{202E}gpj.exe",
    ] {
        let sanitized_text = sanitize_reported_text(reported_text);
        assert_eq!(
            sanitize_reported_text(&sanitized_text),
            sanitized_text,
            "not stable for {reported_text:?}"
        );
    }
}

#[test]
fn format_counted_noun_takes_the_singular_for_one_alone() {
    assert_eq!(
        format_counted_noun(0, "process", "processes"),
        "0 processes"
    );
    assert_eq!(format_counted_noun(1, "process", "processes"), "1 process");
    assert_eq!(
        format_counted_noun(2, "process", "processes"),
        "2 processes"
    );
}

#[test]
fn removing_refused_characters_keeps_every_other_character_and_cuts_nothing() {
    let long_text = format!("\u{1b}[2J{}", "a".repeat(5000));

    assert_eq!(
        remove_refused_characters("desk\u{1b}[2J.local:7654\u{202E}"),
        "desk[2J.local:7654"
    );
    assert_eq!(
        remove_refused_characters(&long_text),
        format!("[2J{}", "a".repeat(5000))
    );
}

#[test]
fn sanitizing_to_a_byte_count_removes_refused_characters_and_cuts_at_a_character_boundary() {
    assert_eq!(sanitize_text_to_byte_count("ab\u{1b}cdef", 4), "abcd");
    assert_eq!(sanitize_text_to_byte_count("日日", 4), "日");
    assert_eq!(sanitize_text_to_byte_count("日日", 6), "日日");
    assert_eq!(sanitize_text_to_byte_count("\u{202E}abc", 0), "");
    assert_eq!(
        sanitize_text_to_byte_count(&"a".repeat(5000), 4096),
        "a".repeat(4096)
    );
}

#[test]
fn is_url_scheme_takes_a_letter_then_scheme_characters() {
    assert!(is_url_scheme("zoommtg"));
    assert!(is_url_scheme("svn+ssh"));
    assert!(is_url_scheme("x-apple.systempreferences"));
    assert!(!is_url_scheme("C"));
    assert!(!is_url_scheme("1http"));
    assert!(!is_url_scheme("ht tp"));
    assert!(!is_url_scheme(""));
}

#[test]
fn a_host_name_is_shareable_when_it_names_one_machine_and_holds_no_shell_text() {
    for shareable_host_name in ["desk", "desk.lan", "7box", "my_box-1.local", "localhosts"] {
        assert!(
            is_shareable_host_name(shareable_host_name),
            "{shareable_host_name:?}"
        );
    }
    for refused_host_name in [
        "",
        "-desk",
        ".local",
        "my desk",
        "desk$(id)",
        "desk\n",
        "机",
        "localhost",
        "LocalHost",
        "localhost.localdomain",
        "desk.localhost",
    ] {
        assert!(
            !is_shareable_host_name(refused_host_name),
            "{refused_host_name:?}"
        );
    }
    assert!(is_shareable_host_name(&"a".repeat(253)));
    assert!(!is_shareable_host_name(&"a".repeat(254)));
}

#[test]
fn decode_percent_escapes_decodes_utf8_and_refuses_a_broken_escape() {
    assert_eq!(
        decode_percent_escapes("/home/user/my%20notes.md"),
        Some("/home/user/my notes.md".to_string())
    );
    assert_eq!(decode_percent_escapes("%E6%97%A5"), Some("日".to_string()));
    assert_eq!(decode_percent_escapes("%2"), None);
    assert_eq!(decode_percent_escapes("%zz"), None);
    assert_eq!(decode_percent_escapes("%ff"), None);
}

#[test]
fn parse_file_url_splits_the_host_and_decodes_the_path() {
    assert_eq!(
        parse_file_url("file://desk/home/user/my%20notes.md"),
        Some(("desk", "/home/user/my notes.md".to_string()))
    );
    assert_eq!(
        parse_file_url("file:///C:/Users/x"),
        Some(("", "/C:/Users/x".to_string()))
    );
    assert_eq!(parse_file_url("file://desk"), None);
    assert_eq!(parse_file_url("https://desk/x"), None);
    assert_eq!(parse_file_url("file:///bad%2"), None);
    assert_eq!(
        parse_file_url("FILE://desk/home/user/my%20notes.md"),
        Some(("desk", "/home/user/my notes.md".to_string()))
    );
    assert_eq!(
        parse_file_url("file://desk/home/user/report.pdf?download=1#page=2"),
        Some(("desk", "/home/user/report.pdf".to_string()))
    );
    assert_eq!(parse_file_url("file://desk?query/home/user"), None);
    assert_eq!(parse_file_url("file://desk#fragment/home/user"), None);
}

#[test]
fn format_file_url_escapes_the_path_and_parse_file_url_reads_it_back() {
    for (host_name, url_path, file_url) in [
        (
            "desk",
            "/home/user/my notes.md",
            "file://desk/home/user/my%20notes.md",
        ),
        ("", "/C:/Users/x", "file:///C:/Users/x"),
        (
            "desk",
            "/日/50%#?.txt",
            "file://desk/%E6%97%A5/50%25%23%3F.txt",
        ),
        ("desk", "/a-b._~", "file://desk/a-b._~"),
    ] {
        assert_eq!(format_file_url(host_name, url_path), file_url);
        assert_eq!(
            parse_file_url(file_url),
            Some((host_name, url_path.to_string()))
        );
    }
}

#[test]
fn find_drive_path_in_url_path_takes_a_drive_letter_and_a_colon_after_the_slash() {
    assert_eq!(
        find_drive_path_in_url_path("/C:/Users/x"),
        Some("C:/Users/x")
    );
    assert_eq!(find_drive_path_in_url_path("/c:"), Some("c:"));
    for other_path in ["", "/", "/C", "C:/Users/x", "/home/user", "/1:/x", "/é:/x"] {
        assert_eq!(
            find_drive_path_in_url_path(other_path),
            None,
            "{other_path}"
        );
    }
}

#[test]
fn a_visible_text_writes_hidden_characters_out_and_marks_its_cut() {
    assert_eq!(format_visible_text(""), "");
    assert_eq!(format_visible_text("report 日.pdf"), "report 日.pdf");
    assert_eq!(
        format_visible_text("a\u{1b}\u{202E}\u{200B}\u{E0041}b"),
        "a<U+001B><U+202E><U+200B><U+E0041>b"
    );
    assert_eq!(format_visible_text(&"a".repeat(512)), "a".repeat(512));
    assert_eq!(
        format_visible_text(&"a".repeat(513)),
        format!("{}…", "a".repeat(509))
    );
    assert_eq!(
        format_visible_text(&format!("{}\u{202E}b", "a".repeat(505))),
        format!("{}…", "a".repeat(505)),
        "a written-out character is never cut inside"
    );
}
