use crate::core::definition::ArtifactDefinition;
use crate::core::diff::RecordDiff;
use crate::core::key::CanonicalKey;
use crate::core::merge::MergeConflict;
use crate::core::query::{LinkDirection, LinkGraph, Query, SearchHit};
use crate::core::record::ArtifactRecord;
use crate::core::validate::ValidationIssue;
use crate::store::blobs::{BlobMeta, is_valid_digest};
use crate::store::{
    ArtifactMeta, ArtifactStore, BlobInventory, BranchableStore, QueryBackend, RevisionEntry,
    RevisionLog, StoreError,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fmt;
use std::io::Read;
use std::time::Duration;

const DEFAULT_TIMEOUT_SECS: u64 = 30;
const CONNECT_TIMEOUT_SECS: u64 = 10;
const MAX_JSON_BODY_BYTES: u64 = 32 * 1024 * 1024;
const MAX_BLOB_BODY_BYTES: u64 = 64 * 1024 * 1024;

/// Synchronous HTTP client backend implementing the `artifacts` v1 REST wire protocol
/// against any compatible remote server (such as the TypeScript `artifacts` runtime's
/// `createArtifactsHandler` running on Cloudflare Workers Durable Objects or Node).
///
/// Built on `ureq` + `rustls` with zero async/Tokio runtime overhead.
#[derive(Clone)]
pub struct HttpStore {
    base_url: String,
    token: Option<String>,
    branch: String,
    agent: ureq::Agent,
}

impl fmt::Debug for HttpStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpStore")
            .field("base_url", &self.base_url)
            .field("branch", &self.branch)
            .field("has_token", &self.token.is_some())
            .finish()
    }
}

impl HttpStore {
    /// Creates a new `HttpStore` pointing at `base_url` (e.g. `https://api.example.com/artifacts`)
    /// on the `"main"` branch with optional Bearer token authentication.
    pub fn new(base_url: impl AsRef<str>, token: Option<String>) -> Result<Self, StoreError> {
        Self::with_timeout(base_url, token, Duration::from_secs(DEFAULT_TIMEOUT_SECS))
    }

    /// Creates a new `HttpStore` with an explicit per-request timeout.
    pub fn with_timeout(
        base_url: impl AsRef<str>,
        token: Option<String>,
        timeout: Duration,
    ) -> Result<Self, StoreError> {
        let normalized = validate_base_url(base_url.as_ref())?;
        let token = token.and_then(|t| {
            let trimmed = t.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        });
        Ok(Self {
            base_url: normalized,
            token,
            branch: "main".to_string(),
            agent: build_agent(timeout),
        })
    }

