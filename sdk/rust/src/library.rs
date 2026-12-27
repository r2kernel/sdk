//! The installed runtime library, opened at run time.
//!
//! Every call into `libr2kernel_comm` goes through this module. All functions
//! are resolved once, when the library is opened, so an older or incomplete
//! runtime is reported at start with the missing name and the library path.
//!
//! Search order (the one of the Python SDK): `R2KERNEL_PREFIX`, then
//! `/opt/r2kernel`. The library lies in `runtime/lib` of the prefix.
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex, OnceLock};

use crate::Event;

/// Installation prefix used without `R2KERNEL_PREFIX`.
pub const DEFAULT_PREFIX: &str = "/opt/r2kernel";

#[cfg(target_os = "macos")]
const LIBRARY_FILE: &str = "libr2kernel_comm.dylib";
#[cfg(not(target_os = "macos"))]
const LIBRARY_FILE: &str = "libr2kernel_comm.so";

/// One node of a decoded or to-be-encoded message (`R2KernelCodecNode`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CodecNode {
    pub kind: u32,
    pub children_start: u32,
    pub children_count: usize,
    pub bits: u64,
    pub data: *const u8,
    pub data_len: usize,
}

/// The runtime clock and its synchronization quality (`R2KernelClockSnapshot`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RawClockSnapshot {
    pub realtime_ns: i64,
    pub monotonic_ns: i64,
    pub logical_ns: i64,
    pub offset_ns: i64,
    pub rtt_ns: i64,
    pub uncertainty_ns: i64,
    pub source: u8,
    pub stable: u8,
    pub accepted_for_one_way: u8,
    pub reserved: u8,
}

/// A failed call into the runtime library.
///
/// The C interface reports a failed system call without its error number, so
/// `SystemError` cannot name the cause.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LibraryError {
    InvalidArgument,
    NotFound,
    SystemError,
    BufferTooSmall,
    NotInitialized,
    Status(i32),
    /// The library could not be opened, or lacks a function of this SDK.
    Unavailable(String),
}

impl LibraryError {
    fn from_status(status: c_int) -> Self {
        match status {
            -1 => Self::InvalidArgument,
            -2 => Self::NotFound,
            -3 => Self::SystemError,
            -4 => Self::BufferTooSmall,
            -5 => Self::NotInitialized,
            other => Self::Status(other),
        }
    }
}

impl std::fmt::Display for LibraryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidArgument => formatter.write_str("invalid argument"),
            Self::NotFound => formatter.write_str("not found"),
            Self::SystemError => formatter.write_str("the runtime library reported a system error"),
            Self::BufferTooSmall => formatter.write_str("buffer too small"),
            Self::NotInitialized => formatter.write_str("not initialized"),
            Self::Status(status) => write!(formatter, "the runtime library returned status {status}"),
            Self::Unavailable(reason) => formatter.write_str(reason),
        }
    }
}
impl std::error::Error for LibraryError {}

pub type LibraryResult<T> = Result<T, LibraryError>;

macro_rules! handles { ($($name:ident),*) => { $(
    #[repr(C)] pub(crate) struct $name { _opaque: [u8; 0] }
)* } }
handles!(RawShm, RawLock, RawEventClient, RawSchemaContext, RawPreparedCodec, RawCodecOutput);

