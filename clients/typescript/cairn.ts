/*
 * Cairn client: one file, no dependencies. Runs on Node 18+, Deno, Bun and browsers
 * (it uses the global fetch). Every route is described in docs/API.md.
 */

/** A record's data: any JSON object. */
export type Data = Record<string, unknown>;

export interface CairnRecord<T extends object = Data> {
  id: string;
  collection: string;
  version: number;
  createdAt: string;
  updatedAt: string;
  /** Changes whenever the record changes. Pass it as `ifMatch` to update only this version. */
  etag: string;
  data: T;
}

export interface Page<T extends object = Data> {
  records: CairnRecord<T>[];
  /** Records matching the query, across all pages. */
  total: number;
  limit: number;
  /** Pass as `cursor` to get the next page; `null` on the last page. */
  nextCursor: string | null;
}

export type FilterOperator =
  | 'eq' | 'ne' | 'gt' | 'gte' | 'lt' | 'lte' | 'in' | 'nin' | 'contains' | 'prefix' | 'exists';
export type FilterScalar = string | number | boolean | null;
/** A plain value tests equality; an object maps operators to values (`in` and `nin` take arrays). */
export type FilterValue = FilterScalar | { [Op in FilterOperator]?: FilterScalar | FilterScalar[] };

export interface RequestOptions { signal?: AbortSignal }

export interface ListOptions extends RequestOptions {
  /** Field paths (`status`, `customer.city`, `_createdAt`) mapped to values or operator objects. */
  filter?: Record<string, FilterValue>;
  /** Fields to sort by; prefix a field with `-` for descending order. */
  sort?: string | string[];
  /** Top-level data fields to return. */
  fields?: string[];
  /** Page size, 1 to 1000. The server's default is 50. */
  limit?: number;
  cursor?: string;
}

/** `ifMatch`: apply only if the record's etag is this one; `*` applies only if the record exists. */
export interface WriteOptions extends RequestOptions { ifMatch?: string }

/** `ifNoneMatch: '*'` creates only: the write fails with 412 if the record exists. */
export interface PutOptions extends WriteOptions { ifNoneMatch?: '*' }

/** A JSON Merge Patch: objects merge, `null` removes a field, anything else replaces. */
export type MergePatch<T> = { [K in keyof T]?: T[K] | null };

export type BatchOperation =
  | { op: 'create'; collection: string; id?: string; data: Data }
  | { op: 'put'; collection: string; id: string; data: Data; ifMatch?: string; ifNoneMatch?: '*' }
  | { op: 'patch'; collection: string; id: string; data: Data; ifMatch?: string }
  | { op: 'delete'; collection: string; id: string; ifMatch?: string };

export type BatchResult =
  | { op: 'create' | 'put' | 'patch'; status: 200 | 201; record: CairnRecord }
  | { op: 'delete'; status: 200; collection: string; id: string; deleted: true };

export interface RetryOptions {
  /** Retries after the first attempt. Default 3. */
  retries?: number;
  /** Backoff base in milliseconds, used when the response has no Retry-After. Default 250. */
  baseDelayMs?: number;
  /** Longest single wait in milliseconds; a longer Retry-After is not waited for. Default 10000. */
  maxDelayMs?: number;
  /** Also retry POST requests (`create`, `batch`). Off by default: a retried POST can apply twice. */
  retryPost?: boolean;
}

export interface CairnOptions {
  /** The deployment's origin, for example `https://cairn.example.com`, without `/v1`. */
  baseUrl: string;
  /** The application name. */
  app: string;
  /** An API key (`ck_...`) or the admin token. */
  apiKey: string;
  /** Retries on 429 and 503 responses; `false` turns them off. */
  retry?: RetryOptions | false;
  /** A fetch implementation. Default: the global fetch. */
  fetch?: typeof fetch;
  /** Extra headers sent with every request. */
  headers?: Record<string, string>;
}

/** An error response from Cairn, or from the platform in front of it. */
export class CairnError extends Error {
  /** HTTP status. */
  readonly status: number;
  /** The error code from docs/API.md, or `http_<status>` when the body was not a Cairn error. */
  readonly code: string;
  readonly requestId: string | undefined;
  readonly details: unknown;
  /** Seconds to wait, from the Retry-After header. */
  readonly retryAfter: number | undefined;

  constructor(init: { status: number; code: string; message: string; requestId?: string; details?: unknown; retryAfter?: number }) {
    super(init.message);
    this.name = 'CairnError';
    this.status = init.status;
    this.code = init.code;
    this.requestId = init.requestId;
    this.details = init.details;
    this.retryAfter = init.retryAfter;
  }
}

