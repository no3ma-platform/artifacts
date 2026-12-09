use crate::config::FileCodec;
use crate::core::key::{CanonicalKey, ShapeRef, ShortId};
use crate::core::record::ArtifactRecord;
use regex_lite::Regex;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::OnceLock;

/// Encodes a single artifact record in the requested filesystem codec, adding `# <title>`
/// inline comments on short-id ref values in YAML / Markdown frontmatter.
pub fn encode_single(
    record: &ArtifactRecord,
    codec: FileCodec,
    titles: &HashMap<String, String>,
) -> Result<String, String> {
    match codec {
        FileCodec::Yml => {
            let obj = record_to_flat_map(record, true);
            let raw = yaml_serde::to_string(&Value::Object(obj))
                .map_err(|e| format!("failed to encode YAML: {e}"))?;
            Ok(annotate_yaml_ref_comments(&raw, &record.id, titles))
        }
        FileCodec::Md => {
            let obj = record_to_flat_map(record, false);
            let fm = yaml_serde::to_string(&Value::Object(obj))
                .map_err(|e| format!("failed to encode Markdown frontmatter: {e}"))?;
            let fm = annotate_yaml_ref_comments(&fm, &record.id, titles);
            let body = record.body.as_deref().unwrap_or("").trim();
            if body.is_empty() {
                Ok(format!("---\n{}---\n", fm))
            } else {
                Ok(format!("---\n{}---\n\n{body}\n", fm))
            }
        }
        FileCodec::Json => {
            let obj = record_to_flat_map(record, true);
            let mut s = serde_json::to_string_pretty(&Value::Object(obj))
                .map_err(|e| format!("failed to encode JSON: {e}"))?;
            s.push('\n');
            Ok(s)
        }
        FileCodec::Toml => {
            let obj = record_to_flat_map(record, true);
            let tv = json_map_to_toml_table(obj)?;
            toml::to_string_pretty(&toml::Value::Table(tv))
                .map_err(|e| format!("failed to encode TOML: {e}"))
        }
        FileCodec::Jsonl => {
            let obj = record_to_flat_map(record, true);
            let mut s = serde_json::to_string(&Value::Object(obj))
                .map_err(|e| format!("failed to encode JSONL: {e}"))?;
            s.push('\n');
            Ok(s)
        }
    }
}

/// Decodes a single-artifact file into an `ArtifactRecord` given its resolved `CanonicalKey`.
pub fn decode_single(
    key: CanonicalKey,
    raw: &str,
    codec: FileCodec,
    rev: String,
) -> Result<ArtifactRecord, String> {
    match codec {
        FileCodec::Yml => {
            let val: Value =
                yaml_serde::from_str(raw).map_err(|e| format!("invalid YAML for '{key}': {e}"))?;
            flat_value_to_record(key, val, None, rev)
        }
        FileCodec::Md => {
            let (fm, body) = split_frontmatter(raw)
                .ok_or_else(|| format!("missing YAML frontmatter in Markdown '{key}'"))?;
            let val: Value = yaml_serde::from_str(fm)
                .map_err(|e| format!("invalid YAML frontmatter for '{key}': {e}"))?;
            let body_opt = if body.trim().is_empty() {
                None
            } else {
                Some(body.trim().to_string())
            };
            flat_value_to_record(key, val, body_opt, rev)
        }
        FileCodec::Json | FileCodec::Jsonl => {
            let val: Value =
                serde_json::from_str(raw).map_err(|e| format!("invalid JSON for '{key}': {e}"))?;
            flat_value_to_record(key, val, None, rev)
        }
        FileCodec::Toml => {
            let tv: toml::Value =
                toml::from_str(raw).map_err(|e| format!("invalid TOML for '{key}': {e}"))?;
            let val = toml_to_json_value(tv)
                .map_err(|e| format!("failed to convert TOML value for '{key}': {e}"))?;
            flat_value_to_record(key, val, None, rev)
        }
    }
}

