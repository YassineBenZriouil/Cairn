//! Route handlers. Each one: authenticate and authorize, parse and validate input,
//! call the engine, shape the response.

use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

use super::{AppState, bearer, client_ip, data, data_with_meta, record_rate};
use crate::engine::model::{Permission, Principal, RecordView};
use crate::engine::{
    CreateAppRequest, CreateKeyRequest, Ctx, Op, Outcome, Precondition, Store, normalize_etag,
    query,
};
use crate::error::{ApiError, ApiResult};

type Res = Result<Response, ApiError>;

// ----- auth --------------------------------------------------------------------------------

/// What a route acts on, for authorization.
#[derive(Clone, Copy)]
enum Scope<'s> {
    /// The whole application (app-wide routes; collection-scoped keys are refused).
    App,
    /// One collection.
    Collection(&'s str),
    /// Any collection the key can see (the route filters its output).
    AnyCollection,
    /// Authentication only: the route checks each operation itself (batch).
    Operations,
}

/// Authenticate the caller and check they may exercise `perm` on `app` within `scope`.
/// `app == None` marks an admin-only route.
async fn authorize<'a>(
    state: &'a AppState,
    headers: &HeaderMap,
    app: Option<&str>,
    perm: Permission,
    collection: Option<&str>,
) -> ApiResult<(&'a Store, Principal)> {
    let scope = match collection {
        Some(c) => Scope::Collection(c),
        None => Scope::App,
    };
    authorize_scope(state, headers, app, perm, scope).await
}

async fn authorize_scope<'a>(
    state: &'a AppState,
    headers: &HeaderMap,
    app: Option<&str>,
    perm: Permission,
    scope: Scope<'_>,
) -> ApiResult<(&'a Store, Principal)> {
    let store = state.store()?;
    let cfg = store.config();
    let limiter = &state.0.limiter;
    let fail_key = format!("authfail:{}", client_ip(headers));
    let fail_budget = cfg.rate.auth_failures_per_ip_per_min;
    if let Some(wait) = limiter.peek_exhausted(&fail_key, fail_budget) {
        return Err(ApiError::rate_limited(wait));
    }
    let Some(token) = bearer(headers).filter(|t| !t.is_empty()) else {
        return Err(ApiError::unauthorized(
            "Missing credentials: send 'Authorization: Bearer <key>' or 'X-API-Key: <key>'",
        ));
    };
    if token.len() > 512 {
        limiter.check(&fail_key, fail_budget);
        return Err(ApiError::unauthorized("Invalid API key"));
    }
    let principal = match store.authenticate(app, &token).await {
        Ok(p) => p,
        Err(e) => {
            if e.status == StatusCode::UNAUTHORIZED {
                limiter.check(&fail_key, fail_budget);
            }
            return Err(e);
        }
    };
    let allowed = match (app, scope) {
        (None, _) => principal == Principal::Admin,
        (Some(a), Scope::App) => principal.allows(a, perm, None),
        (Some(a), Scope::Collection(c)) => principal.allows(a, perm, Some(c)),
        (Some(a), Scope::AnyCollection) => principal.allows_some_collection(a, perm),
        // `authenticate` only returns the admin or a key of this application.
        (Some(_), Scope::Operations) => true,
    };
    if !allowed {
        let on = match scope {
            Scope::Collection(c) => format!("collection '{c}'"),
            _ => "this application".to_string(),
        };
        return Err(ApiError::forbidden(format!(
            "This key does not have '{}' permission on {on}",
            perm.as_str()
        )));
    }
    if let Principal::Key { key_id, .. } = &principal {
        let d = limiter.check(&format!("key:{key_id}"), cfg.rate.per_key_per_min);
        record_rate(d.limit, d.remaining);
        if !d.allowed {
            return Err(ApiError::rate_limited(d.retry_after));
        }
    }
    Ok((store, principal))
}

