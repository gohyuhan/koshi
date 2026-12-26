//! Tests for the invite code: the exact text of one code, the text a person can
//! paste, every text that is refused, and the rules a written code keeps.

use proptest::prelude::*;

use super::*;

/// The code of [`build_test_invite_code`], computed from the byte table in the
/// module documentation.
const TEST_INVITE_CODE_TEXT: &str = "koshi-invite/1:q6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6vNzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3Nzc3NzR3mBGRlc2sDBMAAAhQGIAENuAAAAAAAAAAAAAAAAQAKZGVzay5sb2NhbD-ncXM";

/// The code of the machine `desk` at `192.0.2.20`, `2001:db8::1` and
/// `desk.local`, port 7654.
fn build_test_invite_code() -> InviteCode {
    InviteCode {
        certificate_fingerprint: "ab".repeat(32),
        invite_secret: ConnectionToken::from_secret("cd".repeat(32)),
        port: 7654,
        host_name: Some("desk".to_string()),
        invite_addresses: vec![
            build_ip_address("192.0.2.20"),
            build_ip_address("2001:db8::1"),
            InviteAddress::HostName("desk.local".to_string()),
        ],
    }
}

/// The address `address_text` names.
fn build_ip_address(address_text: &str) -> InviteAddress {
    InviteAddress::IpAddress(address_text.parse().expect("an address literal"))
}

/// The bytes of a payload before its checksum, up to the count of the
/// addresses: the fingerprint, the secret, `port`, and the host name `desk`.
fn build_payload_before_addresses(port: u16) -> Vec<u8> {
    let mut payload_bytes = vec![0xab; 32];
    payload_bytes.extend_from_slice(&[0xcd; 32]);
    payload_bytes.extend_from_slice(&port.to_be_bytes());
    payload_bytes.extend_from_slice(b"\x04desk");
    payload_bytes
}

/// The code text of `payload_bytes` with the right checksum after them.
fn build_code_text(payload_bytes: &[u8]) -> String {
    let mut checked_payload_bytes = payload_bytes.to_vec();
    checked_payload_bytes.extend_from_slice(&compute_checksum(payload_bytes));
    format!(
        "koshi-invite/1:{}",
        URL_SAFE_NO_PAD.encode(checked_payload_bytes)
    )
}

#[test]
fn a_code_is_written_as_this_exact_text_and_reads_back() {
    assert_eq!(
        build_test_invite_code().format_invite_code(),
        Ok(TEST_INVITE_CODE_TEXT.to_string())
    );
    assert_eq!(
        parse_invite_code(TEST_INVITE_CODE_TEXT),
        Ok(build_test_invite_code())
    );
}

#[test]
fn a_code_lists_each_address_with_the_port_and_names_the_machine() {
    let invite_code = build_test_invite_code();

    assert_eq!(
        invite_code.list_server_addresses(),
        ["192.0.2.20:7654", "[2001:db8::1]:7654", "desk.local:7654"]
    );
    assert_eq!(invite_code.get_server_name(), "desk");
    for (invite_address, expected_server_name) in [
        (build_ip_address("192.0.2.20"), "192.0.2.20"),
        (build_ip_address("2001:db8::1"), "2001:db8::1"),
        (
            InviteAddress::HostName("desk.local".to_string()),
            "desk.local",
        ),
    ] {
        let unnamed_invite_code = InviteCode {
            host_name: None,
            invite_addresses: vec![invite_address],
            ..build_test_invite_code()
        };
        assert_eq!(unnamed_invite_code.get_server_name(), expected_server_name);
    }
}

#[test]
fn a_code_of_a_machine_with_no_name_reads_back_with_no_name() {
    let unnamed_invite_code = InviteCode {
        host_name: None,
        ..build_test_invite_code()
    };

    let code_text = unnamed_invite_code
        .format_invite_code()
        .expect("the code is written");

    assert_eq!(parse_invite_code(&code_text), Ok(unnamed_invite_code));
}

#[test]
fn a_code_with_sixteen_addresses_of_the_longest_names_reads_back() {
    let longest_invite_code = InviteCode {
        port: u16::MAX,
        host_name: Some("h".repeat(253)),
        invite_addresses: (10..26)
            .map(|address_number| {
                InviteAddress::HostName(format!("{address_number}{}", "a".repeat(251)))
            })
            .collect(),
        ..build_test_invite_code()
    };

    let code_text = longest_invite_code
        .format_invite_code()
        .expect("the code is written");

    assert_eq!(parse_invite_code(&code_text), Ok(longest_invite_code));
}

#[test]
fn a_code_broken_over_lines_or_wrapped_in_spaces_reads_as_the_whole_code() {
    let broken_code_text = TEST_INVITE_CODE_TEXT
        .as_bytes()
        .chunks(20)
        .map(|line_bytes| std::str::from_utf8(line_bytes).expect("the code is ASCII"))
        .collect::<Vec<&str>>()
        .join("\r\n  ");

    for pasted_text in [
        broken_code_text,
        format!("  {TEST_INVITE_CODE_TEXT}\n"),
        format!("\t{TEST_INVITE_CODE_TEXT}\u{a0}"),
    ] {
        assert_eq!(
            parse_invite_code(&pasted_text),
            Ok(build_test_invite_code()),
            "{pasted_text:?}"
        );
    }
}