interface Envelope { data?: unknown; meta?: { total?: number; limit?: number; nextCursor?: string | null } }

export class Cairn {
  readonly #base: string;
  readonly #apiKey: string;
  readonly #fetch: typeof fetch;
  readonly #headers: Record<string, string>;
  readonly #retry: Required<RetryOptions> | null;

  constructor(options: CairnOptions) {
    if (!options.baseUrl || !options.app || !options.apiKey) {
      throw new TypeError('Cairn: baseUrl, app and apiKey are required');
    }
    this.#base = `${options.baseUrl.replace(/\/+$/, '')}/v1/${encodeURIComponent(options.app)}`;
    this.#apiKey = options.apiKey;
    this.#fetch = options.fetch ?? globalThis.fetch.bind(globalThis);
    this.#headers = { ...options.headers };
    const r = options.retry === false ? null : (options.retry ?? {});
    this.#retry = r && {
      retries: r.retries ?? 3,
      baseDelayMs: r.baseDelayMs ?? 250,
      maxDelayMs: r.maxDelayMs ?? 10_000,
      retryPost: r.retryPost ?? false,
    };
  }

  /** Read one record. */
  async get<T extends object = Data>(collection: string, id: string, options: RequestOptions = {}): Promise<CairnRecord<T>> {
    const res = await this.#send('GET', recordPath(collection, id), options);
    return res.data as CairnRecord<T>;
  }

  /** Read one page of a collection, optionally filtered, sorted and projected. */
  async list<T extends object = Data>(collection: string, options: ListOptions = {}): Promise<Page<T>> {
    const res = await this.#send('GET', `/${encodeURIComponent(collection)}${listQuery(options)}`, options);
    return {
      records: res.data as CairnRecord<T>[],
      total: res.meta?.total ?? 0,
      limit: res.meta?.limit ?? 0,
      nextCursor: res.meta?.nextCursor ?? null,
    };
  }

  /** Every page of a query, following the cursors: `for await (const page of db.pages(...))`. */
  async *pages<T extends object = Data>(collection: string, options: Omit<ListOptions, 'cursor'> = {}): AsyncGenerator<Page<T>> {
    let cursor: string | undefined;
    do {
      const page: Page<T> = await this.list<T>(collection, { ...options, cursor });
      yield page;
      cursor = page.nextCursor ?? undefined;
    } while (cursor);
  }

  /** Every record matching a query, across all pages: `for await (const record of db.listAll(...))`. */
  async *listAll<T extends object = Data>(collection: string, options: Omit<ListOptions, 'cursor'> = {}): AsyncGenerator<CairnRecord<T>> {
    for await (const page of this.pages<T>(collection, options)) yield* page.records;
  }

  /** Create a record with a generated id. Not retried unless `retry.retryPost` is set. */
  async create<T extends object = Data>(collection: string, data: T, options: RequestOptions = {}): Promise<CairnRecord<T>> {
    const res = await this.#send('POST', `/${encodeURIComponent(collection)}`, options, data);
    return res.data as CairnRecord<T>;
  }

  /** Create or replace the record with this id. */
  async put<T extends object = Data>(collection: string, id: string, data: T, options: PutOptions = {}): Promise<CairnRecord<T>> {
    const res = await this.#send('PUT', recordPath(collection, id), options, data, preconditions(options));
    return res.data as CairnRecord<T>;
  }

  /** Merge-patch an existing record. */
  async patch<T extends object = Data>(collection: string, id: string, patch: MergePatch<T>, options: WriteOptions = {}): Promise<CairnRecord<T>> {
    const res = await this.#send('PATCH', recordPath(collection, id), options, patch, preconditions(options));
    return res.data as CairnRecord<T>;
  }

  /** Delete a record. */
  async delete(collection: string, id: string, options: WriteOptions = {}): Promise<void> {
    await this.#send('DELETE', recordPath(collection, id), options, undefined, preconditions(options));
  }

  /** Apply all operations in one atomic commit. Not retried unless `retry.retryPost` is set. */
  async batch(operations: BatchOperation[], options: RequestOptions = {}): Promise<BatchResult[]> {
    const res = await this.#send('POST', '/_batch', options, { operations });
    return (res.data as { results: BatchResult[] }).results;
  }

  async #send(method: string, path: string, options: RequestOptions, body?: unknown, extra: Record<string, string> = {}): Promise<Envelope> {
    const headers: Record<string, string> = { ...this.#headers, ...extra, Authorization: `Bearer ${this.#apiKey}` };
    const init: RequestInit = { method, headers };
    if (options.signal) init.signal = options.signal;
    if (body !== undefined) {
      headers['Content-Type'] = 'application/json';
      init.body = JSON.stringify(body);
    }
    const retry = this.#retry;
    const retries = retry && (method !== 'POST' || retry.retryPost) ? retry.retries : 0;
    for (let attempt = 0; ; attempt++) {
      const res = await this.#fetch(this.#base + path, init);
      const text = await res.text();
      const payload = parseJson(text);
      if (res.ok) return (payload ?? {}) as Envelope;
      const error = toError(res, payload, text);
      if (retry && attempt < retries && (res.status === 429 || res.status === 503)) {
        const delay = error.retryAfter !== undefined ? error.retryAfter * 1000 : backoff(retry, attempt);
        if (delay <= retry.maxDelayMs) {
          await sleep(delay, options.signal);
          continue;
        }
      }
      throw error;
    }
  }
}

