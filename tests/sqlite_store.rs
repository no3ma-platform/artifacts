#![cfg(feature = "sqlite")]

use artifacts::config::WorkspaceConfig;
use artifacts::core::definition::ArtifactDefinition;
use artifacts::core::key::CanonicalKey;
use artifacts::core::query::{LinkDirection, Query};
use artifacts::store::fs::FsStore;
use artifacts::store::sqlite::{SqliteSearchIndex, SqliteStore};
use artifacts::store::workspace::{SyncOptions, WorkspaceStore, sync_stores};
use artifacts::store::{
    ArtifactEngine, ArtifactPatch, ArtifactStore, BlobInventory, BranchableStore, QueryBackend,
    RevisionLog, StoreError,
};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "artifacts-sqlite-test-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

const DECISION_V1: &str = r#"
namespace: product
name: decision
version: 1
id_prefix: dec
path: "decisions/{slug}"
fields:
  title: { type: string, required: true }
  status: { type: enum, values: [draft, decided], required: true, default: draft }
  owner: { type: string }
  spec_blob: { type: "blob(image/*, application/pdf)" }
  related: { type: "list<ref(dec, exp)>" }
body:
  sections:
    - name: Context
      required: true
    - name: Log
      mode: append
"#;

const DECISION_V2: &str = r#"
namespace: product
name: decision
version: 2
id_prefix: dec
path: "decisions/{slug}"
fields:
  title: { type: string, required: true }
  state: { type: enum, values: [draft, decided, superseded], required: true, default: draft }
  owner: { type: string }
  priority: { type: enum, values: [low, medium, high], default: medium }
  spec_blob: { type: "blob(image/*, application/pdf)" }
  related: { type: "list<ref(dec, exp)>" }
body:
  sections:
    - name: Context
      required: true
    - name: Log
      mode: append
migration:
  from: 1
  upcast:
    - rename: { from: status, to: state }
    - default: { field: priority, value: medium }
"#;

const EXPERIMENT_V1: &str = r#"
namespace: product
name: experiment
version: 1
id_prefix: exp
path: "experiments/{slug}"
fields:
  title: { type: string, required: true }
  decision: { type: "ref(dec)", required: true }
  outcome: { type: string }
body:
  sections:
    - name: Notes
      mode: append
"#;

fn fields_from(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

fn write_def(root: &Path, ns: &str, name: &str, ver: u32, yaml: &str) {
    let dir = root.join("defs").join(ns).join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(format!("{ver}.yml")), yaml).unwrap();
}

