import assert from "node:assert/strict";
import { DatabaseSync, type SQLInputValue } from "node:sqlite";
import { test } from "node:test";
import {
  type ArtifactDefinition,
  ArtifactEngine,
  type CfSqlStorage,
  MemoryStore,
  type SqlRow,
  SqlSpaceStore,
  StoreError,
  getSection,
  syncStores,
} from "../src/index.ts";

/** Wraps Node's built-in `node:sqlite` as a Cloudflare Durable Object `SqlStorage` shim. */
function makeCfSqlShim(): { db: DatabaseSync; sql: CfSqlStorage } {
  const db = new DatabaseSync(":memory:");
  const sql: CfSqlStorage = {
    exec(query: string, ...bindings: unknown[]) {
      const stmt = db.prepare(query);
      const args = bindings as SQLInputValue[];
      const trimmed = query.trimStart().toUpperCase();
      if (trimmed.startsWith("SELECT") || trimmed.startsWith("PRAGMA")) {
        const rows = stmt.all(...args) as SqlRow[];
        return { toArray: () => rows };
      }
      stmt.run(...args);
      return { toArray: () => [] };
    },
  };
  return { db, sql };
}

const DOMAIN_V1: ArtifactDefinition = {
  namespace: "product",
  name: "domain",
  version: 1,
  id_prefix: "dom",
  path: "domains/{slug}",
  fields: {
    title: { type: "string", required: true },
    lede: { type: "string", required: true },
  },
};

const OPTION_V1: ArtifactDefinition = {
  namespace: "strategy",
  name: "strategic_option",
  version: 1,
  id_prefix: "opt",
  path: "options/{slug}",
  fields: {
    title: { type: "string", required: true },
    area: { type: "ref(dom)", required: true },
    status: { type: "enum", values: ["exploring", "active", "parked"], required: true },
  },
};

const OPTION_V2: ArtifactDefinition = {
  namespace: "strategy",
  name: "strategic_option",
  version: 2,
  id_prefix: "opt",
  path: "options/{slug}",
  fields: {
    title: { type: "string", required: true },
    domains: { type: "list<ref(dom)>", required: true },
    status: {
      type: "enum",
      values: ["exploring", "active", "parked", "archived"],
      default: "exploring",
    },
    priority: { type: "enum", values: ["low", "medium", "high"], default: "medium" },
    diagram: { type: "blob(image/*)", required: false },
  },
  body: {
    sections: [
      { name: "thesis", mode: "replace", required: true },
      { name: "log", mode: "append", required: false },
    ],
  },
  migration: {
    from: 1,
    upcast: [
      { rename: { from: "area", to: "domains", wrap_list: true } },
      { default: { field: "priority", value: "medium" } },
    ],
  },
};

