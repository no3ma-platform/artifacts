import {
  type ArtifactDefinition,
  DefinitionRegistry,
  validateDefinition,
} from "../core/definition.ts";
import { type RecordDiff, diffRecords, isRecordDiffEmpty } from "../core/diff.ts";
import { keyNamespace, parseCanonicalKey, parseShapeRef, parseShortId } from "../core/key.ts";
import {
  type MergeConflict,
  canonicalJsonStringify,
  threeWayMerge,
} from "../core/merge.ts";
import { planMigration } from "../core/migration.ts";
import {
  type LinkDirection,
  type LinkEdge,
  type LinkGraph,
  type Query,
  type SearchHit,
  appendText,
  fieldMatches,
  searchRecords,
} from "../core/query.ts";
import { type ArtifactRecord, recordTitle } from "../core/record.ts";
import { isValidDigest, sha256Digest } from "../core/sha256.ts";
import { extractRefs, validateRecord } from "../core/validate.ts";
import {
  type ArtifactMeta,
  type ArtifactStore,
  type BlobInventory,
  type BlobMeta,
  type BranchableStore,
  type QueryBackend,
  type RevisionEntry,
  type RevisionLog,
  StoreError,
  addedRecordDiff,
  computeRecordRev,
  deletedRecordDiff,
  newlyIntroducedOrTargetViolations,
  recordsLogicallyEqual,
  validateBranchName,
} from "./types.ts";

export type SqlRow = Record<string, unknown>;
export type SqlRun = (query: string, params: readonly unknown[]) => SqlRow[];

/** Structural interface matching Cloudflare Durable Objects `ctx.storage.sql`. */
export interface CfSqlStorage {
  exec(query: string, ...bindings: unknown[]): { toArray(): SqlRow[] };
}

export interface SqlSpaceAdapter {
  run: SqlRun;
  /** Optional synchronous transaction wrapper (e.g. Cloudflare DO `storage.transactionSync`). */
  transaction?: <T>(fn: () => T) => T;
}

export interface SqlSpaceOptions {
  branch?: string;
  initSchema?: boolean;
  hasFts5?: boolean;
  /** Optional prefix for all SQLite tables and indexes (e.g. `"art_"`), enabling safe coexistence in shared SQLite databases. */
  tablePrefix?: string;
}

interface SqlTables {
  readonly definitions: string;
  readonly branches: string;
  readonly records: string;
  readonly branchBase: string;
  readonly revisions: string;
  readonly blobs: string;
  readonly recordLinks: string;
  readonly recordsFts: string;
  readonly idxRecordsBranchNs: string;
  readonly idxRevisionsBranchKey: string;
  readonly idxRecordLinksFrom: string;
  readonly idxRecordLinksTo: string;
}

const DEFAULT_BRANCH = "main";
const TABLE_PREFIX_RE = /^[a-z][a-z0-9_]*$/;

function resolveTables(rawPrefix?: string): { prefix: string; tables: SqlTables } {
  const prefix = rawPrefix ?? "";
  if (prefix !== "" && !TABLE_PREFIX_RE.test(prefix)) {
    throw StoreError.invalid(
      `invalid tablePrefix '${prefix}': must be empty or match /^[a-z][a-z0-9_]*$/`,
    );
  }
  return {
    prefix,
    tables: {
      definitions: `${prefix}definitions`,
      branches: `${prefix}branches`,
      records: `${prefix}records`,
      branchBase: `${prefix}branch_base`,
      revisions: `${prefix}revisions`,
      blobs: `${prefix}blobs`,
      recordLinks: `${prefix}record_links`,
      recordsFts: `${prefix}records_fts`,
      idxRecordsBranchNs: `idx_${prefix}records_branch_ns`,
      idxRevisionsBranchKey: `idx_${prefix}revisions_branch_key`,
      idxRecordLinksFrom: `idx_${prefix}record_links_from`,
      idxRecordLinksTo: `idx_${prefix}record_links_to`,
    },
  };
}

