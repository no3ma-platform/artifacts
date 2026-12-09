use crate::config::FileCodec;
use crate::core::definition::{ArtifactDefinition, DefinitionRegistry, FieldSpec, ParsedFieldType};
use crate::core::diff::{RecordDiff, diff_definitions, diff_records};
use crate::core::key::CanonicalKey;
use crate::core::migration::{MigrationKind, project_to_latest};
use crate::core::query::{LinkDirection, Query, resolve_ref};
use crate::core::record::{ArtifactRecord, parse_sections};
use crate::store::fs::codecs::decode_single;
use crate::store::workspace::{SyncOptions, WorkspaceStore, sync_stores};
use crate::store::{
    ArtifactEngine, ArtifactPatch, ArtifactStore, BlobInventory, BranchableStore, ExportBundle,
    QueryBackend, RevisionLog, StoreError,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// Runs the standalone `artifacts` CLI.
pub fn run(args: &[String], cwd: &Path) -> u8 {
    run_with_program("artifacts", args, cwd)
}

/// Runs the CLI with a custom program prefix (e.g. `"mytool artifact"`).
pub fn run_with_program(program: &str, args: &[String], cwd: &Path) -> u8 {
    match dispatch(program, args, cwd) {
        Ok(code) => code,
        Err(CliError::BrokenPipe) => 0,
        Err(CliError::Usage(msg)) => {
            let _ = writeln!(io::stderr(), "{program}: {msg}");
            2
        }
        Err(CliError::Runtime(msg)) => {
            let _ = writeln!(io::stderr(), "{program}: {msg}");
            1
        }
    }
}

enum CliError {
    BrokenPipe,
    Usage(String),
    Runtime(String),
}

impl From<StoreError> for CliError {
    fn from(e: StoreError) -> Self {
        Self::Runtime(e.to_string())
    }
}

struct GlobalOpts {
    config: Option<PathBuf>,
    db: Option<PathBuf>,
    api: Option<String>,
    token_env: Option<String>,
    branch: Option<String>,
    json: bool,
    rest: Vec<String>,
}

const KNOWN_COMMANDS: &[&str] = &[
    "defs", "def", "ls", "get", "search", "links", "new", "set", "rm", "check", "diff", "migrate",
    "blob", "export", "import", "mcp", "sync", "log", "branch",
];

const VALUE_FLAGS: &[&str] = &[
    "--ns",
    "--where",
    "--type",
    "--links-to",
    "--backlinks",
    "--linked-from",
    "--depth",
    "--set",
    "--unset",
    "--section",
    "--append",
    "--body",
    "--body-file",
    "--base",
    "--def",
    "--from",
    "--to",
    "--from-token-env",
    "--to-token-env",
    "--mime",
    "--out",
];

fn usage(program: &str) -> String {
    format!(
        "\
Usage: {program} [--config <path> | --db <path> | --api <url>] [--token-env <VAR>] [--branch <name>] [--json] <command> [args...]

Commands:
  defs [--ns <ns>]
      List registered artifact definitions and versions
  def <type>[@<ver>] [--example | --json-schema]
      Inspect a definition, render a valid example, or emit JSON Schema (Draft 2020-12)
  ls [<type>] [--where k=v]... [--behind] [--ns <ns>]
      List artifacts across all configured mounts
  get <ref> [<field-path>] [--as-latest]
      Read an artifact (or a single field / section:<Name>) by id, key, or suffix
  search [<text>] [--type <t>] [--where k=v]... [--links-to <ref> | --backlinks <ref>] [--linked-from <ref>] [--ns <ns>] [--as-latest]
      Search artifacts across fields, Markdown body, and cross-artifact links
  links <ref> [--in | --out | --both] [--depth N]
      Traverse incoming and/or outgoing links around an artifact
  new <type> [<path>] [--set k=v]... [k=v]... [--body <text> | --body-file <file>]
      Create a new artifact against the latest definition version
  set <ref> [k=v]... [--set k=v]... [--unset <field>]... [--section <name>=<text>]...
      [--append <name>=<text>]... [--body <text> | --body-file <file>] [--base <rev>] [--dry-run]
      Update fields or Markdown sections with optional CAS guard and dry-run preview
  rm <ref> [--force]
      Remove an artifact (blocked when incoming FKs exist unless --force)
  check [--strict-versions] [--fix-labels]
      Validate records, FKs, blobs, and version drift across the workspace
  diff (--def <type>@<v1>..<v2> | <ref1> <ref2> | <ref> --from <rev|file|head> --to <rev|file|head>)
      Show semantic field/section diffs between definitions, records, or revisions
  migrate [<type>|<ref>] [--dry-run] [--plan]
      Run deterministic version upcasts and report semantic migrations requiring review
  blob <put <file|-> [--mime <m>] | get <digest> [--out <file>] | ls | gc [--dry-run]>
      Manage content-addressed SHA-256 blobs
  export [--ns <ns>] [--out <file>]
      Export definitions and records as a portable JSON bundle
  import <file|-> [--dry-run]
      Import definitions and records from a JSON bundle
  mcp
      Run the built-in stdio JSON-RPC 2.0 MCP server for coding agents
  sync --from <spec> --to <spec> [--ns <ns>] [--from-token-env <VAR>] [--to-token-env <VAR>] [--dry-run] [--delete]
      Synchronize definitions, records, and blobs between FS configs, SQLite, and HTTP API stores
  log <ref>
      Show revision history for an artifact on revision-tracked mounts
  branch [ls | create <name> [--from <base>] | diff <name> | merge <name>]
      Manage isolated working branches on branchable (SQLite / API) mounts

Global options:
  --config <path>   Path to artifacts.yml (default: auto-discover walking up from cwd)
  --db <path>       Open a standalone SQLite artifact store directly
  --api <url>       Connect directly to a remote HTTP v1 Artifacts API endpoint
  --token-env <VAR> Environment variable holding the Bearer token for --api (default: ARTIFACTS_TOKEN)
  --branch <name>   Operate on a specific branch (SQLite / API backends; default: main)
  --json            Emit deterministic JSON output
  -h, --help        Show this help
  -V, --version     Show version
"
    )
}

fn dispatch(program: &str, args: &[String], cwd: &Path) -> Result<u8, CliError> {
    let g = extract_globals(args)?;
    let Some(cmd) = g.rest.first().map(String::as_str) else {
        write_stdout(&usage(program))?;
        return Ok(0);
    };
    let tail = &g.rest[1..];
    match cmd {
        "-h" | "--help" | "help" => {
            write_stdout(&usage(program))?;
            Ok(0)
        }
        "-V" | "--version" | "version" => {
            writeln_stdout(&format!("{} {}", program, env!("CARGO_PKG_VERSION")))?;
            Ok(0)
        }
        other if !KNOWN_COMMANDS.contains(&other) => Err(CliError::Usage(format!(
            "unknown command '{other}' (run `{program} --help`)"
        ))),
        _ => {
            if requests_help(cmd, tail) {
                write_stdout(&usage(program))?;
                return Ok(0);
            }
            if cmd == "sync" {
                if g.config.is_some()
                    || g.db.is_some()
                    || g.api.is_some()
                    || g.token_env.is_some()
                    || g.branch.is_some()
                {
                    return Err(CliError::Usage(
                        "sync uses --from and --to (plus optional --from-token-env / --to-token-env) instead of --config, --db, --api, or --branch".into(),
                    ));
                }
                return cmd_sync(tail, cwd, g.json);
            }
            let store = open_workspace_store(&g, cwd)?;
            let engine = ArtifactEngine::new(store);
            match cmd {
                "defs" => cmd_defs(&engine, tail, g.json),
                "def" => cmd_def(&engine, tail, g.json),
                "ls" => cmd_ls(&engine, tail, g.json),
                "get" => cmd_get(&engine, tail, g.json),
                "search" => cmd_search(&engine, tail, g.json),
                "links" => cmd_links(&engine, tail, g.json),
                "new" => cmd_new(&engine, tail, cwd, g.json),
                "set" => cmd_set(&engine, tail, cwd, g.json),
                "rm" => cmd_rm(&engine, tail, g.json),
                "check" => cmd_check(&engine, tail, g.json),
                "diff" => cmd_diff(&engine, tail, cwd, g.json),
                "migrate" => cmd_migrate(&engine, tail, g.json),
                "blob" => cmd_blob(&engine, tail, cwd, g.json),
                "export" => cmd_export(&engine, tail, cwd, g.json),
                "import" => cmd_import(&engine, tail, cwd, g.json),
                "mcp" => cmd_mcp(&engine, tail),
                "log" => cmd_log(&engine, tail, g.json),
                "branch" => {
                    cmd_branch(&engine, tail, g.branch.as_deref().unwrap_or("main"), g.json)
                }
                _ => unreachable!("checked against KNOWN_COMMANDS"),
            }
        }
    }
}

fn open_workspace_store(g: &GlobalOpts, cwd: &Path) -> Result<WorkspaceStore, CliError> {
    let backend_count = usize::from(g.config.is_some())
        + usize::from(g.db.is_some())
        + usize::from(g.api.is_some());
    if backend_count > 1 {
        return Err(CliError::Usage(
            "--config, --db, and --api are mutually exclusive".into(),
        ));
    }
    if g.token_env.is_some() && g.api.is_none() {
        return Err(CliError::Usage("--token-env requires --api <url>".into()));
    }
    let store = if let Some(api_url) = &g.api {
        open_http_spec(api_url, g.token_env.as_deref())?
    } else if let Some(db_path) = &g.db {
        #[cfg(feature = "sqlite")]
        {
            let full = resolve_path_buf(db_path, cwd);
            WorkspaceStore::from_sqlite(&full)?
        }
        #[cfg(not(feature = "sqlite"))]
        {
            let _ = db_path;
            return Err(CliError::Runtime(
                "--db requires the 'sqlite' feature to be enabled".into(),
            ));
        }
    } else {
        let cfg_path = resolve_config_path(g.config.as_deref(), cwd)?;
        WorkspaceStore::from_config_file(&cfg_path)?
    };
    if let Some(branch) = &g.branch {
        Ok(store.with_branch(branch)?)
    } else {
        Ok(store)
    }
}

fn is_value_flag_for_cmd(cmd: Option<&str>, flag: &str) -> bool {
    if cmd == Some("links") && flag == "--out" {
        return false;
    }
    VALUE_FLAGS.contains(&flag)
}

fn requests_help(cmd: &str, args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let cur = args[i].as_str();
        if cur == "--" {
            return false;
        }
        if cur == "-h" || cur == "--help" {
            return true;
        }
        if is_value_flag_for_cmd(Some(cmd), cur) {
            i += 2;
        } else {
            i += 1;
        }
    }
    false
}

