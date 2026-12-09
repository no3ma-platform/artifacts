use crate::core::definition::DefinitionRegistry;
use crate::core::migration::{MigrationKind, plan_migration, project_to_latest};
use crate::core::record::ArtifactRecord;
use crate::core::validate::extract_refs;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Query {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub artifact_type: Option<String>,
    #[serde(default)]
    pub where_eq: Vec<(String, String)>,
    #[serde(default)]
    pub behind_only: bool,
    /// Matches records that link to this target ID (i.e. backlinks of target).
    #[serde(default)]
    pub links_to: Option<String>,
    /// Matches records linked from this source ID (i.e. outgoing targets of source).
    #[serde(default)]
    pub linked_from: Option<String>,
    /// When true, applies deterministic upcast chains in-memory before evaluating `--where` & text.
    #[serde(default)]
    pub as_latest: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub key: String,
    pub id: String,
    pub shape: String,
    pub effective_shape: String,
    pub title: Option<String>,
    pub behind: bool,
    pub score: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkDirection {
    Out,
    In,
    Both,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkEdge {
    pub from_id: String,
    pub to_id: String,
    pub location: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkGraph {
    pub root_id: String,
    pub edges: Vec<LinkEdge>,
}

/// Searches across structured `--where` filters, full-text tokens, version/`--behind` flags,
/// and FK graph edges, optionally projecting older records to latest at read time (`as_latest`).
pub fn search_records(
    registry: &DefinitionRegistry,
    records: &[ArtifactRecord],
    query: &Query,
) -> Vec<SearchHit> {
    let edges = build_edges(registry, records);
    let tokens: Vec<String> = query
        .text
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();

    let mut hits = Vec::new();
    for rec in records {
        if let Some(ns) = &query.namespace
            && rec.key.namespace() != ns
        {
            continue;
        }
        if let Some(ty) = &query.artifact_type
            && rec.shape.name != *ty
        {
            continue;
        }

        let plan = plan_migration(registry, rec).ok();
        let behind = plan
            .as_ref()
            .is_some_and(|p| p.kind != MigrationKind::UpToDate);
        if query.behind_only && !behind {
            continue;
        }

        if let Some(target) = &query.links_to
            && !edges
                .iter()
                .any(|e| e.from_id == rec.id.as_str() && e.to_id == *target)
        {
            continue;
        }
        if let Some(source) = &query.linked_from
            && !edges
                .iter()
                .any(|e| e.from_id == *source && e.to_id == rec.id.as_str())
        {
            continue;
        }

        let effective = if query.as_latest {
            project_to_latest(registry, rec)
                .map(|p| p.record)
                .unwrap_or_else(|_| rec.clone())
        } else {
            rec.clone()
        };

        if !query
            .where_eq
            .iter()
            .all(|(k, v)| field_matches(&effective, k, v))
        {
            continue;
        }

        let score = if tokens.is_empty() {
            1
        } else {
            let s = score_text(&effective, &tokens);
            if s == 0 {
                continue;
            }
            s
        };

        hits.push(SearchHit {
            key: rec.key.to_string(),
            id: rec.id.to_string(),
            shape: rec.shape.to_string(),
            effective_shape: effective.shape.to_string(),
            title: effective.title().map(str::to_string),
            behind,
            score,
        });
    }

    hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.key.cmp(&b.key)));
    hits
}

pub fn traverse_links(
    registry: &DefinitionRegistry,
    records: &[ArtifactRecord],
    root_id: &str,
    direction: LinkDirection,
    max_depth: usize,
) -> LinkGraph {
    let all_edges = build_edges(registry, records);
    let mut visited: HashSet<String> = HashSet::from([root_id.to_string()]);
    let mut queue: VecDeque<(String, usize)> = VecDeque::from([(root_id.to_string(), 0)]);
    let mut collected = Vec::new();
    let mut seen_edges: HashSet<(String, String, String)> = HashSet::new();

    while let Some((node, depth)) = queue.pop_front() {
        if depth >= max_depth {
            continue;
        }
        for e in &all_edges {
            let match_out =
                matches!(direction, LinkDirection::Out | LinkDirection::Both) && e.from_id == node;
            let match_in =
                matches!(direction, LinkDirection::In | LinkDirection::Both) && e.to_id == node;
            if match_out || match_in {
                let sig = (e.from_id.clone(), e.to_id.clone(), e.location.clone());
                if seen_edges.insert(sig) {
                    collected.push(e.clone());
                }
                let next = if e.from_id == node {
                    &e.to_id
                } else {
                    &e.from_id
                };
                if visited.insert(next.clone()) {
                    queue.push_back((next.clone(), depth + 1));
                }
            }
        }
    }

    LinkGraph {
        root_id: root_id.to_string(),
        edges: collected,
    }
}

/// Resolves a user-supplied reference by exact ID, canonical key, logical path, or unique title.
pub fn resolve_ref<'a>(
    records: &'a [ArtifactRecord],
    query: &str,
) -> Result<&'a ArtifactRecord, String> {
    let q = query.trim();
    if q.is_empty() {
        return Err("empty artifact reference".into());
    }
    if let Some(r) = records
        .iter()
        .find(|r| r.id.as_str() == q || r.key.as_str() == q)
    {
        return Ok(r);
    }
    let path_matches: Vec<&ArtifactRecord> = records.iter().filter(|r| r.key.path() == q).collect();
    if path_matches.len() == 1 {
        return Ok(path_matches[0]);
    }
    if path_matches.len() > 1 {
        return Err(ambiguous_err(query, &path_matches));
    }
    let lower = q.to_ascii_lowercase();
    let exact_title_matches: Vec<&ArtifactRecord> = records
        .iter()
        .filter(|r| r.title().is_some_and(|t| t.eq_ignore_ascii_case(q)))
        .collect();
    if exact_title_matches.len() == 1 {
        return Ok(exact_title_matches[0]);
    }
    let title_matches: Vec<&ArtifactRecord> = records
        .iter()
        .filter(|r| {
            r.title()
                .is_some_and(|t| t.to_ascii_lowercase().contains(&lower))
        })
        .collect();
    match title_matches.as_slice() {
        [only] => Ok(*only),
        [] => Err(format!("artifact '{query}' not found")),
        many => Err(ambiguous_err(query, many)),
    }
}

