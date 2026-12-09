use crate::core::definition::{ArtifactDefinition, DefinitionRegistry};
use crate::core::diff::{diff_definitions, diff_records};
use crate::core::key::{CanonicalKey, ShapeRef};
use crate::core::migration::{MigrationKind, project_to_latest};
use crate::core::query::{LinkDirection, Query, resolve_ref};
use crate::core::record::{ArtifactRecord, parse_sections};
use crate::store::{
    ArtifactEngine, ArtifactPatch, ArtifactStore, BlobInventory, QueryBackend, RevisionLog,
    StoreError,
};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};

const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];

/// Runs the synchronous line-delimited JSON-RPC 2.0 MCP server on stdin/stdout.
pub fn run_stdio<S>(engine: &ArtifactEngine<S>) -> Result<(), String>
where
    S: ArtifactStore + BlobInventory + QueryBackend + RevisionLog,
{
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve(engine, stdin.lock(), stdout.lock())
}

/// Serves MCP JSON-RPC 2.0 requests line-by-line from `reader` to `writer`.
/// Exits cleanly on EOF or broken pipe.
pub fn serve<S, R, W>(
    engine: &ArtifactEngine<S>,
    mut reader: R,
    mut writer: W,
) -> Result<(), String>
where
    S: ArtifactStore + BlobInventory + QueryBackend + RevisionLog,
    R: BufRead,
    W: Write,
{
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("mcp stdin read error: {e}"))?;
        if n == 0 {
            return Ok(());
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(msg) => handle_request(engine, &msg),
            Err(e) => Some(rpc_error(
                Value::Null,
                -32700,
                &format!("parse error: {e}"),
                None,
            )),
        };
        if let Some(resp) = response {
            let encoded =
                serde_json::to_string(&resp).map_err(|e| format!("mcp serialize error: {e}"))?;
            if let Err(e) = writeln!(writer, "{encoded}").and_then(|()| writer.flush()) {
                if e.kind() == io::ErrorKind::BrokenPipe {
                    return Ok(());
                }
                return Err(format!("mcp stdout write error: {e}"));
            }
        }
    }
}

/// Handles a single parsed JSON-RPC 2.0 message, returning `None` for notifications.
pub fn handle_request<S>(engine: &ArtifactEngine<S>, msg: &Value) -> Option<Value>
where
    S: ArtifactStore + BlobInventory + QueryBackend + RevisionLog,
{
    let Some(obj) = msg.as_object() else {
        return Some(rpc_error(
            Value::Null,
            -32600,
            "invalid request: expected JSON object",
            None,
        ));
    };

    let id = obj.get("id").cloned();
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        let err_id = match id {
            Some(v @ (Value::String(_) | Value::Number(_))) => v,
            _ => Value::Null,
        };
        return Some(rpc_error(
            err_id,
            -32600,
            "invalid request: jsonrpc must be '2.0'",
            None,
        ));
    }

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        let err_id = match id {
            Some(v @ (Value::String(_) | Value::Number(_))) => v,
            _ => Value::Null,
        };
        return Some(rpc_error(
            err_id,
            -32600,
            "invalid request: missing string method",
            None,
        ));
    };

    // Notifications (omitted `id`) receive no response per JSON-RPC 2.0.
    let req_id = id?;
    if !matches!(req_id, Value::String(_) | Value::Number(_)) {
        return Some(rpc_error(
            Value::Null,
            -32600,
            "invalid request: id must be a string or number",
            None,
        ));
    }

    let params = match obj.get("params") {
        None | Some(Value::Null) => json!({}),
        Some(v @ Value::Object(_)) => v.clone(),
        Some(_) => {
            return Some(rpc_error(
                req_id,
                -32602,
                "invalid params: expected JSON object",
                None,
            ));
        }
    };

    match method {
        "initialize" => Some(rpc_ok(req_id, handle_initialize(&params))),
        "ping" => Some(rpc_ok(req_id, json!({}))),
        "tools/list" => Some(rpc_ok(req_id, handle_tools_list(engine))),
        "tools/call" => Some(handle_tools_call(engine, req_id, &params)),
        "resources/list" => match handle_resources_list(engine) {
            Ok(val) => Some(rpc_ok(req_id, val)),
            Err(e) => Some(rpc_error(req_id, -32603, &e.to_string(), None)),
        },
        "resources/read" => Some(handle_resources_read(engine, req_id, &params)),
        other => Some(rpc_error(
            req_id,
            -32601,
            &format!("method not found: '{other}'"),
            None,
        )),
    }
}