#[test]
fn sqlite_store_parity_crud_cas_blobs_and_mixed_version_search() {
    let db = SqliteStore::open_in_memory().unwrap();
    let d1 = ArtifactDefinition::from_yaml(DECISION_V1).unwrap();
    let d2 = ArtifactDefinition::from_yaml(DECISION_V2).unwrap();
    let e1 = ArtifactDefinition::from_yaml(EXPERIMENT_V1).unwrap();
    db.put_def(&d1).unwrap();
    db.put_def(&e1).unwrap();

    // Immutable definitions reject overwrites.
    assert!(db.put_def(&d1).is_err());

    let engine = ArtifactEngine::new(db);

    // Upload a valid PDF blob and an unreferenced PNG blob.
    let pdf = engine
        .store
        .put_blob(b"%PDF-1.7 test", "application/pdf")
        .unwrap();
    let orphan = engine
        .store
        .put_blob(b"orphan-image-bytes", "image/png")
        .unwrap();
    assert_eq!(engine.store.list_blobs().unwrap().len(), 2);

    // Create a v1 decision referencing the PDF blob.
    let created = engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({
                "title": "Checkout Latency Plan",
                "status": "decided",
                "spec_blob": pdf.digest,
            })),
            Some("## Context\nReduce checkout p99 below 200ms.\n\n## Log\n- Initial draft".into()),
            Some("seed-1"),
        )
        .unwrap();
    assert_eq!(created.record.shape.to_string(), "product/decision@1");
    let rev1 = created.rev.clone().unwrap();

    // Register v2 definition AFTER v1 record exists (lazy migration!).
    engine.store.put_def(&d2).unwrap();

    // Create a v2 decision referencing the v1 decision.
    let created_v2 = engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({
                "title": "Payment Retry Policy",
                "state": "decided",
                "priority": "high",
                "related": [created.record.id.as_str()],
            })),
            Some(format!(
                "## Context\nFollows [[{}|Old Label]] for checkout reliability.",
                created.record.id
            )),
            Some("seed-2"),
        )
        .unwrap();
    assert_eq!(created_v2.record.shape.to_string(), "product/decision@2");
    assert_eq!(created_v2.refreshed_links, 1);
    assert!(
        created_v2
            .record
            .body
            .as_deref()
            .unwrap()
            .contains(&format!("[[{}|Checkout Latency Plan]]", created.record.id))
    );

    // Check passes cleanly (v1 validates against v1, v2 against v2, behind advisory emitted).
    let report = engine.check().unwrap();
    assert!(report.ok, "unexpected errors: {:?}", report.errors);
    assert_eq!(report.behind.len(), 1);
    assert_eq!(report.behind[0].id, created.record.id.as_str());

    // Native search without `--as-latest` only matches v2 on `state=decided`.
    let q_raw = Query {
        where_eq: vec![("state".into(), "decided".into())],
        ..Query::default()
    };
    let hits_raw = engine.store.search_native(&q_raw).unwrap();
    assert_eq!(hits_raw.len(), 1);
    assert_eq!(hits_raw[0].id, created_v2.record.id.as_str());

    // Native search WITH `--as-latest` projects v1 -> v2 in memory and matches both!
    let q_latest = Query {
        where_eq: vec![("state".into(), "decided".into())],
        as_latest: true,
        ..Query::default()
    };
    let hits_latest = engine.store.search_native(&q_latest).unwrap();
    assert_eq!(hits_latest.len(), 2);

    // Optimistic CAS conflict rejects stale rev.
    let patch = ArtifactPatch {
        set_fields: fields_from(json!({ "owner": "alice" })),
        ..ArtifactPatch::default()
    };
    let updated = engine
        .update(created.record.id.as_str(), &patch, Some(&rev1), None, false)
        .unwrap();
    assert_ne!(updated.rev.as_deref(), Some(rev1.as_str()));

    let stale = engine.update(created.record.id.as_str(), &patch, Some(&rev1), None, false);
    assert!(matches!(stale, Err(StoreError::Conflict { .. })));

    // Blob GC removes only the unreferenced orphan blob.
    let referenced = engine.referenced_blobs().unwrap();
    assert!(referenced.contains(&pdf.digest));
    let removed = engine.store.gc_blobs(&referenced).unwrap();
    assert_eq!(removed, vec![orphan.digest.clone()]);
    assert!(engine.store.get_blob(&orphan.digest).unwrap().is_none());
    assert!(engine.store.get_blob(&pdf.digest).unwrap().is_some());

    // Delete refusal when incoming FK exists, unless force=true.
    assert!(matches!(
        engine.remove(created.record.id.as_str(), false),
        Err(StoreError::Validation(_))
    ));
    engine.remove(created_v2.record.id.as_str(), false).unwrap();
    engine.remove(created.record.id.as_str(), false).unwrap();
    assert!(engine.store.list_meta(None).unwrap().is_empty());
}

#[test]
fn sqlite_fts5_ranking_special_chars_links_and_rebuild() {
    let db = SqliteStore::open_in_memory().unwrap();
    db.put_def(&ArtifactDefinition::from_yaml(DECISION_V1).unwrap())
        .unwrap();
    db.put_def(&ArtifactDefinition::from_yaml(EXPERIMENT_V1).unwrap())
        .unwrap();
    let engine = ArtifactEngine::new(db);

    let d_body = engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({ "title": "Storage Architecture" })),
            Some("## Context\nEvaluate quantum caching for fast reads.".into()),
            Some("d1"),
        )
        .unwrap();
    let d_title = engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({ "title": "Quantum Caching Strategy" })),
            Some("## Context\nGeneral notes about storage.".into()),
            Some("d2"),
        )
        .unwrap();
    let exp = engine
        .create(
            "product",
            "experiment",
            None,
            fields_from(json!({
                "title": "Benchmark Run",
                "decision": d_title.record.id.as_str(),
            })),
            Some(format!(
                "## Notes\nCompares against [[{}]] under load.",
                d_body.record.id
            )),
            Some("e1"),
        )
        .unwrap();

    // Title hit strictly outranks body-only hit via FTS5.
    let hits = engine
        .store
        .search_native(&Query {
            text: Some("quantum caching".into()),
            ..Query::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].id, d_title.record.id.as_str());
    assert!(hits[0].score > hits[1].score);

    // Special characters / FTS5 operators (hyphen, colon, quotes, NOT) never crash.
    let id_hits = engine
        .store
        .search_native(&Query {
            text: Some(format!("{} \"quantum\"", d_title.record.id)),
            ..Query::default()
        })
        .unwrap();
    assert_eq!(id_hits.len(), 1);
    assert_eq!(id_hits[0].id, d_title.record.id.as_str());

    let op_hits = engine
        .store
        .search_native(&Query {
            text: Some("NOT OR (storage:test)".into()),
            ..Query::default()
        })
        .unwrap();
    assert!(op_hits.is_empty());

    // Native link traversal uses `record_links` index.
    let out_graph = engine
        .store
        .links_native(exp.record.id.as_str(), LinkDirection::Out, 1)
        .unwrap();
    assert_eq!(out_graph.edges.len(), 2);
    let in_graph = engine
        .store
        .links_native(d_title.record.id.as_str(), LinkDirection::In, 1)
        .unwrap();
    assert_eq!(in_graph.edges.len(), 1);
    assert_eq!(in_graph.edges[0].from_id, exp.record.id.as_str());

    // Rebuilding derived FTS5 & FK tables preserves identical search & link results.
    engine.store.rebuild_indexes().unwrap();
    let hits_after = engine
        .store
        .search_native(&Query {
            text: Some("quantum caching".into()),
            ..Query::default()
        })
        .unwrap();
    assert_eq!(hits_after.len(), 2);
    assert_eq!(hits_after[0].id, d_title.record.id.as_str());
    let out_after = engine
        .store
        .links_native(exp.record.id.as_str(), LinkDirection::Out, 1)
        .unwrap();
    assert_eq!(out_after.edges.len(), 2);
}

