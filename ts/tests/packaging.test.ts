import assert from "node:assert/strict";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

const pkgRoot = resolve(dirname(fileURLToPath(import.meta.url)), "../..");
const distDir = join(pkgRoot, "dist");

function walk(dir: string, out: string[] = []): string[] {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, entry.name);
    if (entry.isDirectory()) {
      walk(full, out);
    } else if (entry.isFile()) {
      out.push(full);
    }
  }
  return out;
}

test("package.json exports and metadata are publish-ready for npm", () => {
  const pkg = JSON.parse(readFileSync(join(pkgRoot, "package.json"), "utf8")) as {
    name: string;
    private: boolean;
    type: string;
    sideEffects: boolean;
    main: string;
    types: string;
    publishConfig?: { access?: string };
    exports: Record<string, { types: string; import: string }>;
    files: string[];
  };

  assert.equal(pkg.name, "@no3ma/artifacts");
  assert.equal(pkg.private, false);
  assert.equal(pkg.type, "module");
  assert.equal(pkg.sideEffects, false);
  assert.equal(pkg.publishConfig?.access, "public");
  assert.ok(existsSync(resolve(pkgRoot, pkg.main)), `missing main: ${pkg.main}`);
  assert.ok(existsSync(resolve(pkgRoot, pkg.types)), `missing types: ${pkg.types}`);

  for (const required of ["dist", "conformance", "LICENSE-APACHE", "LICENSE-MIT", "README.md"]) {
    assert.ok(pkg.files.includes(required), `files[] missing ${required}`);
  }

  for (const [subpath, target] of Object.entries(pkg.exports)) {
    assert.ok(
      target.import.startsWith("./dist/") && target.import.endsWith(".js"),
      `export ${subpath}.import must point to ./dist/*.js`,
    );
    assert.ok(
      target.types.startsWith("./dist/") && target.types.endsWith(".d.ts"),
      `export ${subpath}.types must point to ./dist/*.d.ts`,
    );
    assert.ok(existsSync(resolve(pkgRoot, target.import)), `missing ${target.import}`);
    assert.ok(existsSync(resolve(pkgRoot, target.types)), `missing ${target.types}`);
  }
});

test("compiled dist/ contains zero relative .ts import/export specifiers", () => {
  const files = walk(distDir).filter((f) => f.endsWith(".js") || f.endsWith(".d.ts"));
  assert.ok(files.length >= 20, `expected compiled dist files, got ${files.length}`);

  const relTs = /\b(?:from|import)\s*\(?\s*["']\.\.?\/[^"']+?\.ts["']/;
  for (const file of files) {
    const content = readFileSync(file, "utf8");
    const match = relTs.exec(content);
    assert.equal(match, null, `unexpected relative .ts specifier in ${file}: ${match?.[0]}`);
  }
});

test("compiled dist/ ESM entrypoints load and execute cleanly in Node", async () => {
  const rootMod = await import(pathToFileURL(join(distDir, "index.js")).href);
  const coreMod = await import(pathToFileURL(join(distDir, "core/index.js")).href);
  const storeMod = await import(pathToFileURL(join(distDir, "store/index.js")).href);
  const httpMod = await import(pathToFileURL(join(distDir, "http.js")).href);

  const key = coreMod.parseCanonicalKey("product/decisions/local-first");
  assert.equal(key, "product/decisions/local-first");

  const store = new storeMod.MemoryStore();
  const handler = httpMod.createArtifactsHandler(store);
  const resp = await handler(new Request("http://artifacts.test/v1/health"));
  assert.equal(resp.status, 200);
  const body = (await resp.json()) as { ok: boolean };
  assert.equal(body.ok, true);

  assert.equal(typeof rootMod.SqlSpaceStore, "function");
  assert.equal(typeof rootMod.createArtifactsHandler, "function");
});