fn extract_globals(args: &[String]) -> Result<GlobalOpts, CliError> {
    let mut config = None;
    let mut db = None;
    let mut api = None;
    let mut token_env = None;
    let mut branch = None;
    let mut json = false;
    let mut rest = Vec::with_capacity(args.len());
    let mut seen_cmd: Option<String> = None;
    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if end_of_opts {
            rest.push(args[i].clone());
            i += 1;
            continue;
        }
        let cur = args[i].as_str();
        if cur == "--" {
            end_of_opts = true;
            rest.push(args[i].clone());
            i += 1;
            continue;
        }
        if is_value_flag_for_cmd(seen_cmd.as_deref(), cur) {
            rest.push(args[i].clone());
            if let Some(val) = args.get(i + 1) {
                rest.push(val.clone());
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        match cur {
            "--json" => {
                json = true;
                i += 1;
            }
            "--config" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| CliError::Usage("--config requires a path".into()))?;
                if val.is_empty() {
                    return Err(CliError::Usage("--config requires a path".into()));
                }
                config = Some(PathBuf::from(val));
                i += 2;
            }
            other if other.starts_with("--config=") => {
                let val = &other["--config=".len()..];
                if val.is_empty() {
                    return Err(CliError::Usage("--config requires a path".into()));
                }
                config = Some(PathBuf::from(val));
                i += 1;
            }
            "--db" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| CliError::Usage("--db requires a path".into()))?;
                if val.is_empty() {
                    return Err(CliError::Usage("--db requires a path".into()));
                }
                db = Some(PathBuf::from(val));
                i += 2;
            }
            other if other.starts_with("--db=") => {
                let val = &other["--db=".len()..];
                if val.is_empty() {
                    return Err(CliError::Usage("--db requires a path".into()));
                }
                db = Some(PathBuf::from(val));
                i += 1;
            }
            "--api" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| CliError::Usage("--api requires a URL".into()))?;
                if val.trim().is_empty() {
                    return Err(CliError::Usage("--api requires a URL".into()));
                }
                api = Some(val.clone());
                i += 2;
            }
            other if other.starts_with("--api=") => {
                let val = &other["--api=".len()..];
                if val.trim().is_empty() {
                    return Err(CliError::Usage("--api requires a URL".into()));
                }
                api = Some(val.to_string());
                i += 1;
            }
            "--token-env" => {
                let val = args.get(i + 1).ok_or_else(|| {
                    CliError::Usage("--token-env requires an environment variable name".into())
                })?;
                if val.trim().is_empty() {
                    return Err(CliError::Usage(
                        "--token-env requires an environment variable name".into(),
                    ));
                }
                token_env = Some(val.clone());
                i += 2;
            }
            other if other.starts_with("--token-env=") => {
                let val = &other["--token-env=".len()..];
                if val.trim().is_empty() {
                    return Err(CliError::Usage(
                        "--token-env requires an environment variable name".into(),
                    ));
                }
                token_env = Some(val.to_string());
                i += 1;
            }
            "--branch" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| CliError::Usage("--branch requires a branch name".into()))?;
                if val.trim().is_empty() {
                    return Err(CliError::Usage("--branch requires a branch name".into()));
                }
                branch = Some(val.clone());
                i += 2;
            }
            other if other.starts_with("--branch=") => {
                let val = &other["--branch=".len()..];
                if val.trim().is_empty() {
                    return Err(CliError::Usage("--branch requires a branch name".into()));
                }
                branch = Some(val.to_string());
                i += 1;
            }
            _ => {
                if seen_cmd.is_none() && !cur.starts_with('-') {
                    seen_cmd = Some(cur.to_string());
                }
                rest.push(args[i].clone());
                i += 1;
            }
        }
    }
    Ok(GlobalOpts {
        config,
        db,
        api,
        token_env,
        branch,
        json,
        rest,
    })
}

fn resolve_config_path(explicit: Option<&Path>, cwd: &Path) -> Result<PathBuf, CliError> {
    if let Some(p) = explicit {
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        };
        if !full.is_file() {
            return Err(CliError::Runtime(format!(
                "config file '{}' not found",
                full.display()
            )));
        }
        return Ok(full);
    }
    if let Ok(env_cfg) = std::env::var("ARTIFACTS_CONFIG")
        && !env_cfg.trim().is_empty()
    {
        let p = resolve_user_path(env_cfg.trim(), cwd);
        if !p.is_file() {
            return Err(CliError::Runtime(format!(
                "config file '{}' (from ARTIFACTS_CONFIG) not found",
                p.display()
            )));
        }
        return Ok(p);
    }
    let mut cur = Some(cwd);
    while let Some(dir) = cur {
        let candidate = dir.join("artifacts.yml");
        if candidate.is_file() {
            return Ok(candidate);
        }
        let dot_candidate = dir.join(".artifacts/artifacts.yml");
        if dot_candidate.is_file() {
            return Ok(dot_candidate);
        }
        cur = dir.parent();
    }
    Err(CliError::Runtime(format!(
        "no artifacts.yml found from '{}' upward (pass --config <path>)",
        cwd.display()
    )))
}

fn write_stdout_bytes(bytes: &[u8]) -> Result<(), CliError> {
    let mut stdout = io::stdout().lock();
    match stdout.write_all(bytes).and_then(|()| stdout.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Err(CliError::BrokenPipe),
        Err(e) => Err(CliError::Runtime(e.to_string())),
    }
}

fn write_stdout(s: &str) -> Result<(), CliError> {
    write_stdout_bytes(s.as_bytes())
}

fn writeln_stdout(s: &str) -> Result<(), CliError> {
    let mut buf = String::with_capacity(s.len() + 1);
    buf.push_str(s);
    buf.push('\n');
    write_stdout_bytes(buf.as_bytes())
}

fn print_json(val: &Value) -> Result<(), CliError> {
    let s = serde_json::to_string_pretty(val).map_err(|e| CliError::Runtime(e.to_string()))?;
    writeln_stdout(&s)
}

fn resolve_def_arg<'a>(
    reg: &'a DefinitionRegistry,
    spec: &str,
) -> Result<&'a ArtifactDefinition, CliError> {
    let (type_part, ver_opt) = match spec.split_once('@') {
        Some((t, v)) => {
            let ver: u32 = v
                .parse()
                .map_err(|_| CliError::Usage(format!("invalid version '@{v}' in '{spec}'")))?;
            (t, Some(ver))
        }
        None => (spec, None),
    };
    let (ns_opt, name) = match type_part.split_once('/') {
        Some((ns, n)) => (Some(ns), n),
        None => (None, type_part),
    };
    let mut matches: Vec<&ArtifactDefinition> = reg
        .all()
        .filter(|d| {
            d.name == name
                && ns_opt.is_none_or(|ns| d.namespace == ns)
                && ver_opt.is_none_or(|v| d.version == v)
        })
        .collect();
    if matches.is_empty() {
        return Err(CliError::Runtime(format!("unknown definition '{spec}'")));
    }
    // Check if multiple namespaces match when namespace was omitted
    let distinct_ns: BTreeSet<&str> = matches.iter().map(|d| d.namespace.as_str()).collect();
    if distinct_ns.len() > 1 {
        return Err(CliError::Runtime(format!(
            "ambiguous definition '{spec}' across namespaces {}; specify <ns>/<name>",
            distinct_ns.into_iter().collect::<Vec<_>>().join(", ")
        )));
    }
    matches.sort_by_key(|d| d.version);
    Ok(*matches.last().unwrap())
}

fn cmd_defs(
    engine: &ArtifactEngine<WorkspaceStore>,
    args: &[String],
    as_json: bool,
) -> Result<u8, CliError> {
    let mut ns_filter: Option<String> = None;
    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts && let Some(val) = take_opt_val(args, &mut i, "--ns")? {
            ns_filter = Some(val);
            continue;
        }
        return Err(CliError::Usage(format!(
            "unexpected argument '{}'",
            args[i]
        )));
    }

    let defs = engine.store.list_defs()?;
    let mut grouped: BTreeMap<(String, String), Vec<&ArtifactDefinition>> = BTreeMap::new();
    for d in &defs {
        if ns_filter.as_deref().is_some_and(|ns| d.namespace != ns) {
            continue;
        }
        grouped
            .entry((d.namespace.clone(), d.name.clone()))
            .or_default()
            .push(d);
    }
    for list in grouped.values_mut() {
        list.sort_by_key(|d| d.version);
    }

    if as_json {
        let arr: Vec<Value> = grouped
            .iter()
            .map(|((ns, name), list)| {
                let latest = list.last().unwrap();
                let versions: Vec<u32> = list.iter().map(|d| d.version).collect();
                json!({
                    "namespace": ns,
                    "name": name,
                    "latest": latest.version,
                    "versions": versions,
                    "id_prefix": latest.id_prefix,
                    "path": latest.path,
                })
            })
            .collect();
        print_json(&Value::Array(arr))?;
        return Ok(0);
    }

    if grouped.is_empty() {
        writeln_stdout("No definitions found.")?;
        return Ok(0);
    }
    let mut out = String::new();
    for ((ns, name), list) in grouped {
        let latest = list.last().unwrap();
        let vers: Vec<String> = list.iter().map(|d| format!("v{}", d.version)).collect();
        out.push_str(&format!(
            "{ns}/{name}  latest=v{}  prefix={}  versions=[{}]  path={}\n",
            latest.version,
            latest.id_prefix,
            vers.join(", "),
            latest.path
        ));
    }
    write_stdout(&out)?;
    Ok(0)
}

fn cmd_def(
    engine: &ArtifactEngine<WorkspaceStore>,
    args: &[String],
    as_json: bool,
) -> Result<u8, CliError> {
    let mut spec: Option<String> = None;
    let mut example = false;
    let mut json_schema = false;
    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts {
            match args[i].as_str() {
                "--example" => {
                    example = true;
                    i += 1;
                    continue;
                }
                "--json-schema" => {
                    json_schema = true;
                    i += 1;
                    continue;
                }
                other if other.starts_with('-') => {
                    return Err(CliError::Usage(format!("unknown flag '{other}'")));
                }
                _ => {}
            }
        }
        if spec.is_some() {
            return Err(CliError::Usage(format!(
                "unexpected argument '{}'",
                args[i]
            )));
        }
        spec = Some(args[i].clone());
        i += 1;
    }
    if example && json_schema {
        return Err(CliError::Usage(
            "--example and --json-schema cannot be used together".into(),
        ));
    }
    let spec = spec.ok_or_else(|| CliError::Usage("def requires <type>[@<ver>]".into()))?;
    let reg = engine.load_registry()?;
    let def = resolve_def_arg(&reg, &spec)?;

    if json_schema {
        print_json(&def.to_json_schema())?;
        return Ok(0);
    }
    if example {
        let rendered = render_example(def);
        if as_json {
            print_json(&json!({ "shape": def.shape_ref().to_string(), "example": rendered }))?;
        } else {
            write_stdout(&rendered)?;
        }
        return Ok(0);
    }
    if as_json {
        let val = serde_json::to_value(def).map_err(|e| CliError::Runtime(e.to_string()))?;
        print_json(&val)?;
        return Ok(0);
    }

    let mut out = String::new();
    out.push_str(&format!(
        "{}  (prefix: {}, path: {})\n",
        def.shape_ref(),
        def.id_prefix,
        def.path
    ));
    if let Some(desc) = def.guidance.as_ref().and_then(|g| g.description.as_ref()) {
        out.push_str(&format!("  {desc}\n"));
    }
    if !def.fields.is_empty() {
        out.push_str("Fields:\n");
        for (fname, fspec) in &def.fields {
            let req = if fspec.required { " required" } else { "" };
            let vals = if !fspec.values.is_empty() {
                format!(" [{}]", fspec.values.join("|"))
            } else {
                String::new()
            };
            let def_str = fspec
                .default
                .as_ref()
                .map(|v| format!(" default={v}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "  {fname}: {}{vals}{req}{def_str}\n",
                fspec.field_type
            ));
        }
    }
    if let Some(body) = &def.body
        && !body.sections.is_empty()
    {
        out.push_str("Body sections:\n");
        for s in &body.sections {
            let req = if s.required { " required" } else { "" };
            out.push_str(&format!("  ## {} (mode={:?}{req})\n", s.name, s.mode));
        }
    }
    if let Some(mig) = &def.migration {
        out.push_str(&format!(
            "Migration from v{}: {} upcast op(s){}\n",
            mig.from,
            mig.upcast.len(),
            mig.notes
                .as_deref()
                .map(|n| format!(" — {n}"))
                .unwrap_or_default()
        ));
    }
    write_stdout(&out)?;
    Ok(0)
}

