//! Cell foreground/background colors, boolean text attributes set by SGR
//! (Select Graphic Rendition) escape codes such as `ESC[1m` for bold, and the
//! hyperlink a cell belongs to. `Style` stores the pen state applied to each
//! printed character until it changes.

use std::fmt;
use std::num::NonZeroU16;

use serde::{Deserialize, Deserializer, Serialize};

/// The most hyperlink entries one pane's link table holds, and the highest
/// [`HyperlinkId`] number a cell can name: 4096.
pub const MAX_HYPERLINK_ENTRY_COUNT: u16 = 4096;

/// The identity of one hyperlink entry in a pane's link table, `1` through
/// [`MAX_HYPERLINK_ENTRY_COUNT`]. A style with no link holds `None` in the
/// hyperlink id field.
///
/// The stored form is the bare number. A number outside the range is refused
/// with the message `"hyperlink id <n> is outside the 1 to 4096 range"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HyperlinkId(NonZeroU16);

impl HyperlinkId {
    /// The id `hyperlink_id_number` names, or `None` for `0` and for a number
    /// above [`MAX_HYPERLINK_ENTRY_COUNT`].
    #[must_use]
    pub fn from_number(hyperlink_id_number: u16) -> Option<Self> {
        NonZeroU16::new(hyperlink_id_number)
            .filter(|hyperlink_id_number| hyperlink_id_number.get() <= MAX_HYPERLINK_ENTRY_COUNT)
            .map(Self)
    }

    /// The number this id names, `1` through [`MAX_HYPERLINK_ENTRY_COUNT`].
    #[must_use]
    pub fn get_number(self) -> u16 {
        self.0.get()
    }
}

impl Serialize for HyperlinkId {
    fn serialize<SerializerType>(
        &self,
        serializer: SerializerType,
    ) -> Result<SerializerType::Ok, SerializerType::Error>
    where
        SerializerType: serde::Serializer,
    {
        serializer.serialize_u16(self.get_number())
    }
}

impl<'de> Deserialize<'de> for HyperlinkId {
    fn deserialize<DeserializerType>(
        deserializer: DeserializerType,
    ) -> Result<Self, DeserializerType::Error>
    where
        DeserializerType: Deserializer<'de>,
    {
        let hyperlink_id_number = u16::deserialize(deserializer)?;
        Self::from_number(hyperlink_id_number).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "hyperlink id {hyperlink_id_number} is outside the 1 to {MAX_HYPERLINK_ENTRY_COUNT} range"
            ))
        })
    }
}

/// The visual style of a single cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Style {
    /// Foreground (text) color.
    foreground_color: Color,
    /// Background color.
    background_color: Color,
    /// Boolean text attributes (bold, italic, …).
    attributes: AttributeFlags,
    /// Underline color (SGR `58`). `None`, the default restored by SGR `59`,
    /// follows the foreground color.
    underline_color: Option<Color>,
    /// The hyperlink this style's cells belong to, or `None` for a style that
    /// carries no link. An OSC 8 open sets it on the pen, SGR `0` and a bare
    /// `CSI m` keep it, and RIS and DECSTR close it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hyperlink_id: Option<HyperlinkId>,
}

impl Style {
    /// Reset the pen to terminal defaults: default colors, no attributes, and
    /// no underline color (SGR `0`). The open hyperlink stays: a style in
    /// `a`'s link that then reads `ESC[0m` keeps `a`'s link.
    pub fn clear_style(&mut self) {
        let hyperlink_id = self.hyperlink_id;
        *self = Style::default();
        self.hyperlink_id = hyperlink_id;
    }

    /// Set or clear the bold attribute (SGR `1` / `22`).
    pub fn set_bold(&mut self, is_bold: bool) {
        self.attributes
            .set_attribute_bit(AttributeFlags::BOLD, is_bold);
    }

    /// Set or clear the italic attribute (SGR `3` / `23`).
    pub fn set_italic(&mut self, is_italic: bool) {
        self.attributes
            .set_attribute_bit(AttributeFlags::ITALIC, is_italic);
    }

    /// Set the underline style (SGR `4` single / `21` double / `24` none).
    pub fn set_underline(&mut self, underline_style: UnderlineStyle) {
        self.attributes.set_underline(underline_style);
    }

    /// Set or clear the reverse-video attribute (SGR `7` / `27`).
    pub fn set_reverse(&mut self, is_reverse: bool) {
        self.attributes
            .set_attribute_bit(AttributeFlags::REVERSE, is_reverse);
    }

