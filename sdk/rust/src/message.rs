//! Messages as Rust structs, written directly in the node form of the runtime.
//!
//! The node form has positions and no field names. A generated struct therefore
//! carries the fingerprint of its message, and the SDK refuses a runtime
//! whose dictionary has another one: two exchanged fields of one type would
//! otherwise exchange their values without an error.
use std::marker::PhantomData;

use crate::error::{Error, Result};
use crate::library::CodecNode;
use crate::prepared_codec::{CodecWorkspace, NodeKind, PreparedCodec};

/// A message of the dictionary. Implemented by generated code only.
pub trait Message: Sized + Send + 'static {
    /// The versioned name, such as `msg.sensor.imu.v1/ImuCycleRequest`.
    const REF: &'static str;
    /// The fingerprint of the message the code was generated from.
    const FINGERPRINT: &'static str;
    /// Number of fields.
    #[doc(hidden)]
    const FIELDS: usize;
    /// Writes every field, the first at node `at`.
    #[doc(hidden)]
    fn write_fields<'a>(&'a self, nodes: &mut NodeWriter<'a>, at: usize);
    /// Reads every field, the first at node `at`.
    #[doc(hidden)]
    fn read_fields(nodes: &NodeReader<'_>, at: usize) -> Result<Self, DecodeError>;
    /// The text of the field `name`; `None` when it has none.
    #[doc(hidden)]
    fn text_field(&self, name: &str) -> Option<&str>;
}

/// A field value of a message.
#[doc(hidden)]
pub trait Field: Sized {
    fn write<'a>(&'a self, nodes: &mut NodeWriter<'a>, at: usize);
    fn read(nodes: &NodeReader<'_>, at: usize) -> Result<Self, DecodeError>;
    fn as_text(&self) -> Option<&str> {
        None
    }
}

/// The runtime returned a node that does not fit the generated struct.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub struct DecodeError(pub &'static str);

/// The nodes of one message under construction. Text and bytes are borrowed
/// for `'a`, so no node can outlive the value it points to.
pub struct NodeWriter<'a> {
    nodes: Vec<CodecNode>,
    values: PhantomData<&'a [u8]>,
}

impl<'a> NodeWriter<'a> {
    fn set(&mut self, at: usize, kind: NodeKind, bits: u64) {
        self.nodes[at] = CodecNode { bits, ..kind.node() };
    }

    /// Adds `count` absent nodes and returns the first.
    fn grow(&mut self, count: usize) -> usize {
        let start = self.nodes.len();
        self.nodes.resize(start + count, NodeKind::Absent.node());
        start
    }

    fn parent(&mut self, at: usize, kind: NodeKind, count: usize) -> usize {
        let start = self.grow(count);
        self.nodes[at] = CodecNode { children_start: start as u32, children_count: count, ..kind.node() };
        start
    }

    pub fn bytes(&mut self, at: usize, value: &'a [u8]) {
        self.nodes[at] = CodecNode { data: value.as_ptr(), data_len: value.len(), ..NodeKind::Bytes.node() };
    }

    pub fn text(&mut self, at: usize, value: &'a str) {
        self.nodes[at] = CodecNode { data: value.as_ptr(), data_len: value.len(), ..NodeKind::String.node() };
    }

    pub fn message<M: Message>(&mut self, at: usize, value: &'a M) {
        let start = self.parent(at, NodeKind::Message, M::FIELDS);
        value.write_fields(self, start);
    }

    pub fn list<T: Field>(&mut self, at: usize, values: &'a [T]) {
        let start = self.parent(at, NodeKind::Array, values.len());
        for (index, value) in values.iter().enumerate() {
            value.write(self, start + index);
        }
    }
}

/// The nodes of one received message. Text and bytes point into its payload.
pub struct NodeReader<'a> {
    nodes: &'a [CodecNode],
    payload: PhantomData<&'a [u8]>,
}

