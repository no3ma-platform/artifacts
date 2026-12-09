use crate::core::definition::{ArtifactDefinition, DefinitionRegistry, ParsedFieldType};
use crate::core::key::ShortId;
use crate::core::migration::{MigrationKind, MigrationPlan, plan_migration};
use crate::core::record::{ArtifactRecord, extract_wiki_links, parse_sections};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationIssue {
    pub key: String,
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    pub severity: Severity,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BehindAdvisory {
    pub key: String,
    pub id: String,
    pub shape: String,
    pub latest_version: u32,
    pub kind: MigrationKind,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckReport {
    pub ok: bool,
    pub errors: Vec<ValidationIssue>,
    pub warnings: Vec<ValidationIssue>,
    pub behind: Vec<BehindAdvisory>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedRef {
    pub target_id: String,
    pub allowed_prefixes: Option<Vec<String>>,
    pub label: Option<String>,
    pub location: String,
}

/// Validates a single record honestly against its own declared `shape@ver`.
pub fn validate_record(
    registry: &DefinitionRegistry,
    record: &ArtifactRecord,
) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();
    let key = record.key.to_string();

    let def = match registry.resolve(&record.shape) {
        Ok(d) => d,
        Err(e) => {
            issues.push(err(&key, "unknown_shape", Some("shape"), e));
            return issues;
        }
    };

    if record.id.prefix() != def.id_prefix {
        issues.push(err(
            &key,
            "id_prefix_mismatch",
            Some("id"),
            format!(
                "id '{}' does not match definition prefix '{}'",
                record.id, def.id_prefix
            ),
        ));
    }

    for (fname, fspec) in &def.fields {
        match record.fields.get(fname) {
            None | Some(Value::Null) => {
                if fspec.required && fspec.default.is_none() {
                    issues.push(err(
                        &key,
                        "missing_required_field",
                        Some(fname),
                        format!("missing required field '{fname}' for {}", def.shape_ref()),
                    ));
                }
            }
            Some(val) => match fspec.parsed_type() {
                Ok(ft) => validate_value(&key, fname, val, &ft, &mut issues),
                Err(e) => issues.push(err(&key, "invalid_definition", Some(fname), e)),
            },
        }
    }

    for fname in record.fields.keys() {
        if !def.fields.contains_key(fname) {
            issues.push(err(
                &key,
                "unknown_field",
                Some(fname),
                format!("unknown field '{fname}' for {}", def.shape_ref()),
            ));
        }
    }

    if let Some(body_spec) = &def.body {
        let sections = record
            .body
            .as_deref()
            .map(|b| parse_sections(b).1)
            .unwrap_or_default();
        for sec in &body_spec.sections {
            let found = sections
                .iter()
                .find(|(h, _)| h.eq_ignore_ascii_case(&sec.name));
            if sec.required && found.is_none_or(|(_, c)| c.trim().is_empty()) {
                issues.push(err(
                    &key,
                    "missing_required_section",
                    Some(&format!("body.{}", sec.name)),
                    format!("missing required body section '## {}'", sec.name),
                ));
            }
        }
    }

    issues
}

/// Extracts all typed `ref(...)` field references AND inline `[[id|title]]` wiki-links.
pub fn extract_refs(def: &ArtifactDefinition, record: &ArtifactRecord) -> Vec<ExtractedRef> {
    let mut refs = Vec::new();
    for (fname, val) in &record.fields {
        if let Some(fspec) = def.fields.get(fname)
            && let Ok(ft) = fspec.parsed_type()
        {
            collect_field_refs(fname, val, &ft, &mut refs);
        }
        collect_inline_refs(fname, val, &mut refs);
    }
    if let Some(body) = &record.body {
        for wl in extract_wiki_links(body) {
            refs.push(ExtractedRef {
                target_id: wl.id,
                allowed_prefixes: None,
                label: wl.label,
                location: "body".into(),
            });
        }
    }
    refs
}

/// Validates an entire store graph: per-record version-honest schema validation, duplicate IDs,
/// dangling FKs, wrong-kind FKs, stale wiki-link labels, and non-blocking `behind` advisories.
pub fn check_graph(registry: &DefinitionRegistry, records: &[ArtifactRecord]) -> CheckReport {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut behind = Vec::new();

    let mut id_index: HashMap<String, &ArtifactRecord> = HashMap::new();
    let mut key_index: HashMap<String, &ArtifactRecord> = HashMap::new();
    for rec in records {
        if let Some(prev) = id_index.insert(rec.id.as_str().to_string(), rec) {
            errors.push(err(
                rec.key.as_str(),
                "duplicate_id",
                Some("id"),
                format!("duplicate id '{}' also used by '{}'", rec.id, prev.key),
            ));
        }
        if let Some(prev) = key_index.insert(rec.key.as_str().to_string(), rec) {
            errors.push(err(
                rec.key.as_str(),
                "duplicate_key",
                Some("key"),
                format!("duplicate key '{}' also used by '{}'", rec.key, prev.id),
            ));
        }
    }

    for rec in records {
        errors.extend(validate_record(registry, rec));

        if let Ok(def) = registry.resolve(&rec.shape) {
            for r in extract_refs(def, rec) {
                match id_index.get(&r.target_id) {
                    None => errors.push(err(
                        rec.key.as_str(),
                        "dangling_ref",
                        Some(&r.location),
                        format!("reference '{}' does not match any artifact", r.target_id),
                    )),
                    Some(target) => {
                        if let (Some(label), Some(actual_title)) = (&r.label, target.title())
                            && label != actual_title
                        {
                            warnings.push(ValidationIssue {
                                key: rec.key.to_string(),
                                code: "stale_link_label".into(),
                                field: Some(r.location.clone()),
                                severity: Severity::Warning,
                                message: format!(
                                    "link '[[{}|{}]]' is stale; current title is '{}'",
                                    r.target_id, label, actual_title
                                ),
                            });
                        }
                    }
                }
            }

            if let Ok(MigrationPlan {
                latest_version,
                kind,
                notes,
                ..
            }) = plan_migration(registry, rec)
                && kind != MigrationKind::UpToDate
            {
                behind.push(BehindAdvisory {
                    key: rec.key.to_string(),
                    id: rec.id.to_string(),
                    shape: rec.shape.to_string(),
                    latest_version,
                    kind,
                    notes,
                });
            }
        }
    }

    CheckReport {
        ok: errors.is_empty(),
        errors,
        warnings,
        behind,
    }
}

fn validate_value(
    key: &str,
    fname: &str,
    val: &Value,
    ft: &ParsedFieldType,
    issues: &mut Vec<ValidationIssue>,
) {
    match ft {
        ParsedFieldType::String => {
            if !val.is_string() {
                issues.push(err(
                    key,
                    "type_mismatch",
                    Some(fname),
                    format!("'{fname}' must be a string"),
                ));
            }
        }
        ParsedFieldType::Bool => {
            if !val.is_boolean() {
                issues.push(err(
                    key,
                    "type_mismatch",
                    Some(fname),
                    format!("'{fname}' must be a bool"),
                ));
            }
        }
        ParsedFieldType::Int => {
            if !(val.is_i64() || val.is_u64()) {
                issues.push(err(
                    key,
                    "type_mismatch",
                    Some(fname),
                    format!("'{fname}' must be an integer"),
                ));
            }
        }
        ParsedFieldType::Float => {
            if !val.is_number() {
                issues.push(err(
                    key,
                    "type_mismatch",
                    Some(fname),
                    format!("'{fname}' must be a number"),
                ));
            }
        }
        ParsedFieldType::Date => match val.as_str() {
            Some(s) if is_iso_date(s) => {}
            _ => issues.push(err(
                key,
                "invalid_date",
                Some(fname),
                format!("'{fname}' must be an ISO date YYYY-MM-DD"),
            )),
        },
        ParsedFieldType::Enum(allowed) => match val.as_str() {
            Some(s) if allowed.iter().any(|a| a == s) => {}
            _ => issues.push(err(
                key,
                "invalid_enum",
                Some(fname),
                format!("'{fname}' must be one of [{}]", allowed.join(", ")),
            )),
        },
        ParsedFieldType::Ref(allowed) => match val.as_str().and_then(|s| ShortId::parse(s).ok()) {
            Some(sid) if allowed.iter().any(|p| p == sid.prefix()) => {}
            Some(sid) => issues.push(err(
                key,
                "wrong_ref_kind",
                Some(fname),
                format!(
                    "'{fname}' ref '{}' has prefix '{}', expected one of [{}]",
                    sid,
                    sid.prefix(),
                    allowed.join(", ")
                ),
            )),
            None => issues.push(err(
                key,
                "invalid_ref",
                Some(fname),
                format!(
                    "'{fname}' must be a valid short-id ref ({})",
                    allowed.join("|")
                ),
            )),
        },
        ParsedFieldType::Blob(_) => match val.as_str() {
            Some(s) if is_sha256_digest(s) => {}
            _ => issues.push(err(
                key,
                "invalid_blob_digest",
                Some(fname),
                format!("'{fname}' must be a sha256:<64-hex> blob digest"),
            )),
        },
        ParsedFieldType::List(inner) => match val.as_array() {
            Some(items) => {
                for (idx, item) in items.iter().enumerate() {
                    validate_value(key, &format!("{fname}[{idx}]"), item, inner, issues);
                }
            }
            None => issues.push(err(
                key,
                "type_mismatch",
                Some(fname),
                format!("'{fname}' must be a list"),
            )),
        },
        ParsedFieldType::Object => {
            if !val.is_object() {
                issues.push(err(
                    key,
                    "type_mismatch",
                    Some(fname),
                    format!("'{fname}' must be an object"),
                ));
            }
        }
        ParsedFieldType::Any => {}
    }
}

fn collect_field_refs(fname: &str, val: &Value, ft: &ParsedFieldType, out: &mut Vec<ExtractedRef>) {
    match ft {
        ParsedFieldType::Ref(prefixes) => {
            if let Some(s) = val.as_str()
                && ShortId::parse(s).is_ok()
            {
                out.push(ExtractedRef {
                    target_id: s.to_string(),
                    allowed_prefixes: Some(prefixes.clone()),
                    label: None,
                    location: fname.to_string(),
                });
            }
        }
        ParsedFieldType::List(inner) => {
            if let Some(items) = val.as_array() {
                for (i, item) in items.iter().enumerate() {
                    collect_field_refs(&format!("{fname}[{i}]"), item, inner, out);
                }
            }
        }
        _ => {}
    }
}

fn collect_inline_refs(location: &str, val: &Value, out: &mut Vec<ExtractedRef>) {
    match val {
        Value::String(s) => {
            for wl in extract_wiki_links(s) {
                out.push(ExtractedRef {
                    target_id: wl.id,
                    allowed_prefixes: None,
                    label: wl.label,
                    location: location.to_string(),
                });
            }
        }
        Value::Array(arr) => {
            for (i, v) in arr.iter().enumerate() {
                collect_inline_refs(&format!("{location}[{i}]"), v, out);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                collect_inline_refs(&format!("{location}.{k}"), v, out);
            }
        }
        _ => {}
    }
}

fn is_iso_date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10
        || b[4] != b'-'
        || b[7] != b'-'
        || !b[0..4].iter().all(u8::is_ascii_digit)
        || !b[5..7].iter().all(u8::is_ascii_digit)
        || !b[8..10].iter().all(u8::is_ascii_digit)
    {
        return false;
    }
    let year: u32 = s[0..4].parse().unwrap_or(0);
    let month: u32 = s[5..7].parse().unwrap_or(0);
    let day: u32 = s[8..10].parse().unwrap_or(0);
    let is_leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=max_day).contains(&day)
}

fn is_sha256_digest(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn err(key: &str, code: &str, field: Option<&str>, message: String) -> ValidationIssue {
    ValidationIssue {
        key: key.to_string(),
        code: code.to_string(),
        field: field.map(str::to_string),
        severity: Severity::Error,
        message,
    }
}
