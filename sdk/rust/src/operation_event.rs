//! The bytes of Operation feedback, result and state events: little-endian
//! header `<4sBBHqHHHHHI` (magic `SDAE`, version 1, kind, flags, time, u16
//! lengths of operation_id, operation, target, payload_type and state, u32
//! payload length), then those fields. The golden fixtures are
//! `sdk/testdata/wire/operation-event-*.json`.
use serde_json::Value as JsonValue;

use crate::error::{Error, Result};

const MAGIC: &[u8; 4] = b"SDAE";
const VERSION: u8 = 1;
const HEADER_BYTES: usize = 30;
const FLAG_PAYLOAD: u16 = 1 << 0;
const FLAG_JSON: u16 = 1 << 1;
const FLAG_TYPED: u16 = 1 << 2;
const FLAG_CANCEL_REQUESTED: u16 = 1 << 3;
const FLAG_STATE: u16 = 1 << 4;

/// Bytes reserved for one event.
pub(crate) const EVENT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventKind {
    Feedback = 1,
    Result = 2,
    State = 3,
}

impl EventKind {
    pub const ALL: [Self; 3] = [Self::Feedback, Self::Result, Self::State];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Feedback => "feedback",
            Self::Result => "result",
            Self::State => "state",
        }
    }

    /// The Event topic of this kind for one Operation.
    pub fn topic(self, target: &str, operation: &str) -> String {
        format!("operation/{target}/{operation}/{}", self.as_str())
    }
}

