//! `artifacts` — AI-first structured storage for living human-and-agent knowledge.
//!
//! - [`core`]: pure zero-I/O kernel (versioned definitions, JSON Schema compiler,
//!   lazy upcasting & read-time projection, hybrid structured+Markdown records,
//!   version-honest validation, FK + post-merge constraint checks, 3-way merge,
//!   semantic diffs, and structured/full-text/graph search).
//! - [`config`]: storage-agnostic workspace mount wiring (`artifacts.yml`).
//! - [`store`]: minimal `ArtifactStore` seam, unified `ArtifactEngine`, blobs,
//!   filesystem backend (`directory`, `colocated`, `single-file`, `jsonl`),
//!   bundled SQLite + FTS5 backend, sync HTTP API backend (`HttpStore`), and mixed-mount `WorkspaceStore`.
//! - [`mcp`]: zero-async sync stdio JSON-RPC 2.0 MCP server powered by compiled JSON Schemas.
//! - [`cli`]: hand-rolled, sub-10ms CLI runner shared by standalone and embedded CLIs.

pub mod cli;
pub mod config;
pub mod core;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod store;
