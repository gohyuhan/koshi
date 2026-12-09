//! Unit tests for the OSC 8 text parser, the link table, and its stored form.

use super::*;

/// The URI the specification's example uses.
const NOTES_URI: &str = "file://host/home/user/project/notes.md";

/// `byte_count` bytes of `a`, which is printable and holds no `;`.
fn build_printable_ascii_bytes(byte_count: usize) -> Vec<u8> {
    vec![b'a'; byte_count]
}

#[test]
fn parse_reads_the_specification_example() {
    assert_eq!(
        parse_osc8_hyperlink_text(format!(";{NOTES_URI}").as_bytes()),
        Osc8HyperlinkText::Open {
            program_link_id: None,
            uri: NOTES_URI,
        }
    );
}

#[test]
fn parse_reads_the_id_key() {
    assert_eq!(
        parse_osc8_hyperlink_text(b"id=a;https://example.com"),
        Osc8HyperlinkText::Open {
            program_link_id: Some("a"),
            uri: "https://example.com",
        }
    );
}

#[test]
fn parse_ignores_every_other_key() {
    assert_eq!(
        parse_osc8_hyperlink_text(b"x=y:id=a:z=;https://example.com"),
        Osc8HyperlinkText::Open {
            program_link_id: Some("a"),
            uri: "https://example.com",
        }
    );
    assert_eq!(
        parse_osc8_hyperlink_text(b"x=y;https://example.com"),
        Osc8HyperlinkText::Open {
            program_link_id: None,
            uri: "https://example.com",
        }
    );
}

#[test]
fn parse_reads_an_empty_id_as_no_id() {
    assert_eq!(
        parse_osc8_hyperlink_text(b"id=;https://example.com"),
        Osc8HyperlinkText::Open {
            program_link_id: None,
            uri: "https://example.com",
        }
    );
}

#[test]
fn parse_reads_the_first_id_when_it_repeats() {
    assert_eq!(
        parse_osc8_hyperlink_text(b"id=a:id=b;https://example.com"),
        Osc8HyperlinkText::Open {
            program_link_id: Some("a"),
            uri: "https://example.com",
        }
    );
}

#[test]
fn parse_keys_the_uri_whole() {
    // Twenty `;` after the first one stay in the URI.
    assert_eq!(
        parse_osc8_hyperlink_text(b";https://example.com/a;b;c;d;e;f;g;h;i;j;k;l;m;n;o;p;q;r;s;t"),
        Osc8HyperlinkText::Open {
            program_link_id: None,
            uri: "https://example.com/a;b;c;d;e;f;g;h;i;j;k;l;m;n;o;p;q;r;s;t",
        }
    );
}

#[test]
fn parse_closes_the_link_for_an_empty_uri() {
    assert_eq!(parse_osc8_hyperlink_text(b";"), Osc8HyperlinkText::Close);
    assert_eq!(
        parse_osc8_hyperlink_text(b"id=a;"),
        Osc8HyperlinkText::Close
    );
}

#[test]
fn parse_refuses_a_text_with_no_field_separator() {
    assert_eq!(
        parse_osc8_hyperlink_text(b"id=a"),
        Osc8HyperlinkText::Refuse
    );
    assert_eq!(parse_osc8_hyperlink_text(b""), Osc8HyperlinkText::Refuse);
}

#[test]
fn parse_reads_a_uri_of_the_exact_limit_and_refuses_one_byte_more() {
    let mut accepted_text = vec![b';'];
    accepted_text.extend(build_printable_ascii_bytes(MAX_HYPERLINK_URI_BYTE_COUNT));
    assert_eq!(
        parse_osc8_hyperlink_text(&accepted_text),
        Osc8HyperlinkText::Open {
            program_link_id: None,
            uri: &"a".repeat(MAX_HYPERLINK_URI_BYTE_COUNT),
        }
    );

    let mut refused_text = vec![b';'];
    refused_text.extend(build_printable_ascii_bytes(
        MAX_HYPERLINK_URI_BYTE_COUNT + 1,
    ));
    assert_eq!(
        parse_osc8_hyperlink_text(&refused_text),
        Osc8HyperlinkText::Refuse
    );
}