/// Encodes a collection of records for `single-file` (`.yml`/`.json`/`.toml`) or `jsonl` layout.
pub fn encode_collection(
    records: &[ArtifactRecord],
    codec: FileCodec,
    titles: &HashMap<String, String>,
) -> Result<String, String> {
    match codec {
        FileCodec::Jsonl => {
            let mut out = String::new();
            for rec in records {
                let mut obj = record_to_flat_map(rec, true);
                obj.insert("key".into(), Value::String(rec.key.to_string()));
                let line = serde_json::to_string(&Value::Object(obj))
                    .map_err(|e| format!("failed to encode JSONL line: {e}"))?;
                out.push_str(&line);
                out.push('\n');
            }
            Ok(out)
        }
        FileCodec::Yml => {
            let items: Vec<Value> = records
                .iter()
                .map(|r| {
                    let mut obj = record_to_flat_map(r, true);
                    obj.insert("key".into(), Value::String(r.key.to_string()));
                    Value::Object(obj)
                })
                .collect();
            let raw = yaml_serde::to_string(&Value::Array(items))
                .map_err(|e| format!("failed to encode YAML collection: {e}"))?;
            Ok(annotate_yaml_ref_comments_collection(&raw, titles))
        }
        FileCodec::Json => {
            let items: Vec<Value> = records
                .iter()
                .map(|r| {
                    let mut obj = record_to_flat_map(r, true);
                    obj.insert("key".into(), Value::String(r.key.to_string()));
                    Value::Object(obj)
                })
                .collect();
            let mut s = serde_json::to_string_pretty(&Value::Array(items))
                .map_err(|e| format!("failed to encode JSON collection: {e}"))?;
            s.push('\n');
            Ok(s)
        }
        FileCodec::Toml => {
            let mut items = Vec::with_capacity(records.len());
            for r in records {
                let mut obj = record_to_flat_map(r, true);
                obj.insert("key".into(), Value::String(r.key.to_string()));
                items.push(toml::Value::Table(json_map_to_toml_table(obj)?));
            }
            let mut root = toml::map::Map::new();
            root.insert("items".into(), toml::Value::Array(items));
            toml::to_string_pretty(&toml::Value::Table(root))
                .map_err(|e| format!("failed to encode TOML collection: {e}"))
        }
        FileCodec::Md => Err("single-file collection layout does not support .md format".into()),
    }
}

pub fn decode_collection(
    raw: &str,
    codec: FileCodec,
    rev: &str,
    default_namespace: &str,
) -> Result<Vec<ArtifactRecord>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let items: Vec<Value> = match codec {
        FileCodec::Jsonl => {
            let mut out = Vec::new();
            for (idx, line) in raw.lines().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                let v: Value = serde_json::from_str(line)
                    .map_err(|e| format!("invalid JSONL line {}: {e}", idx + 1))?;
                out.push(v);
            }
            out
        }
        FileCodec::Yml => {
            let v: Value =
                yaml_serde::from_str(raw).map_err(|e| format!("invalid YAML collection: {e}"))?;
            extract_collection_items(v)?
        }
        FileCodec::Json => {
            let v: Value =
                serde_json::from_str(raw).map_err(|e| format!("invalid JSON collection: {e}"))?;
            extract_collection_items(v)?
        }
        FileCodec::Toml => {
            let tv: toml::Value =
                toml::from_str(raw).map_err(|e| format!("invalid TOML collection: {e}"))?;
            let v = toml_to_json_value(tv)?;
            extract_collection_items(v)?
        }
        FileCodec::Md => {
            return Err("single-file collection layout does not support .md format".into());
        }
    };

    let mut records = Vec::with_capacity(items.len());
    for mut item in items {
        let obj = item
            .as_object_mut()
            .ok_or_else(|| "collection item must be a mapping/object".to_string())?;
        let key_str = obj
            .shift_remove("key")
            .and_then(|v| v.as_str().map(str::to_string))
            .or_else(|| {
                let ns = obj
                    .get("shape")
                    .and_then(Value::as_str)
                    .and_then(|s| ShapeRef::parse(s).ok())
                    .and_then(|s| s.namespace)
                    .unwrap_or_else(|| default_namespace.to_string());
                obj.get("id")
                    .and_then(Value::as_str)
                    .map(|id| format!("{ns}/{id}"))
            })
            .ok_or_else(|| "collection item missing 'key' and 'id'".to_string())?;
        let key = CanonicalKey::parse(key_str)?;
        records.push(flat_value_to_record(key, item, None, rev.to_string())?);
    }
    Ok(records)
}

