//! Tests for the file transfer wire: the id and digest text, the entry-list
//! and path rules, the received-name rules on each receiver family, the
//! chunk frame head, read back from every payload, and the stop of a
//! transfer flow and the connection it registered.

use proptest::prelude::*;
use sha2::Digest;

use super::*;

/// A file entry at `relative_path` holding `byte_count` bytes.
fn build_file_entry(relative_path: &str, byte_count: u64) -> TransferEntry {
    TransferEntry {
        relative_path: relative_path.to_string(),
        entry_kind: TransferEntryKind::File,
        byte_count,
        is_owner_executable: false,
        modified_unix_ms: None,
    }
}

/// A folder entry at `relative_path`.
fn build_folder_entry(relative_path: &str) -> TransferEntry {
    TransferEntry {
        relative_path: relative_path.to_string(),
        entry_kind: TransferEntryKind::Folder,
        byte_count: 0,
        is_owner_executable: false,
        modified_unix_ms: None,
    }
}

#[test]
fn a_transfer_id_encodes_as_64_lowercase_hex_and_reads_back() {
    let mut id_bytes = [0u8; 32];
    id_bytes[0] = 0x3f;
    id_bytes[1] = 0x9a;
    id_bytes[2] = 0x0c;
    id_bytes[3] = 0x1d;
    id_bytes[31] = 0xff;
    let transfer_id = TransferId::from_bytes(id_bytes);
    let expected_hex = format!("3f9a0c1d{}ff", "00".repeat(27));

    assert_eq!(
        serde_json::to_value(transfer_id).expect("the id encodes"),
        serde_json::json!(expected_hex)
    );
    assert_eq!(
        serde_json::from_value::<TransferId>(serde_json::json!(expected_hex))
            .expect("the id reads back"),
        transfer_id
    );
    assert_eq!(transfer_id.format_short_hex(), "3f9a0c1d");
}

#[test]
fn a_transfer_id_that_is_not_64_lowercase_hex_is_refused() {
    for refused_text in [
        "A".repeat(64),
        "a".repeat(63),
        "a".repeat(65),
        format!("{}g", "a".repeat(63)),
        String::new(),
    ] {
        let decode_error = serde_json::from_value::<TransferId>(serde_json::json!(refused_text))
            .expect_err("the text is refused");
        assert_eq!(
            decode_error.to_string(),
            "a transfer id is 64 lowercase hex characters"
        );
    }
}

#[test]
fn two_generated_transfer_ids_differ() {
    assert_ne!(
        TransferId::generate().expect("the random source answers"),
        TransferId::generate().expect("the random source answers")
    );
}

#[test]
fn a_digest_of_abc_is_the_sha256_test_vector() {
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"abc");

    let sha256 = Sha256Digest::from_hasher(hasher);

    assert_eq!(
        sha256.to_string(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        serde_json::from_value::<Sha256Digest>(serde_json::json!(sha256.to_string()))
            .expect("the digest reads back"),
        sha256
    );
}

#[test]
fn a_digest_in_uppercase_hex_is_refused() {
    let decode_error = serde_json::from_value::<Sha256Digest>(serde_json::json!("AB".repeat(32)))
        .expect_err("uppercase is refused");

    assert_eq!(
        decode_error.to_string(),
        "a SHA-256 digest is 64 lowercase hex characters"
    );
}

#[test]
fn a_relative_path_splits_into_its_components() {
    assert_eq!(
        validate_relative_path("My Docs/notes/a.txt"),
        Ok(vec!["My Docs", "notes", "a.txt"])
    );
    assert_eq!(validate_relative_path("..a"), Ok(vec!["..a"]));
    assert_eq!(validate_relative_path("a\\b"), Ok(vec!["a\\b"]));
}

