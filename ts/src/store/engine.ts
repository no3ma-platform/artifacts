import {
  type ArtifactDefinition,
  DefinitionRegistry,
  type ParsedFieldType,
  definitionShapeRef,
  parsedFieldType,
  validateDefinition,
} from "../core/definition.ts";
import {
  formatShapeRef,
  keyNamespace,
  mintShortId,
  parseCanonicalKey,
  parseShapeRef,
} from "../core/key.ts";
import { hasOwn, setOwnProp, threeWayMerge } from "../core/merge.ts";
import { migrateRecord, planMigration } from "../core/migration.ts";
import {
  type LinkDirection,
  type LinkGraph,
  type Query,
  type SearchHit,
  resolveRef,
  searchRecords,
  traverseLinks,
} from "../core/query.ts";
import {
  type ArtifactRecord,
  appendSection,
  recordTitle,
  refreshWikiLinkLabels,
  setSection,
} from "../core/record.ts";
import { isValidDigest, mimeAllowed } from "../core/sha256.ts";
import {
  type CheckReport,
  type ValidationIssue,
  checkGraph,
  validateRecord,
} from "../core/validate.ts";
import {
  type ArtifactStore,
  StoreError,
  isBlobInventory,
  isQueryBackend,
  newlyIntroducedOrTargetViolations,
  recordsLogicallyEqual,
} from "./types.ts";

export interface ArtifactPatch {
  set_fields?: Record<string, unknown>;
  unset_fields?: string[];
  set_sections?: Array<[string, string]>;
  append_sections?: Array<[string, string]>;
  set_body?: string | null;
}

export interface WritePreview {
  record: ArtifactRecord;
  dry_run: boolean;
  rev: string | null;
  refreshed_links: number;
}

export interface SemanticMigrationNote {
  key: string;
  id: string;
  from: number;
  to: number;
  notes: string[];
}

export interface MigrateSummary {
  migrated: string[];
  semantic_pending: SemanticMigrationNote[];
  dry_run: boolean;
}

export interface ExportBundle {
  version: number;
  definitions: ArtifactDefinition[];
  records: ArtifactRecord[];
}

export interface SyncOptions {
  namespace?: string | null;
  delete_missing?: boolean;
  dry_run?: boolean;
}

export interface SyncReport {
  definitions_copied: number;
  records_created: number;
  records_updated: number;
  records_unchanged: number;
  records_deleted: number;
  blobs_copied: number;
  dry_run: boolean;
}

function collectBlobDigests(ty: ParsedFieldType, val: unknown, out: Set<string>): void {
  if (ty.kind === "blob" && typeof val === "string") {
    out.add(val);
  } else if (ty.kind === "list" && Array.isArray(val)) {
    for (const item of val) collectBlobDigests(ty.inner, item, out);
  }
}

function collectTypedBlobs(
  ty: ParsedFieldType,
  val: unknown,
  out: Array<[string, string[]]>,
): void {
  if (ty.kind === "blob" && typeof val === "string") {
    out.push([val, ty.mimes]);
  } else if (ty.kind === "list" && Array.isArray(val)) {
    for (const item of val) collectTypedBlobs(ty.inner, item, out);
  }
}

function slugify(s: string): string {
  let out = "";
  let prevDash = false;
  for (const c of s) {
    if (/[A-Za-z0-9]/.test(c)) {
      out += c.toLowerCase();
      prevDash = false;
    } else if (!prevDash && out.length > 0) {
      out += "-";
      prevDash = true;
    }
  }
  return out.replace(/-+$/, "");
}

function deriveLogicalPath(
  def: ArtifactDefinition,
  fields: Record<string, unknown>,
  id: string,
): string {
  const candidate = fields.slug ?? fields.title ?? fields.name;
  const rawSlug =
    typeof candidate === "string" && slugify(candidate).length > 0 ? slugify(candidate) : id;
  return def.path.replaceAll("{slug}", rawSlug).replaceAll("{id}", id);
}