    /// Returns a cloned handle targeting a specific branch on the same remote store.
    pub fn with_branch(&self, branch: &str) -> Result<Self, StoreError> {
        validate_branch_name(branch)?;
        let mut next = self.clone();
        next.branch = branch.to_string();
        Ok(next)
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn branch(&self) -> &str {
        &self.branch
    }

    /// Verifies connectivity via `GET /v1/health`.
    pub fn health(&self) -> Result<(), StoreError> {
        let url = self.url("/v1/health", &[]);
        let mut resp = self.send_empty(self.agent.get(&url))?;
        let status = resp.status().as_u16();
        let body = read_capped_bytes(&mut resp, MAX_JSON_BODY_BYTES)?;
        if status == 200 {
            Ok(())
        } else {
            Err(decode_http_error(status, &body))
        }
    }

    fn url(&self, path: &str, params: &[(&str, &str)]) -> String {
        let mut out = String::with_capacity(self.base_url.len() + path.len() + 32);
        out.push_str(&self.base_url);
        out.push_str(path);
        let mut first = true;
        for (k, v) in params {
            out.push(if first { '?' } else { '&' });
            first = false;
            out.push_str(&percent_encode(k));
            out.push('=');
            out.push_str(&percent_encode(v));
        }
        out
    }

    fn branch_param(&self) -> Option<(&'static str, &str)> {
        if self.branch == "main" {
            None
        } else {
            Some(("branch", self.branch.as_str()))
        }
    }

    fn apply_auth<B>(&self, req: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        if let Some(tok) = &self.token {
            req.header("Authorization", &format!("Bearer {tok}"))
        } else {
            req
        }
    }

    fn send_empty(
        &self,
        req: ureq::RequestBuilder<ureq::typestate::WithoutBody>,
    ) -> Result<ureq::http::Response<ureq::Body>, StoreError> {
        self.apply_auth(req)
            .call()
            .map_err(|e| StoreError::Io(format!("http request failed: {e}")))
    }

    fn send_json_bytes(
        &self,
        req: ureq::RequestBuilder<ureq::typestate::WithBody>,
        payload: &[u8],
    ) -> Result<ureq::http::Response<ureq::Body>, StoreError> {
        self.apply_auth(req)
            .header("Content-Type", "application/json")
            .send(payload)
            .map_err(|e| StoreError::Io(format!("http request failed: {e}")))
    }

    fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<T, StoreError> {
        let url = self.url(path, params);
        let mut resp = self.send_empty(self.agent.get(&url))?;
        let status = resp.status().as_u16();
        let body = read_capped_bytes(&mut resp, MAX_JSON_BODY_BYTES)?;
        if !(200..300).contains(&status) {
            return Err(decode_http_error(status, &body));
        }
        serde_json::from_slice(&body)
            .map_err(|e| StoreError::Io(format!("invalid JSON response from {path}: {e}")))
    }

    fn get_optional_json<T: DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<Option<T>, StoreError> {
        let url = self.url(path, params);
        let mut resp = self.send_empty(self.agent.get(&url))?;
        let status = resp.status().as_u16();
        let body = read_capped_bytes(&mut resp, MAX_JSON_BODY_BYTES)?;
        if status == 404 {
            if is_structural_404(&body) {
                return Err(decode_http_error(status, &body));
            }
            return Ok(None);
        }
        if !(200..300).contains(&status) {
            return Err(decode_http_error(status, &body));
        }
        let parsed = serde_json::from_slice(&body)
            .map_err(|e| StoreError::Io(format!("invalid JSON response from {path}: {e}")))?;
        Ok(Some(parsed))
    }

    fn post_json<T: DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, &str)],
        payload: &Value,
    ) -> Result<T, StoreError> {
        let url = self.url(path, params);
        let bytes = serde_json::to_vec(payload).map_err(|e| StoreError::Io(e.to_string()))?;
        let mut resp = self.send_json_bytes(self.agent.post(&url), &bytes)?;
        let status = resp.status().as_u16();
        let body = read_capped_bytes(&mut resp, MAX_JSON_BODY_BYTES)?;
        if !(200..300).contains(&status) {
            return Err(decode_http_error(status, &body));
        }
        serde_json::from_slice(&body)
            .map_err(|e| StoreError::Io(format!("invalid JSON response from {path}: {e}")))
    }
}

impl ArtifactStore for HttpStore {
    fn list_meta(&self, namespace: Option<&str>) -> Result<Vec<ArtifactMeta>, StoreError> {
        let mut params: Vec<(&str, &str)> = Vec::new();
        if let Some(ns) = namespace {
            params.push(("namespace", ns));
        }
        if let Some(bp) = self.branch_param() {
            params.push(bp);
        }
        self.get_json("/v1/meta", &params)
    }

    fn get(&self, key: &CanonicalKey) -> Result<Option<ArtifactRecord>, StoreError> {
        let path = format!("/v1/records/{}", encode_canonical_key(key.as_str()));
        let params: Vec<(&str, &str)> = self.branch_param().into_iter().collect();
        self.get_optional_json(&path, &params)
    }

    fn put(
        &self,
        record: &ArtifactRecord,
        expected_rev: Option<&str>,
    ) -> Result<String, StoreError> {
        let path = format!("/v1/records/{}", encode_canonical_key(record.key.as_str()));
        let params: Vec<(&str, &str)> = self.branch_param().into_iter().collect();
        let url = self.url(&path, &params);
        let payload = serde_json::to_vec(record).map_err(|e| StoreError::Io(e.to_string()))?;
        let mut req = self.agent.put(&url);
        if let Some(rev) = expected_rev {
            req = req.header("If-Match", rev);
        }
        let mut resp = self.send_json_bytes(req, &payload)?;
        let status = resp.status().as_u16();
        let body = read_capped_bytes(&mut resp, MAX_JSON_BODY_BYTES)?;
        if !(200..300).contains(&status) {
            return Err(decode_http_error(status, &body));
        }
        #[derive(Deserialize)]
        struct PutResp {
            rev: String,
        }
        let parsed: PutResp = serde_json::from_slice(&body)
            .map_err(|e| StoreError::Io(format!("invalid PUT record response: {e}")))?;
        Ok(parsed.rev)
    }