#[test]
fn sqlite_revision_log_and_point_in_time_reads() {
    let db = SqliteStore::open_in_memory().unwrap();
    db.put_def(&ArtifactDefinition::from_yaml(DECISION_V1).unwrap())
        .unwrap();
    let engine = ArtifactEngine::new(db);

    let r1 = engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({ "title": "API Auth", "status": "draft" })),
            Some("## Context\nv1 context".into()),
            Some("auth"),
        )
        .unwrap();
    let key = r1.record.key.clone();
    let rev1 = r1.rev.clone().unwrap();

    let r2 = engine
        .update(
            key.as_str(),
            &ArtifactPatch {
                set_fields: fields_from(json!({ "status": "decided", "owner": "timo" })),
                set_sections: vec![("Context".into(), "v2 decided context".into())],
                ..ArtifactPatch::default()
            },
            Some(&rev1),
            None,
            false,
        )
        .unwrap();
    let rev2 = r2.rev.clone().unwrap();

    let entries = engine.store.log(&key).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].rev, rev2);
    assert_eq!(entries[0].message.as_deref(), Some("update"));
    assert_eq!(entries[1].rev, rev1);
    assert_eq!(entries[1].message.as_deref(), Some("create"));

    let snap1 = engine.store.get_at(&key, &rev1).unwrap().unwrap();
    assert_eq!(snap1.fields["status"], json!("draft"));
    assert!(snap1.fields.get("owner").is_none());

    let snap2 = engine.store.get_at(&key, &rev2).unwrap().unwrap();
    assert_eq!(snap2.fields["status"], json!("decided"));
    assert_eq!(snap2.fields["owner"], json!("timo"));

    // Deleting appends a distinct tombstone revision while ALL historical snapshots stay readable.
    engine.remove(key.as_str(), false).unwrap();
    let entries_after = engine.store.log(&key).unwrap();
    assert_eq!(entries_after.len(), 3);
    assert_eq!(entries_after[0].message.as_deref(), Some("delete"));
    assert_ne!(entries_after[0].rev, rev2);
    assert!(engine.store.get_at(&key, &rev1).unwrap().is_some());
    assert!(engine.store.get_at(&key, &rev2).unwrap().is_some());
    assert!(
        engine
            .store
            .get_at(&key, &entries_after[0].rev)
            .unwrap()
            .is_none()
    );
}

