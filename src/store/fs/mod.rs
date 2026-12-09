pub mod codecs;

use crate::config::{FileCodec, FsLayout, MountConfig, WorkspaceConfig};
use crate::core::definition::ArtifactDefinition;
use crate::core::key::CanonicalKey;
use crate::core::record::ArtifactRecord;
use crate::store::blobs::{BlobMeta, FsBlobStore, atomic_write, is_valid_digest, short_rev};
use crate::store::fs::codecs::{
    decode_collection, decode_single, encode_collection, encode_single,
};
use crate::store::{ArtifactMeta, ArtifactStore, BlobInventory, StoreError};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Local filesystem backend supporting all 4 layouts (`directory`, `colocated`, `single-file`, `jsonl`)
/// and all 5 codecs (`.yml`, `.md`, `.json`, `.toml`, `.jsonl`), plus SHA-256 content-addressed blobs.
#[derive(Debug, Clone)]
pub struct FsStore {
    root: PathBuf,
    config: WorkspaceConfig,
    config_path: Option<PathBuf>,
    blobs: FsBlobStore,
}

impl FsStore {
    pub fn open(
        workspace_root: impl Into<PathBuf>,
        config: WorkspaceConfig,
    ) -> Result<Self, StoreError> {
        config.validate().map_err(StoreError::Invalid)?;
        let root = workspace_root.into();
        let blobs = FsBlobStore::new(config.blob_root(&root));
        Ok(Self {
            root,
            config,
            config_path: None,
            blobs,
        })
    }

    pub fn from_config_file(config_path: &Path) -> Result<Self, StoreError> {
        let config = WorkspaceConfig::load(config_path).map_err(StoreError::Invalid)?;
        let root = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let mut store = Self::open(root, config)?;
        store.config_path = Some(config_path.to_path_buf());
        Ok(store)
    }

    pub fn workspace_root(&self) -> &Path {
        &self.root
    }

    pub fn config(&self) -> &WorkspaceConfig {
        &self.config
    }

    pub fn list_blobs(&self) -> Result<Vec<BlobMeta>, StoreError> {
        self.blobs.list().map_err(StoreError::Io)
    }

    pub fn gc_blobs(&self, referenced: &HashSet<String>) -> Result<Vec<String>, StoreError> {
        self.blobs.gc(referenced).map_err(StoreError::Io)
    }

    fn scan_all_records(&self) -> Result<Vec<ArtifactRecord>, StoreError> {
        let mut records = Vec::new();
        let mut seen_files: HashSet<PathBuf> = HashSet::new();
        // Never treat the workspace config file itself as an artifact record.
        seen_files.insert(normalize_path(&self.root.join("artifacts.yml")));
        if let Some(cfg_path) = &self.config_path {
            seen_files.insert(normalize_path(cfg_path));
        }

        let mut ordered: Vec<&MountConfig> = self
            .config
            .mounts
            .iter()
            .filter(|m| m.backend == "fs")
            .collect();
        ordered.sort_by_key(|m| mount_scan_priority(m));
        for mount in ordered {
            records.extend(self.scan_mount(mount, &mut seen_files)?);
        }
        records.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(records)
    }

