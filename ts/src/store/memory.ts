import {
  type ArtifactDefinition,
  DefinitionRegistry,
  validateDefinition,
} from "../core/definition.ts";
import { type RecordDiff, diffRecords, isRecordDiffEmpty } from "../core/diff.ts";
import { keyNamespace, parseCanonicalKey, parseShapeRef, parseShortId } from "../core/key.ts";
import { type MergeConflict, threeWayMerge } from "../core/merge.ts";
import type { ArtifactRecord } from "../core/record.ts";
import { isValidDigest, sha256Digest } from "../core/sha256.ts";
import { validateRecord } from "../core/validate.ts";
import {
  type ArtifactMeta,
  type ArtifactStore,
  type BlobInventory,
  type BlobMeta,
  type BranchableStore,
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

interface RevisionSnapshot {
  rev: string;
  record: ArtifactRecord | null;
  timestamp: string;
  message: string | null;
}

interface BranchState {
  parent: string | null;
  records: Map<string, ArtifactRecord>;
  base: Map<string, ArtifactRecord>;
  revisions: Map<string, RevisionSnapshot[]>;
}

interface SharedMemoryState {
  defs: Map<string, ArtifactDefinition>;
  blobs: Map<string, { meta: BlobMeta; bytes: Uint8Array }>;
  branches: Map<string, BranchState>;
}

/**
 * Pure in-memory `ArtifactStore` implementing `BlobInventory`, `RevisionLog`, and `BranchableStore`.
 * Ideal for fast tests, previews, and browser/edge sandboxes.
 */
export class MemoryStore implements ArtifactStore, BlobInventory, RevisionLog, BranchableStore {
  private readonly shared: SharedMemoryState;
  private readonly branch: string;

  constructor(shared?: SharedMemoryState, branch = "main") {
    if (shared) {
      this.shared = shared;
      this.branch = branch;
    } else {
      const branches = new Map<string, BranchState>();
      branches.set("main", {
        parent: null,
        records: new Map(),
        base: new Map(),
        revisions: new Map(),
      });
      this.shared = {
        defs: new Map(),
        blobs: new Map(),
        branches,
      };
      this.branch = "main";
    }
  }

  activeBranch(): string {
    return this.branch;
  }

  async withBranch(branch: string): Promise<MemoryStore> {
    validateBranchName(branch);
    if (!this.shared.branches.has(branch)) {
      throw StoreError.notFound(`branch '${branch}'`);
    }
    return new MemoryStore(this.shared, branch);
  }

  private branchState(name = this.branch): BranchState {
    const b = this.shared.branches.get(name);
    if (!b) throw StoreError.notFound(`branch '${name}'`);
    return b;
  }

  private putRecordInternal(
    st: BranchState,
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

    const existing = st.records.get(record.key);
    if (expectedRev !== undefined && expectedRev !== null) {
      const actual = existing ? (existing.rev ?? "") : "<missing>";
      if (actual !== expectedRev) {
        throw StoreError.conflict(record.key, expectedRev, actual);
      }
    }
    for (const other of st.records.values()) {
      if (other.id === record.id && other.key !== record.key) {
        throw StoreError.invalid(`duplicate id '${record.id}' already used by '${other.key}'`);
      }
    }

    const rev = computeRecordRev(record);
    const stored: ArtifactRecord = { ...structuredClone(record), rev };
    st.records.set(record.key, stored);

    const log = st.revisions.get(record.key) ?? [];
    log.push({
      rev,
      record: structuredClone(stored),
      timestamp: new Date().toISOString(),
      message: message ?? (existing ? "update" : "create"),
    });
    st.revisions.set(record.key, log);
    return rev;
  }

  private deleteRecordInternal(
    st: BranchState,
    key: string,
    expectedRev: string | null | undefined,
    message = "delete",
  ): void {
    const existing = st.records.get(key);
    if (!existing) throw StoreError.notFound(key);
    if (expectedRev !== undefined && expectedRev !== null) {
      const actual = existing.rev ?? "";
      if (actual !== expectedRev) {
        throw StoreError.conflict(key, expectedRev, actual);
      }
    }
    st.records.delete(key);
    const log = st.revisions.get(key) ?? [];
    log.push({
      rev: `deleted:${existing.rev ?? ""}`,
      record: null,
      timestamp: new Date().toISOString(),
      message,
    });
    st.revisions.set(key, log);
  }

  async listMeta(namespace?: string | null): Promise<ArtifactMeta[]> {
    const out: ArtifactMeta[] = [];
    for (const rec of this.branchState().records.values()) {
      if (namespace && keyNamespace(rec.key) !== namespace) continue;
      out.push({
        key: rec.key,
        id: rec.id,
        shape: rec.shape,
        rev: rec.rev ?? computeRecordRev(rec),
      });
    }
    out.sort((a, b) => (a.key < b.key ? -1 : a.key > b.key ? 1 : 0));
    return out;
  }

  async get(key: string): Promise<ArtifactRecord | null> {
    const rec = this.branchState().records.get(key);
    return rec ? structuredClone(rec) : null;
  }

  async put(record: ArtifactRecord, expectedRev?: string | null): Promise<string> {
    return this.putRecordInternal(this.branchState(), record, expectedRev);
  }

  async delete(key: string, expectedRev?: string | null): Promise<void> {
    this.deleteRecordInternal(this.branchState(), key, expectedRev);
  }

  async listDefs(): Promise<ArtifactDefinition[]> {
    return [...this.shared.defs.values()]
      .map((d) => structuredClone(d))
      .sort((a, b) => {
        if (a.namespace !== b.namespace) return a.namespace < b.namespace ? -1 : 1;
        if (a.name !== b.name) return a.name < b.name ? -1 : 1;
        return a.version - b.version;
      });
  }

  async getDef(ns: string, name: string, ver: number): Promise<ArtifactDefinition | null> {
    const d = this.shared.defs.get(`${ns}/${name}@${ver}`);
    return d ? structuredClone(d) : null;
  }

  async putDef(def: ArtifactDefinition): Promise<void> {
    try {
      validateDefinition(def);
    } catch (e) {
      throw StoreError.invalid((e as Error).message);
    }
    const k = `${def.namespace}/${def.name}@${def.version}`;
    if (this.shared.defs.has(k)) {
      throw StoreError.invalid(`immutable definition ${k} already exists`);
    }
    this.shared.defs.set(k, structuredClone(def));
  }

  async putBlob(bytes: Uint8Array, mime: string): Promise<BlobMeta> {
    const digest = sha256Digest(bytes);
    const normalized = mime.trim() || "application/octet-stream";
    const meta: BlobMeta = { digest, mime: normalized, size: bytes.byteLength };
    this.shared.blobs.set(digest, { meta, bytes: new Uint8Array(bytes) });
    return { ...meta };
  }

  async getBlob(digest: string): Promise<{ meta: BlobMeta; bytes: Uint8Array } | null> {
    if (!isValidDigest(digest)) {
      throw StoreError.invalid(`invalid blob digest '${digest}'`);
    }
    const found = this.shared.blobs.get(digest);
    if (!found) return null;
    return { meta: { ...found.meta }, bytes: new Uint8Array(found.bytes) };
  }

  async listBlobs(): Promise<BlobMeta[]> {
    return [...this.shared.blobs.values()]
      .map((b) => ({ ...b.meta }))
      .sort((a, b) => (a.digest < b.digest ? -1 : a.digest > b.digest ? 1 : 0));
  }

  async gcBlobs(referenced: ReadonlySet<string>): Promise<string[]> {
    const removed: string[] = [];
    for (const digest of [...this.shared.blobs.keys()].sort()) {
      if (!referenced.has(digest)) {
        this.shared.blobs.delete(digest);
        removed.push(digest);
      }
    }
    return removed;
  }

  /** Returns newest-first revision history matching Rust `SqliteStore::log`. */
  async log(key: string): Promise<RevisionEntry[]> {
    const entries = this.branchState().revisions.get(key) ?? [];
    return [...entries]
      .reverse()
      .map((e) => ({
        rev: e.rev,
        timestamp: e.timestamp,
        message: e.message,
      }));
  }

  async getAt(key: string, rev: string): Promise<ArtifactRecord | null> {
    const entries = this.branchState().revisions.get(key) ?? [];
    for (let i = entries.length - 1; i >= 0; i--) {
      if (entries[i]!.rev === rev) {
        return entries[i]!.record ? structuredClone(entries[i]!.record) : null;
      }
    }
    return null;
  }

  async branchList(): Promise<string[]> {
    return [...this.shared.branches.keys()].sort((a, b) => {
      if (a === "main") return -1;
      if (b === "main") return 1;
      return a < b ? -1 : a > b ? 1 : 0;
    });
  }

  async branchCreate(name: string, from?: string | null): Promise<void> {
    validateBranchName(name);
    if (this.shared.branches.has(name)) {
      throw StoreError.invalid(`branch '${name}' already exists`);
    }
    const parentName = from ?? this.branch;
    validateBranchName(parentName);
    const parent = this.shared.branches.get(parentName);
    if (!parent) throw StoreError.notFound(`branch '${parentName}'`);

    const records = new Map<string, ArtifactRecord>();
    const base = new Map<string, ArtifactRecord>();
    for (const [k, rec] of parent.records.entries()) {
      records.set(k, structuredClone(rec));
      base.set(k, structuredClone(rec));
    }
    this.shared.branches.set(name, {
      parent: parentName,
      records,
      base,
      revisions: new Map(),
    });
  }

  async branchDiff(branch: string): Promise<RecordDiff[]> {
    validateBranchName(branch);
    const target = this.branchState(this.branch);
    const source = this.branchState(branch);
    const keys = new Set<string>([...target.records.keys(), ...source.records.keys()]);
    const diffs: RecordDiff[] = [];

    for (const key of [...keys].sort()) {
      const a = target.records.get(key);
      const b = source.records.get(key);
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
    const target = this.branchState(this.branch);
    const source = this.branchState(branch);

    // Direct parent-child lineage check matching Rust `SqliteStore::branch_merge`.
    let baseOwner: BranchState;
    if (source.parent === this.branch) {
      baseOwner = source;
    } else if (target.parent === branch) {
      baseOwner = target;
    } else {
      throw StoreError.invalid(
        `cannot merge '${branch}' into '${this.branch}' without a direct parent-child lineage; merge through their shared parent branch`,
      );
    }

    const reg = new DefinitionRegistry();
    for (const d of this.shared.defs.values()) reg.register(d);

    const allKeys = new Set<string>([
      ...baseOwner.base.keys(),
      ...target.records.keys(),
      ...source.records.keys(),
    ]);

    const conflicts: MergeConflict[] = [];
    const upserts: ArtifactRecord[] = [];
    const deletes: string[] = [];

    for (const key of [...allKeys].sort()) {
      const base = baseOwner.base.get(key) ?? null;
      const ours = target.records.get(key) ?? null;
      const theirs = source.records.get(key) ?? null;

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

    // Validate schema & Dolt-style post-merge FK constraints before applying any mutations.
    const currentRecords = [...target.records.values()];
    const schemaIssues = upserts.flatMap((r) => validateRecord(reg, r));
    if (schemaIssues.length > 0) {
      throw StoreError.validation(schemaIssues);
    }
    const fkViolations = newlyIntroducedOrTargetViolations(
      reg,
      currentRecords,
      upserts,
      deletes,
      null,
    );
    if (fkViolations.length > 0) {
      throw StoreError.validation(fkViolations);
    }

    const mergeMsg = `merge:${branch}`;
    for (const delKey of deletes) {
      this.deleteRecordInternal(target, delKey, null, mergeMsg);
    }
    // Clear existing keys being upserted first so valid key-ID swaps don't hit transient duplicate-id errors.
    for (const rec of upserts) {
      target.records.delete(rec.key);
    }
    for (const rec of upserts) {
      this.putRecordInternal(target, rec, null, mergeMsg);
    }

    // Advance `baseOwner.base` to the SOURCE branch's current snapshot (matching Rust `sqlite.rs:847-858`)
    // so follow-up merges in either direction never delete records that exist only on target.
    baseOwner.base.clear();
    for (const [k, rec] of source.records.entries()) {
      baseOwner.base.set(k, structuredClone(rec));
    }
    return [];
  }
}
