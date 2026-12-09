import type { ArtifactDefinition, DefinitionRegistry } from "../core/definition.ts";
import type { RecordDiff } from "../core/diff.ts";
import {
  type MergeConflict,
  canonicalJsonStringify,
  canonicalizeValue,
  deepEqual,
  previewPostMergeViolations,
} from "../core/merge.ts";
import type { LinkDirection, LinkGraph, Query, SearchHit } from "../core/query.ts";
import { type ArtifactRecord, parseSections } from "../core/record.ts";
import { shortRev } from "../core/sha256.ts";
import { type ValidationIssue, checkGraph } from "../core/validate.ts";

export interface ArtifactMeta {
  key: string;
  id: string;
  shape: string;
  rev: string;
}

export interface BlobMeta {
  digest: string;
  mime: string;
  size: number;
}

export interface RevisionEntry {
  rev: string;
  timestamp: string | null;
  message: string | null;
}

export type StoreErrorKind =
  | "not_found"
  | "conflict"
  | "validation"
  | "merge_conflict"
  | "io"
  | "invalid";

export class StoreError extends Error {
  readonly kind: StoreErrorKind;
  readonly key?: string;
  readonly expected?: string;
  readonly actual?: string;
  readonly issues?: ValidationIssue[];
  readonly conflicts?: MergeConflict[];

  constructor(
    kind: StoreErrorKind,
    message: string,
    extra?: {
      key?: string;
      expected?: string;
      actual?: string;
      issues?: ValidationIssue[];
      conflicts?: MergeConflict[];
    },
  ) {
    super(message);
    this.name = "StoreError";
    this.kind = kind;
    this.key = extra?.key;
    this.expected = extra?.expected;
    this.actual = extra?.actual;
    this.issues = extra?.issues;
    this.conflicts = extra?.conflicts;
  }

  static notFound(msg: string): StoreError {
    return new StoreError("not_found", `not found: ${msg}`);
  }

  static conflict(key: string, expected: string, actual: string): StoreError {
    return new StoreError(
      "conflict",
      `revision conflict on '${key}': expected ${expected}, found ${actual}`,
      { key, expected, actual },
    );
  }

  static validation(issues: ValidationIssue[]): StoreError {
    const summary = issues.map((i) => `${i.code}: ${i.message}`).join("; ");
    return new StoreError(
      "validation",
      `validation failed (${issues.length} issue(s)): ${summary}`,
      { issues },
    );
  }

  static mergeConflict(conflicts: MergeConflict[]): StoreError {
    const paths = conflicts.map((c) => c.path).join(", ");
    return new StoreError(
      "merge_conflict",
      `merge conflict (${conflicts.length}): ${paths}`,
      { conflicts },
    );
  }

  static io(msg: string): StoreError {
    return new StoreError("io", `storage io error: ${msg}`);
  }

  static invalid(msg: string): StoreError {
    return new StoreError("invalid", `invalid operation: ${msg}`);
  }
}

/** Minimal 9-method replaceable storage seam implemented by every backend. */
export interface ArtifactStore {
  listMeta(namespace?: string | null): Promise<ArtifactMeta[]>;
  get(key: string): Promise<ArtifactRecord | null>;
  put(record: ArtifactRecord, expectedRev?: string | null): Promise<string>;
  delete(key: string, expectedRev?: string | null): Promise<void>;

  listDefs(): Promise<ArtifactDefinition[]>;
  getDef(ns: string, name: string, ver: number): Promise<ArtifactDefinition | null>;
  putDef(def: ArtifactDefinition): Promise<void>;

  putBlob(bytes: Uint8Array, mime: string): Promise<BlobMeta>;
  getBlob(digest: string): Promise<{ meta: BlobMeta; bytes: Uint8Array } | null>;
}

/** Optional capability for backends with native search/graph indexes (SQLite FTS5, API). */
export interface QueryBackend {
  searchNative(query: Query): Promise<SearchHit[]>;
  linksNative(rootId: string, direction: LinkDirection, maxDepth: number): Promise<LinkGraph>;
}

/** Optional capability for backends tracking storage-level revision history. */
export interface RevisionLog {
  log(key: string): Promise<RevisionEntry[]>;
  getAt(key: string, rev: string): Promise<ArtifactRecord | null>;
}

/** Optional capability for backends that can enumerate and garbage-collect stored blobs. */
export interface BlobInventory {
  listBlobs(): Promise<BlobMeta[]>;
  gcBlobs(referenced: ReadonlySet<string>): Promise<string[]>;
}

/** Optional capability for backends supporting Dolt-style branch/working-set isolation. */
export interface BranchableStore {
  branchList(): Promise<string[]>;
  branchCreate(name: string, from?: string | null): Promise<void>;
  branchDiff(branch: string): Promise<RecordDiff[]>;
  branchMerge(branch: string): Promise<MergeConflict[]>;
  withBranch?(branch: string): Promise<ArtifactStore>;
}

