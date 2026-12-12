//! An in-process backend with the same semantics as the GitHub one:
//! per-branch heads, content-addressed blobs, compare-and-swap commits,
//! archive tags. It adds fault injection and call counters so tests can
//! prove retry behaviour, atomicity and how many upstream calls an
//! operation costs.

use async_trait::async_trait;
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use super::{
    Backend, BackendError, BackendResult, BackendStatus, Blob, Change, CommitInfo, Entry,
    EntryKind, Freshness, Oid, Snapshot,
};

/// The operations faults can be injected into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    ListBranches,
    CreateBranch,
    DeleteBranch,
    Snapshot,
    ReadFile,
    ListDir,
    ReadBlobs,
    Commit,
    History,
}

#[derive(Clone)]
struct CommitRec {
    oid: Oid,
    message: String,
    timestamp: String,
    changed: Vec<String>,
    files: Arc<BTreeMap<String, Blob>>,
}

#[derive(Clone)]
struct BranchState {
    commits: Vec<CommitRec>,
}

impl BranchState {
    fn head(&self) -> &CommitRec {
        self.commits.last().expect("a branch always has a commit")
    }
}

#[derive(Default)]
struct State {
    branches: BTreeMap<String, BranchState>,
    tags: BTreeMap<String, Oid>,
    blobs: HashMap<Oid, String>,
    counter: u64,
    faults: VecDeque<(Op, BackendError)>,
    calls: HashMap<Op, u64>,
}

#[derive(Default)]
pub struct MemoryBackend {
    state: Mutex<State>,
    /// Artificial latency added to every call, to widen race windows in tests.
    latency: Mutex<Option<Duration>>,
}

impl MemoryBackend {
    pub fn new() -> Self {
        Self::default()
    }

    /// Make the next call of `op` fail with `err` (queued; consumed in order).
    pub fn inject_fault(&self, op: Op, err: BackendError) {
        self.state.lock().unwrap().faults.push_back((op, err));
    }

    /// How many times `op` has been called.
    pub fn calls(&self, op: Op) -> u64 {
        *self.state.lock().unwrap().calls.get(&op).unwrap_or(&0)
    }

    pub fn reset_calls(&self) {
        self.state.lock().unwrap().calls.clear();
    }

    pub fn set_latency(&self, latency: Option<Duration>) {
        *self.latency.lock().unwrap() = latency;
    }

    /// Number of commits on `branch` (including the root commit).
    pub fn commit_count(&self, branch: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .branches
            .get(branch)
            .map(|b| b.commits.len())
            .unwrap_or(0)
    }

    /// Raw file content at the head of `branch`, bypassing the API (for assertions).
    pub fn raw_file(&self, branch: &str, path: &str) -> Option<String> {
        let st = self.state.lock().unwrap();
        st.branches
            .get(branch)
            .and_then(|b| b.head().files.get(path).map(|f| f.text.clone()))
    }

