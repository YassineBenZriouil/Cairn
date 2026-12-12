//! The GitHub backend against a mock GitHub (wiremock) answering with GitHub-shaped
//! responses: the requests it builds (paths, headers, GraphQL documents and
//! variables, bodies), how it reads the answers, what it caches, and how upstream
//! failures map to backend errors.
//!
//! Every mock declares how often it must be hit (`.expect(n)`), verified when the
//! server drops: an unmatched request gets wiremock's 404, which this client reads as
//! "absent", so a test without expectations could pass for the wrong reason.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use cairn::backend::github::{GitHubAuth, GitHubBackend, GitHubConfig};
use cairn::backend::{Backend, BackendError, Blob, Change, Entry, EntryKind, Freshness, blob_oid};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use wiremock::matchers::{
    body_partial_json, body_string_contains, header, method, path, query_param,
};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const REPO: &str = "/repos/acme/data";
const API: &str = "https://api.github.com/repos/acme/data";
const HEAD: &str = "6dcb09b5b57875f334f61aebed695e2e4193db5e";

async fn github() -> (MockServer, GitHubBackend) {
    let server = MockServer::start().await;
    let mut cfg = GitHubConfig::new("acme", "data", GitHubAuth::Token("t".into()));
    cfg.api_url = server.uri();
    cfg.graphql_url = format!("{}/graphql", server.uri());
    cfg.timeout = Duration::from_secs(5);
    (server, GitHubBackend::new(cfg).expect("client"))
}

/// A 40-hex object id for trees and commits.
fn sha(seed: &str) -> String {
    blob_oid(seed.as_bytes())
}

/// GitHub wraps base64 `content` at 60 characters per line.
fn wrapped_base64(text: &str) -> String {
    B64.encode(text.as_bytes())
        .as_bytes()
        .chunks(60)
        .map(|line| format!("{}\n", std::str::from_utf8(line).unwrap()))
        .collect()
}

fn record_text(id: &str, data: Value) -> String {
    let mut s = serde_json::to_string_pretty(&json!({
        "id": id,
        "version": 1,
        "createdAt": "2026-12-12T09:30:00.000Z",
        "updatedAt": "2026-12-12T09:30:00.000Z",
        "data": data,
    }))
    .unwrap();
    s.push('\n');
    s
}

/// `GET /repos/{owner}/{repo}/contents/{path}` for a file.
fn file_contents(file: &str, text: &str) -> Value {
    let sha = blob_oid(text.as_bytes());
    json!({
        "type": "file",
        "encoding": "base64",
        "size": text.len(),
        "name": file.rsplit('/').next().unwrap(),
        "path": file,
        "content": wrapped_base64(text),
        "sha": sha,
        "url": format!("{API}/contents/{file}?ref=apps/shop"),
        "git_url": format!("{API}/git/blobs/{sha}"),
        "html_url": format!("https://github.com/acme/data/blob/apps/shop/{file}"),
        "download_url": format!("https://raw.githubusercontent.com/acme/data/apps/shop/{file}"),
        "_links": {
            "self": format!("{API}/contents/{file}?ref=apps/shop"),
            "git": format!("{API}/git/blobs/{sha}"),
            "html": format!("https://github.com/acme/data/blob/apps/shop/{file}"),
        },
    })
}

/// One entry of a contents directory listing (`kind` is "file" or "dir").
fn listing_entry(entry: &str, sha: &str, kind: &str) -> Value {
    let (git, size, download) = if kind == "dir" {
        (format!("{API}/git/trees/{sha}"), 0, Value::Null)
    } else {
        (
            format!("{API}/git/blobs/{sha}"),
            120,
            json!(format!(
                "https://raw.githubusercontent.com/acme/data/apps/shop/{entry}"
            )),
        )
    };
    json!({
        "name": entry.rsplit('/').next().unwrap(),
        "path": entry,
        "sha": sha,
        "size": size,
        "url": format!("{API}/contents/{entry}?ref=apps/shop"),
        "html_url": format!("https://github.com/acme/data/tree/apps/shop/{entry}"),
        "git_url": git,
        "download_url": download,
        "type": kind,
        "_links": {
            "self": format!("{API}/contents/{entry}?ref=apps/shop"),
            "git": git,
            "html": format!("https://github.com/acme/data/tree/apps/shop/{entry}"),
        },
    })
}

/// One entry of `GET /repos/{owner}/{repo}/git/trees/{sha}` (`kind` is "blob" or "tree").
fn tree_entry(name: &str, sha: &str, kind: &str) -> Value {
    let mut e = json!({
        "path": name,
        "mode": if kind == "tree" { "040000" } else { "100644" },
        "type": kind,
        "sha": sha,
        "url": format!("{API}/git/{kind}s/{sha}"),
    });
    if kind == "blob" {
        e["size"] = json!(120);
    }
    e
}

/// A reference as `git/ref`, `git/refs` and `git/matching-refs` return it.
fn git_ref(name: &str, sha: &str) -> Value {
    json!({
        "ref": name,
        "node_id": "REF_kwDOAbCdEfGhIjKlMnOp",
        "url": format!("{API}/git/{name}"),
        "object": { "type": "commit", "sha": sha, "url": format!("{API}/git/commits/{sha}") },
    })
}

fn github_error(status: u16, message: &str, doc: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({
        "message": message,
        "documentation_url": format!("https://docs.github.com/rest/{doc}"),
        "status": status.to_string(),
    }))
}

fn graphql_data(data: Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({ "data": data }))
}

/// A GraphQL error as GitHub returns it: HTTP 200, `errors`, and a null field.
fn graphql_error(kind: &str, message: &str, field: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "data": { field: null },
        "errors": [{
            "type": kind,
            "path": [field],
            "locations": [{ "line": 1, "column": 58 }],
            "message": message,
        }],
    }))
}

fn stale_head(expected: &str) -> ResponseTemplate {
    graphql_error(
        "STALE_DATA",
        &format!("Expected branch to point to \"{expected}\" but it did not. Pull and try again."),
        "createCommitOnBranch",
    )
}