fn extract_collection_items(val: Value) -> Result<Vec<Value>, String> {
    match val {
        Value::Array(arr) => Ok(arr),
        Value::Object(mut map) => match map.shift_remove("items") {
            Some(Value::Array(arr)) => Ok(arr),
            _ => Err("collection file must be a list or an object with an 'items' list".into()),
        },
        _ => Err("collection file must be a list or object".into()),
    }
}

fn record_to_flat_map(record: &ArtifactRecord, include_body: bool) -> Map<String, Value> {
    let mut obj = Map::new();
    obj.insert("shape".into(), Value::String(record.shape.to_string()));
    obj.insert("id".into(), Value::String(record.id.to_string()));
    for (k, v) in &record.fields {
        obj.insert(k.clone(), v.clone());
    }
    if include_body && let Some(body) = &record.body {
        obj.insert("body".into(), Value::String(body.clone()));
    }
    obj
}

fn flat_value_to_record(
    key: CanonicalKey,
    val: Value,
    md_body: Option<String>,
    rev: String,
) -> Result<ArtifactRecord, String> {
    let mut map = match val {
        Value::Object(m) => m,
        _ => {
            return Err(format!(
                "artifact '{key}' must serialize as a mapping/object"
            ));
        }
    };
    let shape_raw = map
        .shift_remove("shape")
        .and_then(|v| v.as_str().map(str::to_string))
        .ok_or_else(|| format!("artifact '{key}' missing required 'shape' header"))?;
    let id_raw = map
        .shift_remove("id")
        .and_then(|v| v.as_str().map(str::to_string))
        .ok_or_else(|| format!("artifact '{key}' missing required 'id' header"))?;
    let body_from_field = map
        .shift_remove("body")
        .and_then(|v| v.as_str().map(str::to_string));

    Ok(ArtifactRecord {
        key,
        shape: ShapeRef::parse(shape_raw)?,
        id: ShortId::parse(id_raw)?,
        fields: map,
        body: md_body.or(body_from_field),
        rev: Some(rev),
    })
}

fn split_frontmatter(raw: &str) -> Option<(&str, &str)> {
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let rest = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))?;
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed == "---" {
            return Some((&rest[..offset], &rest[offset + line.len()..]));
        }
        offset += line.len();
    }
    None
}

fn yaml_ref_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"^(\s*(?:-\s+(?:[A-Za-z0-9_-]+:\s+)?|[A-Za-z0-9_-]+:\s+))['"]?([a-z][a-z0-9]{1,7}-[a-z0-9]{4})['"]?$"#,
        )
        .expect("valid yaml ref line regex")
    })
}

fn sanitize_comment(s: &str) -> String {
    s.replace(['\r', '\n'], " ").trim().to_string()
}

fn json_map_to_toml_table(
    map: Map<String, Value>,
) -> Result<toml::map::Map<String, toml::Value>, String> {
    let mut out = toml::map::Map::new();
    for (k, v) in map {
        if let Some(tv) = json_to_toml_value(v)? {
            out.insert(k, tv);
        }
    }
    Ok(out)
}

fn json_to_toml_value(val: Value) -> Result<Option<toml::Value>, String> {
    match val {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(toml::Value::Boolean(b))),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Some(toml::Value::Integer(i)))
            } else if let Some(u) = n.as_u64() {
                let i =
                    i64::try_from(u).map_err(|_| format!("integer {u} exceeds TOML i64 range"))?;
                Ok(Some(toml::Value::Integer(i)))
            } else if let Some(f) = n.as_f64() {
                Ok(Some(toml::Value::Float(f)))
            } else {
                Err(format!("unsupported JSON number for TOML: {n}"))
            }
        }
        Value::String(s) => Ok(Some(toml::Value::String(s))),
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                if let Some(tv) = json_to_toml_value(item)? {
                    out.push(tv);
                }
            }
            Ok(Some(toml::Value::Array(out)))
        }
        Value::Object(m) => Ok(Some(toml::Value::Table(json_map_to_toml_table(m)?))),
    }
}

