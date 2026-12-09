use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobMeta {
    pub digest: String,
    pub mime: String,
    pub size: u64,
}

/// Computes canonical lowercase `sha256:<64-hex>` digest.
pub fn sha256_digest(bytes: &[u8]) -> String {
    let mut ctx = Context::new(&SHA256);
    ctx.update(bytes);
    let d = ctx.finish();
    let mut hex = String::with_capacity(7 + 64);
    hex.push_str("sha256:");
    for b in d.as_ref() {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}

/// Short 16-hex content revision tag for CAS checks on local files.
pub fn short_rev(bytes: &[u8]) -> String {
    let full = sha256_digest(bytes);
    full[..7 + 16].to_string()
}

/// Validates whether `digest` has canonical `sha256:<64-lowercase-hex>` syntax.
pub fn is_valid_digest(digest: &str) -> bool {
    parse_valid_hex(digest).is_some()
}

/// Checks whether `mime` matches a `blob(...)` allow-list (empty list allows any MIME type).
pub fn mime_allowed(mime: &str, allowed: &[String]) -> bool {
    if allowed.is_empty() {
        return true;
    }
    let m = mime.trim().to_ascii_lowercase();
    allowed.iter().any(|pat| {
        let p = pat.trim().to_ascii_lowercase();
        if let Some(prefix) = p.strip_suffix("/*") {
            m.starts_with(&format!("{prefix}/"))
        } else {
            m == p
        }
    })
}

/// Content-addressed filesystem blob store (`<root>/<2hex>/<64hex>.bin` + `.meta.json`).
#[derive(Debug, Clone)]
pub struct FsBlobStore {
    root: PathBuf,
}

impl FsBlobStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn put(&self, bytes: &[u8], mime: &str) -> Result<BlobMeta, String> {
        let digest = sha256_digest(bytes);
        let hex = digest.strip_prefix("sha256:").unwrap();
        let dir = self.root.join(&hex[..2]);
        fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create blob dir '{}': {e}", dir.display()))?;

        let bin_path = dir.join(format!("{hex}.bin"));
        let meta_path = dir.join(format!("{hex}.meta.json"));
        let normalized_mime = mime.trim();
        let meta = BlobMeta {
            digest,
            mime: if normalized_mime.is_empty() {
                "application/octet-stream".to_string()
            } else {
                normalized_mime.to_string()
            },
            size: bytes.len() as u64,
        };
        if !bin_path.exists() {
            atomic_write(&bin_path, bytes)?;
        }
        let meta_json = serde_json::to_vec_pretty(&meta)
            .map_err(|e| format!("failed to serialize blob meta: {e}"))?;
        atomic_write(&meta_path, &meta_json)?;
        Ok(meta)
    }

    pub fn get(&self, digest: &str) -> Result<Option<(BlobMeta, Vec<u8>)>, String> {
        let Some(hex) = parse_valid_hex(digest) else {
            return Err(format!("invalid blob digest '{digest}'"));
        };
        let dir = self.root.join(&hex[..2]);
        let bin_path = dir.join(format!("{hex}.bin"));
        if !bin_path.exists() {
            return Ok(None);
        }
        let bytes = fs::read(&bin_path)
            .map_err(|e| format!("failed to read blob '{}': {e}", bin_path.display()))?;
        let actual_digest = sha256_digest(&bytes);
        if actual_digest != digest {
            return Err(format!(
                "corrupt blob '{}': expected digest '{digest}', computed '{actual_digest}'",
                bin_path.display()
            ));
        }
        let meta_path = dir.join(format!("{hex}.meta.json"));
        let meta = if meta_path.exists() {
            let raw = fs::read(&meta_path)
                .map_err(|e| format!("failed to read blob meta '{}': {e}", meta_path.display()))?;
            let parsed: BlobMeta = serde_json::from_slice(&raw)
                .map_err(|e| format!("invalid blob meta '{}': {e}", meta_path.display()))?;
            if parsed.digest != digest {
                return Err(format!(
                    "blob meta digest mismatch in '{}': expected '{digest}', found '{}'",
                    meta_path.display(),
                    parsed.digest
                ));
            }
            parsed
        } else {
            BlobMeta {
                digest: digest.to_string(),
                mime: "application/octet-stream".into(),
                size: bytes.len() as u64,
            }
        };
        Ok(Some((meta, bytes)))
    }

    pub fn list(&self) -> Result<Vec<BlobMeta>, String> {
        if !self.root.exists() {
            return Ok(Vec::new());
        }
        let mut by_digest: BTreeMap<String, BlobMeta> = BTreeMap::new();
        for bucket in fs::read_dir(&self.root)
            .map_err(|e| format!("failed to read blob root '{}': {e}", self.root.display()))?
        {
            let bucket = bucket.map_err(|e| e.to_string())?;
            let ft = bucket.file_type().map_err(|e| e.to_string())?;
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let bucket_name = bucket.file_name();
            let Some(bucket_hex) = bucket_name.to_str() else {
                continue;
            };
            if bucket_hex.len() != 2 || !is_lower_hex(bucket_hex) {
                continue;
            }
            for entry in fs::read_dir(bucket.path()).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                let eft = entry.file_type().map_err(|e| e.to_string())?;
                if eft.is_symlink() || !eft.is_file() {
                    continue;
                }
                let path = entry.path();
                let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if let Some(hex) = fname.strip_suffix(".meta.json")
                    && is_valid_hex_in_bucket(hex, bucket_hex)
                {
                    let raw = fs::read(&path).map_err(|e| e.to_string())?;
                    let meta: BlobMeta = serde_json::from_slice(&raw)
                        .map_err(|e| format!("invalid blob meta '{}': {e}", path.display()))?;
                    let digest = format!("sha256:{hex}");
                    if meta.digest != digest {
                        return Err(format!(
                            "blob meta digest mismatch in '{}': expected '{digest}', found '{}'",
                            path.display(),
                            meta.digest
                        ));
                    }
                    by_digest.insert(digest, meta);
                } else if let Some(hex) = fname.strip_suffix(".bin")
                    && is_valid_hex_in_bucket(hex, bucket_hex)
                {
                    let digest = format!("sha256:{hex}");
                    if !by_digest.contains_key(&digest) {
                        let size = entry.metadata().map_err(|e| e.to_string())?.len();
                        by_digest.insert(
                            digest.clone(),
                            BlobMeta {
                                digest,
                                mime: "application/octet-stream".into(),
                                size,
                            },
                        );
                    }
                }
            }
        }
        Ok(by_digest.into_values().collect())
    }

    /// Removes unreferenced blobs (including orphaned `.bin` or `.meta.json` files),
    /// returning the sorted list of deleted digests.
    pub fn gc(&self, referenced: &HashSet<String>) -> Result<Vec<String>, String> {
        if !self.root.exists() {
            return Ok(Vec::new());
        }
        let mut candidates: BTreeMap<String, String> = BTreeMap::new();
        for bucket in fs::read_dir(&self.root)
            .map_err(|e| format!("failed to read blob root '{}': {e}", self.root.display()))?
        {
            let bucket = bucket.map_err(|e| e.to_string())?;
            let ft = bucket.file_type().map_err(|e| e.to_string())?;
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let bucket_name = bucket.file_name();
            let Some(bucket_hex) = bucket_name.to_str() else {
                continue;
            };
            if bucket_hex.len() != 2 || !is_lower_hex(bucket_hex) {
                continue;
            }
            for entry in fs::read_dir(bucket.path()).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                let eft = entry.file_type().map_err(|e| e.to_string())?;
                if eft.is_symlink() || !eft.is_file() {
                    continue;
                }
                let path = entry.path();
                let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let hex = fname
                    .strip_suffix(".meta.json")
                    .or_else(|| fname.strip_suffix(".bin"));
                if let Some(hex) = hex
                    && is_valid_hex_in_bucket(hex, bucket_hex)
                {
                    candidates.insert(format!("sha256:{hex}"), hex.to_string());
                }
            }
        }

        let mut removed = Vec::new();
        for (digest, hex) in candidates {
            if !referenced.contains(&digest) {
                let dir = self.root.join(&hex[..2]);
                let _ = fs::remove_file(dir.join(format!("{hex}.bin")));
                let _ = fs::remove_file(dir.join(format!("{hex}.meta.json")));
                removed.push(digest);
            }
        }
        Ok(removed)
    }
}

fn is_lower_hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_hex_in_bucket(hex: &str, bucket: &str) -> bool {
    hex.len() == 64 && is_lower_hex(hex) && hex.starts_with(bucket)
}

fn parse_valid_hex(digest: &str) -> Option<&str> {
    let hex = digest.strip_prefix("sha256:")?;
    if hex.len() == 64 && is_lower_hex(hex) {
        Some(hex)
    } else {
        None
    }
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create directory '{}': {e}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("artifact");
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
    if let Err(e) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "failed to write temp file '{}': {e}",
            tmp.display()
        ));
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "failed to rename temp file to '{}': {e}",
            path.display()
        ));
    }
    Ok(())
}