fn render_example(def: &ArtifactDefinition) -> String {
    if let Some(ex) = def.guidance.as_ref().and_then(|g| g.example.as_ref()) {
        let mut s = ex.clone();
        if !s.ends_with('\n') {
            s.push('\n');
        }
        return s;
    }
    let mut map = Map::new();
    map.insert("shape".into(), Value::String(def.shape_ref().to_string()));
    map.insert(
        "id".into(),
        Value::String(format!("{}-ex01", def.id_prefix)),
    );
    for (fname, fspec) in &def.fields {
        let sample = if let Some(d) = &fspec.default {
            d.clone()
        } else if let Ok(ft) = fspec.parsed_type() {
            sample_value_for_type(fname, &ft)
        } else {
            Value::String(format!("example-{fname}"))
        };
        map.insert(fname.clone(), sample);
    }
    let yaml = yaml_serde::to_string(&Value::Object(map)).unwrap_or_default();
    if let Some(body) = &def.body {
        let mut out = format!("---\n{yaml}---\n");
        for sec in &body.sections {
            out.push_str(&format!("\n## {}\n...\n", sec.name));
        }
        out
    } else {
        yaml
    }
}

fn sample_value_for_type(field_name: &str, ft: &ParsedFieldType) -> Value {
    match ft {
        ParsedFieldType::String => Value::String(format!("Example {field_name}")),
        ParsedFieldType::Bool => Value::Bool(false),
        ParsedFieldType::Int => json!(1),
        ParsedFieldType::Float => json!(0.5),
        ParsedFieldType::Date => Value::String("2026-06-01".into()),
        ParsedFieldType::Enum(vals) => {
            Value::String(vals.first().cloned().unwrap_or_else(|| "value".into()))
        }
        ParsedFieldType::Ref(prefixes) => Value::String(format!(
            "{}-ab12",
            prefixes.first().map(String::as_str).unwrap_or("art")
        )),
        ParsedFieldType::Blob(_) => Value::String(format!("sha256:{}", "0".repeat(64))),
        ParsedFieldType::List(inner) => {
            Value::Array(vec![sample_value_for_type(field_name, inner)])
        }
        ParsedFieldType::Object => json!({}),
        ParsedFieldType::Any => Value::String("value".into()),
    }
}

fn set_namespace(slot: &mut Option<String>, next: &str) -> Result<(), CliError> {
    if let Some(prev) = slot.as_deref()
        && prev != next
    {
        return Err(CliError::Usage(format!(
            "conflicting namespaces '{prev}' and '{next}'"
        )));
    }
    *slot = Some(next.to_string());
    Ok(())
}

fn cmd_ls(
    engine: &ArtifactEngine<WorkspaceStore>,
    args: &[String],
    as_json: bool,
) -> Result<u8, CliError> {
    let mut type_filter: Option<String> = None;
    let mut ns_filter: Option<String> = None;
    let mut where_eq: Vec<(String, String)> = Vec::new();
    let mut only_behind = false;

    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts {
            if let Some(raw) = take_opt_val(args, &mut i, "--where")? {
                where_eq.push(split_kv(&raw)?);
                continue;
            }
            if let Some(ns) = take_opt_val(args, &mut i, "--ns")? {
                set_namespace(&mut ns_filter, &ns)?;
                continue;
            }
            if args[i] == "--behind" {
                only_behind = true;
                i += 1;
                continue;
            }
            if args[i].starts_with('-') {
                return Err(CliError::Usage(format!("unknown flag '{}'", args[i])));
            }
        }
        let other = args[i].as_str();
        if type_filter.is_some() {
            return Err(CliError::Usage(format!("unexpected argument '{other}'")));
        }
        if let Some((ns, ty)) = other.split_once('/') {
            set_namespace(&mut ns_filter, ns)?;
            type_filter = Some(ty.to_string());
        } else {
            type_filter = Some(other.to_string());
        }
        i += 1;
    }

    let hits = engine.store.search_native(&Query {
        namespace: ns_filter,
        artifact_type: type_filter,
        where_eq,
        behind_only: only_behind,
        ..Default::default()
    })?;

    if as_json {
        let val = serde_json::to_value(&hits).map_err(|e| CliError::Runtime(e.to_string()))?;
        print_json(&val)?;
        return Ok(0);
    }

    if hits.is_empty() {
        writeln_stdout("No artifacts found.")?;
        return Ok(0);
    }
    let mut out = String::new();
    for hit in hits {
        let title = hit.title.as_deref().unwrap_or("");
        let behind_tag = if hit.behind { "  [behind]" } else { "" };
        out.push_str(&format!(
            "{:<10} {:<28} {:<36} {}{behind_tag}\n",
            hit.id, hit.shape, hit.key, title
        ));
    }
    write_stdout(&out)?;
    Ok(0)
}

fn cmd_get(
    engine: &ArtifactEngine<WorkspaceStore>,
    args: &[String],
    as_json: bool,
) -> Result<u8, CliError> {
    let mut reference: Option<String> = None;
    let mut field_path: Option<String> = None;
    let mut as_latest = false;
    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts {
            if args[i] == "--as-latest" {
                as_latest = true;
                i += 1;
                continue;
            }
            if args[i].starts_with('-') {
                return Err(CliError::Usage(format!("unknown flag '{}'", args[i])));
            }
        }
        let other = args[i].as_str();
        if reference.is_none() {
            reference = Some(other.to_string());
        } else if field_path.is_none() {
            field_path = Some(other.to_string());
        } else {
            return Err(CliError::Usage(format!("unexpected argument '{other}'")));
        }
        i += 1;
    }
    let reference = reference.ok_or_else(|| CliError::Usage("get requires <ref>".into()))?;
    let mut rec = engine.resolve(&reference)?;
    let mut projected_from: Option<String> = None;
    let mut migration_kind: Option<MigrationKind> = None;
    let mut migration_notes: Vec<String> = Vec::new();

    if as_latest {
        let reg = engine.load_registry()?;
        let orig_shape = rec.shape.to_string();
        let proj = project_to_latest(&reg, &rec).map_err(CliError::Runtime)?;
        if proj.plan.kind != MigrationKind::UpToDate {
            projected_from = Some(orig_shape);
            migration_kind = Some(proj.plan.kind);
            migration_notes = proj.plan.notes;
            rec = proj.record;
        }
    }

    if let Some(fp) = field_path {
        if migration_kind == Some(MigrationKind::Semantic) {
            let _ = writeln!(
                io::stderr(),
                "warning: '{}' projected from {} to {} requires semantic migration: {}",
                rec.id,
                projected_from.as_deref().unwrap_or(""),
                rec.shape,
                migration_notes.join(" | ")
            );
        }
        let val = extract_field_path(&rec, &fp).ok_or_else(|| {
            if migration_kind == Some(MigrationKind::Semantic) {
                CliError::Runtime(format!(
                    "field path '{fp}' not found on '{}' (semantic migration pending: {})",
                    rec.id,
                    migration_notes.join(" | ")
                ))
            } else {
                CliError::Runtime(format!("field path '{fp}' not found on '{}'", rec.id))
            }
        })?;
        if as_json {
            print_json(&val)?;
        } else {
            match val {
                Value::String(s) => writeln_stdout(&s)?,
                other => writeln_stdout(&other.to_string())?,
            }
        }
        return Ok(0);
    }

    if as_json {
        let mut val = serde_json::to_value(&rec).map_err(|e| CliError::Runtime(e.to_string()))?;
        if let Some(pf) = projected_from
            && let Some(obj) = val.as_object_mut()
        {
            obj.insert("projected_from".into(), Value::String(pf));
            if let Some(kind) = migration_kind {
                let kind_val =
                    serde_json::to_value(kind).map_err(|e| CliError::Runtime(e.to_string()))?;
                obj.insert("migration_kind".into(), kind_val);
            }
            if !migration_notes.is_empty() {
                obj.insert(
                    "migration_notes".into(),
                    Value::Array(migration_notes.into_iter().map(Value::String).collect()),
                );
            }
        }
        print_json(&val)?;
        return Ok(0);
    }

    let mut out = String::new();
    out.push_str(&format!("key: {}\n", rec.key));
    out.push_str(&format!("id: {}\n", rec.id));
    if let Some(pf) = projected_from {
        let sem_suffix = if migration_kind == Some(MigrationKind::Semantic) {
            "; semantic migration pending"
        } else {
            ""
        };
        out.push_str(&format!(
            "shape: {} (projected from {pf}{sem_suffix})\n",
            rec.shape
        ));
    } else {
        out.push_str(&format!("shape: {}\n", rec.shape));
    }
    if !migration_notes.is_empty() {
        out.push_str("migration_notes:\n");
        for note in &migration_notes {
            out.push_str(&format!("  - {note}\n"));
        }
    }
    if let Some(rev) = &rec.rev {
        out.push_str(&format!("rev: {rev}\n"));
    }
    for (k, v) in &rec.fields {
        out.push_str(&format!("{k}: {v}\n"));
    }
    if let Some(body) = &rec.body {
        out.push_str(&format!("\n{body}\n"));
    }
    write_stdout(&out)?;
    Ok(0)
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

fn resolve_search_link_ref(all_records: &[ArtifactRecord], raw: &str) -> Result<String, CliError> {
    if raw.trim().is_empty() {
        return Err(CliError::Usage(
            "link filter reference cannot be empty".into(),
        ));
    }
    match resolve_ref(all_records, raw) {
        Ok(rec) => Ok(rec.id.to_string()),
        Err(msg) if msg.starts_with("ambiguous") => Err(CliError::Runtime(msg)),
        Err(_) => Ok(raw.to_string()),
    }
}