fn handle_initialize(params: &Value) -> Value {
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or(DEFAULT_PROTOCOL_VERSION);
    let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
        requested
    } else {
        DEFAULT_PROTOCOL_VERSION
    };
    json!({
        "protocolVersion": negotiated,
        "capabilities": {
            "tools": { "listChanged": false },
            "resources": { "subscribe": false, "listChanged": false }
        },
        "serverInfo": {
            "name": "artifacts",
            "version": env!("CARGO_PKG_VERSION")
        }
    })
}

fn handle_tools_list<S: ArtifactStore>(engine: &ArtifactEngine<S>) -> Value {
    let latest_defs: Vec<ArtifactDefinition> = engine
        .load_registry()
        .map(|reg| latest_definitions(&reg))
        .unwrap_or_default();

    let mut defs_map = Map::new();
    let mut type_names = Vec::new();
    for def in &latest_defs {
        let shape_key = def.shape_ref().to_string();
        defs_map.insert(shape_key, def.to_json_schema());
        type_names.push(format!("{}/{}", def.namespace, def.name));
    }

    let type_desc = if type_names.is_empty() {
        "Artifact type name (`Name` or `namespace/Name`).".to_string()
    } else {
        format!(
            "Artifact type name (`Name` or `namespace/Name`). Registered types: {}.",
            type_names.join(", ")
        )
    };

    let mut new_schema = json!({
        "type": "object",
        "properties": {
            "type": { "type": "string", "description": type_desc },
            "path": { "type": "string", "description": "Optional logical path override inside the namespace." },
            "fields": { "type": "object", "description": "Structured fields matching the latest definition schema (see $defs)." },
            "body": { "type": "string", "description": "Optional Markdown body content." }
        },
        "required": ["type"]
    });
    if !defs_map.is_empty()
        && let Some(obj) = new_schema.as_object_mut()
    {
        obj.insert("$defs".into(), Value::Object(defs_map.clone()));
    }

    let mut set_schema = json!({
        "type": "object",
        "properties": {
            "ref": { "type": "string", "description": "Artifact id, canonical key, logical path, or unique title." },
            "fields": { "type": "object", "description": "Fields to set or update (see $defs for registered schemas)." },
            "unset": { "type": "array", "items": { "type": "string" }, "description": "Field names to remove." },
            "sections": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Markdown sections to replace (section name -> body text)." },
            "append_sections": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Markdown sections to append to (section name -> text)." },
            "body": { "type": "string", "description": "Replace the entire Markdown body." },
            "base_rev": { "type": "string", "description": "Optional optimistic CAS revision guard." },
            "dry_run": { "type": "boolean", "description": "Preview validation and refreshed links without writing." }
        },
        "required": ["ref"]
    });
    if !defs_map.is_empty()
        && let Some(obj) = set_schema.as_object_mut()
    {
        obj.insert("$defs".into(), Value::Object(defs_map));
    }

    json!({
        "tools": [
            {
                "name": "artifacts_defs",
                "description": "List registered artifact definitions and versions.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "namespace": { "type": "string", "description": "Optional namespace filter." }
                    }
                }
            },
            {
                "name": "artifacts_def",
                "description": "Inspect an artifact definition and its compiled Draft 2020-12 JSON Schema.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "type": { "type": "string", "description": "Definition ref: Name, ns/Name, Name@ver, or ns/Name@ver." },
                        "json_schema": { "type": "boolean", "description": "When true, return only the compiled JSON Schema." }
                    },
                    "required": ["type"]
                }
            },
            {
                "name": "artifacts_ls",
                "description": "List artifacts across configured mounts with optional filters.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "namespace": { "type": "string" },
                        "type": { "type": "string" },
                        "where": { "type": "object", "additionalProperties": { "type": "string" } },
                        "behind": { "type": "boolean", "description": "Only return artifacts behind their latest definition version." }
                    }
                }
            },
            {
                "name": "artifacts_get",
                "description": "Read an artifact (or a specific field / section:<Name>) by id, canonical key, or unique title.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "ref": { "type": "string" },
                        "field": { "type": "string", "description": "Optional dot-path field or section:<Name>." },
                        "as_latest": { "type": "boolean", "description": "Project older schema versions to latest in memory." }
                    },
                    "required": ["ref"]
                }
            },
            {
                "name": "artifacts_search",
                "description": "Search artifacts across full-text fields, Markdown bodies, structured --where filters, and FK links.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "text": { "type": "string" },
                        "namespace": { "type": "string" },
                        "type": { "type": "string" },
                        "where": { "type": "object", "additionalProperties": { "type": "string" } },
                        "links_to": { "type": "string", "description": "Match records linking to this target ref/id." },
                        "linked_from": { "type": "string", "description": "Match records linked from this source ref/id." },
                        "behind": { "type": "boolean" },
                        "as_latest": { "type": "boolean" }
                    }
                }
            },
            {
                "name": "artifacts_links",
                "description": "Traverse incoming and/or outgoing typed FK and wiki-link edges around an artifact.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "ref": { "type": "string" },
                        "direction": { "type": "string", "enum": ["in", "out", "both"], "default": "both" },
                        "depth": { "type": "integer", "minimum": 1, "default": 1 }
                    },
                    "required": ["ref"]
                }
            },
            {
                "name": "artifacts_new",
                "description": "Create a new artifact validated against the latest definition version and graph FK constraints.",
                "inputSchema": new_schema
            },
            {
                "name": "artifacts_set",
                "description": "Patch fields or Markdown sections on an existing artifact with optional CAS guard and dry-run.",
                "inputSchema": set_schema
            },
            {
                "name": "artifacts_rm",
                "description": "Remove an artifact (refused when incoming FKs exist unless force=true).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "ref": { "type": "string" },
                        "force": { "type": "boolean", "default": false }
                    },
                    "required": ["ref"]
                }
            },
            {
                "name": "artifacts_check",
                "description": "Validate all artifacts against their declared schema versions, FK graph, blobs, and version drift.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "strict_versions": { "type": "boolean", "default": false },
                        "fix_labels": { "type": "boolean", "default": false }
                    }
                }
            },
            {
                "name": "artifacts_diff",
                "description": "Show semantic field/section diffs between two definitions, two records, or two revisions of a record.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "def_from": { "type": "string", "description": "Definition ref for schema diff start (e.g. product/decision@1)." },
                        "def_to": { "type": "string", "description": "Definition ref for schema diff end (e.g. product/decision@2)." },
                        "from_ref": { "type": "string", "description": "First artifact ref for two-record diff." },
                        "to_ref": { "type": "string", "description": "Second artifact ref for two-record diff." },
                        "ref": { "type": "string", "description": "Artifact ref for revision diff (requires from_rev and to_rev)." },
                        "from_rev": { "type": "string", "description": "Starting revision tag (or 'head')." },
                        "to_rev": { "type": "string", "description": "Ending revision tag (or 'head')." }
                    }
                }
            },
            {
                "name": "artifacts_migrate",
                "description": "Upgrade deterministic behind records to latest definition versions and report semantic migrations.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "filter": { "type": "string", "description": "Optional record ref, id, or type name filter." },
                        "dry_run": { "type": "boolean", "default": false }
                    }
                }
            },
            {
                "name": "artifacts_blob_ls",
                "description": "List stored content-addressed SHA-256 blobs.",
                "inputSchema": {
                    "type": "object",
                    "properties": {}
                }
            }
        ]
    })
}