#[test]
fn a_code_cut_at_any_character_is_not_whole() {
    for kept_byte_count in 0..TEST_INVITE_CODE_TEXT.len() {
        assert_eq!(
            parse_invite_code(&TEST_INVITE_CODE_TEXT[..kept_byte_count]),
            Err(InviteCodeError::NotWhole),
            "cut to {kept_byte_count} characters"
        );
    }
}

#[test]
fn a_code_with_any_one_character_changed_is_refused() {
    let format_number_index = INVITE_CODE_PREFIX.len();
    for changed_index in 0..TEST_INVITE_CODE_TEXT.len() {
        let mut changed_code_bytes = TEST_INVITE_CODE_TEXT.as_bytes().to_vec();
        changed_code_bytes[changed_index] = if changed_code_bytes[changed_index] == b'2' {
            b'3'
        } else {
            b'2'
        };
        let changed_code_text = String::from_utf8(changed_code_bytes).expect("the code is ASCII");

        let expected_error = if changed_index == format_number_index {
            InviteCodeError::OtherFormat { found_format: 2 }
        } else {
            InviteCodeError::NotWhole
        };
        assert_eq!(
            parse_invite_code(&changed_code_text),
            Err(expected_error),
            "character {changed_index} changed"
        );
    }
}

#[test]
fn a_code_of_another_format_names_both_format_numbers() {
    for (code_text, found_format) in [
        ("koshi-invite/2:anything at all", 2),
        ("koshi-invite/0:", 0),
        ("koshi-invite/4294967295:x", u32::MAX),
    ] {
        assert_eq!(
            parse_invite_code(code_text),
            Err(InviteCodeError::OtherFormat { found_format }),
            "{code_text}"
        );
    }
    assert_eq!(
        InviteCodeError::OtherFormat { found_format: 2 }.to_string(),
        "this code has format 2, and this koshi reads format 1; install the same koshi version on \
         both machines"
    );
}

#[test]
fn a_text_that_is_no_code_is_not_whole() {
    let payload_text = TEST_INVITE_CODE_TEXT
        .strip_prefix("koshi-invite/1:")
        .expect("the test code has the prefix");
    for typed_text in [
        String::new(),
        " \n".to_string(),
        "192.0.2.20:7654".to_string(),
        payload_text.to_string(),
        format!("koshi-invite/{payload_text}"),
        format!("koshi-invite/01:{payload_text}"),
        format!("koshi-invite/+1:{payload_text}"),
        format!("koshi-invite/-1:{payload_text}"),
        format!("koshi-invite/4294967296:{payload_text}"),
        format!("koshi-invite/:{payload_text}"),
        format!("KOSHI-INVITE/1:{payload_text}"),
        format!("koshi-invite/1:{payload_text}="),
        format!("koshi-invite/1:{payload_text}{payload_text}"),
        format!("{TEST_INVITE_CODE_TEXT}{TEST_INVITE_CODE_TEXT}"),
    ] {
        assert_eq!(
            parse_invite_code(&typed_text),
            Err(InviteCodeError::NotWhole),
            "{typed_text:?}"
        );
    }
    assert_eq!(
        InviteCodeError::NotWhole.to_string(),
        "this is not a whole koshi invite code; copy it again"
    );
}

#[test]
fn a_payload_that_breaks_a_field_rule_is_not_whole_with_the_right_checksum() {
    let build_payload = |port: u16, address_bytes: &[u8]| {
        let mut payload_bytes = build_payload_before_addresses(port);
        payload_bytes.extend_from_slice(address_bytes);
        payload_bytes
    };
    let valid_payload = build_payload(7654, &[1, 4, 192, 0, 2, 20]);
    assert_eq!(
        parse_invite_code(&build_code_text(&valid_payload))
            .expect("the unbroken payload reads")
            .invite_addresses,
        vec![build_ip_address("192.0.2.20")]
    );

    let mut seventeen_addresses = vec![17];
    for last_octet in 0..17 {
        seventeen_addresses.extend_from_slice(&[4, 192, 0, 2, last_octet]);
    }
    let mut misnamed_payload = vec![0; 66];
    misnamed_payload.extend_from_slice(b"\x05-desk\x01\x04\xc0\x00\x02\x14");

    for (broken_rule, payload_bytes) in [
        ("no byte at all", Vec::new()),
        ("port 0", build_payload(0, &[1, 4, 192, 0, 2, 20])),
        ("a host name that starts with a dash", misnamed_payload),
        ("no address", build_payload(7654, &[0])),
        ("17 addresses", build_payload(7654, &seventeen_addresses)),
        (
            "one address twice",
            build_payload(7654, &[2, 4, 192, 0, 2, 20, 4, 192, 0, 2, 20]),
        ),
        ("an unknown address kind", build_payload(7654, &[1, 5, 1])),
        (
            "a cut IPv4 address",
            build_payload(7654, &[1, 4, 192, 0, 2]),
        ),
        ("a cut IPv6 address", build_payload(7654, &[1, 6, 0x20])),
        (
            "a cut address name",
            build_payload(7654, b"\x01\x00\x05desk"),
        ),
        ("an empty address name", build_payload(7654, &[1, 0, 0])),
        (
            "an address name that is not UTF-8",
            build_payload(7654, &[1, 0, 1, 0xff]),
        ),
        (
            "an address name with a space",
            build_payload(7654, b"\x01\x00\x07my desk"),
        ),
        (
            "a byte after the last address",
            build_payload(7654, &[1, 4, 192, 0, 2, 20, 0]),
        ),
    ] {
        assert_eq!(
            parse_invite_code(&build_code_text(&payload_bytes)),
            Err(InviteCodeError::NotWhole),
            "{broken_rule}"
        );
    }
}

