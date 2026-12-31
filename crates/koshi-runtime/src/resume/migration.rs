//! Ordered conversion of released resume bodies into the current shape.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::num::NonZeroU32;
use std::time::SystemTime;

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Number, Value};

use koshi_core::geometry::{PaneArea, Size};
use koshi_core::ids::{ClientId, PaneId, SessionId, TabId};
use koshi_core::naming::{generate_name, NameKind};
use koshi_core::notification::{NotificationQueue, NotificationQueueOwner, NotificationSeverity};
use koshi_session::client::compute_default_pane_area_size;
use koshi_session::session::state::{
    compute_floating_layout_size, Session, DEFAULT_LAST_PANE_AREA,
};
use koshi_storage::error::StorageError;
use koshi_terminal::engine::{
    GraphicsEvent, GraphicsTransportState, ResumeFormat5SynchronizedOutputTransport,
};
use koshi_terminal::state::ResumeFormat4TerminalState;
use koshi_terminal::state::TerminalState;

use super::{
    CarriedPaneState, CarriedQuit, ResumeBody, RESUME_FORMAT,
    SESSION_NOT_RESTORED_NOTIFICATION_TEXT,
};
use crate::runtime::saved_view::SavedViewStore;

/// A pane state in the shape resume format 4 writes: the fields of
/// [`ResumeFormat5CarriedPaneState`], with every grid row and history line of
/// its terminal state stored as a list of JSON cells, and its terminal modes
/// without insert mode.
#[derive(Deserialize)]
struct ResumeFormat4CarriedPaneState {
    terminal_state: ResumeFormat4TerminalState,
    undecoded_bytes: Vec<u8>,
    #[serde(deserialize_with = "super::deserialize_graphics_events")]
    graphics_events: Vec<GraphicsEvent>,
    graphics_transport: Option<GraphicsTransportState>,
    synchronized_output: Option<ResumeFormat5SynchronizedOutputTransport>,
}

impl ResumeFormat4CarriedPaneState {
    /// The same pane state, with its terminal state's rows encoded and its
    /// synchronized-output group converted
    /// ([`ResumeFormat5SynchronizedOutputTransport::into_synchronized_output_transport`]).
    fn into_carried_pane_state(self) -> CarriedPaneState {
        CarriedPaneState {
            terminal_state: self.terminal_state.into_terminal_state(),
            undecoded_bytes: self.undecoded_bytes,
            graphics_events: self.graphics_events,
            graphics_transport: self.graphics_transport,
            synchronized_output: self
                .synchronized_output
                .map(ResumeFormat5SynchronizedOutputTransport::into_synchronized_output_transport),
        }
    }
}

/// A pane state in the shape resume format 5 writes: the fields of
/// [`CarriedPaneState`], with a synchronized-output group that holds no read
/// time for the chunks among its bytes.
#[derive(Deserialize)]
struct ResumeFormat5CarriedPaneState {
    terminal_state: TerminalState,
    undecoded_bytes: Vec<u8>,
    #[serde(deserialize_with = "super::deserialize_graphics_events")]
    graphics_events: Vec<GraphicsEvent>,
    graphics_transport: Option<GraphicsTransportState>,
    synchronized_output: Option<ResumeFormat5SynchronizedOutputTransport>,
}

impl ResumeFormat5CarriedPaneState {
    /// The same pane state, with its synchronized-output group converted
    /// ([`ResumeFormat5SynchronizedOutputTransport::into_synchronized_output_transport`]).
    fn into_carried_pane_state(self) -> CarriedPaneState {
        CarriedPaneState {
            terminal_state: self.terminal_state,
            undecoded_bytes: self.undecoded_bytes,
            graphics_events: self.graphics_events,
            graphics_transport: self.graphics_transport,
            synchronized_output: self
                .synchronized_output
                .map(ResumeFormat5SynchronizedOutputTransport::into_synchronized_output_transport),
        }
    }
}

struct ParsedJsonObject<'a> {
    json_fields: BTreeMap<String, &'a RawValue>,
    repeated_json_field_names: BTreeSet<String>,
}

impl<'de> Deserialize<'de> for ParsedJsonObject<'de> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ParsedJsonObjectVisitor;

        impl<'de> Visitor<'de> for ParsedJsonObjectVisitor {
            type Value = ParsedJsonObject<'de>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map_access: A,
            ) -> Result<Self::Value, A::Error> {
                let mut json_fields = BTreeMap::new();
                let mut repeated_json_field_names = BTreeSet::new();
                while let Some((field_name, raw_field)) =
                    map_access.next_entry::<String, &'de RawValue>()?
                {
                    if json_fields.insert(field_name.clone(), raw_field).is_some() {
                        repeated_json_field_names.insert(field_name);
                    }
                }
                Ok(ParsedJsonObject {
                    json_fields,
                    repeated_json_field_names,
                })
            }
        }

        deserializer.deserialize_map(ParsedJsonObjectVisitor)
    }
}

/// The JSON field names whose array values pass through a migration as the
/// original text, without a parse into one JSON number per byte.
const OPAQUE_BYTE_ARRAY_FIELD_NAMES: [&str; 4] =
    ["rgba", "rgba_bytes", "indices", "pixel_register_indices"];

struct OpaqueByteArraySeed<'storage, 'de> {
    opaque_byte_arrays: &'storage mut Vec<&'de RawValue>,
}

impl<'de> DeserializeSeed<'de> for OpaqueByteArraySeed<'_, 'de> {
    type Value = Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct OpaqueByteArrayVisitor<'storage, 'de> {
            opaque_byte_arrays: &'storage mut Vec<&'de RawValue>,
        }

        impl<'de> Visitor<'de> for OpaqueByteArrayVisitor<'_, 'de> {
            type Value = Value;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("JSON with unique object fields")
            }

            fn visit_bool<E: de::Error>(self, is_true: bool) -> Result<Value, E> {
                Ok(Value::Bool(is_true))
            }

            fn visit_i64<E: de::Error>(self, number: i64) -> Result<Value, E> {
                Ok(Value::Number(number.into()))
            }

            fn visit_u64<E: de::Error>(self, number: u64) -> Result<Value, E> {
                Ok(Value::Number(number.into()))
            }

            fn visit_f64<E: de::Error>(self, number: f64) -> Result<Value, E> {
                Number::from_f64(number)
                    .map(Value::Number)
                    .ok_or_else(|| E::custom("JSON number is not finite"))
            }

            fn visit_str<E: de::Error>(self, string: &str) -> Result<Value, E> {
                Ok(Value::String(string.to_string()))
            }

            fn visit_string<E: de::Error>(self, string: String) -> Result<Value, E> {
                Ok(Value::String(string))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Value, A::Error> {
                let mut json_values = Vec::new();
                while let Some(json_value) = sequence.next_element_seed(OpaqueByteArraySeed {
                    opaque_byte_arrays: self.opaque_byte_arrays,
                })? {
                    json_values.push(json_value);
                }
                Ok(Value::Array(json_values))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map_access: A) -> Result<Value, A::Error> {
                let mut json_fields = Map::new();
                while let Some(field_name) = map_access.next_key::<String>()? {
                    let json_field = if OPAQUE_BYTE_ARRAY_FIELD_NAMES.contains(&field_name.as_str())
                    {
                        let raw_field = map_access.next_value::<&'de RawValue>()?;
                        if raw_field.get().trim_start().starts_with('[') {
                            let array_index = self.opaque_byte_arrays.len();
                            self.opaque_byte_arrays.push(raw_field);
                            Value::Array(vec![Value::Number(Number::from(array_index as u64))])
                        } else {
                            parse_json_fragment(raw_field.get(), self.opaque_byte_arrays)
                                .map_err(de::Error::custom)?
                        }
                    } else {
                        map_access.next_value_seed(OpaqueByteArraySeed {
                            opaque_byte_arrays: self.opaque_byte_arrays,
                        })?
                    };
                    if json_fields.insert(field_name.clone(), json_field).is_some() {
                        return Err(de::Error::custom(format!(
                            "duplicate JSON field {field_name}"
                        )));
                    }
                }
                Ok(Value::Object(json_fields))
            }
        }

        deserializer.deserialize_any(OpaqueByteArrayVisitor {
            opaque_byte_arrays: self.opaque_byte_arrays,
        })
    }
}

struct JsonWithOpaqueByteArrays<'a, 'de> {
    json_value: &'a Value,
    opaque_byte_arrays: &'a [&'de RawValue],
}

impl Serialize for JsonWithOpaqueByteArrays<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.json_value {
            Value::Array(json_elements) => {
                let mut sequence = serializer.serialize_seq(Some(json_elements.len()))?;
                for json_element in json_elements {
                    sequence.serialize_element(&Self {
                        json_value: json_element,
                        opaque_byte_arrays: self.opaque_byte_arrays,
                    })?;
                }
                sequence.end()
            }
            Value::Object(json_fields) => {
                let mut json_object = serializer.serialize_map(Some(json_fields.len()))?;
                for (field_name, json_field) in json_fields {
                    let opaque_array =
                        if OPAQUE_BYTE_ARRAY_FIELD_NAMES.contains(&field_name.as_str()) {
                            json_field
                                .as_array()
                                .filter(|array| array.len() == 1)
                                .and_then(|array| array[0].as_u64())
                                .and_then(|array_index| {
                                    self.opaque_byte_arrays.get(array_index as usize)
                                })
                        } else {
                            None
                        };
                    if let Some(raw_array) = opaque_array {
                        json_object.serialize_entry(field_name, raw_array)?;
                    } else {
                        json_object.serialize_entry(
                            field_name,
                            &Self {
                                json_value: json_field,
                                opaque_byte_arrays: self.opaque_byte_arrays,
                            },
                        )?;
                    }
                }
                json_object.end()
            }
            json_scalar => json_scalar.serialize(serializer),
        }
    }
}

fn parse_json_fragment<'de>(
    json_text: &'de str,
    opaque_byte_arrays: &mut Vec<&'de RawValue>,
) -> Result<Value, serde_json::Error> {
    let mut deserializer = serde_json::Deserializer::from_str(json_text);
    let json_value = OpaqueByteArraySeed { opaque_byte_arrays }.deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(json_value)
}

fn build_invalid_resume_error(error_detail: impl Into<String>) -> StorageError {
    StorageError::Corrupt {
        detail: error_detail.into(),
    }
}

fn get_json_object<'a>(
    json_value: &'a mut Value,
    json_path: &str,
) -> Result<&'a mut Map<String, Value>, StorageError> {
    json_value
        .as_object_mut()
        .ok_or_else(|| build_invalid_resume_error(format!("{json_path} must be an object")))
}

fn get_required_json_field<'a>(
    json_fields: &'a mut Map<String, Value>,
    field_name: &str,
    json_path: &str,
) -> Result<&'a mut Value, StorageError> {
    json_fields
        .get_mut(field_name)
        .ok_or_else(|| build_invalid_resume_error(format!("{json_path}.{field_name} is missing")))
}

fn remove_required_json_field(
    json_fields: &mut Map<String, Value>,
    field_name: &str,
    json_path: &str,
) -> Result<Value, StorageError> {
    json_fields
        .remove(field_name)
        .ok_or_else(|| build_invalid_resume_error(format!("{json_path}.{field_name} is missing")))
}

fn rename_json_field(
    json_fields: &mut Map<String, Value>,
    previous_field_name: &str,
    current_field_name: &str,
) {
    if let Some(json_field) = json_fields.remove(previous_field_name) {
        json_fields.insert(current_field_name.to_string(), json_field);
    }
}

fn rename_json_fields(json_fields: &mut Map<String, Value>, field_names: &[(&str, &str)]) {
    for &(previous_field_name, current_field_name) in field_names {
        rename_json_field(json_fields, previous_field_name, current_field_name);
    }
}

fn migrate_json_object_members(
    json_value: &mut Value,
    json_path: &str,
    mut migrate_child: impl FnMut(&mut Value, &str) -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    for (field_name, json_child) in get_json_object(json_value, json_path)? {
        migrate_child(json_child, &format!("{json_path}.{field_name}"))?;
    }
    Ok(())
}

fn migrate_json_array_elements(
    json_value: &mut Value,
    json_path: &str,
    mut migrate_child: impl FnMut(&mut Value, &str) -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    let json_children = json_value
        .as_array_mut()
        .ok_or_else(|| build_invalid_resume_error(format!("{json_path} must be an array")))?;
    for (child_index, json_child) in json_children.iter_mut().enumerate() {
        migrate_child(json_child, &format!("{json_path}[{child_index}]"))?;
    }
    Ok(())
}