#[test]
fn sqlite_branches_disjoint_merge_and_conflict_rollback() {
    let main_store = SqliteStore::open_in_memory().unwrap();
    main_store
        .put_def(&ArtifactDefinition::from_yaml(DECISION_V1).unwrap())
        .unwrap();
    let main_engine = ArtifactEngine::new(main_store.clone());

    let base = main_engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({ "title": "Pricing Tiers", "status": "draft" })),
            Some("## Context\nInitial pricing draft.\n\n## Log\n- Seeded".into()),
            Some("pricing"),
        )
        .unwrap();
    let key = base.record.key.clone();

    // Fork branch `agent-a` from `main`.
    main_store.branch_create("agent-a", None).unwrap();
    assert_eq!(main_store.branch_list().unwrap(), vec!["main", "agent-a"]);

    // Main edits `owner` + appends to `Log`.
    main_engine
        .update(
            key.as_str(),
            &ArtifactPatch {
                set_fields: fields_from(json!({ "owner": "main-owner" })),
                append_sections: vec![("Log".into(), "- Main updated owner".into())],
                ..ArtifactPatch::default()
            },
            None,
            None,
            false,
        )
        .unwrap();

    // Branch `agent-a` edits `status` + appends to `Log` + adds a new record.
    let branch_a = main_store.with_branch("agent-a").unwrap();
    let branch_a_engine = ArtifactEngine::new(branch_a);
    branch_a_engine
        .update(
            key.as_str(),
            &ArtifactPatch {
                set_fields: fields_from(json!({ "status": "decided" })),
                append_sections: vec![("Log".into(), "- Agent A finalized status".into())],
                ..ArtifactPatch::default()
            },
            None,
            None,
            false,
        )
        .unwrap();
    let added_on_a = branch_a_engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({ "title": "Billing Cadence", "status": "draft" })),
            Some("## Context\nMonthly vs annual.".into()),
            Some("billing"),
        )
        .unwrap();

    // `branch_diff` reports both the modified record and the newly added record.
    let diffs = main_store.branch_diff("agent-a").unwrap();
    assert_eq!(diffs.len(), 2);

    // Clean 3-way merge applies disjoint field edits + both append-only Log additions + new record!
    let conflicts = main_store.branch_merge("agent-a").unwrap();
    assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");

    let merged = main_store.get(&key).unwrap().unwrap();
    assert_eq!(merged.fields["owner"], json!("main-owner"));
    assert_eq!(merged.fields["status"], json!("decided"));
    let body = merged.body.unwrap();
    assert!(body.contains("Main updated owner"));
    assert!(body.contains("Agent A finalized status"));
    assert!(main_store.get(&added_on_a.record.key).unwrap().is_some());

    // Now fork `agent-b`, make conflicting edits to `owner` on both branches, and verify atomic rollback.
    main_store.branch_create("agent-b", None).unwrap();
    main_engine
        .update(
            key.as_str(),
            &ArtifactPatch {
                set_fields: fields_from(json!({ "owner": "alice" })),
                ..ArtifactPatch::default()
            },
            None,
            None,
            false,
        )
        .unwrap();
    let branch_b = main_store.with_branch("agent-b").unwrap();
    let branch_b_engine = ArtifactEngine::new(branch_b);
    branch_b_engine
        .update(
            key.as_str(),
            &ArtifactPatch {
                set_fields: fields_from(json!({ "owner": "bob" })),
                ..ArtifactPatch::default()
            },
            None,
            None,
            false,
        )
        .unwrap();
    let extra_on_b = branch_b_engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({ "title": "Should Roll Back" })),
            Some("## Context\nMust not appear on main if merge conflicts.".into()),
            Some("rollback"),
        )
        .unwrap();

    let conflicts = main_store.branch_merge("agent-b").unwrap();
    assert_eq!(conflicts.len(), 1);
    assert!(conflicts[0].path.ends_with(":owner"));
    // Atomic rollback: `owner` stays "alice" and `extra_on_b` was NOT applied to `main`.
    assert_eq!(
        main_store.get(&key).unwrap().unwrap().fields["owner"],
        json!("alice")
    );
    assert!(main_store.get(&extra_on_b.record.key).unwrap().is_none());
}