async fn requests(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.expect("request recording")
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

// ----- snapshot ------------------------------------------------------------------------

#[tokio::test]
async fn snapshot_reads_the_head_and_every_file_in_one_graphql_query() {
    let (server, gh) = github().await;
    let app = "{\n  \"format\": 1,\n  \"name\": \"shop\"\n}\n";
    let ada = record_text("ada", json!({ "name": "Ada" }));
    let (app_oid, ada_oid) = (blob_oid(app.as_bytes()), blob_oid(ada.as_bytes()));
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(header("authorization", "Bearer t"))
        .and(header("x-github-api-version", "2022-11-28"))
        .and(body_partial_json(json!({ "variables": {
            "owner": "acme",
            "name": "data",
            "ref": "refs/heads/apps/shop",
            "p0": "_app.json",
            "p1": "users/ada.json",
            "p2": "users/ghost.json",
        }})))
        .respond_with(graphql_data(json!({ "repository": { "ref": { "target": {
            "oid": HEAD,
            "f0": { "oid": app_oid, "object": { "text": app, "isTruncated": false, "isBinary": false } },
            "f1": { "oid": ada_oid, "object": { "text": ada, "isTruncated": false, "isBinary": false } },
            "f2": null,
        }}}})))
        .expect(1)
        .mount(&server)
        .await;

    let paths: Vec<String> = ["_app.json", "users/ada.json", "users/ghost.json"]
        .map(String::from)
        .to_vec();
    let snap = gh.snapshot("apps/shop", &paths).await.unwrap();
    assert_eq!(snap.head, HEAD);
    assert_eq!(snap.files.len(), 3);
    assert_eq!(
        snap.files["_app.json"],
        Some(Blob {
            oid: app_oid,
            text: app.into()
        })
    );
    assert_eq!(
        snap.files["users/ada.json"],
        Some(Blob {
            oid: ada_oid.clone(),
            text: ada.clone()
        })
    );
    assert_eq!(snap.files["users/ghost.json"], None, "absent, not an error");

    let reqs = requests(&server).await;
    let body: Value = reqs[0].body_json().unwrap();
    let query = body["query"].as_str().unwrap();
    assert!(query.contains("ref(qualifiedName: $ref)"), "{query}");
    for i in 0..3 {
        assert!(
            query.contains(&format!("f{i}: file(path: $p{i})")),
            "{query}"
        );
    }
    assert_eq!(reqs[0].headers["accept"], "application/vnd.github+json");
    let agent = reqs[0].headers["user-agent"].to_str().unwrap();
    assert!(agent.starts_with("cairn-db/"), "{agent}");

    // The snapshot's blobs are cached by id: reading them again costs no request.
    let blobs = gh.read_blobs(std::slice::from_ref(&ada_oid)).await.unwrap();
    assert_eq!(blobs[&ada_oid], ada);
}

#[tokio::test]
async fn snapshot_of_a_missing_branch_is_not_found() {
    let (server, gh) = github().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_partial_json(
            json!({ "variables": { "ref": "refs/heads/apps/ghost" } }),
        ))
        .respond_with(graphql_data(json!({ "repository": { "ref": null } })))
        .expect(1)
        .mount(&server)
        .await;
    let err = gh
        .snapshot("apps/ghost", &["_app.json".to_string()])
        .await
        .unwrap_err();
    assert!(matches!(err, BackendError::NotFound(_)), "{err:?}");
}

#[tokio::test]
async fn snapshot_fetches_truncated_blobs_through_the_rest_api() {
    let (server, gh) = github().await;
    let big = record_text("big", json!({ "blob": "x".repeat(300) }));
    let oid = blob_oid(big.as_bytes());
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(graphql_data(json!({ "repository": { "ref": { "target": {
            "oid": HEAD,
            "f0": { "oid": oid, "object": { "text": &big[..100], "isTruncated": true, "isBinary": false } },
        }}}})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/git/blobs/{oid}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "sha": oid,
            "node_id": "B_kwDOAbCdEfGhIjKlMnOp",
            "size": big.len(),
            "url": format!("{API}/git/blobs/{oid}"),
            "content": wrapped_base64(&big),
            "encoding": "base64",
        })))
        .expect(1)
        .mount(&server)
        .await;
    let snap = gh
        .snapshot("apps/shop", &["c/big.json".to_string()])
        .await
        .unwrap();
    assert_eq!(snap.files["c/big.json"], Some(Blob { oid, text: big }));
}

// ----- commit --------------------------------------------------------------------------

#[tokio::test]
async fn commit_is_create_commit_on_branch_guarded_by_the_expected_head() {
    let (server, gh) = github().await;
    let new_head = sha("new head");
    let text = record_text(
        "ada",
        json!({ "name": "Ada Lovelace", "born": "1815 – London" }),
    );
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("createCommitOnBranch"))
        .respond_with(graphql_data(
            json!({ "createCommitOnBranch": { "commit": { "oid": new_head } } }),
        ))
        .expect(1)
        .mount(&server)
        .await;

    let changes = [
        Change::Put {
            path: "users/ada.json".into(),
            text: text.clone(),
        },
        Change::Delete {
            path: "users/old.json".into(),
        },
    ];
    let message = "cairn(shop): batch: 1 delete, 1 put\n\nActor: key:0123456789abcdef\nRequest: 5f2b8a1c9d3e4f60";
    let oid = gh
        .commit("apps/shop", HEAD, &changes, message)
        .await
        .unwrap();
    assert_eq!(oid, new_head);

    let body: Value = requests(&server).await[0].body_json().unwrap();
    let query = body["query"].as_str().unwrap();
    assert!(
        query.contains("createCommitOnBranch(input: $input)"),
        "{query}"
    );
    assert_eq!(
        body["variables"]["input"],
        json!({
            "branch": { "repositoryNameWithOwner": "acme/data", "branchName": "apps/shop" },
            "expectedHeadOid": HEAD,
            "message": {
                "headline": "cairn(shop): batch: 1 delete, 1 put",
                "body": "Actor: key:0123456789abcdef\nRequest: 5f2b8a1c9d3e4f60",
            },
            "fileChanges": {
                "additions": [{ "path": "users/ada.json", "contents": B64.encode(&text) }],
                "deletions": [{ "path": "users/old.json" }],
            },
        })
    );
    let sent = body["variables"]["input"]["fileChanges"]["additions"][0]["contents"]
        .as_str()
        .unwrap();
    assert_eq!(B64.decode(sent).unwrap(), text.as_bytes());

    // The committed blob is cached: a listing that names it needs no fetch.
    let oid = blob_oid(text.as_bytes());
    assert_eq!(
        gh.read_blobs(std::slice::from_ref(&oid)).await.unwrap()[&oid],
        text
    );
}

