//! API keys.
//!
//! A key looks like `ck_<id>_<secret>`:
//! - `id` is 16 hex characters, stored in clear so a key can be looked up directly;
//! - `secret` is 32 random bytes, base64url (43 characters).
//!
//! Only `HMAC-SHA256(pepper, "cairn-key-v1:" + id + ":" + secret)` is stored. The
//! secrets carry 256 bits of entropy, so a slow password hash buys nothing; the
//! server-side pepper (`CAIRN_KEY_PEPPER`, never stored in the repository) means a
//! leaked copy of the data repository alone is not enough to test guesses offline.
//! Comparisons are constant-time.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::error::ApiResult;
use crate::ids::random_bytes;

pub const KEY_PREFIX: &str = "ck_";

pub struct GeneratedKey {
    pub id: String,
    /// The full key to hand to the client, exactly once.
    pub token: String,
    pub hash: String,
}

pub fn generate(pepper: &[u8]) -> ApiResult<GeneratedKey> {
    let mut id = [0u8; 8];
    let mut secret = [0u8; 32];
    random_bytes(&mut id)?;
    random_bytes(&mut secret)?;
    let id = hex::encode(id);
    let secret = URL_SAFE_NO_PAD.encode(secret);
    let hash = hash_secret(pepper, &id, &secret);
    Ok(GeneratedKey {
        token: format!("{KEY_PREFIX}{id}_{secret}"),
        id,
        hash,
    })
}

pub struct ParsedKey<'a> {
    pub id: &'a str,
    pub secret: &'a str,
}

/// Split a presented key into id and secret; `None` if it is not shaped like a Cairn key.
pub fn parse(token: &str) -> Option<ParsedKey<'_>> {
    let rest = token.strip_prefix(KEY_PREFIX)?;
    let (id, secret) = rest.split_once('_')?;
    let id_ok = id.len() == 16
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let secret_ok = secret.len() == 43
        && secret
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    (id_ok && secret_ok).then_some(ParsedKey { id, secret })
}

pub fn hash_secret(pepper: &[u8], id: &str, secret: &str) -> String {
    let mut mac =
        <Hmac<Sha256> as Mac>::new_from_slice(pepper).expect("HMAC accepts any key length");
    mac.update(b"cairn-key-v1:");
    mac.update(id.as_bytes());
    mac.update(b":");
    mac.update(secret.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Constant-time check of a presented secret against a stored hash.
pub fn verify(pepper: &[u8], id: &str, secret: &str, stored_hash: &str) -> bool {
    let computed = hash_secret(pepper, id, secret);
    computed.as_bytes().ct_eq(stored_hash.as_bytes()).into()
}

/// Constant-time equality for the admin token: both sides are hashed first so
/// neither the length nor a common prefix leaks through timing.
pub fn admin_token_matches(presented: &str, configured: &str) -> bool {
    let a = Sha256::digest(presented.as_bytes());
    let b = Sha256::digest(configured.as_bytes());
    a.ct_eq(&b).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let k = generate(b"pepper").unwrap();
        let p = parse(&k.token).expect("parses");
        assert_eq!(p.id, k.id);
        assert!(verify(b"pepper", p.id, p.secret, &k.hash));
        assert!(!verify(b"other-pepper", p.id, p.secret, &k.hash));
        let mut bad = p.secret.to_string();
        bad.replace_range(0..1, if bad.starts_with('A') { "B" } else { "A" });
        assert!(!verify(b"pepper", p.id, &bad, &k.hash));
    }

    #[test]
    fn hash_is_bound_to_id() {
        let k = generate(b"p").unwrap();
        let p = parse(&k.token).unwrap();
        assert!(!verify(b"p", "0000000000000000", p.secret, &k.hash));
    }

    #[test]
    fn rejects_malformed() {
        for t in [
            "",
            "ck_",
            "ck_abc_def",
            "xx_0123456789abcdef_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "Bearer x",
        ] {
            assert!(parse(t).is_none(), "{t}");
        }
    }

    #[test]
    fn admin_compare() {
        assert!(admin_token_matches("s3cret-token", "s3cret-token"));
        assert!(!admin_token_matches("s3cret-tokem", "s3cret-token"));
        assert!(!admin_token_matches("", "s3cret-token"));
    }
}