/// The top-level field names of a resume body saved at one format.
struct ResumeBodyFieldNames {
    /// The name of the field that holds the sessions, keyed by session id.
    sessions_field_name: &'static str,
    /// The name of the field that holds each pane's saved state, keyed by pane
    /// id.
    pane_states_field_name: &'static str,
    /// The name of the field that holds the carried quit.
    carried_quit_field_name: &'static str,
    /// The names of the other fields that hold one entry per pane, keyed by
    /// pane id. Each pane's entries pass through the steps together with its
    /// saved state.
    ancillary_pane_field_names: &'static [&'static str],
}

/// The field names of a body saved at formats 1 through 3.
const FORMAT_ONE_TO_THREE_BODY_FIELD_NAMES: ResumeBodyFieldNames = ResumeBodyFieldNames {
    sessions_field_name: "sessions",
    pane_states_field_name: "engines",
    carried_quit_field_name: "quit",
    ancillary_pane_field_names: &[
        "undecoded",
        "graphics_events",
        "graphics_transport",
        "synchronized_output",
    ],
};

/// The field names of a body saved at format 4 or newer.
const FORMAT_FOUR_AND_LATER_BODY_FIELD_NAMES: ResumeBodyFieldNames = ResumeBodyFieldNames {
    sessions_field_name: "session_by_id",
    pane_states_field_name: "carried_pane_state_by_pane_id",
    carried_quit_field_name: "carried_quit",
    ancillary_pane_field_names: &[],
};

/// The oldest format whose saved pane states hold every field of
/// [`CarriedPaneState`]. A pane state saved at this format decodes as a
/// [`ResumeFormat4CarriedPaneState`] with no JSON step.
const OLDEST_FORMAT_WITH_CURRENT_PANE_FIELDS: u32 = 4;

/// The oldest format whose saved pane states hold a [`TerminalState`] in
/// its current shape. A pane state saved at this format decodes as a
/// [`ResumeFormat5CarriedPaneState`].
const OLDEST_FORMAT_WITH_CURRENT_TERMINAL_STATE: u32 = 5;

/// The oldest format whose body carries client records, the saved-view store
/// and the child processes left running.
const OLDEST_FORMAT_WITH_CARRIED_CLIENTS: u32 = 5;

/// The top-level field names of a body saved at `resume_format`.
fn get_resume_body_field_names(resume_format: u32) -> &'static ResumeBodyFieldNames {
    if resume_format <= 3 {
        return &FORMAT_ONE_TO_THREE_BODY_FIELD_NAMES;
    }
    &FORMAT_FOUR_AND_LATER_BODY_FIELD_NAMES
}

pub(super) fn migrate_resume_body(
    source_resume_format: u32,
    raw_resume_body: &str,
) -> Result<ResumeBody, StorageError> {
    if !(1..RESUME_FORMAT).contains(&source_resume_format) {
        return Err(build_invalid_resume_error(format!(
            "resume body format {source_resume_format} is outside the 1 to {} range this build migrates",
            RESUME_FORMAT - 1
        )));
    }
    let body_field_names = get_resume_body_field_names(source_resume_format);
    let root_fields = parse_unique_json_object(raw_resume_body, "body")?;
    let sessions_path = format!("body.{}", body_field_names.sessions_field_name);
    let raw_sessions = root_fields
        .get(body_field_names.sessions_field_name)
        .ok_or_else(|| build_invalid_resume_error(format!("{sessions_path} is missing")))?;
    let sessions = parse_unique_json_object(raw_sessions.get(), &sessions_path)?;
    let pane_states_path = format!("body.{}", body_field_names.pane_states_field_name);
    let raw_pane_states = root_fields
        .get(body_field_names.pane_states_field_name)
        .ok_or_else(|| build_invalid_resume_error(format!("{pane_states_path} is missing")))?;
    let pane_states = parse_json_object_fields(raw_pane_states.get(), &pane_states_path)?;
    let mut ancillary_pane_fields = BTreeMap::new();
    let mut repeated_pane_id_texts = pane_states.repeated_json_field_names;
    for &field_name in body_field_names.ancillary_pane_field_names {
        if let Some(raw_fields) = root_fields.get(field_name) {
            let ancillary_fields_for_panes =
                parse_json_object_fields(raw_fields.get(), field_name)?;
            repeated_pane_id_texts.extend(ancillary_fields_for_panes.repeated_json_field_names);
            ancillary_pane_fields.insert(field_name, ancillary_fields_for_panes.json_fields);
        }
    }
    let carried_quit = root_fields
        .get(body_field_names.carried_quit_field_name)
        .map(|raw_quit| serde_json::from_str::<Option<CarriedQuit>>(raw_quit.get()))
        .transpose()
        .map_err(|parse_error| {
            build_invalid_resume_error(format!("resume body is unreadable: {parse_error}"))
        })?
        .flatten();

    let mut session_by_id = HashMap::with_capacity(sessions.len());
    let mut has_resize_offsets_in_cells = false;
    let mut saved_tab_size_by_tab_id = HashMap::new();
    for (session_key, raw_session) in sessions {
        let migrated_session_bytes = migrate_previous_session_json(
            source_resume_format,
            &session_key,
            raw_session,
            &mut has_resize_offsets_in_cells,
            &mut saved_tab_size_by_tab_id,
        )?;
        let session_id = serde_json::from_value::<SessionId>(Value::String(session_key.clone()))
            .map_err(|parse_error| {
                build_invalid_resume_error(format!(
                    "resume body has invalid session id {session_key}: {parse_error}"
                ))
            })?;
        let migrated_session: Session =
            serde_json::from_slice(&migrated_session_bytes).map_err(|parse_error| {
                build_invalid_resume_error(format!(
                    "migrated session {session_id} is unreadable: {parse_error}"
                ))
            })?;
        if session_by_id.insert(session_id, migrated_session).is_some() {
            return Err(build_invalid_resume_error(format!(
                "resume body has duplicate session id {session_id}"
            )));
        }
    }

    let mut seen_pane_ids = HashSet::new();
    let mut repeated_pane_ids = HashSet::new();
    for pane_id_text in pane_states.json_fields.keys() {
        if let Ok(pane_id) = serde_json::from_value::<PaneId>(Value::String(pane_id_text.clone())) {
            if !seen_pane_ids.insert(pane_id) {
                repeated_pane_ids.insert(pane_id);
            }
        }
    }
    for pane_id_text in repeated_pane_id_texts {
        if let Ok(pane_id) = serde_json::from_value::<PaneId>(Value::String(pane_id_text)) {
            repeated_pane_ids.insert(pane_id);
        }
    }
    let mut carried_pane_state_by_pane_id = HashMap::with_capacity(pane_states.json_fields.len());
    for (pane_id_text, raw_pane_state) in pane_states.json_fields {
        let pane_id = match serde_json::from_value::<PaneId>(Value::String(pane_id_text.clone())) {
            Ok(pane_id) if !repeated_pane_ids.contains(&pane_id) => pane_id,
            _ => {
                tracing::warn!(
                    pane_id_text = %pane_id_text,
                    "a carried pane state is keyed by no pane id or by one named twice; that pane comes back with a blank screen"
                );
                continue;
            }
        };
        match migrate_previous_pane_state(
            source_resume_format,
            &pane_id_text,
            raw_pane_state,
            &ancillary_pane_fields,
        ) {
            Ok(carried_pane_state) => {
                carried_pane_state_by_pane_id.insert(pane_id, carried_pane_state);
            }
            Err(migration_error) => tracing::warn!(
                %pane_id,
                %migration_error,
                "a carried pane state could not be read; that pane comes back with a blank screen"
            ),
        }
    }
    let (saved_view_store, left_running_child_process_ids) =
        if source_resume_format >= OLDEST_FORMAT_WITH_CARRIED_CLIENTS {
            let raw_saved_view_store = root_fields
                .get("saved_view_store")
                .ok_or_else(|| build_invalid_resume_error("body.saved_view_store is missing"))?;
            let raw_left_running_child_process_ids = root_fields
                .get("left_running_child_process_ids")
                .ok_or_else(|| {
                    build_invalid_resume_error("body.left_running_child_process_ids is missing")
                })?;
            let left_running_child_process_ids =
                serde_json::from_str::<Vec<u32>>(raw_left_running_child_process_ids.get())
                    .map_err(|parse_error| {
                        build_invalid_resume_error(format!(
                            "body.left_running_child_process_ids is unreadable: {parse_error}"
                        ))
                    })?;
            (
                migrate_previous_saved_view_store(source_resume_format, raw_saved_view_store)?,
                left_running_child_process_ids,
            )
        } else {
            (SavedViewStore::default(), Vec::new())
        };
    Ok(ResumeBody {
        session_by_id,
        carried_pane_state_by_pane_id,
        carried_quit,
        saved_view_store,
        left_running_child_process_ids,
        download_offers: Vec::new(),
        last_operator_by_pane_id: HashMap::new(),
        last_typist_client_id_by_pane_id: HashMap::new(),
        port_hint_pane_id_by_port: BTreeMap::new(),
        has_resize_offsets_in_cells,
        saved_tab_size_by_tab_id,
    })
}

/// Run every resume step from `source_resume_format` on the saved-view store
/// `raw_saved_view_store` and decode it as a [`SavedViewStore`].
///
/// # Errors
/// Returns an invalid-resume error when the store JSON cannot be read, a step
/// cannot convert it, or the result does not decode.
fn migrate_previous_saved_view_store(
    source_resume_format: u32,
    raw_saved_view_store: &RawValue,
) -> Result<SavedViewStore, StorageError> {
    let saved_view_store_json =
        serde_json::from_str::<Value>(raw_saved_view_store.get()).map_err(|parse_error| {
            build_invalid_resume_error(format!(
                "body.saved_view_store is unreadable: {parse_error}"
            ))
        })?;
    let mut single_store_body = serde_json::json!({
        "session_by_id": {},
        "carried_pane_state_by_pane_id": {},
        "saved_view_store": saved_view_store_json,
    });
    apply_resume_migrations(source_resume_format, &mut single_store_body)?;
    let migrated_saved_view_store = remove_required_json_field(
        get_json_object(&mut single_store_body, "body")?,
        "saved_view_store",
        "body",
    )?;
    serde_json::from_value(migrated_saved_view_store).map_err(|parse_error| {
        build_invalid_resume_error(format!(
            "migrated body.saved_view_store is unreadable: {parse_error}"
        ))
    })
}

/// Run every resume step from `source_resume_format` on the saved session
/// `raw_session`, stored under `session_key`, and hand back the migrated
/// session as JSON bytes in the current [`Session`] shape.
///
/// The size each tab was last solved at goes into `saved_tab_size_by_tab_id`
/// first ([`collect_saved_tab_sizes`]). A session saved at format 4 or older
/// then has its `clients` replaced with `{"client_by_id":{}}` before the first
/// step: the migrated session holds no client. A session saved at format 5
/// keeps its client records.
///
/// # Errors
/// Returns an invalid-resume error when the session JSON cannot be read, is
/// not an object, or a step cannot convert it.
fn migrate_previous_session_json(
    source_resume_format: u32,
    session_key: &str,
    raw_session: &RawValue,
    has_resize_offsets_in_cells: &mut bool,
    saved_tab_size_by_tab_id: &mut HashMap<TabId, Size>,
) -> Result<Vec<u8>, StorageError> {
    let mut opaque_byte_arrays = Vec::new();
    let mut session_json = parse_json_fragment(raw_session.get(), &mut opaque_byte_arrays)
        .map_err(|parse_error| {
            build_invalid_resume_error(format!("resume body is unreadable: {parse_error}"))
        })?;
    let body_field_names = get_resume_body_field_names(source_resume_format);
    let session_fields = get_json_object(
        &mut session_json,
        &format!(
            "body.{}.{session_key}",
            body_field_names.sessions_field_name
        ),
    )?;
    collect_saved_tab_sizes(
        source_resume_format,
        session_fields,
        saved_tab_size_by_tab_id,
    );
    if source_resume_format < OLDEST_FORMAT_WITH_CARRIED_CLIENTS {
        session_fields.insert(
            "clients".to_string(),
            serde_json::json!({"client_by_id": {}}),
        );
    }
    let mut single_session_by_id = Map::new();
    single_session_by_id.insert(session_key.to_string(), session_json);
    let mut body_fields = Map::new();
    body_fields.insert(
        body_field_names.sessions_field_name.to_string(),
        Value::Object(single_session_by_id),
    );
    body_fields.insert(
        body_field_names.pane_states_field_name.to_string(),
        Value::Object(Map::new()),
    );
    let mut single_session_body = Value::Object(body_fields);
    apply_resume_migrations(source_resume_format, &mut single_session_body)?;
    let migrated_session = get_required_json_field(
        get_json_object(&mut single_session_body, "body")?,
        "session_by_id",
        "body",
    )?
    .get_mut(session_key)
    .ok_or_else(|| {
        build_invalid_resume_error(format!("body.session_by_id.{session_key} is missing"))
    })?;
    if rename_cell_resize_offset_keys(migrated_session) {
        *has_resize_offsets_in_cells = true;
    }
    let mut migrated_session_bytes = Vec::new();
    write_migrated_json(
        &mut migrated_session_bytes,
        &JsonWithOpaqueByteArrays {
            json_value: migrated_session,
            opaque_byte_arrays: &opaque_byte_arrays,
        },
    )?;
    Ok(migrated_session_bytes)
}

