//! Behaviour under contention and failure: many writers on one application, writers
//! on different applications, another writer landing mid-transaction, retry
//! exhaustion, commits whose response was lost, and backend failures at every stage.
//!
//! Races are forced, not hoped for. [`Hooked`] wraps the in-memory backend and can
//! hold the next N snapshots until all N writers have taken theirs (so they all race
//! for the same branch head), or run a hook just before a commit reaches the backend
//! (another writer, or our own lost commit, landing in between). Latency on the
//! in-memory backend widens the windows of every later round.
//!
//! A writer loses the compare-and-swap at most once per *other* writer that lands,
//! so `max_commit_attempts >= writers` makes "every writer succeeds" deterministic.

mod common;

use async_trait::async_trait;
use axum::http::StatusCode;
use cairn::backend::memory::{MemoryBackend, Op as BOp};
use cairn::backend::{
    Backend, BackendError, BackendResult, BackendStatus, Blob, Change, CommitInfo, Entry,
    Freshness, Oid, Snapshot, blob_oid,
};
use cairn::config::Config;
use cairn::engine::model::RecordFile;
use common::TestApp;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Barrier;

/// Added to every in-memory backend call in the racing tests.
const LATENCY: Duration = Duration::from_millis(3);
/// A request stuck this long means a deadlock, not a slow machine.
const DEADLINE: Duration = Duration::from_secs(20);

type CommitHook = Box<dyn FnOnce(&MemoryBackend, &str, &[Change]) + Send>;

/// The in-memory backend plus deterministic control over races.
struct Hooked {
    inner: Arc<MemoryBackend>,
    /// Snapshots still to hold, and the barrier they wait at.
    gate: Mutex<Option<(usize, Arc<Barrier>)>>,
    /// Hooks run (one per commit, in order) just before a commit reaches the backend.
    before_commit: Mutex<VecDeque<CommitHook>>,
}

impl Hooked {
    fn new(inner: Arc<MemoryBackend>) -> Self {
        Self {
            inner,
            gate: Mutex::new(None),
            before_commit: Mutex::new(VecDeque::new()),
        }
    }

    /// Hold each of the next `n` snapshots, once read, until all `n` have been taken:
    /// the `n` writers then all commit against the same head.
    fn hold_snapshots(&self, n: usize) {
        *self.gate.lock().unwrap() = Some((n, Arc::new(Barrier::new(n))));
    }

    /// Run `hook` just before the next commit reaches the backend.
    fn before_next_commit(
        &self,
        hook: impl FnOnce(&MemoryBackend, &str, &[Change]) + Send + 'static,
    ) {
        self.before_commit.lock().unwrap().push_back(Box::new(hook));
    }
}

#[async_trait]
impl Backend for Hooked {
    async fn list_branches(&self, prefix: &str) -> BackendResult<Vec<String>> {
        self.inner.list_branches(prefix).await
    }

    async fn create_branch(
        &self,
        branch: &str,
        files: Vec<(String, String)>,
        message: &str,
    ) -> BackendResult<Oid> {
        self.inner.create_branch(branch, files, message).await
    }

    async fn delete_branch(&self, branch: &str, archive_tag: Option<&str>) -> BackendResult<()> {
        self.inner.delete_branch(branch, archive_tag).await
    }

    async fn snapshot(&self, branch: &str, paths: &[String]) -> BackendResult<Snapshot> {
        let snap = self.inner.snapshot(branch, paths).await;
        let barrier = match self.gate.lock().unwrap().as_mut() {
            Some((left, barrier)) if *left > 0 => {
                *left -= 1;
                Some(barrier.clone())
            }
            _ => None,
        };
        if let Some(b) = barrier {
            b.wait().await;
        }
        snap
    }

    async fn read_file(
        &self,
        branch: &str,
        path: &str,
        freshness: Freshness,
    ) -> BackendResult<Option<Blob>> {
        self.inner.read_file(branch, path, freshness).await
    }

    async fn list_dir(
        &self,
        branch: &str,
        dir: &str,
        freshness: Freshness,
    ) -> BackendResult<Option<Vec<Entry>>> {
        self.inner.list_dir(branch, dir, freshness).await
    }

    async fn list_dir_at(&self, commit: &str, dir: &str) -> BackendResult<Option<Vec<Entry>>> {
        self.inner.list_dir_at(commit, dir).await
    }

    async fn read_blobs(&self, oids: &[Oid]) -> BackendResult<HashMap<Oid, String>> {
        self.inner.read_blobs(oids).await
    }

    async fn commit(
        &self,
        branch: &str,
        expected_head: &str,
        changes: &[Change],
        message: &str,
    ) -> BackendResult<Oid> {
        let hook = self.before_commit.lock().unwrap().pop_front();
        if let Some(hook) = hook {
            hook(&self.inner, branch, changes);
        }
        self.inner
            .commit(branch, expected_head, changes, message)
            .await
    }

    async fn history(
        &self,
        branch: &str,
        path: &str,
        limit: usize,
    ) -> BackendResult<Vec<CommitInfo>> {
        self.inner.history(branch, path, limit).await
    }

    async fn status(&self) -> BackendStatus {
        self.inner.status().await
    }
}

/// A router over a [`Hooked`] in-memory backend, allowing `attempts` compare-and-swap tries.
fn harness(attempts: u32) -> (Arc<TestApp>, Arc<Hooked>) {
    let mut cfg = Config::for_tests();
    cfg.limits.max_commit_attempts = attempts;
    let memory = Arc::new(MemoryBackend::new());
    let hooked = Arc::new(Hooked::new(memory.clone()));
    let t = TestApp::with_backend(cfg, memory, hooked.clone());
    (Arc::new(t), hooked)
}

