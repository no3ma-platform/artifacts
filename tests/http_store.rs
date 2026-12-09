#![cfg(feature = "http")]

use artifacts::config::WorkspaceConfig;
use artifacts::core::definition::ArtifactDefinition;
use artifacts::core::key::{CanonicalKey, ShapeRef, ShortId};
use artifacts::core::query::{LinkDirection, Query};
use artifacts::core::record::{ArtifactRecord, get_section};
use artifacts::store::http::HttpStore;
use artifacts::store::workspace::WorkspaceStore;
use artifacts::store::{
    ArtifactEngine, ArtifactPatch, ArtifactStore, BlobInventory, BranchableStore, QueryBackend,
    RevisionLog, StoreError,
};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "artifacts-http-test-{}-{}-{n}",
        label,
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Spawns a real localhost Node HTTP server running the TypeScript `artifacts` runtime's
/// `createArtifactsHandler(new SqlSpaceStore(node:sqlite))` for true cross-language E2E tests.
struct TsArtifactsServer {
    child: Child,
    base_url: String,
    token: Option<String>,
}

impl TsArtifactsServer {
    fn start(token: Option<&str>, base_path: &str) -> Self {
        let ts_entry = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ts/src/index.ts");
        assert!(
            ts_entry.is_file(),
            "expected TS entry at {}",
            ts_entry.display()
        );

        let script = r#"
import http from "node:http";
import { DatabaseSync } from "node:sqlite";
import { pathToFileURL } from "node:url";

const entryUrl = pathToFileURL(process.env.ARTIFACTS_TS_ENTRY).href;
const { SqlSpaceStore, createArtifactsHandler } = await import(entryUrl);

const db = new DatabaseSync(":memory:");
const sql = {
  exec(query, ...bindings) {
    const stmt = db.prepare(query);
    const trimmed = query.trimStart().toUpperCase();
    if (trimmed.startsWith("SELECT") || trimmed.startsWith("PRAGMA")) {
      return { toArray: () => stmt.all(...bindings) };
    }
    stmt.run(...bindings);
    return { toArray: () => [] };
  },
};

const store = new SqlSpaceStore(sql);
const handler = createArtifactsHandler(store, {
  bearerToken: process.env.TEST_BEARER_TOKEN || undefined,
  basePath: process.env.TEST_BASE_PATH || "",
});

const server = http.createServer(async (req, res) => {
  try {
    const chunks = [];
    for await (const c of req) chunks.push(c);
    const body = chunks.length > 0 ? Buffer.concat(chunks) : undefined;
    const url = `http://127.0.0.1${req.url || "/"}`;
    const headers = new Headers();
    for (const [k, v] of Object.entries(req.headers)) {
      if (Array.isArray(v)) {
        for (const item of v) headers.append(k, item);
      } else if (v !== undefined) {
        headers.set(k, v);
      }
    }
    const init = { method: req.method, headers };
    if (body && req.method !== "GET" && req.method !== "HEAD") {
      init.body = body;
    }
    const resp = await handler(new Request(url, init));
    res.statusCode = resp.status;
    resp.headers.forEach((v, k) => res.setHeader(k, v));
    const buf = Buffer.from(await resp.arrayBuffer());
    res.end(buf);
  } catch (err) {
    res.statusCode = 500;
    res.setHeader("content-type", "application/json");
    res.end(JSON.stringify({ error: { kind: "io", message: String(err) } }));
  }
});

server.listen(0, "127.0.0.1", () => {
  const addr = server.address();
  process.stdout.write(`READY ${addr.port}\n`);
});
"#;

        let mut cmd = Command::new("node");
        cmd.args(["--input-type=module", "-e", script])
            .env("ARTIFACTS_TS_ENTRY", &ts_entry)
            .env("TEST_BASE_PATH", base_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(tok) = token {
            cmd.env("TEST_BEARER_TOKEN", tok);
        } else {
            cmd.env_remove("TEST_BEARER_TOKEN");
        }

        let mut child = cmd.spawn().expect("failed to spawn node server");
        let stdout = child.stdout.take().expect("node stdout piped");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .expect("read READY line from node server");
        let port: u16 = line
            .trim()
            .strip_prefix("READY ")
            .unwrap_or_else(|| panic!("unexpected node server startup output: '{line}'"))
            .parse()
            .expect("parse port");

        let normalized_base = base_path.trim_end_matches('/');
        let base_url = format!("http://127.0.0.1:{port}{normalized_base}");
        Self {
            child,
            base_url,
            token: token.map(str::to_string),
        }
    }

    fn url(&self) -> &str {
        &self.base_url
    }

    fn client(&self) -> HttpStore {
        HttpStore::new(&self.base_url, self.token.clone()).expect("build HttpStore")
    }
}

impl Drop for TsArtifactsServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn def_domain() -> ArtifactDefinition {
    serde_json::from_value(json!({
        "namespace": "product",
        "name": "domain",
        "version": 1,
        "id_prefix": "dom",
        "path": "domains/{slug}",
        "fields": {
            "title": { "type": "string", "required": true },
            "lede": { "type": "string", "required": true }
        }
    }))
    .unwrap()
}

fn def_option_v1() -> ArtifactDefinition {
    serde_json::from_value(json!({
        "namespace": "strategy",
        "name": "strategic_option",
        "version": 1,
        "id_prefix": "opt",
        "path": "options/{slug}",
        "fields": {
            "title": { "type": "string", "required": true },
            "area": { "type": "ref(dom)", "required": true },
            "status": { "type": "enum", "values": ["exploring", "active", "parked"], "required": true }
        }
    }))
    .unwrap()
}

fn def_option_v2() -> ArtifactDefinition {
    serde_json::from_value(json!({
        "namespace": "strategy",
        "name": "strategic_option",
        "version": 2,
        "id_prefix": "opt",
        "path": "options/{slug}",
        "fields": {
            "title": { "type": "string", "required": true },
            "domains": { "type": "list<ref(dom)>", "required": true },
            "status": { "type": "enum", "values": ["exploring", "active", "parked"], "default": "exploring" },
            "priority": { "type": "enum", "values": ["low", "medium", "high"], "default": "medium" },
            "diagram": { "type": "blob(image/*)", "required": false }
        },
        "body": {
            "sections": [
                { "name": "thesis", "mode": "replace", "required": true },
                { "name": "log", "mode": "append", "required": false }
            ]
        },
        "migration": {
            "from": 1,
            "upcast": [
                { "rename": { "from": "area", "to": "domains", "wrap_list": true } },
                { "default": { "field": "priority", "value": "medium" } }
            ]
        }
    }))
    .unwrap()
}

fn json_map(val: Value) -> Map<String, Value> {
    val.as_object().cloned().unwrap()
}

fn def_to_yaml(def: &ArtifactDefinition) -> String {
    let val = serde_json::to_value(def).unwrap();
    yaml_serde::to_string(&val).unwrap()
}

#[test]
fn rust_http_store_e2e_against_ts_sql_space_server() {
    let srv = TsArtifactsServer::start(Some("s3cr3t-cross-lang"), "/api");

    // Health is public even without token; protected endpoints reject missing/wrong token.
    let unauth = HttpStore::new(srv.url(), None).unwrap();
    unauth.health().expect("health should succeed without auth");
    let err = unauth.list_meta(None).unwrap_err();
    assert!(matches!(err, StoreError::Invalid(_)), "got {err:?}");

    let store = srv.client();
    store.put_def(&def_domain()).unwrap();
    store.put_def(&def_option_v1()).unwrap();
    store.put_def(&def_option_v2()).unwrap();
    assert_eq!(store.list_defs().unwrap().len(), 3);
    assert_eq!(
        store
            .get_def("strategy", "strategic_option", 2)
            .unwrap()
            .unwrap()
            .id_prefix,
        "opt"
    );

    let engine = ArtifactEngine::new(store.clone());

    // Create domain & upload blobs.
    let dom = engine
        .create(
            "product",
            "domain",
            None,
            json_map(json!({ "title": "Strategy", "lede": "Master plan." })),
            None,
            Some("strategy"),
        )
        .unwrap();
    assert_eq!(dom.record.key.as_str(), "product/domains/strategy");

    let png = store.put_blob(&[137, 80, 78, 71], "image/png").unwrap();
    let txt = store.put_blob(b"unreferenced", "text/plain").unwrap();
    let (fetched_meta, fetched_bytes) = store.get_blob(&png.digest).unwrap().unwrap();
    assert_eq!(fetched_meta.digest, png.digest);
    assert_eq!(fetched_meta.mime, "image/png");
    assert_eq!(fetched_bytes, vec![137, 80, 78, 71]);
    assert_eq!(store.list_blobs().unwrap().len(), 2);

    // Create v2 option with wiki-link & blob reference.
    let opt = engine
        .create(
            "strategy",
            "strategic_option",
            None,
            json_map(json!({
                "title": "Platform First",
                "domains": [dom.record.id.as_str()],
                "status": "active",
                "diagram": png.digest,
            })),
            Some(format!(
                "## thesis\n\nWin hosted teams alongside [[{}|Old Label]].\n\n## log\n\n- Day 1",
                dom.record.id
            )),
            Some("platform-first"),
        )
        .unwrap();
    assert_eq!(opt.record.id.as_str(), "opt-c2b7");
    assert_eq!(opt.refreshed_links, 1);
    let rev1 = opt.rev.clone().unwrap();
    assert!(rev1.starts_with("sha256:"));

    // Put a v1 record directly to test mixed-version FTS5 + `--as-latest` projection over HTTP.
    let v1_rec = ArtifactRecord {
        key: CanonicalKey::parse("strategy/options/legacy").unwrap(),
        shape: ShapeRef::parse("strategy/strategic_option@1").unwrap(),
        id: ShortId::parse("opt-v1ab").unwrap(),
        fields: json_map(json!({
            "title": "Legacy Option",
            "area": dom.record.id.as_str(),
            "status": "active"
        })),
        body: None,
        rev: None,
    };
    store.put(&v1_rec, None).unwrap();

    // Native FTS5 prefix search over HTTP.
    let fts_hits = store
        .search_native(&Query {
            text: Some("host".into()),
            ..Query::default()
        })
        .unwrap();
    assert_eq!(fts_hits.len(), 1);
    assert_eq!(fts_hits[0].key, "strategy/options/platform-first");

    // Read-time upcast (`as_latest: true`) search over HTTP returns both v1 and v2.
    let projected = store
        .search_native(&Query {
            artifact_type: Some("strategic_option".into()),
            where_eq: vec![
                ("priority".into(), "medium".into()),
                ("domains".into(), dom.record.id.to_string()),
            ],
            as_latest: true,
            ..Query::default()
        })
        .unwrap();
    assert_eq!(projected.len(), 2);

    // Native FK backlinks over HTTP.
    let graph = store
        .links_native(dom.record.id.as_str(), LinkDirection::In, 1)
        .unwrap();
    assert_eq!(graph.edges.len(), 3);

    // CAS conflict returns structured StoreError::Conflict with actual rev.
    let conflict = engine
        .update(
            opt.record.id.as_str(),
            &ArtifactPatch {
                set_fields: json_map(json!({ "priority": "high" })),
                ..ArtifactPatch::default()
            },
            Some("sha256:stale00000000000"),
            None,
            false,
        )
        .unwrap_err();
    assert!(
        matches!(
            conflict,
            StoreError::Conflict { ref actual, .. } if actual == &rev1
        ),
        "expected Conflict with actual={rev1}, got {conflict:?}"
    );

    // Matching CAS update succeeds; log is newest-first; get_at returns rev1 snapshot.
    let updated = engine
        .update(
            opt.record.id.as_str(),
            &ArtifactPatch {
                set_fields: json_map(json!({ "priority": "high" })),
                append_sections: vec![("log".into(), "- Day 2".into())],
                ..ArtifactPatch::default()
            },
            Some(&rev1),
            None,
            false,
        )
        .unwrap();
    let rev2 = updated.rev.clone().unwrap();
    assert_eq!(
        get_section(updated.record.body.as_deref().unwrap(), "log").as_deref(),
        Some("- Day 1\n- Day 2")
    );
    let history = store.log(&opt.record.key).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].rev, rev2);
    assert_eq!(history[1].rev, rev1);
    let snap1 = store.get_at(&opt.record.key, &rev1).unwrap().unwrap();
    assert_eq!(snap1.fields.get("priority"), Some(&json!("medium")));

    // Blob GC removes unreferenced text blob, retains referenced PNG.
    let mut keep = HashSet::new();
    keep.insert(png.digest.clone());
    let removed = store.gc_blobs(&keep).unwrap();
    assert_eq!(removed, vec![txt.digest]);
    assert_eq!(store.list_blobs().unwrap().len(), 1);

    // Dolt-style branch create, isolated writes, diff, 3-way merge, and post-merge FK guard.
    store.branch_create("exp", None).unwrap();
    assert_eq!(store.branch_list().unwrap(), vec!["main", "exp"]);

    let exp = store.with_branch("exp").unwrap();
    let exp_engine = ArtifactEngine::new(exp.clone());

    engine
        .update(
            opt.record.id.as_str(),
            &ArtifactPatch {
                set_fields: json_map(json!({ "status": "parked" })),
                append_sections: vec![("log".into(), "- Main branch note".into())],
                ..ArtifactPatch::default()
            },
            None,
            None,
            false,
        )
        .unwrap();
    exp_engine
        .update(
            opt.record.id.as_str(),
            &ArtifactPatch {
                set_fields: json_map(json!({ "priority": "low" })),
                append_sections: vec![("log".into(), "- Exp branch note".into())],
                ..ArtifactPatch::default()
            },
            None,
            None,
            false,
        )
        .unwrap();

    let diffs = store.branch_diff("exp").unwrap();
    assert_eq!(diffs.len(), 1);
    let conflicts = store.branch_merge("exp").unwrap();
    assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");

    let merged = store.get(&opt.record.key).unwrap().unwrap();
    assert_eq!(merged.fields.get("status"), Some(&json!("parked")));
    assert_eq!(merged.fields.get("priority"), Some(&json!("low")));
    let merged_log = get_section(merged.body.as_deref().unwrap(), "log").unwrap();
    assert!(merged_log.contains("- Main branch note"));
    assert!(merged_log.contains("- Exp branch note"));

    // Deleting referenced domain on branch is blocked at merge time with StoreError::Validation.
    store.branch_create("bad-del", None).unwrap();
    let bad = store.with_branch("bad-del").unwrap();
    bad.delete(&dom.record.key, None).unwrap();
    let merge_err = store.branch_merge("bad-del").unwrap_err();
    assert!(
        matches!(
            merge_err,
            StoreError::Validation(ref issues) if issues.iter().any(|i| i.code == "dangling_ref")
        ),
        "expected Validation dangling_ref, got {merge_err:?}"
    );
}

