//! Anonymous shared-memory regions of a local Control lane.
//!
//! One region carries one payload at a time: a ready flag, the payload length
//! and, from byte 64, the payload. The owner creates the region, seals its size
//! and passes the descriptor; the peer maps it read-only. The same layout is
//! implemented by the C++ (`control_shm_memory.hpp`) and Python
//! (`_control_shm_region.py`) SDKs.
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU8, Ordering};

use crate::locked_memory::LockPermit;

/// First payload byte of a region.
pub(crate) const PAYLOAD_OFFSET: usize = 64;
const LENGTH_OFFSET: usize = 8;
const READY: u8 = 0;
const WRITING: u8 = 1;

pub(crate) fn page_size() -> io::Result<usize> {
    // SAFETY: no preconditions.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(size).ok().filter(|size| *size > 0)
        .ok_or_else(|| io::Error::other("the system reports no valid page size"))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Name of one region generation on the wire. It never names a file.
pub(crate) fn new_region_token() -> io::Result<String> {
    Ok(format!("r2krs-{}", crate::hex::random()?))
}

#[derive(Debug)]
pub(crate) struct SharedRegion {
    descriptor: OwnedFd,
    mapping: NonNull<u8>,
    size: usize,
    writable: bool,
    /// Present once the memory is locked.
    locked: Option<LockPermit>,
}
// SAFETY: the mapping belongs to this value alone; writing needs `&mut self`.
unsafe impl Send for SharedRegion {}

impl SharedRegion {
    /// Creates a region of `size` bytes that nobody can resize.
    pub fn create(size: usize) -> io::Result<Self> {
        let descriptor = anonymous_file(size)?;
        let mut region = Self::map(descriptor, size, true)?;
        region.touch_pages()?;
        Ok(region)
    }

    /// Maps the region of a peer read-only, after checking its size.
    pub fn map_readonly(descriptor: OwnedFd, size: usize) -> io::Result<Self> {
        let actual = std::fs::File::from(descriptor.try_clone()?).metadata()?.len();
        if actual != size as u64 {
            return Err(invalid("Control SHM descriptor size mismatch"));
        }
        require_sealed_size(&descriptor)?;
        let mut region = Self::map(descriptor, size, false)?;
        region.touch_pages()?;
        Ok(region)
    }

    fn map(descriptor: OwnedFd, size: usize, writable: bool) -> io::Result<Self> {
        if size <= PAYLOAD_OFFSET {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Control SHM region is too small"));
        }
        let protection = if writable { libc::PROT_READ | libc::PROT_WRITE } else { libc::PROT_READ };
        // SAFETY: a new mapping of a file that is at least `size` bytes long.
        let address = unsafe { libc::mmap(ptr::null_mut(), size, protection, libc::MAP_SHARED, descriptor.as_raw_fd(), 0) };
        if address == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let mapping = NonNull::new(address.cast()).ok_or_else(|| io::Error::other("Control SHM mapped at address zero"))?;
        Ok(Self { descriptor, mapping, size, writable, locked: None })
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn descriptor(&self) -> BorrowedFd<'_> {
        self.descriptor.as_fd()
    }

    /// Makes every page present, so the first payload causes no page faults.
    fn touch_pages(&mut self) -> io::Result<()> {
        for offset in (0..self.size).step_by(page_size()?) {
            // SAFETY: `offset` is inside the mapping; the owner is not shared yet
            // when it writes, and a reader only reads.
            unsafe {
                let byte = self.mapping.as_ptr().add(offset);
                let value = ptr::read_volatile(byte);
                if self.writable {
                    ptr::write_volatile(byte, value);
                }
            }
        }
        Ok(())
    }

    /// Keeps the region in memory. Failure is an error: a lane that was asked
    /// to be ready must not silently be swappable.
    pub fn lock_memory(&mut self) -> io::Result<()> {
        if self.locked.is_some() {
            return Ok(());
        }
        let permit = LockPermit::new(self.size)?;
        // SAFETY: exactly the range of this mapping.
        if unsafe { libc::mlock(self.mapping.as_ptr().cast(), self.size) } != 0 {
            let error = io::Error::last_os_error();
            // SAFETY: as above; a failed mlock can leave a part locked.
            unsafe { libc::munlock(self.mapping.as_ptr().cast(), self.size) };
            return Err(error);
        }
        self.locked = Some(permit);
        Ok(())
    }

    fn state(&self) -> &AtomicU8 {
        // SAFETY: the first byte of the mapping is the flag, only accessed atomically once shared.
        unsafe { AtomicU8::from_ptr(self.mapping.as_ptr()) }
    }

    pub fn write_payload(&mut self, payload: &[u8]) -> io::Result<()> {
        if !self.writable {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "cannot write to a received Control region"));
        }
        if payload.len() > self.size - PAYLOAD_OFFSET {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Control payload exceeds the region"));
        }
        let length = u32::try_from(payload.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Control payload exceeds 32-bit length"))?;
        self.state().store(WRITING, Ordering::Release);
        // SAFETY: the bounds were checked; the peer reads only while the flag is READY.
        unsafe {
            let base = self.mapping.as_ptr();
            ptr::copy_nonoverlapping(payload.as_ptr(), base.add(PAYLOAD_OFFSET), payload.len());
            ptr::copy_nonoverlapping(length.to_ne_bytes().as_ptr(), base.add(LENGTH_OFFSET), 4);
        }
        self.state().store(READY, Ordering::Release);
        Ok(())
    }

    /// Copies the payload out. `length` is the length announced in the frame.
    pub fn read_payload(&self, length: usize) -> io::Result<Vec<u8>> {
        if length > self.size - PAYLOAD_OFFSET {
            return Err(invalid("Control SHM payload length exceeds the region"));
        }
        if self.state().load(Ordering::Acquire) != READY {
            return Err(invalid("Control SHM producer has not completed its payload"));
        }
        let mut announced = [0u8; 4];
        let mut payload = Vec::with_capacity(length);
        // SAFETY: the bounds were checked and `payload` has room for `length` bytes.
        unsafe {
            let base = self.mapping.as_ptr();
            ptr::copy_nonoverlapping(base.add(LENGTH_OFFSET), announced.as_mut_ptr(), 4);
            ptr::copy_nonoverlapping(base.add(PAYLOAD_OFFSET), payload.as_mut_ptr(), length);
            payload.set_len(length);
        }
        if u32::from_ne_bytes(announced) as usize != length {
            return Err(invalid("Control SHM header/descriptor length mismatch"));
        }
        if self.state().load(Ordering::Acquire) != READY {
            return Err(invalid("Control SHM payload changed during the read"));
        }
        Ok(payload)
    }
}

