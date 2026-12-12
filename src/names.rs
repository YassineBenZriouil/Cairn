//! Validation of every identifier that becomes part of a git path or branch name.
//!
//! Names come straight from URLs, so they are checked against strict allowlists
//! before they reach the storage layer: no slashes, no dots at the start, no
//! traversal, nothing that git or GitHub treat specially.

use crate::error::{ApiError, ApiResult};

/// Names reserved for routes or system files.
const RESERVED_APPS: &[&str] = &["admin", "health", "status", "v1", "v2", "api"];

/// `[a-z0-9]` then up to 62 of `[a-z0-9_-]`. Lowercase so names are case-insensitive-safe
/// on every filesystem a clone of the data repository might land on.
pub fn validate_app(name: &str) -> ApiResult<()> {
    if !simple_name(name, 63) {
        return Err(ApiError::invalid_name(
            "application name",
            name,
            "use 1-63 lowercase letters, digits, '-' or '_', starting with a letter or digit",
        ));
    }
    if RESERVED_APPS.contains(&name) {
        return Err(ApiError::invalid_name(
            "application name",
            name,
            "this name is reserved",
        ));
    }
    Ok(())
}

pub fn validate_collection(name: &str) -> ApiResult<()> {
    if !simple_name(name, 63) {
        return Err(ApiError::invalid_name(
            "collection name",
            name,
            "use 1-63 lowercase letters, digits, '-' or '_', starting with a letter or digit",
        ));
    }
    Ok(())
}

/// Record ids: 1-128 of `[A-Za-z0-9_-]`, plus `.` inside (never first, never `..`).
pub fn validate_record_id(id: &str) -> ApiResult<()> {
    let ok = !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
        && !id.starts_with('.')
        && !id.ends_with('.')
        && !id.contains("..")
        && !id.ends_with(".json");
    if !ok {
        return Err(ApiError::invalid_name(
            "record id",
            id,
            "use 1-128 letters, digits, '-', '_' or '.', not starting or ending with '.'",
        ));
    }
    Ok(())
}

/// API key ids are generated server-side: 16 lowercase hex characters.
pub fn validate_key_id(id: &str) -> ApiResult<()> {
    if id.len() == 16
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err(ApiError::invalid_name(
            "key id",
            id,
            "expected 16 lowercase hex characters",
        ))
    }
}

fn simple_name(name: &str, max: usize) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= max
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// Branch holding an application's data.
pub fn app_branch(prefix: &str, app: &str) -> String {
    format!("{prefix}{app}")
}

pub const APP_DOC: &str = "_app.json";

pub fn record_path(collection: &str, id: &str) -> String {
    format!("{collection}/{id}.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_names() {
        for ok in ["a", "my-app", "app_2", "0x", &"a".repeat(63)] {
            assert!(validate_app(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "-a",
            "_a",
            "A",
            "a/b",
            "a.b",
            "..",
            "a b",
            "admin",
            &"a".repeat(64),
            "é",
        ] {
            assert!(validate_app(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn collection_names() {
        assert!(validate_collection("users").is_ok());
        assert!(validate_collection("_system").is_err());
        assert!(validate_collection("Users").is_err());
    }

    #[test]
    fn record_ids() {
        for ok in ["a", "A-b_c", "01HZX", "v1.2", &"x".repeat(128)] {
            assert!(validate_record_id(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            ".",
            "..",
            ".a",
            "a.",
            "a..b",
            "a/b",
            "a b",
            "a%2f",
            "x.json",
            &"x".repeat(129),
            "ü",
        ] {
            assert!(validate_record_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn key_ids() {
        assert!(validate_key_id("0123456789abcdef").is_ok());
        assert!(validate_key_id("0123456789ABCDEF").is_err());
        assert!(validate_key_id("0123").is_err());
    }
}
