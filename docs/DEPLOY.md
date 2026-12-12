# Deploying Cairn

This guide deploys Cairn on Vercel's Hobby plan, with a private GitHub repository as its storage. It takes about fifteen minutes.

You need:

- a GitHub account,
- a Vercel account,
- the Vercel CLI (`npm i -g vercel`; the `--environment` flag used below needs version 64.6 or later),
- `openssl`,
- the GitHub CLI `gh`, optional.

Vercel's Hobby plan is meant for personal, non-commercial projects. Check Vercel's terms before you use it for a business.

## Contents

1. [Create the data repository](#1-create-the-data-repository)
2. [Give Cairn access to it](#2-give-cairn-access-to-it)
3. [Generate the secrets](#3-generate-the-secrets)
4. [Create the Vercel project and set the variables](#4-create-the-vercel-project-and-set-the-variables)
5. [Deploy](#5-deploy)
6. [Verify](#6-verify)

Then:

- [Environment variables](#environment-variables)
- [Rotating secrets](#rotating-secrets)
- [Global rate limit with the Vercel Firewall](#global-rate-limit-with-the-vercel-firewall)
- [Region](#region)
- [Backup and recovery](#backup-and-recovery)
- [Troubleshooting](#troubleshooting)

## 1. Create the data repository

Create a new private repository that holds nothing but Cairn's data. It needs at least one commit: Cairn adds one branch per application next to `main`, and GitHub cannot add branches to an empty repository.

```sh
gh repo create cairn-data --private --add-readme
```

On the web: **New repository**, choose **Private**, tick **Add a README file**, then **Create repository**.

Cairn never changes `main`, so the README can describe what the repository is.

## 2. Give Cairn access to it

Choose one of two options.

### Option A: a fine-grained personal access token

This is the simplest option.

1. On GitHub, open **Settings → Developer settings → Personal access tokens → Fine-grained tokens → Generate new token**.
2. **Token name:** `cairn`. **Expiration:** pick a date and put a reminder in your calendar, because Cairn stops working when the token expires.
3. **Resource owner:** the account or organization that owns the data repository. An organization may need to approve the token.
4. **Repository access:** **Only select repositories**, then pick the data repository only.
5. **Permissions → Repository permissions:**
   - **Contents:** Read and write.
   - **Metadata:** Read-only. GitHub selects it automatically.

   Grant nothing else.
6. **Generate token** and copy it (`github_pat_...`). GitHub shows it only once.

A personal token's requests count against your account's rate limit of 5,000 requests per hour, which every other token and tool of that account shares.

### Option B: a GitHub App

Use an App when other tools already use your account's budget, or when an organization should own the access. An App installation has its own rate limit: at least 5,000 requests per hour, more for installations that cover many repositories or users ([rate limits](https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api)).

1. On GitHub, open **Settings → Developer settings → GitHub Apps → New GitHub App**.
2. Fill in the basic fields:
   - **GitHub App name:** any unique name.
   - **Homepage URL:** any URL, for example your deployment's.
   - **Webhook:** untick **Active**.
3. Set **Repository permissions:**
   - **Contents:** Read and write.
   - **Metadata:** Read-only.
4. **Where can this GitHub App be installed?** Only on this account.
5. **Create GitHub App.** Note the **App ID** shown on the settings page.
6. Under **Private keys**, choose **Generate a private key**. Your browser downloads a `.pem` file.
7. Choose **Install App**, pick the account, then **Only select repositories** with the data repository, and **Install**. The installation ID is the number at the end of the page address you land on, `.../settings/installations/<installation id>`.

Cairn creates the short-lived installation tokens itself and renews them before they expire.

## 3. Generate the secrets

Cairn needs two secrets of its own:

- **The admin token** opens every route of every application.
- **The key pepper** is the HMAC key that protects the stored API keys.

Generate them into shell variables:

```sh
CAIRN_ADMIN_TOKEN=$(openssl rand -base64 48)
CAIRN_KEY_PEPPER=$(openssl rand -base64 48)
printf 'admin token: %s\nkey pepper:  %s\n' "$CAIRN_ADMIN_TOKEN" "$CAIRN_KEY_PEPPER"
```

Save both in your password manager before going further. Vercel stores them as Secret variables, which cannot be read back. Losing the admin token means rotating it. Losing the pepper means you cannot run another deployment over the same data without invalidating every API key.

## 4. Create the Vercel project and set the variables

From the Cairn source directory:

```sh
vercel login
vercel link        # create a new project when asked, for example named "cairn"
```

Set the variables for **Production** only:

```sh
printf '%s' "$CAIRN_ADMIN_TOKEN" | vercel env add CAIRN_ADMIN_TOKEN --environment production --sensitive
printf '%s' "$CAIRN_KEY_PEPPER"  | vercel env add CAIRN_KEY_PEPPER  --environment production --sensitive
printf '%s' 'your-user/cairn-data' | vercel env add CAIRN_GITHUB_REPO --environment production --no-sensitive
```

Then the credentials from step 2.

**Option A, the token:** run this and paste the token when asked, so it stays out of your shell history:

```sh
vercel env add CAIRN_GITHUB_TOKEN --environment production --sensitive
```

**Option B, the GitHub App:**

```sh
printf '%s' '123456'   | vercel env add CAIRN_GITHUB_APP_ID --environment production --no-sensitive
printf '%s' '78901234' | vercel env add CAIRN_GITHUB_APP_INSTALLATION_ID --environment production --no-sensitive
vercel env add CAIRN_GITHUB_APP_PRIVATE_KEY --environment production --sensitive < ~/Downloads/your-app.private-key.pem
```

Notes:

- Optional variables (listed [below](#environment-variables)) are set the same way.
- Leave Preview and Development without these variables. A Preview deployment with the production variables would read and write the production data. To try changes on a preview, give Preview its own data repository and its own secrets.

## 5. Deploy

### With the CLI

```sh
vercel deploy --prod
```

Vercel builds the Rust function on its own machines; the first build takes a few minutes. Your API is then at the project's production domain, `https://<project>.vercel.app`, also listed in the dashboard under **Domains**.

Use that production domain. Under Vercel's Standard Deployment Protection, only production domains are public; the deployment-specific URLs that `vercel deploy` also prints answer with a Vercel login page ([Deployment Protection](https://vercel.com/docs/deployment-protection)).

### By importing a git repository

1. Push the Cairn source to a repository of your own. It is a different repository from the data repository, and it can be private.
2. In the Vercel dashboard, choose **Add New → Project** and import that repository. Keep the framework preset **Other**. There are no build settings to change.
3. In the project's **Settings → Environment Variables**, add the variables from step 4 for **Production**.
4. Redeploy: **Deployments**, then the latest deployment's menu, then **Redeploy**. The deployment made during the import has no variables, and answers `500 server_misconfigured` on every route except `GET /` and `GET /v1`.

From then on, every push to the default branch deploys to production.

### After changing variables

Vercel applies environment variables when it builds a deployment. After adding or changing one, deploy again (`vercel deploy --prod`, or **Redeploy** in the dashboard).

## 6. Verify

```sh
CAIRN_URL=https://your-project.vercel.app      # your production domain

curl "$CAIRN_URL/v1/health"
# {"data":{"status":"ok","version":"1.0.0"}}

curl "$CAIRN_URL/v1/admin/status" -H "Authorization: Bearer $CAIRN_ADMIN_TOKEN"
```

- `/v1/health` proves the function runs and its variables are complete. It does not contact GitHub.
- `/v1/admin/status` proves that GitHub accepts the credentials and the repository is reachable. Check two things:
  - `data.backend.reachable` must be `true`, with no `detail`. A `detail` explains what is wrong: see [Troubleshooting](#troubleshooting).
  - `data.backend.rateLimit` shows the GitHub quota left.

Then create your first application:

```sh
curl -X POST "$CAIRN_URL/v1/admin/apps" \
  -H "Authorization: Bearer $CAIRN_ADMIN_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"name": "shop"}'
```

The response holds the application's first API key, `data.key.secret`. It is shown only once. The data repository now has a branch `apps/shop`. Continue with the [API reference](API.md).

## Environment variables

Cairn reads these at startup. Values are trimmed, and an empty value counts as unset. If any value is invalid, every route except `GET /` and `GET /v1` answers `500 server_misconfigured`, with a message that names the variables but never their values.

| Variable | Required | Default | Meaning |
|---|---|---|---|
| `CAIRN_ADMIN_TOKEN` | yes | | The admin credential. At least 32 characters. |
| `CAIRN_KEY_PEPPER` | yes | | HMAC key for stored API keys. At least 32 characters, and different from the admin token. Changing it invalidates every API key. |
| `CAIRN_GITHUB_REPO` | yes | | The data repository, as `owner/name`. |
| `CAIRN_GITHUB_TOKEN` | yes, unless the App is used | | A token with Contents read and write on the data repository. |
| `CAIRN_GITHUB_APP_ID` | for the App | | The GitHub App's ID. |
| `CAIRN_GITHUB_APP_PRIVATE_KEY` | for the App | | The App's private key in PEM form. Literal `\n` sequences are turned into newlines, for platforms that store one line. |
| `CAIRN_GITHUB_APP_INSTALLATION_ID` | for the App | | The installation ID on the data repository. |
| `CAIRN_BRANCH_PREFIX` | no | `apps/` | Prefix of application branches: one or more segments of letters, digits, `-` and `_`, each ending with `/`, such as `apps/` or `cairn/apps/`. Values such as `/`, `apps//` or `apps` are rejected. Changing it hides the existing applications. |
| `CAIRN_AUTH_CACHE_TTL_MS` | no | `5000` | How long an instance trusts its copy of an application's keys, in milliseconds. A revoked key may keep working, and a new key may be refused, for this long. `0` revalidates on every request. |
| `CAIRN_READ_CACHE_TTL_MS` | no | `0` | How long an instance serves cached records and listings without revalidating, in milliseconds. `0` revalidates every read, which costs no GitHub quota when nothing changed. |
| `CAIRN_CORS_ORIGINS` | no | none | Comma-separated browser origins allowed by CORS, or `*`. Empty means no CORS headers. |
| `CAIRN_MAX_RECORD_BYTES` | no | `524288` | Largest stored record file, in bytes. 1 to 1,048,576. |
| `CAIRN_MAX_BATCH_OPS` | no | `100` | Most operations in one batch. 1 to 1,000. |
| `CAIRN_MAX_SCAN` | no | `10000` | Most records that a filtered or data-sorted list, or the check of a new schema, may read. Larger collections answer `422 query_too_large`. |
| `CAIRN_RATE_PER_KEY_PER_MIN` | no | `600` | Requests per minute per API key, per instance. `0` disables the limit. At most `4294967295`. |
| `CAIRN_RATE_WRITES_PER_APP_PER_MIN` | no | `60` | Write requests per minute per application, per instance. `0` disables the limit. At most `4294967295`. |
| `CAIRN_RATE_AUTH_FAILURES_PER_IP_PER_MIN` | no | `20` | Failed authentications per minute per client IP, per instance. `0` disables the limit. At most `4294967295`. |
| `CAIRN_BLOB_CACHE_BYTES` | no | `67108864` | Most record bytes one instance keeps in its cache (64 MiB). Values under 1 MiB count as 1 MiB. |
| `CAIRN_GITHUB_API_URL` | no | `https://api.github.com` | GitHub REST API base URL. Change it only for GitHub Enterprise Server: `https://<host>/api/v3`. |
| `CAIRN_GITHUB_GRAPHQL_URL` | no | derived | GitHub GraphQL URL. Derived from `CAIRN_GITHUB_API_URL`: `https://<host>/api/graphql` when it ends in `/api/v3` (GitHub Enterprise Server), else `<CAIRN_GITHUB_API_URL>/graphql` (`https://api.github.com/graphql` by default). Set it to use another URL; it works without `CAIRN_GITHUB_API_URL`. |

Credential rules:

- When all three `CAIRN_GITHUB_APP_*` variables are set, the App is used and `CAIRN_GITHUB_TOKEN` is ignored.
- Setting only some of the three App variables is an error.

These limits are fixed in the code:

- request bodies: 4 MiB,
- page size: 50 by default, at most 1,000,
- compare-and-swap attempts per write: 6,
- records deleted per commit when deleting a collection: 1,000.

[`.env.example`](../.env.example) lists the same variables with comments, for local use.

## Rotating secrets

Vercel applies a variable change only to new deployments. Earlier deployments keep the old values, at their deployment-specific URLs. Check **Settings → Deployment Protection**: with Standard Protection, those URLs require a Vercel login. Without it, remove old deployments after rotating a leaked secret (`vercel remove <deployment-url>`).

### Admin token

```sh
CAIRN_ADMIN_TOKEN=$(openssl rand -base64 48)     # save it in your password manager
printf '%s' "$CAIRN_ADMIN_TOKEN" | vercel env add CAIRN_ADMIN_TOKEN --environment production --sensitive --force
vercel deploy --prod
```

The old token stops working once the new deployment serves the production domain. API keys are not affected.

### Key pepper

Changing the pepper invalidates **every API key of every application** at once, because each stored key is an HMAC keyed by the pepper. The admin token keeps working. Rotate it when the pepper may have leaked, and plan for the moment when every client needs a new key.

1. Record the active keys while you can still list them:

   ```sh
   for app in $(curl -s "$CAIRN_URL/v1/admin/apps" -H "Authorization: Bearer $CAIRN_ADMIN_TOKEN" | jq -r '.data[]'); do
     curl -s "$CAIRN_URL/v1/$app/_keys" -H "Authorization: Bearer $CAIRN_ADMIN_TOKEN" \
       | jq -r --arg app "$app" '.data[] | select(.active) | [$app, .id, .name] | @tsv'
   done > old-keys.tsv
   ```

2. Set the new pepper and redeploy. From then on, every API key answers `401`.

   ```sh
   CAIRN_KEY_PEPPER=$(openssl rand -base64 48)    # save it in your password manager
   printf '%s' "$CAIRN_KEY_PEPPER" | vercel env add CAIRN_KEY_PEPPER --environment production --sensitive --force
   vercel deploy --prod
   ```

3. Issue replacement keys with the admin token (`POST /v1/{app}/_keys`, same names, permissions and collections) and give them to the clients.
4. Revoke the old keys. They can no longer authenticate, but until they are revoked or expire they still count toward the limit of 100 active keys per application.

   ```sh
   while IFS=$'\t' read -r app id name; do
     curl -s -X DELETE "$CAIRN_URL/v1/$app/_keys/$id" -H "Authorization: Bearer $CAIRN_ADMIN_TOKEN" > /dev/null
   done < old-keys.tsv
   ```

### GitHub token

1. Create a new token with the same settings ([step 2](#option-a-a-fine-grained-personal-access-token)).
2. Install it and redeploy:

   ```sh
   vercel env add CAIRN_GITHUB_TOKEN --environment production --sensitive --force   # paste the new token
   vercel deploy --prod
   ```

3. Check `/v1/admin/status`, then delete the old token on GitHub.

When a token expires or is revoked, requests that reach GitHub fail with `502 upstream_auth_failed`.

For a GitHub App, rotate the private key the same way: generate a new key in the App's settings, set `CAIRN_GITHUB_APP_PRIVATE_KEY`, redeploy, check, then delete the old key on GitHub.

## Global rate limit with the Vercel Firewall

Cairn's own rate limits are counted per function instance, and Vercel may run several instances at once. For a limit across all instances, add a rate-limit rule to the Vercel Firewall. Rate limiting is available on all plans; Hobby allows one rate-limit rule per project, keyed by IP address or JA4 digest ([WAF rate limiting](https://vercel.com/docs/vercel-firewall/vercel-waf/rate-limiting)).

A good starting rule:

1. In the project, open **Firewall → Configure → New Rule**. Name it `cairn-api`.
2. **If** *Request Path* *Starts with* `/v1/`.
3. **Then** *Rate Limit*:
   - **Fixed Window:** 60 seconds.
   - **Limit:** 300 requests.
   - **Key:** IP Address.
   - **Action:** the default, `429` Too Many Requests.
4. **Save Rule**, then **Review Changes** and **Publish**. No redeploy is needed.

Set the limit a little above your busiest legitimate client. Requests stopped by the firewall never reach Cairn, so they get Vercel's response, not Cairn's JSON error body. The bundled TypeScript client handles both.

Vercel's network enforces the rule before requests reach the function, so it does not depend on how many function instances run. Vercel keeps the counters per region, so a client whose requests arrive in several regions can exceed the limit.

## Region

`vercel.json` pins the function to `iad1` (Washington, D.C., USA). Every request that is not served from cache makes one or two calls to GitHub's API, which is close to `iad1`, so those calls stay short. Hobby deploys functions to a single region. Change `regions` in `vercel.json` only if your clients are far away and you accept a longer GitHub round trip on every request.

## Backup and recovery

The data repository is the database, the backup and the audit log at once.

- **Every change is a commit** on the application's branch. Its message names the operation, the actor (`admin` or `key:<key id>`) and the request id that the client saw in `X-Request-Id`:

  ```
  cairn(shop): patch products/sku-42

  Actor: key:27f5b6e4ab151405
  Request: 2ce5fcde65c5cf7a
  ```

  The commit author is the token's GitHub account, or the App's bot account.
- **Deleting an application** first tags its branch head as `cairn-archive/<app>/<UTC timestamp>`, then deletes the branch.
- **Deleting a record or a collection** removes it from the branch, not from the history.

### Back up

```sh
git clone --mirror https://github.com/your-user/cairn-data.git
git -C cairn-data.git remote update      # later, to bring the copy up to date
```

A mirror holds every branch and tag, archive tags included. Keep it somewhere other than GitHub, and refresh it on a schedule. `git clone` asks for GitHub credentials, as for any private repository (`gh auth setup-git` configures them).

### Inspect the history

In an ordinary clone of the data repository:

```sh
git clone https://github.com/your-user/cairn-data.git && cd cairn-data

git log --format='%h %ad %s' --date=iso origin/apps/shop                  # every change to "shop"
git log --format='%h %ad %s' --date=iso origin/apps/shop -- products/sku-42.json   # one record
git log --all --grep='Request: 2ce5fcde65c5cf7a'                          # what one request changed
git log --format='%h %s' --grep='Actor: key:27f5b6e4ab151405' origin/apps/shop     # what one key changed
```

These commands read the application branches without checking them out. Record ids are case-sensitive, so a branch can hold `A.json` and `a.json` side by side; checking it out on a case-insensitive file system (the default on macOS and Windows) makes the two collide. A mirror clone, as above, checks nothing out and is unaffected.

### Restore a record

Find the version you want, then write its `data` back through the API. This makes a new commit, checks the schema, and keeps the history intact.

```sh
git log --format='%h %ad %s' --date=iso origin/apps/shop -- products/sku-42.json
COMMIT=90871c2                                # a commit id from the list
git show "$COMMIT:products/sku-42.json"       # the record as it was after that commit

git show "$COMMIT:products/sku-42.json" | jq '.data' \
  | curl -X PUT "$CAIRN_URL/v1/shop/products/sku-42" \
      -H "Authorization: Bearer $CAIRN_KEY" -H 'Content-Type: application/json' --data-binary @-
```

For a deleted record, the latest commit that touched the file is the deletion. Its parent holds the last content:

```sh
C=$(git log -1 --format=%H origin/apps/shop -- products/sku-42.json)
git show "$C~1:products/sku-42.json"
```

A restored record gets a new `updatedAt`. A record that was deleted comes back as version 1 with a new `createdAt`.

### Restore a deleted collection

A delete of up to 1,000 records is one commit, named `delete collection <name> (<n> records)`. A larger one is several commits, named `delete collection <name> (part: <n> records)`, possibly with other commits between them; a delete repeated after a failure adds its own commits. Each of these commits removed some record files, and its parent still holds them.

List the delete commits of the collection, newest first, and note the oldest and the newest commit of the delete you want to undo:

```sh
git log --format='%h %ad %s' --date=iso --grep='delete collection orders (' origin/apps/shop
FIRST=4b1c9e0                                 # the oldest commit of that delete
LAST=7d2e5f1                                  # its newest commit
```

Restore the schema first, while the collection is empty: a new schema is checked against every existing record, and refused on collections over `CAIRN_MAX_SCAN` records. The schema was in `_app.json` until the last commit:

```sh
git show "$LAST~1:_app.json" | jq '{schema: .collections.orders.schema}' \
  | curl -X PUT "$CAIRN_URL/v1/shop/_collections/orders" \
      -H "Authorization: Bearer $CAIRN_KEY" -H 'Content-Type: application/json' --data-binary @-
```

Then put back every record those commits deleted, in batches of 100:

```sh
for C in $(git log --reverse --format=%H --grep='delete collection orders (' "$FIRST~1..$LAST"); do
  git diff --name-only --diff-filter=D "$C~1" "$C" -- orders/ | while read -r f; do git show "$C~1:$f"; done
done \
  | jq -c -s '[.[] | {op: "put", collection: "orders", id, data}] as $ops
              | range(0; $ops | length; 100) as $i | {operations: $ops[$i:$i + 100]}' \
  | while read -r batch; do
      printf '%s' "$batch" | curl -sSf -o /dev/null -X POST "$CAIRN_URL/v1/shop/_batch" \
        -H "Authorization: Bearer $CAIRN_KEY" -H 'Content-Type: application/json' --data-binary @- || break
      sleep 1
    done
```

Each batch is one commit and one token of the per-application write budget (`CAIRN_RATE_WRITES_PER_APP_PER_MIN`, 60 per minute by default), and GitHub allows about 80 commits per minute and 500 per hour. The `sleep 1` keeps the loop near one batch per second. If the loop stops on an error, such as `429` or `503`, wait and run it again: putting back identical data changes nothing, although each repeated batch still costs a token.

### Restore a deleted application

Turn its archive tag back into a branch. This works only while no application with the same name exists.

```sh
git fetch --tags origin
git tag --list 'cairn-archive/blog/*'
git push origin 'refs/tags/cairn-archive/blog/20261212T180726303Z:refs/heads/apps/blog'
```

The application comes back with its records, collection schemas and keys. Its keys work again only if the pepper has not changed since the deletion.

### Editing the repository directly

Prefer the API: it validates names, schemas and record files, and records who changed what. If you do push to an application branch by hand, follow three rules:

- keep the record file format;
- never force-push, which would rewrite the audit trail;
- expect up to `CAIRN_AUTH_CACHE_TTL_MS` before every instance sees a change to `_app.json`.

## Troubleshooting

Every response carries an `X-Request-Id`. The function logs (Vercel dashboard → **Logs**) hold one JSON line per request with the same `requestId`, plus an `upstream_error` line with GitHub's answer when GitHub failed.

| Symptom | Cause | Fix |
|---|---|---|
| `500 server_misconfigured` | A variable is missing or invalid. The message names it. | Set it, then redeploy. |
| `/v1/health` is fine but `/v1/admin/status` shows `"reachable": false` | Health does not contact GitHub; the status check does. | Read `detail`, below. |
| `detail`: `rate_limit returned HTTP 401` | GitHub rejected the credentials: the token is wrong, expired or revoked, or the App key or IDs are wrong. | Create a new token or key and redeploy. |
| `detail`: `repository returned HTTP 404` | `CAIRN_GITHUB_REPO` is wrong, or the token or App installation does not include the repository. | Fix the name or the token's repository access. |
| API keys get `401` on every application, and the admin token gets `404` errors | Same as above: GitHub answers `404` for repositories the credentials cannot see. | Same as above. |
| `502 upstream_auth_failed` | GitHub rejected the credentials during a request. | Same as `HTTP 401` above. |
| `502 upstream_error` when creating the first application | The data repository has no commit. The function log says `the data repository is empty; add an initial commit`. | Add a README to the repository. |
| `detail`: `WARNING: the data repository is not private` | The repository is public, and so is all your data. | Make it private at once, and rotate the pepper if it was public long. |
| `detail`: `WARNING: the token cannot write to the data repository` | GitHub reports no push access for these credentials. | Grant Contents: Read and write. |
| `503 upstream_rate_limited` | GitHub's rate limit. `Retry-After` says when to retry. A large collection delete makes one commit per 1,000 records and can hit it on its own. | Group writes into batches, lower `CAIRN_RATE_WRITES_PER_APP_PER_MIN`, or use a GitHub App. Repeat an interrupted collection delete later to continue it. See [limitations](ARCHITECTURE.md#limitations-and-why). |
| `503 write_contention` | Many concurrent writes to one application. | Retry after `Retry-After`; group writes into batches. |
| A Vercel login page instead of JSON | The request used a deployment-specific URL under Deployment Protection. | Use the production domain. |
| `413` with a non-JSON body | The body exceeded Vercel's 4.5 MB limit and never reached Cairn. | Send smaller requests. |
| `504` with a non-JSON body during a collection delete | The delete ran past the function's maximum duration (300 seconds by default). The commits made so far stand. | Repeat the request to continue. |
| `422 collection_too_large` | The collection holds more records than GitHub lists in one response. | Read, write and delete its records by id, and split the data into smaller collections. |
