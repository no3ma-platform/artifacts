import {
  type ArtifactDefinition,
  type DefinitionRegistry,
  type UpcastOp,
  definitionShapeRef,
} from "./definition.ts";
import { formatShapeRef } from "./key.ts";
import type { ArtifactRecord } from "./record.ts";

export type MigrationKind = "up_to_date" | "deterministic" | "semantic";

export interface MigrationPlan {
  from_version: number;
  latest_version: number;
  kind: MigrationKind;
  hops: number[];
  notes: string[];
}

export interface ProjectedRecord {
  record: ArtifactRecord;
  plan: MigrationPlan;
}

function collectChain(
  registry: DefinitionRegistry,
  current: ArtifactDefinition,
  latest: ArtifactDefinition,
): ArtifactDefinition[] {
  const chain: ArtifactDefinition[] = [];
  let cursor = current.version;
  const allDefs = registry.all();
  while (cursor < latest.version) {
    let next = allDefs.find(
      (d) =>
        d.namespace === current.namespace &&
        d.name === current.name &&
        d.version > cursor &&
        d.version <= latest.version &&
        d.migration?.from === cursor,
    );
    if (!next) {
      const candidate = registry.get(current.namespace, current.name, cursor + 1);
      if (candidate && (candidate.migration == null || candidate.migration.from === cursor)) {
        next = candidate;
      }
    }
    if (!next) {
      throw new Error(
        `broken migration chain for ${current.namespace}/${current.name} from v${cursor} to v${latest.version}`,
      );
    }
    cursor = next.version;
    chain.push(next);
  }
  return chain;
}

/** Computes the version jump chain from `record.shape` to the latest registered version. */
export function planMigration(
  registry: DefinitionRegistry,
  record: ArtifactRecord,
): MigrationPlan {
  const current = registry.resolve(record.shape);
  const latest = registry.latest(current.namespace, current.name);
  if (!latest) {
    throw new Error(`no latest definition for ${current.namespace}/${current.name}`);
  }
  if (current.version === latest.version) {
    return {
      from_version: current.version,
      latest_version: latest.version,
      kind: "up_to_date",
      hops: [],
      notes: [],
    };
  }

  const chain = collectChain(registry, current, latest);
  const hops: number[] = [];
  const notes: string[] = [];
  for (const step of chain) {
    hops.push(step.version);
    const note = step.migration?.notes?.trim();
    if (step.migration && note) {
      notes.push(`v${step.migration.from} -> v${step.version}: ${note}`);
    }
  }
  return {
    from_version: current.version,
    latest_version: latest.version,
    kind: notes.length === 0 ? "deterministic" : "semantic",
    hops,
    notes,
  };
}

/** Projects `record` onto the latest definition in memory by applying deterministic `upcast` steps. */
export function projectToLatest(
  registry: DefinitionRegistry,
  record: ArtifactRecord,
): ProjectedRecord {
  const current = registry.resolve(record.shape);
  const latest = registry.latest(current.namespace, current.name);
  if (!latest) {
    throw new Error(`no latest definition for ${current.namespace}/${current.name}`);
  }
  const plan = planMigration(registry, record);
  if (current.version === latest.version) {
    return { record: structuredClone(record), plan };
  }

  const chain = collectChain(registry, current, latest);
  const fields = structuredClone(record.fields);
  for (const step of chain) {
    for (const op of step.migration?.upcast ?? []) {
      applyUpcastOp(fields, op);
    }
  }

  const projected: ArtifactRecord = {
    ...structuredClone(record),
    shape: formatShapeRef(definitionShapeRef(latest)),
    fields,
  };
  return { record: projected, plan };
}

/** Migrates a record to the latest definition version; refuses semantic migrations unless allowed. */
export function migrateRecord(
  registry: DefinitionRegistry,
  record: ArtifactRecord,
  allowSemantic: boolean,
): ProjectedRecord {
  const projected = projectToLatest(registry, record);
  if (projected.plan.kind === "semantic" && !allowSemantic) {
    throw new Error(
      `record '${record.key}' (${record.shape}) requires semantic migration: ${projected.plan.notes.join(" | ")}`,
    );
  }
  return projected;
}

export function applyUpcastOp(fields: Record<string, unknown>, op: UpcastOp): void {
  const setOwn = (k: string, v: unknown) =>
    Object.defineProperty(fields, k, {
      value: v,
      enumerable: true,
      writable: true,
      configurable: true,
    });
  if ("rename" in op) {
    const { from, to, wrap_list } = op.rename;
    if (Object.prototype.hasOwnProperty.call(fields, from)) {
      const val = fields[from];
      delete fields[from];
      const nextVal =
        wrap_list && !Array.isArray(val) && val !== null && val !== undefined ? [val] : val;
      if (!Object.prototype.hasOwnProperty.call(fields, to)) {
        setOwn(to, nextVal);
      }
    }
  } else if ("default" in op) {
    const { field, value } = op.default;
    if (
      !Object.prototype.hasOwnProperty.call(fields, field) ||
      fields[field] === null ||
      fields[field] === undefined
    ) {
      setOwn(field, structuredClone(value));
    }
  } else if ("drop" in op) {
    delete fields[op.drop.field];
  } else if ("map_enum" in op) {
    const { field, map } = op.map_enum;
    const cur = Object.prototype.hasOwnProperty.call(fields, field) ? fields[field] : undefined;
    if (typeof cur === "string" && Object.prototype.hasOwnProperty.call(map, cur)) {
      setOwn(field, map[cur]);
    }
  } else if ("wrap_list" in op) {
    const { field } = op.wrap_list;
    if (Object.prototype.hasOwnProperty.call(fields, field)) {
      const val = fields[field];
      if (!Array.isArray(val) && val !== null && val !== undefined) {
        setOwn(field, [val]);
      }
    }
  }
}
