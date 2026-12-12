//! The GitHub backend.
//!
//! How each operation maps onto GitHub, chosen to spend as little rate limit as possible:
//!
//! | Operation      | GitHub call                                              | Cost when unchanged |
//! |----------------|----------------------------------------------------------|---------------------|
//! | `read_file`    | REST contents API with `If-None-Match`                   | free (304)          |
//! | `list_dir`     | REST contents of the branch root with `If-None-Match`,   | free (304)          |
//! |                | then `git/trees/<sha>` (immutable, cached by sha)        | cached              |
//! | `read_blobs`   | GraphQL, up to 100 blobs per query (immutable, cached)   | cached              |
//! | `snapshot`     | one GraphQL query: branch head + every file at that head | 1 point             |
//! | `commit`       | GraphQL `createCommitOnBranch` with `expectedHeadOid`    | 1 write             |
//! | `create_branch`| REST git data: tree, root commit, ref                    | 3 writes            |
//!
//! GitHub does not count `304 Not Modified` answers to authorized conditional
//! requests against the primary rate limit, so revalidating unchanged data is free.
//! Blobs and trees are content-addressed: once fetched they are valid forever.

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lru::LruCache;
use reqwest::{Method, StatusCode, header};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{
    Backend, BackendError, BackendResult, BackendStatus, Blob, Change, CommitInfo, Entry,
    EntryKind, Freshness, Oid, Snapshot,
};

/// GitHub's contents API lists at most this many entries of a directory.
const CONTENTS_LIST_CAP: usize = 1000;
const API_VERSION: &str = "2022-11-28";
const USER_AGENT: &str = concat!("cairn-db/", env!("CARGO_PKG_VERSION"));
const BLOBS_PER_QUERY: usize = 100;
const MAX_GET_RETRIES: u32 = 2;

#[derive(Clone)]
pub enum GitHubAuth {
    /// A fine-grained personal access token (or classic PAT) scoped to the data repository.
    Token(String),
    /// A GitHub App installation: tokens are minted and refreshed automatically.
    App {
        app_id: String,
        private_key_pem: String,
        installation_id: String,
    },
}