test("SqlSpaceStore: full CRUD, FTS5 search, links, blobs, revisions, and rebuildIndexes", async () => {
  const { db, sql } = makeCfSqlShim();
  const store = new SqlSpaceStore(sql);
  assert.equal(store.fts5Enabled(), true, "expected FTS5 enabled in node:sqlite");

  await store.putDef(DOMAIN_V1);
  await store.putDef(OPTION_V1);
  await store.putDef(OPTION_V2);

  const engine = new ArtifactEngine(store);

  const dom = await engine.create({
    namespace: "product",
    artifact_type: "domain",
    fields: { title: "Strategy", lede: "Master plan." },
    id_seed: "strategy",
  });
  assert.equal(dom.record.key, "product/domains/strategy");

  // Blob put/get + MIME validation.
  const pngMeta = await store.putBlob(new Uint8Array([137, 80, 78, 71]), "image/png");
  const txtMeta = await store.putBlob(new Uint8Array([104, 105]), "text/plain");
  assert.equal((await store.listBlobs()).length, 2);

  // Disallowed MIME type rejected by engine.
  await assert.rejects(
    () =>
      engine.create({
        namespace: "strategy",
        artifact_type: "strategic_option",
        fields: {
          title: "Bad Blob",
          domains: [dom.record.id],
          diagram: txtMeta.digest,
        },
        body: "## thesis\n\nTest.",
      }),
    (err: unknown) =>
      err instanceof StoreError &&
      err.kind === "validation" &&
      Boolean(err.issues?.some((i) => i.code === "blob_mime_disallowed")),
  );

  const opt = await engine.create({
    namespace: "strategy",
    artifact_type: "strategic_option",
    fields: {
      title: "Platform First",
      domains: [dom.record.id],
      status: "active",
      diagram: pngMeta.digest,
    },
    body: `## thesis\n\nWin hosted teams alongside [[${dom.record.id}|Old Label]].\n\n## log\n\n- Day 1`,
    id_seed: "platform-first",
  });
  assert.equal(opt.refreshed_links, 1, "wiki-link label should auto-refresh on write");
  assert.ok(opt.record.body?.includes(`[[${dom.record.id}|Strategy]]`));

  // Put a legacy v1 record directly to test mixed-version FTS + --as-latest search.
  await store.put({
    key: "strategy/options/legacy",
    shape: "strategy/strategic_option@1",
    id: "opt-v1ab",
    fields: { title: "Legacy Option", area: dom.record.id, status: "active" },
    body: null,
  });

  // Native FTS5 search.
  const ftsHits = await engine.search({ text: "hosted teams" });
  assert.deepEqual(
    ftsHits.map((h) => h.key),
    ["strategy/options/platform-first"],
  );

  // Read-time `--as-latest` projection search finds both v1 and v2.
  const latestHits = await engine.search({
    artifact_type: "strategic_option",
    where_eq: [
      ["priority", "medium"],
      ["domains", dom.record.id],
    ],
    as_latest: true,
  });
  assert.equal(latestHits.length, 2);

  // Native FK graph traversal.
  const backlinks = await engine.links(dom.record.id, "in", 1);
  assert.equal(backlinks.edges.length, 3); // domains[0] + body wiki-link + v1 area

  // CAS conflict on stale revision.
  await assert.rejects(
    () =>
      engine.update(
        opt.record.id,
        { set_fields: { priority: "high" } },
        { base_rev: "sha256:0000000000000000" },
      ),
    (err: unknown) => err instanceof StoreError && err.kind === "conflict",
  );

  // Update + revision log + getAt time-travel.
  const rev1 = opt.rev!;
  const updated = await engine.update(
    opt.record.id,
    {
      set_fields: { priority: "high" },
      append_sections: [["log", "- Day 2"]],
    },
    { base_rev: rev1 },
  );
  assert.equal(getSection(updated.record.body!, "log"), "- Day 1\n- Day 2");
  const history = await store.log(opt.record.key);
  assert.equal(history.length, 2);
  const oldSnap = await store.getAt(opt.record.key, rev1);
  assert.equal(oldSnap?.fields.priority, "medium");

  // FK guard blocks removing referenced domain unless force=true.
  await assert.rejects(
    () => engine.remove(dom.record.id),
    (err: unknown) =>
      err instanceof StoreError &&
      err.kind === "validation" &&
      Boolean(err.issues?.some((i) => i.code === "dangling_ref")),
  );

  // GC removes unreferenced text blob while keeping referenced PNG.
  const referenced = await engine.referencedBlobs();
  const removedBlobs = await store.gcBlobs(referenced);
  assert.deepEqual(removedBlobs, [txtMeta.digest]);
  assert.equal((await store.listBlobs()).length, 1);

  // Wipe derived FTS & link tables, then rebuildIndexes() and verify recovery.
  db.exec("DELETE FROM records_fts; DELETE FROM record_links;");
  assert.equal((await store.linksNative(dom.record.id, "in", 1)).edges.length, 0);
  await store.rebuildIndexes();
  assert.equal((await store.linksNative(dom.record.id, "in", 1)).edges.length, 3);
  assert.equal((await store.searchNative({ text: "hosted" })).length, 1);
});