#[test]
fn parse_reads_a_program_id_of_the_exact_limit_and_refuses_one_byte_more() {
    let mut accepted_text = b"id=".to_vec();
    accepted_text.extend(build_printable_ascii_bytes(
        MAX_HYPERLINK_PROGRAM_ID_BYTE_COUNT,
    ));
    accepted_text.extend(b";https://example.com");
    assert_eq!(
        parse_osc8_hyperlink_text(&accepted_text),
        Osc8HyperlinkText::Open {
            program_link_id: Some(&"a".repeat(MAX_HYPERLINK_PROGRAM_ID_BYTE_COUNT)),
            uri: "https://example.com",
        }
    );

    let mut refused_text = b"id=".to_vec();
    refused_text.extend(build_printable_ascii_bytes(
        MAX_HYPERLINK_PROGRAM_ID_BYTE_COUNT + 1,
    ));
    refused_text.extend(b";https://example.com");
    assert_eq!(
        parse_osc8_hyperlink_text(&refused_text),
        Osc8HyperlinkText::Refuse
    );
}

#[test]
fn parse_refuses_a_byte_outside_the_printable_range() {
    for refused_byte in [0x09u8, 0x1b, 0x7f, 0x80, 0xff] {
        let mut refused_text = b";https://example.com/".to_vec();
        refused_text.push(refused_byte);
        assert_eq!(
            parse_osc8_hyperlink_text(&refused_text),
            Osc8HyperlinkText::Refuse,
            "uri byte {refused_byte}"
        );

        let mut refused_params_text = b"id=a".to_vec();
        refused_params_text.push(refused_byte);
        refused_params_text.extend(b";https://example.com");
        assert_eq!(
            parse_osc8_hyperlink_text(&refused_params_text),
            Osc8HyperlinkText::Refuse,
            "params byte {refused_byte}"
        );
    }
}

#[test]
fn parse_refuses_a_text_the_reader_may_have_cut() {
    // A text one byte below the reader's capacity opens, however long its
    // params field is.
    let mut largest_open_text = build_printable_ascii_bytes(OSC_BUFFER_BYTE_CAPACITY - 3);
    largest_open_text.extend(b";x");
    assert_eq!(largest_open_text.len(), OSC_BUFFER_BYTE_CAPACITY - 1);
    assert_eq!(
        parse_osc8_hyperlink_text(&largest_open_text),
        Osc8HyperlinkText::Open {
            program_link_id: None,
            uri: "x",
        }
    );

    // A text at the reader's capacity opens no link.
    let mut refused_text = build_printable_ascii_bytes(OSC_BUFFER_BYTE_CAPACITY - 2);
    refused_text.extend(b";x");
    assert_eq!(refused_text.len(), OSC_BUFFER_BYTE_CAPACITY);
    assert_eq!(
        parse_osc8_hyperlink_text(&refused_text),
        Osc8HyperlinkText::Refuse
    );
}

#[test]
fn new_table_holds_every_id_free_and_starts_at_link_number_one() {
    let hyperlink_table = HyperlinkTable::new();
    assert_eq!(
        hyperlink_table.get_free_id_count(),
        usize::from(MAX_HYPERLINK_ENTRY_COUNT)
    );
    assert_eq!(
        hyperlink_table.list_ids_by_ascending_link_number(),
        Vec::new()
    );
    assert_eq!(hyperlink_table.next_link_number, 1);
    // An empty table allocates nothing: no free id is held, and every id is
    // still unused.
    assert_eq!(hyperlink_table.released_hyperlink_ids, BTreeSet::new());
    assert_eq!(hyperlink_table.next_unused_hyperlink_number, 1);
}