    fn excluded_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = self
            .config
            .definitions
            .iter()
            .map(|d| normalize_path(&self.root.join(d)))
            .collect();
        dirs.push(normalize_path(&self.config.blob_root(&self.root)));
        dirs
    }

    fn scan_mount(
        &self,
        mount: &MountConfig,
        seen_files: &mut HashSet<PathBuf>,
    ) -> Result<Vec<ArtifactRecord>, StoreError> {
        let fixed_ns = mount_namespace(&mount.match_spec);
        let default_ns = fixed_ns.unwrap_or("default");
        match mount.layout {
            FsLayout::Directory => {
                let root = self.root.join(mount.root.as_deref().unwrap_or(""));
                if !root.exists() {
                    return Ok(Vec::new());
                }
                let excluded = self.excluded_dirs();
                let mut files = Vec::new();
                collect_files(&root, &excluded, &mut files)?;
                let mut out = Vec::new();
                for file in files {
                    let norm = normalize_path(&file);
                    if seen_files.contains(&norm) {
                        continue;
                    }
                    let Some(codec) = mount.format.or_else(|| FileCodec::from_path(&file)) else {
                        continue;
                    };
                    if let Some(expected_fmt) = mount.format
                        && let Some(actual_fmt) = FileCodec::from_path(&file)
                        && actual_fmt != expected_fmt
                    {
                        continue;
                    }
                    seen_files.insert(norm);
                    let rel = file
                        .strip_prefix(&root)
                        .map_err(|e| StoreError::Io(e.to_string()))?;
                    let path_no_ext = strip_extension(rel);
                    let raw =
                        fs::read_to_string(&file).map_err(|e| StoreError::Io(e.to_string()))?;
                    let rev = short_rev(raw.as_bytes());
                    let record = if let Some(ns) = fixed_ns {
                        let key = CanonicalKey::parse(format!("{ns}/{path_no_ext}"))
                            .map_err(StoreError::Invalid)?;
                        decode_single(key, &raw, codec, rev).map_err(StoreError::Invalid)?
                    } else if path_no_ext.contains('/') {
                        let key = CanonicalKey::parse(&path_no_ext).map_err(StoreError::Invalid)?;
                        decode_single(key, &raw, codec, rev).map_err(StoreError::Invalid)?
                    } else {
                        let fallback_key =
                            CanonicalKey::parse(format!("{default_ns}/{path_no_ext}"))
                                .map_err(StoreError::Invalid)?;
                        let mut rec = decode_single(fallback_key, &raw, codec, rev)
                            .map_err(StoreError::Invalid)?;
                        if let Some(ns) = rec.shape.namespace.as_deref() {
                            rec.key = CanonicalKey::parse(format!("{ns}/{path_no_ext}"))
                                .map_err(StoreError::Invalid)?;
                        }
                        rec
                    };
                    out.push(record);
                }
                Ok(out)
            }
            FsLayout::Colocated => {
                let pattern = mount.pattern.as_deref().unwrap_or("");
                let excluded = self.excluded_dirs();
                let mut files = Vec::new();
                collect_files(&self.root, &excluded, &mut files)?;
                let mut out = Vec::new();
                for file in files {
                    let norm = normalize_path(&file);
                    if seen_files.contains(&norm) {
                        continue;
                    }
                    let rel = file
                        .strip_prefix(&self.root)
                        .map_err(|e| StoreError::Io(e.to_string()))?;
                    let rel_str = path_to_slash(rel);
                    if !glob_match(pattern, &rel_str) {
                        continue;
                    }
                    let Some(codec) = mount.format.or_else(|| FileCodec::from_path(&file)) else {
                        continue;
                    };
                    if let Some(expected_fmt) = mount.format
                        && let Some(actual_fmt) = FileCodec::from_path(&file)
                        && actual_fmt != expected_fmt
                    {
                        continue;
                    }
                    seen_files.insert(norm);
                    let path_no_ext = strip_extension(rel);
                    let raw =
                        fs::read_to_string(&file).map_err(|e| StoreError::Io(e.to_string()))?;
                    let rev = short_rev(raw.as_bytes());
                    let key = CanonicalKey::parse(format!("{default_ns}/{path_no_ext}"))
                        .map_err(StoreError::Invalid)?;
                    let mut rec =
                        decode_single(key, &raw, codec, rev).map_err(StoreError::Invalid)?;
                    if fixed_ns.is_none()
                        && let Some(ns) = rec.shape.namespace.as_deref()
                    {
                        rec.key = CanonicalKey::parse(format!("{ns}/{path_no_ext}"))
                            .map_err(StoreError::Invalid)?;
                    }
                    out.push(rec);
                }
                Ok(out)
            }
            FsLayout::SingleFile | FsLayout::Jsonl => {
                let file = self.root.join(mount.file.as_deref().unwrap_or(""));
                seen_files.insert(normalize_path(&file));
                if !file.exists() {
                    return Ok(Vec::new());
                }
                let codec = if mount.layout == FsLayout::Jsonl {
                    FileCodec::Jsonl
                } else {
                    mount
                        .format
                        .or_else(|| FileCodec::from_path(&file))
                        .unwrap_or(FileCodec::Yml)
                };
                let raw = fs::read_to_string(&file).map_err(|e| StoreError::Io(e.to_string()))?;
                let rev = short_rev(raw.as_bytes());
                decode_collection(&raw, codec, &rev, default_ns).map_err(StoreError::Invalid)
            }
        }
    }

    fn resolve_mount_for_record(
        &self,
        record: &ArtifactRecord,
    ) -> Result<&MountConfig, StoreError> {
        let ns = record
            .shape
            .namespace
            .as_deref()
            .unwrap_or(record.key.namespace());
        let mount = self
            .config
            .resolve_mount(ns, &record.shape.name)
            .ok_or_else(|| {
                StoreError::Invalid(format!(
                    "no mount configured for '{}/{}'",
                    ns, record.shape.name
                ))
            })?;
        if mount.backend != "fs" {
            return Err(StoreError::Invalid(format!(
                "mount '{}' uses backend '{}', which is not handled by FsStore",
                mount.match_spec, mount.backend
            )));
        }
        Ok(mount)
    }

    fn file_path_for_single(
        &self,
        mount: &MountConfig,
        key: &CanonicalKey,
        has_body: bool,
    ) -> Result<(PathBuf, FileCodec), StoreError> {
        match mount.layout {
            FsLayout::Directory => {
                let root = self.root.join(mount.root.as_deref().unwrap_or(""));
                let rel_base = if mount_namespace(&mount.match_spec).is_some() {
                    key.path()
                } else {
                    key.as_str()
                };
                // Preserve existing file path & codec (including `.yaml`/`.markdown` aliases).
                for (ext, codec) in KNOWN_SINGLE_EXTS {
                    if let Some(expected) = mount.format
                        && *codec != expected
                    {
                        continue;
                    }
                    let candidate = root.join(format!("{rel_base}.{ext}"));
                    if candidate.exists() {
                        return Ok((candidate, *codec));
                    }
                }
                let codec = mount.format.unwrap_or(if has_body {
                    FileCodec::Md
                } else {
                    FileCodec::Yml
                });
                let path = root.join(format!("{rel_base}.{}", codec.extension()));
                Ok((path, codec))
            }
            FsLayout::Colocated => {
                let pattern = mount.pattern.as_deref().unwrap_or("");
                let codec = mount
                    .format
                    .or_else(|| FileCodec::from_path(Path::new(pattern)))
                    .unwrap_or(FileCodec::Yml);
                // Preserve an existing file matching the pattern (e.g. `.yaml` vs `.yml`).
                for (ext, ext_codec) in KNOWN_SINGLE_EXTS {
                    if *ext_codec != codec {
                        continue;
                    }
                    let rel_file = format!("{}.{ext}", key.path());
                    if glob_match(pattern, &rel_file) && self.root.join(&rel_file).exists() {
                        return Ok((self.root.join(rel_file), codec));
                    }
                }
                let preferred_ext = Path::new(pattern)
                    .extension()
                    .and_then(|e| e.to_str())
                    .filter(|ext| {
                        !ext.contains('*')
                            && !ext.contains('?')
                            && FileCodec::from_path(Path::new(&format!("a.{ext}"))) == Some(codec)
                    })
                    .unwrap_or(codec.extension());
                let rel_file = format!("{}.{preferred_ext}", key.path());
                if !glob_match(pattern, &rel_file) {
                    return Err(StoreError::Invalid(format!(
                        "colocated path '{rel_file}' does not match mount pattern '{pattern}'"
                    )));
                }
                Ok((self.root.join(rel_file), codec))
            }
            FsLayout::SingleFile | FsLayout::Jsonl => Err(StoreError::Invalid(
                "file_path_for_single called on collection mount".into(),
            )),
        }
    }

    fn title_map(&self, extra: Option<&ArtifactRecord>) -> HashMap<String, String> {
        let mut map = HashMap::new();
        if let Ok(records) = self.scan_all_records() {
            for r in records {
                if let Some(t) = r.title() {
                    map.insert(r.id.as_str().to_string(), t.to_string());
                }
            }
        }
        if let Some(r) = extra
            && let Some(t) = r.title()
        {
            map.insert(r.id.as_str().to_string(), t.to_string());
        }
        map
    }
}