/// Declares the function table and the loader that fills all of it or fails.
macro_rules! functions { ($($(#[$attribute:meta])* $name:ident: fn($($argument:ty),* $(,)?) $(-> $result:ty)?;)*) => {
    #[allow(non_snake_case)]
    struct Functions { $($(#[$attribute])* $name: unsafe extern "C" fn($($argument),*) $(-> $result)?),* }
    impl Functions {
        /// # Safety
        /// `handle` must be an open `libr2kernel_comm` with the declared interface.
        unsafe fn resolve(handle: NonNull<c_void>, path: &Path) -> LibraryResult<Self> {
            Ok(Self { $($(#[$attribute])* $name: {
                let symbol = concat!("r2kernel_", stringify!($name), "\0");
                let address = libc::dlsym(handle.as_ptr(), symbol.as_ptr().cast());
                if address.is_null() {
                    return Err(LibraryError::Unavailable(format!(
                        "{} has no function r2kernel_{}; the installed R2Kernel runtime does not match this SDK ({})",
                        path.display(), stringify!($name), env!("CARGO_PKG_VERSION"))));
                }
                std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($argument),*) $(-> $result)?>(address)
            }),* })
        }
    }
} }

functions! {
    clock_now_ns: fn() -> i64;
    clock_snapshot: fn(*mut RawClockSnapshot) -> c_int;
    clock_configure: fn(i64, i64, i64, u8, u8, u8) -> c_int;
    shm_open: fn(*const c_char, usize, usize, *mut *mut RawShm) -> c_int;
    #[cfg(test)]
    shm_create: fn(*const c_char, usize, usize, *mut *mut RawShm) -> c_int;
    shm_close: fn(*mut RawShm) -> c_int;
    #[cfg(test)]
    shm_unlink: fn(*const c_char) -> c_int;
    shm_publish: fn(*const RawShm, usize, *const u8, usize, u64, i64, i64) -> c_int;
    lock_create: fn(*const c_char, *mut *mut RawLock) -> c_int;
    lock_open: fn(*const c_char, *mut *mut RawLock) -> c_int;
    lock_close: fn(*mut RawLock) -> c_int;
    #[cfg(test)]
    lock_unlink: fn(*const c_char) -> c_int;
    lock_post: fn(*mut RawLock) -> c_int;
    event_client_create: fn(*const c_char, usize, usize, *mut *mut RawEventClient) -> c_int;
    event_client_close: fn(*mut RawEventClient) -> c_int;
    event_client_subscribe_ex: fn(*mut RawEventClient, *const c_char, *const c_char, usize, usize, usize, *const c_char) -> c_int;
    event_client_subscribe_latest_ex: fn(*mut RawEventClient, *const c_char, *const c_char, usize, usize, usize, *const c_char) -> c_int;
    event_client_recv_ex: fn(*mut RawEventClient, i64, *mut u8, usize, *mut usize, *mut u8, usize, *mut usize,
        *mut i64, *mut i64, *mut i64, *mut u8, usize, *mut usize) -> c_int;
    schema_context_create: fn(*const c_char, *mut *mut RawSchemaContext) -> c_int;
    schema_context_free: fn(*mut RawSchemaContext);
    schema_context_spec_text: fn(*const RawSchemaContext, *const c_char, *mut RawCodecOutput) -> c_int;
    codec_prepare: fn(*const RawSchemaContext, *const c_char, *mut *mut RawPreparedCodec) -> c_int;
    codec_prepared_free: fn(*mut RawPreparedCodec);
    codec_prepared_describe: fn(*const RawPreparedCodec, *mut RawCodecOutput) -> c_int;
    codec_prepared_encode_json: fn(*const RawPreparedCodec, *const u8, usize, *mut RawCodecOutput) -> c_int;
    codec_prepared_decode_json: fn(*const RawPreparedCodec, *const u8, usize, *mut RawCodecOutput) -> c_int;
    codec_prepared_encode_nodes: fn(*const RawPreparedCodec, *const CodecNode, usize, *mut RawCodecOutput) -> c_int;
    codec_prepared_decode_nodes: fn(*const RawPreparedCodec, *const u8, usize, *mut RawCodecOutput) -> c_int;
    codec_output_create: fn(*mut *mut RawCodecOutput) -> c_int;
    codec_output_free: fn(*mut RawCodecOutput);
    codec_output_bytes: fn(*const RawCodecOutput, *mut usize) -> *const u8;
    codec_output_nodes: fn(*const RawCodecOutput, *mut usize) -> *const CodecNode;
    #[cfg(test)]
    codec_encode_message_json_into: fn(*const c_char, *const u8, usize, *mut RawCodecOutput) -> c_int;
    codec_encode_control_request_v2: fn(u64, i64, i64, i64, i64, i64, u16, u8, *const u8, usize, *mut u8, usize, *mut usize) -> c_int;
    codec_decode_control_request_v2: fn(*const u8, usize, *mut u64, *mut i64, *mut i64, *mut i64, *mut i64, *mut i64,
        *mut u16, *mut u8, *mut u8, usize, *mut usize) -> c_int;
    codec_encode_control_response_v2: fn(u64, i64, i64, i64, i64, i64, i64, i64, i32, u8, *const u8, usize, *mut u8, usize, *mut usize) -> c_int;
    codec_decode_control_response_v2: fn(*const u8, usize, *mut u64, *mut i64, *mut i64, *mut i64, *mut i64, *mut i64,
        *mut i64, *mut i64, *mut i32, *mut u8, *mut u8, usize, *mut usize) -> c_int;
}

/// The opened library. It stays open until the process ends.
struct Library {
    path: PathBuf,
    functions: Functions,
}

fn candidate_paths() -> Vec<PathBuf> {
    let mut prefixes = Vec::new();
    if let Some(prefix) = std::env::var_os("R2KERNEL_PREFIX").filter(|prefix| !prefix.is_empty()) {
        prefixes.push(PathBuf::from(prefix));
    }
    if !prefixes.iter().any(|prefix| prefix == Path::new(DEFAULT_PREFIX)) {
        prefixes.push(PathBuf::from(DEFAULT_PREFIX));
    }
    prefixes.iter().map(|prefix| prefix.join("runtime/lib").join(LIBRARY_FILE)).collect()
}

fn open() -> LibraryResult<Library> {
    let candidates = candidate_paths();
    let Some(path) = candidates.iter().find(|path| path.is_file()) else {
        let searched = candidates.iter().map(|path| path.display().to_string()).collect::<Vec<_>>().join(", ");
        return Err(LibraryError::Unavailable(format!(
            "the R2Kernel runtime library was not found (searched: {searched}); install R2Kernel or set R2KERNEL_PREFIX")));
    };
    let name = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| LibraryError::Unavailable("the R2Kernel runtime library path contains a NUL byte".into()))?;
    // SAFETY: a valid C string; the library's initializers have no preconditions.
    let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    let Some(handle) = NonNull::new(handle) else {
        // SAFETY: dlerror returns NULL or a C string valid until the next dl call.
        let reason = unsafe {
            let message = libc::dlerror();
            if message.is_null() { "unknown error".into() } else { CStr::from_ptr(message).to_string_lossy().into_owned() }
        };
        return Err(LibraryError::Unavailable(format!("the R2Kernel runtime library could not be opened: {reason}")));
    };
    // SAFETY: `handle` was just opened; the table declares the published C interface.
    let functions = unsafe { Functions::resolve(handle, path)? };
    Ok(Library { path: path.clone(), functions })
}

fn library() -> LibraryResult<&'static Library> {
    static LIBRARY: OnceLock<LibraryResult<Library>> = OnceLock::new();
    LIBRARY.get_or_init(open).as_ref().map_err(Clone::clone)
}

fn functions() -> LibraryResult<&'static Functions> {
    library().map(|library| &library.functions)
}

/// Opens the runtime library if that has not happened yet and returns its path.
pub fn ensure_available() -> LibraryResult<&'static Path> {
    library().map(|library| library.path.as_path())
}

