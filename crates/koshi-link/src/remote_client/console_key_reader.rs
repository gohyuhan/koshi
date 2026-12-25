//! Reads what a person types from the key records of the Windows console.

use std::io::{self, Read};
use std::os::windows::io::AsRawHandle;

use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Console::{ReadConsoleInputW, INPUT_RECORD, KEY_EVENT};
use windows_sys::Win32::System::Threading::{WaitForSingleObject, INFINITE};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_MENU;

/// The characters typed in the console on standard input, as UTF-8.
///
/// Each read waits until the console holds an input record, then takes one
/// record out. The records after the last one taken stay in the console. In raw
/// mode Ctrl-C is the byte `0x03`. The input has no end.
pub(super) struct ConsoleKeyReader {
    /// The console on standard input.
    console_input_handle: HANDLE,
    /// The bytes of the last key that no read has given yet.
    unread_bytes: Vec<u8>,
}

impl ConsoleKeyReader {
    /// The reader of the console on standard input. Reads nothing yet.
    pub(super) fn from_standard_input() -> ConsoleKeyReader {
        ConsoleKeyReader {
            console_input_handle: io::stdin().as_raw_handle(),
            unread_bytes: Vec::new(),
        }
    }

    /// Wait for the next input record, and take it out of the console.
    ///
    /// # Errors
    /// The error of the operating system when the wait or the read fails.
    fn read_input_record(&self) -> io::Result<INPUT_RECORD> {
        // SAFETY: the handle is the standard input of this process, which stays
        // open for the whole process.
        if unsafe { WaitForSingleObject(self.console_input_handle, INFINITE) } != WAIT_OBJECT_0 {
            return Err(io::Error::last_os_error());
        }
        let mut input_record = INPUT_RECORD::default();
        let mut read_record_count = 0_u32;
        // SAFETY: the handle is open as above, `input_record` is one writable
        // record, and `read_record_count` is a writable `u32`.
        let read_status = unsafe {
            ReadConsoleInputW(
                self.console_input_handle,
                &mut input_record,
                1,
                &mut read_record_count,
            )
        };
        if read_status == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(input_record)
    }
}

impl Read for ConsoleKeyReader {
    /// Waits until a key gives a character. Gives `0` only for an empty
    /// `output_bytes`.
    fn read(&mut self, output_bytes: &mut [u8]) -> io::Result<usize> {
        if output_bytes.is_empty() {
            return Ok(0);
        }
        while self.unread_bytes.is_empty() {
            self.unread_bytes = list_typed_bytes(&self.read_input_record()?);
        }
        let read_byte_count = self.unread_bytes.as_slice().read(output_bytes)?;
        self.unread_bytes.drain(..read_byte_count);
        Ok(read_byte_count)
    }
}

/// The bytes that `input_record` types: the UTF-8 of its character, once for each
/// repeat of a held key. Empty for a record that is no key, for a key with no
/// character, and for a key that goes up. The Alt key that goes up with a
/// character, which ends an Alt code, types that character. Half of a surrogate
/// pair types U+FFFD.
///
/// Example — Ctrl-C going down gives `[0x03]`, and going up gives `[]`.
fn list_typed_bytes(input_record: &INPUT_RECORD) -> Vec<u8> {
    if u32::from(input_record.EventType) != KEY_EVENT {
        return Vec::new();
    }
    // SAFETY: `EventType` is `KEY_EVENT`, so `Event` holds a `KEY_EVENT_RECORD`.
    let key_event = unsafe { input_record.Event.KeyEvent };
    // SAFETY: the console writes `uChar` as a UTF-16 unit, and every 16-bit
    // pattern is a valid `u16`.
    let utf16_unit = unsafe { key_event.uChar.UnicodeChar };
    let is_typed = key_event.bKeyDown != 0 || key_event.wVirtualKeyCode == VK_MENU;
    if utf16_unit == 0 || !is_typed {
        return Vec::new();
    }
    char::from_u32(u32::from(utf16_unit))
        .unwrap_or(char::REPLACEMENT_CHARACTER)
        .to_string()
        .repeat(usize::from(key_event.wRepeatCount))
        .into_bytes()
}

#[cfg(test)]
mod tests;
