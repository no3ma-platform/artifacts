import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import {
  type ArtifactDefinition,
  type ArtifactRecord,
  DefinitionRegistry,
  appendSection,
  checkGraph,
  definitionFromJson,
  diffDefinitions,
  diffRecords,
  getSection,
  isRecordDiffEmpty,
  migrateRecord,
  mintShortId,
  parseCanonicalKey,
  parseShapeRef,
  parseShortId,
  planMigration,
  previewPostMergeViolations,
  refreshWikiLinkLabels,
  resolveRef,
  searchRecords,
  setSection,
  sha256Digest,
  threeWayMerge,
  toJsonSchema,
  traverseLinks,
} from "../src/core/index.ts";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const CONFORMANCE_DIR = path.resolve(__dirname, "../../conformance");

function loadFixture<T = Record<string, unknown>>(name: string): T {
  const raw = readFileSync(path.join(CONFORMANCE_DIR, name), "utf8");
  return JSON.parse(raw) as T;
}

test("conformance: keys, shapes, short IDs, and deterministic seeded mint", () => {
  const f = loadFixture<{
    valid_keys: string[];
    invalid_keys: string[];
    valid_shapes: Array<{ raw: string; namespace: string | null; name: string; version: number }>;
    invalid_shapes: string[];
    valid_ids: string[];
    invalid_ids: string[];
    seeded_mint: { prefix: string; seed: string };
  }>("keys_and_ids.json");

  for (const k of f.valid_keys) {
    assert.equal(parseCanonicalKey(k), k);
  }
  for (const k of f.invalid_keys) {
    assert.throws(() => parseCanonicalKey(k), `expected invalid key ${k}`);
  }
  for (const s of f.valid_shapes) {
    const parsed = parseShapeRef(s.raw);
    assert.equal(parsed.namespace, s.namespace);
    assert.equal(parsed.name, s.name);
    assert.equal(parsed.version, s.version);
  }
  for (const s of f.invalid_shapes) {
    assert.throws(() => parseShapeRef(s), `expected invalid shape ${s}`);
  }
  for (const id of f.valid_ids) {
    assert.equal(parseShortId(id), id);
  }
  for (const id of f.invalid_ids) {
    assert.throws(() => parseShortId(id), `expected invalid id ${id}`);
  }

  // Standard FIPS 180-4 SHA-256 sanity vector ("abc").
  assert.equal(
    sha256Digest("abc"),
    "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
  );

  const existing = new Set<string>();
  const first = mintShortId(f.seeded_mint.prefix, existing, f.seeded_mint.seed);
  const repeat = mintShortId(f.seeded_mint.prefix, existing, f.seeded_mint.seed);
  assert.equal(first, "opt-c2b7", "seeded mint must match Rust byte-for-byte");
  assert.equal(first, repeat, "seeded mint must be deterministic");
  existing.add(first);
  const second = mintShortId(f.seeded_mint.prefix, existing, f.seeded_mint.seed);
  assert.notEqual(first, second, "collision avoidance must mint a distinct ID");
});

test("conformance: mixed versions, read-time upcast search, migration, and JSON Schema", () => {
  const f = loadFixture<{
    definitions: ArtifactDefinition[];
    records: ArtifactRecord[];
    expect: {
      check_ok: boolean;
      behind_count: number;
      v2_schema_required_fields: string[];
    };
  }>("mixed_versions_and_upcast.json");

  const reg = new DefinitionRegistry();
  for (const d of f.definitions) reg.register(d);
  const records = f.records;

  const report = checkGraph(reg, records);
  assert.equal(report.ok, f.expect.check_ok, JSON.stringify(report.errors));
  assert.equal(report.behind.length, f.expect.behind_count);
  assert.equal(report.behind[0]!.kind, "semantic");

  const rawHits = searchRecords(reg, records, {
    artifact_type: "strategic_option",
    where_eq: [["priority", "medium"]],
    as_latest: false,
  });
  assert.deepEqual(
    rawHits.map((h) => h.id),
    ["opt-v2cd"],
  );

  const projectedHits = searchRecords(reg, records, {
    artifact_type: "strategic_option",
    where_eq: [
      ["priority", "medium"],
      ["domains", "dom-mcds"],
    ],
    as_latest: true,
  });
  assert.deepEqual(
    projectedHits.map((h) => h.id),
    ["opt-v1ab", "opt-v2cd"],
  );

  assert.throws(() => migrateRecord(reg, records[1]!, false));
  const migrated = migrateRecord(reg, records[1]!, true);
  assert.equal(parseShapeRef(migrated.record.shape).version, 2);
  assert.deepEqual(migrated.record.fields.domains, ["dom-mcds"]);

  const v2 = reg.get("strategy", "strategic_option", 2)!;
  const schema = toJsonSchema(v2);
  assert.equal(schema.$schema, "https://json-schema.org/draft/2020-12/schema");
  assert.deepEqual(schema.required, f.expect.v2_schema_required_fields);
  const domainsProp = (schema.properties as Record<string, { items: { pattern: string } }>).domains;
  assert.equal(domainsProp!.items.pattern, "^(?:dom)-[a-z0-9]{4}$");

  const v1 = reg.get("strategy", "strategic_option", 1)!;
  const defDiff = diffDefinitions(v1, v2);
  assert.ok(defDiff.removed_fields.includes("area"));
  assert.ok(defDiff.added_fields.includes("domains"));
  assert.ok(defDiff.added_sections.includes("thesis"));
});

