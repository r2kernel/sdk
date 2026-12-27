//! Immutable snapshot codecs; scratch is owned by the calling interface.
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use serde::Serialize;
use serde_json::Value as JsonValue;

pub use crate::library::CodecNode;
use crate::message::{Message, MessageWorkspace, TypedCodec};
use crate::library::{CodecOutput, LibraryError, LibraryResult, RawCodec, SchemaContext};

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Absent = 0,
    Message = 1,
    Array = 2,
    UInt8 = 3,
    UInt16 = 4,
    Int32 = 5,
    UInt32 = 6,
    Int64 = 7,
    Float32 = 8,
    Float64 = 9,
    Bool = 10,
    String = 11,
    Bytes = 12,
}
impl NodeKind {
    pub fn node(self) -> CodecNode {
        CodecNode {
            kind: self as u32,
            children_start: 0,
            children_count: 0,
            bits: 0,
            data: std::ptr::null(),
            data_len: 0,
        }
    }
}

#[derive(Clone)]
pub struct PreparedSchemaContext {
    inner: Arc<SchemaContext>,
}
impl PreparedSchemaContext {
    /// None captures effective roots; an explicit list is exclusive and ordered.
    pub fn new(roots: Option<Vec<PathBuf>>) -> LibraryResult<Self> {
        Ok(Self { inner: SchemaContext::new(roots.as_deref())? })
    }
    pub fn prepare(&self, reference: &str) -> LibraryResult<PreparedCodec> {
        let inner = self.inner.prepare(reference)?;
        let mut output = CodecOutput::new()?;
        inner.describe(&mut output)?;
        let description: JsonValue = serde_json::from_slice(output.bytes()).map_err(|_| LibraryError::InvalidArgument)?;
        let text = |value: &JsonValue| value.as_str().map(str::to_string).ok_or(LibraryError::InvalidArgument);
        let metadata = CodecMetadata {
            reference: text(&description["graph"]["message"])?,
            fingerprint: text(&description["fingerprint"])?,
            source: text(&description["source"])?,
        };
        Ok(PreparedCodec { inner: Arc::new(inner), metadata })
    }
    pub fn spec_text(&self, relative_path: &str) -> LibraryResult<String> {
        self.inner.spec_text(relative_path)
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CodecMetadata {
    #[serde(rename = "ref")]
    pub reference: String,
    pub fingerprint: String,
    pub source: String,
}
#[derive(Clone)]
pub struct PreparedCodec {
    inner: Arc<RawCodec>,
    metadata: CodecMetadata,
}
/// Reused storage of one caller. It is allocated at the first use.
#[derive(Default)]
pub struct CodecWorkspace {
    output: Option<CodecOutput>,
    json: Vec<u8>,
}
impl CodecWorkspace {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn bytes(&self) -> &[u8] {
        self.output.as_ref().map_or(&[], CodecOutput::bytes)
    }
    pub fn nodes(&self) -> &[CodecNode] {
        self.output.as_ref().map_or(&[], CodecOutput::nodes)
    }
    fn output(&mut self) -> LibraryResult<&mut CodecOutput> {
        if self.output.is_none() {
            self.output = Some(CodecOutput::new()?);
        }
        self.output.as_mut().ok_or(LibraryError::NotInitialized)
    }
}
impl PreparedCodec {
    pub fn metadata(&self) -> &CodecMetadata {
        &self.metadata
    }
    pub fn encode_json<'a>(
        &self,
        value: &JsonValue,
        workspace: &'a mut CodecWorkspace,
    ) -> LibraryResult<&'a [u8]> {
        let mut json = std::mem::take(&mut workspace.json);
        json.clear();
        let written = serde_json::to_writer(&mut json, value).map_err(|_| LibraryError::InvalidArgument);
        let result = written.and_then(|()| self.inner.encode_json(&json, workspace.output()?));
        workspace.json = json;
        result.map(|()| workspace.bytes())
    }
    pub fn decode_json(
        &self,
        payload: &[u8],
        workspace: &mut CodecWorkspace,
    ) -> LibraryResult<JsonValue> {
        self.inner.decode_json(payload, workspace.output()?)?;
        serde_json::from_slice(workspace.bytes()).map_err(|_| LibraryError::InvalidArgument)
    }
    /// # Safety
    /// String/byte spans must remain readable for this call and must not alias workspace storage.
    pub unsafe fn encode_nodes<'a>(
        &self,
        nodes: &[CodecNode],
        workspace: &'a mut CodecWorkspace,
    ) -> LibraryResult<&'a [u8]> {
        self.inner.encode_nodes(nodes, workspace.output()?)?;
        Ok(workspace.bytes())
    }
    /// String/byte node pointers borrow payload; both payload and workspace are
    /// borrowed for the result lifetime. Dereferencing raw node spans is unsafe.
    pub fn decode_nodes<'a>(
        &self,
        payload: &'a [u8],
        workspace: &'a mut CodecWorkspace,
    ) -> LibraryResult<&'a [CodecNode]> {
        self.inner.decode_nodes(payload, workspace.output()?)?;
        Ok(workspace.nodes())
    }
}

