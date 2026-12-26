//! The status of the Tailscale on this machine: who this machine is in its
//! tailnet, which other devices are there, and which of them holds an address.
//!
//! [`read_tailscale_status`] runs `tailscale status --json` once and gives one
//! [`TailscaleStatus`]. The status holds names and logins of other people.
//! No error of this module holds text of the status except the version of
//! Tailscale.
//!
//! Example: `100.101.102.104` is `laptop.example-tailnet.ts.net`, a device of
//! `bob@example.com`.

use std::collections::BTreeMap;
use std::fmt;
use std::io::ErrorKind;
use std::net::IpAddr;
use std::process::Command;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use koshi_core::text::{is_shareable_host_name, sanitize_reported_text};
use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer};

use crate::tool_run::{run_tool_by_deadline, ToolRunError};

#[cfg(test)]
mod tests;

/// The programs that give the status, in the order they are tried: `tailscale`
/// on `PATH`, then on macOS the program inside the Tailscale app.
const TAILSCALE_PROGRAMS: &[&str] = &[
    "tailscale",
    #[cfg(target_os = "macos")]
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
];

/// How long one read of the status takes at most.
const STATUS_READ_TIMEOUT_DURATION: Duration = Duration::from_secs(5);

/// Held while a read of the status runs. A process runs one at a time.
static STATUS_READ_TURN: Mutex<()> = Mutex::new(());

/// The longest status that is read, in bytes: 64 MiB.
const MAX_STATUS_BYTE_COUNT: u64 = 64 * 1024 * 1024;

/// The `BackendState` of a Tailscale that is connected to its tailnet.
const RUNNING_BACKEND_STATE: &str = "Running";

/// Why the status of Tailscale could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailscaleStatusError {
    /// Tailscale is not installed: none of the programs is there.
    NotInstalled,
    /// Tailscale is not connected to its tailnet. It is stopped, it starts, or
    /// it waits for a login.
    NotRunning,
    /// The program did not finish within 5 seconds, and was stopped, or another
    /// read took those 5 seconds, and the program was not run.
    TimedOut,
    /// The program printed more than 64 MiB, and was stopped.
    OutputTooLarge,
    /// The program did not start, or it ended with an error. It ends with an
    /// error when the Tailscale service does not run.
    Failed {
        /// What failed. It holds nothing the program printed.
        error_detail: String,
    },
    /// The output is not a status that koshi can read: it is cut, or a field
    /// that koshi needs is absent or has another type.
    Unreadable {
        /// The version of Tailscale, when the output names it.
        tailscale_version: Option<String>,
    },
}

impl fmt::Display for TailscaleStatusError {
    /// One line with no end punctuation. Example: `koshi cannot read the status
    /// of Tailscale 1.90.1`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TailscaleStatusError::NotInstalled => formatter.write_str("Tailscale is not installed"),
            TailscaleStatusError::NotRunning => formatter.write_str("Tailscale is not running"),
            TailscaleStatusError::TimedOut => {
                formatter.write_str("Tailscale did not give its status within 5 seconds")
            }
            TailscaleStatusError::OutputTooLarge => {
                formatter.write_str("the status of Tailscale is larger than 64 MiB")
            }
            TailscaleStatusError::Failed { error_detail } => write!(
                formatter,
                "Tailscale gave no status ({error_detail}); check that it is running"
            ),
            TailscaleStatusError::Unreadable {
                tailscale_version: Some(tailscale_version),
            } => write!(
                formatter,
                "koshi cannot read the status of Tailscale {tailscale_version}"
            ),
            TailscaleStatusError::Unreadable {
                tailscale_version: None,
            } => formatter.write_str("koshi cannot read the status of Tailscale"),
        }
    }
}

impl std::error::Error for TailscaleStatusError {}

