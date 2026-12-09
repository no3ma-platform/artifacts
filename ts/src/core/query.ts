import type { DefinitionRegistry } from "./definition.ts";
import { keyLogicalPath, keyNamespace, parseShapeRef } from "./key.ts";
import { planMigration, projectToLatest } from "./migration.ts";
import { type ArtifactRecord, recordTitle } from "./record.ts";
import { extractRefs } from "./validate.ts";

export interface Query {
  text?: string | null;
  namespace?: string | null;
  artifact_type?: string | null;
  where_eq?: ReadonlyArray<readonly [string, string]>;
  behind_only?: boolean;
  /** Matches records that link to this target ID (i.e. backlinks of target). */
  links_to?: string | null;
  /** Matches records linked from this source ID (i.e. outgoing targets of source). */
  linked_from?: string | null;
  /** When true, applies deterministic upcast chains in-memory before evaluating `--where` & text. */
  as_latest?: boolean;
}

export interface SearchHit {
  key: string;
  id: string;
  shape: string;
  effective_shape: string;
  title: string | null;
  behind: boolean;
  score: number;
}

export type LinkDirection = "out" | "in" | "both";

export interface LinkEdge {
  from_id: string;
  to_id: string;
  location: string;
}

export interface LinkGraph {
  root_id: string;
  edges: LinkEdge[];
}

export function fieldMatches(record: ArtifactRecord, field: string, expected: string): boolean {
  if (field === "id") return record.id === expected;
  if (field === "shape") return record.shape === expected;
  const val = record.fields[field];
  if (typeof val === "string") return val === expected;
  if (typeof val === "boolean") return String(val) === expected;
  if (typeof val === "number") return String(val) === expected;
  if (Array.isArray(val)) {
    return val.some((item) => {
      if (typeof item === "string") return item === expected;
      if (typeof item === "number") return String(item) === expected;
      if (typeof item === "boolean") return String(item) === expected;
      return false;
    });
  }
  return false;
}

export function appendText(val: unknown, out: string[]): void {
  if (typeof val === "string") {
    out.push(val);
  } else if (Array.isArray(val)) {
    for (const item of val) appendText(item, out);
  } else if (typeof val === "object" && val !== null) {
    for (const item of Object.values(val as Record<string, unknown>)) {
      appendText(item, out);
    }
  }
}

function scoreText(record: ArtifactRecord, tokens: readonly string[]): number {
  const title = (recordTitle(record) ?? "").toLowerCase();
  const chunks: string[] = [record.key, record.id];
  for (const v of Object.values(record.fields)) {
    appendText(v, chunks);
  }
  if (record.body) chunks.push(record.body);
  const lowerHay = chunks.join(" ").toLowerCase();

  let total = 0;
  for (const tok of tokens) {
    let tokScore = 0;
    if (title.includes(tok)) tokScore += 5;
    if (lowerHay.includes(tok)) tokScore += 1;
    if (tokScore === 0) return 0; // Require every search token to match (AND semantics).
    total += tokScore;
  }
  return total;
}

function buildEdges(
  registry: DefinitionRegistry,
  records: readonly ArtifactRecord[],
): LinkEdge[] {
  const edges: LinkEdge[] = [];
  for (const rec of records) {
    try {
      const def = registry.resolve(rec.shape);
      for (const r of extractRefs(def, rec)) {
        edges.push({
          from_id: rec.id,
          to_id: r.target_id,
          location: r.location,
        });
      }
    } catch {
      // Ignore unknown definitions when extracting edges.
    }
  }
  return edges;
}

/**
 * Searches across structured `--where` filters, full-text tokens, version/`--behind` flags,
 * and FK graph edges, optionally projecting older records to latest at read time (`as_latest`).
 */