test("SqlSpaceStore: Dolt-style branches, 3-way merge, post-merge FK guard, and syncStores", async () => {
  const { sql } = makeCfSqlShim();
  const main = new SqlSpaceStore(sql);
  await main.putDef(DOMAIN_V1);
  await main.putDef(OPTION_V2);

  const mainEngine = new ArtifactEngine(main);
  const dom = await mainEngine.create({
    namespace: "product",
    artifact_type: "domain",
    fields: { title: "Strategy", lede: "Master plan." },
    id_seed: "strategy",
  });
  const opt = await mainEngine.create({
    namespace: "strategy",
    artifact_type: "strategic_option",
    fields: { title: "Local First", domains: [dom.record.id], status: "exploring" },
    body: "## thesis\n\nInitial.\n\n## log\n\n- Base",
    id_seed: "local-first",
  });

  // Create branch `exp` from main.
  await main.branchCreate("exp");
  assert.deepEqual(await main.branchList(), ["main", "exp"]);
  const exp = await main.withBranch("exp");
  const expEngine = new ArtifactEngine(exp);

  // Disjoint edits: main updates `status` + appends log A; exp updates `priority` + appends log B.
  await mainEngine.update(opt.record.id, {
    set_fields: { status: "active" },
    append_sections: [["log", "- Main entry"]],
  });
  await expEngine.update(opt.record.id, {
    set_fields: { priority: "high" },
    append_sections: [["log", "- Exp entry"]],
  });

  const diffs = await main.branchDiff("exp");
  assert.equal(diffs.length, 1);

  const conflicts = await main.branchMerge("exp");
  assert.deepEqual(conflicts, []);

  const merged = (await main.get(opt.record.key))!;
  assert.equal(merged.fields.status, "active");
  assert.equal(merged.fields.priority, "high");
  const mergedLog = getSection(merged.body!, "log")!;
  assert.ok(mergedLog.includes("- Base"));
  assert.ok(mergedLog.includes("- Main entry"));
  assert.ok(mergedLog.includes("- Exp entry"));

  // Repeat merge after adding a target-only record on main must NOT delete the main-only record.
  const mainOnly = await mainEngine.create({
    namespace: "product",
    artifact_type: "domain",
    fields: { title: "Main Only", lede: "Added on main after first merge." },
    id_seed: "main-only",
  });
  await expEngine.update(opt.record.id, {
    set_fields: { priority: "low" },
  });
  const repeatConflicts = await main.branchMerge("exp");
  assert.deepEqual(repeatConflicts, []);
  assert.ok(await main.get(mainOnly.record.key), "repeat merge must preserve main-only records");
  assert.equal((await main.get(opt.record.key))!.fields.priority, "low");

  // Parent -> child merge works, while sibling -> sibling merge is rejected.
  await main.branchCreate("sib");
  const sib = await main.withBranch("sib");
  await assert.rejects(
    () => sib.branchMerge("exp"),
    (err: unknown) => err instanceof StoreError && err.kind === "invalid",
  );
  const parentIntoChildConflicts = await exp.branchMerge("main");
  assert.deepEqual(parentIntoChildConflicts, []);
  assert.ok(await exp.get(mainOnly.record.key), "parent->child merge brings mainOnly to exp");

  // Post-merge FK violation guard: deleting referenced domain on branch refuses merge.
  await main.branchCreate("bad-delete");
  const bad = await main.withBranch("bad-delete");
  await bad.delete(dom.record.key);
  await assert.rejects(
    () => main.branchMerge("bad-delete"),
    (err: unknown) =>
      err instanceof StoreError &&
      err.kind === "validation" &&
      Boolean(err.issues?.some((i) => i.code === "dangling_ref")),
  );

  // Sync SqlSpaceStore -> MemoryStore cleanly.
  const mem = new MemoryStore();
  const report = await syncStores(main, mem);
  assert.equal(report.definitions_copied, 2);
  assert.equal(report.records_created, 3);
  const repeat = await syncStores(main, mem);
  assert.equal(repeat.records_unchanged, 3);
  assert.equal(repeat.records_updated, 0);
});