fn handle_tools_call<S>(engine: &ArtifactEngine<S>, req_id: Value, params: &Value) -> Value
where
    S: ArtifactStore + BlobInventory + QueryBackend + RevisionLog,
{
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return rpc_error(req_id, -32602, "tools/call requires string 'name'", None);
    };
    let args = match params.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            return rpc_error(
                req_id,
                -32602,
                "tools/call 'arguments' must be a JSON object",
                None,
            );
        }
    };

    let outcome = match name {
        "artifacts_defs" => tool_defs(engine, &args),
        "artifacts_def" => tool_def(engine, &args),
        "artifacts_ls" => tool_ls(engine, &args),
        "artifacts_get" => tool_get(engine, &args),
        "artifacts_search" => tool_search(engine, &args),
        "artifacts_links" => tool_links(engine, &args),
        "artifacts_new" => tool_new(engine, &args),
        "artifacts_set" => tool_set(engine, &args),
        "artifacts_rm" => tool_rm(engine, &args),
        "artifacts_check" => tool_check(engine, &args),
        "artifacts_diff" => tool_diff(engine, &args),
        "artifacts_migrate" => tool_migrate(engine, &args),
        "artifacts_blob_ls" => tool_blob_ls(engine),
        other => {
            return rpc_error(req_id, -32602, &format!("unknown tool '{other}'"), None);
        }
    };

    match outcome {
        Ok(val) => {
            let text = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
            rpc_ok(
                req_id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "structuredContent": val,
                    "isError": false
                }),
            )
        }
        Err(err_msg) => rpc_ok(
            req_id,
            json!({
                "content": [{ "type": "text", "text": err_msg }],
                "isError": true
            }),
        ),
    }
}

