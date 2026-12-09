import type { ArtifactDefinition } from "./core/definition.ts";
import { parseCanonicalKey } from "./core/key.ts";
import { type LinkDirection, type Query, traverseLinks } from "./core/query.ts";
import type { ArtifactRecord } from "./core/record.ts";
import { constantTimeEqual } from "./core/sha256.ts";
import { ArtifactEngine } from "./store/engine.ts";
import {
  type ArtifactStore,
  StoreError,
  isBlobInventory,
  isBranchableStore,
  isQueryBackend,
  isRevisionLog,
} from "./store/types.ts";

export interface ArtifactsHandlerOptions {
  /** Optional static bearer token required in `Authorization: Bearer <token>`. */
  bearerToken?: string | null;
  /** Optional URL path prefix stripped before matching `/v1/...` routes (e.g. `"/api/artifacts"`). */
  basePath?: string;
}

const UINT_RE = /^[0-9]+$/;
const BEARER_RE = /^bearer\s+(.+)$/i;

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json; charset=utf-8" },
  });
}

function methodNotAllowed(): Response {
  return jsonResponse({ error: { kind: "invalid", message: "method not allowed" } }, 405);
}

function errorResponse(err: unknown): Response {
  if (err instanceof StoreError) {
    let status = 500;
    switch (err.kind) {
      case "not_found":
        status = 404;
        break;
      case "conflict":
      case "merge_conflict":
        status = 409;
        break;
      case "validation":
        status = 422;
        break;
      case "invalid":
        status = 400;
        break;
      case "io":
        status = 500;
        break;
    }
    const payload: Record<string, unknown> = {
      kind: err.kind,
      message: err.message,
    };
    if (err.key !== undefined) payload.key = err.key;
    if (err.expected !== undefined) payload.expected = err.expected;
    if (err.actual !== undefined) payload.actual = err.actual;
    if (err.issues !== undefined) payload.issues = err.issues;
    if (err.conflicts !== undefined) payload.conflicts = err.conflicts;
    return jsonResponse({ error: payload }, status);
  }
  const message = err instanceof Error ? err.message : String(err);
  return jsonResponse({ error: { kind: "io", message } }, 500);
}

function decodeUriPart(raw: string): string {
  try {
    return decodeURIComponent(raw);
  } catch {
    throw StoreError.invalid(`malformed percent-encoding in '${raw}'`);
  }
}

function decodeCanonicalPath(encoded: string): string {
  const decoded = encoded.split("/").map(decodeUriPart).join("/");
  try {
    return parseCanonicalKey(decoded);
  } catch (e) {
    throw StoreError.invalid((e as Error).message);
  }
}

/** Parses an RFC 9110 `If-Match` header, unquoting `"..."` / `W/"..."` and rejecting empty headers. */
function parseIfMatch(raw: string | null): string | null {
  if (raw === null) return null;
  let s = raw.trim();
  if (!s) {
    throw StoreError.invalid("If-Match header must not be empty");
  }
  if (s.startsWith("W/") || s.startsWith("w/")) {
    s = s.slice(2).trim();
  }
  if (s.length >= 2 && s.startsWith('"') && s.endsWith('"')) {
    s = s.slice(1, -1);
  }
  if (!s) {
    throw StoreError.invalid("If-Match header must not be empty");
  }
  return s;
}

function extractMimeType(contentType: string | null): string {
  if (!contentType) return "application/octet-stream";
  const media = contentType.split(";")[0]?.trim();
  return media || "application/octet-stream";
}

