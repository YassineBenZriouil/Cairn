# Cairn API reference

This is the complete REST API of Cairn: conventions, every route, the list query grammar, batches, schemas, permissions and error codes.

The examples use three shell variables:

```sh
CAIRN_URL=https://your-project.vercel.app   # or http://127.0.0.1:3000 for `cargo run --example dev`
CAIRN_ADMIN_TOKEN='...'                     # the deployment's admin token
CAIRN_KEY='ck_...'                          # an API key of the application "shop"
```

List examples with `filter[...]` use `curl -g`, so that curl does not treat the brackets as a glob pattern.

## Contents

- [Conventions](#conventions)
  - [Authentication](#authentication)
  - [Requests](#requests)
  - [Responses](#responses)
  - [Names](#names)
  - [Records](#records)
  - [Conditional requests](#conditional-requests)
  - [Rate limits](#rate-limits)
  - [Retrying safely](#retrying-safely)
  - [CORS](#cors)
- [Permissions](#permissions)
- [Routes](#routes)
  - [Service](#service)
  - [Administration](#administration)
  - [Applications and keys](#applications-and-keys)
  - [Collections](#collections)
  - [Records](#records-1)
  - [Batch](#batch)
- [List query grammar](#list-query-grammar)
- [Schema reference](#schema-reference)
- [Error codes](#error-codes)

## Conventions

Every route lives under `/v1`. `GET /` and `GET /v1` return a short description of the service.

### Authentication

Send a credential in one of two headers:

```
Authorization: Bearer <token>
X-API-Key: <token>
```

If both are present, `Authorization: Bearer` wins. `GET /`, `GET /v1` and `GET /v1/health` need no credential. Every other route does.

There are two kinds of credential:

| Credential | Where it comes from | What it can do |
|---|---|---|
| Admin token | The `CAIRN_ADMIN_TOKEN` environment variable | Every route on every application. It is the only credential accepted by `/v1/admin/*`. |
| API key | Issued per application by `POST /v1/admin/apps` or `POST /v1/{app}/_keys` | The routes its [permissions](#permissions) allow, on its own application only. |

An API key looks like `ck_<id>_<secret>`: `ck_`, a 16-character hex id, `_`, then a 43-character base64url secret. The full key is returned once, when it is created. Cairn stores only an HMAC of it.

A missing credential, an unknown or malformed key, a key of another application, a revoked or expired key, and any credential longer than 512 characters all get `401 unauthorized`. A key presented for an application that does not exist, or whose name is invalid, gets the same `401` as a wrong key, so a caller cannot probe which applications exist.

### Requests

- **Bodies are JSON.** The `Content-Type` header may be omitted. When present it must contain `json` (`application/json` and `application/merge-patch+json` both work); anything else gets `415 unsupported_media_type`. Note that `curl -d` sends `Content-Type: application/x-www-form-urlencoded` unless told otherwise, so always pass `-H 'Content-Type: application/json'` with it.
- **Body size.** At most 4 MiB (4,194,304 bytes), else `413 payload_too_large`. Vercel itself refuses bodies over 4.5 MB before they reach Cairn, with its own `413 FUNCTION_PAYLOAD_TOO_LARGE` response (not the Cairn JSON envelope).
- **Strict control bodies.** The bodies of the admin, key, collection and batch routes reject unknown fields with `400 invalid_request`, so a typo never passes silently. Record bodies are free-form JSON objects.
- **Malformed input.** A body that is not valid JSON gets `400 invalid_json`. An empty body gets `400 invalid_request`.
- **Query strings.** Unknown query parameters are ignored. A query string longer than 8,192 bytes gets `400 invalid_request` on list routes.
- **Order of checks.** Every route checks the credential first, then the permission, then the body and the `If-Match` and `If-None-Match` headers. Without a valid credential the answer is `401`, whatever the body, and a presented credential that is rejected counts against the per-IP failure budget. `POST /_batch` checks the credential, then the body, then each operation's permission.

### Responses

Every response is JSON, except `304 Not Modified` and the `204` CORS preflight, which have no body.

A success wraps its payload in `data`. Lists add `meta`:

```json
{ "data": [ ... ], "meta": { "total": 2, "limit": 50, "nextCursor": null } }
```

An error has this shape:

```json
{
  "error": {
    "code": "precondition_failed",
    "message": "Record 'sku-42' was modified since you read it; fetch it again and retry",
    "requestId": "c79ec056db5661d2",
    "details": { "operation": 1 }
  }
}
```

- `code` is stable and machine-readable. Program against it. All codes are listed under [Error codes](#error-codes).
- `message` is for humans and may change.
- `details` is present only on some errors: schema violations, batch errors and existing records that reject a new schema.
- `requestId` matches the `X-Request-Id` header.

Headers on every response:

| Header | Value |
|---|---|
| `X-Request-Id` | 16 hex characters identifying the request. It also appears in the commit message of every change the request made. |
| `Cache-Control` | `no-store` |
| `X-Content-Type-Options` | `nosniff` |
| `Referrer-Policy` | `no-referrer` |

Record responses add `ETag`. Creations add `Location`. Requests made with an API key add `X-RateLimit-Limit` and `X-RateLimit-Remaining`. `429` and some `503` responses add `Retry-After`.

`HEAD` works on every `GET` route and returns the same headers without a body. An unknown path gets `404 route_not_found`. A known path with an unsupported method gets `405 method_not_allowed`.

### Names

Names come from URLs and become git branch names and file paths, so they are checked against strict rules:

| Name | Rule | Invalid example |
|---|---|---|
| Application | 1 to 63 characters from `a-z 0-9 - _`, starting with a letter or digit. `admin`, `health`, `status`, `v1`, `v2` and `api` are reserved. | `Shop`, `my.app`, `admin` |
| Collection | 1 to 63 characters from `a-z 0-9 - _`, starting with a letter or digit | `Orders`, `_system` |
| Record id | 1 to 128 characters from `A-Z a-z 0-9 - _ .`. It must not start or end with `.`, contain `..`, or end with `.json`. | `.hidden`, `a..b`, `x.json`, `a/b` |
| Key id | Exactly 16 lowercase hex characters | `0123` |

A name that breaks its rule gets `400 invalid_name`. With the admin token this holds on every route. With an API key, an invalid application name gets `401`, like a wrong key ([authentication](#authentication)). A percent-encoded slash (`%2F`) is decoded first and then rejected like any other slash.

Record ids are case-sensitive: `A` and `a` are different records. Two such files collide when an application branch is checked out on a case-insensitive file system (the default on macOS and Windows). A mirror clone, as in the [backup recipe](DEPLOY.md#back-up), checks nothing out and is unaffected. Prefer lowercase ids.

### Records

A record as returned by the API:

```json
{
  "id": "sku-42",
  "collection": "products",
  "version": 2,
  "createdAt": "2026-12-12T18:06:08.254Z",
  "updatedAt": "2026-12-12T18:06:14.925Z",
  "etag": "992f94668ffe2d240e0f2cdb0867d270c47b2459",
  "data": { "name": "Chair", "price": 99, "tags": ["sale"] }
}
```

| Field | Meaning |
|---|---|
| `id` | The record id. `POST` generates one: 26 lowercase characters that sort by creation time, to the millisecond (a ULID in lowercase Crockford base32). |
| `collection` | The collection name. |
| `version` | Starts at 1 and grows by 1 on every write that changes `data`. A write that changes nothing keeps the version. |
| `createdAt`, `updatedAt` | RFC 3339 UTC timestamps with milliseconds, set by the server. |
| `etag` | The git blob id (SHA-1) of the stored file. It changes whenever the record changes. Send it back in `If-Match`. |
| `data` | Your JSON object. It is stored as sent, keys in the order given. |

`data` must be a JSON object. Numbers are stored as 64-bit integers or doubles, so integers beyond the 64-bit range lose precision. The stored file (`data` plus metadata, pretty-printed) may be at most `CAIRN_MAX_RECORD_BYTES` (512 KiB by default), else `413 payload_too_large`.

### Conditional requests

Record responses carry an `ETag` header, the record's `etag` in double quotes:

```
ETag: "992f94668ffe2d240e0f2cdb0867d270c47b2459"
```

| Request | Header | Effect |
|---|---|---|
| `GET` a record | `If-None-Match: "<etag>"` (a comma-separated list is allowed) or `*` | `304 Not Modified` with the `ETag` and no body when a tag matches. Otherwise a normal `200`. |
| `PUT`, `PATCH`, `DELETE` | `If-Match: "<etag>"` | The record must exist with exactly this etag. Otherwise `412 precondition_failed`. |
| `PUT`, `PATCH`, `DELETE` | `If-Match: *` | The record must exist. Otherwise `412 precondition_failed`. |
| `PUT` | `If-None-Match: *` | Create only: `412 precondition_failed` if the record already exists. |

Notes:

- Quotes and a `W/` prefix are ignored when comparing, so `abc`, `"abc"` and `W/"abc"` are the same tag.
- `If-Match` and `If-None-Match` together get `400 invalid_request`. On writes, `If-None-Match` accepts only `*`.
- An `If-Match` on a record that does not exist gets `412`, not `404`. One exception: a `DELETE` whose record another writer deleted while it was being applied answers `200` ([`DELETE`](#delete-v1appcollectionid)).
- Preconditions are checked against the exact state the write replaces: the check and the commit form one compare-and-swap.
- Lists do not support conditional requests.
- In a batch, the same preconditions are the `ifMatch` and `ifNoneMatch` fields of an operation.

### Rate limits

Cairn keeps three token buckets. Each lives in the memory of one function instance, holds a full minute's budget and refills continuously. After a quiet period, up to twice the budget can therefore pass within one minute; after that, the budget per minute:

| Budget | Default | Variable | Counts |
|---|---|---|---|
| Per API key | 600 requests per minute | `CAIRN_RATE_PER_KEY_PER_MIN` | Every request made with that key. The admin token is exempt. |
| Writes per application | 60 per minute | `CAIRN_RATE_WRITES_PER_APP_PER_MIN` | Record writes, batches (one token per batch, whatever its size), and `PUT` or `DELETE` on a collection (one token, however many commits a delete makes), whoever makes them. |
| Failed authentications per client IP | 20 per minute | `CAIRN_RATE_AUTH_FAILURES_PER_IP_PER_MIN` | Each `401` caused by a presented token that is invalid, revoked or expired. A missing credential does not count. |

Exceeding any budget gets `429 rate_limited` with `Retry-After` in whole seconds (at least 1). While a client IP's failure budget is exhausted, every request from that IP to a route that needs a credential gets `429`, even one with a valid credential.

Requests made with an API key carry the state of that key's budget:

```
X-RateLimit-Limit: 600
X-RateLimit-Remaining: 599
```

When `CAIRN_RATE_PER_KEY_PER_MIN` is `0` (disabled), neither header is sent. The other two budgets are not reported in headers.

These limits are per instance. Vercel may run several instances at once, so the effective limit can be a multiple of the configured one. For a hard global limit, add a Vercel Firewall rule ([docs/DEPLOY.md](DEPLOY.md#global-rate-limit-with-the-vercel-firewall)).

GitHub's own limits surface as `503 upstream_rate_limited`. Its `Retry-After` is GitHub's own value, or the time until GitHub's quota resets, or 60 seconds. That wait can be long.

### Retrying safely

Cairn already retries inside a request. When GitHub applied a commit but its answer was lost, the next attempt recognises that commit and answers as the first attempt would have ([ARCHITECTURE.md](ARCHITECTURE.md#retries-after-a-lost-response)). This section is about sending a request again yourself, which makes a new request.

| Response | Did anything change? | What to do |
|---|---|---|
| `429 rate_limited` | No. The request was refused before any work. | Retry after `Retry-After`. |
| `503 write_contention` | Almost certainly not: every attempt lost the race for the branch head. | Retry after `Retry-After` (1 second). |
| `503 upstream_rate_limited` | Almost certainly not: GitHub refused the commit. | Retry after `Retry-After`, which may be long. |
| `503 upstream_unavailable` | Almost certainly not, unless GitHub stayed unreachable throughout. | Reads: retry. Writes: re-read the record first, or rely on idempotency (below). |

"Almost certainly": before a record write or batch answers an error after a commit attempt, Cairn reads the branch once more, and if its commit landed after all (GitHub's answer was lost), it answers success instead. That last look can fail too when GitHub is unreachable or refusing requests, and key, schema and description changes do not take it; in those cases a write that landed can still answer `503`. The rules below make that harmless too.

A collection delete is the exception to the table. It commits at most 1,000 records at a time, and after any error the commits made so far stand. Send the same request again to continue; once the collection is gone, a repeat gets `404 collection_not_found`.

Which writes are safe to repeat:

- `GET` is always safe.
- `PUT` and `PATCH` without preconditions are idempotent. Repeating one that already landed changes nothing and returns `200`.
- Setting a schema, updating an application's description and revoking a key are idempotent too: a repeat changes nothing and returns `200`.
- `POST` (create with a generated id) is not idempotent. Repeating it after an unknown outcome can create a second record. To make creation safe to retry, choose the id yourself: `PUT /v1/{app}/{collection}/{id}` with `If-None-Match: *`. A repeat then gets `412` if the first attempt landed.
- `POST /_keys` is not idempotent either: a repeat creates a second key. List the keys to see whether the first attempt landed.
- A repeated `DELETE` that already landed gets `404 record_not_found`. A repeated conditional write that already landed gets `412 precondition_failed`. In both cases, the first attempt succeeded.
- A batch is as safe as its least safe operation.

### CORS

CORS is off by default: Cairn is meant to be called from servers. To allow browsers, set `CAIRN_CORS_ORIGINS` to a comma-separated list of origins (`https://app.example.com,https://admin.example.com`) or to `*`.

For an allowed origin:

- `OPTIONS` preflights get `204` with `Access-Control-Allow-Methods: GET, POST, PUT, PATCH, DELETE, OPTIONS`, `Access-Control-Allow-Headers: Authorization, Content-Type, If-Match, If-None-Match, X-API-Key` and `Access-Control-Max-Age: 600`.
- Responses carry `Access-Control-Allow-Origin` (the request's origin, echoed, also with `*`), `Access-Control-Expose-Headers: ETag, Location, Retry-After, X-Request-Id, X-RateLimit-Limit, X-RateLimit-Remaining` and `Vary: Origin`.

Requests from other origins get no CORS headers, so the browser blocks them.

An API key shipped to a browser is readable by anyone who loads the page. Give browser code a `read`-only key scoped to the collections it needs, or call Cairn from your own backend.

## Permissions

An API key holds one or more permissions:

| Permission | Grants |
|---|---|
| `read` | `GET` on records, lists, history, `GET /v1/{app}` and collection metadata |
| `write` | `POST`, `PUT` and `PATCH` on records; `create`, `put` and `patch` operations in batches |
| `delete` | `DELETE` on records; `delete` operations in batches |
| `admin` | Everything above, plus key management (`/_keys`) and collection configuration (`PUT` and `DELETE` on `/_collections/{collection}`) |

Only `admin` implies the others. A key with `write` but not `read` can write records but cannot read them.

A request outside a key's permissions gets `403 forbidden`, with a message that names the missing permission, such as `This key does not have 'write' permission on collection 'orders'` or `This key does not have 'admin' permission on this application`.

**Collection scope.** A key created with `"collections": ["orders"]` is limited to those collections:

- Routes on any other collection get `403 forbidden`.
- Application-wide routes get `403 forbidden`: `GET /v1/{app}` and every `/_keys` route, even for a scoped `admin` key.
- `GET /v1/{app}/_collections` lists only the key's collections.
- In a batch, every operation must target an allowed collection.

**Admin token.** It may do everything on every application. It is not subject to the per-key budget, but the per-application write budget and the per-IP failure budget still apply. An API key on `/v1/admin/*` gets `403 forbidden`.

**Isolation.** A key works only on its own application. On another application's routes it gets `401` as if it were wrong, whether or not that application exists.

**Propagation.** Keys are checked against a cached copy of the application document, revalidated at most every `CAIRN_AUTH_CACHE_TTL_MS` (5 seconds by default). On other instances, a new key may be refused, and a revoked key may still work, for up to that long.

## Routes

| Method | Path | Credential or permission | Purpose |
|---|---|---|---|
| `GET` | `/`, `/v1` | none | Service description |
| `GET` | `/v1/health` | none | Liveness and configuration check |
| `GET` | `/v1/admin/status` | admin token | Storage connectivity, GitHub quota, effective settings |
| `GET` | `/v1/admin/apps` | admin token | List applications |
| `POST` | `/v1/admin/apps` | admin token | Create an application |
| `GET` | `/v1/admin/apps/{app}` | admin token | Get an application |
| `PATCH` | `/v1/admin/apps/{app}` | admin token | Update an application's description |
| `DELETE` | `/v1/admin/apps/{app}?confirm={app}` | admin token | Delete an application (archived first) |
| `GET` | `/v1/{app}` | `read`, application-wide | Get the application |
| `GET` | `/v1/{app}/_keys` | `admin`, application-wide | List keys |
| `POST` | `/v1/{app}/_keys` | `admin`, application-wide | Create a key |
| `DELETE` | `/v1/{app}/_keys/{keyId}` | `admin`, application-wide | Revoke a key |
| `GET` | `/v1/{app}/_collections` | `read` | List collections |
| `GET` | `/v1/{app}/_collections/{collection}` | `read` on the collection | Get a collection |
| `PUT` | `/v1/{app}/_collections/{collection}` | `admin` on the collection | Set or remove the schema |
| `DELETE` | `/v1/{app}/_collections/{collection}?confirm={collection}` | `admin` on the collection | Delete a collection |
| `GET` | `/v1/{app}/{collection}` | `read` | List and query records |
| `POST` | `/v1/{app}/{collection}` | `write` | Create a record with a generated id |
| `GET` | `/v1/{app}/{collection}/{id}` | `read` | Get a record |
| `PUT` | `/v1/{app}/{collection}/{id}` | `write` | Create or replace a record |
| `PATCH` | `/v1/{app}/{collection}/{id}` | `write` | Merge-patch a record |
| `DELETE` | `/v1/{app}/{collection}/{id}` | `delete` | Delete a record |
| `GET` | `/v1/{app}/{collection}/{id}/_history` | `read` | Commits that changed the record |
| `POST` | `/v1/{app}/_batch` | `write` or `delete` per operation | Apply operations atomically |

Every authenticated route can also answer:

- `401 unauthorized`, `403 forbidden` and `429 rate_limited`
- `404 app_not_found` on `/v1/{app}/...` routes, when the application does not exist and the credential is the admin token (an API key gets `401`)
- `500 server_misconfigured` (environment variables missing or invalid) and `500 internal_error` (a stored document could not be read)
- when GitHub fails: `502 upstream_auth_failed`, `502 upstream_error`, `503 upstream_unavailable` and `503 upstream_rate_limited`

The sections below list only the errors specific to each route.

### Service

#### `GET /` and `GET /v1`

Describes the service. No credential.

```sh
curl "$CAIRN_URL/v1"
```

```json
{
  "data": {
    "name": "Cairn",
    "description": "A JSON document database stored in a private GitHub repository",
    "version": "1.0.0",
    "api": "/v1",
    "health": "/v1/health"
  }
}
```

#### `GET /v1/health`

Reports that the function runs and its configuration is complete. It does not contact GitHub: use [`GET /v1/admin/status`](#get-v1adminstatus) for that. No credential.

```sh
curl "$CAIRN_URL/v1/health"
```

```json
{ "data": { "status": "ok", "version": "1.0.0" } }
```

Errors: `500 server_misconfigured` when environment variables are missing or invalid. The message names the variables, never their values.

### Administration

Every route in this section needs the admin token.

#### `GET /v1/admin/status`

Checks the storage backend: whether the data repository is reachable, the remaining GitHub quota, and the effective settings.

```sh
curl "$CAIRN_URL/v1/admin/status" -H "Authorization: Bearer $CAIRN_ADMIN_TOKEN"
```

```json
{
  "data": {
    "version": "1.0.0",
    "backend": {
      "kind": "github",
      "repository": "your-user/cairn-data",
      "reachable": true,
      "rateLimit": {
        "rest": { "limit": 5000, "remaining": 4982, "reset": 1765566000 },
        "graphql": { "limit": 5000, "remaining": 4990, "reset": 1765566000 }
      }
    },
    "config": {
      "branchPrefix": "apps/",
      "authCacheTtlMs": 5000,
      "readCacheTtlMs": 0,
      "maxRecordBytes": 524288,
      "maxBatchOps": 100,
      "maxScan": 10000,
      "rateLimits": { "perKeyPerMin": 600, "writesPerAppPerMin": 60, "authFailuresPerIpPerMin": 20 },
      "corsOrigins": []
    }
  }
}
```

`backend.detail` appears when something needs attention, for example `WARNING: the data repository is not private`, `WARNING: the token cannot write to the data repository`, or the HTTP status GitHub returned. A failed check does not fail the request: it answers `200` with `"reachable": false` and a `detail`. With the in-memory development backend, `kind` is `memory`.

#### `GET /v1/admin/apps`

Lists application names, sorted.

```sh
curl "$CAIRN_URL/v1/admin/apps" -H "Authorization: Bearer $CAIRN_ADMIN_TOKEN"
```

```json
{ "data": ["blog", "shop"], "meta": { "total": 2 } }
```

#### `POST /v1/admin/apps`

Creates an application: a new branch `apps/{name}` in the data repository, holding its `_app.json`.

| Field | Type | Required | Meaning |
|---|---|---|---|
| `name` | string | yes | Application name ([rules](#names)) |
| `description` | string | no | At most 500 characters. Default `""`. |
| `createKey` | boolean | no | Default `true`: also issue a key named `default` with the `admin` permission |

```sh
curl -X POST "$CAIRN_URL/v1/admin/apps" \
  -H "Authorization: Bearer $CAIRN_ADMIN_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"name": "shop", "description": "Online shop"}'
```

`201 Created`, with `Location: /v1/shop`:

```json
{
  "data": {
    "app": {
      "name": "shop",
      "description": "Online shop",
      "createdAt": "2026-12-12T18:06:03.410Z",
      "updatedAt": "2026-12-12T18:06:03.410Z",
      "collections": [],
      "keyCount": 1
    },
    "key": {
      "id": "1a2b3c4d5e6f7a8b",
      "name": "default",
      "permissions": ["admin"],
      "createdAt": "2026-12-12T18:06:03.411Z",
      "active": true,
      "secret": "ck_1a2b3c4d5e6f7a8b_EXAMPLEexampleEXAMPLEexampleEXAMPLEexample0"
    }
  }
}
```

`key.secret` is shown only in this response. With `"createKey": false`, `key` is `null`.

Errors: `400 invalid_name`, `400 invalid_request` (unknown field, description too long), `409 app_exists`. If the data repository has no commit yet, this fails with `502 upstream_error` and the function log says so.

#### `GET /v1/admin/apps/{app}`

Returns the application, like [`GET /v1/{app}`](#get-v1app).

```sh
curl "$CAIRN_URL/v1/admin/apps/shop" -H "Authorization: Bearer $CAIRN_ADMIN_TOKEN"
```

Errors: `400 invalid_name`, `404 app_not_found`.

#### `PATCH /v1/admin/apps/{app}`

Replaces the description. Body: `{"description": "..."}` (required, at most 500 characters). Setting the description it already has makes no commit and leaves `updatedAt` unchanged.

```sh
curl -X PATCH "$CAIRN_URL/v1/admin/apps/shop" \
  -H "Authorization: Bearer $CAIRN_ADMIN_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"description": "Shop backend"}'
```

Returns the updated application. Errors: `400 invalid_request`, `400 invalid_name`, `404 app_not_found`, `503 write_contention`.

#### `DELETE /v1/admin/apps/{app}?confirm={app}`

Deletes an application. `confirm` must repeat the application name. Cairn first tags the branch head as `cairn-archive/{app}/{timestamp}`, then deletes the branch, so the data stays recoverable from the repository ([docs/DEPLOY.md](DEPLOY.md#backup-and-recovery)). Every key of the application stops working. The name can be reused, and a new application with that name starts empty.

```sh
curl -X DELETE "$CAIRN_URL/v1/admin/apps/blog?confirm=blog" \
  -H "Authorization: Bearer $CAIRN_ADMIN_TOKEN"
```

```json
{ "data": { "name": "blog", "deleted": true, "archiveTag": "cairn-archive/blog/20261212T180726303Z" } }
```

Errors: `400 confirmation_required` (missing or wrong `confirm`), `400 invalid_name`, `404 app_not_found`.

### Applications and keys

#### `GET /v1/{app}`

Needs `read` on the whole application. Collection-scoped keys get `403`.

```sh
curl "$CAIRN_URL/v1/shop" -H "Authorization: Bearer $CAIRN_KEY"
```

```json
{
  "data": {
    "name": "shop",
    "description": "Online shop",
    "createdAt": "2026-12-12T18:06:03.410Z",
    "updatedAt": "2026-12-12T18:06:40.149Z",
    "collections": ["orders", "products"],
    "keyCount": 2
  }
}
```

`collections` lists every collection that holds records or has a configuration. `keyCount` counts active keys: neither revoked nor expired.

#### `GET /v1/{app}/_keys`

Lists every key, revoked ones included. Needs `admin` on the whole application. Secrets and hashes are never returned.

```sh
curl "$CAIRN_URL/v1/shop/_keys" -H "Authorization: Bearer $CAIRN_KEY"
```

```json
{
  "data": [
    { "id": "1a2b3c4d5e6f7a8b", "name": "default", "permissions": ["admin"], "createdAt": "2026-12-12T18:06:03.411Z", "active": true },
    {
      "id": "9f8e7d6c5b4a3f2e",
      "name": "orders-reader",
      "permissions": ["read"],
      "collections": ["orders"],
      "createdAt": "2026-12-12T18:06:40.149Z",
      "expiresAt": "2027-06-30T00:00:00Z",
      "active": true
    }
  ],
  "meta": { "total": 2 }
}
```

`collections`, `expiresAt` and `revokedAt` appear only when set. `active` is false once a key is revoked or expired.

#### `POST /v1/{app}/_keys`

Creates a key. Needs `admin` on the whole application.

| Field | Type | Required | Meaning |
|---|---|---|---|
| `name` | string | yes | 1 to 100 characters after trimming. A label for humans. |
| `permissions` | array | yes | One or more of `read`, `write`, `delete`, `admin`. Duplicates are removed. |
| `collections` | array | no | Restrict the key to these collections (at least one valid name). They need not exist yet. |
| `expiresAt` | string | no | RFC 3339 timestamp in the future. The key stops working at that moment. |

```sh
curl -X POST "$CAIRN_URL/v1/shop/_keys" \
  -H "Authorization: Bearer $CAIRN_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"name": "orders-reader", "permissions": ["read"], "collections": ["orders"], "expiresAt": "2027-06-30T00:00:00Z"}'
```

`201 Created`:

```json
{
  "data": {
    "id": "9f8e7d6c5b4a3f2e",
    "name": "orders-reader",
    "permissions": ["read"],
    "collections": ["orders"],
    "createdAt": "2026-12-12T18:06:40.149Z",
    "expiresAt": "2027-06-30T00:00:00Z",
    "active": true,
    "secret": "ck_9f8e7d6c5b4a3f2e_EXAMPLEexampleEXAMPLEexampleEXAMPLEexample1"
  }
}
```

`secret` is the full key, shown only in this response.

Errors: `400 invalid_request` (empty name, no permission, unknown permission, empty `collections`, bad or past `expiresAt`), `400 invalid_name` (a collection name), `409 too_many_keys` (an application holds at most 100 active keys; revoked and expired keys do not count).

#### `DELETE /v1/{app}/_keys/{keyId}`

Revokes a key. Needs `admin` on the whole application. The key stays listed, with `revokedAt` and `"active": false`. Revoking a revoked key changes nothing (no commit) and returns it again. A key may revoke itself.

```sh
curl -X DELETE "$CAIRN_URL/v1/shop/_keys/9f8e7d6c5b4a3f2e" -H "Authorization: Bearer $CAIRN_KEY"
```

```json
{
  "data": {
    "id": "9f8e7d6c5b4a3f2e",
    "name": "orders-reader",
    "permissions": ["read"],
    "collections": ["orders"],
    "createdAt": "2026-12-12T18:06:40.149Z",
    "expiresAt": "2027-06-30T00:00:00Z",
    "revokedAt": "2026-12-12T18:07:26.268Z",
    "active": false
  }
}
```

Errors: `400 invalid_name` (not 16 hex characters), `404 key_not_found`.

### Collections

A collection exists as soon as it holds a record, or once it has a configuration (`PUT /_collections/{collection}`). Writing a record to a new collection needs no setup.

#### `GET /v1/{app}/_collections`

Lists collections, sorted by name. Needs `read`. A collection-scoped key sees only its own collections.

```sh
curl "$CAIRN_URL/v1/shop/_collections" -H "Authorization: Bearer $CAIRN_KEY"
```

```json
{
  "data": [
    {
      "name": "orders",
      "schema": {
        "type": "object",
        "required": ["status", "total"],
        "properties": { "status": { "enum": ["open", "paid", "shipped"] }, "total": { "type": "number", "minimum": 0 } }
      },
      "createdAt": "2026-12-12T18:06:31.717Z",
      "updatedAt": "2026-12-12T18:06:31.717Z"
    },
    { "name": "products" }
  ],
  "meta": { "total": 2 }
}
```

`schema`, `createdAt` and `updatedAt` appear only for configured collections.

#### `PUT /v1/{app}/_collections/{collection}`

Sets or removes the collection's schema. Needs `admin` on the collection. Counts against the write budget.

| Body | Effect |
|---|---|
| `{"schema": { ... }}` | Set the schema ([reference](#schema-reference)). |
| `{"schema": null}` or `{}` | Remove the schema. The collection stays configured, so it is listed even without records. |

Before saving a schema, Cairn checks every existing record against it, as of the exact commit the change replaces: a record written meanwhile is either checked or makes the change start again. If any record fails, nothing changes and the answer is `422 schema_rejects_existing_records`, listing up to 20 offending records:

```json
{
  "error": {
    "code": "schema_rejects_existing_records",
    "message": "Some existing records do not match the new schema; fix them first",
    "requestId": "5d0c3a1e9b7f4a21",
    "details": { "records": [ { "id": "o-1", "errors": [ { "path": "/name", "message": "is required" } ] } ] }
  }
}
```

```sh
curl -X PUT "$CAIRN_URL/v1/shop/_collections/orders" \
  -H "Authorization: Bearer $CAIRN_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"schema": {"type": "object", "required": ["status", "total"], "properties": {"status": {"enum": ["open", "paid", "shipped"]}, "total": {"type": "number", "minimum": 0}}}}'
```

Setting the schema the collection already has changes nothing: no commit, and `updatedAt` stays as it was.

Returns the collection, as `GET` does. Errors: `400 invalid_schema`, `400 invalid_name`, `422 schema_rejects_existing_records`, `422 query_too_large`, `422 collection_too_large`, `503 write_contention`. `query_too_large` answers a new schema on a collection of more than `CAIRN_MAX_SCAN` records, which cannot all be checked: `Collection 'orders' has 12000 records; a schema change checks every record and scans at most 10000.` Removing a schema reads no records and is never refused this way.

#### `GET /v1/{app}/_collections/{collection}`

Returns one collection with its record count. Needs `read` on the collection.

```sh
curl "$CAIRN_URL/v1/shop/_collections/orders" -H "Authorization: Bearer $CAIRN_KEY"
```

```json
{
  "data": {
    "name": "orders",
    "records": 3,
    "schema": {
      "type": "object",
      "required": ["status", "total"],
      "properties": { "status": { "enum": ["open", "paid", "shipped"] }, "total": { "type": "number", "minimum": 0 } }
    },
    "createdAt": "2026-12-12T18:06:31.717Z",
    "updatedAt": "2026-12-12T18:06:31.717Z"
  }
}
```

Errors: `400 invalid_name`, `404 collection_not_found` (no records and no configuration), `422 collection_too_large`.

#### `DELETE /v1/{app}/_collections/{collection}?confirm={collection}`

Deletes every record of the collection, then its configuration. `confirm` must repeat the collection name. Needs `admin` on the collection. Counts once against the write budget, however many commits it makes. The records remain in the repository's history.

```sh
curl -X DELETE "$CAIRN_URL/v1/shop/_collections/orders?confirm=orders" \
  -H "Authorization: Bearer $CAIRN_KEY"
```

```json
{ "data": { "name": "orders", "deleted": true, "recordsDeleted": 2 } }
```

Cairn deletes at most 1,000 records per commit and removes the schema with the last commit:

- A collection of 1,000 records or fewer goes in one atomic commit, named `delete collection orders (2 records)` in the repository.
- A larger collection takes several commits, each named `delete collection orders (part: <n> records)`. Other writes can land between them. Records written to the collection while the delete runs are deleted too.
- If the request fails midway (an `upstream_*` error or `503 write_contention`), the commits made so far stand: some records are gone, the rest remain. Send the same request again to continue. Once the collection is gone, a repeat gets `404 collection_not_found`.
- `recordsDeleted` counts the records this request deleted.
- Each commit counts against GitHub's limits of 80 content-generating requests per minute and 500 per hour, so a very large delete can stop with `503 upstream_rate_limited`. It also has to finish within the function's maximum duration (300 seconds by default on Vercel); past that, Vercel ends it with its own `504` (`FUNCTION_INVOCATION_TIMEOUT`), not a Cairn JSON error. In both cases, repeat the request later to continue ([limitations](ARCHITECTURE.md#write-throughput-is-low-and-shared)).

Errors: `400 confirmation_required`, `400 invalid_name`, `404 collection_not_found`, `422 collection_too_large`, `503 write_contention`.

### Records

#### `GET /v1/{app}/{collection}`

Lists records, with optional filters, sorting, projection and pagination ([grammar](#list-query-grammar)). Needs `read` on the collection. A collection that does not exist lists as empty.

```sh
curl -g "$CAIRN_URL/v1/shop/orders?filter[status]=paid&filter[total][gte]=50&sort=-total&fields=status,total&limit=1" \
  -H "Authorization: Bearer $CAIRN_KEY"
```

```json
{
  "data": [
    {
      "id": "o-3",
      "collection": "orders",
      "version": 1,
      "createdAt": "2026-12-12T18:06:22.026Z",
      "updatedAt": "2026-12-12T18:06:22.026Z",
      "etag": "6d9b31384fa9d7ca6a8d90939b6449a88838ffa7",
      "data": { "status": "paid", "total": 75 }
    }
  ],
  "meta": { "total": 1, "limit": 1, "nextCursor": null }
}
```

| `meta` field | Meaning |
|---|---|
| `total` | Records matching the query, across all pages |
| `limit` | The page size used |
| `nextCursor` | Pass as `cursor` to get the next page; `null` on the last page |

Errors: `400 invalid_request` (malformed query), `400 invalid_name`, `422 query_too_large` (a filtered or data-sorted query on a collection with more than `CAIRN_MAX_SCAN` records: `Collection 'orders' has 12000 records; queries that filter or sort by data scan at most 10000. Page by id instead.`), `422 collection_too_large` (more records than GitHub can list).

#### `POST /v1/{app}/{collection}`

Creates a record with a generated id. The body is the record's `data`, a JSON object. Needs `write` on the collection.

```sh
curl -X POST "$CAIRN_URL/v1/shop/products" \
  -H "Authorization: Bearer $CAIRN_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"name": "Lamp", "price": 30, "tags": ["home"]}'
```

`201 Created`, with `ETag` and `Location: /v1/shop/products/01m9npy1vp1bey4c0crk0dqa0y`:

```json
{
  "data": {
    "id": "01m9npy1vp1bey4c0crk0dqa0y",
    "collection": "products",
    "version": 1,
    "createdAt": "2026-12-12T18:06:08.246Z",
    "updatedAt": "2026-12-12T18:06:08.246Z",
    "etag": "db562ce5632709363b5bc1e306f721bc6f036030",
    "data": { "name": "Lamp", "price": 30, "tags": ["home"] }
  }
}
```

Errors: `400 invalid_request` (body not an object), `400 invalid_json`, `400 invalid_name`, `413 payload_too_large`, `415 unsupported_media_type`, `422 validation_failed`, `503 write_contention`.

#### `PUT /v1/{app}/{collection}/{id}`

Creates the record with this id, or replaces its `data` entirely. Needs `write` on the collection. Supports `If-Match` and `If-None-Match: *` ([conditional requests](#conditional-requests)).

```sh
curl -X PUT "$CAIRN_URL/v1/shop/products/sku-42" \
  -H "Authorization: Bearer $CAIRN_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"name": "Chair", "price": 120}'
```

Answers `201 Created` when the record did not exist, `200 OK` when it was replaced, with the record and its `ETag`. A `PUT` with the data already stored makes no commit and returns `200` with the unchanged record and version.

Create only, safe to retry:

```sh
curl -X PUT "$CAIRN_URL/v1/shop/products/sku-43" \
  -H "Authorization: Bearer $CAIRN_KEY" \
  -H 'Content-Type: application/json' \
  -H 'If-None-Match: *' \
  -d '{"name": "Stool", "price": 45}'
```

Errors: `400 invalid_request` (body not an object, bad precondition headers), `400 invalid_json`, `400 invalid_name`, `412 precondition_failed`, `413 payload_too_large`, `415 unsupported_media_type`, `422 validation_failed`, `503 write_contention`.

#### `GET /v1/{app}/{collection}/{id}`

Returns one record with its `ETag`. Needs `read` on the collection. With a matching `If-None-Match`, the answer is `304 Not Modified` without a body.

```sh
curl -i "$CAIRN_URL/v1/shop/products/sku-42" -H "Authorization: Bearer $CAIRN_KEY"

# Revalidate a copy you already hold: 304 Not Modified while the record is unchanged
ETAG=$(curl -s "$CAIRN_URL/v1/shop/products/sku-42" -H "Authorization: Bearer $CAIRN_KEY" | jq -r .data.etag)
curl -i "$CAIRN_URL/v1/shop/products/sku-42" -H "Authorization: Bearer $CAIRN_KEY" -H "If-None-Match: \"$ETAG\""
```

Errors: `400 invalid_name`, `404 record_not_found`.

#### `PATCH /v1/{app}/{collection}/{id}`

Applies a JSON Merge Patch ([RFC 7386](https://www.rfc-editor.org/rfc/rfc7386)) to an existing record's `data`. Needs `write` on the collection. Supports `If-Match`.

- Objects merge recursively.
- `null` removes a key.
- Any other value, arrays included, replaces the old value.

The schema is checked against the merged result. If two clients patch different fields at the same moment, both changes survive: the patch that loses the race is re-applied to the newer data.

```sh
curl -X PATCH "$CAIRN_URL/v1/shop/products/sku-42" \
  -H "Authorization: Bearer $CAIRN_KEY" \
  -H 'Content-Type: application/merge-patch+json' \
  -d '{"price": 99, "tags": ["sale"], "draft": null}'
```

`200 OK` with the record and its `ETag`.

Errors: `400 invalid_request` (patch not an object), `400 invalid_json`, `400 invalid_name`, `404 record_not_found`, `412 precondition_failed`, `413 payload_too_large`, `422 validation_failed`, `503 write_contention`.

#### `DELETE /v1/{app}/{collection}/{id}`

Deletes a record. Needs `delete` on the collection. Supports `If-Match`. The record stays in the repository's history.

```sh
curl -X DELETE "$CAIRN_URL/v1/shop/products/sku-43" -H "Authorization: Bearer $CAIRN_KEY"
```

```json
{ "data": { "collection": "products", "id": "sku-43", "deleted": true } }
```

A delete that loses a race for the branch head is tried again, and if the record is gone by then, it answers `200` with `deleted: true`, even with `If-Match`. Cairn cannot tell its own earlier attempt from another writer's delete, so two concurrent deletes of one record can both answer `200`. A record that was changed rather than deleted meanwhile still fails `If-Match` with `412`.

Errors: `400 invalid_name`, `404 record_not_found`, `412 precondition_failed`, `503 write_contention`.

#### `GET /v1/{app}/{collection}/{id}/_history`

Lists the commits that changed the record, newest first, including its deletion. It works for deleted records, and returns an empty list for an id that was never written. Needs `read` on the collection. `limit` is 1 to 100 (default 20). Only the newest `limit` commits are returned: there is no cursor, and `meta.total` counts the entries returned.

```sh
curl "$CAIRN_URL/v1/shop/products/sku-42/_history?limit=2" -H "Authorization: Bearer $CAIRN_KEY"
```

```json
{
  "data": [
    {
      "oid": "90871c256f75ce1c9cd04a1e297d354381d0425f",
      "message": "cairn(shop): patch products/sku-42\n\nActor: key:1a2b3c4d5e6f7a8b\nRequest: 2ce5fcde65c5cf7a",
      "timestamp": "2026-12-12T18:06:14Z"
    },
    {
      "oid": "4f1d7c0b2e9a8d6c5b4a39281706f5e4d3c2b1a0",
      "message": "cairn(shop): put products/sku-42\n\nActor: key:1a2b3c4d5e6f7a8b\nRequest: 7d1f0c2b9a8e4d63",
      "timestamp": "2026-12-12T18:06:11Z"
    }
  ],
  "meta": { "total": 2 }
}
```

`oid` is the commit id in the data repository, `timestamp` is the commit time in UTC to the second (`YYYY-MM-DDTHH:MM:SSZ`), and `Actor` is `admin` or `key:<key id>`. To read a past version, see [docs/DEPLOY.md](DEPLOY.md#backup-and-recovery).

Errors: `400 invalid_request` (bad `limit`), `400 invalid_name`.

### Batch

#### `POST /v1/{app}/_batch`

Applies up to `CAIRN_MAX_BATCH_OPS` operations (100 by default) as one atomic commit. Either every operation succeeds or nothing changes.

```sh
curl -X POST "$CAIRN_URL/v1/shop/_batch" \
  -H "Authorization: Bearer $CAIRN_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"operations": [
        {"op": "create", "collection": "orders", "id": "o-1", "data": {"status": "open", "total": 40}},
        {"op": "patch", "collection": "orders", "id": "o-1", "data": {"status": "paid"}},
        {"op": "create", "collection": "orders", "data": {"status": "open", "total": 15}},
        {"op": "put", "collection": "orders", "id": "o-3", "data": {"status": "paid", "total": 75}},
        {"op": "delete", "collection": "products", "id": "sku-42", "ifMatch": "*"}
      ]}'
```

Operation fields:

| Field | Applies to | Meaning |
|---|---|---|
| `op` | all | `create`, `put`, `patch` or `delete` |
| `collection` | all | Target collection |
| `id` | all | Required, except for `create`, where it is optional (generated when absent) |
| `data` | `create`, `put`, `patch` | Record data, or the merge patch for `patch`. Must be absent for `delete`. |
| `ifMatch` | `put`, `patch`, `delete` | Like the `If-Match` header |
| `ifNoneMatch` | `put` | Only `"*"`: create only. Not accepted on `create`. |

Each operation behaves like its single-record route: `create` fails with `409 record_exists` if the id is taken, `patch` and `delete` need an existing record, and schemas and preconditions apply. As with [`DELETE`](#delete-v1appcollectionid), a `delete` whose record another writer deleted while the batch was being applied succeeds.

Semantics:

- Operations apply in order. Each one sees the effects of the earlier ones: you can create a record and patch it in the same batch.
- The net result is one commit. A batch whose operations cancel out, such as create then delete, makes no commit.
- `create` and `put` and `patch` need `write`, `delete` needs `delete`, each on its operation's collection. If any operation is not permitted, the whole batch gets `403`, naming the first such operation, for example `operations[0]: this key does not have 'delete' permission on collection 'products'`.
- A batch costs one token of the per-application write budget, whatever its size. It is the cheapest way to write many records.

`200 OK`:

```json
{
  "data": {
    "results": [
      { "op": "create", "status": 201, "record": { "id": "o-1", "version": 1, "data": { "status": "open", "total": 40 }, "...": "..." } },
      { "op": "patch", "status": 200, "record": { "id": "o-1", "version": 2, "data": { "status": "paid", "total": 40 }, "...": "..." } },
      { "op": "create", "status": 201, "record": { "id": "01m9ns7wka034q2ak1jdce13xh", "...": "..." } },
      { "op": "put", "status": 201, "record": { "id": "o-3", "...": "..." } },
      { "op": "delete", "status": 200, "collection": "products", "id": "sku-42", "deleted": true }
    ]
  }
}
```

(Records shortened.) Each result shows the record as that operation left it; the commit stores the final state, here `o-1` at version 2. `status` is what the operation would have answered alone: `201` when it created the record, `200` otherwise.

The first failing operation aborts the batch. The error has the usual shape, and `error.details.operation` gives the zero-based index of the failing operation. That covers malformed operations, refused permissions (the first operation included), and failures while applying, such as `409`, `412`, `413` or `422`. Two cases omit the index: an invalid collection name or record id (`400 invalid_name`, which names the value instead), and a batch of a single operation that fails while being applied, which answers exactly like the single-record route.

Sending the batch above a second time fails on its first operation, because `o-1` now exists:

```json
{
  "error": {
    "code": "record_exists",
    "message": "Record 'o-1' already exists in collection 'orders'",
    "requestId": "3fd67268d962bf4e",
    "details": { "operation": 0 }
  }
}
```

Errors: `400 invalid_request` (empty list, too many operations, unknown `op`, missing `id` or `data`, `data` on a delete, preconditions on a create, unknown field), `400 invalid_name`, `404 record_not_found`, `409 record_exists`, `412 precondition_failed`, `413 payload_too_large`, `422 validation_failed`, `503 write_contention`.

## List query grammar

`GET /v1/{app}/{collection}` accepts these query parameters, all optional:

| Parameter | Example | Meaning |
|---|---|---|
| `limit` | `limit=100` | Page size, 1 to 1000. Default 50. |
| `cursor` | `cursor=eyJvIjoxfQ` | `meta.nextCursor` of the previous page, unchanged |
| `sort` | `sort=-total,_id` | Comma-separated fields. `-` means descending; a leading `+` is allowed. At most 5. |
| `fields` | `fields=name,price` | Return only these top-level `data` fields. Metadata is always returned. |
| `filter[field]` | `filter[status]=paid` | Equality |
| `filter[field][op]` | `filter[total][gte]=50` | Comparison with an operator. Up to 20 filters, all of which must match. |

**Fields.** A data field is named directly (`status`). Dots reach into nested objects (`customer.city`), and a numeric segment indexes an array (`items.0.sku`). Record metadata uses a leading underscore: `_id`, `_createdAt`, `_updatedAt`, `_version`. Any other name starting with `_` gets `400`. A field path is at most 256 characters, with no empty segment. `fields` matches top-level keys only, and an empty `fields=` returns empty `data` objects.

**Operators:**

| Operator | Matches when the field... |
|---|---|
| `eq` (default) | equals the value. `filter[x]=null` also matches records where `x` is missing. |
| `ne` | does not equal the value. A missing field matches, unless the value is `null`. |
| `gt`, `gte`, `lt`, `lte` | compares greater or smaller. See the comparison rules below. A missing field never matches. |
| `in` | equals one of a comma-separated list: `filter[status][in]=open,paid` |
| `nin` | equals none of the list. A missing field matches. |
| `contains` | is a string containing the value, or an array with an element equal to the value |
| `prefix` | is a string starting with the value |
| `exists` | is present (`true`, `1` or empty) or absent (`false`, `0`). A field holding `null` is present. |

**Values.** A filter value is parsed as JSON when it can be (`18`, `2.5`, `true`, `null`, `"18"`), otherwise it is taken as a plain string (`paid`). Equality is loose in two ways:

- Numbers compare by value: `5` equals `5.0`.
- A stored string equals a non-string value with the same text: `filter[zip]=75001` matches the string `"75001"`.

A JSON-quoted value (`filter[zip]="75001"`) matches stored strings only. `prefix` values are always taken literally. `in` and `nin` split their list on commas first, so their values cannot contain commas.

**Comparisons** (`gt`, `gte`, `lt`, `lte`):

- Numbers compare numerically.
- Strings compare by byte order. ISO dates and timestamps sort correctly: `filter[_createdAt][gte]=2026-12-01T00:00:00Z`.
- Booleans order `false` before `true`.
- A stored string compared with a non-string value compares as text.
- Other combinations never match.

**Sort order** across types: missing < `null` < booleans < numbers < strings < arrays < objects. Ties are broken by id, ascending.

### Fast path and scan

How a list is served depends on the query:

| Query | Path | Cost |
|---|---|---|
| No filter, and no sort, `sort=_id` or `sort=-_id` | **Fast path.** The page is cut from the collection's directory listing, sorted by id. Only the page's records are read. | Independent of collection size, apart from reading the listing |
| Any filter, or a sort on any other field | **Scan.** Every record of the collection is read, filtered and sorted in memory, then the page is cut. | Proportional to the collection. Records are cached per instance, so later scans read only what changed. |

A scan on a collection with more than `CAIRN_MAX_SCAN` records (10,000 by default) gets `422 query_too_large` instead of a slow answer. Page such collections by id, or split them.

The default order is by id. Generated ids sort by creation time, so records created with `POST` list in creation order.

**Cursors.** On the fast path, the cursor remembers the last id, so concurrent writes never make a page skip or repeat a record that existed before and after them. On a scan, the cursor is an offset into the sorted result, so records written between two page requests can shift the result by a few places. Always send the cursor with the same `filter`, `sort` and `fields` as the page that produced it.

**Response size.** Vercel caps a function's response at 4.5 MB. With large records, lower `limit` or use `fields`.

Examples:

```sh
# The 100 most recent records: generated ids sort by creation time
curl "$CAIRN_URL/v1/shop/orders?sort=-_id&limit=100" -H "Authorization: Bearer $CAIRN_KEY"

# Paid orders shipped to Paris, largest first, two fields only
curl -g "$CAIRN_URL/v1/shop/orders?filter[status]=paid&filter[customer.city]=Paris&sort=-total&fields=status,total" \
  -H "Authorization: Bearer $CAIRN_KEY"

# Records changed since a given time
curl -g "$CAIRN_URL/v1/shop/orders?filter[_updatedAt][gte]=2026-12-01T00:00:00Z" -H "Authorization: Bearer $CAIRN_KEY"

# Next page
curl "$CAIRN_URL/v1/shop/orders?sort=-_id&limit=100&cursor=eyJhIjoibyJ9" -H "Authorization: Bearer $CAIRN_KEY"
```

## Schema reference

A collection can have a schema: a strict subset of [JSON Schema](https://json-schema.org/). It applies to each record's `data` object, so its root is normally `"type": "object"`. Every create, put, patch (checked on the merged result) and batch operation is checked against it. A failing write gets `422 validation_failed` with every problem found, up to 50:

```json
{
  "error": {
    "code": "validation_failed",
    "message": "The record does not match the collection schema",
    "requestId": "d266f83fa02202f2",
    "details": {
      "errors": [
        { "path": "/status", "message": "value is not one of the allowed values" },
        { "path": "/total", "message": "must be >= 0" }
      ]
    }
  }
}
```

`path` is a JSON Pointer into `data` (`/` is the whole object).

Supported keywords:

| Keyword | Value | Checks |
|---|---|---|
| `type` | A type name or a non-empty array of them: `object`, `array`, `string`, `number`, `integer`, `boolean`, `null` | The value's type. `integer` also accepts whole floats such as `2.0`. When the type does not match, no other keyword is checked for that value. |
| `properties` | An object of property name to schema | Each present property against its schema |
| `required` | An array of property names | The properties are present |
| `additionalProperties` | `false` or a schema | `false` rejects properties not listed in `properties`; a schema checks them |
| `items` | A schema | Every array element |
| `enum` | A non-empty array | The value equals one of the entries |
| `const` | Any value | The value equals it |
| `minLength`, `maxLength` | A non-negative integer | String length in characters |
| `pattern` | A regular expression of at most 512 characters | The string contains a match. Use `^...$` to anchor. The syntax is that of the Rust `regex` crate: no look-around, no backreferences. |
| `format` | `email`, `date-time` (RFC 3339), `date` (`YYYY-MM-DD`), `uri`, `uuid` | The string has that format. `email` and `uri` are shape checks, not full RFC parsers. |
| `minimum`, `maximum` | A number | Inclusive bounds |
| `exclusiveMinimum`, `exclusiveMaximum` | A number | Exclusive bounds |
| `minItems`, `maxItems` | A non-negative integer | Array length |
| `uniqueItems` | A boolean | No two equal elements |
| `title`, `description`, `default`, `examples`, `$comment` | Anything | Annotations only, ignored |

Any other keyword, such as `$ref`, `oneOf`, `allOf`, `anyOf`, `not`, `if`, `patternProperties` or `multipleOf`, is rejected when the schema is saved, with `400 invalid_schema`. A typo can therefore never silently disable validation. A schema may nest at most 32 levels.

Example:

```json
{
  "type": "object",
  "required": ["email", "age"],
  "additionalProperties": false,
  "properties": {
    "email": { "type": "string", "format": "email" },
    "age": { "type": "integer", "minimum": 0, "maximum": 150 },
    "role": { "enum": ["admin", "member"] },
    "tags": { "type": "array", "items": { "type": "string", "maxLength": 10 }, "uniqueItems": true },
    "nickname": { "type": ["string", "null"], "pattern": "^[a-z]+$" }
  }
}
```

## Error codes

| Code | HTTP | Meaning |
|---|---|---|
| `invalid_request` | 400 | The request is malformed: a missing or unknown body field, a bad query parameter, conflicting precondition headers, a body that is not an object, a limit exceeded. |
| `invalid_json` | 400 | The body is not valid JSON. |
| `invalid_name` | 400 | An application, collection, record or key id breaks the [naming rules](#names). |
| `invalid_schema` | 400 | The schema uses an unsupported keyword or a malformed value. |
| `confirmation_required` | 400 | Deleting an application or collection needs `?confirm=<name>`. |
| `unauthorized` | 401 | No credential, or one that is invalid, revoked, expired, or belongs to another application. |
| `forbidden` | 403 | Valid credential, but the key lacks the permission or collection scope, or an API key was used on an admin route. |
| `route_not_found` | 404 | No route matches the path. |
| `app_not_found` | 404 | The application does not exist, or was deleted while the request ran. API key holders get `401` instead. |
| `collection_not_found` | 404 | The collection has no records and no configuration. |
| `record_not_found` | 404 | The record does not exist. |
| `key_not_found` | 404 | No key with this id. |
| `not_found` | 404 | GitHub reported a missing resource with no more specific code, for example when the data repository is not accessible. |
| `method_not_allowed` | 405 | The route does not support this method. |
| `app_exists` | 409 | An application with this name exists. |
| `record_exists` | 409 | A `create` targeted an id that is taken. |
| `too_many_keys` | 409 | The application already has 100 active keys (neither revoked nor expired). |
| `already_exists` | 409 | GitHub reported that a ref already exists, for example an archive tag with the same timestamp. Retry. |
| `precondition_failed` | 412 | An `If-Match` or `If-None-Match` condition (or `ifMatch`/`ifNoneMatch` in a batch) does not hold. |
| `payload_too_large` | 413 | The body is over 4 MiB, a record would exceed `CAIRN_MAX_RECORD_BYTES`, or GitHub refused a request as too large (message: `The request is too large for the storage backend`; GitHub's reason goes to the function log). |
| `unsupported_media_type` | 415 | `Content-Type` is present and is not JSON. |
| `validation_failed` | 422 | The record does not match the collection schema. `details.errors` lists the problems. |
| `schema_rejects_existing_records` | 422 | Existing records do not match the new schema. `details.records` lists them. |
| `query_too_large` | 422 | The query, or a new schema's check of the existing records, must read more than `CAIRN_MAX_SCAN` records. |
| `collection_too_large` | 422 | `This collection holds more records than the storage backend can list`: GitHub returned the collection's git tree truncated (it documents a limit of 100,000 entries or 7 MB). Lists, `GET /_collections/{collection}`, schema changes and the collection's deletion are refused. Its records can still be read, written and deleted by id. |
| `rate_limited` | 429 | A Cairn rate-limit budget is exhausted. See `Retry-After`. |
| `internal_error` | 500 | A stored document could not be read, or another unexpected failure. |
| `server_misconfigured` | 500 | Required environment variables are missing or invalid. The message names them. |
| `upstream_auth_failed` | 502 | GitHub rejected Cairn's credentials: the token expired, was revoked, or lacks access. |
| `upstream_error` | 502 | GitHub rejected a request, for example because the data repository has no commit yet. Details are in the function log. |
| `upstream_unavailable` | 503 | GitHub failed or timed out. `Retry-After: 2`. A write's outcome is unknown. |
| `upstream_rate_limited` | 503 | GitHub's rate limit was reached. `Retry-After` comes from GitHub. |
| `write_contention` | 503 | Concurrent writes to the application kept winning the race. Nothing changed, except in rare cases ([retrying safely](#retrying-safely)) and for a collection delete, whose earlier commits stand. `Retry-After: 1`. |
