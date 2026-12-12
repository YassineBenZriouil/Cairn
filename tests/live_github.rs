//! End-to-end test against a real GitHub repository, through the real router.
//! Ignored by default; run it explicitly:
//!
//! ```sh
//! CAIRN_LIVE_GITHUB_REPO=owner/repo CAIRN_LIVE_GITHUB_TOKEN=... \
//!   cargo test --test live_github -- --ignored --nocapture
//! ```
//!
//! - The repository must be **private** (the test refuses to write to a public one)
//!   and **non-empty**: it needs an initial commit (a README is enough), because
//!   GitHub refuses git-data writes to an empty repository.
//! - The token needs **Contents: read and write** on that repository; a fine-grained
//!   personal access token limited to it is the right tool.
//! - Without both variables the test prints why and passes without doing anything.
//!
//! It creates an application with a unique name (`live-<random>`), then exercises
//! create, get, conditional get, patch, put, an `If-Match` 412, list, filter, batch
//! (including an all-or-nothing failure), history, delete and a few concurrent
//! writers. It then deletes the application (`?confirm=`), which leaves only an
//! archive tag, and deletes that tag through the REST API, so the repository ends as
//! it began. If an assertion fails midway, it still removes the application branch
//! and any archive tags it created.

mod common;

use axum::Router;
use axum::http::StatusCode;
use cairn::backend::github::{GitHubAuth, GitHubBackend, GitHubConfig};
use cairn::config::Config;
use common::{Resp, send};
use serde_json::{Value, json};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

struct Live {
    owner: String,
    repo: String,
    token: String,
}

impl Live {
    fn from_env() -> Option<Self> {
        let var = |k: &str| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let (Some(repo), Some(token)) = (
            var("CAIRN_LIVE_GITHUB_REPO"),
            var("CAIRN_LIVE_GITHUB_TOKEN"),
        ) else {
            eprintln!(
                "live_github: skipped. Set CAIRN_LIVE_GITHUB_REPO=owner/repo and \
                 CAIRN_LIVE_GITHUB_TOKEN to run it against a real repository."
            );
            return None;
        };
        let (owner, name) = repo
            .split_once('/')
            .filter(|(o, r)| !o.is_empty() && !r.is_empty() && !r.contains('/'))
            .expect("CAIRN_LIVE_GITHUB_REPO must look like owner/repo");
        Some(Self {
            owner: owner.into(),
            repo: name.into(),
            token,
        })
    }

    fn github(&self) -> GitHubConfig {
        GitHubConfig::new(
            &self.owner,
            &self.repo,
            GitHubAuth::Token(self.token.clone()),
        )
    }
}

/// The real router over the GitHub backend, driven in process.
struct Api {
    router: Router,
    admin: String,
}

impl Api {
    async fn call(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> Resp {
        send(&self.router, method, uri, Some(token), body, headers).await
    }
}

/// Repeat `request` until `done` accepts the response: a read right after a write can
/// trail it for a moment upstream. Gives up after about ten seconds.
async fn settle<F, Fut>(mut request: F, done: impl Fn(&Resp) -> bool) -> Resp
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Resp>,
{
    let mut last = request().await;
    for _ in 0..20 {
        if done(&last) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        last = request().await;
    }
    last
}

/// Direct REST calls for cleanup, around Cairn.
struct Rest {
    http: reqwest::Client,
    base: String,
    token: String,
}

impl Rest {
    fn new(live: &Live) -> Self {
        Self {
            http: reqwest::Client::builder()
                .user_agent("cairn-live-test")
                .timeout(Duration::from_secs(20))
                .build()
                .expect("http client"),
            base: format!(
                "{}/repos/{}/{}",
                live.github().api_url,
                live.owner,
                live.repo
            ),
            token: live.token.clone(),
        }
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .header("accept", "application/vnd.github+json")
            .header("x-github-api-version", "2022-11-28")
    }

    /// `DELETE /repos/{owner}/{repo}/git/refs/{name}`: the HTTP status, 0 if unreachable.
    async fn delete_ref(&self, name: &str) -> u16 {
        match self
            .request(reqwest::Method::DELETE, &format!("/git/refs/{name}"))
            .send()
            .await
        {
            Ok(r) => r.status().as_u16(),
            Err(_) => 0,
        }
    }

    /// Every ref the test can have created: the application branch and its archive tags.
    async fn refs_of(&self, app: &str) -> Vec<String> {
        let branch = format!("heads/apps/{app}");
        let tags = format!("tags/cairn-archive/{app}/");
        let mut out = Vec::new();
        for prefix in [&branch, &tags] {
            let Ok(resp) = self
                .request(
                    reqwest::Method::GET,
                    &format!("/git/matching-refs/{prefix}"),
                )
                .send()
                .await
            else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let refs: Value = resp.json().await.unwrap_or(Value::Null);
            out.extend(
                refs.as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|r| r["ref"].as_str()?.strip_prefix("refs/"))
                    .filter(|r| *r == branch || r.starts_with(&tags))
                    .map(str::to_string),
            );
        }
        out
    }