/// Start `n` tasks at the same instant on the multi-threaded runtime; results in order.
async fn all_at_once<T, F, Fut>(n: usize, make: F) -> Vec<T>
where
    T: Send + 'static,
    F: Fn(usize) -> Fut,
    Fut: Future<Output = T> + Send + 'static,
{
    let start = Arc::new(Barrier::new(n));
    let tasks: Vec<_> = (0..n)
        .map(|i| {
            let work = make(i);
            let start = start.clone();
            tokio::spawn(async move {
                start.wait().await;
                work.await
            })
        })
        .collect();
    let mut out = Vec::with_capacity(n);
    for task in tasks {
        let done = tokio::time::timeout(DEADLINE, task)
            .await
            .expect("a request never finished");
        out.push(done.expect("a request panicked"));
    }
    out
}

/// The stored record at `path` on the application's branch, read around the API.
fn stored(t: &TestApp, app: &str, path: &str) -> Option<RecordFile> {
    t.backend
        .raw_file(&format!("apps/{app}"), path)
        .map(|text| RecordFile::parse(&text).expect("a readable record"))
}

/// The bytes another writer stores when it merges `fields` into the record `text`.
fn edited(text: &str, fields: Value) -> String {
    let mut rec = RecordFile::parse(text).expect("a readable record");
    for (k, v) in fields.as_object().expect("an object") {
        rec.data.insert(k.clone(), v.clone());
    }
    rec.version += 1;
    rec.updated_at = "2026-06-01T12:00:00.000Z".into();
    rec.to_text()
}

/// The bytes another writer stores when it creates `id` with `data`.
fn created_elsewhere(id: &str, data: Value) -> String {
    RecordFile {
        write_id: None,
        id: id.into(),
        version: 1,
        created_at: "2026-06-01T12:00:00.000Z".into(),
        updated_at: "2026-06-01T12:00:00.000Z".into(),
        data: data.as_object().expect("an object").clone(),
    }
    .to_text()
}

