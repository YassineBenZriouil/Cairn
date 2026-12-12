//! The database engine: applications, keys, collections and records on top of a [`Backend`].
//!
//! # Writes
//!
//! Every write is an optimistic transaction ([`Store::transact`]):
//!
//! 1. take a consistent snapshot of the branch head plus every file the write touches
//!    (always including `_app.json`, which holds the collection schemas);
//! 2. apply the operations in memory, checking preconditions (`If-Match`, existence,
//!    schema) against that snapshot;
//! 3. commit all resulting changes as one git commit, *only if the head is still the
//!    snapshot's head* (compare-and-swap);
//! 4. if the head moved, back off with jitter and start again from 1.
//!
//! So a batch is all-or-nothing, a precondition is always checked against the exact
//! state it replaces, and a concurrent `PATCH` is re-applied on top of the newer data
//! instead of overwriting it. A write that changes nothing makes no commit.
//!
//! Ids, timestamps and a random write id are fixed before the first attempt, and every
//! record file a transaction writes carries that write id. If an attempt's commit
//! landed but its response was lost, the next attempt finds the write id in the
//! snapshot and returns the landed attempt's results instead of applying the
//! operations a second time (no false 409/412, no double increment). Deleting a record
//! that is already gone succeeds on a retry, since a landed delete leaves no trace.

pub mod model;
pub mod patch;
pub mod query;
pub mod schema;

use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use crate::backend::{
    Backend, BackendError, Blob, Change, CommitInfo, Entry, EntryKind, Freshness, Snapshot,
};
use crate::config::Config;
use crate::error::{ApiError, ApiResult};
use crate::ids;
use crate::keys;
use crate::names::{self, APP_DOC};
use model::{
    APP_DOC_FORMAT, AppDoc, AppView, CollectionConfig, CollectionView, IssuedKey, KeyRecord,
    KeyView, Permission, Principal, RecordFile, RecordView,
};
use query::{Cursor, ListQuery};

/// One write inside a transaction.
#[derive(Debug, Clone)]
pub enum Op {
    /// Insert a new record; fails with 409 if the id is taken. Id generated if `None`.
    Create {
        collection: String,
        id: Option<String>,
        data: Value,
    },
    /// Insert or fully replace a record.
    Put {
        collection: String,
        id: String,
        data: Value,
        precondition: Precondition,
    },
    /// Merge-patch an existing record (RFC 7386).
    Patch {
        collection: String,
        id: String,
        patch: Value,
        precondition: Precondition,
    },
    /// Delete an existing record.
    Delete {
        collection: String,
        id: String,
        precondition: Precondition,
    },
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Precondition {
    #[default]
    None,
    /// `If-Match: <etag>`: the record must exist with exactly this etag.
    Match(String),
    /// `If-Match: *`: the record must exist.
    Exists,
    /// `If-None-Match: *`: the record must not exist.
    NotExists,
}

impl Precondition {
    /// Parse `If-Match` / `If-None-Match` header values.
    pub fn from_headers(if_match: Option<&str>, if_none_match: Option<&str>) -> ApiResult<Self> {
        match (if_match.map(str::trim), if_none_match.map(str::trim)) {
            (Some(_), Some(_)) => Err(ApiError::bad_request(
                "Send either If-Match or If-None-Match, not both",
            )),
            (Some("*"), None) => Ok(Precondition::Exists),
            (Some(tag), None) => Ok(Precondition::Match(normalize_etag(tag))),
            (None, Some("*")) => Ok(Precondition::NotExists),
            (None, Some(_)) => Err(ApiError::bad_request(
                "If-None-Match on writes only supports '*'",
            )),
            (None, None) => Ok(Precondition::None),
        }
    }
}

/// Strip quotes and a weak-validator prefix from an ETag.
pub fn normalize_etag(tag: &str) -> String {
    tag.trim()
        .trim_start_matches("W/")
        .trim_matches('"')
        .to_string()
}

impl Op {
    fn collection(&self) -> &str {
        match self {
            Op::Create { collection, .. }
            | Op::Put { collection, .. }
            | Op::Patch { collection, .. }
            | Op::Delete { collection, .. } => collection,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Op::Create { .. } => "create",
            Op::Put { .. } => "put",
            Op::Patch { .. } => "patch",
            Op::Delete { .. } => "delete",
        }
    }