/// One client record of a format 4 session: the tab it views and the sizes
/// its pane area comes from. Every other field is ignored.
#[derive(Deserialize)]
struct ResumeFormat4ClientView {
    active_tab_id: TabId,
    viewport_size: Size,
    pane_area: Option<PaneArea>,
}

/// Add to `saved_tab_size_by_tab_id` the size each tab of the saved session
/// `session_fields`, saved at `source_resume_format`, was last solved at:
///
/// - Format 5: the tab's `solved_tab_size`. A size with no column or no row
///   is left out.
/// - Format 4: the per-axis minimum pane area of the clients whose
///   `active_tab_id` names the tab. A client's pane area is its
///   `pane_area` size within its `viewport_size`, or its `viewport_size`
///   less two rows ([`compute_default_pane_area_size`]) when `pane_area` is
///   `null`. A `Starving` client adds nothing, and a tab no client views is
///   left out.
/// - Format 3 and older: no tab.
///
/// A tab key that is no tab id, and a size or client record that does not
/// read, is left out.
///
/// Example: format 4 clients viewing tab `T` at `100x30` with `pane_area:
/// null` and at `80x40` with `{"Reported": {"column_count": 80,
/// "row_count": 36}}` give `T` `80x28`.
fn collect_saved_tab_sizes(
    source_resume_format: u32,
    session_fields: &Map<String, Value>,
    saved_tab_size_by_tab_id: &mut HashMap<TabId, Size>,
) {
    match source_resume_format {
        5 => {
            let Some(Value::Object(tab_by_id)) = session_fields.get("tabs") else {
                return;
            };
            for (tab_key, tab_json) in tab_by_id {
                let Ok(tab_id) = serde_json::from_value::<TabId>(Value::String(tab_key.clone()))
                else {
                    continue;
                };
                let Some(solved_tab_size) = tab_json
                    .get("solved_tab_size")
                    .and_then(|size_json| Size::deserialize(size_json).ok())
                else {
                    continue;
                };
                if solved_tab_size.column_count > 0 && solved_tab_size.row_count > 0 {
                    saved_tab_size_by_tab_id.insert(tab_id, solved_tab_size);
                }
            }
        }
        4 => {
            let Some(Value::Object(client_by_id)) = session_fields
                .get("clients")
                .and_then(|clients_json| clients_json.get("client_by_id"))
            else {
                return;
            };
            for client_json in client_by_id.values() {
                let Ok(client_view) = ResumeFormat4ClientView::deserialize(client_json) else {
                    continue;
                };
                let pane_area_size = match client_view.pane_area {
                    None => compute_default_pane_area_size(client_view.viewport_size),
                    Some(PaneArea::Reported(reported_size)) => {
                        reported_size.compute_minimum_axes(client_view.viewport_size)
                    }
                    Some(PaneArea::Starving) => continue,
                };
                saved_tab_size_by_tab_id
                    .entry(client_view.active_tab_id)
                    .and_modify(|tab_size| {
                        *tab_size = tab_size.compute_minimum_axes(pane_area_size)
                    })
                    .or_insert(pane_area_size);
            }
        }
        _ => {}
    }
}

/// The key formats 5 and older write each split weight's resize offset under,
/// in whole cells.
pub(super) const OLD_RESIZE_OFFSET_KEY: &str = "resize_delta";

/// Rename the resize offset key of every split weight in `session_json`'s tab
/// trees and floating pane trees from `resize_delta` to
/// `resize_offset_parts_per_million`, and return whether any weight carried the
/// old key. Every other object in the session is left as it is, including a
/// pane's environment variables.
fn rename_cell_resize_offset_keys(session_json: &mut Value) -> bool {
    let Some(session_fields) = session_json.as_object_mut() else {
        return false;
    };
    let mut has_renamed_key = false;
    if let Some(Value::Object(tab_by_id)) = session_fields.get_mut("tabs") {
        for tab_json in tab_by_id.values_mut() {
            let layout_tree = tab_json
                .as_object_mut()
                .and_then(|tab_fields| tab_fields.get_mut("layout_tree"));
            if let Some(layout_tree) = layout_tree {
                has_renamed_key |= rename_layout_tree_cell_resize_offsets(layout_tree);
            }
        }
    }
    let floating_panes = session_fields
        .get_mut("floating_set")
        .and_then(Value::as_object_mut)
        .and_then(|floating_set_fields| floating_set_fields.get_mut("floating_panes"));
    if let Some(Value::Array(floating_panes)) = floating_panes {
        for floating_pane_json in floating_panes {
            let layout_node = floating_pane_json
                .as_object_mut()
                .and_then(|floating_pane_fields| floating_pane_fields.get_mut("layout_area"))
                .and_then(Value::as_object_mut)
                .and_then(|layout_area_fields| layout_area_fields.get_mut("layout"));
            if let Some(layout_node) = layout_node {
                has_renamed_key |= rename_layout_tree_cell_resize_offsets(layout_node);
            }
        }
    }
    has_renamed_key
}

/// Rename the resize offset key of every weight in `layout_node`'s splits,
/// nested splits included.
pub(super) fn rename_layout_tree_cell_resize_offsets(layout_node: &mut Value) -> bool {
    let Some(split_fields) = layout_node
        .as_object_mut()
        .and_then(|layout_node_fields| layout_node_fields.get_mut("Split"))
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let mut has_renamed_key = false;
    if let Some(Value::Array(size_weights)) = split_fields.get_mut("weights") {
        for size_weight in size_weights {
            let Some(size_weight_fields) = size_weight.as_object_mut() else {
                continue;
            };
            if let Some(cell_resize_offset) = size_weight_fields.remove(OLD_RESIZE_OFFSET_KEY) {
                size_weight_fields.insert(
                    "resize_offset_parts_per_million".to_string(),
                    cell_resize_offset,
                );
                has_renamed_key = true;
            }
        }
    }
    if let Some(Value::Array(children)) = split_fields.get_mut("children") {
        for child in children {
            has_renamed_key |= rename_layout_tree_cell_resize_offsets(child);
        }
    }
    has_renamed_key
}

/// Read the saved pane state `raw_pane_state`, stored under `pane_id_text` in a
/// body saved at `source_resume_format`, as a [`CarriedPaneState`]. A pane
/// state saved at [`OLDEST_FORMAT_WITH_CURRENT_TERMINAL_STATE`] or newer
/// decodes as a [`ResumeFormat5CarriedPaneState`]. A pane state saved at
/// [`OLDEST_FORMAT_WITH_CURRENT_PANE_FIELDS`] decodes as a
/// [`ResumeFormat4CarriedPaneState`]. An older one first passes through every
/// step together with its entries in `ancillary_pane_fields`, then decodes the
/// same way. Decoding encodes every grid row and history line, one at a time,
/// and reads insert mode back off.
///
/// # Errors
/// Returns an invalid-resume error when the pane state cannot be read, a step
/// cannot convert it, or the result does not decode.
fn migrate_previous_pane_state(
    source_resume_format: u32,
    pane_id_text: &str,
    raw_pane_state: &RawValue,
    ancillary_pane_fields: &BTreeMap<&str, BTreeMap<String, &RawValue>>,
) -> Result<CarriedPaneState, StorageError> {
    if source_resume_format >= OLDEST_FORMAT_WITH_CURRENT_TERMINAL_STATE {
        let pane_state_bytes =
            add_missing_terminal_state_fields_to_pane_state(raw_pane_state.get(), pane_id_text)?;
        return serde_json::from_slice::<ResumeFormat5CarriedPaneState>(&pane_state_bytes)
            .map(ResumeFormat5CarriedPaneState::into_carried_pane_state)
            .map_err(|parse_error| {
                build_invalid_resume_error(format!(
                    "pane {pane_id_text} is unreadable: {parse_error}"
                ))
            });
    }
    if source_resume_format >= OLDEST_FORMAT_WITH_CURRENT_PANE_FIELDS {
        let pane_state_bytes =
            add_missing_terminal_state_fields_to_pane_state(raw_pane_state.get(), pane_id_text)?;
        return serde_json::from_slice::<ResumeFormat4CarriedPaneState>(&pane_state_bytes)
            .map(ResumeFormat4CarriedPaneState::into_carried_pane_state)
            .map_err(|parse_error| {
                build_invalid_resume_error(format!(
                    "pane {pane_id_text} is unreadable: {parse_error}"
                ))
            });
    }
    let migrated_pane_bytes = migrate_previous_pane_json(
        source_resume_format,
        pane_id_text,
        raw_pane_state,
        ancillary_pane_fields,
    )?;
    serde_json::from_slice::<ResumeFormat4CarriedPaneState>(&migrated_pane_bytes)
        .map(ResumeFormat4CarriedPaneState::into_carried_pane_state)
        .map_err(|parse_error| {
            build_invalid_resume_error(format!(
                "migrated pane {pane_id_text} is unreadable: {parse_error}"
            ))
        })
}

/// Run every resume step from `source_resume_format` on the saved pane state
/// `raw_pane_state` of the pane stored under `pane_id_text`, together with that
/// pane's entry in each of `ancillary_pane_fields`, and hand back the migrated
/// pane as JSON bytes in the [`ResumeFormat4CarriedPaneState`] shape.
///
/// # Errors
/// Returns an invalid-resume error when the pane JSON cannot be read or a step
/// cannot convert it.
fn migrate_previous_pane_json(
    source_resume_format: u32,
    pane_id_text: &str,
    raw_pane_state: &RawValue,
    ancillary_pane_fields: &BTreeMap<&str, BTreeMap<String, &RawValue>>,
) -> Result<Vec<u8>, StorageError> {
    let mut opaque_byte_arrays = Vec::new();
    let pane_state_json = parse_json_fragment(raw_pane_state.get(), &mut opaque_byte_arrays)
        .map_err(|parse_error| {
            build_invalid_resume_error(format!("pane {pane_id_text} is unreadable: {parse_error}"))
        })?;
    let body_field_names = get_resume_body_field_names(source_resume_format);
    let mut single_pane_state_by_pane_id_text = Map::new();
    single_pane_state_by_pane_id_text.insert(pane_id_text.to_string(), pane_state_json);
    let mut body_fields = Map::new();
    body_fields.insert(
        body_field_names.sessions_field_name.to_string(),
        Value::Object(Map::new()),
    );
    body_fields.insert(
        body_field_names.pane_states_field_name.to_string(),
        Value::Object(single_pane_state_by_pane_id_text),
    );
    for (field_name, pane_fields) in ancillary_pane_fields {
        if let Some(raw_pane_field) = pane_fields.get(pane_id_text) {
            let pane_field = parse_json_fragment(raw_pane_field.get(), &mut opaque_byte_arrays)
                .map_err(|parse_error| {
                    build_invalid_resume_error(format!(
                        "pane {pane_id_text} {field_name} is unreadable: {parse_error}"
                    ))
                })?;
            let mut single_pane_field = Map::new();
            single_pane_field.insert(pane_id_text.to_string(), pane_field);
            body_fields.insert((*field_name).to_string(), Value::Object(single_pane_field));
        }
    }
    let mut single_pane_body = Value::Object(body_fields);
    apply_resume_migrations(source_resume_format, &mut single_pane_body)?;
    let migrated_pane = get_required_json_field(
        get_json_object(&mut single_pane_body, "body")?,
        "carried_pane_state_by_pane_id",
        "body",
    )?
    .get_mut(pane_id_text)
    .ok_or_else(|| {
        build_invalid_resume_error(format!(
            "body.carried_pane_state_by_pane_id.{pane_id_text} is missing"
        ))
    })?;
    insert_missing_terminal_state_fields(migrated_pane, pane_id_text)?;
    let mut migrated_pane_bytes = Vec::new();
    write_migrated_json(
        &mut migrated_pane_bytes,
        &JsonWithOpaqueByteArrays {
            json_value: migrated_pane,
            opaque_byte_arrays: &opaque_byte_arrays,
        },
    )?;
    Ok(migrated_pane_bytes)
}

