//! Tests of the bytes that a console key record types.

use windows_sys::Win32::System::Console::{
    FOCUS_EVENT, INPUT_RECORD_0, KEY_EVENT_RECORD, KEY_EVENT_RECORD_0,
};

use super::*;

/// The record of a key with `virtual_key_code` and the character `utf16_unit` that
/// goes down, or up, `repeat_count` times.
fn build_key_record(
    virtual_key_code: u16,
    utf16_unit: u16,
    is_key_down: bool,
    repeat_count: u16,
) -> INPUT_RECORD {
    INPUT_RECORD {
        EventType: KEY_EVENT as u16,
        Event: INPUT_RECORD_0 {
            KeyEvent: KEY_EVENT_RECORD {
                bKeyDown: i32::from(is_key_down),
                wRepeatCount: repeat_count,
                wVirtualKeyCode: virtual_key_code,
                wVirtualScanCode: 0,
                uChar: KEY_EVENT_RECORD_0 {
                    UnicodeChar: utf16_unit,
                },
                dwControlKeyState: 0,
            },
        },
    }
}

#[test]
fn a_key_types_its_character_when_it_goes_down() {
    let c_key_code = u16::from(b'C');
    for (input_record, expected_bytes) in [
        // Ctrl-C.
        (build_key_record(c_key_code, 0x03, true, 1), "\u{3}"),
        (build_key_record(c_key_code, 0x03, false, 1), ""),
        // The C key of a Russian keyboard, without Ctrl.
        (build_key_record(c_key_code, 0x0441, true, 1), "\u{441}"),
        (build_key_record(u16::from(b'A'), 0x61, true, 3), "aaa"),
        (build_key_record(0x0D, 0x0D, true, 1), "\r"),
        // The Shift key alone.
        (build_key_record(0x10, 0, true, 1), ""),
        // The end of an Alt code.
        (build_key_record(VK_MENU, 0xE9, false, 1), "\u{e9}"),
        (build_key_record(VK_MENU, 0, false, 1), ""),
        // Half of a surrogate pair.
        (build_key_record(0, 0xD83D, true, 1), "\u{fffd}"),
    ] {
        assert_eq!(list_typed_bytes(&input_record), expected_bytes.as_bytes());
    }
}

#[test]
fn a_record_that_is_no_key_types_nothing() {
    let focus_record = INPUT_RECORD {
        EventType: FOCUS_EVENT as u16,
        ..build_key_record(u16::from(b'A'), 0x61, true, 1)
    };

    assert_eq!(list_typed_bytes(&focus_record), Vec::<u8>::new());
}

#[test]
fn a_character_of_two_bytes_is_given_over_two_reads() {
    let mut key_reader = ConsoleKeyReader {
        console_input_handle: std::ptr::null_mut(),
        unread_bytes: "\u{e9}".as_bytes().to_vec(),
    };
    let mut output_byte = [0_u8; 1];
    let mut read_bytes = Vec::new();

    for _ in 0..2 {
        assert_eq!(
            key_reader.read(&mut output_byte).expect("a byte is left"),
            1
        );
        read_bytes.push(output_byte[0]);
    }

    assert_eq!(read_bytes, "\u{e9}".as_bytes());
    assert_eq!(key_reader.unread_bytes, Vec::<u8>::new());
}
