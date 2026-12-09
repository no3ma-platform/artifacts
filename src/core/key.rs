use ring::digest::{Context, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;

/// Lowercase alphabet avoiding visually confusing characters when minting fresh IDs.
const MINT_ALPHABET: &[u8] = b"23456789abcdefghjkmnpqrstuvwxyz";

/// Storage-agnostic canonical key: `<namespace>/<logical-path>`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CanonicalKey(String);

impl CanonicalKey {
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, String> {
        let s = raw.as_ref().trim();
        if s.is_empty() || s.starts_with('/') || s.ends_with('/') {
            return Err(format!(
                "invalid canonical key '{s}': must be <namespace>/<path>"
            ));
        }
        let parts: Vec<&str> = s.split('/').collect();
        if parts.len() < 2 {
            return Err(format!(
                "invalid canonical key '{s}': must include namespace and path"
            ));
        }
        for seg in &parts {
            if seg.is_empty() || *seg == "." || *seg == ".." {
                return Err(format!("invalid segment '{seg}' in canonical key '{s}'"));
            }
            if !seg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            {
                return Err(format!(
                    "invalid character in segment '{seg}' of canonical key '{s}'"
                ));
            }
        }
        Ok(Self(s.to_string()))
    }

    pub fn namespace(&self) -> &str {
        self.0.split('/').next().unwrap_or("")
    }

    pub fn path(&self) -> &str {
        self.0.split_once('/').map(|(_, p)| p).unwrap_or("")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for CanonicalKey {
    type Error = String;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<CanonicalKey> for String {
    fn from(k: CanonicalKey) -> Self {
        k.0
    }
}

impl fmt::Display for CanonicalKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Versioned reference to an `ArtifactDefinition`: `<name>@<ver>` or `<ns>/<name>@<ver>`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ShapeRef {
    pub namespace: Option<String>,
    pub name: String,
    pub version: u32,
}

impl ShapeRef {
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, String> {
        let s = raw.as_ref().trim();
        let (head, ver_str) = s
            .rsplit_once('@')
            .ok_or_else(|| format!("invalid shape '{s}': expected <name>@<version>"))?;
        let version: u32 = ver_str
            .parse()
            .map_err(|_| format!("invalid version '{ver_str}' in shape '{s}'"))?;
        if version == 0 {
            return Err(format!(
                "invalid version 0 in shape '{s}': versions start at 1"
            ));
        }
        let (namespace, name) = match head.split_once('/') {
            Some((ns, nm)) if is_valid_shape_ident(ns) && is_valid_shape_ident(nm) => {
                (Some(ns.to_string()), nm.to_string())
            }
            None if is_valid_shape_ident(head) => (None, head.to_string()),
            _ => return Err(format!("invalid shape name '{head}' in '{s}'")),
        };
        Ok(Self {
            namespace,
            name,
            version,
        })
    }

    pub fn qualified(namespace: impl Into<String>, name: impl Into<String>, version: u32) -> Self {
        Self {
            namespace: Some(namespace.into()),
            name: name.into(),
            version,
        }
    }
}

impl fmt::Display for ShapeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.namespace {
            Some(ns) => write!(f, "{ns}/{}@{}", self.name, self.version),
            None => write!(f, "{}@{}", self.name, self.version),
        }
    }
}

impl TryFrom<String> for ShapeRef {
    type Error = String;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<ShapeRef> for String {
    fn from(s: ShapeRef) -> Self {
        s.to_string()
    }
}

/// Typed collision-free short identifier: `<prefix>-<4chars>` (e.g. `dom-mcds`, `opt-4m1x`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ShortId(String);

impl ShortId {
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, String> {
        let s = raw.as_ref().trim();
        let (prefix, suffix) = s
            .split_once('-')
            .ok_or_else(|| format!("invalid short id '{s}': expected <prefix>-<4chars>"))?;
        if !is_valid_prefix(prefix) {
            return Err(format!("invalid short id prefix '{prefix}' in '{s}'"));
        }
        if suffix.len() != 4
            || !suffix
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        {
            return Err(format!(
                "invalid short id suffix '{suffix}' in '{s}': expected 4 lowercase alphanumeric chars"
            ));
        }
        Ok(Self(s.to_string()))
    }

    pub fn prefix(&self) -> &str {
        self.0.split_once('-').map(|(p, _)| p).unwrap_or("")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ShortId {
    type Error = String;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<ShortId> for String {
    fn from(id: ShortId) -> Self {
        id.0
    }
}

impl fmt::Display for ShortId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

fn is_valid_shape_ident(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

pub fn is_valid_prefix(prefix: &str) -> bool {
    let mut chars = prefix.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (2..=8).contains(&prefix.len())
        && first.is_ascii_lowercase()
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// Mints a collision-free short ID `<prefix>-<4chars>`.
/// When `seed` is `Some`, derives deterministically via SHA-256 (ideal for reproducible tests).
pub fn mint_short_id(
    prefix: &str,
    existing: &HashSet<String>,
    seed: Option<&str>,
) -> Result<ShortId, String> {
    if !is_valid_prefix(prefix) {
        return Err(format!("invalid id_prefix '{prefix}'"));
    }
    let rng = SystemRandom::new();
    for attempt in 0u32..1024 {
        let mut bytes = [0u8; 4];
        if let Some(s) = seed {
            let mut ctx = Context::new(&SHA256);
            ctx.update(prefix.as_bytes());
            ctx.update(b":");
            ctx.update(s.as_bytes());
            ctx.update(b":");
            ctx.update(&attempt.to_le_bytes());
            let digest = ctx.finish();
            bytes.copy_from_slice(&digest.as_ref()[..4]);
        } else {
            rng.fill(&mut bytes)
                .map_err(|_| "failed to generate random bytes for short id".to_string())?;
        }
        let suffix: String = bytes
            .iter()
            .map(|b| MINT_ALPHABET[(*b as usize) % MINT_ALPHABET.len()] as char)
            .collect();
        let candidate = format!("{prefix}-{suffix}");
        if !existing.contains(&candidate) {
            return ShortId::parse(candidate);
        }
    }
    Err(format!("exhausted short-id space for prefix '{prefix}'"))
}