    fn delete(&self, key: &CanonicalKey, expected_rev: Option<&str>) -> Result<(), StoreError> {
        let path = format!("/v1/records/{}", encode_canonical_key(key.as_str()));
        let params: Vec<(&str, &str)> = self.branch_param().into_iter().collect();
        let url = self.url(&path, &params);
        let mut req = self.agent.delete(&url);
        if let Some(rev) = expected_rev {
            req = req.header("If-Match", rev);
        }
        let mut resp = self.send_empty(req)?;
        let status = resp.status().as_u16();
        let body = read_capped_bytes(&mut resp, MAX_JSON_BODY_BYTES)?;
        if status == 204 || (200..300).contains(&status) {
            Ok(())
        } else {
            Err(decode_http_error(status, &body))
        }
    }

    fn list_defs(&self) -> Result<Vec<ArtifactDefinition>, StoreError> {
        self.get_json("/v1/defs", &[])
    }

    fn get_def(
        &self,
        ns: &str,
        name: &str,
        ver: u32,
    ) -> Result<Option<ArtifactDefinition>, StoreError> {
        let path = format!(
            "/v1/defs/{}/{}/{}",
            percent_encode(ns),
            percent_encode(name),
            ver
        );
        self.get_optional_json(&path, &[])
    }

    fn put_def(&self, def: &ArtifactDefinition) -> Result<(), StoreError> {
        let url = self.url("/v1/defs", &[]);
        let payload = serde_json::to_vec(def).map_err(|e| StoreError::Io(e.to_string()))?;
        let mut resp = self.send_json_bytes(self.agent.put(&url), &payload)?;
        let status = resp.status().as_u16();
        let body = read_capped_bytes(&mut resp, MAX_JSON_BODY_BYTES)?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(decode_http_error(status, &body))
        }
    }

    fn put_blob(&self, bytes: &[u8], mime: &str) -> Result<BlobMeta, StoreError> {
        let url = self.url("/v1/blobs", &[]);
        let content_type = if mime.trim().is_empty() {
            "application/octet-stream"
        } else {
            mime.trim()
        };
        let mut resp = self
            .apply_auth(self.agent.post(&url))
            .header("Content-Type", content_type)
            .send(bytes)
            .map_err(|e| StoreError::Io(format!("http request failed: {e}")))?;
        let status = resp.status().as_u16();
        let body = read_capped_bytes(&mut resp, MAX_JSON_BODY_BYTES)?;
        if !(200..300).contains(&status) {
            return Err(decode_http_error(status, &body));
        }
        serde_json::from_slice(&body)
            .map_err(|e| StoreError::Io(format!("invalid POST blob response: {e}")))
    }

    fn get_blob(&self, digest: &str) -> Result<Option<(BlobMeta, Vec<u8>)>, StoreError> {
        if !is_valid_digest(digest) {
            return Err(StoreError::Invalid(format!(
                "invalid blob digest '{digest}'"
            )));
        }
        let path = format!("/v1/blobs/{}", percent_encode(digest));
        let url = self.url(&path, &[]);
        let mut resp = self.send_empty(self.agent.get(&url))?;
        let status = resp.status().as_u16();
        if status == 404 {
            let err_body = read_capped_bytes(&mut resp, MAX_JSON_BODY_BYTES)?;
            if is_structural_404(&err_body) {
                return Err(decode_http_error(status, &err_body));
            }
            return Ok(None);
        }
        if !(200..300).contains(&status) {
            let err_body = read_capped_bytes(&mut resp, MAX_JSON_BODY_BYTES)?;
            return Err(decode_http_error(status, &err_body));
        }
        let mime = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "application/octet-stream".to_string());
        if let Some(hdr_digest) = resp
            .headers()
            .get("x-blob-digest")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && hdr_digest != digest
        {
            return Err(StoreError::Io(format!(
                "blob digest header mismatch: requested {digest}, got {hdr_digest}"
            )));
        }
        let bytes = read_capped_bytes(&mut resp, MAX_BLOB_BODY_BYTES)?;
        let actual_digest = crate::store::blobs::sha256_digest(&bytes);
        if actual_digest != digest {
            return Err(StoreError::Io(format!(
                "blob integrity mismatch: expected {digest}, computed {actual_digest}"
            )));
        }
        let size = bytes.len() as u64;
        Ok(Some((
            BlobMeta {
                digest: digest.to_string(),
                mime,
                size,
            },
            bytes,
        )))
    }
}