#[test]
fn each_relative_path_rule_refuses_its_path() {
    for (relative_path, path_error) in [
        (String::new(), RelativePathError::EmptyComponent),
        ("/etc/passwd".to_string(), RelativePathError::EmptyComponent),
        ("a/".to_string(), RelativePathError::EmptyComponent),
        ("a//b".to_string(), RelativePathError::EmptyComponent),
        (".".to_string(), RelativePathError::DotComponent),
        ("a/../../b".to_string(), RelativePathError::DotComponent),
        ("a\0b".to_string(), RelativePathError::NulCharacter),
        ("a".repeat(4097), RelativePathError::TooLong),
        (
            vec!["a"; 65].join("/"),
            RelativePathError::TooManyComponents,
        ),
    ] {
        assert_eq!(
            validate_relative_path(&relative_path),
            Err(path_error),
            "{relative_path:?}"
        );
    }
    assert_eq!(
        validate_relative_path(&"a".repeat(4096)).map(|path_components| path_components.len()),
        Ok(1)
    );
    assert_eq!(
        validate_relative_path(&vec!["a"; 64].join("/"))
            .map(|path_components| path_components.len()),
        Ok(64)
    );
}

#[test]
fn an_entry_list_with_folders_before_their_files_gives_its_total() {
    let transfer_entries = vec![
        build_folder_entry("My Docs"),
        build_file_entry("My Docs/a.txt", 10),
        build_folder_entry("My Docs/notes"),
        build_file_entry("My Docs/notes/b.txt", 5),
        build_file_entry("shot.png", 7),
    ];

    assert_eq!(validate_transfer_entries(&transfer_entries), Ok(22));
}

#[test]
fn each_entry_list_rule_refuses_its_list() {
    let too_many_entries: Vec<TransferEntry> = (0..=MAX_TRANSFER_ENTRY_COUNT)
        .map(|entry_index| build_file_entry(&format!("f{entry_index}"), 0))
        .collect();
    for (transfer_entries, entry_error) in [
        (Vec::new(), TransferEntryError::NoEntries),
        (
            too_many_entries,
            TransferEntryError::TooManyEntries {
                entry_count: MAX_TRANSFER_ENTRY_COUNT + 1,
            },
        ),
        (
            vec![build_file_entry("../x", 1)],
            TransferEntryError::InvalidPath {
                entry_index: 0,
                path_error: RelativePathError::DotComponent,
            },
        ),
        (
            vec![build_file_entry("a", 1), build_file_entry("a", 2)],
            TransferEntryError::DuplicatePath {
                first_entry_index: 0,
                second_entry_index: 1,
            },
        ),
        (
            vec![TransferEntry {
                byte_count: 3,
                ..build_folder_entry("a")
            }],
            TransferEntryError::FolderWithBytes {
                entry_index: 0,
                byte_count: 3,
            },
        ),
        (
            vec![build_file_entry("a/b.txt", 1), build_folder_entry("a")],
            TransferEntryError::ParentNotListed { entry_index: 0 },
        ),
        (
            vec![build_file_entry("a", 1), build_file_entry("a/b.txt", 1)],
            TransferEntryError::ParentNotListed { entry_index: 1 },
        ),
        (
            vec![build_file_entry("a", u64::MAX), build_file_entry("b", 1)],
            TransferEntryError::TotalByteCountOverflow,
        ),
    ] {
        assert_eq!(
            validate_transfer_entries(&transfer_entries),
            Err(entry_error)
        );
    }
}

#[test]
fn a_received_name_has_every_control_character_replaced_on_every_receiver() {
    for receiver_os_family in [OsFamily::Posix, OsFamily::Windows] {
        assert_eq!(
            sanitize_received_name("a\u{1b}[201~b", receiver_os_family),
            "a_[201~b"
        );
        assert_eq!(
            sanitize_received_name("x\u{7f}\u{85}\u{202e}gpj.exe", receiver_os_family),
            "x___gpj.exe"
        );
        assert_eq!(
            sanitize_received_name("a\tb\nc", receiver_os_family),
            "a_b_c"
        );
    }
}

#[test]
fn a_received_name_keeps_the_characters_windows_refuses_on_a_posix_receiver() {
    assert_eq!(
        sanitize_received_name("a<b>c:d\"e\\f?g*h|i. ", OsFamily::Posix),
        "a<b>c:d\"e\\f?g*h|i. "
    );
    assert_eq!(sanitize_received_name("CON", OsFamily::Posix), "CON");
}

