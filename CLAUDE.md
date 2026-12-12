# Cairn

A JSON document database served by one Vercel Rust function (axum, `vercel_runtime`, the Beta Rust runtime on Fluid compute). All data lives in a private GitHub repository:

- one branch per application (`apps/<app>`),
- one JSON file per record,
- one commit per write.

User documentation: `README.md`, `docs/API.md`, `docs/DEPLOY.md`, `docs/ARCHITECTURE.md`.

## Layout

```
api/main.rs           the only binary: cairn::app_from_env() behind VercelLayer
src/lib.rs            app_from_env, app_with_backend
src/config.rs         environment variables, validated; errors become 500 server_misconfigured
src/error.rs          ApiError, error codes, upstream error mapping and logging
src/http/mod.rs       router, request id, security headers, CORS, access log
src/http/handlers.rs  authentication, permissions, body parsing, one handler per route
src/http/ratelimit.rs per-instance token buckets
src/engine/mod.rs     Store: apps, keys, collections, records, the compare-and-swap write loop
src/engine/model.rs   stored file formats (_app.json, records) and API views
src/engine/query.rs   list grammar: filters, sort, fields, cursors
src/engine/schema.rs  JSON Schema subset
src/engine/patch.rs   JSON Merge Patch
src/backend/mod.rs    the git-shaped Backend trait and BackendError
src/backend/github.rs GitHub REST + GraphQL backend, caches
src/backend/memory.rs in-memory backend for tests and local development
src/keys.rs           API key format, HMAC with pepper, constant-time checks
src/names.rs          name validation for apps, collections, record ids, key ids
src/ids.rs            random bytes, record ids, request ids
examples/dev.rs       local server (in-memory unless CAIRN_DEV_GITHUB=1)
tests/                integration tests; live_github.rs is ignored unless run explicitly
clients/typescript/   dependency-free TypeScript client
```

## Commands

```sh
cargo test                                   # all tests, no network
cargo clippy --all-targets -- -D warnings    # CI fails on any warning
cargo fmt                                    # CI runs cargo fmt --check
cargo run --example dev                      # http://127.0.0.1:3000, in-memory, prints the admin token
cargo build --release --bin main             # what Vercel builds
```

## Invariants

- **The compare-and-swap loop.** Every change to an application branch goes through it: snapshot, apply in memory, commit with the expected head, retry on `Conflict`. The loop lives in `Store::transact`, `update_app_doc`, `put_collection` and `delete_collection_step` (`delete_collection` calls the step once per 1,000-record chunk). Never write to a branch any other way, and never commit without the expected head.
- **Decisions rest on the snapshot.** A check or delete that depends on a collection's contents lists it with `Backend::list_dir_at(<snapshot head>, ...)`, never `list_dir`, so it sees exactly the state the commit replaces.
- **Retries recognise their own commit.** Ids, the timestamp and the write id are fixed before the first attempt, and every record file a transaction writes carries `writeId`. A retry that finds it returns the landed attempt's outcomes. `update_app_doc` closures must be idempotent, and a change that changes nothing makes no commit.
- **No secrets in logs or responses.** That covers the admin token, the pepper, the GitHub token, the App private key, API key secrets and key hashes. Upstream details go to the log through `error.rs`, which maps every `BackendError` to an API error; clients get generic `upstream_*` codes or fixed messages (`DirectoryTooLarge` becomes `422 collection_too_large`). Keep the redacting `Debug` impls.
- **Names are validated first.** Use `src/names.rs` before a name reaches a path, a branch name or a GitHub request.
- **One `[[bin]]`.** Keep the single `[[bin]]` (`api/main.rs`): Vercel's Rust runtime deploys every `[[bin]]` as a function. Put tools in `examples/`.
- **Error codes are API.** Never rename one. Add new ones to the table in `docs/API.md`.
- **Docs follow code.** When a route, status code, header, environment variable or limit changes, update `docs/API.md`, `docs/DEPLOY.md` and `.env.example` in the same commit.
- **Tests need no network.** Use the in-memory backend or `wiremock`. Only `tests/live_github.rs` talks to GitHub, and it is `#[ignore]`d.

## Git

Work is committed directly on `main`; do not create branches. Commit messages describe the change only, with no attribution trailers.
