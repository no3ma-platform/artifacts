import {
  type ArtifactDefinition,
  type DefinitionRegistry,
  type ParsedFieldType,
  definitionShapeRef,
  parsedFieldType,
} from "./definition.ts";
import { formatShapeRef, parseShortId, shortIdPrefix } from "./key.ts";
import { type MigrationKind, planMigration } from "./migration.ts";
import {
  type ArtifactRecord,
  extractWikiLinks,
  parseSections,
  recordTitle,
} from "./record.ts";
import { isValidDigest } from "./sha256.ts";

export type Severity = "error" | "warning";

export interface ValidationIssue {
  key: string;
  code: string;
  field?: string;
  severity: Severity;
  message: string;
}

export interface BehindAdvisory {
  key: string;
  id: string;
  shape: string;
  latest_version: number;
  kind: MigrationKind;
  notes: string[];
}

export interface CheckReport {
  ok: boolean;
  errors: ValidationIssue[];
  warnings: ValidationIssue[];
  behind: BehindAdvisory[];
}

export interface ExtractedRef {
  target_id: string;
  allowed_prefixes: string[] | null;
  label: string | null;
  location: string;
}

function err(key: string, code: string, field: string | undefined, message: string): ValidationIssue {
  const issue: ValidationIssue = { key, code, severity: "error", message };
  if (field !== undefined) issue.field = field;
  return issue;
}

function isIsoDate(s: string): boolean {
  if (!/^\d{4}-\d{2}-\d{2}$/.test(s)) return false;
  const year = Number(s.slice(0, 4));
  const month = Number(s.slice(5, 7));
  const day = Number(s.slice(8, 10));
  const isLeap = (year % 4 === 0 && year % 100 !== 0) || year % 400 === 0;
  let maxDay: number;
  switch (month) {
    case 1:
    case 3:
    case 5:
    case 7:
    case 8:
    case 10:
    case 12:
      maxDay = 31;
      break;
    case 4:
    case 6:
    case 9:
    case 11:
      maxDay = 30;
      break;
    case 2:
      maxDay = isLeap ? 29 : 28;
      break;
    default:
      return false;
  }
  return day >= 1 && day <= maxDay;
}

function tryParseShortId(val: unknown): string | null {
  if (typeof val !== "string") return null;
  try {
    return parseShortId(val);
  } catch {
    return null;
  }
}

function validateValue(
  key: string,
  fname: string,
  val: unknown,
  ft: ParsedFieldType,
  issues: ValidationIssue[],
): void {
  switch (ft.kind) {
    case "string":
      if (typeof val !== "string") {
        issues.push(err(key, "type_mismatch", fname, `'${fname}' must be a string`));
      }
      break;
    case "bool":
      if (typeof val !== "boolean") {
        issues.push(err(key, "type_mismatch", fname, `'${fname}' must be a bool`));
      }
      break;
    case "int":
      if (typeof val !== "number" || !Number.isInteger(val)) {
        issues.push(err(key, "type_mismatch", fname, `'${fname}' must be an integer`));
      }
      break;
    case "float":
      if (typeof val !== "number" || !Number.isFinite(val)) {
        issues.push(err(key, "type_mismatch", fname, `'${fname}' must be a number`));
      }
      break;
    case "date":
      if (typeof val !== "string" || !isIsoDate(val)) {
        issues.push(err(key, "invalid_date", fname, `'${fname}' must be an ISO date YYYY-MM-DD`));
      }
      break;
    case "enum":
      if (typeof val !== "string" || !ft.values.includes(val)) {
        issues.push(
          err(key, "invalid_enum", fname, `'${fname}' must be one of [${ft.values.join(", ")}]`),
        );
      }
      break;
    case "ref": {
      const sid = tryParseShortId(val);
      if (sid !== null) {
        const prefix = shortIdPrefix(sid);
        if (!ft.prefixes.includes(prefix)) {
          issues.push(
            err(
              key,
              "wrong_ref_kind",
              fname,
              `'${fname}' ref '${sid}' has prefix '${prefix}', expected one of [${ft.prefixes.join(", ")}]`,
            ),
          );
        }
      } else {
        issues.push(
          err(
            key,
            "invalid_ref",
            fname,
            `'${fname}' must be a valid short-id ref (${ft.prefixes.join("|")})`,
          ),
        );
      }
      break;
    }
    case "blob":
      if (typeof val !== "string" || !isValidDigest(val)) {
        issues.push(
          err(key, "invalid_blob_digest", fname, `'${fname}' must be a sha256:<64-hex> blob digest`),
        );
      }
      break;
    case "list":
      if (!Array.isArray(val)) {
        issues.push(err(key, "type_mismatch", fname, `'${fname}' must be a list`));
      } else {
        for (let idx = 0; idx < val.length; idx++) {
          validateValue(key, `${fname}[${idx}]`, val[idx], ft.inner, issues);
        }
      }
      break;
    case "object":
      if (typeof val !== "object" || val === null || Array.isArray(val)) {
        issues.push(err(key, "type_mismatch", fname, `'${fname}' must be an object`));
      }
      break;
    case "any":
      break;
  }
}