const KNOWN_SINGLE_EXTS: &[(&str, FileCodec)] = &[
    ("md", FileCodec::Md),
    ("markdown", FileCodec::Md),
    ("yml", FileCodec::Yml),
    ("yaml", FileCodec::Yml),
    ("json", FileCodec::Json),
    ("toml", FileCodec::Toml),
    ("jsonl", FileCodec::Jsonl),
    ("ndjson", FileCodec::Jsonl),
];

impl ArtifactStore for FsStore {
    fn list_meta(&self, namespace: Option<&str>) -> Result<Vec<ArtifactMeta>, StoreError> {
        let records = self.scan_all_records()?;
        Ok(records
            .into_iter()
            .filter(|r| namespace.is_none_or(|ns| r.key.namespace() == ns))
            .map(|r| ArtifactMeta {
                key: r.key,
                id: r.id,
                shape: r.shape.to_string(),
                rev: r.rev.unwrap_or_default(),
            })
            .collect())
    }

    fn get(&self, key: &CanonicalKey) -> Result<Option<ArtifactRecord>, StoreError> {
        Ok(self.scan_all_records()?.into_iter().find(|r| &r.key == key))
    }

    fn put(
        &self,
        record: &ArtifactRecord,
        expected_rev: Option<&str>,
    ) -> Result<String, StoreError> {
        let mount = self.resolve_mount_for_record(record)?.clone();
        let titles = self.title_map(Some(record));

        match mount.layout {
            FsLayout::Directory | FsLayout::Colocated => {
                let (path, codec) =
                    self.file_path_for_single(&mount, &record.key, record.body.is_some())?;
                if let Some(expected) = expected_rev {
                    let actual = if path.exists() {
                        let existing =
                            fs::read(&path).map_err(|e| StoreError::Io(e.to_string()))?;
                        short_rev(&existing)
                    } else {
                        String::new()
                    };
                    if actual != expected {
                        return Err(StoreError::Conflict {
                            key: record.key.to_string(),
                            expected: expected.to_string(),
                            actual,
                        });
                    }
                }
                let encoded = encode_single(record, codec, &titles).map_err(StoreError::Invalid)?;
                let new_rev = short_rev(encoded.as_bytes());
                atomic_write(&path, encoded.as_bytes()).map_err(StoreError::Io)?;
                Ok(new_rev)
            }
            FsLayout::SingleFile | FsLayout::Jsonl => {
                let file = self.root.join(mount.file.as_deref().unwrap_or(""));
                let codec = if mount.layout == FsLayout::Jsonl {
                    FileCodec::Jsonl
                } else {
                    mount
                        .format
                        .or_else(|| FileCodec::from_path(&file))
                        .unwrap_or(FileCodec::Yml)
                };
                let existing_raw = if file.exists() {
                    fs::read_to_string(&file).map_err(|e| StoreError::Io(e.to_string()))?
                } else {
                    String::new()
                };
                let cur_rev = if existing_raw.is_empty() {
                    String::new()
                } else {
                    short_rev(existing_raw.as_bytes())
                };
                if let Some(expected) = expected_rev
                    && cur_rev != expected
                {
                    return Err(StoreError::Conflict {
                        key: record.key.to_string(),
                        expected: expected.to_string(),
                        actual: cur_rev,
                    });
                }

                let default_ns = mount_namespace(&mount.match_spec).unwrap_or("default");
                let mut items = decode_collection(&existing_raw, codec, &cur_rev, default_ns)
                    .map_err(StoreError::Invalid)?;
                if let Some(slot) = items.iter_mut().find(|r| r.key == record.key) {
                    *slot = record.clone();
                } else {
                    items.push(record.clone());
                }
                let encoded =
                    encode_collection(&items, codec, &titles).map_err(StoreError::Invalid)?;
                let new_rev = short_rev(encoded.as_bytes());
                atomic_write(&file, encoded.as_bytes()).map_err(StoreError::Io)?;
                Ok(new_rev)
            }
        }
    }