fn cmd_search(
    engine: &ArtifactEngine<WorkspaceStore>,
    args: &[String],
    as_json: bool,
) -> Result<u8, CliError> {
    let mut query = Query::default();
    let mut links_to_raw: Option<String> = None;
    let mut linked_from_raw: Option<String> = None;
    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts {
            if let Some(raw) = take_opt_val(args, &mut i, "--type")? {
                if let Some((ns, ty)) = raw.split_once('/') {
                    set_namespace(&mut query.namespace, ns)?;
                    query.artifact_type = Some(ty.to_string());
                } else {
                    query.artifact_type = Some(raw);
                }
                continue;
            }
            if let Some(ns) = take_opt_val(args, &mut i, "--ns")? {
                set_namespace(&mut query.namespace, &ns)?;
                continue;
            }
            if let Some(raw) = take_opt_val(args, &mut i, "--where")? {
                query.where_eq.push(split_kv(&raw)?);
                continue;
            }
            if let Some(raw) = take_opt_val(args, &mut i, "--links-to")? {
                if links_to_raw.is_some() {
                    return Err(CliError::Usage(
                        "--links-to / --backlinks may only be specified once".into(),
                    ));
                }
                links_to_raw = Some(raw);
                continue;
            }
            if let Some(raw) = take_opt_val(args, &mut i, "--backlinks")? {
                if links_to_raw.is_some() {
                    return Err(CliError::Usage(
                        "--links-to / --backlinks may only be specified once".into(),
                    ));
                }
                links_to_raw = Some(raw);
                continue;
            }
            if let Some(raw) = take_opt_val(args, &mut i, "--linked-from")? {
                linked_from_raw = Some(raw);
                continue;
            }
            if args[i] == "--as-latest" {
                query.as_latest = true;
                i += 1;
                continue;
            }
            if args[i].starts_with('-') {
                return Err(CliError::Usage(format!("unknown flag '{}'", args[i])));
            }
        }
        if query.text.is_some() {
            return Err(CliError::Usage(format!(
                "unexpected argument '{}'",
                args[i]
            )));
        }
        query.text = Some(args[i].clone());
        i += 1;
    }

    if links_to_raw.is_some() || linked_from_raw.is_some() {
        let all_records = engine.load_all()?;
        if let Some(r) = links_to_raw {
            query.links_to = Some(resolve_search_link_ref(&all_records, &r)?);
        }
        if let Some(r) = linked_from_raw {
            query.linked_from = Some(resolve_search_link_ref(&all_records, &r)?);
        }
    }

    let hits = engine.store.search_native(&query)?;
    if as_json {
        let val = serde_json::to_value(&hits).map_err(|e| CliError::Runtime(e.to_string()))?;
        print_json(&val)?;
        return Ok(0);
    }
    if hits.is_empty() {
        writeln_stdout("No matching artifacts.")?;
        return Ok(0);
    }
    let mut out = String::new();
    for hit in hits {
        let proj = if hit.effective_shape != hit.shape {
            format!("  [projected -> {}]", hit.effective_shape)
        } else {
            String::new()
        };
        out.push_str(&format!(
            "{:<10} {:<28} {:<36} {}{proj}\n",
            hit.id,
            hit.shape,
            hit.key,
            hit.title.as_deref().unwrap_or("")
        ));
    }
    write_stdout(&out)?;
    Ok(0)
}

fn cmd_links(
    engine: &ArtifactEngine<WorkspaceStore>,
    args: &[String],
    as_json: bool,
) -> Result<u8, CliError> {
    let mut reference: Option<String> = None;
    let mut saw_in = false;
    let mut saw_out = false;
    let mut saw_both = false;
    let mut depth: usize = 1;
    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts {
            if let Some(raw) = take_opt_val(args, &mut i, "--depth")? {
                depth = raw
                    .parse()
                    .map_err(|_| CliError::Usage(format!("invalid --depth '{raw}'")))?;
                continue;
            }
            match args[i].as_str() {
                "--in" => {
                    saw_in = true;
                    i += 1;
                    continue;
                }
                "--out" => {
                    saw_out = true;
                    i += 1;
                    continue;
                }
                "--both" => {
                    saw_both = true;
                    i += 1;
                    continue;
                }
                other if other.starts_with('-') => {
                    return Err(CliError::Usage(format!("unknown flag '{other}'")));
                }
                _ => {}
            }
        }
        if reference.is_some() {
            return Err(CliError::Usage(format!(
                "unexpected argument '{}'",
                args[i]
            )));
        }
        reference = Some(args[i].clone());
        i += 1;
    }
    let dir = if saw_both || (saw_in == saw_out) {
        LinkDirection::Both
    } else if saw_in {
        LinkDirection::In
    } else {
        LinkDirection::Out
    };
    let reference = reference.ok_or_else(|| CliError::Usage("links requires <ref>".into()))?;
    let target = engine.resolve(&reference)?;
    let graph = engine.store.links_native(target.id.as_str(), dir, depth)?;
    if as_json {
        let val = serde_json::to_value(&graph).map_err(|e| CliError::Runtime(e.to_string()))?;
        print_json(&val)?;
        return Ok(0);
    }
    let mut out = format!("root: {}\n", graph.root_id);
    if graph.edges.is_empty() {
        out.push_str("  (no links)\n");
    } else {
        for e in graph.edges {
            out.push_str(&format!(
                "  {} -> {}  ({})\n",
                e.from_id, e.to_id, e.location
            ));
        }
    }
    write_stdout(&out)?;
    Ok(0)
}

fn cmd_new(
    engine: &ArtifactEngine<WorkspaceStore>,
    args: &[String],
    cwd: &Path,
    as_json: bool,
) -> Result<u8, CliError> {
    let mut type_arg: Option<String> = None;
    let mut path_arg: Option<String> = None;
    let mut raw_fields: Vec<(String, String)> = Vec::new();
    let mut body: Option<String> = None;

    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts {
            if let Some(kv) = take_opt_val(args, &mut i, "--set")? {
                raw_fields.push(split_kv(&kv)?);
                continue;
            }
            if let Some(text) = take_opt_val(args, &mut i, "--body")? {
                body = Some(text);
                continue;
            }
            if let Some(p) = take_opt_val(args, &mut i, "--body-file")? {
                body = Some(read_text_input(&p, cwd)?);
                continue;
            }
            if args[i].starts_with('-') {
                return Err(CliError::Usage(format!("unknown flag '{}'", args[i])));
            }
        }
        let other = args[i].as_str();
        if type_arg.is_none() {
            type_arg = Some(other.to_string());
        } else if other.contains('=') {
            raw_fields.push(split_kv(other)?);
        } else if path_arg.is_none() {
            path_arg = Some(other.to_string());
        } else {
            return Err(CliError::Usage(format!("unexpected argument '{other}'")));
        }
        i += 1;
    }

    let type_arg = type_arg.ok_or_else(|| CliError::Usage("new requires <type>".into()))?;
    let reg = engine.load_registry()?;
    let def = resolve_def_arg(&reg, &type_arg)?;
    if let Some(latest) = reg.latest(&def.namespace, &def.name)
        && def.version != latest.version
    {
        return Err(CliError::Usage(format!(
            "new always creates against the latest version ({}); cannot target {}",
            latest.shape_ref(),
            def.shape_ref()
        )));
    }

    let mut fields = Map::new();
    for (k, raw_v) in raw_fields {
        let parsed = parse_typed_value(&raw_v, def.fields.get(&k))?;
        fields.insert(k, parsed);
    }

    let created = engine.create(
        &def.namespace,
        &def.name,
        path_arg.as_deref(),
        fields,
        body,
        None,
    )?;

    if as_json {
        let val = serde_json::to_value(&created).map_err(|e| CliError::Runtime(e.to_string()))?;
        print_json(&val)?;
    } else {
        writeln_stdout(&format!(
            "Created {}  key={}  shape={}  rev={}",
            created.record.id,
            created.record.key,
            created.record.shape,
            created.rev.as_deref().unwrap_or("")
        ))?;
    }
    Ok(0)
}

fn cmd_set(
    engine: &ArtifactEngine<WorkspaceStore>,
    args: &[String],
    cwd: &Path,
    as_json: bool,
) -> Result<u8, CliError> {
    let mut reference: Option<String> = None;
    let mut raw_set: Vec<(String, String)> = Vec::new();
    let mut unset_fields: Vec<String> = Vec::new();
    let mut set_sections: Vec<(String, String)> = Vec::new();
    let mut append_sections: Vec<(String, String)> = Vec::new();
    let mut set_body: Option<String> = None;
    let mut base_rev: Option<String> = None;
    let mut dry_run = false;

    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts {
            if let Some(kv) = take_opt_val(args, &mut i, "--set")? {
                raw_set.push(split_kv(&kv)?);
                continue;
            }
            if let Some(field) = take_opt_val(args, &mut i, "--unset")? {
                unset_fields.push(field);
                continue;
            }
            if let Some(kv) = take_opt_val(args, &mut i, "--section")? {
                set_sections.push(split_kv(&kv)?);
                continue;
            }
            if let Some(kv) = take_opt_val(args, &mut i, "--append")? {
                append_sections.push(split_kv(&kv)?);
                continue;
            }
            if let Some(text) = take_opt_val(args, &mut i, "--body")? {
                set_body = Some(text);
                continue;
            }
            if let Some(p) = take_opt_val(args, &mut i, "--body-file")? {
                set_body = Some(read_text_input(&p, cwd)?);
                continue;
            }
            if let Some(rev) = take_opt_val(args, &mut i, "--base")? {
                base_rev = Some(rev);
                continue;
            }
            if args[i] == "--dry-run" {
                dry_run = true;
                i += 1;
                continue;
            }
            if args[i].starts_with('-') {
                return Err(CliError::Usage(format!("unknown flag '{}'", args[i])));
            }
        }
        let other = args[i].as_str();
        if reference.is_none() {
            reference = Some(other.to_string());
        } else if other.contains('=') {
            raw_set.push(split_kv(other)?);
        } else {
            return Err(CliError::Usage(format!("unexpected argument '{other}'")));
        }
        i += 1;
    }

    let reference = reference.ok_or_else(|| CliError::Usage("set requires <ref>".into()))?;
    let current = engine.resolve(&reference)?;
    let reg = engine.load_registry()?;
    let def = reg.resolve(&current.shape).ok();

    let mut patch = ArtifactPatch {
        unset_fields,
        set_sections,
        append_sections,
        set_body,
        ..Default::default()
    };
    for (k, raw_v) in raw_set {
        let spec = def.and_then(|d| d.fields.get(&k));
        patch.set_fields.insert(k, parse_typed_value(&raw_v, spec)?);
    }

    let updated = engine.update(&reference, &patch, base_rev.as_deref(), None, dry_run)?;
    if as_json {
        let val = serde_json::to_value(&updated).map_err(|e| CliError::Runtime(e.to_string()))?;
        print_json(&val)?;
    } else if dry_run {
        writeln_stdout(&format!(
            "Dry run OK for {}  key={}  (no files modified)",
            updated.record.id, updated.record.key
        ))?;
    } else {
        writeln_stdout(&format!(
            "Updated {}  key={}  rev={}",
            updated.record.id,
            updated.record.key,
            updated.rev.as_deref().unwrap_or("")
        ))?;
    }
    Ok(0)
}