function parseJson(text: string): unknown {
  try {
    return text ? JSON.parse(text) : undefined;
  } catch {
    return undefined;
  }
}

function recordPath(collection: string, id: string): string {
  return `/${encodeURIComponent(collection)}/${encodeURIComponent(id)}`;
}

function preconditions(options: PutOptions): Record<string, string> {
  const headers: Record<string, string> = {};
  if (options.ifMatch !== undefined) {
    const tag = options.ifMatch;
    headers['If-Match'] = tag === '*' || tag.startsWith('"') || tag.startsWith('W/') ? tag : `"${tag}"`;
  }
  if (options.ifNoneMatch !== undefined) headers['If-None-Match'] = options.ifNoneMatch;
  return headers;
}

function isOperators(value: FilterValue): value is Exclude<FilterValue, FilterScalar> {
  return typeof value === 'object' && value !== null;
}

function filterText(value: FilterScalar | FilterScalar[]): string {
  // Strings go out as typed; the server reads numbers, booleans and null from their text.
  return Array.isArray(value) ? value.map((v) => String(v)).join(',') : String(value);
}

function listQuery(options: ListOptions): string {
  const query = new URLSearchParams();
  for (const [field, value] of Object.entries(options.filter ?? {})) {
    if (!isOperators(value)) {
      query.append(`filter[${field}]`, filterText(value));
      continue;
    }
    for (const [op, operand] of Object.entries(value)) {
      if (operand !== undefined) query.append(`filter[${field}][${op}]`, filterText(operand));
    }
  }
  if (options.sort !== undefined) query.set('sort', [options.sort].flat().join(','));
  if (options.fields !== undefined) query.set('fields', options.fields.join(','));
  if (options.limit !== undefined) query.set('limit', String(options.limit));
  if (options.cursor) query.set('cursor', options.cursor);
  const text = query.toString();
  return text ? `?${text}` : '';
}

function toError(res: Response, payload: unknown, text: string): CairnError {
  const body = (payload ?? {}) as { error?: Record<string, unknown> };
  const e: Record<string, unknown> =
    typeof body === 'object' && body.error && typeof body.error === 'object' ? body.error : {};
  const str = (v: unknown): string | undefined => (typeof v === 'string' ? v : undefined);
  return new CairnError({
    status: res.status,
    code: str(e.code) ?? `http_${res.status}`,
    message: str(e.message) ?? (text.trim().slice(0, 200) || `HTTP ${res.status} ${res.statusText}`.trim()),
    requestId: str(e.requestId) ?? res.headers.get('x-request-id') ?? undefined,
    details: e.details,
    retryAfter: retryAfterSeconds(res.headers.get('retry-after')),
  });
}

function retryAfterSeconds(header: string | null): number | undefined {
  if (!header) return undefined;
  const seconds = Number(header);
  if (Number.isFinite(seconds)) return Math.max(0, seconds);
  const at = Date.parse(header);
  return Number.isNaN(at) ? undefined : Math.max(0, Math.ceil((at - Date.now()) / 1000));
}

function backoff(retry: Required<RetryOptions>, attempt: number): number {
  const ceiling = Math.min(retry.maxDelayMs, retry.baseDelayMs * 2 ** attempt);
  return ceiling / 2 + Math.random() * (ceiling / 2);
}

function sleep(ms: number, signal?: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) return reject(signal.reason);
    const onAbort = () => {
      clearTimeout(timer);
      reject(signal?.reason);
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener('abort', onAbort);
      resolve();
    }, ms);
    signal?.addEventListener('abort', onAbort, { once: true });
  });
}