#[tokio::test]
async fn a_moved_head_is_a_conflict() {
    let (server, gh) = github().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("createCommitOnBranch"))
        .respond_with(stale_head(HEAD))
        .expect(1)
        .mount(&server)
        .await;
    let err = gh
        .commit(
            "apps/shop",
            HEAD,
            &[Change::Delete {
                path: "c/x.json".into(),
            }],
            "cairn(shop): delete c/x",
        )
        .await
        .unwrap_err();
    assert_eq!(err, BackendError::Conflict);
}

#[tokio::test]
async fn a_commit_whose_response_was_lost_is_retried_once_and_reports_the_moved_head() {
    let (server, gh) = github().await;
    // The first attempt lands, but GitHub answers 502; the retry carries the same
    // expectedHeadOid and so cannot commit a second time.
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("createCommitOnBranch"))
        .respond_with(
            ResponseTemplate::new(502).set_body_json(json!({ "message": "Server Error" })),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("createCommitOnBranch"))
        .respond_with(stale_head(HEAD))
        .with_priority(2)
        .expect(1)
        .mount(&server)
        .await;
    let changes = [Change::Put {
        path: "c/x.json".into(),
        text: record_text("x", json!({})),
    }];
    let err = gh
        .commit("apps/shop", HEAD, &changes, "cairn(shop): put c/x")
        .await
        .unwrap_err();
    assert_eq!(err, BackendError::Conflict);
    let reqs = requests(&server).await;
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].body, reqs[1].body, "the retry is the same mutation");
}

#[tokio::test]
async fn a_mutation_is_retried_only_once() {
    let (server, gh) = github().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(
            ResponseTemplate::new(502).set_body_json(json!({ "message": "Server Error" })),
        )
        .expect(2)
        .mount(&server)
        .await;
    let changes = [Change::Delete {
        path: "c/x.json".into(),
    }];
    let err = gh
        .commit("apps/shop", HEAD, &changes, "cairn(shop): delete c/x")
        .await
        .unwrap_err();
    assert!(matches!(err, BackendError::Unavailable(_)), "{err:?}");
}

// ----- read_file -----------------------------------------------------------------------

#[tokio::test]
async fn read_file_revalidates_with_if_none_match_and_serves_304_from_cache() {
    let (server, gh) = github().await;
    let text = record_text("ada", json!({ "name": "Ada" }));
    let etag = "W/\"a3f1c9e2b7d4f6081c5e9a2b3d4f5e6a7b8c9d0e1f2a3b4c5d6e7f8091a2b3c4\"";
    let file = format!("{REPO}/contents/users/ada.json");
    Mock::given(method("GET"))
        .and(path(file.as_str()))
        .and(query_param("ref", "apps/shop"))
        .and(header("if-none-match", etag))
        .respond_with(ResponseTemplate::new(304).insert_header("etag", etag))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(file.as_str()))
        .and(query_param("ref", "apps/shop"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", etag)
                .set_body_json(file_contents("users/ada.json", &text)),
        )
        .with_priority(2)
        .expect(1)
        .mount(&server)
        .await;

    let want = Blob {
        oid: blob_oid(text.as_bytes()),
        text: text.clone(),
    };
    let first = gh
        .read_file("apps/shop", "users/ada.json", Freshness::Latest)
        .await
        .unwrap();
    assert_eq!(first.as_ref(), Some(&want));
    let second = gh
        .read_file("apps/shop", "users/ada.json", Freshness::Latest)
        .await
        .unwrap();
    assert_eq!(
        second.as_ref(),
        Some(&want),
        "a 304 is served from the cache"
    );
    // Within MaxAge the instance cache answers without asking GitHub at all.
    let third = gh
        .read_file(
            "apps/shop",
            "users/ada.json",
            Freshness::MaxAge(Duration::from_secs(60)),
        )
        .await
        .unwrap();
    assert_eq!(third.as_ref(), Some(&want));

    let reqs = requests(&server).await;
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].headers.get("if-none-match").is_none());
    assert_eq!(reqs[1].headers["if-none-match"], etag);
}