impl std::fmt::Debug for GitHubAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GitHubAuth::Token(_) => f.write_str("Token(<redacted>)"),
            GitHubAuth::App {
                app_id,
                installation_id,
                ..
            } => {
                write!(
                    f,
                    "App {{ app_id: {app_id}, installation_id: {installation_id}, key: <redacted> }}"
                )
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct GitHubConfig {
    /// `https://api.github.com`, or a GitHub Enterprise Server `https://host/api/v3`.
    pub api_url: String,
    /// `https://api.github.com/graphql`, or `https://host/api/graphql` on GHES.
    pub graphql_url: String,
    pub owner: String,
    pub repo: String,
    pub auth: GitHubAuth,
    pub timeout: Duration,
    /// Upper bound on cached blob bytes held by one instance.
    pub blob_cache_bytes: usize,
}

impl GitHubConfig {
    pub fn new(owner: impl Into<String>, repo: impl Into<String>, auth: GitHubAuth) -> Self {
        Self {
            api_url: "https://api.github.com".into(),
            graphql_url: "https://api.github.com/graphql".into(),
            owner: owner.into(),
            repo: repo.into(),
            auth,
            timeout: Duration::from_secs(15),
            blob_cache_bytes: 64 * 1024 * 1024,
        }
    }
}

struct Conditional {
    etag: String,
    body: Arc<Value>,
    validated_at: Instant,
}

/// LRU of blob texts bounded by total bytes.
struct BlobCache {
    lru: LruCache<Oid, Arc<str>>,
    bytes: usize,
    max_bytes: usize,
}

impl BlobCache {
    fn get(&mut self, oid: &str) -> Option<Arc<str>> {
        self.lru.get(oid).cloned()
    }

    fn put(&mut self, oid: Oid, text: Arc<str>) {
        if text.len() > self.max_bytes / 4 {
            return; // never let one huge blob flush the cache
        }
        if let Some(old) = self.lru.put(oid, text.clone()) {
            self.bytes -= old.len();
        }
        self.bytes += text.len();
        while self.bytes > self.max_bytes {
            match self.lru.pop_lru() {
                Some((_, t)) => self.bytes -= t.len(),
                None => break,
            }
        }
    }
}

pub struct GitHubBackend {
    cfg: GitHubConfig,
    http: reqwest::Client,
    app_token: tokio::sync::Mutex<Option<(String, Instant)>>,
    /// Conditional-request cache: `branch \0 path` -> last 200 body and its ETag.
    conditional: Mutex<LruCache<String, Conditional>>,
    blobs: Mutex<BlobCache>,
    trees: Mutex<LruCache<Oid, Arc<Vec<Entry>>>>,
}

struct Upstream {
    status: StatusCode,
    headers: header::HeaderMap,
    body: Value,
}

impl GitHubBackend {
    pub fn new(cfg: GitHubConfig) -> BackendResult<Self> {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(cfg.timeout)
            .connect_timeout(Duration::from_secs(5))
            .pool_idle_timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| BackendError::Invalid(format!("http client: {e}")))?;
        let max_bytes = cfg.blob_cache_bytes.max(1024 * 1024);
        Ok(Self {
            cfg,
            http,
            app_token: tokio::sync::Mutex::new(None),
            conditional: Mutex::new(LruCache::new(NonZeroUsize::new(4096).unwrap())),
            blobs: Mutex::new(BlobCache {
                lru: LruCache::new(NonZeroUsize::new(100_000).unwrap()),
                bytes: 0,
                max_bytes,
            }),
            trees: Mutex::new(LruCache::new(NonZeroUsize::new(512).unwrap())),
        })
    }

    fn repo_path(&self) -> String {
        format!("/repos/{}/{}", self.cfg.owner, self.cfg.repo)
    }

    // ----- authentication -------------------------------------------------------------

    async fn token(&self) -> BackendResult<String> {
        match &self.cfg.auth {
            GitHubAuth::Token(t) => Ok(t.clone()),
            GitHubAuth::App {
                app_id,
                private_key_pem,
                installation_id,
            } => {
                let mut cached = self.app_token.lock().await;
                if let Some((tok, expires)) = cached.as_ref()
                    && Instant::now() + Duration::from_secs(300) < *expires
                {
                    return Ok(tok.clone());
                }
                let jwt = app_jwt(app_id, private_key_pem)?;
                let url = format!(
                    "{}/app/installations/{}/access_tokens",
                    self.cfg.api_url, installation_id
                );
                let resp = self
                    .http
                    .post(url)
                    .header(header::ACCEPT, "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", API_VERSION)
                    .bearer_auth(jwt)
                    .send()
                    .await
                    .map_err(network_error)?;
                let status = resp.status();
                let headers = resp.headers().clone();
                let body: Value = resp.json().await.unwrap_or(Value::Null);
                if !status.is_success() {
                    return Err(map_status(status, &headers, &body, "installation token"));
                }
                let token = body["token"]
                    .as_str()
                    .ok_or_else(|| {
                        BackendError::Auth("installation token missing from response".into())
                    })?
                    .to_string();
                let ttl = body["expires_at"]
                    .as_str()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|t| (t.timestamp() - chrono::Utc::now().timestamp()).max(0) as u64)
                    .unwrap_or(3000);
                *cached = Some((token.clone(), Instant::now() + Duration::from_secs(ttl)));
                Ok(token)
            }
        }
    }

    // ----- transport ------------------------------------------------------------------

    async fn send(
        &self,
        method: Method,
        url: String,
        body: Option<&Value>,
        etag: Option<&str>,
    ) -> BackendResult<Upstream> {
        let token = self.token().await?;
        let mut req = self
            .http
            .request(method, url)
            .header(header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", API_VERSION)
            .bearer_auth(token);
        if let Some(e) = etag {
            req = req.header(header::IF_NONE_MATCH, e);
        }
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req.send().await.map_err(network_error)?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp.bytes().await.map_err(network_error)?;
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        Ok(Upstream {
            status,
            headers,
            body,
        })
    }

    /// A REST call; idempotent GETs are retried on transient failures.
    async fn rest(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> BackendResult<Upstream> {
        let url = format!("{}{}", self.cfg.api_url, path);
        let retries = if method == Method::GET {
            MAX_GET_RETRIES
        } else {
            0
        };
        let mut attempt = 0;
        loop {
            let res = self.send(method.clone(), url.clone(), body, None).await;
            match res {
                Ok(r) if r.status.is_server_error() && attempt < retries => {}
                Err(BackendError::Unavailable(_)) if attempt < retries => {}
                other => return other,
            }
            attempt += 1;
            tokio::time::sleep(Duration::from_millis(150 * 2u64.pow(attempt))).await;
        }
    }

    /// A GraphQL call. Returns `data`, or the mapped error.
    async fn graphql(&self, query: &str, variables: Value, mutation: bool) -> BackendResult<Value> {
        self.graphql_tolerating(query, variables, mutation, |_| false)
            .await
    }

    /// Like [`Self::graphql`], but errors for which `expected` is true are dropped:
    /// the fields they name are simply null in the data.
    async fn graphql_tolerating(
        &self,
        query: &str,
        variables: Value,
        mutation: bool,
        expected: impl Fn(&Value) -> bool,
    ) -> BackendResult<Value> {
        let payload = json!({ "query": query, "variables": variables });
        // A mutation is retried once on a transport failure: it carries
        // `expectedHeadOid`, so if the first attempt did land, the retry fails with
        // a conflict instead of committing twice.
        let retries = if mutation { 1 } else { MAX_GET_RETRIES };
        let mut attempt = 0;
        let resp = loop {
            let res = self
                .send(
                    Method::POST,
                    self.cfg.graphql_url.clone(),
                    Some(&payload),
                    None,
                )
                .await;
            match res {
                Ok(r) if r.status.is_server_error() && attempt < retries => {}
                Err(BackendError::Unavailable(_)) if attempt < retries => {}
                other => break other?,
            }
            attempt += 1;
            tokio::time::sleep(Duration::from_millis(150 * 2u64.pow(attempt))).await;
        };
        if !resp.status.is_success() {
            return Err(map_status(
                resp.status,
                &resp.headers,
                &resp.body,
                "graphql",
            ));
        }
        if let Some(errors) = resp.body.get("errors").and_then(Value::as_array) {
            let errors: Vec<Value> = errors.iter().filter(|e| !expected(e)).cloned().collect();
            if !errors.is_empty() {
                return Err(map_graphql_errors(&errors));
            }
        }
        Ok(resp.body.get("data").cloned().unwrap_or(Value::Null))
    }

    /// GET with `If-None-Match`, cached per `branch\0path`. `Ok(None)` on 404.
    async fn conditional_get(
        &self,
        cache_key: String,
        path: &str,
        freshness: Freshness,
    ) -> BackendResult<Option<Arc<Value>>> {
        let cached = {
            let mut c = self.conditional.lock().unwrap();
            c.get(&cache_key)
                .map(|e| (e.etag.clone(), e.body.clone(), e.validated_at))
        };
        if let (Some((_, body, at)), Freshness::MaxAge(max)) = (&cached, freshness)
            && at.elapsed() <= max
        {
            return Ok(Some(body.clone()));
        }
        let url = format!("{}{}", self.cfg.api_url, path);
        let mut attempt = 0;
        let resp = loop {
            let res = self
                .send(
                    Method::GET,
                    url.clone(),
                    None,
                    cached.as_ref().map(|c| c.0.as_str()),
                )
                .await;
            match res {
                Ok(r) if r.status.is_server_error() && attempt < MAX_GET_RETRIES => {}
                Err(BackendError::Unavailable(_)) if attempt < MAX_GET_RETRIES => {}
                other => break other?,
            }
            attempt += 1;
            tokio::time::sleep(Duration::from_millis(150 * 2u64.pow(attempt))).await;
        };
        match resp.status {
            StatusCode::NOT_MODIFIED => {
                let (_, body, _) = cached
                    .ok_or_else(|| BackendError::Invalid("304 without a cached body".into()))?;
                if let Some(e) = self.conditional.lock().unwrap().get_mut(&cache_key) {
                    e.validated_at = Instant::now();
                }
                Ok(Some(body))
            }
            StatusCode::NOT_FOUND => {
                self.conditional.lock().unwrap().pop(&cache_key);
                // A missing ref (branch or commit) is a 404 "No commit found for the
                // ref ..."; a missing path is a plain 404.
                if message_of(&resp.body)
                    .to_ascii_lowercase()
                    .contains("no commit found for the ref")
                {
                    return Err(BackendError::NotFound(format!("ref in {path}")));
                }
                Ok(None)
            }
            s if s.is_success() => {
                let body = Arc::new(resp.body);
                if let Some(etag) = resp.headers.get(header::ETAG).and_then(|v| v.to_str().ok()) {
                    self.conditional.lock().unwrap().put(
                        cache_key,
                        Conditional {
                            etag: etag.to_string(),
                            body: body.clone(),
                            validated_at: Instant::now(),
                        },
                    );
                }
                Ok(Some(body))
            }
            s => Err(map_status(s, &resp.headers, &resp.body, path)),
        }
    }

    fn invalidate_branch(&self, branch: &str) {
        let prefix = format!("{branch}\0");
        let mut c = self.conditional.lock().unwrap();
        let stale: Vec<String> = c
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .map(|(k, _)| k.clone())
            .collect();
        for k in stale {
            c.pop(&k);
        }
    }

    fn contents_path(&self, branch: &str, path: &str) -> String {
        format!(
            "{}/contents/{}?ref={}",
            self.repo_path(),
            encode_path(path),
            encode_component(branch)
        )
    }

    async fn tree(&self, sha: &str) -> BackendResult<Arc<Vec<Entry>>> {
        if let Some(t) = self.trees.lock().unwrap().get(sha).cloned() {
            return Ok(t);
        }
        let resp = self
            .rest(
                Method::GET,
                &format!("{}/git/trees/{}", self.repo_path(), sha),
                None,
            )
            .await?;
        if !resp.status.is_success() {
            return Err(map_status(resp.status, &resp.headers, &resp.body, "tree"));
        }
        if resp.body["truncated"].as_bool() == Some(true) {
            return Err(BackendError::DirectoryTooLarge(format!(
                "tree {sha} is truncated: more entries than GitHub's tree API returns (100,000)"
            )));
        }
        let entries: Vec<Entry> = resp.body["tree"]
            .as_array()
            .map(|a| a.iter().filter_map(parse_tree_entry).collect())
            .unwrap_or_default();
        let entries = Arc::new(entries);
        self.trees
            .lock()
            .unwrap()
            .put(sha.to_string(), entries.clone());
        Ok(entries)
    }

    async fn fetch_blob_rest(&self, oid: &str) -> BackendResult<Option<String>> {
        let resp = self
            .rest(
                Method::GET,
                &format!("{}/git/blobs/{}", self.repo_path(), oid),
                None,
            )
            .await?;
        match resp.status {
            StatusCode::NOT_FOUND => Ok(None),
            s if s.is_success() => decode_content(&resp.body).map(Some),
            s => Err(map_status(s, &resp.headers, &resp.body, "blob")),
        }
    }

    /// Walk from a root listing (contents API) down to `dir`. `rev` names the same
    /// root for git: `refs/heads/<branch>` or a commit oid.
    async fn descend(
        &self,
        rev: &str,
        root: &Value,
        dir: &str,
    ) -> BackendResult<Option<Vec<Entry>>> {
        let listed = root.as_array().map_or(&[][..], Vec::as_slice);
        let mut entries: Arc<Vec<Entry>> = if listed.len() >= CONTENTS_LIST_CAP {
            // The contents API silently stops at 1,000 entries: read the whole root
            // tree instead, so no collection past the first thousand goes missing.
            match self.root_tree(rev).await? {
                Some(oid) => self.tree(&oid).await?,
                None => return Ok(None),
            }
        } else {
            Arc::new(listed.iter().filter_map(parse_contents_entry).collect())
        };
        if dir.is_empty() {
            return Ok(Some((*entries).clone()));
        }
        for segment in dir.split('/') {
            let Some(next) = entries
                .iter()
                .find(|e| e.name == segment && e.kind == EntryKind::Dir)
            else {
                return Ok(None);
            };
            entries = self.tree(&next.oid.clone()).await?;
        }
        Ok(Some((*entries).clone()))
    }

    /// The oid of the root tree of `rev`, or `None` if `rev` does not resolve.
    async fn root_tree(&self, rev: &str) -> BackendResult<Option<Oid>> {
        let query = "query($owner: String!, $name: String!, $rev: String!) { repository(owner: $owner, name: $name) { object(expression: $rev) { ... on Commit { tree { oid } } } } }";
        let vars = json!({ "owner": self.cfg.owner, "name": self.cfg.repo, "rev": rev });
        let data = self.graphql(query, vars, false).await?;
        Ok(data["repository"]["object"]["tree"]["oid"]
            .as_str()
            .map(str::to_string))
    }

    fn cache_blob(&self, oid: &str, text: &str) {
        self.blobs
            .lock()
            .unwrap()
            .put(oid.to_string(), Arc::from(text));
    }
}

#[async_trait]
impl Backend for GitHubBackend {
    async fn list_branches(&self, prefix: &str) -> BackendResult<Vec<String>> {
        // `matching-refs` is not paginated: it ignores `per_page`/`page` and returns
        // every match in one response, so it is fetched exactly once.
        let path = format!(
            "{}/git/matching-refs/heads/{}",
            self.repo_path(),
            encode_path(prefix)
        );
        let resp = self.rest(Method::GET, &path, None).await?;
        if !resp.status.is_success() {
            return Err(map_status(
                resp.status,
                &resp.headers,
                &resp.body,
                "matching-refs",
            ));
        }
        let refs = resp.body.as_array().cloned().unwrap_or_default();
        let full_prefix = format!("refs/heads/{prefix}");
        let mut out: Vec<String> = refs
            .iter()
            .filter_map(|r| {
                r["ref"]
                    .as_str()
                    .and_then(|s| s.strip_prefix(&full_prefix))
                    .map(str::to_string)
            })
            .collect();
        out.sort();
        Ok(out)
    }

    async fn create_branch(
        &self,
        branch: &str,
        files: Vec<(String, String)>,
        message: &str,
    ) -> BackendResult<Oid> {
        let repo = self.repo_path();
        // Fail fast without spending three writes if the branch already exists.
        let existing = self
            .rest(
                Method::GET,
                &format!("{repo}/git/ref/heads/{}", encode_path(branch)),
                None,
            )
            .await?;
        if existing.status.is_success() {
            return Err(BackendError::AlreadyExists(branch.to_string()));
        }
        let tree: Vec<Value> = files
            .iter()
            .map(|(path, text)| json!({ "path": path, "mode": "100644", "type": "blob", "content": text }))
            .collect();
        let resp = self
            .rest(
                Method::POST,
                &format!("{repo}/git/trees"),
                Some(&json!({ "tree": tree })),
            )
            .await?;
        if !resp.status.is_success() {
            return Err(map_status(
                resp.status,
                &resp.headers,
                &resp.body,
                "create tree",
            ));
        }
        let tree_sha = resp.body["sha"].as_str().unwrap_or_default().to_string();
        let resp = self
            .rest(
                Method::POST,
                &format!("{repo}/git/commits"),
                Some(&json!({ "message": message, "tree": tree_sha, "parents": [] })),
            )
            .await?;
        if !resp.status.is_success() {
            return Err(map_status(
                resp.status,
                &resp.headers,
                &resp.body,
                "create commit",
            ));
        }
        let commit_sha = resp.body["sha"].as_str().unwrap_or_default().to_string();
        let resp = self
            .rest(
                Method::POST,
                &format!("{repo}/git/refs"),
                Some(&json!({ "ref": format!("refs/heads/{branch}"), "sha": commit_sha })),
            )
            .await?;
        if resp.status == StatusCode::UNPROCESSABLE_ENTITY
            && message_of(&resp.body).contains("already exists")
        {
            return Err(BackendError::AlreadyExists(branch.to_string()));
        }
        if !resp.status.is_success() {
            return Err(map_status(
                resp.status,
                &resp.headers,
                &resp.body,
                "create ref",
            ));
        }
        for (_, text) in &files {
            self.cache_blob(&super::blob_oid(text.as_bytes()), text);
        }
        self.invalidate_branch(branch);
        Ok(commit_sha)
    }

    async fn delete_branch(&self, branch: &str, archive_tag: Option<&str>) -> BackendResult<()> {
        let repo = self.repo_path();
        let resp = self
            .rest(
                Method::GET,
                &format!("{repo}/git/ref/heads/{}", encode_path(branch)),
                None,
            )
            .await?;
        if resp.status == StatusCode::NOT_FOUND {
            return Err(BackendError::NotFound(format!("branch {branch}")));
        }
        if !resp.status.is_success() {
            return Err(map_status(
                resp.status,
                &resp.headers,
                &resp.body,
                "get ref",
            ));
        }
        let head = resp.body["object"]["sha"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if let Some(tag) = archive_tag {
            let resp = self
                .rest(
                    Method::POST,
                    &format!("{repo}/git/refs"),
                    Some(&json!({ "ref": format!("refs/tags/{tag}"), "sha": head })),
                )
                .await?;
            if resp.status == StatusCode::UNPROCESSABLE_ENTITY
                && message_of(&resp.body).contains("already exists")
            {
                return Err(BackendError::AlreadyExists(tag.to_string()));
            }
            if !resp.status.is_success() {
                return Err(map_status(
                    resp.status,
                    &resp.headers,
                    &resp.body,
                    "archive tag",
                ));
            }
        }
        let resp = self
            .rest(
                Method::DELETE,
                &format!("{repo}/git/refs/heads/{}", encode_path(branch)),
                None,
            )
            .await?;
        if !resp.status.is_success() && resp.status != StatusCode::NOT_FOUND {
            return Err(map_status(
                resp.status,
                &resp.headers,
                &resp.body,
                "delete ref",
            ));
        }
        self.invalidate_branch(branch);
        Ok(())
    }

    async fn snapshot(&self, branch: &str, paths: &[String]) -> BackendResult<Snapshot> {
        let mut decl = String::from("$owner: String!, $name: String!, $ref: String!");
        let mut fields = String::new();
        let mut vars = json!({ "owner": self.cfg.owner, "name": self.cfg.repo, "ref": format!("refs/heads/{branch}") });
        for (i, p) in paths.iter().enumerate() {
            decl.push_str(&format!(", $p{i}: String!"));
            fields.push_str(&format!(
                " f{i}: file(path: $p{i}) {{ oid object {{ ... on Blob {{ text isTruncated isBinary }} }} }}"
            ));
            vars[format!("p{i}")] = Value::String(p.clone());
        }
        let query = format!(
            "query({decl}) {{ repository(owner: $owner, name: $name) {{ ref(qualifiedName: $ref) {{ target {{ oid ... on Commit {{{fields} }} }} }} }} }}"
        );
        let data = self
            .graphql_tolerating(&query, vars, false, is_absent_file_error)
            .await?;
        let target = &data["repository"]["ref"]["target"];
        let head = target["oid"]
            .as_str()
            .ok_or_else(|| BackendError::NotFound(format!("branch {branch}")))?
            .to_string();
        let mut files = HashMap::new();
        for (i, p) in paths.iter().enumerate() {
            let f = &target[format!("f{i}")];
            if f.is_null() {
                files.insert(p.clone(), None);
                continue;
            }
            let oid = f["oid"].as_str().unwrap_or_default().to_string();
            let obj = &f["object"];
            let text = match obj["text"].as_str() {
                Some(t) if obj["isTruncated"].as_bool() != Some(true) => t.to_string(),
                _ => self.fetch_blob_rest(&oid).await?.ok_or_else(|| {
                    BackendError::Corrupt(format!("blob {oid} of {p} is missing"))
                })?,
            };
            self.cache_blob(&oid, &text);
            files.insert(p.clone(), Some(Blob { oid, text }));
        }
        Ok(Snapshot { head, files })
    }

    async fn read_file(
        &self,
        branch: &str,
        path: &str,
        freshness: Freshness,
    ) -> BackendResult<Option<Blob>> {
        let key = format!("{branch}\0{path}");
        let Some(body) = self
            .conditional_get(key, &self.contents_path(branch, path), freshness)
            .await?
        else {
            return Ok(None);
        };
        if body.is_array() || body["type"].as_str() != Some("file") {
            return Ok(None); // a directory lives at that path
        }
        let oid = body["sha"].as_str().unwrap_or_default().to_string();
        if let Some(t) = self.blobs.lock().unwrap().get(&oid) {
            return Ok(Some(Blob {
                oid,
                text: t.to_string(),
            }));
        }
        let text = if body["encoding"].as_str() == Some("base64") {
            decode_content(&body)?
        } else {
            // Files over 1 MB come back without content.
            self.fetch_blob_rest(&oid)
                .await?
                .ok_or_else(|| BackendError::Corrupt(format!("blob {oid} missing")))?
        };
        self.cache_blob(&oid, &text);
        Ok(Some(Blob { oid, text }))
    }

    async fn list_dir(
        &self,
        branch: &str,
        dir: &str,
        freshness: Freshness,
    ) -> BackendResult<Option<Vec<Entry>>> {
        // The root listing is small and revalidated with a conditional request;
        // every level below it is reached through immutable, sha-addressed trees.
        let key = format!("{branch}\0/");
        match self
            .conditional_get(key, &self.contents_path(branch, ""), freshness)
            .await?
        {
            Some(root) => {
                self.descend(&format!("refs/heads/{branch}"), &root, dir)
                    .await
            }
            None => Ok(None),
        }
    }

    async fn list_dir_at(&self, commit: &str, dir: &str) -> BackendResult<Option<Vec<Entry>>> {
        // A commit's root listing never changes, so once fetched it is never revalidated.
        let key = format!("{commit}\0/");
        let forever = Freshness::MaxAge(Duration::MAX);
        match self
            .conditional_get(key, &self.contents_path(commit, ""), forever)
            .await?
        {
            Some(root) => self.descend(commit, &root, dir).await,
            None => Ok(None),
        }
    }

    async fn read_blobs(&self, oids: &[Oid]) -> BackendResult<HashMap<Oid, String>> {
        let mut out = HashMap::with_capacity(oids.len());
        let mut missing = Vec::new();
        {
            let mut cache = self.blobs.lock().unwrap();
            for oid in oids {
                match cache.get(oid) {
                    Some(t) => {
                        out.insert(oid.clone(), t.to_string());
                    }
                    None => missing.push(oid.clone()),
                }
            }
        }
        missing.sort();
        missing.dedup();
        for chunk in missing.chunks(BLOBS_PER_QUERY) {
            let mut decl = String::from("$owner: String!, $name: String!");
            let mut fields = String::new();
            let mut vars = json!({ "owner": self.cfg.owner, "name": self.cfg.repo });
            for (i, oid) in chunk.iter().enumerate() {
                decl.push_str(&format!(", $o{i}: GitObjectID!"));
                fields.push_str(&format!(
                    " b{i}: object(oid: $o{i}) {{ ... on Blob {{ text isTruncated }} }}"
                ));
                vars[format!("o{i}")] = Value::String(oid.clone());
            }
            let query =
                format!("query({decl}) {{ repository(owner: $owner, name: $name) {{{fields} }} }}");
            let data = self.graphql(&query, vars, false).await?;
            for (i, oid) in chunk.iter().enumerate() {
                let b = &data["repository"][format!("b{i}")];
                if b.is_null() {
                    continue;
                }
                let text = match b["text"].as_str() {
                    Some(t) if b["isTruncated"].as_bool() != Some(true) => t.to_string(),
                    _ => match self.fetch_blob_rest(oid).await? {
                        Some(t) => t,
                        None => continue,
                    },
                };
                self.cache_blob(oid, &text);
                out.insert(oid.clone(), text);
            }
        }
        Ok(out)
    }

    async fn commit(
        &self,
        branch: &str,
        expected_head: &str,
        changes: &[Change],
        message: &str,
    ) -> BackendResult<Oid> {
        let mut additions = Vec::new();
        let mut deletions = Vec::new();
        for c in changes {
            match c {
                Change::Put { path, text } => {
                    additions.push(json!({ "path": path, "contents": B64.encode(text.as_bytes()) }))
                }
                Change::Delete { path } => deletions.push(json!({ "path": path })),
            }
        }
        let (headline, body) = match message.split_once('\n') {
            Some((h, b)) => (h, b.trim()),
            None => (message, ""),
        };
        let input = json!({
            "branch": {
                "repositoryNameWithOwner": format!("{}/{}", self.cfg.owner, self.cfg.repo),
                "branchName": branch,
            },
            "expectedHeadOid": expected_head,
            "message": { "headline": headline, "body": body },
            "fileChanges": { "additions": additions, "deletions": deletions },
        });
        let query = "mutation($input: CreateCommitOnBranchInput!) { createCommitOnBranch(input: $input) { commit { oid } } }";
        let result = self.graphql(query, json!({ "input": input }), true).await;
        // Whatever happened, cached listings for this branch may now be stale.
        self.invalidate_branch(branch);
        let data = result?;
        let oid = data["createCommitOnBranch"]["commit"]["oid"]
            .as_str()
            .ok_or_else(|| BackendError::Invalid("createCommitOnBranch returned no commit".into()))?
            .to_string();
        for c in changes {
            if let Change::Put { text, .. } = c {
                self.cache_blob(&super::blob_oid(text.as_bytes()), text);
            }
        }
        Ok(oid)
    }

    async fn history(
        &self,
        branch: &str,
        path: &str,
        limit: usize,
    ) -> BackendResult<Vec<CommitInfo>> {
        let p = format!(
            "{}/commits?sha={}&path={}&per_page={}",
            self.repo_path(),
            encode_component(branch),
            encode_component(path),
            limit.clamp(1, 100)
        );
        let resp = self.rest(Method::GET, &p, None).await?;
        if resp.status == StatusCode::NOT_FOUND {
            return Err(BackendError::NotFound(format!("branch {branch}")));
        }
        if !resp.status.is_success() {
            return Err(map_status(
                resp.status,
                &resp.headers,
                &resp.body,
                "commits",
            ));
        }
        Ok(resp
            .body
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|c| CommitInfo {
                        oid: c["sha"].as_str().unwrap_or_default().to_string(),
                        message: c["commit"]["message"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                        timestamp: c["commit"]["committer"]["date"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn status(&self) -> BackendStatus {
        let repository = format!("{}/{}", self.cfg.owner, self.cfg.repo);
        let mut status = BackendStatus {
            kind: "github",
            repository,
            reachable: false,
            rate_limit: None,
            detail: None,
        };
        match self.rest(Method::GET, "/rate_limit", None).await {
            Ok(r) if r.status.is_success() => {
                let core = &r.body["resources"]["core"];
                let gql = &r.body["resources"]["graphql"];
                status.rate_limit = Some(json!({
                    "rest": { "limit": core["limit"], "remaining": core["remaining"], "reset": core["reset"] },
                    "graphql": { "limit": gql["limit"], "remaining": gql["remaining"], "reset": gql["reset"] },
                }));
            }
            Ok(r) => {
                status.detail = Some(format!("rate_limit returned HTTP {}", r.status.as_u16()));
                return status;
            }
            Err(e) => {
                status.detail = Some(e.to_string());
                return status;
            }
        }
        match self.rest(Method::GET, &self.repo_path(), None).await {
            Ok(r) if r.status.is_success() => {
                status.reachable = true;
                let mut notes = Vec::new();
                if r.body["private"].as_bool() != Some(true) {
                    notes.push("WARNING: the data repository is not private");
                }
                if r.body["permissions"]["push"].as_bool() == Some(false) {
                    notes.push("WARNING: the token cannot write to the data repository");
                }
                if !notes.is_empty() {
                    status.detail = Some(notes.join("; "));
                }
            }
            Ok(r) => {
                status.detail = Some(format!("repository returned HTTP {}", r.status.as_u16()));
            }
            Err(e) => status.detail = Some(e.to_string()),
        }
        status
    }
}

// ----- helpers ---------------------------------------------------------------------------

fn app_jwt(app_id: &str, private_key_pem: &str) -> BackendResult<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let claims = json!({ "iat": now - 60, "exp": now + 540, "iss": app_id });
    let key =
        jsonwebtoken::EncodingKey::from_rsa_pem(private_key_pem.replace("\\n", "\n").as_bytes())
            .map_err(|e| BackendError::Auth(format!("invalid GitHub App private key: {e}")))?;
    jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256),
        &claims,
        &key,
    )
    .map_err(|e| BackendError::Auth(format!("could not sign GitHub App JWT: {e}")))
}

fn network_error(e: reqwest::Error) -> BackendError {
    if e.is_timeout() {
        BackendError::Unavailable("request to GitHub timed out".into())
    } else {
        BackendError::Unavailable(format!("could not reach GitHub: {}", e.without_url()))
    }
}

fn message_of(body: &Value) -> String {
    body["message"].as_str().unwrap_or_default().to_string()
}

fn header_secs(headers: &header::HeaderMap, name: &str) -> Option<u64> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// Map a non-success GitHub HTTP response to a backend error.
pub(crate) fn map_status(
    status: StatusCode,
    headers: &header::HeaderMap,
    body: &Value,
    what: &str,
) -> BackendError {
    let msg = message_of(body);
    let exhausted = headers
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        == Some("0");
    // GitHub sends `x-ratelimit-reset` on every response; it only says when to retry
    // once the primary limit is exhausted. A secondary limit without `retry-after`
    // means "wait at least a minute", which the API layer's default covers.
    let retry_after = header_secs(headers, "retry-after")
        .map(Duration::from_secs)
        .or_else(|| {
            if !exhausted {
                return None;
            }
            let reset = header_secs(headers, "x-ratelimit-reset")?;
            let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
            Some(Duration::from_secs(reset.saturating_sub(now).max(1)))
        });
    let lower = msg.to_ascii_lowercase();
    match status.as_u16() {
        401 => BackendError::Auth(format!("{what}: bad or expired credentials")),
        403 | 429 => {
            if status.as_u16() == 429
                || exhausted
                || lower.contains("rate limit")
                || headers.contains_key("retry-after")
            {
                BackendError::RateLimited { retry_after }
            } else {
                BackendError::Auth(format!("{what}: forbidden ({msg})"))
            }
        }
        404 => BackendError::NotFound(format!("{what}: {msg}")),
        409 if lower.contains("empty") => BackendError::Invalid(format!(
            "{what}: the data repository is empty; add an initial commit (e.g. a README)"
        )),
        409 => BackendError::Conflict,
        413 => BackendError::TooLarge(format!("{what}: {msg}")),
        422 if lower.contains("fast forward") => BackendError::Conflict,
        s if s >= 500 => BackendError::Unavailable(format!("{what}: GitHub returned HTTP {s}")),
        s => BackendError::Invalid(format!("{what}: HTTP {s}: {msg}")),
    }
}

/// GitHub answers a snapshot path that does not exist on the commit with a null
/// `fN` field *and* a `NOT_FOUND` error naming it. That is an absent file (a record
/// about to be created), not a failed query.
fn is_absent_file_error(e: &Value) -> bool {
    let alias = e["path"].as_array().and_then(|p| match p.as_slice() {
        [r, f, t, alias] if r == "repository" && f == "ref" && t == "target" => alias.as_str(),
        _ => None,
    });
    e["type"] == "NOT_FOUND"
        && alias
            .and_then(|a| a.strip_prefix('f'))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Two commits that pass GitHub's `expectedHeadOid` check at the same moment race to
/// update the ref; the loser gets `FORBIDDEN` "is at <winner> but expected <head>"
/// instead of `STALE_DATA`. Nothing was written: it is a lost compare-and-swap.
fn is_ref_race(lower: &str) -> bool {
    static RACE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"is at [0-9a-f]{40,64} but expected [0-9a-f]{40,64}").expect("regex")
    });
    RACE.is_match(lower)
}

pub(crate) fn map_graphql_errors(errors: &[Value]) -> BackendError {
    let first = &errors[0];
    let kind = first["type"].as_str().unwrap_or_default();
    let msg = first["message"].as_str().unwrap_or_default().to_string();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("expected branch to point to") || kind == "STALE_DATA" || is_ref_race(&lower)
    {
        return BackendError::Conflict;
    }
    if kind == "RATE_LIMITED" || lower.contains("rate limit") {
        return BackendError::RateLimited { retry_after: None };
    }
    if kind == "NOT_FOUND"
        || lower.contains("does not exist")
        || lower.contains("could not resolve")
    {
        return BackendError::NotFound(msg);
    }
    if kind == "FORBIDDEN" || lower.contains("resource not accessible") {
        return BackendError::Auth(msg);
    }
    if lower.contains("too large") || lower.contains("exceeds") {
        return BackendError::TooLarge(msg);
    }
    BackendError::Invalid(format!("graphql: {msg}"))
}

fn decode_content(body: &Value) -> BackendResult<String> {
    let raw: String = body["content"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let bytes = B64
        .decode(raw)
        .map_err(|e| BackendError::Corrupt(format!("base64: {e}")))?;
    String::from_utf8(bytes).map_err(|_| BackendError::Corrupt("file is not UTF-8".into()))
}

fn parse_contents_entry(v: &Value) -> Option<Entry> {
    let kind = match v["type"].as_str()? {
        "file" => EntryKind::File,
        "dir" => EntryKind::Dir,
        _ => return None,
    };
    Some(Entry {
        name: v["name"].as_str()?.to_string(),
        oid: v["sha"].as_str()?.to_string(),
        kind,
    })
}

fn parse_tree_entry(v: &Value) -> Option<Entry> {
    let kind = match v["type"].as_str()? {
        "blob" => EntryKind::File,
        "tree" => EntryKind::Dir,
        _ => return None,
    };
    Some(Entry {
        name: v["path"].as_str()?.to_string(),
        oid: v["sha"].as_str()?.to_string(),
        kind,
    })
}

const COMPONENT: &percent_encoding_set::AsciiSet = &percent_encoding_set::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// Percent-encode a query value or single path component.
pub(crate) fn encode_component(s: &str) -> String {
    percent_encoding_set::utf8_percent_encode(s, COMPONENT).to_string()
}

/// Percent-encode a slash-separated path, keeping the slashes.
pub(crate) fn encode_path(s: &str) -> String {
    s.split('/')
        .map(encode_component)
        .collect::<Vec<_>>()
        .join("/")
}

/// Minimal percent-encoding (avoids another dependency for two call sites).
mod percent_encoding_set {
    pub struct AsciiSet {
        keep: [bool; 128],
    }
    pub const NON_ALPHANUMERIC: AsciiSet = {
        let mut keep = [false; 128];
        let mut i = 0;
        while i < 128 {
            let c = i as u8;
            keep[i] = c.is_ascii_alphanumeric();
            i += 1;
        }
        AsciiSet { keep }
    };
    impl AsciiSet {
        pub const fn remove(self, byte: u8) -> Self {
            let mut keep = self.keep;
            keep[byte as usize] = true;
            AsciiSet { keep }
        }
    }
    pub struct Encoded(String);
    impl std::fmt::Display for Encoded {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }
    pub fn utf8_percent_encode(s: &str, set: &AsciiSet) -> Encoded {
        let mut out = String::with_capacity(s.len());
        for b in s.bytes() {
            if b < 128 && set.keep[b as usize] {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        Encoded(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_paths() {
        assert_eq!(
            encode_path("apps/my-app/x y.json"),
            "apps/my-app/x%20y.json"
        );
        assert_eq!(encode_component("apps/x"), "apps%2Fx");
    }

    #[test]
    fn maps_rate_limits() {
        let mut h = header::HeaderMap::new();
        h.insert("x-ratelimit-remaining", "0".parse().unwrap());
        h.insert("retry-after", "30".parse().unwrap());
        let e = map_status(
            StatusCode::FORBIDDEN,
            &h,
            &json!({"message": "API rate limit exceeded"}),
            "x",
        );
        assert_eq!(
            e,
            BackendError::RateLimited {
                retry_after: Some(Duration::from_secs(30))
            }
        );
        let e = map_status(
            StatusCode::FORBIDDEN,
            &header::HeaderMap::new(),
            &json!({"message": "You have exceeded a secondary rate limit"}),
            "x",
        );
        assert!(matches!(e, BackendError::RateLimited { .. }));
        let e = map_status(
            StatusCode::FORBIDDEN,
            &header::HeaderMap::new(),
            &json!({"message": "Resource not accessible by personal access token"}),
            "x",
        );
        assert!(matches!(e, BackendError::Auth(_)));
    }

    #[test]
    fn maps_graphql_stale_head_to_conflict() {
        let e = map_graphql_errors(&[json!({
            "type": "UNPROCESSABLE",
            "message": "Expected branch to point to \"abc\" but it did not. Pull and try again."
        })]);
        assert_eq!(e, BackendError::Conflict);
    }

    #[test]
    fn blob_cache_is_byte_bounded() {
        let mut c = BlobCache {
            lru: LruCache::new(NonZeroUsize::new(100).unwrap()),
            bytes: 0,
            max_bytes: 100,
        };
        for i in 0..10 {
            c.put(format!("{i}"), Arc::from("x".repeat(20).as_str()));
        }
        assert!(c.bytes <= 100);
        assert!(c.get("9").is_some());
        assert!(c.get("0").is_none());
    }
}