impl QueryBackend for HttpStore {
    fn search_native(&self, query: &Query) -> Result<Vec<SearchHit>, StoreError> {
        let params: Vec<(&str, &str)> = self.branch_param().into_iter().collect();
        let payload = serde_json::to_value(query).map_err(|e| StoreError::Io(e.to_string()))?;
        self.post_json("/v1/query/search", &params, &payload)
    }

    fn links_native(
        &self,
        root_id: &str,
        direction: LinkDirection,
        max_depth: usize,
    ) -> Result<LinkGraph, StoreError> {
        let params: Vec<(&str, &str)> = self.branch_param().into_iter().collect();
        let dir = match direction {
            LinkDirection::Out => "out",
            LinkDirection::In => "in",
            LinkDirection::Both => "both",
        };
        let payload = json!({
            "root_id": root_id,
            "direction": dir,
            "max_depth": max_depth,
        });
        self.post_json("/v1/query/links", &params, &payload)
    }
}

impl RevisionLog for HttpStore {
    fn log(&self, key: &CanonicalKey) -> Result<Vec<RevisionEntry>, StoreError> {
        let path = format!("/v1/log/{}", encode_canonical_key(key.as_str()));
        let params: Vec<(&str, &str)> = self.branch_param().into_iter().collect();
        self.get_json(&path, &params)
    }

    fn get_at(&self, key: &CanonicalKey, rev: &str) -> Result<Option<ArtifactRecord>, StoreError> {
        let path = format!("/v1/revisions/{}", encode_canonical_key(key.as_str()));
        let mut params: Vec<(&str, &str)> = vec![("rev", rev)];
        if let Some(bp) = self.branch_param() {
            params.push(bp);
        }
        self.get_optional_json(&path, &params)
    }
}

impl BlobInventory for HttpStore {
    fn list_blobs(&self) -> Result<Vec<BlobMeta>, StoreError> {
        self.get_json("/v1/blobs", &[])
    }

    fn gc_blobs(&self, referenced: &HashSet<String>) -> Result<Vec<String>, StoreError> {
        let mut refs: Vec<&str> = referenced.iter().map(String::as_str).collect();
        refs.sort_unstable();
        #[derive(Deserialize)]
        struct GcResp {
            removed: Vec<String>,
        }
        let parsed: GcResp = self.post_json("/v1/blobs/gc", &[], &json!({ "referenced": refs }))?;
        Ok(parsed.removed)
    }
}

impl BranchableStore for HttpStore {
    fn branch_list(&self) -> Result<Vec<String>, StoreError> {
        self.get_json("/v1/branches", &[])
    }

    fn branch_create(&self, name: &str, from: Option<&str>) -> Result<(), StoreError> {
        validate_branch_name(name)?;
        let effective_from = match from {
            Some(f) => {
                validate_branch_name(f)?;
                Some(f)
            }
            None if self.branch != "main" => Some(self.branch.as_str()),
            None => None,
        };
        let url = self.url("/v1/branches", &[]);
        let payload = match effective_from {
            Some(f) => json!({ "name": name, "from": f }),
            None => json!({ "name": name }),
        };
        let bytes = serde_json::to_vec(&payload).map_err(|e| StoreError::Io(e.to_string()))?;
        let mut resp = self.send_json_bytes(self.agent.post(&url), &bytes)?;
        let status = resp.status().as_u16();
        let body = read_capped_bytes(&mut resp, MAX_JSON_BODY_BYTES)?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(decode_http_error(status, &body))
        }
    }

    fn branch_diff(&self, branch: &str) -> Result<Vec<RecordDiff>, StoreError> {
        validate_branch_name(branch)?;
        let path = format!("/v1/branches/{}/diff", percent_encode(branch));
        let params: Vec<(&str, &str)> = self.branch_param().into_iter().collect();
        self.get_json(&path, &params)
    }

    fn branch_merge(&self, branch: &str) -> Result<Vec<MergeConflict>, StoreError> {
        validate_branch_name(branch)?;
        let path = format!("/v1/branches/{}/merge", percent_encode(branch));
        let params: Vec<(&str, &str)> = self.branch_param().into_iter().collect();
        let url = self.url(&path, &params);
        let mut resp = self
            .apply_auth(self.agent.post(&url))
            .send_empty()
            .map_err(|e| StoreError::Io(format!("http request failed: {e}")))?;
        let status = resp.status().as_u16();
        let body = read_capped_bytes(&mut resp, MAX_JSON_BODY_BYTES)?;
        if !(200..300).contains(&status) {
            return Err(decode_http_error(status, &body));
        }
        #[derive(Deserialize)]
        struct MergeResp {
            conflicts: Vec<MergeConflict>,
        }
        let parsed: MergeResp = serde_json::from_slice(&body)
            .map_err(|e| StoreError::Io(format!("invalid branch merge response: {e}")))?;
        Ok(parsed.conflicts)
    }
}