fn cmd_rm(
    engine: &ArtifactEngine<WorkspaceStore>,
    args: &[String],
    as_json: bool,
) -> Result<u8, CliError> {
    let mut reference: Option<String> = None;
    let mut force = false;
    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts {
            if args[i] == "--force" {
                force = true;
                i += 1;
                continue;
            }
            if args[i].starts_with('-') {
                return Err(CliError::Usage(format!("unknown flag '{}'", args[i])));
            }
        }
        if reference.is_some() {
            return Err(CliError::Usage(format!(
                "unexpected argument '{}'",
                args[i]
            )));
        }
        reference = Some(args[i].clone());
        i += 1;
    }
    let reference = reference.ok_or_else(|| CliError::Usage("rm requires <ref>".into()))?;
    let removed_key = engine.remove(&reference, force)?;
    if as_json {
        print_json(&json!({ "removed": removed_key.as_str(), "force": force }))?;
    } else {
        writeln_stdout(&format!("Removed {removed_key}"))?;
    }
    Ok(0)
}

fn cmd_check(
    engine: &ArtifactEngine<WorkspaceStore>,
    args: &[String],
    as_json: bool,
) -> Result<u8, CliError> {
    let mut strict_versions = false;
    let mut fix_labels = false;
    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts {
            match args[i].as_str() {
                "--strict-versions" => {
                    strict_versions = true;
                    i += 1;
                    continue;
                }
                "--fix-labels" => {
                    fix_labels = true;
                    i += 1;
                    continue;
                }
                other => return Err(CliError::Usage(format!("unknown flag '{other}'"))),
            }
        }
        return Err(CliError::Usage(format!(
            "unexpected argument '{}'",
            args[i]
        )));
    }

    let fixed_labels = if fix_labels {
        engine.fix_labels(false)?
    } else {
        0
    };
    let report = engine.check()?;
    let passed = report.ok && (!strict_versions || report.behind.is_empty());

    if as_json {
        print_json(&json!({
            "ok": passed,
            "strict_versions": strict_versions,
            "fixed_labels": fixed_labels,
            "errors": report.errors,
            "warnings": report.warnings,
            "behind": report.behind,
        }))?;
        return Ok(if passed { 0 } else { 1 });
    }

    let mut out = String::new();
    if fixed_labels > 0 {
        out.push_str(&format!(
            "Refreshed {fixed_labels} stale wiki-link label(s).\n"
        ));
    }
    for err in &report.errors {
        out.push_str(&format!(
            "ERROR  {}  [{}]  {}\n",
            err.key, err.code, err.message
        ));
    }
    for warn in &report.warnings {
        out.push_str(&format!(
            "WARN   {}  [{}]  {}\n",
            warn.key, warn.code, warn.message
        ));
    }
    for b in &report.behind {
        out.push_str(&format!(
            "BEHIND {} ({})  {} -> v{} ({:?})\n",
            b.key, b.id, b.shape, b.latest_version, b.kind
        ));
    }
    out.push_str(&format!(
        "{} ({} error(s), {} warning(s), {} behind)\n",
        if passed { "OK" } else { "FAILED" },
        report.errors.len(),
        report.warnings.len(),
        report.behind.len()
    ));
    write_stdout(&out)?;
    Ok(if passed { 0 } else { 1 })
}

fn cmd_diff(
    engine: &ArtifactEngine<WorkspaceStore>,
    args: &[String],
    cwd: &Path,
    as_json: bool,
) -> Result<u8, CliError> {
    let mut def_range: Option<String> = None;
    let mut from_arg: Option<String> = None;
    let mut to_arg: Option<String> = None;
    let mut pos: Vec<String> = Vec::new();
    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts {
            if let Some(val) = take_opt_val(args, &mut i, "--def")? {
                def_range = Some(val);
                continue;
            }
            if let Some(val) = take_opt_val(args, &mut i, "--from")? {
                from_arg = Some(val);
                continue;
            }
            if let Some(val) = take_opt_val(args, &mut i, "--to")? {
                to_arg = Some(val);
                continue;
            }
            if args[i].starts_with('-') {
                return Err(CliError::Usage(format!("unknown flag '{}'", args[i])));
            }
        }
        pos.push(args[i].clone());
        i += 1;
    }

    if let Some(range) = def_range {
        if !pos.is_empty() || from_arg.is_some() || to_arg.is_some() {
            return Err(CliError::Usage(
                "diff --def cannot be combined with record refs or --from/--to".into(),
            ));
        }
        let (left_raw, right_raw) = range.split_once("..").ok_or_else(|| {
            CliError::Usage(
                "diff --def expects <type>@<v1>..<type>@<v2> or <type>@<v1>..<v2>".into(),
            )
        })?;
        let reg = engine.load_registry()?;
        let left = resolve_def_arg(&reg, left_raw)?;
        let right_spec = if right_raw.contains('@') {
            right_raw.to_string()
        } else {
            format!("{}/{}@{right_raw}", left.namespace, left.name)
        };
        let right = resolve_def_arg(&reg, &right_spec)?;
        let diff = diff_definitions(left, right);
        if as_json {
            let val = serde_json::to_value(&diff).map_err(|e| CliError::Runtime(e.to_string()))?;
            print_json(&val)?;
        } else {
            let mut out = format!("{} -> {}\n", diff.from, diff.to);
            let mut any = false;
            if !diff.added_fields.is_empty() {
                out.push_str(&format!("  + fields: {}\n", diff.added_fields.join(", ")));
                any = true;
            }
            if !diff.removed_fields.is_empty() {
                out.push_str(&format!("  - fields: {}\n", diff.removed_fields.join(", ")));
                any = true;
            }
            if !diff.changed_fields.is_empty() {
                out.push_str(&format!("  ~ fields: {}\n", diff.changed_fields.join(", ")));
                any = true;
            }
            if !diff.added_sections.is_empty() {
                out.push_str(&format!(
                    "  + sections: {}\n",
                    diff.added_sections.join(", ")
                ));
                any = true;
            }
            if !diff.removed_sections.is_empty() {
                out.push_str(&format!(
                    "  - sections: {}\n",
                    diff.removed_sections.join(", ")
                ));
                any = true;
            }
            if let Some(notes) = diff.migration_notes {
                out.push_str(&format!("  notes: {notes}\n"));
                any = true;
            }
            if !any {
                out.push_str("  (no differences)\n");
            }
            write_stdout(&out)?;
        }
        return Ok(0);
    }

    let (before, after) = match (from_arg.as_deref(), to_arg.as_deref()) {
        (Some(f), Some(t)) => {
            if pos.len() != 1 {
                return Err(CliError::Usage(
                    "diff --from/--to requires exactly one <ref>".into(),
                ));
            }
            let (key, head_opt) = match engine.resolve(&pos[0]) {
                Ok(rec) => (rec.key.clone(), Some(rec)),
                Err(StoreError::NotFound(msg)) if msg.starts_with("ambiguous") => {
                    return Err(CliError::Runtime(msg));
                }
                Err(orig) => match CanonicalKey::parse(&pos[0]) {
                    Ok(k) => (k, None),
                    Err(_) => return Err(orig.into()),
                },
            };
            let b = resolve_diff_endpoint(engine, &key, head_opt.as_ref(), f, cwd)?;
            let a = resolve_diff_endpoint(engine, &key, head_opt.as_ref(), t, cwd)?;
            (b, a)
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(CliError::Usage(
                "diff requires both --from and --to when comparing endpoints".into(),
            ));
        }
        (None, None) if pos.len() == 2 => (engine.resolve(&pos[0])?, engine.resolve(&pos[1])?),
        (None, None) => {
            return Err(CliError::Usage(
                "diff requires --def <t>@1..<t>@2, <ref1> <ref2>, or <ref> --from <rev|file|head> --to <rev|file|head>".into(),
            ));
        }
    };

    let diff = diff_records(&before, &after);
    if as_json {
        let val = serde_json::to_value(&diff).map_err(|e| CliError::Runtime(e.to_string()))?;
        print_json(&val)?;
        return Ok(0);
    }
    if diff.is_empty() {
        writeln_stdout("No semantic differences.")?;
        return Ok(0);
    }
    write_stdout(&format_record_diff(&diff, ""))?;
    Ok(0)
}

fn format_record_diff(diff: &RecordDiff, indent: &str) -> String {
    let mut out = String::new();
    if let Some((a, b)) = &diff.shape_change {
        out.push_str(&format!("{indent}shape: {a} -> {b}\n"));
    }
    for fc in &diff.fields {
        out.push_str(&format!(
            "{indent}field {}: {} -> {}\n",
            fc.field,
            fc.before
                .as_ref()
                .map(Value::to_string)
                .unwrap_or_else(|| "<unset>".into()),
            fc.after
                .as_ref()
                .map(Value::to_string)
                .unwrap_or_else(|| "<unset>".into())
        ));
    }
    if diff.preamble_change.is_some() {
        out.push_str(&format!("{indent}preamble: changed\n"));
    }
    for sc in &diff.sections {
        out.push_str(&format!("{indent}section ## {}: changed\n", sc.section));
    }
    out
}

fn resolve_diff_endpoint(
    engine: &ArtifactEngine<WorkspaceStore>,
    key: &CanonicalKey,
    head: Option<&ArtifactRecord>,
    spec: &str,
    cwd: &Path,
) -> Result<ArtifactRecord, CliError> {
    if spec.eq_ignore_ascii_case("head") {
        return head.cloned().ok_or_else(|| {
            CliError::Runtime(format!("artifact '{key}' has no active head revision"))
        });
    }
    if let Some(h) = head
        && h.rev.as_deref() == Some(spec)
    {
        return Ok(h.clone());
    }
    match engine.store.get_at(key, spec) {
        Ok(Some(rec)) => return Ok(rec),
        Ok(None) | Err(StoreError::Invalid(_)) => {}
        Err(e) => return Err(e.into()),
    }
    let path = resolve_user_path(spec, cwd);
    if path.is_file() {
        let codec = FileCodec::from_path(&path).unwrap_or(FileCodec::Yml);
        let raw = fs::read_to_string(&path).map_err(|e| CliError::Runtime(e.to_string()))?;
        let key_copy = CanonicalKey::parse(key.as_str()).map_err(CliError::Runtime)?;
        return decode_single(key_copy, &raw, codec, String::new()).map_err(CliError::Runtime);
    }
    match engine.resolve(spec) {
        Ok(rec) => Ok(rec),
        Err(StoreError::NotFound(msg)) if msg.starts_with("ambiguous") => {
            Err(CliError::Runtime(msg))
        }
        Err(_) => Err(CliError::Runtime(format!(
            "cannot resolve diff endpoint '{spec}' for '{key}' (pass 'head', a recorded revision, a record ref, or a local snapshot file)"
        ))),
    }
}