/// Reads a pane state written before resume format 7, adds the last printed
/// character that format 6 carries, the hyperlink table that format 7 carries,
/// and the closed XTGETTCAP request that format 7 carries, and writes the
/// state back as JSON bytes.
fn add_missing_terminal_state_fields_to_pane_state(
    raw_pane_state: &str,
    pane_id_text: &str,
) -> Result<Vec<u8>, StorageError> {
    let mut opaque_byte_arrays = Vec::new();
    let mut pane_state_json = parse_json_fragment(raw_pane_state, &mut opaque_byte_arrays)
        .map_err(|parse_error| {
            build_invalid_resume_error(format!("pane {pane_id_text} is unreadable: {parse_error}"))
        })?;
    insert_missing_terminal_state_fields(&mut pane_state_json, pane_id_text)?;
    let mut pane_state_bytes = Vec::new();
    write_migrated_json(
        &mut pane_state_bytes,
        &JsonWithOpaqueByteArrays {
            json_value: &pane_state_json,
            opaque_byte_arrays: &opaque_byte_arrays,
        },
    )?;
    Ok(pane_state_bytes)
}

/// Adds the fields a newer format carries to the terminal state of
/// `pane_state`, when that state holds them not: the last printed character
/// that format 6 carries, the empty hyperlink table that format 7 carries, and
/// the closed XTGETTCAP request that format 7 carries.
fn insert_missing_terminal_state_fields(
    pane_state: &mut Value,
    pane_id_text: &str,
) -> Result<(), StorageError> {
    let pane_state_path = format!("pane {pane_id_text}");
    let terminal_state = get_required_json_field(
        get_json_object(pane_state, &pane_state_path)?,
        "terminal_state",
        &pane_state_path,
    )?;
    let terminal_state_object =
        get_json_object(terminal_state, &format!("{pane_state_path}.terminal_state"))?;
    terminal_state_object
        .entry("last_printed_character".to_string())
        .or_insert(Value::Null);
    terminal_state_object
        .entry("hyperlink_table".to_string())
        .or_insert(serde_json::json!({"entries": [], "next_link_number": 1}));
    terminal_state_object
        .entry("is_xtgettcap_request_open".to_string())
        .or_insert(Value::Bool(false));
    terminal_state_object
        .entry("xtgettcap_request_bytes".to_string())
        .or_insert(serde_json::json!([]));
    terminal_state_object
        .entry("is_xtgettcap_request_overflowed".to_string())
        .or_insert(Value::Bool(false));
    Ok(())
}

fn parse_json_object_fields<'a>(
    json_text: &'a str,
    json_path: &str,
) -> Result<ParsedJsonObject<'a>, StorageError> {
    serde_json::from_str(json_text).map_err(|parse_error| {
        build_invalid_resume_error(format!(
            "resume body is unreadable at {json_path}: {parse_error}"
        ))
    })
}

fn parse_unique_json_object<'a>(
    json_text: &'a str,
    json_path: &str,
) -> Result<BTreeMap<String, &'a RawValue>, StorageError> {
    let parsed_json_object = parse_json_object_fields(json_text, json_path)?;
    if let Some(field_name) = parsed_json_object.repeated_json_field_names.first() {
        return Err(build_invalid_resume_error(format!(
            "resume body has duplicate field {json_path}.{field_name}"
        )));
    }
    Ok(parsed_json_object.json_fields)
}

fn write_migrated_json(
    migrated_body_bytes: &mut Vec<u8>,
    json_value: &impl Serialize,
) -> Result<(), StorageError> {
    serde_json::to_writer(migrated_body_bytes, json_value).map_err(|encode_error| {
        build_invalid_resume_error(format!("encode migrated resume body: {encode_error}"))
    })
}

/// Runs the steps from `source_resume_format` up to [`RESUME_FORMAT`] on
/// `resume_body`, in order. Step 1 changes nothing: formats 1 and 2 differ
/// only in their client records, which [`migrate_previous_session_json`]
/// replaces. Step 2 adds the format-3 fields. Step 3 converts format 3 to
/// format 4. Step 4 adds the format-5 floating fields, each session's
/// notification queue and each tab's `solved_tab_size`, and removes each pane
/// record's `lifecycle` and `close_policy`. Step 5 converts each session's
/// floating members, tabs and client views, and each saved view, to format 6
/// ([`migrate_resume_five_to_six`]). Step 6 gives each client record and
/// each saved view its `last_taken_request_id`
/// ([`migrate_resume_six_to_seven`]); [`migrate_previous_pane_state`] inserts
/// the hyperlink table that format 7 adds to each pane state. A body saved at format 3 also gets
/// the step-2 fields before step 3. Steps 2 and 4 add only the fields that are
/// missing.
///
/// # Errors
/// Returns an invalid-resume error when a step cannot convert `resume_body`.
fn apply_resume_migrations(
    source_resume_format: u32,
    resume_body: &mut Value,
) -> Result<(), StorageError> {
    for migration_format in source_resume_format..RESUME_FORMAT {
        match migration_format {
            1 => {}
            2 => migrate_resume_to_format_three_shape(resume_body)?,
            3 => {
                if source_resume_format == 3 {
                    migrate_resume_to_format_three_shape(resume_body)?;
                }
                migrate_resume_three_to_four(resume_body)?;
            }
            4 => migrate_resume_four_to_five(resume_body)?,
            5 => migrate_resume_five_to_six(resume_body)?,
            6 => migrate_resume_six_to_seven(resume_body)?,
            _ => {
                return Err(build_invalid_resume_error(format!(
                    "no resume migration from format {migration_format}"
                )))
            }
        }
    }
    Ok(())
}

/// The 16 VT340 Sixel register colors a format-3 terminal starts with, as RGB
/// bytes. Registers 16 through 255 start black.
const FORMAT_THREE_SIXEL_REGISTER_COLORS: [[u8; 3]; 16] = [
    [0, 0, 0],
    [51, 51, 204],
    [204, 33, 33],
    [51, 204, 51],
    [204, 51, 204],
    [51, 204, 204],
    [204, 204, 51],
    [135, 135, 135],
    [66, 66, 66],
    [84, 84, 153],
    [153, 66, 66],
    [84, 153, 84],
    [153, 84, 153],
    [84, 153, 153],
    [153, 153, 84],
    [204, 204, 204],
];

/// The number of Sixel registers in a format-3 terminal's `sixel_palette`.
const FORMAT_THREE_SIXEL_REGISTER_COUNT: usize = 256;