/// How the payload of an event is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EventPayload {
    None,
    /// JSON text.
    Json(Vec<u8>),
    /// A message of the event's `payload_type`.
    Typed(Vec<u8>),
    Raw(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OperationEvent {
    pub operation_id: String,
    pub operation: String,
    pub target: String,
    pub kind: EventKind,
    /// The state of a state event.
    pub state: Option<String>,
    pub cancel_requested: bool,
    pub payload_type: String,
    pub payload: EventPayload,
    pub timestamp_ns: i64,
}

impl OperationEvent {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let (mut flags, payload): (u16, &[u8]) = match &self.payload {
            EventPayload::None => (0, &[]),
            EventPayload::Json(bytes) => (FLAG_PAYLOAD | FLAG_JSON, bytes),
            EventPayload::Typed(bytes) => (FLAG_PAYLOAD | FLAG_TYPED, bytes),
            EventPayload::Raw(bytes) => (FLAG_PAYLOAD, bytes),
        };
        let state = self.state.as_deref().unwrap_or("");
        if self.cancel_requested {
            flags |= FLAG_CANCEL_REQUESTED;
        }
        if !state.is_empty() {
            flags |= FLAG_STATE;
        }
        let texts = [
            ("operation_id", self.operation_id.as_str()),
            ("operation", &self.operation),
            ("target", &self.target),
            ("payload_type", &self.payload_type),
            ("state", state),
        ];
        let mut wire = Vec::with_capacity(HEADER_BYTES + texts.iter().map(|(_, text)| text.len()).sum::<usize>() + payload.len());
        wire.extend_from_slice(MAGIC);
        wire.extend_from_slice(&[VERSION, self.kind as u8]);
        wire.extend_from_slice(&flags.to_le_bytes());
        wire.extend_from_slice(&self.timestamp_ns.to_le_bytes());
        for (name, text) in texts {
            let length = u16::try_from(text.len())
                .map_err(|_| Error::Codec(format!("Operation event {name} exceeds 65535 bytes")))?;
            wire.extend_from_slice(&length.to_le_bytes());
        }
        let length = u32::try_from(payload.len()).map_err(|_| Error::Codec("Operation event payload exceeds 4 GiB".into()))?;
        wire.extend_from_slice(&length.to_le_bytes());
        for (_, text) in texts {
            wire.extend_from_slice(text.as_bytes());
        }
        wire.extend_from_slice(payload);
        Ok(wire)
    }

    /// Reads the binary form, or the JSON text that earlier publishers sent.
    pub fn decode(wire: &[u8]) -> Result<Self> {
        if !wire.starts_with(MAGIC) {
            return Self::decode_json(wire);
        }
        let invalid = || Error::Codec("invalid Operation event wire header".into());
        if wire.len() < HEADER_BYTES || wire[4] != VERSION {
            return Err(invalid());
        }
        let kind = EventKind::ALL.into_iter().find(|kind| *kind as u8 == wire[5]).ok_or_else(invalid)?;
        let short = |at: usize| u16::from_le_bytes([wire[at], wire[at + 1]]);
        let flags = short(6);
        let timestamp_ns = i64::from_le_bytes(wire[8..16].try_into().expect("8 bytes"));
        let payload_bytes = u32::from_le_bytes(wire[26..30].try_into().expect("4 bytes")) as usize;
        let mut rest = &wire[HEADER_BYTES..];
        let mut take = |length: usize| {
            let (field, tail) = rest.split_at_checked(length)
                .ok_or_else(|| Error::Codec("truncated Operation event wire".into()))?;
            rest = tail;
            Ok::<_, Error>(field)
        };
        let mut texts = [const { String::new() }; 5];
        for (index, text) in texts.iter_mut().enumerate() {
            let bytes = take(usize::from(short(16 + 2 * index)))?;
            *text = std::str::from_utf8(bytes).map_err(|_| Error::Codec("Operation event text is not UTF-8".into()))?.to_string();
        }
        let payload = take(payload_bytes)?.to_vec();
        let [operation_id, operation, target, payload_type, state] = texts;
        let payload = if flags & FLAG_PAYLOAD == 0 {
            EventPayload::None
        } else if flags & FLAG_TYPED != 0 && !payload_type.is_empty() {
            EventPayload::Typed(payload)
        } else if flags & FLAG_JSON != 0 {
            EventPayload::Json(payload)
        } else {
            EventPayload::Raw(payload)
        };
        Ok(Self {
            operation_id, operation, target, kind,
            state: (flags & FLAG_STATE != 0).then_some(state),
            cancel_requested: flags & FLAG_CANCEL_REQUESTED != 0,
            payload_type, payload, timestamp_ns,
        })
    }

    fn decode_json(wire: &[u8]) -> Result<Self> {
        let value: JsonValue = serde_json::from_slice(wire)
            .map_err(|error| Error::Codec(format!("Operation event is neither binary nor JSON: {error}")))?;
        let text = |key: &str| value.get(key).and_then(JsonValue::as_str).unwrap_or("").to_string();
        let kind = text("kind");
        Ok(Self {
            operation_id: text("operation_id"),
            operation: text("operation"),
            target: text("target"),
            kind: EventKind::ALL.into_iter().find(|known| known.as_str() == kind)
                .ok_or_else(|| Error::Codec(format!("unsupported Operation event kind: {kind}")))?,
            state: value.get("state").and_then(JsonValue::as_str).map(str::to_string),
            cancel_requested: value.get("cancel_requested").and_then(JsonValue::as_bool).unwrap_or(false),
            payload_type: text("payload_type"),
            payload: match value.get("payload") {
                None | Some(JsonValue::Null) => EventPayload::None,
                Some(payload) => EventPayload::Json(payload.to_string().into_bytes()),
            },
            timestamp_ns: value.get("ts").and_then(JsonValue::as_i64).unwrap_or(0),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: [&str; 10] = [
        "feedback-json", "feedback-raw", "feedback-typed", "result-json", "result-typed", "result-typed-message",
        "state-cancel-requested", "state-json-string-type", "state-terminal", "state-typed",
    ];

    fn fixture(name: &str) -> JsonValue {
        let path = format!("{}/../testdata/wire/operation-event-{name}.json", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn wire(document: &JsonValue) -> Vec<u8> {
        crate::hex::decode(document["wire_hex"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn the_python_events_are_read_and_written_back_unchanged() {
        for name in FIXTURES {
            let document = fixture(name);
            let expected = &document["decoded"];
            let event = OperationEvent::decode(&wire(&document)).unwrap();
            let text = |key: &str| expected[key].as_str().unwrap_or("").to_string();
            assert_eq!(event.operation_id, text("operation_id"), "{name}");
            assert_eq!(event.operation, text("operation"), "{name}");
            assert_eq!(event.target, text("target"), "{name}");
            assert_eq!(event.kind.as_str(), text("kind"), "{name}");
            assert_eq!(event.payload_type, text("payload_type"), "{name}");
            assert_eq!(event.state.as_deref(), expected["state"].as_str(), "{name}");
            assert_eq!(event.cancel_requested, expected.get("cancel_requested").is_some(), "{name}");
            assert_eq!(event.timestamp_ns, expected["ts"].as_i64().unwrap(), "{name}");
            let bytes = crate::hex::decode(document["layout"]["payload_hex"].as_str().unwrap()).unwrap();
            let flags = document["layout"]["flag_names"].to_string();
            let payload = match (flags.contains("PAYLOAD"), flags.contains("TYPED"), flags.contains("JSON")) {
                (false, ..) => EventPayload::None,
                (_, true, _) => EventPayload::Typed(bytes),
                (_, _, true) => EventPayload::Json(bytes),
                _ => EventPayload::Raw(bytes),
            };
            assert_eq!(event.payload, payload, "{name}");
            assert_eq!(event.encode().unwrap(), wire(&document), "{name}");
        }
    }

    #[test]
    fn damaged_events_are_errors_and_json_events_are_still_read() {
        let bytes = wire(&fixture("feedback-json"));
        let error = |wire: &[u8]| OperationEvent::decode(wire).unwrap_err().to_string();
        assert!(error(&bytes[..bytes.len() - 1]).contains("truncated"));
        assert!(error(&bytes[..29]).contains("header"));
        for (at, value) in [(4, 2), (5, 9)] {
            let mut other = bytes.clone();
            other[at] = value;
            assert!(error(&other).contains("header"));
        }
        let legacy = br#"{"operation_id":"op","operation":"move","target":"arm","kind":"result","payload":{"x":1},"ts":5}"#;
        let event = OperationEvent::decode(legacy).unwrap();
        assert_eq!((event.operation_id.as_str(), event.kind, event.timestamp_ns), ("op", EventKind::Result, 5));
        assert_eq!(event.payload, EventPayload::Json(br#"{"x":1}"#.to_vec()));
        assert!(error(br#"{"kind":"progress"}"#).contains("unsupported Operation event kind"));
        let long = OperationEvent { operation_id: "x".repeat(70_000), ..event };
        assert!(long.encode().unwrap_err().to_string().contains("operation_id exceeds"));
    }
}