fn cmd_migrate(
    engine: &ArtifactEngine<WorkspaceStore>,
    args: &[String],
    as_json: bool,
) -> Result<u8, CliError> {
    let mut filter: Option<String> = None;
    let mut dry_run = false;
    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts {
            match args[i].as_str() {
                "--dry-run" | "--plan" => {
                    dry_run = true;
                    i += 1;
                    continue;
                }
                other if other.starts_with('-') => {
                    return Err(CliError::Usage(format!("unknown flag '{other}'")));
                }
                _ => {}
            }
        }
        if filter.is_some() {
            return Err(CliError::Usage(format!(
                "unexpected argument '{}'",
                args[i]
            )));
        }
        filter = Some(args[i].clone());
        i += 1;
    }

    let resolved_filter = if let Some(ref f) = filter {
        let reg = engine.load_registry()?;
        let is_known_type = reg
            .all()
            .any(|d| d.name == *f || format!("{}/{}", d.namespace, d.name) == *f);
        if is_known_type {
            Some(f.clone())
        } else {
            let rec = engine.resolve(f)?;
            Some(rec.id.to_string())
        }
    } else {
        None
    };

    let summary = engine.migrate(resolved_filter.as_deref(), dry_run)?;
    if as_json {
        let val = serde_json::to_value(&summary).map_err(|e| CliError::Runtime(e.to_string()))?;
        print_json(&val)?;
        return Ok(0);
    }

    let prefix = if dry_run { "Would migrate" } else { "Migrated" };
    if summary.migrated.is_empty() && summary.semantic_pending.is_empty() {
        writeln_stdout("All matching artifacts are up to date.")?;
        return Ok(0);
    }
    let mut out = String::new();
    for k in &summary.migrated {
        out.push_str(&format!("{prefix}: {k}\n"));
    }
    for s in &summary.semantic_pending {
        out.push_str(&format!(
            "Semantic review needed: {} ({}) v{} -> v{}\n",
            s.key, s.id, s.from, s.to
        ));
        for note in &s.notes {
            out.push_str(&format!("  - {note}\n"));
        }
    }
    write_stdout(&out)?;
    Ok(0)
}

fn cmd_blob(
    engine: &ArtifactEngine<WorkspaceStore>,
    args: &[String],
    cwd: &Path,
    as_json: bool,
) -> Result<u8, CliError> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(CliError::Usage(
            "blob requires subcommand: put | get | ls | gc".into(),
        ));
    };
    let tail = &args[1..];
    match sub {
        "put" => {
            let mut file: Option<String> = None;
            let mut mime: Option<String> = None;
            let mut i = 0;
            let mut end_of_opts = false;
            while i < tail.len() {
                if !end_of_opts && tail[i] == "--" {
                    end_of_opts = true;
                    i += 1;
                    continue;
                }
                if !end_of_opts {
                    if let Some(m) = take_opt_val(tail, &mut i, "--mime")? {
                        mime = Some(m);
                        continue;
                    }
                    if tail[i].starts_with('-') && tail[i] != "-" {
                        return Err(CliError::Usage(format!("unknown flag '{}'", tail[i])));
                    }
                }
                if file.is_some() {
                    return Err(CliError::Usage(format!(
                        "unexpected argument '{}'",
                        tail[i]
                    )));
                }
                file = Some(tail[i].clone());
                i += 1;
            }
            let file = file.ok_or_else(|| CliError::Usage("blob put requires <file|->".into()))?;
            let (bytes, inferred_mime) = if file == "-" {
                let mut buf = Vec::new();
                io::stdin()
                    .read_to_end(&mut buf)
                    .map_err(|e| CliError::Runtime(format!("failed to read stdin: {e}")))?;
                (buf, "application/octet-stream")
            } else {
                let p = resolve_user_path(&file, cwd);
                let buf = fs::read(&p).map_err(|e| {
                    CliError::Runtime(format!("failed to read '{}': {e}", p.display()))
                })?;
                (buf, guess_mime(&p))
            };
            let meta = engine
                .store
                .put_blob(&bytes, mime.as_deref().unwrap_or(inferred_mime))?;
            if as_json {
                let val =
                    serde_json::to_value(&meta).map_err(|e| CliError::Runtime(e.to_string()))?;
                print_json(&val)?;
            } else {
                writeln_stdout(&format!(
                    "{}  {}  ({} bytes)",
                    meta.digest, meta.mime, meta.size
                ))?;
            }
            Ok(0)
        }
        "get" => {
            let mut digest: Option<String> = None;
            let mut out_path: Option<String> = None;
            let mut i = 0;
            let mut end_of_opts = false;
            while i < tail.len() {
                if !end_of_opts && tail[i] == "--" {
                    end_of_opts = true;
                    i += 1;
                    continue;
                }
                if !end_of_opts {
                    if let Some(p) = take_opt_val(tail, &mut i, "--out")? {
                        out_path = Some(p);
                        continue;
                    }
                    if tail[i].starts_with('-') {
                        return Err(CliError::Usage(format!("unknown flag '{}'", tail[i])));
                    }
                }
                if digest.is_some() {
                    return Err(CliError::Usage(format!(
                        "unexpected argument '{}'",
                        tail[i]
                    )));
                }
                digest = Some(tail[i].clone());
                i += 1;
            }
            let digest =
                digest.ok_or_else(|| CliError::Usage("blob get requires <digest>".into()))?;
            let Some((meta, bytes)) = engine.store.get_blob(&digest)? else {
                return Err(CliError::Runtime(format!("blob '{digest}' not found")));
            };
            if let Some(out) = out_path {
                let p = resolve_user_path(&out, cwd);
                if let Some(parent) = p.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent).map_err(|e| CliError::Runtime(e.to_string()))?;
                }
                fs::write(&p, &bytes).map_err(|e| CliError::Runtime(e.to_string()))?;
                if as_json {
                    print_json(&json!({ "meta": meta, "out": p.display().to_string() }))?;
                } else {
                    writeln_stdout(&format!(
                        "Wrote {} ({} bytes) to {}",
                        meta.digest,
                        meta.size,
                        p.display()
                    ))?;
                }
            } else if as_json {
                let val =
                    serde_json::to_value(&meta).map_err(|e| CliError::Runtime(e.to_string()))?;
                print_json(&val)?;
            } else {
                write_stdout_bytes(&bytes)?;
            }
            Ok(0)
        }
        "ls" => {
            let mut i = 0;
            let mut end_of_opts = false;
            while i < tail.len() {
                if !end_of_opts && tail[i] == "--" {
                    end_of_opts = true;
                    i += 1;
                    continue;
                }
                return Err(CliError::Usage(format!(
                    "unexpected argument '{}'",
                    tail[i]
                )));
            }
            let blobs = engine.store.list_blobs()?;
            if as_json {
                let val =
                    serde_json::to_value(&blobs).map_err(|e| CliError::Runtime(e.to_string()))?;
                print_json(&val)?;
            } else if blobs.is_empty() {
                writeln_stdout("No blobs stored.")?;
            } else {
                let mut out = String::new();
                for b in blobs {
                    out.push_str(&format!("{}  {:<24}  {} bytes\n", b.digest, b.mime, b.size));
                }
                write_stdout(&out)?;
            }
            Ok(0)
        }
        "gc" => {
            let mut dry_run = false;
            let mut i = 0;
            let mut end_of_opts = false;
            while i < tail.len() {
                if !end_of_opts && tail[i] == "--" {
                    end_of_opts = true;
                    i += 1;
                    continue;
                }
                if !end_of_opts && tail[i] == "--dry-run" {
                    dry_run = true;
                    i += 1;
                    continue;
                }
                return Err(CliError::Usage(format!(
                    "{} '{}'",
                    if !end_of_opts && tail[i].starts_with('-') {
                        "unknown flag"
                    } else {
                        "unexpected argument"
                    },
                    tail[i]
                )));
            }
            let referenced = engine.referenced_blobs()?;
            let removed = if dry_run {
                engine
                    .store
                    .list_blobs()?
                    .into_iter()
                    .filter(|b| !referenced.contains(&b.digest))
                    .map(|b| b.digest)
                    .collect()
            } else {
                engine.store.gc_blobs(&referenced)?
            };
            if as_json {
                print_json(&json!({ "dry_run": dry_run, "removed": removed }))?;
            } else if removed.is_empty() {
                writeln_stdout("No unreferenced blobs.")?;
            } else {
                let verb = if dry_run { "Would remove" } else { "Removed" };
                let mut out = String::new();
                for d in removed {
                    out.push_str(&format!("{verb}: {d}\n"));
                }
                write_stdout(&out)?;
            }
            Ok(0)
        }
        other => Err(CliError::Usage(format!(
            "unknown blob subcommand '{other}' (expected put, get, ls, gc)"
        ))),
    }
}

fn cmd_export(
    engine: &ArtifactEngine<WorkspaceStore>,
    args: &[String],
    cwd: &Path,
    as_json: bool,
) -> Result<u8, CliError> {
    let mut ns_filter: Option<String> = None;
    let mut out_path: Option<String> = None;
    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts {
            if let Some(ns) = take_opt_val(args, &mut i, "--ns")? {
                ns_filter = Some(ns);
                continue;
            }
            if let Some(out) = take_opt_val(args, &mut i, "--out")? {
                out_path = Some(out);
                continue;
            }
        }
        return Err(CliError::Usage(format!("unknown argument '{}'", args[i])));
    }
    let bundle = engine.export_bundle(ns_filter.as_deref())?;
    let serialized =
        serde_json::to_string_pretty(&bundle).map_err(|e| CliError::Runtime(e.to_string()))?;
    if let Some(out) = out_path {
        let p = resolve_user_path(&out, cwd);
        if let Some(parent) = p.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| CliError::Runtime(e.to_string()))?;
        }
        fs::write(&p, format!("{serialized}\n")).map_err(|e| CliError::Runtime(e.to_string()))?;
        if as_json {
            print_json(&json!({
                "out": p.display().to_string(),
                "definitions_exported": bundle.definitions.len(),
                "records_exported": bundle.records.len(),
            }))?;
        } else {
            writeln_stdout(&format!(
                "Exported {} definition(s) and {} record(s) to {}",
                bundle.definitions.len(),
                bundle.records.len(),
                p.display()
            ))?;
        }
    } else {
        writeln_stdout(&serialized)?;
    }
    Ok(0)
}