    fn delete(&self, key: &CanonicalKey, expected_rev: Option<&str>) -> Result<(), StoreError> {
        let Some(existing) = self.get(key)? else {
            return Err(StoreError::NotFound(key.to_string()));
        };
        let mount = self.resolve_mount_for_record(&existing)?.clone();

        match mount.layout {
            FsLayout::Directory | FsLayout::Colocated => {
                let (path, _) = self.file_path_for_single(&mount, key, existing.body.is_some())?;
                if let Some(expected) = expected_rev {
                    let bytes = fs::read(&path).map_err(|e| StoreError::Io(e.to_string()))?;
                    let actual = short_rev(&bytes);
                    if actual != expected {
                        return Err(StoreError::Conflict {
                            key: key.to_string(),
                            expected: expected.to_string(),
                            actual,
                        });
                    }
                }
                fs::remove_file(&path).map_err(|e| StoreError::Io(e.to_string()))
            }
            FsLayout::SingleFile | FsLayout::Jsonl => {
                let file = self.root.join(mount.file.as_deref().unwrap_or(""));
                let codec = if mount.layout == FsLayout::Jsonl {
                    FileCodec::Jsonl
                } else {
                    mount
                        .format
                        .or_else(|| FileCodec::from_path(&file))
                        .unwrap_or(FileCodec::Yml)
                };
                let raw = fs::read_to_string(&file).map_err(|e| StoreError::Io(e.to_string()))?;
                let cur_rev = short_rev(raw.as_bytes());
                if let Some(expected) = expected_rev
                    && cur_rev != expected
                {
                    return Err(StoreError::Conflict {
                        key: key.to_string(),
                        expected: expected.to_string(),
                        actual: cur_rev,
                    });
                }
                let default_ns = mount_namespace(&mount.match_spec).unwrap_or("default");
                let mut items = decode_collection(&raw, codec, &cur_rev, default_ns)
                    .map_err(StoreError::Invalid)?;
                items.retain(|r| &r.key != key);
                let titles = self.title_map(None);
                let encoded =
                    encode_collection(&items, codec, &titles).map_err(StoreError::Invalid)?;
                atomic_write(&file, encoded.as_bytes()).map_err(StoreError::Io)
            }
        }
    }

