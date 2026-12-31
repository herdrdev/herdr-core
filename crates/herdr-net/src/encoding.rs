use crate::invalid_data;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use std::fmt::Write as _;
use std::io;

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    aws_lc_rs::rand::fill(&mut out).expect("system CSPRNG");
    out
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn hex_decode_32(s: &str) -> io::Result<[u8; 32]> {
    let bytes = s.as_bytes();
    if bytes.len() != 64 {
        return Err(invalid_data("expected 64 hex characters"));
    }
    let nibble = |b: u8| (b as char).to_digit(16).ok_or_else(|| invalid_data("invalid hex digit"));
    let mut out = [0u8; 32];
    for (slot, pair) in out.iter_mut().zip(bytes.chunks_exact(2)) {
        *slot = (nibble(pair[0])? << 4 | nibble(pair[1])?) as u8;
    }
    Ok(out)
}

pub(crate) fn b64_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub(crate) fn b64_decode(s: &str) -> io::Result<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(s).map_err(|e| invalid_data(format!("invalid base64url: {e}")))
}

/// Exactly `N` bytes of unpadded base64url. The engine rejects padding and stray trailing bits, so
/// every value has one spelling.
pub(crate) fn b64_decode_exact<const N: usize>(s: &str) -> io::Result<Box<[u8; N]>> {
    let len = s.len();
    (len == (N * 4).div_ceil(3))
        .then(|| b64_decode(s))
        .transpose()?
        .and_then(|bytes| bytes.into_boxed_slice().try_into().ok())
        .ok_or_else(|| invalid_data(format!("expected {N} bytes of base64url, got {len} characters")))
}