#[test]
fn sqlite_search_index_incremental_sync_and_rebuild_over_fs() {
    let dir = temp_dir("search-index");
    write_def(&dir, "product", "decision", 1, DECISION_V1);
    write_def(&dir, "product", "experiment", 1, EXPERIMENT_V1);

    let cfg = WorkspaceConfig::from_yaml(
        r#"
version: 1
definitions: [defs]
mounts:
  - match: "product/*"
    backend: fs
    layout: directory
    root: data
    format: md
"#,
    )
    .unwrap();
    let fs_store = FsStore::open(&dir, cfg).unwrap();
    let engine = ArtifactEngine::new(fs_store.clone());

    let d1 = engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({ "title": "Vector Search Engine" })),
            Some("## Context\nUse local embeddings.".into()),
            Some("v1"),
        )
        .unwrap();
    let d2 = engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({ "title": "Telemetry Pipeline" })),
            Some("## Context\nStream events.".into()),
            Some("v2"),
        )
        .unwrap();
    let exp = engine
        .create(
            "product",
            "experiment",
            None,
            fields_from(json!({
                "title": "Vector Recall Test",
                "decision": d1.record.id.as_str(),
            })),
            Some("## Notes\nBaseline recall 94%.".into()),
            Some("e1"),
        )
        .unwrap();

    let cache_path = dir.join(".artifacts/cache.sqlite");
    let index = SqliteSearchIndex::open(&cache_path).unwrap();

    let s1 = index.sync_from(&fs_store).unwrap();
    assert_eq!(s1.added, 3);
    assert_eq!(s1.updated, 0);
    assert_eq!(s1.removed, 0);

    // Second sync with no file changes does zero updates.
    let s2 = index.sync_from(&fs_store).unwrap();
    assert_eq!(s2.unchanged, 3);
    assert_eq!(s2.added, 0);
    assert_eq!(s2.updated, 0);

    // Update one FS record and remove another.
    engine
        .update(
            d1.record.id.as_str(),
            &ArtifactPatch {
                set_fields: fields_from(json!({ "title": "Hybrid BM25 Vector Engine" })),
                ..ArtifactPatch::default()
            },
            None,
            None,
            false,
        )
        .unwrap();
    engine.remove(d2.record.id.as_str(), false).unwrap();

    let s3 = index.sync_from(&fs_store).unwrap();
    assert_eq!(s3.updated, 1);
    assert_eq!(s3.removed, 1);
    assert_eq!(s3.unchanged, 1);

    let hits = index
        .search_native(&Query {
            text: Some("bm25".into()),
            ..Query::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, d1.record.id.as_str());

    let links = index
        .links_native(exp.record.id.as_str(), LinkDirection::Out, 1)
        .unwrap();
    assert_eq!(links.edges.len(), 1);
    assert_eq!(links.edges[0].to_id, d1.record.id.as_str());

    // Rebuild from scratch produces identical results.
    let s4 = index.rebuild(&fs_store).unwrap();
    assert_eq!(s4.added, 2);
    let hits_rebuilt = index
        .search_native(&Query {
            text: Some("bm25".into()),
            ..Query::default()
        })
        .unwrap();
    assert_eq!(hits_rebuilt.len(), 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn workspace_store_routes_mixed_fs_and_sqlite_mounts_with_cross_mount_fks() {
    let dir = temp_dir("mixed-mounts");
    write_def(&dir, "product", "decision", 1, DECISION_V1);
    write_def(&dir, "product", "experiment", 1, EXPERIMENT_V1);

    let cfg_path = dir.join("artifacts.yml");
    fs::write(
        &cfg_path,
        r#"
version: 1
definitions: [defs]
blobs:
  backend: sqlite
  file: .artifacts/store.sqlite
mounts:
  - match: "product/decision"
    backend: fs
    layout: directory
    root: decisions-fs
    format: md
  - match: "product/experiment"
    backend: sqlite
    file: .artifacts/store.sqlite
"#,
    )
    .unwrap();

    let ws = WorkspaceStore::from_config_file(&cfg_path).unwrap();
    let engine = ArtifactEngine::new(ws.clone());

    let blob = engine
        .store
        .put_blob(b"sqlite-blob-payload", "image/png")
        .unwrap();

    // Decision routes to FS mount (`decisions-fs/*.md`).
    let dec = engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({
                "title": "Unified Storage Model",
                "spec_blob": blob.digest,
            })),
            Some("## Context\nStored as Markdown in git.".into()),
            Some("dec1"),
        )
        .unwrap();
    assert!(
        dir.join("decisions-fs/decisions/unified-storage-model.md")
            .exists()
    );

    // Experiment routes to SQLite mount (`.artifacts/store.sqlite`) and references the FS decision!
    let exp = engine
        .create(
            "product",
            "experiment",
            None,
            fields_from(json!({
                "title": "Latency Benchmark",
                "decision": dec.record.id.as_str(),
            })),
            Some("## Notes\nStored in SQLite.".into()),
            Some("exp1"),
        )
        .unwrap();
    assert!(dir.join(".artifacts/store.sqlite").exists());
    assert!(
        !dir.join("decisions-fs/experiments/latency-benchmark.md")
            .exists()
    );

    // Unified graph check validates cross-mount FKs and SQLite-hosted blobs!
    let report = engine.check().unwrap();
    assert!(report.ok, "unexpected errors: {:?}", report.errors);

    // Cross-mount links & search work seamlessly.
    let graph = engine
        .store
        .links_native(exp.record.id.as_str(), LinkDirection::Out, 1)
        .unwrap();
    assert_eq!(graph.edges.len(), 1);
    assert_eq!(graph.edges[0].to_id, dec.record.id.as_str());

    // RevisionLog works on the SQLite-backed experiment record.
    let rev_log = ws.log(&exp.record.key).unwrap();
    assert_eq!(rev_log.len(), 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sync_stores_roundtrip_fs_to_sqlite_and_back_with_blobs() {
    let src_dir = temp_dir("sync-src");
    let dst_dir = temp_dir("sync-dst");
    write_def(&src_dir, "product", "decision", 1, DECISION_V1);

    let fs_cfg = WorkspaceConfig::from_yaml(
        r#"
version: 1
definitions: [defs]
blobs:
  backend: fs
  root: .artifacts/blobs
mounts:
  - match: "product/*"
    backend: fs
    layout: directory
    root: data
    format: md
"#,
    )
    .unwrap();

    let src_fs = FsStore::open(&src_dir, fs_cfg.clone()).unwrap();
    let src_engine = ArtifactEngine::new(src_fs.clone());

    let blob = src_engine
        .store
        .put_blob(b"diagram-png-bytes", "image/png")
        .unwrap();
    let d1 = src_engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({
                "title": "Sync Architecture",
                "status": "decided",
                "spec_blob": blob.digest,
            })),
            Some("## Context\nPortable across FS and SQLite.".into()),
            Some("sync1"),
        )
        .unwrap();
    let d2 = src_engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({ "title": "Temporary Draft" })),
            Some("## Context\nWill be deleted later.".into()),
            Some("sync2"),
        )
        .unwrap();

    let db_path = src_dir.join("mirror.sqlite");
    let sqlite = SqliteStore::open(&db_path).unwrap();

    // Dry run reports what would happen without writing anything.
    let dry = sync_stores(
        &src_fs,
        &sqlite,
        &SyncOptions {
            dry_run: true,
            ..SyncOptions::default()
        },
    )
    .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.definitions_copied, 1);
    assert_eq!(dry.records_copied, 2);
    assert_eq!(dry.blobs_copied, 1);
    assert!(sqlite.list_meta(None).unwrap().is_empty());

    // Real sync FS -> SQLite copies defs, records, and blobs.
    let r1 = sync_stores(&src_fs, &sqlite, &SyncOptions::default()).unwrap();
    assert_eq!(r1.definitions_copied, 1);
    assert_eq!(r1.records_copied, 2);
    assert_eq!(r1.blobs_copied, 1);

    // Second sync is 100% idempotent despite different backend rev hashes!
    let r2 = sync_stores(&src_fs, &sqlite, &SyncOptions::default()).unwrap();
    assert_eq!(r2.definitions_copied, 0);
    assert_eq!(r2.records_copied, 0);
    assert_eq!(r2.records_skipped, 2);
    assert_eq!(r2.blobs_copied, 0);
    assert_eq!(r2.blobs_skipped, 1);

    // SQLite check passes completely (including blob verification).
    let sqlite_engine = ArtifactEngine::new(sqlite.clone());
    assert!(sqlite_engine.check().unwrap().ok);

    // Sync SQLite -> brand-new FS workspace.
    let dst_fs = FsStore::open(&dst_dir, fs_cfg).unwrap();
    let r3 = sync_stores(&sqlite, &dst_fs, &SyncOptions::default()).unwrap();
    assert_eq!(r3.definitions_copied, 1);
    assert_eq!(r3.records_copied, 2);
    assert_eq!(r3.blobs_copied, 1);

    let dst_engine = ArtifactEngine::new(dst_fs.clone());
    assert!(dst_engine.check().unwrap().ok);
    let (dst_meta, dst_bytes) = dst_fs.get_blob(&blob.digest).unwrap().unwrap();
    assert_eq!(dst_meta.mime, "image/png");
    assert_eq!(dst_bytes, b"diagram-png-bytes");

    // Delete `d2` in SQLite and sync with `delete: true` -> removes `d2` in `dst_fs`.
    sqlite_engine.remove(d2.record.id.as_str(), false).unwrap();
    let r4 = sync_stores(
        &sqlite,
        &dst_fs,
        &SyncOptions {
            delete: true,
            ..SyncOptions::default()
        },
    )
    .unwrap();
    assert_eq!(r4.records_deleted, 1);
    let remaining: HashSet<String> = dst_fs
        .list_meta(None)
        .unwrap()
        .into_iter()
        .map(|m| m.key.to_string())
        .collect();
    assert_eq!(remaining.len(), 1);
    assert!(remaining.contains(d1.record.key.as_str()));

    let _ = fs::remove_dir_all(&src_dir);
    let _ = fs::remove_dir_all(&dst_dir);
}

