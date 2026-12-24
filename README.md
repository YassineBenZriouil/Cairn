# Cairn

**[Website](https://cairn.benzriouil.com)** · [API](docs/API.md) · [Deploy](docs/DEPLOY.md) · [Architecture](docs/ARCHITECTURE.md)

Cairn is a JSON document database that runs as one Rust function on Vercel and keeps all its data in a private GitHub repository. There is no database server to run or pay for. Applications use a REST API with API keys. Every application lives on its own git branch, every record is one JSON file, and every write is a git commit. The whole history of your data is therefore yours to inspect, back up and restore with ordinary git tools. Cairn suits small applications, prototypes, configuration and content that need durable, auditable storage with nothing to operate.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/media/hero-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="docs/media/hero-light.png">
  <img alt="A record from the live demo application, as Cairn returns it" src="docs/media/hero-dark.png" width="100%">
</picture>

## Demo

![Requests to the live Cairn API and the website's demo proxy, with their real JSON responses](docs/media/demo.gif)

The same recording as video: [demo.mp4](docs/media/demo.mp4). It was recorded before Cairn moved to benzriouil.com, so the addresses in it no longer work. To see live responses, open [cairn-api.benzriouil.com/v1/health](https://cairn-api.benzriouil.com/v1/health) or [cairn.benzriouil.com/api/demo/elements/carbon](https://cairn.benzriouil.com/api/demo/elements/carbon) in a browser.

## Website

<p>
  <img alt="Cairn website, dark theme" src="docs/media/landing-dark.png" width="49%">
  <img alt="Cairn website, light theme" src="docs/media/landing-light.png" width="49%">
</p>
<p>
  <img alt="The live demo on the Cairn website, dark theme" src="docs/media/landing-demo-dark.png" width="49%">
  <img alt="The live demo on the Cairn website, light theme" src="docs/media/landing-demo-light.png" width="49%">
</p>

## Features

- **API.** A REST API under `/v1`, with a uniform JSON envelope, stable error codes and request ids.
- **Data model.** Applications hold collections, collections hold records, and a record is a JSON object with an id, a version and timestamps.
- **API keys.** Each key belongs to one application, with `read`, `write`, `delete` or `admin` permissions. A key can be limited to some collections and can expire. One admin token manages everything.
- **Concurrency.** Optimistic concurrency with ETags (`If-Match`, `If-None-Match`). Atomic batches of up to 100 writes (by default) in one commit.
- **Queries.** Filters with eleven operators on nested fields, multi-field sorting, field projection and cursor pagination.
- **Schemas.** Optional validation per collection, with a strict subset of JSON Schema that rejects unknown keywords.
- **History.** Every change is a commit that records the actor and the request id. Each record has a history endpoint. A deleted application is archived as a git tag first.
- **Security.**
  - API keys are stored as peppered HMACs, and every comparison runs in constant time.
  - Wrong keys cannot reveal whether an application exists.
  - GitHub credentials never leave the server.
  - Names are validated before they become paths.
- **Rate limits** per key, per application and per client IP. CORS is off unless you allow origins.
- **Hosting.** Runs on Vercel's Hobby plan. A dependency-free TypeScript client is in [`clients/typescript`](clients/typescript).

## Quick start

To see Cairn working first, try the live demo on the website: [cairn.benzriouil.com](https://cairn.benzriouil.com).

You need a GitHub account, a Vercel account, the [Vercel CLI](https://vercel.com/docs/cli), `openssl` and `jq`. [docs/DEPLOY.md](docs/DEPLOY.md) explains each step in detail.

**1. Create the data repository.** It must be private and have at least one commit:

```sh
gh repo create cairn-data --private --add-readme
```

(Or on github.com: New repository, Private, tick "Add a README file".)

**2. Create a token.** On GitHub, go to Settings → Developer settings → Personal access tokens → Fine-grained tokens → Generate new token. Limit it to the `cairn-data` repository, with **Contents: Read and write** (Metadata: Read-only is added automatically). Copy it.

**3. Deploy.** From the Cairn source directory:

```sh
vercel login
vercel link                                   # create a new project, e.g. "cairn"

CAIRN_ADMIN_TOKEN=$(openssl rand -base64 48)
CAIRN_KEY_PEPPER=$(openssl rand -base64 48)
printf '%s\n%s\n' "$CAIRN_ADMIN_TOKEN" "$CAIRN_KEY_PEPPER"   # save both in a password manager

printf '%s' "$CAIRN_ADMIN_TOKEN" | vercel env add CAIRN_ADMIN_TOKEN --environment production --sensitive
printf '%s' "$CAIRN_KEY_PEPPER"  | vercel env add CAIRN_KEY_PEPPER  --environment production --sensitive
printf '%s' 'your-user/cairn-data' | vercel env add CAIRN_GITHUB_REPO --environment production --no-sensitive
vercel env add CAIRN_GITHUB_TOKEN --environment production --sensitive        # paste the token

vercel deploy --prod
```

**4. Create an application.** Use the project's production domain:

```sh
CAIRN_URL=https://your-project.vercel.app

curl "$CAIRN_URL/v1/admin/status" -H "Authorization: Bearer $CAIRN_ADMIN_TOKEN"   # "reachable": true

CAIRN_KEY=$(curl -s -X POST "$CAIRN_URL/v1/admin/apps" \
  -H "Authorization: Bearer $CAIRN_ADMIN_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"name": "shop"}' | jq -r '.data.key.secret')
echo "$CAIRN_KEY"                             # the app's admin key, shown only once
```

**5. Use it.**

```sh
# Create a record with a generated id
curl -X POST "$CAIRN_URL/v1/shop/products" -H "Authorization: Bearer $CAIRN_KEY" \
  -H 'Content-Type: application/json' -d '{"name": "Lamp", "price": 30}'

# Create or replace a record with your own id
curl -X PUT "$CAIRN_URL/v1/shop/products/sku-42" -H "Authorization: Bearer $CAIRN_KEY" \
  -H 'Content-Type: application/json' -d '{"name": "Chair", "price": 120}'

# Read it
curl "$CAIRN_URL/v1/shop/products/sku-42" -H "Authorization: Bearer $CAIRN_KEY"

# Change some fields
curl -X PATCH "$CAIRN_URL/v1/shop/products/sku-42" -H "Authorization: Bearer $CAIRN_KEY" \
  -H 'Content-Type: application/json' -d '{"price": 99}'

# Query
curl -g "$CAIRN_URL/v1/shop/products?filter[price][lt]=100&sort=-price" -H "Authorization: Bearer $CAIRN_KEY"

# Delete
curl -X DELETE "$CAIRN_URL/v1/shop/products/sku-42" -H "Authorization: Bearer $CAIRN_KEY"
```

Open the data repository on GitHub. The branch `apps/shop` holds one file per record under `products/`, and one commit per change.

## API overview

All routes are under `/v1`. Send the credential as `Authorization: Bearer <token>` or `X-API-Key: <token>`. The full reference is [docs/API.md](docs/API.md).

| Method and path | What it does |
|---|---|
| `GET /v1/health` | Liveness check, no credential |
| `GET /v1/admin/status` | GitHub connectivity, quota and settings (admin token) |
| `GET`, `POST /v1/admin/apps` | List or create applications (admin token) |
| `GET`, `PATCH`, `DELETE /v1/admin/apps/{app}` | Read, describe or delete an application (admin token) |
| `GET /v1/{app}` | The application and its collections |
| `GET`, `POST /v1/{app}/_keys`, `DELETE /v1/{app}/_keys/{keyId}` | List, create and revoke API keys |
| `GET /v1/{app}/_collections` | List collections |
| `GET`, `PUT`, `DELETE /v1/{app}/_collections/{collection}` | Read a collection, set its schema, delete it |
| `GET /v1/{app}/{collection}` | List and query records |
| `POST /v1/{app}/{collection}` | Create a record with a generated id |
| `GET`, `PUT`, `PATCH`, `DELETE /v1/{app}/{collection}/{id}` | Read, create or replace, merge-patch, delete a record |
| `GET /v1/{app}/{collection}/{id}/_history` | The commits that changed a record |
| `POST /v1/{app}/_batch` | Several writes, all or nothing, in one commit |

## How it works

Each application is a branch (`apps/<app>`) of the private data repository, holding an `_app.json` with its settings and hashed keys, and one `<collection>/<id>.json` file per record.

**Writes.** A write reads the branch head and the files it touches in one GraphQL query, then applies the change in memory. It commits with GitHub's `createCommitOnBranch` mutation, which only succeeds if the branch head has not moved. If the head has moved, the write retries on fresh data. A write is therefore atomic, preconditions are exact, and concurrent writers never overwrite each other unknowingly. If GitHub applied a commit but its answer was lost, the retry recognises the commit by a write id stored in each record file, so nothing is applied twice.

**Reads.** Reads use conditional requests, which cost no GitHub quota when nothing changed. File contents are cached in memory by their git object id.

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) explains the design, the costs and the guarantees.

## Limitations

Cairn trades throughput and query power for having nothing to operate. Know its limits before you rely on it:

- **Few writes.** Every write is a GitHub commit, made with two GitHub API round trips. GitHub allows about 80 content-generating requests per minute and 500 per hour, shared by every application of a deployment. Group writes into batches (up to 100 operations per commit). Deleting a large collection takes one commit per 1,000 records.
- **Queries scan.** There are no secondary indexes. A filtered or sorted query reads the whole collection, and collections over 10,000 records (`CAIRN_MAX_SCAN`) refuse such queries and new schemas. Listing in id order stays cheap until a collection holds more records than GitHub lists in one response (documented as 100,000); past that, its records can only be reached by id.
- **Small records.** A record is at most 512 KiB by default (1 MiB at most). Requests are limited to 4 MiB, and Vercel caps request and response bodies at 4.5 MB.
- **Per-instance limits.** Rate limits and caches are per function instance, not global. Use a [Vercel Firewall rule](docs/DEPLOY.md#global-rate-limit-with-the-vercel-firewall) for a global limit.
- **Key propagation.** A revoked key may keep working on other instances for up to 5 seconds (`CAIRN_AUTH_CACHE_TTL_MS`).
- **History only grows.** Deleted data stays in the git history and in archive tags until you rewrite the repository yourself.
- **Narrow scope.** There are no transactions across applications, no joins, no aggregations and no full-text search.
- **Beta runtime.** The Vercel Rust runtime is in Beta.

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#limitations-and-why) gives the reasons and the workarounds.

## Local development

Requirements: a stable Rust toolchain, 1.88 or later (the crate uses the 2024 edition and let-chains).

```sh
cargo run --example dev                 # http://127.0.0.1:3000, in-memory data
curl http://127.0.0.1:3000/v1/health
```

The development server prints its admin token at startup (set `CAIRN_ADMIN_TOKEN` to choose it, and `PORT` to change the port). Its data is lost when it stops.

To run it against a real repository instead, use a separate data repository for development:

```sh
cp .env.example .env                    # fill in the required values
set -a; source .env; set +a
CAIRN_DEV_GITHUB=1 cargo run --example dev
```

## Tests

```sh
cargo test                                  # every test except the live one; no network needed
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The tests run the real router over the in-memory backend, and the GitHub backend against a mock GitHub server. CI runs the three commands above and a release build.

### Live test against GitHub

`tests/live_github.rs` drives the real router against a real repository. It covers:

- an application's whole life,
- conditional requests,
- queries,
- batches,
- history,
- concurrent writers.

It is ignored by default. To run it, use a scratch repository, never your production data repository. The repository must be private and have at least one commit, and the token needs Contents read and write on it.

```sh
CAIRN_LIVE_GITHUB_REPO=your-user/cairn-scratch CAIRN_LIVE_GITHUB_TOKEN=github_pat_... \
  cargo test --test live_github -- --ignored --nocapture
```

The test creates an application named `live-<random>` and deletes it, and its archive tag, at the end. It removes them even when an assertion fails.

## Project layout

```
api/main.rs          the Vercel function: the router behind vercel_runtime
src/http/            routes, authentication, permissions, rate limits, JSON envelope
src/engine/          applications, keys, records, queries, schemas, transactions
src/backend/         storage: GitHub (REST + GraphQL) and in-memory
src/config.rs        environment variables
examples/dev.rs      local development server
clients/typescript/  TypeScript client
docs/                API reference, deployment guide, architecture
```