#[test]
fn open_with_the_same_id_and_uri_joins_one_entry() {
    let mut hyperlink_table = HyperlinkTable::new();
    let first_hyperlink_id = hyperlink_table
        .insert_entry(Some("a"), "https://example.com")
        .expect("a new table holds a free id");
    assert_eq!(
        hyperlink_table.find_joined_id(Some("a"), "https://example.com"),
        Some(first_hyperlink_id)
    );
    assert_eq!(
        hyperlink_table.find_joined_id(Some("a"), "https://other.example"),
        None
    );
    assert_eq!(
        hyperlink_table.find_joined_id(None, "https://example.com"),
        None
    );
}

#[test]
fn open_with_no_id_makes_a_new_entry_every_time() {
    let mut hyperlink_table = HyperlinkTable::new();
    let first_hyperlink_id = hyperlink_table
        .insert_entry(None, "https://example.com")
        .expect("a new table holds a free id");
    let second_hyperlink_id = hyperlink_table
        .insert_entry(None, "https://example.com")
        .expect("a new table holds a free id");
    assert_ne!(first_hyperlink_id, second_hyperlink_id);
    assert_eq!(
        hyperlink_table.list_ids_by_ascending_link_number(),
        vec![first_hyperlink_id, second_hyperlink_id]
    );
}

#[test]
fn open_with_the_same_id_and_another_uri_makes_a_new_entry() {
    let mut hyperlink_table = HyperlinkTable::new();
    let first_hyperlink_id = hyperlink_table
        .insert_entry(Some("a"), "https://example.com")
        .expect("a new table holds a free id");
    let second_hyperlink_id = hyperlink_table
        .insert_entry(Some("a"), "https://other.example")
        .expect("a new table holds a free id");
    assert_ne!(first_hyperlink_id, second_hyperlink_id);
    assert_eq!(
        hyperlink_table.list_ids_by_ascending_link_number(),
        vec![first_hyperlink_id, second_hyperlink_id]
    );
}

#[test]
fn link_numbers_count_up_and_never_repeat() {
    let mut hyperlink_table = HyperlinkTable::new();
    let mut link_numbers = Vec::new();
    for open_index in 0..3u64 {
        let hyperlink_id = hyperlink_table
            .insert_entry(None, "https://example.com")
            .expect("a new table holds a free id");
        link_numbers.push(
            hyperlink_table
                .get_entry(hyperlink_id)
                .expect("an inserted entry is held")
                .link_number,
        );
        assert_eq!(open_index + 1, hyperlink_table.next_link_number - 1);
    }
    assert_eq!(link_numbers, vec![1, 2, 3]);

    // A removal does not step the next link number back.
    let removed_hyperlink_id = hyperlink_table
        .list_ids_by_ascending_link_number()
        .first()
        .copied()
        .expect("the table holds an entry");
    hyperlink_table
        .remove_entry(removed_hyperlink_id)
        .expect("the entry is held");
    let next_hyperlink_id = hyperlink_table
        .insert_entry(None, "https://example.com")
        .expect("the removal freed an id");
    assert_eq!(
        hyperlink_table
            .get_entry(next_hyperlink_id)
            .expect("an inserted entry is held")
            .link_number,
        4
    );
}

#[test]
fn remove_entry_frees_its_id_and_the_smallest_free_id_comes_next() {
    let mut hyperlink_table = HyperlinkTable::new();
    let first_hyperlink_id = hyperlink_table
        .insert_entry(None, "https://example.com")
        .expect("a new table holds a free id");
    assert_eq!(first_hyperlink_id.get_number(), 1);
    hyperlink_table
        .remove_entry(first_hyperlink_id)
        .expect("the entry is held");
    assert_eq!(
        hyperlink_table.get_free_id_count(),
        usize::from(MAX_HYPERLINK_ENTRY_COUNT)
    );
    let replaced_hyperlink_id = hyperlink_table
        .insert_entry(None, "https://other.example")
        .expect("the removal freed the id");
    assert_eq!(replaced_hyperlink_id.get_number(), 1);
}