fn handle_resources_list<S: ArtifactStore>(
    engine: &ArtifactEngine<S>,
) -> Result<Value, StoreError> {
    let mut resources = Vec::new();
    for rec in engine.load_all()? {
        let name = rec
            .title()
            .map(str::to_string)
            .unwrap_or_else(|| rec.key.to_string());
        resources.push(json!({
            "uri": format!("artifact://{}", rec.key),
            "name": name,
            "description": format!("{} ({})", rec.shape, rec.id),
            "mimeType": "application/json"
        }));
    }
    for def in engine.store.list_defs()? {
        let shape = def.shape_ref().to_string();
        let desc = def
            .guidance
            .as_ref()
            .and_then(|g| g.description.clone())
            .unwrap_or_else(|| format!("Artifact definition {shape}"));
        resources.push(json!({
            "uri": format!("definition://{shape}"),
            "name": shape,
            "description": desc,
            "mimeType": "application/schema+json"
        }));
    }
    Ok(json!({ "resources": resources }))
}

fn handle_resources_read<S: ArtifactStore>(
    engine: &ArtifactEngine<S>,
    req_id: Value,
    params: &Value,
) -> Value {
    let Some(uri) = params.get("uri").and_then(Value::as_str) else {
        return rpc_error(req_id, -32602, "resources/read requires string 'uri'", None);
    };
    if let Some(key_str) = uri.strip_prefix("artifact://") {
        let key = match CanonicalKey::parse(key_str) {
            Ok(k) => k,
            Err(e) => {
                return rpc_error(req_id, -32602, &format!("invalid artifact uri: {e}"), None);
            }
        };
        match engine.store.get(&key) {
            Ok(Some(rec)) => {
                let text = serde_json::to_string_pretty(&rec).unwrap_or_default();
                rpc_ok(
                    req_id,
                    json!({
                        "contents": [{
                            "uri": uri,
                            "mimeType": "application/json",
                            "text": text
                        }]
                    }),
                )
            }
            Ok(None) => rpc_error(
                req_id,
                -32002,
                &format!("artifact not found: '{uri}'"),
                None,
            ),
            Err(e) => rpc_error(req_id, -32603, &e.to_string(), None),
        }
    } else if let Some(shape_str) = uri.strip_prefix("definition://") {
        let shape = match ShapeRef::parse(shape_str) {
            Ok(s) => s,
            Err(e) => {
                return rpc_error(
                    req_id,
                    -32602,
                    &format!("invalid definition uri: {e}"),
                    None,
                );
            }
        };
        let Some(ns) = shape.namespace.as_deref() else {
            return rpc_error(
                req_id,
                -32602,
                "definition uri requires qualified namespace: definition://<ns>/<name>@<ver>",
                None,
            );
        };
        match engine.store.get_def(ns, &shape.name, shape.version) {
            Ok(Some(def)) => {
                let payload = json!({
                    "definition": def,
                    "json_schema": def.to_json_schema()
                });
                let text = serde_json::to_string_pretty(&payload).unwrap_or_default();
                rpc_ok(
                    req_id,
                    json!({
                        "contents": [{
                            "uri": uri,
                            "mimeType": "application/schema+json",
                            "text": text
                        }]
                    }),
                )
            }
            Ok(None) => rpc_error(
                req_id,
                -32002,
                &format!("definition not found: '{uri}'"),
                None,
            ),
            Err(e) => rpc_error(req_id, -32603, &e.to_string(), None),
        }
    } else {
        rpc_error(
            req_id,
            -32602,
            &format!("unsupported resource uri '{uri}' (expected artifact:// or definition://)"),
            None,
        )
    }
}

fn tool_defs<S: ArtifactStore>(
    engine: &ArtifactEngine<S>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let ns_filter = opt_str(args, "namespace")?;
    let defs = engine.store.list_defs().map_err(|e| e.to_string())?;
    let items: Vec<Value> = defs
        .into_iter()
        .filter(|d| ns_filter.is_none_or(|ns| d.namespace == ns))
        .map(|d| {
            json!({
                "shape": d.shape_ref().to_string(),
                "namespace": d.namespace,
                "name": d.name,
                "version": d.version,
                "id_prefix": d.id_prefix,
                "path": d.path,
                "description": d.guidance.as_ref().and_then(|g| g.description.clone())
            })
        })
        .collect();
    Ok(json!({ "definitions": items }))
}

fn tool_def<S: ArtifactStore>(
    engine: &ArtifactEngine<S>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let spec = req_str(args, "type")?;
    let schema_only = opt_bool(args, "json_schema")?.unwrap_or(false);
    let reg = engine.load_registry().map_err(|e| e.to_string())?;
    let def = resolve_def_spec(&reg, spec)?;
    if schema_only {
        Ok(def.to_json_schema())
    } else {
        Ok(json!({
            "definition": def,
            "json_schema": def.to_json_schema()
        }))
    }
}