test("SqlSpaceStore: FTS5 prefix & title ranking, log newest-first, computeRecordRev parity, key-ID swap", async () => {
  const { sql } = makeCfSqlShim();
  const store = new SqlSpaceStore(sql);
  await store.putDef(DOMAIN_V1);

  const recA = {
    key: "product/domains/alpha",
    shape: "product/domain@1",
    id: "dom-aaa1",
    fields: { title: "Alpha Overview", lede: "Mentions strategy briefly." },
    body: "Some notes about strategy.",
  };
  const recB = {
    key: "product/domains/strategy",
    shape: "product/domain@1",
    id: "dom-bbb2",
    fields: { title: "Strategy", lede: "Core strategy discipline." },
    body: "Deep strategy content.",
  };
  const revA1 = await store.put(recA);
  await store.put(recB);

  // Prefix search (`strat` matches `strategy`) ranks title match (`dom-bbb2`) first.
  const prefixHits = await store.searchNative({ text: "strat" });
  assert.equal(prefixHits.length, 2);
  assert.equal(prefixHits[0]!.id, "dom-bbb2");

  // Log returns newest-first.
  const revA2 = await store.put({
    ...recA,
    fields: { title: "Alpha Overview v2", lede: "Updated." },
  });
  const log = await store.log(recA.key);
  assert.equal(log.length, 2);
  assert.equal(log[0]!.rev, revA2);
  assert.equal(log[1]!.rev, revA1);

  // Key-ID swap across a branch merge succeeds cleanly without UNIQUE(branch, id) collision.
  await store.branchCreate("swap");
  const swap = await store.withBranch("swap");
  await swap.delete(recA.key);
  await swap.delete(recB.key);
  await swap.put({ ...recA, id: recB.id });
  await swap.put({ ...recB, id: recA.id });
  const swapConflicts = await store.branchMerge("swap");
  assert.deepEqual(swapConflicts, []);
  assert.equal((await store.get(recA.key))?.id, recB.id);
  assert.equal((await store.get(recB.key))?.id, recA.id);
});

test("SqlSpaceStore: tablePrefix isolates all tables from pre-existing colliding schemas", async () => {
  const { db, sql } = makeCfSqlShim();
  // Simulate pre-existing legacy tables with colliding names (`revisions`, `blobs`).
  db.exec("CREATE TABLE revisions (legacy_rev TEXT PRIMARY KEY, body TEXT NOT NULL)");
  db.exec("CREATE TABLE blobs (legacy_key TEXT PRIMARY KEY, size INTEGER NOT NULL)");
  db.prepare("INSERT INTO revisions (legacy_rev, body) VALUES (?, ?)").run("rev-legacy-1", "keep-me");
  db.prepare("INSERT INTO blobs (legacy_key, size) VALUES (?, ?)").run("img/a.png", 42);

  // Invalid prefixes are rejected.
  assert.throws(() => new SqlSpaceStore(sql, { tablePrefix: "bad-prefix!" }), /invalid tablePrefix/);
  assert.throws(() => new SqlSpaceStore(sql, { tablePrefix: "1bad_" }), /invalid tablePrefix/);

  const store = new SqlSpaceStore(sql, { tablePrefix: "art_" });
  await store.putDef(DOMAIN_V1);

  const dom = {
    key: "product/domains/core",
    shape: "product/domain@1",
    id: "dom-1111",
    fields: { title: "Core Prefix Test", lede: "Coexists cleanly." },
    body: "Body text.",
  };
  const rev1 = await store.put(dom);
  const blobMeta = await store.putBlob(new Uint8Array([1, 2, 3, 4]), "application/octet-stream");
  assert.equal((await store.getBlob(blobMeta.digest))?.bytes.length, 4);

  // FTS5, revision log, rebuildIndexes, gcBlobs, and branching all stay inside `art_*` tables.
  await store.rebuildIndexes();
  const hits = await store.searchNative({ text: "Prefix" });
  assert.equal(hits.length, 1);
  assert.equal(hits[0]!.id, "dom-1111");
  assert.equal((await store.log(dom.key))[0]!.rev, rev1);
  assert.deepEqual(await store.gcBlobs(new Set()), [blobMeta.digest]);

  await store.branchCreate("feat");
  const feat = await store.withBranch("feat");
  await feat.put({ ...dom, fields: { title: "Core Prefix Test v2", lede: "Updated on feat." } });
  const conflicts = await store.branchMerge("feat");
  assert.deepEqual(conflicts, []);
  assert.equal((await store.get(dom.key))?.fields.title, "Core Prefix Test v2");

  // Legacy tables are completely untouched.
  const legacyRevs = db.prepare("SELECT legacy_rev, body FROM revisions").all().map((r) => ({ ...r }));
  assert.deepEqual(legacyRevs, [{ legacy_rev: "rev-legacy-1", body: "keep-me" }]);
  const legacyBlobs = db.prepare("SELECT legacy_key, size FROM blobs").all().map((r) => ({ ...r }));
  assert.deepEqual(legacyBlobs, [{ legacy_key: "img/a.png", size: 42 }]);
});
