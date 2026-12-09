import assert from "node:assert/strict";
import { DatabaseSync, type SQLInputValue } from "node:sqlite";
import { test } from "node:test";
import {
  type ArtifactDefinition,
  type CfSqlStorage,
  type SqlRow,
  SqlSpaceStore,
  createArtifactsHandler,
} from "../src/index.ts";

function makeCfSqlShim(): CfSqlStorage {
  const db = new DatabaseSync(":memory:");
  return {
    exec(query: string, ...bindings: unknown[]) {
      const stmt = db.prepare(query);
      const args = bindings as SQLInputValue[];
      const trimmed = query.trimStart().toUpperCase();
      if (trimmed.startsWith("SELECT") || trimmed.startsWith("PRAGMA")) {
        return { toArray: () => stmt.all(...args) as SqlRow[] };
      }
      stmt.run(...args);
      return { toArray: () => [] };
    },
  };
}

const DEF_DOMAIN: ArtifactDefinition = {
  namespace: "product",
  name: "domain",
  version: 1,
  id_prefix: "dom",
  path: "domains/{slug}",
  fields: {
    title: { type: "string", required: true },
  },
};

test("createArtifactsHandler: full v1 REST API, auth, CAS, blobs, search, log, branches", async () => {
  const store = new SqlSpaceStore(makeCfSqlShim());
  const handler = createArtifactsHandler(store, {
    bearerToken: "secret-token",
    basePath: "/api",
  });

  const req = (
    path: string,
    init?: RequestInit & { token?: string | null },
  ): Promise<Response> => {
    const headers = new Headers(init?.headers);
    const tok = init?.token === undefined ? "secret-token" : init.token;
    if (tok !== null) headers.set("authorization", `Bearer ${tok}`);
    return handler(new Request(`https://artifacts.local/api${path}`, { ...init, headers }));
  };

  // Health is public; protected routes require bearer token.
  const health = await req("/v1/health", { token: null });
  assert.equal(health.status, 200);
  const unauth = await req("/v1/meta", { token: null });
  assert.equal(unauth.status, 401);

  // Put & list definitions.
  const putDefRes = await req("/v1/defs", {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(DEF_DOMAIN),
  });
  assert.equal(putDefRes.status, 201);
  const getDefRes = await req("/v1/defs/product/domain/1");
  assert.equal(getDefRes.status, 200);
  assert.equal(((await getDefRes.json()) as ArtifactDefinition).id_prefix, "dom");

  // Put, get, CAS conflict, update, log, getAt.
  const rec = {
    key: "product/domains/strategy",
    shape: "product/domain@1",
    id: "dom-mcds",
    fields: { title: "Strategy" },
    body: "Core strategy notes.",
  };
  const put1 = await req("/v1/records/product/domains/strategy", {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(rec),
  });
  assert.equal(put1.status, 200);
  const { rev: rev1 } = (await put1.json()) as { rev: string };
  assert.ok(rev1.startsWith("sha256:"));

  // Stale If-Match returns 409 conflict with structured details.
  const conflictRes = await req("/v1/records/product/domains/strategy", {
    method: "PUT",
    headers: { "content-type": "application/json", "if-match": "sha256:stale" },
    body: JSON.stringify({ ...rec, fields: { title: "Strategy v2" } }),
  });
  assert.equal(conflictRes.status, 409);
  const conflictBody = (await conflictRes.json()) as { error: { kind: string; actual: string } };
  assert.equal(conflictBody.error.kind, "conflict");
  assert.equal(conflictBody.error.actual, rev1);

  // Matching If-Match succeeds.
  const put2 = await req("/v1/records/product/domains/strategy", {
    method: "PUT",
    headers: { "content-type": "application/json", "if-match": rev1 },
    body: JSON.stringify({ ...rec, fields: { title: "Strategy v2" } }),
  });
  assert.equal(put2.status, 200);

  // Search via POST /v1/query/search.
  const searchRes = await req("/v1/query/search", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ text: "Strategy" }),
  });
  assert.equal(searchRes.status, 200);
  const hits = (await searchRes.json()) as Array<{ key: string }>;
  assert.deepEqual(
    hits.map((h) => h.key),
    ["product/domains/strategy"],
  );

  // Log & time-travel revision read.
  const logRes = await req("/v1/log/product/domains/strategy");
  assert.equal(logRes.status, 200);
  assert.equal(((await logRes.json()) as unknown[]).length, 2);

  const atRes = await req(`/v1/revisions/product/domains/strategy?rev=${encodeURIComponent(rev1)}`);
  assert.equal(atRes.status, 200);
  assert.equal(((await atRes.json()) as { fields: { title: string } }).fields.title, "Strategy");

  // Blobs put/get/list/gc.
  const putBlob = await req("/v1/blobs", {
    method: "POST",
    headers: { "content-type": "text/plain" },
    body: new Uint8Array([104, 101, 108, 108, 111]),
  });
  assert.equal(putBlob.status, 201);
  const blobMeta = (await putBlob.json()) as { digest: string; size: number };
  assert.equal(blobMeta.size, 5);

  const getBlob = await req(`/v1/blobs/${encodeURIComponent(blobMeta.digest)}`);
  assert.equal(getBlob.status, 200);
  assert.equal(getBlob.headers.get("x-blob-digest"), blobMeta.digest);
  assert.equal(await getBlob.text(), "hello");

  const gcRes = await req("/v1/blobs/gc", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ referenced: [] }),
  });
  assert.equal(gcRes.status, 200);
  assert.deepEqual(((await gcRes.json()) as { removed: string[] }).removed, [blobMeta.digest]);

  // Branches create, write on branch, diff, merge.
  const createBr = await req("/v1/branches", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ name: "feature" }),
  });
  assert.equal(createBr.status, 201);

  const putBr = await req("/v1/records/product/domains/growth?branch=feature", {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      key: "product/domains/growth",
      shape: "product/domain@1",
      id: "dom-grw1",
      fields: { title: "Growth" },
    }),
  });
  assert.equal(putBr.status, 200);

  const diffRes = await req("/v1/branches/feature/diff");
  assert.equal(diffRes.status, 200);
  assert.equal(((await diffRes.json()) as unknown[]).length, 1);

  const mergeRes = await req("/v1/branches/feature/merge", { method: "POST" });
  assert.equal(mergeRes.status, 200);
  assert.deepEqual(((await mergeRes.json()) as { conflicts: unknown[] }).conflicts, []);

  // Merged record now visible on main.
  const getMerged = await req("/v1/records/product/domains/growth");
  assert.equal(getMerged.status, 200);
});

