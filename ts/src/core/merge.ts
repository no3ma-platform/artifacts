import type { ArtifactDefinition, DefinitionRegistry } from "./definition.ts";
import { type ArtifactRecord, parseSections, renderSections } from "./record.ts";
import { type ValidationIssue, checkGraph } from "./validate.ts";

export interface MergeConflict {
  path: string;
  message: string;
}

export interface MergeOutcome {
  record: ArtifactRecord;
  conflicts: MergeConflict[];
}

export function deepEqual(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (typeof a !== typeof b || a === null || b === null) return false;
  if (Array.isArray(a) || Array.isArray(b)) {
    if (!Array.isArray(a) || !Array.isArray(b) || a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) {
      if (!deepEqual(a[i], b[i])) return false;
    }
    return true;
  }
  if (typeof a === "object" && typeof b === "object") {
    const ao = a as Record<string, unknown>;
    const bo = b as Record<string, unknown>;
    const ak = Object.keys(ao);
    const bk = Object.keys(bo);
    if (ak.length !== bk.length) return false;
    for (const k of ak) {
      if (!Object.prototype.hasOwnProperty.call(bo, k)) return false;
      if (!deepEqual(ao[k], bo[k])) return false;
    }
    return true;
  }
  return false;
}

export function hasOwn(obj: object, key: string): boolean {
  return Object.prototype.hasOwnProperty.call(obj, key);
}

/** Prototype-safe own-property assignment (handles `"__proto__"` cleanly without mutating prototypes). */
export function setOwnProp(obj: Record<string, unknown>, key: string, value: unknown): void {
  Object.defineProperty(obj, key, {
    value,
    enumerable: true,
    writable: true,
    configurable: true,
  });
}

export function canonicalizeValue(v: unknown): unknown {
  if (Array.isArray(v)) {
    return v.map(canonicalizeValue);
  }
  if (typeof v === "object" && v !== null) {
    const obj = v as Record<string, unknown>;
    const out: Record<string, unknown> = {};
    for (const k of Object.keys(obj).sort()) {
      const val = obj[k];
      if (val !== undefined) {
        setOwnProp(out, k, canonicalizeValue(val));
      }
    }
    return out;
  }
  return v;
}

/**
 * Serializes a JSON value with object keys sorted in strict lexicographical order
 * (matching Rust `BTreeMap` / `serde_json::to_vec` even for numeric string keys like `"2"` vs `"10"`).
 */
export function canonicalJsonStringify(v: unknown): string {
  if (v === null || v === undefined) return "null";
  if (Array.isArray(v)) {
    return `[${v.map((item) => canonicalJsonStringify(item)).join(",")}]`;
  }
  if (typeof v === "object") {
    const obj = v as Record<string, unknown>;
    const keys = Object.keys(obj)
      .filter((k) => obj[k] !== undefined)
      .sort();
    return `{${keys.map((k) => `${JSON.stringify(k)}:${canonicalJsonStringify(obj[k])}`).join(",")}}`;
  }
  return JSON.stringify(v);
}

function extractAppendSuffix(base: string, side: string): string | null {
  const b = base.trim();
  const s = side.trim();
  if (b.length === 0) return s;
  if (!s.startsWith(b)) return null;
  const rest = s.slice(b.length);
  if (rest.length === 0 || rest.startsWith("\n")) {
    return rest.trim();
  }
  return null;
}

function tryMergeAppendSection(base: string, ours: string, theirs: string): string | null {
  const ourSuffix = extractAppendSuffix(base, ours);
  const theirSuffix = extractAppendSuffix(base, theirs);
  if (ourSuffix === null || theirSuffix === null) return null;
  const parts: string[] = [];
  if (base.trim().length > 0) parts.push(base.trim());
  if (ourSuffix.length > 0) parts.push(ourSuffix);
  if (theirSuffix.length > 0 && theirSuffix !== ourSuffix) parts.push(theirSuffix);
  return parts.join("\n");
}

