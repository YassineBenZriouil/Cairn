//! End-to-end tests of the REST API over the in-memory backend.

mod common;

use axum::http::StatusCode;
use cairn::backend::memory::Op as BOp;
use common::TestApp;
use serde_json::json;

#[tokio::test]
async fn health_and_root_need_no_auth() {
    let t = TestApp::new();
    let r = t.req("GET", "/v1/health", None, None, &[]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["data"]["status"], "ok");
    assert!(r.header("x-request-id").is_some());
    assert_eq!(r.header("cache-control").as_deref(), Some("no-store"));
    let r = t.req("GET", "/", None, None, &[]).await;
    assert_eq!(r.body["data"]["name"], "Cairn");
}

#[tokio::test]
async fn unknown_routes_and_methods_are_json_errors() {
    let t = TestApp::new();
    let r = t.req("GET", "/nope/x/y/z/w", None, None, &[]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.code(), "route_not_found");
    assert!(
        r.body["error"]["requestId"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    let r = t.req("POST", "/v1/health", None, None, &[]).await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(r.code(), "method_not_allowed");
}

#[tokio::test]
async fn full_crud_lifecycle() {
    let t = TestApp::new();
    let key = t.create_app("shop").await;

    // Create
    let r = t
        .post(
            "/v1/shop/products",
            &key,
            json!({ "name": "Lamp", "price": 30 }),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let rec = &r.body["data"];
    let id = rec["id"].as_str().unwrap().to_string();
    assert_eq!(rec["version"], 1);
    assert_eq!(rec["data"]["name"], "Lamp");
    assert_eq!(
        r.header("location").unwrap(),
        format!("/v1/shop/products/{id}")
    );
    let etag1 = r.header("etag").unwrap();
    assert_eq!(etag1, format!("\"{}\"", rec["etag"].as_str().unwrap()));

    // Read
    let r = t.get(&format!("/v1/shop/products/{id}"), &key).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["data"]["data"]["price"], 30);
    assert_eq!(r.header("etag").unwrap(), etag1);

    // Conditional read
    let r = t
        .req(
            "GET",
            &format!("/v1/shop/products/{id}"),
            Some(&key),
            None,
            &[("if-none-match", &etag1)],
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);

    // Patch (merge)
    let r = t
        .patch(
            &format!("/v1/shop/products/{id}"),
            &key,
            json!({ "price": 25, "tags": ["sale"] }),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["version"], 2);
    assert_eq!(
        r.body["data"]["data"],
        json!({ "name": "Lamp", "price": 25, "tags": ["sale"] })
    );
    assert_eq!(r.body["data"]["createdAt"], rec["createdAt"]);

    // Put (replace)
    let r = t
        .put(
            &format!("/v1/shop/products/{id}"),
            &key,
            json!({ "name": "Desk lamp" }),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["data"]["data"], json!({ "name": "Desk lamp" }));
    assert_eq!(r.body["data"]["version"], 3);

    // Put upsert with chosen id
    let r = t
        .put("/v1/shop/products/sku-42", &key, json!({ "name": "Chair" }))
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(r.body["data"]["id"], "sku-42");

    // List
    let r = t.get("/v1/shop/products", &key).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["meta"]["total"], 2);
    assert_eq!(r.body["data"].as_array().unwrap().len(), 2);

    // Delete
    let r = t.delete(&format!("/v1/shop/products/{id}"), &key).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["data"]["deleted"], true);
    let r = t.get(&format!("/v1/shop/products/{id}"), &key).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.code(), "record_not_found");
    let r = t.delete(&format!("/v1/shop/products/{id}"), &key).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // History survives deletion: every change is a commit.
    let r = t
        .get(&format!("/v1/shop/products/{id}/_history"), &key)
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["data"].as_array().unwrap().len(), 4);
    assert!(
        r.body["data"][0]["message"]
            .as_str()
            .unwrap()
            .starts_with("cairn(shop): delete products/")
    );
}