function applyPatch(record: ArtifactRecord, patch: ArtifactPatch): void {
  if (patch.set_fields) {
    for (const [k, v] of Object.entries(patch.set_fields)) {
      setOwnProp(record.fields, k, structuredClone(v));
    }
  }
  if (patch.unset_fields) {
    for (const k of patch.unset_fields) {
      delete record.fields[k];
    }
  }
  if (patch.set_body !== undefined) {
    record.body = patch.set_body;
  }
  if (patch.set_sections) {
    for (const [sec, content] of patch.set_sections) {
      record.body = setSection(record.body, sec, content);
    }
  }
  if (patch.append_sections) {
    for (const [sec, addition] of patch.append_sections) {
      record.body = appendSection(record.body, sec, addition);
    }
  }
}

function titleMap(
  records: readonly ArtifactRecord[],
  extra?: ArtifactRecord | null,
): Map<string, string> {
  const map = new Map<string, string>();
  for (const r of records) {
    const t = recordTitle(r);
    if (t !== null) map.set(r.id, t);
  }
  if (extra) {
    const t = recordTitle(extra);
    if (t !== null) map.set(extra.id, t);
  }
  return map;
}

function refreshValueLinks(val: unknown, titles: ReadonlyMap<string, string>): { val: unknown; count: number } {
  if (typeof val === "string") {
    const res = refreshWikiLinkLabels(val, titles);
    return { val: res.text, count: res.count };
  }
  if (Array.isArray(val)) {
    let count = 0;
    const next = val.map((item) => {
      const r = refreshValueLinks(item, titles);
      count += r.count;
      return r.val;
    });
    return { val: next, count };
  }
  if (typeof val === "object" && val !== null) {
    let count = 0;
    const obj = val as Record<string, unknown>;
    const next: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(obj)) {
      const r = refreshValueLinks(v, titles);
      count += r.count;
      setOwnProp(next, k, r.val);
    }
    return { val: next, count };
  }
  return { val, count: 0 };
}

function refreshRecordLinks(record: ArtifactRecord, titles: ReadonlyMap<string, string>): number {
  let total = 0;
  for (const [k, v] of Object.entries(record.fields)) {
    const res = refreshValueLinks(v, titles);
    if (res.count > 0) {
      setOwnProp(record.fields, k, res.val);
      total += res.count;
    }
  }
  if (record.body) {
    const res = refreshWikiLinkLabels(record.body, titles);
    if (res.count > 0) {
      record.body = res.text;
      total += res.count;
    }
  }
  return total;
}

/** Shared core engine sitting above any `ArtifactStore` — runs the single write/merge/validate/FK pipeline. */
export class ArtifactEngine<S extends ArtifactStore = ArtifactStore> {
  readonly store: S;

  constructor(store: S) {
    this.store = store;
  }

  async loadRegistry(): Promise<DefinitionRegistry> {
    const reg = new DefinitionRegistry();
    for (const def of await this.store.listDefs()) {
      try {
        reg.register(def);
      } catch (e) {
        throw StoreError.invalid((e as Error).message);
      }
    }
    return reg;
  }

  async loadAll(namespace?: string | null): Promise<ArtifactRecord[]> {
    const metas = await this.store.listMeta(namespace);
    const records: ArtifactRecord[] = [];
    for (const m of metas) {
      const rec = await this.store.get(m.key);
      if (rec) records.push(rec);
    }
    records.sort((a, b) => (a.key < b.key ? -1 : a.key > b.key ? 1 : 0));
    return records;
  }

  async check(): Promise<CheckReport> {
    const reg = await this.loadRegistry();
    const records = await this.loadAll();
    const report = checkGraph(reg, records);
    for (const rec of records) {
      const blobIssues = await this.validateRecordBlobs(reg, rec);
      for (const issue of blobIssues) {
        if (issue.severity === "error") report.errors.push(issue);
        else report.warnings.push(issue);
      }
    }
    report.ok = report.errors.length === 0;
    return report;
  }