fn check(status: c_int) -> LibraryResult<()> {
    if status == 0 { Ok(()) } else { Err(LibraryError::from_status(status)) }
}

fn c_string(value: &str) -> LibraryResult<CString> {
    CString::new(value).map_err(|_| LibraryError::InvalidArgument)
}

fn created<T>(status: c_int, handle: *mut T) -> LibraryResult<NonNull<T>> {
    check(status)?;
    NonNull::new(handle).ok_or(LibraryError::NotInitialized)
}

// ---- clock -----------------------------------------------------------------

/// Time of the shared R2Kernel clock.
///
/// # Panics
/// Without the runtime library. A subsystem reports that error before it uses
/// the clock (see [`ensure_available`]).
pub(crate) fn clock_now_ns() -> i64 {
    match functions() {
        // SAFETY: takes no arguments.
        Ok(functions) => unsafe { (functions.clock_now_ns)() },
        Err(error) => panic!("{error}"),
    }
}

pub(crate) fn clock_snapshot() -> LibraryResult<RawClockSnapshot> {
    let mut snapshot = RawClockSnapshot::default();
    // SAFETY: a valid out pointer for the call.
    check(unsafe { (functions()?.clock_snapshot)(&mut snapshot) })?;
    Ok(snapshot)
}

pub(crate) fn clock_configure(
    offset_ns: i64, rtt_ns: i64, uncertainty_ns: i64, source: u8, stable: bool, accepted_for_one_way: bool,
) -> LibraryResult<()> {
    // SAFETY: plain values.
    check(unsafe {
        (functions()?.clock_configure)(offset_ns, rtt_ns, uncertainty_ns, source, stable.into(), accepted_for_one_way.into())
    })
}