impl NodeReader<'_> {
    fn node(&self, at: usize, kind: NodeKind, expected: &'static str) -> Result<&CodecNode, DecodeError> {
        self.nodes.get(at).filter(|node| node.kind == kind as u32).ok_or(DecodeError(expected))
    }

    pub fn is_absent(&self, at: usize) -> bool {
        self.nodes.get(at).is_none_or(|node| node.kind == NodeKind::Absent as u32)
    }

    pub fn bytes(&self, at: usize) -> Result<&[u8], DecodeError> {
        Ok(self.span(self.node(at, NodeKind::Bytes, "bytes")?))
    }

    pub fn text(&self, at: usize) -> Result<&str, DecodeError> {
        std::str::from_utf8(self.span(self.node(at, NodeKind::String, "text")?)).map_err(|_| DecodeError("UTF-8 text"))
    }

    fn span(&self, node: &CodecNode) -> &[u8] {
        if node.data.is_null() || node.data_len == 0 {
            return &[];
        }
        // SAFETY: a reader is only built in `TypedCodec::decode` from nodes the
        // library just decoded; their spans lie in the payload borrowed for the
        // reader's lifetime.
        unsafe { std::slice::from_raw_parts(node.data, node.data_len) }
    }

    pub fn message<M: Message>(&self, at: usize) -> Result<M, DecodeError> {
        let node = self.node(at, NodeKind::Message, "a message")?;
        if node.children_count != M::FIELDS {
            return Err(DecodeError("the declared number of fields"));
        }
        M::read_fields(self, node.children_start as usize)
    }

    pub fn list<T: Field>(&self, at: usize) -> Result<Vec<T>, DecodeError> {
        let node = self.node(at, NodeKind::Array, "a list")?;
        let start = node.children_start as usize;
        (start..start.saturating_add(node.children_count)).map(|index| T::read(self, index)).collect()
    }
}

macro_rules! scalar_fields { ($($type:ty: $kind:ident, |$value:ident| $to:expr, |$bits:ident| $from:expr;)*) => { $(
    impl Field for $type {
        fn write<'a>(&'a self, nodes: &mut NodeWriter<'a>, at: usize) {
            let $value = *self;
            nodes.set(at, NodeKind::$kind, $to);
        }
        fn read(nodes: &NodeReader<'_>, at: usize) -> Result<Self, DecodeError> {
            let $bits = nodes.node(at, NodeKind::$kind, stringify!($type))?.bits;
            Ok($from)
        }
    }
)* } }

scalar_fields! {
    bool: Bool, |value| u64::from(value), |bits| bits != 0;
    u8: UInt8, |value| u64::from(value), |bits| bits as u8;
    u16: UInt16, |value| u64::from(value), |bits| bits as u16;
    u32: UInt32, |value| u64::from(value), |bits| bits as u32;
    i32: Int32, |value| value as u64, |bits| bits as i32;
    i64: Int64, |value| value as u64, |bits| bits as i64;
    f32: Float32, |value| u64::from(value.to_bits()), |bits| f32::from_bits(bits as u32);
    f64: Float64, |value| value.to_bits(), |bits| f64::from_bits(bits);
}

impl Field for String {
    fn write<'a>(&'a self, nodes: &mut NodeWriter<'a>, at: usize) {
        nodes.text(at, self);
    }
    fn read(nodes: &NodeReader<'_>, at: usize) -> Result<Self, DecodeError> {
        nodes.text(at).map(str::to_string)
    }
    fn as_text(&self) -> Option<&str> {
        Some(self)
    }
}

/// The dictionary type `bytes`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Bytes(pub Vec<u8>);

impl Field for Bytes {
    fn write<'a>(&'a self, nodes: &mut NodeWriter<'a>, at: usize) {
        nodes.bytes(at, &self.0);
    }
    fn read(nodes: &NodeReader<'_>, at: usize) -> Result<Self, DecodeError> {
        nodes.bytes(at).map(|bytes| Self(bytes.to_vec()))
    }
}

impl std::ops::Deref for Bytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}
impl From<Vec<u8>> for Bytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

impl<M: Message> Field for M {
    fn write<'a>(&'a self, nodes: &mut NodeWriter<'a>, at: usize) {
        nodes.message(at, self);
    }
    fn read(nodes: &NodeReader<'_>, at: usize) -> Result<Self, DecodeError> {
        nodes.message(at)
    }
}

impl<T: Field> Field for Vec<T> {
    fn write<'a>(&'a self, nodes: &mut NodeWriter<'a>, at: usize) {
        nodes.list(at, self);
    }
    fn read(nodes: &NodeReader<'_>, at: usize) -> Result<Self, DecodeError> {
        nodes.list(at)
    }
}

impl<T: Field, const COUNT: usize> Field for [T; COUNT] {
    fn write<'a>(&'a self, nodes: &mut NodeWriter<'a>, at: usize) {
        nodes.list(at, self);
    }
    fn read(nodes: &NodeReader<'_>, at: usize) -> Result<Self, DecodeError> {
        nodes.list(at)?.try_into().map_err(|_| DecodeError("a list of the declared length"))
    }
}