/// Another writer merges `fields` into `path` on the branch right now.
fn edit_elsewhere(mem: &MemoryBackend, branch: &str, path: &str, fields: Value) {
    let text = mem.raw_file(branch, path).expect("the record exists");
    mem.external_commit(
        branch,
        &[Change::Put {
            path: path.into(),
            text: edited(&text, fields),
        }],
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_creates_in_one_app_all_land_exactly_once() {
    const N: usize = 16;
    let (t, hooked) = harness(N as u32);
    let key = t.create_app("shop").await;
    t.backend.set_latency(Some(LATENCY));
    t.backend.reset_calls();
    hooked.hold_snapshots(N);

    let rs = all_at_once(N, |i| {
        let (t, key) = (t.clone(), key.clone());
        async move { t.post("/v1/shop/items", &key, json!({ "n": i })).await }
    })
    .await;

    let mut ids = HashSet::new();
    for (i, r) in rs.iter().enumerate() {
        assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
        assert_eq!(r.body["data"]["data"]["n"], i);
        assert_eq!(r.body["data"]["version"], 1);
        ids.insert(r.body["data"]["id"].as_str().unwrap().to_string());
    }
    assert_eq!(ids.len(), N, "every create got its own id");

    // Every acknowledged record is stored exactly as acknowledged, and nothing else is.
    let files = t.backend.raw_files("apps/shop");
    let records = files.keys().filter(|p| p.starts_with("items/")).count();
    assert_eq!(records, N, "no lost and no phantom records");
    for r in &rs {
        let id = r.body["data"]["id"].as_str().unwrap();
        let text = &files[&format!("items/{id}.json")];
        assert_eq!(r.body["data"]["etag"], blob_oid(text.as_bytes()));
        let rec = RecordFile::parse(text).unwrap();
        assert_eq!(Value::Object(rec.data), r.body["data"]["data"]);
    }

    // One commit per acknowledged write. All N raced for the same head first, so at
    // least N - 1 of them lost once and replayed from a fresh snapshot.
    assert_eq!(t.backend.commit_count("apps/shop"), 1 + N);
    let attempts = t.backend.calls(BOp::Commit);
    assert!(
        attempts >= (2 * N - 1) as u64,
        "only {attempts} commit attempts"
    );
    assert_eq!(
        t.backend.calls(BOp::Snapshot),
        attempts,
        "every attempt is one snapshot and one commit"
    );

    let r = t.get("/v1/shop/items?limit=100", &key).await;
    assert_eq!(r.body["meta"]["total"], N);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_patches_of_disjoint_fields_lose_no_update() {
    const N: usize = 16;
    let (t, hooked) = harness(N as u32);
    let key = t.create_app("shop").await;
    let r = t
        .put("/v1/shop/docs/shared", &key, json!({ "title": "shared" }))
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    t.backend.set_latency(Some(LATENCY));
    hooked.hold_snapshots(N);

    let rs = all_at_once(N, |i| {
        let (t, key) = (t.clone(), key.clone());
        async move {
            t.patch(
                "/v1/shop/docs/shared",
                &key,
                json!({ (format!("f{i}")): i }),
            )
            .await
        }
    })
    .await;

    for (i, r) in rs.iter().enumerate() {
        assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
        assert_eq!(r.body["data"]["data"][format!("f{i}")], i, "own field");
    }
    let rec = stored(&t, "shop", "docs/shared.json").unwrap();
    assert_eq!(rec.data["title"], "shared");
    for i in 0..N {
        assert_eq!(rec.data[&format!("f{i}")], i, "field f{i} was lost");
    }
    assert_eq!(rec.data.len(), N + 1);
    assert_eq!(rec.version, 1 + N as u64);
    assert_eq!(t.backend.commit_count("apps/shop"), 2 + N);
    // Each acknowledged patch is its own version: no two writers were told they
    // produced the same one.
    let versions: BTreeSet<u64> = rs
        .iter()
        .map(|r| r.body["data"]["version"].as_u64().unwrap())
        .collect();
    assert_eq!(versions, (2..=1 + N as u64).collect());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn same_if_match_etag_lets_exactly_one_writer_through() {
    const N: usize = 12;
    let (t, hooked) = harness(N as u32);
    let key = t.create_app("shop").await;
    let etag = t
        .put("/v1/shop/c/x", &key, json!({ "v": 0 }))
        .await
        .header("etag")
        .unwrap();
    t.backend.set_latency(Some(LATENCY));
    t.backend.reset_calls();
    hooked.hold_snapshots(N);

    let rs = all_at_once(N, |i| {
        let (t, key, etag) = (t.clone(), key.clone(), etag.clone());
        async move {
            t.req(
                "PUT",
                "/v1/shop/c/x",
                Some(&key),
                Some(json!({ "v": i + 1 })),
                &[("if-match", &etag)],
            )
            .await
        }
    })
    .await;

    let winners: Vec<usize> = (0..N).filter(|&i| rs[i].status == StatusCode::OK).collect();
    assert_eq!(winners.len(), 1, "exactly one writer may win: {winners:?}");
    let winner = winners[0];
    for (i, r) in rs.iter().enumerate().filter(|(i, _)| *i != winner) {
        assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "writer {i}");
        assert_eq!(r.code(), "precondition_failed");
    }
    let rec = stored(&t, "shop", "c/x.json").unwrap();
    assert_eq!(rec.data["v"], winner + 1);
    assert_eq!(rec.version, 2);
    assert_eq!(t.backend.commit_count("apps/shop"), 3);
    // All N committed against the same head; each loser then replayed, found the
    // winner's version and failed its precondition without committing again.
    assert_eq!(t.backend.calls(BOp::Commit), N as u64);
    assert_eq!(t.backend.calls(BOp::Snapshot), (2 * N - 1) as u64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn read_then_if_match_put_counter_counts_every_increment_once() {
    const N: usize = 12;
    let (t, hooked) = harness(N as u32);
    let key = t.create_app("shop").await;
    t.put("/v1/shop/counters/hits", &key, json!({ "n": 0 }))
        .await;
    let commits = t.backend.commit_count("apps/shop");
    t.backend.set_latency(Some(LATENCY));
    // Every client reads version 1 before anyone can commit.
    hooked.hold_snapshots(N);

    let refusals = all_at_once(N, |_| {
        let (t, key) = (t.clone(), key.clone());
        async move {
            let mut refused = 0usize;
            loop {
                let cur = t.get("/v1/shop/counters/hits", &key).await;
                assert_eq!(cur.status, StatusCode::OK, "{:?}", cur.body);
                let n = cur.body["data"]["data"]["n"].as_u64().unwrap();
                let etag = cur.header("etag").unwrap();
                let r = t
                    .req(
                        "PUT",
                        "/v1/shop/counters/hits",
                        Some(&key),
                        Some(json!({ "n": n + 1 })),
                        &[("if-match", &etag)],
                    )
                    .await;
                match r.status {
                    StatusCode::OK => return refused,
                    StatusCode::PRECONDITION_FAILED => refused += 1,
                    s => panic!("unexpected {s}: {:?}", r.body),
                }
                assert!(refused < 10 * N, "no progress");
            }
        }
    })
    .await;

    let rec = stored(&t, "shop", "counters/hits.json").unwrap();
    assert_eq!(rec.data["n"], N, "an increment was lost or doubled");
    assert_eq!(rec.version, 1 + N as u64);
    assert_eq!(t.backend.commit_count("apps/shop"), commits + N);
    let refused: usize = refusals.iter().sum();
    assert!(
        refused >= N - 1,
        "the first round alone refuses N - 1: {refused}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn writers_in_different_apps_never_contend() {
    const APPS: usize = 8;
    const WRITES: usize = 4;
    let (t, hooked) = harness(APPS as u32);
    let mut keys = Vec::new();
    for a in 0..APPS {
        keys.push(t.create_app(&format!("app{a}")).await);
    }
    let keys = Arc::new(keys);
    t.backend.set_latency(Some(LATENCY));
    t.backend.reset_calls();
    // Each application's first write snapshots at the same moment as all the others.
    hooked.hold_snapshots(APPS);

    let statuses = all_at_once(APPS, |a| {
        let (t, keys) = (t.clone(), keys.clone());
        async move {
            let mut out = Vec::new();
            for w in 0..WRITES {
                let uri = format!("/v1/app{a}/c/r{w}");
                out.push(t.put(&uri, &keys[a], json!({ "w": w })).await.status);
            }
            out
        }
    })
    .await;

    assert!(
        statuses.iter().flatten().all(|s| *s == StatusCode::CREATED),
        "{statuses:?}"
    );
    // Each application is its own branch: not a single compare-and-swap was lost.
    let writes = (APPS * WRITES) as u64;
    assert_eq!(t.backend.calls(BOp::Snapshot), writes);
    assert_eq!(t.backend.calls(BOp::Commit), writes);
    for a in 0..APPS {
        assert_eq!(t.backend.commit_count(&format!("apps/app{a}")), 1 + WRITES);
    }

    // Control: the same burst inside one application does contend.
    t.backend.reset_calls();
    hooked.hold_snapshots(APPS);
    let rs = all_at_once(APPS, |i| {
        let (t, keys) = (t.clone(), keys.clone());
        async move {
            t.put(&format!("/v1/app0/d/r{i}"), &keys[0], json!({}))
                .await
        }
    })
    .await;
    assert!(rs.iter().all(|r| r.status == StatusCode::CREATED));
    assert!(t.backend.calls(BOp::Commit) >= (2 * APPS - 1) as u64);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn another_writer_landing_mid_transaction_forces_a_replay_on_fresh_data() {
    let (t, hooked) = harness(6);
    let key = t.create_app("shop").await;
    t.put("/v1/shop/c/x", &key, json!({ "a": 1 })).await;

    // PATCH: the other writer's field survives; ours is merged on top of it.
    t.backend.reset_calls();
    hooked.before_next_commit(|mem, branch, _| {
        edit_elsewhere(mem, branch, "c/x.json", json!({ "c": 3 }))
    });
    let r = t.patch("/v1/shop/c/x", &key, json!({ "b": 2 })).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["data"], json!({ "a": 1, "c": 3, "b": 2 }));
    assert_eq!(r.body["data"]["version"], 3);
    assert_eq!(t.backend.calls(BOp::Snapshot), 2, "one replay");
    assert_eq!(t.backend.calls(BOp::Commit), 2);
    let text = t.backend.raw_file("apps/shop", "c/x.json").unwrap();
    assert_eq!(r.body["data"]["etag"], blob_oid(text.as_bytes()));
    let h = t.get("/v1/shop/c/x/_history", &key).await;
    let messages: Vec<&str> = h.body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["message"].as_str().unwrap())
        .collect();
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert!(messages[0].starts_with("cairn(shop): patch c/x"));
    assert_eq!(messages[1], "external edit");

    // A conditional write is re-checked against the newer version, and refused.
    let etag = r.header("etag").unwrap();
    t.backend.reset_calls();
    hooked.before_next_commit(|mem, branch, _| {
        edit_elsewhere(mem, branch, "c/x.json", json!({ "c": 4 }))
    });
    let r = t
        .req(
            "PUT",
            "/v1/shop/c/x",
            Some(&key),
            Some(json!({ "replaced": true })),
            &[("if-match", &etag)],
        )
        .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "{:?}", r.body);
    let rec = stored(&t, "shop", "c/x.json").unwrap();
    assert_eq!(rec.data["c"], 4);
    assert!(!rec.data.contains_key("replaced"));
    assert_eq!(t.backend.calls(BOp::Commit), 1, "refused before committing");

    // A create replays cleanly over an unrelated write.
    hooked.before_next_commit(|mem, branch, _| {
        mem.external_commit(
            branch,
            &[Change::Put {
                path: "c/other.json".into(),
                text: created_elsewhere("other", json!({ "by": "someone else" })),
            }],
        )
    });
    let r = t.post("/v1/shop/c", &key, json!({ "new": true })).await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let id = r.body["data"]["id"].as_str().unwrap();
    assert!(stored(&t, "shop", &format!("c/{id}.json")).is_some());
    assert!(stored(&t, "shop", "c/other.json").is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn exhausted_retries_answer_503_write_contention_and_write_nothing() {
    const ATTEMPTS: u32 = 3;
    let (t, _) = harness(ATTEMPTS);
    let key = t.create_app("shop").await;
    t.put("/v1/shop/c/x", &key, json!({ "v": 1 })).await;
    let files = t.backend.raw_files("apps/shop");
    let commits = t.backend.commit_count("apps/shop");

    let writes = [
        ("PUT", "/v1/shop/c/x", Some(json!({ "v": 2 }))),
        ("PATCH", "/v1/shop/c/x", Some(json!({ "w": 1 }))),
        ("DELETE", "/v1/shop/c/x", None),
        ("POST", "/v1/shop/c", Some(json!({ "v": 3 }))),
        (
            "POST",
            "/v1/shop/_batch",
            Some(json!({ "operations": [
                { "op": "create", "collection": "c", "id": "y", "data": {} },
                { "op": "patch", "collection": "c", "id": "x", "data": { "v": 4 } },
            ]})),
        ),
        (
            "POST",
            "/v1/shop/_keys",
            Some(json!({ "name": "late", "permissions": ["read"] })),
        ),
    ];
    for (method, uri, body) in writes {
        t.backend.reset_calls();
        for _ in 0..ATTEMPTS {
            t.backend.inject_fault(BOp::Commit, BackendError::Conflict);
        }
        let r = t.req(method, uri, Some(&key), body, &[]).await;
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{method} {uri}: {:?}",
            r.body
        );
        assert_eq!(r.code(), "write_contention", "{method} {uri}");
        assert_eq!(r.header("retry-after").as_deref(), Some("1"));
        // Record writes take one last look for a commit that landed unseen.
        let final_look = u64::from(!uri.ends_with("/_keys"));
        assert_eq!(
            t.backend.calls(BOp::Snapshot),
            ATTEMPTS as u64 + final_look,
            "{method} {uri}"
        );
        assert_eq!(t.backend.calls(BOp::Commit), ATTEMPTS as u64);
        assert_eq!(t.backend.raw_files("apps/shop"), files, "{method} {uri}");
        assert_eq!(t.backend.commit_count("apps/shop"), commits);
    }

    // One conflict fewer than the budget: the last attempt lands.
    t.backend.reset_calls();
    for _ in 0..ATTEMPTS - 1 {
        t.backend.inject_fault(BOp::Commit, BackendError::Conflict);
    }
    let r = t.put("/v1/shop/c/x", &key, json!({ "v": 2 })).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(t.backend.calls(BOp::Commit), ATTEMPTS as u64);
    assert_eq!(t.backend.commit_count("apps/shop"), commits + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_commit_that_landed_but_reported_a_conflict_is_reported_as_success() {
    let (t, hooked) = harness(6);
    let key = t.create_app("shop").await;
    // The commit lands, but its response is lost: the backend retries, sees the head
    // it just moved, and reports a conflict. The engine replays from a fresh snapshot.
    let lose_next_response =
        || hooked.before_next_commit(|mem, branch, changes| mem.external_commit(branch, changes));

    // POST: the replay finds its own record, byte for byte.
    let commits = t.backend.commit_count("apps/shop");
    t.backend.reset_calls();
    lose_next_response();
    let r = t
        .post("/v1/shop/notes", &key, json!({ "text": "hello" }))
        .await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "not a false 409: {:?}",
        r.body
    );
    let id = r.body["data"]["id"].as_str().unwrap().to_string();
    let text = t
        .backend
        .raw_file("apps/shop", &format!("notes/{id}.json"))
        .unwrap();
    assert_eq!(r.body["data"]["etag"], blob_oid(text.as_bytes()));
    assert_eq!(r.body["data"]["version"], 1);
    assert_eq!(
        t.backend.commit_count("apps/shop"),
        commits + 1,
        "landed once"
    );
    assert_eq!(t.backend.calls(BOp::Snapshot), 2);
    assert_eq!(t.backend.calls(BOp::Commit), 1, "nothing left to commit");

    // A batch of creates with chosen ids.
    lose_next_response();
    let r = t
        .post(
            "/v1/shop/_batch",
            &key,
            json!({ "operations": [
                { "op": "create", "collection": "notes", "id": "a", "data": { "n": 1 } },
                { "op": "create", "collection": "notes", "id": "b", "data": { "n": 2 } },
            ]}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["results"][0]["status"], 201);
    assert_eq!(r.body["data"]["results"][1]["status"], 201);
    assert_eq!(t.backend.commit_count("apps/shop"), commits + 2);

    // PATCH: a merge patch re-applied to its own result changes nothing.
    lose_next_response();
    let r = t
        .patch(
            &format!("/v1/shop/notes/{id}"),
            &key,
            json!({ "done": true }),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["version"], 2, "applied once");
    assert_eq!(
        r.body["data"]["data"],
        json!({ "text": "hello", "done": true })
    );
    assert_eq!(t.backend.commit_count("apps/shop"), commits + 3);

    // Control: different bytes under the id are someone else's record, a real conflict.
    hooked.before_next_commit(|mem, branch, _| {
        mem.external_commit(
            branch,
            &[Change::Put {
                path: "notes/taken.json".into(),
                text: created_elsewhere("taken", json!({ "by": "someone else" })),
            }],
        )
    });
    let r = t
        .post(
            "/v1/shop/_batch",
            &key,
            json!({ "operations": [
                { "op": "create", "collection": "notes", "id": "taken", "data": { "by": "us" } },
            ]}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{:?}", r.body);
    assert_eq!(r.code(), "record_exists");
    assert_eq!(
        stored(&t, "shop", "notes/taken.json").unwrap().data["by"],
        "someone else"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn backend_failures_at_every_stage_map_to_documented_errors_and_change_nothing() {
    let t = TestApp::new();
    let admin = t.admin.clone();
    t.create_app("shop").await;
    t.put("/v1/shop/c/x", &admin, json!({ "v": 1 })).await;
    let files = t.backend.raw_files("apps/shop");
    let commits = t.backend.commit_count("apps/shop");

    // The admin token skips the key lookup, so each request reaches exactly one
    // backend call of the faulty kind.
    let stages = [
        (BOp::ReadFile, "GET", "/v1/shop/c/x", None),
        (BOp::ListDir, "GET", "/v1/shop/c", None),
        (BOp::ReadBlobs, "GET", "/v1/shop/c", None),
        (
            BOp::Snapshot,
            "PUT",
            "/v1/shop/c/x",
            Some(json!({ "v": 2 })),
        ),
        (BOp::Commit, "PUT", "/v1/shop/c/x", Some(json!({ "v": 2 }))),
    ];
    let detail = "ghp_0123456789 https://api.github.com/repos/acme/data";
    let failures = [
        (
            BackendError::Unavailable(detail.into()),
            503,
            "upstream_unavailable",
            Some("2"),
        ),
        (
            BackendError::RateLimited {
                retry_after: Some(Duration::from_secs(7)),
            },
            503,
            "upstream_rate_limited",
            Some("7"),
        ),
        (
            BackendError::RateLimited { retry_after: None },
            503,
            "upstream_rate_limited",
            Some("60"),
        ),
        (
            BackendError::Auth(detail.into()),
            502,
            "upstream_auth_failed",
            None,
        ),
        (
            BackendError::Invalid(detail.into()),
            502,
            "upstream_error",
            None,
        ),
        (
            BackendError::Corrupt(detail.into()),
            500,
            "internal_error",
            None,
        ),
    ];
    for (op, method, uri, body) in &stages {
        for (err, status, code, retry_after) in &failures {
            t.backend.reset_calls();
            t.backend.inject_fault(*op, err.clone());
            let r = t.req(method, uri, Some(&admin), body.clone(), &[]).await;
            let what = format!("{err:?} at {op:?}");
            assert_eq!(r.status.as_u16(), *status, "{what}: {:?}", r.body);
            assert_eq!(r.code(), *code, "{what}");
            assert_eq!(r.header("retry-after").as_deref(), *retry_after, "{what}");
            let text = r.body.to_string();
            assert!(
                !text.contains("ghp_") && !text.contains("github.com"),
                "{what} leaked upstream detail: {text}"
            );
            assert_eq!(t.backend.calls(*op), 1, "{what}: the fault was consumed");
            assert_eq!(t.backend.raw_files("apps/shop"), files, "{what}");
            assert_eq!(t.backend.commit_count("apps/shop"), commits, "{what}");
        }
    }

    // The branch disappearing under a request (the application was deleted).
    let gone = [
        (BOp::ReadFile, "GET", "/v1/shop/c/x", None, "app_not_found"),
        (BOp::ListDir, "GET", "/v1/shop/c", None, "app_not_found"),
        (BOp::ReadBlobs, "GET", "/v1/shop/c", None, "not_found"),
        (
            BOp::Snapshot,
            "PUT",
            "/v1/shop/c/x",
            Some(json!({ "v": 2 })),
            "app_not_found",
        ),
        (
            BOp::Commit,
            "PUT",
            "/v1/shop/c/x",
            Some(json!({ "v": 2 })),
            "app_not_found",
        ),
    ];
    for (op, method, uri, body, code) in gone {
        t.backend
            .inject_fault(op, BackendError::NotFound("branch apps/shop".into()));
        let r = t.req(method, uri, Some(&admin), body, &[]).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{op:?}: {:?}", r.body);
        assert_eq!(r.code(), code, "{op:?}");
        assert_eq!(t.backend.raw_files("apps/shop"), files);
    }

    // Too large for the backend.
    t.backend
        .inject_fault(BOp::Commit, BackendError::TooLarge("blob too large".into()));
    let r = t.put("/v1/shop/c/x", &admin, json!({ "v": 2 })).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.code(), "payload_too_large");
    assert_eq!(t.backend.raw_files("apps/shop"), files);
    assert_eq!(t.backend.commit_count("apps/shop"), commits);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn batch_under_contention_is_all_or_nothing() {
    const N: usize = 8;
    let (t, hooked) = harness(N as u32);
    let key = t.create_app("bank").await;
    t.put("/v1/bank/accounts/a", &key, json!({ "balance": 100 }))
        .await;
    t.put("/v1/bank/accounts/b", &key, json!({ "balance": 0 }))
        .await;
    let etag_a = t.get("/v1/bank/accounts/a", &key).await.header("etag");

    // Another writer changes `a` between the batch's snapshot and its commit: the
    // replay fails op 1's precondition, and op 0 (a create) and op 2 vanish with it.
    t.backend.reset_calls();
    hooked.before_next_commit(|mem, branch, _| {
        edit_elsewhere(mem, branch, "accounts/a.json", json!({ "balance": 90 }))
    });
    let r = t
        .post(
            "/v1/bank/_batch",
            &key,
            json!({ "operations": [
                { "op": "create", "collection": "ledger", "id": "t1", "data": { "amount": 50 } },
                { "op": "patch", "collection": "accounts", "id": "a", "data": { "balance": 50 }, "ifMatch": etag_a },
                { "op": "patch", "collection": "accounts", "id": "b", "data": { "balance": 50 } },
            ]}),
        )
        .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "{:?}", r.body);
    assert_eq!(r.body["error"]["details"]["operation"], 1);
    assert!(stored(&t, "bank", "ledger/t1.json").is_none());
    assert_eq!(
        stored(&t, "bank", "accounts/a.json").unwrap().data["balance"],
        90
    );
    assert_eq!(
        stored(&t, "bank", "accounts/b.json").unwrap().data["balance"],
        0
    );
    assert_eq!(t.backend.calls(BOp::Commit), 1);

    // N transfers built on the same reads race for the same head: one lands whole,
    // every other one is refused whole.
    let a = t.get("/v1/bank/accounts/a", &key).await;
    let b = t.get("/v1/bank/accounts/b", &key).await;
    let (etag_a, etag_b) = (a.header("etag").unwrap(), b.header("etag").unwrap());
    let commits = t.backend.commit_count("apps/bank");
    t.backend.set_latency(Some(LATENCY));
    hooked.hold_snapshots(N);
    let rs = all_at_once(N, |i| {
        let (t, key) = (t.clone(), key.clone());
        let (etag_a, etag_b) = (etag_a.clone(), etag_b.clone());
        async move {
            t.post(
                "/v1/bank/_batch",
                &key,
                json!({ "operations": [
                    { "op": "create", "collection": "ledger", "id": format!("tx-{i}"), "data": { "amount": 10 } },
                    { "op": "patch", "collection": "accounts", "id": "a", "data": { "balance": 80 }, "ifMatch": etag_a },
                    { "op": "patch", "collection": "accounts", "id": "b", "data": { "balance": 10 }, "ifMatch": etag_b },
                ]}),
            )
            .await
        }
    })
    .await;
    let winners: Vec<usize> = (0..N).filter(|&i| rs[i].status == StatusCode::OK).collect();
    assert_eq!(winners.len(), 1, "{winners:?}");
    for (i, r) in rs.iter().enumerate().filter(|(i, _)| *i != winners[0]) {
        assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "batch {i}");
        assert_eq!(r.body["error"]["details"]["operation"], 1);
    }
    let ledger: Vec<String> = t
        .backend
        .raw_files("apps/bank")
        .into_keys()
        .filter(|p| p.starts_with("ledger/"))
        .collect();
    assert_eq!(ledger, vec![format!("ledger/tx-{}.json", winners[0])]);
    assert_eq!(
        stored(&t, "bank", "accounts/a.json").unwrap().data["balance"],
        80
    );
    assert_eq!(
        stored(&t, "bank", "accounts/b.json").unwrap().data["balance"],
        10
    );
    assert_eq!(t.backend.commit_count("apps/bank"), commits + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_transfers_conserve_the_total() {
    const N: usize = 10;
    let (t, hooked) = harness(N as u32);
    let key = t.create_app("bank").await;
    t.put("/v1/bank/accounts/a", &key, json!({ "balance": 100 }))
        .await;
    t.put("/v1/bank/accounts/b", &key, json!({ "balance": 0 }))
        .await;
    let commits = t.backend.commit_count("apps/bank");
    t.backend.set_latency(Some(LATENCY));
    hooked.hold_snapshots(N);

    // Each client moves 5 from a to b in one batch, re-reading and retrying on 412.
    let refusals = all_at_once(N, |i| {
        let (t, key) = (t.clone(), key.clone());
        async move {
            let mut refused = 0usize;
            loop {
                let a = t.get("/v1/bank/accounts/a", &key).await;
                let b = t.get("/v1/bank/accounts/b", &key).await;
                let balance =
                    |r: &common::Resp| r.body["data"]["data"]["balance"].as_i64().unwrap();
                let r = t
                    .post(
                        "/v1/bank/_batch",
                        &key,
                        json!({ "operations": [
                            { "op": "patch", "collection": "accounts", "id": "a",
                              "data": { "balance": balance(&a) - 5 }, "ifMatch": a.header("etag") },
                            { "op": "patch", "collection": "accounts", "id": "b",
                              "data": { "balance": balance(&b) + 5 }, "ifMatch": b.header("etag") },
                            { "op": "create", "collection": "ledger", "id": format!("tx-{i}"),
                              "data": { "from": "a", "to": "b", "amount": 5 } },
                        ]}),
                    )
                    .await;
                match r.status {
                    StatusCode::OK => return refused,
                    StatusCode::PRECONDITION_FAILED => refused += 1,
                    s => panic!("unexpected {s}: {:?}", r.body),
                }
                assert!(refused < 10 * N, "no progress");
            }
        }
    })
    .await;

    let a = stored(&t, "bank", "accounts/a.json").unwrap();
    let b = stored(&t, "bank", "accounts/b.json").unwrap();
    assert_eq!(a.data["balance"], 100 - 5 * N as i64);
    assert_eq!(b.data["balance"], 5 * N as i64);
    let ledger = t
        .backend
        .raw_files("apps/bank")
        .into_keys()
        .filter(|p| p.starts_with("ledger/"))
        .count();
    assert_eq!(ledger, N, "one ledger entry per transfer");
    assert_eq!(t.backend.commit_count("apps/bank"), commits + N);
    assert!(refusals.iter().sum::<usize>() >= N - 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn racing_to_create_one_application_yields_exactly_one() {
    const N: usize = 8;
    let (t, _) = harness(6);
    t.backend.set_latency(Some(LATENCY));
    let rs = all_at_once(N, |_| {
        let t = t.clone();
        async move {
            t.post("/v1/admin/apps", &t.admin, json!({ "name": "dup" }))
                .await
        }
    })
    .await;

    let winners: Vec<&common::Resp> = rs
        .iter()
        .filter(|r| r.status == StatusCode::CREATED)
        .collect();
    assert_eq!(winners.len(), 1);
    for r in rs.iter().filter(|r| r.status != StatusCode::CREATED) {
        assert_eq!(r.status, StatusCode::CONFLICT, "{:?}", r.body);
        assert_eq!(r.code(), "app_exists");
    }
    assert_eq!(t.backend.commit_count("apps/dup"), 1);
    let r = t.get("/v1/admin/apps", &t.admin).await;
    assert_eq!(r.body["data"], json!(["dup"]));
    // The key handed to the winner is the one stored.
    let secret = winners[0].body["data"]["key"]["secret"].as_str().unwrap();
    assert_eq!(t.get("/v1/dup", secret).await.status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_key_creation_keeps_every_key() {
    const N: usize = 8;
    let (t, hooked) = harness(N as u32);
    t.create_app("shop").await;
    t.backend.set_latency(Some(LATENCY));
    hooked.hold_snapshots(N);

    let rs = all_at_once(N, |i| {
        let t = t.clone();
        async move {
            t.post(
                "/v1/shop/_keys",
                &t.admin,
                json!({ "name": format!("k{i}"), "permissions": ["read"] }),
            )
            .await
        }
    })
    .await;

    for r in &rs {
        assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    }
    let doc: Value =
        serde_json::from_str(&t.backend.raw_file("apps/shop", "_app.json").unwrap()).unwrap();
    assert_eq!(doc["keys"].as_array().unwrap().len(), 1 + N);
    for r in &rs {
        let secret = r.body["data"]["secret"].as_str().unwrap();
        assert_eq!(
            t.get("/v1/shop", secret).await.status,
            StatusCode::OK,
            "every issued key was kept"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn conditional_writes_deletes_and_key_creation_replay_as_success_after_a_lost_response() {
    let (t, hooked) = harness(6);
    let key = t.create_app("shop").await;
    let lose_next_response =
        || hooked.before_next_commit(|mem, branch, changes| mem.external_commit(branch, changes));
    let r = t.put("/v1/shop/c/x", &key, json!({ "n": 1 })).await;
    let etag = r.header("etag").unwrap();

    // PUT with If-Match: the landed write changed the etag, which must not turn the
    // replay into a 412.
    let commits = t.backend.commit_count("apps/shop");
    lose_next_response();
    let r = t
        .req(
            "PUT",
            "/v1/shop/c/x",
            Some(&key),
            Some(json!({ "n": 2 })),
            &[("if-match", &etag)],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["version"], 2, "applied once");
    assert_eq!(t.backend.commit_count("apps/shop"), commits + 1);
    let etag = r.header("etag").unwrap();

    // PATCH with If-Match.
    lose_next_response();
    let r = t
        .req(
            "PATCH",
            "/v1/shop/c/x",
            Some(&key),
            Some(json!({ "m": 1 })),
            &[("if-match", &etag)],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["version"], 3);
    assert_eq!(t.backend.commit_count("apps/shop"), commits + 2);
    let etag = r.header("etag").unwrap();

    // DELETE with If-Match: a landed delete leaves nothing behind, not a 404.
    lose_next_response();
    let r = t
        .req(
            "DELETE",
            "/v1/shop/c/x",
            Some(&key),
            None,
            &[("if-match", &etag)],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert!(stored(&t, "shop", "c/x.json").is_none());
    assert_eq!(t.backend.commit_count("apps/shop"), commits + 3);

    // Key creation: exactly one new key, and the returned secret is the stored one.
    let keys_before = t.get("/v1/shop/_keys", &key).await.body["meta"]["total"]
        .as_u64()
        .unwrap();
    lose_next_response();
    let r = t
        .post(
            "/v1/shop/_keys",
            &key,
            json!({ "name": "ci", "permissions": ["read"] }),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let secret = r.body["data"]["secret"].as_str().unwrap().to_string();
    let keys_after = t.get("/v1/shop/_keys", &key).await.body["meta"]["total"]
        .as_u64()
        .unwrap();
    assert_eq!(keys_after, keys_before + 1, "no orphan key");
    assert_eq!(t.get("/v1/shop/c", &secret).await.status, StatusCode::OK);

    // Schema change.
    let commits = t.backend.commit_count("apps/shop");
    lose_next_response();
    let r = t
        .put(
            "/v1/shop/_collections/c",
            &key,
            json!({ "schema": { "type": "object" } }),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(t.backend.commit_count("apps/shop"), commits + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_violating_record_landing_during_a_schema_change_blocks_it() {
    let (t, hooked) = harness(6);
    let key = t.create_app("shop").await;
    t.put("/v1/shop/users/ok", &key, json!({ "email": "a@b.co" }))
        .await;
    // Another writer stores a record without an email after the schema check could
    // have run, just before the schema commit.
    hooked.before_next_commit(|mem, branch, _| {
        mem.external_commit(
            branch,
            &[Change::Put {
                path: "users/bad.json".into(),
                text: created_elsewhere("bad", json!({ "name": "no email" })),
            }],
        )
    });
    let schema = json!({ "type": "object", "required": ["email"] });
    let r = t
        .put(
            "/v1/shop/_collections/users",
            &key,
            json!({ "schema": schema }),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.body);
    assert_eq!(r.code(), "schema_rejects_existing_records");
    assert_eq!(r.body["error"]["details"]["records"][0]["id"], "bad");
    let app = t.backend.raw_file("apps/shop", "_app.json").unwrap();
    assert!(!app.contains("required"), "the schema was not saved");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_record_landing_during_a_collection_delete_is_deleted_too() {
    let (t, hooked) = harness(6);
    let key = t.create_app("shop").await;
    t.put("/v1/shop/tmp/a", &key, json!({})).await;
    hooked.before_next_commit(|mem, branch, _| {
        mem.external_commit(
            branch,
            &[Change::Put {
                path: "tmp/late.json".into(),
                text: created_elsewhere("late", json!({})),
            }],
        )
    });
    let r = t
        .delete("/v1/shop/_collections/tmp?confirm=tmp", &key)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["recordsDeleted"], 2);
    assert!(
        t.backend
            .raw_files("apps/shop")
            .keys()
            .all(|p| !p.starts_with("tmp/"))
    );
}

/// `n` records stored in `collection` by another writer, in one commit.
fn seed(mem: &MemoryBackend, branch: &str, collection: &str, n: usize) {
    let changes: Vec<Change> = (0..n)
        .map(|i| Change::Put {
            path: format!("{collection}/r{i:05}.json"),
            text: created_elsewhere(&format!("r{i:05}"), json!({ "i": i })),
        })
        .collect();
    mem.external_commit(branch, &changes);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_large_collection_is_deleted_in_chunks_counting_a_chunk_whose_response_was_lost() {
    let (t, hooked) = harness(6);
    let key = t.create_app("shop").await;
    let schema = json!({ "schema": { "type": "object" } });
    t.put("/v1/shop/_collections/big", &key, schema).await;
    seed(&t.backend, "apps/shop", "big", 2500);
    let commits = t.backend.commit_count("apps/shop");
    // The first chunk lands but its response is lost.
    hooked.before_next_commit(|mem, branch, changes| mem.external_commit(branch, changes));
    let r = t
        .delete("/v1/shop/_collections/big?confirm=big", &key)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["recordsDeleted"], 2500);
    assert!(
        t.backend
            .raw_files("apps/shop")
            .keys()
            .all(|p| !p.starts_with("big/"))
    );
    let app = t.backend.raw_file("apps/shop", "_app.json").unwrap();
    assert!(
        !app.contains("\"big\""),
        "the schema went with the last chunk"
    );
    assert_eq!(
        t.backend.commit_count("apps/shop"),
        commits + 3,
        "1,000 + 1,000 + 500"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_collection_delete_that_fails_midway_continues_when_repeated() {
    let (t, hooked) = harness(6);
    let key = t.create_app("shop").await;
    seed(&t.backend, "apps/shop", "big", 2500);
    hooked.before_next_commit(|_, _, _| {});
    hooked.before_next_commit(|mem, _, _| {
        mem.inject_fault(BOp::Commit, BackendError::Unavailable("network".into()))
    });
    let r = t
        .delete("/v1/shop/_collections/big?confirm=big", &key)
        .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{:?}", r.body);
    let left = |t: &TestApp| {
        t.backend
            .raw_files("apps/shop")
            .keys()
            .filter(|p| p.starts_with("big/"))
            .count()
    };
    assert_eq!(left(&t), 1500, "the first commit stands");
    let r = t
        .delete("/v1/shop/_collections/big?confirm=big", &key)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["recordsDeleted"], 1500);
    assert_eq!(left(&t), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_write_that_landed_on_the_last_attempt_is_not_reported_as_failed() {
    // One attempt only: no later attempt is left to notice the landed commit.
    let (t, hooked) = harness(1);
    let key = t.create_app("shop").await;
    let lose_next_response =
        || hooked.before_next_commit(|mem, branch, changes| mem.external_commit(branch, changes));

    // Lands, then reported as a conflict: not 503 write_contention.
    lose_next_response();
    let r = t
        .post("/v1/shop/notes", &key, json!({ "text": "hi" }))
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let id = r.body["data"]["id"].as_str().unwrap().to_string();

    // Lands, then reported as a network failure: not 503 upstream_unavailable.
    hooked.before_next_commit(|mem, branch, changes| {
        mem.external_commit(branch, changes);
        mem.inject_fault(
            BOp::Commit,
            BackendError::Unavailable("connection reset".into()),
        );
    });
    let r = t
        .patch(
            &format!("/v1/shop/notes/{id}"),
            &key,
            json!({ "done": true }),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["version"], 2, "applied once");

    // Deletes leave no write id: a target that is gone counts as landed.
    lose_next_response();
    let r = t.delete(&format!("/v1/shop/notes/{id}"), &key).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);

    // Control: a failure that did not land is still reported.
    t.backend
        .inject_fault(BOp::Commit, BackendError::Unavailable("down".into()));
    let r = t
        .post("/v1/shop/notes", &key, json!({ "text": "lost" }))
        .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{:?}", r.body);
    assert_eq!(r.code(), "upstream_unavailable");
}