  async referencedBlobs(): Promise<Set<string>> {
    const reg = await this.loadRegistry();
    const records = await this.loadAll();
    const out = new Set<string>();
    for (const rec of records) {
      try {
        const def = reg.resolve(rec.shape);
        for (const [fname, fspec] of Object.entries(def.fields ?? {})) {
          const val = rec.fields[fname];
          if (val !== undefined) {
            try {
              collectBlobDigests(parsedFieldType(fspec), val, out);
            } catch {
              // ignore invalid definition
            }
          }
        }
      } catch {
        // ignore unknown definition
      }
    }
    return out;
  }

  private async validateRecordBlobs(
    reg: DefinitionRegistry,
    record: ArtifactRecord,
  ): Promise<ValidationIssue[]> {
    const issues: ValidationIssue[] = [];
    let def: ArtifactDefinition;
    try {
      def = reg.resolve(record.shape);
    } catch {
      return issues;
    }
    for (const [fname, fspec] of Object.entries(def.fields ?? {})) {
      const val = record.fields[fname];
      if (val === undefined) continue;
      let parsed: ParsedFieldType;
      try {
        parsed = parsedFieldType(fspec);
      } catch {
        continue;
      }
      const digests: Array<[string, string[]]> = [];
      collectTypedBlobs(parsed, val, digests);
      for (const [digest, allowedMimes] of digests) {
        try {
          const found = await this.store.getBlob(digest);
          if (!found) {
            issues.push({
              severity: "error",
              key: record.key,
              field: fname,
              code: "missing_blob",
              message: `referenced blob '${digest}' does not exist in blob store`,
            });
          } else if (!mimeAllowed(found.meta.mime, allowedMimes)) {
            issues.push({
              severity: "error",
              key: record.key,
              field: fname,
              code: "blob_mime_disallowed",
              message: `blob '${digest}' has mime '${found.meta.mime}', allowed: ${allowedMimes.join(", ")}`,
            });
          }
        } catch (e) {
          if (e instanceof StoreError && e.kind === "invalid") {
            // Invalid digest format is already reported by pure core `validateRecord`.
          } else {
            throw e;
          }
        }
      }
    }
    return issues;
  }

  async search(query: Query = {}): Promise<SearchHit[]> {
    if (isQueryBackend(this.store)) {
      return this.store.searchNative(query);
    }
    const reg = await this.loadRegistry();
    const records = await this.loadAll();
    return searchRecords(reg, records, query);
  }

  async links(
    reference: string,
    direction: LinkDirection,
    maxDepth: number,
  ): Promise<LinkGraph> {
    const target = await this.resolve(reference);
    if (isQueryBackend(this.store)) {
      return this.store.linksNative(target.id, direction, maxDepth);
    }
    const reg = await this.loadRegistry();
    const records = await this.loadAll();
    return traverseLinks(reg, records, target.id, direction, maxDepth);
  }

  async resolve(reference: string): Promise<ArtifactRecord> {
    const records = await this.loadAll();
    try {
      return resolveRef(records, reference);
    } catch (e) {
      throw StoreError.notFound((e as Error).message);
    }
  }