// ---- Event shared memory and locks -----------------------------------------

/// The named Event pool of a subsystem.
pub(crate) struct SharedPool(NonNull<RawShm>);
// SAFETY: the handle is a mapping; publishing to it needs `&mut self` here.
unsafe impl Send for SharedPool {}

impl SharedPool {
    pub fn open(name: &str, slot_size: usize, slot_count: usize) -> LibraryResult<Self> {
        let (functions, name, mut handle) = (functions()?, c_string(name)?, ptr::null_mut());
        // SAFETY: valid C string and out pointer.
        let status = unsafe { (functions.shm_open)(name.as_ptr(), slot_size, slot_count, &mut handle) };
        created(status, handle).map(Self)
    }

    /// Creates the pool. Only Control does this in production; tests stand in for it.
    #[cfg(test)]
    pub fn create(name: &str, slot_size: usize, slot_count: usize) -> LibraryResult<Self> {
        let (functions, name, mut handle) = (functions()?, c_string(name)?, ptr::null_mut());
        // SAFETY: valid C string and out pointer.
        let status = unsafe { (functions.shm_create)(name.as_ptr(), slot_size, slot_count, &mut handle) };
        created(status, handle).map(Self)
    }

    #[cfg(test)]
    pub fn unlink(name: &str) -> LibraryResult<()> {
        // SAFETY: valid C string.
        check(unsafe { (functions()?.shm_unlink)(c_string(name)?.as_ptr()) })
    }

    /// Writes one Event entry, which may span several slots.
    pub fn publish(
        &mut self, slot: usize, payload: &[u8], generation: u64, timestamp_ns: i64, published_ns: i64,
    ) -> LibraryResult<()> {
        // SAFETY: a live handle and a readable payload; the library checks the bounds.
        check(unsafe {
            (functions()?.shm_publish)(self.0.as_ptr(), slot, payload.as_ptr(), payload.len(), generation, timestamp_ns, published_ns)
        })
    }
}

impl Drop for SharedPool {
    fn drop(&mut self) {
        if let Ok(functions) = functions() {
            // SAFETY: this value owns the handle.
            unsafe { (functions.shm_close)(self.0.as_ptr()) };
        }
    }
}

/// The named lock that wakes one Event subscriber.
pub(crate) struct NamedLock(NonNull<RawLock>);
// SAFETY: a process-shared semaphore; posting is thread-safe.
unsafe impl Send for NamedLock {}

impl NamedLock {
    /// Opens the lock and creates it first if needed.
    pub fn ensure(name: &str) -> LibraryResult<Self> {
        let (functions, name, mut handle) = (functions()?, c_string(name)?, ptr::null_mut());
        // SAFETY: valid C string and out pointer.
        let status = unsafe { (functions.lock_open)(name.as_ptr(), &mut handle) };
        if status == 0 {
            return created(status, handle).map(Self);
        }
        // SAFETY: as above.
        let status = unsafe { (functions.lock_create)(name.as_ptr(), &mut handle) };
        created(status, handle).map(Self)
    }

    #[cfg(test)]
    pub fn unlink(name: &str) -> LibraryResult<()> {
        // SAFETY: valid C string.
        check(unsafe { (functions()?.lock_unlink)(c_string(name)?.as_ptr()) })
    }

    pub fn post(&self) -> LibraryResult<()> {
        // SAFETY: a live handle.
        check(unsafe { (functions()?.lock_post)(self.0.as_ptr()) })
    }
}

impl Drop for NamedLock {
    fn drop(&mut self) {
        if let Ok(functions) = functions() {
            // SAFETY: this value owns the handle.
            unsafe { (functions.lock_close)(self.0.as_ptr()) };
        }
    }
}

/// Reads the subscribed Events of one subsystem.
pub(crate) struct EventReader {
    handle: NonNull<RawEventClient>,
    /// Held by one receiver for its whole wait. A subscription never takes it.
    buffers: Mutex<EventBuffers>,
}

struct EventBuffers {
    topic: Vec<u8>,
    publisher: Vec<u8>,
    payload: Vec<u8>,
}

// SAFETY: the library allows every call on one Event client to run beside the
// others except `close` (published contract of the C interface); `close` runs
// in `drop`, which owns the value.
unsafe impl Send for EventReader {}
// SAFETY: as for `Send`.
unsafe impl Sync for EventReader {}