impl<T: Field> Field for Option<T> {
    fn write<'a>(&'a self, nodes: &mut NodeWriter<'a>, at: usize) {
        if let Some(value) = self {
            value.write(nodes, at);
        }
    }
    fn read(nodes: &NodeReader<'_>, at: usize) -> Result<Self, DecodeError> {
        if nodes.is_absent(at) { Ok(None) } else { T::read(nodes, at).map(Some) }
    }
    fn as_text(&self) -> Option<&str> {
        self.as_ref()?.as_text()
    }
}

/// Reused storage for encoding and decoding, one per caller and thread.
#[derive(Default)]
pub(crate) struct MessageWorkspace {
    codec: CodecWorkspace,
    nodes: Vec<CodecNode>,
}
// SAFETY: the kept nodes are cleared before they are used again; their pointers
// are never read outside the encode call that wrote them.
unsafe impl Send for MessageWorkspace {}

/// The prepared codec of the message `M`, checked against its fingerprint.
pub(crate) struct TypedCodec<'a, M> {
    codec: &'a PreparedCodec,
    message: PhantomData<fn() -> M>,
}

impl<'c, M: Message> TypedCodec<'c, M> {
    pub fn new(codec: &'c PreparedCodec) -> Result<Self> {
        let metadata = codec.metadata();
        if metadata.reference != M::REF || metadata.fingerprint != M::FINGERPRINT {
            return Err(Error::Contract(format!(
                "message {} of the runtime dictionary differs from the one this program was built with; \
                 generate the message types again and rebuild (runtime {}, program {})",
                M::REF, metadata.fingerprint, M::FINGERPRINT)));
        }
        Ok(Self { codec, message: PhantomData })
    }

    pub fn encode<'a>(&self, value: &M, workspace: &'a mut MessageWorkspace) -> Result<&'a [u8]> {
        let mut nodes = std::mem::take(&mut workspace.nodes);
        nodes.clear();
        let mut writer = NodeWriter { nodes, values: PhantomData };
        let root = writer.grow(1);
        writer.message(root, value);
        // SAFETY: every text and byte node borrows from `value`, which lives
        // through this call and cannot be part of the workspace.
        let encoded = unsafe { self.codec.encode_nodes(&writer.nodes, &mut workspace.codec) }.map(|_| ());
        workspace.nodes = writer.nodes;
        encoded.map_err(|error| Error::Codec(format!("cannot encode {}: {error}", M::REF)))?;
        Ok(workspace.codec.bytes())
    }

    pub fn decode(&self, payload: &[u8], workspace: &mut MessageWorkspace) -> Result<M> {
        let nodes = self.codec.decode_nodes(payload, &mut workspace.codec)
            .map_err(|error| Error::Codec(format!("cannot decode {}: {error}", M::REF)))?;
        NodeReader { nodes, payload: PhantomData }.message(0)
            .map_err(|DecodeError(expected)| Error::Codec(format!("cannot decode {}: expected {expected}", M::REF)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prepared_codec::PreparedSchemaContext;

    #[derive(Debug, Clone, PartialEq)]
    struct Text {
        value: String,
    }
    crate::__message!(Text, "msg.core.common.primitive.v1/StringValue", "", [value]);

    #[test]
    fn another_fingerprint_stops_the_preparation() {
        let codec = PreparedSchemaContext::new(Some(vec![])).unwrap().prepare(Text::REF).unwrap();
        let error = TypedCodec::<Text>::new(&codec).err().unwrap();
        assert!(matches!(&error, Error::Contract(text) if text.contains("differs from the one this program was built with")));
    }

    #[test]
    fn a_struct_and_json_give_the_same_bytes() {
        let codec = PreparedSchemaContext::new(Some(vec![])).unwrap().prepare(Text::REF).unwrap();
        let typed = TypedCodec::<Text> { codec: &codec, message: PhantomData };
        let mut workspace = MessageWorkspace::default();
        for text in ["", "value", "\u{d55c}\u{ae00}"] {
            let value = Text { value: text.into() };
            let bytes = typed.encode(&value, &mut workspace).unwrap().to_vec();
            let json = codec.encode_json(&serde_json::json!({"value": text}), &mut CodecWorkspace::new()).unwrap().to_vec();
            assert_eq!(bytes, json);
            assert_eq!(typed.decode(&bytes, &mut workspace).unwrap(), value);
        }
        assert!(matches!(typed.decode(b"\xff\xff\xff", &mut workspace), Err(Error::Codec(_))));
    }
}