#[test]
fn a_table_holds_at_most_4096_entries() {
    let mut hyperlink_table = HyperlinkTable::new();
    for open_index in 1..=usize::from(MAX_HYPERLINK_ENTRY_COUNT) {
        assert!(
            hyperlink_table
                .insert_entry(None, "https://example.com")
                .is_some(),
            "open {open_index}"
        );
    }
    assert_eq!(
        hyperlink_table.list_ids_by_ascending_link_number(),
        (1..=MAX_HYPERLINK_ENTRY_COUNT)
            .filter_map(HyperlinkId::from_number)
            .collect::<Vec<HyperlinkId>>()
    );
    assert_eq!(hyperlink_table.get_free_id_count(), 0);
    assert_eq!(
        hyperlink_table.insert_entry(None, "https://example.com"),
        None
    );
}

#[test]
fn ids_are_handed_out_smallest_first() {
    let mut hyperlink_table = HyperlinkTable::new();
    let hyperlink_ids: Vec<u16> = (0..3)
        .map(|_| {
            hyperlink_table
                .insert_entry(None, "https://example.com")
                .expect("a new table holds a free id")
                .get_number()
        })
        .collect();
    assert_eq!(hyperlink_ids, vec![1, 2, 3]);
}

#[test]
fn list_ids_by_ascending_link_number_orders_the_entries() {
    let mut hyperlink_table = HyperlinkTable::new();
    let first_hyperlink_id = hyperlink_table
        .insert_entry(None, "https://a.example")
        .expect("a new table holds a free id");
    let second_hyperlink_id = hyperlink_table
        .insert_entry(None, "https://b.example")
        .expect("a new table holds a free id");
    assert_eq!(
        hyperlink_table.list_ids_by_ascending_link_number(),
        vec![first_hyperlink_id, second_hyperlink_id]
    );
}

#[test]
fn clear_entries_frees_every_id_and_keeps_the_next_link_number() {
    let mut hyperlink_table = HyperlinkTable::new();
    hyperlink_table
        .insert_entry(None, "https://example.com")
        .expect("a new table holds a free id");
    hyperlink_table.clear_entries();
    assert_eq!(
        hyperlink_table.list_ids_by_ascending_link_number(),
        Vec::new()
    );
    assert_eq!(
        hyperlink_table.get_free_id_count(),
        usize::from(MAX_HYPERLINK_ENTRY_COUNT)
    );
    assert_eq!(hyperlink_table.next_link_number, 2);
}

/// One stored table with two entries, one holding a program id.
fn build_stored_table_value() -> serde_json::Value {
    let mut hyperlink_table = HyperlinkTable::new();
    hyperlink_table
        .insert_entry(Some("a"), "https://example.com")
        .expect("a new table holds a free id");
    hyperlink_table
        .insert_entry(None, "https://other.example")
        .expect("a new table holds a free id");
    serde_json::to_value(hyperlink_table).expect("a link table serializes")
}

/// Read the first stored entry, which is the smallest hyperlink id.
fn get_first_stored_entry(stored_table_value: &serde_json::Value) -> serde_json::Value {
    stored_table_value["entries"][0].clone()
}

#[test]
fn stored_table_round_trips() {
    let stored_table_value = build_stored_table_value();
    let restored_hyperlink_table: HyperlinkTable =
        serde_json::from_value(stored_table_value.clone()).expect("a stored table reads back");
    let mut hyperlink_table = HyperlinkTable::new();
    let first_hyperlink_id = hyperlink_table
        .insert_entry(Some("a"), "https://example.com")
        .expect("a new table holds a free id");
    hyperlink_table
        .insert_entry(None, "https://other.example")
        .expect("a new table holds a free id");
    assert_eq!(restored_hyperlink_table, hyperlink_table);
    assert_eq!(
        restored_hyperlink_table.get_free_id_count(),
        usize::from(MAX_HYPERLINK_ENTRY_COUNT) - 2
    );
    assert_eq!(
        restored_hyperlink_table.find_joined_id(Some("a"), "https://example.com"),
        Some(first_hyperlink_id)
    );
    assert_eq!(
        restored_hyperlink_table.next_link_number,
        hyperlink_table.next_link_number
    );
}

