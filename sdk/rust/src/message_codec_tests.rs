//! Every generated message against the codec of the runtime library.
//!
//! The lists of messages are generated together with the types.
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::message::{Bytes, Field, Message, MessageWorkspace, TypedCodec};
use crate::prepared_codec::{CodecWorkspace, PreparedSchemaContext};

/// The generated output for the test package.
mod vendor {
    include!("../testdata/vendor/messages.rs");
}

/// How to fill a message.
#[derive(Clone, Copy)]
struct Fill {
    optional: bool,
    items: usize,
    /// Different for every value, so that exchanged fields show.
    next: u16,
}

/// A value to test with, and the same value for the JSON encoder.
trait Sample: Field {
    fn sample(fill: &mut Fill) -> Self;
    fn json(&self) -> Value;
}

macro_rules! sample_scalars { ($($type:ty: |$next:ident| $value:expr;)*) => { $(
    impl Sample for $type {
        fn sample(fill: &mut Fill) -> Self {
            fill.next += 1;
            let $next = fill.next;
            $value
        }
        fn json(&self) -> Value {
            json!(self)
        }
    }
)* } }

sample_scalars! {
    bool: |next| next % 2 == 1;
    u8: |next| next as u8;
    u16: |next| u16::MAX - next;
    u32: |next| u32::MAX - u32::from(next);
    i32: |next| i32::MIN + i32::from(next);
    i64: |next| i64::MIN + i64::from(next);
    f32: |next| f32::from(next) / -3.0;
    f64: |next| f64::from(next) / 3.0;
    String: |next| format!("\u{ac12} {next}");
}

impl Sample for Bytes {
    fn sample(fill: &mut Fill) -> Self {
        fill.next += 1;
        Self(fill.next.to_le_bytes().to_vec())
    }
    fn json(&self) -> Value {
        self.iter().map(|byte| format!("{byte:02x}")).collect::<String>().into()
    }
}

impl<T: Sample> Sample for Option<T> {
    fn sample(fill: &mut Fill) -> Self {
        fill.optional.then(|| T::sample(fill))
    }
    fn json(&self) -> Value {
        self.as_ref().map_or(Value::Null, T::json)
    }
}

impl<T: Sample> Sample for Vec<T> {
    fn sample(fill: &mut Fill) -> Self {
        (0..fill.items).map(|_| T::sample(fill)).collect()
    }
    fn json(&self) -> Value {
        self.iter().map(T::json).collect()
    }
}

impl<T: Sample, const COUNT: usize> Sample for [T; COUNT] {
    fn sample(fill: &mut Fill) -> Self {
        std::array::from_fn(|_| T::sample(fill))
    }
    fn json(&self) -> Value {
        self.iter().map(T::json).collect()
    }
}

/// Encodes and decodes a value of `M`, which must give the bytes of the JSON
/// way and the same value again.
fn check<M: Message + Sample + PartialEq + std::fmt::Debug>(context: &PreparedSchemaContext) {
    let codec = context.prepare(M::REF).unwrap_or_else(|error| panic!("{}: {error}", M::REF));
    let typed = TypedCodec::<M>::new(&codec).unwrap_or_else(|error| panic!("{}: {error}", M::REF));
    let mut workspace = MessageWorkspace::default();
    for (optional, items) in [(true, 2), (false, 1), (false, 0)] {
        let value = M::sample(&mut Fill { optional, items, next: 0 });
        let bytes = typed.encode(&value, &mut workspace).unwrap().to_vec();
        let mut json_workspace = CodecWorkspace::new();
        let json = codec.encode_json(&value.json(), &mut json_workspace)
            .unwrap_or_else(|error| panic!("{}: {error} for {}", M::REF, value.json()));
        assert_eq!(bytes, json, "{} with optional fields: {optional}, items: {items}", M::REF);
        assert_eq!(typed.decode(&bytes, &mut workspace).unwrap(), value);
    }
}

/// Defines `check_all` for the messages of a generated list.
macro_rules! samples { ($($message:path { $($field:ident: $name:literal),* })*) => {
    $(impl Sample for $message {
        #[allow(unused_variables)]
        fn sample(fill: &mut Fill) -> Self {
            Self { $($field: Sample::sample(fill)),* }
        }
        #[allow(unused_mut)]
        fn json(&self) -> Value {
            let mut fields = Map::new();
            $(match self.$field.json() {
                Value::Null => {}
                value => drop(fields.insert($name.into(), value)),
            })*
            Value::Object(fields)
        }
    })*

    /// Returns the number of messages.
    fn check_all(context: &PreparedSchemaContext) -> usize {
        let checks: &[fn(&PreparedSchemaContext)] = &[$(check::<$message>),*];
        checks.iter().for_each(|check| check(context));
        checks.len()
    }
} }

mod standard_list {
    use super::*;
    include!("../testdata/standard_samples.rs");

    #[test]
    fn every_standard_message_has_the_layout_and_bytes_of_the_runtime() {
        assert!(check_all(&PreparedSchemaContext::new(Some(vec![])).unwrap()) > 100);
    }
}

mod vendor_list {
    use super::*;
    include!("../testdata/vendor/samples.rs");

    #[test]
    fn every_message_of_a_package_has_the_layout_and_bytes_of_the_runtime() {
        let spec = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/vendor/spec");
        assert!(check_all(&PreparedSchemaContext::new(Some(vec![spec])).unwrap()) > 10);
    }
}