/// One device of the tailnet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleDevice {
    /// The id that Tailscale gives the device (`ID`). Never empty for a device
    /// of [`TailscaleStatus::other_devices`].
    pub node_id: String,
    /// The whole name of the device with no dot at its end, such as
    /// `laptop.example-tailnet.ts.net`. `None` when Tailscale gives no name, or
    /// one that [`is_shareable_host_name`] refuses; only an address finds that
    /// device.
    pub dns_name: Option<String>,
    /// The addresses of the device in the tailnet.
    pub ip_addresses: Vec<IpAddr>,
    /// The login of the owner, such as `bob@example.com`, for messages only.
    /// `None` when the status names no login for the owner.
    pub owner_login_name: Option<String>,
    /// The number Tailscale gives the owner (`UserID`). 0 names nobody.
    owner_user_id: i64,
    /// Whether the device has a tag. The tag owns the device then, whatever
    /// `owner_user_id` says.
    is_tagged: bool,
}

impl TailscaleDevice {
    /// Whether one person owns both devices: neither has a tag, and both have
    /// the same `UserID`, which is not 0.
    #[must_use]
    pub fn has_same_owner_as(&self, other_device: &TailscaleDevice) -> bool {
        !self.is_tagged
            && !other_device.is_tagged
            && self.owner_user_id != 0
            && self.owner_user_id == other_device.owner_user_id
    }

    /// The first label of the whole name: `laptop` for
    /// `laptop.example-tailnet.ts.net`.
    #[must_use]
    pub fn get_machine_name(&self) -> Option<&str> {
        self.dns_name.as_deref()?.split('.').next()
    }

    /// The name that a person on `other_device` types for this device: the
    /// machine name when one person owns both devices
    /// ([`has_same_owner_as`](Self::has_same_owner_as)), else the whole name.
    /// `None` for a device with no name.
    #[must_use]
    pub fn find_name_on_device(&self, other_device: &TailscaleDevice) -> Option<&str> {
        if self.has_same_owner_as(other_device) {
            self.get_machine_name()
        } else {
            self.dns_name.as_deref()
        }
    }

    /// Whether `device_name` is the whole name of the device, in any case. A
    /// name with one label is a machine name, never a whole name.
    fn has_dns_name(&self, device_name: &str) -> bool {
        device_name.contains('.')
            && self
                .dns_name
                .as_deref()
                .is_some_and(|dns_name| dns_name.eq_ignore_ascii_case(device_name))
    }

    /// Whether `device_name` is the machine name of the device, in any case.
    fn has_machine_name(&self, device_name: &str) -> bool {
        self.get_machine_name()
            .is_some_and(|machine_name| machine_name.eq_ignore_ascii_case(device_name))
    }
}

/// Why a word names no device that may be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TailscaleDeviceLookupError<'status> {
    /// No device has this name or address.
    NotFound,
    /// The word names this machine.
    ThisMachine,
    /// The word is not enough to name one device of the owner of this machine.
    /// The whole name is.
    NeedsWholeName {
        /// The devices that the word can mean, at least one: the devices of the
        /// owner of this machine when there are several, else the devices of
        /// other owners.
        devices: Vec<&'status TailscaleDevice>,
    },
}

/// The refusal of `device_word`, which can mean each of `devices` and names none
/// of them ([`TailscaleDeviceLookupError::NeedsWholeName`]), with what to type for
/// each whole name.
///
/// `machine_name` is what the text calls this machine. `purpose_text` starts the
/// next step, such as `To let it in`. `format_argument` gives what a person types
/// for one whole name, such as `--tailscale laptop.example-tailnet.ts.net`.
///
/// Example: `laptop (eve@example.com) and desk do not have the same owner in
/// Tailscale. To let it in, give its whole name: \`--tailscale
/// laptop.other-tailnet.ts.net\``.
///
/// # Errors
/// The fact alone, when none of `devices` has a whole name.
pub fn format_unclear_device_refusal(
    device_word: &str,
    devices: &[&TailscaleDevice],
    machine_name: &str,
    purpose_text: &str,
    format_argument: impl Fn(&str) -> String,
) -> Result<String, String> {
    let device_fact = match devices {
        [device] => {
            let owner_note = match &device.owner_login_name {
                Some(owner_login_name) => format!(" ({owner_login_name})"),
                None => String::new(),
            };
            format!(
                "{device_word}{owner_note} and {machine_name} do not have the same owner in Tailscale"
            )
        }
        _ => format!("several Tailscale devices are named {device_word}"),
    };
    let typed_arguments: Vec<String> = devices
        .iter()
        .filter_map(|device| device.dns_name.as_deref())
        .map(|dns_name| format!("`{}`", format_argument(dns_name)))
        .collect();
    if typed_arguments.is_empty() {
        return Err(device_fact);
    }
    Ok(format!(
        "{device_fact}. {purpose_text}, give its whole name: {}",
        typed_arguments.join(" or ")
    ))
}