    /// Set the background color (SGR `40`-`47` / `100`-`107` / `48`, or `49`
    /// for the default).
    pub fn set_background_color(&mut self, background_color: Color) {
        self.background_color = background_color;
    }

    /// Set the foreground (text) color (SGR `30`-`37` / `90`-`97` / `38`, or
    /// `39` for the default).
    pub fn set_foreground_color(&mut self, foreground_color: Color) {
        self.foreground_color = foreground_color;
    }

    /// Set or clear the faint (decreased-intensity) attribute (SGR `2` / `22`).
    pub fn set_faint(&mut self, is_faint: bool) {
        self.attributes
            .set_attribute_bit(AttributeFlags::FAINT, is_faint);
    }

    /// Set or clear the blink attribute (SGR `5`/`6` / `25`).
    pub fn set_blinking(&mut self, is_blinking: bool) {
        self.attributes
            .set_attribute_bit(AttributeFlags::BLINK, is_blinking);
    }

    /// Set or clear the conceal (hidden) attribute (SGR `8` / `28`).
    pub fn set_concealed(&mut self, is_concealed: bool) {
        self.attributes
            .set_attribute_bit(AttributeFlags::CONCEAL, is_concealed);
    }

    /// Set or clear the strikethrough attribute (SGR `9` / `29`).
    pub fn set_strikethrough(&mut self, is_strikethrough: bool) {
        self.attributes
            .set_attribute_bit(AttributeFlags::STRIKETHROUGH, is_strikethrough);
    }

    /// Set or clear the overline attribute (SGR `53` / `55`).
    pub fn set_overlined(&mut self, is_overlined: bool) {
        self.attributes
            .set_attribute_bit(AttributeFlags::OVERLINE, is_overlined);
    }

    /// Set the underline color (SGR `58`), or pass `None` for the default that
    /// follows the foreground color (SGR `59`).
    pub fn set_underline_color(&mut self, underline_color: Option<Color>) {
        self.underline_color = underline_color;
    }

    /// Return a background erase style with this background and default
    /// foreground color, attributes, and underline color.
    pub fn get_background_fill_style(&self) -> Self {
        Style {
            background_color: self.background_color,
            ..Style::default()
        }
    }

    /// The foreground (text) color.
    pub fn get_foreground_color(&self) -> Color {
        self.foreground_color
    }

    /// The background color.
    pub fn get_background_color(&self) -> Color {
        self.background_color
    }

    /// The boolean text attributes (bold, italic, reverse, …).
    pub fn get_attributes(&self) -> AttributeFlags {
        self.attributes
    }

    /// The underline color (SGR 58); `None` follows the foreground color.
    pub fn get_underline_color(&self) -> Option<Color> {
        self.underline_color
    }

    /// The hyperlink this style's cells belong to, or `None` for a style that
    /// carries no link.
    pub fn get_hyperlink_id(&self) -> Option<HyperlinkId> {
        self.hyperlink_id
    }

    /// Set the hyperlink this style's cells belong to, or pass `None` to close
    /// it.
    pub fn set_hyperlink_id(&mut self, hyperlink_id: Option<HyperlinkId>) {
        self.hyperlink_id = hyperlink_id;
    }

    /// The style with exactly these five parts.
    pub(crate) fn from_style_parts(
        foreground_color: Color,
        background_color: Color,
        attributes: AttributeFlags,
        underline_color: Option<Color>,
        hyperlink_id: Option<HyperlinkId>,
    ) -> Self {
        Style {
            foreground_color,
            background_color,
            attributes,
            underline_color,
            hyperlink_id,
        }
    }
}

/// A foreground or background color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Color {
    /// The terminal's configured default color.
    #[default]
    Default,
    /// A 256-color palette index.
    Indexed(u8),
    /// A 24-bit truecolor value.
    Rgb(u8, u8, u8),
}

/// SGR text attributes packed into one 16-bit word: eight boolean attributes
/// in bits 0-7, the underline style as a 3-bit code in bits 8-10, and five
/// spare bits. `ESC[1;3m` (bold and italic) gives `0b11`; `ESC[4;9m` (single
/// underline and strikethrough) gives `1 << 6 | 1 << 8` = 320. A new boolean
/// attribute takes one of the spare bits. Serializes as the bare `u16`.
///
/// Reading one back keeps only what the getters read: the five spare bits are
/// dropped, and an underline code of `6` or `7` — which names no style —
/// becomes `0`. Two words that every getter reads the same way are equal.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct AttributeFlags(#[serde(deserialize_with = "deserialize_defined_attribute_bits")] u16);