export function searchRecords(
  registry: DefinitionRegistry,
  records: readonly ArtifactRecord[],
  query: Query = {},
): SearchHit[] {
  const edges =
    query.links_to || query.linked_from ? buildEdges(registry, records) : [];
  const tokens = (query.text ?? "")
    .trim()
    .split(/\s+/)
    .map((t) => t.toLowerCase())
    .filter((t) => t.length > 0);
  const whereEq = query.where_eq ?? [];

  const hits: SearchHit[] = [];
  for (const rec of records) {
    if (query.namespace && keyNamespace(rec.key) !== query.namespace) {
      continue;
    }
    if (query.artifact_type) {
      try {
        if (parseShapeRef(rec.shape).name !== query.artifact_type) continue;
      } catch {
        continue;
      }
    }

    let behind = false;
    try {
      behind = planMigration(registry, rec).kind !== "up_to_date";
    } catch {
      behind = false;
    }
    if (query.behind_only && !behind) continue;

    if (
      query.links_to &&
      !edges.some((e) => e.from_id === rec.id && e.to_id === query.links_to)
    ) {
      continue;
    }
    if (
      query.linked_from &&
      !edges.some((e) => e.from_id === query.linked_from && e.to_id === rec.id)
    ) {
      continue;
    }

    let effective = rec;
    if (query.as_latest) {
      try {
        effective = projectToLatest(registry, rec).record;
      } catch {
        effective = rec;
      }
    }

    if (!whereEq.every(([k, v]) => fieldMatches(effective, k, v))) {
      continue;
    }

    let score = 1;
    if (tokens.length > 0) {
      score = scoreText(effective, tokens);
      if (score === 0) continue;
    }

    hits.push({
      key: rec.key,
      id: rec.id,
      shape: rec.shape,
      effective_shape: effective.shape,
      title: recordTitle(effective),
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

export function traverseLinks(
  registry: DefinitionRegistry,
  records: readonly ArtifactRecord[],
  rootId: string,
  direction: LinkDirection,
  maxDepth: number,
): LinkGraph {
  const allEdges = buildEdges(registry, records);
  const visited = new Set<string>([rootId]);
  const queue: Array<[string, number]> = [[rootId, 0]];
  const collected: LinkEdge[] = [];
  const seenEdges = new Set<string>();

  while (queue.length > 0) {
    const [node, depth] = queue.shift()!;
    if (depth >= maxDepth) continue;
    for (const e of allEdges) {
      const matchOut = (direction === "out" || direction === "both") && e.from_id === node;
      const matchIn = (direction === "in" || direction === "both") && e.to_id === node;
      if (matchOut || matchIn) {
        const sig = `${e.from_id}\0${e.to_id}\0${e.location}`;
        if (!seenEdges.has(sig)) {
          seenEdges.add(sig);
          collected.push({ ...e });
        }
        const next = e.from_id === node ? e.to_id : e.from_id;
        if (!visited.has(next)) {
          visited.add(next);
          queue.push([next, depth + 1]);
        }
      }
    }
  }

  return { root_id: rootId, edges: collected };
}

function ambiguousErr(query: string, matches: readonly ArtifactRecord[]): Error {
  const list = matches.map((r) => `${r.id} (${r.key})`).join(", ");
  return new Error(`ambiguous reference '${query}'; matched: ${list}`);
}

/** Resolves a user-supplied reference by exact ID, canonical key, logical path, or unique title. */
export function resolveRef(records: readonly ArtifactRecord[], query: string): ArtifactRecord {
  const q = query.trim();
  if (!q) throw new Error("empty artifact reference");

  const exact = records.find((r) => r.id === q || r.key === q);
  if (exact) return exact;

  const pathMatches = records.filter((r) => keyLogicalPath(r.key) === q);
  if (pathMatches.length === 1) return pathMatches[0]!;
  if (pathMatches.length > 1) throw ambiguousErr(query, pathMatches);

  const lower = q.toLowerCase();
  const exactTitle = records.filter((r) => {
    const t = recordTitle(r);
    return t !== null && t.toLowerCase() === lower;
  });
  if (exactTitle.length === 1) return exactTitle[0]!;

  const titleMatches = records.filter((r) => {
    const t = recordTitle(r);
    return t !== null && t.toLowerCase().includes(lower);
  });
  if (titleMatches.length === 1) return titleMatches[0]!;
  if (titleMatches.length === 0) throw new Error(`artifact '${query}' not found`);
  throw ambiguousErr(query, titleMatches);
}
