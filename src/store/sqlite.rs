use crate::core::definition::{ArtifactDefinition, DefinitionRegistry};
use crate::core::diff::{FieldChange, RecordDiff, SectionChange, diff_records};
use crate::core::key::{CanonicalKey, ShapeRef, ShortId};
use crate::core::merge::{MergeConflict, three_way_merge};
use crate::core::migration::{MigrationKind, plan_migration};
use crate::core::query::{
    LinkDirection, LinkEdge, LinkGraph, Query, SearchHit, append_text, field_matches,
    search_records,
};
use crate::core::record::{ArtifactRecord, parse_sections};
use crate::core::validate::{extract_refs, validate_record};
use crate::store::blobs::{BlobMeta, is_valid_digest, sha256_digest, short_rev};
use crate::store::workspace::{canonicalize_value, records_logically_equal};
use crate::store::{
    ArtifactMeta, ArtifactStore, BlobInventory, BranchableStore, QueryBackend, RevisionEntry,
    RevisionLog, StoreError, newly_introduced_or_target_violations,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const DEFAULT_BRANCH: &str = "main";

type RecordRow = (String, String, String, String, String, Option<String>);

/// Bundled SQLite + FTS5 backend implementing [`ArtifactStore`], [`BlobInventory`],
/// [`QueryBackend`], [`RevisionLog`], and [`BranchableStore`].
///
/// Every index table (`records_fts`, `record_links`) is 100% derived and rebuildable
/// from canonical `records` + `definitions` rows via [`SqliteStore::rebuild_indexes`].
#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
    branch: String,
    path: Option<PathBuf>,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStore")
            .field("branch", &self.branch)
            .field("path", &self.path)
            .finish()
    }
}

