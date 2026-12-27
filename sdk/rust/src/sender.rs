//! Who sent a request: the plain name, or the identity Control proved.
use serde_json::{Map, Value as JsonValue};

const SOURCE_PREFIX: &str = "__r2kernel_authority_v1__:";
const HOST_PREFIX: &str = "__r2kernel_host_v1__:";
const MAX_CONTEXT_BYTES: usize = 4096;

/// The registration and binding that Control verified for one Control request.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SourceAuthority {
    /// The host whose Control proved the caller.
    pub peer: String,
    /// Identifies the run of that Control; a restart changes it.
    pub epoch: String,
    /// The subsystem that sent the request.
    pub source: String,
    /// Its session with Control.
    pub source_session: String,
    /// Its registration.
    pub source_registration: String,
    /// The bound requirement, such as `component.odometry.imu`.
    pub source_reference: String,
    /// The subsystem that received the request.
    pub target: String,
    /// The session of the target with Control.
    pub target_session: String,
    /// The registration of the target.
    pub target_registration: String,
    /// The provided interface that the request arrived at.
    pub interface: String,
    /// Changes whenever an operator changes the bindings.
    pub binding_revision: String,
    /// The Control topic.
    pub topic: String,
}

/// The other host that Control verified for one Procedure or Operation request.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HostAuthority {
    /// Always `protocol`.
    pub kind: String,
    /// The other host.
    pub peer: String,
    /// Identifies the run of Control on that host; a restart changes it.
    pub epoch: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Caller {
    /// The subsystem, `host:<peer>`, or empty when it was not named.
    pub name: String,
    pub source: Option<SourceAuthority>,
    pub host: Option<HostAuthority>,
}

impl Caller {
    /// Reads the sender of a request. A proven identity is accepted only over
    /// a connection of Control itself (`verified`).
    pub fn read(sender: &str, topic: &str, verified: bool) -> Result<Self, &'static str> {
        if !sender.starts_with("__r2kernel_authority_") && !sender.starts_with("__r2kernel_host_") {
            return Ok(Self { name: sender.trim().to_string(), ..Self::default() });
        }
        if !verified {
            return Err("Authenticated transport context requires a verified manager connection");
        }
        let (text, of_source) = match (sender.strip_prefix(SOURCE_PREFIX), sender.strip_prefix(HOST_PREFIX)) {
            (Some(text), _) => (text, true),
            (_, Some(text)) => (text, false),
            _ => return Err("Unsupported authenticated transport context"),
        };
        if text.len() > MAX_CONTEXT_BYTES {
            return Err("Unsupported authenticated transport context");
        }
        let mut fields = Fields::parse(text)?;
        if of_source {
            let source = SourceAuthority {
                peer: fields.take("peer")?,
                epoch: fields.take("epoch")?,
                source: fields.take("source")?,
                source_session: fields.take("source_session")?,
                source_registration: fields.take("source_registration")?,
                source_reference: fields.take("source_reference")?,
                target: fields.take("target")?,
                target_session: fields.take("target_session")?,
                target_registration: fields.take("target_registration")?,
                interface: fields.take("interface")?,
                binding_revision: fields.take("binding_revision")?,
                topic: fields.take("topic")?,
            };
            fields.finish()?;
            if source.topic != topic {
                return Err("Authenticated Control route mismatch");
            }
            return Ok(Self { name: source.source.clone(), source: Some(source), host: None });
        }
        let host = HostAuthority { kind: fields.take("kind")?, peer: fields.take("peer")?, epoch: fields.take("epoch")? };
        fields.take_optional("codec_source")?;
        fields.finish()?;
        if host.kind != "protocol" {
            return Err("Authenticated host authority kind mismatch");
        }
        Ok(Self { name: format!("host:{}", host.peer), source: None, host: Some(host) })
    }
}

/// A context has exactly the named text fields.
struct Fields(Map<String, JsonValue>);

const MALFORMED: &str = "Malformed authenticated transport context";

impl Fields {
    fn parse(text: &str) -> Result<Self, &'static str> {
        match serde_json::from_str(text) {
            Ok(JsonValue::Object(fields)) => Ok(Self(fields)),
            _ => Err(MALFORMED),
        }
    }

    fn take_optional(&mut self, name: &str) -> Result<String, &'static str> {
        match self.0.remove(name) {
            Some(JsonValue::String(text)) => Ok(text),
            _ => Err(MALFORMED),
        }
    }

    fn take(&mut self, name: &str) -> Result<String, &'static str> {
        self.take_optional(name).and_then(|text| if text.is_empty() { Err(MALFORMED) } else { Ok(text) })
    }

    fn finish(self) -> Result<(), &'static str> {
        if self.0.is_empty() { Ok(()) } else { Err(MALFORMED) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn host_contexts_follow_the_shared_cases() {
        let cases = crate::yaml::shared_cases("host-authority.yaml");
        assert_eq!(cases.len(), 8);
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let read = Caller::read(case["sender"].as_str().unwrap(), "procedure.call", case["verified"] == true);
            if let Some(error) = case.get("error").and_then(JsonValue::as_str) {
                assert!(read.unwrap_err().contains(error), "{name}");
                continue;
            }
            let caller = read.unwrap();
            assert_eq!(caller.name, case["handler_sender"], "{name}");
            let authority = caller.host.map_or(JsonValue::Null, |host| {
                json!({"kind": host.kind, "peer": host.peer, "epoch": host.epoch})
            });
            assert_eq!(authority, case["authority"], "{name}");
        }
    }

    #[test]
    fn a_source_context_must_name_the_requested_topic() {
        let fields = ["peer", "epoch", "source", "source_session", "source_registration", "source_reference", "target",
            "target_session", "target_registration", "interface", "binding_revision", "topic"];
        let context: Map<_, _> = fields.iter().map(|field| (field.to_string(), json!(format!("a {field}")))).collect();
        let sender = |context: &Map<String, JsonValue>| format!("{SOURCE_PREFIX}{}", JsonValue::Object(context.clone()));
        let caller = Caller::read(&sender(&context), "a topic", true).unwrap();
        assert_eq!(caller.name, "a source");
        assert_eq!(caller.source.unwrap().binding_revision, "a binding_revision");
        assert_eq!(Caller::read(&sender(&context), "other", true), Err("Authenticated Control route mismatch"));
        assert!(Caller::read(&sender(&context), "a topic", false).is_err());
        for field in fields {
            let mut incomplete = context.clone();
            incomplete[field] = json!("");
            assert_eq!(Caller::read(&sender(&incomplete), "a topic", true), Err(MALFORMED), "{field}");
        }
        let mut longer = context.clone();
        longer.insert("role".into(), json!("operator"));
        assert_eq!(Caller::read(&sender(&longer), "a topic", true), Err(MALFORMED));
    }
}
