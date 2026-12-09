use crate::config::WorkspaceConfig;
use crate::core::definition::{ArtifactDefinition, DefinitionRegistry};
use crate::core::diff::RecordDiff;
use crate::core::key::CanonicalKey;
use crate::core::merge::MergeConflict;
use crate::core::query::{
    LinkDirection, LinkGraph, Query, SearchHit, search_records, traverse_links,
};
use crate::core::record::ArtifactRecord;
use crate::store::blobs::BlobMeta;
use crate::store::fs::FsStore;
#[cfg(feature = "http")]
use crate::store::http::{HttpStore, validate_base_url};
#[cfg(feature = "sqlite")]
use crate::store::sqlite::SqliteStore;
use crate::store::{
    ArtifactMeta, ArtifactStore, BlobInventory, BranchableStore, QueryBackend, RevisionEntry,
    RevisionLog, StoreError, collect_blob_digests,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
#[cfg(any(feature = "sqlite", feature = "http"))]
use std::collections::HashMap;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

#[cfg(feature = "http")]
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct ApiMountKey {
    url: String,
    branch: String,
    token_env: Option<String>,
}

/// Unified workspace store routing reads and writes seamlessly across mixed `fs`, `sqlite`,
/// and `api` (HTTP) mounts declared in `artifacts.yml`, or operating directly over a
/// standalone SQLite database or HTTP API endpoint.
#[derive(Debug, Clone)]
pub struct WorkspaceStore {
    fs: Option<FsStore>,
    config: Option<WorkspaceConfig>,
    workspace_root: Option<PathBuf>,
    #[cfg(feature = "sqlite")]
    sqlite_mounts: HashMap<PathBuf, SqliteStore>,
    #[cfg(feature = "sqlite")]
    blob_sqlite: Option<SqliteStore>,
    #[cfg(feature = "sqlite")]
    standalone_sqlite: Option<SqliteStore>,
    #[cfg(feature = "http")]
    http_mounts: HashMap<ApiMountKey, HttpStore>,
    #[cfg(feature = "http")]
    blob_http: Option<HttpStore>,
    #[cfg(feature = "http")]
    standalone_http: Option<HttpStore>,
}

impl WorkspaceStore {
    pub fn from_config_file(config_path: &Path) -> Result<Self, StoreError> {
        let config = WorkspaceConfig::load(config_path).map_err(StoreError::Invalid)?;
        let root = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let fs = FsStore::from_config_file(config_path)?;
        Self::from_parts(root, config, fs)
    }

    pub fn open(
        workspace_root: impl Into<PathBuf>,
        config: WorkspaceConfig,
    ) -> Result<Self, StoreError> {
        let root = workspace_root.into();
        let fs = FsStore::open(&root, config.clone())?;
        Self::from_parts(root, config, fs)
    }

    pub fn from_fs_store(store: FsStore) -> Self {
        let config = store.config().clone();
        let root = store.workspace_root().to_path_buf();
        Self {
            fs: Some(store),
            config: Some(config),
            workspace_root: Some(root),
            #[cfg(feature = "sqlite")]
            sqlite_mounts: HashMap::new(),
            #[cfg(feature = "sqlite")]
            blob_sqlite: None,
            #[cfg(feature = "sqlite")]
            standalone_sqlite: None,
            #[cfg(feature = "http")]
            http_mounts: HashMap::new(),
            #[cfg(feature = "http")]
            blob_http: None,
            #[cfg(feature = "http")]
            standalone_http: None,
        }
    }

    #[cfg(feature = "sqlite")]
    pub fn from_sqlite(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let db = SqliteStore::open(path)?;
        Ok(Self::from_sqlite_store(db))
    }

    #[cfg(feature = "sqlite")]
    pub fn from_sqlite_store(store: SqliteStore) -> Self {
        Self {
            fs: None,
            config: None,
            workspace_root: None,
            sqlite_mounts: HashMap::new(),
            blob_sqlite: None,
            standalone_sqlite: Some(store),
            #[cfg(feature = "http")]
            http_mounts: HashMap::new(),
            #[cfg(feature = "http")]
            blob_http: None,
            #[cfg(feature = "http")]
            standalone_http: None,
        }
    }

    #[cfg(feature = "http")]
    pub fn from_http(base_url: impl AsRef<str>, token: Option<String>) -> Result<Self, StoreError> {
        let client = HttpStore::new(base_url, token)?;
        Ok(Self::from_http_store(client))
    }

    #[cfg(feature = "http")]
    pub fn from_http_store(store: HttpStore) -> Self {
        Self {
            fs: None,
            config: None,
            workspace_root: None,
            #[cfg(feature = "sqlite")]
            sqlite_mounts: HashMap::new(),
            #[cfg(feature = "sqlite")]
            blob_sqlite: None,
            #[cfg(feature = "sqlite")]
            standalone_sqlite: None,
            http_mounts: HashMap::new(),
            blob_http: None,
            standalone_http: Some(store),
        }
    }

    fn from_parts(root: PathBuf, config: WorkspaceConfig, fs: FsStore) -> Result<Self, StoreError> {
        if let Some(blobs) = &config.blobs {
            match blobs.backend.as_str() {
                "fs" => {}
                "sqlite" => {
                    #[cfg(not(feature = "sqlite"))]
                    return Err(StoreError::Invalid(
                        "blobs backend 'sqlite' requires the 'sqlite' feature".into(),
                    ));
                }
                "api" => {
                    #[cfg(not(feature = "http"))]
                    return Err(StoreError::Invalid(
                        "blobs backend 'api' requires the 'http' feature".into(),
                    ));
                }
                other => {
                    return Err(StoreError::Invalid(format!(
                        "blobs uses unsupported backend '{other}'"
                    )));
                }
            }
        }

        for m in &config.mounts {
            match m.backend.as_str() {
                "fs" => {}
                "sqlite" => {
                    #[cfg(not(feature = "sqlite"))]
                    return Err(StoreError::Invalid(format!(
                        "mount '{}' uses backend 'sqlite', which requires the 'sqlite' feature",
                        m.match_spec
                    )));
                }
                "api" => {
                    #[cfg(not(feature = "http"))]
                    return Err(StoreError::Invalid(format!(
                        "mount '{}' uses backend 'api', which requires the 'http' feature",
                        m.match_spec
                    )));
                }
                other => {
                    return Err(StoreError::Invalid(format!(
                        "mount '{}' uses unsupported backend '{other}'",
                        m.match_spec
                    )));
                }
            }
        }

        #[cfg(feature = "sqlite")]
        let (sqlite_mounts, blob_sqlite) = {
            let mut mounts: HashMap<PathBuf, SqliteStore> = HashMap::new();
            for m in &config.mounts {
                if m.backend == "sqlite" {
                    let rel = m.file.as_deref().ok_or_else(|| {
                        StoreError::Invalid(format!(
                            "mount '{}' (sqlite) requires 'file'",
                            m.match_spec
                        ))
                    })?;
                    let db_path = normalize_lexical_path(&root.join(rel));
                    if let std::collections::hash_map::Entry::Vacant(e) = mounts.entry(db_path) {
                        let db = SqliteStore::open(e.key())?;
                        e.insert(db);
                    }
                }
            }

            let blob_db = if let Some(blob_path) = config.blob_sqlite_file(&root) {
                let norm = normalize_lexical_path(&blob_path);
                if let Some(existing) = mounts.get(&norm) {
                    Some(existing.clone())
                } else {
                    Some(SqliteStore::open(&norm)?)
                }
            } else {
                None
            };

            // Mirror FS definitions into SQLite mounts so FTS/FK indexes & branch merges stay aware.
            if !mounts.is_empty() {
                let fs_defs = fs.list_defs()?;
                for db in mounts.values() {
                    for def in &fs_defs {
                        if db
                            .get_def(&def.namespace, &def.name, def.version)?
                            .is_none()
                        {
                            db.put_def(def)?;
                        }
                    }
                }
            }
            (mounts, blob_db)
        };

        #[cfg(feature = "http")]
        let (http_mounts, blob_http) = {
            let mut mounts: HashMap<ApiMountKey, HttpStore> = HashMap::new();
            for m in &config.mounts {
                if m.backend == "api" {
                    let raw_url = m.url.as_deref().ok_or_else(|| {
                        StoreError::Invalid(format!(
                            "mount '{}' (api) requires 'url'",
                            m.match_spec
                        ))
                    })?;
                    let url = validate_base_url(raw_url)?;
                    let branch = m.branch.clone().unwrap_or_else(|| "main".to_string());
                    let key = ApiMountKey {
                        url: url.clone(),
                        branch: branch.clone(),
                        token_env: m.token_env.clone(),
                    };
                    if let std::collections::hash_map::Entry::Vacant(e) = mounts.entry(key) {
                        let token = m
                            .token_env
                            .as_deref()
                            .and_then(|var| std::env::var(var).ok());
                        let mut client = HttpStore::new(&url, token)?;
                        if branch != "main" {
                            client = client.with_branch(&branch)?;
                        }
                        e.insert(client);
                    }
                }
            }

            let blob_client = if let Some((raw_url, token_env)) = config.blob_api_config() {
                let url = validate_base_url(raw_url)?;
                let key = ApiMountKey {
                    url: url.clone(),
                    branch: "main".to_string(),
                    token_env: token_env.map(str::to_string),
                };
                if let Some(existing) = mounts.get(&key) {
                    Some(existing.clone())
                } else {
                    let token = token_env.and_then(|var| std::env::var(var).ok());
                    Some(HttpStore::new(&url, token)?)
                }
            } else {
                None
            };
            (mounts, blob_client)
        };

        Ok(Self {
            fs: Some(fs),
            config: Some(config),
            workspace_root: Some(root),
            #[cfg(feature = "sqlite")]
            sqlite_mounts,
            #[cfg(feature = "sqlite")]
            blob_sqlite,
            #[cfg(feature = "sqlite")]
            standalone_sqlite: None,
            #[cfg(feature = "http")]
            http_mounts,
            #[cfg(feature = "http")]
            blob_http,
            #[cfg(feature = "http")]
            standalone_http: None,
        })
    }

    pub fn workspace_root(&self) -> Option<&Path> {
        self.workspace_root.as_deref()
    }

    pub fn config(&self) -> Option<&WorkspaceConfig> {
        self.config.as_ref()
    }

    pub fn has_sqlite(&self) -> bool {
        #[cfg(feature = "sqlite")]
        {
            self.standalone_sqlite.is_some() || !self.sqlite_mounts.is_empty()
        }
        #[cfg(not(feature = "sqlite"))]
        {
            false
        }
    }

    pub fn has_api(&self) -> bool {
        #[cfg(feature = "http")]
        {
            self.standalone_http.is_some() || !self.http_mounts.is_empty()
        }
        #[cfg(not(feature = "http"))]
        {
            false
        }
    }

    pub fn with_branch(&self, branch: &str) -> Result<Self, StoreError> {
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.standalone_sqlite {
            return Ok(Self::from_sqlite_store(db.with_branch(branch)?));
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.standalone_http {
            return Ok(Self::from_http_store(api.with_branch(branch)?));
        }

        let has_branchable = self.has_sqlite() || self.has_api();
        if !has_branchable {
            if branch == "main" {
                return Ok(self.clone());
            }
            return Err(StoreError::Invalid(
                "branches require a sqlite or api backend".into(),
            ));
        }

        #[cfg(feature = "sqlite")]
        let next_sqlite = {
            let mut m = HashMap::with_capacity(self.sqlite_mounts.len());
            for (path, db) in &self.sqlite_mounts {
                m.insert(path.clone(), db.with_branch(branch)?);
            }
            m
        };

        #[cfg(feature = "http")]
        let next_http = {
            let mut m = HashMap::with_capacity(self.http_mounts.len());
            for (key, api) in &self.http_mounts {
                m.insert(key.clone(), api.with_branch(branch)?);
            }
            m
        };

        Ok(Self {
            fs: self.fs.clone(),
            config: self.config.clone(),
            workspace_root: self.workspace_root.clone(),
            #[cfg(feature = "sqlite")]
            sqlite_mounts: next_sqlite,
            #[cfg(feature = "sqlite")]
            blob_sqlite: self.blob_sqlite.clone(),
            #[cfg(feature = "sqlite")]
            standalone_sqlite: None,
            #[cfg(feature = "http")]
            http_mounts: next_http,
            #[cfg(feature = "http")]
            blob_http: self.blob_http.clone(),
            #[cfg(feature = "http")]
            standalone_http: None,
        })
    }

    #[cfg(feature = "sqlite")]
    fn sorted_sqlite_entries(&self) -> Vec<(&PathBuf, &SqliteStore)> {
        let mut pairs: Vec<(&PathBuf, &SqliteStore)> = self.sqlite_mounts.iter().collect();
        pairs.sort_by(|a, b| a.0.cmp(b.0));
        pairs
    }

    #[cfg(feature = "sqlite")]
    fn sorted_sqlite_stores(&self) -> Vec<&SqliteStore> {
        if let Some(db) = &self.standalone_sqlite {
            return vec![db];
        }
        self.sorted_sqlite_entries()
            .into_iter()
            .map(|(_, db)| db)
            .collect()
    }

    #[cfg(feature = "sqlite")]
    fn sqlite_mount_path(&self, mount: &crate::config::MountConfig) -> Option<PathBuf> {
        let rel = mount.file.as_deref()?;
        let root = self
            .workspace_root
            .as_deref()
            .unwrap_or_else(|| Path::new("."));
        Some(normalize_lexical_path(&root.join(rel)))
    }

    #[cfg(feature = "sqlite")]
    fn sqlite_for_mount_file(&self, rel_file: &str) -> Result<&SqliteStore, StoreError> {
        let root = self
            .workspace_root
            .as_deref()
            .unwrap_or_else(|| Path::new("."));
        let full = normalize_lexical_path(&root.join(rel_file));
        self.sqlite_mounts.get(&full).ok_or_else(|| {
            StoreError::Invalid(format!(
                "sqlite store '{}' is not initialized in workspace",
                full.display()
            ))
        })
    }

    #[cfg(feature = "http")]
    fn sorted_http_entries(&self) -> Vec<(&ApiMountKey, &HttpStore)> {
        let mut pairs: Vec<(&ApiMountKey, &HttpStore)> = self.http_mounts.iter().collect();
        pairs.sort_by(|a, b| a.0.cmp(b.0));
        pairs
    }

    #[cfg(feature = "http")]
    fn unique_http_servers(&self) -> Vec<&HttpStore> {
        if let Some(api) = &self.standalone_http {
            return vec![api];
        }
        let mut pairs: Vec<(&ApiMountKey, &HttpStore)> = self.http_mounts.iter().collect();
        pairs.sort_by(|a, b| {
            (
                &a.0.url,
                &a.0.token_env,
                a.1.branch() != "main",
                a.1.branch(),
            )
                .cmp(&(
                    &b.0.url,
                    &b.0.token_env,
                    b.1.branch() != "main",
                    b.1.branch(),
                ))
        });
        let mut seen: HashSet<(&str, Option<&str>)> = HashSet::new();
        let mut out = Vec::new();
        for (k, api) in pairs {
            if seen.insert((k.url.as_str(), k.token_env.as_deref())) {
                out.push(api);
            }
        }
        out
    }

    #[cfg(feature = "http")]
    fn unique_http_branch_stores(&self) -> Vec<&HttpStore> {
        if let Some(api) = &self.standalone_http {
            return vec![api];
        }
        let mut seen: HashSet<(&str, &str, Option<&str>)> = HashSet::new();
        let mut out = Vec::new();
        for (k, api) in self.sorted_http_entries() {
            if seen.insert((k.url.as_str(), api.branch(), k.token_env.as_deref())) {
                out.push(api);
            }
        }
        out
    }

    #[cfg(feature = "http")]
    fn api_mount_key(&self, mount: &crate::config::MountConfig) -> Option<ApiMountKey> {
        let raw_url = mount.url.as_deref()?;
        let url = validate_base_url(raw_url).ok()?;
        let branch = mount.branch.clone().unwrap_or_else(|| "main".to_string());
        Some(ApiMountKey {
            url,
            branch,
            token_env: mount.token_env.clone(),
        })
    }

    #[cfg(feature = "http")]
    fn http_for_mount(&self, mount: &crate::config::MountConfig) -> Result<&HttpStore, StoreError> {
        let raw_url = mount.url.as_deref().ok_or_else(|| {
            StoreError::Invalid(format!("mount '{}' (api) requires 'url'", mount.match_spec))
        })?;
        let url = validate_base_url(raw_url)?;
        let branch = mount.branch.clone().unwrap_or_else(|| "main".to_string());
        let key = ApiMountKey {
            url: url.clone(),
            branch,
            token_env: mount.token_env.clone(),
        };
        self.http_mounts.get(&key).ok_or_else(|| {
            StoreError::Invalid(format!(
                "api store '{}' is not initialized in workspace",
                url
            ))
        })
    }

    fn has_fs_mounts(&self) -> bool {
        self.config
            .as_ref()
            .is_some_and(|c| c.mounts.iter().any(|m| m.backend == "fs"))
    }

    fn fs_owns(&self, ns: &str, shape_name: &str) -> bool {
        self.config.as_ref().is_none_or(|cfg| {
            cfg.resolve_mount(ns, shape_name)
                .is_some_and(|m| m.backend == "fs")
        })
    }

    #[cfg(feature = "sqlite")]
    fn sqlite_owns(&self, db_path: &Path, ns: &str, shape_name: &str) -> bool {
        self.config.as_ref().is_none_or(|cfg| {
            cfg.resolve_mount(ns, shape_name).is_some_and(|m| {
                m.backend == "sqlite" && self.sqlite_mount_path(m).as_deref() == Some(db_path)
            })
        })
    }

    #[cfg(feature = "http")]
    fn http_owns(&self, api_key: &ApiMountKey, ns: &str, shape_name: &str) -> bool {
        self.config.as_ref().is_none_or(|cfg| {
            cfg.resolve_mount(ns, shape_name).is_some_and(|m| {
                m.backend == "api" && self.api_mount_key(m).as_ref() == Some(api_key)
            })
        })
    }
}

impl ArtifactStore for WorkspaceStore {
    fn list_meta(&self, namespace: Option<&str>) -> Result<Vec<ArtifactMeta>, StoreError> {
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.standalone_sqlite {
            return db.list_meta(namespace);
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.standalone_http {
            return api.list_meta(namespace);
        }

        let mut by_key: BTreeMap<String, ArtifactMeta> = BTreeMap::new();
        if let Some(fs) = &self.fs
            && self.has_fs_mounts()
        {
            for meta in fs.list_meta(namespace)? {
                let (ns, shape_name) = shape_ns_and_name(&meta.shape, meta.key.namespace());
                if self.fs_owns(ns, shape_name) {
                    by_key.insert(meta.key.to_string(), meta);
                }
            }
        }
        #[cfg(feature = "sqlite")]
        for (db_path, db) in self.sorted_sqlite_entries() {
            for meta in db.list_meta(namespace)? {
                let (ns, shape_name) = shape_ns_and_name(&meta.shape, meta.key.namespace());
                if self.sqlite_owns(db_path, ns, shape_name) {
                    by_key.entry(meta.key.to_string()).or_insert(meta);
                }
            }
        }
        #[cfg(feature = "http")]
        for (api_key, api) in self.sorted_http_entries() {
            for meta in api.list_meta(namespace)? {
                let (ns, shape_name) = shape_ns_and_name(&meta.shape, meta.key.namespace());
                if self.http_owns(api_key, ns, shape_name) {
                    by_key.entry(meta.key.to_string()).or_insert(meta);
                }
            }
        }
        Ok(by_key.into_values().collect())
    }

    fn get(&self, key: &CanonicalKey) -> Result<Option<ArtifactRecord>, StoreError> {
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.standalone_sqlite {
            return db.get(key);
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.standalone_http {
            return api.get(key);
        }

        if let Some(fs) = &self.fs
            && self.has_fs_mounts()
            && let Some(rec) = fs.get(key)?
        {
            let ns = rec
                .shape
                .namespace
                .as_deref()
                .unwrap_or(rec.key.namespace());
            if self.fs_owns(ns, &rec.shape.name) {
                return Ok(Some(rec));
            }
        }
        #[cfg(feature = "sqlite")]
        for (db_path, db) in self.sorted_sqlite_entries() {
            if let Some(rec) = db.get(key)? {
                let ns = rec
                    .shape
                    .namespace
                    .as_deref()
                    .unwrap_or(rec.key.namespace());
                if self.sqlite_owns(db_path, ns, &rec.shape.name) {
                    return Ok(Some(rec));
                }
            }
        }
        #[cfg(feature = "http")]
        for (api_key, api) in self.sorted_http_entries() {
            if let Some(rec) = api.get(key)? {
                let ns = rec
                    .shape
                    .namespace
                    .as_deref()
                    .unwrap_or(rec.key.namespace());
                if self.http_owns(api_key, ns, &rec.shape.name) {
                    return Ok(Some(rec));
                }
            }
        }
        Ok(None)
    }

    fn put(
        &self,
        record: &ArtifactRecord,
        expected_rev: Option<&str>,
    ) -> Result<String, StoreError> {
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.standalone_sqlite {
            return db.put(record, expected_rev);
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.standalone_http {
            return api.put(record, expected_rev);
        }

        let cfg = self
            .config
            .as_ref()
            .ok_or_else(|| StoreError::Invalid("workspace has no mount configuration".into()))?;
        let ns = record
            .shape
            .namespace
            .as_deref()
            .unwrap_or(record.key.namespace());
        let mount = cfg.resolve_mount(ns, &record.shape.name).ok_or_else(|| {
            StoreError::Invalid(format!(
                "no mount configured for '{}/{}'",
                ns, record.shape.name
            ))
        })?;

        match mount.backend.as_str() {
            "fs" => {
                let fs = self
                    .fs
                    .as_ref()
                    .ok_or_else(|| StoreError::Invalid("fs backend not available".into()))?;
                fs.put(record, expected_rev)
            }
            #[cfg(feature = "sqlite")]
            "sqlite" => {
                let rel = mount.file.as_deref().ok_or_else(|| {
                    StoreError::Invalid(format!(
                        "mount '{}' (sqlite) requires 'file'",
                        mount.match_spec
                    ))
                })?;
                let db = self.sqlite_for_mount_file(rel)?;
                // Ensure the record's definition is present in SQLite so derived links stay accurate.
                if let Some(fs) = &self.fs
                    && let Some(def) = fs.get_def(ns, &record.shape.name, record.shape.version)?
                    && db
                        .get_def(ns, &record.shape.name, record.shape.version)?
                        .is_none()
                {
                    db.put_def(&def)?;
                }
                db.put(record, expected_rev)
            }
            #[cfg(feature = "http")]
            "api" => {
                let api = self.http_for_mount(mount)?;
                // Mirror the record's definition into the remote API mount when defined locally.
                if let Some(fs) = &self.fs
                    && let Some(def) = fs.get_def(ns, &record.shape.name, record.shape.version)?
                    && api
                        .get_def(ns, &record.shape.name, record.shape.version)?
                        .is_none()
                {
                    api.put_def(&def)?;
                }
                api.put(record, expected_rev)
            }
            other => Err(StoreError::Invalid(format!(
                "mount '{}' uses unsupported backend '{other}'",
                mount.match_spec
            ))),
        }
    }

    fn delete(&self, key: &CanonicalKey, expected_rev: Option<&str>) -> Result<(), StoreError> {
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.standalone_sqlite {
            return db.delete(key, expected_rev);
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.standalone_http {
            return api.delete(key, expected_rev);
        }

        if let Some(fs) = &self.fs
            && self.has_fs_mounts()
            && let Some(rec) = fs.get(key)?
        {
            let ns = rec
                .shape
                .namespace
                .as_deref()
                .unwrap_or(rec.key.namespace());
            if self.fs_owns(ns, &rec.shape.name) {
                return fs.delete(key, expected_rev);
            }
        }
        #[cfg(feature = "sqlite")]
        for (db_path, db) in self.sorted_sqlite_entries() {
            if let Some(rec) = db.get(key)? {
                let ns = rec
                    .shape
                    .namespace
                    .as_deref()
                    .unwrap_or(rec.key.namespace());
                if self.sqlite_owns(db_path, ns, &rec.shape.name) {
                    return db.delete(key, expected_rev);
                }
            }
        }
        #[cfg(feature = "http")]
        for (api_key, api) in self.sorted_http_entries() {
            if let Some(rec) = api.get(key)? {
                let ns = rec
                    .shape
                    .namespace
                    .as_deref()
                    .unwrap_or(rec.key.namespace());
                if self.http_owns(api_key, ns, &rec.shape.name) {
                    return api.delete(key, expected_rev);
                }
            }
        }
        Err(StoreError::NotFound(key.to_string()))
    }

    fn list_defs(&self) -> Result<Vec<ArtifactDefinition>, StoreError> {
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.standalone_sqlite {
            return db.list_defs();
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.standalone_http {
            return api.list_defs();
        }

        let mut by_key: BTreeMap<(String, String, u32), ArtifactDefinition> = BTreeMap::new();
        if let Some(fs) = &self.fs {
            for def in fs.list_defs()? {
                by_key.insert((def.namespace.clone(), def.name.clone(), def.version), def);
            }
        }
        #[cfg(feature = "sqlite")]
        for db in self.sorted_sqlite_stores() {
            for def in db.list_defs()? {
                by_key
                    .entry((def.namespace.clone(), def.name.clone(), def.version))
                    .or_insert(def);
            }
        }
        #[cfg(feature = "http")]
        for api in self.unique_http_servers() {
            for def in api.list_defs()? {
                by_key
                    .entry((def.namespace.clone(), def.name.clone(), def.version))
                    .or_insert(def);
            }
        }
        Ok(by_key.into_values().collect())
    }

    fn get_def(
        &self,
        ns: &str,
        name: &str,
        ver: u32,
    ) -> Result<Option<ArtifactDefinition>, StoreError> {
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.standalone_sqlite {
            return db.get_def(ns, name, ver);
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.standalone_http {
            return api.get_def(ns, name, ver);
        }
        if let Some(fs) = &self.fs
            && let Some(def) = fs.get_def(ns, name, ver)?
        {
            return Ok(Some(def));
        }
        #[cfg(feature = "sqlite")]
        for db in self.sorted_sqlite_stores() {
            if let Some(def) = db.get_def(ns, name, ver)? {
                return Ok(Some(def));
            }
        }
        #[cfg(feature = "http")]
        for api in self.unique_http_servers() {
            if let Some(def) = api.get_def(ns, name, ver)? {
                return Ok(Some(def));
            }
        }
        Ok(None)
    }

    fn put_def(&self, def: &ArtifactDefinition) -> Result<(), StoreError> {
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.standalone_sqlite {
            return db.put_def(def);
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.standalone_http {
            return api.put_def(def);
        }

        let has_fs_defs = self
            .config
            .as_ref()
            .is_some_and(|c| !c.definitions.is_empty());

        if has_fs_defs {
            let fs = self
                .fs
                .as_ref()
                .ok_or_else(|| StoreError::Invalid("fs backend not available".into()))?;
            fs.put_def(def)?;
            #[cfg(feature = "sqlite")]
            for db in self.sorted_sqlite_stores() {
                if db
                    .get_def(&def.namespace, &def.name, def.version)?
                    .is_none()
                {
                    db.put_def(def)?;
                }
            }
            #[cfg(feature = "http")]
            for api in self.unique_http_servers() {
                if api
                    .get_def(&def.namespace, &def.name, def.version)?
                    .is_none()
                {
                    api.put_def(def)?;
                }
            }
            return Ok(());
        }

        def.validate_self().map_err(StoreError::Invalid)?;

        #[cfg(feature = "sqlite")]
        let sqlite_stores = self.sorted_sqlite_stores();
        #[cfg(feature = "http")]
        let http_servers = self.unique_http_servers();

        // Check existence across all target backends before mutating any store.
        #[cfg(feature = "sqlite")]
        for db in &sqlite_stores {
            if db
                .get_def(&def.namespace, &def.name, def.version)?
                .is_some()
            {
                return Err(StoreError::Invalid(format!(
                    "immutable definition '{}' already exists",
                    def.shape_ref()
                )));
            }
        }
        #[cfg(feature = "http")]
        for api in &http_servers {
            if api
                .get_def(&def.namespace, &def.name, def.version)?
                .is_some()
            {
                return Err(StoreError::Invalid(format!(
                    "immutable definition '{}' already exists",
                    def.shape_ref()
                )));
            }
        }

        #[allow(unused_mut)]
        let mut wrote_any = false;
        #[cfg(feature = "sqlite")]
        for db in sqlite_stores {
            db.put_def(def)?;
            wrote_any = true;
        }
        #[cfg(feature = "http")]
        for api in http_servers {
            api.put_def(def)?;
            wrote_any = true;
        }

        if wrote_any {
            Ok(())
        } else {
            Err(StoreError::Invalid(
                "no definitions directory, sqlite store, or api mount configured".into(),
            ))
        }
    }

    fn put_blob(&self, bytes: &[u8], mime: &str) -> Result<BlobMeta, StoreError> {
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.standalone_sqlite {
            return db.put_blob(bytes, mime);
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.standalone_http {
            return api.put_blob(bytes, mime);
        }
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.blob_sqlite {
            return db.put_blob(bytes, mime);
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.blob_http {
            return api.put_blob(bytes, mime);
        }
        let fs = self
            .fs
            .as_ref()
            .ok_or_else(|| StoreError::Invalid("no blob backend configured".into()))?;
        fs.put_blob(bytes, mime)
    }

    fn get_blob(&self, digest: &str) -> Result<Option<(BlobMeta, Vec<u8>)>, StoreError> {
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.standalone_sqlite {
            return db.get_blob(digest);
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.standalone_http {
            return api.get_blob(digest);
        }
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.blob_sqlite {
            return db.get_blob(digest);
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.blob_http {
            return api.get_blob(digest);
        }
        let fs = self
            .fs
            .as_ref()
            .ok_or_else(|| StoreError::Invalid("no blob backend configured".into()))?;
        fs.get_blob(digest)
    }
}

impl BlobInventory for WorkspaceStore {
    fn list_blobs(&self) -> Result<Vec<BlobMeta>, StoreError> {
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.standalone_sqlite {
            return db.list_blobs();
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.standalone_http {
            return api.list_blobs();
        }
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.blob_sqlite {
            return db.list_blobs();
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.blob_http {
            return api.list_blobs();
        }
        let fs = self
            .fs
            .as_ref()
            .ok_or_else(|| StoreError::Invalid("no blob backend configured".into()))?;
        fs.list_blobs()
    }

    fn gc_blobs(&self, referenced: &HashSet<String>) -> Result<Vec<String>, StoreError> {
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.standalone_sqlite {
            return db.gc_blobs(referenced);
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.standalone_http {
            return api.gc_blobs(referenced);
        }
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.blob_sqlite {
            return db.gc_blobs(referenced);
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.blob_http {
            return api.gc_blobs(referenced);
        }
        let fs = self
            .fs
            .as_ref()
            .ok_or_else(|| StoreError::Invalid("no blob backend configured".into()))?;
        fs.gc_blobs(referenced)
    }
}

impl QueryBackend for WorkspaceStore {
    fn search_native(&self, query: &Query) -> Result<Vec<SearchHit>, StoreError> {
        #[cfg(feature = "sqlite")]
        {
            if let Some(db) = &self.standalone_sqlite {
                return db.search_native(query);
            }
            if !self.has_fs_mounts()
                && !self.has_api()
                && self.sqlite_mounts.len() == 1
                && self
                    .config
                    .as_ref()
                    .is_none_or(|c| c.mounts.len() == 1 && c.mounts[0].match_spec == "*")
            {
                let db = self.sqlite_mounts.values().next().unwrap();
                return db.search_native(query);
            }
        }
        #[cfg(feature = "http")]
        {
            if let Some(api) = &self.standalone_http {
                return api.search_native(query);
            }
            if !self.has_fs_mounts()
                && !self.has_sqlite()
                && self.http_mounts.len() == 1
                && self.config.as_ref().is_none_or(|c| {
                    c.definitions.is_empty() && c.mounts.len() == 1 && c.mounts[0].match_spec == "*"
                })
            {
                let api = self.http_mounts.values().next().unwrap();
                return api.search_native(query);
            }
        }
        let mut reg = DefinitionRegistry::new();
        for def in self.list_defs()? {
            reg.register(def).map_err(StoreError::Invalid)?;
        }
        let metas = self.list_meta(None)?;
        let mut records = Vec::with_capacity(metas.len());
        for m in metas {
            if let Some(r) = self.get(&m.key)? {
                records.push(r);
            }
        }
        Ok(search_records(&reg, &records, query))
    }

    fn links_native(
        &self,
        root_id: &str,
        direction: LinkDirection,
        max_depth: usize,
    ) -> Result<LinkGraph, StoreError> {
        #[cfg(feature = "sqlite")]
        {
            if let Some(db) = &self.standalone_sqlite {
                return db.links_native(root_id, direction, max_depth);
            }
            if !self.has_fs_mounts()
                && !self.has_api()
                && self.sqlite_mounts.len() == 1
                && self
                    .config
                    .as_ref()
                    .is_none_or(|c| c.mounts.len() == 1 && c.mounts[0].match_spec == "*")
            {
                let db = self.sqlite_mounts.values().next().unwrap();
                return db.links_native(root_id, direction, max_depth);
            }
        }
        #[cfg(feature = "http")]
        {
            if let Some(api) = &self.standalone_http {
                return api.links_native(root_id, direction, max_depth);
            }
            if !self.has_fs_mounts()
                && !self.has_sqlite()
                && self.http_mounts.len() == 1
                && self.config.as_ref().is_none_or(|c| {
                    c.definitions.is_empty() && c.mounts.len() == 1 && c.mounts[0].match_spec == "*"
                })
            {
                let api = self.http_mounts.values().next().unwrap();
                return api.links_native(root_id, direction, max_depth);
            }
        }
        let mut reg = DefinitionRegistry::new();
        for def in self.list_defs()? {
            reg.register(def).map_err(StoreError::Invalid)?;
        }
        let metas = self.list_meta(None)?;
        let mut records = Vec::with_capacity(metas.len());
        for m in metas {
            if let Some(r) = self.get(&m.key)? {
                records.push(r);
            }
        }
        Ok(traverse_links(
            &reg, &records, root_id, direction, max_depth,
        ))
    }
}

impl RevisionLog for WorkspaceStore {
    fn log(&self, key: &CanonicalKey) -> Result<Vec<RevisionEntry>, StoreError> {
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.standalone_sqlite {
            return db.log(key);
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.standalone_http {
            return api.log(key);
        }

        // If an FS mount currently owns the live record, do not leak stale history from other backends.
        if let Some(fs) = &self.fs
            && self.has_fs_mounts()
            && let Some(rec) = fs.get(key)?
        {
            let ns = rec
                .shape
                .namespace
                .as_deref()
                .unwrap_or(rec.key.namespace());
            if self.fs_owns(ns, &rec.shape.name) {
                return Err(StoreError::Invalid(format!(
                    "revision log for '{key}' requires a sqlite or api-backed mount"
                )));
            }
        }

        // Prefer the mount that currently owns the live record.
        #[cfg(feature = "sqlite")]
        for (db_path, db) in self.sorted_sqlite_entries() {
            if let Some(rec) = db.get(key)? {
                let ns = rec
                    .shape
                    .namespace
                    .as_deref()
                    .unwrap_or(rec.key.namespace());
                if self.sqlite_owns(db_path, ns, &rec.shape.name) {
                    return db.log(key);
                }
            }
        }
        #[cfg(feature = "http")]
        for (api_key, api) in self.sorted_http_entries() {
            if let Some(rec) = api.get(key)? {
                let ns = rec
                    .shape
                    .namespace
                    .as_deref()
                    .unwrap_or(rec.key.namespace());
                if self.http_owns(api_key, ns, &rec.shape.name) {
                    return api.log(key);
                }
            }
        }

        // Fallback for deleted records whose history still resides in an owning tracked mount.
        #[cfg(feature = "sqlite")]
        for (db_path, db) in self.sorted_sqlite_entries() {
            let entries = db.log(key)?;
            if let Some(latest) = entries.first()
                && let Some(snap) = db.get_at(key, &latest.rev)?
            {
                let ns = snap
                    .shape
                    .namespace
                    .as_deref()
                    .unwrap_or(snap.key.namespace());
                if self.sqlite_owns(db_path, ns, &snap.shape.name) {
                    return Ok(entries);
                }
            }
        }
        #[cfg(feature = "http")]
        for (api_key, api) in self.sorted_http_entries() {
            let entries = api.log(key)?;
            if let Some(latest) = entries.first()
                && let Some(snap) = api.get_at(key, &latest.rev)?
            {
                let ns = snap
                    .shape
                    .namespace
                    .as_deref()
                    .unwrap_or(snap.key.namespace());
                if self.http_owns(api_key, ns, &snap.shape.name) {
                    return Ok(entries);
                }
            }
        }

        if (self.has_sqlite() || self.has_api()) && !self.has_fs_mounts() {
            return Ok(Vec::new());
        }
        Err(StoreError::Invalid(format!(
            "revision log for '{key}' requires a sqlite or api-backed mount"
        )))
    }

    fn get_at(&self, key: &CanonicalKey, rev: &str) -> Result<Option<ArtifactRecord>, StoreError> {
        let _ = rev;
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.standalone_sqlite {
            return db.get_at(key, rev);
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.standalone_http {
            return api.get_at(key, rev);
        }

        // If an FS mount currently owns the live record, do not leak stale snapshots from other backends.
        if let Some(fs) = &self.fs
            && self.has_fs_mounts()
            && let Some(rec) = fs.get(key)?
        {
            let ns = rec
                .shape
                .namespace
                .as_deref()
                .unwrap_or(rec.key.namespace());
            if self.fs_owns(ns, &rec.shape.name) {
                return Err(StoreError::Invalid(format!(
                    "point-in-time read for '{key}' requires a sqlite or api-backed mount"
                )));
            }
        }

        // Prefer the mount that currently owns the live record.
        #[cfg(feature = "sqlite")]
        for (db_path, db) in self.sorted_sqlite_entries() {
            if let Some(rec) = db.get(key)? {
                let ns = rec
                    .shape
                    .namespace
                    .as_deref()
                    .unwrap_or(rec.key.namespace());
                if self.sqlite_owns(db_path, ns, &rec.shape.name) {
                    return db.get_at(key, rev);
                }
            }
        }
        #[cfg(feature = "http")]
        for (api_key, api) in self.sorted_http_entries() {
            if let Some(rec) = api.get(key)? {
                let ns = rec
                    .shape
                    .namespace
                    .as_deref()
                    .unwrap_or(rec.key.namespace());
                if self.http_owns(api_key, ns, &rec.shape.name) {
                    return api.get_at(key, rev);
                }
            }
        }

        #[allow(unused_mut)]
        let mut found_in_tracked = false;
        #[cfg(feature = "sqlite")]
        for (db_path, db) in self.sorted_sqlite_entries() {
            if let Some(rec) = db.get_at(key, rev)? {
                let ns = rec
                    .shape
                    .namespace
                    .as_deref()
                    .unwrap_or(rec.key.namespace());
                if self.sqlite_owns(db_path, ns, &rec.shape.name) {
                    return Ok(Some(rec));
                }
            }
            if let Some(latest) = db.log(key)?.first()
                && let Some(snap) = db.get_at(key, &latest.rev)?
            {
                let ns = snap
                    .shape
                    .namespace
                    .as_deref()
                    .unwrap_or(snap.key.namespace());
                if self.sqlite_owns(db_path, ns, &snap.shape.name) {
                    found_in_tracked = true;
                }
            }
        }
        #[cfg(feature = "http")]
        for (api_key, api) in self.sorted_http_entries() {
            if let Some(rec) = api.get_at(key, rev)? {
                let ns = rec
                    .shape
                    .namespace
                    .as_deref()
                    .unwrap_or(rec.key.namespace());
                if self.http_owns(api_key, ns, &rec.shape.name) {
                    return Ok(Some(rec));
                }
            }
            if let Some(latest) = api.log(key)?.first()
                && let Some(snap) = api.get_at(key, &latest.rev)?
            {
                let ns = snap
                    .shape
                    .namespace
                    .as_deref()
                    .unwrap_or(snap.key.namespace());
                if self.http_owns(api_key, ns, &snap.shape.name) {
                    found_in_tracked = true;
                }
            }
        }

        if found_in_tracked || ((self.has_sqlite() || self.has_api()) && !self.has_fs_mounts()) {
            return Ok(None);
        }
        Err(StoreError::Invalid(format!(
            "point-in-time read for '{key}' requires a sqlite or api-backed mount"
        )))
    }
}

impl BranchableStore for WorkspaceStore {
    fn branch_list(&self) -> Result<Vec<String>, StoreError> {
        #[cfg(feature = "sqlite")]
        if let Some(db) = &self.standalone_sqlite {
            return db.branch_list();
        }
        #[cfg(feature = "http")]
        if let Some(api) = &self.standalone_http {
            return api.branch_list();
        }
        #[cfg(feature = "sqlite")]
        if let Some(first) = self.sorted_sqlite_stores().first() {
            return first.branch_list();
        }
        #[cfg(feature = "http")]
        if let Some(first) = self.unique_http_servers().first() {
            return first.branch_list();
        }
        Err(StoreError::Invalid(
            "branches require a sqlite or api backend".into(),
        ))
    }

    fn branch_create(&self, name: &str, from: Option<&str>) -> Result<(), StoreError> {
        let _ = (name, from);
        #[allow(unused_mut)]
        let mut ran = false;
        #[cfg(feature = "sqlite")]
        for db in self.sorted_sqlite_stores() {
            db.branch_create(name, from)?;
            ran = true;
        }
        #[cfg(feature = "http")]
        for api in self.unique_http_servers() {
            api.branch_create(name, from)?;
            ran = true;
        }
        if ran {
            Ok(())
        } else {
            Err(StoreError::Invalid(
                "branches require a sqlite or api backend".into(),
            ))
        }
    }

    fn branch_diff(&self, branch: &str) -> Result<Vec<RecordDiff>, StoreError> {
        let _ = branch;
        #[allow(unused_mut)]
        let mut ran = false;
        #[allow(unused_mut)]
        let mut diffs: Vec<RecordDiff> = Vec::new();
        #[cfg(feature = "sqlite")]
        for db in self.sorted_sqlite_stores() {
            diffs.extend(db.branch_diff(branch)?);
            ran = true;
        }
        #[cfg(feature = "http")]
        for api in self.unique_http_branch_stores() {
            diffs.extend(api.branch_diff(branch)?);
            ran = true;
        }
        if ran {
            diffs.sort_by(|a, b| a.key.cmp(&b.key));
            Ok(diffs)
        } else {
            Err(StoreError::Invalid(
                "branches require a sqlite or api backend".into(),
            ))
        }
    }

    fn branch_merge(&self, branch: &str) -> Result<Vec<MergeConflict>, StoreError> {
        let _ = branch;
        #[allow(unused_mut)]
        let mut ran = false;
        #[allow(unused_mut)]
        let mut conflicts: Vec<MergeConflict> = Vec::new();
        #[cfg(feature = "sqlite")]
        for db in self.sorted_sqlite_stores() {
            conflicts.extend(db.branch_merge(branch)?);
            ran = true;
        }
        #[cfg(feature = "http")]
        for api in self.unique_http_branch_stores() {
            conflicts.extend(api.branch_merge(branch)?);
            ran = true;
        }
        if ran {
            Ok(conflicts)
        } else {
            Err(StoreError::Invalid(
                "branches require a sqlite or api backend".into(),
            ))
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SyncOptions {
    pub namespace: Option<String>,
    pub delete: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    pub definitions_copied: usize,
    pub definitions_skipped: usize,
    pub records_copied: usize,
    pub records_skipped: usize,
    pub records_deleted: usize,
    pub blobs_copied: usize,
    pub blobs_skipped: usize,
    pub dry_run: bool,
}

/// Synchronizes definitions, blobs, and records cleanly between any two stores (e.g. FS ↔ SQLite).
///
/// Compares logical record content rather than backend-specific rev hashes so repeated syncs
/// between heterogeneous backends (such as Markdown/YAML FS files and SQLite) are idempotent.
pub fn sync_stores<S, D>(src: &S, dst: &D, opts: &SyncOptions) -> Result<SyncReport, StoreError>
where
    S: ArtifactStore + BlobInventory,
    D: ArtifactStore,
{
    let mut report = SyncReport {
        dry_run: opts.dry_run,
        ..SyncReport::default()
    };

    // 1. Definitions
    let src_defs = src.list_defs()?;
    let mut src_reg = DefinitionRegistry::new();
    for def in &src_defs {
        src_reg.register(def.clone()).map_err(StoreError::Invalid)?;
        if let Some(ns) = &opts.namespace
            && def.namespace != *ns
        {
            continue;
        }
        if dst
            .get_def(&def.namespace, &def.name, def.version)?
            .is_none()
        {
            if !opts.dry_run {
                dst.put_def(def)?;
            }
            report.definitions_copied += 1;
        } else {
            report.definitions_skipped += 1;
        }
    }

    // Load source records (filtered by optional namespace).
    let src_metas = src.list_meta(opts.namespace.as_deref())?;
    let mut src_records = Vec::with_capacity(src_metas.len());
    let mut src_keys = HashSet::with_capacity(src_metas.len());
    for meta in &src_metas {
        if let Some(rec) = src.get(&meta.key)? {
            src_keys.insert(rec.key.to_string());
            src_records.push(rec);
        }
    }

    // 2. Blobs (all blobs for full-store sync, or referenced blobs for namespace-scoped sync).
    let blob_digests: Vec<String> = if opts.namespace.is_none() {
        src.list_blobs()?.into_iter().map(|b| b.digest).collect()
    } else {
        let mut refs = HashSet::new();
        for rec in &src_records {
            if let Ok(def) = src_reg.resolve(&rec.shape) {
                for (fname, fspec) in &def.fields {
                    if let Some(val) = rec.fields.get(fname)
                        && let Ok(parsed) = fspec.parsed_type()
                    {
                        collect_blob_digests(&parsed, val, &mut refs);
                    }
                }
            }
        }
        let mut sorted: Vec<String> = refs.into_iter().collect();
        sorted.sort();
        sorted
    };

    for digest in blob_digests {
        if dst.get_blob(&digest)?.is_some() {
            report.blobs_skipped += 1;
            continue;
        }
        if let Some((meta, bytes)) = src.get_blob(&digest)? {
            if !opts.dry_run {
                dst.put_blob(&bytes, &meta.mime)?;
            }
            report.blobs_copied += 1;
        }
    }

    // 3. Optional deletion of destination records absent from source.
    // Runs before upserts so key renames preserving ShortId never collide on UNIQUE (branch, id),
    // and re-reads fresh rev per key so single-file/jsonl collection mounts never self-conflict.
    if opts.delete {
        let dst_metas = dst.list_meta(opts.namespace.as_deref())?;
        for meta in dst_metas {
            if !src_keys.contains(meta.key.as_str()) {
                if !opts.dry_run {
                    if let Some(fresh) = dst.get(&meta.key)? {
                        dst.delete(&meta.key, fresh.rev.as_deref())?;
                        report.records_deleted += 1;
                    }
                } else {
                    report.records_deleted += 1;
                }
            }
        }
    }

    // 4. Records
    for rec in &src_records {
        let existing = dst.get(&rec.key)?;
        if let Some(dst_rec) = &existing
            && records_logically_equal(rec, dst_rec)
        {
            report.records_skipped += 1;
            continue;
        }
        if !opts.dry_run {
            let expected = existing.as_ref().and_then(|r| r.rev.as_deref());
            dst.put(rec, expected)?;
        }
        report.records_copied += 1;
    }

    Ok(report)
}

#[cfg(feature = "sqlite")]
fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

pub(crate) fn canonicalize_value(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut sorted: BTreeMap<&str, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.as_str(), canonicalize_value(v));
            }
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k.to_string(), v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_value).collect()),
        other => other.clone(),
    }
}

fn shape_ns_and_name<'a>(shape: &'a str, fallback_ns: &'a str) -> (&'a str, &'a str) {
    let without_ver = shape.split_once('@').map_or(shape, |(head, _)| head);
    match without_ver.split_once('/') {
        Some((ns, name)) => (ns, name),
        None => (fallback_ns, without_ver),
    }
}

pub(crate) fn records_logically_equal(a: &ArtifactRecord, b: &ArtifactRecord) -> bool {
    a.key == b.key
        && a.id == b.id
        && a.shape == b.shape
        && a.body == b.body
        && canonicalize_value(&Value::Object(a.fields.clone()))
            == canonicalize_value(&Value::Object(b.fields.clone()))
}
