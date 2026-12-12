//! Random material and time-sortable record ids.

use crate::error::{ApiError, ApiResult};

const CROCKFORD: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

/// Fill `buf` from the operating system's CSPRNG.
pub fn random_bytes(buf: &mut [u8]) -> ApiResult<()> {
    getrandom::getrandom(buf)
        .map_err(|e| ApiError::internal(format!("random source unavailable: {e}")))
}

/// A 26-character ULID-style id (lowercase Crockford base32): 48 bits of
/// millisecond timestamp then 80 random bits. Sorting ids sorts records by
/// creation time, which makes the default list order meaningful.
pub fn new_record_id() -> ApiResult<String> {
    let ms = chrono::Utc::now().timestamp_millis().max(0) as u128;
    let mut rnd = [0u8; 10];
    random_bytes(&mut rnd)?;
    let mut value: u128 = ms << 80;
    for (i, b) in rnd.iter().enumerate() {
        value |= (*b as u128) << (8 * (9 - i));
    }
    let mut out = [0u8; 26];
    for i in (0..26).rev() {
        out[i] = CROCKFORD[(value & 31) as usize];
        value >>= 5;
    }
    Ok(String::from_utf8(out.to_vec()).expect("ascii"))
}

/// A short random request id for logs and error bodies.
pub fn request_id() -> String {
    let mut b = [0u8; 8];
    let _ = getrandom::getrandom(&mut b);
    hex::encode(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_sortable_and_valid() {
        let a = new_record_id().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = new_record_id().unwrap();
        assert_eq!(a.len(), 26);
        assert!(a < b, "{a} < {b}");
        assert!(crate::names::validate_record_id(&a).is_ok());
        let many: std::collections::HashSet<_> =
            (0..1000).map(|_| new_record_id().unwrap()).collect();
        assert_eq!(many.len(), 1000);
    }
}