#[tokio::test]
async fn read_file_of_a_missing_file_or_a_directory_is_none() {
    let (server, gh) = github().await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/contents/users/ghost.json")))
        .and(query_param("ref", "apps/shop"))
        .respond_with(github_error(
            404,
            "Not Found",
            "repos/contents#get-repository-content",
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/contents/users")))
        .and(query_param("ref", "apps/shop"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([listing_entry(
                "users/ada.json",
                &sha("ada"),
                "file"
            )])),
        )
        .expect(1)
        .mount(&server)
        .await;
    let missing = gh
        .read_file("apps/shop", "users/ghost.json", Freshness::Latest)
        .await;
    assert_eq!(missing, Ok(None));
    let dir = gh.read_file("apps/shop", "users", Freshness::Latest).await;
    assert_eq!(dir, Ok(None));
}

#[tokio::test]
async fn read_file_decodes_base64_wrapped_by_github() {
    let (server, gh) = github().await;
    let text = record_text(
        "ada",
        json!({ "name": "Ada Lovelace", "note": "Analytical Engine — “the first program”", "tags": ["math", "poetry"] }),
    );
    let body = file_contents("users/ada.json", &text);
    let content = body["content"].as_str().unwrap();
    assert!(
        content.matches('\n').count() > 3,
        "really wrapped: {content}"
    );
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/contents/users/ada.json")))
        .and(query_param("ref", "apps/shop"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .expect(1)
        .mount(&server)
        .await;
    let blob = gh
        .read_file("apps/shop", "users/ada.json", Freshness::Latest)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(blob.text, text);
    assert_eq!(blob.oid, blob_oid(text.as_bytes()));
}

// ----- list_dir ------------------------------------------------------------------------

#[tokio::test]
async fn list_dir_reads_the_root_by_contents_and_subdirectories_by_cached_trees() {
    let (server, gh) = github().await;
    let (app_sha, users_sha, ada_sha, archive_sha) = (
        sha("app"),
        sha("users tree"),
        sha("ada"),
        sha("archive tree"),
    );
    let etag = "W/\"0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0\"";
    let root = format!("{REPO}/contents/");
    Mock::given(method("GET"))
        .and(path(root.as_str()))
        .and(query_param("ref", "apps/shop"))
        .and(header("if-none-match", etag))
        .respond_with(ResponseTemplate::new(304).insert_header("etag", etag))
        .with_priority(1)
        .expect(3)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(root.as_str()))
        .and(query_param("ref", "apps/shop"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", etag)
                .set_body_json(json!([
                    listing_entry("_app.json", &app_sha, "file"),
                    listing_entry("users", &users_sha, "dir"),
                ])),
        )
        .with_priority(2)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/git/trees/{users_sha}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "sha": users_sha,
            "url": format!("{API}/git/trees/{users_sha}"),
            "tree": [
                tree_entry("ada.json", &ada_sha, "blob"),
                tree_entry("archive", &archive_sha, "tree"),
            ],
            "truncated": false,
        })))
        .expect(1)
        .mount(&server)
        .await;

    let root = gh
        .list_dir("apps/shop", "", Freshness::Latest)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        root,
        vec![
            Entry {
                name: "_app.json".into(),
                oid: app_sha,
                kind: EntryKind::File
            },
            Entry {
                name: "users".into(),
                oid: users_sha.clone(),
                kind: EntryKind::Dir
            },
        ]
    );
    let want = vec![
        Entry {
            name: "ada.json".into(),
            oid: ada_sha,
            kind: EntryKind::File,
        },
        Entry {
            name: "archive".into(),
            oid: archive_sha,
            kind: EntryKind::Dir,
        },
    ];
    for _ in 0..2 {
        // The root is revalidated (304); the tree, immutable, is fetched once.
        let users = gh
            .list_dir("apps/shop", "users", Freshness::Latest)
            .await
            .unwrap();
        assert_eq!(users.as_ref(), Some(&want));
    }
    let none = gh
        .list_dir("apps/shop", "orders", Freshness::Latest)
        .await
        .unwrap();
    assert_eq!(none, None, "a directory that does not exist");
}

// ----- read_blobs ----------------------------------------------------------------------

#[tokio::test]
async fn read_blobs_batches_aliases_and_serves_repeats_from_cache() {
    let (server, gh) = github().await;
    let texts: HashMap<String, String> = (0..150)
        .map(|i| {
            let t = record_text(&format!("r{i}"), json!({ "n": i }));
            (blob_oid(t.as_bytes()), t)
        })
        .collect();
    let known = texts.clone();
    // Answers whatever aliases the query asks for, as GitHub would.
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("object(oid: $o0)"))
        .respond_with(move |req: &Request| {
            let body: Value = req.body_json().unwrap();
            let mut repo = Map::new();
            for (name, oid) in body["variables"].as_object().unwrap() {
                let Some(i) = name
                    .strip_prefix('o')
                    .filter(|i| i.parse::<usize>().is_ok())
                else {
                    continue; // owner, name
                };
                let blob = match known.get(oid.as_str().unwrap()) {
                    Some(t) => json!({ "text": t, "isTruncated": false }),
                    None => Value::Null,
                };
                repo.insert(format!("b{i}"), blob);
            }
            graphql_data(json!({ "repository": repo }))
        })
        .expect(2)
        .mount(&server)
        .await;

    let mut oids: Vec<String> = texts.keys().cloned().collect();
    oids.push(oids[0].clone()); // a duplicate costs nothing extra
    let missing = sha("not a blob in this repository");
    oids.push(missing.clone());
    let got = gh.read_blobs(&oids).await.unwrap();
    assert_eq!(got.len(), 150);
    for (oid, text) in &texts {
        assert_eq!(&got[oid], text);
    }
    assert!(
        !got.contains_key(&missing),
        "absent ids are absent, not errors"
    );

    let reqs = requests(&server).await;
    let sizes: Vec<usize> = reqs
        .iter()
        .map(|r| {
            let body: Value = r.body_json().unwrap();
            let query = body["query"].as_str().unwrap().to_string();
            assert!(query.contains("$o0: GitObjectID!"), "{query}");
            assert!(
                query.contains("b0: object(oid: $o0) { ... on Blob { text isTruncated } }"),
                "{query}"
            );
            assert_eq!(body["variables"]["owner"], "acme");
            assert_eq!(body["variables"]["name"], "data");
            body["variables"].as_object().unwrap().len() - 2
        })
        .collect();
    assert_eq!(sizes, vec![100, 51], "at most 100 blobs per query");

    // Blobs are immutable: asking again is served from the instance cache.
    let keys: Vec<String> = texts.keys().cloned().collect();
    let again = gh.read_blobs(&keys).await.unwrap();
    assert_eq!(again.len(), 150);
}

// ----- errors --------------------------------------------------------------------------

async fn read_status(gh: &GitHubBackend, file: &str) -> Result<Option<Blob>, BackendError> {
    gh.read_file("apps/shop", file, Freshness::Latest).await
}