function mergeBody(
  base: string | null | undefined,
  ours: string | null | undefined,
  theirs: string | null | undefined,
  def: ArtifactDefinition | null | undefined,
  conflicts: MergeConflict[],
): string | null {
  const bNorm = base ?? null;
  const oNorm = ours ?? null;
  const tNorm = theirs ?? null;
  if (oNorm === tNorm) return oNorm;
  if (oNorm === bNorm) return tNorm;
  if (tNorm === bNorm) return oNorm;

  const bParsed = parseSections(bNorm ?? "");
  const oParsed = parseSections(oNorm ?? "");
  const tParsed = parseSections(tNorm ?? "");

  let mergedPre: string;
  if (oParsed.preamble === tParsed.preamble || tParsed.preamble === bParsed.preamble) {
    mergedPre = oParsed.preamble;
  } else if (oParsed.preamble === bParsed.preamble) {
    mergedPre = tParsed.preamble;
  } else {
    conflicts.push({
      path: "body.preamble",
      message: "concurrent edits to Markdown preamble",
    });
    mergedPre = oParsed.preamble;
  }

  const order: string[] = [];
  for (const [name] of [...bParsed.sections, ...oParsed.sections, ...tParsed.sections]) {
    const lower = name.toLowerCase();
    if (!order.some((n) => n.toLowerCase() === lower)) {
      order.push(name);
    }
  }

  const findSec = (secs: ReadonlyArray<readonly [string, string]>, name: string): string => {
    const lower = name.toLowerCase();
    const hit = secs.find(([h]) => h.toLowerCase() === lower);
    return hit ? hit[1] : "";
  };

  const mergedSecs: Array<[string, string]> = [];
  for (const name of order) {
    const b = findSec(bParsed.sections, name);
    const o = findSec(oParsed.sections, name);
    const t = findSec(tParsed.sections, name);
    const isAppend =
      def?.body?.sections.find((s) => s.name.toLowerCase() === name.toLowerCase())?.mode ===
      "append";

    let content: string;
    if (o === t || t === b) {
      content = o;
    } else if (o === b) {
      content = t;
    } else if (isAppend) {
      const merged = tryMergeAppendSection(b, o, t);
      if (merged !== null) {
        content = merged;
      } else {
        conflicts.push({
          path: `body.${name}`,
          message: `concurrent conflicting edits on append section '## ${name}'`,
        });
        content = o;
      }
    } else {
      conflicts.push({
        path: `body.${name}`,
        message: `concurrent conflicting edits on section '## ${name}'`,
      });
      content = o;
    }
    if (content.length > 0) {
      mergedSecs.push([name, content]);
    }
  }

  const rendered = renderSections(mergedPre, mergedSecs);
  return rendered.length === 0 ? null : rendered;
}

/**
 * Disjoint field-level & Markdown section-level 3-way merge.
 * Sections declared `mode: append` merge both sides' additions cleanly without conflicting.
 */
export function threeWayMerge(
  base: ArtifactRecord,
  ours: ArtifactRecord,
  theirs: ArtifactRecord,
  def?: ArtifactDefinition | null,
): MergeOutcome {
  const conflicts: MergeConflict[] = [];
  const mergedFields: Record<string, unknown> = {};

  const allKeys = new Set<string>([
    ...Object.keys(base.fields),
    ...Object.keys(ours.fields),
    ...Object.keys(theirs.fields),
  ]);

  for (const k of [...allKeys].sort()) {
    const hasB = Object.prototype.hasOwnProperty.call(base.fields, k);
    const hasO = Object.prototype.hasOwnProperty.call(ours.fields, k);
    const hasT = Object.prototype.hasOwnProperty.call(theirs.fields, k);
    const b = hasB ? base.fields[k] : undefined;
    const o = hasO ? ours.fields[k] : undefined;
    const t = hasT ? theirs.fields[k] : undefined;

    let chosenPresent: boolean;
    let chosenVal: unknown;
    if (hasO === hasT && deepEqual(o, t)) {
      chosenPresent = hasO;
      chosenVal = o;
    } else if (hasO === hasB && deepEqual(o, b)) {
      chosenPresent = hasT;
      chosenVal = t;
    } else if (hasT === hasB && deepEqual(t, b)) {
      chosenPresent = hasO;
      chosenVal = o;
    } else {
      conflicts.push({
        path: k,
        message: `concurrent conflicting edits on field '${k}'`,
      });
      chosenPresent = hasO;
      chosenVal = o;
    }
    if (chosenPresent && chosenVal !== undefined) {
      setOwnProp(mergedFields, k, structuredClone(chosenVal));
    }
  }

  const mergedBody = mergeBody(base.body, ours.body, theirs.body, def, conflicts);

  let shape: string;
  if (ours.shape === theirs.shape || theirs.shape === base.shape) {
    shape = ours.shape;
  } else if (ours.shape === base.shape) {
    shape = theirs.shape;
  } else {
    conflicts.push({
      path: "shape",
      message: `concurrent shape changes: '${ours.shape}' vs '${theirs.shape}'`,
    });
    shape = ours.shape;
  }

  const record: ArtifactRecord = {
    ...structuredClone(ours),
    shape,
    fields: mergedFields,
    body: mergedBody,
  };
  return { record, conflicts };
}

/**
 * Dolt-inspired post-merge FK/constraint preview: checks whether applying `upserts` and
 * `deletedKeys` to `currentRecords` introduces any broken FKs, wrong-kind refs, or schema errors.
 */
export function previewPostMergeViolations(
  registry: DefinitionRegistry,
  currentRecords: readonly ArtifactRecord[],
  upserts: readonly ArtifactRecord[],
  deletedKeys: readonly string[],
): ValidationIssue[] {
  const deleted = new Set(deletedKeys);
  const upsertKeys = new Set(upserts.map((r) => r.key));
  const nextState = [
    ...currentRecords.filter((r) => !deleted.has(r.key) && !upsertKeys.has(r.key)),
    ...upserts,
  ];
  return checkGraph(registry, nextState).errors;
}
