//! Authentication, authorization, isolation between applications, and rate limiting.

mod common;

use axum::http::StatusCode;
use common::TestApp;
use serde_json::json;

#[tokio::test]
async fn requests_without_or_with_bad_credentials_are_refused() {
    let t = TestApp::new();
    let key = t.create_app("shop").await;
    t.put("/v1/shop/c/x", &key, json!({})).await;

    let r = t.req("GET", "/v1/shop/c/x", None, None, &[]).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.code(), "unauthorized");

    for bad in [
        "nope",
        "ck_0123456789abcdef_short",
        &format!("{}x", &key[..key.len() - 1]),
        &key.to_uppercase(),
    ] {
        let r = t.get("/v1/shop/c/x", bad).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{bad}");
    }

    // X-API-Key works as well as Authorization: Bearer.
    let r = t
        .req("GET", "/v1/shop/c/x", None, None, &[("x-api-key", &key)])
        .await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn keys_cannot_reach_other_applications() {
    let t = TestApp::new();
    let shop = t.create_app("shop").await;
    let blog = t.create_app("blog").await;
    t.put("/v1/blog/posts/p", &blog, json!({ "secret": true }))
        .await;

    let r = t.get("/v1/blog/posts/p", &shop).await;
    assert_eq!(
        r.status,
        StatusCode::UNAUTHORIZED,
        "a shop key is simply not a blog key"
    );
    let r = t.put("/v1/blog/posts/p", &shop, json!({})).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    // Unknown applications look exactly like a bad key (no existence oracle).
    let r = t.get("/v1/ghost/c/x", &shop).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.code(), "unauthorized");
}