#[tokio::test]
async fn upstream_rejections_map_to_backend_errors() {
    let (server, gh) = github().await;
    let reset = (unix_now() + 120).to_string();
    let later = (unix_now() + 3000).to_string();
    let limits = |t: ResponseTemplate, remaining: &str, reset: &str| {
        t.insert_header("x-ratelimit-limit", "5000")
            .insert_header("x-ratelimit-remaining", remaining)
            .insert_header("x-ratelimit-used", "4990")
            .insert_header("x-ratelimit-reset", reset)
            .insert_header("x-ratelimit-resource", "core")
    };
    let secondary = "You have exceeded a secondary rate limit. Please wait a few minutes before you try again. If you reach out to GitHub Support for help, please include the request ID 0400:1A2B:3C4D:5E6F:7A8B.";
    let doc = "using-the-rest-api/rate-limits-for-the-rest-api";
    let cases = [
        (
            "bad-credentials",
            github_error(401, "Bad credentials", "overview/authenticating"),
        ),
        (
            "primary",
            limits(
                github_error(403, "API rate limit exceeded for user ID 1.", doc),
                "0",
                &reset,
            ),
        ),
        (
            "secondary-retry-after",
            limits(github_error(403, secondary, doc), "4990", &later)
                .insert_header("retry-after", "60"),
        ),
        (
            "secondary",
            limits(github_error(403, secondary, doc), "4990", &later),
        ),
        (
            "too-many",
            limits(github_error(429, secondary, doc), "4990", &later)
                .insert_header("retry-after", "30"),
        ),
        (
            "forbidden",
            limits(
                github_error(
                    403,
                    "Resource not accessible by personal access token",
                    "repos/contents#get-repository-content",
                ),
                "4990",
                &later,
            ),
        ),
    ];
    for (name, resp) in cases {
        Mock::given(method("GET"))
            .and(path(format!("{REPO}/contents/c/{name}.json")))
            .respond_with(resp)
            .expect(1)
            .mount(&server)
            .await;
    }

    let e = read_status(&gh, "c/bad-credentials.json")
        .await
        .unwrap_err();
    assert!(matches!(e, BackendError::Auth(_)), "{e:?}");
    // Primary limit exhausted: wait until the window resets.
    match read_status(&gh, "c/primary.json").await {
        Err(BackendError::RateLimited {
            retry_after: Some(d),
        }) => assert!((118..=121).contains(&d.as_secs()), "{d:?}"),
        other => panic!("{other:?}"),
    }
    // Secondary limit: retry-after when GitHub sends it...
    assert_eq!(
        read_status(&gh, "c/secondary-retry-after.json").await,
        Err(BackendError::RateLimited {
            retry_after: Some(Duration::from_secs(60))
        })
    );
    // ...otherwise not the primary window's reset (requests remain): GitHub's
    // guidance is to wait at least a minute, the API's default Retry-After.
    assert_eq!(
        read_status(&gh, "c/secondary.json").await,
        Err(BackendError::RateLimited { retry_after: None })
    );
    assert_eq!(
        read_status(&gh, "c/too-many.json").await,
        Err(BackendError::RateLimited {
            retry_after: Some(Duration::from_secs(30))
        })
    );
    let e = read_status(&gh, "c/forbidden.json").await.unwrap_err();
    assert!(matches!(e, BackendError::Auth(_)), "{e:?}");
}

#[tokio::test]
async fn graphql_errors_map_to_backend_errors() {
    let (server, gh) = github().await;
    let cases = [
        (
            "apps/limited",
            graphql_error(
                "RATE_LIMITED",
                "API rate limit exceeded for user ID 1.",
                "repository",
            ),
        ),
        (
            "apps/missing",
            graphql_error(
                "NOT_FOUND",
                "Could not resolve to a Repository with the name 'acme/data'.",
                "repository",
            ),
        ),
        (
            "apps/forbidden",
            graphql_error(
                "FORBIDDEN",
                "Resource not accessible by personal access token",
                "repository",
            ),
        ),
        (
            "apps/unauthorized",
            ResponseTemplate::new(401).set_body_json(json!({
                "message": "Bad credentials",
                "documentation_url": "https://docs.github.com/graphql",
            })),
        ),
    ];
    for (branch, resp) in cases {
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .and(body_partial_json(
                json!({ "variables": { "ref": format!("refs/heads/{branch}") } }),
            ))
            .respond_with(resp)
            .expect(1)
            .mount(&server)
            .await;
    }
    let paths = ["_app.json".to_string()];
    assert_eq!(
        gh.snapshot("apps/limited", &paths).await.unwrap_err(),
        BackendError::RateLimited { retry_after: None }
    );
    let e = gh.snapshot("apps/missing", &paths).await.unwrap_err();
    assert!(matches!(e, BackendError::NotFound(_)), "{e:?}");
    let e = gh.snapshot("apps/forbidden", &paths).await.unwrap_err();
    assert!(matches!(e, BackendError::Auth(_)), "{e:?}");
    let e = gh.snapshot("apps/unauthorized", &paths).await.unwrap_err();
    assert!(matches!(e, BackendError::Auth(_)), "{e:?}");
}

#[tokio::test]
async fn server_errors_are_retried_on_reads_then_reported_unavailable() {
    let (server, gh) = github().await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/contents/c/x.json")))
        .respond_with(
            ResponseTemplate::new(502).set_body_json(json!({ "message": "Server Error" })),
        )
        .expect(3)
        .mount(&server)
        .await;
    let e = read_status(&gh, "c/x.json").await.unwrap_err();
    assert!(matches!(e, BackendError::Unavailable(_)), "{e:?}");

    // A transient failure is invisible to the caller.
    let text = record_text("y", json!({}));
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/contents/c/y.json")))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/contents/c/y.json")))
        .respond_with(ResponseTemplate::new(200).set_body_json(file_contents("c/y.json", &text)))
        .with_priority(2)
        .expect(1)
        .mount(&server)
        .await;
    let blob = read_status(&gh, "c/y.json").await.unwrap().unwrap();
    assert_eq!(blob.text, text);
}