/// Per-application write budget, protecting the GitHub content-creation quota.
fn charge_write(state: &AppState, store: &Store, app: &str) -> ApiResult<()> {
    let d = state.0.limiter.check(
        &format!("write:{app}"),
        store.config().rate.writes_per_app_per_min,
    );
    if d.allowed {
        Ok(())
    } else {
        Err(ApiError::rate_limited(d.retry_after))
    }
}

fn ctx(principal: &Principal) -> Ctx {
    Ctx {
        actor: principal.actor(),
        request_id: super::request_id(),
    }
}

// ----- body parsing ------------------------------------------------------------------------

fn json_body(headers: &HeaderMap, body: Result<Bytes, BytesRejection>) -> ApiResult<Value> {
    let bytes = body.map_err(|e| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::payload_too_large("The request body is too large")
        } else {
            ApiError::bad_request("Could not read the request body")
        }
    })?;
    if let Some(ct) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        && !ct.to_ascii_lowercase().contains("json")
    {
        return Err(ApiError::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "Send the body as JSON with 'Content-Type: application/json'",
        ));
    }
    if bytes.is_empty() {
        return Err(ApiError::bad_request(
            "The request body is empty; send a JSON object",
        ));
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_json",
            format!("The request body is not valid JSON: {e}"),
        )
    })
}

fn typed_body<T: serde::de::DeserializeOwned>(
    headers: &HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> ApiResult<T> {
    let value = json_body(headers, body)?;
    serde_json::from_value(value)
        .map_err(|e| ApiError::bad_request(format!("Invalid request body: {e}")))
}

fn precondition(headers: &HeaderMap) -> ApiResult<Precondition> {
    let get = |h: header::HeaderName| headers.get(h).and_then(|v| v.to_str().ok());
    Precondition::from_headers(get(header::IF_MATCH), get(header::IF_NONE_MATCH))
}

fn require_confirm(params: &HashMap<String, String>, expected: &str, what: &str) -> ApiResult<()> {
    if params.get("confirm").map(String::as_str) == Some(expected) {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "confirmation_required",
            format!(
                "Deleting {what} cannot be undone through the API; repeat the request with ?confirm={expected}"
            ),
        ))
    }
}

fn record_response(status: StatusCode, record: &RecordView) -> Response {
    let mut resp = data(status, serde_json::to_value(record).expect("serializable"));
    if let Ok(v) = HeaderValue::from_str(&format!("\"{}\"", record.etag)) {
        resp.headers_mut().insert(header::ETAG, v);
    }
    resp
}

fn outcome_json(op: &str, outcome: &Outcome) -> Value {
    match outcome {
        Outcome::Written { record, created } => {
            json!({ "op": op, "status": if *created { 201 } else { 200 }, "record": record })
        }
        Outcome::Deleted { collection, id } => {
            json!({ "op": op, "status": 200, "collection": collection, "id": id, "deleted": true })
        }
    }
}

// ----- service -----------------------------------------------------------------------------

pub async fn root() -> Response {
    data(
        StatusCode::OK,
        json!({
            "name": "Cairn",
            "description": "A JSON document database stored in a private GitHub repository",
            "version": env!("CARGO_PKG_VERSION"),
            "api": "/v1",
            "health": "/v1/health",
        }),
    )
}

pub async fn health(State(state): State<AppState>) -> Res {
    state.store()?;
    Ok(data(
        StatusCode::OK,
        json!({ "status": "ok", "version": env!("CARGO_PKG_VERSION") }),
    ))
}

pub async fn not_found() -> ApiError {
    ApiError::not_found(
        "route_not_found",
        "No route matches this path; see /v1 for the API",
    )
}

pub async fn method_not_allowed() -> ApiError {
    ApiError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        "method_not_allowed",
        "This route does not support that method",
    )
}

// ----- admin -------------------------------------------------------------------------------