impl EventReader {
    pub fn create(pool_name: &str, slot_size: usize, slot_count: usize) -> LibraryResult<Self> {
        let (functions, name, mut handle) = (functions()?, c_string(pool_name)?, ptr::null_mut());
        // SAFETY: valid C string and out pointer.
        let status = unsafe { (functions.event_client_create)(name.as_ptr(), slot_size, slot_count, &mut handle) };
        Ok(Self {
            handle: created(status, handle)?,
            buffers: Mutex::new(EventBuffers { topic: vec![0; 256], publisher: vec![0; 256], payload: vec![0; 4096] }),
        })
    }

    /// `replay_existing` starts at the oldest buffered Event, otherwise at the
    /// latest. May run while another thread waits in `recv`.
    #[allow(clippy::too_many_arguments)]
    pub fn subscribe(
        &self, topic: &str, publisher: &str, slot: usize, queue_depth: usize, entry_slots: usize,
        lock_name: &str, replay_existing: bool,
    ) -> LibraryResult<()> {
        let functions = functions()?;
        let (topic, publisher, lock_name) = (c_string(topic)?, c_string(publisher)?, c_string(lock_name)?);
        let subscribe = if replay_existing { functions.event_client_subscribe_ex } else { functions.event_client_subscribe_latest_ex };
        // SAFETY: a live handle and valid C strings.
        check(unsafe {
            subscribe(self.handle.as_ptr(), topic.as_ptr(), publisher.as_ptr(), slot, queue_depth, entry_slots, lock_name.as_ptr())
        })
    }

    /// Waits up to `timeout_ms` for the next Event. A too small buffer grows
    /// and the same Event is read again: the library keeps it queued.
    pub fn recv(&self, timeout_ms: i64) -> LibraryResult<Option<Event<Vec<u8>>>> {
        let functions = functions()?;
        // Only sizes and bytes of the last Event are in the buffers.
        let mut buffers = self.buffers.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let EventBuffers { topic: topic_buffer, publisher: publisher_buffer, payload: payload_buffer } = &mut *buffers;
        let mut timeout_ms = timeout_ms;
        loop {
            let (mut topic, mut publisher, mut payload) = (0usize, 0usize, 0usize);
            let (mut observed, mut published, mut received) = (0i64, 0i64, 0i64);
            // SAFETY: a live handle; every buffer is passed with its real capacity.
            let status = unsafe {
                (functions.event_client_recv_ex)(self.handle.as_ptr(), timeout_ms,
                    topic_buffer.as_mut_ptr(), topic_buffer.len(), &mut topic,
                    publisher_buffer.as_mut_ptr(), publisher_buffer.len(), &mut publisher,
                    &mut observed, &mut published, &mut received,
                    payload_buffer.as_mut_ptr(), payload_buffer.len(), &mut payload)
            };
            match status {
                0 => return Ok(Some(Event {
                    topic: text(&topic_buffer[..topic])?,
                    publisher: text(&publisher_buffer[..publisher])?,
                    timestamp_ns: observed,
                    published_at_sync_ns: published,
                    received_at_sync_ns: received,
                    message: payload_buffer[..payload].to_vec(),
                })),
                -2 => return Ok(None),
                -4 => {
                    let mut grown = false;
                    for (buffer, needed) in [(&mut *topic_buffer, topic), (&mut *publisher_buffer, publisher), (&mut *payload_buffer, payload)] {
                        if buffer.len() < needed {
                            buffer.resize(needed, 0);
                            grown = true;
                        }
                    }
                    if !grown {
                        return Err(LibraryError::BufferTooSmall);
                    }
                    timeout_ms = 0;
                }
                other => return Err(LibraryError::from_status(other)),
            }
        }
    }
}

impl Drop for EventReader {
    fn drop(&mut self) {
        if let Ok(functions) = functions() {
            // SAFETY: this value owns the handle.
            unsafe { (functions.event_client_close)(self.handle.as_ptr()) };
        }
    }
}

fn text(bytes: &[u8]) -> LibraryResult<String> {
    String::from_utf8(bytes.to_vec()).map_err(|_| LibraryError::InvalidArgument)
}

// ---- message codecs --------------------------------------------------------

