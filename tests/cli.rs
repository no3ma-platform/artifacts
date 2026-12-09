use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_ws(name: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "artifacts_cli_test_{name}_{}_{}",
        std::process::id(),
        id
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_bin(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_artifacts"))
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run artifacts binary")
}

fn run_json(cwd: &Path, args: &[&str]) -> Value {
    let out = run_bin(cwd, args);
    assert!(
        out.status.success(),
        "command {:?} failed (exit {:?}):\nstdout:\n{}\nstderr:\n{}",
        args,
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON for {:?}: {e}\nraw:\n{}",
            args,
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, content).unwrap();
}

fn seed_workspace(root: &Path) {
    write_file(
        root,
        "artifacts.yml",
        r#"
version: 1
definitions: [definitions]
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
  - match: product/Movement
    backend: fs
    layout: jsonl
    file: artifacts/product/movements.jsonl
  - match: product/*
    backend: fs
    layout: directory
    root: artifacts/product
"#,
    );

    write_file(
        root,
        "definitions/product/Domain/1.yml",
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

    write_file(
        root,
        "definitions/product/Anchor/1.yml",
        r#"
namespace: product
name: Anchor
version: 1
id_prefix: anc
path: "code/{slug}/anchor"
fields:
  title: { type: string, required: true }
  domains: { type: "list<ref(dom)>", default: [] }
"#,
    );

    write_file(
        root,
        "definitions/product/StrategicOption/1.yml",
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

    write_file(
        root,
        "definitions/product/StrategicOption/2.yml",
        r#"
namespace: product
name: StrategicOption
version: 2
id_prefix: opt
path: "{slug}"
fields:
  title: { type: string, required: true }
  state: { type: enum, values: [draft, exploring, committed], default: draft }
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
    - map_enum: { field: state, map: { idea: draft, active: exploring, parked: draft } }
    - rename: { from: domain, to: domains, wrap_list: true }
"#,
    );

    write_file(
        root,
        "definitions/product/Movement/1.yml",
        r#"
namespace: product
name: Movement
version: 1
id_prefix: mov
path: "movements/{id}"
fields:
  title: { type: string, required: true }
  option: { type: "ref(opt)", required: true }
  delta: { type: int, default: 1 }
"#,
    );
}

#[test]
fn standalone_cli_end_to_end_all_verbs() {
    let ws = temp_ws("e2e");
    seed_workspace(&ws);

    // 1. --help & --version
    let help = run_bin(&ws, &["--help"]);
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage: artifacts"));

    // 2. defs & def --json-schema & def --example
    let defs = run_json(&ws, &["defs", "--json"]);
    assert_eq!(defs.as_array().unwrap().len(), 4);

    let schema = run_json(&ws, &["def", "StrategicOption", "--json-schema"]);
    assert_eq!(
        schema["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert_eq!(schema["title"], "product/StrategicOption@2");

    let ex = run_bin(&ws, &["def", "StrategicOption", "--example"]);
    assert!(ex.status.success());
    let ex_str = String::from_utf8_lossy(&ex.stdout);
    assert!(ex_str.contains("shape: product/StrategicOption@2"));
    assert!(ex_str.contains("## Context"));

    // 3. new Domain, colocated Anchor (from a nested subdir to verify config discovery!), blob, v2 Option, Movement
    let dom = run_json(
        &ws,
        &[
            "new",
            "Domain",
            "title=Product Steering",
            "summary=Core steering model",
            "--json",
        ],
    );
    let dom_id = dom["record"]["id"].as_str().unwrap().to_string();

    let nested = ws.join("code/shared/artifacts");
    fs::create_dir_all(&nested).unwrap();
    let anc = run_json(
        &nested,
        &[
            "new",
            "Anchor",
            "code/shared/artifacts/anchor",
            "title=Shared Artifacts",
            &format!("domains={dom_id}"),
            "--json",
        ],
    );
    let anc_id = anc["record"]["id"].as_str().unwrap().to_string();
    assert!(ws.join("code/shared/artifacts/anchor.yml").exists());

    // Upload two blobs (one referenced, one unreferenced)
    let img_file = ws.join("diagram.png");
    fs::write(&img_file, b"\x89PNG\r\ndiagram-bytes").unwrap();
    let orphan_file = ws.join("orphan.png");
    fs::write(&orphan_file, b"\x89PNG\r\norphan-bytes").unwrap();

    let blob_ref = run_json(&ws, &["blob", "put", "diagram.png", "--json"]);
    let blob_digest = blob_ref["digest"].as_str().unwrap().to_string();
    assert_eq!(blob_ref["mime"], "image/png");
    let _orphan = run_json(&ws, &["blob", "put", "orphan.png", "--json"]);
    let blobs_before = run_json(&ws, &["blob", "ls", "--json"]);
    assert_eq!(blobs_before.as_array().unwrap().len(), 2);

    let body_file = ws.join("opt_body.md");
    fs::write(
        &body_file,
        format!(
            "## Context\nBacked by [[{anc_id}|Old Anchor]] and [[{dom_id}]].\n\n## Log\n- Start"
        ),
    )
    .unwrap();
    let opt = run_json(
        &ws,
        &[
            "new",
            "StrategicOption",
            "title=Local First",
            "state=exploring",
            &format!("domains={dom_id}"),
            &format!("diagram={blob_digest}"),
            "--body-file",
            "opt_body.md",
            "--json",
        ],
    );
    let opt_id = opt["record"]["id"].as_str().unwrap().to_string();
    let opt_rev = opt["rev"].as_str().unwrap().to_string();

    // Create a Movement in append-only JSONL
    let mov = run_json(
        &ws,
        &[
            "new",
            "Movement",
            "title=Slice 1 started",
            &format!("option={opt_id}"),
            "delta=2",
            "--json",
        ],
    );
    assert_eq!(mov["record"]["fields"]["delta"], 2);

    // Drop a legacy v1 StrategicOption directly on disk (mixed-version repo)
    write_file(
        &ws,
        "artifacts/product/options/legacy.md",
        &format!(
            "---\nshape: product/StrategicOption@1\nid: opt-leg1\ntitle: Legacy Option\nstatus: active\ndomain: {dom_id}\n---\n\n## Context\nLegacy body.\n"
        ),
    );

    // 4. ls --behind & check --strict-versions
    let behind_ls = run_json(&ws, &["ls", "--behind", "--json"]);
    assert_eq!(behind_ls.as_array().unwrap().len(), 1);
    assert_eq!(behind_ls[0]["id"], "opt-leg1");

    let check_ok = run_json(&ws, &["check", "--json"]);
    assert_eq!(check_ok["ok"], true);
    assert_eq!(check_ok["behind"].as_array().unwrap().len(), 1);

    let strict = run_bin(&ws, &["check", "--strict-versions", "--json"]);
    assert_eq!(strict.status.code(), Some(1));

    // 5. get --as-latest and get <ref> <field> / section:<Name>
    let leg_latest = run_json(&ws, &["get", "opt-leg1", "--as-latest", "--json"]);
    assert_eq!(leg_latest["shape"], "product/StrategicOption@2");
    assert_eq!(leg_latest["fields"]["state"], "exploring");
    assert_eq!(leg_latest["projected_from"], "product/StrategicOption@1");

    let sec = run_bin(&ws, &["get", &opt_id, "section:Log"]);
    assert!(sec.status.success());
    assert!(String::from_utf8_lossy(&sec.stdout).contains("- Start"));

    // 6. search --as-latest, --links-to, --backlinks, and links
    let search_hits = run_json(
        &ws,
        &[
            "search",
            "--type",
            "StrategicOption",
            "--where",
            "state=exploring",
            "--as-latest",
            "--json",
        ],
    );
    assert_eq!(search_hits.as_array().unwrap().len(), 2);

    let links_out = run_json(&ws, &["links", &dom_id, "--in", "--depth", "2", "--json"]);
    assert!(!links_out["edges"].as_array().unwrap().is_empty());

    // 7. set with --base, --append, --dry-run, and stale --base conflict
    let dry = run_json(
        &ws,
        &[
            "set",
            &opt_id,
            "state=committed",
            "--append",
            "Log=- Dry run note",
            "--base",
            &opt_rev,
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["record"]["fields"]["state"], "committed");

    let updated = run_json(
        &ws,
        &[
            "set",
            &opt_id,
            "state=committed",
            "--append",
            "Log=- Landed",
            "--base",
            &opt_rev,
            "--json",
        ],
    );
    assert_ne!(updated["rev"], opt_rev);
    let stale = run_bin(&ws, &["set", &opt_id, "state=draft", "--base", &opt_rev]);
    assert_eq!(stale.status.code(), Some(1));

    // 8. diff --def and diff <r1> <r2>
    let def_diff = run_json(&ws, &["diff", "--def", "StrategicOption@1..2", "--json"]);
    assert!(
        def_diff["added_fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "state")
    );
    let rec_diff = run_json(&ws, &["diff", "opt-leg1", &opt_id, "--json"]);
    assert!(!rec_diff["fields"].as_array().unwrap().is_empty());

    // 9. migrate --plan then real migrate -> check --strict-versions now passes!
    let plan = run_json(&ws, &["migrate", "--plan", "--json"]);
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["migrated"].as_array().unwrap().len(), 1);

    let mig = run_json(&ws, &["migrate", "--json"]);
    assert_eq!(mig["dry_run"], false);
    assert_eq!(mig["migrated"].as_array().unwrap().len(), 1);

    let strict_after = run_json(&ws, &["check", "--strict-versions", "--json"]);
    assert_eq!(strict_after["ok"], true);

    // 10. Rename domain -> check --fix-labels updates stale wiki-link label
    run_json(&ws, &["set", &dom_id, "title=Steering Core", "--json"]);
    let fixed = run_json(&ws, &["check", "--fix-labels", "--json"]);
    assert_eq!(fixed["fixed_labels"], 1);

    // 11. blob get & blob gc
    let out_blob = ws.join("restored.png");
    let got = run_bin(&ws, &["blob", "get", &blob_digest, "--out", "restored.png"]);
    assert!(got.status.success());
    assert_eq!(fs::read(&out_blob).unwrap(), b"\x89PNG\r\ndiagram-bytes");

    let gc_dry = run_json(&ws, &["blob", "gc", "--dry-run", "--json"]);
    assert_eq!(gc_dry["removed"].as_array().unwrap().len(), 1);
    let gc = run_json(&ws, &["blob", "gc", "--json"]);
    assert_eq!(gc["removed"].as_array().unwrap().len(), 1);
    assert_eq!(
        run_json(&ws, &["blob", "ls", "--json"])
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 12. rm blocked by FK unless --force
    let blocked_rm = run_bin(&ws, &["rm", &dom_id]);
    assert_eq!(blocked_rm.status.code(), Some(1));

    // 13. export -> import into fresh workspace
    let bundle_path = ws.join("bundle.json");
    let exp = run_bin(&ws, &["export", "--out", "bundle.json"]);
    assert!(exp.status.success());
    assert!(bundle_path.exists());

    let ws2 = temp_ws("import_dst");
    write_file(
        &ws2,
        "artifacts.yml",
        &fs::read_to_string(ws.join("artifacts.yml")).unwrap(),
    );
    let imp = run_json(&ws2, &["import", bundle_path.to_str().unwrap(), "--json"]);
    assert_eq!(imp["definitions_imported"], 5);
    assert_eq!(imp["records_imported"], 5);

    // 14. Unknown command returns exit code 2
    let bad = run_bin(&ws, &["not-a-verb"]);
    assert_eq!(bad.status.code(), Some(2));

    let _ = fs::remove_dir_all(&ws);
    let _ = fs::remove_dir_all(&ws2);
}

#[test]
fn cli_flag_parsing_equals_end_of_opts_negative_values_and_broken_pipe() {
    let ws = temp_ws("flags_and_pipe");
    seed_workspace(&ws);

    // Unknown command and subcommand --help must work even outside any artifacts.yml workspace.
    let empty_dir = temp_ws("no_config_dir");
    let unknown = run_bin(&empty_dir, &["not-a-real-verb"]);
    assert_eq!(unknown.status.code(), Some(2));
    let sub_help = run_bin(&empty_dir, &["ls", "--help"]);
    assert_eq!(sub_help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&sub_help.stdout).contains("Usage: artifacts"));
    let _ = fs::remove_dir_all(&empty_dir);

    // Mutually exclusive / malformed flags return exit code 2.
    assert_eq!(
        run_bin(&ws, &["def", "Domain", "--example", "--json-schema"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        run_bin(&ws, &["new", "StrategicOption@1", "title=Old"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        run_bin(&ws, &["ls", "--ns=other", "product/Domain"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        run_bin(&ws, &["diff", "--def=StrategicOption@1..2", "extra"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(run_bin(&ws, &["--config=", "ls"]).status.code(), Some(2));

    // Create records using --flag=value, negative numbers, and --body starting with '-' / '--json'.
    let dom = run_json(
        &ws,
        &[
            &format!("--config={}", ws.join("artifacts.yml").display()),
            "new",
            "Domain",
            "--set=title=Core -dash-token --json",
            "--set=summary=a=b=c",
            "--json",
        ],
    );
    let dom_id = dom["record"]["id"].as_str().unwrap().to_string();
    assert_eq!(dom["record"]["fields"]["summary"], "a=b=c");

    let opt = run_json(
        &ws,
        &[
            "new",
            "StrategicOption",
            "--set=title=Negative Delta Option",
            "--set=state=exploring",
            &format!("--set=domains={dom_id}"),
            "--body=--json",
            "--json",
        ],
    );
    let opt_id = opt["record"]["id"].as_str().unwrap().to_string();
    assert_eq!(opt["record"]["body"], "--json");

    let mov = run_json(
        &ws,
        &[
            "new",
            "Movement",
            "title=Rollback",
            &format!("option={opt_id}"),
            "--set=delta=-12",
            "--json",
        ],
    );
    assert_eq!(mov["record"]["fields"]["delta"], -12);

    // --where=delta=-12 and -- end-of-options for search tokens starting with '-' / '--json'.
    let ls_neg = run_json(&ws, &["ls", "--ns=product", "--where=delta=-12", "--json"]);
    assert_eq!(ls_neg.as_array().unwrap().len(), 1);
    assert_eq!(ls_neg[0]["title"], "Rollback");

    let search_dash = run_json(&ws, &["search", "--json", "--", "-dash-token"]);
    assert_eq!(search_dash.as_array().unwrap().len(), 1);
    assert_eq!(search_dash[0]["id"], dom_id);

    // Literal `--json` after `--` must NOT toggle JSON mode; stdout is human text.
    let search_lit_json = run_bin(&ws, &["search", "--", "--json"]);
    assert!(search_lit_json.status.success());
    let lit_stdout = String::from_utf8_lossy(&search_lit_json.stdout);
    assert!(lit_stdout.contains(&dom_id));
    assert!(!lit_stdout.trim_start().starts_with('['));

    // export --out --json emits JSON summary; def --example --json emits JSON.
    let exp_json = run_json(&ws, &["export", "--ns=product", "--out=out.json", "--json"]);
    assert_eq!(exp_json["definitions_exported"], 5);
    assert_eq!(exp_json["records_exported"], 3);
    assert!(ws.join("out.json").is_file());

    let ex_json = run_json(&ws, &["def", "StrategicOption", "--example", "--json"]);
    assert_eq!(ex_json["shape"], "product/StrategicOption@2");
    assert!(ex_json["example"].as_str().unwrap().contains("## Context"));

    // blob put/get --json and raw stdout + broken pipe safety.
    let payload = vec![b'X'; 256 * 1024];
    fs::write(ws.join("big.bin"), &payload).unwrap();
    let meta = run_json(
        &ws,
        &[
            "blob",
            "put",
            "--mime=application/octet-stream",
            "big.bin",
            "--json",
        ],
    );
    let digest = meta["digest"].as_str().unwrap().to_string();
    let meta_only = run_json(&ws, &["blob", "get", &digest, "--json"]);
    assert_eq!(meta_only["digest"], digest);
    let out_meta = run_json(&ws, &["blob", "get", &digest, "--out=copy.bin", "--json"]);
    assert_eq!(out_meta["meta"]["digest"], digest);
    assert_eq!(fs::read(ws.join("copy.bin")).unwrap(), payload);

    // Broken pipe: close stdout immediately on a large output stream and verify exit 0 & no panic.
    let mut child = Command::new(env!("CARGO_BIN_EXE_artifacts"))
        .current_dir(&ws)
        .args(["blob", "get", &digest])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn artifacts blob get");
    drop(child.stdout.take());
    let out = child.wait_with_output().expect("wait child");
    assert_eq!(
        out.status.code(),
        Some(0),
        "broken pipe should exit 0, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("panicked"),
        "unexpected panic on broken pipe"
    );

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn cli_semantic_get_as_latest_diff_endpoints_search_links_and_migrate_filter() {
    let ws = temp_ws("semantic_and_diff");
    seed_workspace(&ws);

    // Add a v3 StrategicOption with a deterministic upcast + semantic migration note.
    write_file(
        &ws,
        "definitions/product/StrategicOption/3.yml",
        r#"
namespace: product
name: StrategicOption
version: 3
id_prefix: opt
path: "{slug}"
fields:
  title: { type: string, required: true }
  state: { type: enum, values: [draft, exploring, committed], default: draft }
  domains: { type: "list<ref(dom)>", default: [] }
  diagram: { type: "blob(image/*)" }
  priority: { type: enum, values: [low, medium, high], default: medium }
body:
  sections:
    - { name: Context, mode: replace }
    - { name: Log, mode: append }
migration:
  from: 2
  upcast:
    - default: { field: priority, value: medium }
  notes: "Review whether priority should be high before marking migrated."
"#,
    );

    let dom1 = run_json(&ws, &["new", "Domain", "title=Alpha Domain", "--json"]);
    let dom1_id = dom1["record"]["id"].as_str().unwrap().to_string();
    let dom2 = run_json(&ws, &["new", "Domain", "title=Alpha Second", "--json"]);
    let dom2_id = dom2["record"]["id"].as_str().unwrap().to_string();

    // Drop a v1 StrategicOption on disk (v1 -> v2 deterministic, v2 -> v3 semantic).
    write_file(
        &ws,
        "artifacts/product/options/legacy.md",
        &format!(
            "---\nshape: product/StrategicOption@1\nid: opt-sem1\ntitle: Legacy Semantic\nstatus: active\ndomain: {dom1_id}\n---\n\n## Context\nOld context.\n"
        ),
    );

    // 1. get --as-latest --json projects deterministic hops AND reports semantic kind + notes.
    let proj_json = run_json(&ws, &["get", "opt-sem1", "--as-latest", "--json"]);
    assert_eq!(proj_json["shape"], "product/StrategicOption@3");
    assert_eq!(proj_json["projected_from"], "product/StrategicOption@1");
    assert_eq!(proj_json["migration_kind"], "semantic");
    assert_eq!(proj_json["fields"]["state"], "exploring");
    assert_eq!(proj_json["fields"]["priority"], "medium");
    assert!(
        proj_json["migration_notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n.as_str().unwrap().contains("Review whether priority"))
    );

    // 2. get --as-latest human mode surfaces semantic migration pending + notes.
    let proj_human = run_bin(&ws, &["get", "opt-sem1", "--as-latest"]);
    assert!(proj_human.status.success());
    let human_str = String::from_utf8_lossy(&proj_human.stdout);
    assert!(human_str.contains("semantic migration pending"));
    assert!(human_str.contains("Review whether priority"));

    // 3. get <ref> <field> --as-latest prints value to stdout and warns on stderr.
    let proj_field = run_bin(&ws, &["get", "opt-sem1", "state", "--as-latest"]);
    assert!(proj_field.status.success());
    assert_eq!(
        String::from_utf8_lossy(&proj_field.stdout).trim(),
        "exploring"
    );
    assert!(String::from_utf8_lossy(&proj_field.stderr).contains("requires semantic migration"));

    // 4. migrate reports semantic pending, resolves path refs, and errors on nonexistent targets.
    let mig_plan = run_json(&ws, &["migrate", "legacy", "--plan", "--json"]);
    assert!(mig_plan["migrated"].as_array().unwrap().is_empty());
    assert_eq!(mig_plan["semantic_pending"].as_array().unwrap().len(), 1);
    assert_eq!(mig_plan["semantic_pending"][0]["id"], "opt-sem1");

    let mig_missing = run_bin(&ws, &["migrate", "does-not-exist"]);
    assert_eq!(mig_missing.status.code(), Some(1));

    // 5. search --backlinks, --links-to, --linked-from, and ambiguity error.
    let back = run_json(
        &ws,
        &["search", &format!("--backlinks={dom1_id}"), "--json"],
    );
    assert_eq!(back.as_array().unwrap().len(), 1);
    assert_eq!(back[0]["id"], "opt-sem1");

    let out_linked = run_json(&ws, &["search", "--linked-from=opt-sem1", "--json"]);
    assert_eq!(out_linked.as_array().unwrap().len(), 1);
    assert_eq!(out_linked[0]["id"], dom1_id);

    // Ambiguous title in --links-to must fail instead of silently returning empty.
    let ambig = run_bin(&ws, &["search", "--links-to", "Alpha"]);
    assert_eq!(ambig.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&ambig.stderr).contains("ambiguous"));

    // Combining --links-to and --backlinks returns exit 2.
    let both_aliases = run_bin(
        &ws,
        &["search", "--links-to", &dom1_id, "--backlinks", &dom2_id],
    );
    assert_eq!(both_aliases.status.code(), Some(2));

    // 6. diff <ref> --from <snapshot> --to head and error on missing --to.
    let snap = ws.join("dom1_before.yml");
    fs::write(
        &snap,
        format!("shape: product/Domain@1\nid: {dom1_id}\ntitle: Alpha Before\n"),
    )
    .unwrap();
    let snap_diff = run_json(
        &ws,
        &[
            "diff",
            &dom1_id,
            &format!("--from={}", snap.display()),
            "--to=head",
            "--json",
        ],
    );
    assert_eq!(snap_diff["fields"][0]["field"], "title");
    assert_eq!(snap_diff["fields"][0]["before"], "Alpha Before");
    assert_eq!(snap_diff["fields"][0]["after"], "Alpha Domain");

    let half_diff = run_bin(&ws, &["diff", &dom1_id, "--from", "head"]);
    assert_eq!(half_diff.status.code(), Some(2));
    let two_pos_with_from = run_bin(
        &ws,
        &["diff", &dom1_id, &dom2_id, "--from", "head", "--to", "head"],
    );
    assert_eq!(two_pos_with_from.status.code(), Some(2));

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn cli_typed_values_null_object_float_sections_with_equals_and_rm_force() {
    let ws = temp_ws("typed_values");
    write_file(
        &ws,
        "artifacts.yml",
        r#"
version: 1
definitions: [definitions]
mounts:
  - match: lab/*
    backend: fs
    layout: directory
    root: artifacts/lab
    format: md
"#,
    );
    write_file(
        &ws,
        "definitions/lab/Spec/1.yml",
        r#"
namespace: lab
name: Spec
version: 1
id_prefix: spc
path: "{slug}"
fields:
  title: { type: string, required: true }
  active: { type: bool }
  count: { type: int }
  ratio: { type: float }
  meta: { type: object }
  nums: { type: "list<int>", default: [] }
  tags: { type: "list<string>", default: [] }
  parent: { type: "ref(spc)" }
body:
  sections:
    - { name: Context, mode: replace }
    - { name: Log, mode: append }
"#,
    );

    let base = run_json(
        &ws,
        &[
            "new",
            "Spec",
            "title=Base Spec",
            "active=true",
            "count=-7",
            "ratio=0.75",
            r#"meta={"env":"prod","level":2}"#,
            "nums=1, -2, 3",
            "tags=alpha, beta",
            "--json",
        ],
    );
    let base_id = base["record"]["id"].as_str().unwrap().to_string();
    assert_eq!(base["record"]["fields"]["active"], true);
    assert_eq!(base["record"]["fields"]["count"], -7);
    assert_eq!(base["record"]["fields"]["ratio"], 0.75);
    assert_eq!(base["record"]["fields"]["meta"]["env"], "prod");
    assert_eq!(
        base["record"]["fields"]["nums"],
        serde_json::json!([1, -2, 3])
    );
    assert_eq!(
        base["record"]["fields"]["tags"],
        serde_json::json!(["alpha", "beta"])
    );

    // Non-object JSON for an object field must fail with exit code 2.
    assert_eq!(
        run_bin(&ws, &["set", &base_id, "meta=123"]).status.code(),
        Some(2)
    );
    assert_eq!(
        run_bin(&ws, &["set", &base_id, "meta=[1,2]"]).status.code(),
        Some(2)
    );
    assert_eq!(
        run_bin(&ws, &["set", &base_id, "active=maybe"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        run_bin(&ws, &["set", &base_id, "ratio=NaN"]).status.code(),
        Some(2)
    );

    // Setting optional typed fields to `null` and setting/appending sections containing `=`.
    let nulled = run_json(
        &ws,
        &[
            "set",
            &base_id,
            "active=null",
            "count=null",
            "ratio=null",
            "meta=null",
            "--section=Context=k1=v1 & k2=v2",
            "--append=Log=- entry=1=2",
            "--json",
        ],
    );
    assert!(nulled["record"]["fields"]["active"].is_null());
    assert!(nulled["record"]["fields"]["count"].is_null());
    assert!(nulled["record"]["fields"]["ratio"].is_null());
    assert!(nulled["record"]["fields"]["meta"].is_null());

    let ctx = run_bin(&ws, &["get", &base_id, "section:Context"]);
    assert_eq!(String::from_utf8_lossy(&ctx.stdout).trim(), "k1=v1 & k2=v2");
    let log = run_bin(&ws, &["get", &base_id, "section:Log"]);
    assert_eq!(String::from_utf8_lossy(&log.stdout).trim(), "- entry=1=2");

    // Create child referencing base -> rm blocked -> rm --force succeeds -> check fails with dangling_ref.
    let child = run_json(
        &ws,
        &[
            "new",
            "Spec",
            "title=Child Spec",
            &format!("parent={base_id}"),
            "--json",
        ],
    );
    assert_eq!(child["record"]["fields"]["parent"], base_id);

    assert_eq!(run_bin(&ws, &["rm", &base_id]).status.code(), Some(1));
    let forced = run_json(&ws, &["rm", &base_id, "--force", "--json"]);
    assert_eq!(forced["force"], true);

    let check_after = run_bin(&ws, &["check", "--json"]);
    assert_eq!(check_after.status.code(), Some(1));
    let check_val: Value = serde_json::from_slice(&check_after.stdout).unwrap();
    assert_eq!(check_val["ok"], false);
    assert!(
        check_val["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["code"] == "dangling_ref")
    );

    let _ = fs::remove_dir_all(&ws);
}