test("createArtifactsHandler: RFC 9110 If-Match, strict JSON validation, MIME stripping, 405, basePath boundary", async () => {
  const store = new SqlSpaceStore(makeCfSqlShim());
  const handler = createArtifactsHandler(store, {
    bearerToken: "tok-123",
    basePath: "/api",
  });

  const send = (url: string, init?: RequestInit) => {
    const headers = new Headers(init?.headers);
    if (!headers.has("authorization")) headers.set("authorization", "bearer tok-123");
    return handler(new Request(url, { ...init, headers }));
  };

  // basePath boundary: `/api2/v1/health` must NOT match `/api`.
  assert.equal((await send("https://artifacts.local/api2/v1/health")).status, 404);

  // Wrong HTTP method returns 405.
  assert.equal((await send("https://artifacts.local/api/v1/health", { method: "POST" })).status, 405);
  assert.equal((await send("https://artifacts.local/api/v1/meta", { method: "DELETE" })).status, 405);

  // Malformed URI encoding returns 400 (not 500).
  assert.equal((await send("https://artifacts.local/api/v1/records/%ZZ")).status, 400);

  // Strict JSON validation: POST /v1/blobs/gc with `{}` must return 400 (not wipe all blobs!).
  const upload = await send("https://artifacts.local/api/v1/blobs", {
    method: "POST",
    headers: { "content-type": "text/plain; charset=utf-8" },
    body: new Uint8Array([111, 107]),
  });
  assert.equal(upload.status, 201);
  const meta = (await upload.json()) as { digest: string; mime: string };
  assert.equal(meta.mime, "text/plain");

  const badGc = await send("https://artifacts.local/api/v1/blobs/gc", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({}),
  });
  assert.equal(badGc.status, 400);
  const listAfterBadGc = (await (
    await send("https://artifacts.local/api/v1/blobs")
  ).json()) as unknown[];
  assert.equal(listAfterBadGc.length, 1, "bad GC request must not delete blobs");

  // Malformed PUT record / branches / links bodies return 400.
  assert.equal(
    (
      await send("https://artifacts.local/api/v1/records/product/domains/x", {
        method: "PUT",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ key: "product/domains/x" }),
      })
    ).status,
    400,
  );
  assert.equal(
    (
      await send("https://artifacts.local/api/v1/branches", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ name: 42 }),
      })
    ).status,
    400,
  );
  assert.equal(
    (
      await send("https://artifacts.local/api/v1/query/links", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ root_id: "dom-aaaa", direction: "sideways" }),
      })
    ).status,
    400,
  );

  // RFC 9110 quoted If-Match works; empty If-Match is rejected with 400.
  await send("https://artifacts.local/api/v1/defs", {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(DEF_DOMAIN),
  });
  const rec = {
    key: "product/domains/quoted",
    shape: "product/domain@1",
    id: "dom-q111",
    fields: { title: "Quoted v1" },
  };
  const p1 = await send("https://artifacts.local/api/v1/records/product/domains/quoted", {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(rec),
  });
  const { rev } = (await p1.json()) as { rev: string };

  const emptyIfMatch = await send("https://artifacts.local/api/v1/records/product/domains/quoted", {
    method: "PUT",
    headers: { "content-type": "application/json", "if-match": "   " },
    body: JSON.stringify({ ...rec, fields: { title: "Bad" } }),
  });
  assert.equal(emptyIfMatch.status, 400);

  const quotedIfMatch = await send("https://artifacts.local/api/v1/records/product/domains/quoted", {
    method: "PUT",
    headers: { "content-type": "application/json", "if-match": `"${rev}"` },
    body: JSON.stringify({ ...rec, fields: { title: "Quoted v2" } }),
  });
  assert.equal(quotedIfMatch.status, 200);

  // Invalid definition version segment (e.g. `1abc`) returns 400.
  assert.equal((await send("https://artifacts.local/api/v1/defs/product/domain/1abc")).status, 400);

  // Malformed PUT /v1/defs payloads are rejected with 400 and never poison definitions.
  for (const badDef of [
    { namespace: 123, name: "doc", version: 1, id_prefix: "doc", path: "docs/{id}" },
    {
      namespace: "ns",
      name: "doc",
      version: 1,
      id_prefix: "doc",
      path: "docs/{id}",
      body: { sections: "bad" },
    },
    {
      namespace: "ns",
      name: "doc",
      version: 2,
      id_prefix: "doc",
      path: "docs/{id}",
      migration: { from: -1 },
    },
    {
      namespace: "ns",
      name: "doc",
      version: 1,
      id_prefix: "doc",
      path: "docs/{id}",
      fields: { status: { type: "enum", values: "abc" } },
    },
  ]) {
    const res = await send("https://artifacts.local/api/v1/defs", {
      method: "PUT",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(badDef),
    });
    assert.equal(res.status, 400);
  }
});