  async create(opts: {
    namespace: string;
    artifact_type: string;
    logical_path?: string | null;
    fields?: Record<string, unknown>;
    body?: string | null;
    id_seed?: string | null;
  }): Promise<WritePreview> {
    const reg = await this.loadRegistry();
    const def = reg.latest(opts.namespace, opts.artifact_type);
    if (!def) {
      throw StoreError.notFound(`${opts.namespace}/${opts.artifact_type}`);
    }
    const records = await this.loadAll();
    const existingIds = new Set(records.map((r) => r.id));

    let id: string;
    try {
      id = mintShortId(def.id_prefix, existingIds, opts.id_seed);
    } catch (e) {
      throw StoreError.invalid((e as Error).message);
    }

    const fields: Record<string, unknown> = structuredClone(opts.fields ?? {});
    for (const [fname, fspec] of Object.entries(def.fields ?? {})) {
      if (
        !hasOwn(fields, fname) &&
        fspec.default !== undefined &&
        fspec.default !== null
      ) {
        setOwnProp(fields, fname, structuredClone(fspec.default));
      }
    }

    const pathPart = opts.logical_path ?? deriveLogicalPath(def, fields, id);
    let key: string;
    try {
      key = parseCanonicalKey(`${def.namespace}/${pathPart}`);
    } catch (e) {
      throw StoreError.invalid((e as Error).message);
    }
    if (records.some((r) => r.key === key)) {
      throw StoreError.invalid(`artifact already exists at key '${key}'`);
    }

    const record: ArtifactRecord = {
      key,
      shape: formatShapeRef(definitionShapeRef(def)),
      id,
      fields,
      body: opts.body ?? null,
      rev: null,
    };

    const titles = titleMap(records, record);
    const refreshedLinks = refreshRecordLinks(record, titles);

    const schemaIssues = [
      ...validateRecord(reg, record),
      ...(await this.validateRecordBlobs(reg, record)),
    ];
    if (schemaIssues.length > 0) {
      throw StoreError.validation(schemaIssues);
    }
    const violations = newlyIntroducedOrTargetViolations(reg, records, [record], [], record.key);
    if (violations.length > 0) {
      throw StoreError.validation(violations);
    }

    const rev = await this.store.put(record, null);
    record.rev = rev;
    return {
      record,
      dry_run: false,
      rev,
      refreshed_links: refreshedLinks,
    };
  }

  async update(
    reference: string,
    patch: ArtifactPatch,
    opts?: {
      base_rev?: string | null;
      base_record?: ArtifactRecord | null;
      dry_run?: boolean;
    },
  ): Promise<WritePreview> {
    const reg = await this.loadRegistry();
    const records = await this.loadAll();
    let head: ArtifactRecord;
    try {
      head = resolveRef(records, reference);
    } catch (e) {
      throw StoreError.notFound((e as Error).message);
    }
    const headRev = head.rev ?? "";

    let candidate: ArtifactRecord;
    if (opts?.base_record) {
      const base = opts.base_record;
      if (base.key !== head.key || base.id !== head.id) {
        throw StoreError.invalid(
          `base_record ('${base.key}' / '${base.id}') does not match target ('${head.key}' / '${head.id}')`,
        );
      }
      const ours = structuredClone(base);
      applyPatch(ours, patch);
      let def: ArtifactDefinition | null = null;
      try {
        def = reg.resolve(head.shape);
      } catch {
        def = null;
      }
      const merged = threeWayMerge(base, ours, head, def);
      if (merged.conflicts.length > 0) {
        throw StoreError.mergeConflict(merged.conflicts);
      }
      candidate = merged.record;
    } else {
      if (opts?.base_rev != null && opts.base_rev !== headRev) {
        throw StoreError.conflict(head.key, opts.base_rev, headRev);
      }
      candidate = structuredClone(head);
      applyPatch(candidate, patch);
    }

    const titles = titleMap(records, candidate);
    const refreshedLinks = refreshRecordLinks(candidate, titles);

    const schemaIssues = [
      ...validateRecord(reg, candidate),
      ...(await this.validateRecordBlobs(reg, candidate)),
    ];
    if (schemaIssues.length > 0) {
      throw StoreError.validation(schemaIssues);
    }
    const violations = newlyIntroducedOrTargetViolations(
      reg,
      records,
      [candidate],
      [],
      candidate.key,
    );
    if (violations.length > 0) {
      throw StoreError.validation(violations);
    }

    if (opts?.dry_run) {
      return {
        record: candidate,
        dry_run: true,
        rev: null,
        refreshed_links: refreshedLinks,
      };
    }

    const rev = await this.store.put(candidate, headRev);
    candidate.rev = rev;
    return {
      record: candidate,
      dry_run: false,
      rev,
      refreshed_links: refreshedLinks,
    };
  }