impl SqliteStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                StoreError::Io(format!("failed to create dir '{}': {e}", parent.display()))
            })?;
        }
        let conn = Connection::open(&path).map_err(sql_err)?;
        configure_connection(&conn, true)?;
        init_store_schema(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            branch: DEFAULT_BRANCH.to_string(),
            path: Some(path),
        })
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory().map_err(sql_err)?;
        configure_connection(&conn, false)?;
        init_store_schema(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            branch: DEFAULT_BRANCH.to_string(),
            path: None,
        })
    }

    pub fn active_branch(&self) -> &str {
        &self.branch
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Returns a handle pointing at an existing branch on the same SQLite database.
    pub fn with_branch(&self, branch: &str) -> Result<Self, StoreError> {
        validate_branch_name(branch)?;
        let conn = self.lock()?;
        let exists: Option<String> = conn
            .query_row(
                "SELECT name FROM branches WHERE name = ?1",
                params![branch],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        if exists.is_none() {
            return Err(StoreError::NotFound(format!("branch '{branch}'")));
        }
        Ok(Self {
            conn: Arc::clone(&self.conn),
            branch: branch.to_string(),
            path: self.path.clone(),
        })
    }

    /// Rebuilds all derived FTS5 and FK link index tables from canonical `records` and `definitions`.
    pub fn rebuild_indexes(&self) -> Result<(), StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(sql_err)?;
        let reg = load_registry_tx(&tx)?;
        tx.execute("DELETE FROM records_fts", []).map_err(sql_err)?;
        tx.execute("DELETE FROM record_links", [])
            .map_err(sql_err)?;

        let branches = list_branches_tx(&tx)?;
        for branch in branches {
            let records = load_branch_records_tx(&tx, &branch, None)?;
            for rec in &records {
                index_record_fts_tx(&tx, &branch, rec)?;
                index_record_links_tx(&tx, &branch, &reg, rec)?;
            }
        }
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, StoreError> {
        self.conn
            .lock()
            .map_err(|_| StoreError::Io("sqlite connection mutex poisoned".into()))
    }
}

impl ArtifactStore for SqliteStore {
    fn list_meta(&self, namespace: Option<&str>) -> Result<Vec<ArtifactMeta>, StoreError> {
        let conn = self.lock()?;
        let mut out = Vec::new();
        if let Some(ns) = namespace {
            let mut stmt = conn
                .prepare(
                    "SELECT key, id, shape, rev FROM records
                     WHERE branch = ?1 AND namespace = ?2
                     ORDER BY key ASC",
                )
                .map_err(sql_err)?;
            let rows = stmt
                .query_map(params![&self.branch, ns], row_to_meta)
                .map_err(sql_err)?;
            for row in rows {
                out.push(row.map_err(sql_err)??);
            }
        } else {
            let mut stmt = conn
                .prepare(
                    "SELECT key, id, shape, rev FROM records
                     WHERE branch = ?1
                     ORDER BY key ASC",
                )
                .map_err(sql_err)?;
            let rows = stmt
                .query_map(params![&self.branch], row_to_meta)
                .map_err(sql_err)?;
            for row in rows {
                out.push(row.map_err(sql_err)??);
            }
        }
        Ok(out)
    }

    fn get(&self, key: &CanonicalKey) -> Result<Option<ArtifactRecord>, StoreError> {
        let conn = self.lock()?;
        let row: Option<(String, String, String, String, String, Option<String>)> = conn
            .query_row(
                "SELECT key, id, shape, rev, fields_json, body
                 FROM records
                 WHERE branch = ?1 AND key = ?2",
                params![&self.branch, key.as_str()],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()
            .map_err(sql_err)?;
        row.map(tuple_to_record).transpose()
    }

    fn put(
        &self,
        record: &ArtifactRecord,
        expected_rev: Option<&str>,
    ) -> Result<String, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(sql_err)?;
        let existing_rev: Option<String> = tx
            .query_row(
                "SELECT rev FROM records WHERE branch = ?1 AND key = ?2",
                params![&self.branch, record.key.as_str()],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?;

        if let Some(expected) = expected_rev {
            match existing_rev.as_deref() {
                Some(actual) if actual == expected => {}
                Some(actual) => {
                    return Err(StoreError::Conflict {
                        key: record.key.to_string(),
                        expected: expected.to_string(),
                        actual: actual.to_string(),
                    });
                }
                None => {
                    return Err(StoreError::Conflict {
                        key: record.key.to_string(),
                        expected: expected.to_string(),
                        actual: "<missing>".to_string(),
                    });
                }
            }
        }

        let reg = load_registry_tx(&tx)?;
        let msg = if existing_rev.is_some() {
            "update"
        } else {
            "create"
        };
        let rev = upsert_record_tx(&tx, &self.branch, &reg, record, msg)?;
        tx.commit().map_err(sql_err)?;
        Ok(rev)
    }

    fn delete(&self, key: &CanonicalKey, expected_rev: Option<&str>) -> Result<(), StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(sql_err)?;
        let existing: Option<(String, String, String, String, Option<String>)> = tx
            .query_row(
                "SELECT id, shape, rev, fields_json, body
                 FROM records WHERE branch = ?1 AND key = ?2",
                params![&self.branch, key.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(sql_err)?;
        let Some((id, shape, actual_rev, fields_json, body)) = existing else {
            return Err(StoreError::NotFound(key.to_string()));
        };
        if let Some(expected) = expected_rev
            && expected != actual_rev
        {
            return Err(StoreError::Conflict {
                key: key.to_string(),
                expected: expected.to_string(),
                actual: actual_rev,
            });
        }

        delete_record_tx(
            &tx,
            &self.branch,
            key.as_str(),
            &id,
            &shape,
            &actual_rev,
            &fields_json,
            body.as_deref(),
            "delete",
        )?;
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    fn list_defs(&self) -> Result<Vec<ArtifactDefinition>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT yaml FROM definitions
                 ORDER BY namespace ASC, name ASC, version ASC",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(sql_err)?;
        let mut defs = Vec::new();
        for row in rows {
            let yaml = row.map_err(sql_err)?;
            let def = ArtifactDefinition::from_yaml(&yaml).map_err(StoreError::Invalid)?;
            defs.push(def);
        }
        Ok(defs)
    }

    fn get_def(
        &self,
        ns: &str,
        name: &str,
        ver: u32,
    ) -> Result<Option<ArtifactDefinition>, StoreError> {
        let conn = self.lock()?;
        let yaml: Option<String> = conn
            .query_row(
                "SELECT yaml FROM definitions
                 WHERE namespace = ?1 AND name = ?2 AND version = ?3",
                params![ns, name, i64::from(ver)],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        yaml.map(|y| ArtifactDefinition::from_yaml(&y).map_err(StoreError::Invalid))
            .transpose()
    }

    fn put_def(&self, def: &ArtifactDefinition) -> Result<(), StoreError> {
        def.validate_self().map_err(StoreError::Invalid)?;
        let yaml = def.to_yaml().map_err(StoreError::Invalid)?;
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(sql_err)?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM definitions
                 WHERE namespace = ?1 AND name = ?2 AND version = ?3",
                params![&def.namespace, &def.name, i64::from(def.version)],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        if exists.is_some() {
            return Err(StoreError::Invalid(format!(
                "immutable definition '{}' already exists",
                def.shape_ref()
            )));
        }
        tx.execute(
            "INSERT INTO definitions (namespace, name, version, yaml) VALUES (?1, ?2, ?3, ?4)",
            params![&def.namespace, &def.name, i64::from(def.version), &yaml],
        )
        .map_err(sql_err)?;

        // Refresh derived links for any existing records matching this definition (including unqualified ShapeRefs).
        let reg = load_registry_tx(&tx)?;
        let branches = list_branches_tx(&tx)?;
        for branch in branches {
            let records = load_branch_records_tx(&tx, &branch, None)?;
            for rec in &records {
                if let Ok(resolved) = reg.resolve(&rec.shape)
                    && resolved.namespace == def.namespace
                    && resolved.name == def.name
                    && resolved.version == def.version
                {
                    index_record_links_tx(&tx, &branch, &reg, rec)?;
                }
            }
        }
        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    fn put_blob(&self, bytes: &[u8], mime: &str) -> Result<BlobMeta, StoreError> {
        let digest = sha256_digest(bytes);
        let normalized_mime = mime.trim();
        let mime_val = if normalized_mime.is_empty() {
            "application/octet-stream"
        } else {
            normalized_mime
        };
        let meta = BlobMeta {
            digest: digest.clone(),
            mime: mime_val.to_string(),
            size: bytes.len() as u64,
        };
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO blobs (digest, mime, size, bytes) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(digest) DO UPDATE SET mime = excluded.mime",
            params![&meta.digest, &meta.mime, meta.size as i64, bytes],
        )
        .map_err(sql_err)?;
        Ok(meta)
    }

    fn get_blob(&self, digest: &str) -> Result<Option<(BlobMeta, Vec<u8>)>, StoreError> {
        if !is_valid_digest(digest) {
            return Err(StoreError::Invalid(format!(
                "invalid blob digest '{digest}'"
            )));
        }
        let conn = self.lock()?;
        let row: Option<(String, String, i64, Vec<u8>)> = conn
            .query_row(
                "SELECT digest, mime, size, bytes FROM blobs WHERE digest = ?1",
                params![digest],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(sql_err)?;
        let Some((d, mime, size, bytes)) = row else {
            return Ok(None);
        };
        let actual = sha256_digest(&bytes);
        if actual != digest {
            return Err(StoreError::Io(format!(
                "corrupt sqlite blob '{digest}': computed '{actual}'"
            )));
        }
        Ok(Some((
            BlobMeta {
                digest: d,
                mime,
                size: size.max(0) as u64,
            },
            bytes,
        )))
    }
}

impl BlobInventory for SqliteStore {
    fn list_blobs(&self) -> Result<Vec<BlobMeta>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare("SELECT digest, mime, size FROM blobs ORDER BY digest ASC")
            .map_err(sql_err)?;
        let rows = stmt
            .query_map([], |r| {
                let size: i64 = r.get(2)?;
                Ok(BlobMeta {
                    digest: r.get(0)?,
                    mime: r.get(1)?,
                    size: size.max(0) as u64,
                })
            })
            .map_err(sql_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sql_err)?);
        }
        Ok(out)
    }

    fn gc_blobs(&self, referenced: &HashSet<String>) -> Result<Vec<String>, StoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(sql_err)?;
        let all_digests: Vec<String> = {
            let mut stmt = tx
                .prepare("SELECT digest FROM blobs ORDER BY digest ASC")
                .map_err(sql_err)?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(sql_err)?;
            let mut v = Vec::new();
            for row in rows {
                v.push(row.map_err(sql_err)?);
            }
            v
        };
        let mut removed = Vec::new();
        for digest in all_digests {
            if !referenced.contains(&digest) {
                tx.execute("DELETE FROM blobs WHERE digest = ?1", params![&digest])
                    .map_err(sql_err)?;
                removed.push(digest);
            }
        }
        tx.commit().map_err(sql_err)?;
        Ok(removed)
    }
}

impl QueryBackend for SqliteStore {
    fn search_native(&self, query: &Query) -> Result<Vec<SearchHit>, StoreError> {
        let conn = self.lock()?;
        let reg = load_registry_conn(&conn)?;
        search_sqlite_tables(&conn, &reg, &self.branch, query)
    }

    fn links_native(
        &self,
        root_id: &str,
        direction: LinkDirection,
        max_depth: usize,
    ) -> Result<LinkGraph, StoreError> {
        let conn = self.lock()?;
        traverse_sqlite_links(&conn, &self.branch, root_id, direction, max_depth)
    }
}

impl RevisionLog for SqliteStore {
    fn log(&self, key: &CanonicalKey) -> Result<Vec<RevisionEntry>, StoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT rev, timestamp, message
                 FROM revisions
                 WHERE branch = ?1 AND key = ?2
                 ORDER BY seq DESC",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![&self.branch, key.as_str()], |r| {
                Ok(RevisionEntry {
                    rev: r.get(0)?,
                    timestamp: r.get(1)?,
                    message: r.get(2)?,
                })
            })
            .map_err(sql_err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sql_err)?);
        }
        Ok(out)
    }

    fn get_at(&self, key: &CanonicalKey, rev: &str) -> Result<Option<ArtifactRecord>, StoreError> {
        let conn = self.lock()?;
        let row: Option<RecordRow> = conn
            .query_row(
                "SELECT key, id, shape, rev, fields_json, body
                 FROM revisions
                 WHERE branch = ?1 AND key = ?2 AND rev = ?3 AND deleted = 0
                 ORDER BY seq DESC
                 LIMIT 1",
                params![&self.branch, key.as_str(), rev],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()
            .map_err(sql_err)?;
        row.map(tuple_to_record).transpose()
    }
}

impl BranchableStore for SqliteStore {
    fn branch_list(&self) -> Result<Vec<String>, StoreError> {
        let conn = self.lock()?;
        list_branches_conn(&conn)
    }