impl Drop for SharedRegion {
    fn drop(&mut self) {
        // SAFETY: this value owns the mapping; unmapping also unlocks it.
        unsafe { libc::munmap(self.mapping.as_ptr().cast(), self.size) };
    }
}

#[cfg(target_os = "linux")]
fn anonymous_file(size: usize) -> io::Result<OwnedFd> {
    let length = libc::off_t::try_from(size).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Control SHM region is too large"))?;
    // SAFETY: a valid C string; the result is checked before it is owned.
    let descriptor = unsafe { libc::memfd_create(c"r2kernel-control".as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING) };
    if descriptor < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new descriptor that nothing else owns.
    let descriptor = unsafe { OwnedFd::from_raw_fd(descriptor) };
    // SAFETY: calls on the owned descriptor. posix_fallocate returns the error number itself.
    unsafe {
        if libc::ftruncate(descriptor.as_raw_fd(), length) != 0 {
            return Err(io::Error::last_os_error());
        }
        let status = libc::posix_fallocate(descriptor.as_raw_fd(), 0, length);
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status));
        }
        if libc::fcntl(descriptor.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_GROW | libc::F_SEAL_SHRINK) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(descriptor)
}

#[cfg(not(target_os = "linux"))]
fn anonymous_file(_size: usize) -> io::Result<OwnedFd> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "local Control of the Rust SDK needs Linux"))
}

#[cfg(target_os = "linux")]
fn require_sealed_size(descriptor: &OwnedFd) -> io::Result<()> {
    const REQUIRED: libc::c_int = libc::F_SEAL_GROW | libc::F_SEAL_SHRINK;
    // SAFETY: a query on an owned descriptor.
    let seals = unsafe { libc::fcntl(descriptor.as_raw_fd(), libc::F_GET_SEALS) };
    if seals < 0 {
        return Err(io::Error::last_os_error());
    }
    if seals & REQUIRED != REQUIRED {
        return Err(invalid("Control SHM requires immutable region dimensions"));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn require_sealed_size(_descriptor: &OwnedFd) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peer_reads_what_the_owner_wrote_and_cannot_write() {
        let mut owner = SharedRegion::create(4096).unwrap();
        owner.write_payload(b"first").unwrap();
        let mut peer = SharedRegion::map_readonly(owner.descriptor().try_clone_to_owned().unwrap(), 4096).unwrap();
        assert_eq!(peer.read_payload(5).unwrap(), b"first");
        owner.write_payload(b"").unwrap();
        assert_eq!(peer.read_payload(0).unwrap(), b"");
        assert_eq!(peer.write_payload(b"x").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn wrong_lengths_unfinished_payloads_and_open_sizes_are_refused() {
        let mut owner = SharedRegion::create(4096).unwrap();
        assert!(owner.write_payload(&[0; 4096 - PAYLOAD_OFFSET + 1]).is_err());
        owner.write_payload(b"value").unwrap();
        assert!(owner.read_payload(4).unwrap_err().to_string().contains("length mismatch"));
        owner.state().store(WRITING, Ordering::Release);
        assert!(owner.read_payload(5).unwrap_err().to_string().contains("not completed"));
        let descriptor = || owner.descriptor().try_clone_to_owned().unwrap();
        assert!(SharedRegion::map_readonly(descriptor(), 8192).unwrap_err().to_string().contains("size mismatch"));
        // SAFETY: a new descriptor that nothing else owns.
        let unsealed = unsafe { OwnedFd::from_raw_fd(libc::memfd_create(c"unsealed".as_ptr(), libc::MFD_ALLOW_SEALING)) };
        std::fs::File::from(unsealed.try_clone().unwrap()).set_len(4096).unwrap();
        assert!(SharedRegion::map_readonly(unsealed, 4096).unwrap_err().to_string().contains("immutable"));
    }

    #[test]
    fn tokens_differ_and_fit_the_wire_limit() {
        let (first, second) = (new_region_token().unwrap(), new_region_token().unwrap());
        assert_ne!(first, second);
        assert!(first.len() <= 128);
    }
}
