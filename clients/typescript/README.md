# Cairn TypeScript client

A typed client for the Cairn REST API in one file, [`cairn.ts`](cairn.ts), with no dependencies. It runs on Node 18 and later, Deno, Bun and browsers, using the global `fetch`.

There is no package to install. Copy `cairn.ts` into your project and import it the way your toolchain expects:

- **Compiled by `tsc`** (`"module": "nodenext"`): `import { Cairn } from './cairn.js'`.
- **Run as TypeScript or bundled** (Node 22.18 and later, Deno, Bun, Vite, esbuild): `import { Cairn } from './cairn.ts'`. For `tsc` to accept this form, enable `allowImportingTsExtensions` or `rewriteRelativeImportExtensions`.

## Setup

```ts
import { Cairn, CairnError } from './cairn.ts'; // or './cairn.js', see above

const db = new Cairn({
  baseUrl: 'https://your-project.vercel.app', // the deployment's origin, without /v1
  app: 'shop',
  apiKey: process.env.CAIRN_KEY!,             // an API key of "shop", or the admin token
});
```

| Option | Default | Meaning |
|---|---|---|
| `baseUrl` | required | The deployment's origin |
| `app` | required | The application name |
| `apiKey` | required | An API key (`ck_...`) or the admin token, sent as `Authorization: Bearer` |
| `retry` | `{ retries: 3, baseDelayMs: 250, maxDelayMs: 10000, retryPost: false }` | Retries on `429` and `503` (see [Retries](#retries)); `false` turns them off |
| `fetch` | the global `fetch` | A custom fetch, for tests or proxies |
| `headers` | none | Extra headers for every request |

## Records

Type your data with a generic. `data` is your object; the record adds `id`, `collection`, `version`, `createdAt`, `updatedAt` and `etag`.

```ts
interface Product { name: string; price: number; tags?: string[] }

const lamp = await db.create<Product>('products', { name: 'Lamp', price: 30 });       // generated id
const chair = await db.put<Product>('products', 'sku-42', { name: 'Chair', price: 120 }); // your id

const got = await db.get<Product>('products', 'sku-42');
console.log(got.data.price, got.version, got.etag);

await db.patch<Product>('products', 'sku-42', { price: 99, tags: null }); // null removes a field
await db.delete('products', lamp.id);
```

`patch` applies a JSON Merge Patch: objects merge, `null` removes a field, and anything else (arrays included) replaces the old value.

## Queries

```ts
const page = await db.list<Order>('orders', {
  filter: {
    status: 'paid',                          // equality
    total: { gte: 50, lt: 500 },             // operators
    'customer.city': { in: ['Paris', 'Lyon'] },
    note: { exists: false },
  },
  sort: ['-total', '_createdAt'],            // '-' for descending
  fields: ['status', 'total'],               // only these data fields
  limit: 100,
});
page.records; page.total; page.nextCursor;   // pass nextCursor as `cursor` for the next page
```

| Operator | Meaning |
|---|---|
| `eq` | Equality; a plain value means the same |
| `ne` | Inequality |
| `gt`, `gte`, `lt`, `lte` | Comparisons |
| `in`, `nin` | Matches one of the values in the array, or none of them |
| `contains` | Substring, or array element |
| `prefix` | String prefix |
| `exists` | Field presence |

Metadata fields are `_id`, `_createdAt`, `_updatedAt` and `_version`. The full grammar, including how values are compared, is in [docs/API.md](../../docs/API.md#list-query-grammar).

Values are sent as text, and the server reads numbers, booleans and `null` from text. So `{ n: 42 }` and `{ n: '42' }` both match the number 42 and the string `"42"`. To match only the string, pass `'"42"'`. Values of `in` and `nin` are joined with commas, so they cannot contain commas themselves.

To go through every page:

```ts
for await (const order of db.listAll<Order>('orders', { filter: { status: 'open' } })) {
  console.log(order.id);
}

for await (const page of db.pages<Order>('orders', { limit: 500 })) {
  console.log(page.records.length, 'of', page.total);
}
```

Without filters, and sorted by `_id` or not at all, a list reads only the records of the page. Filters and other sorts read the whole collection, and the server refuses them on collections larger than `CAIRN_MAX_SCAN` (`422 query_too_large`).

## Concurrency control

Every record carries an `etag`. Pass it as `ifMatch` to write only if nobody changed the record since you read it:

```ts
async function addStock(id: string, amount: number): Promise<void> {
  for (;;) {
    const item = await db.get<Product & { stock: number }>('products', id);
    try {
      await db.patch('products', id, { stock: item.data.stock + amount }, { ifMatch: item.etag });
      return;
    } catch (e) {
      if (!(e instanceof CairnError && e.code === 'precondition_failed')) throw e;
      // Someone else wrote first: read again and retry.
    }
  }
}
```

`ifMatch: '*'` requires the record to exist. `put` with `ifNoneMatch: '*'` creates only, and fails with `412` if the record exists.

## Batches

Up to 100 operations (by default) run as one atomic commit: all succeed or none do.

```ts
const current = await db.get('products', 'sku-42');
const results = await db.batch([
  { op: 'create', collection: 'orders', data: { status: 'open', total: 15 } },
  { op: 'put', collection: 'orders', id: 'o-3', data: { status: 'paid', total: 75 } },
  { op: 'patch', collection: 'products', id: 'sku-42', data: { stock: 3 }, ifMatch: current.etag },
  { op: 'delete', collection: 'carts', id: 'cart-7' }, // the batch fails if cart-7 does not exist
]);
// results[i] is { op, status, record } or, for a delete, { op, status, collection, id, deleted }
```

When an operation fails, the whole batch fails. The error's `details.operation` holds the index of the failing operation.

A batch counts as one write against the rate limits. It is the way to write many records.

## Errors

Every failure throws a `CairnError`:

| Property | Content |
|---|---|
| `status` | The HTTP status |
| `code` | The stable error code from [docs/API.md](../../docs/API.md#error-codes), such as `record_not_found` or `validation_failed`. A response that is not a Cairn error (for example a Vercel Firewall `429`) gets `http_<status>`. |
| `message` | A readable explanation |
| `requestId` | The request id, also found in the server logs and in the commit message of any change the request made |
| `details` | Extra data: `{ errors: [...] }` for schema violations, `{ operation: n }` for batches |
| `retryAfter` | Seconds from the `Retry-After` header, when present |

```ts
try {
  await db.get('products', 'nope');
} catch (e) {
  if (e instanceof CairnError && e.code === 'record_not_found') { /* ... */ }
  else throw e;
}
```

Network failures and aborts are thrown as they come from `fetch`.

## Retries

On `429` and `503` responses the client waits and tries again, up to `retries` times.

- **The wait.** It waits for the `Retry-After` header when the response has one. Otherwise it backs off exponentially with jitter, from `baseDelayMs`.
- **Long waits.** When the server asks for a wait longer than `maxDelayMs`, the client throws at once, so the caller can decide. This happens with GitHub's own rate limit (`upstream_rate_limited`).
- **POST requests.** `create` and `batch` are not retried unless you set `retryPost: true`, because a retried POST can apply twice. This matters for `503 upstream_unavailable`, after which a write may or may not have landed.

To create safely with retries, choose the id yourself and create only if it is absent. A retry of a write that already landed then fails with `412` instead of creating a duplicate:

```ts
const id = crypto.randomUUID();
try {
  await db.put('orders', id, { status: 'open', total: 15 }, { ifNoneMatch: '*' });
} catch (e) {
  if (!(e instanceof CairnError && e.code === 'precondition_failed')) throw e;
  // The record already exists: an earlier attempt succeeded.
}
```

`get`, `put`, `patch` and `delete` are retried. A retry is a new request. If the first one landed despite its `503` (mostly `upstream_unavailable`), repeating a `put` or `patch` without conditions is harmless, a conditional write fails with `412 precondition_failed`, and a `delete` with `404 record_not_found`. In those cases the first attempt succeeded. (Within one request, Cairn already recognises its own commit when only GitHub's answer was lost.)

## Cancellation and timeouts

Every method takes an optional `signal`. It also cancels a retry that is waiting.

```ts
const record = await db.get('products', 'sku-42', { signal: AbortSignal.timeout(5000) });
```

## Browsers

A key used in a browser is visible to anyone who opens the page. Give browser code a key with `read` permission only, scoped to the collections it needs. Or call Cairn from your own server.

The deployment must also allow the page's origin in `CAIRN_CORS_ORIGINS`.
