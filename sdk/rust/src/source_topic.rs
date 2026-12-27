//! The calling subsystem in a Control topic.
//!
//! Every Control request names its caller in the topic. This identifies the
//! caller to Control, which checks it; it is not a proof by itself. The rules
//! are those of `r2kernel/core/control_source_topic.py`.
const RESERVED_TOPIC_PREFIX: &str = "__r2kernel_source_";
const SOURCE_TOPIC_PREFIX: &str = "__r2kernel_source_v1__:";
const CONTROL_BACKEND_SOURCE: &str = "r2kernel-control-local";
const RESERVED_SOURCE_PREFIXES: [&str; 3] = ["r2kernel-control-local-", "__r2kernel_authority_", "__r2kernel_host_"];

fn check(value: &str, name: &str, maximum: usize) -> Result<(), String> {
    if value.is_empty() || value.len() > maximum {
        return Err(format!("{name} must contain 1..{maximum} UTF-8 bytes"));
    }
    if value.contains('\0') {
        return Err(format!("{name} must not contain NUL"));
    }
    Ok(())
}

pub(crate) fn encode_source_topic(source: &str, topic: &str) -> Result<String, String> {
    check(source, "source name", 128)?;
    let name = source.trim();
    if name == CONTROL_BACKEND_SOURCE || RESERVED_SOURCE_PREFIXES.iter().any(|prefix| name.starts_with(prefix)) {
        return Err("reserved_name: Control source identity is reserved for the backend".into());
    }
    check(topic, "topic", 1024)?;
    if topic.starts_with(RESERVED_TOPIC_PREFIX) {
        return Err("original topic uses the reserved managed-source prefix".into());
    }
    let mut encoded = String::with_capacity(SOURCE_TOPIC_PREFIX.len() + source.len() * 2 + 1 + topic.len());
    encoded.push_str(SOURCE_TOPIC_PREFIX);
    for byte in source.bytes() {
        encoded.push_str(&format!("{byte:02x}"));
    }
    encoded.push(':');
    encoded.push_str(topic);
    Ok(encoded)
}

#[cfg(test)]
mod tests {
    use super::encode_source_topic;

    #[test]
    fn the_caller_is_hexadecimal_and_the_topic_stays_readable() {
        assert_eq!(encode_source_topic("component.owner", "servo_joint").unwrap(),
            "__r2kernel_source_v1__:636f6d706f6e656e742e6f776e6572:servo_joint");
        assert!(encode_source_topic("component.\u{d314}", "arm:servo").unwrap().ends_with(":arm:servo"));
    }

    #[test]
    fn reserved_and_malformed_names_are_refused() {
        for source in ["", "r2kernel-control-local", "r2kernel-control-local-1", " __r2kernel_host_x", "nul\0"] {
            assert!(encode_source_topic(source, "topic").is_err(), "{source:?}");
        }
        assert!(encode_source_topic(&"x".repeat(129), "topic").is_err());
        for topic in ["", "__r2kernel_source_v2__:x", "nul\0"] {
            assert!(encode_source_topic("component.owner", topic).is_err(), "{topic:?}");
        }
    }
}