function baseSchema(t: SqlTables): readonly string[] {
  return [
    `CREATE TABLE IF NOT EXISTS ${t.definitions} (
       namespace TEXT NOT NULL,
       name      TEXT NOT NULL,
       version   INTEGER NOT NULL,
       yaml      TEXT NOT NULL,
       PRIMARY KEY (namespace, name, version)
     )`,
    `CREATE TABLE IF NOT EXISTS ${t.branches} (
       name          TEXT PRIMARY KEY,
       parent_branch TEXT,
       created_at    TEXT NOT NULL
     )`,
    `INSERT OR IGNORE INTO ${t.branches} (name, parent_branch, created_at)
     VALUES ('main', NULL, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))`,
    `CREATE TABLE IF NOT EXISTS ${t.records} (
       branch      TEXT NOT NULL REFERENCES ${t.branches}(name) ON DELETE CASCADE,
       key         TEXT NOT NULL,
       namespace   TEXT NOT NULL,
       id          TEXT NOT NULL,
       shape       TEXT NOT NULL,
       rev         TEXT NOT NULL,
       fields_json TEXT NOT NULL,
       body        TEXT,
       updated_at  TEXT NOT NULL,
       PRIMARY KEY (branch, key),
       UNIQUE (branch, id)
     )`,
    `CREATE INDEX IF NOT EXISTS ${t.idxRecordsBranchNs} ON ${t.records}(branch, namespace)`,
    `CREATE TABLE IF NOT EXISTS ${t.branchBase} (
       branch      TEXT NOT NULL REFERENCES ${t.branches}(name) ON DELETE CASCADE,
       key         TEXT NOT NULL,
       id          TEXT NOT NULL,
       shape       TEXT NOT NULL,
       rev         TEXT NOT NULL,
       fields_json TEXT NOT NULL,
       body        TEXT,
       PRIMARY KEY (branch, key)
     )`,
    `CREATE TABLE IF NOT EXISTS ${t.revisions} (
       seq         INTEGER PRIMARY KEY AUTOINCREMENT,
       branch      TEXT NOT NULL,
       key         TEXT NOT NULL,
       rev         TEXT NOT NULL,
       id          TEXT NOT NULL,
       shape       TEXT NOT NULL,
       fields_json TEXT NOT NULL,
       body        TEXT,
       deleted     INTEGER NOT NULL DEFAULT 0,
       timestamp   TEXT NOT NULL,
       message     TEXT
     )`,
    `CREATE INDEX IF NOT EXISTS ${t.idxRevisionsBranchKey} ON ${t.revisions}(branch, key, seq)`,
    `CREATE TABLE IF NOT EXISTS ${t.blobs} (
       digest TEXT PRIMARY KEY,
       mime   TEXT NOT NULL,
       size   INTEGER NOT NULL,
       bytes  BLOB NOT NULL
     )`,
    `CREATE TABLE IF NOT EXISTS ${t.recordLinks} (
       branch   TEXT NOT NULL,
       from_key TEXT NOT NULL,
       from_id  TEXT NOT NULL,
       to_id    TEXT NOT NULL,
       location TEXT NOT NULL,
       PRIMARY KEY (branch, from_key, to_id, location)
     )`,
    `CREATE INDEX IF NOT EXISTS ${t.idxRecordLinksFrom} ON ${t.recordLinks}(branch, from_id)`,
    `CREATE INDEX IF NOT EXISTS ${t.idxRecordLinksTo}   ON ${t.recordLinks}(branch, to_id)`,
  ];
}

function fts5Schema(t: SqlTables): string {
  return `CREATE VIRTUAL TABLE IF NOT EXISTS ${t.recordsFts} USING fts5(
  branch UNINDEXED,
  key UNINDEXED,
  key_text,
  id,
  title,
  fields_text,
  body_text,
  tokenize = 'unicode61'
)`;
}

function toAdapter(sql: CfSqlStorage | SqlSpaceAdapter | SqlRun): SqlSpaceAdapter {
  if (typeof sql === "function") {
    return { run: sql };
  }
  if ("exec" in sql) {
    return {
      run: (query, params) => sql.exec(query, ...params).toArray(),
    };
  }
  return sql;
}

function asString(v: unknown, field: string): string {
  if (typeof v !== "string") {
    throw StoreError.io(`expected string column '${field}'`);
  }
  return v;
}

function asOptionalString(v: unknown): string | null {
  if (v === null || v === undefined) return null;
  if (typeof v !== "string") return String(v);
  return v;
}

function asNumber(v: unknown, field: string): number {
  if (typeof v === "number") return v;
  if (typeof v === "bigint") return Number(v);
  throw StoreError.io(`expected numeric column '${field}'`);
}

function asUint8Array(v: unknown): Uint8Array {
  if (v instanceof Uint8Array) return new Uint8Array(v);
  if (v instanceof ArrayBuffer) return new Uint8Array(v.slice(0));
  if (ArrayBuffer.isView(v)) {
    return new Uint8Array(v.buffer.slice(v.byteOffset, v.byteOffset + v.byteLength));
  }
  throw StoreError.io("expected binary blob bytes from SQLite");
}

function rowToRecord(row: SqlRow): ArtifactRecord {
  const key = parseCanonicalKey(asString(row.key, "key"));
  const id = parseShortId(asString(row.id, "id"));
  const shape = asString(row.shape, "shape");
  parseShapeRef(shape);
  const rev = asString(row.rev, "rev");
  const fieldsRaw = asString(row.fields_json, "fields_json");
  let fields: unknown;
  try {
    fields = JSON.parse(fieldsRaw);
  } catch (e) {
    throw StoreError.invalid(`corrupt fields_json for '${key}': ${(e as Error).message}`);
  }
  if (typeof fields !== "object" || fields === null || Array.isArray(fields)) {
    throw StoreError.invalid(`corrupt fields_json for '${key}': expected object`);
  }
  const body = asOptionalString(row.body);
  return { key, id, shape, rev, fields: fields as Record<string, unknown>, body };
}

function parseStoredDef(raw: string): ArtifactDefinition {
  try {
    return JSON.parse(raw) as ArtifactDefinition;
  } catch (e) {
    throw StoreError.invalid(`corrupt or non-JSON stored definition: ${(e as Error).message}`);
  }
}

/** Builds an FTS5 prefix-matching query matching Rust `build_fts_query` (`"tok1"* "tok2"*`). */
function buildFtsQuery(tokens: readonly string[]): string | null {
  if (tokens.length === 0) return null;
  const parts: string[] = [];
  for (const tok of tokens) {
    const cleaned = tok.replaceAll('"', "");
    if (!/[A-Za-z0-9]/.test(cleaned)) return null;
    parts.push(`"${cleaned}"*`);
  }
  return parts.join(" ");
}