    fn list_defs(&self) -> Result<Vec<ArtifactDefinition>, StoreError> {
        let mut defs = Vec::new();
        for dir_rel in &self.config.definitions {
            let dir = self.root.join(dir_rel);
            if !dir.exists() {
                continue;
            }
            let mut files = Vec::new();
            collect_files(&dir, &[], &mut files)?;
            for file in files {
                let ext = file
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !matches!(ext.as_str(), "yml" | "yaml" | "json") {
                    continue;
                }
                let raw = fs::read_to_string(&file).map_err(|e| StoreError::Io(e.to_string()))?;
                let def = if ext == "json" {
                    ArtifactDefinition::from_json(&raw)
                } else {
                    ArtifactDefinition::from_yaml(&raw)
                }
                .map_err(|e| StoreError::Invalid(format!("{}: {e}", file.display())))?;
                defs.push(def);
            }
        }
        defs.sort_by(|a, b| {
            (&a.namespace, &a.name, a.version).cmp(&(&b.namespace, &b.name, b.version))
        });
        Ok(defs)
    }

    fn get_def(
        &self,
        ns: &str,
        name: &str,
        ver: u32,
    ) -> Result<Option<ArtifactDefinition>, StoreError> {
        Ok(self
            .list_defs()?
            .into_iter()
            .find(|d| d.namespace == ns && d.name == name && d.version == ver))
    }