#[test]
fn a_received_name_follows_the_windows_rules_on_a_windows_receiver() {
    for (received_name, written_name) in [
        ("a<b>c:d\"e\\f?g*h|i", "a_b_c_d_e_f_g_h_i"),
        ("report?.txt", "report_.txt"),
        ("notes.", "notes_"),
        ("notes ", "notes_"),
        ("con", "_con"),
        ("CON.txt", "_CON.txt"),
        ("nul.tar.gz", "_nul.tar.gz"),
        ("COM1 .log", "_COM1 .log"),
        ("lpt\u{b9}", "_lpt\u{b9}"),
        ("console.txt", "console.txt"),
        ("COM10", "COM10"),
    ] {
        assert_eq!(
            sanitize_received_name(received_name, OsFamily::Windows),
            written_name,
            "{received_name:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_file_name_that_is_not_utf8_has_each_bad_byte_replaced() {
    use std::os::unix::ffi::OsStrExt;

    assert_eq!(
        convert_file_name_to_wire_text(std::ffi::OsStr::from_bytes(b"caf\xe9\xff.txt")),
        "caf__.txt"
    );
    assert_eq!(
        convert_file_name_to_wire_text(std::ffi::OsStr::from_bytes("日本.txt".as_bytes())),
        "日本.txt"
    );
}

#[test]
fn a_chunk_head_spells_kind_entry_offset_and_flag() {
    assert_eq!(
        build_transfer_chunk_frame_head(2, 0x10_0000, false),
        [3, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0x10, 0, 0, 0]
    );
    assert_eq!(
        build_transfer_chunk_frame_head(u32::MAX, u64::MAX, true),
        [3, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 1]
    );
}

#[test]
fn a_chunk_frame_reads_back_its_head_and_bytes() {
    let mut frame_payload = build_transfer_chunk_frame_head(7, 1024, true).to_vec();
    frame_payload.extend_from_slice(b"hello");

    let chunk_frame = decode_transfer_chunk_frame(frame_payload).expect("the chunk reads");

    assert_eq!(chunk_frame.get_entry_index(), 7);
    assert_eq!(chunk_frame.get_byte_offset(), 1024);
    assert!(chunk_frame.is_last_chunk());
    assert_eq!(chunk_frame.get_chunk_bytes(), b"hello");
}

#[test]
fn each_malformed_chunk_frame_is_refused_with_its_fault() {
    let mut flag_two_payload = build_transfer_chunk_frame_head(0, 0, false).to_vec();
    flag_two_payload[13] = 2;
    let mut image_kind_payload = build_transfer_chunk_frame_head(0, 0, false).to_vec();
    image_kind_payload[0] = 2;
    let mut oversize_payload = build_transfer_chunk_frame_head(0, 0, false).to_vec();
    oversize_payload.resize(
        TRANSFER_CHUNK_FRAME_HEAD_BYTE_COUNT + MAX_TRANSFER_CHUNK_BYTE_COUNT + 1,
        0,
    );
    for (frame_payload, decode_error) in [
        (Vec::new(), TransferChunkDecodeError::Truncated),
        (vec![3; 13], TransferChunkDecodeError::Truncated),
        (
            image_kind_payload,
            TransferChunkDecodeError::WrongFrameKind { frame_kind: 2 },
        ),
        (
            flag_two_payload,
            TransferChunkDecodeError::InvalidLastChunkFlag { last_chunk_flag: 2 },
        ),
        (
            oversize_payload,
            TransferChunkDecodeError::ChunkTooLarge {
                chunk_byte_count: MAX_TRANSFER_CHUNK_BYTE_COUNT + 1,
            },
        ),
    ] {
        assert_eq!(
            decode_transfer_chunk_frame(frame_payload),
            Err(decode_error)
        );
    }
}

#[test]
fn a_chunk_of_exactly_the_largest_size_reads() {
    let mut frame_payload = build_transfer_chunk_frame_head(0, 0, false).to_vec();
    frame_payload.resize(
        TRANSFER_CHUNK_FRAME_HEAD_BYTE_COUNT + MAX_TRANSFER_CHUNK_BYTE_COUNT,
        9,
    );

    let chunk_frame = decode_transfer_chunk_frame(frame_payload).expect("the chunk reads");

    assert_eq!(
        chunk_frame.get_chunk_bytes().len(),
        MAX_TRANSFER_CHUNK_BYTE_COUNT
    );
}

#[test]
fn a_transfer_client_frame_encodes_with_its_variant_name() {
    let client_frame = TransferSenderFrame::EntryDone {
        entry_index: 1,
        sha256: serde_json::from_value(serde_json::json!("ab".repeat(32))).expect("a digest"),
    };

    assert_eq!(
        serde_json::to_value(&client_frame).expect("the frame encodes"),
        serde_json::json!({"EntryDone": {"entry_index": 1, "sha256": "ab".repeat(32)}})
    );
}

#[test]
fn the_held_bytes_frames_encode_with_their_variant_names() {
    let held_prefixes_frame = TransferReceiverFrame::HeldPrefixes {
        held_prefixes: vec![HeldPrefix {
            entry_index: 2,
            held_byte_count: 1024,
            prefix_sha256: serde_json::from_value(serde_json::json!("03".repeat(32)))
                .expect("a digest"),
        }],
    };
    let accepted_frame = TransferSenderFrame::HeldBytesAccepted {
        held_byte_count_by_entry: vec![0, 0, 1024],
    };

    assert_eq!(
        serde_json::to_value(&held_prefixes_frame).expect("the frame encodes"),
        serde_json::json!({"HeldPrefixes": {"held_prefixes": [
            {"entry_index": 2, "held_byte_count": 1024, "prefix_sha256": "03".repeat(32)}
        ]}})
    );
    assert_eq!(
        serde_json::to_value(&accepted_frame).expect("the frame encodes"),
        serde_json::json!({"HeldBytesAccepted": {"held_byte_count_by_entry": [0, 0, 1024]}})
    );
}

proptest! {
    #[test]
    fn every_chunk_head_and_body_reads_back_unchanged(
        entry_index in any::<u32>(),
        byte_offset in any::<u64>(),
        is_last_chunk in any::<bool>(),
        chunk_bytes in proptest::collection::vec(any::<u8>(), 0..4096),
    ) {
        let mut frame_payload =
            build_transfer_chunk_frame_head(entry_index, byte_offset, is_last_chunk).to_vec();
        frame_payload.extend_from_slice(&chunk_bytes);

        let chunk_frame = decode_transfer_chunk_frame(frame_payload).expect("the chunk reads");

        prop_assert_eq!(chunk_frame.get_entry_index(), entry_index);
        prop_assert_eq!(chunk_frame.get_byte_offset(), byte_offset);
        prop_assert_eq!(chunk_frame.is_last_chunk(), is_last_chunk);
        prop_assert_eq!(chunk_frame.get_chunk_bytes(), chunk_bytes.as_slice());
    }

    #[test]
    fn any_payload_reads_as_a_chunk_or_a_fault_without_panicking(
        frame_payload in proptest::collection::vec(any::<u8>(), 0..64),
    ) {
        let _ = decode_transfer_chunk_frame(frame_payload);
    }

    #[test]
    fn a_received_name_never_holds_a_control_character_or_a_windows_refused_one(
        received_name in "\\PC{1,40}",
    ) {
        let windows_name = sanitize_received_name(&received_name, OsFamily::Windows);
        let posix_name = sanitize_received_name(&received_name, OsFamily::Posix);

        prop_assert!(!posix_name.chars().any(is_refused_character));
        prop_assert!(!windows_name.chars().any(|name_character| is_refused_character(name_character)
            || matches!(name_character, '<' | '>' | ':' | '"' | '/' | '\\' | '?' | '*' | '|')));
        prop_assert!(!windows_name.ends_with(['.', ' ']));
    }

    #[test]
    fn any_payload_that_reads_as_a_chunk_writes_back_to_the_same_bytes(
        frame_payload in proptest::collection::vec(any::<u8>(), 0..64),
    ) {
        if let Ok(chunk_frame) = decode_transfer_chunk_frame(frame_payload.clone()) {
            let mut written_payload = build_transfer_chunk_frame_head(
                chunk_frame.get_entry_index(),
                chunk_frame.get_byte_offset(),
                chunk_frame.is_last_chunk(),
            )
            .to_vec();
            written_payload.extend_from_slice(chunk_frame.get_chunk_bytes());
            prop_assert_eq!(written_payload, frame_payload);
        }
    }

    #[test]
    fn an_accepted_relative_path_holds_no_empty_dot_or_nul_component(
        relative_path in "[a./\\\\\\x00]{0,12}|\\PC{0,40}",
    ) {
        if let Ok(path_components) = validate_relative_path(&relative_path) {
            prop_assert_eq!(path_components.join("/"), relative_path.clone());
            for path_component in path_components {
                prop_assert!(!path_component.is_empty());
                prop_assert!(path_component != "." && path_component != "..");
                prop_assert!(!path_component.contains('\0'));
                prop_assert!(!path_component.contains('/'));
            }
        }
    }

    #[test]
    fn only_64_lowercase_hex_characters_read_as_a_transfer_id(
        hex_text in "[0-9a-fA-F]{60,68}|\\PC{0,70}",
    ) {
        let is_transfer_id_text = hex_text.len() == 64
            && hex_text.bytes().all(|hex_byte| matches!(hex_byte, b'0'..=b'9' | b'a'..=b'f'));
        match TransferId::parse_hex(&hex_text) {
            Some(transfer_id) => {
                prop_assert!(is_transfer_id_text);
                prop_assert_eq!(transfer_id.to_string(), hex_text);
            }
            None => prop_assert!(!is_transfer_id_text),
        }
    }

    #[test]
    fn any_bytes_read_as_a_transfer_frame_or_an_error_without_panicking(
        frame_bytes in proptest::collection::vec(any::<u8>(), 0..256),
    ) {
        let _ = serde_json::from_slice::<TransferSenderFrame>(&frame_bytes);
        let _ = serde_json::from_slice::<TransferReceiverFrame>(&frame_bytes);
        let _ = serde_json::from_slice::<DownloadOfferUpdate>(&frame_bytes);
        let _ = serde_json::from_slice::<TransferFailure>(&frame_bytes);
    }

    #[test]
    fn any_entry_list_is_accepted_or_refused_without_panicking(
        relative_paths in proptest::collection::vec("[a./]{0,6}", 0..8),
    ) {
        let transfer_entries: Vec<TransferEntry> = relative_paths
            .iter()
            .map(|relative_path| build_file_entry(relative_path, 1))
            .collect();

        let _ = validate_transfer_entries(&transfer_entries);
    }
}

#[test]
fn transfer_id_parse_hex_reads_64_lowercase_hex_characters_and_nothing_else() {
    let transfer_id = TransferId::from_bytes([0xab; 32]);
    assert_eq!(TransferId::parse_hex(&"ab".repeat(32)), Some(transfer_id));
    assert_eq!(TransferId::parse_hex(&"AB".repeat(32)), None);
    assert_eq!(TransferId::parse_hex(&"ab".repeat(31)), None);
    assert_eq!(TransferId::parse_hex(&format!("{}g", "a".repeat(63))), None);
}

#[test]
fn pick_free_name_adds_the_first_free_number_before_the_extension() {
    let taken_names: HashSet<String> = ["a.png", ".bashrc", "makefile", "makefile (2)"]
        .into_iter()
        .map(str::to_string)
        .collect();

    assert_eq!(pick_free_name("b.png", &taken_names), "b.png");
    assert_eq!(pick_free_name("a.png", &taken_names), "a (2).png");
    assert_eq!(pick_free_name(".bashrc", &taken_names), ".bashrc (2)");
    assert_eq!(pick_free_name("Makefile", &taken_names), "Makefile (3)");
}

#[test]
fn format_copy_name_keeps_the_first_copy_and_numbers_the_next_from_two() {
    assert_eq!(format_copy_name("report.pdf", 1), "report.pdf");
    assert_eq!(format_copy_name("report.pdf", 2), "report (2).pdf");
    assert_eq!(format_copy_name("archive.tar.gz", 2), "archive.tar (2).gz");
    assert_eq!(format_copy_name(".bashrc", 2), ".bashrc (2)");
    assert_eq!(format_copy_name("photos", 3), "photos (3)");
}

#[test]
fn format_marked_name_keeps_every_name_within_255_bytes() {
    for (wanted_name, mark_text, expected_name) in [
        (
            "report.pdf".to_string(),
            "laptop",
            "report (laptop).pdf".to_string(),
        ),
        (".env".to_string(), "laptop", ".env (laptop)".to_string()),
        (
            format!("{}.txt", "a".repeat(242)),
            "laptop",
            format!("{} (laptop).txt", "a".repeat(242)),
        ),
        (
            format!("{}.txt", "a".repeat(246)),
            "laptop",
            format!("{} (laptop).txt", "a".repeat(242)),
        ),
        (
            "a".repeat(255),
            "laptop 12",
            format!("{} (laptop 12)", "a".repeat(243)),
        ),
        // `é` has 2 bytes, and 242 bytes hold 121 of them.
        (
            format!("{}.txt", "é".repeat(125)),
            "laptop",
            format!("{} (laptop).txt", "é".repeat(121)),
        ),
        (
            format!("b{}.txt", "é".repeat(125)),
            "laptop",
            format!("b{} (laptop).txt", "é".repeat(120)),
        ),
        // The extension leaves no byte for the stem.
        (
            format!("a.{}", "b".repeat(253)),
            "laptop",
            format!("a.{} (laptop)", "b".repeat(244)),
        ),
    ] {
        let marked_name = format_marked_name(&wanted_name, mark_text);
        assert_eq!(marked_name, expected_name);
        assert!(marked_name.len() <= 255, "{}", marked_name.len());
    }
    assert_eq!(
        format_copy_name(&format!("{}.txt", "a".repeat(251)), 2),
        format!("{} (2).txt", "a".repeat(247))
    );
}

/// A connected pair of TCP sockets on the loopback address: the dialing end
/// and the accepted end.
fn connect_loopback_socket_pair() -> (std::net::TcpStream, std::net::TcpStream) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
    let dialing_socket =
        std::net::TcpStream::connect(listener.local_addr().expect("read the bound address"))
            .expect("dial the loopback port");
    let (accepted_socket, _) = listener.accept().expect("accept the dial");
    (dialing_socket, accepted_socket)
}

#[test]
fn a_stop_ends_a_read_that_waits_on_the_registered_socket() {
    let (dialing_socket, mut accepted_socket) = connect_loopback_socket_pair();
    let transfer_stop = std::sync::Arc::new(TransferStop::default());
    transfer_stop.register_attempt_socket(dialing_socket.try_clone().expect("clone the socket"));
    let mut waiting_socket = dialing_socket;
    waiting_socket
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .expect("bound the read");
    let waiting_thread = std::thread::spawn(move || {
        let mut read_buffer = [0u8; 1];
        std::io::Read::read(&mut waiting_socket, &mut read_buffer)
    });

    transfer_stop.stop();

    let read_result = waiting_thread.join().expect("the waiting thread ends");
    assert!(
        !matches!(&read_result, Err(read_error) if matches!(read_error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)),
        "{read_result:?}"
    );
    assert!(transfer_stop.get_stop_flag().load(Ordering::SeqCst));
    let mut peer_buffer = [0u8; 1];
    accepted_socket
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .expect("bound the read");
    assert_eq!(
        std::io::Read::read(&mut accepted_socket, &mut peer_buffer).expect("read the end"),
        0
    );
}

#[test]
fn a_socket_registered_after_a_stop_is_shut_down_at_once() {
    let (dialing_socket, mut accepted_socket) = connect_loopback_socket_pair();
    let transfer_stop = TransferStop::default();
    transfer_stop.stop();

    transfer_stop.register_attempt_socket(dialing_socket.try_clone().expect("clone the socket"));

    accepted_socket
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .expect("bound the read");
    let mut peer_buffer = [0u8; 1];
    assert_eq!(
        std::io::Read::read(&mut accepted_socket, &mut peer_buffer).expect("read the end"),
        0
    );
    drop(dialing_socket);
}

#[test]
fn ending_the_attempt_connection_shuts_the_registered_socket_and_leaves_the_stop_flag_unset() {
    let (dialing_socket, mut accepted_socket) = connect_loopback_socket_pair();
    let transfer_stop = TransferStop::default();
    transfer_stop.register_attempt_socket(dialing_socket.try_clone().expect("clone the socket"));

    transfer_stop.end_attempt_connection();

    accepted_socket
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .expect("bound the read");
    let mut peer_buffer = [0u8; 1];
    assert_eq!(
        std::io::Read::read(&mut accepted_socket, &mut peer_buffer).expect("read the end"),
        0
    );
    assert!(!transfer_stop.get_stop_flag().load(Ordering::SeqCst));
    drop(dialing_socket);
}

#[test]
fn a_cleared_handle_lets_the_socket_close_with_the_attempt() {
    let (dialing_socket, mut accepted_socket) = connect_loopback_socket_pair();
    let transfer_stop = TransferStop::default();
    transfer_stop.register_attempt_socket(dialing_socket.try_clone().expect("clone the socket"));

    transfer_stop.clear_attempt_connection();
    drop(dialing_socket);

    accepted_socket
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .expect("bound the read");
    let mut peer_buffer = [0u8; 1];
    assert_eq!(
        std::io::Read::read(&mut accepted_socket, &mut peer_buffer).expect("read the end"),
        0
    );
    assert!(!transfer_stop.get_stop_flag().load(Ordering::SeqCst));
}

/// Whether a read on `accepted_socket` meets the end of the stream, which the
/// shutdown of the other end gives, inside 10 seconds. A read that times out
/// gives `false`.
fn read_reaches_end_of_stream(
    accepted_socket: &mut std::net::TcpStream,
    read_timeout: std::time::Duration,
) -> bool {
    accepted_socket
        .set_read_timeout(Some(read_timeout))
        .expect("bound the read");
    let mut peer_buffer = [0u8; 1];
    matches!(
        std::io::Read::read(accepted_socket, &mut peer_buffer),
        Ok(0)
    )
}

#[test]
fn keeping_the_connection_after_a_stop_is_refused_and_the_stop_has_ended_it() {
    let (dialing_socket, mut accepted_socket) = connect_loopback_socket_pair();
    let transfer_stop = TransferStop::default();
    transfer_stop.register_attempt_socket(dialing_socket.try_clone().expect("clone the socket"));
    transfer_stop.stop();

    assert!(!transfer_stop.keep_attempt_connection_unless_stopped());

    assert!(read_reaches_end_of_stream(
        &mut accepted_socket,
        std::time::Duration::from_secs(10)
    ));
    drop(dialing_socket);
}

#[test]
fn a_kept_connection_stays_open_at_a_stop_and_ends_when_the_keep_is_cleared() {
    let (dialing_socket, mut accepted_socket) = connect_loopback_socket_pair();
    let transfer_stop = TransferStop::default();
    transfer_stop.register_attempt_socket(dialing_socket.try_clone().expect("clone the socket"));

    assert!(transfer_stop.keep_attempt_connection_unless_stopped());
    transfer_stop.stop();

    assert!(transfer_stop.get_stop_flag().load(Ordering::SeqCst));
    assert!(!read_reaches_end_of_stream(
        &mut accepted_socket,
        std::time::Duration::from_millis(200)
    ));

    transfer_stop.clear_attempt_connection_keep();

    assert!(read_reaches_end_of_stream(
        &mut accepted_socket,
        std::time::Duration::from_secs(10)
    ));
    drop(dialing_socket);
}

#[test]
fn a_keep_cleared_with_no_stop_leaves_the_connection_open_and_the_next_stop_ends_it() {
    let (dialing_socket, mut accepted_socket) = connect_loopback_socket_pair();
    let transfer_stop = TransferStop::default();
    transfer_stop.register_attempt_socket(dialing_socket.try_clone().expect("clone the socket"));
    assert!(transfer_stop.keep_attempt_connection_unless_stopped());

    transfer_stop.clear_attempt_connection_keep();

    assert!(!read_reaches_end_of_stream(
        &mut accepted_socket,
        std::time::Duration::from_millis(200)
    ));

    transfer_stop.stop();

    assert!(read_reaches_end_of_stream(
        &mut accepted_socket,
        std::time::Duration::from_secs(10)
    ));
    drop(dialing_socket);
}

/// A file entry at `relative_path` of `u64::MAX` bytes with the latest
/// modification time.
fn build_widest_file_entry(relative_path: String) -> TransferEntry {
    TransferEntry {
        relative_path,
        entry_kind: TransferEntryKind::File,
        byte_count: u64::MAX,
        is_owner_executable: true,
        modified_unix_ms: Some(i64::MIN),
    }
}

#[test]
fn an_entry_list_counts_one_byte_plus_each_entry_and_its_separator() {
    let first_entry = TransferEntry {
        relative_path: "a".to_string(),
        entry_kind: TransferEntryKind::File,
        byte_count: 1,
        is_owner_executable: false,
        modified_unix_ms: None,
    };
    let second_entry = build_widest_file_entry("b \"quoted\" name".to_string());

    assert_eq!(compute_transfer_entry_byte_count(&first_entry), 108);
    assert_eq!(
        1 + compute_transfer_entry_byte_count(&first_entry)
            + 1
            + compute_transfer_entry_byte_count(&second_entry)
            + 1,
        serde_json::to_vec(&vec![first_entry, second_entry])
            .expect("the list encodes")
            .len()
    );
}

#[test]
fn the_widest_list_inside_the_budget_and_every_held_prefix_each_fit_one_frame() {
    let entry_overhead_byte_count =
        compute_transfer_entry_byte_count(&build_widest_file_entry(String::new()));
    let path_byte_count = (MAX_TRANSFER_LIST_BYTE_COUNT - 1) / MAX_TRANSFER_ENTRY_COUNT
        - 1
        - entry_overhead_byte_count;
    let transfer_entries: Vec<TransferEntry> = (0..MAX_TRANSFER_ENTRY_COUNT)
        .map(|_| build_widest_file_entry("x".repeat(path_byte_count)))
        .collect();
    let list_byte_count: usize = 1 + transfer_entries
        .iter()
        .map(|transfer_entry| compute_transfer_entry_byte_count(transfer_entry) + 1)
        .sum::<usize>();
    let download_opened = crate::protocol::IpcResponse {
        request_id: Some(u64::MAX),
        answer_result: crate::protocol::IpcResult::DownloadOpened {
            transfer_entries: transfer_entries.clone(),
            held_byte_count_by_entry: vec![u64::MAX; MAX_TRANSFER_ENTRY_COUNT],
        },
    };
    let open_upload = crate::protocol::IpcRequest {
        request_id: u64::MAX,
        request_kind: crate::protocol::IpcRequestKind::OpenUpload {
            upload_id: TransferId::from_bytes([0xff; 32]),
            transfer_entries,
            total_byte_count: u64::MAX,
            link_timeout_ms: Some(u32::MAX),
        },
    };
    let held_prefixes = TransferReceiverFrame::HeldPrefixes {
        held_prefixes: (0..MAX_TRANSFER_ENTRY_COUNT)
            .map(|_| HeldPrefix {
                entry_index: u32::MAX,
                held_byte_count: u64::MAX,
                prefix_sha256: serde_json::from_value(serde_json::json!("ff".repeat(32)))
                    .expect("a digest"),
            })
            .collect(),
    };

    assert_eq!(MAX_TRANSFER_LIST_BYTE_COUNT, 15_396_864);
    assert!(list_byte_count <= MAX_TRANSFER_LIST_BYTE_COUNT);
    assert!(list_byte_count > MAX_TRANSFER_LIST_BYTE_COUNT - MAX_TRANSFER_ENTRY_COUNT);
    for frame_json_byte_count in [
        serde_json::to_vec(&download_opened)
            .expect("the answer encodes")
            .len(),
        serde_json::to_vec(&open_upload)
            .expect("the request encodes")
            .len(),
        serde_json::to_vec(&held_prefixes)
            .expect("the frame encodes")
            .len(),
    ] {
        assert!(
            frame_json_byte_count <= MAX_FRAME_BYTE_COUNT as usize,
            "{frame_json_byte_count}"
        );
    }
}