export function isQueryBackend(store: unknown): store is QueryBackend {
  return (
    typeof store === "object" &&
    store !== null &&
    typeof (store as QueryBackend).searchNative === "function" &&
    typeof (store as QueryBackend).linksNative === "function"
  );
}

export function isRevisionLog(store: unknown): store is RevisionLog {
  return (
    typeof store === "object" &&
    store !== null &&
    typeof (store as RevisionLog).log === "function" &&
    typeof (store as RevisionLog).getAt === "function"
  );
}

export function isBlobInventory(store: unknown): store is BlobInventory {
  return (
    typeof store === "object" &&
    store !== null &&
    typeof (store as BlobInventory).listBlobs === "function" &&
    typeof (store as BlobInventory).gcBlobs === "function"
  );
}

export function isBranchableStore(store: unknown): store is BranchableStore {
  return (
    typeof store === "object" &&
    store !== null &&
    typeof (store as BranchableStore).branchList === "function" &&
    typeof (store as BranchableStore).branchCreate === "function" &&
    typeof (store as BranchableStore).branchDiff === "function" &&
    typeof (store as BranchableStore).branchMerge === "function"
  );
}

/**
 * Computes a deterministic content revision tag for a record matching Rust `compute_record_rev`
 * byte-for-byte (top-level keys in exact Rust `serde_json` preserve_order: `key, shape, id, fields, body`,
 * and nested `fields` in strict lexicographical key order).
 */
export function computeRecordRev(record: ArtifactRecord): string {
  const payload =
    `{"key":${JSON.stringify(record.key)}` +
    `,"shape":${JSON.stringify(record.shape)}` +
    `,"id":${JSON.stringify(record.id)}` +
    `,"fields":${canonicalJsonStringify(record.fields)}` +
    `,"body":${JSON.stringify(record.body ?? null)}}`;
  return shortRev(payload);
}

export function recordsLogicallyEqual(a: ArtifactRecord, b: ArtifactRecord): boolean {
  return (
    a.key === b.key &&
    a.id === b.id &&
    a.shape === b.shape &&
    (a.body ?? null) === (b.body ?? null) &&
    deepEqual(canonicalizeValue(a.fields), canonicalizeValue(b.fields))
  );
}

export function addedRecordDiff(after: ArtifactRecord): RecordDiff {
  const fields = Object.keys(after.fields)
    .sort()
    .map((k) => ({ field: k, before: null, after: structuredClone(after.fields[k]) }));
  const parsed = parseSections(after.body ?? "");
  const out: RecordDiff = {
    key: after.key,
    shape_change: ["", after.shape],
    fields,
    sections: parsed.sections.map(([name, content]) => ({
      section: name,
      before: null,
      after: content,
    })),
  };
  if (parsed.preamble.length > 0) {
    out.preamble_change = ["", parsed.preamble];
  }
  return out;
}

export function deletedRecordDiff(before: ArtifactRecord): RecordDiff {
  const fields = Object.keys(before.fields)
    .sort()
    .map((k) => ({ field: k, before: structuredClone(before.fields[k]), after: null }));
  const parsed = parseSections(before.body ?? "");
  const out: RecordDiff = {
    key: before.key,
    shape_change: [before.shape, ""],
    fields,
    sections: parsed.sections.map(([name, content]) => ({
      section: name,
      before: content,
      after: null,
    })),
  };
  if (parsed.preamble.length > 0) {
    out.preamble_change = [parsed.preamble, ""];
  }
  return out;
}

export function validateBranchName(name: string): void {
  const s = name.trim();
  if (
    !s ||
    s !== name ||
    s.length > 128 ||
    s.startsWith("/") ||
    s.endsWith("/") ||
    s.includes("..") ||
    !/^[A-Za-z0-9._/-]+$/.test(s)
  ) {
    throw StoreError.invalid(`invalid branch name '${name}'`);
  }
}

export function newlyIntroducedOrTargetViolations(
  reg: DefinitionRegistry,
  currentRecords: readonly ArtifactRecord[],
  upserts: readonly ArtifactRecord[],
  deletedKeys: readonly string[],
  targetKey: string | null,
): ValidationIssue[] {
  const before = checkGraph(reg, currentRecords).errors;
  const after = previewPostMergeViolations(reg, currentRecords, upserts, deletedKeys);
  const beforeCounts = new Map<string, number>();
  const sigOf = (i: ValidationIssue) => `${i.key}\0${i.code}\0${i.field ?? ""}\0${i.message}`;
  for (const issue of before) {
    const s = sigOf(issue);
    beforeCounts.set(s, (beforeCounts.get(s) ?? 0) + 1);
  }
  const blocking: ValidationIssue[] = [];
  for (const issue of after) {
    const onTarget = targetKey !== null && issue.key === targetKey;
    const s = sigOf(issue);
    const count = beforeCounts.get(s) ?? 0;
    let preExisting = false;
    if (count > 0) {
      beforeCounts.set(s, count - 1);
      preExisting = true;
    }
    if (onTarget || !preExisting) {
      blocking.push(issue);
    }
  }
  return blocking;
}