#[tokio::test]
async fn rest_writes_are_never_retried() {
    let (server, gh) = github().await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/git/ref/heads/apps/shop")))
        .respond_with(github_error(404, "Not Found", "git/refs#get-a-reference"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{REPO}/git/trees")))
        .respond_with(
            ResponseTemplate::new(500).set_body_json(json!({ "message": "Server Error" })),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{REPO}/git/commits")))
        .respond_with(ResponseTemplate::new(201))
        .expect(0)
        .mount(&server)
        .await;
    let e = gh
        .create_branch(
            "apps/shop",
            vec![("_app.json".into(), "{}\n".into())],
            "cairn(shop): create application",
        )
        .await
        .unwrap_err();
    assert!(matches!(e, BackendError::Unavailable(_)), "{e:?}");
}

// ----- branches ------------------------------------------------------------------------

#[tokio::test]
async fn create_branch_writes_a_tree_then_a_root_commit_then_the_ref() {
    let (server, gh) = github().await;
    let app = "{\n  \"format\": 1,\n  \"name\": \"shop\"\n}\n";
    let (tree, commit) = (sha("root tree"), sha("root commit"));
    let message = "cairn(shop): create application\n\nActor: admin\nRequest: 0011223344556677";
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/git/ref/heads/apps/shop")))
        .respond_with(github_error(404, "Not Found", "git/refs#get-a-reference"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{REPO}/git/trees")))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "sha": tree,
            "url": format!("{API}/git/trees/{tree}"),
            "tree": [tree_entry("_app.json", &blob_oid(app.as_bytes()), "blob")],
            "truncated": false,
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{REPO}/git/commits")))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "sha": commit,
            "node_id": "C_kwDOAbCdEfGhIjKlMnOp",
            "url": format!("{API}/git/commits/{commit}"),
            "html_url": format!("https://github.com/acme/data/commit/{commit}"),
            "author": { "name": "cairn", "email": "cairn@example.com", "date": "2026-12-12T09:30:00Z" },
            "committer": { "name": "cairn", "email": "cairn@example.com", "date": "2026-12-12T09:30:00Z" },
            "message": message,
            "tree": { "sha": tree, "url": format!("{API}/git/trees/{tree}") },
            "parents": [],
            "verification": { "verified": false, "reason": "unsigned", "signature": null, "payload": null },
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{REPO}/git/refs")))
        .respond_with(
            ResponseTemplate::new(201).set_body_json(git_ref("refs/heads/apps/shop", &commit)),
        )
        .expect(1)
        .mount(&server)
        .await;

    let head = gh
        .create_branch("apps/shop", vec![("_app.json".into(), app.into())], message)
        .await
        .unwrap();
    assert_eq!(head, commit);

    let reqs = requests(&server).await;
    let calls: Vec<(String, String)> = reqs
        .iter()
        .map(|r| (r.method.to_string(), r.url.path().to_string()))
        .collect();
    assert_eq!(
        calls,
        [
            ("GET", format!("{REPO}/git/ref/heads/apps/shop")),
            ("POST", format!("{REPO}/git/trees")),
            ("POST", format!("{REPO}/git/commits")),
            ("POST", format!("{REPO}/git/refs")),
        ]
        .map(|(m, p)| (m.to_string(), p))
    );
    assert_eq!(
        reqs[1].body_json::<Value>().unwrap(),
        json!({ "tree": [{ "path": "_app.json", "mode": "100644", "type": "blob", "content": app }] })
    );
    assert_eq!(
        reqs[2].body_json::<Value>().unwrap(),
        json!({ "message": message, "tree": tree, "parents": [] }),
        "a root commit: no parents"
    );
    assert_eq!(
        reqs[3].body_json::<Value>().unwrap(),
        json!({ "ref": "refs/heads/apps/shop", "sha": commit })
    );

    // The files are cached by blob id.
    let oid = blob_oid(app.as_bytes());
    assert_eq!(
        gh.read_blobs(std::slice::from_ref(&oid)).await.unwrap()[&oid],
        app
    );
}

#[tokio::test]
async fn create_branch_that_loses_the_ref_race_is_already_exists() {
    let (server, gh) = github().await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/git/ref/heads/apps/shop")))
        .respond_with(github_error(404, "Not Found", "git/refs#get-a-reference"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{REPO}/git/trees")))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "sha": sha("t"), "url": format!("{API}/git/trees/{}", sha("t")), "tree": [], "truncated": false,
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{REPO}/git/commits")))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "sha": sha("c"), "tree": { "sha": sha("t") }, "parents": [],
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{REPO}/git/refs")))
        .respond_with(github_error(
            422,
            "Reference already exists",
            "git/refs#create-a-reference",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let e = gh
        .create_branch("apps/shop", vec![("_app.json".into(), "{}\n".into())], "m")
        .await
        .unwrap_err();
    assert_eq!(e, BackendError::AlreadyExists("apps/shop".into()));
}

#[tokio::test]
async fn create_branch_on_an_existing_branch_fails_before_writing() {
    let (server, gh) = github().await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/git/ref/heads/apps/shop")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(git_ref("refs/heads/apps/shop", HEAD)),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(201))
        .expect(0)
        .mount(&server)
        .await;
    let e = gh
        .create_branch("apps/shop", vec![("_app.json".into(), "{}\n".into())], "m")
        .await
        .unwrap_err();
    assert_eq!(e, BackendError::AlreadyExists("apps/shop".into()));
}

#[tokio::test]
async fn create_branch_in_an_empty_repository_says_what_to_do() {
    let (server, gh) = github().await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/git/ref/heads/apps/shop")))
        .respond_with(github_error(
            409,
            "Git Repository is empty.",
            "git/refs#get-a-reference",
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{REPO}/git/trees")))
        .respond_with(github_error(
            409,
            "Git Repository is empty.",
            "git/trees#create-a-tree",
        ))
        .expect(1)
        .mount(&server)
        .await;
    match gh
        .create_branch("apps/shop", vec![("_app.json".into(), "{}\n".into())], "m")
        .await
    {
        Err(BackendError::Invalid(msg)) => assert!(msg.contains("initial commit"), "{msg}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn delete_branch_tags_the_head_before_deleting_the_branch() {
    let (server, gh) = github().await;
    let tag = "cairn-archive/shop/20261212T093000123Z";
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/git/ref/heads/apps/shop")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(git_ref("refs/heads/apps/shop", HEAD)),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{REPO}/git/refs")))
        .respond_with(
            ResponseTemplate::new(201).set_body_json(git_ref(&format!("refs/tags/{tag}"), HEAD)),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!("{REPO}/git/refs/heads/apps/shop")))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    gh.delete_branch("apps/shop", Some(tag)).await.unwrap();

    let reqs = requests(&server).await;
    let calls: Vec<String> = reqs
        .iter()
        .map(|r| format!("{} {}", r.method, r.url.path()))
        .collect();
    assert_eq!(
        calls,
        vec![
            format!("GET {REPO}/git/ref/heads/apps/shop"),
            format!("POST {REPO}/git/refs"),
            format!("DELETE {REPO}/git/refs/heads/apps/shop"),
        ],
        "the archive tag exists before the branch goes"
    );
    assert_eq!(
        reqs[1].body_json::<Value>().unwrap(),
        json!({ "ref": format!("refs/tags/{tag}"), "sha": HEAD })
    );
}

#[tokio::test]
async fn deleting_a_missing_branch_is_not_found_and_writes_nothing() {
    let (server, gh) = github().await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/git/ref/heads/apps/ghost")))
        .respond_with(github_error(404, "Not Found", "git/refs#get-a-reference"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(201))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount(&server)
        .await;
    let e = gh
        .delete_branch("apps/ghost", Some("cairn-archive/ghost/x"))
        .await
        .unwrap_err();
    assert!(matches!(e, BackendError::NotFound(_)), "{e:?}");
}

#[tokio::test]
async fn list_branches_strips_the_prefix() {
    let (server, gh) = github().await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/git/matching-refs/heads/apps/")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            git_ref("refs/heads/apps/shop", &sha("1")),
            git_ref("refs/heads/apps/blog", &sha("2")),
            git_ref("refs/heads/apps/wiki-2", &sha("3")),
        ])))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(
        gh.list_branches("apps/").await.unwrap(),
        vec!["blog", "shop", "wiki-2"]
    );
}

#[tokio::test]
async fn list_branches_reads_every_ref_in_one_request() {
    // `matching-refs` is not paginated: GitHub ignores `per_page`/`page` and returns
    // every match at once (checked against api.github.com: 147 refs for
    // `per_page=5&page=2`, no Link header).
    let (server, gh) = github().await;
    let refs: Vec<Value> = (0..150)
        .map(|i| git_ref(&format!("refs/heads/apps/app-{i:03}"), &sha(&i.to_string())))
        .collect();
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/git/matching-refs/heads/apps/")))
        .respond_with(ResponseTemplate::new(200).set_body_json(Value::Array(refs)))
        .expect(1)
        .mount(&server)
        .await;
    let names = tokio::time::timeout(Duration::from_secs(5), gh.list_branches("apps/"))
        .await
        .expect("list_branches must not keep asking for more pages")
        .unwrap();
    assert_eq!(names.len(), 150);
    assert_eq!(names[0], "app-000");
    assert_eq!(names[149], "app-149");
}

#[tokio::test]
async fn history_lists_the_commits_that_touched_a_path() {
    let (server, gh) = github().await;
    let commit = |sha: &str, message: &str, date: &str| {
        json!({
            "sha": sha,
            "node_id": "C_kwDOAbCdEfGhIjKlMnOp",
            "url": format!("{API}/commits/{sha}"),
            "html_url": format!("https://github.com/acme/data/commit/{sha}"),
            "commit": {
                "author": { "name": "cairn", "email": "cairn@example.com", "date": date },
                "committer": { "name": "GitHub", "email": "noreply@github.com", "date": date },
                "message": message,
                "tree": { "sha": sha, "url": format!("{API}/git/trees/{sha}") },
                "comment_count": 0,
            },
            "parents": [],
        })
    };
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/commits")))
        .and(query_param("sha", "apps/shop"))
        .and(query_param("path", "users/ada.json"))
        .and(query_param("per_page", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            commit(
                &sha("2"),
                "cairn(shop): patch users/ada\n\nActor: admin\nRequest: 2",
                "2026-12-12T10:00:00Z"
            ),
            commit(
                &sha("1"),
                "cairn(shop): create users/ada\n\nActor: admin\nRequest: 1",
                "2026-12-12T09:00:00Z"
            ),
        ])))
        .expect(1)
        .mount(&server)
        .await;
    let h = gh.history("apps/shop", "users/ada.json", 5).await.unwrap();
    assert_eq!(h.len(), 2);
    assert_eq!(h[0].oid, sha("2"));
    assert!(h[0].message.starts_with("cairn(shop): patch users/ada"));
    assert_eq!(h[0].timestamp, "2026-12-12T10:00:00Z");
    assert_eq!(h[1].oid, sha("1"));
}

#[tokio::test]
async fn a_missing_branch_is_not_found_not_an_absent_file() {
    // GitHub answers a ref that does not exist with 404 "No commit found for the ref",
    // and a path that does not exist with a plain 404 "Not Found".
    let (server, gh) = github().await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/contents/_app.json")))
        .and(query_param("ref", "apps/ghost"))
        .respond_with(github_error(
            404,
            "No commit found for the ref apps/ghost",
            "repos/contents#get-repository-content",
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/contents/")))
        .and(query_param("ref", "apps/ghost"))
        .respond_with(github_error(
            404,
            "No commit found for the ref apps/ghost",
            "repos/contents#get-repository-content",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let file = gh
        .read_file("apps/ghost", "_app.json", Freshness::Latest)
        .await;
    assert!(matches!(file, Err(BackendError::NotFound(_))), "{file:?}");
    let dir = gh.list_dir("apps/ghost", "users", Freshness::Latest).await;
    assert!(matches!(dir, Err(BackendError::NotFound(_))), "{dir:?}");
}

#[tokio::test]
async fn list_dir_at_reads_one_commit_and_never_revalidates_it() {
    let (server, gh) = github().await;
    let users = sha("users-tree");
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/contents/")))
        .and(query_param("ref", HEAD))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"root-at-head\"")
                .set_body_json(json!([
                    listing_entry("_app.json", &sha("app"), "file"),
                    listing_entry("users", &users, "dir"),
                ])),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/git/trees/{users}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "sha": users,
            "url": format!("{API}/git/trees/{users}"),
            "tree": [tree_entry("ada.json", &sha("ada"), "blob")],
            "truncated": false,
        })))
        .expect(1)
        .mount(&server)
        .await;
    for _ in 0..3 {
        let listing = gh.list_dir_at(HEAD, "users").await.unwrap().unwrap();
        assert_eq!(
            listing,
            vec![Entry {
                name: "ada.json".into(),
                oid: sha("ada"),
                kind: EntryKind::File,
            }]
        );
    }
    assert_eq!(gh.list_dir_at(HEAD, "orders").await.unwrap(), None);
}

#[tokio::test]
async fn a_root_past_the_contents_api_cap_is_read_from_the_whole_tree() {
    let (server, gh) = github().await;
    // The contents API returns its first 1,000 entries and silently drops the rest.
    let listed: Vec<Value> = (0..1000)
        .map(|i| listing_entry(&format!("c{i:04}"), &sha(&format!("c{i}")), "dir"))
        .collect();
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/contents/")))
        .and(query_param("ref", "apps/shop"))
        .respond_with(ResponseTemplate::new(200).set_body_json(Value::Array(listed)))
        .expect(1)
        .mount(&server)
        .await;
    let root = sha("root-tree");
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("object(expression: $rev)"))
        .and(body_partial_json(
            json!({ "variables": { "rev": "refs/heads/apps/shop" } }),
        ))
        .respond_with(graphql_data(
            json!({ "repository": { "object": { "tree": { "oid": root } } } }),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let mut all: Vec<Value> = (0..1000)
        .map(|i| tree_entry(&format!("c{i:04}"), &sha(&format!("c{i}")), "tree"))
        .collect();
    all.push(tree_entry("zeta", &sha("zeta"), "tree"));
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/git/trees/{root}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "sha": root,
            "url": format!("{API}/git/trees/{root}"),
            "tree": all,
            "truncated": false,
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/git/trees/{}", sha("zeta"))))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "sha": sha("zeta"),
            "url": format!("{API}/git/trees/{}", sha("zeta")),
            "tree": [tree_entry("ada.json", &sha("ada"), "blob")],
            "truncated": false,
        })))
        .expect(1)
        .mount(&server)
        .await;
    let zeta = gh
        .list_dir("apps/shop", "zeta", Freshness::Latest)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        zeta,
        vec![Entry {
            name: "ada.json".into(),
            oid: sha("ada"),
            kind: EntryKind::File,
        }]
    );
}