pub(crate) struct PreparedRegistry {
    pub context: PreparedSchemaContext,
    pub codecs: BTreeMap<String, PreparedCodec>,
    pub contract_codecs: BTreeMap<String, BTreeMap<String, CodecMetadata>>,
    pub id: usize,
    lifetime: Arc<()>,
    /// Messages that only this subsystem's own calls use, prepared at the first call.
    late: std::sync::RwLock<BTreeMap<String, Arc<PreparedCodec>>>,
}
impl PreparedRegistry {
    pub fn new(context: PreparedSchemaContext) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
        Self {
            context,
            codecs: BTreeMap::new(),
            contract_codecs: BTreeMap::new(),
            id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            lifetime: Arc::new(()),
            late: Default::default(),
        }
    }
    /// Runs `action` with the codec of `reference`.
    pub fn with_codec<T>(
        &self, reference: &str, action: impl FnOnce(&PreparedCodec) -> crate::Result<T>,
    ) -> crate::Result<T> {
        if let Some(codec) = self.codecs.get(reference) {
            return action(codec);
        }
        let late = crate::sync::read(&self.late).get(reference).cloned();
        if let Some(codec) = late {
            return action(&codec);
        }
        let codec = Arc::new(self.context.prepare(reference)
            .map_err(|error| crate::Error::Contract(format!("message {reference} is not in the dictionary: {error}")))?);
        crate::sync::write(&self.late).insert(reference.into(), Arc::clone(&codec));
        action(&codec)
    }
    /// The program and the dictionary must have the same definition of `M`.
    pub fn check<M: Message>(&self) -> crate::Result<()> {
        self.with_codec(M::REF, |codec| TypedCodec::<M>::new(codec).map(|_| ()))
    }
    pub fn encode<M: Message>(&self, value: &M) -> crate::Result<Vec<u8>> {
        self.with_codec(M::REF, |codec| {
            let codec = TypedCodec::<M>::new(codec)?;
            TYPED_WORKSPACE.with_borrow_mut(|workspace| codec.encode(value, workspace).map(<[u8]>::to_vec))
        })
    }
    pub fn encode_json(&self, reference: &str, value: &JsonValue) -> crate::Result<Vec<u8>> {
        self.with_codec(reference, |codec| Ok(codec.encode_json(value, &mut CodecWorkspace::new())?.to_vec()))
    }
    #[cfg(test)]
    pub fn decode_json<M: Message>(&self, value: &JsonValue) -> crate::Result<M> {
        self.decode(&self.encode_json(M::REF, value)?)
    }
    pub fn decode<M: Message>(&self, payload: &[u8]) -> crate::Result<M> {
        self.with_codec(M::REF, |codec| {
            let codec = TypedCodec::<M>::new(codec)?;
            TYPED_WORKSPACE.with_borrow_mut(|workspace| codec.decode(payload, workspace))
        })
    }
    pub fn prepare(&mut self, reference: &str) -> LibraryResult<()> {
        if reference.contains('/') {
            if !self.codecs.contains_key(reference) {
                self.codecs
                    .insert(reference.into(), self.context.prepare(reference)?);
            }
        } else if !is_raw_type(reference) {
            return Err(LibraryError::InvalidArgument);
        }
        Ok(())
    }
    pub fn get(&self, reference: &str) -> Result<&PreparedCodec, String> {
        self.codecs.get(reference).ok_or_else(||format!("Message '{reference}' was not prepared by the initialization"))
    }
    pub fn metadata(&self) -> BTreeMap<String, CodecMetadata> {
        self.codecs
            .iter()
            .map(|(reference, codec)| (reference.clone(), codec.metadata().clone()))
            .collect()
    }
}