    fn branch_create(&self, name: &str, from: Option<&str>) -> Result<(), StoreError> {
        validate_branch_name(name)?;
        let parent = from.unwrap_or(&self.branch);
        validate_branch_name(parent)?;

        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(sql_err)?;
        let parent_exists: Option<String> = tx
            .query_row(
                "SELECT name FROM branches WHERE name = ?1",
                params![parent],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        if parent_exists.is_none() {
            return Err(StoreError::NotFound(format!("branch '{parent}'")));
        }

        let target_exists: Option<String> = tx
            .query_row(
                "SELECT name FROM branches WHERE name = ?1",
                params![name],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)?;
        if target_exists.is_some() {
            return Err(StoreError::Invalid(format!(
                "branch '{name}' already exists"
            )));
        }

        tx.execute(
            "INSERT INTO branches (name, parent_branch, created_at)
             VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
            params![name, parent],
        )
        .map_err(sql_err)?;

        tx.execute(
            "INSERT INTO records (branch, key, namespace, id, shape, rev, fields_json, body, updated_at)
             SELECT ?1, key, namespace, id, shape, rev, fields_json, body, updated_at
             FROM records WHERE branch = ?2",
            params![name, parent],
        )
        .map_err(sql_err)?;

        tx.execute(
            "INSERT INTO branch_base (branch, key, id, shape, rev, fields_json, body)
             SELECT ?1, key, id, shape, rev, fields_json, body
             FROM records WHERE branch = ?2",
            params![name, parent],
        )
        .map_err(sql_err)?;

        tx.execute(
            "INSERT INTO records_fts (branch, key, key_text, id, title, fields_text, body_text)
             SELECT ?1, key, key_text, id, title, fields_text, body_text
             FROM records_fts WHERE branch = ?2",
            params![name, parent],
        )
        .map_err(sql_err)?;

        tx.execute(
            "INSERT INTO record_links (branch, from_key, from_id, to_id, location)
             SELECT ?1, from_key, from_id, to_id, location
             FROM record_links WHERE branch = ?2",
            params![name, parent],
        )
        .map_err(sql_err)?;

        tx.commit().map_err(sql_err)?;
        Ok(())
    }

    fn branch_diff(&self, branch: &str) -> Result<Vec<RecordDiff>, StoreError> {
        validate_branch_name(branch)?;
        let conn = self.lock()?;
        ensure_branch_exists_conn(&conn, branch)?;
        let ours = load_branch_map_conn(&conn, &self.branch)?;
        let theirs = load_branch_map_conn(&conn, branch)?;

        let mut all_keys: BTreeSet<&String> = BTreeSet::new();
        all_keys.extend(ours.keys());
        all_keys.extend(theirs.keys());

        let mut diffs = Vec::new();
        for key in all_keys {
            match (ours.get(key), theirs.get(key)) {
                (Some(before), Some(after)) => {
                    let d = diff_records(before, after);
                    if !d.is_empty() {
                        diffs.push(d);
                    }
                }
                (None, Some(after)) => diffs.push(added_record_diff(after)),
                (Some(before), None) => diffs.push(deleted_record_diff(before)),
                (None, None) => {}
            }
        }
        Ok(diffs)
    }

    fn branch_merge(&self, branch: &str) -> Result<Vec<MergeConflict>, StoreError> {
        validate_branch_name(branch)?;
        if branch == self.branch {
            return Err(StoreError::Invalid(format!(
                "cannot merge branch '{branch}' into itself"
            )));
        }

        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(sql_err)?;
        ensure_branch_exists_tx(&tx, branch)?;

        // Determine merge base from direct parent-child lineage so both
        // child -> parent (`main.branch_merge("feat")`) and parent -> child (`feat.branch_merge("main")`)
        // use the exact fork/last-merge snapshot.
        let src_parent = branch_parent_tx(&tx, branch)?;
        let dst_parent = branch_parent_tx(&tx, &self.branch)?;
        let base_owner = if src_parent.as_deref() == Some(self.branch.as_str()) {
            branch.to_string()
        } else if dst_parent.as_deref() == Some(branch) {
            self.branch.clone()
        } else {
            return Err(StoreError::Invalid(format!(
                "cannot merge '{branch}' into '{}' without a direct parent-child lineage; merge through their shared parent branch",
                self.branch
            )));
        };

        let reg = load_registry_tx(&tx)?;
        let base_map = load_branch_base_map_tx(&tx, &base_owner)?;
        let ours_map = load_branch_map_tx(&tx, &self.branch)?;
        let theirs_map = load_branch_map_tx(&tx, branch)?;

        let mut all_keys: BTreeSet<String> = BTreeSet::new();
        all_keys.extend(base_map.keys().cloned());
        all_keys.extend(ours_map.keys().cloned());
        all_keys.extend(theirs_map.keys().cloned());

        let mut conflicts = Vec::new();
        let mut upserts: Vec<ArtifactRecord> = Vec::new();
        let mut deletions: Vec<ArtifactRecord> = Vec::new();

        for key in all_keys {
            let b = base_map.get(&key);
            let o = ours_map.get(&key);
            let t = theirs_map.get(&key);
            match (b, o, t) {
                (None, None, Some(theirs_rec)) => {
                    upserts.push(theirs_rec.clone());
                }
                (None, Some(_), None) | (None, None, None) | (Some(_), None, None) => {}
                (None, Some(ours_rec), Some(theirs_rec)) => {
                    if !records_logically_equal(ours_rec, theirs_rec) {
                        let path = if ours_rec.id != theirs_rec.id {
                            format!("{key}:id")
                        } else {
                            format!("{key}:record")
                        };
                        conflicts.push(MergeConflict {
                            path,
                            message: format!(
                                "both '{}' and '{}' added different records at '{key}'",
                                self.branch, branch
                            ),
                        });
                    }
                }
                (Some(base_rec), Some(ours_rec), None) => {
                    if records_logically_equal(base_rec, ours_rec) {
                        deletions.push(ours_rec.clone());
                    } else {
                        conflicts.push(MergeConflict {
                            path: format!("{key}:record"),
                            message: format!(
                                "record '{key}' was modified on '{}' and deleted on '{branch}'",
                                self.branch
                            ),
                        });
                    }
                }
                (Some(base_rec), None, Some(theirs_rec)) => {
                    if !records_logically_equal(base_rec, theirs_rec) {
                        conflicts.push(MergeConflict {
                            path: format!("{key}:record"),
                            message: format!(
                                "record '{key}' was deleted on '{}' and modified on '{branch}'",
                                self.branch
                            ),
                        });
                    }
                }
                (Some(base_rec), Some(ours_rec), Some(theirs_rec)) => {
                    if records_logically_equal(base_rec, theirs_rec)
                        || records_logically_equal(ours_rec, theirs_rec)
                    {
                        // Nothing to change on target.
                    } else if records_logically_equal(base_rec, ours_rec) {
                        upserts.push(theirs_rec.clone());
                    } else if ours_rec.id != theirs_rec.id {
                        conflicts.push(MergeConflict {
                            path: format!("{key}:id"),
                            message: format!(
                                "concurrent conflicting record IDs at '{key}': '{}' vs '{}'",
                                ours_rec.id, theirs_rec.id
                            ),
                        });
                    } else {
                        let def = reg.resolve(&ours_rec.shape).ok();
                        let merged = three_way_merge(base_rec, ours_rec, theirs_rec, def);
                        if !merged.conflicts.is_empty() {
                            for c in merged.conflicts {
                                conflicts.push(MergeConflict {
                                    path: format!("{key}:{}", c.path),
                                    message: c.message,
                                });
                            }
                        } else {
                            upserts.push(merged.record);
                        }
                    }
                }
            }
        }

        if !conflicts.is_empty() {
            // Transaction rolls back automatically on drop; target branch remains untouched.
            return Ok(conflicts);
        }

        // Validate schema & post-merge FK constraints before applying changes.
        let current_records: Vec<ArtifactRecord> = ours_map.values().cloned().collect();
        let mut schema_issues = Vec::new();
        for rec in &upserts {
            schema_issues.extend(validate_record(&reg, rec));
        }
        if !schema_issues.is_empty() {
            return Err(StoreError::Validation(schema_issues));
        }

        let deleted_keys: Vec<String> = deletions.iter().map(|r| r.key.to_string()).collect();
        let violations = newly_introduced_or_target_violations(
            &reg,
            &current_records,
            &upserts,
            &deleted_keys,
            None,
        );
        if !violations.is_empty() {
            return Err(StoreError::Validation(violations));
        }

        let merge_msg = format!("merge:{branch}");
        for del in &deletions {
            let fields_json =
                serde_json::to_string(&del.fields).map_err(|e| StoreError::Io(e.to_string()))?;
            let rev = del.rev.as_deref().unwrap_or("");
            delete_record_tx(
                &tx,
                &self.branch,
                del.key.as_str(),
                del.id.as_str(),
                &del.shape.to_string(),
                rev,
                &fields_json,
                del.body.as_deref(),
                &merge_msg,
            )?;
        }
        // Clear existing rows for keys being upserted before inserting so valid key-ID swaps
        // never hit transient UNIQUE (branch, id) collisions mid-loop inside the transaction.
        for rec in &upserts {
            tx.execute(
                "DELETE FROM records WHERE branch = ?1 AND key = ?2",
                params![&self.branch, rec.key.as_str()],
            )
            .map_err(sql_err)?;
        }
        for rec in &upserts {
            upsert_record_tx(&tx, &self.branch, &reg, rec, &merge_msg)?;
        }

        // Advance `branch_base` for the child branch to the source branch's current snapshot
        // so follow-up merges in either direction stay clean.
        tx.execute(
            "DELETE FROM branch_base WHERE branch = ?1",
            params![&base_owner],
        )
        .map_err(sql_err)?;
        tx.execute(
            "INSERT INTO branch_base (branch, key, id, shape, rev, fields_json, body)
             SELECT ?1, key, id, shape, rev, fields_json, body
             FROM records WHERE branch = ?2",
            params![&base_owner, branch],
        )
        .map_err(sql_err)?;

        tx.commit().map_err(sql_err)?;
        Ok(Vec::new())
    }
}

/// Statistics from syncing a [`SqliteSearchIndex`] cache against a canonical store.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheSyncStats {
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    pub unchanged: usize,
}