fn cmd_import(
    engine: &ArtifactEngine<WorkspaceStore>,
    args: &[String],
    cwd: &Path,
    as_json: bool,
) -> Result<u8, CliError> {
    let mut file: Option<String> = None;
    let mut dry_run = false;
    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts {
            if args[i] == "--dry-run" {
                dry_run = true;
                i += 1;
                continue;
            }
            if args[i].starts_with('-') && args[i] != "-" {
                return Err(CliError::Usage(format!("unknown flag '{}'", args[i])));
            }
        }
        if file.is_some() {
            return Err(CliError::Usage(format!(
                "unexpected argument '{}'",
                args[i]
            )));
        }
        file = Some(args[i].clone());
        i += 1;
    }
    let file = file.ok_or_else(|| CliError::Usage("import requires <file|->".into()))?;
    let raw = read_text_input(&file, cwd)?;
    let bundle: ExportBundle = serde_json::from_str(&raw)
        .map_err(|e| CliError::Runtime(format!("invalid export bundle JSON: {e}")))?;
    let (defs_n, recs_n) = engine.import_bundle(&bundle, dry_run)?;
    if as_json {
        print_json(&json!({
            "dry_run": dry_run,
            "definitions_imported": defs_n,
            "records_imported": recs_n,
        }))?;
    } else {
        let verb = if dry_run { "Would import" } else { "Imported" };
        writeln_stdout(&format!(
            "{verb} {defs_n} definition(s) and {recs_n} record(s)."
        ))?;
    }
    Ok(0)
}

fn cmd_mcp(engine: &ArtifactEngine<WorkspaceStore>, args: &[String]) -> Result<u8, CliError> {
    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        return Err(CliError::Usage(format!(
            "{} '{}'",
            if !end_of_opts && args[i].starts_with('-') {
                "unknown flag"
            } else {
                "unexpected argument"
            },
            args[i]
        )));
    }
    #[cfg(feature = "mcp")]
    {
        crate::mcp::run_stdio(engine).map_err(CliError::Runtime)?;
        Ok(0)
    }
    #[cfg(not(feature = "mcp"))]
    {
        let _ = engine;
        Err(CliError::Runtime(
            "mcp server requires the 'mcp' feature to be enabled".into(),
        ))
    }
}

fn cmd_sync(args: &[String], cwd: &Path, as_json: bool) -> Result<u8, CliError> {
    let mut from_spec: Option<String> = None;
    let mut to_spec: Option<String> = None;
    let mut from_token_env: Option<String> = None;
    let mut to_token_env: Option<String> = None;
    let mut ns_filter: Option<String> = None;
    let mut dry_run = false;
    let mut delete = false;

    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts {
            if let Some(val) = take_opt_val(args, &mut i, "--from")? {
                from_spec = Some(val);
                continue;
            }
            if let Some(val) = take_opt_val(args, &mut i, "--to")? {
                to_spec = Some(val);
                continue;
            }
            if let Some(val) = take_opt_val(args, &mut i, "--from-token-env")? {
                from_token_env = Some(val);
                continue;
            }
            if let Some(val) = take_opt_val(args, &mut i, "--to-token-env")? {
                to_token_env = Some(val);
                continue;
            }
            if let Some(val) = take_opt_val(args, &mut i, "--ns")? {
                ns_filter = Some(val);
                continue;
            }
            match args[i].as_str() {
                "--dry-run" => {
                    dry_run = true;
                    i += 1;
                    continue;
                }
                "--delete" => {
                    delete = true;
                    i += 1;
                    continue;
                }
                other if other.starts_with('-') => {
                    return Err(CliError::Usage(format!("unknown flag '{other}'")));
                }
                _ => {}
            }
        }
        return Err(CliError::Usage(format!(
            "unexpected argument '{}'",
            args[i]
        )));
    }

    let from_spec =
        from_spec.ok_or_else(|| CliError::Usage("sync requires --from <spec>".into()))?;
    let to_spec = to_spec.ok_or_else(|| CliError::Usage("sync requires --to <spec>".into()))?;

    let src = open_store_spec(
        &from_spec,
        cwd,
        false,
        false,
        from_token_env.as_deref(),
        "--from-token-env",
    )?;
    let dst = open_store_spec(
        &to_spec,
        cwd,
        true,
        dry_run,
        to_token_env.as_deref(),
        "--to-token-env",
    )?;
    let report = sync_stores(
        &src,
        &dst,
        &SyncOptions {
            namespace: ns_filter,
            delete,
            dry_run,
        },
    )?;

    if as_json {
        let val = serde_json::to_value(&report).map_err(|e| CliError::Runtime(e.to_string()))?;
        print_json(&val)?;
    } else {
        let verb = if report.dry_run {
            "Would sync"
        } else {
            "Synced"
        };
        writeln_stdout(&format!(
            "{verb} {} definition(s) ({} skipped), {} record(s) ({} skipped, {} deleted), {} blob(s) ({} skipped).",
            report.definitions_copied,
            report.definitions_skipped,
            report.records_copied,
            report.records_skipped,
            report.records_deleted,
            report.blobs_copied,
            report.blobs_skipped
        ))?;
    }
    Ok(0)
}

fn open_store_spec(
    spec: &str,
    cwd: &Path,
    is_dest: bool,
    dry_run: bool,
    token_env: Option<&str>,
    token_flag_name: &str,
) -> Result<WorkspaceStore, CliError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(CliError::Usage("store spec cannot be empty".into()));
    }
    if let Some(raw_url) = trimmed.strip_prefix("api:") {
        if raw_url.trim().is_empty() {
            return Err(CliError::Usage("api: spec requires an HTTP(S) URL".into()));
        }
        return open_http_spec(raw_url.trim(), token_env);
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return open_http_spec(trimmed, token_env);
    }
    if token_env.is_some() {
        return Err(CliError::Usage(format!(
            "{token_flag_name} requires an api: or http(s):// store spec"
        )));
    }
    if let Some(raw_path) = trimmed.strip_prefix("sqlite:") {
        if raw_path.trim().is_empty() {
            return Err(CliError::Usage("sqlite: spec requires a file path".into()));
        }
        return open_sqlite_spec(raw_path.trim(), cwd, is_dest, dry_run);
    }
    if let Some(raw_path) = trimmed.strip_prefix("fs:") {
        if raw_path.trim().is_empty() {
            return Err(CliError::Usage(
                "fs: spec requires a config file or workspace directory".into(),
            ));
        }
        return open_fs_spec(raw_path.trim(), cwd);
    }

    let path = resolve_user_path(trimmed, cwd);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("sqlite" | "sqlite3" | "db") => open_sqlite_spec(trimmed, cwd, is_dest, dry_run),
        Some("yml" | "yaml") => open_fs_spec(trimmed, cwd),
        _ if path.is_dir() => open_fs_spec(trimmed, cwd),
        _ => Err(CliError::Usage(format!(
            "cannot infer backend for '{spec}'; pass sqlite:<path>, fs:<config-or-dir>, api:<url>, http(s)://<url>, *.sqlite/*.db, artifacts.yml, or a workspace directory"
        ))),
    }
}

fn open_http_spec(raw_url: &str, token_env: Option<&str>) -> Result<WorkspaceStore, CliError> {
    #[cfg(feature = "http")]
    {
        let token = match token_env {
            Some(var) => {
                let val = std::env::var(var).map_err(|_| {
                    CliError::Runtime(format!("token environment variable '{var}' is not set"))
                })?;
                if val.trim().is_empty() {
                    return Err(CliError::Runtime(format!(
                        "token environment variable '{var}' is empty"
                    )));
                }
                Some(val)
            }
            None => std::env::var("ARTIFACTS_TOKEN").ok(),
        };
        Ok(WorkspaceStore::from_http(raw_url, token)?)
    }
    #[cfg(not(feature = "http"))]
    {
        let _ = (raw_url, token_env);
        Err(CliError::Runtime(
            "http/api backend requires the 'http' feature to be enabled".into(),
        ))
    }
}

fn open_sqlite_spec(
    raw_path: &str,
    cwd: &Path,
    is_dest: bool,
    dry_run: bool,
) -> Result<WorkspaceStore, CliError> {
    #[cfg(feature = "sqlite")]
    {
        let path = resolve_user_path(raw_path, cwd);
        if !is_dest && !path.exists() {
            return Err(CliError::Runtime(format!(
                "source sqlite database '{}' not found",
                path.display()
            )));
        }
        if is_dest && dry_run && !path.exists() {
            let mem = crate::store::sqlite::SqliteStore::open_in_memory()?;
            return Ok(WorkspaceStore::from_sqlite_store(mem));
        }
        Ok(WorkspaceStore::from_sqlite(&path)?)
    }
    #[cfg(not(feature = "sqlite"))]
    {
        let _ = (raw_path, cwd, is_dest, dry_run);
        Err(CliError::Runtime(
            "sqlite store spec requires the 'sqlite' feature to be enabled".into(),
        ))
    }
}

fn open_fs_spec(raw_path: &str, cwd: &Path) -> Result<WorkspaceStore, CliError> {
    let path = resolve_user_path(raw_path, cwd);
    let cfg_path = if path.is_dir() {
        let direct = path.join("artifacts.yml");
        let dot = path.join(".artifacts/artifacts.yml");
        if direct.is_file() {
            direct
        } else if dot.is_file() {
            dot
        } else {
            return Err(CliError::Runtime(format!(
                "no artifacts.yml found in '{}'",
                path.display()
            )));
        }
    } else if path.is_file() {
        path
    } else {
        return Err(CliError::Runtime(format!(
            "config file or directory '{}' not found",
            path.display()
        )));
    };
    Ok(WorkspaceStore::from_config_file(&cfg_path)?)
}

fn cmd_log(
    engine: &ArtifactEngine<WorkspaceStore>,
    args: &[String],
    as_json: bool,
) -> Result<u8, CliError> {
    let mut reference: Option<String> = None;
    let mut i = 0;
    let mut end_of_opts = false;
    while i < args.len() {
        if !end_of_opts && args[i] == "--" {
            end_of_opts = true;
            i += 1;
            continue;
        }
        if !end_of_opts && args[i].starts_with('-') {
            return Err(CliError::Usage(format!("unknown flag '{}'", args[i])));
        }
        if reference.is_some() {
            return Err(CliError::Usage(format!(
                "unexpected argument '{}'",
                args[i]
            )));
        }
        reference = Some(args[i].clone());
        i += 1;
    }
    let reference = reference.ok_or_else(|| CliError::Usage("log requires <ref>".into()))?;
    let key = match engine.resolve(&reference) {
        Ok(rec) => rec.key,
        Err(StoreError::NotFound(msg)) if msg.starts_with("ambiguous") => {
            return Err(CliError::Runtime(msg));
        }
        Err(orig) => match CanonicalKey::parse(&reference) {
            Ok(k) => k,
            Err(_) => return Err(orig.into()),
        },
    };
    let entries = engine.store.log(&key)?;
    if as_json {
        print_json(&json!({
            "key": key.as_str(),
            "revisions": entries,
        }))?;
        return Ok(0);
    }
    if entries.is_empty() {
        writeln_stdout(&format!("No revision history for {key}."))?;
        return Ok(0);
    }
    let mut out = String::new();
    for entry in entries {
        let ts = entry.timestamp.as_deref().unwrap_or("");
        let msg = entry.message.as_deref().unwrap_or("");
        out.push_str(&format!("{:<24}  {:<24}  {msg}\n", entry.rev, ts));
    }
    write_stdout(&out)?;
    Ok(0)
}