/** Validates a single record honestly against its own declared `shape@ver`. */
export function validateRecord(
  registry: DefinitionRegistry,
  record: ArtifactRecord,
): ValidationIssue[] {
  const issues: ValidationIssue[] = [];
  const key = record.key;

  let def: ArtifactDefinition;
  try {
    def = registry.resolve(record.shape);
  } catch (e) {
    issues.push(err(key, "unknown_shape", "shape", (e as Error).message));
    return issues;
  }

  const shapeStr = formatShapeRef(definitionShapeRef(def));
  let validId = true;
  try {
    parseShortId(record.id);
  } catch {
    validId = false;
  }
  const idPrefix = shortIdPrefix(record.id);
  if (!validId || idPrefix !== def.id_prefix) {
    issues.push(
      err(
        key,
        "id_prefix_mismatch",
        "id",
        `id '${record.id}' does not match definition prefix '${def.id_prefix}'`,
      ),
    );
  }

  const defFields = def.fields ?? {};
  for (const fname of Object.keys(defFields).sort()) {
    const fspec = defFields[fname]!;
    const hasField = Object.prototype.hasOwnProperty.call(record.fields, fname);
    const val = hasField ? record.fields[fname] : undefined;
    if (val === undefined || val === null) {
      if (fspec.required && (fspec.default === undefined || fspec.default === null)) {
        issues.push(
          err(key, "missing_required_field", fname, `missing required field '${fname}' for ${shapeStr}`),
        );
      }
    } else {
      try {
        const ft = parsedFieldType(fspec);
        validateValue(key, fname, val, ft, issues);
      } catch (e) {
        issues.push(err(key, "invalid_definition", fname, (e as Error).message));
      }
    }
  }

  for (const fname of Object.keys(record.fields)) {
    if (!Object.prototype.hasOwnProperty.call(defFields, fname)) {
      issues.push(err(key, "unknown_field", fname, `unknown field '${fname}' for ${shapeStr}`));
    }
  }

  if (def.body != null) {
    const sections = record.body ? parseSections(record.body).sections : [];
    for (const sec of def.body.sections ?? []) {
      const target = sec.name.toLowerCase();
      const found = sections.find(([h]) => h.toLowerCase() === target);
      if (sec.required && (!found || found[1].trim().length === 0)) {
        issues.push(
          err(
            key,
            "missing_required_section",
            `body.${sec.name}`,
            `missing required body section '## ${sec.name}'`,
          ),
        );
      }
    }
  }

  return issues;
}

function collectFieldRefs(
  fname: string,
  val: unknown,
  ft: ParsedFieldType,
  out: ExtractedRef[],
): void {
  if (ft.kind === "ref") {
    const sid = tryParseShortId(val);
    if (sid !== null) {
      out.push({
        target_id: sid,
        allowed_prefixes: [...ft.prefixes],
        label: null,
        location: fname,
      });
    }
  } else if (ft.kind === "list" && Array.isArray(val)) {
    for (let i = 0; i < val.length; i++) {
      collectFieldRefs(`${fname}[${i}]`, val[i], ft.inner, out);
    }
  }
}