/// Output storage of the codecs, reused between calls.
pub(crate) struct CodecOutput(NonNull<RawCodecOutput>);
// SAFETY: owned storage without thread affinity; changing it needs `&mut self`.
unsafe impl Send for CodecOutput {}

impl CodecOutput {
    pub fn new() -> LibraryResult<Self> {
        let mut handle = ptr::null_mut();
        // SAFETY: a valid out pointer.
        let status = unsafe { (functions()?.codec_output_create)(&mut handle) };
        created(status, handle).map(Self)
    }

    pub fn bytes(&self) -> &[u8] {
        let Ok(functions) = functions() else { return &[] };
        let mut length = 0;
        // SAFETY: the storage lives as long as `self` and changes only through `&mut self`.
        unsafe {
            let bytes = (functions.codec_output_bytes)(self.0.as_ptr(), &mut length);
            if bytes.is_null() || length == 0 { &[] } else { std::slice::from_raw_parts(bytes, length) }
        }
    }

    pub fn nodes(&self) -> &[CodecNode] {
        let Ok(functions) = functions() else { return &[] };
        let mut count = 0;
        // SAFETY: as `bytes`; the array has the published node layout.
        unsafe {
            let nodes = (functions.codec_output_nodes)(self.0.as_ptr(), &mut count);
            if nodes.is_null() || count == 0 { &[] } else { std::slice::from_raw_parts(nodes, count) }
        }
    }
}

impl Drop for CodecOutput {
    fn drop(&mut self) {
        if let Ok(functions) = functions() {
            // SAFETY: this value owns the storage.
            unsafe { (functions.codec_output_free)(self.0.as_ptr()) };
        }
    }
}

/// An immutable snapshot of the message dictionary.
pub(crate) struct SchemaContext(NonNull<RawSchemaContext>);
// SAFETY: immutable after creation (published contract of the C interface).
unsafe impl Send for SchemaContext {}
// SAFETY: as for `Send`.
unsafe impl Sync for SchemaContext {}

impl SchemaContext {
    /// `None` takes the effective search roots; a list is exclusive and ordered.
    pub fn new(roots: Option<&[PathBuf]>) -> LibraryResult<Arc<Self>> {
        let roots = roots.map(|roots| {
            let roots = roots.iter().map(|root| root.to_str().ok_or(LibraryError::InvalidArgument)).collect::<LibraryResult<Vec<_>>>()?;
            c_string(&serde_json::to_string(&roots).map_err(|_| LibraryError::InvalidArgument)?)
        }).transpose()?;
        let mut handle = ptr::null_mut();
        // SAFETY: NULL or a valid C string, and a valid out pointer.
        let status = unsafe { (functions()?.schema_context_create)(roots.as_ref().map_or(ptr::null(), |roots| roots.as_ptr()), &mut handle) };
        created(status, handle).map(|handle| Arc::new(Self(handle)))
    }

    pub fn spec_text(&self, relative_path: &str) -> LibraryResult<String> {
        let (path, output) = (c_string(relative_path)?, CodecOutput::new()?);
        // SAFETY: live handles and a valid C string.
        check(unsafe { (functions()?.schema_context_spec_text)(self.0.as_ptr(), path.as_ptr(), output.0.as_ptr()) })?;
        text(output.bytes())
    }

    pub fn prepare(&self, reference: &str) -> LibraryResult<RawCodec> {
        let (reference, mut handle) = (c_string(reference)?, ptr::null_mut());
        // SAFETY: a live handle, a valid C string and a valid out pointer.
        let status = unsafe { (functions()?.codec_prepare)(self.0.as_ptr(), reference.as_ptr(), &mut handle) };
        created(status, handle).map(RawCodec)
    }
}

impl Drop for SchemaContext {
    fn drop(&mut self) {
        if let Ok(functions) = functions() {
            // SAFETY: this value owns the handle.
            unsafe { (functions.schema_context_free)(self.0.as_ptr()) };
        }
    }
}

/// The prepared codec of one message.
pub(crate) struct RawCodec(NonNull<RawPreparedCodec>);
// SAFETY: immutable after preparation (published contract of the C interface).
unsafe impl Send for RawCodec {}
// SAFETY: as for `Send`.
unsafe impl Sync for RawCodec {}