/// Disposable local SQLite FTS5 + FK cache over any [`ArtifactStore`] (e.g. `FsStore`).
///
/// Tracks per-key content revisions so incremental [`SqliteSearchIndex::sync_from`] only
/// re-reads changed files, and can be deleted and rebuilt at any time via
/// [`SqliteSearchIndex::rebuild`].
pub struct SqliteSearchIndex {
    conn: Mutex<Connection>,
}

impl SqliteSearchIndex {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| {
                StoreError::Io(format!("failed to create dir '{}': {e}", parent.display()))
            })?;
        }
        let conn = Connection::open(path).map_err(sql_err)?;
        configure_connection(&conn, true)?;
        init_cache_schema(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory().map_err(sql_err)?;
        configure_connection(&conn, false)?;
        init_cache_schema(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Incrementally updates the cache from `store`, re-reading only keys whose `rev` changed.
    pub fn sync_from<S: ArtifactStore>(&self, store: &S) -> Result<CacheSyncStats, StoreError> {
        let defs = store.list_defs()?;
        let metas = store.list_meta(None)?;

        let mut reg = DefinitionRegistry::new();
        for def in &defs {
            reg.register(def.clone()).map_err(StoreError::Invalid)?;
        }

        let mut conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Io("sqlite search index mutex poisoned".into()))?;
        let tx = conn.transaction().map_err(sql_err)?;

        // Sync definitions table so `QueryBackend` can resolve `--behind` and `--as-latest`.
        let old_def_count: i64 = tx
            .query_row("SELECT COUNT(*) FROM definitions", [], |r| r.get(0))
            .map_err(sql_err)?;
        let mut defs_changed = old_def_count as usize != defs.len();
        if !defs_changed {
            for def in &defs {
                let yaml = def.to_yaml().map_err(StoreError::Invalid)?;
                let existing: Option<String> = tx
                    .query_row(
                        "SELECT yaml FROM definitions WHERE namespace = ?1 AND name = ?2 AND version = ?3",
                        params![&def.namespace, &def.name, i64::from(def.version)],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(sql_err)?;
                if existing.as_deref() != Some(yaml.as_str()) {
                    defs_changed = true;
                    break;
                }
            }
        }
        if defs_changed {
            tx.execute("DELETE FROM definitions", []).map_err(sql_err)?;
            for def in &defs {
                let yaml = def.to_yaml().map_err(StoreError::Invalid)?;
                tx.execute(
                    "INSERT INTO definitions (namespace, name, version, yaml) VALUES (?1, ?2, ?3, ?4)",
                    params![&def.namespace, &def.name, i64::from(def.version), &yaml],
                )
                .map_err(sql_err)?;
            }
        }

        let cached_revs: HashMap<String, String> = {
            let mut stmt = tx
                .prepare("SELECT key, rev FROM records WHERE branch = ?1")
                .map_err(sql_err)?;
            let rows = stmt
                .query_map(params![DEFAULT_BRANCH], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(sql_err)?;
            let mut map = HashMap::new();
            for row in rows {
                let (k, r) = row.map_err(sql_err)?;
                map.insert(k, r);
            }
            map
        };

        let live_keys: HashSet<String> = metas.iter().map(|m| m.key.to_string()).collect();
        let mut stats = CacheSyncStats::default();

        for cached_key in cached_revs.keys() {
            if !live_keys.contains(cached_key) {
                tx.execute(
                    "DELETE FROM records WHERE branch = ?1 AND key = ?2",
                    params![DEFAULT_BRANCH, cached_key],
                )
                .map_err(sql_err)?;
                tx.execute(
                    "DELETE FROM records_fts WHERE branch = ?1 AND key = ?2",
                    params![DEFAULT_BRANCH, cached_key],
                )
                .map_err(sql_err)?;
                tx.execute(
                    "DELETE FROM record_links WHERE branch = ?1 AND from_key = ?2",
                    params![DEFAULT_BRANCH, cached_key],
                )
                .map_err(sql_err)?;
                stats.removed += 1;
            }
        }

        for meta in &metas {
            let key_str = meta.key.as_str();
            match cached_revs.get(key_str) {
                Some(cached_rev) if cached_rev == &meta.rev => {
                    stats.unchanged += 1;
                }
                existing => {
                    if let Some(rec) = store.get(&meta.key)? {
                        upsert_cached_record_tx(&tx, &reg, &rec, &meta.rev)?;
                        if existing.is_some() {
                            stats.updated += 1;
                        } else {
                            stats.added += 1;
                        }
                    }
                }
            }
        }

        if defs_changed {
            tx.execute(
                "DELETE FROM record_links WHERE branch = ?1",
                params![DEFAULT_BRANCH],
            )
            .map_err(sql_err)?;
            let all_cached = load_branch_records_tx(&tx, DEFAULT_BRANCH, None)?;
            for rec in &all_cached {
                index_record_links_tx(&tx, DEFAULT_BRANCH, &reg, rec)?;
            }
        }

        tx.commit().map_err(sql_err)?;
        Ok(stats)
    }

    /// Wipes all cached rows and rebuilds the entire FTS5 + FK index from `store`.
    pub fn rebuild<S: ArtifactStore>(&self, store: &S) -> Result<CacheSyncStats, StoreError> {
        {
            let mut conn = self
                .conn
                .lock()
                .map_err(|_| StoreError::Io("sqlite search index mutex poisoned".into()))?;
            let tx = conn.transaction().map_err(sql_err)?;
            tx.execute("DELETE FROM records", []).map_err(sql_err)?;
            tx.execute("DELETE FROM records_fts", []).map_err(sql_err)?;
            tx.execute("DELETE FROM record_links", [])
                .map_err(sql_err)?;
            tx.execute("DELETE FROM definitions", []).map_err(sql_err)?;
            tx.commit().map_err(sql_err)?;
        }
        self.sync_from(store)
    }
}

impl QueryBackend for SqliteSearchIndex {
    fn search_native(&self, query: &Query) -> Result<Vec<SearchHit>, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Io("sqlite search index mutex poisoned".into()))?;
        let reg = load_registry_conn(&conn)?;
        search_sqlite_tables(&conn, &reg, DEFAULT_BRANCH, query)
    }

    fn links_native(
        &self,
        root_id: &str,
        direction: LinkDirection,
        max_depth: usize,
    ) -> Result<LinkGraph, StoreError> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| StoreError::Io("sqlite search index mutex poisoned".into()))?;
        traverse_sqlite_links(&conn, DEFAULT_BRANCH, root_id, direction, max_depth)
    }
}