fn tool_ls<S: ArtifactStore + QueryBackend>(
    engine: &ArtifactEngine<S>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let mut query = Query {
        namespace: opt_str(args, "namespace")?.map(str::to_string),
        artifact_type: opt_str(args, "type")?.map(str::to_string),
        behind_only: opt_bool(args, "behind")?.unwrap_or(false),
        where_eq: opt_where(args)?,
        ..Query::default()
    };
    normalize_type_namespace(&mut query)?;
    let hits = engine
        .store
        .search_native(&query)
        .map_err(|e| e.to_string())?;
    Ok(json!({ "artifacts": hits }))
}

fn tool_get<S: ArtifactStore>(
    engine: &ArtifactEngine<S>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let reference = req_str(args, "ref")?;
    let field = opt_str(args, "field")?;
    let as_latest = opt_bool(args, "as_latest")?.unwrap_or(false);

    let mut rec = engine.resolve(reference).map_err(|e| e.to_string())?;
    let mut projected_from: Option<String> = None;
    let mut migration_kind: Option<MigrationKind> = None;
    let mut migration_notes: Vec<String> = Vec::new();

    if as_latest {
        let reg = engine.load_registry().map_err(|e| e.to_string())?;
        let orig = rec.shape.to_string();
        let proj = project_to_latest(&reg, &rec)?;
        if proj.plan.kind != MigrationKind::UpToDate {
            projected_from = Some(orig);
            migration_kind = Some(proj.plan.kind);
            migration_notes = proj.plan.notes;
            rec = proj.record;
        }
    }

    if let Some(fp) = field {
        let val = extract_field_path(&rec, fp).ok_or_else(|| {
            if migration_kind == Some(MigrationKind::Semantic) {
                format!(
                    "field path '{fp}' not found on '{}' (semantic migration pending: {})",
                    rec.id,
                    migration_notes.join(" | ")
                )
            } else {
                format!("field path '{fp}' not found on '{}'", rec.id)
            }
        })?;
        let mut out = json!({
            "ref": rec.key.to_string(),
            "id": rec.id.to_string(),
            "field": fp,
            "value": val
        });
        attach_projection_meta(&mut out, projected_from, migration_kind, migration_notes)?;
        return Ok(out);
    }

    let mut val = serde_json::to_value(&rec).map_err(|e| e.to_string())?;
    attach_projection_meta(&mut val, projected_from, migration_kind, migration_notes)?;
    Ok(val)
}

fn attach_projection_meta(
    val: &mut Value,
    projected_from: Option<String>,
    migration_kind: Option<MigrationKind>,
    migration_notes: Vec<String>,
) -> Result<(), String> {
    if let Some(pf) = projected_from
        && let Some(obj) = val.as_object_mut()
    {
        obj.insert("projected_from".into(), Value::String(pf));
        if let Some(k) = migration_kind {
            obj.insert(
                "migration_kind".into(),
                serde_json::to_value(k).map_err(|e| e.to_string())?,
            );
        }
        if !migration_notes.is_empty() {
            obj.insert(
                "migration_notes".into(),
                Value::Array(migration_notes.into_iter().map(Value::String).collect()),
            );
        }
    }
    Ok(())
}

fn tool_search<S: ArtifactStore + QueryBackend>(
    engine: &ArtifactEngine<S>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let mut query = Query {
        text: opt_str(args, "text")?.map(str::to_string),
        namespace: opt_str(args, "namespace")?.map(str::to_string),
        artifact_type: opt_str(args, "type")?.map(str::to_string),
        where_eq: opt_where(args)?,
        behind_only: opt_bool(args, "behind")?.unwrap_or(false),
        as_latest: opt_bool(args, "as_latest")?.unwrap_or(false),
        ..Query::default()
    };
    normalize_type_namespace(&mut query)?;

    let links_to_raw = opt_str(args, "links_to")?;
    let linked_from_raw = opt_str(args, "linked_from")?;
    if links_to_raw.is_some() || linked_from_raw.is_some() {
        let all = engine.load_all().map_err(|e| e.to_string())?;
        if let Some(r) = links_to_raw {
            query.links_to = Some(resolve_link_filter(&all, r)?);
        }
        if let Some(r) = linked_from_raw {
            query.linked_from = Some(resolve_link_filter(&all, r)?);
        }
    }

    let hits = engine
        .store
        .search_native(&query)
        .map_err(|e| e.to_string())?;
    Ok(json!({ "hits": hits }))
}

