#!/usr/bin/env node
import { execFileSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const pkgRoot = resolve(dirname(fileURLToPath(import.meta.url)), "../..");
const distDir = join(pkgRoot, "dist");

function findTscScript(startDir) {
  let dir = startDir;
  while (true) {
    const script = join(dir, "node_modules", "typescript", "bin", "tsc");
    if (existsSync(script)) return script;
    const parent = dirname(dir);
    if (parent === dir) return null;
    dir = parent;
  }
}

function walk(dir, out = []) {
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

rmSync(distDir, { recursive: true, force: true });

const tscScript = findTscScript(pkgRoot);
const tscArgs = ["-p", join(pkgRoot, "tsconfig.build.json")];
if (tscScript) {
  execFileSync(process.execPath, [tscScript, ...tscArgs], {
    cwd: pkgRoot,
    stdio: "inherit",
  });
} else {
  execFileSync("tsc", tscArgs, {
    cwd: pkgRoot,
    stdio: "inherit",
    shell: process.platform === "win32",
  });
}

// Rewrite relative `.ts` specifiers in emitted `.d.ts` files to `.js` so declaration
// resolution succeeds across all TypeScript versions (4.7–7.x) and moduleResolution modes
// (NodeNext, Node16, Bundler) without requiring `allowImportingTsExtensions`.
const RELATIVE_TS_SPECIFIER =
  /(\b(?:from|import)\s*\(?\s*["'])(\.\.?\/[^"']+?)\.ts(["']\s*\)?)/g;

const files = walk(distDir);
for (const file of files) {
  if (file.endsWith(".d.ts")) {
    const before = readFileSync(file, "utf8");
    const after = before.replace(RELATIVE_TS_SPECIFIER, "$1$2.js$3");
    if (after !== before) {
      writeFileSync(file, after, "utf8");
    }
  }
  if (file.endsWith(".js") || file.endsWith(".d.ts")) {
    const content = readFileSync(file, "utf8");
    RELATIVE_TS_SPECIFIER.lastIndex = 0;
    const match = RELATIVE_TS_SPECIFIER.exec(content);
    if (match) {
      throw new Error(
        `build.mjs: unresolved relative .ts specifier in ${file}: ${match[0]}`,
      );
    }
  }
}
