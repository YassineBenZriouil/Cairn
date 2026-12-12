# Cairn architecture

This document explains how Cairn stores data, how it reads and writes, what it guarantees, and what it cannot do. For the API, see [API.md](API.md). For deployment, see [DEPLOY.md](DEPLOY.md).

## Overview

```
client ── HTTPS ──> Vercel (iad1) ── Cairn function ── REST + GraphQL ──> api.github.com ──> private data repository
```

- **One function.** Cairn is a single Rust binary (`api/main.rs`) on Vercel's Rust runtime, which runs on Fluid compute: one instance serves many requests concurrently, and Vercel starts and stops instances as traffic changes. `vercel.json` rewrites every path to that function. An axum router does the routing.
- **No state of its own.** Every durable byte lives in one private GitHub repository. An instance's memory holds only caches and rate-limit counters, which may disappear at any moment.
- **Three layers:**
  - `src/http`: routing, authentication, permissions, rate limits and the JSON envelope.
  - `src/engine`: applications, keys, collections, records, schemas, queries and transactions.
  - `src/backend`: a small git-shaped trait, `Backend`: branches, files and directory listings at a branch head or at a given commit, and compare-and-swap commits. `github.rs` implements it over GitHub's APIs; `memory.rs` implements the same semantics in process, for tests and local development. Its errors (`BackendError`) become API errors in `src/error.rs`; for example, `DirectoryTooLarge` becomes `422 collection_too_large`.

## Data layout

```
data repository
├── main                        your README; Cairn never touches this branch
├── apps/shop                   one branch per application
│   ├── _app.json               description, collection schemas, hashed keys
│   ├── orders/
│   │   ├── o-1.json            one file per record
│   │   └── 01m9npyfaaq4g7csyfp52053g3.json
│   └── products/
│       └── sku-42.json
├── apps/blog
│   └── ...
└── tags: cairn-archive/<app>/<timestamp>    the last state of each deleted application
```

Each application branch starts as a root commit with no parent, so its history is unrelated to `main` and to the other applications. The branch prefix (`apps/`) is configurable with `CAIRN_BRANCH_PREFIX`.

A record file holds the data plus metadata, pretty-printed and newline-terminated, so `git diff` and the GitHub web view stay readable:

```json
{
  "id": "sku-42",
  "version": 2,
  "createdAt": "2026-12-12T18:06:08.254Z",
  "updatedAt": "2026-12-12T18:06:14.925Z",
  "writeId": "5e0a2b9c7d41f836",
  "data": {
    "name": "Chair",
    "price": 99
  }
}
```