fn build_agent(timeout: Duration) -> ureq::Agent {
    let connect_timeout = timeout.min(Duration::from_secs(CONNECT_TIMEOUT_SECS));
    ureq::Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(connect_timeout))
        .timeout_global(Some(timeout))
        .build()
        .new_agent()
}

fn read_capped_bytes(
    resp: &mut ureq::http::Response<ureq::Body>,
    cap: u64,
) -> Result<Vec<u8>, StoreError> {
    let mut reader = resp.body_mut().as_reader().take(cap + 1);
    let mut buf = Vec::new();
    reader
        .read_to_end(&mut buf)
        .map_err(|e| StoreError::Io(format!("failed reading http response body: {e}")))?;
    if buf.len() as u64 > cap {
        return Err(StoreError::Io(format!(
            "http response body exceeded {cap} byte limit"
        )));
    }
    Ok(buf)
}

#[derive(Deserialize)]
struct WireErrorEnvelope {
    error: WireErrorBody,
}

#[derive(Deserialize)]
struct WireErrorBody {
    kind: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    expected: Option<String>,
    #[serde(default)]
    actual: Option<String>,
    #[serde(default)]
    issues: Option<Vec<ValidationIssue>>,
    #[serde(default)]
    conflicts: Option<Vec<MergeConflict>>,
}

/// Returns true when an HTTP 404 indicates a misconfigured base URL/route, reverse-proxy HTML 404,
/// or nonexistent branch rather than a normal missing record/definition/blob lookup.
fn is_structural_404(body: &[u8]) -> bool {
    let Ok(env) = serde_json::from_slice::<WireErrorEnvelope>(body) else {
        return true;
    };
    if env.error.kind != "not_found" {
        return true;
    }
    let msg = env.error.message.trim();
    let stripped = msg.strip_prefix("not found: ").unwrap_or(msg);
    stripped.starts_with("route not found:") || stripped.starts_with("branch '")
}

fn strip_error_prefix(msg: &str, prefix: &str) -> String {
    msg.strip_prefix(prefix).unwrap_or(msg).to_string()
}

fn decode_http_error(status: u16, body: &[u8]) -> StoreError {
    if let Ok(env) = serde_json::from_slice::<WireErrorEnvelope>(body) {
        let e = env.error;
        return match e.kind.as_str() {
            "not_found" => StoreError::NotFound(strip_error_prefix(&e.message, "not found: ")),
            "conflict" => StoreError::Conflict {
                key: e.key.unwrap_or_default(),
                expected: e.expected.unwrap_or_default(),
                actual: e.actual.unwrap_or_else(|| "<missing>".to_string()),
            },
            "validation" => StoreError::Validation(e.issues.unwrap_or_default()),
            "merge_conflict" => StoreError::MergeConflict(e.conflicts.unwrap_or_default()),
            "invalid" | "unauthorized" | "unsupported" => {
                StoreError::Invalid(strip_error_prefix(&e.message, "invalid operation: "))
            }
            "io" => StoreError::Io(strip_error_prefix(&e.message, "storage io error: ")),
            _ => StoreError::Io(format!("http {status} ({}): {}", e.kind, e.message)),
        };
    }

    let snippet = String::from_utf8_lossy(body);
    let trimmed = snippet.trim();
    let detail = if trimmed.is_empty() {
        format!("http {status}")
    } else if let Some((cut, _)) = trimmed.char_indices().nth(240) {
        format!("http {status}: {}...", &trimmed[..cut])
    } else {
        format!("http {status}: {trimmed}")
    };

    match status {
        404 => StoreError::NotFound(detail),
        400 | 401 | 403 | 405 | 422 | 501 => StoreError::Invalid(detail),
        _ => StoreError::Io(detail),
    }
}

