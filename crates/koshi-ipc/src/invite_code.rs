//! The invite code: the text `koshi invite` prints on the machine that serves,
//! and a person carries to the machine that connects.
//!
//! A code is `koshi-invite/1:` and then base64url text with no padding (RFC
//! 4648 section 5). The number is
//! [`INVITE_CODE_FORMAT`](koshi_core::compat::INVITE_CODE_FORMAT). The text
//! holds these bytes in this order:
//!
//! | Byte count | Content |
//! |---|---|
//! | 32 | the sha256 of the certificate the server presents |
//! | 32 | the one-time secret of the invite |
//! | 2 | the port, big-endian |
//! | 1, then that many | the host name, empty when the machine has none to give |
//! | 1 | how many addresses follow: 1 to 16 |
//! | per address | `4` and 4 bytes, `6` and 16 bytes, or `0`, one length byte and a host name |
//! | 4 | the first 4 bytes of the sha256 of every byte before them |
//!
//! A message between two machines carries a code as that text too.
//!
//! The port is the port of every address. The code holds no end time: the
//! server's clock decides when an invite ends.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::{de, ser, Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};

use koshi_core::compat::INVITE_CODE_FORMAT;
use koshi_core::text::is_shareable_host_name;

use crate::bytes::format_hex;
use crate::protocol::ConnectionToken;
use crate::remote_servers::MAX_SERVER_ADDRESS_COUNT;
use crate::transfer::parse_digest_hex;

/// The text in front of the format number of every invite code.
pub const INVITE_CODE_PREFIX: &str = "koshi-invite/";

/// How many bytes of the sha256 end the payload of a code.
const CHECKSUM_BYTE_COUNT: usize = 4;

/// The byte in front of an IPv4 address.
const IPV4_ADDRESS_KIND: u8 = 4;
/// The byte in front of an IPv6 address.
const IPV6_ADDRESS_KIND: u8 = 6;
/// The byte in front of a host name that is an address.
const HOST_NAME_ADDRESS_KIND: u8 = 0;

/// What one invite code holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteCode {
    /// The sha256 of the certificate the server presents, as 64 lowercase hex
    /// characters.
    pub certificate_fingerprint: String,
    /// The one-time secret that admits the join, as 64 lowercase hex
    /// characters. `ConnectionToken`'s `Debug` writes it redacted.
    pub invite_secret: ConnectionToken,
    /// The port every address of `invite_addresses` is dialled at.
    pub port: u16,
    /// The name of the machine that serves, such as `desk`, or `None` when it
    /// has none that [`is_shareable_host_name`] accepts.
    pub host_name: Option<String>,
    /// Where the server is reached: 1 to [`MAX_SERVER_ADDRESS_COUNT`]
    /// addresses, each one once.
    pub invite_addresses: Vec<InviteAddress>,
}

/// One address of the machine that serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InviteAddress {
    /// An IP address, such as `192.0.2.20`.
    IpAddress(IpAddr),
    /// A name to look up, such as `desk.local`.
    HostName(String),
}

/// Why an invite code could not be read or written.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InviteCodeError {
    /// The text is not a code, a part of it is missing, or a character of it
    /// changed.
    #[error("this is not a whole koshi invite code; copy it again")]
    NotWhole,
    /// The code has another format number than this build reads.
    #[error(
        "this code has format {found_format}, and this koshi reads format {}; install the same \
         koshi version on both machines",
        INVITE_CODE_FORMAT.maximum_version
    )]
    OtherFormat {
        /// The number the code names.
        found_format: u32,
    },
    /// A field of the [`InviteCode`] to write breaks a rule the field states.
    #[error("the invite code could not be written")]
    Unwritable,
}