`writeId` is a random id of the transaction that last wrote the file. A retry uses it to recognise its own commit ([retries after a lost response](#retries-after-a-lost-response)). It is optional: files without it, such as files written by hand, stay valid. It never appears in API responses and cannot be used in filters.

`_app.json` holds the application's description, each configured collection's schema, and its keys. A key is stored as its id, name, permissions, scope, dates and an HMAC of the secret. The secret itself is never stored.

### Why one branch per application

- **Writes are compare-and-swap operations on a branch head.** With one branch per application, applications never compete for the same head: a burst of writes to one application cannot slow down or block another.
- **Isolation is structural.** A request's application decides the branch, and nothing else; no code path joins two branches.
- **Lifecycle is cheap.** Deleting an application means tagging its branch and deleting it. Restoring it means pushing the tag back as a branch.
- **Trade-off:** there are no transactions across applications.

### Why one file per record

- **Small commits.** A write touches one small file, so commits stay small, diffs stay readable, and `git log -- <collection>/<id>.json` is the record's history.
- **Free ETags.** A record's ETag is the git blob id of its file. Cairn computes it locally (SHA-1 of `blob <length>\0` plus the bytes), with no extra round trip, and it is the same id git shows.
- **Content-addressed caching.** Blobs never change, so once fetched they can be cached forever.
- **The alternative,** one file per collection, would make every write rewrite the whole collection, make writers of different records conflict on the same file, and make every blob large.
- **Trade-offs:**
  - A collection is a directory: listing it means reading a git tree, and filtering means reading the files (bounded, see [Limitations](#limitations-and-why)).
  - Directory sizes are bounded by what GitHub's tree API returns.

## Write path

Every change to an existing application runs the same compare-and-swap loop. `Store::transact` runs it for records and batches, `update_app_doc` for keys and the description, `put_collection` for schemas, and `delete_collection_step` for each commit of a collection delete. (Creating an application creates a new branch and fails if one exists. Deleting one tags the branch, then deletes it.)

1. **Prepare once.** Validate every name, and fix generated ids, the timestamp and a random write id before the first attempt. Every attempt then writes identical bytes, and every record file it writes carries the write id.
2. **Snapshot.** One GraphQL query returns the branch head's commit id and, at that same commit, `_app.json` plus every file the write touches. The head and the files are read atomically. A schema change and a collection delete also list the collection at that exact commit (`Backend::list_dir_at`), so what they check or delete is exactly what the commit replaces.
3. **Apply in memory.** In order, for each operation: check the precondition against the snapshot, apply the merge patch, validate the schema, and enforce the record size. Then compute the net file changes against the snapshot.
4. **Skip no-ops.** If nothing changed, return now: no commit.
5. **Commit with compare-and-swap.** Call GraphQL `createCommitOnBranch` with `expectedHeadOid` set to the snapshot's head. GitHub applies the commit only if the branch still points there. The message records who and which request:

   ```
   cairn(shop): patch products/sku-42

   Actor: key:27f5b6e4ab151405
   Request: 2ce5fcde65c5cf7a
   ```

6. **Retry on conflict.** If the head moved, wait with jitter and start again from step 2. The wait is 20 to 60 ms after the first attempt and doubles each time, up to 320 to 960 ms after the fifth. If the sixth attempt fails too, answer `503 write_contention` at once. If the branch is gone at commit time (the application was deleted meanwhile), answer `404 app_not_found`. Before a record write or batch answers any error after a commit attempt, it takes one last snapshot: if its commit landed after all, it answers success instead (see below).

Why compare-and-swap and not locks: Cairn has nowhere to keep a lock. GitHub offers an atomic compare-and-swap on a branch head, and optimistic concurrency costs nothing while writers rarely collide, which is the workload Cairn is built for.

What this gives:

- **Atomicity.** A write or a batch lands as one commit, or not at all. The one exception is deleting a collection of more than 1,000 records, which takes several commits ([collection deletes](#collection-deletes)).
- **Exact preconditions.** An `If-Match` is checked against the exact state the commit replaces, never against a stale read.
- **One order of writes per application.** The branch head orders them: writes are linearizable.
- **No lost updates for patches.** A `PATCH` that loses a race is re-applied on top of the newer data, so concurrent patches to different fields both survive. A `PUT` replaces whatever is there, unless it carries `If-Match`.

GraphQL is used for writes because `createCommitOnBranch` adds and deletes any number of files in one call, conditioned on `expectedHeadOid`. With the REST git-data API, the same commit takes a blob per file, a tree, a commit and a ref update. That is more calls, and more of them create content (see [Limitations](#limitations-and-why)).

### Retries after a lost response

The commit mutation is retried once after a transport failure. Because it carries `expectedHeadOid`, it can never commit twice: if the first attempt did land, the retry finds the head moved, and the loop takes a new snapshot. That next attempt must then recognise its own commit, or it would apply the operations a second time.

- **Records and batches.** Every record file a transaction writes carries its write id (step 1). If any record in the new snapshot carries it, the earlier attempt landed. Cairn returns that attempt's results, with their original statuses, and commits nothing.
- **Deletes.** A deleted file leaves nothing to carry a write id. So on a retry, deleting a record that is already gone succeeds.
- **Keys, schemas and the description.** Each change to `_app.json` is idempotent, and a change that leaves the file as it is makes no commit. A retry finds its change already there and returns. A new key is generated once per request, so a retry finds that same key stored and returns it, instead of adding a second one.
- **Collection deletes.** A retry checks whether the files the lost attempt was deleting are gone, and for the last commit the schema too. If so, it counts them as deleted and carries on.

| Operation whose commit landed but whose response was lost | Answer |
|---|---|
| `create` | `201`, not `409 record_exists` |
| `put` | `201` if it created the record, else `200`; with `If-Match` or `If-None-Match`, not `412` |
| `patch` | `200`, not `412` when it carried `If-Match`; the patch is applied once |
| `delete`, with or without `If-Match` | `200` with `deleted: true`, not `404` |
| Batch | `200` with the landed attempt's results; nothing is applied twice |
| Create or revoke a key, set a schema, update the description | The answer the first attempt would have given |

The limits of this protection:

- **Deletes, and races.** Cairn cannot tell its own landed delete from another writer's, and it treats every attempt that follows a failed commit as a possible retry, not only those after a lost response. So a `DELETE` that loses the race for the head and then finds the record gone answers `200`, even with `If-Match`, and two concurrent deletes of one record can both succeed. A record that was changed rather than deleted meanwhile still fails `If-Match` with `412`.
- **Overwritten records.** If other writers overwrite every record of the landed attempt during the wait before the retry, the retry cannot see its write id and applies the operations again. That can end in `409` or `412`, or delete a record that was re-created meanwhile.
- **No attempt left.** When a record write or batch is about to answer an error after a commit attempt (the sixth attempt lost too, `upstream_rate_limited`, `upstream_unavailable`, …), it takes one last snapshot and answers success if its write id is there (for deletes only: if every target is gone). If that snapshot fails too, it answers the error although the write may have landed. Key, schema and description changes take no last look: their sixth lost response answers `503 write_contention`.
- **One request only.** A request sent again by the client is a new transaction with a new write id. A re-sent `POST` creates a second record, a re-sent `DELETE` gets `404`, and a re-sent conditional write gets `412`. [API.md](API.md#retrying-safely) explains how to retry safely.

### Collection deletes

A collection delete removes at most 1,000 record files per commit, so a large collection never needs one oversized commit. `delete_collection` calls `delete_collection_step` until the collection is gone. Each step is a compare-and-swap loop of its own: it lists the collection at its snapshot commit, deletes up to 1,000 of those files, and, in the last step, removes the schema from `_app.json`.

- **Small collections.** A collection of 1,000 records or fewer goes in one atomic commit, named `delete collection <name> (<n> records)`.
- **Large collections.** A larger one takes several commits, each named `delete collection <name> (part: <n> records)`. Other writes can land between them, and records written to the collection meanwhile are deleted too.
- **Failures midway.** If the request fails midway, the commits made so far stand. Repeating the request continues the delete, and names its commits by the same rules: a repeat with 1,000 records or fewer left makes one commit named `(<n> records)`. `recordsDeleted` counts what that request deleted, including a commit whose response was lost.
- **One write token.** The request is charged once to the per-application write budget, however many commits it makes. GitHub counts every commit ([limitations](#write-throughput-is-low-and-shared)).

### No-op writes

A record write whose resulting data equals the stored data makes no commit. This covers a `PUT` of the same body, a `PATCH` that changes nothing, and a batch that creates and deletes the same record. It costs no GitHub write quota and adds no history noise, and the record keeps its version and ETag.

The same holds for `_app.json`. A change that changes nothing makes no commit and leaves its `updatedAt` as it was, but still answers `200`. Examples are setting the same description, setting the schema a collection already has, and revoking a revoked key.

## Read path

Reads use GitHub's REST API with conditional requests: Cairn sends the ETag GitHub returned last time in `If-None-Match`. GitHub states that a conditional request answered `304 Not Modified` does not count against the primary rate limit, provided the request is authorized ([best practices for the REST API](https://docs.github.com/en/rest/using-the-rest-api/best-practices-for-using-the-rest-api)). So revalidating unchanged data costs latency, not quota.

Each instance keeps three caches:

| Cache | Key | Content | Validity |
|---|---|---|---|
| Conditional | Branch or commit, and path (up to 4,096 entries) | The last `200` body and its ETag, for files and root listings | Revalidated with `If-None-Match`, or trusted for `CAIRN_READ_CACHE_TTL_MS` (default 0: always revalidate). `_app.json` is trusted for `CAIRN_AUTH_CACHE_TTL_MS` (default 5 s) when authenticating. A root listed at a commit is never revalidated. |
| Trees | Tree id (up to 512 trees) | A directory listing | Forever: a tree id names exact content |
| Blobs | Blob id (bounded by `CAIRN_BLOB_CACHE_BYTES`, default 64 MiB) | A file's text | Forever: a blob id names exact content |

A commit made by an instance drops that instance's conditional entries for the branch, so the instance reads its own writes. Every commit also puts its new blobs into the blob cache, so reading back a fresh write costs no blob fetch.

How the requests are served:

- **Record:** the REST contents API on `<collection>/<id>.json`, conditional.
- **Listing:** the branch root through the contents API (conditional), then the collection's tree through `git/trees/<id>` (cached by id), then the needed blobs through GraphQL, up to 100 per query (cached by id).
- **Large roots:** the contents API lists at most 1,000 entries. When the root listing reaches 1,000, Cairn reads the root's git tree instead: one GraphQL query for the tree id, on every listing, then the tree itself (cached by id).
- **Listing at a commit** (schema changes and collection deletes, `Backend::list_dir_at`): the same, but the root is read at the snapshot commit. A commit's root never changes, so it is fetched once per commit and never revalidated.
- **Authentication:** the same conditional read of `_app.json`, trusted for `CAIRN_AUTH_CACHE_TTL_MS` once validated.

### GitHub cost per operation

The REST budget is counted in requests, the GraphQL budget in points. Cairn's GraphQL queries and its mutation request no connections, so each costs 1 point, the minimum.

| Cairn operation | GitHub calls | Primary-limit cost |
|---|---|---|
| Authenticate an API key | Conditional REST read of `_app.json`, skipped within `CAIRN_AUTH_CACHE_TTL_MS` | 0 when unchanged (304), else 1 request |
| Authenticate the admin token | None | 0 |
| `GET` a record | 1 conditional REST read | 0 when unchanged, else 1 request |
| List, fast path | Conditional read of the branch root; the collection's tree when it changed since this instance last saw it; ⌈uncached records on the page / 100⌉ GraphQL queries | 0 when nothing changed |
| List, scan | The same, but the blobs of every record in the collection | First scan of N records: about ⌈N / 100⌉ points. Later scans pay only for records that changed. |
| Record write or batch | 1 GraphQL query (snapshot) + 1 GraphQL mutation (commit), per attempt | 2 points per attempt, 1 content-generating request |
| Write that changes nothing | 1 GraphQL query | 1 point |
| Record history | 1 REST request, never cached | 1 request |
| `GET /v1/{app}`, `GET /_collections` | Conditional reads of `_app.json` and the branch root | 0 when unchanged |
| Create, revoke a key; update the description | Snapshot + commit of `_app.json` | 2 points, 1 content-generating request |
| Set a schema | Snapshot; the collection listed at the snapshot commit; the blobs of every record not cached; commit | 2 points + ⌈uncached records / 100⌉ points, 1 or 2 requests for the listing, 1 content-generating request |
| Delete a collection | Per 1,000 records: snapshot, the collection listed at the snapshot commit, commit | Per 1,000 records: 2 points, 1 or 2 requests for the listing, 1 content-generating request |
| Create an application | 1 REST read + 3 REST writes (tree, root commit, branch) | 4 requests, 3 content-generating |
| Delete an application | 1 REST read, 1 tag creation, 1 branch deletion | 3 requests |
| List applications | 1 REST request (`git/matching-refs`, which returns every match at once) | 1 request |
| `GET /v1/admin/status` | GitHub's rate-limit endpoint and the repository | 2 requests |

For GitHub's secondary limits, points are counted differently: a GraphQL query costs 1 point, a GraphQL mutation 5, a REST `GET` 1, and a REST `POST`, `PATCH`, `PUT` or `DELETE` 5 ([rate limits for the REST API](https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api)).

## Consistency guarantees

- **Single record.** A write is atomic: it lands entirely, in one commit, or not at all.
- **Batch.** All operations land in one commit, or none do. Operations apply in order and see each other's effects.
- **Collection delete.** Atomic up to 1,000 records. A larger collection goes in several commits; a request that fails midway leaves some records deleted, and repeating it finishes the job.
- **Preconditions.** They are checked against the exact state the commit replaces.
- **Order.** Writes to one application are linearizable, ordered by its branch head. There are no transactions across applications.
- **Read-your-writes within an instance.** An instance that committed a change drops its cached view of that branch, so its next read fetches the new state.
- **Records across instances.** With the default `CAIRN_READ_CACHE_TTL_MS=0`, every read revalidates against GitHub and sees the latest commit GitHub serves. With a positive value, a read on another instance may be up to that many milliseconds old.
- **Keys and permissions across instances.** Authentication trusts a validated copy of `_app.json` for up to `CAIRN_AUTH_CACHE_TTL_MS` (default 5 s). For that long, on instances that have not seen the change, a revoked key may still work and a new key may still be refused. Set it to 0 to revalidate on every request.
- **Schemas.** Writes always validate against the schema in their own snapshot, which is current. A schema change checks the records listed at its own snapshot commit, so a record written concurrently is either checked or makes the change retry.
- **Lists.** Each page is a consistent view of one version of the collection. Two pages may come from different versions. Fast-path cursors (by id) never skip or repeat a record that existed throughout; scan cursors (by offset) can, if records are written between page requests.
- **GitHub.** Cairn adds no staleness beyond the caches above. It relies on GitHub's API to serve a commit once `createCommitOnBranch` has returned.

## Security model

**API keys.**

- A key has the form `ck_<id>_<secret>`. The id is 8 random bytes (16 hex characters) and is stored in clear, so a key can be found without scanning. The secret is 32 bytes (256 bits) from the operating system's random source, encoded as base64url.
- Cairn stores only `HMAC-SHA256(pepper, "cairn-key-v1:" + id + ":" + secret)`, in `_app.json`. The pepper (`CAIRN_KEY_PEPPER`) exists only in the server's environment. A leaked copy of the data repository is therefore not enough to test guesses offline. Because secrets carry 256 bits of entropy, a deliberately slow password hash would add nothing.
- The secret is shown once, at creation. Listings never include secrets or hashes.

**Comparisons.** Key hashes are compared in constant time. The admin token is compared by hashing both sides with SHA-256 and comparing the digests in constant time, so neither its length nor a common prefix leaks through timing.

**No existence oracle.** These all get the same `401 Invalid API key`:

- an unknown application,
- a key of another application,
- a malformed key,
- a wrong secret.

"Revoked or expired" is reported only after the secret has been verified. Failed attempts are throttled per client IP. On Vercel, `x-real-ip` and `x-forwarded-for` are set by the platform, which does not forward client-supplied values ([request headers](https://vercel.com/docs/headers/request-headers)).

**Admin token.**

- It comes only from the environment, must be at least 32 characters, and must differ from the pepper.
- API keys never pass admin routes.
- Destructive routes (deleting an application or a collection) require `?confirm=<name>`. A deleted application stays recoverable from its archive tag.

**GitHub credentials never leave the server.**

- The token or App key lives only in the environment, and its `Debug` output is redacted.
- GitHub failures reach clients as generic `upstream_*` codes. The detail (status, GitHub's message) goes to the function log, not into the response. The one exception is `GET /v1/admin/status`, which needs the admin token: it reports the HTTP status or network error of its own checks. Errors that are not `upstream_*` codes, such as `413 payload_too_large` or `422 collection_too_large`, carry a fixed message, never GitHub's text.
- Network errors are stripped of URLs before they are logged.
- The access log records the method, path (without the query string), status, duration and request id. It never records headers or bodies.

**Input validation.**

- Every application name, collection name, record id and key id is checked against a strict allowlist before it is used, on every route. There are no slashes, no leading dots, no `..`, and no `.json` suffix on ids.
- An invalid application name gets `400 invalid_name` with the admin token. With an API key it gets the same `401` as a wrong key, so names cannot be probed.
- Request bodies are size-limited, and control bodies reject unknown fields.

**Fail closed.** If required environment variables are missing or invalid, every request gets `500 server_misconfigured`, naming the variables but never their values. The function never runs half-configured.

**Least privilege.** The recommended token is a fine-grained personal access token limited to the data repository, with Contents read and write. `GET /v1/admin/status` warns if the repository is not private or the token cannot write.

## Limitations and why

### Write throughput is low, and shared

**Why.** GitHub's secondary rate limits allow "no more than 80 content-generating requests per minute and no more than 500 content-generating requests per hour". On top of that, a GraphQL mutation costs 5 of the 2,000 secondary-limit points allowed per minute, and at most 100 requests may be in flight at once ([rate limits for the REST API](https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api), verified December 2026).

GitHub does not list which requests count as content-generating; Cairn assumes every commit does. Every application of a deployment writes through the same GitHub identity, so they share this budget.

Each commit is also a GitHub round trip, and writes to one application are serialized by the compare-and-swap on its branch head.

**What Cairn does:**

- The batch endpoint puts up to `CAIRN_MAX_BATCH_OPS` operations (100 by default, up to 1,000) into one commit.
- Writes that change nothing make no commit.
- A per-application write budget (`CAIRN_RATE_WRITES_PER_APP_PER_MIN`, 60 per instance by default) slows down one application on one instance. It is a token bucket that starts full and refills continuously, so it admits up to twice its value in any 60 seconds: 60 per minute sustained, with bursts to 120. It therefore does not guarantee GitHub's limits. To stay under 80 per minute even in a burst, set it to 40 or less. To stay under 500 per hour, set it to 8 or less (at most 488 in any hour). A collection delete counts once, however many commits it makes (below).
- When GitHub refuses anyway, Cairn answers `503 upstream_rate_limited` with GitHub's `Retry-After`, and does not retry rate-limited calls itself, as GitHub's guidance asks.

**Large collection deletes.** Deleting a collection makes one commit per 1,000 records ([collection deletes](#collection-deletes)). Each of those commits counts against GitHub's content-creation limits, 80 per minute and 500 per hour, but the request is charged only once to `CAIRN_RATE_WRITES_PER_APP_PER_MIN`. A very large delete can therefore stop partway with `503 upstream_rate_limited`. It must also finish within the function's maximum duration, 300 seconds by default on Fluid compute ([Vercel Functions limits](https://vercel.com/docs/functions/limitations)). Past that, Vercel ends the request with its own `504` (`FUNCTION_INVOCATION_TIMEOUT`), not a Cairn JSON error. Either way, the commits made so far stand, and repeating the request later continues the delete.

**Rejected:**

- Queuing writes in the function: Cairn has no durable place for a queue, and an acknowledged write must be a committed write.
- Spreading writes over several GitHub identities: that would sidestep GitHub's limits instead of respecting them.

### Primary rate limits

**Why.**

- **Personal access token.** It gets 5,000 REST requests per hour, counted per user across every token and tool of that user.
- **GraphQL.** It has its own budget of 5,000 points per hour for a user.
- **GitHub App installation.** It gets a separate budget: at least 5,000 requests per hour, growing with the number of repositories and users it covers, up to 12,500. Installations owned by a GitHub Enterprise Cloud organization get 15,000 REST requests and 10,000 GraphQL points per hour ([REST](https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api), [GraphQL](https://docs.github.com/en/graphql/overview/rate-limits-and-query-limits-for-the-graphql-api)).

An App installed on one repository therefore gets the same 5,000 per hour as a token. The benefit is that the budget is its own, not shared with your other tools.

**What Cairn does:**

- Reads are conditional, so unchanged data costs nothing on the primary limit.
- Blobs and trees are cached by content id.
- Key checks reuse `_app.json` for `CAIRN_AUTH_CACHE_TTL_MS`.
- `GET /v1/admin/status` shows the remaining REST and GraphQL quota.
- Use a GitHub App when other tools share your account's budget.

### Rate limits and caches are per instance

**Why.** Instances share no memory, and Cairn has no shared store by design.

**What Cairn does:**

- The token buckets stop a single client from hammering a warm instance, slow down key guessing, and keep one application from draining the write quota through one instance.
- For a hard limit across instances, put a Vercel Firewall rate-limit rule in front ([DEPLOY.md](DEPLOY.md#global-rate-limit-with-the-vercel-firewall)).
- Caches are either content-addressed or revalidated, so a cold or stale instance never serves wrong data. It only spends more GitHub calls.

### Queries scan; there are no secondary indexes

**Why.** Git can look files up by path, nothing else. An index would be extra files rewritten by every commit: write amplification, and a single file that every writer conflicts on.

**What Cairn does:**

- Unfiltered listings in id order are cut straight from the sorted tree and read only the page's records.
- Filtered or data-sorted queries read the whole collection (cached per instance, so repeats read only what changed). Above `CAIRN_MAX_SCAN` records (10,000 by default), they fail fast with `422 query_too_large` instead of timing out.
- Setting a new schema checks every record, so it gets the same `422 query_too_large` above `CAIRN_MAX_SCAN` records. Removing a schema reads no records and always works.
- Design ids so that id order is the order you page in most (generated ids sort by creation time), and split collections that outgrow a scan.

### Record size

**Why.** GitHub's contents API returns a file inline only up to 1 MB. Every record travels base64-encoded inside commit mutations. Large blobs crowd the per-instance cache.

**What Cairn does:**

- The stored record file (data plus metadata) is capped at `CAIRN_MAX_RECORD_BYTES`: 512 KiB by default, never more than 1 MiB.
- An oversized write gets `413` and makes no commit.
- A single blob larger than a quarter of the blob cache is never cached.

### Request and response bodies

**Why.** Vercel Functions accept request bodies up to 4.5 MB and return responses up to 4.5 MB ([Vercel Functions limits](https://vercel.com/docs/functions/limitations)).

**What Cairn does:**

- Cairn refuses bodies over 4 MiB itself, so clients get a JSON error rather than a platform error page.
- Lists are paged (at most 1,000 records per page), and `fields` trims records.
- With large records, keep `limit` small, or a page can exceed the response cap.

### Git history only grows

**Why.** Every change is a commit, and that history is the audit log and the backup. Deleting a record, a collection or an application removes it from the branch head, not from history, and archive tags keep deleted applications reachable. GitHub recommends repositories stay "ideally less than 1 GB, and less than 5 GB is strongly recommended" ([about large files](https://docs.github.com/en/repositories/working-with-files/managing-large-files/about-large-files-on-github)).

**What Cairn does:**

- Cairn keeps history on purpose, and skips no-op commits.
- Erasing data for good (for example, personal data) means rewriting the repository's history outside Cairn and deleting the archive tags. Follow GitHub's guide to removing sensitive data from a repository.

### Freshness across instances is eventual for keys

**Why.** Revalidating `_app.json` on every request would add a GitHub round trip to every request, and spend secondary-limit points even when the answer is `304`.

**What Cairn does.** A short, bounded trust window: `CAIRN_AUTH_CACHE_TTL_MS`, 5 seconds by default, adjustable down to 0. Record reads revalidate on every request by default (`CAIRN_READ_CACHE_TTL_MS=0`).

### Directory sizes

**Why.** The branch root is listed through the contents API, which returns at most 1,000 entries for a directory. A collection is listed through the git trees API. GitHub marks a tree response `truncated` when it holds more entries than its maximum, which it documents as 100,000 entries or 7 MB for recursive listings ([git trees](https://docs.github.com/en/rest/git/trees), verified December 2026).

**What Cairn does:**

- When the root listing reaches 1,000 entries, Cairn reads the root's git tree instead, so the number of collections per application is not capped at 1,000. That costs one more GraphQL point per listing.
- A collection whose tree comes back truncated is refused with `422 collection_too_large` rather than listed partially. This applies to lists, `GET /_collections/{collection}`, schema changes and collection deletes. Its records can still be read, written and deleted by id.
- Filtered queries hit `CAIRN_MAX_SCAN` (10,000 records by default) long before that. Keep collections well below the limit, and split large ones.

### The Vercel Rust runtime is Beta

**Why.** Vercel describes the Rust runtime as "available in Beta on all plans" ([Rust runtime](https://vercel.com/docs/functions/runtimes/rust)). Its behaviour and limits may change.

**What Cairn does.** Cairn is coupled to it as thinly as possible. The whole API is an ordinary axum `Router`. `api/main.rs` only wraps it in `VercelLayer`, and the same router runs under `axum::serve` in `examples/dev.rs`. Moving to another host is a new `main` of a dozen lines.

### Latency

Every uncached read and every write involves at least one GitHub API round trip, and a write involves two. Cairn suits configuration, content and low-traffic application data. It does not suit latency-critical hot paths or high-volume event streams.

### Not a general-purpose database

There are no transactions across applications, no joins, no aggregations, no full-text search and no change feed. The git history is the closest thing to a change feed. GitHub's Acceptable Use Policies prohibit excessive automated bulk activity and let GitHub limit accounts whose use is excessive, so keep the workload small.