test("conformance: 3-way merge, post-merge FK preview, links, sections, and diff", () => {
  const mv = loadFixture<{
    definitions: ArtifactDefinition[];
    records: ArtifactRecord[];
  }>("mixed_versions_and_upcast.json");
  const reg = new DefinitionRegistry();
  for (const d of mv.definitions) reg.register(d);
  const records = mv.records;

  const mf = loadFixture<{
    base: ArtifactRecord;
    ours: ArtifactRecord;
    theirs: ArtifactRecord;
    expect_log_contains: string[];
  }>("links_merge_and_diff.json");
  const defV2 = reg.get("strategy", "strategic_option", 2)!;

  const merged = threeWayMerge(mf.base, mf.ours, mf.theirs, defV2);
  assert.equal(merged.conflicts.length, 0, JSON.stringify(merged.conflicts));
  assert.equal(merged.record.fields.status, "active");
  assert.equal(merged.record.fields.priority, "high");
  const log = getSection(merged.record.body!, "log")!;
  for (const needle of mf.expect_log_contains) {
    assert.ok(log.includes(needle), `missing ${needle} in ${log}`);
  }

  const rdiff = diffRecords(mf.base, merged.record);
  assert.equal(isRecordDiffEmpty(rdiff), false);
  assert.ok(rdiff.fields.some((f) => f.field === "status"));
  assert.ok(rdiff.fields.some((f) => f.field === "priority"));
  assert.ok(rdiff.sections.some((s) => s.section === "log"));

  const violations = previewPostMergeViolations(reg, records, [], ["product/domains/strategy"]);
  assert.ok(violations.some((v) => v.code === "dangling_ref"));

  const graph = traverseLinks(reg, records, "dom-mcds", "in", 1);
  assert.ok(graph.edges.some((e) => e.from_id === "opt-v2cd" && e.to_id === "dom-mcds"));
  assert.equal(resolveRef(records, "Platform First").id, "opt-v2cd");

  const titles = new Map([["dom-mcds", "Product Strategy"]]);
  const refreshed = refreshWikiLinkLabels("Depends on [[dom-mcds|Strategy]].", titles);
  assert.equal(refreshed.count, 1);
  assert.equal(refreshed.text, "Depends on [[dom-mcds|Product Strategy]].");

  let body = setSection(null, "thesis", "Focus on agents.");
  body = appendSection(body, "log", "- Day 1");
  body = appendSection(body, "log", "- Day 2");
  assert.equal(getSection(body, "log"), "- Day 1\n- Day 2");

  const upToDate = planMigration(reg, records[2]!);
  assert.equal(upToDate.kind, "up_to_date");
});