impl RawCodec {
    /// Schema, graph, fingerprint and source of the message, as JSON bytes.
    pub fn describe(&self, output: &mut CodecOutput) -> LibraryResult<()> {
        // SAFETY: live handles.
        check(unsafe { (functions()?.codec_prepared_describe)(self.0.as_ptr(), output.0.as_ptr()) })
    }

    pub fn encode_json(&self, json: &[u8], output: &mut CodecOutput) -> LibraryResult<()> {
        // SAFETY: live handles and a readable input.
        check(unsafe { (functions()?.codec_prepared_encode_json)(self.0.as_ptr(), json.as_ptr(), json.len(), output.0.as_ptr()) })
    }

    pub fn decode_json(&self, payload: &[u8], output: &mut CodecOutput) -> LibraryResult<()> {
        // SAFETY: live handles and a readable input.
        check(unsafe { (functions()?.codec_prepared_decode_json)(self.0.as_ptr(), payload.as_ptr(), payload.len(), output.0.as_ptr()) })
    }

    /// # Safety
    /// The string and byte pointers in `nodes` must be readable during the call
    /// and must not point into `output`.
    pub unsafe fn encode_nodes(&self, nodes: &[CodecNode], output: &mut CodecOutput) -> LibraryResult<()> {
        check((functions()?.codec_prepared_encode_nodes)(self.0.as_ptr(), nodes.as_ptr(), nodes.len(), output.0.as_ptr()))
    }

    /// The string and byte pointers of the resulting nodes point into `payload`.
    pub fn decode_nodes(&self, payload: &[u8], output: &mut CodecOutput) -> LibraryResult<()> {
        // SAFETY: live handles and a readable input.
        check(unsafe { (functions()?.codec_prepared_decode_nodes)(self.0.as_ptr(), payload.as_ptr(), payload.len(), output.0.as_ptr()) })
    }
}

impl Drop for RawCodec {
    fn drop(&mut self) {
        if let Ok(functions) = functions() {
            // SAFETY: this value owns the handle.
            unsafe { (functions.codec_prepared_free)(self.0.as_ptr()) };
        }
    }
}

/// Encodes a standard message without a prepared context.
#[cfg(test)]
pub(crate) fn encode_message_json(reference: &str, json: &[u8]) -> LibraryResult<Vec<u8>> {
    let (reference, output) = (c_string(reference)?, CodecOutput::new()?);
    // SAFETY: a valid C string, a readable input and live output storage.
    check(unsafe { (functions()?.codec_encode_message_json_into)(reference.as_ptr(), json.as_ptr(), json.len(), output.0.as_ptr()) })?;
    Ok(output.bytes().to_vec())
}

// ---- timed Control envelopes -----------------------------------------------