#[test]
fn a_code_whose_field_breaks_its_rule_is_not_written() {
    let too_many_addresses = (0..17)
        .map(|last_octet| build_ip_address(&format!("192.0.2.{last_octet}")))
        .collect();
    for unwritable_invite_code in [
        InviteCode {
            certificate_fingerprint: "ab".repeat(31),
            ..build_test_invite_code()
        },
        InviteCode {
            invite_secret: ConnectionToken::from_secret("CD".repeat(32)),
            ..build_test_invite_code()
        },
        InviteCode {
            port: 0,
            ..build_test_invite_code()
        },
        InviteCode {
            host_name: Some(String::new()),
            ..build_test_invite_code()
        },
        InviteCode {
            host_name: Some("h".repeat(254)),
            ..build_test_invite_code()
        },
        InviteCode {
            invite_addresses: Vec::new(),
            ..build_test_invite_code()
        },
        InviteCode {
            invite_addresses: too_many_addresses,
            ..build_test_invite_code()
        },
        InviteCode {
            invite_addresses: vec![
                build_ip_address("192.0.2.20"),
                build_ip_address("192.0.2.20"),
            ],
            ..build_test_invite_code()
        },
        InviteCode {
            invite_addresses: vec![InviteAddress::HostName("localhost".to_string())],
            ..build_test_invite_code()
        },
    ] {
        assert_eq!(
            unwritable_invite_code.format_invite_code(),
            Err(InviteCodeError::Unwritable),
            "{unwritable_invite_code:?}"
        );
    }
    assert_eq!(
        InviteCodeError::Unwritable.to_string(),
        "the invite code could not be written"
    );
}

#[test]
fn the_debug_text_of_a_code_does_not_show_the_secret() {
    assert!(!format!("{:?}", build_test_invite_code()).contains(&"cd".repeat(32)));
}

#[test]
fn a_code_in_a_message_is_its_text_and_a_text_that_is_no_code_is_refused() {
    let code_json = format!("\"{TEST_INVITE_CODE_TEXT}\"");
    assert_eq!(
        serde_json::to_string(&build_test_invite_code()).expect("the code encodes"),
        code_json
    );
    assert_eq!(
        serde_json::from_str::<InviteCode>(&code_json).expect("the code reads back"),
        build_test_invite_code()
    );

    let cut_code_text = &TEST_INVITE_CODE_TEXT[..TEST_INVITE_CODE_TEXT.len() - 1];
    let parse_error = parse_invite_code(cut_code_text).expect_err("the code is cut");
    assert_eq!(
        serde_json::from_value::<InviteCode>(serde_json::json!(cut_code_text))
            .expect_err("the code is cut")
            .to_string(),
        parse_error.to_string()
    );
}

#[test]
fn a_code_that_breaks_a_field_rule_does_not_encode() {
    let mut invite_code = build_test_invite_code();
    invite_code.invite_addresses.clear();
    let format_error = invite_code
        .format_invite_code()
        .expect_err("a code needs an address");
    assert_eq!(
        serde_json::to_string(&invite_code)
            .expect_err("a code needs an address")
            .to_string(),
        format_error.to_string()
    );
}

proptest! {
    #[test]
    fn any_text_after_the_prefix_reads_or_is_refused_without_panicking(
        payload_text in "\\PC{0,200}",
    ) {
        let _ = parse_invite_code(&format!("koshi-invite/1:{payload_text}"));
        let _ = parse_invite_code(&payload_text);
    }

    #[test]
    fn any_payload_that_reads_is_written_back_as_the_same_text(
        address_bytes in proptest::collection::vec(any::<u8>(), 0..64),
    ) {
        let mut payload_bytes = build_payload_before_addresses(7654);
        payload_bytes.extend_from_slice(&address_bytes);
        let code_text = build_code_text(&payload_bytes);

        if let Ok(invite_code) = parse_invite_code(&code_text) {
            prop_assert_eq!(invite_code.format_invite_code(), Ok(code_text));
        }
    }
}