fn tool_links<S: ArtifactStore + QueryBackend>(
    engine: &ArtifactEngine<S>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let reference = req_str(args, "ref")?;
    let dir = match opt_str(args, "direction")?.unwrap_or("both") {
        "in" => LinkDirection::In,
        "out" => LinkDirection::Out,
        "both" => LinkDirection::Both,
        other => {
            return Err(format!(
                "invalid direction '{other}' (expected in|out|both)"
            ));
        }
    };
    let depth = match args.get("depth") {
        None | Some(Value::Null) => 1usize,
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n >= 1)
            .ok_or_else(|| "depth must be a positive integer".to_string())?,
    };
    let target = engine.resolve(reference).map_err(|e| e.to_string())?;
    let graph = engine
        .store
        .links_native(target.id.as_str(), dir, depth)
        .map_err(|e| e.to_string())?;
    serde_json::to_value(graph).map_err(|e| e.to_string())
}

fn tool_new<S: ArtifactStore>(
    engine: &ArtifactEngine<S>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let type_spec = req_str(args, "type")?;
    let logical_path = opt_str(args, "path")?;
    let fields = match args.get("fields") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err("'fields' must be a JSON object".into()),
    };
    let body = opt_str(args, "body")?.map(str::to_string);

    let reg = engine.load_registry().map_err(|e| e.to_string())?;
    let def = resolve_latest_def(&reg, type_spec)?;
    let preview = engine
        .create(&def.namespace, &def.name, logical_path, fields, body, None)
        .map_err(|e| e.to_string())?;
    serde_json::to_value(preview).map_err(|e| e.to_string())
}

fn tool_set<S: ArtifactStore>(
    engine: &ArtifactEngine<S>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let reference = req_str(args, "ref")?;
    let mut patch = ArtifactPatch::default();

    if let Some(val) = args.get("fields")
        && !val.is_null()
    {
        let obj = val
            .as_object()
            .ok_or_else(|| "'fields' must be a JSON object".to_string())?;
        patch.set_fields = obj.clone();
    }
    if let Some(val) = args.get("unset")
        && !val.is_null()
    {
        let arr = val
            .as_array()
            .ok_or_else(|| "'unset' must be an array of field names".to_string())?;
        for item in arr {
            let s = item
                .as_str()
                .ok_or_else(|| "'unset' items must be strings".to_string())?;
            patch.unset_fields.push(s.to_string());
        }
    }
    if let Some(val) = args.get("sections")
        && !val.is_null()
    {
        let obj = val
            .as_object()
            .ok_or_else(|| "'sections' must be an object (section -> text)".to_string())?;
        for (k, v) in obj {
            let s = v
                .as_str()
                .ok_or_else(|| format!("section '{k}' value must be a string"))?;
            patch.set_sections.push((k.clone(), s.to_string()));
        }
    }
    if let Some(val) = args.get("append_sections")
        && !val.is_null()
    {
        let obj = val
            .as_object()
            .ok_or_else(|| "'append_sections' must be an object (section -> text)".to_string())?;
        for (k, v) in obj {
            let s = v
                .as_str()
                .ok_or_else(|| format!("append_section '{k}' value must be a string"))?;
            patch.append_sections.push((k.clone(), s.to_string()));
        }
    }
    patch.set_body = opt_str(args, "body")?.map(str::to_string);

    let base_rev = opt_str(args, "base_rev")?;
    let dry_run = opt_bool(args, "dry_run")?.unwrap_or(false);
    let preview = engine
        .update(reference, &patch, base_rev, None, dry_run)
        .map_err(|e| e.to_string())?;
    serde_json::to_value(preview).map_err(|e| e.to_string())
}

fn tool_rm<S: ArtifactStore>(
    engine: &ArtifactEngine<S>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let reference = req_str(args, "ref")?;
    let force = opt_bool(args, "force")?.unwrap_or(false);
    let removed = engine.remove(reference, force).map_err(|e| e.to_string())?;
    Ok(json!({ "removed": removed.to_string() }))
}

fn tool_check<S: ArtifactStore>(
    engine: &ArtifactEngine<S>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let strict_versions = opt_bool(args, "strict_versions")?.unwrap_or(false);
    let fix_labels = opt_bool(args, "fix_labels")?.unwrap_or(false);
    let fixed_labels = if fix_labels {
        engine.fix_labels(false).map_err(|e| e.to_string())?
    } else {
        0
    };
    let mut report = engine.check().map_err(|e| e.to_string())?;
    if strict_versions && !report.behind.is_empty() {
        report.ok = false;
    }
    let mut val = serde_json::to_value(&report).map_err(|e| e.to_string())?;
    if fix_labels && let Some(obj) = val.as_object_mut() {
        obj.insert("fixed_labels".into(), json!(fixed_labels));
    }
    Ok(val)
}