    /// Remove whatever the test left behind; returns what could not be removed.
    async fn sweep(&self, app: &str) -> Vec<String> {
        let mut left = Vec::new();
        for name in self.refs_of(app).await {
            let status = self.delete_ref(&name).await;
            if status != 204 {
                left.push(format!("{name} (HTTP {status})"));
            }
        }
        left
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "talks to a real GitHub repository: set CAIRN_LIVE_GITHUB_REPO and CAIRN_LIVE_GITHUB_TOKEN"]
async fn live_round_trip_against_github() {
    let Some(live) = Live::from_env() else {
        return;
    };
    let app = format!("live-{}", cairn::ids::request_id());
    eprintln!(
        "live_github: application {app} in {}/{}",
        live.owner, live.repo
    );
    let backend = GitHubBackend::new(live.github()).expect("GitHub client");
    let mut config = Config::for_tests();
    // Headroom for the concurrent writers below: each can lose the race at most
    // once per other writer, and GitHub adds latency between snapshot and commit.
    config.limits.max_commit_attempts = 12;
    let api = Arc::new(Api {
        admin: config.admin_token.clone(),
        router: cairn::app_with_backend(Arc::new(backend), config),
    });
    let rest = Rest::new(&live);

    // In its own task, so a failed assertion still reaches the cleanup below.
    match tokio::spawn(scenario(api, app.clone())).await {
        Ok(tag) => {
            let status = rest.delete_ref(&format!("tags/{tag}")).await;
            assert_eq!(status, 204, "deleting the archive tag {tag}");
            let mut left = rest.refs_of(&app).await;
            for _ in 0..10 {
                if left.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                left = rest.refs_of(&app).await;
            }
            assert!(left.is_empty(), "left in the repository: {left:?}");
            eprintln!("live_github: passed; the repository is as it was");
        }
        Err(failure) => {
            let left = rest.sweep(&app).await;
            if !left.is_empty() {
                eprintln!("live_github: could not remove {left:?}");
            }
            if failure.is_panic() {
                std::panic::resume_unwind(failure.into_panic());
            }
            panic!("live scenario did not finish: {failure}");
        }
    }
}

/// The whole round trip. Returns the archive tag that deleting the application left.
async fn scenario(api: Arc<Api>, app: String) -> String {
    let admin = api.admin.clone();

    // Reachable, private, writable.
    let r = api.call("GET", "/v1/admin/status", &admin, None, &[]).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let backend = &r.body["data"]["backend"];
    assert_eq!(
        backend["reachable"], true,
        "GitHub is not reachable: {backend}"
    );
    let detail = backend["detail"].as_str().unwrap_or_default();
    assert!(
        !detail.contains("not private"),
        "refusing to write test data to a public repository"
    );
    assert!(!detail.contains("cannot write"), "{detail}");

    let r = api
        .call(
            "POST",
            "/v1/admin/apps",
            &admin,
            Some(json!({ "name": app, "description": "Cairn live test; safe to delete" })),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let key = r.body["data"]["key"]["secret"]
        .as_str()
        .unwrap()
        .to_string();
    let base = format!("/v1/{app}");
    let r = settle(
        || api.call("GET", &base, &key, None, &[]),
        |r| r.status == StatusCode::OK,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);

    // Create, read, conditional read.
    let notes = format!("{base}/notes");
    let r = api
        .call(
            "POST",
            &notes,
            &key,
            Some(json!({ "title": "first", "n": 1 })),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let id = r.body["data"]["id"].as_str().unwrap().to_string();
    let etag1 = r.header("etag").unwrap();
    let note = format!("{notes}/{id}");
    let r = settle(
        || api.call("GET", &note, &key, None, &[]),
        |r| r.status == StatusCode::OK,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["data"], json!({ "title": "first", "n": 1 }));
    assert_eq!(r.header("etag").as_deref(), Some(etag1.as_str()));
    let r = api
        .call("GET", &note, &key, None, &[("if-none-match", &etag1)])
        .await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);

    // Patch, then a write based on the stale etag, then one on the current etag.
    let r = api
        .call(
            "PATCH",
            &note,
            &key,
            Some(json!({ "n": 2, "tags": ["live"] })),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["version"], 2);
    assert_eq!(
        r.body["data"]["data"],
        json!({ "title": "first", "n": 2, "tags": ["live"] })
    );
    let etag2 = r.header("etag").unwrap();
    let r = api
        .call(
            "PUT",
            &note,
            &key,
            Some(json!({ "title": "stale" })),
            &[("if-match", &etag1)],
        )
        .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "{:?}", r.body);
    assert_eq!(r.code(), "precondition_failed");
    let r = api
        .call(
            "PUT",
            &note,
            &key,
            Some(json!({ "title": "first, replaced", "n": 3 })),
            &[("if-match", &etag2)],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["version"], 3);

    // Upsert under a chosen id, then list and filter.
    let pinned = format!("{notes}/pinned");
    let r = api
        .call(
            "PUT",
            &pinned,
            &key,
            Some(json!({ "title": "pinned", "n": 10 })),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let r = settle(
        || api.call("GET", &notes, &key, None, &[]),
        |r| r.body["meta"]["total"] == 2,
    )
    .await;
    assert_eq!(r.body["meta"]["total"], 2, "{:?}", r.body);
    let r = api
        .call("GET", &format!("{notes}?filter[n][gte]=5"), &key, None, &[])
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["meta"]["total"], 1);
    assert_eq!(r.body["data"][0]["id"], "pinned");

    // A batch lands as one commit; a failing batch lands nothing.
    let batch = format!("{base}/_batch");
    let r = api
        .call(
            "POST",
            &batch,
            &key,
            Some(json!({ "operations": [
                { "op": "create", "collection": "notes", "id": "b1", "data": { "n": 20 } },
                { "op": "create", "collection": "notes", "id": "b2", "data": { "n": 21 } },
                { "op": "patch", "collection": "notes", "id": "pinned", "data": { "tags": ["batch"] } },
            ]})),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let statuses: Vec<&Value> = r.body["data"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| &x["status"])
        .collect();
    assert_eq!(statuses, [&json!(201), &json!(201), &json!(200)]);
    let r = api
        .call(
            "POST",
            &batch,
            &key,
            Some(json!({ "operations": [
                { "op": "create", "collection": "notes", "id": "b3", "data": {} },
                { "op": "patch", "collection": "notes", "id": "pinned", "data": { "n": 0 },
                  "ifMatch": "\"0000000000000000000000000000000000000000\"" },
            ]})),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED, "{:?}", r.body);
    assert_eq!(r.body["error"]["details"]["operation"], 1);
    let r = settle(
        || api.call("GET", &notes, &key, None, &[]),
        |r| r.body["meta"]["total"] == 4,
    )
    .await;
    assert_eq!(r.body["meta"]["total"], 4, "b1 and b2 only: {:?}", r.body);
    let r = api
        .call("GET", &format!("{notes}/b3"), &key, None, &[])
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // History: one commit per change, newest first.
    let history_uri = format!("{note}/_history");
    let r = settle(
        || api.call("GET", &history_uri, &key, None, &[]),
        |r| r.body["data"].as_array().map_or(0, Vec::len) >= 3,
    )
    .await;
    let history = r.body["data"].as_array().expect("history");
    assert_eq!(history.len(), 3, "create, patch, put: {history:?}");
    let message = |i: usize| history[i]["message"].as_str().unwrap_or_default();
    assert!(message(0).starts_with(&format!("cairn({app}): put notes/{id}")));
    assert!(message(1).starts_with(&format!("cairn({app}): patch notes/{id}")));
    assert!(message(2).starts_with(&format!("cairn({app}): create notes/{id}")));

    // Delete.
    let b2 = format!("{notes}/b2");
    let r = api.call("DELETE", &b2, &key, None, &[]).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let r = settle(
        || api.call("GET", &b2, &key, None, &[]),
        |r| r.status == StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // Concurrent writers: disjoint fields of one record, and creates, at once.
    let mut writers = Vec::new();
    for i in 0..4 {
        let (api, key, pinned) = (api.clone(), key.clone(), pinned.clone());
        writers.push(tokio::spawn(async move {
            api.call(
                "PATCH",
                &pinned,
                &key,
                Some(json!({ (format!("w{i}")): i })),
                &[],
            )
            .await
        }));
    }
    for i in 0..2 {
        let (api, key, notes) = (api.clone(), key.clone(), notes.clone());
        writers.push(tokio::spawn(async move {
            api.call("POST", &notes, &key, Some(json!({ "c": i })), &[])
                .await
        }));
    }
    for w in writers {
        let r = w.await.expect("writer task");
        assert!(r.status.is_success(), "{} {:?}", r.status, r.body);
    }
    let r = settle(
        || api.call("GET", &pinned, &key, None, &[]),
        |r| (0..4).all(|i| r.body["data"]["data"][format!("w{i}")] == i),
    )
    .await;
    let data = &r.body["data"]["data"];
    for i in 0..4 {
        assert_eq!(
            data[format!("w{i}")],
            i,
            "a concurrent update was lost: {data}"
        );
    }
    assert_eq!(data["tags"], json!(["batch"]));
    let r = settle(
        || api.call("GET", &notes, &key, None, &[]),
        |r| r.body["meta"]["total"] == 5,
    )
    .await;
    assert_eq!(r.body["meta"]["total"], 5, "{:?}", r.body);

    // Delete the application: only its archive tag remains.
    let r = api
        .call(
            "DELETE",
            &format!("/v1/admin/apps/{app}?confirm={app}"),
            &admin,
            None,
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let tag = r.body["data"]["archiveTag"].as_str().unwrap().to_string();
    assert!(tag.starts_with(&format!("cairn-archive/{app}/")), "{tag}");
    let app_uri = format!("/v1/admin/apps/{app}");
    let r = settle(
        || api.call("GET", &app_uri, &admin, None, &[]),
        |r| r.status == StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{:?}", r.body);
    tag
}