#[test]
fn stored_table_writes_the_entries_sorted_by_id() {
    let mut hyperlink_table = HyperlinkTable::new();
    for uri in [
        "https://a.example",
        "https://b.example",
        "https://c.example",
    ] {
        hyperlink_table
            .insert_entry(None, uri)
            .expect("a new table holds a free id");
    }
    let stored_table_value =
        serde_json::to_value(hyperlink_table).expect("a link table serializes");
    let stored_ids: Vec<u64> = stored_table_value["entries"]
        .as_array()
        .expect("the entries are a list")
        .iter()
        .map(|stored_entry| {
            stored_entry["hyperlink_id"]
                .as_u64()
                .expect("a hyperlink id is a number")
        })
        .collect();
    assert_eq!(stored_ids, vec![1, 2, 3]);
}

#[test]
fn stored_table_refuses_a_table_that_breaks_a_rule() {
    // One entry more than a pane holds.
    let mut too_many_entries_value = build_stored_table_value();
    let first_stored_entry = get_first_stored_entry(&too_many_entries_value);
    let stored_entries = too_many_entries_value["entries"]
        .as_array_mut()
        .expect("the entries are a list");
    stored_entries.clear();
    for entry_index in 0..=u64::from(MAX_HYPERLINK_ENTRY_COUNT) {
        let mut stored_entry = first_stored_entry.clone();
        stored_entry["hyperlink_id"] = serde_json::json!(entry_index % 4096 + 1);
        stored_entry["link_number"] = serde_json::json!(entry_index + 1);
        stored_entries.push(stored_entry);
    }
    too_many_entries_value["next_link_number"] =
        serde_json::json!(u64::from(MAX_HYPERLINK_ENTRY_COUNT) + 2);
    assert_eq!(
        serde_json::from_value::<HyperlinkTable>(too_many_entries_value)
            .expect_err("a table of 4097 entries is refused")
            .to_string(),
        StoredHyperlinkTableError::TooManyEntries {
            entry_count: usize::from(MAX_HYPERLINK_ENTRY_COUNT) + 1
        }
        .to_string()
    );

    // A repeated id.
    let mut repeated_id_value = build_stored_table_value();
    repeated_id_value["entries"][1]["hyperlink_id"] = serde_json::json!(1);
    assert_eq!(
        serde_json::from_value::<HyperlinkTable>(repeated_id_value)
            .expect_err("a repeated id is refused")
            .to_string(),
        StoredHyperlinkTableError::RepeatedHyperlinkId {
            hyperlink_id: HyperlinkId::from_number(1).expect("1 is an id")
        }
        .to_string()
    );

    // An id of 0 and an id above 4096.
    for refused_id in [0u16, MAX_HYPERLINK_ENTRY_COUNT + 1] {
        let mut refused_id_value = build_stored_table_value();
        refused_id_value["entries"][0]["hyperlink_id"] = serde_json::json!(refused_id);
        assert_eq!(
            serde_json::from_value::<HyperlinkTable>(refused_id_value)
                .expect_err("an out-of-range id is refused")
                .to_string(),
            format!("hyperlink id {refused_id} is outside the 1 to 4096 range")
        );
    }

    // A repeated link number.
    let mut repeated_link_number_value = build_stored_table_value();
    repeated_link_number_value["entries"][1]["link_number"] = serde_json::json!(1);
    assert_eq!(
        serde_json::from_value::<HyperlinkTable>(repeated_link_number_value)
            .expect_err("a repeated link number is refused")
            .to_string(),
        StoredHyperlinkTableError::RepeatedLinkNumber { link_number: 1 }.to_string()
    );

    // A link number at or above the next link number.
    let mut link_number_past_next_value = build_stored_table_value();
    link_number_past_next_value["entries"][0]["link_number"] = serde_json::json!(3);
    assert_eq!(
        serde_json::from_value::<HyperlinkTable>(link_number_past_next_value)
            .expect_err("a link number at the next link number is refused")
            .to_string(),
        StoredHyperlinkTableError::LinkNumberPastNext {
            link_number: 3,
            next_link_number: 3
        }
        .to_string()
    );

    // A link number of 0, and a next link number of 0.
    let mut zero_link_number_value = build_stored_table_value();
    zero_link_number_value["entries"][0]["link_number"] = serde_json::json!(0);
    assert_eq!(
        serde_json::from_value::<HyperlinkTable>(zero_link_number_value)
            .expect_err("a link number of 0 is refused")
            .to_string(),
        StoredHyperlinkTableError::ZeroLinkNumber.to_string()
    );
    let mut zero_next_link_number_value = build_stored_table_value();
    zero_next_link_number_value["next_link_number"] = serde_json::json!(0);
    assert_eq!(
        serde_json::from_value::<HyperlinkTable>(zero_next_link_number_value)
            .expect_err("a next link number of 0 is refused")
            .to_string(),
        StoredHyperlinkTableError::ZeroNextLinkNumber.to_string()
    );

    // A URI and a program id that break the parse rules.
    for refused_uri in [
        String::new(),
        "a".repeat(MAX_HYPERLINK_URI_BYTE_COUNT + 1),
        "a\u{7f}".to_string(),
    ] {
        let mut refused_uri_value = build_stored_table_value();
        refused_uri_value["entries"][0]["uri"] = serde_json::json!(refused_uri);
        assert_eq!(
            serde_json::from_value::<HyperlinkTable>(refused_uri_value)
                .expect_err("a refused URI is refused")
                .to_string(),
            StoredHyperlinkTableError::InvalidUri.to_string()
        );
    }
    for refused_program_link_id in [
        String::new(),
        "a".repeat(MAX_HYPERLINK_PROGRAM_ID_BYTE_COUNT + 1),
        "a\u{7f}".to_string(),
    ] {
        let mut refused_program_link_id_value = build_stored_table_value();
        refused_program_link_id_value["entries"][0]["program_link_id"] =
            serde_json::json!(refused_program_link_id);
        assert_eq!(
            serde_json::from_value::<HyperlinkTable>(refused_program_link_id_value)
                .expect_err("a refused program id is refused")
                .to_string(),
            StoredHyperlinkTableError::InvalidProgramLinkId.to_string()
        );
    }

    // Two entries that name one program id and URI pair.
    let mut repeated_program_link_value = build_stored_table_value();
    repeated_program_link_value["entries"][1]["uri"] =
        repeated_program_link_value["entries"][0]["uri"].clone();
    repeated_program_link_value["entries"][1]["program_link_id"] =
        repeated_program_link_value["entries"][0]["program_link_id"].clone();
    assert_eq!(
        serde_json::from_value::<HyperlinkTable>(repeated_program_link_value)
            .expect_err("a repeated program link is refused")
            .to_string(),
        StoredHyperlinkTableError::RepeatedProgramLink.to_string()
    );
}