  async remove(reference: string, force = false): Promise<string> {
    const reg = await this.loadRegistry();
    const records = await this.loadAll();
    let target: ArtifactRecord;
    try {
      target = resolveRef(records, reference);
    } catch (e) {
      throw StoreError.notFound((e as Error).message);
    }

    if (!force) {
      const violations = newlyIntroducedOrTargetViolations(reg, records, [], [target.key], null);
      const blocking = violations.filter((v) => v.code === "dangling_ref");
      if (blocking.length > 0) {
        throw StoreError.validation(blocking);
      }
    }

    await this.store.delete(target.key, target.rev ?? null);
    return target.key;
  }

  async migrate(filter?: string | null, dryRun = false): Promise<MigrateSummary> {
    const reg = await this.loadRegistry();
    const records = await this.loadAll();
    const migrated: string[] = [];
    const semanticPending: SemanticMigrationNote[] = [];

    for (const rec of records) {
      if (filter) {
        let parsedShape;
        try {
          parsedShape = parseShapeRef(rec.shape);
        } catch (e) {
          throw StoreError.invalid((e as Error).message);
        }
        const matches =
          rec.id === filter ||
          rec.key === filter ||
          parsedShape.name === filter ||
          `${keyNamespace(rec.key)}/${parsedShape.name}` === filter;
        if (!matches) continue;
      }

      let plan;
      try {
        plan = planMigration(reg, rec);
      } catch (e) {
        throw StoreError.invalid((e as Error).message);
      }

      if (plan.kind === "up_to_date") continue;
      if (plan.kind === "semantic") {
        semanticPending.push({
          key: rec.key,
          id: rec.id,
          from: plan.from_version,
          to: plan.latest_version,
          notes: plan.notes,
        });
        continue;
      }

      const current = dryRun ? rec : await this.store.get(rec.key);
      if (!current) continue;
      let upgraded;
      try {
        upgraded = migrateRecord(reg, current, false);
      } catch (e) {
        throw StoreError.invalid((e as Error).message);
      }
      const issues = [
        ...validateRecord(reg, upgraded.record),
        ...(await this.validateRecordBlobs(reg, upgraded.record)),
      ];
      if (issues.length > 0) {
        throw StoreError.validation(issues);
      }
      if (!dryRun) {
        await this.store.put(upgraded.record, current.rev ?? null);
      }
      migrated.push(rec.key);
    }

    return {
      migrated,
      semantic_pending: semanticPending,
      dry_run: dryRun,
    };
  }

  async fixLabels(dryRun = false): Promise<number> {
    const records = await this.loadAll();
    const titles = titleMap(records);
    let total = 0;
    for (const rec of records) {
      if (dryRun) {
        const clone = structuredClone(rec);
        total += refreshRecordLinks(clone, titles);
      } else {
        const fresh = await this.store.get(rec.key);
        if (!fresh) continue;
        const expectedRev = fresh.rev ?? null;
        const count = refreshRecordLinks(fresh, titles);
        if (count > 0) {
          total += count;
          await this.store.put(fresh, expectedRev);
        }
      }
    }
    return total;
  }

  async exportBundle(namespace?: string | null): Promise<ExportBundle> {
    const definitions = (await this.store.listDefs()).filter(
      (d) => !namespace || d.namespace === namespace,
    );
    const records = (await this.loadAll(namespace)).filter(
      (r) => !namespace || keyNamespace(r.key) === namespace,
    );
    return { version: 1, definitions, records };
  }