/// Deserialize an attribute word, keeping only the bits the getters read.
///
/// `1 << 15` becomes `0`; `0b110 << 8` (underline code `6`) becomes `0`;
/// `0b001 << 8 | 1` (single underline and bold) is kept whole.
fn deserialize_defined_attribute_bits<'de, DeserializerType: Deserializer<'de>>(
    deserializer: DeserializerType,
) -> Result<u16, DeserializerType::Error> {
    Ok(AttributeFlags::from_attribute_word(u16::deserialize(deserializer)?).0)
}

impl AttributeFlags {
    /// Bold / increased intensity (SGR 1).
    const BOLD: u16 = 1 << 0;
    /// Italic (SGR 3).
    const ITALIC: u16 = 1 << 1;
    /// Reverse video (SGR 7).
    const REVERSE: u16 = 1 << 2;
    /// Faint / decreased intensity (SGR 2).
    const FAINT: u16 = 1 << 3;
    /// Blink (SGR 5 slow or 6 rapid, collapsed to one flag).
    const BLINK: u16 = 1 << 4;
    /// Conceal — hidden text (SGR 8).
    const CONCEAL: u16 = 1 << 5;
    /// Crossed-out / strikethrough (SGR 9).
    const STRIKETHROUGH: u16 = 1 << 6;
    /// Overline (SGR 53).
    const OVERLINE: u16 = 1 << 7;
    /// Where the underline code starts: bits 8-10 hold it.
    const UNDERLINE_SHIFT: u16 = 8;
    /// The three bits the underline code occupies, in place.
    const UNDERLINE_MASK: u16 = 0b111 << Self::UNDERLINE_SHIFT;
    /// The eleven bits the getters read: the eight boolean attributes and the
    /// underline code. The five above them are spare.
    const DEFINED_MASK: u16 = 0x07FF;

    /// The flags an attribute word gives, keeping only the bits the getters
    /// read: `1 << 15` gives no flag, `0b110 << 8` (underline code `6`) gives
    /// no flag, and `0b001 << 8 | 1` (single underline and bold) is kept
    /// whole.
    pub(crate) fn from_attribute_word(attribute_word: u16) -> Self {
        let attribute_word = attribute_word & Self::DEFINED_MASK;
        let underline_code = (attribute_word & Self::UNDERLINE_MASK) >> Self::UNDERLINE_SHIFT;
        if UnderlineStyle::from_underline_code(underline_code) == UnderlineStyle::None {
            return AttributeFlags(attribute_word & !Self::UNDERLINE_MASK);
        }
        AttributeFlags(attribute_word)
    }

    /// The attribute word: the eight boolean attributes in bits 0-7 and the
    /// underline code in bits 8-10.
    pub(crate) fn get_attribute_word(self) -> u16 {
        self.0
    }

    /// Whether `attribute_flag_bit` is set.
    fn has_attribute_bit(self, attribute_flag_bit: u16) -> bool {
        self.0 & attribute_flag_bit != 0
    }

    /// Set `attribute_flag_bit` when `is_enabled` is true; clear it when it is false.
    fn set_attribute_bit(&mut self, attribute_flag_bit: u16, is_enabled: bool) {
        if is_enabled {
            self.0 |= attribute_flag_bit;
        } else {
            self.0 &= !attribute_flag_bit;
        }
    }

    /// Replace the underline code with `underline_style`'s, leaving every other bit
    /// as it was.
    fn set_underline(&mut self, underline_style: UnderlineStyle) {
        self.0 = (self.0 & !Self::UNDERLINE_MASK)
            | (underline_style.get_underline_code() << Self::UNDERLINE_SHIFT);
    }

    /// Bold / increased intensity (SGR 1).
    pub fn is_bold(&self) -> bool {
        self.has_attribute_bit(Self::BOLD)
    }

    /// Italic (SGR 3).
    pub fn is_italic(&self) -> bool {
        self.has_attribute_bit(Self::ITALIC)
    }

    /// The underline style (SGR 4 / 21 / 24 and the `4:n` forms).
    pub fn get_underline_style(&self) -> UnderlineStyle {
        UnderlineStyle::from_underline_code(
            (self.0 & Self::UNDERLINE_MASK) >> Self::UNDERLINE_SHIFT,
        )
    }