test("conformance: core edge cases parity with Rust", () => {
  assert.throws(() => parseShapeRef("foo@bar@1"));
  assert.throws(() => parseShapeRef("bad ns/name@1"));
  assert.throws(() =>
    definitionFromJson(
      JSON.stringify({
        namespace: "x",
        name: "y",
        version: 1,
        id_prefix: "xx",
        path: "y/{slug}",
        fields: { r: { type: "ref(BAD!)" } },
      }),
    ),
  );
  assert.throws(() =>
    definitionFromJson(
      JSON.stringify({
        namespace: "x",
        name: "y",
        version: 2,
        id_prefix: "xx",
        path: "y/{slug}",
        migration: { from: 0 },
      }),
    ),
  );

  // Fenced code blocks containing `## ` do not split Markdown sections.
  const fenced = "## thesis\n\n```markdown\n## not a section\n```\n\n## log\n\n- Entry 1";
  assert.equal(getSection(fenced, "thesis"), "```markdown\n## not a section\n```");
  assert.equal(getSection(fenced, "not a section"), null);

  // Append-section 3-way merge reports conflict when a side edits existing base text.
  const mv = loadFixture<{ definitions: ArtifactDefinition[]; records: ArtifactRecord[] }>(
    "mixed_versions_and_upcast.json",
  );
  const reg = new DefinitionRegistry();
  for (const d of mv.definitions) reg.register(d);
  const defV2 = reg.get("strategy", "strategic_option", 2)!;
  const mf = loadFixture<{ base: ArtifactRecord; theirs: ArtifactRecord }>(
    "links_merge_and_diff.json",
  );
  const editedOurs: ArtifactRecord = {
    ...structuredClone(mf.base),
    body: "## thesis\n\nInitial thesis.\n\n## log\n\n- Entry 00",
  };
  const outcome = threeWayMerge(mf.base, editedOurs, mf.theirs, defV2);
  assert.ok(outcome.conflicts.some((c) => c.path === "body.log"));

  // Preamble-only Markdown edits appear in diffRecords.
  const preA: ArtifactRecord = { ...structuredClone(mf.base), body: "Intro v1" };
  const preB: ArtifactRecord = { ...structuredClone(mf.base), body: "Intro v2" };
  const pdiff = diffRecords(preA, preB);
  assert.equal(isRecordDiffEmpty(pdiff), false);
  assert.deepEqual(pdiff.preamble_change, ["Intro v1", "Intro v2"]);

  // checkGraph emits wrong_ref_kind once and supports links_to / linked_from / resolveRef guards.
  const records = structuredClone(mv.records);
  const badRef: ArtifactRecord = {
    ...structuredClone(records[1]!),
    key: "strategy/options/bad-ref",
    id: "opt-9999",
    fields: { ...records[1]!.fields, area: "opt-v2cd" },
  };
  records.push(badRef);
  const report = checkGraph(reg, records);
  const wrongKindCount = report.errors.filter(
    (e) => e.code === "wrong_ref_kind" && e.key === "strategy/options/bad-ref",
  ).length;
  assert.equal(wrongKindCount, 1);

  const backlinks = searchRecords(reg, records.slice(0, 3), { links_to: "dom-mcds" });
  assert.equal(backlinks.length, 2);
  const targets = searchRecords(reg, records.slice(0, 3), { linked_from: "opt-v2cd" });
  assert.deepEqual(
    targets.map((h) => h.id),
    ["dom-mcds"],
  );
  assert.throws(() => resolveRef(records.slice(0, 3), ""));
});

test("conformance: prototype-key safety, ShortId validation, and normalized FieldSpec diffing", () => {
  const def: ArtifactDefinition = {
    namespace: "x",
    name: "item",
    version: 1,
    id_prefix: "itm",
    path: "items/{slug}",
    fields: {
      title: { type: "string", required: true },
      tag: { type: "string", required: false },
    },
  };
  const defNorm: ArtifactDefinition = {
    ...def,
    version: 2,
    fields: {
      title: { type: "string", required: true },
      tag: { type: "string" },
    },
  };
  const ddiff = diffDefinitions(def, defNorm);
  assert.deepEqual(ddiff.changed_fields, []);

  // Prototype property names (toString, constructor) must not confuse validation or merge.
  const baseRec: ArtifactRecord = {
    key: "x/items/demo",
    shape: "x/item@1",
    id: "itm-ab12",
    fields: { title: "Demo" },
    body: null,
  };
  const reg = new DefinitionRegistry();
  reg.register(def);
  const badIdRec: ArtifactRecord = { ...baseRec, id: "BAD_ID" };
  const badIdReport = checkGraph(reg, [badIdRec]);
  assert.equal(badIdReport.ok, false);

  const ours: ArtifactRecord = {
    ...baseRec,
    fields: Object.assign(Object.create(null), { title: "Demo", toString: "safe" }) as Record<
      string,
      unknown
    >,
  };
  const theirs: ArtifactRecord = {
    ...baseRec,
    fields: { title: "Demo", tag: "v2" },
  };
  const merged = threeWayMerge(baseRec, ours, theirs, def);
  assert.deepEqual(merged.conflicts, []);
  assert.equal(merged.record.fields.tag, "v2");
  assert.equal(Object.getOwnPropertyDescriptor(merged.record.fields, "toString")?.value, "safe");
});

