//! Documents stored in the data repository, and the views returned to clients.
//!
//! Layout of one application's branch (`apps/<app>`):
//!
//! ```text
//! _app.json                 application document: description, collection schemas, hashed keys
//! <collection>/<id>.json    one file per record
//! ```

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

use crate::backend::blob_oid;
use crate::error::{ApiError, ApiResult};

pub const APP_DOC_FORMAT: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AppDoc {
    pub format: u32,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub collections: BTreeMap<String, CollectionConfig>,
    #[serde(default)]
    pub keys: Vec<KeyRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CollectionConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<Value>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Permission {
    /// Read records and collection metadata.
    Read,
    /// Create, replace and patch records.
    Write,
    /// Delete records.
    Delete,
    /// Everything above, plus manage this application's schemas, collections and keys.
    Admin,
}

impl Permission {
    pub fn as_str(self) -> &'static str {
        match self {
            Permission::Read => "read",
            Permission::Write => "write",
            Permission::Delete => "delete",
            Permission::Admin => "admin",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct KeyRecord {
    pub id: String,
    pub name: String,
    /// HMAC-SHA256 of the secret, keyed with the server pepper. Never returned by the API.
    pub hash: String,
    pub permissions: Vec<Permission>,
    /// If set, the key may only touch these collections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collections: Option<Vec<String>>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<String>,
}

impl KeyRecord {
    pub fn is_active(&self, now: &chrono::DateTime<chrono::Utc>) -> bool {
        if self.revoked_at.is_some() {
            return false;
        }
        match &self.expires_at {
            Some(exp) => chrono::DateTime::parse_from_rfc3339(exp)
                .map(|e| e > *now)
                .unwrap_or(false),
            None => true,
        }
    }

    pub fn view(&self) -> KeyView {
        let now = chrono::Utc::now();
        KeyView {
            id: self.id.clone(),
            name: self.name.clone(),
            permissions: self.permissions.clone(),
            collections: self.collections.clone(),
            created_at: self.created_at.clone(),
            expires_at: self.expires_at.clone(),
            revoked_at: self.revoked_at.clone(),
            active: self.is_active(&now),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyView {
    pub id: String,
    pub name: String,
    pub permissions: Vec<Permission>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collections: Option<Vec<String>>,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<String>,
    pub active: bool,
}

/// A key as returned once, at creation: the only time the secret is visible.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IssuedKey {
    #[serde(flatten)]
    pub key: KeyView,
    pub secret: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppView {
    pub name: String,
    pub description: String,
    pub created_at: String,
    pub updated_at: String,
    pub collections: Vec<String>,
    pub key_count: usize,
}

impl AppDoc {
    /// Keys that can still authenticate: neither revoked nor expired.
    pub fn active_key_count(&self) -> usize {
        let now = chrono::Utc::now();
        self.keys.iter().filter(|k| k.is_active(&now)).count()
    }

    pub fn view(&self, mut collections: Vec<String>) -> AppView {
        for c in self.collections.keys() {
            if !collections.contains(c) {
                collections.push(c.clone());
            }
        }
        collections.sort();
        AppView {
            name: self.name.clone(),
            description: self.description.clone(),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
            collections,
            key_count: self.active_key_count(),
        }
    }

    pub fn parse(text: &str) -> ApiResult<Self> {
        let doc: AppDoc = serde_json::from_str(text).map_err(|e| {
            ApiError::internal(format!("the application document is unreadable: {e}"))
        })?;
        if doc.format > APP_DOC_FORMAT {
            return Err(ApiError::internal(
                "the application document was written by a newer Cairn version",
            ));
        }
        Ok(doc)
    }

    pub fn to_text(&self) -> String {
        let mut s = serde_json::to_string_pretty(self).expect("serializable");
        s.push('\n');
        s
    }

    pub fn schema_for(&self, collection: &str) -> Option<&Value> {
        self.collections
            .get(collection)
            .and_then(|c| c.schema.as_ref())
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionView {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub records: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// A record file as stored in the repository.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecordFile {
    pub id: String,
    pub version: u64,
    pub created_at: String,
    pub updated_at: String,
    /// Random id of the transaction that last wrote this file. A retry uses it to
    /// recognise its own earlier commit after a lost response. Not part of the API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_id: Option<String>,
    pub data: Map<String, Value>,
}

impl RecordFile {
    pub fn parse(text: &str) -> Result<Self, String> {
        serde_json::from_str(text).map_err(|e| e.to_string())
    }

    pub fn to_text(&self) -> String {
        let mut s = serde_json::to_string_pretty(self).expect("serializable");
        s.push('\n');
        s
    }

    pub fn view(&self, collection: &str, oid: &str) -> RecordView {
        RecordView {
            id: self.id.clone(),
            collection: collection.to_string(),
            version: self.version,
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
            etag: oid.to_string(),
            data: self.data.clone(),
        }
    }

    pub fn view_of_text(&self, collection: &str, text: &str) -> RecordView {
        self.view(collection, &blob_oid(text.as_bytes()))
    }
}

/// A record as returned to clients.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecordView {
    pub id: String,
    pub collection: String,
    pub version: u64,
    pub created_at: String,
    pub updated_at: String,
    /// The git blob id of the stored file. Send it back in `If-Match` for safe updates.
    pub etag: String,
    pub data: Map<String, Value>,
}

/// Who is making a request.
#[derive(Debug, Clone, PartialEq)]
pub enum Principal {
    /// The holder of `CAIRN_ADMIN_TOKEN`: may do anything.
    Admin,
    Key {
        app: String,
        key_id: String,
        permissions: Vec<Permission>,
        collections: Option<Vec<String>>,
    },
}

impl Principal {
    /// Whether this principal may exercise `perm` on `app` (and `collection`, if given).
    pub fn allows(&self, app: &str, perm: Permission, collection: Option<&str>) -> bool {
        match self {
            Principal::Admin => true,
            Principal::Key {
                app: key_app,
                permissions,
                collections,
                ..
            } => {
                if key_app != app {
                    return false;
                }
                let admin = permissions.contains(&Permission::Admin);
                if !(admin || permissions.contains(&perm)) {
                    return false;
                }
                match (collection, collections) {
                    (Some(c), Some(allowed)) => allowed.iter().any(|a| a == c),
                    // Collection-scoped keys cannot use app-wide operations.
                    (None, Some(_)) => false,
                    _ => true,
                }
            }
        }
    }

    /// Whether this principal holds `perm` on `app` for at least one collection
    /// (used by routes that filter their output by collection scope).
    pub fn allows_some_collection(&self, app: &str, perm: Permission) -> bool {
        match self {
            Principal::Admin => true,
            Principal::Key {
                app: key_app,
                permissions,
                ..
            } => {
                key_app == app
                    && (permissions.contains(&perm) || permissions.contains(&Permission::Admin))
            }
        }
    }

    /// A short label recorded in commit messages.
    pub fn actor(&self) -> String {
        match self {
            Principal::Admin => "admin".into(),
            Principal::Key { key_id, .. } => format!("key:{key_id}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(perms: &[Permission], cols: Option<&[&str]>) -> Principal {
        Principal::Key {
            app: "shop".into(),
            key_id: "0123456789abcdef".into(),
            permissions: perms.to_vec(),
            collections: cols.map(|c| c.iter().map(|s| s.to_string()).collect()),
        }
    }

    #[test]
    fn permissions() {
        let r = key(&[Permission::Read], None);
        assert!(r.allows("shop", Permission::Read, Some("orders")));
        assert!(!r.allows("shop", Permission::Write, Some("orders")));
        assert!(!r.allows("other", Permission::Read, Some("orders")));

        let a = key(&[Permission::Admin], None);
        assert!(a.allows("shop", Permission::Delete, Some("x")));
        assert!(a.allows("shop", Permission::Admin, None));

        let scoped = key(&[Permission::Read, Permission::Write], Some(&["orders"]));
        assert!(scoped.allows("shop", Permission::Write, Some("orders")));
        assert!(!scoped.allows("shop", Permission::Write, Some("users")));
        assert!(!scoped.allows("shop", Permission::Read, None));

        assert!(Principal::Admin.allows("anything", Permission::Admin, None));
    }

    #[test]
    fn record_file_roundtrip_is_stable() {
        let mut data = Map::new();
        data.insert("b".into(), Value::from(1));
        data.insert("a".into(), Value::from("x"));
        let f = RecordFile {
            write_id: Some("w".into()),
            id: "r1".into(),
            version: 1,
            created_at: "t".into(),
            updated_at: "t".into(),
            data,
        };
        let text = f.to_text();
        assert_eq!(RecordFile::parse(&text).unwrap(), f);
        assert_eq!(RecordFile::parse(&text).unwrap().to_text(), text);
        assert!(text.ends_with('\n'));
    }
}