fn configure_connection(conn: &Connection, file_backed: bool) -> Result<(), StoreError> {
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(sql_err)?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .map_err(sql_err)?;
    if file_backed {
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
            .map_err(sql_err)?;
    }
    Ok(())
}

fn init_store_schema(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS definitions (
             namespace TEXT NOT NULL,
             name      TEXT NOT NULL,
             version   INTEGER NOT NULL,
             yaml      TEXT NOT NULL,
             PRIMARY KEY (namespace, name, version)
         );
         CREATE TABLE IF NOT EXISTS branches (
             name          TEXT PRIMARY KEY,
             parent_branch TEXT,
             created_at    TEXT NOT NULL
         );
         INSERT OR IGNORE INTO branches (name, parent_branch, created_at)
         VALUES ('main', NULL, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'));
         CREATE TABLE IF NOT EXISTS records (
             branch      TEXT NOT NULL REFERENCES branches(name) ON DELETE CASCADE,
             key         TEXT NOT NULL,
             namespace   TEXT NOT NULL,
             id          TEXT NOT NULL,
             shape       TEXT NOT NULL,
             rev         TEXT NOT NULL,
             fields_json TEXT NOT NULL,
             body        TEXT,
             updated_at  TEXT NOT NULL,
             PRIMARY KEY (branch, key),
             UNIQUE (branch, id)
         );
         CREATE INDEX IF NOT EXISTS idx_records_branch_ns ON records(branch, namespace);
         CREATE TABLE IF NOT EXISTS branch_base (
             branch      TEXT NOT NULL REFERENCES branches(name) ON DELETE CASCADE,
             key         TEXT NOT NULL,
             id          TEXT NOT NULL,
             shape       TEXT NOT NULL,
             rev         TEXT NOT NULL,
             fields_json TEXT NOT NULL,
             body        TEXT,
             PRIMARY KEY (branch, key)
         );
         CREATE TABLE IF NOT EXISTS revisions (
             seq         INTEGER PRIMARY KEY AUTOINCREMENT,
             branch      TEXT NOT NULL,
             key         TEXT NOT NULL,
             rev         TEXT NOT NULL,
             id          TEXT NOT NULL,
             shape       TEXT NOT NULL,
             fields_json TEXT NOT NULL,
             body        TEXT,
             deleted     INTEGER NOT NULL DEFAULT 0,
             timestamp   TEXT NOT NULL,
             message     TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_revisions_branch_key ON revisions(branch, key, seq);
         CREATE TABLE IF NOT EXISTS blobs (
             digest TEXT PRIMARY KEY,
             mime   TEXT NOT NULL,
             size   INTEGER NOT NULL,
             bytes  BLOB NOT NULL
         );
         CREATE VIRTUAL TABLE IF NOT EXISTS records_fts USING fts5(
             branch UNINDEXED,
             key UNINDEXED,
             key_text,
             id,
             title,
             fields_text,
             body_text,
             tokenize = 'unicode61'
         );
         CREATE TABLE IF NOT EXISTS record_links (
             branch   TEXT NOT NULL,
             from_key TEXT NOT NULL,
             from_id  TEXT NOT NULL,
             to_id    TEXT NOT NULL,
             location TEXT NOT NULL,
             PRIMARY KEY (branch, from_key, to_id, location)
         );
         CREATE INDEX IF NOT EXISTS idx_record_links_from ON record_links(branch, from_id);
         CREATE INDEX IF NOT EXISTS idx_record_links_to   ON record_links(branch, to_id);",
    )
    .map_err(sql_err)
}

/// Cache schema for [`SqliteSearchIndex`]: omits `UNIQUE (branch, id)` so FS workspaces
/// with temporarily duplicate or swapped IDs can still be indexed and inspected.
fn init_cache_schema(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS definitions (
             namespace TEXT NOT NULL,
             name      TEXT NOT NULL,
             version   INTEGER NOT NULL,
             yaml      TEXT NOT NULL,
             PRIMARY KEY (namespace, name, version)
         );
         CREATE TABLE IF NOT EXISTS records (
             branch      TEXT NOT NULL,
             key         TEXT NOT NULL,
             namespace   TEXT NOT NULL,
             id          TEXT NOT NULL,
             shape       TEXT NOT NULL,
             rev         TEXT NOT NULL,
             fields_json TEXT NOT NULL,
             body        TEXT,
             updated_at  TEXT NOT NULL,
             PRIMARY KEY (branch, key)
         );
         CREATE INDEX IF NOT EXISTS idx_records_branch_ns ON records(branch, namespace);
         CREATE INDEX IF NOT EXISTS idx_records_branch_id ON records(branch, id);
         CREATE VIRTUAL TABLE IF NOT EXISTS records_fts USING fts5(
             branch UNINDEXED,
             key UNINDEXED,
             key_text,
             id,
             title,
             fields_text,
             body_text,
             tokenize = 'unicode61'
         );
         CREATE TABLE IF NOT EXISTS record_links (
             branch   TEXT NOT NULL,
             from_key TEXT NOT NULL,
             from_id  TEXT NOT NULL,
             to_id    TEXT NOT NULL,
             location TEXT NOT NULL,
             PRIMARY KEY (branch, from_key, to_id, location)
         );
         CREATE INDEX IF NOT EXISTS idx_record_links_from ON record_links(branch, from_id);
         CREATE INDEX IF NOT EXISTS idx_record_links_to   ON record_links(branch, to_id);",
    )
    .map_err(sql_err)
}

fn upsert_record_tx(
    tx: &Transaction<'_>,
    branch: &str,
    reg: &DefinitionRegistry,
    record: &ArtifactRecord,
    message: &str,
) -> Result<String, StoreError> {
    let rev = compute_record_rev(record)?;
    let fields_json =
        serde_json::to_string(&record.fields).map_err(|e| StoreError::Io(e.to_string()))?;
    let shape_str = record.shape.to_string();

    tx.execute(
        "INSERT INTO records (branch, key, namespace, id, shape, rev, fields_json, body, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
         ON CONFLICT(branch, key) DO UPDATE SET
             namespace = excluded.namespace,
             id = excluded.id,
             shape = excluded.shape,
             rev = excluded.rev,
             fields_json = excluded.fields_json,
             body = excluded.body,
             updated_at = excluded.updated_at",
        params![
            branch,
            record.key.as_str(),
            record.key.namespace(),
            record.id.as_str(),
            &shape_str,
            &rev,
            &fields_json,
            record.body.as_deref()
        ],
    )
    .map_err(|e| match &e {
        rusqlite::Error::SqliteFailure(err, _)
            if err.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            StoreError::Invalid(format!(
                "constraint violation writing '{}' (id '{}'): {e}",
                record.key, record.id
            ))
        }
        _ => sql_err(e),
    })?;

    tx.execute(
        "INSERT INTO revisions (branch, key, rev, id, shape, fields_json, body, deleted, timestamp, message)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?8)",
        params![
            branch,
            record.key.as_str(),
            &rev,
            record.id.as_str(),
            &shape_str,
            &fields_json,
            record.body.as_deref(),
            message
        ],
    )
    .map_err(sql_err)?;

    index_record_fts_tx(tx, branch, record)?;
    index_record_links_tx(tx, branch, reg, record)?;
    Ok(rev)
}

