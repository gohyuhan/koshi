//! The clipboard targets of a clipboard copy that a program in a pane makes,
//! through an `OSC 52` sequence or through a clipboard tool such as `pbcopy`.

use serde::{Deserialize, Deserializer, Serialize};

/// The `OSC 52` clipboard targets of a copy or a read: each of `c`, `p`, `q`,
/// `s` and `0` to `7` at most once, in the order of its first use. Empty
/// tells the outer terminal to use its own default targets.
///
/// No other byte can be held. A received value keeps only the target bytes of
/// the text it carries, so `"c;\u{7}\u{1b}[2J"` reads as `"c2"`. It is written
/// as that text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct ClipboardTargets(String);

impl ClipboardTargets {
    /// The clipboard targets in `raw_target_bytes`, such as the first field of
    /// an `OSC 52` sequence. Every byte that is not a target, and every
    /// target after its first use, is removed.
    ///
    /// Example: `b"c"` gives `"c"`, `b"pXcp"` gives `"pc"`, and `b""` and
    /// `b"x"` give `""`.
    #[must_use]
    pub fn from_target_bytes(raw_target_bytes: &[u8]) -> Self {
        let mut clipboard_targets = Self::default();
        for &target_byte in raw_target_bytes {
            clipboard_targets.push_target_byte(target_byte);
        }
        clipboard_targets
    }

    /// Add `target_byte` at the end when it is one of `c`, `p`, `q`, `s` and
    /// `0` to `7` and is not held yet. Every other byte changes nothing, so
    /// the targets hold at most 12 bytes.
    ///
    /// Example: pushing `p`, `X`, `c` and `p` into empty targets gives
    /// `"pc"`.
    pub fn push_target_byte(&mut self, target_byte: u8) {
        let is_clipboard_target_byte =
            matches!(target_byte, b'c' | b'p' | b'q' | b's' | b'0'..=b'7');
        if !is_clipboard_target_byte {
            return;
        }
        let target_character = char::from(target_byte);
        if !self.0.contains(target_character) {
            self.0.push(target_character);
        }
    }

    /// The targets as text, such as `"pc"`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for ClipboardTargets {
    /// Reads a text and keeps its target bytes
    /// ([`ClipboardTargets::from_target_bytes`]).
    fn deserialize<TextDeserializer: Deserializer<'de>>(
        deserializer: TextDeserializer,
    ) -> Result<Self, TextDeserializer::Error> {
        let received_text = String::deserialize(deserializer)?;
        Ok(Self::from_target_bytes(received_text.as_bytes()))
    }
}

#[cfg(test)]
mod tests;
