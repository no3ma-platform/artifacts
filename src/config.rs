use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceConfig {
    pub version: u32,
    #[serde(default)]
    pub definitions: Vec<String>,
    #[serde(default)]
    pub blobs: Option<BlobConfig>,
    #[serde(default)]
    pub mounts: Vec<MountConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobConfig {
    #[serde(default = "default_fs")]
    pub backend: String,
    #[serde(default)]
    pub root: String,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub token_env: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountConfig {
    #[serde(rename = "match")]
    pub match_spec: String,
    #[serde(default = "default_fs")]
    pub backend: String,
    #[serde(default)]
    pub layout: FsLayout,
    #[serde(default)]
    pub root: Option<String>,
    #[serde(default)]
    pub pattern: Option<String>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub format: Option<FileCodec>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub token_env: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FsLayout {
    #[default]
    Directory,
    Colocated,
    SingleFile,
    Jsonl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileCodec {
    Yml,
    Md,
    Json,
    Toml,
    Jsonl,
}

impl FileCodec {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Yml => "yml",
            Self::Md => "md",
            Self::Json => "json",
            Self::Toml => "toml",
            Self::Jsonl => "jsonl",
        }
    }

    pub fn from_path(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "yml" | "yaml" => Some(Self::Yml),
            "md" | "markdown" => Some(Self::Md),
            "json" => Some(Self::Json),
            "toml" => Some(Self::Toml),
            "jsonl" | "ndjson" => Some(Self::Jsonl),
            _ => None,
        }
    }
}

fn default_fs() -> String {
    "fs".to_string()
}

impl WorkspaceConfig {
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read config '{}': {e}", path.display()))?;
        Self::from_yaml(&raw)
    }

    pub fn from_yaml(raw: &str) -> Result<Self, String> {
        let cfg: Self =
            yaml_serde::from_str(raw).map_err(|e| format!("invalid artifacts.yml: {e}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1 {
            return Err(format!(
                "unsupported artifacts.yml version {} (expected 1)",
                self.version
            ));
        }
        for def_dir in &self.definitions {
            validate_workspace_rel_path(def_dir, "definitions", true)?;
        }
        if let Some(blobs) = &self.blobs {
            if blobs.backend.trim().is_empty() {
                return Err("blobs 'backend' must not be empty".into());
            }
            if blobs.backend == "fs" {
                validate_workspace_rel_path(&blobs.root, "blobs.root", false)?;
            } else if blobs.backend == "sqlite" {
                let target = blobs
                    .file
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(blobs.root.as_str());
                if target.trim().is_empty() {
                    return Err("blobs (sqlite) requires 'file' (or 'root') path".into());
                }
                validate_workspace_rel_path(target, "blobs.file", false)?;
            } else if blobs.backend == "api" {
                let url = blobs.url.as_deref().unwrap_or("");
                validate_api_url(url, "blobs.url")?;
                if let Some(env_name) = &blobs.token_env {
                    validate_env_var_name(env_name, "blobs.token_env")?;
                }
            }
        }
        for m in &self.mounts {
            if m.match_spec.trim().is_empty() {
                return Err("mount 'match' must not be empty".into());
            }
            if m.backend.trim().is_empty() {
                return Err(format!(
                    "mount '{}' backend must not be empty",
                    m.match_spec
                ));
            }
            if m.backend == "sqlite" {
                let file = m.file.as_deref().unwrap_or("");
                if file.trim().is_empty() {
                    return Err(format!("mount '{}' (sqlite) requires 'file'", m.match_spec));
                }
                validate_workspace_rel_path(
                    file,
                    &format!("mount '{}' file", m.match_spec),
                    false,
                )?;
            } else if m.backend == "api" {
                let url = m.url.as_deref().unwrap_or("");
                validate_api_url(url, &format!("mount '{}' url", m.match_spec))?;
                if let Some(env_name) = &m.token_env {
                    validate_env_var_name(
                        env_name,
                        &format!("mount '{}' token_env", m.match_spec),
                    )?;
                }
                if let Some(br) = &m.branch {
                    validate_branch_name(br, &format!("mount '{}' branch", m.match_spec))?;
                }
            } else if m.backend == "fs" {
                match m.layout {
                    FsLayout::Directory => {
                        let root = m.root.as_deref().unwrap_or("");
                        if root.trim().is_empty() {
                            return Err(format!(
                                "mount '{}' (directory) requires 'root'",
                                m.match_spec
                            ));
                        }
                        validate_workspace_rel_path(
                            root,
                            &format!("mount '{}' root", m.match_spec),
                            true,
                        )?;
                    }
                    FsLayout::Colocated => {
                        let pattern = m.pattern.as_deref().unwrap_or("");
                        if pattern.trim().is_empty() {
                            return Err(format!(
                                "mount '{}' (colocated) requires 'pattern'",
                                m.match_spec
                            ));
                        }
                        validate_workspace_rel_path(
                            pattern,
                            &format!("mount '{}' pattern", m.match_spec),
                            false,
                        )?;
                    }
                    FsLayout::SingleFile => {
                        let file = m.file.as_deref().unwrap_or("");
                        if file.trim().is_empty() {
                            return Err(format!(
                                "mount '{}' (SingleFile) requires 'file'",
                                m.match_spec
                            ));
                        }
                        validate_workspace_rel_path(
                            file,
                            &format!("mount '{}' file", m.match_spec),
                            false,
                        )?;
                        let resolved = m.format.or_else(|| FileCodec::from_path(Path::new(file)));
                        if resolved == Some(FileCodec::Md) {
                            return Err(format!(
                                "mount '{}' (single-file) does not support .md format",
                                m.match_spec
                            ));
                        }
                    }
                    FsLayout::Jsonl => {
                        let file = m.file.as_deref().unwrap_or("");
                        if file.trim().is_empty() {
                            return Err(format!(
                                "mount '{}' (Jsonl) requires 'file'",
                                m.match_spec
                            ));
                        }
                        validate_workspace_rel_path(
                            file,
                            &format!("mount '{}' file", m.match_spec),
                            false,
                        )?;
                        if let Some(fmt) = m.format
                            && fmt != FileCodec::Jsonl
                        {
                            return Err(format!(
                                "mount '{}' (jsonl) cannot use non-jsonl format '{:?}'",
                                m.match_spec, fmt
                            ));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Resolves the most specific mount for `(namespace, artifact_type)`.
    /// Precedence: exact `ns/type` > `ns/*` > `*`.
    pub fn resolve_mount(&self, namespace: &str, artifact_type: &str) -> Option<&MountConfig> {
        let exact = format!("{namespace}/{artifact_type}");
        let ns_wild = format!("{namespace}/*");
        self.mounts
            .iter()
            .find(|m| m.match_spec == exact)
            .or_else(|| self.mounts.iter().find(|m| m.match_spec == ns_wild))
            .or_else(|| self.mounts.iter().find(|m| m.match_spec == "*"))
    }

    pub fn blob_root(&self, workspace_root: &Path) -> PathBuf {
        match &self.blobs {
            Some(b) if b.backend == "fs" && !b.root.trim().is_empty() => {
                workspace_root.join(&b.root)
            }
            _ => workspace_root.join(".artifacts/blobs"),
        }
    }

    pub fn blob_sqlite_file(&self, workspace_root: &Path) -> Option<PathBuf> {
        let b = self.blobs.as_ref()?;
        if b.backend != "sqlite" {
            return None;
        }
        let rel = b
            .file
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(b.root.as_str());
        if rel.trim().is_empty() {
            None
        } else {
            Some(workspace_root.join(rel))
        }
    }

    pub fn blob_api_config(&self) -> Option<(&str, Option<&str>)> {
        let b = self.blobs.as_ref()?;
        if b.backend != "api" {
            return None;
        }
        let url = b.url.as_deref()?.trim();
        if url.is_empty() {
            None
        } else {
            Some((url, b.token_env.as_deref()))
        }
    }
}

fn validate_api_url(raw: &str, label: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    let rest = if let Some(r) = trimmed.strip_prefix("https://") {
        r
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else {
        return Err(format!("{label} must start with http:// or https://"));
    };
    if trimmed.contains('?') || trimmed.contains('#') {
        return Err(format!("{label} must not include query string or fragment"));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(format!("{label} must not contain whitespace"));
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(format!("{label} is missing host"));
    }
    if authority.contains('@') {
        return Err(format!(
            "{label} must not embed credentials; use 'token_env' instead"
        ));
    }
    Ok(())
}

fn validate_env_var_name(raw: &str, label: &str) -> Result<(), String> {
    let bytes = raw.as_bytes();
    if bytes.is_empty()
        || !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return Err(format!(
            "{label} '{raw}' must be a valid environment variable name (e.g. ARTIFACTS_TOKEN)"
        ));
    }
    Ok(())
}

fn validate_branch_name(raw: &str, label: &str) -> Result<(), String> {
    if raw.is_empty()
        || raw.len() > 128
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/' | b'.'))
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.contains("..")
    {
        return Err(format!("{label} '{raw}' is not a valid branch name"));
    }
    Ok(())
}

fn validate_workspace_rel_path(raw: &str, label: &str, allow_dot: bool) -> Result<(), String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if s.contains('\0') {
        return Err(format!("{label} '{raw}' contains null byte"));
    }
    if s.contains('\\') {
        return Err(format!(
            "{label} '{raw}' must use forward slashes ('/'), not backslashes"
        ));
    }
    if s.starts_with('/') || Path::new(s).is_absolute() {
        return Err(format!(
            "{label} '{raw}' must be a relative path inside the workspace"
        ));
    }
    // Reject Windows drive-letter prefixes such as `C:foo` on all platforms.
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!(
            "{label} '{raw}' must not contain a Windows drive prefix"
        ));
    }
    if !allow_dot && (s == "." || s == "./") {
        return Err(format!(
            "{label} '{raw}' must name a path inside the workspace"
        ));
    }
    for seg in s.split('/') {
        if seg == ".." {
            return Err(format!(
                "{label} '{raw}' must not contain '..' path traversal"
            ));
        }
    }
    Ok(())
}
