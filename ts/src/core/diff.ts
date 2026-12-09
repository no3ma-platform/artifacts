import { type ArtifactDefinition, definitionShapeRef } from "./definition.ts";
import { formatShapeRef } from "./key.ts";
import { deepEqual } from "./merge.ts";
import { type ArtifactRecord, parseSections } from "./record.ts";

export interface FieldChange {
  field: string;
  before: unknown | null;
  after: unknown | null;
}

export interface SectionChange {
  section: string;
  before: string | null;
  after: string | null;
}

export interface RecordDiff {
  key: string;
  shape_change: [string, string] | null;
  preamble_change?: [string, string];
  fields: FieldChange[];
  sections: SectionChange[];
}

export interface DefinitionDiff {
  from: string;
  to: string;
  added_fields: string[];
  removed_fields: string[];
  changed_fields: string[];
  added_sections: string[];
  removed_sections: string[];
  migration_notes: string | null;
}

export function isRecordDiffEmpty(diff: RecordDiff): boolean {
  return (
    diff.shape_change === null &&
    diff.preamble_change === undefined &&
    diff.fields.length === 0 &&
    diff.sections.length === 0
  );
}

export function diffRecords(before: ArtifactRecord, after: ArtifactRecord): RecordDiff {
  const shape_change: [string, string] | null =
    before.shape !== after.shape ? [before.shape, after.shape] : null;

  const allFields = new Set<string>([
    ...Object.keys(before.fields),
    ...Object.keys(after.fields),
  ]);
  const fields: FieldChange[] = [];
  for (const k of [...allFields].sort()) {
    const hasB = Object.prototype.hasOwnProperty.call(before.fields, k);
    const hasA = Object.prototype.hasOwnProperty.call(after.fields, k);
    const b = hasB ? before.fields[k] : undefined;
    const a = hasA ? after.fields[k] : undefined;
    if (hasB !== hasA || !deepEqual(b, a)) {
      fields.push({
        field: k,
        before: hasB && b !== undefined ? structuredClone(b) : null,
        after: hasA && a !== undefined ? structuredClone(a) : null,
      });
    }
  }

  const bParsed = parseSections(before.body ?? "");
  const aParsed = parseSections(after.body ?? "");
  const preamble_change: [string, string] | undefined =
    bParsed.preamble !== aParsed.preamble ? [bParsed.preamble, aParsed.preamble] : undefined;

  const secNames = new Set<string>([
    ...bParsed.sections.map(([n]) => n),
    ...aParsed.sections.map(([n]) => n),
  ]);
  const sections: SectionChange[] = [];
  for (const name of [...secNames].sort()) {
    const bHit = bParsed.sections.find(([h]) => h === name);
    const aHit = aParsed.sections.find(([h]) => h === name);
    const b = bHit ? bHit[1] : null;
    const a = aHit ? aHit[1] : null;
    if (b !== a) {
      sections.push({ section: name, before: b, after: a });
    }
  }

  const out: RecordDiff = {
    key: after.key,
    shape_change,
    fields,
    sections,
  };
  if (preamble_change !== undefined) {
    out.preamble_change = preamble_change;
  }
  return out;
}

function normalizeFieldSpec(spec: {
  type: string;
  required?: boolean;
  default?: unknown;
  values?: string[];
  description?: string | null;
}) {
  return {
    type: spec.type,
    required: Boolean(spec.required),
    default: spec.default ?? null,
    values: spec.values ?? [],
    description: spec.description ?? null,
  };
}

export function diffDefinitions(
  before: ArtifactDefinition,
  after: ArtifactDefinition,
): DefinitionDiff {
  const added_fields: string[] = [];
  const removed_fields: string[] = [];
  const changed_fields: string[] = [];

  const bFields = before.fields ?? {};
  const aFields = after.fields ?? {};
  for (const k of Object.keys(aFields).sort()) {
    if (!Object.prototype.hasOwnProperty.call(bFields, k)) {
      added_fields.push(k);
    } else if (!deepEqual(normalizeFieldSpec(bFields[k]!), normalizeFieldSpec(aFields[k]!))) {
      changed_fields.push(k);
    }
  }
  for (const k of Object.keys(bFields).sort()) {
    if (!Object.prototype.hasOwnProperty.call(aFields, k)) {
      removed_fields.push(k);
    }
  }

  const bSecs = new Set((before.body?.sections ?? []).map((s) => s.name));
  const aSecs = new Set((after.body?.sections ?? []).map((s) => s.name));
  const added_sections = [...aSecs].filter((s) => !bSecs.has(s)).sort();
  const removed_sections = [...bSecs].filter((s) => !aSecs.has(s)).sort();

  return {
    from: formatShapeRef(definitionShapeRef(before)),
    to: formatShapeRef(definitionShapeRef(after)),
    added_fields,
    removed_fields,
    changed_fields,
    added_sections,
    removed_sections,
    migration_notes: after.migration?.notes ?? null,
  };
}