fn upsert_cached_record_tx(
    tx: &Transaction<'_>,
    reg: &DefinitionRegistry,
    record: &ArtifactRecord,
    source_rev: &str,
) -> Result<(), StoreError> {
    let fields_json =
        serde_json::to_string(&record.fields).map_err(|e| StoreError::Io(e.to_string()))?;
    let shape_str = record.shape.to_string();

    tx.execute(
        "INSERT INTO records (branch, key, namespace, id, shape, rev, fields_json, body, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
         ON CONFLICT(branch, key) DO UPDATE SET
             namespace = excluded.namespace,
             id = excluded.id,
             shape = excluded.shape,
             rev = excluded.rev,
             fields_json = excluded.fields_json,
             body = excluded.body,
             updated_at = excluded.updated_at",
        params![
            DEFAULT_BRANCH,
            record.key.as_str(),
            record.key.namespace(),
            record.id.as_str(),
            &shape_str,
            source_rev,
            &fields_json,
            record.body.as_deref()
        ],
    )
    .map_err(sql_err)?;

    index_record_fts_tx(tx, DEFAULT_BRANCH, record)?;
    index_record_links_tx(tx, DEFAULT_BRANCH, reg, record)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn delete_record_tx(
    tx: &Transaction<'_>,
    branch: &str,
    key: &str,
    id: &str,
    shape: &str,
    rev: &str,
    fields_json: &str,
    body: Option<&str>,
    message: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM records WHERE branch = ?1 AND key = ?2",
        params![branch, key],
    )
    .map_err(sql_err)?;
    tx.execute(
        "DELETE FROM records_fts WHERE branch = ?1 AND key = ?2",
        params![branch, key],
    )
    .map_err(sql_err)?;
    tx.execute(
        "DELETE FROM record_links WHERE branch = ?1 AND from_key = ?2",
        params![branch, key],
    )
    .map_err(sql_err)?;
    let tombstone_rev = format!("deleted:{rev}");
    tx.execute(
        "INSERT INTO revisions (branch, key, rev, id, shape, fields_json, body, deleted, timestamp, message)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?8)",
        params![branch, key, &tombstone_rev, id, shape, fields_json, body, message],
    )
    .map_err(sql_err)?;
    Ok(())
}

fn index_record_fts_tx(
    tx: &Transaction<'_>,
    branch: &str,
    record: &ArtifactRecord,
) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM records_fts WHERE branch = ?1 AND key = ?2",
        params![branch, record.key.as_str()],
    )
    .map_err(sql_err)?;
    let title = record.title().unwrap_or("");
    let mut fields_text = String::new();
    for v in record.fields.values() {
        append_text(v, &mut fields_text);
    }
    let body_text = record.body.as_deref().unwrap_or("");
    tx.execute(
        "INSERT INTO records_fts (branch, key, key_text, id, title, fields_text, body_text)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            branch,
            record.key.as_str(),
            record.key.as_str(),
            record.id.as_str(),
            title,
            &fields_text,
            body_text
        ],
    )
    .map_err(sql_err)?;
    Ok(())
}

fn index_record_links_tx(
    tx: &Transaction<'_>,
    branch: &str,
    reg: &DefinitionRegistry,
    record: &ArtifactRecord,
) -> Result<(), StoreError> {
    tx.execute(
        "DELETE FROM record_links WHERE branch = ?1 AND from_key = ?2",
        params![branch, record.key.as_str()],
    )
    .map_err(sql_err)?;
    if let Ok(def) = reg.resolve(&record.shape) {
        for r in extract_refs(def, record) {
            tx.execute(
                "INSERT OR IGNORE INTO record_links (branch, from_key, from_id, to_id, location)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    branch,
                    record.key.as_str(),
                    record.id.as_str(),
                    &r.target_id,
                    &r.location
                ],
            )
            .map_err(sql_err)?;
        }
    }
    Ok(())
}

fn search_sqlite_tables(
    conn: &Connection,
    reg: &DefinitionRegistry,
    branch: &str,
    query: &Query,
) -> Result<Vec<SearchHit>, StoreError> {
    // When `--as-latest` is requested, projected fields/defaults may differ from stored FTS5 text,
    // so run exact core `search_records` over SQL-loaded records for guaranteed parity.
    // Keep all namespaces when `linked_from` is set so cross-namespace outgoing edges are built.
    if query.as_latest {
        let sql_ns = if query.linked_from.is_some() {
            None
        } else {
            query.namespace.as_deref()
        };
        let records = load_branch_records_conn(conn, branch, sql_ns)?;
        return Ok(search_records(reg, &records, query));
    }

    let raw_tokens: Vec<String> = query
        .text
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();

    let candidates: Vec<(ArtifactRecord, u32)> = if raw_tokens.is_empty() {
        let records = load_branch_records_conn(conn, branch, query.namespace.as_deref())?;
        records.into_iter().map(|r| (r, 1)).collect()
    } else if let Some(fts_expr) = build_fts_query(&raw_tokens) {
        let mut out = Vec::new();
        if let Some(ns) = query.namespace.as_deref() {
            let mut stmt = conn
                .prepare(
                    "SELECT r.key, r.id, r.shape, r.rev, r.fields_json, r.body,
                            bm25(records_fts, 0.0, 0.0, 2.0, 2.0, 10.0, 3.0, 1.0) AS rank
                     FROM records_fts
                     JOIN records r
                       ON r.branch = records_fts.branch AND r.key = records_fts.key
                     WHERE records_fts.branch = ?1 AND r.namespace = ?2 AND records_fts MATCH ?3",
                )
                .map_err(sql_err)?;
            let rows = stmt
                .query_map(params![branch, ns, &fts_expr], row_to_record_with_rank)
                .map_err(sql_err)?;
            for row in rows {
                let (rec, rank) = row.map_err(sql_err)??;
                let score = bm25_and_title_score(&rec, &raw_tokens, rank);
                out.push((rec, score));
            }
        } else {
            let mut stmt = conn
                .prepare(
                    "SELECT r.key, r.id, r.shape, r.rev, r.fields_json, r.body,
                            bm25(records_fts, 0.0, 0.0, 2.0, 2.0, 10.0, 3.0, 1.0) AS rank
                     FROM records_fts
                     JOIN records r
                       ON r.branch = records_fts.branch AND r.key = records_fts.key
                     WHERE records_fts.branch = ?1 AND records_fts MATCH ?2",
                )
                .map_err(sql_err)?;
            let rows = stmt
                .query_map(params![branch, &fts_expr], row_to_record_with_rank)
                .map_err(sql_err)?;
            for row in rows {
                let (rec, rank) = row.map_err(sql_err)??;
                let score = bm25_and_title_score(&rec, &raw_tokens, rank);
                out.push((rec, score));
            }
        }
        out
    } else {
        // Query contained non-alphanumeric-only tokens that FTS5 unicode61 strips; fall back cleanly.
        let sql_ns = if query.linked_from.is_some() {
            None
        } else {
            query.namespace.as_deref()
        };
        let records = load_branch_records_conn(conn, branch, sql_ns)?;
        return Ok(search_records(reg, &records, query));
    };

    // Pre-fetch link filter sets via the indexed `record_links` table.
    let links_to_ids: Option<HashSet<String>> = if let Some(target) = &query.links_to {
        Some(query_link_neighbors_in(conn, branch, target)?)
    } else {
        None
    };
    let linked_from_ids: Option<HashSet<String>> = if let Some(source) = &query.linked_from {
        Some(query_link_neighbors_out(conn, branch, source)?)
    } else {
        None
    };

    let mut hits = Vec::new();
    for (rec, score) in candidates {
        if let Some(ty) = &query.artifact_type
            && rec.shape.name != *ty
        {
            continue;
        }
        if let Some(allowed) = &links_to_ids
            && !allowed.contains(rec.id.as_str())
        {
            continue;
        }
        if let Some(allowed) = &linked_from_ids
            && !allowed.contains(rec.id.as_str())
        {
            continue;
        }
        let behind = plan_migration(reg, &rec)
            .ok()
            .is_some_and(|p| p.kind != MigrationKind::UpToDate);
        if query.behind_only && !behind {
            continue;
        }
        if !query
            .where_eq
            .iter()
            .all(|(k, v)| field_matches(&rec, k, v))
        {
            continue;
        }

        hits.push(SearchHit {
            key: rec.key.to_string(),
            id: rec.id.to_string(),
            shape: rec.shape.to_string(),
            effective_shape: rec.shape.to_string(),
            title: rec.title().map(str::to_string),
            behind,
            score,
        });
    }

    hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.key.cmp(&b.key)));
    Ok(hits)
}