#[test]
fn mixed_workspace_fs_and_api_mounts_work_seamlessly() {
    let srv = TsArtifactsServer::start(None, "");
    let dir = temp_dir("mixed-fs-api");
    let defs_dir = dir.join(".artifacts/defs");
    fs::create_dir_all(&defs_dir).unwrap();
    fs::write(defs_dir.join("domain.v1.yml"), def_to_yaml(&def_domain())).unwrap();
    fs::write(
        defs_dir.join("strategic_option.v2.yml"),
        def_to_yaml(&def_option_v2()),
    )
    .unwrap();

    let cfg_path = dir.join("artifacts.yml");
    fs::write(
        &cfg_path,
        format!(
            "version: 1\ndefinitions:\n  - .artifacts/defs\nmounts:\n  - match: \"product/*\"\n    backend: fs\n    layout: directory\n    root: product\n  - match: \"strategy/*\"\n    backend: api\n    url: \"{}\"\n",
            srv.url()
        ),
    )
    .unwrap();

    let ws = WorkspaceStore::from_config_file(&cfg_path).unwrap();
    assert!(ws.has_api());
    let engine = ArtifactEngine::new(ws.clone());

    // Domain writes to local filesystem; option writes to remote TS HTTP server.
    let dom = engine
        .create(
            "product",
            "domain",
            None,
            json_map(json!({ "title": "Strategy", "lede": "Local markdown domain." })),
            None,
            Some("strategy"),
        )
        .unwrap();
    assert!(
        dir.join("product/domains/strategy.yml").is_file()
            || dir.join("product/domains/strategy.md").is_file()
    );

    let opt = engine
        .create(
            "strategy",
            "strategic_option",
            None,
            json_map(json!({
                "title": "Cloud Sync",
                "domains": [dom.record.id.as_str()],
                "status": "active"
            })),
            Some("## thesis\n\nBridges local repo files and hosted API.".to_string()),
            Some("cloud-sync"),
        )
        .unwrap();

    // Confirm remote server holds ONLY the strategy record, while FS holds the domain.
    let remote = srv.client();
    assert_eq!(remote.list_meta(None).unwrap().len(), 1);
    assert!(remote.get(&opt.record.key).unwrap().is_some());
    assert!(remote.get(&dom.record.key).unwrap().is_none());

    // Unified WorkspaceStore sees both records, passes cross-mount FK check, and resolves backlinks!
    assert_eq!(ws.list_meta(None).unwrap().len(), 2);
    let report = engine.check().unwrap();
    assert!(report.ok, "unexpected check errors: {:?}", report.errors);

    let backlinks = ws
        .links_native(dom.record.id.as_str(), LinkDirection::In, 1)
        .unwrap();
    assert_eq!(backlinks.edges.len(), 1);
    assert_eq!(backlinks.edges[0].from_id, opt.record.id.as_str());

    // Revision log routes cleanly to the API mount for the remote record.
    assert_eq!(ws.log(&opt.record.key).unwrap().len(), 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_api_and_sync_roundtrip_between_fs_and_http() {
    let srv = TsArtifactsServer::start(Some("cli-sync-tok"), "/v0");
    let bin = env!("CARGO_BIN_EXE_artifacts");

    // Prepare a local FS workspace with definitions, records, and a blob.
    let src_dir = temp_dir("cli-sync-src");
    let defs_dir = src_dir.join(".artifacts/defs");
    fs::create_dir_all(&defs_dir).unwrap();
    fs::write(defs_dir.join("domain.v1.yml"), def_to_yaml(&def_domain())).unwrap();
    fs::write(
        defs_dir.join("strategic_option.v2.yml"),
        def_to_yaml(&def_option_v2()),
    )
    .unwrap();
    let src_cfg = src_dir.join("artifacts.yml");
    fs::write(
        &src_cfg,
        "version: 1\ndefinitions:\n  - .artifacts/defs\nmounts:\n  - match: \"*\"\n    backend: fs\n    layout: directory\n    root: data\n",
    )
    .unwrap();

    let src_ws = WorkspaceStore::from_config_file(&src_cfg).unwrap();
    let png = src_ws
        .put_blob(&[137, 80, 78, 71, 13, 10], "image/png")
        .unwrap();
    let src_engine = ArtifactEngine::new(src_ws);
    let dom = src_engine
        .create(
            "product",
            "domain",
            None,
            json_map(json!({ "title": "Strategy", "lede": "Synced domain." })),
            None,
            Some("strategy"),
        )
        .unwrap();
    src_engine
        .create(
            "strategy",
            "strategic_option",
            None,
            json_map(json!({
                "title": "Hybrid Edge",
                "domains": [dom.record.id.as_str()],
                "diagram": png.digest,
            })),
            Some("## thesis\n\nSync seamlessly between Git and Cloudflare DO.".to_string()),
            Some("hybrid-edge"),
        )
        .unwrap();

    // 1. CLI sync FS -> HTTP API using custom --to-token-env.
    let out1 = Command::new(bin)
        .args([
            "--json",
            "sync",
            "--from",
            &format!("fs:{}", src_cfg.display()),
            "--to",
            srv.url(),
            "--to-token-env",
            "CUSTOM_SYNC_TOK",
        ])
        .env("CUSTOM_SYNC_TOK", "cli-sync-tok")
        .output()
        .expect("run artifacts sync fs->http");
    assert!(
        out1.status.success(),
        "sync fs->http failed: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let rep1: Value = serde_json::from_slice(&out1.stdout).unwrap();
    assert_eq!(rep1["definitions_copied"], 2);
    assert_eq!(rep1["records_copied"], 2);
    assert_eq!(rep1["blobs_copied"], 1);

    // 2. Second sync is 100% idempotent.
    let out2 = Command::new(bin)
        .args([
            "--json",
            "sync",
            "--from",
            &format!("fs:{}", src_cfg.display()),
            "--to",
            &format!("api:{}", srv.url()),
        ])
        .env("ARTIFACTS_TOKEN", "cli-sync-tok")
        .output()
        .expect("run repeat artifacts sync");
    assert!(out2.status.success());
    let rep2: Value = serde_json::from_slice(&out2.stdout).unwrap();
    assert_eq!(rep2["records_copied"], 0);
    assert_eq!(rep2["records_skipped"], 2);
    assert_eq!(rep2["blobs_skipped"], 1);

    // 3. Direct CLI `--api` commands (ls, search, branch ls) work against the live TS server.
    let ls_out = Command::new(bin)
        .args([
            "--api",
            srv.url(),
            "--token-env",
            "MY_API_TOK",
            "--json",
            "ls",
        ])
        .env("MY_API_TOK", "cli-sync-tok")
        .output()
        .expect("run artifacts --api ls");
    assert!(
        ls_out.status.success(),
        "cli --api ls failed: {}",
        String::from_utf8_lossy(&ls_out.stderr)
    );
    let ls_json: Value = serde_json::from_slice(&ls_out.stdout).unwrap();
    assert_eq!(ls_json.as_array().unwrap().len(), 2);

    let search_out = Command::new(bin)
        .args(["--api", srv.url(), "--json", "search", "Cloudflare"])
        .env("ARTIFACTS_TOKEN", "cli-sync-tok")
        .output()
        .expect("run artifacts --api search");
    assert!(search_out.status.success());
    let search_json: Value = serde_json::from_slice(&search_out.stdout).unwrap();
    assert_eq!(search_json.as_array().unwrap().len(), 1);

    let br_out = Command::new(bin)
        .args(["--api", srv.url(), "--json", "branch", "ls"])
        .env("ARTIFACTS_TOKEN", "cli-sync-tok")
        .output()
        .expect("run artifacts --api branch ls");
    assert!(br_out.status.success());
    let br_json: Value = serde_json::from_slice(&br_out.stdout).unwrap();
    assert_eq!(br_json["branches"], json!(["main"]));

    // 4. Reverse sync HTTP API -> fresh FS workspace reproduces every def, record, and blob.
    let dst_dir = temp_dir("cli-sync-dst");
    let dst_cfg = dst_dir.join("artifacts.yml");
    fs::write(
        &dst_cfg,
        "version: 1\ndefinitions:\n  - .artifacts/defs\nmounts:\n  - match: \"*\"\n    backend: fs\n    layout: directory\n    root: data\n",
    )
    .unwrap();
    let rev_out = Command::new(bin)
        .args([
            "--json",
            "sync",
            "--from",
            srv.url(),
            "--to",
            &format!("fs:{}", dst_cfg.display()),
        ])
        .env("ARTIFACTS_TOKEN", "cli-sync-tok")
        .output()
        .expect("run artifacts sync http->fs");
    assert!(
        rev_out.status.success(),
        "sync http->fs failed: {}",
        String::from_utf8_lossy(&rev_out.stderr)
    );
    let rev_rep: Value = serde_json::from_slice(&rev_out.stdout).unwrap();
    assert_eq!(rev_rep["definitions_copied"], 2);
    assert_eq!(rev_rep["records_copied"], 2);
    assert_eq!(rev_rep["blobs_copied"], 1);

    let dst_ws = WorkspaceStore::from_config_file(&dst_cfg).unwrap();
    assert_eq!(dst_ws.list_meta(None).unwrap().len(), 2);
    assert!(dst_ws.get_blob(&png.digest).unwrap().is_some());

    let _ = fs::remove_dir_all(&src_dir);
    let _ = fs::remove_dir_all(&dst_dir);
}

#[test]
fn config_validation_rejects_invalid_api_mounts_and_blobs() {
    let bad_cases = [
        // Missing url
        "version: 1\nmounts:\n  - match: \"*\"\n    backend: api\n",
        // Non-http(s) scheme
        "version: 1\nmounts:\n  - match: \"*\"\n    backend: api\n    url: \"ftp://example.com\"\n",
        // Embedded credentials
        "version: 1\nmounts:\n  - match: \"*\"\n    backend: api\n    url: \"https://user:pass@example.com\"\n",
        // Query string
        "version: 1\nmounts:\n  - match: \"*\"\n    backend: api\n    url: \"https://example.com?a=1\"\n",
        // Invalid token_env name
        "version: 1\nmounts:\n  - match: \"*\"\n    backend: api\n    url: \"https://example.com\"\n    token_env: \"123-BAD\"\n",
        // Invalid branch name
        "version: 1\nmounts:\n  - match: \"*\"\n    backend: api\n    url: \"https://example.com\"\n    branch: \"../escape\"\n",
        // Invalid blobs api url
        "version: 1\nblobs:\n  backend: api\n  url: \"not-a-url\"\n",
    ];
    for raw in bad_cases {
        assert!(
            WorkspaceConfig::from_yaml(raw).is_err(),
            "expected invalid config to fail:\n{raw}"
        );
    }

    // Invalid token_env with whitespace must be rejected too.
    let cred_err = WorkspaceConfig::from_yaml(
        "version: 1\nmounts:\n  - match: \"*\"\n    backend: api\n    url: \"https://alice:topsecret@example.com\"\n",
    )
    .unwrap_err();
    assert!(
        !cred_err.contains("topsecret"),
        "config error leaked credentials: {cred_err}"
    );
    assert!(
        WorkspaceConfig::from_yaml(
            "version: 1\nmounts:\n  - match: \"*\"\n    backend: api\n    url: \"https://example.com\"\n    token_env: \" ARTIFACTS_TOKEN \"\n",
        )
        .is_err()
    );

    let valid = WorkspaceConfig::from_yaml(
        "version: 1\nblobs:\n  backend: api\n  url: \"https://api.example.com\"\n  token_env: ARTIFACTS_TOKEN\nmounts:\n  - match: \"*\"\n    backend: api\n    url: \"https://api.example.com/space\"\n    token_env: ARTIFACTS_TOKEN\n    branch: main\n",
    )
    .expect("valid api config should pass");
    assert_eq!(
        valid.blob_api_config(),
        Some(("https://api.example.com", Some("ARTIFACTS_TOKEN")))
    );
    let _ = Path::new(".");
}

#[test]
fn structural_404_and_cli_token_env_validation_fail_loudly() {
    let srv = TsArtifactsServer::start(Some("tok-123"), "/api");
    let key = CanonicalKey::parse("product/domains/missing").unwrap();

    // Normal missing lookup on valid route & branch returns Ok(None).
    let ok_client = srv.client();
    assert!(ok_client.get(&key).unwrap().is_none());

    // Wrong basePath returns a structural 404 -> Err, NOT Ok(None).
    let wrong_base = format!("{}/wrong", srv.url());
    let bad_route = HttpStore::new(&wrong_base, Some("tok-123".into())).unwrap();
    let route_err = bad_route.get(&key).unwrap_err();
    assert!(
        matches!(route_err, StoreError::NotFound(ref m) if m.contains("route not found")),
        "expected structural route 404 error, got {route_err:?}"
    );

    // Nonexistent branch returns a structural 404 -> Err, NOT Ok(None).
    let bad_branch = ok_client.with_branch("nonexistent").unwrap();
    let br_err = bad_branch.get(&key).unwrap_err();
    assert!(
        matches!(br_err, StoreError::NotFound(ref m) if m.contains("branch 'nonexistent'")),
        "expected structural branch 404 error, got {br_err:?}"
    );

    // Explicit --token-env pointing to an unset env var fails loudly (non-zero).
    let bin = env!("CARGO_BIN_EXE_artifacts");
    let unset_out = Command::new(bin)
        .args([
            "--api",
            srv.url(),
            "--token-env",
            "DEFINITELY_UNSET_TOK",
            "ls",
        ])
        .env_remove("DEFINITELY_UNSET_TOK")
        .output()
        .expect("run cli with unset token-env");
    assert!(!unset_out.status.success());
    let stderr = String::from_utf8_lossy(&unset_out.stderr);
    assert!(
        stderr.contains("DEFINITELY_UNSET_TOK"),
        "expected missing env var name in stderr: {stderr}"
    );

    // Passing --from-token-env with a non-API --from spec fails with usage error (exit 2).
    let bad_sync = Command::new(bin)
        .args([
            "sync",
            "--from",
            "fs:./artifacts.yml",
            "--to",
            srv.url(),
            "--from-token-env",
            "SOME_TOK",
        ])
        .output()
        .expect("run sync with --from-token-env on fs spec");
    assert_eq!(bad_sync.status.code(), Some(2));
    let sync_err = String::from_utf8_lossy(&bad_sync.stderr);
    assert!(
        sync_err.contains("--from-token-env"),
        "expected flag name in usage error: {sync_err}"
    );
}

#[test]
fn same_server_multi_branch_api_mounts_respect_ownership_and_deduplicate_ops() {
    let srv = TsArtifactsServer::start(None, "");
    let remote_main = srv.client();
    remote_main.branch_create("exp", None).unwrap();

    let dir = temp_dir("multi-branch-api");
    let cfg_path = dir.join("artifacts.yml");
    fs::write(
        &cfg_path,
        format!(
            "version: 1\nmounts:\n  - match: \"product/*\"\n    backend: api\n    url: \"{}\"\n    branch: main\n  - match: \"strategy/*\"\n    backend: api\n    url: \"{}\"\n    branch: exp\n",
            srv.url(),
            srv.url()
        ),
    )
    .unwrap();

    let ws = WorkspaceStore::from_config_file(&cfg_path).unwrap();

    // Server-global put_def & branch_create deduplicate same-server mounts instead of failing twice.
    ws.put_def(&def_domain()).unwrap();
    ws.put_def(&def_option_v2()).unwrap();
    ws.branch_create("qa", None).unwrap();
    let branches = ws.branch_list().unwrap();
    assert!(branches.contains(&"qa".to_string()));

    // Seed a domain on main and a conflicting strategy record on BOTH main (stale) and exp (active).
    let engine = ArtifactEngine::new(ws.clone());
    let dom = engine
        .create(
            "product",
            "domain",
            None,
            json_map(json!({ "title": "Core", "lede": "Main branch domain." })),
            None,
            Some("core"),
        )
        .unwrap();

    let opt_key = CanonicalKey::parse("strategy/options/active-exp-option").unwrap();
    let stale_main_opt = ArtifactRecord {
        key: opt_key.clone(),
        shape: ShapeRef::parse("strategy/strategic_option@2").unwrap(),
        id: ShortId::parse("opt-1111").unwrap(),
        fields: json_map(json!({
            "title": "Stale Main Option",
            "domains": [dom.record.id.as_str()],
            "status": "parked",
            "priority": "low"
        })),
        body: Some("## thesis\n\nStale on main.".into()),
        rev: None,
    };
    remote_main.put(&stale_main_opt, None).unwrap();

    let active_exp_opt = engine
        .create(
            "strategy",
            "strategic_option",
            None,
            json_map(json!({
                "title": "Active Exp Option",
                "domains": [dom.record.id.as_str()],
                "status": "active"
            })),
            Some("## thesis\n\nOwned by exp mount.".into()),
            None,
        )
        .unwrap();
    assert_eq!(active_exp_opt.record.key, opt_key);

    // Workspace get & list_meta return ONLY the owning mount's version (exp, not stale main).
    let got = ws.get(&opt_key).unwrap().unwrap();
    assert_eq!(got.fields.get("title"), Some(&json!("Active Exp Option")));

    let metas = ws.list_meta(None).unwrap();
    assert_eq!(metas.len(), 2);

    // Workspace delete removes the record from its owning mount (exp) without deleting stale main!
    ws.delete(&opt_key, None).unwrap();
    assert!(ws.get(&opt_key).unwrap().is_none());
    assert!(
        remote_main.get(&opt_key).unwrap().is_some(),
        "delete must not touch non-owning main branch"
    );
    assert!(
        remote_main
            .with_branch("exp")
            .unwrap()
            .get(&opt_key)
            .unwrap()
            .is_none(),
        "delete must remove record from owning exp branch"
    );

    let _ = fs::remove_dir_all(&dir);
}
