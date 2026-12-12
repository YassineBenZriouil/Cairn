//! Storage backends.
//!
//! The engine never talks to GitHub directly: it talks to a [`Backend`], a tiny
//! git-shaped interface (branches, files at a head, compare-and-swap commits).
//! [`github::GitHubBackend`] implements it over GitHub's REST and GraphQL APIs;
//! [`memory::MemoryBackend`] implements the same semantics in process, with fault
//! injection, for tests and local development.
//!
//! Every application lives on its own branch (`apps/<app>`), so applications never
//! contend with each other for the branch head and isolation is structural.

pub mod github;
pub mod memory;

use async_trait::async_trait;
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::time::Duration;

/// A git object id (40 lowercase hex characters).
pub type Oid = String;

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum BackendError {
    /// The branch, file or object does not exist.
    #[error("not found: {0}")]
    NotFound(String),
    /// A branch or tag that was to be created already exists.
    #[error("already exists: {0}")]
    AlreadyExists(String),
    /// The branch head moved since it was read: the compare-and-swap lost.
    #[error("the branch head moved")]
    Conflict,
    /// The upstream rate limit (primary or secondary) was hit.
    #[error("rate limited")]
    RateLimited { retry_after: Option<Duration> },
    /// Credentials are missing, wrong, expired, or lack permission.
    #[error("authentication failed: {0}")]
    Auth(String),
    /// The payload exceeds what the backend accepts.
    #[error("too large: {0}")]
    TooLarge(String),
    /// The backend rejected the request as malformed.
    #[error("invalid request: {0}")]
    Invalid(String),
    /// A directory holds more entries than the backend can list.
    #[error("directory too large: {0}")]
    DirectoryTooLarge(String),
    /// Network failure, timeout or 5xx: safe to retry.
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// Stored data could not be decoded.
    #[error("corrupt data: {0}")]
    Corrupt(String),
}

pub type BackendResult<T> = Result<T, BackendError>;

/// A file's content together with its git blob id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    pub oid: Oid,
    pub text: String,
}

impl Blob {
    pub fn new(text: String) -> Self {
        Self {
            oid: blob_oid(text.as_bytes()),
            text,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
}

/// One entry of a directory listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub oid: Oid,
    pub kind: EntryKind,
}

/// A consistent read: the branch head and the requested files as of that head.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub head: Oid,
    /// Requested path -> content, or `None` if the file does not exist at `head`.
    pub files: HashMap<String, Option<Blob>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Put { path: String, text: String },
    Delete { path: String },
}

impl Change {
    pub fn path(&self) -> &str {
        match self {
            Change::Put { path, .. } | Change::Delete { path } => path,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommitInfo {
    pub oid: Oid,
    pub message: String,
    pub timestamp: String,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackendStatus {
    pub kind: &'static str,
    pub repository: String,
    pub reachable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// How stale a cached read may be before it is revalidated upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    /// Always revalidate (conditional requests make unchanged data free).
    Latest,
    /// Serve from the instance cache if it was validated within this window.
    MaxAge(Duration),
}

#[async_trait]
pub trait Backend: Send + Sync + 'static {
    /// Names of every branch under `prefix` (prefix stripped), sorted.
    async fn list_branches(&self, prefix: &str) -> BackendResult<Vec<String>>;

    /// Create `branch` as a new root commit holding `files`.
    /// Fails with `AlreadyExists` if the branch exists.
    async fn create_branch(
        &self,
        branch: &str,
        files: Vec<(String, String)>,
        message: &str,
    ) -> BackendResult<Oid>;

    /// Delete `branch`. If `archive_tag` is given, a tag of that name is first created
    /// at the branch head so the data stays recoverable from the repository.
    async fn delete_branch(&self, branch: &str, archive_tag: Option<&str>) -> BackendResult<()>;

    /// Read `paths` as of the current head of `branch`, atomically with the head.
    /// Fails with `NotFound` if the branch does not exist.
    async fn snapshot(&self, branch: &str, paths: &[String]) -> BackendResult<Snapshot>;

    /// Read one file at the branch's latest state. `Ok(None)` if the file does not
    /// exist; `NotFound` if the branch does not exist.
    async fn read_file(
        &self,
        branch: &str,
        path: &str,
        freshness: Freshness,
    ) -> BackendResult<Option<Blob>>;

    /// List a directory (`""` is the root). `Ok(None)` if it does not exist.
    async fn list_dir(
        &self,
        branch: &str,
        dir: &str,
        freshness: Freshness,
    ) -> BackendResult<Option<Vec<Entry>>>;

    /// List a directory exactly as of `commit` (a head returned by [`Backend::snapshot`]).
    /// Used where a decision must rest on the same state the compare-and-swap protects.
    /// `Ok(None)` if the directory does not exist at that commit.
    async fn list_dir_at(&self, commit: &str, dir: &str) -> BackendResult<Option<Vec<Entry>>>;

    /// Fetch blob contents by id. Ids that do not exist are absent from the map.
    async fn read_blobs(&self, oids: &[Oid]) -> BackendResult<HashMap<Oid, String>>;

    /// Commit `changes` on `branch` if and only if its head is still `expected_head`.
    /// Returns the new head; `Conflict` if the head moved.
    async fn commit(
        &self,
        branch: &str,
        expected_head: &str,
        changes: &[Change],
        message: &str,
    ) -> BackendResult<Oid>;

    /// Most recent commits touching `path` on `branch`, newest first.
    async fn history(
        &self,
        branch: &str,
        path: &str,
        limit: usize,
    ) -> BackendResult<Vec<CommitInfo>>;

    /// Connectivity and quota information for the admin status endpoint.
    async fn status(&self) -> BackendStatus;
}

/// The git blob id of `bytes`: `sha1("blob <len>\0" + bytes)`.
///
/// Cairn computes record ETags locally with this, so a write never needs an
/// extra round trip to learn the id of what it just stored.
pub fn blob_oid(bytes: &[u8]) -> Oid {
    let mut h = Sha1::new();
    h.update(format!("blob {}\0", bytes.len()).as_bytes());
    h.update(bytes);
    hex::encode(h.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_oid_matches_git() {
        // `printf 'hello\n' | git hash-object --stdin`
        assert_eq!(
            blob_oid(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
        // The empty blob.
        assert_eq!(blob_oid(b""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
    }
}