pub(crate) fn validate_base_url(raw: &str) -> Result<String, StoreError> {
    let trimmed = raw.trim();
    let rest = if let Some(r) = trimmed.strip_prefix("https://") {
        r
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else {
        return Err(StoreError::Invalid(
            "api url must start with http:// or https://".into(),
        ));
    };
    if trimmed.contains('?') || trimmed.contains('#') {
        return Err(StoreError::Invalid(
            "api url must not include query string or fragment".into(),
        ));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(StoreError::Invalid(
            "api url must not contain whitespace".into(),
        ));
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(StoreError::Invalid("api url is missing host".into()));
    }
    if authority.contains('@') {
        return Err(StoreError::Invalid(
            "api url must not embed credentials; pass a bearer token via token_env instead".into(),
        ));
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

fn validate_branch_name(name: &str) -> Result<(), StoreError> {
    if name.is_empty()
        || name.len() > 128
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/' | b'.'))
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains("..")
    {
        return Err(StoreError::Invalid(format!("invalid branch name '{name}'")));
    }
    Ok(())
}

fn encode_canonical_key(key: &str) -> String {
    key.split('/')
        .map(percent_encode)
        .collect::<Vec<_>>()
        .join("/")
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_normalizes_base_url() {
        assert_eq!(
            validate_base_url("https://api.example.com/artifacts/").unwrap(),
            "https://api.example.com/artifacts"
        );
        assert_eq!(
            validate_base_url("http://127.0.0.1:8787").unwrap(),
            "http://127.0.0.1:8787"
        );
        assert!(validate_base_url("ftp://example.com").is_err());
        let cred_err = validate_base_url("https://user:supersecret@example.com").unwrap_err();
        assert!(
            !cred_err.to_string().contains("supersecret"),
            "error leaked credentials: {cred_err}"
        );
        assert!(validate_base_url("https://example.com?foo=bar").is_err());
        assert!(validate_base_url("https://example.com#frag").is_err());
        assert!(validate_base_url("https://").is_err());
    }

    #[test]
    fn encodes_keys_and_query_values() {
        assert_eq!(
            encode_canonical_key("product/domains/strategy"),
            "product/domains/strategy"
        );
        assert_eq!(percent_encode("sha256:abcd"), "sha256%3Aabcd");
    }

    #[test]
    fn decodes_structured_wire_errors_and_handles_multibyte_truncation() {
        let conflict = decode_http_error(
            409,
            br#"{"error":{"kind":"conflict","message":"stale","key":"a/b","expected":"r1","actual":"r2"}}"#,
        );
        assert_eq!(
            conflict,
            StoreError::Conflict {
                key: "a/b".into(),
                expected: "r1".into(),
                actual: "r2".into(),
            }
        );

        let nf = decode_http_error(
            404,
            br#"{"error":{"kind":"not_found","message":"not found: missing record"}}"#,
        );
        assert_eq!(nf, StoreError::NotFound("missing record".into()));

        let unauth = decode_http_error(
            401,
            br#"{"error":{"kind":"unauthorized","message":"missing bearer token"}}"#,
        );
        assert_eq!(unauth, StoreError::Invalid("missing bearer token".into()));

        // Multi-byte UTF-8 body longer than 240 chars must truncate on char boundary without panicking.
        let long_utf8 = "é".repeat(300);
        let err = decode_http_error(502, long_utf8.as_bytes());
        let msg = err.to_string();
        assert!(msg.ends_with("..."), "expected ellipsis truncation: {msg}");
        assert!(msg.contains("http 502:"));

        // Structural 404 detection distinguishes route/branch errors from normal missing lookups.
        assert!(is_structural_404(
            br#"{"error":{"kind":"not_found","message":"route not found: GET /bad"}}"#
        ));
        assert!(is_structural_404(
            br#"{"error":{"kind":"not_found","message":"branch 'missing' does not exist"}}"#
        ));
        assert!(is_structural_404(
            b"<html><body>404 Not Found</body></html>"
        ));
        assert!(!is_structural_404(
            br#"{"error":{"kind":"not_found","message":"artifact 'product/domains/x' not found"}}"#
        ));
    }
}