#[test]
fn config_rejects_sqlite_path_traversal() {
    let bad_mount = WorkspaceConfig::from_yaml(
        r#"
version: 1
mounts:
  - match: "*"
    backend: sqlite
    file: "../escape.db"
"#,
    );
    assert!(bad_mount.is_err());

    let bad_blob = WorkspaceConfig::from_yaml(
        r#"
version: 1
blobs:
  backend: sqlite
  file: "/abs/escape.db"
mounts: []
"#,
    );
    assert!(bad_blob.is_err());

    // Valid relative sqlite paths pass.
    let ok = WorkspaceConfig::from_yaml(
        r#"
version: 1
blobs:
  backend: sqlite
  file: ".artifacts/store.db"
mounts:
  - match: "product/*"
    backend: sqlite
    file: ".artifacts/store.db"
"#,
    );
    assert!(ok.is_ok());

    // Unused key import guard check
    let _ = CanonicalKey::parse("product/a").unwrap();
}

#[test]
fn sqlite_parent_into_child_merge_id_conflict_and_constraint_error() {
    let main_store = SqliteStore::open_in_memory().unwrap();
    main_store
        .put_def(&ArtifactDefinition::from_yaml(DECISION_V1).unwrap())
        .unwrap();
    let main_engine = ArtifactEngine::new(main_store.clone());

    let d1 = main_engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({ "title": "Base Decision", "status": "draft" })),
            Some("## Context\nOriginal.".into()),
            Some("base1"),
        )
        .unwrap();
    let d2 = main_engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({ "title": "To Be Deleted", "status": "draft" })),
            Some("## Context\nWill be removed on main.".into()),
            Some("base2"),
        )
        .unwrap();

    // Fork `feat` from `main`.
    main_store.branch_create("feat", None).unwrap();
    let feat = main_store.with_branch("feat").unwrap();
    let feat_engine = ArtifactEngine::new(feat.clone());

    // Edit `owner` on `main` and delete `d2` on `main`.
    main_engine
        .update(
            d1.record.id.as_str(),
            &ArtifactPatch {
                set_fields: fields_from(json!({ "owner": "main-lead" })),
                ..ArtifactPatch::default()
            },
            None,
            None,
            false,
        )
        .unwrap();
    main_engine.remove(d2.record.id.as_str(), false).unwrap();

    // Edit `status` on `feat` (disjoint field!).
    feat_engine
        .update(
            d1.record.id.as_str(),
            &ArtifactPatch {
                set_fields: fields_from(json!({ "status": "decided" })),
                ..ArtifactPatch::default()
            },
            None,
            None,
            false,
        )
        .unwrap();

    // Merge parent `main` INTO child `feat` -> cleanly merges disjoint fields AND propagates deletion!
    let conflicts = feat.branch_merge("main").unwrap();
    assert!(conflicts.is_empty(), "unexpected conflicts: {conflicts:?}");
    let merged = feat.get(&d1.record.key).unwrap().unwrap();
    assert_eq!(merged.fields["owner"], json!("main-lead"));
    assert_eq!(merged.fields["status"], json!("decided"));
    assert!(feat.get(&d2.record.key).unwrap().is_none());

    // Duplicate ID insert on the same branch maps to `StoreError::Invalid` (not `Io`).
    let mut dup = merged.clone();
    dup.key = CanonicalKey::parse("product/decisions/other-key").unwrap();
    assert!(matches!(
        main_store.put(&dup, None),
        Err(StoreError::Invalid(_))
    ));
}