/// Calls once for the length and once for the bytes.
fn sized_output(mut call: impl FnMut(*mut u8, usize, *mut usize) -> c_int) -> LibraryResult<Vec<u8>> {
    let mut length = 0;
    let status = call(ptr::null_mut(), 0, &mut length);
    if status != 0 && status != -4 {
        return Err(LibraryError::from_status(status));
    }
    let mut output = vec![0; length];
    check(call(output.as_mut_ptr(), output.len(), &mut length))?;
    output.truncate(length);
    Ok(output)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RequestEnvelope {
    pub request_id: u64,
    pub generated_at_sync_ns: i64,
    pub sent_at_sync_ns: i64,
    pub execute_at_sync_ns: i64,
    pub valid_until_sync_ns: i64,
    pub max_lateness_ns: i64,
    pub priority: u16,
    pub late_policy: u8,
}

impl RequestEnvelope {
    pub fn encode(&self, payload: &[u8]) -> LibraryResult<Vec<u8>> {
        let functions = functions()?;
        // SAFETY: a readable payload and an output buffer passed with its capacity.
        sized_output(|output, capacity, length| unsafe {
            (functions.codec_encode_control_request_v2)(self.request_id, self.generated_at_sync_ns, self.sent_at_sync_ns,
                self.execute_at_sync_ns, self.valid_until_sync_ns, self.max_lateness_ns, self.priority, self.late_policy,
                payload.as_ptr(), payload.len(), output, capacity, length)
        })
    }

    pub fn decode(wire: &[u8]) -> LibraryResult<(Self, Vec<u8>)> {
        let functions = functions()?;
        let mut envelope = Self::default();
        // SAFETY: a readable input, valid out pointers and an output buffer with its capacity.
        let payload = sized_output(|output, capacity, length| unsafe {
            (functions.codec_decode_control_request_v2)(wire.as_ptr(), wire.len(), &mut envelope.request_id,
                &mut envelope.generated_at_sync_ns, &mut envelope.sent_at_sync_ns, &mut envelope.execute_at_sync_ns,
                &mut envelope.valid_until_sync_ns, &mut envelope.max_lateness_ns, &mut envelope.priority,
                &mut envelope.late_policy, output, capacity, length)
        })?;
        Ok((envelope, payload))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ResponseEnvelope {
    pub request_id: u64,
    pub responded_at_sync_ns: i64,
    pub accepted_at_sync_ns: i64,
    pub scheduled_for_sync_ns: i64,
    pub dispatched_at_sync_ns: i64,
    pub sampled_at_sync_ns: i64,
    pub completed_at_sync_ns: i64,
    pub lateness_ns: i64,
    pub status_code: i32,
    pub final_status: u8,
}

impl ResponseEnvelope {
    pub fn encode(&self, payload: &[u8]) -> LibraryResult<Vec<u8>> {
        let functions = functions()?;
        // SAFETY: a readable payload and an output buffer passed with its capacity.
        sized_output(|output, capacity, length| unsafe {
            (functions.codec_encode_control_response_v2)(self.request_id, self.responded_at_sync_ns, self.accepted_at_sync_ns,
                self.scheduled_for_sync_ns, self.dispatched_at_sync_ns, self.sampled_at_sync_ns, self.completed_at_sync_ns,
                self.lateness_ns, self.status_code, self.final_status, payload.as_ptr(), payload.len(), output, capacity, length)
        })
    }

    pub fn decode(wire: &[u8]) -> LibraryResult<(Self, Vec<u8>)> {
        let functions = functions()?;
        let mut envelope = Self::default();
        // SAFETY: a readable input, valid out pointers and an output buffer with its capacity.
        let payload = sized_output(|output, capacity, length| unsafe {
            (functions.codec_decode_control_response_v2)(wire.as_ptr(), wire.len(), &mut envelope.request_id,
                &mut envelope.responded_at_sync_ns, &mut envelope.accepted_at_sync_ns, &mut envelope.scheduled_for_sync_ns,
                &mut envelope.dispatched_at_sync_ns, &mut envelope.sampled_at_sync_ns, &mut envelope.completed_at_sync_ns,
                &mut envelope.lateness_ns, &mut envelope.status_code, &mut envelope.final_status, output, capacity, length)
        })?;
        Ok((envelope, payload))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_order_starts_with_the_configured_prefix() {
        // Only the order is checked: the process environment is not changed,
        // because the library is opened once for all tests.
        let paths = candidate_paths();
        assert_eq!(paths.last().unwrap(), &Path::new(DEFAULT_PREFIX).join("runtime/lib").join(LIBRARY_FILE));
        if let Some(prefix) = std::env::var_os("R2KERNEL_PREFIX") {
            assert!(paths[0].starts_with(prefix));
        }
    }

    #[test]
    fn envelopes_keep_every_field() {
        let request = RequestEnvelope { request_id: 7, generated_at_sync_ns: 1, sent_at_sync_ns: 2, execute_at_sync_ns: 3,
            valid_until_sync_ns: 4, max_lateness_ns: 5, priority: 6, late_policy: 1 };
        assert_eq!(RequestEnvelope::decode(&request.encode(b"value").unwrap()).unwrap(), (request, b"value".to_vec()));
        let response = ResponseEnvelope { request_id: 7, responded_at_sync_ns: 1, accepted_at_sync_ns: 2, scheduled_for_sync_ns: 3,
            dispatched_at_sync_ns: 4, sampled_at_sync_ns: 5, completed_at_sync_ns: 6, lateness_ns: 8, status_code: -9, final_status: 1 };
        assert_eq!(ResponseEnvelope::decode(&response.encode(b"").unwrap()).unwrap(), (response, Vec::new()));
    }

    #[test]
    fn an_unknown_message_is_an_error_and_not_a_crash() {
        let context = SchemaContext::new(Some(&[])).unwrap();
        assert!(context.prepare("msg.absent.v1/Nothing").is_err());
        assert_eq!(context.prepare("nul\0byte").err(), Some(LibraryError::InvalidArgument));
    }
}