function isFtsSimpleTokens(tokens: readonly string[]): boolean {
  return tokens.length > 0 && tokens.every((t) => /^[A-Za-z0-9]+$/.test(t));
}

function titleMatchBoost(record: ArtifactRecord, tokens: readonly string[]): number {
  const title = (recordTitle(record) ?? "").toLowerCase();
  let boost = 0;
  for (const tok of tokens) {
    if (title.includes(tok)) {
      boost += 1000;
    }
  }
  return boost;
}

/** Matches Rust `bm25_and_title_score`: SQLite `bm25()` is more negative for better matches. */
function bm25AndTitleScore(
  record: ArtifactRecord,
  tokens: readonly string[],
  bm25Rank: number,
): number {
  const clamped = Math.min(1000, Math.max(0, -bm25Rank));
  const base = Math.floor(clamped * 100) + 1;
  return base + titleMatchBoost(record, tokens);
}

/**
 * Cloudflare Durable Objects SQLite (and generic synchronous SQLite) backend with full parity
 * against Rust `SqliteStore`: FTS5/search, `record_links`, revision log, content-addressed blobs,
 * and Dolt-style branches/diff/merge.
 *
 * Uses the same table layout as Rust `SqliteStore`. Definitions are stored as canonical JSON
 * (valid YAML 1.2 so Rust `SqliteStore` can read TS-created databases; TS expects JSON-encoded
 * rows in `definitions.yaml`).
 */
