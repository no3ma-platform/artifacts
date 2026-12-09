# Artifacts (`artifacts` / `@no3ma/artifacts`)

[crates.io](https://crates.io/crates/artifacts) · [docs.rs](https://docs.rs/artifacts) · [Releases](https://github.com/no3ma-platform/artifacts/releases) · [CI](https://github.com/no3ma-platform/artifacts/actions/workflows/ci.yml) · [no3ma](https://no3ma.com)

**AI-first structured storage for living human-and-agent knowledge** — typed, versioned, cross-linked records with lazy migration, crisp search, Dolt-style branching, and replaceable backends behind one clean CLI, Rust crate, and zero-dependency TypeScript runtime.

## Why Artifacts

Most knowledge stores force a false choice: loose Markdown files that drift without validation, or heavy databases that lock humans and coding agents out of Git diffs and plain-text workflows.

Artifacts separates **what a record means** from **where it lives**:

- **Immutable versioned definitions:** Past schema versions live alongside the latest (`decision@1`, `decision@2`). Mixed versions coexist and validate honestly against their own declared version.
- **Lazy migration + read-time projection:** Deterministic upcasters (`rename`, `default`, `drop`, `map_enum`, `wrap_list`) power both `artifacts migrate` and uniform `--as-latest` reads/searches without rewriting untouched records; semantic changes carry prose notes for agents.
- **Typed foreign keys & inline `[[id|title]]` links:** Collision-free short-ids, graph/backlink traversal, stale-label refresh (`--fix-labels`), and post-merge FK constraint checks.
- **Hybrid structured + prose records:** Typed fields alongside addressable Markdown `## <Section>` blocks (`--section` replace or `--append`), compiled to standard Draft 2020-12 JSON Schema (`artifacts def <type> --json-schema`).
- **Replaceable storage mounts:** Bind namespaces to Git-friendly files (`directory`, `colocated`, `single-file`, `jsonl` in YAML/Markdown/JSON/TOML), bundled SQLite + FTS5, or a remote HTTP v1 API (including Cloudflare Workers Durable Objects) — and `artifacts sync` across any pair.
- **Built-in stdio MCP server:** `artifacts mcp` exposes definitions, search, graph links, typed reads/writes, checks, diffs, and revisions directly to coding agents with zero async runtime overhead.

## Install

### Rust CLI & crate (`crates.io`)

```bash
# Install the standalone CLI binary
cargo install artifacts

# Or add the library crate to Cargo.toml
cargo add artifacts
```

Prebuilt macOS and Linux binaries are attached to [GitHub Releases](https://github.com/no3ma-platform/artifacts/releases).

Optional Cargo features (all enabled by default): `sqlite` (bundled SQLite + FTS5), `mcp` (stdio JSON-RPC 2.0 MCP server), `http` (sync `HttpStore` client). With `default-features = false`, only the core kernel and filesystem backend are compiled (dropping bundled SQLite, MCP, and TLS/HTTP dependencies).

### TypeScript / Cloudflare Workers (`npm`)

_`@no3ma/artifacts` is publishing to npm soon — available from source in [`ts/`](ts/) today._

```bash
npm install @no3ma/artifacts
```

Zero runtime dependencies. Works in Cloudflare Workers (including Durable Object SQLite + FTS5 via `SqlSpaceStore`), Node >= 22.18, Deno, and Bun.

## Quick start (CLI)

### 1. Define a schema & workspace (`artifacts.yml`)

Create `.artifacts/defs/decision@1.yml`:

```yaml
namespace: product
name: decision
version: 1
id_prefix: dec
path: "decisions/{slug}"
fields:
  title: { type: string, required: true }
  status: { type: enum, values: [proposed, accepted, superseded], default: proposed }
body:
  sections:
    - { name: Rationale, mode: replace }
```

Bind mounts in `artifacts.yml` (mixing Git-friendly files, SQLite, and remote APIs):

```yaml
version: 1
definitions:
  - .artifacts/defs
blobs:
  backend: fs
  root: .artifacts/blobs
mounts:
  - match: "code/anchor"
    backend: fs
    layout: colocated
    pattern: "code/**/anchor.yml"
  - match: "product/decision"
    backend: fs
    layout: directory
    root: docs/decisions
    format: md
  - match: "product/event"
    backend: fs
    layout: jsonl
    file: docs/events.jsonl
  - match: "lab/*"
    backend: sqlite
    file: .artifacts/lab.sqlite
  - match: "shared/*"
    backend: api
    url: https://api.example.com/artifacts
    token_env: ARTIFACTS_TOKEN
```

Create, search, and validate artifacts:

```bash
artifacts new product/decision decisions/local-first \
  title="Local-first storage" status=accepted \
  --body $'## Rationale\nKeep Git diffs clean and fast.'
artifacts search "Git diffs" --as-latest
artifacts check
```

### 2. Standalone SQLite store (`--db`) & remote HTTP API (`--api`)

Sync a workspace into a standalone SQLite database or remote HTTP v1 API (definitions, records, and blobs travel together), then branch and merge directly:

```bash
artifacts sync --from fs:./artifacts.yml --to sqlite:.artifacts/knowledge.db
artifacts --db .artifacts/knowledge.db search "Git diffs"

ARTIFACTS_TOKEN=... artifacts sync \
  --from fs:./artifacts.yml \
  --to https://api.example.com/artifacts

ARTIFACTS_TOKEN=... artifacts --api https://api.example.com/artifacts branch create proposal
ARTIFACTS_TOKEN=... artifacts --api https://api.example.com/artifacts --branch proposal \
  set product/decisions/local-first status=proposed
ARTIFACTS_TOKEN=... artifacts --api https://api.example.com/artifacts branch merge proposal
```

## CLI reference

Global options: `[--config <path> | --db <path> | --api <url>] [--token-env <VAR>] [--branch <name>] [--json]`

| Command | Purpose |
| --- | --- |
| `defs [--ns <ns>]` | List registered artifact definitions and versions |
| `def <type>[@<ver>] [--example \| --json-schema]` | Inspect a definition, render a valid example, or emit Draft 2020-12 JSON Schema |
| `ls [<type>] [--where k=v]... [--behind] [--ns <ns>]` | List artifacts across configured mounts |
| `get <ref> [<field-path>] [--as-latest]` | Read an artifact, field, or `section:<Name>` by short-id, key, or suffix |
| `search [<text>] [--type <t>] [--where k=v]... [--links-to <ref> \| --backlinks <ref>] [--linked-from <ref>] [--ns <ns>] [--as-latest]` | Full-text, structured, and graph search |
| `links <ref> [--in \| --out \| --both] [--depth N]` | Traverse incoming and/or outgoing link graph |
| `new <type> [<path>] [k=v]... [--body <text> \| --body-file <file>]` | Create a new artifact against the latest definition version |
| `set <ref> [k=v]... [--unset <field>] [--section <name>=<text>] [--append <name>=<text>] [--base <rev>] [--dry-run]` | Patch fields or Markdown sections with optional CAS guard |
| `rm <ref> [--force]` | Remove an artifact (blocks on incoming FKs unless `--force`) |
| `check [--strict-versions] [--fix-labels]` | Validate records, FKs, blobs, and version drift |
| `diff (--def <t>@<v1>..<v2> \| <ref1> <ref2> \| <ref> --from <rev> --to <rev>)` | Semantic field/section diffs across definitions, records, or revisions |
| `migrate [<type>\|<ref>] [--dry-run] [--plan]` | Apply deterministic upcasts and report semantic migrations |
| `blob <put \| get \| ls \| gc>` | Manage content-addressed SHA-256 blobs |
| `export` / `import` | Portable JSON bundle export and import |
| `sync --from <spec> --to <spec> [--dry-run] [--delete]` | Sync definitions, records, and blobs across FS, SQLite, and HTTP API stores |
| `log <ref>` | Show revision history on revision-tracked backends |
| `branch [ls \| create \| diff \| merge]` | Dolt-style isolated working branches on SQLite and HTTP API backends |
| `mcp` | Run the built-in stdio JSON-RPC 2.0 MCP server |

## MCP server setup

Point any MCP-compatible client (Claude Code, Cursor, Codex, etc.) at `artifacts mcp`:

```json
{
  "mcpServers": {
    "artifacts": {
      "command": "artifacts",
      "args": ["--config", "/path/to/artifacts.yml", "mcp"]
    }
  }
}
```

## TypeScript & Cloudflare Workers usage

`@no3ma/artifacts` exposes four clean ESM subpath exports:

- `@no3ma/artifacts` — full package (core + stores + HTTP router)
- `@no3ma/artifacts/core` — pure zero-I/O kernel (keys, definitions, JSON Schema, upcasters, validation, 3-way merge, semantic diff, search)
- `@no3ma/artifacts/store` — `ArtifactEngine`, `MemoryStore`, and Cloudflare Durable Object `SqlSpaceStore` (SQLite + FTS5)
- `@no3ma/artifacts/http` — Web Fetch API (`Request -> Promise<Response>`) v1 router (`createArtifactsHandler`)

Mount the v1 HTTP API directly inside a Cloudflare Durable Object:

```ts
import { SqlSpaceStore, createArtifactsHandler } from "@no3ma/artifacts";

// `tablePrefix` isolates Artifacts' SQLite tables inside a shared Durable Object.
const store = new SqlSpaceStore(
  {
    run: (query, params) => ctx.storage.sql.exec(query, ...params).toArray(),
    transaction: (fn) => ctx.storage.transactionSync(fn),
  },
  { tablePrefix: "art_" },
);

const handleArtifacts = createArtifactsHandler(store, {
  basePath: "/artifacts",
});

// Inside your Durable Object fetch / RPC method:
const response = await handleArtifacts(request);
```

## Rust library usage

```rust
use artifacts::store::sqlite::SqliteStore;
use artifacts::store::ArtifactEngine;
use artifacts::core::query::Query;

let store = SqliteStore::open_in_memory()?;
let engine = ArtifactEngine::new(store);
let matches = engine.search(&Query::default())?;
```

## Cross-language conformance

Both the Rust crate and `@no3ma/artifacts` run the same language-neutral JSON fixture suite in `conformance/` (`keys_and_ids.json`, `mixed_versions_and_upcast.json`, `links_merge_and_diff.json`) plus cross-language Rust `HttpStore` <-> TypeScript `createArtifactsHandler` E2E tests to guarantee byte-for-byte parity.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