#[test]
fn an_empty_table_writes_and_reads_as_the_format_seven_patch_writes_it() {
    // The resume migration adds this JSON to a pane state of format 6. A table
    // that reads it holds no entry and starts at link number 1.
    let empty_table_json = serde_json::json!({"entries": [], "next_link_number": 1});
    let restored_hyperlink_table: HyperlinkTable =
        serde_json::from_value(empty_table_json).expect("the empty table reads");
    assert_eq!(restored_hyperlink_table, HyperlinkTable::new());
}

#[test]
fn remove_unreferenced_entries_keeps_the_named_entries() {
    let mut hyperlink_table = HyperlinkTable::new();
    let named_hyperlink_id = hyperlink_table
        .insert_entry(None, "https://a.example")
        .expect("a new table holds a free id");
    hyperlink_table
        .insert_entry(None, "https://b.example")
        .expect("a new table holds a free id");
    let named_hyperlink_ids = std::collections::HashSet::from([named_hyperlink_id]);
    hyperlink_table.remove_unreferenced_entries(&named_hyperlink_ids);
    assert_eq!(
        hyperlink_table.list_ids_by_ascending_link_number(),
        vec![named_hyperlink_id]
    );
    assert_eq!(
        hyperlink_table
            .get_entry(named_hyperlink_id)
            .map(|hyperlink_entry| hyperlink_entry.uri.to_string()),
        Some(String::from("https://a.example"))
    );
}
