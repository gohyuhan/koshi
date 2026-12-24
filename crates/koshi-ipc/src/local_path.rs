//! The JSON form of a path of this machine in a control-plane message.
//!
//! A path that is valid Unicode is a string: `"/home/user/koshi.kdl"`. Any
//! other path is the array of its units, which are bytes on Unix and UTF-16
//! code units on Windows: `/tmp/` and the byte `0xff` are
//! `[47,116,109,112,47,255]`. Each path reads back as it was.
//!
//! A `PathBuf` field takes `#[serde(with = "crate::local_path")]`. An
//! `Option<PathBuf>` field takes
//! `#[serde(with = "crate::local_path::optional")]`, and a message without the
//! field does not decode. With `default` added, an absent field reads as
//! `None`.

use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(windows)]
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[cfg(test)]
mod tests;

/// One unit of a path of this machine.
#[cfg(unix)]
type PathUnit = u8;
/// One unit of a path of this machine.
#[cfg(windows)]
type PathUnit = u16;

/// The two JSON forms of a path.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum LocalPathForm {
    /// A path that is valid Unicode.
    Text(String),
    /// The units of any other path.
    Units(Vec<PathUnit>),
}

impl LocalPathForm {
    /// The form `local_path` is written in.
    fn from_path(local_path: &Path) -> LocalPathForm {
        if let Some(path_text) = local_path.to_str() {
            return LocalPathForm::Text(path_text.to_string());
        }
        #[cfg(unix)]
        let path_units = local_path.as_os_str().as_bytes().to_vec();
        #[cfg(windows)]
        let path_units = local_path.as_os_str().encode_wide().collect();
        LocalPathForm::Units(path_units)
    }

    /// The path this form was written from.
    fn into_path(self) -> PathBuf {
        match self {
            LocalPathForm::Text(path_text) => PathBuf::from(path_text),
            #[cfg(unix)]
            LocalPathForm::Units(path_units) => PathBuf::from(OsString::from_vec(path_units)),
            #[cfg(windows)]
            LocalPathForm::Units(path_units) => PathBuf::from(OsString::from_wide(&path_units)),
        }
    }
}

/// Write `local_path` as the module states.
///
/// # Errors
/// What `serializer` reports.
pub fn serialize<S: Serializer>(local_path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
    LocalPathForm::from_path(local_path).serialize(serializer)
}

/// Read a path that [`serialize`] wrote.
///
/// # Errors
/// A value that is neither a string nor an array of path units.
pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PathBuf, D::Error> {
    LocalPathForm::deserialize(deserializer).map(LocalPathForm::into_path)
}

/// The same JSON form for a path that can be missing. `None` is `null`.
pub mod optional {
    use super::{Deserialize, Deserializer, LocalPathForm, PathBuf, Serialize, Serializer};

    /// Write `local_path` as [`super::serialize`] does, and `None` as `null`.
    ///
    /// # Errors
    /// What `serializer` reports.
    pub fn serialize<S: Serializer>(
        local_path: &Option<PathBuf>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        local_path
            .as_deref()
            .map(LocalPathForm::from_path)
            .serialize(serializer)
    }

    /// Read a path that [`serialize`] wrote.
    ///
    /// # Errors
    /// A value that is not `null`, a string or an array of path units.
    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<PathBuf>, D::Error> {
        let path_form = Option::<LocalPathForm>::deserialize(deserializer)?;
        Ok(path_form.map(LocalPathForm::into_path))
    }
}