/// One read of the status of a running Tailscale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleStatus {
    /// Whether Tailscale has a network interface on this machine (`TUN`).
    /// `false` in userspace mode: this machine then has none of its Tailscale
    /// addresses, and a connection from the tailnet arrives from loopback.
    pub has_network_interface: bool,
    /// This machine.
    pub this_device: TailscaleDevice,
    /// Every other device of the status that has an id.
    pub other_devices: Vec<TailscaleDevice>,
}

impl TailscaleStatus {
    /// The other device that holds `ip_address`. An IPv4 address inside an IPv6
    /// one, such as `::ffff:100.101.102.104`, counts as the IPv4 address.
    /// `None` for an address of this machine.
    #[must_use]
    pub fn find_device_by_address(&self, ip_address: IpAddr) -> Option<&TailscaleDevice> {
        let ip_address = ip_address.to_canonical();
        self.other_devices
            .iter()
            .find(|device| device.ip_addresses.contains(&ip_address))
    }

    /// The other device that `host_text`, the host of a saved address, leads to.
    /// An IP address gives the device that holds it, of any owner. A name gives
    /// what [`find_device_by_word`](Self::find_device_by_word) gives.
    ///
    /// Example: `100.101.102.103` and `desk.example-tailnet.ts.net` give
    /// `desk`, and `192.0.2.20` gives `None`.
    #[must_use]
    pub fn find_device_by_host(&self, host_text: &str) -> Option<&TailscaleDevice> {
        match host_text.parse::<IpAddr>() {
            Ok(ip_address) => self.find_device_by_address(ip_address),
            Err(_) => self.find_device_by_word(host_text).ok(),
        }
    }

    /// The other device that `device_word`, typed by a person, names.
    ///
    /// `device_word` is a whole name, a machine name or a Tailscale address.
    /// Names match in any case, and one dot at the end is ignored. A machine
    /// name or an address names only a device of the owner of this machine
    /// ([`TailscaleDevice::has_same_owner_as`]). A whole name names a device of
    /// any owner.
    ///
    /// Example: `laptop` gives the laptop of the owner of this machine, also
    /// when another person shares a `laptop` with them.
    ///
    /// # Errors
    /// [`TailscaleDeviceLookupError::ThisMachine`] for a name or an address of
    /// this machine, [`TailscaleDeviceLookupError::NeedsWholeName`] when only
    /// devices of other owners match, or several devices of the same owner, and
    /// [`TailscaleDeviceLookupError::NotFound`] when no device matches.
    pub fn find_device_by_word(
        &self,
        device_word: &str,
    ) -> Result<&TailscaleDevice, TailscaleDeviceLookupError<'_>> {
        let matching_devices: Vec<&TailscaleDevice> = match device_word.parse::<IpAddr>() {
            Ok(ip_address) => {
                if self
                    .this_device
                    .ip_addresses
                    .contains(&ip_address.to_canonical())
                {
                    return Err(TailscaleDeviceLookupError::ThisMachine);
                }
                self.find_device_by_address(ip_address)
                    .into_iter()
                    .collect()
            }
            Err(_) => {
                let device_name = device_word.strip_suffix('.').unwrap_or(device_word);
                if let Some(device) = self
                    .other_devices
                    .iter()
                    .find(|device| device.has_dns_name(device_name))
                {
                    return Ok(device);
                }
                if self.this_device.has_dns_name(device_name)
                    || self.this_device.has_machine_name(device_name)
                {
                    return Err(TailscaleDeviceLookupError::ThisMachine);
                }
                self.other_devices
                    .iter()
                    .filter(|device| device.has_machine_name(device_name))
                    .collect()
            }
        };
        let same_owner_devices: Vec<&TailscaleDevice> = matching_devices
            .iter()
            .copied()
            .filter(|device| device.has_same_owner_as(&self.this_device))
            .collect();
        match same_owner_devices.as_slice() {
            [device] => Ok(device),
            [] if matching_devices.is_empty() => Err(TailscaleDeviceLookupError::NotFound),
            [] => Err(TailscaleDeviceLookupError::NeedsWholeName {
                devices: matching_devices,
            }),
            _ => Err(TailscaleDeviceLookupError::NeedsWholeName {
                devices: same_owner_devices,
            }),
        }
    }
}