fn is_raw_type(reference: &str) -> bool {
    let mut reference = reference.trim();
    if reference.is_empty() {
        return true;
    }
    // Iterative validation avoids recursion for untrusted raw type expressions.
    loop {
        if matches!(
            reference,
            "bool"
                | "boolean"
                | "bytes"
                | "float32"
                | "float64"
                | "double"
                | "int32"
                | "int64"
                | "str"
                | "string"
                | "uint8"
                | "uint16"
                | "uint32"
        ) {
            return true;
        }
        if let Some(element) = reference.strip_suffix("_array") {
            reference = element.trim();
            continue;
        }
        if let Some(inner) = reference
            .strip_prefix("vector<")
            .and_then(|value| value.strip_suffix('>'))
        {
            reference = inner.trim();
            continue;
        }
        if let Some(inner) = reference
            .strip_prefix("array<")
            .and_then(|value| value.strip_suffix('>'))
        {
            if let Some((element, count)) = inner.rsplit_once(',') {
                if count
                    .trim()
                    .parse::<usize>()
                    .map(|count| count > 0)
                    .unwrap_or(false)
                {
                    reference = element.trim();
                    continue;
                }
            }
        }
        return false;
    }
}

// Workspaces are isolated by runtime generation, endpoint, and execution thread.
// Owned JSON/byte results leave this scope; no borrowed node spans escape it.
struct ManagedWorkspace {
    lifetime: std::sync::Weak<()>,
    output: CodecWorkspace,
}
thread_local! {
    static TYPED_WORKSPACE: std::cell::RefCell<MessageWorkspace> = std::cell::RefCell::default();
}
thread_local! {
    static MANAGED_WORKSPACES: std::cell::RefCell<BTreeMap<(usize, String), ManagedWorkspace>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
}
fn with_workspace<T>(
    registry: &PreparedRegistry,
    key: String,
    transform: impl FnOnce(&mut CodecWorkspace) -> crate::ClientResult<T>,
) -> crate::ClientResult<T> {
    MANAGED_WORKSPACES.with(|workspaces| {
        let mut workspaces = workspaces.borrow_mut();
        let key = (registry.id, key);
        if !workspaces.contains_key(&key) {
            // Reclaim retired runtime generations on this thread's next cold
            // interface use, including generations destroyed on another thread.
            // Existing interfaces do not scan the cache on their packet path.
            workspaces.retain(|_, workspace| workspace.lifetime.strong_count() != 0);
            workspaces.insert(
                key.clone(),
                ManagedWorkspace {
                    lifetime: Arc::downgrade(&registry.lifetime),
                    output: CodecWorkspace::new(),
                },
            );
        }
        transform(&mut workspaces.get_mut(&key).unwrap().output)
    })
}
pub(crate) fn managed_encode(
    registry: &PreparedRegistry,
    endpoint: &str,
    reference: &str,
    value: &JsonValue,
) -> crate::ClientResult<Vec<u8>> {
    let codec = registry.get(reference)?;
    with_workspace(
        registry,
        format!("{endpoint}/encode/{reference}"),
        |output| Ok(codec.encode_json(value, output)?.to_vec()),
    )
}
pub(crate) fn managed_decode(
    registry: &PreparedRegistry,
    endpoint: &str,
    reference: &str,
    payload: &[u8],
) -> crate::ClientResult<JsonValue> {
    Ok(registry.with_codec(reference, |codec| {
        Ok(with_workspace(registry, format!("{endpoint}/decode/{reference}"), |output| Ok(codec.decode_json(payload, output)?))?)
    })?)
}

impl Drop for PreparedRegistry {
    fn drop(&mut self) {
        // During thread teardown TLS may already be destroyed; its own storage
        // is then gone. Normal termination removes this generation's workspaces.
        let _ = MANAGED_WORKSPACES
            .try_with(|workspaces| workspaces.borrow_mut().retain(|(id, _), _| *id != self.id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interface_cache_reclaims_generations_dropped_on_another_thread() {
        let reference = "msg.core.common.primitive.v1/Int32Value";
        for _ in 0..20 {
            let mut registry =
                PreparedRegistry::new(PreparedSchemaContext::new(Some(vec![])).unwrap());
            registry.prepare(reference).unwrap();
            managed_encode(
                &registry,
                "echo",
                reference,
                &serde_json::json!({"value":1}),
            )
            .unwrap();
            MANAGED_WORKSPACES.with(|workspaces| {
                let workspaces = workspaces.borrow();
                assert_eq!(workspaces.len(), 1);
                assert!(workspaces.keys().all(|(id, _)| *id == registry.id));
            });
            // Its Drop cannot clear this thread's cache, so the next generation
            // must reclaim it through the lifetime token rather than Drop alone.
            std::thread::spawn(move || drop(registry)).join().unwrap();
        }
        MANAGED_WORKSPACES.with(|workspaces| workspaces.borrow_mut().clear());
    }
}