impl InviteCode {
    /// The code as the text a person copies.
    ///
    /// # Errors
    /// [`InviteCodeError::Unwritable`] when a field breaks a rule it states.
    pub fn format_invite_code(&self) -> Result<String, InviteCodeError> {
        let (Some(fingerprint_bytes), Some(secret_bytes)) = (
            parse_digest_hex(&self.certificate_fingerprint),
            parse_digest_hex(self.invite_secret.expose_secret()),
        ) else {
            return Err(InviteCodeError::Unwritable);
        };
        if !self.has_valid_addresses() {
            return Err(InviteCodeError::Unwritable);
        }
        let mut payload_bytes = Vec::new();
        payload_bytes.extend_from_slice(&fingerprint_bytes);
        payload_bytes.extend_from_slice(&secret_bytes);
        payload_bytes.extend_from_slice(&self.port.to_be_bytes());
        append_host_name(&mut payload_bytes, self.host_name.as_deref().unwrap_or(""));
        payload_bytes.push(self.invite_addresses.len() as u8);
        for invite_address in &self.invite_addresses {
            match invite_address {
                InviteAddress::IpAddress(IpAddr::V4(ipv4_address)) => {
                    payload_bytes.push(IPV4_ADDRESS_KIND);
                    payload_bytes.extend_from_slice(&ipv4_address.octets());
                }
                InviteAddress::IpAddress(IpAddr::V6(ipv6_address)) => {
                    payload_bytes.push(IPV6_ADDRESS_KIND);
                    payload_bytes.extend_from_slice(&ipv6_address.octets());
                }
                InviteAddress::HostName(host_name) => {
                    payload_bytes.push(HOST_NAME_ADDRESS_KIND);
                    append_host_name(&mut payload_bytes, host_name);
                }
            }
        }
        payload_bytes.extend_from_slice(&compute_checksum(&payload_bytes));
        Ok(format!(
            "{INVITE_CODE_PREFIX}{}:{}",
            INVITE_CODE_FORMAT.maximum_version,
            URL_SAFE_NO_PAD.encode(&payload_bytes)
        ))
    }

    /// The addresses of the server, each as `host:port`, in the order of the
    /// code.
    ///
    /// Example: port 7654 with `192.0.2.20`, `2001:db8::20` and `desk.local`
    /// gives `192.0.2.20:7654`, `[2001:db8::20]:7654` and `desk.local:7654`.
    #[must_use]
    pub fn list_server_addresses(&self) -> Vec<String> {
        self.invite_addresses
            .iter()
            .map(|invite_address| match invite_address {
                InviteAddress::IpAddress(ip_address) => {
                    SocketAddr::new(*ip_address, self.port).to_string()
                }
                InviteAddress::HostName(host_name) => format!("{host_name}:{}", self.port),
            })
            .collect()
    }

    /// The name of the server: its host name, else its first address without
    /// the port, such as `192.0.2.20`.
    #[must_use]
    pub fn get_server_name(&self) -> String {
        match (&self.host_name, &self.invite_addresses[0]) {
            (Some(host_name), _) | (None, InviteAddress::HostName(host_name)) => host_name.clone(),
            (None, InviteAddress::IpAddress(ip_address)) => ip_address.to_string(),
        }
    }

    /// Whether the port, the host name and the addresses keep the rules their
    /// fields state.
    fn has_valid_addresses(&self) -> bool {
        self.port != 0
            && self.host_name.as_deref().is_none_or(is_shareable_host_name)
            && (1..=MAX_SERVER_ADDRESS_COUNT).contains(&self.invite_addresses.len())
            && self
                .invite_addresses
                .iter()
                .enumerate()
                .all(|(address_index, invite_address)| {
                    let is_valid_address = match invite_address {
                        InviteAddress::IpAddress(_) => true,
                        InviteAddress::HostName(host_name) => is_shareable_host_name(host_name),
                    };
                    is_valid_address
                        && !self.invite_addresses[..address_index].contains(invite_address)
                })
    }
}

impl Serialize for InviteCode {
    /// The text of [`InviteCode::format_invite_code`]. An error when a field
    /// breaks a rule it states.
    fn serialize<CodeSerializer: Serializer>(
        &self,
        code_serializer: CodeSerializer,
    ) -> Result<CodeSerializer::Ok, CodeSerializer::Error> {
        let invite_code_text = self.format_invite_code().map_err(ser::Error::custom)?;
        code_serializer.serialize_str(&invite_code_text)
    }
}

impl<'de> Deserialize<'de> for InviteCode {
    /// Reads the text as [`parse_invite_code`] does. An error for every text
    /// that function refuses.
    fn deserialize<CodeDeserializer: Deserializer<'de>>(
        code_deserializer: CodeDeserializer,
    ) -> Result<InviteCode, CodeDeserializer::Error> {
        parse_invite_code(&String::deserialize(code_deserializer)?).map_err(de::Error::custom)
    }
}