function isPlainObject(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

async function readJsonObject(req: Request): Promise<Record<string, unknown>> {
  let raw: unknown;
  try {
    raw = await req.json();
  } catch {
    throw StoreError.invalid("invalid JSON request body");
  }
  if (!isPlainObject(raw)) {
    throw StoreError.invalid("JSON request body must be an object");
  }
  return raw;
}

function validateRecordPayload(obj: Record<string, unknown>, urlKey: string): ArtifactRecord {
  if (typeof obj.key !== "string") {
    throw StoreError.invalid("record 'key' must be a string");
  }
  if (obj.key !== urlKey) {
    throw StoreError.invalid(`record key '${obj.key}' does not match URL key '${urlKey}'`);
  }
  if (typeof obj.shape !== "string") {
    throw StoreError.invalid("record 'shape' must be a string");
  }
  if (typeof obj.id !== "string") {
    throw StoreError.invalid("record 'id' must be a string");
  }
  const fields = obj.fields === undefined ? {} : obj.fields;
  if (!isPlainObject(fields)) {
    throw StoreError.invalid("record 'fields' must be a JSON object");
  }
  if (obj.body !== undefined && obj.body !== null && typeof obj.body !== "string") {
    throw StoreError.invalid("record 'body' must be a string or null");
  }
  if (obj.rev !== undefined && obj.rev !== null && typeof obj.rev !== "string") {
    throw StoreError.invalid("record 'rev' must be a string or null");
  }
  return {
    key: obj.key,
    shape: obj.shape,
    id: obj.id,
    fields,
    body: obj.body ?? null,
    rev: obj.rev ?? null,
  };
}

function validateQueryPayload(obj: Record<string, unknown>): Query {
  const optStr = (name: string): string | null | undefined => {
    const v = obj[name];
    if (v === undefined || v === null) return v;
    if (typeof v !== "string") throw StoreError.invalid(`query '${name}' must be a string`);
    return v;
  };
  const optBool = (name: string): boolean | undefined => {
    const v = obj[name];
    if (v === undefined) return undefined;
    if (typeof v !== "boolean") throw StoreError.invalid(`query '${name}' must be a boolean`);
    return v;
  };
  let where_eq: Array<[string, string]> | undefined;
  if (obj.where_eq !== undefined && obj.where_eq !== null) {
    if (!Array.isArray(obj.where_eq)) {
      throw StoreError.invalid("query 'where_eq' must be an array of [field, value] pairs");
    }
    where_eq = obj.where_eq.map((pair) => {
      if (
        !Array.isArray(pair) ||
        pair.length !== 2 ||
        typeof pair[0] !== "string" ||
        typeof pair[1] !== "string"
      ) {
        throw StoreError.invalid("each 'where_eq' entry must be a [string, string] pair");
      }
      return [pair[0], pair[1]] as [string, string];
    });
  }
  return {
    text: optStr("text"),
    namespace: optStr("namespace"),
    artifact_type: optStr("artifact_type"),
    where_eq,
    behind_only: optBool("behind_only"),
    links_to: optStr("links_to"),
    linked_from: optStr("linked_from"),
    as_latest: optBool("as_latest"),
  };
}

async function resolveBranchStore(
  rootStore: ArtifactStore,
  branch: string | null,
): Promise<ArtifactStore> {
  if (!branch) return rootStore;
  if (!isBranchableStore(rootStore) || typeof rootStore.withBranch !== "function") {
    throw StoreError.invalid("store does not support branches");
  }
  return rootStore.withBranch(branch);
}

/**
 * Web-standard Fetch API (`Request -> Promise<Response>`) HTTP router for the v1 Artifacts API.
 * Runs identically in Cloudflare Workers, Deno, Bun, and Node, and interoperates directly with
 * the Rust `HttpStore` backend.
 */
export function createArtifactsHandler(
  rootStore: ArtifactStore,
  opts?: ArtifactsHandlerOptions,
): (request: Request) => Promise<Response> {
  const prefix = (opts?.basePath ?? "").replace(/\/+$/, "");
  const expectedToken = opts?.bearerToken ?? null;

  return async (request: Request): Promise<Response> => {
    try {
      const url = new URL(request.url);
      let pathname = url.pathname;
      if (prefix) {
        if (pathname === prefix) {
          pathname = "/";
        } else if (pathname.startsWith(`${prefix}/`)) {
          pathname = pathname.slice(prefix.length);
        } else {
          return jsonResponse(
            { error: { kind: "not_found", message: `route not found: ${pathname}` } },
            404,
          );
        }
      }

      if (pathname === "/v1/health") {
        if (request.method !== "GET") return methodNotAllowed();
        return jsonResponse({ ok: true });
      }

      if (expectedToken !== null) {
        const auth = request.headers.get("authorization") ?? "";
        const m = BEARER_RE.exec(auth.trim());
        const provided = m ? m[1]!.trim() : "";
        if (!provided || !constantTimeEqual(provided, expectedToken)) {
          return jsonResponse(
            { error: { kind: "unauthorized", message: "missing or invalid bearer token" } },
            401,
          );
        }
      }

      const branch = url.searchParams.get("branch");
      const store = await resolveBranchStore(rootStore, branch);

      // GET /v1/meta?namespace=...
      if (pathname === "/v1/meta") {
        if (request.method !== "GET") return methodNotAllowed();
        const ns = url.searchParams.get("namespace");
        return jsonResponse(await store.listMeta(ns));
      }

      // /v1/records/<canonical-key>
      if (pathname.startsWith("/v1/records/")) {
        const key = decodeCanonicalPath(pathname.slice("/v1/records/".length));
        if (request.method === "GET") {
          const rec = await store.get(key);
          if (!rec) throw StoreError.notFound(key);
          return jsonResponse(rec);
        }
        if (request.method === "PUT") {
          const obj = await readJsonObject(request);
          const rec = validateRecordPayload(obj, key);
          const expectedRev = parseIfMatch(request.headers.get("if-match"));
          const rev = await store.put(rec, expectedRev);
          return jsonResponse({ rev });
        }
        if (request.method === "DELETE") {
          const expectedRev = parseIfMatch(request.headers.get("if-match"));
          await store.delete(key, expectedRev);
          return new Response(null, { status: 204 });
        }
        return methodNotAllowed();
      }

      // /v1/defs and /v1/defs/<ns>/<name>/<ver>
      if (pathname === "/v1/defs") {
        if (request.method === "GET") {
          return jsonResponse(await store.listDefs());
        }
        if (request.method === "PUT") {
          const obj = await readJsonObject(request);
          await store.putDef(obj as unknown as ArtifactDefinition);
          return jsonResponse({ ok: true }, 201);
        }
        return methodNotAllowed();
      }
      if (pathname.startsWith("/v1/defs/")) {
        if (request.method !== "GET") return methodNotAllowed();
        const parts = pathname.slice("/v1/defs/".length).split("/");
        if (parts.length !== 3) {
          throw StoreError.invalid("expected /v1/defs/<namespace>/<name>/<version>");
        }
        const ns = decodeUriPart(parts[0]!);
        const name = decodeUriPart(parts[1]!);
        const verStr = decodeUriPart(parts[2]!);
        if (!UINT_RE.test(verStr)) {
          throw StoreError.invalid(`invalid definition version '${verStr}'`);
        }
        const ver = Number(verStr);
        if (!Number.isSafeInteger(ver) || ver < 1 || ver > 0xffffffff) {
          throw StoreError.invalid(`invalid definition version '${verStr}'`);
        }
        const def = await store.getDef(ns, name, ver);
        if (!def) throw StoreError.notFound(`${ns}/${name}@${ver}`);
        return jsonResponse(def);
      }

      // /v1/blobs, /v1/blobs/gc, /v1/blobs/<digest>
      if (pathname === "/v1/blobs") {
        if (request.method === "POST") {
          const mime = extractMimeType(request.headers.get("content-type"));
          const bytes = new Uint8Array(await request.arrayBuffer());
          const meta = await store.putBlob(bytes, mime);
          return jsonResponse(meta, 201);
        }
        if (request.method === "GET") {
          if (!isBlobInventory(store)) {
            return jsonResponse(
              { error: { kind: "unsupported", message: "store does not support blob inventory" } },
              501,
            );
          }
          return jsonResponse(await store.listBlobs());
        }
        return methodNotAllowed();
      }
      if (pathname === "/v1/blobs/gc") {
        if (request.method !== "POST") return methodNotAllowed();
        if (!isBlobInventory(store)) {
          return jsonResponse(
            { error: { kind: "unsupported", message: "store does not support blob gc" } },
            501,
          );
        }
        const body = await readJsonObject(request);
        if (
          !Array.isArray(body.referenced) ||
          !body.referenced.every((item) => typeof item === "string")
        ) {
          throw StoreError.invalid("'referenced' must be an array of blob digest strings");
        }
        const removed = await store.gcBlobs(new Set(body.referenced as string[]));
        return jsonResponse({ removed });
      }
      if (pathname.startsWith("/v1/blobs/")) {
        if (request.method !== "GET") return methodNotAllowed();
        const digest = decodeUriPart(pathname.slice("/v1/blobs/".length));
        const found = await store.getBlob(digest);
        if (!found) throw StoreError.notFound(digest);
        const bodyCopy = new Uint8Array(found.bytes.byteLength);
        bodyCopy.set(found.bytes);
        return new Response(bodyCopy, {
          status: 200,
          headers: {
            "content-type": found.meta.mime,
            "x-blob-digest": found.meta.digest,
            "x-blob-size": String(found.meta.size),
          },
        });
      }

      // POST /v1/query/search
      if (pathname === "/v1/query/search") {
        if (request.method !== "POST") return methodNotAllowed();
        const query = validateQueryPayload(await readJsonObject(request));
        if (isQueryBackend(store)) {
          return jsonResponse(await store.searchNative(query));
        }
        const engine = new ArtifactEngine(store);
        return jsonResponse(await engine.search(query));
      }

      // POST /v1/query/links
      if (pathname === "/v1/query/links") {
        if (request.method !== "POST") return methodNotAllowed();
        const body = await readJsonObject(request);
        if (typeof body.root_id !== "string" || !body.root_id.trim()) {
          throw StoreError.invalid("'root_id' must be a non-empty string");
        }
        const rawDir = body.direction ?? "both";
        if (rawDir !== "in" && rawDir !== "out" && rawDir !== "both") {
          throw StoreError.invalid("'direction' must be 'in', 'out', or 'both'");
        }
        const direction: LinkDirection = rawDir;
        let maxDepth = 1;
        if (body.max_depth !== undefined) {
          if (
            typeof body.max_depth !== "number" ||
            !Number.isInteger(body.max_depth) ||
            body.max_depth < 0 ||
            body.max_depth > 100
          ) {
            throw StoreError.invalid("'max_depth' must be an integer between 0 and 100");
          }
          maxDepth = body.max_depth;
        }
        if (isQueryBackend(store)) {
          return jsonResponse(await store.linksNative(body.root_id, direction, maxDepth));
        }
        const engine = new ArtifactEngine(store);
        const reg = await engine.loadRegistry();
        const records = await engine.loadAll();
        return jsonResponse(traverseLinks(reg, records, body.root_id, direction, maxDepth));
      }

      // GET /v1/log/<canonical-key>
      if (pathname.startsWith("/v1/log/")) {
        if (request.method !== "GET") return methodNotAllowed();
        if (!isRevisionLog(store)) {
          return jsonResponse(
            { error: { kind: "unsupported", message: "store does not support revision log" } },
            501,
          );
        }
        const key = decodeCanonicalPath(pathname.slice("/v1/log/".length));
        return jsonResponse(await store.log(key));
      }

      // GET /v1/revisions/<canonical-key>?rev=<rev>
      if (pathname.startsWith("/v1/revisions/")) {
        if (request.method !== "GET") return methodNotAllowed();
        if (!isRevisionLog(store)) {
          return jsonResponse(
            { error: { kind: "unsupported", message: "store does not support revision log" } },
            501,
          );
        }
        const key = decodeCanonicalPath(pathname.slice("/v1/revisions/".length));
        const rev = url.searchParams.get("rev");
        if (!rev) throw StoreError.invalid("missing 'rev' query parameter");
        const rec = await store.getAt(key, rev);
        if (!rec) throw StoreError.notFound(`${key}@${rev}`);
        return jsonResponse(rec);
      }

      // /v1/branches, /v1/branches/<name>/diff, /v1/branches/<name>/merge
      if (pathname === "/v1/branches") {
        if (!isBranchableStore(store)) {
          return jsonResponse(
            { error: { kind: "unsupported", message: "store does not support branches" } },
            501,
          );
        }
        if (request.method === "GET") {
          return jsonResponse(await store.branchList());
        }
        if (request.method === "POST") {
          const body = await readJsonObject(request);
          if (typeof body.name !== "string" || !body.name) {
            throw StoreError.invalid("branch 'name' must be a non-empty string");
          }
          if (body.from !== undefined && body.from !== null && typeof body.from !== "string") {
            throw StoreError.invalid("branch 'from' must be a string or null");
          }
          await store.branchCreate(body.name, (body.from as string | null | undefined) ?? null);
          return jsonResponse({ ok: true }, 201);
        }
        return methodNotAllowed();
      }
      if (pathname.startsWith("/v1/branches/")) {
        if (!isBranchableStore(store)) {
          return jsonResponse(
            { error: { kind: "unsupported", message: "store does not support branches" } },
            501,
          );
        }
        const tail = pathname.slice("/v1/branches/".length);
        if (tail.endsWith("/diff")) {
          if (request.method !== "GET") return methodNotAllowed();
          const name = decodeUriPart(tail.slice(0, -"/diff".length));
          return jsonResponse(await store.branchDiff(name));
        }
        if (tail.endsWith("/merge")) {
          if (request.method !== "POST") return methodNotAllowed();
          const name = decodeUriPart(tail.slice(0, -"/merge".length));
          const conflicts = await store.branchMerge(name);
          return jsonResponse({ conflicts });
        }
      }

      return jsonResponse(
        { error: { kind: "not_found", message: `route not found: ${pathname}` } },
        404,
      );
    } catch (err) {
      return errorResponse(err);
    }
  };
}