    pub fn required_permission(&self) -> Permission {
        match self {
            Op::Delete { .. } => Permission::Delete,
            _ => Permission::Write,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Written { record: RecordView, created: bool },
    Deleted { collection: String, id: String },
}

/// Context recorded in commit messages.
#[derive(Debug, Clone)]
pub struct Ctx {
    pub actor: String,
    pub request_id: String,
}

impl Ctx {
    pub fn system() -> Self {
        Self {
            actor: "system".into(),
            request_id: ids::request_id(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Page {
    pub records: Vec<RecordView>,
    pub next_cursor: Option<String>,
    /// Total records matching the query (before paging).
    pub total: usize,
}

#[derive(Debug, Clone, Default)]
pub struct CreateAppRequest {
    pub name: String,
    pub description: String,
    /// Also issue a key with every permission, returned once.
    pub issue_key: bool,
}

#[derive(Debug, Clone)]
pub struct CreateKeyRequest {
    pub name: String,
    pub permissions: Vec<Permission>,
    pub collections: Option<Vec<String>>,
    pub expires_at: Option<String>,
}

pub struct Store {
    backend: Arc<dyn Backend>,
    cfg: Arc<Config>,
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn app_not_found(app: &str) -> ApiError {
    ApiError::not_found(
        "app_not_found",
        format!("Application '{app}' does not exist"),
    )
}

fn record_not_found(collection: &str, id: &str) -> ApiError {
    ApiError::not_found(
        "record_not_found",
        format!("Record '{id}' does not exist in collection '{collection}'"),
    )
}

fn commit_message(app: &str, summary: &str, ctx: &Ctx) -> String {
    format!(
        "cairn({app}): {summary}\n\nActor: {}\nRequest: {}",
        ctx.actor, ctx.request_id
    )
}

fn backoff(attempt: u32) -> Duration {
    let base = 40u64 * 2u64.pow(attempt.min(5));
    let mut b = [0u8; 2];
    let _ = getrandom::getrandom(&mut b);
    let jitter = u16::from_le_bytes(b) as u64 % base.max(1);
    Duration::from_millis(base / 2 + jitter)
}

impl Store {
    pub fn new(backend: Arc<dyn Backend>, cfg: Arc<Config>) -> Self {
        Self { backend, cfg }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn backend(&self) -> &Arc<dyn Backend> {
        &self.backend
    }

    fn branch(&self, app: &str) -> String {
        names::app_branch(&self.cfg.branch_prefix, app)
    }

    fn read_freshness(&self) -> Freshness {
        if self.cfg.read_cache_ttl.is_zero() {
            Freshness::Latest
        } else {
            Freshness::MaxAge(self.cfg.read_cache_ttl)
        }
    }

    // ----- applications ------------------------------------------------------------------

    pub async fn list_apps(&self) -> ApiResult<Vec<String>> {
        Ok(self.backend.list_branches(&self.cfg.branch_prefix).await?)
    }

    pub async fn create_app(
        &self,
        req: CreateAppRequest,
        ctx: &Ctx,
    ) -> ApiResult<(AppView, Option<IssuedKey>)> {
        names::validate_app(&req.name)?;
        if req.description.chars().count() > 500 {
            return Err(ApiError::bad_request(
                "description must be at most 500 characters",
            ));
        }
        let ts = now();
        let mut doc = AppDoc {
            format: APP_DOC_FORMAT,
            name: req.name.clone(),
            description: req.description,
            created_at: ts.clone(),
            updated_at: ts,
            collections: BTreeMap::new(),
            keys: vec![],
        };
        let issued = if req.issue_key {
            let kreq = CreateKeyRequest {
                name: "default".into(),
                permissions: vec![Permission::Admin],
                collections: None,
                expires_at: None,
            };
            let generated = keys::generate(self.cfg.key_pepper.as_bytes())?;
            let record = key_record(&generated, &kreq, &doc.created_at);
            let view = record.view();
            doc.keys.push(record);
            Some(IssuedKey {
                key: view,
                secret: generated.token,
            })
        } else {
            None
        };
        let message = commit_message(&req.name, "create application", ctx);
        match self
            .backend
            .create_branch(
                &self.branch(&req.name),
                vec![(APP_DOC.into(), doc.to_text())],
                &message,
            )
            .await
        {
            Ok(_) => Ok((doc.view(vec![]), issued)),
            Err(BackendError::AlreadyExists(_)) => Err(ApiError::conflict(
                "app_exists",
                format!("Application '{}' already exists", req.name),
            )),
            Err(e) => Err(e.into()),
        }
    }

    /// Load an application document. `freshness` lets the auth path use a short TTL.
    pub async fn load_app(&self, app: &str, freshness: Freshness) -> ApiResult<(AppDoc, Blob)> {
        names::validate_app(app)?;
        match self
            .backend
            .read_file(&self.branch(app), APP_DOC, freshness)
            .await
        {
            Ok(Some(blob)) => Ok((AppDoc::parse(&blob.text)?, blob)),
            Ok(None) | Err(BackendError::NotFound(_)) => Err(app_not_found(app)),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn get_app(&self, app: &str) -> ApiResult<AppView> {
        let (doc, _) = self.load_app(app, self.read_freshness()).await?;
        let collections = self.collection_names(app).await?;
        Ok(doc.view(collections))
    }

    async fn collection_names(&self, app: &str) -> ApiResult<Vec<String>> {
        let root = match self
            .backend
            .list_dir(&self.branch(app), "", self.read_freshness())
            .await
        {
            Ok(r) => r.unwrap_or_default(),
            Err(BackendError::NotFound(_)) => return Err(app_not_found(app)),
            Err(e) => return Err(e.into()),
        };
        Ok(root
            .into_iter()
            .filter(|e| e.kind == EntryKind::Dir && names::validate_collection(&e.name).is_ok())
            .map(|e| e.name)
            .collect())
    }

    pub async fn update_app(
        &self,
        app: &str,
        description: String,
        ctx: &Ctx,
    ) -> ApiResult<AppView> {
        if description.chars().count() > 500 {
            return Err(ApiError::bad_request(
                "description must be at most 500 characters",
            ));
        }
        let doc = self
            .update_app_doc(app, "update application", ctx, |doc| {
                doc.description = description.clone();
                Ok(())
            })
            .await?
            .0;
        let collections = self.collection_names(app).await?;
        Ok(doc.view(collections))
    }

    /// Delete an application. Its branch is first tagged `cairn-archive/<app>/<timestamp>`,
    /// so the data remains recoverable from the repository. Returns the tag name.
    pub async fn delete_app(&self, app: &str) -> ApiResult<String> {
        names::validate_app(app)?;
        let tag = format!(
            "cairn-archive/{app}/{}",
            chrono::Utc::now().format("%Y%m%dT%H%M%S%3fZ")
        );
        match self
            .backend
            .delete_branch(&self.branch(app), Some(&tag))
            .await
        {
            Ok(()) => Ok(tag),
            Err(BackendError::NotFound(_)) => Err(app_not_found(app)),
            Err(e) => Err(e.into()),
        }
    }

    /// A snapshot of `_app.json` (plus `paths`) and the parsed application document.
    async fn snapshot_app(&self, app: &str, paths: &[String]) -> ApiResult<(Snapshot, AppDoc)> {
        let snap = match self.backend.snapshot(&self.branch(app), paths).await {
            Ok(s) => s,
            Err(BackendError::NotFound(_)) => return Err(app_not_found(app)),
            Err(e) => return Err(e.into()),
        };
        let doc = match snap.files.get(APP_DOC) {
            Some(Some(blob)) => AppDoc::parse(&blob.text)?,
            _ => return Err(app_not_found(app)),
        };
        Ok((snap, doc))
    }

    /// Handle a failed compare-and-swap commit: back off and return `Ok` to try again,
    /// or return the error to give up with.
    async fn after_failed_commit(
        &self,
        app: &str,
        err: BackendError,
        attempt: u32,
    ) -> ApiResult<()> {
        match err {
            BackendError::Conflict if attempt + 1 < self.cfg.limits.max_commit_attempts => {
                tokio::time::sleep(backoff(attempt)).await;
                Ok(())
            }
            BackendError::Conflict => Err(ApiError::write_contention()),
            BackendError::NotFound(_) => Err(app_not_found(app)),
            e => Err(e.into()),
        }
    }

    /// Read-modify-write of `_app.json` under compare-and-swap.
    ///
    /// `f` must be idempotent. A change that leaves the document as it was makes no
    /// commit, which is also what makes a replay safe: if an attempt's commit landed
    /// but was reported as failed, the next attempt finds the change already there.
    async fn update_app_doc<T>(
        &self,
        app: &str,
        summary: &str,
        ctx: &Ctx,
        mut f: impl FnMut(&mut AppDoc) -> ApiResult<T>,
    ) -> ApiResult<(AppDoc, T)> {
        names::validate_app(app)?;
        let branch = self.branch(app);
        let ts = now();
        for attempt in 0..self.cfg.limits.max_commit_attempts {
            let (snap, before) = self.snapshot_app(app, &[APP_DOC.to_string()]).await?;
            let mut doc = before.clone();
            let out = f(&mut doc)?;
            if doc == before {
                return Ok((doc, out));
            }
            doc.updated_at = ts.clone();
            let change = [Change::Put {
                path: APP_DOC.into(),
                text: doc.to_text(),
            }];
            match self
                .backend
                .commit(
                    &branch,
                    &snap.head,
                    &change,
                    &commit_message(app, summary, ctx),
                )
                .await
            {
                Ok(_) => return Ok((doc, out)),
                Err(e) => self.after_failed_commit(app, e, attempt).await?,
            }
        }
        Err(ApiError::write_contention())
    }

    // ----- keys --------------------------------------------------------------------------

    pub async fn create_key(
        &self,
        app: &str,
        req: CreateKeyRequest,
        ctx: &Ctx,
    ) -> ApiResult<IssuedKey> {
        validate_key_request(&req)?;
        // Generated once: a replay after a commit that landed finds this exact key
        // already stored instead of adding a second one.
        let generated = keys::generate(self.cfg.key_pepper.as_bytes())?;
        let record = key_record(&generated, &req, &now());
        let (_, view) = self
            .update_app_doc(app, &format!("create key '{}'", record.name), ctx, |doc| {
                if let Some(existing) = doc.keys.iter().find(|k| k.id == record.id) {
                    return if existing.hash == record.hash {
                        Ok(existing.view())
                    } else {
                        Err(ApiError::internal("Key id collision; retry the request"))
                    };
                }
                if doc.active_key_count() >= 100 {
                    return Err(ApiError::conflict(
                        "too_many_keys",
                        "An application can have at most 100 active keys",
                    ));
                }
                doc.keys.push(record.clone());
                Ok(record.view())
            })
            .await?;
        Ok(IssuedKey {
            key: view,
            secret: generated.token,
        })
    }

    pub async fn list_keys(&self, app: &str) -> ApiResult<Vec<KeyView>> {
        let (doc, _) = self.load_app(app, Freshness::Latest).await?;
        Ok(doc.keys.iter().map(KeyRecord::view).collect())
    }

    pub async fn revoke_key(&self, app: &str, key_id: &str, ctx: &Ctx) -> ApiResult<KeyView> {
        names::validate_key_id(key_id)?;
        let ts = now();
        let (_, view) = self
            .update_app_doc(app, &format!("revoke key {key_id}"), ctx, |doc| {
                let key = doc
                    .keys
                    .iter_mut()
                    .find(|k| k.id == key_id)
                    .ok_or_else(|| {
                        ApiError::not_found(
                            "key_not_found",
                            format!("Key '{key_id}' does not exist"),
                        )
                    })?;
                if key.revoked_at.is_none() {
                    key.revoked_at = Some(ts.clone());
                }
                Ok(key.view())
            })
            .await?;
        Ok(view)
    }

    /// Resolve a bearer token for a request on `app` (or an app-less admin route).
    pub async fn authenticate(&self, app: Option<&str>, token: &str) -> ApiResult<Principal> {
        if keys::admin_token_matches(token, &self.cfg.admin_token) {
            return Ok(Principal::Admin);
        }
        let invalid = || ApiError::unauthorized("Invalid API key");
        let parsed = keys::parse(token).ok_or_else(invalid)?;
        let Some(app) = app else {
            return Err(ApiError::forbidden("This route requires the admin token"));
        };
        let ttl = self.cfg.auth_cache_ttl;
        let freshness = if ttl.is_zero() {
            Freshness::Latest
        } else {
            Freshness::MaxAge(ttl)
        };
        let doc = match self.load_app(app, freshness).await {
            Ok((doc, _)) => doc,
            // Don't reveal whether an application exists to someone without a valid key.
            Err(e) if e.code == "app_not_found" || e.code == "invalid_name" => {
                return Err(invalid());
            }
            Err(e) => return Err(e),
        };
        let now = chrono::Utc::now();
        let key = doc
            .keys
            .iter()
            .find(|k| k.id == parsed.id)
            .ok_or_else(invalid)?;
        if !keys::verify(
            self.cfg.key_pepper.as_bytes(),
            parsed.id,
            parsed.secret,
            &key.hash,
        ) {
            return Err(invalid());
        }
        if !key.is_active(&now) {
            return Err(ApiError::unauthorized(
                "This API key has been revoked or has expired",
            ));
        }
        Ok(Principal::Key {
            app: app.to_string(),
            key_id: key.id.clone(),
            permissions: key.permissions.clone(),
            collections: key.collections.clone(),
        })
    }

    // ----- collections -------------------------------------------------------------------

    pub async fn list_collections(&self, app: &str) -> ApiResult<Vec<CollectionView>> {
        let (doc, _) = self.load_app(app, self.read_freshness()).await?;
        let mut names = self.collection_names(app).await?;
        for c in doc.collections.keys() {
            if !names.contains(c) {
                names.push(c.clone());
            }
        }
        names.sort();
        Ok(names
            .into_iter()
            .map(|name| {
                let cfg = doc.collections.get(&name);
                CollectionView {
                    schema: cfg.and_then(|c| c.schema.clone()),
                    created_at: cfg.map(|c| c.created_at.clone()),
                    updated_at: cfg.map(|c| c.updated_at.clone()),
                    records: None,
                    name,
                }
            })
            .collect())
    }

    pub async fn get_collection(&self, app: &str, collection: &str) -> ApiResult<CollectionView> {
        names::validate_collection(collection)?;
        let (doc, _) = self.load_app(app, self.read_freshness()).await?;
        let entries = self.record_entries(app, collection).await?;
        let cfg = doc.collections.get(collection);
        if cfg.is_none() && entries.is_empty() {
            return Err(ApiError::not_found(
                "collection_not_found",
                format!("Collection '{collection}' has no records and no schema"),
            ));
        }
        Ok(CollectionView {
            name: collection.to_string(),
            records: Some(entries.len()),
            schema: cfg.and_then(|c| c.schema.clone()),
            created_at: cfg.map(|c| c.created_at.clone()),
            updated_at: cfg.map(|c| c.updated_at.clone()),
        })
    }

    /// Create or update a collection's configuration (its schema; `None` removes it).
    ///
    /// Existing records are checked against a new schema as of the exact head the
    /// schema commit is conditioned on: a violating record written concurrently either
    /// shows up in the check or makes the commit lose the compare-and-swap and retry.
    /// If any record fails, nothing changes and the call returns 422 listing them.
    pub async fn put_collection(
        &self,
        app: &str,
        collection: &str,
        schema: Option<Value>,
        ctx: &Ctx,
    ) -> ApiResult<CollectionView> {
        names::validate_app(app)?;
        names::validate_collection(collection)?;
        if let Some(s) = &schema {
            schema::check(s).map_err(|msg| {
                ApiError::new(axum::http::StatusCode::BAD_REQUEST, "invalid_schema", msg)
            })?;
        }
        let branch = self.branch(app);
        let ts = now();
        let view = |doc: &AppDoc, records: usize| {
            let cfg = doc.collections.get(collection);
            CollectionView {
                name: collection.to_string(),
                records: Some(records),
                schema: cfg.and_then(|c| c.schema.clone()),
                created_at: cfg.map(|c| c.created_at.clone()),
                updated_at: cfg.map(|c| c.updated_at.clone()),
            }
        };
        for attempt in 0..self.cfg.limits.max_commit_attempts {
            let (snap, mut doc) = self.snapshot_app(app, &[APP_DOC.to_string()]).await?;
            let entries = self.record_entries_at(app, &snap.head, collection).await?;
            let unchanged = doc
                .collections
                .get(collection)
                .is_some_and(|c| c.schema == schema);
            if unchanged {
                // Nothing to do, or a replay of an attempt that already landed.
                return Ok(view(&doc, entries.len()));
            }
            if let Some(s) = &schema {
                self.check_scan_size(
                    collection,
                    entries.len(),
                    "a schema change checks every record and scans",
                    "",
                )?;
                let existing = self.load_records(collection, &entries).await?;
                let mut problems = Vec::new();
                for (rec, _) in &existing {
                    let errors = schema::validate(s, &Value::Object(rec.data.clone()));
                    if !errors.is_empty() {
                        problems.push(json!({ "id": rec.id, "errors": errors }));
                        if problems.len() >= 20 {
                            break;
                        }
                    }
                }
                if !problems.is_empty() {
                    return Err(ApiError::new(
                        axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                        "schema_rejects_existing_records",
                        "Some existing records do not match the new schema; fix them first",
                    )
                    .with_details(json!({ "records": problems })));
                }
            }
            let entry = doc
                .collections
                .entry(collection.to_string())
                .or_insert_with(|| CollectionConfig {
                    schema: None,
                    created_at: ts.clone(),
                    updated_at: ts.clone(),
                });
            entry.schema = schema.clone();
            entry.updated_at = ts.clone();
            doc.updated_at = ts.clone();
            let change = [Change::Put {
                path: APP_DOC.into(),
                text: doc.to_text(),
            }];
            let msg = commit_message(app, &format!("configure collection {collection}"), ctx);
            match self
                .backend
                .commit(&branch, &snap.head, &change, &msg)
                .await
            {
                Ok(_) => return Ok(view(&doc, entries.len())),
                Err(e) => self.after_failed_commit(app, e, attempt).await?,
            }
        }
        Err(ApiError::write_contention())
    }

    /// Delete a collection: its records, then its schema. Up to [`DELETE_CHUNK`] records
    /// go per commit, each commit through the compare-and-swap loop, so a large
    /// collection never needs one oversized commit. If a request fails midway, every
    /// commit made so far stands and repeating the request continues the delete.
    /// Returns how many records this request deleted.
    pub async fn delete_collection(
        &self,
        app: &str,
        collection: &str,
        ctx: &Ctx,
    ) -> ApiResult<usize> {
        names::validate_app(app)?;
        names::validate_collection(collection)?;
        let mut deleted = 0;
        let mut steps = 0;
        loop {
            let (n, done) = self
                .delete_collection_step(app, collection, ctx, steps > 0)
                .await?;
            deleted += n;
            steps += 1;
            if done {
                return Ok(deleted);
            }
        }
    }

    /// One commit of a collection delete. Returns how many records it deleted and
    /// whether the collection is now gone. `continuing`: earlier steps deleted records.
    async fn delete_collection_step(
        &self,
        app: &str,
        collection: &str,
        ctx: &Ctx,
        continuing: bool,
    ) -> ApiResult<(usize, bool)> {
        let branch = self.branch(app);
        // The record ids and finality of the last attempt, whose commit may have landed.
        let mut previous: Option<(Vec<String>, bool)> = None;
        for attempt in 0..self.cfg.limits.max_commit_attempts {
            let (snap, mut doc) = self.snapshot_app(app, &[APP_DOC.to_string()]).await?;
            // Listed at the snapshot's head: exactly the files this commit may delete.
            let entries = self.record_entries_at(app, &snap.head, collection).await?;
            if let Some((ids, last)) = &previous {
                let present: HashSet<&str> = entries.iter().map(|(id, _)| id.as_str()).collect();
                let landed = ids.iter().all(|id| !present.contains(id.as_str()))
                    && (!*last || !doc.collections.contains_key(collection));
                if landed {
                    return Ok((ids.len(), *last));
                }
            }
            let last = entries.len() <= DELETE_CHUNK;
            let had_config = last && doc.collections.remove(collection).is_some();
            if entries.is_empty() && !had_config {
                if continuing {
                    return Ok((0, true));
                }
                return Err(ApiError::not_found(
                    "collection_not_found",
                    format!("Collection '{collection}' has no records and no schema"),
                ));
            }
            let ids: Vec<String> = entries
                .into_iter()
                .take(DELETE_CHUNK)
                .map(|(id, _)| id)
                .collect();
            let mut changes: Vec<Change> = ids
                .iter()
                .map(|id| Change::Delete {
                    path: names::record_path(collection, id),
                })
                .collect();
            if had_config {
                doc.updated_at = now();
                changes.push(Change::Put {
                    path: APP_DOC.into(),
                    text: doc.to_text(),
                });
            }
            let summary = if last && !continuing {
                format!("delete collection {collection} ({} records)", ids.len())
            } else {
                format!(
                    "delete collection {collection} (part: {} records)",
                    ids.len()
                )
            };
            let msg = commit_message(app, &summary, ctx);
            match self
                .backend
                .commit(&branch, &snap.head, &changes, &msg)
                .await
            {
                Ok(_) => return Ok((ids.len(), last)),
                Err(e) => {
                    previous = Some((ids, last));
                    self.after_failed_commit(app, e, attempt).await?
                }
            }
        }
        Err(ApiError::write_contention())
    }

    // ----- records: reads ----------------------------------------------------------------

    /// `(id, blob oid)` of every record in a collection, sorted by id.
    async fn record_entries(
        &self,
        app: &str,
        collection: &str,
    ) -> ApiResult<Vec<(String, String)>> {
        match self
            .backend
            .list_dir(&self.branch(app), collection, self.read_freshness())
            .await
        {
            Ok(e) => Ok(record_pairs(e.unwrap_or_default())),
            Err(BackendError::NotFound(_)) => Err(app_not_found(app)),
            Err(e) => Err(e.into()),
        }
    }

    /// Like [`Store::record_entries`], exactly as of `commit`.
    async fn record_entries_at(
        &self,
        app: &str,
        commit: &str,
        collection: &str,
    ) -> ApiResult<Vec<(String, String)>> {
        match self.backend.list_dir_at(commit, collection).await {
            Ok(e) => Ok(record_pairs(e.unwrap_or_default())),
            Err(BackendError::NotFound(_)) => Err(app_not_found(app)),
            Err(e) => Err(e.into()),
        }
    }

    /// Refuse an operation that reads every record of a collection past `max_scan`.
    /// `scan` says what scans, `advice` (if any) what to do instead.
    fn check_scan_size(
        &self,
        collection: &str,
        records: usize,
        scan: &str,
        advice: &str,
    ) -> ApiResult<()> {
        let max = self.cfg.limits.max_scan;
        if records > max {
            return Err(ApiError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "query_too_large",
                format!(
                    "Collection '{collection}' has {records} records; {scan} at most {max}.{advice}"
                ),
            ));
        }
        Ok(())
    }

    /// Fetch and parse the given record blobs, skipping (and logging) unreadable files.
    async fn load_records(
        &self,
        collection: &str,
        entries: &[(String, String)],
    ) -> ApiResult<Vec<(RecordFile, String)>> {
        let oids: Vec<String> = entries.iter().map(|(_, o)| o.clone()).collect();
        let blobs = self.backend.read_blobs(&oids).await?;
        let mut out = Vec::with_capacity(entries.len());
        for (id, oid) in entries {
            let Some(text) = blobs.get(oid) else { continue };
            match RecordFile::parse(text) {
                Ok(rec) => out.push((rec, oid.clone())),
                Err(e) => eprintln!(
                    "{}",
                    json!({ "level": "warn", "event": "corrupt_record", "collection": collection, "id": id, "error": e })
                ),
            }
        }
        Ok(out)
    }

    pub async fn get_record(&self, app: &str, collection: &str, id: &str) -> ApiResult<RecordView> {
        names::validate_app(app)?;
        names::validate_collection(collection)?;
        names::validate_record_id(id)?;
        let path = names::record_path(collection, id);
        match self
            .backend
            .read_file(&self.branch(app), &path, self.read_freshness())
            .await
        {
            Ok(Some(blob)) => {
                let rec = RecordFile::parse(&blob.text).map_err(|e| {
                    ApiError::internal(format!(
                        "Record '{id}' is stored in an unreadable format: {e}"
                    ))
                })?;
                Ok(rec.view(collection, &blob.oid))
            }
            Ok(None) => Err(record_not_found(collection, id)),
            Err(BackendError::NotFound(_)) => Err(app_not_found(app)),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn list_records(
        &self,
        app: &str,
        collection: &str,
        q: &ListQuery,
    ) -> ApiResult<Page> {
        names::validate_app(app)?;
        names::validate_collection(collection)?;
        let entries = self.record_entries(app, collection).await?;

        if q.is_id_ordered() {
            // Fast path: page straight off the sorted listing; read only this page's blobs.
            let mut ids = entries;
            if q.id_descending() {
                ids.reverse();
            }
            let total = ids.len();
            let start = match &q.cursor {
                None => 0,
                Some(Cursor::After(after)) => ids
                    .iter()
                    .position(|(id, _)| {
                        if q.id_descending() {
                            id < after
                        } else {
                            id > after
                        }
                    })
                    .unwrap_or(total),
                Some(Cursor::Offset(o)) => (*o).min(total),
            };
            let page: Vec<(String, String)> = ids[start..].iter().take(q.limit).cloned().collect();
            let next_cursor = (start + page.len() < total)
                .then(|| {
                    page.last()
                        .map(|(id, _)| Cursor::After(id.clone()).encode())
                })
                .flatten();
            let records = self
                .load_records(collection, &page)
                .await?
                .into_iter()
                .map(|(rec, oid)| self.project(q, rec.view(collection, &oid)))
                .collect();
            return Ok(Page {
                records,
                next_cursor,
                total,
            });
        }

        self.check_scan_size(
            collection,
            entries.len(),
            "queries that filter or sort by data scan",
            " Page by id instead.",
        )?;
        let mut matching: Vec<(RecordFile, String)> = self
            .load_records(collection, &entries)
            .await?
            .into_iter()
            .filter(|(r, _)| q.matches(r))
            .collect();
        matching.sort_by(|(a, _), (b, _)| q.compare(a, b));
        let total = matching.len();
        let start = match &q.cursor {
            None => 0,
            Some(Cursor::Offset(o)) => (*o).min(total),
            Some(Cursor::After(after)) => matching
                .iter()
                .position(|(r, _)| &r.id == after)
                .map(|p| p + 1)
                .unwrap_or(total),
        };
        let end = (start + q.limit).min(total);
        let next_cursor = (end < total).then(|| Cursor::Offset(end).encode());
        let records = matching[start..end]
            .iter()
            .map(|(rec, oid)| self.project(q, rec.view(collection, oid)))
            .collect();
        Ok(Page {
            records,
            next_cursor,
            total,
        })
    }

    fn project(&self, q: &ListQuery, mut view: RecordView) -> RecordView {
        view.data = q.project(std::mem::take(&mut view.data));
        view
    }

    pub async fn record_history(
        &self,
        app: &str,
        collection: &str,
        id: &str,
        limit: usize,
    ) -> ApiResult<Vec<CommitInfo>> {
        names::validate_app(app)?;
        names::validate_collection(collection)?;
        names::validate_record_id(id)?;
        match self
            .backend
            .history(
                &self.branch(app),
                &names::record_path(collection, id),
                limit,
            )
            .await
        {
            Ok(h) => Ok(h),
            Err(BackendError::NotFound(_)) => Err(app_not_found(app)),
            Err(e) => Err(e.into()),
        }
    }

    // ----- records: writes ---------------------------------------------------------------

    /// Apply `ops` atomically: all of them land in one commit, or none do.
    pub async fn transact(&self, app: &str, ops: Vec<Op>, ctx: &Ctx) -> ApiResult<Vec<Outcome>> {
        names::validate_app(app)?;
        if ops.is_empty() {
            return Err(ApiError::bad_request(
                "A batch needs at least one operation",
            ));
        }
        if ops.len() > self.cfg.limits.max_batch_ops {
            return Err(ApiError::bad_request(format!(
                "A batch may hold at most {} operations",
                self.cfg.limits.max_batch_ops
            )));
        }
        // Fix generated ids and the timestamp once, so every attempt writes identical bytes.
        let mut ops = ops;
        for op in &mut ops {
            names::validate_collection(op.collection())?;
            match op {
                Op::Create { id, .. } => match id {
                    Some(i) => names::validate_record_id(i)?,
                    None => *id = Some(ids::new_record_id()?),
                },
                Op::Put { id, .. } | Op::Patch { id, .. } | Op::Delete { id, .. } => {
                    names::validate_record_id(id)?
                }
            }
        }
        let ts = now();
        let write_id = ids::request_id();
        let branch = self.branch(app);
        let mut paths: Vec<String> = vec![APP_DOC.to_string()];
        for op in &ops {
            let p = names::record_path(op.collection(), op_id(op));
            if !paths.contains(&p) {
                paths.push(p);
            }
        }

        // Outcomes of the previous attempt, whose commit may have landed unseen.
        let mut previous: Option<Vec<Outcome>> = None;
        for attempt in 0..self.cfg.limits.max_commit_attempts {
            let (snap, doc) = self.snapshot_app(app, &paths).await?;
            let replay = previous.is_some();
            if let Some(outcomes) = previous.take()
                && carries_write_id(&snap.files, &write_id)
            {
                return Ok(outcomes);
            }
            let (outcomes, changes) =
                self.apply(&doc, &ops, &snap.files, &ts, &write_id, replay)?;
            if changes.is_empty() {
                return Ok(outcomes);
            }
            let summary = summarize(&ops);
            match self
                .backend
                .commit(
                    &branch,
                    &snap.head,
                    &changes,
                    &commit_message(app, &summary, ctx),
                )
                .await
            {
                Ok(_) => return Ok(outcomes),
                Err(e) => match self.after_failed_commit(app, e, attempt).await {
                    Ok(()) => previous = Some(outcomes),
                    // A commit reported as failed for good may still have landed (its
                    // response was lost): look once more before answering an error.
                    Err(err) => {
                        if err.code != "app_not_found"
                            && self.landed_anyway(app, &paths, &ops, &write_id).await
                        {
                            return Ok(outcomes);
                        }
                        return Err(err);
                    }
                },
            }
        }
        Err(ApiError::write_contention())
    }

    /// Whether the transaction `write_id` is on the branch after all: one of its
    /// records carries the write id, or, for deletes only, every target is gone. Any
    /// error while looking counts as "not landed".
    async fn landed_anyway(&self, app: &str, paths: &[String], ops: &[Op], write_id: &str) -> bool {
        let Ok((snap, _)) = self.snapshot_app(app, paths).await else {
            return false;
        };
        carries_write_id(&snap.files, write_id)
            || (ops.iter().all(|op| matches!(op, Op::Delete { .. }))
                && paths
                    .iter()
                    .filter(|p| *p != APP_DOC)
                    .all(|p| snap.files.get(p).is_none_or(Option::is_none)))
    }

    /// Apply operations to a snapshot in memory. Returns outcomes and the net file changes.
    /// Every record written carries `write_id`. With `replay` (a retry), deleting a
    /// record that is already gone succeeds: a landed delete leaves no other trace.
    fn apply(
        &self,
        doc: &AppDoc,
        ops: &[Op],
        files: &HashMap<String, Option<Blob>>,
        ts: &str,
        write_id: &str,
        replay: bool,
    ) -> ApiResult<(Vec<Outcome>, Vec<Change>)> {
        // Current text of every touched path, updated as operations apply.
        let mut state: HashMap<String, Option<String>> = files
            .iter()
            .map(|(p, b)| (p.clone(), b.as_ref().map(|b| b.text.clone())))
            .collect();
        let mut outcomes = Vec::with_capacity(ops.len());

        for (index, op) in ops.iter().enumerate() {
            let collection = op.collection();
            let id = op_id(op);
            let path = names::record_path(collection, id);
            let current_text = state.get(&path).cloned().flatten();
            let current = match &current_text {
                Some(t) => Some(RecordFile::parse(t).map_err(|e| {
                    ApiError::internal(format!(
                        "Record '{id}' is stored in an unreadable format: {e}"
                    ))
                })?),
                None => None,
            };
            let at = |e: ApiError| -> ApiError {
                if ops.len() > 1 {
                    let mut details = e.details.clone().unwrap_or(json!({}));
                    if let Value::Object(m) = &mut details {
                        m.insert("operation".into(), json!(index));
                    }
                    e.with_details(details)
                } else {
                    e
                }
            };
            let check = |pre: &Precondition| -> ApiResult<()> {
                let etag = current_text
                    .as_ref()
                    .map(|t| crate::backend::blob_oid(t.as_bytes()));
                match (pre, &etag) {
                    (Precondition::None, _) => Ok(()),
                    (Precondition::Exists, Some(_)) => Ok(()),
                    (Precondition::Exists, None) => Err(ApiError::precondition_failed(format!(
                        "Record '{id}' does not exist"
                    ))),
                    (Precondition::NotExists, None) => Ok(()),
                    (Precondition::NotExists, Some(_)) => Err(ApiError::precondition_failed(
                        format!("Record '{id}' already exists"),
                    )),
                    (Precondition::Match(want), Some(have)) if want == have => Ok(()),
                    (Precondition::Match(_), Some(_)) => {
                        Err(ApiError::precondition_failed(format!(
                            "Record '{id}' was modified since you read it; fetch it again and retry"
                        )))
                    }
                    (Precondition::Match(_), None) => Err(ApiError::precondition_failed(format!(
                        "Record '{id}' does not exist"
                    ))),
                }
            };

            let new_data: Option<Map<String, Value>> = match op {
                Op::Create { data, .. } => {
                    let data = as_object(data).map_err(at)?;
                    if current.is_some() {
                        return Err(at(ApiError::conflict(
                            "record_exists",
                            format!("Record '{id}' already exists in collection '{collection}'"),
                        )));
                    }
                    Some(data)
                }
                Op::Put {
                    data, precondition, ..
                } => {
                    check(precondition).map_err(at)?;
                    Some(as_object(data).map_err(at)?)
                }
                Op::Patch {
                    patch,
                    precondition,
                    ..
                } => {
                    if !patch.is_object() {
                        return Err(at(ApiError::bad_request(
                            "A PATCH body must be a JSON object (merge patch)",
                        )));
                    }
                    check(precondition).map_err(at)?;
                    let Some(cur) = &current else {
                        return Err(at(record_not_found(collection, id)));
                    };
                    let mut merged = Value::Object(cur.data.clone());
                    patch::merge(&mut merged, patch);
                    Some(as_object(&merged).map_err(at)?)
                }
                Op::Delete { precondition, .. } => {
                    if replay && current.is_none() {
                        outcomes.push(Outcome::Deleted {
                            collection: collection.to_string(),
                            id: id.to_string(),
                        });
                        continue;
                    }
                    check(precondition).map_err(at)?;
                    if current.is_none() {
                        return Err(at(record_not_found(collection, id)));
                    }
                    None
                }
            };

            match new_data {
                None => {
                    state.insert(path, None);
                    outcomes.push(Outcome::Deleted {
                        collection: collection.to_string(),
                        id: id.to_string(),
                    });
                }
                Some(data) => {
                    if let Some(s) = doc.schema_for(collection) {
                        let errors = schema::validate(s, &Value::Object(data.clone()));
                        if !errors.is_empty() {
                            return Err(at(ApiError::validation(json!({ "errors": errors }))));
                        }
                    }
                    let (file, created) = match &current {
                        Some(cur) if cur.data == data => {
                            // No change: keep the stored bytes, make no commit for this record.
                            let text = current_text.clone().unwrap();
                            outcomes.push(Outcome::Written {
                                record: cur.view_of_text(collection, &text),
                                created: false,
                            });
                            continue;
                        }
                        Some(cur) => (
                            RecordFile {
                                id: id.to_string(),
                                version: cur.version + 1,
                                created_at: cur.created_at.clone(),
                                updated_at: ts.to_string(),
                                write_id: Some(write_id.to_string()),
                                data,
                            },
                            false,
                        ),
                        None => (
                            RecordFile {
                                id: id.to_string(),
                                version: 1,
                                created_at: ts.to_string(),
                                updated_at: ts.to_string(),
                                write_id: Some(write_id.to_string()),
                                data,
                            },
                            true,
                        ),
                    };
                    let text = file.to_text();
                    if text.len() > self.cfg.limits.max_record_bytes {
                        return Err(at(ApiError::payload_too_large(format!(
                            "Record '{id}' would be {} bytes; the limit is {}",
                            text.len(),
                            self.cfg.limits.max_record_bytes
                        ))));
                    }
                    let record = file.view_of_text(collection, &text);
                    state.insert(path, Some(text));
                    outcomes.push(Outcome::Written { record, created });
                }
            }
        }

        // Net changes: compare the final state of each path with the snapshot.
        let mut changes = Vec::new();
        for (path, original) in files {
            if path == APP_DOC {
                continue;
            }
            let original = original.as_ref().map(|b| &b.text);
            match (original, state.get(path).cloned().flatten()) {
                (Some(o), Some(n)) if *o == n => {}
                (_, Some(n)) => changes.push(Change::Put {
                    path: path.clone(),
                    text: n,
                }),
                (Some(_), None) => changes.push(Change::Delete { path: path.clone() }),
                (None, None) => {}
            }
        }
        changes.sort_by(|a, b| a.path().cmp(b.path()));
        Ok((outcomes, changes))
    }
}

/// Request-only checks for a new key (the active-key limit needs the document).
fn validate_key_request(req: &CreateKeyRequest) -> ApiResult<()> {
    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(ApiError::bad_request("key name must be 1-100 characters"));
    }
    if req.permissions.is_empty() {
        return Err(ApiError::bad_request(
            "a key needs at least one permission: read, write, delete or admin",
        ));
    }
    if let Some(cols) = &req.collections {
        if cols.is_empty() {
            return Err(ApiError::bad_request(
                "collections, when given, must list at least one collection",
            ));
        }
        for c in cols {
            names::validate_collection(c)?;
        }
    }
    if let Some(exp) = &req.expires_at {
        let t = chrono::DateTime::parse_from_rfc3339(exp)
            .map_err(|_| ApiError::bad_request("expiresAt must be an RFC 3339 timestamp"))?;
        if t <= chrono::Utc::now() {
            return Err(ApiError::bad_request("expiresAt must be in the future"));
        }
    }
    Ok(())
}

/// The stored form of a freshly generated key.
fn key_record(generated: &keys::GeneratedKey, req: &CreateKeyRequest, ts: &str) -> KeyRecord {
    let mut permissions = req.permissions.clone();
    permissions.sort();
    permissions.dedup();
    KeyRecord {
        id: generated.id.clone(),
        name: req.name.trim().to_string(),
        hash: generated.hash.clone(),
        permissions,
        collections: req.collections.clone(),
        created_at: ts.to_string(),
        expires_at: req.expires_at.clone(),
        revoked_at: None,
    }
}

/// `(id, blob oid)` of the record files in a directory listing, sorted by id.
fn record_pairs(entries: Vec<Entry>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = entries
        .into_iter()
        .filter(|e| e.kind == EntryKind::File)
        .filter_map(|e| {
            e.name
                .strip_suffix(".json")
                .map(|id| (id.to_string(), e.oid))
        })
        .collect();
    out.sort();
    out
}

/// Whether any record in `files` was last written by the transaction `write_id`.
/// Commits are atomic, so one such record means that transaction's commit landed.
fn carries_write_id(files: &HashMap<String, Option<Blob>>, write_id: &str) -> bool {
    files.iter().any(|(path, blob)| {
        path != APP_DOC
            && blob.as_ref().is_some_and(|b| {
                RecordFile::parse(&b.text)
                    .ok()
                    .and_then(|r| r.write_id)
                    .is_some_and(|w| w == write_id)
            })
    })
}

/// Most record files one commit of a collection delete removes.
const DELETE_CHUNK: usize = 1000;

fn op_id(op: &Op) -> &str {
    match op {
        Op::Create { id, .. } => id.as_deref().expect("ids are assigned before applying"),
        Op::Put { id, .. } | Op::Patch { id, .. } | Op::Delete { id, .. } => id,
    }
}

fn as_object(v: &Value) -> ApiResult<Map<String, Value>> {
    match v {
        Value::Object(m) => Ok(m.clone()),
        _ => Err(ApiError::bad_request("Record data must be a JSON object")),
    }
}

fn summarize(ops: &[Op]) -> String {
    if ops.len() == 1 {
        let op = &ops[0];
        return format!("{} {}/{}", op.kind(), op.collection(), op_id(op));
    }
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for op in ops {
        *counts.entry(op.kind()).or_default() += 1;
    }
    let parts: Vec<String> = counts.iter().map(|(k, n)| format!("{n} {k}")).collect();
    format!("batch: {}", parts.join(", "))
}