fn traverse_sqlite_links(
    conn: &Connection,
    branch: &str,
    root_id: &str,
    direction: LinkDirection,
    max_depth: usize,
) -> Result<LinkGraph, StoreError> {
    let mut visited: HashSet<String> = HashSet::from([root_id.to_string()]);
    let mut queue: VecDeque<(String, usize)> = VecDeque::from([(root_id.to_string(), 0)]);
    let mut collected = Vec::new();
    let mut seen_edges: HashSet<(String, String, String)> = HashSet::new();

    while let Some((node, depth)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }
        let mut step_edges = Vec::new();
        if matches!(direction, LinkDirection::Out | LinkDirection::Both) {
            let mut stmt = conn
                .prepare(
                    "SELECT from_id, to_id, location FROM record_links
                     WHERE branch = ?1 AND from_id = ?2
                     ORDER BY to_id ASC, location ASC",
                )
                .map_err(sql_err)?;
            let rows = stmt
                .query_map(params![branch, &node], |r| {
                    Ok(LinkEdge {
                        from_id: r.get(0)?,
                        to_id: r.get(1)?,
                        location: r.get(2)?,
                    })
                })
                .map_err(sql_err)?;
            for row in rows {
                step_edges.push(row.map_err(sql_err)?);
            }
        }
        if matches!(direction, LinkDirection::In | LinkDirection::Both) {
            let mut stmt = conn
                .prepare(
                    "SELECT from_id, to_id, location FROM record_links
                     WHERE branch = ?1 AND to_id = ?2
                     ORDER BY from_id ASC, location ASC",
                )
                .map_err(sql_err)?;
            let rows = stmt
                .query_map(params![branch, &node], |r| {
                    Ok(LinkEdge {
                        from_id: r.get(0)?,
                        to_id: r.get(1)?,
                        location: r.get(2)?,
                    })
                })
                .map_err(sql_err)?;
            for row in rows {
                step_edges.push(row.map_err(sql_err)?);
            }
        }

        for edge in step_edges {
            let sig = (
                edge.from_id.clone(),
                edge.to_id.clone(),
                edge.location.clone(),
            );
            if seen_edges.insert(sig) {
                collected.push(edge.clone());
            }
            let next = if edge.from_id == node {
                edge.to_id
            } else {
                edge.from_id
            };
            if visited.insert(next.clone()) {
                queue.push_back((next, depth + 1));
            }
        }
    }

    Ok(LinkGraph {
        root_id: root_id.to_string(),
        edges: collected,
    })
}

fn query_link_neighbors_in(
    conn: &Connection,
    branch: &str,
    target_id: &str,
) -> Result<HashSet<String>, StoreError> {
    let mut stmt = conn
        .prepare("SELECT DISTINCT from_id FROM record_links WHERE branch = ?1 AND to_id = ?2")
        .map_err(sql_err)?;
    let rows = stmt
        .query_map(params![branch, target_id], |r| r.get::<_, String>(0))
        .map_err(sql_err)?;
    let mut out = HashSet::new();
    for row in rows {
        out.insert(row.map_err(sql_err)?);
    }
    Ok(out)
}

fn query_link_neighbors_out(
    conn: &Connection,
    branch: &str,
    source_id: &str,
) -> Result<HashSet<String>, StoreError> {
    let mut stmt = conn
        .prepare("SELECT DISTINCT to_id FROM record_links WHERE branch = ?1 AND from_id = ?2")
        .map_err(sql_err)?;
    let rows = stmt
        .query_map(params![branch, source_id], |r| r.get::<_, String>(0))
        .map_err(sql_err)?;
    let mut out = HashSet::new();
    for row in rows {
        out.insert(row.map_err(sql_err)?);
    }
    Ok(out)
}

/// Builds a safe FTS5 MATCH expression where every token is quoted as a phrase prefix (`"tok"*`).
/// Returns `None` if any token has no alphanumeric characters (falls back to exact scan).
fn build_fts_query(tokens: &[String]) -> Option<String> {
    if tokens.is_empty() {
        return None;
    }
    let mut parts = Vec::with_capacity(tokens.len());
    for tok in tokens {
        let cleaned = tok.replace('"', "");
        if !cleaned.chars().any(|c| c.is_alphanumeric()) {
            return None;
        }
        parts.push(format!("\"{cleaned}\"*"));
    }
    Some(parts.join(" "))
}

fn bm25_and_title_score(record: &ArtifactRecord, tokens: &[String], bm25_rank: f64) -> u32 {
    let base = ((-bm25_rank).clamp(0.0, 1000.0) * 100.0) as u32 + 1;
    base.saturating_add(title_match_boost(record, tokens))
}

fn title_match_boost(record: &ArtifactRecord, tokens: &[String]) -> u32 {
    let title = record.title().unwrap_or("").to_ascii_lowercase();
    let mut boost = 0u32;
    for tok in tokens {
        if title.contains(tok) {
            boost = boost.saturating_add(1000);
        }
    }
    boost
}

fn compute_record_rev(record: &ArtifactRecord) -> Result<String, StoreError> {
    let canonical = serde_json::json!({
        "key": record.key.as_str(),
        "shape": record.shape.to_string(),
        "id": record.id.as_str(),
        "fields": canonicalize_value(&Value::Object(record.fields.clone())),
        "body": record.body,
    });
    let bytes = serde_json::to_vec(&canonical).map_err(|e| StoreError::Io(e.to_string()))?;
    Ok(short_rev(&bytes))
}

fn added_record_diff(after: &ArtifactRecord) -> RecordDiff {
    let mut fields: Vec<FieldChange> = after
        .fields
        .iter()
        .map(|(k, v)| FieldChange {
            field: k.clone(),
            before: None,
            after: Some(v.clone()),
        })
        .collect();
    fields.sort_by(|a, b| a.field.cmp(&b.field));
    let (pre, secs) = parse_sections(after.body.as_deref().unwrap_or(""));
    let preamble_change = if pre.is_empty() {
        None
    } else {
        Some((String::new(), pre))
    };
    let sections = secs
        .into_iter()
        .map(|(name, content)| SectionChange {
            section: name,
            before: None,
            after: Some(content),
        })
        .collect();
    RecordDiff {
        key: after.key.to_string(),
        shape_change: Some((String::new(), after.shape.to_string())),
        preamble_change,
        fields,
        sections,
    }
}

fn deleted_record_diff(before: &ArtifactRecord) -> RecordDiff {
    let mut fields: Vec<FieldChange> = before
        .fields
        .iter()
        .map(|(k, v)| FieldChange {
            field: k.clone(),
            before: Some(v.clone()),
            after: None,
        })
        .collect();
    fields.sort_by(|a, b| a.field.cmp(&b.field));
    let (pre, secs) = parse_sections(before.body.as_deref().unwrap_or(""));
    let preamble_change = if pre.is_empty() {
        None
    } else {
        Some((pre, String::new()))
    };
    let sections = secs
        .into_iter()
        .map(|(name, content)| SectionChange {
            section: name,
            before: Some(content),
            after: None,
        })
        .collect();
    RecordDiff {
        key: before.key.to_string(),
        shape_change: Some((before.shape.to_string(), String::new())),
        preamble_change,
        fields,
        sections,
    }
}

