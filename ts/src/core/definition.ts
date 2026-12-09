import {
  type ShapeRef,
  formatShapeRef,
  isValidPrefix,
  parseShapeRef,
  qualifiedShapeRef,
} from "./key.ts";

export type SectionMode = "replace" | "append";

export interface FieldSpec {
  type: string;
  required?: boolean;
  default?: unknown;
  values?: string[];
  description?: string | null;
}

export interface SectionSpec {
  name: string;
  mode?: SectionMode;
  required?: boolean;
  description?: string | null;
}

export interface BodySpec {
  sections: SectionSpec[];
}

export type UpcastOp =
  | { rename: { from: string; to: string; wrap_list?: boolean } }
  | { default: { field: string; value: unknown } }
  | { drop: { field: string } }
  | { map_enum: { field: string; map: Record<string, string> } }
  | { wrap_list: { field: string } };

export interface MigrationSpec {
  from: number;
  upcast?: UpcastOp[];
  notes?: string | null;
}

export interface Guidance {
  description?: string | null;
  quality_guidelines?: string[];
  example?: string | null;
}

/** Immutable, versioned, storage-agnostic schema for an Artifact type. */
export interface ArtifactDefinition {
  namespace: string;
  name: string;
  version: number;
  id_prefix: string;
  path: string;
  fields?: Record<string, FieldSpec>;
  body?: BodySpec | null;
  migration?: MigrationSpec | null;
  guidance?: Guidance | null;
}

export type ParsedFieldType =
  | { kind: "string" }
  | { kind: "bool" }
  | { kind: "int" }
  | { kind: "float" }
  | { kind: "date" }
  | { kind: "enum"; values: string[] }
  | { kind: "ref"; prefixes: string[] }
  | { kind: "blob"; mimes: string[] }
  | { kind: "list"; inner: ParsedFieldType }
  | { kind: "object" }
  | { kind: "any" };

export function parseTypeExpr(raw: string, enumValues: readonly string[] = []): ParsedFieldType {
  const s = raw.trim();
  if (s.startsWith("list<") && s.endsWith(">")) {
    const inner = s.slice(5, -1);
    return { kind: "list", inner: parseTypeExpr(inner, enumValues) };
  }
  if (s.startsWith("ref(") && s.endsWith(")")) {
    const inner = s.slice(4, -1);
    const targets = inner
      .split(",")
      .map((p) => p.trim())
      .filter((p) => p.length > 0);
    if (targets.length === 0) {
      throw new Error(`empty ref() target list in '${raw}'`);
    }
    for (const target of targets) {
      if (!isValidPrefix(target)) {
        throw new Error(`invalid ref() target prefix '${target}' in '${raw}'`);
      }
    }
    return { kind: "ref", prefixes: targets };
  }
  if (s.startsWith("blob(") && s.endsWith(")")) {
    const inner = s.slice(5, -1);
    const mimes = inner
      .split(",")
      .map((p) => p.trim())
      .filter((p) => p.length > 0);
    return { kind: "blob", mimes };
  }
  switch (s) {
    case "string":
      return { kind: "string" };
    case "bool":
    case "boolean":
      return { kind: "bool" };
    case "int":
    case "integer":
      return { kind: "int" };
    case "float":
    case "number":
      return { kind: "float" };
    case "date":
      return { kind: "date" };
    case "enum":
      if (enumValues.length === 0) {
        throw new Error("enum field requires non-empty 'values'");
      }
      return { kind: "enum", values: [...enumValues] };
    case "blob":
      return { kind: "blob", mimes: [] };
    case "object":
      return { kind: "object" };
    case "any":
      return { kind: "any" };
    default:
      throw new Error(`unknown field type '${raw}'`);
  }
}

export function parsedFieldType(spec: FieldSpec): ParsedFieldType {
  return parseTypeExpr(spec.type, spec.values ?? []);
}

export function definitionShapeRef(def: ArtifactDefinition): ShapeRef {
  return qualifiedShapeRef(def.namespace, def.name, def.version);
}