export class SqlSpaceStore
  implements ArtifactStore, QueryBackend, RevisionLog, BlobInventory, BranchableStore
{
  private readonly adapter: SqlSpaceAdapter;
  private readonly branch: string;
  private readonly hasFts5: boolean;
  private readonly tablePrefix: string;
  private readonly t: SqlTables;

  constructor(
    sql: CfSqlStorage | SqlSpaceAdapter | SqlRun,
    opts?: SqlSpaceOptions,
  ) {
    this.adapter = toAdapter(sql);
    this.branch = opts?.branch ?? DEFAULT_BRANCH;
    const resolved = resolveTables(opts?.tablePrefix);
    this.tablePrefix = resolved.prefix;
    this.t = resolved.tables;
    if (opts?.initSchema !== false) {
      for (const stmt of baseSchema(this.t)) {
        this.run(stmt);
      }
      let ftsOk = true;
      try {
        this.run(fts5Schema(this.t));
      } catch {
        ftsOk = false;
      }
      this.hasFts5 = ftsOk;
    } else {
      this.hasFts5 = opts?.hasFts5 ?? true;
    }
  }

  activeBranch(): string {
    return this.branch;
  }

  fts5Enabled(): boolean {
    return this.hasFts5;
  }

  private run(query: string, params: readonly unknown[] = []): SqlRow[] {
    try {
      return this.adapter.run(query, params);
    } catch (e) {
      throw StoreError.io((e as Error).message);
    }
  }

  private inTx<T>(fn: () => T): T {
    if (this.adapter.transaction) {
      return this.adapter.transaction(fn);
    }
    return fn();
  }

  async withBranch(branch: string): Promise<SqlSpaceStore> {
    validateBranchName(branch);
    const rows = this.run(`SELECT name FROM ${this.t.branches} WHERE name = ?`, [branch]);
    if (rows.length === 0) {
      throw StoreError.notFound(`branch '${branch}'`);
    }
    return new SqlSpaceStore(this.adapter, {
      branch,
      initSchema: false,
      hasFts5: this.hasFts5,
      tablePrefix: this.tablePrefix,
    });
  }

  /** Rebuilds all derived FTS5 and FK link index tables from canonical `records` and `definitions`. */
  async rebuildIndexes(): Promise<void> {
    this.inTx(() => {
      const reg = this.loadRegistrySync();
      if (this.hasFts5) {
        this.run(`DELETE FROM ${this.t.recordsFts}`);
      }
      this.run(`DELETE FROM ${this.t.recordLinks}`);
      const branches = this.run(
        `SELECT name FROM ${this.t.branches} ORDER BY CASE WHEN name = 'main' THEN 0 ELSE 1 END, name ASC`,
      ).map((r) => asString(r.name, "name"));
      for (const branch of branches) {
        const records = this.loadBranchRecordsSync(branch, null);
        for (const rec of records) {
          this.indexRecordFtsSync(branch, rec);
          this.indexRecordLinksSync(branch, reg, rec);
        }
      }
    });
  }

  private loadRegistrySync(): DefinitionRegistry {
    const reg = new DefinitionRegistry();
    const rows = this.run(
      `SELECT yaml FROM ${this.t.definitions} ORDER BY namespace ASC, name ASC, version ASC`,
    );
    for (const row of rows) {
      const def = parseStoredDef(asString(row.yaml, "yaml"));
      try {
        reg.register(def);
      } catch (e) {
        throw StoreError.invalid(`corrupt stored definition: ${(e as Error).message}`);
      }
    }
    return reg;
  }

  private loadBranchRecordsSync(branch: string, namespace: string | null): ArtifactRecord[] {
    const rows = namespace
      ? this.run(
          `SELECT key, id, shape, rev, fields_json, body FROM ${this.t.records} WHERE branch = ? AND namespace = ? ORDER BY key ASC`,
          [branch, namespace],
        )
      : this.run(
          `SELECT key, id, shape, rev, fields_json, body FROM ${this.t.records} WHERE branch = ? ORDER BY key ASC`,
          [branch],
        );
    return rows.map(rowToRecord);
  }

  private branchParentSync(branch: string): string | null {
    const rows = this.run(`SELECT parent_branch FROM ${this.t.branches} WHERE name = ?`, [branch]);
    if (rows.length === 0) throw StoreError.notFound(`branch '${branch}'`);
    return asOptionalString(rows[0]!.parent_branch);
  }

  private indexRecordFtsSync(branch: string, rec: ArtifactRecord): void {
    if (!this.hasFts5) return;
    this.run(`DELETE FROM ${this.t.recordsFts} WHERE branch = ? AND key = ?`, [branch, rec.key]);
    const fieldChunks: string[] = [];
    for (const v of Object.values(rec.fields)) {
      appendText(v, fieldChunks);
    }
    this.run(
      `INSERT INTO ${this.t.recordsFts} (branch, key, key_text, id, title, fields_text, body_text)
       VALUES (?, ?, ?, ?, ?, ?, ?)`,
      [
        branch,
        rec.key,
        rec.key,
        rec.id,
        recordTitle(rec) ?? "",
        fieldChunks.join(" "),
        rec.body ?? "",
      ],
    );
  }

  private indexRecordLinksSync(
    branch: string,
    reg: DefinitionRegistry,
    rec: ArtifactRecord,
  ): void {
    this.run(`DELETE FROM ${this.t.recordLinks} WHERE branch = ? AND from_key = ?`, [branch, rec.key]);
    let def: ArtifactDefinition;
    try {
      def = reg.resolve(rec.shape);
    } catch {
      return;
    }
    for (const r of extractRefs(def, rec)) {
      this.run(
        `INSERT OR IGNORE INTO ${this.t.recordLinks} (branch, from_key, from_id, to_id, location)
         VALUES (?, ?, ?, ?, ?)`,
        [branch, rec.key, rec.id, r.target_id, r.location],
      );
    }
  }

  private putRecordSync(
    branch: string,
    record: ArtifactRecord,
    expectedRev: string | null | undefined,
    message?: string,
  ): string {
    try {
      parseCanonicalKey(record.key);
      parseShapeRef(record.shape);
      parseShortId(record.id);
    } catch (e) {
      throw StoreError.invalid((e as Error).message);
    }

    const existingRows = this.run(
      `SELECT rev FROM ${this.t.records} WHERE branch = ? AND key = ?`,
      [branch, record.key],
    );
    const existingRev = existingRows.length > 0 ? asString(existingRows[0]!.rev, "rev") : null;
    if (expectedRev !== undefined && expectedRev !== null) {
      const actual = existingRev ?? "<missing>";
      if (actual !== expectedRev) {
        throw StoreError.conflict(record.key, expectedRev, actual);
      }
    }

    const idConflict = this.run(
      `SELECT key FROM ${this.t.records} WHERE branch = ? AND id = ? AND key != ?`,
      [branch, record.id, record.key],
    );
    if (idConflict.length > 0) {
      throw StoreError.invalid(
        `duplicate id '${record.id}' already used by '${asString(idConflict[0]!.key, "key")}'`,
      );
    }

    const rev = computeRecordRev(record);
    const fieldsJson = canonicalJsonStringify(record.fields);
    const ns = keyNamespace(record.key);
    const body = record.body ?? null;
    const now = new Date().toISOString();

    this.run(
      `INSERT INTO ${this.t.records} (branch, key, namespace, id, shape, rev, fields_json, body, updated_at)
       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
       ON CONFLICT(branch, key) DO UPDATE SET
         namespace = excluded.namespace,
         id = excluded.id,
         shape = excluded.shape,
         rev = excluded.rev,
         fields_json = excluded.fields_json,
         body = excluded.body,
         updated_at = excluded.updated_at`,
      [branch, record.key, ns, record.id, record.shape, rev, fieldsJson, body, now],
    );

    this.run(
      `INSERT INTO ${this.t.revisions} (branch, key, rev, id, shape, fields_json, body, deleted, timestamp, message)
       VALUES (?, ?, ?, ?, ?, ?, ?, 0, ?, ?)`,
      [
        branch,
        record.key,
        rev,
        record.id,
        record.shape,
        fieldsJson,
        body,
        now,
        message ?? (existingRev ? "update" : "create"),
      ],
    );

    const stored: ArtifactRecord = { ...record, rev };
    const reg = this.loadRegistrySync();
    this.indexRecordFtsSync(branch, stored);
    this.indexRecordLinksSync(branch, reg, stored);
    return rev;
  }

  private deleteRecordSync(
    branch: string,
    key: string,
    expectedRev: string | null | undefined,
    message = "delete",
  ): void {
    const existingRows = this.run(
      `SELECT key, id, shape, rev, fields_json, body FROM ${this.t.records} WHERE branch = ? AND key = ?`,
      [branch, key],
    );
    if (existingRows.length === 0) {
      throw StoreError.notFound(key);
    }
    const existing = rowToRecord(existingRows[0]!);
    if (expectedRev !== undefined && expectedRev !== null) {
      const actual = existing.rev ?? "";
      if (actual !== expectedRev) {
        throw StoreError.conflict(key, expectedRev, actual);
      }
    }

    this.run(`DELETE FROM ${this.t.records} WHERE branch = ? AND key = ?`, [branch, key]);
    if (this.hasFts5) {
      this.run(`DELETE FROM ${this.t.recordsFts} WHERE branch = ? AND key = ?`, [branch, key]);
    }
    this.run(`DELETE FROM ${this.t.recordLinks} WHERE branch = ? AND from_key = ?`, [branch, key]);

    const now = new Date().toISOString();
    this.run(
      `INSERT INTO ${this.t.revisions} (branch, key, rev, id, shape, fields_json, body, deleted, timestamp, message)
       VALUES (?, ?, ?, ?, ?, ?, ?, 1, ?, ?)`,
      [
        branch,
        key,
        `deleted:${existing.rev ?? ""}`,
        existing.id,
        existing.shape,
        canonicalJsonStringify(existing.fields),
        existing.body ?? null,
        now,
        message,
      ],
    );
  }

  // ---- ArtifactStore (9 methods) ----

  async listMeta(namespace?: string | null): Promise<ArtifactMeta[]> {
    const rows = namespace
      ? this.run(
          `SELECT key, id, shape, rev FROM ${this.t.records} WHERE branch = ? AND namespace = ? ORDER BY key ASC`,
          [this.branch, namespace],
        )
      : this.run(
          `SELECT key, id, shape, rev FROM ${this.t.records} WHERE branch = ? ORDER BY key ASC`,
          [this.branch],
        );
    return rows.map((r) => ({
      key: asString(r.key, "key"),
      id: asString(r.id, "id"),
      shape: asString(r.shape, "shape"),
      rev: asString(r.rev, "rev"),
    }));
  }

  async get(key: string): Promise<ArtifactRecord | null> {
    const rows = this.run(
      `SELECT key, id, shape, rev, fields_json, body FROM ${this.t.records} WHERE branch = ? AND key = ?`,
      [this.branch, key],
    );
    return rows.length > 0 ? rowToRecord(rows[0]!) : null;
  }

  async put(record: ArtifactRecord, expectedRev?: string | null): Promise<string> {
    return this.inTx(() => this.putRecordSync(this.branch, record, expectedRev));
  }

  async delete(key: string, expectedRev?: string | null): Promise<void> {
    this.inTx(() => this.deleteRecordSync(this.branch, key, expectedRev));
  }

  async listDefs(): Promise<ArtifactDefinition[]> {
    return this.loadRegistrySync().all();
  }

  async getDef(ns: string, name: string, ver: number): Promise<ArtifactDefinition | null> {
    const rows = this.run(
      `SELECT yaml FROM ${this.t.definitions} WHERE namespace = ? AND name = ? AND version = ?`,
      [ns, name, ver],
    );
    if (rows.length === 0) return null;
    return parseStoredDef(asString(rows[0]!.yaml, "yaml"));
  }

  async putDef(def: ArtifactDefinition): Promise<void> {
    try {
      validateDefinition(def);
    } catch (e) {
      throw StoreError.invalid((e as Error).message);
    }
    this.inTx(() => {
      const existing = this.run(
        `SELECT 1 FROM ${this.t.definitions} WHERE namespace = ? AND name = ? AND version = ?`,
        [def.namespace, def.name, def.version],
      );
      if (existing.length > 0) {
        throw StoreError.invalid(
          `immutable definition ${def.namespace}/${def.name}@${def.version} already exists`,
        );
      }
      this.run(
        `INSERT INTO ${this.t.definitions} (namespace, name, version, yaml) VALUES (?, ?, ?, ?)`,
        [def.namespace, def.name, def.version, canonicalJsonStringify(def)],
      );
      // Re-index links across all namespaces/branches so cross-namespace records resolving to `def` update too.
      const reg = this.loadRegistrySync();
      const branches = this.run(`SELECT name FROM ${this.t.branches}`).map((r) => asString(r.name, "name"));
      for (const branch of branches) {
        const recs = this.loadBranchRecordsSync(branch, null);
        for (const rec of recs) {
          this.indexRecordLinksSync(branch, reg, rec);
        }
      }
    });
  }

  async putBlob(bytes: Uint8Array, mime: string): Promise<BlobMeta> {
    const digest = sha256Digest(bytes);
    const normalizedMime = mime.trim() || "application/octet-stream";
    const size = bytes.byteLength;
    this.run(
      `INSERT INTO ${this.t.blobs} (digest, mime, size, bytes) VALUES (?, ?, ?, ?)
       ON CONFLICT(digest) DO UPDATE SET mime = excluded.mime`,
      [digest, normalizedMime, size, bytes],
    );
    return { digest, mime: normalizedMime, size };
  }

  async getBlob(digest: string): Promise<{ meta: BlobMeta; bytes: Uint8Array } | null> {
    if (!isValidDigest(digest)) {
      throw StoreError.invalid(`invalid blob digest '${digest}'`);
    }
    const rows = this.run(`SELECT digest, mime, size, bytes FROM ${this.t.blobs} WHERE digest = ?`, [digest]);
    if (rows.length === 0) return null;
    const row = rows[0]!;
    const bytes = asUint8Array(row.bytes);
    const actual = sha256Digest(bytes);
    if (actual !== digest) {
      throw StoreError.io(`corrupt blob '${digest}': computed '${actual}'`);
    }
    return {
      meta: {
        digest: asString(row.digest, "digest"),
        mime: asString(row.mime, "mime"),
        size: asNumber(row.size, "size"),
      },
      bytes,
    };
  }

  // ---- BlobInventory ----

  async listBlobs(): Promise<BlobMeta[]> {
    const rows = this.run(`SELECT digest, mime, size FROM ${this.t.blobs} ORDER BY digest ASC`);
    return rows.map((r) => ({
      digest: asString(r.digest, "digest"),
      mime: asString(r.mime, "mime"),
      size: asNumber(r.size, "size"),
    }));
  }

  async gcBlobs(referenced: ReadonlySet<string>): Promise<string[]> {
    return this.inTx(() => {
      const rows = this.run(`SELECT digest FROM ${this.t.blobs} ORDER BY digest ASC`);
      const removed: string[] = [];
      for (const r of rows) {
        const digest = asString(r.digest, "digest");
        if (!referenced.has(digest)) {
          this.run(`DELETE FROM ${this.t.blobs} WHERE digest = ?`, [digest]);
          removed.push(digest);
        }
      }
      return removed;
    });
  }

  // ---- QueryBackend ----

  async searchNative(query: Query): Promise<SearchHit[]> {
    const reg = this.loadRegistrySync();
    const tokens = (query.text ?? "")
      .trim()
      .split(/\s+/)
      .map((t) => t.toLowerCase())
      .filter((t) => t.length > 0);

    const fallback = () => {
      // Load all namespaces when `linked_from` is set so cross-namespace source edges aren't dropped.
      const nsFilter = query.linked_from ? null : (query.namespace ?? null);
      const records = this.loadBranchRecordsSync(this.branch, nsFilter);
      return searchRecords(reg, records, query);
    };

    if (query.as_latest || !this.hasFts5 || (tokens.length > 0 && !isFtsSimpleTokens(tokens))) {
      return fallback();
    }

    let ftsRanks: Map<string, number> | null = null;
    if (tokens.length > 0) {
      const ftsExpr = buildFtsQuery(tokens);
      if (!ftsExpr) return fallback();
      try {
        const rows = this.run(
          `SELECT key, bm25(${this.t.recordsFts}, 0.0, 0.0, 2.0, 2.0, 10.0, 3.0, 1.0) AS rank
           FROM ${this.t.recordsFts}
           WHERE branch = ? AND ${this.t.recordsFts} MATCH ?`,
          [this.branch, ftsExpr],
        );
        ftsRanks = new Map();
        for (const r of rows) {
          const rank = typeof r.rank === "number" ? r.rank : 0;
          ftsRanks.set(asString(r.key, "key"), rank);
        }
      } catch {
        return fallback();
      }
    }

    let allowedLinkIds: Set<string> | null = null;
    if (query.links_to) {
      const rows = this.run(
        `SELECT DISTINCT from_id FROM ${this.t.recordLinks} WHERE branch = ? AND to_id = ?`,
        [this.branch, query.links_to],
      );
      allowedLinkIds = new Set(rows.map((r) => asString(r.from_id, "from_id")));
    }
    if (query.linked_from) {
      const rows = this.run(
        `SELECT DISTINCT to_id FROM ${this.t.recordLinks} WHERE branch = ? AND from_id = ?`,
        [this.branch, query.linked_from],
      );
      const targets = new Set(rows.map((r) => asString(r.to_id, "to_id")));
      if (allowedLinkIds) {
        allowedLinkIds = new Set([...allowedLinkIds].filter((id) => targets.has(id)));
      } else {
        allowedLinkIds = targets;
      }
    }

    const records = this.loadBranchRecordsSync(this.branch, query.namespace ?? null);
    const whereEq = query.where_eq ?? [];
    const hits: SearchHit[] = [];

    for (const rec of records) {
      if (ftsRanks !== null && !ftsRanks.has(rec.key)) continue;
      if (allowedLinkIds !== null && !allowedLinkIds.has(rec.id)) continue;
      if (query.artifact_type) {
        try {
          if (parseShapeRef(rec.shape).name !== query.artifact_type) continue;
        } catch {
          continue;
        }
      }

      let behind = false;
      try {
        behind = planMigration(reg, rec).kind !== "up_to_date";
      } catch {
        behind = false;
      }
      if (query.behind_only && !behind) continue;
      if (!whereEq.every(([k, v]) => fieldMatches(rec, k, v))) continue;

      const score =
        ftsRanks !== null ? bm25AndTitleScore(rec, tokens, ftsRanks.get(rec.key) ?? 0) : 1;
      hits.push({
        key: rec.key,
        id: rec.id,
        shape: rec.shape,
        effective_shape: rec.shape,
        title: recordTitle(rec),
        behind,
        score,
      });
    }

    hits.sort((a, b) => {
      if (b.score !== a.score) return b.score - a.score;
      return a.key < b.key ? -1 : a.key > b.key ? 1 : 0;
    });
    return hits;
  }

  async linksNative(
    rootId: string,
    direction: LinkDirection,
    maxDepth: number,
  ): Promise<LinkGraph> {
    const visited = new Set<string>([rootId]);
    const queue: Array<[string, number]> = [[rootId, 0]];
    const collected: LinkEdge[] = [];
    const seen = new Set<string>();

    while (queue.length > 0) {
      const [node, depth] = queue.shift()!;
      if (depth >= maxDepth) continue;

      const edgeRows: SqlRow[] = [];
      if (direction === "out" || direction === "both") {
        edgeRows.push(
          ...this.run(
            `SELECT from_id, to_id, location FROM ${this.t.recordLinks} WHERE branch = ? AND from_id = ? ORDER BY to_id ASC, location ASC`,
            [this.branch, node],
          ),
        );
      }
      if (direction === "in" || direction === "both") {
        edgeRows.push(
          ...this.run(
            `SELECT from_id, to_id, location FROM ${this.t.recordLinks} WHERE branch = ? AND to_id = ? ORDER BY from_id ASC, location ASC`,
            [this.branch, node],
          ),
        );
      }

      for (const r of edgeRows) {
        const edge: LinkEdge = {
          from_id: asString(r.from_id, "from_id"),
          to_id: asString(r.to_id, "to_id"),
          location: asString(r.location, "location"),
        };
        const sig = `${edge.from_id}\0${edge.to_id}\0${edge.location}`;
        if (!seen.has(sig)) {
          seen.add(sig);
          collected.push(edge);
        }
        const next = edge.from_id === node ? edge.to_id : edge.from_id;
        if (!visited.has(next)) {
          visited.add(next);
          queue.push([next, depth + 1]);
        }
      }
    }

    return { root_id: rootId, edges: collected };
  }

  // ---- RevisionLog ----

  /** Returns newest-first revision history matching Rust `SqliteStore::log`. */
  async log(key: string): Promise<RevisionEntry[]> {
    const rows = this.run(
      `SELECT rev, timestamp, message FROM ${this.t.revisions} WHERE branch = ? AND key = ? ORDER BY seq DESC`,
      [this.branch, key],
    );
    return rows.map((r) => ({
      rev: asString(r.rev, "rev"),
      timestamp: asOptionalString(r.timestamp),
      message: asOptionalString(r.message),
    }));
  }

  async getAt(key: string, rev: string): Promise<ArtifactRecord | null> {
    const rows = this.run(
      `SELECT key, id, shape, rev, fields_json, body, deleted FROM ${this.t.revisions}
       WHERE branch = ? AND key = ? AND rev = ?
       ORDER BY seq DESC LIMIT 1`,
      [this.branch, key, rev],
    );
    if (rows.length === 0) return null;
    const row = rows[0]!;
    if (asNumber(row.deleted, "deleted") !== 0) return null;
    return rowToRecord(row);
  }

  // ---- BranchableStore ----

  async branchList(): Promise<string[]> {
    return this.run(
      `SELECT name FROM ${this.t.branches} ORDER BY CASE WHEN name = 'main' THEN 0 ELSE 1 END, name ASC`,
    ).map((r) => asString(r.name, "name"));
  }

  async branchCreate(name: string, from?: string | null): Promise<void> {
    validateBranchName(name);
    const parent = from ?? this.branch;
    validateBranchName(parent);
    this.inTx(() => {
      if (this.run(`SELECT name FROM ${this.t.branches} WHERE name = ?`, [name]).length > 0) {
        throw StoreError.invalid(`branch '${name}' already exists`);
      }
      if (this.run(`SELECT name FROM ${this.t.branches} WHERE name = ?`, [parent]).length === 0) {
        throw StoreError.notFound(`branch '${parent}'`);
      }
      const now = new Date().toISOString();
      this.run(`INSERT INTO ${this.t.branches} (name, parent_branch, created_at) VALUES (?, ?, ?)`, [
        name,
        parent,
        now,
      ]);

      const parentRecords = this.loadBranchRecordsSync(parent, null);
      const reg = this.loadRegistrySync();
      for (const rec of parentRecords) {
        const fieldsJson = canonicalJsonStringify(rec.fields);
        const rev = rec.rev ?? computeRecordRev(rec);
        this.run(
          `INSERT INTO ${this.t.records} (branch, key, namespace, id, shape, rev, fields_json, body, updated_at)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)`,
          [name, rec.key, keyNamespace(rec.key), rec.id, rec.shape, rev, fieldsJson, rec.body ?? null, now],
        );
        this.run(
          `INSERT INTO ${this.t.branchBase} (branch, key, id, shape, rev, fields_json, body)
           VALUES (?, ?, ?, ?, ?, ?, ?)`,
          [name, rec.key, rec.id, rec.shape, rev, fieldsJson, rec.body ?? null],
        );
        this.indexRecordFtsSync(name, rec);
        this.indexRecordLinksSync(name, reg, rec);
      }
    });
  }

  async branchDiff(branch: string): Promise<RecordDiff[]> {
    validateBranchName(branch);
    if (this.run(`SELECT name FROM ${this.t.branches} WHERE name = ?`, [branch]).length === 0) {
      throw StoreError.notFound(`branch '${branch}'`);
    }
    const targetMap = new Map(
      this.loadBranchRecordsSync(this.branch, null).map((r) => [r.key, r]),
    );
    const sourceMap = new Map(
      this.loadBranchRecordsSync(branch, null).map((r) => [r.key, r]),
    );
    const keys = new Set<string>([...targetMap.keys(), ...sourceMap.keys()]);
    const diffs: RecordDiff[] = [];

    for (const key of [...keys].sort()) {
      const a = targetMap.get(key);
      const b = sourceMap.get(key);
      if (a && b) {
        const d = diffRecords(a, b);
        if (!isRecordDiffEmpty(d)) diffs.push(d);
      } else if (!a && b) {
        diffs.push(addedRecordDiff(b));
      } else if (a && !b) {
        diffs.push(deletedRecordDiff(a));
      }
    }
    return diffs;
  }

  async branchMerge(branch: string): Promise<MergeConflict[]> {
    validateBranchName(branch);
    if (branch === this.branch) {
      throw StoreError.invalid(`cannot merge branch '${branch}' into itself`);
    }
    return this.inTx(() => {
      const srcParent = this.branchParentSync(branch);
      const dstParent = this.branchParentSync(this.branch);
      let baseOwner: string;
      if (srcParent === this.branch) {
        baseOwner = branch;
      } else if (dstParent === branch) {
        baseOwner = this.branch;
      } else {
        throw StoreError.invalid(
          `cannot merge '${branch}' into '${this.branch}' without a direct parent-child lineage; merge through their shared parent branch`,
        );
      }

      const reg = this.loadRegistrySync();
      const baseRows = this.run(
        `SELECT key, id, shape, rev, fields_json, body FROM ${this.t.branchBase} WHERE branch = ?`,
        [baseOwner],
      );
      const baseMap = new Map(
        baseRows.map((r) => {
          const rec = rowToRecord(r);
          return [rec.key, rec] as const;
        }),
      );
      const targetRecords = this.loadBranchRecordsSync(this.branch, null);
      const targetMap = new Map(targetRecords.map((r) => [r.key, r]));
      const sourceRecords = this.loadBranchRecordsSync(branch, null);
      const sourceMap = new Map(sourceRecords.map((r) => [r.key, r]));

      const allKeys = new Set<string>([
        ...baseMap.keys(),
        ...targetMap.keys(),
        ...sourceMap.keys(),
      ]);

      const conflicts: MergeConflict[] = [];
      const upserts: ArtifactRecord[] = [];
      const deletes: string[] = [];

      for (const key of [...allKeys].sort()) {
        const base = baseMap.get(key) ?? null;
        const ours = targetMap.get(key) ?? null;
        const theirs = sourceMap.get(key) ?? null;

        if (!base && !ours && theirs) {
          upserts.push(structuredClone(theirs));
        } else if (!base && ours && theirs) {
          if (!recordsLogicallyEqual(ours, theirs)) {
            conflicts.push({
              path: ours.id !== theirs.id ? `${key}:id` : `${key}:record`,
              message: `both '${this.branch}' and '${branch}' added different records at '${key}'`,
            });
          }
        } else if (base && ours && !theirs) {
          if (recordsLogicallyEqual(base, ours)) {
            deletes.push(key);
          } else {
            conflicts.push({
              path: `${key}:record`,
              message: `record '${key}' was modified on '${this.branch}' and deleted on '${branch}'`,
            });
          }
        } else if (base && !ours && theirs) {
          if (!recordsLogicallyEqual(base, theirs)) {
            conflicts.push({
              path: `${key}:record`,
              message: `record '${key}' was deleted on '${this.branch}' and modified on '${branch}'`,
            });
          }
        } else if (base && ours && theirs) {
          if (recordsLogicallyEqual(base, theirs) || recordsLogicallyEqual(ours, theirs)) {
            continue;
          }
          if (recordsLogicallyEqual(base, ours)) {
            upserts.push(structuredClone(theirs));
          } else if (ours.id !== theirs.id) {
            conflicts.push({
              path: `${key}:id`,
              message: `concurrent conflicting record IDs at '${key}': '${ours.id}' vs '${theirs.id}'`,
            });
          } else {
            let def: ArtifactDefinition | null = null;
            try {
              def = reg.resolve(ours.shape);
            } catch {
              def = null;
            }
            const outcome = threeWayMerge(base, ours, theirs, def);
            if (outcome.conflicts.length > 0) {
              for (const c of outcome.conflicts) {
                conflicts.push({ path: `${key}:${c.path}`, message: c.message });
              }
            } else {
              upserts.push(outcome.record);
            }
          }
        }
      }

      if (conflicts.length > 0) return conflicts;

      // Validate merged records & Dolt-style post-merge FK constraints before applying.
      const schemaIssues = upserts.flatMap((r) => validateRecord(reg, r));
      if (schemaIssues.length > 0) {
        throw StoreError.validation(schemaIssues);
      }
      const fkViolations = newlyIntroducedOrTargetViolations(
        reg,
        targetRecords,
        upserts,
        deletes,
        null,
      );
      if (fkViolations.length > 0) {
        throw StoreError.validation(fkViolations);
      }

      const mergeMsg = `merge:${branch}`;
      for (const delKey of deletes) {
        this.deleteRecordSync(this.branch, delKey, null, mergeMsg);
      }
      // Clear existing rows for keys being upserted before inserting so valid key-ID swaps
      // never hit transient UNIQUE (branch, id) collisions mid-loop.
      for (const rec of upserts) {
        this.run(`DELETE FROM ${this.t.records} WHERE branch = ? AND key = ?`, [this.branch, rec.key]);
      }
      for (const rec of upserts) {
        this.putRecordSync(this.branch, rec, null, mergeMsg);
      }

      // Advance `branch_base` for `baseOwner` to the SOURCE branch's current snapshot (matching Rust).
      this.run(`DELETE FROM ${this.t.branchBase} WHERE branch = ?`, [baseOwner]);
      this.run(
        `INSERT INTO ${this.t.branchBase} (branch, key, id, shape, rev, fields_json, body)
         SELECT ?, key, id, shape, rev, fields_json, body
         FROM ${this.t.records} WHERE branch = ?`,
        [baseOwner, branch],
      );

      return [];
    });
  }
}