fn validate_branch_name(name: &str) -> Result<(), StoreError> {
    let n = name.trim();
    if n.is_empty() || n.len() > 128 {
        return Err(StoreError::Invalid(format!(
            "invalid branch name '{name}': must be 1..=128 characters"
        )));
    }
    if n.starts_with('/') || n.ends_with('/') || n.contains("..") {
        return Err(StoreError::Invalid(format!(
            "invalid branch name '{name}': must not start/end with '/' or contain '..'"
        )));
    }
    if !n
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
    {
        return Err(StoreError::Invalid(format!(
            "invalid branch name '{name}': allowed chars [A-Za-z0-9._/-]"
        )));
    }
    Ok(())
}

fn load_registry_conn(conn: &Connection) -> Result<DefinitionRegistry, StoreError> {
    let mut stmt = conn
        .prepare("SELECT yaml FROM definitions ORDER BY namespace ASC, name ASC, version ASC")
        .map_err(sql_err)?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(sql_err)?;
    let mut reg = DefinitionRegistry::new();
    for row in rows {
        let yaml = row.map_err(sql_err)?;
        let def = ArtifactDefinition::from_yaml(&yaml).map_err(StoreError::Invalid)?;
        reg.register(def).map_err(StoreError::Invalid)?;
    }
    Ok(reg)
}

fn load_registry_tx(tx: &Transaction<'_>) -> Result<DefinitionRegistry, StoreError> {
    load_registry_conn(tx)
}

fn list_branches_conn(conn: &Connection) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT name FROM branches
             ORDER BY CASE WHEN name = 'main' THEN 0 ELSE 1 END, name ASC",
        )
        .map_err(sql_err)?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(sql_err)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(sql_err)?);
    }
    Ok(out)
}

fn list_branches_tx(tx: &Transaction<'_>) -> Result<Vec<String>, StoreError> {
    list_branches_conn(tx)
}

fn ensure_branch_exists_conn(conn: &Connection, branch: &str) -> Result<(), StoreError> {
    let exists: Option<String> = conn
        .query_row(
            "SELECT name FROM branches WHERE name = ?1",
            params![branch],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_err)?;
    if exists.is_none() {
        return Err(StoreError::NotFound(format!("branch '{branch}'")));
    }
    Ok(())
}

fn ensure_branch_exists_tx(tx: &Transaction<'_>, branch: &str) -> Result<(), StoreError> {
    ensure_branch_exists_conn(tx, branch)
}

fn branch_parent_tx(tx: &Transaction<'_>, branch: &str) -> Result<Option<String>, StoreError> {
    let parent: Option<Option<String>> = tx
        .query_row(
            "SELECT parent_branch FROM branches WHERE name = ?1",
            params![branch],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_err)?;
    Ok(parent.flatten())
}

fn load_branch_records_conn(
    conn: &Connection,
    branch: &str,
    namespace: Option<&str>,
) -> Result<Vec<ArtifactRecord>, StoreError> {
    let mut out = Vec::new();
    if let Some(ns) = namespace {
        let mut stmt = conn
            .prepare(
                "SELECT key, id, shape, rev, fields_json, body
                 FROM records WHERE branch = ?1 AND namespace = ?2
                 ORDER BY key ASC",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![branch, ns], row_to_record)
            .map_err(sql_err)?;
        for row in rows {
            out.push(row.map_err(sql_err)??);
        }
    } else {
        let mut stmt = conn
            .prepare(
                "SELECT key, id, shape, rev, fields_json, body
                 FROM records WHERE branch = ?1
                 ORDER BY key ASC",
            )
            .map_err(sql_err)?;
        let rows = stmt
            .query_map(params![branch], row_to_record)
            .map_err(sql_err)?;
        for row in rows {
            out.push(row.map_err(sql_err)??);
        }
    }
    Ok(out)
}

fn load_branch_records_tx(
    tx: &Transaction<'_>,
    branch: &str,
    namespace: Option<&str>,
) -> Result<Vec<ArtifactRecord>, StoreError> {
    load_branch_records_conn(tx, branch, namespace)
}

fn load_branch_map_conn(
    conn: &Connection,
    branch: &str,
) -> Result<BTreeMap<String, ArtifactRecord>, StoreError> {
    let records = load_branch_records_conn(conn, branch, None)?;
    Ok(records
        .into_iter()
        .map(|r| (r.key.to_string(), r))
        .collect())
}

fn load_branch_map_tx(
    tx: &Transaction<'_>,
    branch: &str,
) -> Result<BTreeMap<String, ArtifactRecord>, StoreError> {
    load_branch_map_conn(tx, branch)
}

fn load_branch_base_map_tx(
    tx: &Transaction<'_>,
    branch: &str,
) -> Result<BTreeMap<String, ArtifactRecord>, StoreError> {
    let mut stmt = tx
        .prepare(
            "SELECT key, id, shape, rev, fields_json, body
             FROM branch_base WHERE branch = ?1
             ORDER BY key ASC",
        )
        .map_err(sql_err)?;
    let rows = stmt
        .query_map(params![branch], row_to_record)
        .map_err(sql_err)?;
    let mut map = BTreeMap::new();
    for row in rows {
        let rec = row.map_err(sql_err)??;
        map.insert(rec.key.to_string(), rec);
    }
    Ok(map)
}

fn row_to_meta(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<ArtifactMeta, StoreError>> {
    let key_s: String = row.get(0)?;
    let id_s: String = row.get(1)?;
    let shape: String = row.get(2)?;
    let rev: String = row.get(3)?;
    Ok((|| {
        Ok(ArtifactMeta {
            key: CanonicalKey::parse(&key_s).map_err(StoreError::Invalid)?,
            id: ShortId::parse(&id_s).map_err(StoreError::Invalid)?,
            shape,
            rev,
        })
    })())
}

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<ArtifactRecord, StoreError>> {
    let tuple = (
        row.get::<_, String>(0)?,
        row.get::<_, String>(1)?,
        row.get::<_, String>(2)?,
        row.get::<_, String>(3)?,
        row.get::<_, String>(4)?,
        row.get::<_, Option<String>>(5)?,
    );
    Ok(tuple_to_record(tuple))
}

fn row_to_record_with_rank(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<(ArtifactRecord, f64), StoreError>> {
    let tuple = (
        row.get::<_, String>(0)?,
        row.get::<_, String>(1)?,
        row.get::<_, String>(2)?,
        row.get::<_, String>(3)?,
        row.get::<_, String>(4)?,
        row.get::<_, Option<String>>(5)?,
    );
    let rank: f64 = row.get(6)?;
    Ok(tuple_to_record(tuple).map(|rec| (rec, rank)))
}

fn tuple_to_record(
    tuple: (String, String, String, String, String, Option<String>),
) -> Result<ArtifactRecord, StoreError> {
    let (key_s, id_s, shape_s, rev, fields_json, body) = tuple;
    let fields: Map<String, Value> =
        serde_json::from_str(&fields_json).map_err(|e| StoreError::Invalid(e.to_string()))?;
    Ok(ArtifactRecord {
        key: CanonicalKey::parse(&key_s).map_err(StoreError::Invalid)?,
        id: ShortId::parse(&id_s).map_err(StoreError::Invalid)?,
        shape: ShapeRef::parse(&shape_s).map_err(StoreError::Invalid)?,
        fields,
        body,
        rev: Some(rev),
    })
}

fn sql_err(err: rusqlite::Error) -> StoreError {
    StoreError::Io(format!("sqlite error: {err}"))
}