/// The terminal fields format 3 added, each with the value it takes in a body
/// written before format 3: `cell_size` is `null`, every image list is empty,
/// both next image ids are `1`, `sixel_palette` holds
/// [`FORMAT_THREE_SIXEL_REGISTER_COLORS`] then black registers up to
/// [`FORMAT_THREE_SIXEL_REGISTER_COUNT`], and `shell_integration_state` is
/// `"Prompt"`.
fn build_format_three_terminal_defaults() -> [(&'static str, Value); 10] {
    let mut sixel_register_colors: Vec<Value> = FORMAT_THREE_SIXEL_REGISTER_COLORS
        .iter()
        .map(|register_color| serde_json::json!(register_color))
        .collect();
    sixel_register_colors.resize(
        FORMAT_THREE_SIXEL_REGISTER_COUNT,
        serde_json::json!([0, 0, 0]),
    );
    [
        ("cell_size", Value::Null),
        ("primary_image_placements", serde_json::json!([])),
        ("primary_image_history", serde_json::json!([])),
        ("alternate_image_placements", serde_json::json!([])),
        ("kitty_images", serde_json::json!([])),
        ("image_contents", serde_json::json!([])),
        ("next_image_content_id", serde_json::json!(1)),
        ("next_image_placement_id", serde_json::json!(1)),
        ("sixel_palette", Value::Array(sixel_register_colors)),
        ("shell_integration_state", serde_json::json!("Prompt")),
    ]
}

fn migrate_resume_to_format_three_shape(resume_body: &mut Value) -> Result<(), StorageError> {
    let format_three_terminal_defaults = build_format_three_terminal_defaults();
    let body_fields = get_json_object(resume_body, "body")?;
    let sessions = get_required_json_field(body_fields, "sessions", "body")?;
    migrate_json_object_members(sessions, "body.sessions", |session, session_path| {
        let session_fields = get_json_object(session, session_path)?;
        session_fields.remove("config_snapshot");
        session_fields
            .entry("start_locked")
            .or_insert(Value::Bool(false));
        let panes = get_required_json_field(session_fields, "panes", session_path)?;
        let pane_records_by_id = get_required_json_field(
            get_json_object(panes, "session.panes")?,
            "records",
            "session.panes",
        )?;
        migrate_json_object_members(
            pane_records_by_id,
            "session.panes.records",
            |pane_record, pane_record_path| {
                get_json_object(pane_record, pane_record_path)?.remove("env");
                Ok(())
            },
        )?;
        let tabs = get_required_json_field(session_fields, "tabs", session_path)?;
        migrate_json_object_members(tabs, "session.tabs", |tab, tab_path| {
            let layout =
                get_required_json_field(get_json_object(tab, tab_path)?, "layout", tab_path)?;
            unwrap_layout_children(layout)
        })
    })?;
    let terminal_engines = get_required_json_field(body_fields, "engines", "body")?;
    migrate_json_object_members(
        terminal_engines,
        "body.engines",
        |terminal_engine, engine_path| {
            let engine_fields = get_json_object(terminal_engine, engine_path)?;
            for (field_name, default_value) in &format_three_terminal_defaults {
                engine_fields
                    .entry(*field_name)
                    .or_insert_with(|| default_value.clone());
            }
            engine_fields
                .entry("native_image_coverage")
                .or_insert(Value::Bool(false));
            let modes = get_json_object(
                get_required_json_field(engine_fields, "modes", engine_path)?,
                "terminal.modes",
            )?;
            for mode_name in [
                "sixel_scrolling",
                "sixel_private_color_registers",
                "sixel_cursor_right",
            ] {
                modes.entry(mode_name).or_insert(Value::Bool(false));
            }
            for screen_name in ["primary", "alternate"] {
                let screen = get_required_json_field(engine_fields, screen_name, engine_path)?;
                let screen_fields = get_json_object(screen, screen_name)?;
                if let Some(row_ends) = screen_fields.remove("row_ends") {
                    let row_ends = row_ends.as_array().ok_or_else(|| {
                        build_invalid_resume_error(format!(
                            "{screen_name}.row_ends must be an array"
                        ))
                    })?;
                    let screen_rows = get_required_json_field(screen_fields, "rows", screen_name)?
                        .as_array()
                        .ok_or_else(|| {
                            build_invalid_resume_error(format!(
                                "{screen_name}.rows must be an array"
                            ))
                        })?;
                    if row_ends.len() != screen_rows.len() {
                        return Err(build_invalid_resume_error(format!(
                            "{screen_name} has {} row ends for {} rows",
                            row_ends.len(),
                            screen_rows.len()
                        )));
                    }
                    screen_fields.insert(
                        "row_meta".to_string(),
                        Value::Array(
                            row_ends
                                .iter()
                                .map(|row_end| serde_json::json!({"end": row_end, "prompt": false}))
                                .collect(),
                        ),
                    );
                }
                if let Some(row_metadata) = screen_fields.get_mut("row_meta") {
                    migrate_json_array_elements(row_metadata, "row_meta", |row, row_path| {
                        get_json_object(row, row_path)?
                            .entry("prompt")
                            .or_insert(Value::Bool(false));
                        Ok(())
                    })?;
                }
            }
            let scrollback = get_required_json_field(engine_fields, "scrollback", engine_path)?;
            let retained_lines = get_required_json_field(
                get_json_object(scrollback, "scrollback")?,
                "lines",
                "scrollback",
            )?;
            migrate_json_array_elements(retained_lines, "scrollback.lines", |line, line_path| {
                let scrollback_line_parts = line.as_array_mut().ok_or_else(|| {
                    build_invalid_resume_error(format!("{line_path} must be an array"))
                })?;
                if scrollback_line_parts.len() != 2 {
                    return Err(build_invalid_resume_error(format!(
                        "{line_path} must have cells and row end"
                    )));
                }
                if scrollback_line_parts[1].is_string() {
                    scrollback_line_parts[1] =
                        serde_json::json!({"end": scrollback_line_parts[1], "prompt": false});
                }
                Ok(())
            })?;
            Ok(())
        },
    )
}

fn unwrap_layout_children(layout: &mut Value) -> Result<(), StorageError> {
    let layout_fields = get_json_object(layout, "layout")?;
    if let Some(split) = layout_fields.get_mut("Split") {
        let layout_children = get_required_json_field(
            get_json_object(split, "layout.Split")?,
            "children",
            "layout.Split",
        )?;
        migrate_json_array_elements(
            layout_children,
            "layout.Split.children",
            |json_child, child_path| {
                let wrapper = get_json_object(json_child, child_path)?;
                if let Some(node) = wrapper.remove("node") {
                    *json_child = node;
                }
                unwrap_layout_children(json_child)
            },
        )?;
    }
    Ok(())
}

fn migrate_resume_three_to_four(resume_body: &mut Value) -> Result<(), StorageError> {
    let body_fields = get_json_object(resume_body, "body")?;
    rename_json_fields(
        body_fields,
        &[("sessions", "session_by_id"), ("quit", "carried_quit")],
    );
    let sessions = get_required_json_field(body_fields, "session_by_id", "body")?;
    migrate_json_object_members(sessions, "body.session_by_id", migrate_session)?;

    let terminal_engines = body_fields
        .remove("engines")
        .ok_or_else(|| build_invalid_resume_error("body.engines is missing"))?;
    let Value::Object(terminal_engines) = terminal_engines else {
        return Err(build_invalid_resume_error("body.engines must be an object"));
    };
    let mut carried_pane_state_by_pane_id_text = Map::new();
    for (pane_id_text, mut terminal_state) in terminal_engines {
        migrate_terminal_state(&mut terminal_state, &format!("body.engines.{pane_id_text}"))?;
        let undecoded_bytes = remove_pane_field(body_fields, "undecoded", &pane_id_text)
            .unwrap_or_else(|| Value::Array(Vec::new()));
        let mut graphics_events = remove_pane_field(body_fields, "graphics_events", &pane_id_text)
            .unwrap_or_else(|| Value::Array(Vec::new()));
        migrate_graphics_events(&mut graphics_events)?;
        let mut graphics_transport =
            remove_pane_field(body_fields, "graphics_transport", &pane_id_text)
                .unwrap_or(Value::Null);
        if !graphics_transport.is_null() {
            migrate_graphics_transport(&mut graphics_transport, 0)?;
        }
        let mut synchronized_output =
            remove_pane_field(body_fields, "synchronized_output", &pane_id_text)
                .unwrap_or(Value::Null);
        if !synchronized_output.is_null() {
            migrate_synchronized_output(&mut synchronized_output)?;
        }
        let carried_pane_state = serde_json::json!({
            "terminal_state": terminal_state,
            "undecoded_bytes": undecoded_bytes,
            "graphics_events": graphics_events,
            "graphics_transport": graphics_transport,
            "synchronized_output": synchronized_output,
        });
        carried_pane_state_by_pane_id_text.insert(pane_id_text, carried_pane_state);
    }
    body_fields.insert(
        "carried_pane_state_by_pane_id".to_string(),
        Value::Object(carried_pane_state_by_pane_id_text),
    );
    for previous_field_name in [
        "undecoded",
        "graphics_undecoded",
        "graphics_screen_continuation",
        "graphics_screen_wrapper_active",
        "graphics_tmux_continuation",
        "graphics_tmux_wrapper_active",
        "graphics_events",
        "graphics_transport",
        "synchronized_output",
    ] {
        body_fields.remove(previous_field_name);
    }
    Ok(())
}

/// Removes and returns the entry stored under `pane_id_text` in the body object
/// field `field_name`. Returns `None` when the field is absent, is not an
/// object, or holds no entry for `pane_id_text`.
fn remove_pane_field(
    body_fields: &mut Map<String, Value>,
    field_name: &str,
    pane_id_text: &str,
) -> Option<Value> {
    body_fields
        .get_mut(field_name)
        .and_then(Value::as_object_mut)
        .and_then(|pane_fields| pane_fields.remove(pane_id_text))
}

fn migrate_session(session: &mut Value, json_path: &str) -> Result<(), StorageError> {
    let json_fields = get_json_object(session, json_path)?;
    rename_json_fields(
        json_fields,
        &[
            ("id", "session_id"),
            ("name", "session_name"),
            ("start_locked", "should_start_locked"),
        ],
    );
    let tabs = get_required_json_field(json_fields, "tabs", json_path)?;
    migrate_json_object_members(tabs, "session.tabs", migrate_tab)?;
    let panes = get_required_json_field(json_fields, "panes", json_path)?;
    let pane_registry = get_json_object(panes, "session.panes")?;
    rename_json_field(pane_registry, "records", "pane_record_by_id");
    let pane_records_by_id =
        get_required_json_field(pane_registry, "pane_record_by_id", "session.panes")?;
    migrate_json_object_members(
        pane_records_by_id,
        "session.panes.pane_record_by_id",
        migrate_pane,
    )?;
    Ok(())
}

fn migrate_tab(tab: &mut Value, json_path: &str) -> Result<(), StorageError> {
    let json_fields = get_json_object(tab, json_path)?;
    rename_json_fields(
        json_fields,
        &[
            ("id", "tab_id"),
            ("name", "tab_name"),
            ("index", "tab_index"),
        ],
    );
    json_fields.remove("lifecycle");
    migrate_layout(get_required_json_field(json_fields, "layout", json_path)?)
}

fn migrate_layout(layout: &mut Value) -> Result<(), StorageError> {
    let json_fields = get_json_object(layout, "layout")?;
    if let Some(split) = json_fields.get_mut("Split") {
        let split_fields = get_json_object(split, "layout.Split")?;
        rename_json_field(split_fields, "active", "active_child_index");
        let weights = get_required_json_field(split_fields, "weights", "layout.Split")?;
        migrate_json_array_elements(weights, "layout.Split.weights", |weight, weight_path| {
            rename_json_fields(
                get_json_object(weight, weight_path)?,
                &[
                    ("primary", "primary_constraint"),
                    ("min", "minimum_cell_count"),
                    ("preferred", "preferred_cell_count"),
                ],
            );
            Ok(())
        })?;
        let layout_children = get_required_json_field(split_fields, "children", "layout.Split")?;
        migrate_json_array_elements(layout_children, "layout.Split.children", |json_child, _| {
            migrate_layout(json_child)
        })?;
    }
    Ok(())
}

fn migrate_pane(pane: &mut Value, json_path: &str) -> Result<(), StorageError> {
    let json_fields = get_json_object(pane, json_path)?;
    rename_json_fields(
        json_fields,
        &[
            ("id", "pane_id"),
            ("command", "spawn_spec"),
            ("cwd", "working_directory"),
        ],
    );
    json_fields.remove("kind");
    json_fields.remove("exit_policy");
    json_fields.remove("created_at");
    if let Some(spawn_spec) = json_fields
        .get_mut("spawn_spec")
        .filter(|spawn_spec| !spawn_spec.is_null())
    {
        rename_json_fields(
            get_json_object(spawn_spec, "pane.spawn_spec")?,
            &[
                ("args", "arguments"),
                ("cwd", "working_directory"),
                ("env", "environment_variables"),
            ],
        );
    }
    Ok(())
}

/// Adds the format-5 fields that `resume_body` lacks: `floating_set`
/// `{"members":[]}`, `starting_tab_id` `null`, and `notification_queue`, a
/// queue in a new epoch owned by the session's `session_id`, on each
/// session, and `solved_tab_size` `{"column_count":0,"row_count":0}` on each
/// of its tabs. A field that is present keeps its value. Removes `lifecycle`
/// and `close_policy` from each record in a session's
/// `panes.pane_record_by_id`, and `placement_revision` from each session.
///
/// Removes `is_recovery_notice_visible` from each session. The queue this step
/// adds to a session whose `is_recovery_notice_visible` is `true` holds one
/// `Error` entry, [`SESSION_NOT_RESTORED_NOTIFICATION_TEXT`]; every other
/// queue it adds is empty.
///
/// # Errors
/// Returns an invalid-resume error when `body.session_by_id`, a session's
/// `tabs`, `panes` or `panes.pane_record_by_id` is missing, or when the body,
/// a value on that path, a tab or a pane record is not an object. Also when a
/// session's `is_recovery_notice_visible` is not a boolean, or when a session
/// that lacks `notification_queue` has no `session_id`, or one that is not a
/// session id.
fn migrate_resume_four_to_five(resume_body: &mut Value) -> Result<(), StorageError> {
    let sessions = get_required_json_field(
        get_json_object(resume_body, "body")?,
        "session_by_id",
        "body",
    )?;
    migrate_json_object_members(sessions, "body.session_by_id", |session, session_path| {
        let session_fields = get_json_object(session, session_path)?;
        session_fields
            .entry("floating_set")
            .or_insert(serde_json::json!({"members": []}));
        session_fields
            .entry("starting_tab_id")
            .or_insert(Value::Null);
        session_fields.remove("placement_revision");
        let is_recovery_notice_visible = match session_fields.remove("is_recovery_notice_visible") {
            None => false,
            Some(Value::Bool(is_recovery_notice_visible)) => is_recovery_notice_visible,
            Some(_) => {
                return Err(build_invalid_resume_error(format!(
                    "{session_path}.is_recovery_notice_visible must be a boolean"
                )))
            }
        };
        let tabs = get_required_json_field(session_fields, "tabs", session_path)?;
        migrate_json_object_members(tabs, "session.tabs", |tab, tab_path| {
            get_json_object(tab, tab_path)?
                .entry("solved_tab_size")
                .or_insert(serde_json::json!({"column_count": 0, "row_count": 0}));
            Ok(())
        })?;
        let panes = get_required_json_field(session_fields, "panes", session_path)?;
        let pane_record_by_id = get_required_json_field(
            get_json_object(panes, "session.panes")?,
            "pane_record_by_id",
            "session.panes",
        )?;
        migrate_json_object_members(
            pane_record_by_id,
            "session.panes.pane_record_by_id",
            |pane_record, pane_record_path| {
                let pane_record_fields = get_json_object(pane_record, pane_record_path)?;
                pane_record_fields.remove("lifecycle");
                pane_record_fields.remove("close_policy");
                Ok(())
            },
        )?;
        if !session_fields.contains_key("notification_queue") {
            let session_id = SessionId::deserialize(
                get_required_json_field(session_fields, "session_id", session_path)?.clone(),
            )
            .map_err(|decode_error| {
                build_invalid_resume_error(format!("{session_path}.session_id: {decode_error}"))
            })?;
            let mut notification_queue =
                NotificationQueue::from_owner(NotificationQueueOwner::Session(session_id));
            if is_recovery_notice_visible {
                notification_queue.post_core_entry(
                    NotificationSeverity::Error,
                    SESSION_NOT_RESTORED_NOTIFICATION_TEXT,
                    None,
                    NonZeroU32::MIN,
                    SystemTime::now(),
                );
            }
            let notification_queue_json =
                serde_json::to_value(notification_queue).map_err(|encode_error| {
                    build_invalid_resume_error(format!(
                        "encode {session_path}.notification_queue: {encode_error}"
                    ))
                })?;
            session_fields.insert("notification_queue".to_owned(), notification_queue_json);
        }
        Ok(())
    })
}

/// Convert every session of `resume_body` and its saved-view store, when it
/// has one, from format 5 to format 6:
///
/// 1. Each floating member `{pane_id, desired_size, solved_size}` becomes a
///    floating pane `{floating_pane_id, layout_area, desired_size,
///    solved_size}`. Its id holds the UUID of its pane, and its tree is that
///    one pane, solved over [`compute_floating_layout_size`] of
///    `solved_size`: member `pane-<u>` at `40x12` → floating pane id `<u>`,
///    tree `Pane(pane-<u>)` over `40x11`.
/// 2. Each tab's `layout` becomes `layout_tree`, and its `solved_tab_size`
///    is removed: a tab holds its tree and no size.
/// 3. Each client record and each saved view renames
///    `floating_pane_view_by_pane_id` to
///    `floating_pane_view_by_floating_pane_id`. The view of pane `<u>` gains
///    `focus_history: [<u>]` and `zoomed_pane_id: null`.
///    `shown_floating_pane_ids` and `focused_floating_pane_id` keep their
///    values.
/// 4. Each saved view gains `color_index: 0` and a generated
///    `C-<adjective>-<noun>` `label` ([`generate_name`]).
/// 5. The client records of each session hold distinct `color_index` values,
///    as [`assign_unique_color_indexes_five_to_six`] states.
/// 6. Each client record's `origin` of `"Local"` becomes
///    `{"Local": {"is_same_user": false}}`, and `"Remote"` becomes
///    `{"Remote": {"has_whole_machine_grant": false}}`.
/// 7. Each entry of each session's `notification_queue.queued_entries` gains
///    `subject: null`.
/// 8. Each client record and each saved view gains `unannounced_arrival:
///    null`.
/// 9. The saved-view store gains an empty `presented_token_hash_by_client_id`,
///    and each saved-view record's `connection_token_hash` `<h>` becomes
///    `connection_token_hashes: [<h>]`.
/// 10. Each pane record of each session's `panes.pane_record_by_id` gains
///     `attention: null`, no pane waits for a person,
///     `program_status_records: []`, no pane holds a program status record,
///     and `notified_attention_kinds: []`, no pane posted an attention entry.
/// 11. Each saved view gains a `client_id` freshly generated for it
///     ([`ClientId::new`]). No pane download names that id.
///
/// # Errors
/// Returns an invalid-resume error when a session, a floating member, a tab,
/// a client record, a notification queue, a queued entry, a pane record or a
/// saved view is not an object, or misses a field that format 5 writes, or when a client
/// record's `color_index` is not a whole number, or its `origin` is neither
/// `"Local"` nor `"Remote"`.
pub(super) fn migrate_resume_five_to_six(resume_body: &mut Value) -> Result<(), StorageError> {
    let body_fields = get_json_object(resume_body, "body")?;
    let sessions = get_required_json_field(body_fields, "session_by_id", "body")?;
    migrate_json_object_members(sessions, "body.session_by_id", |session, session_path| {
        let session_fields = get_json_object(session, session_path)?;
        let floating_set = get_required_json_field(session_fields, "floating_set", session_path)?;
        migrate_floating_set_five_to_six(floating_set, &format!("{session_path}.floating_set"))?;
        let tabs = get_required_json_field(session_fields, "tabs", session_path)?;
        migrate_json_object_members(tabs, &format!("{session_path}.tabs"), |tab, tab_path| {
            let tab_fields = get_json_object(tab, tab_path)?;
            let layout = remove_required_json_field(tab_fields, "layout", tab_path)?;
            remove_required_json_field(tab_fields, "solved_tab_size", tab_path)?;
            tab_fields.insert("layout_tree".to_string(), layout);
            Ok(())
        })?;
        let clients_path = format!("{session_path}.clients");
        let clients = get_required_json_field(session_fields, "clients", session_path)?;
        let client_by_id = get_required_json_field(
            get_json_object(clients, &clients_path)?,
            "client_by_id",
            &clients_path,
        )?;
        let client_by_id_path = format!("{clients_path}.client_by_id");
        migrate_json_object_members(
            client_by_id,
            &client_by_id_path,
            |client_record, record_path| {
                migrate_floating_pane_views_five_to_six(client_record, record_path)?;
                migrate_client_origin_five_to_six(client_record, record_path)?;
                get_json_object(client_record, record_path)?
                    .insert("unannounced_arrival".to_string(), Value::Null);
                Ok(())
            },
        )?;
        assign_unique_color_indexes_five_to_six(client_by_id, &client_by_id_path)?;
        let panes_path = format!("{session_path}.panes");
        let panes = get_required_json_field(session_fields, "panes", session_path)?;
        let pane_record_by_id = get_required_json_field(
            get_json_object(panes, &panes_path)?,
            "pane_record_by_id",
            &panes_path,
        )?;
        migrate_json_object_members(
            pane_record_by_id,
            &format!("{panes_path}.pane_record_by_id"),
            |pane_record, record_path| {
                let pane_record_fields = get_json_object(pane_record, record_path)?;
                pane_record_fields.insert("attention".to_string(), Value::Null);
                pane_record_fields.insert(
                    "program_status_records".to_string(),
                    Value::Array(Vec::new()),
                );
                pane_record_fields.insert(
                    "notified_attention_kinds".to_string(),
                    Value::Array(Vec::new()),
                );
                Ok(())
            },
        )?;
        let notification_queue_path = format!("{session_path}.notification_queue");
        let notification_queue =
            get_required_json_field(session_fields, "notification_queue", session_path)?;
        let queued_entries = get_required_json_field(
            get_json_object(notification_queue, &notification_queue_path)?,
            "queued_entries",
            &notification_queue_path,
        )?;
        migrate_json_array_elements(
            queued_entries,
            &format!("{notification_queue_path}.queued_entries"),
            |queued_entry, entry_path| {
                get_json_object(queued_entry, entry_path)?
                    .insert("subject".to_string(), Value::Null);
                Ok(())
            },
        )
    })?;
    let Some(saved_view_store) = body_fields.get_mut("saved_view_store") else {
        return Ok(());
    };
    let saved_view_store_fields = get_json_object(saved_view_store, "body.saved_view_store")?;
    saved_view_store_fields.insert(
        "presented_token_hash_by_client_id".to_string(),
        serde_json::json!({}),
    );
    let saved_view_records = get_required_json_field(
        saved_view_store_fields,
        "saved_view_records",
        "body.saved_view_store",
    )?;
    migrate_json_array_elements(
        saved_view_records,
        "body.saved_view_store.saved_view_records",
        |saved_view_record, record_path| {
            let saved_view_record_fields = get_json_object(saved_view_record, record_path)?;
            let connection_token_hash = remove_required_json_field(
                saved_view_record_fields,
                "connection_token_hash",
                record_path,
            )?;
            saved_view_record_fields.insert(
                "connection_token_hashes".to_string(),
                serde_json::json!([connection_token_hash]),
            );
            let saved_view_path = format!("{record_path}.saved_view");
            let saved_view =
                get_required_json_field(saved_view_record_fields, "saved_view", record_path)?;
            migrate_floating_pane_views_five_to_six(saved_view, &saved_view_path)?;
            let saved_view_fields = get_json_object(saved_view, &saved_view_path)?;
            saved_view_fields.insert("color_index".to_string(), serde_json::json!(0));
            saved_view_fields.insert(
                "label".to_string(),
                serde_json::json!(generate_name(NameKind::Client, |_| false)),
            );
            saved_view_fields.insert("unannounced_arrival".to_string(), Value::Null);
            saved_view_fields.insert("client_id".to_string(), serde_json::json!(ClientId::new()));
            Ok(())
        },
    )
}

/// Give each client record of each session, and each saved view,
/// `last_taken_request_id: 0`: a client of format 6 numbered its requests from
/// the start on each connection. Give each client record
/// `can_pan_panes: false`. Give each session `last_pane_area`
/// [`DEFAULT_LAST_PANE_AREA`].
///
/// # Errors
/// Returns an invalid-resume error when a session, a client record or a saved
/// view is not an object, or misses a field that format 6 writes.
fn migrate_resume_six_to_seven(resume_body: &mut Value) -> Result<(), StorageError> {
    let body_fields = get_json_object(resume_body, "body")?;
    let sessions = get_required_json_field(body_fields, "session_by_id", "body")?;
    migrate_json_object_members(sessions, "body.session_by_id", |session, session_path| {
        let clients_path = format!("{session_path}.clients");
        let session_fields = get_json_object(session, session_path)?;
        session_fields.insert(
            "last_pane_area".to_string(),
            serde_json::json!(DEFAULT_LAST_PANE_AREA),
        );
        let clients = get_required_json_field(session_fields, "clients", session_path)?;
        let client_by_id = get_required_json_field(
            get_json_object(clients, &clients_path)?,
            "client_by_id",
            &clients_path,
        )?;
        migrate_json_object_members(
            client_by_id,
            &format!("{clients_path}.client_by_id"),
            |client_record, record_path| {
                let client_fields = get_json_object(client_record, record_path)?;
                client_fields.insert("last_taken_request_id".to_string(), serde_json::json!(0));
                client_fields.insert("can_pan_panes".to_string(), serde_json::json!(false));
                Ok(())
            },
        )
    })?;
    let Some(saved_view_store) = body_fields.get_mut("saved_view_store") else {
        return Ok(());
    };
    let saved_view_records = get_required_json_field(
        get_json_object(saved_view_store, "body.saved_view_store")?,
        "saved_view_records",
        "body.saved_view_store",
    )?;
    migrate_json_array_elements(
        saved_view_records,
        "body.saved_view_store.saved_view_records",
        |saved_view_record, record_path| {
            let saved_view = get_required_json_field(
                get_json_object(saved_view_record, record_path)?,
                "saved_view",
                record_path,
            )?;
            get_json_object(saved_view, &format!("{record_path}.saved_view"))?
                .insert("last_taken_request_id".to_string(), serde_json::json!(0));
            Ok(())
        },
    )
}

/// Replace the format-5 `members` of `floating_set` with the format-6
/// `floating_panes`, as step 1 of [`migrate_resume_five_to_six`] states.
fn migrate_floating_set_five_to_six(
    floating_set: &mut Value,
    json_path: &str,
) -> Result<(), StorageError> {
    let floating_set_fields = get_json_object(floating_set, json_path)?;
    let members_path = format!("{json_path}.members");
    let Value::Array(floating_members) =
        remove_required_json_field(floating_set_fields, "members", json_path)?
    else {
        return Err(build_invalid_resume_error(format!(
            "{members_path} must be an array"
        )));
    };
    let mut floating_panes = Vec::with_capacity(floating_members.len());
    for (member_index, mut floating_member) in floating_members.into_iter().enumerate() {
        let member_path = format!("{members_path}[{member_index}]");
        let member_fields = get_json_object(&mut floating_member, &member_path)?;
        let pane_id = remove_required_json_field(member_fields, "pane_id", &member_path)?;
        let desired_size = remove_required_json_field(member_fields, "desired_size", &member_path)?;
        let solved_size_json =
            remove_required_json_field(member_fields, "solved_size", &member_path)?;
        let solved_size = Size::deserialize(&solved_size_json).map_err(|decode_error| {
            build_invalid_resume_error(format!("{member_path}.solved_size: {decode_error}"))
        })?;
        floating_panes.push(serde_json::json!({
            "floating_pane_id": pane_id,
            "layout_area": {
                "layout": {"Pane": pane_id},
                "solved_size": compute_floating_layout_size(solved_size),
            },
            "desired_size": desired_size,
            "solved_size": solved_size_json,
        }));
    }
    floating_set_fields.insert("floating_panes".to_string(), Value::Array(floating_panes));
    Ok(())
}

/// Give each client record of one session's `client_by_id` a `color_index`
/// that no other record of that session holds. The records are read in
/// client id order. The first record that holds an index keeps it. Each
/// record after it that holds the same index takes the lowest index that no
/// record holds. Example: `A: 0`, `B: 0`, `C: 1` → `A: 0`, `B: 2`, `C: 1`.
///
/// # Errors
/// Returns an invalid-resume error when `client_by_id` or a record is not an
/// object, or a record's `color_index` is missing or is not a whole number.
fn assign_unique_color_indexes_five_to_six(
    client_by_id: &mut Value,
    json_path: &str,
) -> Result<(), StorageError> {
    let mut held_color_indexes: HashSet<u64> = HashSet::new();
    let mut duplicate_client_fields: Vec<&mut Map<String, Value>> = Vec::new();
    for (client_key, client_record) in get_json_object(client_by_id, json_path)? {
        let record_path = format!("{json_path}.{client_key}");
        let client_fields = get_json_object(client_record, &record_path)?;
        let color_index = get_required_json_field(client_fields, "color_index", &record_path)?
            .as_u64()
            .ok_or_else(|| {
                build_invalid_resume_error(format!(
                    "{record_path}.color_index must be a whole number"
                ))
            })?;
        if !held_color_indexes.insert(color_index) {
            duplicate_client_fields.push(client_fields);
        }
    }
    let mut candidate_color_indexes = 0..;
    for client_fields in duplicate_client_fields {
        let free_color_index = candidate_color_indexes
            .find(|candidate_color_index| !held_color_indexes.contains(candidate_color_index))
            .expect("n records hold at most n of the indexes 0 to n");
        client_fields.insert(
            "color_index".to_string(),
            serde_json::json!(free_color_index),
        );
    }
    Ok(())
}

/// Convert the `origin` of the client record `client_record`, as step 6 of
/// [`migrate_resume_five_to_six`] states.
///
/// # Errors
/// Returns an invalid-resume error when `client_record` is not an object, has
/// no `origin`, or its `origin` is neither `"Local"` nor `"Remote"`.
fn migrate_client_origin_five_to_six(
    client_record: &mut Value,
    json_path: &str,
) -> Result<(), StorageError> {
    let client_fields = get_json_object(client_record, json_path)?;
    let origin = get_required_json_field(client_fields, "origin", json_path)?;
    match origin.as_str() {
        Some("Local") => *origin = serde_json::json!({"Local": {"is_same_user": false}}),
        Some("Remote") => {
            *origin = serde_json::json!({"Remote": {"has_whole_machine_grant": false}});
        }
        _ => {
            return Err(build_invalid_resume_error(format!(
                "{json_path}.origin must be \"Local\" or \"Remote\""
            )))
        }
    }
    Ok(())
}

/// Convert the floating pane views of the client record or saved view
/// `view_owner`, as step 3 of [`migrate_resume_five_to_six`] states.
fn migrate_floating_pane_views_five_to_six(
    view_owner: &mut Value,
    json_path: &str,
) -> Result<(), StorageError> {
    let view_owner_fields = get_json_object(view_owner, json_path)?;
    let views_path = format!("{json_path}.floating_pane_view_by_pane_id");
    let mut floating_pane_view_by_pane_id = remove_required_json_field(
        view_owner_fields,
        "floating_pane_view_by_pane_id",
        json_path,
    )?;
    for (pane_id_text, floating_pane_view) in
        get_json_object(&mut floating_pane_view_by_pane_id, &views_path)?
    {
        let view_fields =
            get_json_object(floating_pane_view, &format!("{views_path}.{pane_id_text}"))?;
        view_fields.insert(
            "focus_history".to_string(),
            serde_json::json!([pane_id_text]),
        );
        view_fields.insert("zoomed_pane_id".to_string(), Value::Null);
    }
    view_owner_fields.insert(
        "floating_pane_view_by_floating_pane_id".to_string(),
        floating_pane_view_by_pane_id,
    );
    Ok(())
}

fn migrate_size(size: &mut Value) -> Result<(), StorageError> {
    rename_json_fields(
        get_json_object(size, "size")?,
        &[("cols", "column_count"), ("rows", "row_count")],
    );
    Ok(())
}

fn migrate_pixel_cell_size(cell_size: &mut Value) -> Result<(), StorageError> {
    rename_json_fields(
        get_json_object(cell_size, "cell_size")?,
        &[("width", "pixel_width"), ("height", "pixel_height")],
    );
    Ok(())
}

fn migrate_terminal_state(terminal_state: &mut Value, json_path: &str) -> Result<(), StorageError> {
    let json_fields = get_json_object(terminal_state, json_path)?;
    if !matches!(
        json_fields.remove("native_image_coverage"),
        Some(Value::Bool(_))
    ) {
        return Err(build_invalid_resume_error(format!(
            "{json_path}.native_image_coverage must be a boolean"
        )));
    }
    json_fields.remove("replies");
    json_fields.remove("shell_integration_facts");
    rename_json_fields(
        json_fields,
        &[
            ("active", "active_screen"),
            ("reported_cwd", "reported_working_directory"),
        ],
    );
    if let Some(reported_working_directory) = json_fields
        .get_mut("reported_working_directory")
        .filter(|reported_working_directory| !reported_working_directory.is_null())
    {
        rename_json_field(
            get_json_object(reported_working_directory, "reported_working_directory")?,
            "path",
            "working_directory_path",
        );
    }
    if let Some(cell_size) = json_fields
        .get_mut("cell_size")
        .filter(|cell_size| !cell_size.is_null())
    {
        migrate_pixel_cell_size(cell_size)?;
    }
    for screen_name in ["primary", "alternate"] {
        migrate_grid(get_required_json_field(
            json_fields,
            screen_name,
            json_path,
        )?)?;
        migrate_cursor(get_required_json_field(
            json_fields,
            &format!("{screen_name}_cursor"),
            json_path,
        )?)?;
        migrate_render(get_required_json_field(
            json_fields,
            &format!("{screen_name}_render"),
            json_path,
        )?)?;
        json_fields.insert(format!("{screen_name}_horizontal_margins"), Value::Null);
        json_fields.insert(
            format!("{screen_name}_keyboard_stack"),
            Value::Array(Vec::new()),
        );
    }
    let modes = get_json_object(
        get_required_json_field(json_fields, "modes", json_path)?,
        "terminal.modes",
    )?;
    rename_json_fields(
        modes,
        &[
            ("bracketed_paste", "is_bracketed_paste_enabled"),
            ("alt_scroll", "is_alternate_scroll_enabled"),
            ("autowrap", "is_autowrap_enabled"),
            ("app_cursor_keys", "is_application_cursor_keys_enabled"),
            ("reverse_video", "is_reverse_video_enabled"),
            ("cursor_blink", "is_cursor_blink_enabled"),
            ("sixel_scrolling", "is_sixel_scrolling_enabled"),
            (
                "sixel_private_color_registers",
                "is_sixel_private_color_registers_enabled",
            ),
            ("sixel_cursor_right", "is_sixel_cursor_right_enabled"),
        ],
    );
    modes.insert(
        "is_left_right_margin_mode_enabled".to_string(),
        Value::Bool(false),
    );
    migrate_scrollback(get_required_json_field(
        json_fields,
        "scrollback",
        json_path,
    )?)?;
    migrate_terminal_images(json_fields)?;
    Ok(())
}

fn migrate_grid(grid: &mut Value) -> Result<(), StorageError> {
    let json_fields = get_json_object(grid, "grid")?;
    rename_json_field(json_fields, "row_meta", "row_metadata");
    let rows = get_required_json_field(json_fields, "rows", "grid")?;
    migrate_json_array_elements(rows, "grid.rows", migrate_cells)?;
    let metadata = get_required_json_field(json_fields, "row_metadata", "grid")?;
    migrate_json_array_elements(metadata, "grid.row_metadata", migrate_row_metadata)
}

fn migrate_cells(cells: &mut Value, json_path: &str) -> Result<(), StorageError> {
    migrate_json_array_elements(cells, json_path, |cell, cell_path| {
        let cell_fields = get_json_object(cell, cell_path)?;
        rename_json_fields(
            cell_fields,
            &[("ch", "character"), ("width", "display_width")],
        );
        if let Some(cell_extra) = cell_fields
            .get_mut("combining")
            .filter(|cell_extra| !cell_extra.is_null())
        {
            migrate_cell_extra(cell_extra)?;
        }
        migrate_style(get_required_json_field(cell_fields, "style", cell_path)?)
    })
}

fn migrate_cell_extra(cell_extra: &mut Value) -> Result<(), StorageError> {
    let cell_extra_fields = get_json_object(cell_extra, "cell.combining")?;
    if let Some(image_placeholder) = cell_extra_fields
        .get_mut("image_placeholder")
        .filter(|image_placeholder| !image_placeholder.is_null())
    {
        rename_json_fields(
            get_json_object(image_placeholder, "cell.image_placeholder")?,
            &[("row", "source_row"), ("column", "source_column")],
        );
    }
    if let Some(image_fragments) = cell_extra_fields.get_mut("image_fragments") {
        migrate_json_array_elements(
            image_fragments,
            "cell.image_fragments",
            |image_fragment, fragment_path| {
                rename_json_fields(
                    get_json_object(image_fragment, fragment_path)?,
                    &[
                        ("source", "image_source_id"),
                        ("row", "source_row_index"),
                        ("column", "source_column_index"),
                    ],
                );
                Ok(())
            },
        )?;
    }
    Ok(())
}

fn migrate_row_metadata(metadata: &mut Value, json_path: &str) -> Result<(), StorageError> {
    rename_json_fields(
        get_json_object(metadata, json_path)?,
        &[("end", "row_end"), ("prompt", "has_prompt_mark")],
    );
    Ok(())
}

fn migrate_cursor(cursor: &mut Value) -> Result<(), StorageError> {
    let json_fields = get_json_object(cursor, "cursor")?;
    rename_json_fields(
        json_fields,
        &[("col", "column"), ("pending_wrap", "is_wrap_pending")],
    );
    json_fields.insert("is_origin_mode_enabled".to_string(), Value::Bool(false));
    if let Some(saved) = json_fields
        .get_mut("saved")
        .filter(|saved| !saved.is_null())
    {
        let saved_fields = get_json_object(saved, "cursor.saved")?;
        rename_json_fields(
            saved_fields,
            &[("col", "column"), ("pending_wrap", "is_wrap_pending")],
        );
        saved_fields.insert("is_origin_mode_enabled".to_string(), Value::Bool(false));
        migrate_render(get_required_json_field(
            saved_fields,
            "render",
            "cursor.saved",
        )?)?;
    }
    Ok(())
}

fn migrate_render(render: &mut Value) -> Result<(), StorageError> {
    let json_fields = get_json_object(render, "render")?;
    migrate_style(get_required_json_field(json_fields, "style", "render")?)
}

fn migrate_style(style: &mut Value) -> Result<(), StorageError> {
    rename_json_fields(
        get_json_object(style, "style")?,
        &[
            ("fg", "foreground_color"),
            ("bg", "background_color"),
            ("attrs", "attributes"),
        ],
    );
    Ok(())
}

fn migrate_scrollback(scrollback: &mut Value) -> Result<(), StorageError> {
    let json_fields = get_json_object(scrollback, "scrollback")?;
    rename_json_fields(
        json_fields,
        &[
            ("lines", "retained_lines"),
            ("max_lines", "maximum_line_count"),
            ("max_bytes", "maximum_byte_count"),
            ("total_pushed", "total_pushed_line_count"),
        ],
    );
    json_fields.remove("byte_total");
    json_fields.remove("dropped_lines");
    json_fields.remove("dropped_bytes");
    let retained_lines = get_required_json_field(json_fields, "retained_lines", "scrollback")?;
    migrate_json_array_elements(
        retained_lines,
        "scrollback.retained_lines",
        |line, line_path| {
            let scrollback_line_parts = line.as_array_mut().ok_or_else(|| {
                build_invalid_resume_error(format!("{line_path} must be an array"))
            })?;
            if scrollback_line_parts.len() != 2 {
                return Err(build_invalid_resume_error(format!(
                    "{line_path} must have cells and row metadata"
                )));
            }
            migrate_cells(&mut scrollback_line_parts[0], line_path)?;
            migrate_row_metadata(&mut scrollback_line_parts[1], line_path)
        },
    )?;
    Ok(())
}

fn migrate_graphics_transport(
    transport: &mut Value,
    wrapper_depth: usize,
) -> Result<(), StorageError> {
    if wrapper_depth > 16 {
        return Err(build_invalid_resume_error(
            "graphics wrapper nesting exceeds the supported limit",
        ));
    }
    let json_fields = get_json_object(transport, "graphics_transport")?;
    rename_json_fields(
        json_fields,
        &[
            ("carry", "carry_bytes"),
            ("carryable", "is_carryable"),
            ("abandonment", "graphics_abandonment"),
            ("screen_continuation", "is_screen_continuation"),
            ("screen_inner", "screen_inner_transport"),
            ("tmux_continuation", "is_tmux_continuation"),
            ("tmux_inner", "tmux_inner_transport"),
        ],
    );
    json_fields.remove("screen_wrapper_active");
    json_fields.remove("tmux_wrapper_active");
    for child_name in ["screen_inner_transport", "tmux_inner_transport"] {
        if let Some(json_child) = json_fields
            .get_mut(child_name)
            .filter(|json_child| !json_child.is_null())
        {
            migrate_graphics_transport(json_child, wrapper_depth + 1)?;
        }
    }
    Ok(())
}

fn migrate_synchronized_output(transport: &mut Value) -> Result<(), StorageError> {
    let json_fields = get_json_object(transport, "synchronized_output")?;
    rename_json_field(json_fields, "bytes", "normalized_bytes");
    let terminal_input =
        get_required_json_field(json_fields, "terminal_input", "synchronized_output")?;
    let terminal_input_fields = get_json_object(terminal_input, "terminal_input")?;
    for removed_field_name in ["tail", "tail_len", "tail_next"] {
        terminal_input_fields.remove(removed_field_name);
    }
    rename_json_fields(
        terminal_input_fields,
        &[
            ("state", "input_state"),
            ("utf8_continuations", "remaining_utf8_continuation_count"),
        ],
    );
    Ok(())
}

fn migrate_graphics_events(graphics_events: &mut Value) -> Result<(), StorageError> {
    migrate_json_array_elements(
        graphics_events,
        "graphics_events",
        |graphics_event, event_path| {
            let variants = get_json_object(graphics_event, event_path)?;
            if let Some(image_record) = variants.get_mut("Ok") {
                migrate_image_record(image_record, true)?;
            }
            if let Some(graphics_error) = variants.get_mut("Err") {
                migrate_graphics_error(graphics_error)?;
            }
            Ok(())
        },
    )
}

fn migrate_graphics_error(graphics_error: &mut Value) -> Result<(), StorageError> {
    let variants = get_json_object(graphics_error, "graphics_error")?;
    if let Some(placement_rejected) = variants.get_mut("PlacementRejected") {
        let rejection_fields =
            get_json_object(placement_rejected, "graphics_error.PlacementRejected")?;
        rename_json_field(rejection_fields, "reason", "placement_error");
        migrate_image_placement_error(get_required_json_field(
            rejection_fields,
            "placement_error",
            "graphics_error.PlacementRejected",
        )?)?;
    }
    if let Some(queue_full) = variants.get_mut("QueueFull") {
        rename_json_field(
            get_json_object(queue_full, "graphics_error.QueueFull")?,
            "dropped",
            "dropped_event_count",
        );
    }
    if let Some(unsupported_media) = variants.get_mut("UnsupportedMedia") {
        rename_json_field(
            get_json_object(unsupported_media, "graphics_error.UnsupportedMedia")?,
            "format",
            "media_format",
        );
    }
    if let Some(size_mismatch) = variants.get_mut("DeclaredSizeMismatch") {
        rename_json_fields(
            get_json_object(size_mismatch, "graphics_error.DeclaredSizeMismatch")?,
            &[
                ("expected", "expected_byte_count"),
                ("actual", "actual_byte_count"),
            ],
        );
    }
    Ok(())
}

fn migrate_image_placement_error(placement_error: &mut Value) -> Result<(), StorageError> {
    if let Value::String(variant_name) = placement_error {
        *variant_name = match variant_name.as_str() {
            "NoParent" => "ParentNotFound",
            "AnimationDataInvalid" => "InvalidAnimationData",
            other_variant => other_variant,
        }
        .to_string();
        return Ok(());
    }
    let error_variants = get_json_object(placement_error, "image_placement_error")?;
    if error_variants.len() != 1 {
        return Err(build_invalid_resume_error(
            "image_placement_error must have one variant",
        ));
    }
    let (variant_name, variant_fields) = error_variants
        .iter_mut()
        .next()
        .expect("one image placement error variant");
    let field_names: &[(&str, &str)] = match variant_name.as_str() {
        "RelativeOffsetOutOfBounds" => &[("row", "resolved_row"), ("column", "resolved_column")],
        "AnimationFrameNotFound" => &[("frame", "frame_index")],
        "ImageNotFound" => &[("id", "image_id"), ("number", "image_number")],
        "MissingCellDimensions" | "UnsupportedCellDimensions" => {
            &[("width", "requested_width"), ("height", "requested_height")]
        }
        "ZeroSize" | "DimensionsTooLarge" => &[("columns", "column_count"), ("rows", "row_count")],
        "SourceOutOfBounds" => &[
            ("x", "source_x"),
            ("y", "source_y"),
            ("width", "source_pixel_width"),
            ("height", "source_pixel_height"),
            ("image_width", "image_pixel_width"),
            ("image_height", "image_pixel_height"),
        ],
        "OutOfBounds" | "HistoryOutOfBounds" => &[
            ("row", "anchor_row"),
            ("column", "anchor_column"),
            ("columns", "column_count"),
            ("rows", "row_count"),
        ],
        "HistoryWidthOutOfBounds" => &[
            ("row", "anchor_row"),
            ("column", "anchor_column"),
            ("columns", "column_count"),
        ],
        "HistoryRangeOverflow" => &[("total_pushed", "total_pushed_row_count")],
        "HistoryRowsExceedCounter" => &[
            ("retained_rows", "retained_row_count"),
            ("total_pushed", "total_pushed_row_count"),
        ],
        "TooManyPlacements" => &[("count", "placement_count"), ("limit", "placement_limit")],
        "StorageLimit" => &[
            ("used_bytes", "used_byte_count"),
            ("requested_bytes", "requested_byte_count"),
            ("limit_bytes", "byte_limit"),
        ],
        _ => {
            return Err(build_invalid_resume_error(format!(
                "unknown image placement error {variant_name}"
            )))
        }
    };
    rename_json_fields(
        get_json_object(variant_fields, "image_placement_error variant")?,
        field_names,
    );
    Ok(())
}

fn migrate_image_record(image_record: &mut Value, has_image: bool) -> Result<(), StorageError> {
    let json_fields = get_json_object(image_record, "image_record")?;
    migrate_image_display(get_required_json_field(
        json_fields,
        "display",
        "image_record",
    )?)?;
    if has_image {
        migrate_decoded_image(get_required_json_field(
            json_fields,
            "image",
            "image_record",
        )?)?;
        if let Some(animation) = json_fields
            .get_mut("animation")
            .filter(|animation| !animation.is_null())
        {
            migrate_animation(animation)?;
        }
    } else {
        for previous_field_name in ["image", "animation"] {
            if json_fields
                .get(previous_field_name)
                .is_some_and(|field| !field.is_null())
            {
                return Err(build_invalid_resume_error(format!(
                    "stored image record has inline {previous_field_name}"
                )));
            }
            json_fields.remove(previous_field_name);
        }
    }
    Ok(())
}

fn migrate_image_display(display: &mut Value) -> Result<(), StorageError> {
    let display_fields = get_json_object(display, "image_display")?;
    rename_json_fields(
        display_fields,
        &[
            ("width", "requested_width"),
            ("height", "requested_height"),
            ("preserve_aspect_ratio", "is_aspect_ratio_preserved"),
            ("unicode_placeholder", "is_unicode_placeholder"),
            ("relative_offset_x", "relative_column_offset"),
            ("relative_offset_y", "relative_row_offset"),
            ("cell_columns", "requested_column_count"),
            ("cell_rows", "requested_row_count"),
            ("source_offset_x", "source_pixel_offset_x"),
            ("source_offset_y", "source_pixel_offset_y"),
            ("cell_offset_x", "cell_pixel_offset_x"),
            ("cell_offset_y", "cell_pixel_offset_y"),
            ("move_cursor", "should_move_cursor"),
            ("quiet", "response_suppression_level"),
        ],
    );
    for (field_name, default_value) in [
        ("relative_image_id", Value::Null),
        ("relative_placement_id", Value::Null),
        ("relative_column_offset", Value::from(0)),
        ("relative_row_offset", Value::from(0)),
        ("response_suppression_level", Value::from(0)),
    ] {
        display_fields.entry(field_name).or_insert(default_value);
    }
    Ok(())
}

fn migrate_decoded_image(image: &mut Value) -> Result<(), StorageError> {
    rename_json_fields(
        get_json_object(image, "decoded_image")?,
        &[
            ("width", "pixel_width"),
            ("height", "pixel_height"),
            ("rgba", "rgba_bytes"),
        ],
    );
    Ok(())
}

fn migrate_terminal_images(json_fields: &mut Map<String, Value>) -> Result<(), StorageError> {
    let contents = get_required_json_field(json_fields, "image_contents", "terminal")?;
    migrate_json_array_elements(
        contents,
        "terminal.image_contents",
        |content, content_path| {
            let content_fields = get_json_object(content, content_path)?;
            rename_json_fields(
                content_fields,
                &[
                    ("id", "image_content_id"),
                    ("image", "decoded_image"),
                    ("animation_frame", "animation_frame_index"),
                    ("animation_loops", "animation_loop_count"),
                    ("animation_running", "is_animation_running"),
                    ("animation_loading", "is_animation_loading"),
                ],
            );
            migrate_decoded_image(get_required_json_field(
                content_fields,
                "decoded_image",
                content_path,
            )?)?;
            if let Some(animation) = content_fields
                .get_mut("animation")
                .filter(|animation| !animation.is_null())
            {
                migrate_animation(animation)?;
            }
            if let Some(sixel) = content_fields
                .get_mut("sixel")
                .filter(|sixel| !sixel.is_null())
            {
                migrate_sixel_source(sixel)?;
            }
            Ok(())
        },
    )?;
    for placement_name in [
        "primary_image_placements",
        "primary_image_history",
        "alternate_image_placements",
    ] {
        let placements = get_required_json_field(json_fields, placement_name, "terminal")?;
        migrate_json_array_elements(placements, placement_name, migrate_image_placement)?;
    }
    let kitty_images = get_required_json_field(json_fields, "kitty_images", "terminal")?;
    migrate_json_array_elements(
        kitty_images,
        "terminal.kitty_images",
        |kitty_image, kitty_path| {
            let kitty_fields = get_json_object(kitty_image, kitty_path)?;
            rename_json_fields(
                kitty_fields,
                &[
                    ("content_id", "image_content_id"),
                    ("virtual_placement", "is_virtual_placement"),
                ],
            );
            if kitty_fields
                .get("image_content_id")
                .is_none_or(Value::is_null)
            {
                return Err(build_invalid_resume_error(format!(
                    "{kitty_path}.image_content_id is missing"
                )));
            }
            migrate_image_record(kitty_image, false)
        },
    )
}

fn migrate_image_placement(placement: &mut Value, json_path: &str) -> Result<(), StorageError> {
    let json_fields = get_json_object(placement, json_path)?;
    rename_json_fields(
        json_fields,
        &[
            ("id", "image_placement_id"),
            ("record", "image_record"),
            ("content_id", "image_content_id"),
            ("columns", "column_count"),
            ("rows", "row_count"),
        ],
    );
    for unused_field in ["geometry", "raster"] {
        if json_fields
            .get(unused_field)
            .is_some_and(|field| !field.is_null())
        {
            return Err(build_invalid_resume_error(format!(
                "{json_path}.{unused_field} cannot be migrated"
            )));
        }
        json_fields.remove(unused_field);
    }
    if json_fields
        .get("image_content_id")
        .is_none_or(Value::is_null)
    {
        return Err(build_invalid_resume_error(format!(
            "{json_path}.image_content_id is missing"
        )));
    }
    migrate_image_record(
        get_required_json_field(json_fields, "image_record", json_path)?,
        false,
    )?;
    let plan = get_required_json_field(json_fields, "plan", json_path)?;
    if plan.is_null() {
        return Err(build_invalid_resume_error(format!(
            "{json_path}.plan is missing"
        )));
    }
    migrate_raster_plan(plan)
}

fn migrate_raster_plan(plan: &mut Value) -> Result<(), StorageError> {
    let json_fields = get_json_object(plan, "raster_plan")?;
    rename_json_fields(
        json_fields,
        &[
            ("source", "source_rect"),
            ("target", "target_size"),
            ("canvas", "canvas_size"),
        ],
    );
    json_fields.insert("needs_raster".to_string(), Value::Bool(true));
    let geometry = get_json_object(
        get_required_json_field(json_fields, "geometry", "raster_plan")?,
        "image_geometry",
    )?;
    rename_json_field(geometry, "offset", "cell_offset");
    migrate_size(get_required_json_field(
        geometry,
        "full_size",
        "image_geometry",
    )?)?;
    let cell_offset = get_json_object(
        get_required_json_field(geometry, "cell_offset", "image_geometry")?,
        "image_offset",
    )?;
    rename_json_fields(cell_offset, &[("x", "column"), ("y", "row")]);
    Ok(())
}

fn migrate_animation(animation: &mut Value) -> Result<(), StorageError> {
    let json_fields = get_json_object(animation, "animation")?;
    if let Some(frames) = json_fields.get_mut("frames") {
        migrate_json_array_elements(frames, "animation.frames", |frame, frame_path| {
            let frame_fields = get_json_object(frame, frame_path)?;
            rename_json_fields(
                frame_fields,
                &[
                    ("image", "decoded_image"),
                    ("delay", "frame_delay"),
                    ("gapless", "is_gapless"),
                ],
            );
            frame_fields
                .entry("is_gapless")
                .or_insert(Value::Bool(false));
            migrate_decoded_image(get_required_json_field(
                frame_fields,
                "decoded_image",
                frame_path,
            )?)
        })?;
    }
    Ok(())
}

fn migrate_sixel_source(sixel: &mut Value) -> Result<(), StorageError> {
    let sixel_fields = get_json_object(sixel, "sixel")?;
    rename_json_fields(
        sixel_fields,
        &[
            ("indexed", "indexed_image"),
            ("palette", "sixel_palette"),
            ("shared_palette", "is_shared_palette"),
        ],
    );
    rename_json_fields(
        get_json_object(
            get_required_json_field(sixel_fields, "indexed_image", "sixel")?,
            "sixel.indexed_image",
        )?,
        &[
            ("width", "width_pixels"),
            ("height", "height_pixels"),
            ("indices", "pixel_register_indices"),
            ("aspect_vertical", "pixel_aspect_vertical"),
            ("aspect_horizontal", "pixel_aspect_horizontal"),
        ],
    );
    Ok(())
}

#[cfg(test)]
mod tests;