#[tokio::test]
async fn a_truncated_tree_is_directory_too_large() {
    let (server, gh) = github().await;
    let users = sha("users-tree");
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/contents/")))
        .and(query_param("ref", "apps/shop"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([listing_entry("users", &users, "dir")])),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{REPO}/git/trees/{users}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "sha": users,
            "url": format!("{API}/git/trees/{users}"),
            "tree": [],
            "truncated": true,
        })))
        .expect(1)
        .mount(&server)
        .await;
    let r = gh.list_dir("apps/shop", "users", Freshness::Latest).await;
    assert!(
        matches!(r, Err(BackendError::DirectoryTooLarge(_))),
        "{r:?}"
    );
}

#[tokio::test]
async fn snapshot_reads_github_s_not_found_error_for_a_missing_file_as_absent() {
    // GitHub's real answer for a path missing from the commit: the field is null
    // *and* a NOT_FOUND error names it (captured from the live API).
    let (server, gh) = github().await;
    let app = "{\n  \"name\": \"shop\"\n}\n";
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "repository": { "ref": { "target": {
                "oid": HEAD,
                "f0": { "oid": blob_oid(app.as_bytes()), "object": { "text": app, "isTruncated": false, "isBinary": false } },
                "f1": null,
            } } } },
            "errors": [{
                "type": "NOT_FOUND",
                "path": ["repository", "ref", "target", "f1"],
                "locations": [{ "line": 1, "column": 263 }],
                "message": "Could not resolve file for path 'notes/x.json'.",
            }],
        })))
        .expect(1)
        .mount(&server)
        .await;
    let snap = gh
        .snapshot("apps/shop", &["_app.json".into(), "notes/x.json".into()])
        .await
        .expect("a missing file is not an error");
    assert_eq!(snap.head, HEAD);
    assert_eq!(snap.files["_app.json"].as_ref().unwrap().text, app);
    assert_eq!(snap.files["notes/x.json"], None);
}