function collectInlineRefs(location: string, val: unknown, out: ExtractedRef[]): void {
  if (typeof val === "string") {
    for (const wl of extractWikiLinks(val)) {
      out.push({
        target_id: wl.id,
        allowed_prefixes: null,
        label: wl.label,
        location,
      });
    }
  } else if (Array.isArray(val)) {
    for (let i = 0; i < val.length; i++) {
      collectInlineRefs(`${location}[${i}]`, val[i], out);
    }
  } else if (typeof val === "object" && val !== null) {
    for (const [k, v] of Object.entries(val as Record<string, unknown>)) {
      collectInlineRefs(`${location}.${k}`, v, out);
    }
  }
}

/** Extracts all typed `ref(...)` field references AND inline `[[id|title]]` wiki-links. */
export function extractRefs(def: ArtifactDefinition, record: ArtifactRecord): ExtractedRef[] {
  const refs: ExtractedRef[] = [];
  const defFields = def.fields ?? {};
  for (const [fname, val] of Object.entries(record.fields)) {
    const fspec = Object.prototype.hasOwnProperty.call(defFields, fname)
      ? defFields[fname]
      : undefined;
    if (fspec) {
      try {
        collectFieldRefs(fname, val, parsedFieldType(fspec), refs);
      } catch {
        // Invalid definition reported elsewhere.
      }
    }
    collectInlineRefs(fname, val, refs);
  }
  if (record.body) {
    for (const wl of extractWikiLinks(record.body)) {
      refs.push({
        target_id: wl.id,
        allowed_prefixes: null,
        label: wl.label,
        location: "body",
      });
    }
  }
  return refs;
}

/**
 * Validates an entire store graph: per-record version-honest schema validation, duplicate IDs/keys,
 * dangling FKs, stale wiki-link labels, and non-blocking `behind` advisories.
 */
export function checkGraph(
  registry: DefinitionRegistry,
  records: readonly ArtifactRecord[],
): CheckReport {
  const errors: ValidationIssue[] = [];
  const warnings: ValidationIssue[] = [];
  const behind: BehindAdvisory[] = [];

  const idIndex = new Map<string, ArtifactRecord>();
  const keyIndex = new Map<string, ArtifactRecord>();
  for (const rec of records) {
    const prevId = idIndex.get(rec.id);
    if (prevId) {
      errors.push(
        err(rec.key, "duplicate_id", "id", `duplicate id '${rec.id}' also used by '${prevId.key}'`),
      );
    }
    idIndex.set(rec.id, rec);

    const prevKey = keyIndex.get(rec.key);
    if (prevKey) {
      errors.push(
        err(
          rec.key,
          "duplicate_key",
          "key",
          `duplicate key '${rec.key}' also used by '${prevKey.id}'`,
        ),
      );
    }
    keyIndex.set(rec.key, rec);
  }

  for (const rec of records) {
    errors.push(...validateRecord(registry, rec));

    let def: ArtifactDefinition | null = null;
    try {
      def = registry.resolve(rec.shape);
    } catch {
      def = null;
    }
    if (!def) continue;

    for (const r of extractRefs(def, rec)) {
      const target = idIndex.get(r.target_id);
      if (!target) {
        errors.push(
          err(
            rec.key,
            "dangling_ref",
            r.location,
            `reference '${r.target_id}' does not match any artifact`,
          ),
        );
      } else {
        const actualTitle = recordTitle(target);
        if (r.label !== null && actualTitle !== null && r.label !== actualTitle) {
          warnings.push({
            key: rec.key,
            code: "stale_link_label",
            field: r.location,
            severity: "warning",
            message: `link '[[${r.target_id}|${r.label}]]' is stale; current title is '${actualTitle}'`,
          });
        }
      }
    }

    try {
      const plan = planMigration(registry, rec);
      if (plan.kind !== "up_to_date") {
        behind.push({
          key: rec.key,
          id: rec.id,
          shape: rec.shape,
          latest_version: plan.latest_version,
          kind: plan.kind,
          notes: plan.notes,
        });
      }
    } catch {
      // Broken chain already visible when migrating.
    }
  }

  return {
    ok: errors.length === 0,
    errors,
    warnings,
    behind,
  };
}
