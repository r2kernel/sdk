//! Bytes as lowercase hexadecimal text.
pub(crate) fn encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes.iter().flat_map(|byte| [DIGITS[usize::from(byte >> 4)], DIGITS[usize::from(byte & 15)]]).map(char::from).collect()
}

/// 32 random digits.
pub(crate) fn random() -> std::io::Result<String> {
    let mut random = [0u8; 16];
    // SAFETY: a writable buffer of the passed length; 16 bytes are never split.
    if unsafe { libc::getentropy(random.as_mut_ptr().cast(), random.len()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(encode(&random))
}

#[cfg(test)]
pub(crate) fn decode(text: &str) -> Result<Vec<u8>, std::num::ParseIntError> {
    assert!(text.len() % 2 == 0 && text.is_ascii());
    (0..text.len()).step_by(2).map(|start| u8::from_str_radix(&text[start..start + 2], 16)).collect()
}
