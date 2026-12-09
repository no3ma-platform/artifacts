pub mod blobs;
pub mod fs;
#[cfg(feature = "http")]
pub mod http;
#[cfg(feature = "sqlite")]
pub mod sqlite;
pub mod workspace;

use crate::core::definition::{ArtifactDefinition, DefinitionRegistry, ParsedFieldType};
use crate::core::diff::RecordDiff;
use crate::core::key::{CanonicalKey, ShortId, mint_short_id};
use crate::core::merge::{MergeConflict, preview_post_merge_violations, three_way_merge};
use crate::core::migration::{MigrationKind, migrate_record, plan_migration};
use crate::core::query::{
    LinkDirection, LinkGraph, Query, SearchHit, resolve_ref, search_records, traverse_links,
};
use crate::core::record::{ArtifactRecord, append_section, refresh_wiki_link_labels, set_section};
use crate::core::validate::{CheckReport, Severity, ValidationIssue, check_graph, validate_record};
use crate::store::blobs::{BlobMeta, mime_allowed};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactMeta {
    pub key: CanonicalKey,
    pub id: ShortId,
    pub shape: String,
    pub rev: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    NotFound(String),
    Conflict {
        key: String,
        expected: String,
        actual: String,
    },
    Validation(Vec<ValidationIssue>),
    MergeConflict(Vec<MergeConflict>),
    Io(String),
    Invalid(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(m) => write!(f, "not found: {m}"),
            Self::Conflict {
                key,
                expected,
                actual,
            } => write!(
                f,
                "revision conflict on '{key}': expected {expected}, found {actual}"
            ),
            Self::Validation(issues) => write!(
                f,
                "validation failed ({} issue(s)): {}",
                issues.len(),
                issues
                    .iter()
                    .map(|i| format!("{}: {}", i.code, i.message))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
            Self::MergeConflict(c) => write!(
                f,
                "merge conflict ({}): {}",
                c.len(),
                c.iter()
                    .map(|x| x.path.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::Io(m) => write!(f, "storage io error: {m}"),
            Self::Invalid(m) => write!(f, "invalid operation: {m}"),
        }
    }
}

impl std::error::Error for StoreError {}

/// Minimal 9-method replaceable storage seam implemented by every backend (FS, SQLite, DO, API).
pub trait ArtifactStore {
    fn list_meta(&self, namespace: Option<&str>) -> Result<Vec<ArtifactMeta>, StoreError>;
    fn get(&self, key: &CanonicalKey) -> Result<Option<ArtifactRecord>, StoreError>;
    fn put(
        &self,
        record: &ArtifactRecord,
        expected_rev: Option<&str>,
    ) -> Result<String, StoreError>;
    fn delete(&self, key: &CanonicalKey, expected_rev: Option<&str>) -> Result<(), StoreError>;

    fn list_defs(&self) -> Result<Vec<ArtifactDefinition>, StoreError>;
    fn get_def(
        &self,
        ns: &str,
        name: &str,
        ver: u32,
    ) -> Result<Option<ArtifactDefinition>, StoreError>;
    fn put_def(&self, def: &ArtifactDefinition) -> Result<(), StoreError>;

    fn put_blob(&self, bytes: &[u8], mime: &str) -> Result<BlobMeta, StoreError>;
    fn get_blob(&self, digest: &str) -> Result<Option<(BlobMeta, Vec<u8>)>, StoreError>;
}

/// Optional capability for backends with native search/graph indexes (SQLite FTS5, API).
pub trait QueryBackend {
    fn search_native(&self, query: &Query) -> Result<Vec<SearchHit>, StoreError>;
    fn links_native(
        &self,
        root_id: &str,
        direction: LinkDirection,
        max_depth: usize,
    ) -> Result<LinkGraph, StoreError>;
}

/// Optional capability for backends tracking storage-level revision history (Git, DB changelog).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevisionEntry {
    pub rev: String,
    pub timestamp: Option<String>,
    pub message: Option<String>,
}

pub trait RevisionLog {
    fn log(&self, key: &CanonicalKey) -> Result<Vec<RevisionEntry>, StoreError>;
    fn get_at(&self, key: &CanonicalKey, rev: &str) -> Result<Option<ArtifactRecord>, StoreError>;
}

/// Optional capability for backends that can enumerate and garbage-collect stored blobs.
pub trait BlobInventory {
    fn list_blobs(&self) -> Result<Vec<BlobMeta>, StoreError>;
    fn gc_blobs(&self, referenced: &HashSet<String>) -> Result<Vec<String>, StoreError>;
}

/// Optional capability for backends supporting Dolt-style branch/working-set isolation.
pub trait BranchableStore {
    fn branch_list(&self) -> Result<Vec<String>, StoreError>;
    fn branch_create(&self, name: &str, from: Option<&str>) -> Result<(), StoreError>;
    fn branch_diff(&self, branch: &str) -> Result<Vec<RecordDiff>, StoreError>;
    fn branch_merge(&self, branch: &str) -> Result<Vec<MergeConflict>, StoreError>;
}

#[derive(Debug, Clone, Default)]
pub struct ArtifactPatch {
    pub set_fields: Map<String, Value>,
    pub unset_fields: Vec<String>,
    pub set_sections: Vec<(String, String)>,
    pub append_sections: Vec<(String, String)>,
    pub set_body: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WritePreview {
    pub record: ArtifactRecord,
    pub dry_run: bool,
    pub rev: Option<String>,
    pub refreshed_links: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrateSummary {
    pub migrated: Vec<String>,
    pub semantic_pending: Vec<SemanticMigrationNote>,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticMigrationNote {
    pub key: String,
    pub id: String,
    pub from: u32,
    pub to: u32,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportBundle {
    pub version: u32,
    pub definitions: Vec<ArtifactDefinition>,
    pub records: Vec<ArtifactRecord>,
}

/// Shared core engine sitting above any `ArtifactStore` — runs the single write/merge/validate/FK pipeline.
pub struct ArtifactEngine<S: ArtifactStore> {
    pub store: S,
}

impl<S: ArtifactStore> ArtifactEngine<S> {
    pub fn new(store: S) -> Self {
        Self { store }
    }

    pub fn load_registry(&self) -> Result<DefinitionRegistry, StoreError> {
        let mut reg = DefinitionRegistry::new();
        for def in self.store.list_defs()? {
            reg.register(def).map_err(StoreError::Invalid)?;
        }
        Ok(reg)
    }

    pub fn load_all(&self) -> Result<Vec<ArtifactRecord>, StoreError> {
        let metas = self.store.list_meta(None)?;
        let mut records = Vec::with_capacity(metas.len());
        for m in metas {
            if let Some(rec) = self.store.get(&m.key)? {
                records.push(rec);
            }
        }
        records.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(records)
    }

    pub fn check(&self) -> Result<CheckReport, StoreError> {
        let reg = self.load_registry()?;
        let records = self.load_all()?;
        let mut report = check_graph(&reg, &records);
        for rec in &records {
            for issue in self.validate_record_blobs(&reg, rec)? {
                match issue.severity {
                    Severity::Error => report.errors.push(issue),
                    Severity::Warning => report.warnings.push(issue),
                }
            }
        }
        report.ok = report.errors.is_empty();
        Ok(report)
    }

    pub fn referenced_blobs(&self) -> Result<HashSet<String>, StoreError> {
        let reg = self.load_registry()?;
        let records = self.load_all()?;
        let mut out = HashSet::new();
        for rec in &records {
            if let Ok(def) = reg.resolve(&rec.shape) {
                for (fname, fspec) in &def.fields {
                    if let Some(val) = rec.fields.get(fname)
                        && let Ok(parsed) = fspec.parsed_type()
                    {
                        collect_blob_digests(&parsed, val, &mut out);
                    }
                }
            }
        }
        Ok(out)
    }

    fn validate_record_blobs(
        &self,
        reg: &DefinitionRegistry,
        record: &ArtifactRecord,
    ) -> Result<Vec<ValidationIssue>, StoreError> {
        let mut issues = Vec::new();
        let Ok(def) = reg.resolve(&record.shape) else {
            return Ok(issues);
        };
        for (fname, fspec) in &def.fields {
            let Some(val) = record.fields.get(fname) else {
                continue;
            };
            let Ok(parsed) = fspec.parsed_type() else {
                continue;
            };
            let mut digests = Vec::new();
            collect_typed_blobs(&parsed, val, &mut digests);
            for (digest, allowed_mimes) in digests {
                match self.store.get_blob(&digest) {
                    Ok(Some((meta, _))) => {
                        if !mime_allowed(&meta.mime, &allowed_mimes) {
                            issues.push(ValidationIssue {
                                severity: Severity::Error,
                                key: record.key.to_string(),
                                field: Some(fname.clone()),
                                code: "blob_mime_disallowed".into(),
                                message: format!(
                                    "blob '{digest}' has mime '{}', allowed: {}",
                                    meta.mime,
                                    allowed_mimes.join(", ")
                                ),
                            });
                        }
                    }
                    Ok(None) => issues.push(ValidationIssue {
                        severity: Severity::Error,
                        key: record.key.to_string(),
                        field: Some(fname.clone()),
                        code: "missing_blob".into(),
                        message: format!("referenced blob '{digest}' does not exist in blob store"),
                    }),
                    Err(StoreError::Invalid(_)) => {
                        // Invalid digest format is already reported by pure core `validate_record`.
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(issues)
    }

    pub fn search(&self, query: &Query) -> Result<Vec<SearchHit>, StoreError> {
        let reg = self.load_registry()?;
        let records = self.load_all()?;
        Ok(search_records(&reg, &records, query))
    }

    pub fn links(
        &self,
        reference: &str,
        direction: LinkDirection,
        max_depth: usize,
    ) -> Result<LinkGraph, StoreError> {
        let reg = self.load_registry()?;
        let records = self.load_all()?;
        let target = resolve_ref(&records, reference).map_err(StoreError::NotFound)?;
        Ok(traverse_links(
            &reg,
            &records,
            target.id.as_str(),
            direction,
            max_depth,
        ))
    }

    pub fn resolve(&self, reference: &str) -> Result<ArtifactRecord, StoreError> {
        let records = self.load_all()?;
        resolve_ref(&records, reference)
            .cloned()
            .map_err(StoreError::NotFound)
    }

    /// Creates a new artifact against the latest version of `(namespace, artifact_type)`,
    /// minting a collision-free short-id and checking both schema and graph FK integrity.
    pub fn create(
        &self,
        namespace: &str,
        artifact_type: &str,
        logical_path: Option<&str>,
        mut fields: Map<String, Value>,
        body: Option<String>,
        id_seed: Option<&str>,
    ) -> Result<WritePreview, StoreError> {
        let reg = self.load_registry()?;
        let def = reg
            .latest(namespace, artifact_type)
            .ok_or_else(|| StoreError::NotFound(format!("{namespace}/{artifact_type}")))?;
        let records = self.load_all()?;

        let existing_ids: HashSet<String> =
            records.iter().map(|r| r.id.as_str().to_string()).collect();
        let id =
            mint_short_id(&def.id_prefix, &existing_ids, id_seed).map_err(StoreError::Invalid)?;

        // Fill defaults defined on the schema when omitted.
        for (fname, fspec) in &def.fields {
            if !fields.contains_key(fname)
                && let Some(default_val) = &fspec.default
            {
                fields.insert(fname.clone(), default_val.clone());
            }
        }

        let path_part = match logical_path {
            Some(p) => p.to_string(),
            None => derive_logical_path(def, &fields, &id),
        };
        let key = CanonicalKey::parse(format!("{}/{path_part}", def.namespace))
            .map_err(StoreError::Invalid)?;
        if records.iter().any(|r| r.key == key) {
            return Err(StoreError::Invalid(format!(
                "artifact already exists at key '{key}'"
            )));
        }

        let mut record = ArtifactRecord {
            key,
            shape: def.shape_ref(),
            id,
            fields,
            body,
            rev: None,
        };

        let titles = title_map(&records, Some(&record));
        let refreshed_links = refresh_record_links(&mut record, &titles);

        let mut schema_issues = validate_record(&reg, &record);
        schema_issues.extend(self.validate_record_blobs(&reg, &record)?);
        if !schema_issues.is_empty() {
            return Err(StoreError::Validation(schema_issues));
        }
        let violations = newly_introduced_or_target_violations(
            &reg,
            &records,
            std::slice::from_ref(&record),
            &[],
            Some(record.key.as_str()),
        );
        if !violations.is_empty() {
            return Err(StoreError::Validation(violations));
        }

        let rev = self.store.put(&record, None)?;
        record.rev = Some(rev.clone());
        Ok(WritePreview {
            record,
            dry_run: false,
            rev: Some(rev),
            refreshed_links,
        })
    }

    /// Patches an existing artifact with optional optimistic CAS (`base_rev` / `base_record` 3-way merge),
    /// validating against the record's own declared version and previewing post-merge FK constraints.
    pub fn update(
        &self,
        reference: &str,
        patch: &ArtifactPatch,
        base_rev: Option<&str>,
        base_record: Option<&ArtifactRecord>,
        dry_run: bool,
    ) -> Result<WritePreview, StoreError> {
        let reg = self.load_registry()?;
        let records = self.load_all()?;
        let head = resolve_ref(&records, reference)
            .cloned()
            .map_err(StoreError::NotFound)?;
        let head_rev = head.rev.clone().unwrap_or_default();

        let mut candidate = if let Some(base) = base_record {
            if base.key != head.key || base.id != head.id {
                return Err(StoreError::Invalid(format!(
                    "base_record ('{}' / '{}') does not match target ('{}' / '{}')",
                    base.key, base.id, head.key, head.id
                )));
            }
            let mut ours = base.clone();
            apply_patch(&mut ours, patch);
            let def = reg.resolve(&head.shape).ok();
            let merged = three_way_merge(base, &ours, &head, def);
            if !merged.conflicts.is_empty() {
                return Err(StoreError::MergeConflict(merged.conflicts));
            }
            merged.record
        } else {
            if let Some(expected) = base_rev
                && expected != head_rev
            {
                return Err(StoreError::Conflict {
                    key: head.key.to_string(),
                    expected: expected.to_string(),
                    actual: head_rev,
                });
            }
            let mut next = head.clone();
            apply_patch(&mut next, patch);
            next
        };

        let titles = title_map(&records, Some(&candidate));
        let refreshed_links = refresh_record_links(&mut candidate, &titles);

        let mut schema_issues = validate_record(&reg, &candidate);
        schema_issues.extend(self.validate_record_blobs(&reg, &candidate)?);
        if !schema_issues.is_empty() {
            return Err(StoreError::Validation(schema_issues));
        }
        let violations = newly_introduced_or_target_violations(
            &reg,
            &records,
            std::slice::from_ref(&candidate),
            &[],
            Some(candidate.key.as_str()),
        );
        if !violations.is_empty() {
            return Err(StoreError::Validation(violations));
        }

        if dry_run {
            return Ok(WritePreview {
                record: candidate,
                dry_run: true,
                rev: None,
                refreshed_links,
            });
        }

        let rev = self.store.put(&candidate, Some(&head_rev))?;
        candidate.rev = Some(rev.clone());
        Ok(WritePreview {
            record: candidate,
            dry_run: false,
            rev: Some(rev),
            refreshed_links,
        })
    }

    /// Removes an artifact. Refuses when incoming FKs/backlinks exist unless `force == true`.
    pub fn remove(&self, reference: &str, force: bool) -> Result<CanonicalKey, StoreError> {
        let reg = self.load_registry()?;
        let records = self.load_all()?;
        let target = resolve_ref(&records, reference)
            .cloned()
            .map_err(StoreError::NotFound)?;

        if !force {
            let violations = newly_introduced_or_target_violations(
                &reg,
                &records,
                &[],
                &[target.key.to_string()],
                None,
            );
            let blocking: Vec<ValidationIssue> = violations
                .into_iter()
                .filter(|v| v.code == "dangling_ref")
                .collect();
            if !blocking.is_empty() {
                return Err(StoreError::Validation(blocking));
            }
        }

        self.store.delete(&target.key, target.rev.as_deref())?;
        Ok(target.key)
    }

    /// Upgrades all deterministic `behind` records (filtered by optional ref or type) and reports
    /// semantic migration notes for records requiring agent judgment.
    pub fn migrate(
        &self,
        filter: Option<&str>,
        dry_run: bool,
    ) -> Result<MigrateSummary, StoreError> {
        let reg = self.load_registry()?;
        let records = self.load_all()?;
        let mut migrated = Vec::new();
        let mut semantic_pending = Vec::new();

        for rec in &records {
            if let Some(f) = filter {
                let matches = rec.id.as_str() == f
                    || rec.key.as_str() == f
                    || rec.shape.name == f
                    || format!("{}/{}", rec.key.namespace(), rec.shape.name) == f;
                if !matches {
                    continue;
                }
            }
            let plan = plan_migration(&reg, rec).map_err(StoreError::Invalid)?;
            match plan.kind {
                MigrationKind::UpToDate => {}
                MigrationKind::Semantic => {
                    semantic_pending.push(SemanticMigrationNote {
                        key: rec.key.to_string(),
                        id: rec.id.to_string(),
                        from: plan.from_version,
                        to: plan.latest_version,
                        notes: plan.notes,
                    });
                }
                MigrationKind::Deterministic => {
                    // Re-read fresh rev before writing so multi-record collection files
                    // (single-file / jsonl) don't self-conflict on subsequent records.
                    let current = if dry_run {
                        rec.clone()
                    } else {
                        match self.store.get(&rec.key)? {
                            Some(fresh) => fresh,
                            None => continue,
                        }
                    };
                    let upgraded =
                        migrate_record(&reg, &current, false).map_err(StoreError::Invalid)?;
                    let mut issues = validate_record(&reg, &upgraded.record);
                    issues.extend(self.validate_record_blobs(&reg, &upgraded.record)?);
                    if !issues.is_empty() {
                        return Err(StoreError::Validation(issues));
                    }
                    if !dry_run {
                        self.store.put(&upgraded.record, current.rev.as_deref())?;
                    }
                    migrated.push(rec.key.to_string());
                }
            }
        }

        Ok(MigrateSummary {
            migrated,
            semantic_pending,
            dry_run,
        })
    }

    /// Refreshes all stale `[[id|Old Title]]` labels across the entire store.
    pub fn fix_labels(&self, dry_run: bool) -> Result<usize, StoreError> {
        let records = self.load_all()?;
        let titles = title_map(&records, None);
        let mut total = 0usize;
        for rec in &records {
            if dry_run {
                let mut next = rec.clone();
                total += refresh_record_links(&mut next, &titles);
            } else {
                let Some(mut fresh) = self.store.get(&rec.key)? else {
                    continue;
                };
                let expected_rev = fresh.rev.clone();
                let count = refresh_record_links(&mut fresh, &titles);
                if count > 0 {
                    total += count;
                    self.store.put(&fresh, expected_rev.as_deref())?;
                }
            }
        }
        Ok(total)
    }

    pub fn export_bundle(&self, namespace: Option<&str>) -> Result<ExportBundle, StoreError> {
        let definitions = self
            .store
            .list_defs()?
            .into_iter()
            .filter(|d| namespace.is_none_or(|ns| d.namespace == ns))
            .collect();
        let records = self
            .load_all()?
            .into_iter()
            .filter(|r| namespace.is_none_or(|ns| r.key.namespace() == ns))
            .collect();
        Ok(ExportBundle {
            version: 1,
            definitions,
            records,
        })
    }

    pub fn import_bundle(
        &self,
        bundle: &ExportBundle,
        dry_run: bool,
    ) -> Result<(usize, usize), StoreError> {
        if bundle.version != 1 {
            return Err(StoreError::Invalid(format!(
                "unsupported export bundle version {} (expected 1)",
                bundle.version
            )));
        }
        let mut defs_imported = 0usize;
        for def in &bundle.definitions {
            def.validate_self().map_err(StoreError::Invalid)?;
            if self
                .store
                .get_def(&def.namespace, &def.name, def.version)?
                .is_none()
            {
                if !dry_run {
                    self.store.put_def(def)?;
                }
                defs_imported += 1;
            }
        }
        let mut recs_imported = 0usize;
        for rec in &bundle.records {
            if !dry_run {
                self.store.put(rec, None)?;
            }
            recs_imported += 1;
        }
        Ok((defs_imported, recs_imported))
    }
}

pub(crate) fn newly_introduced_or_target_violations(
    reg: &DefinitionRegistry,
    current_records: &[ArtifactRecord],
    upserts: &[ArtifactRecord],
    deleted_keys: &[String],
    target_key: Option<&str>,
) -> Vec<ValidationIssue> {
    let before = check_graph(reg, current_records).errors;
    let after = preview_post_merge_violations(reg, current_records, upserts, deleted_keys);
    let mut before_counts: HashMap<(String, String, Option<String>, String), usize> =
        HashMap::new();
    for issue in before {
        *before_counts
            .entry((issue.key, issue.code, issue.field, issue.message))
            .or_insert(0) += 1;
    }
    let mut blocking = Vec::new();
    for issue in after {
        let on_target = target_key.is_some_and(|tk| issue.key == tk);
        let sig = (
            issue.key.clone(),
            issue.code.clone(),
            issue.field.clone(),
            issue.message.clone(),
        );
        let pre_existing = if let Some(count) = before_counts.get_mut(&sig)
            && *count > 0
        {
            *count -= 1;
            true
        } else {
            false
        };
        if on_target || !pre_existing {
            blocking.push(issue);
        }
    }
    blocking
}

fn apply_patch(record: &mut ArtifactRecord, patch: &ArtifactPatch) {
    for (k, v) in &patch.set_fields {
        record.fields.insert(k.clone(), v.clone());
    }
    for k in &patch.unset_fields {
        record.fields.shift_remove(k);
    }
    if let Some(body) = &patch.set_body {
        record.body = Some(body.clone());
    }
    for (sec, content) in &patch.set_sections {
        record.body = Some(set_section(record.body.as_deref(), sec, content));
    }
    for (sec, addition) in &patch.append_sections {
        record.body = Some(append_section(record.body.as_deref(), sec, addition));
    }
}

fn derive_logical_path(
    def: &ArtifactDefinition,
    fields: &Map<String, Value>,
    id: &ShortId,
) -> String {
    let raw_slug = fields
        .get("slug")
        .or_else(|| fields.get("title"))
        .or_else(|| fields.get("name"))
        .and_then(Value::as_str)
        .map(slugify)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| id.as_str().to_string());
    def.path
        .replace("{slug}", &raw_slug)
        .replace("{id}", id.as_str())
}

fn slugify(s: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

fn title_map(
    records: &[ArtifactRecord],
    extra: Option<&ArtifactRecord>,
) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for r in records.iter().chain(extra) {
        if let Some(t) = r.title() {
            map.insert(r.id.as_str().to_string(), t.to_string());
        }
    }
    map
}

fn refresh_record_links(record: &mut ArtifactRecord, titles: &HashMap<String, String>) -> usize {
    let mut total = 0usize;
    for val in record.fields.values_mut() {
        total += refresh_value_links(val, titles);
    }
    if let Some(body) = &record.body {
        let (updated, count) = refresh_wiki_link_labels(body, titles);
        if count > 0 {
            record.body = Some(updated);
            total += count;
        }
    }
    total
}

fn refresh_value_links(val: &mut Value, titles: &HashMap<String, String>) -> usize {
    match val {
        Value::String(s) => {
            let (updated, count) = refresh_wiki_link_labels(s, titles);
            if count > 0 {
                *s = updated;
            }
            count
        }
        Value::Array(arr) => arr.iter_mut().map(|v| refresh_value_links(v, titles)).sum(),
        Value::Object(map) => map
            .values_mut()
            .map(|v| refresh_value_links(v, titles))
            .sum(),
        _ => 0,
    }
}

pub(crate) fn collect_blob_digests(ty: &ParsedFieldType, val: &Value, out: &mut HashSet<String>) {
    match (ty, val) {
        (ParsedFieldType::Blob(_), Value::String(s)) => {
            out.insert(s.clone());
        }
        (ParsedFieldType::List(inner), Value::Array(arr)) => {
            for item in arr {
                collect_blob_digests(inner, item, out);
            }
        }
        _ => {}
    }
}

fn collect_typed_blobs(ty: &ParsedFieldType, val: &Value, out: &mut Vec<(String, Vec<String>)>) {
    match (ty, val) {
        (ParsedFieldType::Blob(allowed), Value::String(s)) => {
            out.push((s.clone(), allowed.clone()));
        }
        (ParsedFieldType::List(inner), Value::Array(arr)) => {
            for item in arr {
                collect_typed_blobs(inner, item, out);
            }
        }
        _ => {}
    }
}