/// Read the invite code in `typed_text`. Whitespace anywhere in the text is
/// dropped first, line breaks included.
///
/// # Errors
/// [`InviteCodeError::OtherFormat`] for a code with another format number, and
/// [`InviteCodeError::NotWhole`] for every other text that is not one whole
/// code.
pub fn parse_invite_code(typed_text: &str) -> Result<InviteCode, InviteCodeError> {
    let code_text: String = typed_text
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    let (format_text, payload_text) = code_text
        .strip_prefix(INVITE_CODE_PREFIX)
        .and_then(|unprefixed_text| unprefixed_text.split_once(':'))
        .ok_or(InviteCodeError::NotWhole)?;
    let found_format: u32 = format_text.parse().map_err(|_| InviteCodeError::NotWhole)?;
    if format_text != found_format.to_string() {
        return Err(InviteCodeError::NotWhole);
    }
    if found_format != INVITE_CODE_FORMAT.maximum_version {
        return Err(InviteCodeError::OtherFormat { found_format });
    }
    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_text)
        .map_err(|_| InviteCodeError::NotWhole)?;
    parse_payload(&payload_bytes)
        .filter(InviteCode::has_valid_addresses)
        .ok_or(InviteCodeError::NotWhole)
}

/// The code `payload_bytes` spells, or `None` when the checksum differs, a
/// field is cut, or bytes are left over. The rules of the fields are not
/// checked.
fn parse_payload(payload_bytes: &[u8]) -> Option<InviteCode> {
    let (mut unread_bytes, checksum_bytes) =
        payload_bytes.split_last_chunk::<CHECKSUM_BYTE_COUNT>()?;
    if *checksum_bytes != compute_checksum(unread_bytes) {
        return None;
    }
    let certificate_fingerprint = format_hex(&take_bytes::<32>(&mut unread_bytes)?);
    let invite_secret =
        ConnectionToken::from_secret(format_hex(&take_bytes::<32>(&mut unread_bytes)?));
    let port = u16::from_be_bytes(take_bytes(&mut unread_bytes)?);
    let host_name = Some(take_host_name(&mut unread_bytes)?).filter(|name| !name.is_empty());
    let [address_count] = take_bytes(&mut unread_bytes)?;
    let mut invite_addresses = Vec::new();
    for _ in 0..address_count {
        let [address_kind] = take_bytes(&mut unread_bytes)?;
        invite_addresses.push(match address_kind {
            IPV4_ADDRESS_KIND => InviteAddress::IpAddress(IpAddr::V4(Ipv4Addr::from(
                take_bytes::<4>(&mut unread_bytes)?,
            ))),
            IPV6_ADDRESS_KIND => InviteAddress::IpAddress(IpAddr::V6(Ipv6Addr::from(
                take_bytes::<16>(&mut unread_bytes)?,
            ))),
            HOST_NAME_ADDRESS_KIND => InviteAddress::HostName(take_host_name(&mut unread_bytes)?),
            _ => return None,
        });
    }
    unread_bytes.is_empty().then_some(InviteCode {
        certificate_fingerprint,
        invite_secret,
        port,
        host_name,
        invite_addresses,
    })
}

/// Take the next `BYTE_COUNT` bytes off the front of `unread_bytes`, or give
/// `None` when fewer are left.
fn take_bytes<const BYTE_COUNT: usize>(unread_bytes: &mut &[u8]) -> Option<[u8; BYTE_COUNT]> {
    let (taken_bytes, remaining_bytes) = unread_bytes.split_first_chunk::<BYTE_COUNT>()?;
    *unread_bytes = remaining_bytes;
    Some(*taken_bytes)
}

/// Take one length byte and the host name of that length off the front of
/// `unread_bytes`. `None` when bytes are missing or are not UTF-8.
fn take_host_name(unread_bytes: &mut &[u8]) -> Option<String> {
    let [name_byte_count] = take_bytes(unread_bytes)?;
    let (name_bytes, remaining_bytes) =
        unread_bytes.split_at_checked(usize::from(name_byte_count))?;
    *unread_bytes = remaining_bytes;
    String::from_utf8(name_bytes.to_vec()).ok()
}

/// Append one length byte and `host_name`, which [`is_shareable_host_name`]
/// accepts or which is empty.
fn append_host_name(payload_bytes: &mut Vec<u8>, host_name: &str) {
    payload_bytes.push(host_name.len() as u8);
    payload_bytes.extend_from_slice(host_name.as_bytes());
}

/// The first [`CHECKSUM_BYTE_COUNT`] bytes of the sha256 of `checked_bytes`.
fn compute_checksum(checked_bytes: &[u8]) -> [u8; CHECKSUM_BYTE_COUNT] {
    let digest_bytes = Sha256::digest(checked_bytes);
    std::array::from_fn(|byte_index| digest_bytes[byte_index])
}

#[cfg(test)]
mod tests;