#[tokio::test]
async fn stored_layout_is_one_readable_file_per_record_on_the_app_branch() {
    let t = TestApp::new();
    let key = t.create_app("shop").await;
    t.put("/v1/shop/users/ada", &key, json!({ "name": "Ada" }))
        .await;
    let files = t.backend.raw_files("apps/shop");
    assert!(files.contains_key("_app.json"));
    let text = &files["users/ada.json"];
    let v: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(v["id"], "ada");
    assert_eq!(v["data"]["name"], "Ada");
    assert!(text.ends_with('\n'), "pretty-printed, newline-terminated");
    // Hashes only: no secret ever reaches the repository.
    assert!(!files["_app.json"].contains(&key));
    assert!(!files["_app.json"].contains(key.rsplit('_').next().unwrap()));
}

#[tokio::test]
async fn writes_that_change_nothing_make_no_commit() {
    let t = TestApp::new();
    let key = t.create_app("shop").await;
    let r = t.put("/v1/shop/c/x", &key, json!({ "a": 1 })).await;
    let etag = r.body["data"]["etag"].clone();
    let commits = t.backend.commit_count("apps/shop");
    let r = t.put("/v1/shop/c/x", &key, json!({ "a": 1 })).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["data"]["version"], 1);
    assert_eq!(r.body["data"]["etag"], etag);
    let r = t.patch("/v1/shop/c/x", &key, json!({ "a": 1 })).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(t.backend.commit_count("apps/shop"), commits);
}

#[tokio::test]
async fn optimistic_concurrency_with_if_match() {
    let t = TestApp::new();
    let key = t.create_app("shop").await;
    let r = t.put("/v1/shop/c/x", &key, json!({ "n": 1 })).await;
    let etag = r.header("etag").unwrap();

    // Someone else updates it.
    t.patch("/v1/shop/c/x", &key, json!({ "n": 2 })).await;

    // A write based on the stale etag is refused.
    let r = t
        .req(
            "PUT",
            "/v1/shop/c/x",
            Some(&key),
            Some(json!({ "n": 99 })),
            &[("if-match", &etag)],
        )
        .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(r.code(), "precondition_failed");
    let r = t
        .req(
            "DELETE",
            "/v1/shop/c/x",
            Some(&key),
            None,
            &[("if-match", &etag)],
        )
        .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED);

    // With the current etag it goes through.
    let cur = t.get("/v1/shop/c/x", &key).await.header("etag").unwrap();
    let r = t
        .req(
            "PATCH",
            "/v1/shop/c/x",
            Some(&key),
            Some(json!({ "n": 3 })),
            &[("if-match", &cur)],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);

    // If-None-Match: * = create only.
    let r = t
        .req(
            "PUT",
            "/v1/shop/c/x",
            Some(&key),
            Some(json!({})),
            &[("if-none-match", "*")],
        )
        .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED);
    let r = t
        .req(
            "PUT",
            "/v1/shop/c/fresh",
            Some(&key),
            Some(json!({})),
            &[("if-none-match", "*")],
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    // If-Match: * = must exist.
    let r = t
        .req(
            "PUT",
            "/v1/shop/c/ghost",
            Some(&key),
            Some(json!({})),
            &[("if-match", "*")],
        )
        .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED);
}