    fn put_def(&self, def: &ArtifactDefinition) -> Result<(), StoreError> {
        def.validate_self().map_err(StoreError::Invalid)?;
        if self
            .get_def(&def.namespace, &def.name, def.version)?
            .is_some()
        {
            return Err(StoreError::Invalid(format!(
                "immutable definition '{}' already exists",
                def.shape_ref()
            )));
        }
        let first_dir = self.config.definitions.first().ok_or_else(|| {
            StoreError::Invalid("no definitions directory configured in artifacts.yml".into())
        })?;
        let base_dir = self.root.join(first_dir);
        let path = base_dir
            .join(&def.namespace)
            .join(&def.name)
            .join(format!("{}.yml", def.version));
        let raw = def.to_yaml().map_err(StoreError::Invalid)?;
        atomic_write(&path, raw.as_bytes()).map_err(StoreError::Io)
    }

    fn put_blob(&self, bytes: &[u8], mime: &str) -> Result<BlobMeta, StoreError> {
        self.blobs.put(bytes, mime).map_err(StoreError::Io)
    }

    fn get_blob(&self, digest: &str) -> Result<Option<(BlobMeta, Vec<u8>)>, StoreError> {
        if !is_valid_digest(digest) {
            return Err(StoreError::Invalid(format!(
                "invalid blob digest '{digest}'"
            )));
        }
        self.blobs.get(digest).map_err(StoreError::Io)
    }
}

impl BlobInventory for FsStore {
    fn list_blobs(&self) -> Result<Vec<BlobMeta>, StoreError> {
        self.blobs.list().map_err(StoreError::Io)
    }

    fn gc_blobs(&self, referenced: &HashSet<String>) -> Result<Vec<String>, StoreError> {
        self.blobs.gc(referenced).map_err(StoreError::Io)
    }
}

fn match_specificity(match_spec: &str) -> u8 {
    if match_spec == "*" {
        2
    } else if match_spec.contains('*') {
        1
    } else {
        0
    }
}

fn root_depth(root: Option<&str>) -> usize {
    Path::new(root.unwrap_or(""))
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .count()
}

fn mount_scan_priority(mount: &MountConfig) -> (u8, usize, u8) {
    let spec = match_specificity(&mount.match_spec);
    match mount.layout {
        FsLayout::SingleFile | FsLayout::Jsonl => (0, 0, spec),
        FsLayout::Colocated => (1, 0, spec),
        FsLayout::Directory => (2, usize::MAX - root_depth(mount.root.as_deref()), spec),
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn mount_namespace(match_spec: &str) -> Option<&str> {
    match_spec
        .split_once('/')
        .map(|(ns, _)| ns)
        .filter(|ns| !ns.is_empty() && *ns != "*")
}

fn collect_files(
    dir: &Path,
    excluded: &[PathBuf],
    out: &mut Vec<PathBuf>,
) -> Result<(), StoreError> {
    let norm_dir = normalize_path(dir);
    if excluded.contains(&norm_dir) {
        return Ok(());
    }
    for entry in fs::read_dir(dir).map_err(|e| StoreError::Io(e.to_string()))? {
        let entry = entry.map_err(|e| StoreError::Io(e.to_string()))?;
        let ft = entry
            .file_type()
            .map_err(|e| StoreError::Io(e.to_string()))?;
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && (name == ".git" || name == "target" || name == "node_modules")
        {
            continue;
        }
        if ft.is_dir() {
            collect_files(&path, excluded, out)?;
        } else if ft.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn path_to_slash(p: &Path) -> String {
    p.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn strip_extension(p: &Path) -> String {
    let mut pb = p.to_path_buf();
    pb.set_extension("");
    path_to_slash(&pb)
}

/// Segment-aware glob matcher supporting `*`, `?`, and `**` (e.g. `code/**/anchor.yml`).
pub(crate) fn glob_match(pattern: &str, path: &str) -> bool {
    let p_segs: Vec<&str> = pattern
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    let s_segs: Vec<&str> = path
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    glob_match_segs(&p_segs, &s_segs)
}

fn glob_match_segs(pat: &[&str], segs: &[&str]) -> bool {
    let (m, n) = (pat.len(), segs.len());
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if pat[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
            for j in 1..=n {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            }
        } else {
            for j in 1..=n {
                dp[i][j] = dp[i - 1][j - 1] && seg_match(pat[i - 1], segs[j - 1]);
            }
        }
    }
    dp[m][n]
}

fn seg_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut match_idx) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}