/// Read the status of the Tailscale on this machine, with one run of
/// `tailscale status --json`.
///
/// One read runs at a time in this process, and the wait for the read before it
/// counts in the 5 seconds of a call. The status is never older than the call.
///
/// The program is `tailscale` on `PATH`. On macOS, when there is none, it is
/// `/Applications/Tailscale.app/Contents/MacOS/Tailscale`.
///
/// # Errors
/// Each [`TailscaleStatusError`] states its condition.
pub fn read_tailscale_status() -> Result<TailscaleStatus, TailscaleStatusError> {
    read_status_in_turn(
        &STATUS_READ_TURN,
        TAILSCALE_PROGRAMS,
        Instant::now() + STATUS_READ_TIMEOUT_DURATION,
    )
}

/// Take `status_read_turn`, then read the status from the first of
/// `program_names` that exists. The wait and all the programs together have
/// until `deadline`.
///
/// # Errors
/// [`TailscaleStatusError::TimedOut`] with no program run when the wait ends at
/// `deadline` or after it, [`TailscaleStatusError::NotInstalled`] when no program exists, and
/// what [`read_status_of_command`] gives.
fn read_status_in_turn(
    status_read_turn: &Mutex<()>,
    program_names: &[&str],
    deadline: Instant,
) -> Result<TailscaleStatus, TailscaleStatusError> {
    let _status_read_turn = status_read_turn
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if Instant::now() >= deadline {
        return Err(TailscaleStatusError::TimedOut);
    }
    for program_name in program_names {
        let status_result = read_status_of_command(build_status_command(program_name), deadline);
        if status_result != Err(TailscaleStatusError::NotInstalled) {
            return status_result;
        }
    }
    Err(TailscaleStatusError::NotInstalled)
}

/// The command `<program_name> status --json`. `TAILSCALE_BE_CLI=1` makes the
/// program of the macOS app run as a command, with no window.
fn build_status_command(program_name: &str) -> Command {
    let mut status_command = Command::new(program_name);
    status_command
        .args(["status", "--json"])
        .env("TAILSCALE_BE_CLI", "1");
    status_command
}

/// Run `status_command` until `deadline` and read the status it prints.
///
/// # Errors
/// [`TailscaleStatusError::NotInstalled`] when the program does not exist, the
/// error of a run that failed, and what [`parse_tailscale_status`] gives.
fn read_status_of_command(
    status_command: Command,
    deadline: Instant,
) -> Result<TailscaleStatus, TailscaleStatusError> {
    let status_bytes = run_tool_by_deadline(
        status_command,
        "tailscale",
        None,
        MAX_STATUS_BYTE_COUNT,
        deadline,
    )
    .map_err(|run_error| match run_error {
        ToolRunError::NotStarted {
            error_kind: ErrorKind::NotFound,
            ..
        } => TailscaleStatusError::NotInstalled,
        ToolRunError::TimedOut => TailscaleStatusError::TimedOut,
        ToolRunError::OutputTooLarge => TailscaleStatusError::OutputTooLarge,
        ToolRunError::NotStarted { error_detail, .. } | ToolRunError::Failed { error_detail } => {
            TailscaleStatusError::Failed { error_detail }
        }
    })?;
    parse_tailscale_status(&status_bytes)
}