    /// Every file at the head of `branch` (for assertions).
    pub fn raw_files(&self, branch: &str) -> BTreeMap<String, String> {
        let st = self.state.lock().unwrap();
        st.branches
            .get(branch)
            .map(|b| {
                b.head()
                    .files
                    .iter()
                    .map(|(k, v)| (k.clone(), v.text.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn tag(&self, name: &str) -> Option<Oid> {
        self.state.lock().unwrap().tags.get(name).cloned()
    }

    pub fn tags(&self) -> Vec<String> {
        self.state.lock().unwrap().tags.keys().cloned().collect()
    }

    /// Commit directly to a branch, bypassing compare-and-swap: simulates a
    /// concurrent writer elsewhere (another instance, a human editing the repo).
    pub fn external_commit(&self, branch: &str, changes: &[Change]) {
        let mut st = self.state.lock().unwrap();
        let head = st
            .branches
            .get(branch)
            .expect("branch exists")
            .head()
            .oid
            .clone();
        Self::apply_commit(&mut st, branch, &head, changes, "external edit")
            .expect("external commit");
    }

    async fn enter(&self, op: Op) -> BackendResult<()> {
        let latency = *self.latency.lock().unwrap();
        if let Some(d) = latency {
            tokio::time::sleep(d).await;
        }
        let mut st = self.state.lock().unwrap();
        *st.calls.entry(op).or_default() += 1;
        if let Some(pos) = st.faults.iter().position(|(o, _)| *o == op) {
            let (_, err) = st.faults.remove(pos).unwrap();
            return Err(err);
        }
        Ok(())
    }

    fn next_oid(st: &mut State, seed: &str) -> Oid {
        st.counter += 1;
        let mut h = Sha1::new();
        h.update(format!("commit {} {}", st.counter, seed).as_bytes());
        hex::encode(h.finalize())
    }

    fn apply_commit(
        st: &mut State,
        branch: &str,
        expected_head: &str,
        changes: &[Change],
        message: &str,
    ) -> BackendResult<Oid> {
        let b = st
            .branches
            .get(branch)
            .ok_or_else(|| BackendError::NotFound(format!("branch {branch}")))?;
        if b.head().oid != expected_head {
            return Err(BackendError::Conflict);
        }
        let mut files = (*b.head().files).clone();
        let mut changed = Vec::new();
        for c in changes {
            match c {
                Change::Put { path, text } => {
                    let blob = Blob::new(text.clone());
                    st.blobs.insert(blob.oid.clone(), blob.text.clone());
                    files.insert(path.clone(), blob);
                }
                Change::Delete { path } => {
                    if files.remove(path).is_none() {
                        return Err(BackendError::Invalid(format!(
                            "cannot delete missing file {path}"
                        )));
                    }
                }
            }
            changed.push(c.path().to_string());
        }
        let oid = Self::next_oid(st, branch);
        let rec = CommitRec {
            oid: oid.clone(),
            message: message.to_string(),
            timestamp: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            changed,
            files: Arc::new(files),
        };
        st.branches.get_mut(branch).unwrap().commits.push(rec);
        Ok(oid)
    }

    fn dir_listing(files: &BTreeMap<String, Blob>, dir: &str) -> Option<Vec<Entry>> {
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let mut out: BTreeMap<String, Entry> = BTreeMap::new();
        let mut subtree: BTreeMap<String, Sha1> = BTreeMap::new();
        for (path, blob) in files.range(prefix.clone()..) {
            let Some(rest) = path.strip_prefix(&prefix) else {
                break;
            };
            match rest.split_once('/') {
                None => {
                    out.insert(
                        rest.to_string(),
                        Entry {
                            name: rest.to_string(),
                            oid: blob.oid.clone(),
                            kind: EntryKind::File,
                        },
                    );
                }
                Some((child, _)) => {
                    let h = subtree.entry(child.to_string()).or_default();
                    h.update(path.as_bytes());
                    h.update(blob.oid.as_bytes());
                }
            }
        }
        for (name, h) in subtree {
            out.insert(
                name.clone(),
                Entry {
                    name,
                    oid: hex::encode(h.finalize()),
                    kind: EntryKind::Dir,
                },
            );
        }
        if out.is_empty() && !dir.is_empty() {
            return None;
        }
        Some(out.into_values().collect())
    }
}

#[async_trait]
impl Backend for MemoryBackend {
    async fn list_branches(&self, prefix: &str) -> BackendResult<Vec<String>> {
        self.enter(Op::ListBranches).await?;
        let st = self.state.lock().unwrap();
        Ok(st
            .branches
            .keys()
            .filter_map(|b| b.strip_prefix(prefix).map(str::to_string))
            .collect())
    }

    async fn create_branch(
        &self,
        branch: &str,
        files: Vec<(String, String)>,
        message: &str,
    ) -> BackendResult<Oid> {
        self.enter(Op::CreateBranch).await?;
        let mut st = self.state.lock().unwrap();
        if st.branches.contains_key(branch) {
            return Err(BackendError::AlreadyExists(branch.to_string()));
        }
        let mut map = BTreeMap::new();
        for (path, text) in files {
            let blob = Blob::new(text);
            st.blobs.insert(blob.oid.clone(), blob.text.clone());
            map.insert(path, blob);
        }
        let oid = Self::next_oid(&mut st, branch);
        let changed = map.keys().cloned().collect();
        st.branches.insert(
            branch.to_string(),
            BranchState {
                commits: vec![CommitRec {
                    oid: oid.clone(),
                    message: message.to_string(),
                    timestamp: chrono::Utc::now()
                        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    changed,
                    files: Arc::new(map),
                }],
            },
        );
        Ok(oid)
    }

    async fn delete_branch(&self, branch: &str, archive_tag: Option<&str>) -> BackendResult<()> {
        self.enter(Op::DeleteBranch).await?;
        let mut st = self.state.lock().unwrap();
        let head = st
            .branches
            .get(branch)
            .ok_or_else(|| BackendError::NotFound(format!("branch {branch}")))?
            .head()
            .oid
            .clone();
        if let Some(tag) = archive_tag {
            if st.tags.contains_key(tag) {
                return Err(BackendError::AlreadyExists(tag.to_string()));
            }
            st.tags.insert(tag.to_string(), head);
        }
        st.branches.remove(branch);
        Ok(())
    }

    async fn snapshot(&self, branch: &str, paths: &[String]) -> BackendResult<Snapshot> {
        self.enter(Op::Snapshot).await?;
        let st = self.state.lock().unwrap();
        let b = st
            .branches
            .get(branch)
            .ok_or_else(|| BackendError::NotFound(format!("branch {branch}")))?;
        let head = b.head();
        Ok(Snapshot {
            head: head.oid.clone(),
            files: paths
                .iter()
                .map(|p| (p.clone(), head.files.get(p).cloned()))
                .collect(),
        })
    }

    async fn read_file(
        &self,
        branch: &str,
        path: &str,
        _freshness: Freshness,
    ) -> BackendResult<Option<Blob>> {
        self.enter(Op::ReadFile).await?;
        let st = self.state.lock().unwrap();
        let b = st
            .branches
            .get(branch)
            .ok_or_else(|| BackendError::NotFound(format!("branch {branch}")))?;
        Ok(b.head().files.get(path).cloned())
    }

    async fn list_dir(
        &self,
        branch: &str,
        dir: &str,
        _freshness: Freshness,
    ) -> BackendResult<Option<Vec<Entry>>> {
        self.enter(Op::ListDir).await?;
        let st = self.state.lock().unwrap();
        let b = st
            .branches
            .get(branch)
            .ok_or_else(|| BackendError::NotFound(format!("branch {branch}")))?;
        Ok(Self::dir_listing(&b.head().files, dir))
    }

    async fn list_dir_at(&self, commit: &str, dir: &str) -> BackendResult<Option<Vec<Entry>>> {
        // Same fault-injection point as `list_dir`: both are "list a directory".
        self.enter(Op::ListDir).await?;
        let st = self.state.lock().unwrap();
        let files = st
            .branches
            .values()
            .flat_map(|b| b.commits.iter())
            .find(|c| c.oid == commit)
            .map(|c| c.files.clone())
            .ok_or_else(|| BackendError::NotFound(format!("commit {commit}")))?;
        Ok(Self::dir_listing(&files, dir))
    }

    async fn read_blobs(&self, oids: &[Oid]) -> BackendResult<HashMap<Oid, String>> {
        self.enter(Op::ReadBlobs).await?;
        let st = self.state.lock().unwrap();
        Ok(oids
            .iter()
            .filter_map(|o| st.blobs.get(o).map(|t| (o.clone(), t.clone())))
            .collect())
    }

    async fn commit(
        &self,
        branch: &str,
        expected_head: &str,
        changes: &[Change],
        message: &str,
    ) -> BackendResult<Oid> {
        self.enter(Op::Commit).await?;
        let mut st = self.state.lock().unwrap();
        Self::apply_commit(&mut st, branch, expected_head, changes, message)
    }

    async fn history(
        &self,
        branch: &str,
        path: &str,
        limit: usize,
    ) -> BackendResult<Vec<CommitInfo>> {
        self.enter(Op::History).await?;
        let st = self.state.lock().unwrap();
        let b = st
            .branches
            .get(branch)
            .ok_or_else(|| BackendError::NotFound(format!("branch {branch}")))?;
        Ok(b.commits
            .iter()
            .rev()
            .filter(|c| c.changed.iter().any(|p| p == path))
            .take(limit)
            .map(|c| CommitInfo {
                oid: c.oid.clone(),
                message: c.message.clone(),
                timestamp: c.timestamp.clone(),
            })
            .collect())
    }

    async fn status(&self) -> BackendStatus {
        BackendStatus {
            kind: "memory",
            repository: "(in-memory)".into(),
            reachable: true,
            rate_limit: None,
            detail: Some("Data is kept in process memory and lost on restart".into()),
        }
    }
}