    /// Reverse video — swap foreground and background (SGR 7).
    pub fn is_reverse(&self) -> bool {
        self.has_attribute_bit(Self::REVERSE)
    }

    /// Faint / decreased intensity (SGR 2).
    pub fn is_faint(&self) -> bool {
        self.has_attribute_bit(Self::FAINT)
    }

    /// Blink (SGR 5 slow or 6 rapid).
    pub fn is_blinking(&self) -> bool {
        self.has_attribute_bit(Self::BLINK)
    }

    /// Conceal — hidden text (SGR 8).
    pub fn is_concealed(&self) -> bool {
        self.has_attribute_bit(Self::CONCEAL)
    }

    /// Crossed-out / strikethrough (SGR 9).
    pub fn is_strikethrough(&self) -> bool {
        self.has_attribute_bit(Self::STRIKETHROUGH)
    }

    /// Overline (SGR 53).
    pub fn is_overlined(&self) -> bool {
        self.has_attribute_bit(Self::OVERLINE)
    }
}

impl fmt::Debug for AttributeFlags {
    /// Lists the attributes that are on, booleans first in declaration order,
    /// then the underline style. Default flags print `AttributeFlags(none)`; bold
    /// with a single underline prints `AttributeFlags(bold, underline)`; a curly
    /// underline alone prints `AttributeFlags(curly-underline)`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut active_attribute_names: Vec<&str> = [
            ("bold", Self::BOLD),
            ("italic", Self::ITALIC),
            ("reverse", Self::REVERSE),
            ("faint", Self::FAINT),
            ("blink", Self::BLINK),
            ("conceal", Self::CONCEAL),
            ("strikethrough", Self::STRIKETHROUGH),
            ("overline", Self::OVERLINE),
        ]
        .into_iter()
        .filter(|&(_, attribute_bit)| self.has_attribute_bit(attribute_bit))
        .map(|(attribute_name, _)| attribute_name)
        .collect();
        match self.get_underline_style() {
            UnderlineStyle::None => {}
            UnderlineStyle::Single => active_attribute_names.push("underline"),
            UnderlineStyle::Double => active_attribute_names.push("double-underline"),
            UnderlineStyle::Curly => active_attribute_names.push("curly-underline"),
            UnderlineStyle::Dotted => active_attribute_names.push("dotted-underline"),
            UnderlineStyle::Dashed => active_attribute_names.push("dashed-underline"),
        }
        if active_attribute_names.is_empty() {
            active_attribute_names.push("none");
        }
        write!(
            formatter,
            "AttributeFlags({})",
            active_attribute_names.join(", ")
        )
    }
}

/// The underline style of a cell. A cell has exactly one; setting a new one
/// replaces the previous one. Selected by SGR 4 / 21 / 24 and the extended
/// `4:n` subparameter forms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum UnderlineStyle {
    /// Not underlined (SGR 24 or `4:0`).
    #[default]
    None,
    /// Single underline (SGR 4 or `4:1`).
    Single,
    /// Double underline (SGR 21 or `4:2`).
    Double,
    /// Curly / wavy underline (`4:3`).
    Curly,
    /// Dotted underline (`4:4`).
    Dotted,
    /// Dashed underline (`4:5`).
    Dashed,
}

impl UnderlineStyle {
    /// This style's 3-bit code, as stored in [`AttributeFlags`]. The codes are the
    /// `4:n` subparameter numbers: `None` is 0, `Curly` is 3.
    fn get_underline_code(self) -> u16 {
        match self {
            UnderlineStyle::None => 0,
            UnderlineStyle::Single => 1,
            UnderlineStyle::Double => 2,
            UnderlineStyle::Curly => 3,
            UnderlineStyle::Dotted => 4,
            UnderlineStyle::Dashed => 5,
        }
    }

    /// The style a 3-bit `underline_code` names: `1`-`5` give `Single` through `Dashed`;
    /// `0`, `6`, and `7` give `None`.
    fn from_underline_code(underline_code: u16) -> Self {
        match underline_code {
            1 => UnderlineStyle::Single,
            2 => UnderlineStyle::Double,
            3 => UnderlineStyle::Curly,
            4 => UnderlineStyle::Dotted,
            5 => UnderlineStyle::Dashed,
            _ => UnderlineStyle::None,
        }
    }
}

#[cfg(test)]
mod tests;