fn ambiguous_err(query: &str, matches: &[&ArtifactRecord]) -> String {
    format!(
        "ambiguous reference '{query}'; matched: {}",
        matches
            .iter()
            .map(|r| format!("{} ({})", r.id, r.key))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn build_edges(registry: &DefinitionRegistry, records: &[ArtifactRecord]) -> Vec<LinkEdge> {
    let mut edges = Vec::new();
    for rec in records {
        if let Ok(def) = registry.resolve(&rec.shape) {
            for r in extract_refs(def, rec) {
                edges.push(LinkEdge {
                    from_id: rec.id.to_string(),
                    to_id: r.target_id,
                    location: r.location,
                });
            }
        }
    }
    edges
}

pub(crate) fn field_matches(record: &ArtifactRecord, field: &str, expected: &str) -> bool {
    if field == "id" {
        return record.id.as_str() == expected;
    }
    if field == "shape" {
        return record.shape.to_string() == expected;
    }
    match record.fields.get(field) {
        Some(Value::String(s)) => s == expected,
        Some(Value::Bool(b)) => b.to_string() == expected,
        Some(Value::Number(n)) => n.to_string() == expected,
        Some(Value::Array(items)) => items.iter().any(|v| match v {
            Value::String(s) => s == expected,
            Value::Number(n) => n.to_string() == expected,
            Value::Bool(b) => b.to_string() == expected,
            _ => false,
        }),
        _ => false,
    }
}

fn score_text(record: &ArtifactRecord, tokens: &[String]) -> u32 {
    let title = record.title().unwrap_or("").to_ascii_lowercase();
    let mut haystack = String::new();
    haystack.push_str(record.key.as_str());
    haystack.push(' ');
    haystack.push_str(record.id.as_str());
    haystack.push(' ');
    for v in record.fields.values() {
        append_text(v, &mut haystack);
    }
    if let Some(body) = &record.body {
        haystack.push_str(body);
    }
    let lower_hay = haystack.to_ascii_lowercase();

    let mut total = 0u32;
    for tok in tokens {
        let mut tok_score = 0u32;
        if title.contains(tok) {
            tok_score += 5;
        }
        if lower_hay.contains(tok) {
            tok_score += 1;
        }
        if tok_score == 0 {
            return 0; // Require every search token to match (AND semantics).
        }
        total += tok_score;
    }
    total
}

pub(crate) fn append_text(v: &Value, out: &mut String) {
    match v {
        Value::String(s) => {
            out.push_str(s);
            out.push(' ');
        }
        Value::Array(arr) => {
            for item in arr {
                append_text(item, out);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                append_text(item, out);
            }
        }
        _ => {}
    }
}
