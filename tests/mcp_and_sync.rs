#[cfg(any(feature = "mcp", feature = "sqlite"))]
use serde_json::{Value, json};
#[cfg(any(feature = "mcp", feature = "sqlite"))]
use std::fs;
#[cfg(feature = "mcp")]
use std::io::{BufRead, BufReader, Write};
#[cfg(any(feature = "mcp", feature = "sqlite"))]
use std::path::{Path, PathBuf};
#[cfg(any(feature = "mcp", feature = "sqlite"))]
use std::process::Command;
#[cfg(feature = "mcp")]
use std::process::Stdio;
#[cfg(any(feature = "mcp", feature = "sqlite"))]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(any(feature = "mcp", feature = "sqlite"))]
static SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(any(feature = "mcp", feature = "sqlite"))]
fn temp_ws(name: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "artifacts_mcp_sync_{name}_{}_{}",
        std::process::id(),
        id
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(any(feature = "mcp", feature = "sqlite"))]
fn write_file(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, content).unwrap();
}

#[cfg(any(feature = "mcp", feature = "sqlite"))]
fn seed_fs_workspace(root: &Path) {
    write_file(
        root,
        "artifacts.yml",
        r#"
version: 1
definitions: [definitions]
mounts:
  - match: product/*
    backend: fs
    layout: directory
    root: artifacts/product
blobs:
  backend: fs
  root: .artifacts/blobs
"#,
    );
    write_file(
        root,
        "definitions/product/Decision/1.yml",
        r#"
namespace: product
name: Decision
version: 1
id_prefix: dec
path: "decisions/{slug}"
fields:
  title: { type: string, required: true }
  status: { type: enum, values: [draft, accepted], default: draft }
body:
  format: markdown
  sections:
    - name: Decision
      mode: replace
      required: false
"#,
    );
    write_file(
        root,
        "definitions/product/Decision/2.yml",
        r#"
namespace: product
name: Decision
version: 2
id_prefix: dec
path: "decisions/{slug}"
fields:
  title: { type: string, required: true }
  status: { type: enum, values: [draft, accepted], default: draft }
  owner: { type: string, default: "unassigned" }
  attachment: { type: "blob(text/plain,image/png)", required: false }
body:
  format: markdown
  sections:
    - name: Decision
      mode: replace
      required: false
migration:
  from: 1
  upcast:
    - default: { field: owner, value: "unassigned" }
"#,
    );
    write_file(
        root,
        "definitions/product/Anchor/1.yml",
        r#"
namespace: product
name: Anchor
version: 1
id_prefix: anc
path: "anchors/{slug}"
fields:
  title: { type: string, required: true }
  decisions: { type: "list<ref(dec)>", default: [] }
"#,
    );
}

#[cfg(any(feature = "mcp", feature = "sqlite"))]
fn run_cli(cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_artifacts"))
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run artifacts binary")
}

#[cfg(any(feature = "mcp", feature = "sqlite"))]
fn run_cli_json(cwd: &Path, args: &[&str]) -> Value {
    let out = run_cli(cwd, args);
    assert!(
        out.status.success(),
        "artifacts {:?} failed (exit {:?}):\nstdout:\n{}\nstderr:\n{}",
        args,
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON for artifacts {:?}: {e}\nraw:\n{}",
            args,
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

#[cfg(feature = "mcp")]
fn send_rpc(
    stdin: &mut impl Write,
    reader: &mut BufReader<std::process::ChildStdout>,
    msg: &Value,
) -> Value {
    writeln!(stdin, "{}", serde_json::to_string(msg).unwrap()).unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    let n = reader.read_line(&mut line).unwrap();
    assert!(n > 0, "unexpected EOF waiting for MCP response");
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("invalid JSON-RPC response: {e}\n{line}"))
}

#[cfg(feature = "mcp")]
#[test]
fn mcp_stdio_full_tool_and_resource_lifecycle_fs() {
    let ws = temp_ws("mcp_fs");
    seed_fs_workspace(&ws);

    // Put one blob so artifacts_blob_ls has concrete content to return.
    write_file(&ws, "note.txt", "hello blob");
    let blob_meta = run_cli_json(&ws, &["blob", "put", "note.txt", "--json"]);
    let blob_digest = blob_meta["digest"].as_str().unwrap().to_string();

    let mut child = Command::new(env!("CARGO_BIN_EXE_artifacts"))
        .current_dir(&ws)
        .args(["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn artifacts mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    // 1. initialize
    let init = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-03-26", "clientInfo": { "name": "test" } }
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "artifacts");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    assert!(init["result"]["capabilities"]["resources"].is_object());

    // 2. notifications/initialized (must produce NO output before ping response)
    writeln!(
        stdin,
        "{}",
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
    )
    .unwrap();
    stdin.flush().unwrap();

    // 3. ping
    let ping = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
    );
    assert_eq!(ping["id"], 2);
    assert_eq!(ping["result"], json!({}));

    // 4. tools/list embeds compiled JSON Schemas under $defs
    let tools_resp = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }),
    );
    let tools = tools_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 13);
    let new_tool = tools
        .iter()
        .find(|t| t["name"] == "artifacts_new")
        .expect("artifacts_new listed");
    assert!(new_tool["inputSchema"]["$defs"]["product/Decision@2"].is_object());
    assert!(new_tool["inputSchema"]["$defs"]["product/Anchor@1"].is_object());

    // 5. artifacts_defs & artifacts_def
    let defs_resp = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "artifacts_defs", "arguments": { "namespace": "product" } }
        }),
    );
    assert_eq!(defs_resp["result"]["isError"], false);
    assert_eq!(
        defs_resp["result"]["structuredContent"]["definitions"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    let def_schema_resp = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "artifacts_def", "arguments": { "type": "Decision", "json_schema": true } }
        }),
    );
    assert_eq!(def_schema_resp["result"]["isError"], false);
    assert_eq!(
        def_schema_resp["result"]["structuredContent"]["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );

    // 6. artifacts_new (Decision + Anchor referencing it)
    let dec_resp = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "artifacts_new",
                "arguments": {
                    "type": "Decision",
                    "fields": {
                        "title": "Adopt SQLite",
                        "status": "accepted",
                        "owner": "alice",
                        "attachment": blob_digest
                    },
                    "body": "## Decision\nUse bundled SQLite.\n"
                }
            }
        }),
    );
    assert_eq!(dec_resp["result"]["isError"], false, "{dec_resp}");
    let dec_id = dec_resp["result"]["structuredContent"]["record"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let dec_key = dec_resp["result"]["structuredContent"]["record"]["key"]
        .as_str()
        .unwrap()
        .to_string();
    let dec_rev = dec_resp["result"]["structuredContent"]["rev"]
        .as_str()
        .unwrap()
        .to_string();

    let anc_resp = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "artifacts_new",
                "arguments": {
                    "type": "Anchor",
                    "fields": { "title": "Storage Anchor", "decisions": [dec_id] }
                }
            }
        }),
    );
    assert_eq!(anc_resp["result"]["isError"], false, "{anc_resp}");
    let anc_id = anc_resp["result"]["structuredContent"]["record"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // 7. artifacts_set (valid CAS + stale CAS error)
    let set_ok = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "artifacts_set",
                "arguments": {
                    "ref": dec_id,
                    "base_rev": dec_rev,
                    "sections": { "Decision": "Use bundled SQLite with FTS5." }
                }
            }
        }),
    );
    assert_eq!(set_ok["result"]["isError"], false, "{set_ok}");

    let set_stale = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "artifacts_set",
                "arguments": {
                    "ref": dec_id,
                    "base_rev": dec_rev,
                    "fields": { "owner": "bob" }
                }
            }
        }),
    );
    assert_eq!(set_stale["result"]["isError"], true);

    // 8. artifacts_get (section path), artifacts_ls, artifacts_search, artifacts_links, artifacts_check
    let get_sec = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "artifacts_get", "arguments": { "ref": dec_id, "field": "section:Decision" } }
        }),
    );
    assert_eq!(
        get_sec["result"]["structuredContent"]["value"],
        "Use bundled SQLite with FTS5."
    );

    let search_resp = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": { "name": "artifacts_search", "arguments": { "text": "FTS5" } }
        }),
    );
    assert_eq!(
        search_resp["result"]["structuredContent"]["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let links_resp = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": { "name": "artifacts_links", "arguments": { "ref": dec_id, "direction": "in" } }
        }),
    );
    assert_eq!(
        links_resp["result"]["structuredContent"]["edges"]
            .as_array()
            .unwrap()[0]["from_id"],
        anc_id
    );

    let check_resp = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": { "name": "artifacts_check", "arguments": {} }
        }),
    );
    assert_eq!(check_resp["result"]["structuredContent"]["ok"], true);

    let diff_def_resp = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": {
                "name": "artifacts_diff",
                "arguments": { "def_from": "product/Decision@1", "def_to": "product/Decision@2" }
            }
        }),
    );
    assert!(
        diff_def_resp["result"]["structuredContent"]["added_fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "owner")
    );

    let blob_ls_resp = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "tools/call",
            "params": { "name": "artifacts_blob_ls", "arguments": {} }
        }),
    );
    assert_eq!(
        blob_ls_resp["result"]["structuredContent"]["blobs"]
            .as_array()
            .unwrap()[0]["digest"],
        blob_digest
    );

    // 9. resources/list and resources/read (artifact:// and definition://)
    let res_list = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({ "jsonrpc": "2.0", "id": 16, "method": "resources/list" }),
    );
    let resources = res_list["result"]["resources"].as_array().unwrap();
    let expected_art_uri = format!("artifact://{dec_key}");
    assert!(resources.iter().any(|r| r["uri"] == expected_art_uri));
    assert!(
        resources
            .iter()
            .any(|r| r["uri"] == "definition://product/Decision@2")
    );

    let read_art = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 17,
            "method": "resources/read",
            "params": { "uri": expected_art_uri }
        }),
    );
    let art_json: Value =
        serde_json::from_str(read_art["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(art_json["id"], dec_id);

    let read_def = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 18,
            "method": "resources/read",
            "params": { "uri": "definition://product/Decision@2" }
        }),
    );
    let def_json: Value =
        serde_json::from_str(read_def["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(def_json["definition"]["version"], 2);
    assert_eq!(
        def_json["json_schema"]["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );

    // 10. artifacts_rm blocked by incoming FK, then succeeds after removing Anchor
    let rm_blocked = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 19,
            "method": "tools/call",
            "params": { "name": "artifacts_rm", "arguments": { "ref": dec_id } }
        }),
    );
    assert_eq!(rm_blocked["result"]["isError"], true);

    let rm_anc = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "tools/call",
            "params": { "name": "artifacts_rm", "arguments": { "ref": anc_id } }
        }),
    );
    assert_eq!(rm_anc["result"]["isError"], false);

    let rm_dec = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "tools/call",
            "params": { "name": "artifacts_rm", "arguments": { "ref": dec_id } }
        }),
    );
    assert_eq!(rm_dec["result"]["isError"], false);

    // 11. Protocol error handling: malformed JSON, unknown method, unknown tool, missing resource
    writeln!(stdin, "{{not-json").unwrap();
    stdin.flush().unwrap();
    let mut bad_line = String::new();
    reader.read_line(&mut bad_line).unwrap();
    let parse_err: Value = serde_json::from_str(&bad_line).unwrap();
    assert_eq!(parse_err["error"]["code"], -32700);

    let unknown_method = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({ "jsonrpc": "2.0", "id": 22, "method": "nope/method" }),
    );
    assert_eq!(unknown_method["error"]["code"], -32601);

    let unknown_tool = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "tools/call",
            "params": { "name": "nope_tool", "arguments": {} }
        }),
    );
    assert_eq!(unknown_tool["error"]["code"], -32602);

    let missing_res = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 24,
            "method": "resources/read",
            "params": { "uri": "artifact://product/decisions/missing" }
        }),
    );
    assert_eq!(missing_res["error"]["code"], -32002);

    // Strict JSON-RPC 2.0 / MCP envelope validation
    let missing_ver = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({ "id": 25, "method": "ping" }),
    );
    assert_eq!(missing_ver["error"]["code"], -32600);

    let empty_obj = send_rpc(&mut stdin, &mut reader, &json!({}));
    assert_eq!(empty_obj["error"]["code"], -32600);

    let null_id = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({ "jsonrpc": "2.0", "id": null, "method": "ping" }),
    );
    assert_eq!(null_id["error"]["code"], -32600);

    let bad_params = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({ "jsonrpc": "2.0", "id": 26, "method": "ping", "params": 123 }),
    );
    assert_eq!(bad_params["error"]["code"], -32602);

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "mcp server should exit 0 on stdin EOF");

    let _ = fs::remove_dir_all(&ws);
}

#[cfg(all(feature = "mcp", feature = "sqlite"))]
#[test]
fn mcp_stdio_sqlite_revision_diff_and_migrate() {
    let ws = temp_ws("mcp_sqlite");
    seed_fs_workspace(&ws);

    // Seed a v1 record on FS, then sync to standalone SQLite DB
    write_file(
        &ws,
        "artifacts/product/decisions/legacy.md",
        "---\nshape: product/Decision@1\nid: dec-leg1\ntitle: Legacy Choice\nstatus: draft\n---\n\n## Decision\nOriginal v1 body.\n",
    );
    let db_path = ws.join("store.sqlite");
    run_cli_json(
        &ws,
        &[
            "sync",
            "--from",
            ws.to_str().unwrap(),
            "--to",
            db_path.to_str().unwrap(),
            "--json",
        ],
    );

    let empty_cwd = temp_ws("mcp_sqlite_empty_cwd");
    let mut child = Command::new(env!("CARGO_BIN_EXE_artifacts"))
        .current_dir(&empty_cwd)
        .args(["--db", db_path.to_str().unwrap(), "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn artifacts --db mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    let get_v1 = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "artifacts_get", "arguments": { "ref": "dec-leg1" } }
        }),
    );
    let rev1 = get_v1["result"]["structuredContent"]["rev"]
        .as_str()
        .unwrap()
        .to_string();

    // Update status so rev2 exists
    let upd = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "artifacts_set",
                "arguments": { "ref": "dec-leg1", "fields": { "status": "accepted" } }
            }
        }),
    );
    assert_eq!(upd["result"]["isError"], false, "{upd}");
    let rev2 = upd["result"]["structuredContent"]["rev"]
        .as_str()
        .unwrap()
        .to_string();

    // `artifacts_get` with both `as_latest: true` and `field` preserves projection metadata
    let proj_field = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "tools/call",
            "params": {
                "name": "artifacts_get",
                "arguments": { "ref": "dec-leg1", "field": "owner", "as_latest": true }
            }
        }),
    );
    assert_eq!(proj_field["result"]["isError"], false, "{proj_field}");
    assert_eq!(
        proj_field["result"]["structuredContent"]["value"],
        "unassigned"
    );
    assert_eq!(
        proj_field["result"]["structuredContent"]["projected_from"],
        "product/Decision@1"
    );

    // Diff rev1 -> head over RevisionLog via MCP
    let diff = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "artifacts_diff",
                "arguments": { "ref": "dec-leg1", "from_rev": rev1, "to_rev": "head" }
            }
        }),
    );
    assert_eq!(diff["result"]["isError"], false, "{diff}");
    let fields_diff = diff["result"]["structuredContent"]["fields"]
        .as_array()
        .unwrap();
    assert_eq!(fields_diff.len(), 1);
    assert_eq!(fields_diff[0]["field"], "status");
    assert_eq!(fields_diff[0]["before"], "draft");
    assert_eq!(fields_diff[0]["after"], "accepted");

    // `artifacts_migrate` rejects unknown and blank filters instead of silently succeeding
    let bad_mig = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 30,
            "method": "tools/call",
            "params": {
                "name": "artifacts_migrate",
                "arguments": { "filter": "dec-does-not-exist" }
            }
        }),
    );
    assert_eq!(bad_mig["result"]["isError"], true);

    let empty_mig = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 31,
            "method": "tools/call",
            "params": {
                "name": "artifacts_migrate",
                "arguments": { "filter": "   " }
            }
        }),
    );
    assert_eq!(empty_mig["result"]["isError"], true);

    // Migrate deterministic v1 -> v2 via MCP using path suffix ref ("decisions/legacy")
    let mig = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "artifacts_migrate",
                "arguments": { "filter": "decisions/legacy" }
            }
        }),
    );
    assert_eq!(mig["result"]["isError"], false, "{mig}");
    assert_eq!(
        mig["result"]["structuredContent"]["migrated"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let get_v2 = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "artifacts_get", "arguments": { "ref": "dec-leg1" } }
        }),
    );
    assert_eq!(
        get_v2["result"]["structuredContent"]["shape"],
        "product/Decision@2"
    );
    assert_eq!(
        get_v2["result"]["structuredContent"]["fields"]["owner"],
        "unassigned"
    );

    // Delete record, then verify historical rev1 -> rev2 diff still works by canonical key
    let rm = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "artifacts_rm", "arguments": { "ref": "dec-leg1" } }
        }),
    );
    assert_eq!(rm["result"]["isError"], false, "{rm}");

    let deleted_diff = send_rpc(
        &mut stdin,
        &mut reader,
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "artifacts_diff",
                "arguments": {
                    "ref": "product/decisions/legacy",
                    "from_rev": rev1,
                    "to_rev": rev2
                }
            }
        }),
    );
    assert_eq!(deleted_diff["result"]["isError"], false, "{deleted_diff}");
    assert_eq!(
        deleted_diff["result"]["structuredContent"]["fields"][0]["field"],
        "status"
    );

    drop(stdin);
    assert!(child.wait().unwrap().success());
    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&empty_cwd);
}

#[cfg(feature = "sqlite")]
#[test]
fn cli_sync_fs_to_sqlite_and_back_with_blobs_and_delete() {
    let fs_a = temp_ws("sync_fs_a");
    let fs_b = temp_ws("sync_fs_b");
    let empty_cwd = temp_ws("sync_empty_cwd");
    seed_fs_workspace(&fs_a);
    seed_fs_workspace(&fs_b);

    write_file(&fs_a, "evidence.txt", "blob payload for sync");
    let blob = run_cli_json(&fs_a, &["blob", "put", "evidence.txt", "--json"]);
    let digest = blob["digest"].as_str().unwrap().to_string();

    let d1 = run_cli_json(
        &fs_a,
        &[
            "new",
            "Decision",
            "title=First Decision",
            &format!("attachment={digest}"),
            "--json",
        ],
    );
    let d1_id = d1["record"]["id"].as_str().unwrap().to_string();
    let d2 = run_cli_json(
        &fs_a,
        &["new", "Decision", "title=Second Decision", "--json"],
    );
    let d2_id = d2["record"]["id"].as_str().unwrap().to_string();

    let db_path = empty_cwd.join("mirror.sqlite");

    // 1. Dry-run sync does NOT create the SQLite database file on disk.
    let dry = run_cli_json(
        &empty_cwd,
        &[
            "sync",
            "--from",
            &format!("fs:{}", fs_a.display()),
            "--to",
            &format!("sqlite:{}", db_path.display()),
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["records_copied"], 2);
    assert_eq!(dry["blobs_copied"], 1);
    assert!(
        !db_path.exists(),
        "dry-run sync must not create target sqlite file"
    );

    // 2. Real sync using bare path inference from empty cwd (no ambient artifacts.yml)
    let first = run_cli_json(
        &empty_cwd,
        &[
            "sync",
            "--from",
            fs_a.to_str().unwrap(),
            "--to",
            db_path.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(first["dry_run"], false);
    assert_eq!(first["definitions_copied"], 3);
    assert_eq!(first["records_copied"], 2);
    assert_eq!(first["blobs_copied"], 1);

    // 3. Second sync is completely idempotent
    let second = run_cli_json(
        &empty_cwd,
        &[
            "sync",
            "--from",
            fs_a.to_str().unwrap(),
            "--to",
            db_path.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(second["definitions_copied"], 0);
    assert_eq!(second["records_copied"], 0);
    assert_eq!(second["records_skipped"], 2);
    assert_eq!(second["blobs_copied"], 0);
    assert_eq!(second["blobs_skipped"], 1);

    // 4. Verify standalone --db check, FTS5 search, and blob ls
    let chk = run_cli_json(
        &empty_cwd,
        &["--db", db_path.to_str().unwrap(), "check", "--json"],
    );
    assert_eq!(chk["ok"], true);

    let hits = run_cli_json(
        &empty_cwd,
        &[
            "--db",
            db_path.to_str().unwrap(),
            "search",
            "First",
            "--json",
        ],
    );
    assert_eq!(hits.as_array().unwrap().len(), 1);
    assert_eq!(hits[0]["id"], d1_id);

    let blobs = run_cli_json(
        &empty_cwd,
        &["--db", db_path.to_str().unwrap(), "blob", "ls", "--json"],
    );
    assert_eq!(blobs.as_array().unwrap().len(), 1);
    assert_eq!(blobs[0]["digest"], digest);

    // 5. Remove d2 in FS and sync with --delete
    run_cli_json(&fs_a, &["rm", &d2_id, "--json"]);
    let synced_del = run_cli_json(
        &empty_cwd,
        &[
            "sync",
            "--from",
            fs_a.to_str().unwrap(),
            "--to",
            db_path.to_str().unwrap(),
            "--delete",
            "--json",
        ],
    );
    assert_eq!(synced_del["records_deleted"], 1);
    assert_eq!(synced_del["records_copied"], 0);

    let remaining = run_cli_json(
        &empty_cwd,
        &["--db", db_path.to_str().unwrap(), "ls", "--json"],
    );
    assert_eq!(remaining.as_array().unwrap().len(), 1);
    assert_eq!(remaining[0]["id"], d1_id);

    // 6. Round-trip SQLite -> fresh FS workspace (including blob!)
    let back = run_cli_json(
        &empty_cwd,
        &[
            "sync",
            "--from",
            db_path.to_str().unwrap(),
            "--to",
            fs_b.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(back["records_copied"], 1);
    assert_eq!(back["blobs_copied"], 1);
    let chk_b = run_cli_json(&fs_b, &["check", "--json"]);
    assert_eq!(chk_b["ok"], true);

    let _ = fs::remove_dir_all(&fs_a);
    let _ = fs::remove_dir_all(&fs_b);
    let _ = fs::remove_dir_all(&empty_cwd);
}

#[cfg(feature = "sqlite")]
#[test]
fn cli_sqlite_log_revision_diff_and_branches() {
    let seed = temp_ws("branch_seed");
    let cwd = temp_ws("branch_cwd");
    seed_fs_workspace(&seed);

    let db_path = cwd.join("work.sqlite");
    let db = db_path.to_str().unwrap();

    // Seed definitions into SQLite via sync
    run_cli_json(
        &cwd,
        &[
            "sync",
            "--from",
            seed.to_str().unwrap(),
            "--to",
            db,
            "--json",
        ],
    );

    // Create and edit a Decision twice to build 3 revisions
    let created = run_cli_json(
        &cwd,
        &[
            "--db",
            db,
            "new",
            "Decision",
            "title=Branch Test",
            "status=draft",
            "owner=alice",
            "--json",
        ],
    );
    let id = created["record"]["id"].as_str().unwrap().to_string();
    let rev1 = created["rev"].as_str().unwrap().to_string();

    run_cli_json(&cwd, &["--db", db, "set", &id, "status=accepted", "--json"]);
    let upd2 = run_cli_json(&cwd, &["--db", db, "set", &id, "owner=bob", "--json"]);
    let rev3 = upd2["rev"].as_str().unwrap().to_string();

    // Verify `log` (newest first, like git log)
    let log = run_cli_json(&cwd, &["--db", db, "log", &id, "--json"]);
    let revs = log["revisions"].as_array().unwrap();
    assert_eq!(revs.len(), 3);
    assert_eq!(revs[0]["rev"], rev3);
    assert_eq!(revs[2]["rev"], rev1);

    // Verify `diff --from <rev1> --to <rev3>` and `--to head`
    let rev_diff = run_cli_json(
        &cwd,
        &[
            "--db", db, "diff", &id, "--from", &rev1, "--to", &rev3, "--json",
        ],
    );
    let changed_fields: Vec<&str> = rev_diff["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["field"].as_str().unwrap())
        .collect();
    assert!(changed_fields.contains(&"status"));
    assert!(changed_fields.contains(&"owner"));

    let head_diff = run_cli_json(
        &cwd,
        &[
            "--db", db, "diff", &id, "--from", &rev1, "--to", "head", "--json",
        ],
    );
    assert_eq!(rev_diff["fields"], head_diff["fields"]);

    // Branches: create `feat`, make disjoint edits on `main` and `feat`, diff & merge cleanly
    run_cli_json(&cwd, &["--db", db, "branch", "create", "feat", "--json"]);
    let branch_ls = run_cli_json(&cwd, &["--db", db, "branch", "ls", "--json"]);
    assert_eq!(branch_ls["branches"], json!(["main", "feat"]));

    run_cli_json(
        &cwd,
        &[
            "--db",
            db,
            "--branch",
            "feat",
            "set",
            &id,
            "owner=carol",
            "--json",
        ],
    );
    run_cli_json(&cwd, &["--db", db, "set", &id, "status=draft", "--json"]);

    let bdiff = run_cli_json(&cwd, &["--db", db, "branch", "diff", "feat", "--json"]);
    assert_eq!(bdiff.as_array().unwrap().len(), 1);

    let merge_ok = run_cli_json(&cwd, &["--db", db, "branch", "merge", "feat", "--json"]);
    assert_eq!(merge_ok["merged"], true);
    assert_eq!(merge_ok["conflicts"], json!([]));

    let after_merge = run_cli_json(&cwd, &["--db", db, "get", &id, "--json"]);
    assert_eq!(after_merge["fields"]["owner"], "carol");
    assert_eq!(after_merge["fields"]["status"], "draft");

    // Conflicting merge: same field edited differently on main and `clash` -> exit code 1
    run_cli_json(&cwd, &["--db", db, "branch", "create", "clash", "--json"]);
    run_cli_json(
        &cwd,
        &[
            "--db",
            db,
            "--branch",
            "clash",
            "set",
            &id,
            "owner=dave",
            "--json",
        ],
    );
    run_cli_json(&cwd, &["--db", db, "set", &id, "owner=eve", "--json"]);

    let clash_out = run_cli(&cwd, &["--db", db, "branch", "merge", "clash", "--json"]);
    assert_eq!(clash_out.status.code(), Some(1));
    let clash_json: Value = serde_json::from_slice(&clash_out.stdout).unwrap();
    assert_eq!(clash_json["merged"], false);
    assert!(!clash_json["conflicts"].as_array().unwrap().is_empty());

    let _ = fs::remove_dir_all(&seed);
    let _ = fs::remove_dir_all(&cwd);
}

#[cfg(feature = "sqlite")]
#[test]
fn cli_mixed_fs_and_sqlite_mounts() {
    let ws = temp_ws("mixed_mounts");
    write_file(
        &ws,
        "artifacts.yml",
        r#"
version: 1
definitions: [definitions]
mounts:
  - match: product/Decision
    backend: fs
    layout: directory
    root: artifacts/decisions
  - match: product/Note
    backend: sqlite
    file: .artifacts/notes.sqlite
"#,
    );
    write_file(
        &ws,
        "definitions/product/Decision/1.yml",
        r#"
namespace: product
name: Decision
version: 1
id_prefix: dec
path: "decisions/{slug}"
fields:
  title: { type: string, required: true }
"#,
    );
    write_file(
        &ws,
        "definitions/product/Note/1.yml",
        r#"
namespace: product
name: Note
version: 1
id_prefix: not
path: "notes/{slug}"
fields:
  title: { type: string, required: true }
  decision: { type: "ref(dec)", required: false }
"#,
    );

    let dec = run_cli_json(&ws, &["new", "Decision", "title=Mixed FS", "--json"]);
    let dec_id = dec["record"]["id"].as_str().unwrap().to_string();
    let note = run_cli_json(
        &ws,
        &[
            "new",
            "Note",
            "title=Mixed SQLite",
            &format!("decision={dec_id}"),
            "--json",
        ],
    );
    let note_id = note["record"]["id"].as_str().unwrap().to_string();

    assert!(ws.join("artifacts/decisions").exists());
    assert!(ws.join(".artifacts/notes.sqlite").exists());

    // Cross-mount FK check and links pass (including trailing global flags after `links --out`)
    let chk = run_cli_json(&ws, &["check", "--json"]);
    assert_eq!(chk["ok"], true);

    let out_links = run_cli_json(&ws, &["links", &note_id, "--out", "--json"]);
    assert_eq!(out_links["edges"].as_array().unwrap()[0]["to_id"], dec_id);

    let ls = run_cli_json(&ws, &["ls", "--json"]);
    assert_eq!(ls.as_array().unwrap().len(), 2);

    // SQLite-backed Note has revision log; FS-backed Decision returns a clear error
    let note_log = run_cli_json(&ws, &["log", &note_id, "--json"]);
    assert_eq!(note_log["revisions"].as_array().unwrap().len(), 1);

    let dec_log_err = run_cli(&ws, &["log", &dec_id]);
    assert_eq!(dec_log_err.status.code(), Some(1));

    let _ = fs::remove_dir_all(&ws);
}
