use artifacts::config::WorkspaceConfig;
use artifacts::core::definition::ArtifactDefinition;
use artifacts::core::key::CanonicalKey;
use artifacts::core::query::{LinkDirection, Query};
use artifacts::store::fs::FsStore;
use artifacts::store::{ArtifactEngine, ArtifactPatch, ArtifactStore, StoreError};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(name: &str) -> PathBuf {
    let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "artifacts_fs_test_{name}_{}_{}",
        std::process::id(),
        id
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp workspace");
    dir
}

fn write_def(root: &Path, rel: &str, yaml: &str) {
    let p = root.join("definitions").join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, yaml).unwrap();
}

fn seed_full_workspace(root: &Path) -> ArtifactEngine<FsStore> {
    let cfg_yaml = r#"
version: 1
definitions:
  - definitions
blobs:
  backend: fs
  root: .artifacts/blobs
mounts:
  - match: product/Anchor
    backend: fs
    layout: colocated
    pattern: "code/**/anchor.yml"
    format: yml
  - match: product/StrategicOption
    backend: fs
    layout: directory
    root: artifacts/product/options
    format: md
  - match: product/Milestone
    backend: fs
    layout: single-file
    file: artifacts/product/milestones.yml
    format: yml
  - match: product/Movement
    backend: fs
    layout: jsonl
    file: artifacts/product/movements.jsonl
  - match: product/*
    backend: fs
    layout: directory
    root: artifacts/product
"#;
    let cfg_path = root.join("artifacts.yml");
    fs::write(&cfg_path, cfg_yaml).unwrap();

    // Domain v1 (independent cross-cutting concept, Option 5A)
    write_def(
        root,
        "product/Domain/1.yml",
        r#"
namespace: product
name: Domain
version: 1
id_prefix: dom
path: "domains/{slug}"
fields:
  title: { type: string, required: true }
  summary: { type: string }
"#,
    );

    // Anchor v1 (lean colocated anchor referencing 0..N Domains)
    write_def(
        root,
        "product/Anchor/1.yml",
        r#"
namespace: product
name: Anchor
version: 1
id_prefix: anc
path: "code/{slug}/anchor"
fields:
  title: { type: string, required: true }
  domains: { type: "list<ref(dom)>", default: [] }
  summary: { type: string }
"#,
    );

    // StrategicOption v1 -> v2 (deterministic upcast)
    write_def(
        root,
        "product/StrategicOption/1.yml",
        r#"
namespace: product
name: StrategicOption
version: 1
id_prefix: opt
path: "{slug}"
fields:
  title: { type: string, required: true }
  status: { type: enum, values: [idea, active, parked], default: idea }
  domain: { type: "ref(dom)" }
body:
  sections:
    - { name: Context, mode: replace }
    - { name: Log, mode: append }
"#,
    );
    write_def(
        root,
        "product/StrategicOption/2.yml",
        r#"
namespace: product
name: StrategicOption
version: 2
id_prefix: opt
path: "{slug}"
fields:
  title: { type: string, required: true }
  state: { type: enum, values: [draft, exploring, committed, archived], default: draft }
  domains: { type: "list<ref(dom)>", default: [] }
  diagram: { type: "blob(image/*)" }
body:
  sections:
    - { name: Context, mode: replace }
    - { name: Log, mode: append }
migration:
  from: 1
  upcast:
    - rename: { from: status, to: state }
    - map_enum: { field: state, map: { idea: draft, active: exploring, parked: archived } }
    - rename: { from: domain, to: domains, wrap_list: true }
"#,
    );

    // Milestone v1 (single-file)
    write_def(
        root,
        "product/Milestone/1.yml",
        r#"
namespace: product
name: Milestone
version: 1
id_prefix: ms
path: "milestones/{slug}"
fields:
  title: { type: string, required: true }
  option: { type: "ref(opt)" }
  target_date: { type: date }
"#,
    );

    // Movement v1 (append-only jsonl)
    write_def(
        root,
        "product/Movement/1.yml",
        r#"
namespace: product
name: Movement
version: 1
id_prefix: mov
path: "movements/{id}"
fields:
  title: { type: string, required: true }
  milestone: { type: "ref(ms)", required: true }
  delta: { type: int, default: 1 }
"#,
    );

    let store = FsStore::from_config_file(&cfg_path).expect("open FsStore");
    ArtifactEngine::new(store)
}

#[test]
fn multi_mount_dogfood_colocated_md_singlefile_jsonl_blobs_and_fks() {
    let dir = temp_dir("dogfood");
    let engine = seed_full_workspace(&dir);

    // 1. Create a Domain (directory mount, .yml)
    let mut dom_fields = Map::new();
    dom_fields.insert("title".into(), json!("Product Steering"));
    dom_fields.insert("summary".into(), json!("Core steering model"));
    let dom = engine
        .create(
            "product",
            "Domain",
            None,
            dom_fields,
            None,
            Some("dom-seed"),
        )
        .expect("create domain");
    let dom_id = dom.record.id.to_string();
    assert!(
        dir.join("artifacts/product/domains/product-steering.yml")
            .exists()
    );

    // 2. Create a colocated Anchor at code/shared/artifacts/anchor.yml referencing the Domain
    let mut anc_fields = Map::new();
    anc_fields.insert("title".into(), json!("Shared Artifacts"));
    anc_fields.insert("domains".into(), json!([dom_id]));
    let anc = engine
        .create(
            "product",
            "Anchor",
            Some("code/shared/artifacts/anchor"),
            anc_fields,
            None,
            Some("anc-seed"),
        )
        .expect("create colocated anchor");
    let anchor_disk = dir.join("code/shared/artifacts/anchor.yml");
    assert!(anchor_disk.exists());
    let anchor_raw = fs::read_to_string(&anchor_disk).unwrap();
    // Verify YAML inline # <title> projection on ref field!
    assert!(
        anchor_raw.contains(&format!("- {dom_id}  # Product Steering")),
        "expected inline YAML title comment, got:\n{anchor_raw}"
    );

    // 3. Upload blobs (one PNG referenced, one PDF disallowed, one orphan PNG for GC)
    let png_meta = engine
        .store
        .put_blob(b"\x89PNG\r\nfake-diagram", "image/png")
        .expect("put png blob");
    let pdf_meta = engine
        .store
        .put_blob(b"%PDF-1.4", "application/pdf")
        .expect("put pdf blob");
    let orphan_meta = engine
        .store
        .put_blob(b"\x89PNG\r\norphan", "image/png")
        .expect("put orphan blob");

    // MIME mismatch on blob(image/*) must be rejected
    let mut bad_opt = Map::new();
    bad_opt.insert("title".into(), json!("Bad Diagram"));
    bad_opt.insert("diagram".into(), json!(pdf_meta.digest));
    let err = engine
        .create("product", "StrategicOption", None, bad_opt, None, None)
        .unwrap_err();
    assert!(
        matches!(err, StoreError::Validation(ref v) if v.iter().any(|i| i.code == "blob_mime_disallowed"))
    );

    // Create valid v2 StrategicOption (.md with frontmatter + body sections + wiki link)
    let mut opt2_fields = Map::new();
    opt2_fields.insert("title".into(), json!("Local-First Storage"));
    opt2_fields.insert("state".into(), json!("exploring"));
    opt2_fields.insert("domains".into(), json!([dom_id]));
    opt2_fields.insert("diagram".into(), json!(png_meta.digest));
    let opt2_body = format!(
        "## Context\nBacked by [[{}|Stale Anchor Label]] and [[{}]].\n\n## Log\n- Initial draft.",
        anc.record.id, dom_id
    );
    let opt2 = engine
        .create(
            "product",
            "StrategicOption",
            None,
            opt2_fields,
            Some(opt2_body),
            Some("opt2-seed"),
        )
        .expect("create v2 option");
    assert_eq!(opt2.refreshed_links, 2);
    let opt2_disk = dir.join("artifacts/product/options/local-first-storage.md");
    assert!(opt2_disk.exists());
    let opt2_raw = fs::read_to_string(&opt2_disk).unwrap();
    assert!(opt2_raw.contains(&format!("[[{}|Shared Artifacts]]", anc.record.id)));
    assert!(opt2_raw.contains(&format!("[[{dom_id}|Product Steering]]")));

    // 4. Write a legacy v1 StrategicOption directly on disk (mixed v1/v2 repo!)
    let v1_path = dir.join("artifacts/product/options/legacy-sync.md");
    fs::write(
        &v1_path,
        format!(
            "---\nshape: product/StrategicOption@1\nid: opt-leg1\ntitle: Legacy Sync\nstatus: active\ndomain: {dom_id}\n---\n\n## Context\nOlder v1 record.\n"
        ),
    )
    .unwrap();

    // 5. Create a Milestone in single-file YAML (nested inside artifacts/product/!)
    let mut ms_fields = Map::new();
    ms_fields.insert("title".into(), json!("v0.1 Launch"));
    ms_fields.insert("option".into(), json!(opt2.record.id.as_str()));
    ms_fields.insert("target_date".into(), json!("2026-06-01"));
    let ms = engine
        .create(
            "product",
            "Milestone",
            None,
            ms_fields,
            None,
            Some("ms-seed"),
        )
        .expect("create milestone");
    let ms_disk = dir.join("artifacts/product/milestones.yml");
    assert!(ms_disk.exists());
    assert!(
        fs::read_to_string(&ms_disk)
            .unwrap()
            .contains(&format!("{}  # Local-First Storage", opt2.record.id))
    );

    // 6. Create two Movements in append-only JSONL (also inside artifacts/product/!)
    let mut mov1_fields = Map::new();
    mov1_fields.insert("title".into(), json!("Core landed"));
    mov1_fields.insert("milestone".into(), json!(ms.record.id.as_str()));
    mov1_fields.insert("delta".into(), json!(2));
    engine
        .create("product", "Movement", None, mov1_fields, None, Some("m1"))
        .expect("create mov1");
    let mut mov2_fields = Map::new();
    mov2_fields.insert("title".into(), json!("FS store landed"));
    mov2_fields.insert("milestone".into(), json!(ms.record.id.as_str()));
    mov2_fields.insert("delta".into(), json!(3));
    engine
        .create("product", "Movement", None, mov2_fields, None, Some("m2"))
        .expect("create mov2");
    let mov_lines: Vec<String> = fs::read_to_string(dir.join("artifacts/product/movements.jsonl"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(mov_lines.len(), 2);

    // 7. Full graph check passes (mixed v1/v2, cross-mount FKs, blobs, zero overlap issues!)
    let report = engine.check().expect("check");
    assert!(report.ok, "unexpected check errors: {:?}", report.errors);
    assert_eq!(engine.load_all().unwrap().len(), 7);
    assert_eq!(report.behind.len(), 1);
    assert_eq!(report.behind[0].id, "opt-leg1");

    // 8. Search with --as-latest projects v1 status:active -> v2 state:exploring!
    let hits = engine
        .search(&Query {
            artifact_type: Some("StrategicOption".into()),
            where_eq: vec![("state".into(), "exploring".into())],
            as_latest: true,
            ..Default::default()
        })
        .expect("search as-latest");
    assert_eq!(hits.len(), 2);

    // 9. Links traversal across mounts (Anchor -> Domain, Option -> Anchor/Domain, Movement -> Milestone -> Option)
    let dom_links = engine.links(&dom_id, LinkDirection::In, 2).expect("links");
    assert!(
        dom_links
            .edges
            .iter()
            .any(|e| e.from_id == anc.record.id.as_str())
    );
    assert!(
        dom_links
            .edges
            .iter()
            .any(|e| e.from_id == opt2.record.id.as_str())
    );

    // 10. Post-merge FK delete protection: cannot delete Domain while Anchor & Options reference it
    let del_err = engine.remove(&dom_id, false).unwrap_err();
    assert!(
        matches!(del_err, StoreError::Validation(ref v) if v.iter().any(|i| i.code == "dangling_ref"))
    );

    // 11. Blob GC removes unreferenced orphan + pdf blobs, keeps referenced PNG
    let referenced = engine.referenced_blobs().expect("referenced blobs");
    assert!(referenced.contains(&png_meta.digest));
    assert!(!referenced.contains(&orphan_meta.digest));
    let removed_blobs = engine.store.gc_blobs(&referenced).expect("gc blobs");
    assert_eq!(removed_blobs.len(), 2);
    assert!(engine.store.get_blob(&png_meta.digest).unwrap().is_some());
    assert!(
        engine
            .store
            .get_blob(&orphan_meta.digest)
            .unwrap()
            .is_none()
    );

    // 12. Deterministic migration upgrades v1 -> v2 on disk!
    let mig_dry = engine
        .migrate(Some("StrategicOption"), true)
        .expect("dry migrate");
    assert_eq!(mig_dry.migrated.len(), 1);
    assert_eq!(engine.resolve("opt-leg1").unwrap().shape.version, 1);

    let mig = engine
        .migrate(Some("StrategicOption"), false)
        .expect("real migrate");
    assert_eq!(mig.migrated.len(), 1);
    let upgraded = engine.resolve("opt-leg1").unwrap();
    assert_eq!(upgraded.shape.version, 2);
    assert_eq!(upgraded.fields.get("state"), Some(&json!("exploring")));
    assert_eq!(upgraded.fields.get("domains"), Some(&json!([dom_id])));

    // 13. Add a v3 StrategicOption with semantic migration notes -> migrate reports semantic_pending
    write_def(
        &dir,
        "product/StrategicOption/3.yml",
        r#"
namespace: product
name: StrategicOption
version: 3
id_prefix: opt
path: "{slug}"
fields:
  title: { type: string, required: true }
  state: { type: enum, values: [draft, exploring, committed, archived], default: draft }
  domains: { type: "list<ref(dom)>", default: [] }
  diagram: { type: "blob(image/*)" }
  risk_tier: { type: enum, values: [low, medium, high], required: true }
migration:
  from: 2
  notes: "Assess risk_tier based on blast radius before upgrading to v3."
"#,
    );
    let mig3 = engine
        .migrate(Some("StrategicOption"), false)
        .expect("semantic migrate");
    assert!(mig3.migrated.is_empty());
    assert_eq!(mig3.semantic_pending.len(), 2);
    assert!(mig3.semantic_pending[0].notes[0].contains("risk_tier"));

    // 14. Rename Domain title -> fix_labels refreshes stale [[dom-xxxx|Product Steering]] labels
    let mut rename_patch = ArtifactPatch::default();
    rename_patch
        .set_fields
        .insert("title".into(), json!("Steering Engine"));
    engine
        .update(&dom_id, &rename_patch, None, None, false)
        .expect("rename domain");
    let fixed = engine.fix_labels(false).expect("fix_labels");
    assert_eq!(fixed, 1);
    let opt2_after = engine.resolve(opt2.record.id.as_str()).unwrap();
    assert!(
        opt2_after
            .body
            .unwrap()
            .contains(&format!("[[{dom_id}|Steering Engine]]"))
    );

    // 15. Force delete succeeds
    engine.remove(&dom_id, true).expect("force delete domain");
    assert!(engine.resolve(&dom_id).is_err());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cas_conflict_three_way_merge_and_dry_run() {
    let dir = temp_dir("cas_merge");
    let engine = seed_full_workspace(&dir);

    let mut fields = Map::new();
    fields.insert("title".into(), json!("Original Option"));
    fields.insert("state".into(), json!("draft"));
    let created = engine
        .create(
            "product",
            "StrategicOption",
            None,
            fields,
            Some("## Context\nInitial.\n\n## Log\n- Entry 1".into()),
            Some("merge-seed"),
        )
        .expect("create");
    let base_rec = created.record.clone();
    let base_rev = created.rev.clone().unwrap();

    // Agent A updates `state` and appends to Log
    let mut patch_a = ArtifactPatch::default();
    patch_a
        .set_fields
        .insert("state".into(), json!("exploring"));
    patch_a
        .append_sections
        .push(("Log".into(), "- Entry A".into()));
    let after_a = engine
        .update(base_rec.id.as_str(), &patch_a, Some(&base_rev), None, false)
        .expect("agent A update");
    assert_ne!(after_a.rev.as_deref(), Some(base_rev.as_str()));

    // Agent B with stale base_rev and NO base_record gets a Conflict
    let mut patch_b = ArtifactPatch::default();
    patch_b
        .set_fields
        .insert("title".into(), json!("Renamed Option"));
    patch_b
        .append_sections
        .push(("Log".into(), "- Entry B".into()));
    let conflict = engine
        .update(base_rec.id.as_str(), &patch_b, Some(&base_rev), None, false)
        .unwrap_err();
    assert!(matches!(conflict, StoreError::Conflict { .. }));

    // Agent B dry-run with base_record merges cleanly without writing disk
    let dry = engine
        .update(base_rec.id.as_str(), &patch_b, None, Some(&base_rec), true)
        .expect("dry merge");
    assert!(dry.dry_run);
    assert_eq!(
        dry.record.fields.get("title"),
        Some(&json!("Renamed Option"))
    );
    assert_eq!(dry.record.fields.get("state"), Some(&json!("exploring")));
    assert_eq!(
        engine
            .resolve(base_rec.id.as_str())
            .unwrap()
            .fields
            .get("title"),
        Some(&json!("Original Option"))
    );

    // Agent B real 3-way merge persists disjoint title + state + both appended Log lines!
    let merged = engine
        .update(base_rec.id.as_str(), &patch_b, None, Some(&base_rec), false)
        .expect("3-way merge");
    assert_eq!(
        merged.record.fields.get("title"),
        Some(&json!("Renamed Option"))
    );
    assert_eq!(merged.record.fields.get("state"), Some(&json!("exploring")));
    let body = merged.record.body.as_deref().unwrap();
    assert!(body.contains("- Entry A") && body.contains("- Entry B"));

    // Conflicting edit on same field (`state`) returns MergeConflict
    let mut patch_c = ArtifactPatch::default();
    patch_c
        .set_fields
        .insert("state".into(), json!("committed"));
    let merge_err = engine
        .update(base_rec.id.as_str(), &patch_c, None, Some(&base_rec), false)
        .unwrap_err();
    assert!(
        matches!(merge_err, StoreError::MergeConflict(c) if c.iter().any(|x| x.path == "state"))
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn json_toml_codecs_and_export_import_roundtrip() {
    let dir1 = temp_dir("codecs_src");
    let cfg = WorkspaceConfig::from_yaml(
        r#"
version: 1
definitions: [definitions]
mounts:
  - match: app/JsonItem
    backend: fs
    layout: directory
    root: data/json_items
    format: json
  - match: app/TomlItem
    backend: fs
    layout: directory
    root: data/toml_items
    format: toml
  - match: app/TomlList
    backend: fs
    layout: single-file
    file: data/list.toml
    format: toml
  - match: app/JsonList
    backend: fs
    layout: single-file
    file: data/list.json
    format: json
"#,
    )
    .expect("parse config");

    let store1 = FsStore::open(&dir1, cfg.clone()).unwrap();
    for (name, prefix) in [
        ("JsonItem", "ji"),
        ("TomlItem", "ti"),
        ("TomlList", "tl"),
        ("JsonList", "jl"),
    ] {
        let def = ArtifactDefinition::from_yaml(&format!(
            r#"
namespace: app
name: {name}
version: 1
id_prefix: {prefix}
path: "{{slug}}"
fields:
  title: {{ type: string, required: true }}
  note: {{ type: string }}
  count: {{ type: int, default: 1 }}
"#
        ))
        .unwrap();
        store1.put_def(&def).unwrap();
    }
    // Immutable definition overwrite is rejected
    let dup = store1.get_def("app", "JsonItem", 1).unwrap().unwrap();
    assert!(store1.put_def(&dup).is_err());

    let engine1 = ArtifactEngine::new(store1);
    for (ty, title, null_note) in [
        ("JsonItem", "First Json", false),
        ("TomlItem", "First Toml", true),
        ("TomlList", "Queued Toml", true),
        ("JsonList", "Queued Json", false),
    ] {
        let mut f = Map::new();
        f.insert("title".into(), json!(title));
        if null_note {
            f.insert("note".into(), Value::Null);
        }
        engine1
            .create("app", ty, None, f, None, None)
            .expect("create record");
    }

    assert!(dir1.join("data/json_items/first-json.json").exists());
    assert!(dir1.join("data/toml_items/first-toml.toml").exists());
    assert!(dir1.join("data/list.toml").exists());
    assert!(dir1.join("data/list.json").exists());

    // Roundtrip export -> import into a fresh workspace
    let bundle = engine1.export_bundle(Some("app")).expect("export");
    assert_eq!(bundle.definitions.len(), 4);
    assert_eq!(bundle.records.len(), 4);

    let dir2 = temp_dir("codecs_dst");
    let store2 = FsStore::open(&dir2, cfg).unwrap();
    let engine2 = ArtifactEngine::new(store2);
    let (defs_n, recs_n) = engine2.import_bundle(&bundle, false).expect("import");
    assert_eq!((defs_n, recs_n), (4, 4));

    let check2 = engine2.check().expect("check dst");
    assert!(check2.ok, "unexpected errors: {:?}", check2.errors);
    assert_eq!(engine2.load_all().unwrap().len(), 4);

    // Delete from single-file TOML works cleanly
    let key = CanonicalKey::parse("app/queued-toml").unwrap();
    engine2.store.delete(&key, None).expect("delete toml item");
    assert!(engine2.store.get(&key).unwrap().is_none());

    let _ = fs::remove_dir_all(&dir1);
    let _ = fs::remove_dir_all(&dir2);
}

#[test]
fn path_traversal_non_fs_mount_and_symlink_safety() {
    // Reject traversal, absolute, backslash, drive-letter, and invalid layout/format configs.
    for bad in [
        "version: 1\ndefinitions: ['../outside']\nmounts: []\n",
        "version: 1\ndefinitions: ['/etc/defs']\nmounts: []\n",
        "version: 1\nblobs: { backend: fs, root: '../../blobs' }\nmounts: []\n",
        "version: 1\nmounts:\n  - { match: 'p/*', layout: directory, root: '../escape' }\n",
        "version: 1\nmounts:\n  - { match: 'p/*', layout: directory, root: 'C:escape' }\n",
        "version: 1\nmounts:\n  - { match: 'p/*', layout: directory, root: 'a\\\\b' }\n",
        "version: 1\nmounts:\n  - { match: 'p/*', layout: colocated, pattern: '../**/a.yml' }\n",
        "version: 1\nmounts:\n  - { match: 'p/*', layout: single-file, file: 'a.md', format: md }\n",
        "version: 1\nmounts:\n  - { match: 'p/*', layout: jsonl, file: 'a.jsonl', format: yml }\n",
    ] {
        assert!(
            WorkspaceConfig::from_yaml(bad).is_err(),
            "expected config to be rejected:\n{bad}"
        );
    }

    // Reject path traversal in definition namespace/name.
    let bad_def = ArtifactDefinition::from_yaml(
        r#"
namespace: "../evil"
name: Item
version: 1
id_prefix: it
path: "{slug}"
"#,
    );
    assert!(bad_def.is_err());

    // Non-FS backend mount must not be written by FsStore.
    let dir = temp_dir("non_fs_and_symlink");
    let cfg = WorkspaceConfig::from_yaml(
        r#"
version: 1
definitions: [definitions]
mounts:
  - match: remote/Item
    backend: sqlite
    file: .artifacts/remote.sqlite
  - match: "*"
    backend: fs
    layout: directory
    root: "."
"#,
    )
    .expect("valid mixed config");
    fs::write(dir.join("artifacts.yml"), "version: 1\nmounts: []\n").unwrap();
    let store = FsStore::open(&dir, cfg).unwrap();
    for (ns, name, prefix) in [("remote", "Item", "rm"), ("local", "Note", "nt")] {
        let def = ArtifactDefinition::from_yaml(&format!(
            r#"
namespace: {ns}
name: {name}
version: 1
id_prefix: {prefix}
path: "{{slug}}"
fields:
  title: {{ type: string, required: true }}
"#
        ))
        .unwrap();
        store.put_def(&def).unwrap();
    }
    let engine = ArtifactEngine::new(store);
    let mut f = Map::new();
    f.insert("title".into(), json!("Remote Record"));
    assert!(
        matches!(
            engine.create("remote", "Item", None, f, None, None),
            Err(StoreError::Invalid(_))
        ),
        "FsStore must refuse non-fs mount"
    );

    // Symlink loop inside workspace root must be skipped safely, and `root: "."` must exclude
    // `definitions/`, `.artifacts/blobs/`, and `artifacts.yml`.
    #[cfg(unix)]
    {
        let loop_link = dir.join("self_loop");
        std::os::unix::fs::symlink(&dir, &loop_link).expect("create symlink loop");
    }
    let mut f2 = Map::new();
    f2.insert("title".into(), json!("Root Note"));
    let created = engine
        .create("local", "Note", None, f2, None, Some("root-note"))
        .expect("create under root '.'");
    assert_eq!(created.record.key.as_str(), "local/root-note");
    assert!(
        engine
            .store
            .get(&created.record.key)
            .expect("scan with symlink & root='.'")
            .is_some()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn yaml_block_scalar_and_toml_nested_table_and_alias_extensions_roundtrip() {
    let dir = temp_dir("codec_edges");
    let cfg = WorkspaceConfig::from_yaml(
        r#"
version: 1
definitions: [definitions]
mounts:
  - match: app/Doc
    backend: fs
    layout: directory
    root: docs
  - match: app/Anchor
    backend: fs
    layout: colocated
    pattern: "code/**/anchor.yaml"
  - match: app/TomlObj
    backend: fs
    layout: directory
    root: toml_objs
    format: toml
  - match: app/TomlCol
    backend: fs
    layout: single-file
    file: toml_col.toml
    format: toml
"#,
    )
    .unwrap();
    let store = FsStore::open(&dir, cfg).unwrap();
    for def_yaml in [
        r#"
namespace: app
name: Doc
version: 1
id_prefix: doc
path: "{slug}"
fields:
  title: { type: string, required: true }
  owner: { type: "ref(doc)" }
  notes: { type: string }
"#,
        r#"
namespace: app
name: Anchor
version: 1
id_prefix: anc
path: "code/{slug}/anchor"
fields:
  title: { type: string, required: true }
"#,
        r#"
namespace: app
name: TomlObj
version: 1
id_prefix: to
path: "{slug}"
fields:
  title: { type: string, required: true }
  meta: { type: object }
  when: { type: date }
"#,
        r#"
namespace: app
name: TomlCol
version: 1
id_prefix: tc
path: "{slug}"
fields:
  title: { type: string, required: true }
  meta: { type: object }
"#,
    ] {
        store
            .put_def(&ArtifactDefinition::from_yaml(def_yaml).unwrap())
            .unwrap();
    }
    let engine = ArtifactEngine::new(store);

    // 1. YAML block scalar containing `- <id>` and `owner: <id>` must NOT be corrupted by `# Title`.
    let mut d1 = Map::new();
    d1.insert("title".into(), json!("Target Doc"));
    let target = engine
        .create("app", "Doc", None, d1, None, Some("target"))
        .unwrap();
    let tid = target.record.id.to_string();

    let multiline_notes = format!("Header:\n- {tid}\nowner: {tid}\n");
    let mut d2 = Map::new();
    d2.insert("title".into(), json!("Referrer Doc"));
    d2.insert("owner".into(), json!(tid));
    d2.insert("notes".into(), json!(multiline_notes));
    let referrer = engine
        .create("app", "Doc", None, d2, None, Some("referrer"))
        .unwrap();
    let raw_yml = fs::read_to_string(dir.join("docs/referrer-doc.yml")).unwrap();
    assert!(
        raw_yml.contains(&format!("owner: {tid}  # Target Doc")),
        "expected comment on real ref field:\n{raw_yml}"
    );
    let reloaded = engine.store.get(&referrer.record.key).unwrap().unwrap();
    assert_eq!(
        reloaded.fields.get("notes").and_then(Value::as_str),
        Some(multiline_notes.as_str()),
        "block scalar must roundtrip without comment corruption"
    );

    // 2. Non-canonical `.yaml` file in directory mount + colocated `.yaml` pattern update/delete cleanly.
    let hand_yaml = dir.join("docs/hand-authored.yaml");
    fs::write(
        &hand_yaml,
        "shape: app/Doc@1\nid: doc-hand\ntitle: Hand Authored\n",
    )
    .unwrap();
    let mut p = ArtifactPatch::default();
    p.set_fields.insert("title".into(), json!("Hand Updated"));
    engine
        .update("doc-hand", &p, None, None, false)
        .expect("update .yaml in place");
    assert!(hand_yaml.exists());
    assert!(!dir.join("docs/hand-authored.yml").exists());
    engine.remove("doc-hand", false).expect("delete .yaml");
    assert!(!hand_yaml.exists());

    let mut anc_f = Map::new();
    anc_f.insert("title".into(), json!("Yaml Anchor"));
    let anc = engine
        .create(
            "app",
            "Anchor",
            Some("code/pkg/anchor"),
            anc_f,
            None,
            Some("ya"),
        )
        .expect("create colocated .yaml");
    assert!(dir.join("code/pkg/anchor.yaml").exists());
    engine
        .remove(anc.record.id.as_str(), false)
        .expect("delete colocated .yaml");
    assert!(!dir.join("code/pkg/anchor.yaml").exists());

    // 3. TOML with nested object table + body + single-file key + native TOML date roundtrips cleanly.
    let mut tf = Map::new();
    tf.insert("title".into(), json!("Nested Toml"));
    tf.insert("meta".into(), json!({"nested": {"k": 1}, "flag": true}));
    tf.insert("when".into(), json!("2026-06-01"));
    let to = engine
        .create(
            "app",
            "TomlObj",
            None,
            tf,
            Some("## Body\nWorks alongside tables.".into()),
            Some("to1"),
        )
        .expect("encode TOML with object before body");
    let to_reloaded = engine.store.get(&to.record.key).unwrap().unwrap();
    assert_eq!(to_reloaded.fields.get("meta"), to.record.fields.get("meta"));
    assert_eq!(to_reloaded.body, to.record.body);

    // Hand-authored native TOML date (unquoted) decodes as ISO string.
    fs::write(
        dir.join("toml_objs/native-date.toml"),
        "shape = \"app/TomlObj@1\"\nid = \"to-date\"\ntitle = \"Native Date\"\nwhen = 2026-06-01\n",
    )
    .unwrap();
    let native = engine.resolve("to-date").expect("read native TOML date");
    assert_eq!(native.fields.get("when"), Some(&json!("2026-06-01")));

    // Single-file TOML with nested object table (where `key` is added alongside fields) encodes cleanly.
    let mut tcf = Map::new();
    tcf.insert("title".into(), json!("Collection Toml"));
    tcf.insert("meta".into(), json!({"a": "b"}));
    let tc = engine
        .create("app", "TomlCol", None, tcf, None, Some("tc1"))
        .expect("encode single-file TOML with nested object");
    assert_eq!(
        engine.store.get(&tc.record.key).unwrap().unwrap().id,
        tc.record.id
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn overlapping_mounts_wildcard_ns_collection_migrate_fix_labels_and_blob_integrity() {
    let dir = temp_dir("overlap_and_collection_cas");
    // Deliberately list broader `*` mount BEFORE deeper `product/*` mount!
    let cfg = WorkspaceConfig::from_yaml(
        r#"
version: 1
definitions: [definitions]
mounts:
  - match: "*"
    backend: fs
    layout: directory
    root: store
  - match: product/*
    backend: fs
    layout: directory
    root: store/product_only
  - match: product/Milestone
    backend: fs
    layout: single-file
    file: store/milestones.yml
    format: yml
  - match: product/Movement
    backend: fs
    layout: jsonl
    file: store/movements.jsonl
"#,
    )
    .unwrap();
    let store = FsStore::open(&dir, cfg).unwrap();
    for def_yaml in [
        r#"
namespace: product
name: Domain
version: 1
id_prefix: dom
path: "{slug}"
fields:
  title: { type: string, required: true }
"#,
        r#"
namespace: eng
name: Service
version: 1
id_prefix: svc
path: "{slug}"
fields:
  title: { type: string, required: true }
  diagram: { type: "blob(image/*)" }
"#,
        r#"
namespace: product
name: Milestone
version: 1
id_prefix: ms
path: "ms/{slug}"
fields:
  title: { type: string, required: true }
  status: { type: enum, values: [open, done], default: open }
"#,
        r#"
namespace: product
name: Movement
version: 1
id_prefix: mov
path: "mov/{id}"
fields:
  title: { type: string, required: true }
  note: { type: string }
"#,
    ] {
        store
            .put_def(&ArtifactDefinition::from_yaml(def_yaml).unwrap())
            .unwrap();
    }
    let engine = ArtifactEngine::new(store);

    // 1. Overlapping directory mounts: deeper `store/product_only` scans under `product/`, while
    // wildcard `*` stores `eng/Service` under `store/eng/<slug>.yml` and roundtrips its namespace!
    let mut dom_f = Map::new();
    dom_f.insert("title".into(), json!("Core Domain"));
    let dom = engine
        .create("product", "Domain", None, dom_f, None, Some("d1"))
        .unwrap();
    assert!(dir.join("store/product_only/core-domain.yml").exists());
    assert_eq!(
        engine.store.get(&dom.record.key).unwrap().unwrap().id,
        dom.record.id
    );

    let png = engine
        .store
        .put_blob(b"\x89PNG\r\nvalid", "image/png")
        .unwrap();
    let mut svc_f = Map::new();
    svc_f.insert("title".into(), json!("Auth API"));
    svc_f.insert("diagram".into(), json!(png.digest));
    let svc = engine
        .create("eng", "Service", None, svc_f, None, Some("s1"))
        .unwrap();
    assert!(dir.join("store/eng/auth-api.yml").exists());
    assert_eq!(
        engine.store.get(&svc.record.key).unwrap().unwrap().id,
        svc.record.id
    );

    // 2. Multi-record collection migrate: 2 v1 Milestones in the SAME single-file upgrade cleanly!
    for (t, seed) in [("M1", "ms1"), ("M2", "ms2")] {
        let mut f = Map::new();
        f.insert("title".into(), json!(t));
        engine
            .create("product", "Milestone", None, f, None, Some(seed))
            .unwrap();
    }
    engine
        .store
        .put_def(
            &ArtifactDefinition::from_yaml(
                r#"
namespace: product
name: Milestone
version: 2
id_prefix: ms
path: "ms/{slug}"
fields:
  title: { type: string, required: true }
  state: { type: enum, values: [active, completed], default: active }
migration:
  from: 1
  upcast:
    - rename: { from: status, to: state }
    - map_enum: { field: state, map: { open: active, done: completed } }
"#,
            )
            .unwrap(),
        )
        .unwrap();
    let mig = engine
        .migrate(Some("Milestone"), false)
        .expect("migrate 2 records in same single-file without CAS self-conflict");
    assert_eq!(mig.migrated.len(), 2);

    // 3. Multi-record collection fix_labels: 2 Movements in the SAME jsonl file refresh cleanly!
    for (t, seed) in [("Move 1", "mv1"), ("Move 2", "mv2")] {
        let mut f = Map::new();
        f.insert("title".into(), json!(t));
        f.insert("note".into(), json!(format!("Refs [[{}]]", dom.record.id)));
        engine
            .create("product", "Movement", None, f, None, Some(seed))
            .unwrap();
    }
    let mut ren = ArtifactPatch::default();
    ren.set_fields.insert("title".into(), json!("Renamed Core"));
    engine
        .update(dom.record.id.as_str(), &ren, None, None, false)
        .unwrap();
    let fixed = engine
        .fix_labels(false)
        .expect("fix_labels across 2 records in same jsonl without CAS self-conflict");
    assert_eq!(fixed, 2);

    // 4. Base-record mismatch guard in update.
    let mut bad_patch = ArtifactPatch::default();
    bad_patch.set_fields.insert("title".into(), json!("Oops"));
    assert!(matches!(
        engine.update(
            dom.record.id.as_str(),
            &bad_patch,
            None,
            Some(&svc.record),
            false
        ),
        Err(StoreError::Invalid(_))
    ));

    // 5. Pre-existing unrelated broken record must NOT deadlock fixing another record or deleting an unrelated one.
    fs::write(
        dir.join("store/product_only/broken.yml"),
        "shape: product/Domain@1\nid: dom-brk1\n",
    )
    .unwrap();
    let mut ok_patch = ArtifactPatch::default();
    ok_patch
        .set_fields
        .insert("title".into(), json!("Updated While Other Broken"));
    engine
        .update(dom.record.id.as_str(), &ok_patch, None, None, false)
        .expect("updating valid record succeeds even when unrelated record is broken");
    engine
        .remove("dom-brk1", false)
        .expect("removing unreferenced broken record succeeds");

    // 6. Orphaned .bin blob without .meta.json is listed and GC'd, and corrupt .bin surfaces Io error in check().
    let orphan_bytes = b"orphan-without-meta";
    let orphan_digest = artifacts::store::blobs::sha256_digest(orphan_bytes);
    let orphan_hex = orphan_digest.strip_prefix("sha256:").unwrap();
    let orphan_dir = dir.join(".artifacts/blobs").join(&orphan_hex[..2]);
    fs::create_dir_all(&orphan_dir).unwrap();
    fs::write(orphan_dir.join(format!("{orphan_hex}.bin")), orphan_bytes).unwrap();
    assert!(
        engine
            .store
            .list_blobs()
            .unwrap()
            .iter()
            .any(|b| b.digest == orphan_digest)
    );
    let referenced = engine.referenced_blobs().unwrap();
    let removed = engine.store.gc_blobs(&referenced).unwrap();
    assert!(removed.contains(&orphan_digest));

    // Tamper with referenced PNG blob bytes -> check() must return Err(StoreError::Io(_))!
    let png_hex = png.digest.strip_prefix("sha256:").unwrap();
    let png_bin = dir
        .join(".artifacts/blobs")
        .join(&png_hex[..2])
        .join(format!("{png_hex}.bin"));
    fs::write(&png_bin, b"tampered-bytes").unwrap();
    assert!(
        matches!(engine.check(), Err(StoreError::Io(_))),
        "corrupt blob must fail check() with Io error rather than being silently ignored"
    );

    let _ = fs::remove_dir_all(&dir);
}