  async importBundle(
    bundle: ExportBundle,
    dryRun = false,
  ): Promise<{ definitions_imported: number; records_imported: number }> {
    if (bundle.version !== 1) {
      throw StoreError.invalid(`unsupported export bundle version ${bundle.version} (expected 1)`);
    }
    let defsImported = 0;
    for (const def of bundle.definitions) {
      try {
        validateDefinition(def);
      } catch (e) {
        throw StoreError.invalid((e as Error).message);
      }
      if ((await this.store.getDef(def.namespace, def.name, def.version)) === null) {
        if (!dryRun) await this.store.putDef(def);
        defsImported += 1;
      }
    }
    let recsImported = 0;
    for (const rec of bundle.records) {
      if (!dryRun) await this.store.put(rec, null);
      recsImported += 1;
    }
    return { definitions_imported: defsImported, records_imported: recsImported };
  }
}

/** One-way declarative sync between any two `ArtifactStore` implementations. */
export async function syncStores(
  source: ArtifactStore,
  target: ArtifactStore,
  opts: SyncOptions = {},
): Promise<SyncReport> {
  const dryRun = Boolean(opts.dry_run);
  const ns = opts.namespace ?? null;
  let definitionsCopied = 0;
  let recordsCreated = 0;
  let recordsUpdated = 0;
  let recordsUnchanged = 0;
  let recordsDeleted = 0;
  let blobsCopied = 0;

  const srcDefs = await source.listDefs();
  for (const def of srcDefs) {
    if (ns && def.namespace !== ns) continue;
    if ((await target.getDef(def.namespace, def.name, def.version)) === null) {
      if (!dryRun) await target.putDef(def);
      definitionsCopied += 1;
    }
  }

  const srcMetas = await source.listMeta(ns);
  const srcKeys = new Set<string>(srcMetas.map((m) => m.key));
  const referencedBlobs = new Set<string>();
  const srcReg = new DefinitionRegistry();
  for (const d of srcDefs) srcReg.register(d);

  // Run deletions before puts so renamed records keeping the same short ID don't hit duplicate-id errors.
  if (opts.delete_missing) {
    const dstMetas = await target.listMeta(ns);
    for (const dm of dstMetas) {
      if (!srcKeys.has(dm.key)) {
        if (!dryRun) await target.delete(dm.key, dm.rev);
        recordsDeleted += 1;
      }
    }
  }

  for (const meta of srcMetas) {
    const srcRec = await source.get(meta.key);
    if (!srcRec) continue;

    try {
      const def = srcReg.resolve(srcRec.shape);
      for (const [fname, fspec] of Object.entries(def.fields ?? {})) {
        const val = hasOwn(srcRec.fields, fname) ? srcRec.fields[fname] : undefined;
        if (val !== undefined) {
          try {
            collectBlobDigests(parsedFieldType(fspec), val, referencedBlobs);
          } catch {
            // ignore
          }
        }
      }
    } catch {
      // ignore
    }

    const dstRec = await target.get(meta.key);
    if (!dstRec) {
      if (!dryRun) await target.put(srcRec, null);
      recordsCreated += 1;
    } else if (recordsLogicallyEqual(srcRec, dstRec)) {
      recordsUnchanged += 1;
    } else {
      if (!dryRun) await target.put(srcRec, dstRec.rev ?? null);
      recordsUpdated += 1;
    }
  }

  // Copy referenced blobs (and any unreferenced inventory blobs when syncing full store).
  if (!ns && isBlobInventory(source)) {
    for (const bm of await source.listBlobs()) {
      referencedBlobs.add(bm.digest);
    }
  }
  for (const digest of referencedBlobs) {
    if (!isValidDigest(digest)) continue;
    const existing = await target.getBlob(digest);
    if (!existing) {
      const found = await source.getBlob(digest);
      if (found) {
        if (!dryRun) await target.putBlob(found.bytes, found.meta.mime);
        blobsCopied += 1;
      }
    }
  }

  return {
    definitions_copied: definitionsCopied,
    records_created: recordsCreated,
    records_updated: recordsUpdated,
    records_unchanged: recordsUnchanged,
    records_deleted: recordsDeleted,
    blobs_copied: blobsCopied,
    dry_run: dryRun,
  };
}