#[tokio::test]
async fn app_keys_cannot_use_admin_routes() {
    let t = TestApp::new();
    let key = t.create_app("shop").await;
    for (m, uri) in [
        ("GET", "/v1/admin/apps"),
        ("GET", "/v1/admin/status"),
        ("GET", "/v1/admin/apps/shop"),
    ] {
        let r = t.req(m, uri, Some(&key), None, &[]).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{uri}");
    }
    let r = t
        .post("/v1/admin/apps", &key, json!({ "name": "evil" }))
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = t.delete("/v1/admin/apps/shop?confirm=shop", &key).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn permissions_are_enforced() {
    let t = TestApp::new();
    let admin_key = t.create_app("shop").await;
    t.put("/v1/shop/orders/o1", &admin_key, json!({ "total": 5 }))
        .await;

    let reader = t.key("shop", &["read"], None).await;
    let writer = t.key("shop", &["read", "write"], None).await;
    let deleter = t.key("shop", &["delete"], None).await;

    assert_eq!(
        t.get("/v1/shop/orders/o1", &reader).await.status,
        StatusCode::OK
    );
    assert_eq!(
        t.get("/v1/shop/orders", &reader).await.status,
        StatusCode::OK
    );
    let r = t.put("/v1/shop/orders/o1", &reader, json!({})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.code(), "forbidden");
    assert_eq!(
        t.delete("/v1/shop/orders/o1", &reader).await.status,
        StatusCode::FORBIDDEN
    );

    assert_eq!(
        t.patch("/v1/shop/orders/o1", &writer, json!({ "total": 6 }))
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        t.delete("/v1/shop/orders/o1", &writer).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.get("/v1/shop/orders/o1", &deleter).await.status,
        StatusCode::FORBIDDEN
    );

    // Only app-admin keys manage keys and schemas.
    assert_eq!(
        t.get("/v1/shop/_keys", &writer).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.post(
            "/v1/shop/_keys",
            &writer,
            json!({ "name": "x", "permissions": ["admin"] })
        )
        .await
        .status,
        StatusCode::FORBIDDEN,
        "no privilege escalation"
    );
    assert_eq!(
        t.put(
            "/v1/shop/_collections/orders",
            &writer,
            json!({ "schema": null })
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.get("/v1/shop/_keys", &admin_key).await.status,
        StatusCode::OK
    );

    // A batch is refused as a whole if any operation is not permitted.
    let r = t
        .post(
            "/v1/shop/_batch",
            &writer,
            json!({ "operations": [
                { "op": "put", "collection": "orders", "id": "o2", "data": {} },
                { "op": "delete", "collection": "orders", "id": "o1" },
            ]}),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.body["error"]["details"]["operation"], 1);
    assert_eq!(
        t.get("/v1/shop/orders/o2", &reader).await.status,
        StatusCode::NOT_FOUND
    );

    assert_eq!(
        t.delete("/v1/shop/orders/o1", &deleter).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn collection_scoped_keys() {
    let t = TestApp::new();
    let admin_key = t.create_app("shop").await;
    t.put("/v1/shop/orders/o1", &admin_key, json!({})).await;
    t.put("/v1/shop/users/u1", &admin_key, json!({})).await;
    let scoped = t.key("shop", &["read", "write"], Some(&["orders"])).await;

    assert_eq!(
        t.get("/v1/shop/orders/o1", &scoped).await.status,
        StatusCode::OK
    );
    assert_eq!(
        t.get("/v1/shop/users/u1", &scoped).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.get("/v1/shop/users", &scoped).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.put("/v1/shop/users/u2", &scoped, json!({})).await.status,
        StatusCode::FORBIDDEN
    );
    // The collection list only shows what the key may see.
    let r = t.get("/v1/shop/_collections", &scoped).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["data"].as_array().unwrap().len(), 1);
    // App-wide routes are off limits.
    assert_eq!(
        t.get("/v1/shop", &scoped).await.status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn key_lifecycle_revocation_and_expiry() {
    let t = TestApp::new();
    let admin_key = t.create_app("shop").await;
    let r = t
        .post(
            "/v1/shop/_keys",
            &admin_key,
            json!({ "name": "ci", "permissions": ["read", "read", "write"] }),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let secret = r.body["data"]["secret"].as_str().unwrap().to_string();
    let id = r.body["data"]["id"].as_str().unwrap().to_string();
    assert!(secret.starts_with(&format!("ck_{id}_")));
    assert_eq!(
        r.body["data"]["permissions"],
        json!(["read", "write"]),
        "deduplicated"
    );

    // Listing never reveals secrets or hashes.
    let r = t.get("/v1/shop/_keys", &admin_key).await;
    let listing = r.body.to_string();
    assert!(!listing.contains(&secret));
    assert!(!listing.contains("hash"));
    assert_eq!(r.body["meta"]["total"], 2);

    assert_eq!(t.get("/v1/shop/c", &secret).await.status, StatusCode::OK);
    let r = t.delete(&format!("/v1/shop/_keys/{id}"), &admin_key).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["data"]["active"], false);
    let r = t.get("/v1/shop/c", &secret).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert!(
        r.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("revoked")
    );

    assert_eq!(
        t.delete("/v1/shop/_keys/0000000000000000", &admin_key)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        t.delete("/v1/shop/_keys/not-an-id", &admin_key)
            .await
            .status,
        StatusCode::BAD_REQUEST
    );

    // Expiry must be in the future and is enforced.
    let r = t
        .post(
            "/v1/shop/_keys",
            &admin_key,
            json!({ "name": "old", "permissions": ["read"], "expiresAt": "2000-01-01T00:00:00Z" }),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let soon = (chrono::Utc::now() + chrono::Duration::milliseconds(300)).to_rfc3339();
    let r = t
        .post(
            "/v1/shop/_keys",
            &admin_key,
            json!({ "name": "brief", "permissions": ["read"], "expiresAt": soon }),
        )
        .await;
    let brief = r.body["data"]["secret"].as_str().unwrap().to_string();
    assert_eq!(t.get("/v1/shop/c", &brief).await.status, StatusCode::OK);
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert_eq!(
        t.get("/v1/shop/c", &brief).await.status,
        StatusCode::UNAUTHORIZED
    );

    // Bad key requests.
    for body in [
        json!({ "name": "x", "permissions": [] }),
        json!({ "name": "x", "permissions": ["superuser"] }),
        json!({ "name": "", "permissions": ["read"] }),
        json!({ "name": "x", "permissions": ["read"], "collections": [] }),
        json!({ "name": "x", "permissions": ["read"], "collections": ["Bad Name"] }),
    ] {
        let r = t.post("/v1/shop/_keys", &admin_key, body.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}");
    }
}

#[tokio::test]
async fn admin_token_works_everywhere_and_is_compared_safely() {
    let t = TestApp::new();
    t.create_app("shop").await;
    let admin = t.admin.clone();
    assert_eq!(
        t.put("/v1/shop/c/x", &admin, json!({})).await.status,
        StatusCode::CREATED
    );
    assert_eq!(t.get("/v1/shop/_keys", &admin).await.status, StatusCode::OK);
    let almost = format!("{}x", &admin[..admin.len() - 1]);
    assert_eq!(
        t.get("/v1/admin/apps", &almost).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn per_key_rate_limit() {
    let mut cfg = cairn::config::Config::for_tests();
    cfg.rate.per_key_per_min = 5;
    let t = TestApp::with_config(cfg);
    let admin_key = t.create_app("shop").await;
    let key = t.key("shop", &["read"], None).await;
    for i in 0..5 {
        let r = t.get("/v1/shop/c", &key).await;
        assert_eq!(r.status, StatusCode::OK, "request {i}");
        assert_eq!(r.header("x-ratelimit-limit").as_deref(), Some("5"));
    }
    let r = t.get("/v1/shop/c", &key).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.code(), "rate_limited");
    assert!(r.header("retry-after").is_some());
    // Other keys have their own budget.
    assert_eq!(t.get("/v1/shop/c", &admin_key).await.status, StatusCode::OK);
}

#[tokio::test]
async fn write_budget_per_application() {
    let mut cfg = cairn::config::Config::for_tests();
    cfg.rate.writes_per_app_per_min = 3;
    let t = TestApp::with_config(cfg);
    let key = t.create_app("shop").await;
    for i in 0..3 {
        assert_eq!(
            t.put(&format!("/v1/shop/c/r{i}"), &key, json!({}))
                .await
                .status,
            StatusCode::CREATED
        );
    }
    let r = t.put("/v1/shop/c/r9", &key, json!({})).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    // Reads are not charged against the write budget.
    assert_eq!(t.get("/v1/shop/c", &key).await.status, StatusCode::OK);
}

#[tokio::test]
async fn repeated_auth_failures_from_one_ip_are_throttled() {
    let mut cfg = cairn::config::Config::for_tests();
    cfg.rate.auth_failures_per_ip_per_min = 3;
    let t = TestApp::with_config(cfg);
    let key = t.create_app("shop").await;
    let ip = [("x-real-ip", "203.0.113.9")];
    for _ in 0..3 {
        let r = t
            .req(
                "GET",
                "/v1/shop/c",
                Some("ck_0123456789abcdef_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
                None,
                &ip,
            )
            .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    }
    // Even a correct key is refused from that address until the budget refills.
    let r = t.req("GET", "/v1/shop/c", Some(&key), None, &ip).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    // Other addresses are unaffected.
    let r = t
        .req(
            "GET",
            "/v1/shop/c",
            Some(&key),
            None,
            &[("x-real-ip", "198.51.100.1")],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn credentials_are_checked_before_the_body() {
    let mut cfg = cairn::config::Config::for_tests();
    cfg.rate.auth_failures_per_ip_per_min = 5;
    let t = TestApp::with_config(cfg);
    let key = t.create_app("shop").await;
    let bad = "ck_0123456789abcdef_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let ip = [("x-real-ip", "203.0.113.7")];
    // No body at all: answering 400 or 415 would let a caller without a key probe
    // the route, and would not count against the address's failure budget.
    for (method, uri) in [
        ("POST", "/v1/shop/c"),
        ("PUT", "/v1/shop/c/x"),
        ("PATCH", "/v1/shop/c/x"),
        ("POST", "/v1/shop/_batch"),
        ("DELETE", "/v1/shop/c/x"),
    ] {
        let r = t.req(method, uri, Some(bad), None, &ip).await;
        assert_eq!(
            r.status,
            StatusCode::UNAUTHORIZED,
            "{method} {uri}: {:?}",
            r.body
        );
    }
    let r = t.req("GET", "/v1/shop/c", Some(&key), None, &ip).await;
    assert_eq!(
        r.status,
        StatusCode::TOO_MANY_REQUESTS,
        "all five were counted"
    );
    // With a valid key the same request reaches body validation.
    let r = t.req("POST", "/v1/shop/c", Some(&key), None, &[]).await;
    assert!(r.status.is_client_error() && r.status != StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn refusals_name_the_permission_and_the_operation() {
    let t = TestApp::new();
    t.create_app("shop").await;
    let reader = t.key("shop", &["read"], None).await;
    let r = t
        .post("/v1/shop/products", &reader, json!({ "a": 1 }))
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(
        r.body["error"]["message"],
        "This key does not have 'write' permission on collection 'products'"
    );
    // The first operation of a batch carries its index like every other one.
    let r = t
        .post(
            "/v1/shop/_batch",
            &reader,
            json!({ "operations": [{ "op": "create", "collection": "products", "data": {} }] }),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.body["error"]["details"]["operation"], 0);
}

#[tokio::test]
async fn disabled_rate_limits_send_no_rate_headers() {
    let mut cfg = cairn::config::Config::for_tests();
    cfg.rate.per_key_per_min = 0;
    let t = TestApp::with_config(cfg);
    let key = t.create_app("shop").await;
    let r = t.get("/v1/shop/c", &key).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.header("x-ratelimit-limit"), None);
    assert_eq!(r.header("x-ratelimit-remaining"), None);
}

#[tokio::test]
async fn expired_keys_do_not_count_as_active() {
    use cairn::backend::Change;
    let t = TestApp::new();
    t.create_app("shop").await;
    t.key("shop", &["read"], None).await;
    let admin = t.admin.clone();
    let count = |r: common::Resp| r.body["data"]["keyCount"].as_u64().unwrap();
    let before = count(t.get("/v1/admin/apps/shop", &admin).await);
    // Expire the second key in storage.
    let text = t.backend.raw_file("apps/shop", "_app.json").unwrap();
    let mut doc: serde_json::Value = serde_json::from_str(&text).unwrap();
    doc["keys"][1]["expiresAt"] = json!("2020-01-01T00:00:00Z");
    t.backend.external_commit(
        "apps/shop",
        &[Change::Put {
            path: "_app.json".into(),
            text: serde_json::to_string_pretty(&doc).unwrap(),
        }],
    );
    assert_eq!(
        count(t.get("/v1/admin/apps/shop", &admin).await),
        before - 1
    );
}