#[tokio::test]
async fn snapshot_still_fails_on_other_not_found_errors() {
    let (server, gh) = github().await;
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "repository": null },
            "errors": [{
                "type": "NOT_FOUND",
                "path": ["repository"],
                "message": "Could not resolve to a Repository with the name 'acme/data'.",
            }],
        })))
        .expect(1)
        .mount(&server)
        .await;
    let r = gh.snapshot("apps/shop", &["_app.json".into()]).await;
    assert!(matches!(r, Err(BackendError::NotFound(_))), "{r:?}");
}

#[tokio::test]
async fn a_ref_update_that_lost_a_race_is_a_conflict_not_an_auth_failure() {
    // Captured from GitHub with six concurrent commits on one branch: most losers
    // get STALE_DATA, but one got this FORBIDDEN answer from the ref update itself.
    let (server, gh) = github().await;
    let winner = sha("winner");
    Mock::given(method("POST"))
        .and(path("/graphql"))
        .and(body_string_contains("createCommitOnBranch"))
        .respond_with(graphql_error(
            "FORBIDDEN",
            &format!("is at {winner} but expected {HEAD}"),
            "createCommitOnBranch",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let err = gh
        .commit(
            "apps/shop",
            HEAD,
            &[Change::Delete {
                path: "c/x.json".into(),
            }],
            "cairn(shop): delete c/x",
        )
        .await
        .unwrap_err();
    assert_eq!(err, BackendError::Conflict);
}