/// The fields koshi reads from the output of `tailscale status --json`. An
/// absent field is an error, except `Tags`: Tailscale leaves it out for a
/// device with no tag. Tailscale writes an empty list or map as `null`.
#[derive(Deserialize)]
struct StatusDocument {
    #[serde(rename = "BackendState")]
    backend_state: String,
    #[serde(rename = "TUN")]
    has_network_interface: bool,
    #[serde(rename = "Self")]
    this_device: DeviceDocument,
    #[serde(rename = "Peer", deserialize_with = "deserialize_null_as_empty")]
    device_by_public_key: BTreeMap<String, DeviceDocument>,
    #[serde(rename = "User", deserialize_with = "deserialize_null_as_empty")]
    user_by_id: BTreeMap<i64, UserDocument>,
}

/// One device, as `Self` and each value of `Peer` write it.
#[derive(Deserialize)]
struct DeviceDocument {
    #[serde(rename = "ID")]
    node_id: String,
    #[serde(rename = "DNSName")]
    dns_name: String,
    #[serde(
        rename = "TailscaleIPs",
        deserialize_with = "deserialize_null_as_empty"
    )]
    ip_addresses: Vec<IpAddr>,
    #[serde(rename = "UserID")]
    owner_user_id: i64,
    #[serde(rename = "Tags", default)]
    tags: Option<Vec<IgnoredAny>>,
}

/// One value of `User`.
#[derive(Deserialize)]
struct UserDocument {
    #[serde(rename = "LoginName")]
    login_name: String,
}

/// The version alone, read from an output that is no [`StatusDocument`].
#[derive(Deserialize)]
struct VersionDocument {
    #[serde(rename = "Version")]
    tailscale_version: String,
}

/// The value of a field, or the empty value of its type for `null`.
fn deserialize_null_as_empty<'de, FieldDeserializer, Field>(
    field_deserializer: FieldDeserializer,
) -> Result<Field, FieldDeserializer::Error>
where
    FieldDeserializer: Deserializer<'de>,
    Field: Deserialize<'de> + Default,
{
    Option::<Field>::deserialize(field_deserializer).map(Option::unwrap_or_default)
}

/// Read `status_bytes`, the output of `tailscale status --json`. Fields koshi
/// does not know are ignored. A device with an empty `ID` is left out.
///
/// # Errors
/// [`TailscaleStatusError::Unreadable`] when the output is cut, or a field that
/// koshi needs is absent or has another type, and
/// [`TailscaleStatusError::NotRunning`] when its `BackendState` is not
/// `Running`.
pub fn parse_tailscale_status(
    status_bytes: &[u8],
) -> Result<TailscaleStatus, TailscaleStatusError> {
    let status_document: StatusDocument =
        serde_json::from_slice(status_bytes).map_err(|_| TailscaleStatusError::Unreadable {
            tailscale_version: serde_json::from_slice::<VersionDocument>(status_bytes)
                .ok()
                .map(|version_document| {
                    sanitize_reported_text(&version_document.tailscale_version)
                }),
        })?;
    if status_document.backend_state != RUNNING_BACKEND_STATE {
        return Err(TailscaleStatusError::NotRunning);
    }
    let user_by_id = status_document.user_by_id;
    Ok(TailscaleStatus {
        has_network_interface: status_document.has_network_interface,
        this_device: build_device(status_document.this_device, &user_by_id),
        other_devices: status_document
            .device_by_public_key
            .into_values()
            .filter(|device_document| !device_document.node_id.is_empty())
            .map(|device_document| build_device(device_document, &user_by_id))
            .collect(),
    })
}

/// The device that `device_document` describes, with the login of its owner
/// from `user_by_id`.
fn build_device(
    device_document: DeviceDocument,
    user_by_id: &BTreeMap<i64, UserDocument>,
) -> TailscaleDevice {
    let dns_name = device_document
        .dns_name
        .strip_suffix('.')
        .unwrap_or(&device_document.dns_name);
    TailscaleDevice {
        dns_name: is_shareable_host_name(dns_name).then(|| dns_name.to_string()),
        node_id: device_document.node_id,
        ip_addresses: device_document.ip_addresses,
        owner_login_name: user_by_id
            .get(&device_document.owner_user_id)
            .map(|user_document| sanitize_reported_text(&user_document.login_name)),
        owner_user_id: device_document.owner_user_id,
        is_tagged: device_document.tags.is_some_and(|tags| !tags.is_empty()),
    }
}