fn tool_diff<S: ArtifactStore + RevisionLog>(
    engine: &ArtifactEngine<S>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let def_from = opt_str(args, "def_from")?;
    let def_to = opt_str(args, "def_to")?;
    if let (Some(a), Some(b)) = (def_from, def_to) {
        let reg = engine.load_registry().map_err(|e| e.to_string())?;
        let left = resolve_def_spec(&reg, a)?;
        let right = resolve_def_spec(&reg, b)?;
        let diff = diff_definitions(left, right);
        return serde_json::to_value(diff).map_err(|e| e.to_string());
    }
    if def_from.is_some() || def_to.is_some() {
        return Err("definition diff requires both 'def_from' and 'def_to'".into());
    }

    let from_ref = opt_str(args, "from_ref")?;
    let to_ref = opt_str(args, "to_ref")?;
    if let (Some(a), Some(b)) = (from_ref, to_ref) {
        let before = engine.resolve(a).map_err(|e| e.to_string())?;
        let after = engine.resolve(b).map_err(|e| e.to_string())?;
        let diff = diff_records(&before, &after);
        return serde_json::to_value(diff).map_err(|e| e.to_string());
    }
    if from_ref.is_some() || to_ref.is_some() {
        return Err("record diff requires both 'from_ref' and 'to_ref'".into());
    }

    if let Some(target_ref) = opt_str(args, "ref")? {
        let from_rev = req_str(args, "from_rev")?;
        let to_rev = opt_str(args, "to_rev")?.unwrap_or("head");
        let (key, head_opt) = match engine.resolve(target_ref) {
            Ok(rec) => (rec.key.clone(), Some(rec)),
            Err(StoreError::NotFound(msg)) if msg.starts_with("ambiguous") => {
                return Err(msg);
            }
            Err(orig) => match CanonicalKey::parse(target_ref) {
                Ok(k) => (k, None),
                Err(_) => return Err(orig.to_string()),
            },
        };
        let before = resolve_rev_snapshot(engine, &key, head_opt.as_ref(), from_rev)?;
        let after = resolve_rev_snapshot(engine, &key, head_opt.as_ref(), to_rev)?;
        let diff = diff_records(&before, &after);
        return serde_json::to_value(diff).map_err(|e| e.to_string());
    }

    Err(
        "artifacts_diff requires (def_from + def_to), (from_ref + to_ref), or (ref + from_rev [+ to_rev])"
            .into(),
    )
}

fn tool_migrate<S: ArtifactStore>(
    engine: &ArtifactEngine<S>,
    args: &Map<String, Value>,
) -> Result<Value, String> {
    let filter = opt_str(args, "filter")?;
    let dry_run = opt_bool(args, "dry_run")?.unwrap_or(false);
    let resolved_filter = if let Some(raw) = filter {
        let f = raw.trim();
        if f.is_empty() {
            return Err("filter must not be empty".into());
        }
        let reg = engine.load_registry().map_err(|e| e.to_string())?;
        let is_known_type = reg
            .all()
            .any(|d| d.name == f || format!("{}/{}", d.namespace, d.name) == f);
        if is_known_type {
            Some(f.to_string())
        } else {
            let rec = engine.resolve(f).map_err(|e| e.to_string())?;
            Some(rec.id.to_string())
        }
    } else {
        None
    };
    let summary = engine
        .migrate(resolved_filter.as_deref(), dry_run)
        .map_err(|e| e.to_string())?;
    serde_json::to_value(summary).map_err(|e| e.to_string())
}

fn tool_blob_ls<S: ArtifactStore + BlobInventory>(
    engine: &ArtifactEngine<S>,
) -> Result<Value, String> {
    let blobs = engine.store.list_blobs().map_err(|e| e.to_string())?;
    Ok(json!({ "blobs": blobs }))
}

fn resolve_rev_snapshot<S: ArtifactStore + RevisionLog>(
    engine: &ArtifactEngine<S>,
    key: &CanonicalKey,
    head: Option<&ArtifactRecord>,
    rev: &str,
) -> Result<ArtifactRecord, String> {
    if rev.eq_ignore_ascii_case("head") {
        return head
            .cloned()
            .ok_or_else(|| format!("artifact '{key}' has no active head revision"));
    }
    if let Some(h) = head
        && h.rev.as_deref() == Some(rev)
    {
        return Ok(h.clone());
    }
    engine
        .store
        .get_at(key, rev)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("revision '{rev}' not found for '{key}'"))
}

fn latest_definitions(reg: &DefinitionRegistry) -> Vec<ArtifactDefinition> {
    let mut by_type: BTreeMap<(&str, &str), &ArtifactDefinition> = BTreeMap::new();
    for def in reg.all() {
        by_type
            .entry((def.namespace.as_str(), def.name.as_str()))
            .and_modify(|cur| {
                if def.version > cur.version {
                    *cur = def;
                }
            })
            .or_insert(def);
    }
    by_type.into_values().cloned().collect()
}