fn cmd_branch(
    engine: &ArtifactEngine<WorkspaceStore>,
    args: &[String],
    active_branch: &str,
    as_json: bool,
) -> Result<u8, CliError> {
    let (sub, tail) = match args.first().map(String::as_str) {
        None => ("ls", args),
        Some(s) => (s, &args[1..]),
    };
    match sub {
        "ls" | "list" => {
            let mut i = 0;
            let mut end_of_opts = false;
            while i < tail.len() {
                if !end_of_opts && tail[i] == "--" {
                    end_of_opts = true;
                    i += 1;
                    continue;
                }
                return Err(CliError::Usage(format!(
                    "{} '{}'",
                    if !end_of_opts && tail[i].starts_with('-') {
                        "unknown flag"
                    } else {
                        "unexpected argument"
                    },
                    tail[i]
                )));
            }
            let branches = engine.store.branch_list()?;
            if as_json {
                print_json(&json!({
                    "active": active_branch,
                    "branches": branches,
                }))?;
                return Ok(0);
            }
            if branches.is_empty() {
                writeln_stdout("No branches found.")?;
                return Ok(0);
            }
            let mut out = String::new();
            for b in branches {
                let marker = if b == active_branch { "* " } else { "  " };
                out.push_str(&format!("{marker}{b}\n"));
            }
            write_stdout(&out)?;
            Ok(0)
        }
        "create" => {
            let mut name: Option<String> = None;
            let mut from_branch: Option<String> = None;
            let mut i = 0;
            let mut end_of_opts = false;
            while i < tail.len() {
                if !end_of_opts && tail[i] == "--" {
                    end_of_opts = true;
                    i += 1;
                    continue;
                }
                if !end_of_opts {
                    if let Some(val) = take_opt_val(tail, &mut i, "--from")? {
                        from_branch = Some(val);
                        continue;
                    }
                    if tail[i].starts_with('-') {
                        return Err(CliError::Usage(format!("unknown flag '{}'", tail[i])));
                    }
                }
                if name.is_some() {
                    return Err(CliError::Usage(format!(
                        "unexpected argument '{}'",
                        tail[i]
                    )));
                }
                name = Some(tail[i].clone());
                i += 1;
            }
            let name =
                name.ok_or_else(|| CliError::Usage("branch create requires <name>".into()))?;
            engine.store.branch_create(&name, from_branch.as_deref())?;
            let base = from_branch.as_deref().unwrap_or(active_branch);
            if as_json {
                print_json(&json!({
                    "created": name,
                    "from": base,
                }))?;
            } else {
                writeln_stdout(&format!("Created branch '{name}' from '{base}'."))?;
            }
            Ok(0)
        }
        "diff" => {
            let mut name: Option<String> = None;
            let mut i = 0;
            let mut end_of_opts = false;
            while i < tail.len() {
                if !end_of_opts && tail[i] == "--" {
                    end_of_opts = true;
                    i += 1;
                    continue;
                }
                if !end_of_opts && tail[i].starts_with('-') {
                    return Err(CliError::Usage(format!("unknown flag '{}'", tail[i])));
                }
                if name.is_some() {
                    return Err(CliError::Usage(format!(
                        "unexpected argument '{}'",
                        tail[i]
                    )));
                }
                name = Some(tail[i].clone());
                i += 1;
            }
            let name = name.ok_or_else(|| CliError::Usage("branch diff requires <name>".into()))?;
            let diffs = engine.store.branch_diff(&name)?;
            if as_json {
                let val =
                    serde_json::to_value(&diffs).map_err(|e| CliError::Runtime(e.to_string()))?;
                print_json(&val)?;
                return Ok(0);
            }
            if diffs.is_empty() {
                writeln_stdout("No semantic differences.")?;
                return Ok(0);
            }
            let mut out = String::new();
            for diff in &diffs {
                out.push_str(&format!("{}:\n", diff.key));
                out.push_str(&format_record_diff(diff, "  "));
            }
            write_stdout(&out)?;
            Ok(0)
        }
        "merge" => {
            let mut name: Option<String> = None;
            let mut i = 0;
            let mut end_of_opts = false;
            while i < tail.len() {
                if !end_of_opts && tail[i] == "--" {
                    end_of_opts = true;
                    i += 1;
                    continue;
                }
                if !end_of_opts && tail[i].starts_with('-') {
                    return Err(CliError::Usage(format!("unknown flag '{}'", tail[i])));
                }
                if name.is_some() {
                    return Err(CliError::Usage(format!(
                        "unexpected argument '{}'",
                        tail[i]
                    )));
                }
                name = Some(tail[i].clone());
                i += 1;
            }
            let name =
                name.ok_or_else(|| CliError::Usage("branch merge requires <name>".into()))?;
            let conflicts = engine.store.branch_merge(&name)?;
            let merged = conflicts.is_empty();
            if as_json {
                print_json(&json!({
                    "merged": merged,
                    "branch": name,
                    "into": active_branch,
                    "conflicts": conflicts,
                }))?;
                return Ok(if merged { 0 } else { 1 });
            }
            if merged {
                writeln_stdout(&format!("Merged branch '{name}' into '{active_branch}'."))?;
                return Ok(0);
            }
            let mut out = format!(
                "Merge conflicts merging '{name}' into '{active_branch}' ({}):\n",
                conflicts.len()
            );
            for c in &conflicts {
                out.push_str(&format!("  CONFLICT  {}  {}\n", c.path, c.message));
            }
            write_stdout(&out)?;
            Ok(1)
        }
        other => Err(CliError::Usage(format!(
            "unknown branch subcommand '{other}' (expected ls, create, diff, merge)"
        ))),
    }
}

fn take_opt_val(args: &[String], idx: &mut usize, flag: &str) -> Result<Option<String>, CliError> {
    let cur = args[*idx].as_str();
    if cur == flag {
        let val = args
            .get(*idx + 1)
            .ok_or_else(|| CliError::Usage(format!("{flag} requires a value")))?
            .clone();
        *idx += 2;
        Ok(Some(val))
    } else if let Some(rest) = cur.strip_prefix(flag).and_then(|s| s.strip_prefix('=')) {
        *idx += 1;
        Ok(Some(rest.to_string()))
    } else {
        Ok(None)
    }
}

fn split_kv(raw: &str) -> Result<(String, String), CliError> {
    let (k, v) = raw
        .split_once('=')
        .ok_or_else(|| CliError::Usage(format!("expected key=value, got '{raw}'")))?;
    let k = k.trim();
    if k.is_empty() {
        return Err(CliError::Usage(format!("empty key in '{raw}'")));
    }
    Ok((k.to_string(), v.to_string()))
}

fn resolve_user_path(raw: &str, cwd: &Path) -> PathBuf {
    resolve_path_buf(Path::new(raw), cwd)
}

fn resolve_path_buf(p: &Path, cwd: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

fn read_text_input(spec: &str, cwd: &Path) -> Result<String, CliError> {
    if spec == "-" {
        let mut s = String::new();
        io::stdin()
            .read_to_string(&mut s)
            .map_err(|e| CliError::Runtime(format!("failed to read stdin: {e}")))?;
        Ok(s)
    } else {
        let p = resolve_user_path(spec, cwd);
        fs::read_to_string(&p)
            .map_err(|e| CliError::Runtime(format!("failed to read '{}': {e}", p.display())))
    }
}

fn parse_typed_value(raw: &str, spec: Option<&FieldSpec>) -> Result<Value, CliError> {
    let trimmed = raw.trim();
    if let Some(fspec) = spec
        && let Ok(ft) = fspec.parsed_type()
    {
        if trimmed == "null"
            && !matches!(&ft, ParsedFieldType::Enum(vals) if vals.iter().any(|v| v == "null"))
        {
            return Ok(Value::Null);
        }
        return parse_for_field_type(raw, &ft);
    }
    if trimmed == "null" {
        return Ok(Value::Null);
    }
    if trimmed == "true" {
        return Ok(Value::Bool(true));
    }
    if trimmed == "false" {
        return Ok(Value::Bool(false));
    }
    if (trimmed.starts_with('[') && trimmed.ends_with(']'))
        || (trimmed.starts_with('{') && trimmed.ends_with('}'))
    {
        return serde_json::from_str(trimmed)
            .map_err(|e| CliError::Usage(format!("invalid JSON value '{raw}': {e}")));
    }
    if let Ok(n) = trimmed.parse::<i64>() {
        return Ok(Value::Number(n.into()));
    }
    if let Ok(f) = trimmed.parse::<f64>()
        && let Some(num) = serde_json::Number::from_f64(f)
    {
        return Ok(Value::Number(num));
    }
    Ok(Value::String(raw.to_string()))
}

fn parse_for_field_type(raw: &str, ft: &ParsedFieldType) -> Result<Value, CliError> {
    let trimmed = raw.trim();
    match ft {
        ParsedFieldType::String
        | ParsedFieldType::Date
        | ParsedFieldType::Enum(_)
        | ParsedFieldType::Ref(_)
        | ParsedFieldType::Blob(_) => Ok(Value::String(raw.to_string())),
        ParsedFieldType::Bool => match trimmed {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => Err(CliError::Usage(format!("expected bool, got '{raw}'"))),
        },
        ParsedFieldType::Int => trimmed
            .parse::<i64>()
            .map(|n| Value::Number(n.into()))
            .map_err(|_| CliError::Usage(format!("expected integer, got '{raw}'"))),
        ParsedFieldType::Float => trimmed
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .ok_or_else(|| CliError::Usage(format!("expected number, got '{raw}'"))),
        ParsedFieldType::List(inner) => {
            if trimmed.starts_with('[') {
                let v: Value = serde_json::from_str(trimmed)
                    .map_err(|e| CliError::Usage(format!("invalid list JSON '{raw}': {e}")))?;
                return Ok(v);
            }
            if trimmed.is_empty() {
                return Ok(Value::Array(Vec::new()));
            }
            let items: Result<Vec<Value>, CliError> = trimmed
                .split(',')
                .map(|part| parse_for_field_type(part.trim(), inner))
                .collect();
            Ok(Value::Array(items?))
        }
        ParsedFieldType::Object => {
            let v: Value = serde_json::from_str(trimmed)
                .map_err(|e| CliError::Usage(format!("expected JSON object, got '{raw}': {e}")))?;
            if !v.is_object() {
                return Err(CliError::Usage(format!(
                    "expected JSON object, got '{raw}'"
                )));
            }
            Ok(v)
        }
        ParsedFieldType::Any => {
            serde_json::from_str(trimmed).or_else(|_| Ok(Value::String(raw.to_string())))
        }
    }
}

fn guess_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
        Some("md" | "markdown") => "text/markdown",
        Some("txt") => "text/plain",
        Some("yml" | "yaml") => "application/yaml",
        _ => "application/octet-stream",
    }
}