pub async fn admin_status(State(state): State<AppState>, headers: HeaderMap) -> Res {
    let (store, _) = authorize(&state, &headers, None, Permission::Admin, None).await?;
    let backend = store.backend().status().await;
    let cfg = store.config();
    Ok(data(
        StatusCode::OK,
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "backend": backend,
            "config": {
                "branchPrefix": cfg.branch_prefix,
                "authCacheTtlMs": cfg.auth_cache_ttl.as_millis() as u64,
                "readCacheTtlMs": cfg.read_cache_ttl.as_millis() as u64,
                "maxRecordBytes": cfg.limits.max_record_bytes,
                "maxBatchOps": cfg.limits.max_batch_ops,
                "maxScan": cfg.limits.max_scan,
                "rateLimits": {
                    "perKeyPerMin": cfg.rate.per_key_per_min,
                    "writesPerAppPerMin": cfg.rate.writes_per_app_per_min,
                    "authFailuresPerIpPerMin": cfg.rate.auth_failures_per_ip_per_min,
                },
                "corsOrigins": cfg.cors_origins,
            }
        }),
    ))
}

pub async fn list_apps(State(state): State<AppState>, headers: HeaderMap) -> Res {
    let (store, _) = authorize(&state, &headers, None, Permission::Admin, None).await?;
    let apps = store.list_apps().await?;
    Ok(data_with_meta(json!(apps), json!({ "total": apps.len() })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateAppBody {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default = "yes")]
    create_key: bool,
}

fn yes() -> bool {
    true
}

pub async fn create_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Res {
    let (store, principal) = authorize(&state, &headers, None, Permission::Admin, None).await?;
    let b: CreateAppBody = typed_body(&headers, body)?;
    let (app, key) = store
        .create_app(
            CreateAppRequest {
                name: b.name,
                description: b.description,
                issue_key: b.create_key,
            },
            &ctx(&principal),
        )
        .await?;
    let mut resp = data(StatusCode::CREATED, json!({ "app": app, "key": key }));
    if let Ok(v) = HeaderValue::from_str(&format!("/v1/{}", app.name)) {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    Ok(resp)
}

pub async fn admin_get_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(app): Path<String>,
) -> Res {
    let (store, _) = authorize(&state, &headers, None, Permission::Admin, None).await?;
    Ok(data(StatusCode::OK, json!(store.get_app(&app).await?)))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateAppBody {
    description: String,
}

pub async fn update_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(app): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Res {
    let (store, principal) = authorize(&state, &headers, None, Permission::Admin, None).await?;
    let b: UpdateAppBody = typed_body(&headers, body)?;
    Ok(data(
        StatusCode::OK,
        json!(
            store
                .update_app(&app, b.description, &ctx(&principal))
                .await?
        ),
    ))
}

pub async fn delete_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(app): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Res {
    let (store, _) = authorize(&state, &headers, None, Permission::Admin, None).await?;
    require_confirm(&params, &app, "an application")?;
    let tag = store.delete_app(&app).await?;
    Ok(data(
        StatusCode::OK,
        json!({ "name": app, "deleted": true, "archiveTag": tag }),
    ))
}

// ----- application -------------------------------------------------------------------------

pub async fn get_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(app): Path<String>,
) -> Res {
    let (store, _) = authorize(&state, &headers, Some(&app), Permission::Read, None).await?;
    Ok(data(StatusCode::OK, json!(store.get_app(&app).await?)))
}

pub async fn list_keys(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(app): Path<String>,
) -> Res {
    let (store, _) = authorize(&state, &headers, Some(&app), Permission::Admin, None).await?;
    let keys = store.list_keys(&app).await?;
    Ok(data_with_meta(json!(keys), json!({ "total": keys.len() })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateKeyBody {
    name: String,
    permissions: Vec<Permission>,
    #[serde(default)]
    collections: Option<Vec<String>>,
    #[serde(default)]
    expires_at: Option<String>,
}

pub async fn create_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(app): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Res {
    let (store, principal) =
        authorize(&state, &headers, Some(&app), Permission::Admin, None).await?;
    let b: CreateKeyBody = typed_body(&headers, body)?;
    let issued = store
        .create_key(
            &app,
            CreateKeyRequest {
                name: b.name,
                permissions: b.permissions,
                collections: b.collections,
                expires_at: b.expires_at,
            },
            &ctx(&principal),
        )
        .await?;
    Ok(data(StatusCode::CREATED, json!(issued)))
}

pub async fn revoke_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((app, key_id)): Path<(String, String)>,
) -> Res {
    let (store, principal) =
        authorize(&state, &headers, Some(&app), Permission::Admin, None).await?;
    Ok(data(
        StatusCode::OK,
        json!(store.revoke_key(&app, &key_id, &ctx(&principal)).await?),
    ))
}

// ----- collections -------------------------------------------------------------------------

pub async fn list_collections(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(app): Path<String>,
) -> Res {
    let (store, principal) = authorize_scope(
        &state,
        &headers,
        Some(&app),
        Permission::Read,
        Scope::AnyCollection,
    )
    .await?;
    let mut cols = store.list_collections(&app).await?;
    if let Principal::Key {
        collections: Some(allowed),
        ..
    } = &principal
    {
        cols.retain(|c| allowed.contains(&c.name));
    }
    Ok(data_with_meta(json!(cols), json!({ "total": cols.len() })))
}

pub async fn get_collection(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((app, collection)): Path<(String, String)>,
) -> Res {
    let (store, _) = authorize(
        &state,
        &headers,
        Some(&app),
        Permission::Read,
        Some(&collection),
    )
    .await?;
    Ok(data(
        StatusCode::OK,
        json!(store.get_collection(&app, &collection).await?),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PutCollectionBody {
    #[serde(default)]
    schema: Option<Value>,
}

pub async fn put_collection(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((app, collection)): Path<(String, String)>,
    body: Result<Bytes, BytesRejection>,
) -> Res {
    let (store, principal) = authorize(
        &state,
        &headers,
        Some(&app),
        Permission::Admin,
        Some(&collection),
    )
    .await?;
    let b: PutCollectionBody = typed_body(&headers, body)?;
    charge_write(&state, store, &app)?;
    let schema = b.schema.filter(|s| !s.is_null());
    Ok(data(
        StatusCode::OK,
        json!(
            store
                .put_collection(&app, &collection, schema, &ctx(&principal))
                .await?
        ),
    ))
}

pub async fn delete_collection(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((app, collection)): Path<(String, String)>,
    Query(params): Query<HashMap<String, String>>,
) -> Res {
    let (store, principal) = authorize(
        &state,
        &headers,
        Some(&app),
        Permission::Admin,
        Some(&collection),
    )
    .await?;
    require_confirm(&params, &collection, "a collection")?;
    charge_write(&state, store, &app)?;
    let n = store
        .delete_collection(&app, &collection, &ctx(&principal))
        .await?;
    Ok(data(
        StatusCode::OK,
        json!({ "name": collection, "deleted": true, "recordsDeleted": n }),
    ))
}

// ----- records -----------------------------------------------------------------------------

pub async fn list_records(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((app, collection)): Path<(String, String)>,
    RawQuery(raw): RawQuery,
) -> Res {
    let (store, _) = authorize(
        &state,
        &headers,
        Some(&app),
        Permission::Read,
        Some(&collection),
    )
    .await?;
    let limits = &store.config().limits;
    let q = query::parse(raw.as_deref(), limits.default_page, limits.max_page)?;
    let page = store.list_records(&app, &collection, &q).await?;
    Ok(data_with_meta(
        json!(page.records),
        json!({ "total": page.total, "limit": q.limit, "nextCursor": page.next_cursor }),
    ))
}

pub async fn get_record(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((app, collection, id)): Path<(String, String, String)>,
) -> Res {
    let (store, _) = authorize(
        &state,
        &headers,
        Some(&app),
        Permission::Read,
        Some(&collection),
    )
    .await?;
    let record = store.get_record(&app, &collection, &id).await?;
    let inm = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok());
    if inm.is_some_and(|v| {
        v.split(',')
            .any(|t| normalize_etag(t) == record.etag || t.trim() == "*")
    }) {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        if let Ok(v) = HeaderValue::from_str(&format!("\"{}\"", record.etag)) {
            resp.headers_mut().insert(header::ETAG, v);
        }
        return Ok(resp);
    }
    Ok(record_response(StatusCode::OK, &record))
}

/// One record write. The credential is checked before `op` reads the body or the
/// precondition headers, so an unauthenticated request is a 401 whatever it carries.
async fn write_one(
    state: &AppState,
    headers: &HeaderMap,
    app: &str,
    collection: &str,
    perm: Permission,
    op: impl FnOnce() -> ApiResult<Op>,
) -> ApiResult<Outcome> {
    let (store, principal) = authorize(state, headers, Some(app), perm, Some(collection)).await?;
    let op = op()?;
    charge_write(state, store, app)?;
    let mut out = store.transact(app, vec![op], &ctx(&principal)).await?;
    Ok(out.remove(0))
}

pub async fn create_record(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((app, collection)): Path<(String, String)>,
    body: Result<Bytes, BytesRejection>,
) -> Res {
    let outcome = write_one(
        &state,
        &headers,
        &app,
        &collection,
        Permission::Write,
        || {
            Ok(Op::Create {
                collection: collection.clone(),
                id: None,
                data: json_body(&headers, body)?,
            })
        },
    )
    .await?;
    let Outcome::Written { record, .. } = outcome else {
        unreachable!("create writes")
    };
    let mut resp = record_response(StatusCode::CREATED, &record);
    if let Ok(v) = HeaderValue::from_str(&format!("/v1/{app}/{}/{}", record.collection, record.id))
    {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    Ok(resp)
}

pub async fn put_record(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((app, collection, id)): Path<(String, String, String)>,
    body: Result<Bytes, BytesRejection>,
) -> Res {
    let outcome = write_one(
        &state,
        &headers,
        &app,
        &collection,
        Permission::Write,
        || {
            Ok(Op::Put {
                data: json_body(&headers, body)?,
                precondition: precondition(&headers)?,
                collection: collection.clone(),
                id,
            })
        },
    )
    .await?;
    let Outcome::Written { record, created } = outcome else {
        unreachable!("put writes")
    };
    Ok(record_response(
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        &record,
    ))
}

pub async fn patch_record(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((app, collection, id)): Path<(String, String, String)>,
    body: Result<Bytes, BytesRejection>,
) -> Res {
    let outcome = write_one(
        &state,
        &headers,
        &app,
        &collection,
        Permission::Write,
        || {
            Ok(Op::Patch {
                patch: json_body(&headers, body)?,
                precondition: precondition(&headers)?,
                collection: collection.clone(),
                id,
            })
        },
    )
    .await?;
    let Outcome::Written { record, .. } = outcome else {
        unreachable!("patch writes")
    };
    Ok(record_response(StatusCode::OK, &record))
}

pub async fn delete_record(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((app, collection, id)): Path<(String, String, String)>,
) -> Res {
    write_one(
        &state,
        &headers,
        &app,
        &collection,
        Permission::Delete,
        || {
            Ok(Op::Delete {
                precondition: precondition(&headers)?,
                collection: collection.clone(),
                id: id.clone(),
            })
        },
    )
    .await?;
    Ok(data(
        StatusCode::OK,
        json!({ "collection": collection, "id": id, "deleted": true }),
    ))
}

pub async fn record_history(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((app, collection, id)): Path<(String, String, String)>,
    Query(params): Query<HashMap<String, String>>,
) -> Res {
    let (store, _) = authorize(
        &state,
        &headers,
        Some(&app),
        Permission::Read,
        Some(&collection),
    )
    .await?;
    let limit = match params.get("limit") {
        Some(l) => l
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=100).contains(n))
            .ok_or_else(|| ApiError::bad_request("limit must be between 1 and 100"))?,
        None => 20,
    };
    let history = store.record_history(&app, &collection, &id, limit).await?;
    Ok(data_with_meta(
        json!(history),
        json!({ "total": history.len() }),
    ))
}

// ----- batch -------------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchBody {
    operations: Vec<BatchOp>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BatchOp {
    op: String,
    collection: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    data: Option<Value>,
    #[serde(default)]
    if_match: Option<String>,
    #[serde(default)]
    if_none_match: Option<String>,
}

pub async fn batch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(app): Path<String>,
    body: Result<Bytes, BytesRejection>,
) -> Res {
    let (store, principal) = authorize_scope(
        &state,
        &headers,
        Some(&app),
        Permission::Write,
        Scope::Operations,
    )
    .await?;
    let b: BatchBody = typed_body(&headers, body)?;
    let mut ops = Vec::with_capacity(b.operations.len());
    let mut kinds = Vec::with_capacity(b.operations.len());
    for (i, o) in b.operations.into_iter().enumerate() {
        let bad = |m: &str| {
            ApiError::bad_request(format!("operations[{i}]: {m}"))
                .with_details(json!({ "operation": i }))
        };
        let pre = Precondition::from_headers(o.if_match.as_deref(), o.if_none_match.as_deref())
            .map_err(|e| bad(&e.message))?;
        let need_id = || o.id.clone().ok_or_else(|| bad("'id' is required"));
        let need_data = || o.data.clone().ok_or_else(|| bad("'data' is required"));
        let op = match o.op.as_str() {
            "create" => {
                if pre != Precondition::None {
                    return Err(bad("create does not take ifMatch/ifNoneMatch"));
                }
                Op::Create {
                    collection: o.collection.clone(),
                    id: o.id.clone(),
                    data: need_data()?,
                }
            }
            "put" => Op::Put {
                collection: o.collection.clone(),
                id: need_id()?,
                data: need_data()?,
                precondition: pre,
            },
            "patch" => Op::Patch {
                collection: o.collection.clone(),
                id: need_id()?,
                patch: need_data()?,
                precondition: pre,
            },
            "delete" => {
                if o.data.is_some() {
                    return Err(bad("delete does not take 'data'"));
                }
                Op::Delete {
                    collection: o.collection.clone(),
                    id: need_id()?,
                    precondition: pre,
                }
            }
            other => {
                return Err(bad(&format!(
                    "unknown op '{other}'; use create, put, patch or delete"
                )));
            }
        };
        kinds.push(o.op);
        ops.push(op);
    }
    if ops.is_empty() {
        return Err(ApiError::bad_request(
            "A batch needs at least one operation",
        ));
    }
    for (i, op) in ops.iter().enumerate() {
        let perm = op.required_permission();
        if !principal.allows(&app, perm, Some(op_collection(op))) {
            return Err(ApiError::forbidden(format!(
                "operations[{i}]: this key does not have '{}' permission on collection '{}'",
                perm.as_str(),
                op_collection(op)
            ))
            .with_details(json!({ "operation": i })));
        }
    }
    charge_write(&state, store, &app)?;
    let outcomes = store.transact(&app, ops, &ctx(&principal)).await?;
    let results: Vec<Value> = outcomes
        .iter()
        .zip(kinds.iter())
        .map(|(o, k)| outcome_json(k, o))
        .collect();
    Ok(data(StatusCode::OK, json!({ "results": results })))
}

fn op_collection(op: &Op) -> &str {
    match op {
        Op::Create { collection, .. }
        | Op::Put { collection, .. }
        | Op::Patch { collection, .. }
        | Op::Delete { collection, .. } => collection,
    }
}