function isPlainObj(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

export function validateDefinition(def: ArtifactDefinition): void {
  if (!isPlainObj(def)) {
    throw new Error("definition must be a JSON object");
  }
  const raw = def as unknown as Record<string, unknown>;
  if (
    typeof raw.namespace !== "string" ||
    raw.namespace.length === 0 ||
    typeof raw.name !== "string" ||
    raw.name.length === 0 ||
    typeof raw.version !== "number" ||
    !Number.isInteger(raw.version) ||
    raw.version < 1
  ) {
    throw new Error("definition requires non-empty string namespace, name, and integer version >= 1");
  }
  try {
    parseShapeRef(formatShapeRef(definitionShapeRef(def)));
  } catch {
    throw new Error(`invalid definition namespace '${def.namespace}' or name '${def.name}'`);
  }
  if (typeof raw.id_prefix !== "string" || !isValidPrefix(raw.id_prefix)) {
    throw new Error(`invalid id_prefix '${String(raw.id_prefix)}'`);
  }
  if (
    typeof raw.path !== "string" ||
    raw.path.length === 0 ||
    raw.path.startsWith("/") ||
    raw.path.includes("\\") ||
    raw.path.includes("..")
  ) {
    throw new Error(`invalid logical path template '${String(raw.path)}'`);
  }
  if (raw.description !== undefined && raw.description !== null && typeof raw.description !== "string") {
    throw new Error("definition.description must be a string");
  }
  if (raw.fields !== undefined && raw.fields !== null) {
    if (!isPlainObj(raw.fields)) {
      throw new Error("definition.fields must be an object");
    }
    for (const [fname, fspec] of Object.entries(raw.fields)) {
      if (!isPlainObj(fspec) || typeof fspec.type !== "string") {
        throw new Error(`field '${fname}': must be an object with string 'type'`);
      }
      if (fspec.required !== undefined && typeof fspec.required !== "boolean") {
        throw new Error(`field '${fname}': 'required' must be a boolean`);
      }
      if (fspec.values !== undefined) {
        if (!Array.isArray(fspec.values) || !fspec.values.every((v) => typeof v === "string")) {
          throw new Error(`field '${fname}': 'values' must be an array of strings`);
        }
      }
      if (
        fspec.description !== undefined &&
        fspec.description !== null &&
        typeof fspec.description !== "string"
      ) {
        throw new Error(`field '${fname}': 'description' must be a string`);
      }
      try {
        parsedFieldType(fspec as unknown as FieldSpec);
      } catch (e) {
        throw new Error(`field '${fname}': ${(e as Error).message}`);
      }
    }
  }
  if (raw.body !== undefined && raw.body !== null) {
    if (!isPlainObj(raw.body)) {
      throw new Error("definition.body must be an object");
    }
    if (raw.body.sections !== undefined && raw.body.sections !== null) {
      if (!Array.isArray(raw.body.sections)) {
        throw new Error("definition.body.sections must be an array");
      }
      for (const sec of raw.body.sections) {
        if (!isPlainObj(sec) || typeof sec.name !== "string" || sec.name.trim().length === 0) {
          throw new Error("each body section must be an object with non-empty string 'name'");
        }
        if (sec.mode !== undefined && sec.mode !== "replace" && sec.mode !== "append") {
          throw new Error(`body section '${sec.name}': invalid mode '${String(sec.mode)}'`);
        }
        if (sec.required !== undefined && typeof sec.required !== "boolean") {
          throw new Error(`body section '${sec.name}': 'required' must be a boolean`);
        }
        if (
          sec.description !== undefined &&
          sec.description !== null &&
          typeof sec.description !== "string"
        ) {
          throw new Error(`body section '${sec.name}': 'description' must be a string`);
        }
      }
    }
  }
  if (raw.migration !== undefined && raw.migration !== null) {
    if (!isPlainObj(raw.migration)) {
      throw new Error("definition.migration must be an object");
    }
    const from = raw.migration.from;
    if (typeof from !== "number" || !Number.isInteger(from) || from < 1 || from >= def.version) {
      throw new Error(`migration.from (${String(from)}) must be in 1..${def.version}`);
    }
    if (raw.migration.upcast !== undefined && !Array.isArray(raw.migration.upcast)) {
      throw new Error("migration.upcast must be an array");
    }
    if (
      raw.migration.semantic !== undefined &&
      raw.migration.semantic !== null &&
      typeof raw.migration.semantic !== "string"
    ) {
      throw new Error("migration.semantic must be a string");
    }
  }
}

export function definitionFromJson(raw: string): ArtifactDefinition {
  const def = JSON.parse(raw) as ArtifactDefinition;
  validateDefinition(def);
  return def;
}

function fieldTypeToSchema(ft: ParsedFieldType): Record<string, unknown> {
  switch (ft.kind) {
    case "string":
      return { type: "string" };
    case "bool":
      return { type: "boolean" };
    case "int":
      return { type: "integer" };
    case "float":
      return { type: "number" };
    case "date":
      return { type: "string", format: "date" };
    case "enum":
      return { type: "string", enum: [...ft.values] };
    case "ref":
      return {
        type: "string",
        pattern: `^(?:${ft.prefixes.join("|")})-[a-z0-9]{4}$`,
      };
    case "blob":
      return {
        type: "string",
        pattern: "^sha256:[0-9a-f]{64}$",
      };
    case "list":
      return {
        type: "array",
        items: fieldTypeToSchema(ft.inner),
      };
    case "object":
      return { type: "object" };
    case "any":
      return {};
  }
}

/**
 * Compiles an immutable definition version to standard JSON Schema (Draft 2020-12)
 * matching Rust `ArtifactDefinition::to_json_schema` byte-for-byte.
 */
export function toJsonSchema(def: ArtifactDefinition): Record<string, unknown> {
  const shapeStr = formatShapeRef(definitionShapeRef(def));
  const properties: Record<string, unknown> = {
    shape: { type: "string", const: shapeStr },
    id: { type: "string", pattern: `^${def.id_prefix}-[a-z0-9]{4}$` },
  };
  const required: string[] = [];
  const fields = def.fields ?? {};
  for (const name of Object.keys(fields).sort()) {
    const spec = fields[name]!;
    let schema: Record<string, unknown>;
    try {
      schema = fieldTypeToSchema(parsedFieldType(spec));
    } catch {
      schema = {};
    }
    if (spec.description != null) {
      schema.description = spec.description;
    }
    if (spec.default !== undefined && spec.default !== null) {
      schema.default = structuredClone(spec.default);
    }
    Object.defineProperty(properties, name, {
      value: schema,
      enumerable: true,
      writable: true,
      configurable: true,
    });
    if (spec.required) {
      required.push(name);
    }
  }

  if (def.body != null) {
    const secNames = (def.body.sections ?? []).map((s) => s.name);
    properties.body = {
      type: "string",
      description: `Markdown body (sections: ${secNames.join(", ")})`,
    };
  }

  const root: Record<string, unknown> = {
    $schema: "https://json-schema.org/draft/2020-12/schema",
    title: shapeStr,
  };
  if (def.guidance?.description != null) {
    root.description = def.guidance.description;
  }
  root.type = "object";
  root.properties = properties;
  if (required.length > 0) {
    root.required = required;
  }
  root.additionalProperties = false;
  return root;
}

/** Holds all immutable versions of installed `ArtifactDefinition`s. */
export class DefinitionRegistry {
  private readonly defs = new Map<string, ArtifactDefinition>();

  private static keyOf(ns: string, name: string, version: number): string {
    return `${ns}/${name}@${version}`;
  }

  register(def: ArtifactDefinition): void {
    validateDefinition(def);
    const k = DefinitionRegistry.keyOf(def.namespace, def.name, def.version);
    if (this.defs.has(k)) {
      throw new Error(`duplicate immutable definition ${k}`);
    }
    this.defs.set(k, structuredClone(def));
  }

  get(ns: string, name: string, version: number): ArtifactDefinition | undefined {
    return this.defs.get(DefinitionRegistry.keyOf(ns, name, version));
  }

  resolve(shape: ShapeRef | string): ArtifactDefinition {
    const parsed = typeof shape === "string" ? parseShapeRef(shape) : shape;
    const shapeStr = formatShapeRef(parsed);
    if (parsed.namespace !== null) {
      const found = this.get(parsed.namespace, parsed.name, parsed.version);
      if (!found) throw new Error(`unknown definition '${shapeStr}'`);
      return found;
    }
    const matches: ArtifactDefinition[] = [];
    for (const def of this.defs.values()) {
      if (def.name === parsed.name && def.version === parsed.version) {
        matches.push(def);
      }
    }
    if (matches.length === 1) return matches[0]!;
    if (matches.length === 0) throw new Error(`unknown definition '${shapeStr}'`);
    throw new Error(
      `ambiguous unqualified shape '${shapeStr}'; specify <namespace>/<name>@<ver>`,
    );
  }

  latest(ns: string, name: string): ArtifactDefinition | undefined {
    let best: ArtifactDefinition | undefined;
    for (const def of this.defs.values()) {
      if (def.namespace === ns && def.name === name) {
        if (!best || def.version > best.version) {
          best = def;
        }
      }
    }
    return best;
  }

  all(): ArtifactDefinition[] {
    return [...this.defs.values()].sort((a, b) => {
      if (a.namespace !== b.namespace) return a.namespace < b.namespace ? -1 : 1;
      if (a.name !== b.name) return a.name < b.name ? -1 : 1;
      return a.version - b.version;
    });
  }
}