fn resolve_def_spec<'a>(
    reg: &'a DefinitionRegistry,
    spec: &str,
) -> Result<&'a ArtifactDefinition, String> {
    if spec.contains('@') {
        let shape = ShapeRef::parse(spec)?;
        return reg.resolve(&shape);
    }
    resolve_latest_def(reg, spec)
}

fn resolve_latest_def<'a>(
    reg: &'a DefinitionRegistry,
    spec: &str,
) -> Result<&'a ArtifactDefinition, String> {
    if let Some((ns, name)) = spec.split_once('/') {
        return reg
            .latest(ns, name)
            .ok_or_else(|| format!("definition '{spec}' not found"));
    }
    let matches: Vec<&ArtifactDefinition> = latest_definitions_refs(reg)
        .into_iter()
        .filter(|d| d.name == spec)
        .collect();
    match matches.as_slice() {
        [only] => Ok(*only),
        [] => Err(format!("definition '{spec}' not found")),
        many => Err(format!(
            "ambiguous definition '{spec}'; qualify with namespace: {}",
            many.iter()
                .map(|d| format!("{}/{}", d.namespace, d.name))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn latest_definitions_refs(reg: &DefinitionRegistry) -> Vec<&ArtifactDefinition> {
    let mut by_type: BTreeMap<(&str, &str), &ArtifactDefinition> = BTreeMap::new();
    for def in reg.all() {
        by_type
            .entry((def.namespace.as_str(), def.name.as_str()))
            .and_modify(|cur| {
                if def.version > cur.version {
                    *cur = def;
                }
            })
            .or_insert(def);
    }
    by_type.into_values().collect()
}

fn extract_field_path(rec: &ArtifactRecord, path: &str) -> Option<Value> {
    match path {
        "id" => Some(Value::String(rec.id.to_string())),
        "key" => Some(Value::String(rec.key.to_string())),
        "shape" => Some(Value::String(rec.shape.to_string())),
        "rev" => rec.rev.as_ref().map(|r| Value::String(r.clone())),
        "body" => rec.body.as_ref().map(|b| Value::String(b.clone())),
        other if other.starts_with("section:") => {
            let sec_name = &other["section:".len()..];
            let (_, sections) = parse_sections(rec.body.as_deref()?);
            sections
                .into_iter()
                .find(|(h, _)| h.eq_ignore_ascii_case(sec_name))
                .map(|(_, content)| Value::String(content))
        }
        other => {
            let mut segs = other.split('.');
            let first = segs.next()?;
            let mut cur = rec.fields.get(first)?;
            for seg in segs {
                match cur {
                    Value::Object(m) => cur = m.get(seg)?,
                    Value::Array(arr) => {
                        let idx: usize = seg.parse().ok()?;
                        cur = arr.get(idx)?;
                    }
                    _ => return None,
                }
            }
            Some(cur.clone())
        }
    }
}

fn resolve_link_filter(all_records: &[ArtifactRecord], raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("link filter reference cannot be empty".into());
    }
    match resolve_ref(all_records, trimmed) {
        Ok(rec) => Ok(rec.id.to_string()),
        Err(msg) if msg.starts_with("ambiguous") => Err(msg),
        Err(_) => Ok(trimmed.to_string()),
    }
}

fn normalize_type_namespace(query: &mut Query) -> Result<(), String> {
    if let Some(ty) = query.artifact_type.clone()
        && let Some((ns, name)) = ty.split_once('/')
    {
        if let Some(prev) = query.namespace.as_deref()
            && prev != ns
        {
            return Err(format!("conflicting namespaces '{prev}' and '{ns}'"));
        }
        query.namespace = Some(ns.to_string());
        query.artifact_type = Some(name.to_string());
    }
    Ok(())
}

fn req_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("missing required string argument '{key}'"))
}

fn opt_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("argument '{key}' must be a string")),
    }
}

fn opt_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("argument '{key}' must be a boolean")),
    }
}

fn opt_where(args: &Map<String, Value>) -> Result<Vec<(String, String)>, String> {
    let Some(val) = args.get("where") else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let obj = val
        .as_object()
        .ok_or_else(|| "'where' must be an object of field -> value".to_string())?;
    let mut out = Vec::with_capacity(obj.len());
    for (k, v) in obj {
        let s = match v {
            Value::String(s) => s.clone(),
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => n.to_string(),
            _ => return Err(format!("where['{k}'] must be a string, number, or boolean")),
        };
        out.push((k.clone(), s));
    }
    Ok(out)
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn rpc_error(id: Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut err = json!({
        "code": code,
        "message": message
    });
    if let Some(d) = data
        && let Some(obj) = err.as_object_mut()
    {
        obj.insert("data".into(), d);
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": err
    })
}