#[test]
fn sync_stores_handles_collection_multi_delete_and_sqlite_key_rename() {
    let dir = temp_dir("sync-edge");
    write_def(&dir, "product", "decision", 1, DECISION_V1);

    let cfg = WorkspaceConfig::from_yaml(
        r#"
version: 1
definitions: [defs]
mounts:
  - match: "product/*"
    backend: fs
    layout: single-file
    file: decisions.yml
"#,
    )
    .unwrap();
    let fs_store = FsStore::open(&dir, cfg).unwrap();
    let sqlite = SqliteStore::open_in_memory().unwrap();
    sqlite
        .put_def(&ArtifactDefinition::from_yaml(DECISION_V1).unwrap())
        .unwrap();

    let fs_engine = ArtifactEngine::new(fs_store.clone());
    let r1 = fs_engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({ "title": "First" })),
            Some("## Context\nOne.".into()),
            Some("k1"),
        )
        .unwrap();
    let r2 = fs_engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({ "title": "Second" })),
            Some("## Context\nTwo.".into()),
            Some("k2"),
        )
        .unwrap();
    let r3 = fs_engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({ "title": "Third" })),
            Some("## Context\nThree.".into()),
            Some("k3"),
        )
        .unwrap();

    // Sync all 3 to SQLite, then remove 2 in SQLite and sync back to single-file FS with delete=true.
    sync_stores(&fs_store, &sqlite, &SyncOptions::default()).unwrap();
    let sq_engine = ArtifactEngine::new(sqlite.clone());
    sq_engine.remove(r2.record.id.as_str(), false).unwrap();
    sq_engine.remove(r3.record.id.as_str(), false).unwrap();

    let rep = sync_stores(
        &sqlite,
        &fs_store,
        &SyncOptions {
            delete: true,
            ..SyncOptions::default()
        },
    )
    .unwrap();
    assert_eq!(rep.records_deleted, 2);
    assert_eq!(fs_store.list_meta(None).unwrap().len(), 1);

    // Rename `r1` key in FS while preserving its ShortId, then sync back into SQLite with delete=true.
    let mut renamed = fs_store.get(&r1.record.key).unwrap().unwrap();
    fs_store
        .delete(&r1.record.key, renamed.rev.as_deref())
        .unwrap();
    renamed.key = CanonicalKey::parse("product/decisions/first-renamed").unwrap();
    fs_store.put(&renamed, None).unwrap();

    let rep2 = sync_stores(
        &fs_store,
        &sqlite,
        &SyncOptions {
            delete: true,
            ..SyncOptions::default()
        },
    )
    .unwrap();
    assert_eq!(rep2.records_deleted, 1);
    assert_eq!(rep2.records_copied, 1);
    assert!(sqlite.get(&renamed.key).unwrap().is_some());
    assert!(sqlite.get(&r1.record.key).unwrap().is_none());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sqlite_search_cross_namespace_linked_from_and_cache_duplicate_ids_and_workspace_hardening() {
    // 1. Cross-namespace `linked_from` with `namespace` + `as_latest: true`.
    let db = SqliteStore::open_in_memory().unwrap();
    db.put_def(&ArtifactDefinition::from_yaml(DECISION_V1).unwrap())
        .unwrap();
    db.put_def(&ArtifactDefinition::from_yaml(DECISION_V2).unwrap())
        .unwrap();
    let eng_def = ArtifactDefinition::from_yaml(
        r#"
namespace: engineering
name: rfc
version: 1
id_prefix: rfc
path: "rfcs/{slug}"
fields:
  title: { type: string, required: true }
  decision: { type: "ref(dec)", required: true }
"#,
    )
    .unwrap();
    db.put_def(&eng_def).unwrap();

    let engine = ArtifactEngine::new(db.clone());
    let dec = engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({ "title": "Cross-NS Target", "state": "decided" })),
            Some("## Context\nTarget.".into()),
            Some("xdec"),
        )
        .unwrap();
    let rfc = engine
        .create(
            "engineering",
            "rfc",
            None,
            fields_from(json!({
                "title": "Source RFC",
                "decision": dec.record.id.as_str(),
            })),
            None,
            Some("xrfc"),
        )
        .unwrap();

    let hits = db
        .search_native(&Query {
            namespace: Some("product".into()),
            linked_from: Some(rfc.record.id.to_string()),
            as_latest: true,
            ..Query::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, dec.record.id.as_str());

    // 2. SqliteSearchIndex tolerates duplicate IDs in an FS workspace without crashing.
    let dir = temp_dir("dup-id-cache");
    write_def(&dir, "product", "decision", 1, DECISION_V1);
    let cfg = WorkspaceConfig::from_yaml(
        r#"
version: 1
definitions: [defs]
mounts:
  - match: "product/*"
    backend: fs
    layout: directory
    root: data
    format: md
"#,
    )
    .unwrap();
    let fs_store = FsStore::open(&dir, cfg).unwrap();
    let rec_a = artifacts::core::record::ArtifactRecord {
        key: CanonicalKey::parse("product/decisions/a").unwrap(),
        shape: artifacts::core::key::ShapeRef::parse("product/decision@1").unwrap(),
        id: artifacts::core::key::ShortId::parse("dec-aaaa").unwrap(),
        fields: fields_from(json!({ "title": "Dup A", "status": "draft" })),
        body: Some("## Context\nA".into()),
        rev: None,
    };
    let mut rec_b = rec_a.clone();
    rec_b.key = CanonicalKey::parse("product/decisions/b").unwrap();
    rec_b.fields.insert("title".into(), json!("Dup B"));
    fs_store.put(&rec_a, None).unwrap();
    fs_store.put(&rec_b, None).unwrap();

    let idx = SqliteSearchIndex::open_in_memory().unwrap();
    let stats = idx.sync_from(&fs_store).unwrap();
    assert_eq!(stats.added, 2);

    // 3. WorkspaceStore rejects unsupported blobs.backend and deduplicates `./` sqlite paths.
    let bad_blob_cfg = WorkspaceConfig::from_yaml(
        r#"
version: 1
blobs:
  backend: s3
  root: bucket
mounts: []
"#,
    )
    .unwrap();
    assert!(WorkspaceStore::open(&dir, bad_blob_cfg).is_err());

    let norm_cfg = WorkspaceConfig::from_yaml(
        r#"
version: 1
definitions: [defs]
mounts:
  - match: "product/decision"
    backend: sqlite
    file: "./.artifacts/shared.sqlite"
  - match: "product/experiment"
    backend: sqlite
    file: ".artifacts/shared.sqlite"
"#,
    )
    .unwrap();
    let ws = WorkspaceStore::open(&dir, norm_cfg).unwrap();
    // Creating a branch once proves both mounts share a single deduplicated SqliteStore instance.
    ws.branch_create("feat", None).unwrap();
    // Missing revision on a SQLite-backed key returns Ok(None), not Err.
    let ws_engine = ArtifactEngine::new(ws.clone());
    let created = ws_engine
        .create(
            "product",
            "decision",
            None,
            fields_from(json!({ "title": "Normalized DB" })),
            Some("## Context\nWorks.".into()),
            Some("ndb"),
        )
        .unwrap();
    assert_eq!(
        ws.get_at(&created.record.key, "sha256:0000000000000000")
            .unwrap(),
        None
    );

    let _ = fs::remove_dir_all(&dir);
}
