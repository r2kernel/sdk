//! How much memory the prepared Control lanes of this process may lock.
use std::io;
use std::sync::{Mutex, OnceLock};

use crate::error::{Error, Result};
use crate::shared_region::page_size;
use crate::sync::lock;

const LIMIT_ENV: &str = "R2KERNEL_CONTROL_RT_MEMORY_BUDGET_BYTES";
const DEFAULT_LIMIT: usize = 64 * 1024 * 1024;

/// The bytes locked now.
static LOCKED: Mutex<usize> = Mutex::new(0);

fn parse(text: Option<&str>) -> Option<usize> {
    match text {
        None => Some(DEFAULT_LIMIT),
        Some(text) if text.bytes().all(|byte| byte.is_ascii_digit()) => text.parse().ok().filter(|limit| *limit > 0),
        Some(_) => None,
    }
}

/// The limit, read once. A subsystem checks it before it starts, so a wrong
/// value does not appear only with the first prepared lane.
pub(crate) fn limit() -> Result<usize> {
    static LIMIT: OnceLock<Option<usize>> = OnceLock::new();
    LIMIT.get_or_init(|| match std::env::var(LIMIT_ENV) {
        Err(std::env::VarError::NotPresent) => parse(None),
        value => parse(Some(value.as_deref().unwrap_or(""))),
    }).ok_or_else(|| Error::Config(format!("Invalid {LIMIT_ENV}")))
}

/// Permission to lock some bytes. Dropping it gives them back.
#[derive(Debug)]
pub(crate) struct LockPermit(usize);

impl LockPermit {
    pub fn new(size: usize) -> io::Result<Self> {
        Self::within(&mut lock(&LOCKED), limit().map_err(io::Error::other)?, size)
    }

    fn within(locked: &mut usize, limit: usize, size: usize) -> io::Result<Self> {
        let total = size.checked_next_multiple_of(page_size()?)
            .and_then(|pages| Some((pages, locked.checked_add(pages)?)))
            .filter(|(_, total)| *total <= limit);
        let Some((pages, total)) = total else {
            return Err(io::Error::other("Control prepared/RT memory budget exceeded"));
        };
        *locked = total;
        Ok(Self(pages))
    }
}

impl Drop for LockPermit {
    fn drop(&mut self) {
        *lock(&LOCKED) -= self.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limit_is_a_positive_number_of_bytes() {
        assert_eq!(parse(None), Some(64 * 1024 * 1024));
        assert_eq!(parse(Some("8192")), Some(8192));
        for text in ["", "0", "-1", "+1", " 1", "1.5", "64M", "\u{0661}", "99999999999999999999999"] {
            assert_eq!(parse(Some(text)), None, "{text:?}");
        }
    }

    #[test]
    fn whole_pages_count_and_the_limit_itself_is_allowed() {
        let page = page_size().unwrap();
        let mut locked = 0;
        // These permits belong to `locked`, not to the process.
        let mut take = |limit, size| LockPermit::within(&mut locked, limit, size).map(std::mem::forget);
        take(2 * page, 1).unwrap();
        take(2 * page, page).unwrap();
        assert_eq!(take(2 * page, 1).unwrap_err().to_string(), "Control prepared/RT memory budget exceeded");
        assert!(take(usize::MAX, usize::MAX).is_err());
        assert_eq!(locked, 2 * page);
    }

    #[test]
    fn a_dropped_permit_gives_its_bytes_back() {
        // Larger than half of the limit: two at once never fit, whatever other tests hold.
        let size = DEFAULT_LIMIT / 2 + 1;
        drop(LockPermit::new(size).unwrap());
        let held = LockPermit::new(size).unwrap();
        assert!(LockPermit::new(size).is_err());
        drop(held);
    }
}