#[tokio::test]
async fn input_validation() {
    let t = TestApp::new();
    let key = t.create_app("shop").await;
    let r = t.post("/v1/shop/c", &key, json!([1, 2])).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = t
        .req(
            "POST",
            "/v1/shop/c",
            Some(&key),
            None,
            &[("content-type", "application/json")],
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = t
        .req("POST", "/v1/shop/c", Some(&key), Some(json!({})), &[])
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let r = t
        .req(
            "POST",
            "/v1/shop/c",
            Some(&key),
            None,
            &[("content-type", "text/plain")],
        )
        .await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    for bad in [
        "/v1/shop/Bad/x",
        "/v1/shop/c/..",
        "/v1/shop/c/a.json",
        "/v1/shop/_x/y",
    ] {
        let r = t.put(bad, &key, json!({})).await;
        assert!(
            r.status == StatusCode::BAD_REQUEST || r.status == StatusCode::NOT_FOUND,
            "{bad}: {}",
            r.status
        );
    }
    let r = t.put("/v1/shop/c/a%2Fb", &key, json!({})).await;
    assert_eq!(
        r.status,
        StatusCode::BAD_REQUEST,
        "encoded slash must not reach the path"
    );
    let r = t
        .post("/v1/shop/c", &key, json!({ "big": "x".repeat(600 * 1024) }))
        .await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    let r = t.patch("/v1/shop/c/missing", &key, json!({ "a": 1 })).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn body_over_limit_is_413() {
    let mut cfg = cairn::config::Config::for_tests();
    cfg.limits.max_body_bytes = 1024;
    let t = TestApp::with_config(cfg);
    let key = t.create_app("shop").await;
    let r = t
        .post("/v1/shop/c", &key, json!({ "x": "y".repeat(4096) }))
        .await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.code(), "payload_too_large");
}

#[tokio::test]
async fn schemas_validate_writes() {
    let t = TestApp::new();
    let key = t.create_app("shop").await;
    let schema = json!({
        "type": "object",
        "required": ["email"],
        "properties": { "email": { "type": "string", "format": "email" }, "age": { "type": "integer", "minimum": 0 } },
        "additionalProperties": false
    });
    let r = t
        .put(
            "/v1/shop/_collections/users",
            &key,
            json!({ "schema": schema }),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);

    let r = t
        .post(
            "/v1/shop/users",
            &key,
            json!({ "email": "nope", "age": -1, "x": 1 }),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.code(), "validation_failed");
    assert_eq!(
        r.body["error"]["details"]["errors"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    let r = t
        .post(
            "/v1/shop/users",
            &key,
            json!({ "email": "a@b.co", "age": 3 }),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let id = r.body["data"]["id"].as_str().unwrap().to_string();

    // A patch is validated on the merged result.
    let r = t
        .patch(
            &format!("/v1/shop/users/{id}"),
            &key,
            json!({ "email": null }),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);

    // A stricter schema that existing data violates is refused.
    let strict = json!({ "type": "object", "required": ["email", "name"] });
    let r = t
        .put(
            "/v1/shop/_collections/users",
            &key,
            json!({ "schema": strict }),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.code(), "schema_rejects_existing_records");

    // Malformed schemas are refused up front.
    let r = t
        .put(
            "/v1/shop/_collections/users",
            &key,
            json!({ "schema": { "type": "objekt" } }),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.code(), "invalid_schema");

    let r = t.get("/v1/shop/_collections/users", &key).await;
    assert_eq!(r.body["data"]["records"], 1);
    assert_eq!(r.body["data"]["schema"], schema);

    // Removing the schema.
    let r = t
        .put(
            "/v1/shop/_collections/users",
            &key,
            json!({ "schema": null }),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body["data"]["schema"].is_null());
}

#[tokio::test]
async fn listing_filters_sorts_and_paginates() {
    let t = TestApp::new();
    let key = t.create_app("shop").await;
    let mut ops = vec![];
    for i in 0..25 {
        ops.push(json!({ "op": "put", "collection": "items", "id": format!("item-{i:02}"),
            "data": { "n": i, "even": i % 2 == 0, "tag": if i < 5 { "low" } else { "high" }, "meta": { "k": i * 10 } } }));
    }
    let r = t
        .post("/v1/shop/_batch", &key, json!({ "operations": ops }))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);

    // Id-ordered pages.
    let mut seen = vec![];
    let mut cursor: Option<String> = None;
    loop {
        let uri = match &cursor {
            Some(c) => format!("/v1/shop/items?limit=10&cursor={c}"),
            None => "/v1/shop/items?limit=10".into(),
        };
        let r = t.get(&uri, &key).await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(r.body["meta"]["total"], 25);
        for rec in r.body["data"].as_array().unwrap() {
            seen.push(rec["id"].as_str().unwrap().to_string());
        }
        cursor = r.body["meta"]["nextCursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }
    let mut sorted = seen.clone();
    sorted.sort();
    assert_eq!(seen, sorted);
    assert_eq!(seen.len(), 25);

    // Descending ids.
    let r = t.get("/v1/shop/items?sort=-_id&limit=1", &key).await;
    assert_eq!(r.body["data"][0]["id"], "item-24");

    // Filters + field sort + offset pages.
    let r = t
        .get(
            "/v1/shop/items?filter[even]=true&filter[n][gte]=10&sort=-n&limit=3",
            &key,
        )
        .await;
    assert_eq!(r.body["meta"]["total"], 8);
    let ns: Vec<i64> = r.body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["data"]["n"].as_i64().unwrap())
        .collect();
    assert_eq!(ns, vec![24, 22, 20]);
    let c = r.body["meta"]["nextCursor"].as_str().unwrap();
    let r = t
        .get(
            &format!(
                "/v1/shop/items?filter[even]=true&filter[n][gte]=10&sort=-n&limit=3&cursor={c}"
            ),
            &key,
        )
        .await;
    let ns: Vec<i64> = r.body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["data"]["n"].as_i64().unwrap())
        .collect();
    assert_eq!(ns, vec![18, 16, 14]);

    let r = t.get("/v1/shop/items?filter[meta.k][lt]=30", &key).await;
    assert_eq!(r.body["meta"]["total"], 3);
    let r = t
        .get("/v1/shop/items?filter[tag][in]=low&fields=n", &key)
        .await;
    assert_eq!(r.body["meta"]["total"], 5);
    assert_eq!(r.body["data"][0]["data"], json!({ "n": 0 }));

    // Unknown collection: empty page, not an error.
    let r = t.get("/v1/shop/nothing", &key).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["meta"]["total"], 0);

    // Bad query.
    let r = t.get("/v1/shop/items?filter[n][near]=1", &key).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn id_ordered_listing_reads_only_the_page() {
    let t = TestApp::new();
    let key = t.create_app("shop").await;
    let ops: Vec<_> = (0..50)
        .map(|i| json!({ "op": "create", "collection": "c", "id": format!("r{i:03}"), "data": {} }))
        .collect();
    t.post("/v1/shop/_batch", &key, json!({ "operations": ops }))
        .await;
    t.backend.reset_calls();
    let r = t.get("/v1/shop/c?limit=5", &key).await;
    assert_eq!(r.body["data"].as_array().unwrap().len(), 5);
    assert_eq!(t.backend.calls(BOp::ReadBlobs), 1);
    assert_eq!(t.backend.calls(BOp::Commit), 0);
}

#[tokio::test]
async fn batch_is_atomic() {
    let t = TestApp::new();
    let key = t.create_app("bank").await;
    t.put("/v1/bank/accounts/a", &key, json!({ "balance": 100 }))
        .await;
    t.put("/v1/bank/accounts/b", &key, json!({ "balance": 0 }))
        .await;
    let before = t.backend.raw_files("apps/bank");
    let commits = t.backend.commit_count("apps/bank");

    // Second op fails its precondition: nothing at all may change.
    let r = t
        .post("/v1/bank/_batch", &key, json!({ "operations": [
            { "op": "patch", "collection": "accounts", "id": "a", "data": { "balance": 50 } },
            { "op": "patch", "collection": "accounts", "id": "b", "data": { "balance": 50 }, "ifMatch": "\"0000\"" },
        ]}))
        .await;
    assert_eq!(r.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(r.body["error"]["details"]["operation"], 1);
    assert_eq!(t.backend.raw_files("apps/bank"), before);
    assert_eq!(t.backend.commit_count("apps/bank"), commits);

    // Valid transfer: both in one commit.
    let r = t
        .post("/v1/bank/_batch", &key, json!({ "operations": [
            { "op": "patch", "collection": "accounts", "id": "a", "data": { "balance": 50 } },
            { "op": "patch", "collection": "accounts", "id": "b", "data": { "balance": 50 } },
            { "op": "create", "collection": "ledger", "id": "tx1", "data": { "from": "a", "to": "b", "amount": 50 } },
        ]}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["results"].as_array().unwrap().len(), 3);
    assert_eq!(r.body["data"]["results"][2]["status"], 201);
    assert_eq!(t.backend.commit_count("apps/bank"), commits + 1);

    // Operations in one batch see each other.
    let r = t
        .post(
            "/v1/bank/_batch",
            &key,
            json!({ "operations": [
                { "op": "create", "collection": "tmp", "id": "x", "data": { "v": 1 } },
                { "op": "patch", "collection": "tmp", "id": "x", "data": { "v": 2 } },
                { "op": "delete", "collection": "tmp", "id": "x" },
            ]}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert!(!t.backend.raw_files("apps/bank").contains_key("tmp/x.json"));
    // Create-then-delete nets to nothing: no commit.
    assert_eq!(t.backend.commit_count("apps/bank"), commits + 1);

    // Malformed batches.
    let r = t
        .post("/v1/bank/_batch", &key, json!({ "operations": [] }))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = t
        .post(
            "/v1/bank/_batch",
            &key,
            json!({ "operations": [{ "op": "explode", "collection": "c" }] }),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = t
        .post(
            "/v1/bank/_batch",
            &key,
            json!({ "operations": [{ "op": "put", "collection": "c", "data": {} }] }),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let many: Vec<_> = (0..101)
        .map(|i| json!({ "op": "create", "collection": "c", "id": format!("i{i}"), "data": {} }))
        .collect();
    let r = t
        .post("/v1/bank/_batch", &key, json!({ "operations": many }))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn create_conflicts_on_existing_id() {
    let t = TestApp::new();
    let key = t.create_app("shop").await;
    let r = t
        .post(
            "/v1/shop/_batch",
            &key,
            json!({ "operations": [{ "op": "create", "collection": "c", "id": "x", "data": {} }] }),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = t.post("/v1/shop/_batch", &key, json!({ "operations": [{ "op": "create", "collection": "c", "id": "x", "data": { "other": 1 } }] })).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.code(), "record_exists");
}

#[tokio::test]
async fn collections_listing_and_guarded_deletion() {
    let t = TestApp::new();
    let key = t.create_app("shop").await;
    for c in ["users", "orders"] {
        t.put(&format!("/v1/shop/{c}/a"), &key, json!({})).await;
        t.put(&format!("/v1/shop/{c}/b"), &key, json!({})).await;
    }
    let r = t.get("/v1/shop/_collections", &key).await;
    let names: Vec<&str> = r.body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["orders", "users"]);
    let r = t.get("/v1/shop", &key).await;
    assert_eq!(r.body["data"]["collections"], json!(["orders", "users"]));

    let r = t.delete("/v1/shop/_collections/users", &key).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.code(), "confirmation_required");
    let r = t
        .delete("/v1/shop/_collections/users?confirm=users", &key)
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    assert_eq!(r.body["data"]["recordsDeleted"], 2);
    let r = t.get("/v1/shop/users", &key).await;
    assert_eq!(r.body["meta"]["total"], 0);
    let r = t.get("/v1/shop/orders", &key).await;
    assert_eq!(r.body["meta"]["total"], 2);
    let r = t
        .delete("/v1/shop/_collections/users?confirm=users", &key)
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn app_admin_lifecycle_and_archive() {
    let t = TestApp::new();
    let admin = t.admin.clone();
    let r = t
        .post(
            "/v1/admin/apps",
            &admin,
            json!({ "name": "blog", "description": "My blog", "createKey": false }),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert!(r.body["data"]["key"].is_null());
    let r = t
        .post("/v1/admin/apps", &admin, json!({ "name": "blog" }))
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.code(), "app_exists");
    for bad in ["Blog", "admin", "a/b", "-x", ""] {
        let r = t
            .post("/v1/admin/apps", &admin, json!({ "name": bad }))
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    let r = t
        .post(
            "/v1/admin/apps",
            &admin,
            json!({ "name": "x", "unknown": 1 }),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::BAD_REQUEST,
        "unknown fields are rejected"
    );

    t.post("/v1/admin/apps", &admin, json!({ "name": "wiki" }))
        .await;
    let r = t.get("/v1/admin/apps", &admin).await;
    assert_eq!(r.body["data"], json!(["blog", "wiki"]));

    let r = t
        .patch(
            "/v1/admin/apps/blog",
            &admin,
            json!({ "description": "Renamed" }),
        )
        .await;
    assert_eq!(r.body["data"]["description"], "Renamed");

    t.put("/v1/blog/posts/p1", &admin, json!({ "title": "Hello" }))
        .await;
    let r = t.delete("/v1/admin/apps/blog", &admin).await;
    assert_eq!(r.code(), "confirmation_required");
    let r = t.delete("/v1/admin/apps/blog?confirm=blog", &admin).await;
    assert_eq!(r.status, StatusCode::OK);
    let tag = r.body["data"]["archiveTag"].as_str().unwrap();
    assert!(tag.starts_with("cairn-archive/blog/"));
    assert!(
        t.backend.tag(tag).is_some(),
        "data stays recoverable from the archive tag"
    );
    let r = t.get("/v1/admin/apps/blog", &admin).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.code(), "app_not_found");

    // The name can be reused.
    let r = t
        .post("/v1/admin/apps", &admin, json!({ "name": "blog" }))
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(
        t.get("/v1/blog/posts", &admin).await.body["meta"]["total"],
        0
    );
}

#[tokio::test]
async fn upstream_failures_are_safe_errors() {
    let t = TestApp::new();
    let key = t.create_app("shop").await;
    t.put("/v1/shop/c/x", &key, json!({ "v": 1 })).await;

    t.backend.inject_fault(
        BOp::ReadFile,
        cairn::backend::BackendError::Unavailable("boom https://api.github.com/secret".into()),
    );
    let r = t.get("/v1/shop/c/x", &key).await;
    // The auth read hits the fault first.
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.code(), "upstream_unavailable");
    assert!(r.header("retry-after").is_some());
    assert!(
        !r.body.to_string().contains("github.com"),
        "upstream detail never reaches clients"
    );

    t.backend.inject_fault(
        BOp::Commit,
        cairn::backend::BackendError::RateLimited {
            retry_after: Some(std::time::Duration::from_secs(42)),
        },
    );
    let r = t.put("/v1/shop/c/x", &key, json!({ "v": 2 })).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.code(), "upstream_rate_limited");
    assert_eq!(r.header("retry-after").as_deref(), Some("42"));
    assert_eq!(
        t.get("/v1/shop/c/x", &key).await.body["data"]["data"]["v"],
        1,
        "failed write left no trace"
    );

    t.backend.inject_fault(
        BOp::Commit,
        cairn::backend::BackendError::Auth("bad token".into()),
    );
    let r = t.put("/v1/shop/c/x", &key, json!({ "v": 3 })).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY);
    assert_eq!(r.code(), "upstream_auth_failed");
}

#[tokio::test]
async fn misconfigured_server_fails_closed() {
    let router = cairn::http::router(cairn::http::AppState::misconfigured(
        "CAIRN_ADMIN_TOKEN must be set".into(),
    ));
    use tower::ServiceExt;
    let resp = router
        .oneshot(
            axum::http::Request::get("/v1/admin/apps")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn cors_is_opt_in() {
    let t = TestApp::new();
    let r = t
        .req(
            "GET",
            "/v1/health",
            None,
            None,
            &[("origin", "https://app.example")],
        )
        .await;
    assert!(r.header("access-control-allow-origin").is_none());

    let mut cfg = cairn::config::Config::for_tests();
    cfg.cors_origins = vec!["https://app.example".into()];
    let t = TestApp::with_config(cfg);
    let r = t
        .req(
            "OPTIONS",
            "/v1/shop/c",
            None,
            None,
            &[("origin", "https://app.example")],
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    assert_eq!(
        r.header("access-control-allow-origin").as_deref(),
        Some("https://app.example")
    );
    assert!(
        r.header("access-control-allow-headers")
            .unwrap()
            .contains("If-Match")
    );
    let r = t
        .req(
            "GET",
            "/v1/health",
            None,
            None,
            &[("origin", "https://evil.example")],
        )
        .await;
    assert!(r.header("access-control-allow-origin").is_none());
}

#[tokio::test]
async fn application_document_changes_that_change_nothing_make_no_commit() {
    let t = TestApp::new();
    let key = t.create_app("shop").await;
    let r = t
        .post(
            "/v1/shop/_keys",
            &key,
            json!({ "name": "ci", "permissions": ["read"] }),
        )
        .await;
    let kid = r.body["data"]["id"].as_str().unwrap().to_string();
    t.delete(&format!("/v1/shop/_keys/{kid}"), &key).await;
    let schema = json!({ "schema": { "type": "object" } });
    t.put("/v1/shop/_collections/c", &key, schema.clone()).await;
    let admin = t.admin.clone();
    t.patch(
        "/v1/admin/apps/shop",
        &admin,
        json!({ "description": "Shop" }),
    )
    .await;
    let commits = t.backend.commit_count("apps/shop");

    let r = t.delete(&format!("/v1/shop/_keys/{kid}"), &key).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["data"]["active"], false);
    let r = t.put("/v1/shop/_collections/c", &key, schema).await;
    assert_eq!(r.status, StatusCode::OK);
    let r = t
        .patch(
            "/v1/admin/apps/shop",
            &admin,
            json!({ "description": "Shop" }),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(t.backend.commit_count("apps/shop"), commits);
}

#[tokio::test]
async fn names_are_validated_for_the_admin_token_too() {
    let t = TestApp::new();
    let admin = t.admin.clone();
    for uri in [
        "/v1/Bad.Name/c/x",
        "/v1/Bad.Name/c",
        "/v1/Bad.Name/c/x/_history",
        "/v1/Bad.Name/_collections",
        "/v1/Bad.Name/_collections/c",
    ] {
        let r = t.get(uri, &admin).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{uri}: {:?}", r.body);
        assert_eq!(r.code(), "invalid_name", "{uri}");
    }
    let r = t.delete("/v1/admin/apps/shop", &admin).await;
    assert_eq!(r.code(), "confirmation_required");
    assert!(
        r.body["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("Deleting an application cannot be undone"),
        "{:?}",
        r.body
    );
}

#[tokio::test]
async fn history_timestamps_are_utc_seconds() {
    let t = TestApp::new();
    let key = t.create_app("shop").await;
    t.put("/v1/shop/c/x", &key, json!({ "n": 1 })).await;
    let r = t.get("/v1/shop/c/x/_history", &key).await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
    let ts = r.body["data"][0]["timestamp"].as_str().unwrap();
    assert!(ts.len() == 20 && ts.ends_with('Z'), "{ts}");
}

#[tokio::test]
async fn a_collection_too_large_to_list_is_reported_as_such() {
    use cairn::backend::BackendError;
    use cairn::backend::memory::Op as BOp;
    let t = TestApp::new();
    let key = t.create_app("shop").await;
    t.backend.inject_fault(
        BOp::ListDir,
        BackendError::DirectoryTooLarge("tree 1234 is truncated".into()),
    );
    let r = t.get("/v1/shop/c", &key).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.body);
    assert_eq!(r.code(), "collection_too_large");
    assert!(!r.body.to_string().contains("1234"), "no upstream detail");
}