fn toml_to_json_value(tv: toml::Value) -> Result<Value, String> {
    match tv {
        toml::Value::String(s) => Ok(Value::String(s)),
        toml::Value::Integer(i) => Ok(Value::Number(i.into())),
        toml::Value::Float(f) => serde_json::Number::from_f64(f)
            .map(Value::Number)
            .ok_or_else(|| format!("non-finite TOML float '{f}' cannot be represented in JSON")),
        toml::Value::Boolean(b) => Ok(Value::Bool(b)),
        toml::Value::Datetime(dt) => Ok(Value::String(dt.to_string())),
        toml::Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(toml_to_json_value(item)?);
            }
            Ok(Value::Array(out))
        }
        toml::Value::Table(table) => {
            let mut out = Map::new();
            for (k, v) in table {
                out.insert(k, toml_to_json_value(v)?);
            }
            Ok(Value::Object(out))
        }
    }
}

/// Detects whether a YAML line opens a block scalar (`|`, `|-`, `|+`, `>`, `>-`, `>+`, etc.)
/// and returns the effective baseline indentation of its owning key/sequence item.
fn block_scalar_owner_indent(line: &str) -> Option<usize> {
    let lead = line.bytes().take_while(|&b| b == b' ').count();
    let rest = &line[lead..];
    let (owner_indent, after_sep) = if let Some(after_dash) = rest.strip_prefix("- ") {
        if let Some((_, val)) = after_dash.split_once(": ") {
            (lead + 2, val.trim())
        } else {
            (lead, after_dash.trim())
        }
    } else if let Some((_, val)) = rest.split_once(": ") {
        (lead, val.trim())
    } else {
        return None;
    };
    if is_yaml_block_header(after_sep) {
        Some(owner_indent)
    } else {
        None
    }
}

fn is_yaml_block_header(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first != '|' && first != '>' {
        return false;
    }
    let tail: &str = chars.as_str();
    if tail.len() > 2 {
        return false;
    }
    let mut seen_chomp = false;
    let mut seen_indent = false;
    for c in tail.chars() {
        match c {
            '+' | '-' if !seen_chomp => seen_chomp = true,
            '1'..='9' if !seen_indent => seen_indent = true,
            _ => return false,
        }
    }
    true
}

fn annotate_yaml_ref_comments_inner(
    yaml: &str,
    self_id: Option<&ShortId>,
    titles: &HashMap<String, String>,
) -> String {
    let re = yaml_ref_line_re();
    let mut out = String::with_capacity(yaml.len());
    let mut block_indent: Option<usize> = None;

    for line in yaml.lines() {
        if let Some(owner_indent) = block_indent {
            if line.trim().is_empty() {
                out.push_str(line);
                out.push('\n');
                continue;
            }
            let lead = line.bytes().take_while(|&b| b == b' ').count();
            if lead > owner_indent {
                out.push_str(line);
                out.push('\n');
                continue;
            }
            block_indent = None;
        }

        if let Some(owner_indent) = block_scalar_owner_indent(line) {
            block_indent = Some(owner_indent);
            out.push_str(line);
            out.push('\n');
            continue;
        }

        let trimmed = line.trim_start();
        let is_id_header = trimmed.starts_with("id:") || trimmed.starts_with("- id:");
        if !is_id_header
            && let Some(cap) = re.captures(line)
            && let Some(id) = cap.get(2).map(|m| m.as_str())
            && self_id.is_none_or(|sid| id != sid.as_str())
            && let Some(title) = titles.get(id)
        {
            out.push_str(line);
            out.push_str("  # ");
            out.push_str(&sanitize_comment(title));
            out.push('\n');
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn annotate_yaml_ref_comments(
    yaml: &str,
    self_id: &ShortId,
    titles: &HashMap<String, String>,
) -> String {
    annotate_yaml_ref_comments_inner(yaml, Some(self_id), titles)
}

fn annotate_yaml_ref_comments_collection(yaml: &str, titles: &HashMap<String, String>) -> String {
    annotate_yaml_ref_comments_inner(yaml, None, titles)
}
