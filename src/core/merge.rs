use crate::core::definition::{ArtifactDefinition, DefinitionRegistry, SectionMode};
use crate::core::record::{ArtifactRecord, parse_sections, render_sections};
use crate::core::validate::{ValidationIssue, check_graph};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeConflict {
    pub path: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MergeOutcome {
    pub record: ArtifactRecord,
    pub conflicts: Vec<MergeConflict>,
}

/// Disjoint field-level & Markdown section-level 3-way merge.
/// Sections declared `mode: append` merge both sides' additions cleanly without conflicting.
pub fn three_way_merge(
    base: &ArtifactRecord,
    ours: &ArtifactRecord,
    theirs: &ArtifactRecord,
    def: Option<&ArtifactDefinition>,
) -> MergeOutcome {
    let mut conflicts = Vec::new();
    let mut merged_fields = Map::new();

    let mut all_keys = BTreeSet::new();
    for k in base
        .fields
        .keys()
        .chain(ours.fields.keys())
        .chain(theirs.fields.keys())
    {
        all_keys.insert(k.clone());
    }

    for k in all_keys {
        let b = base.fields.get(&k);
        let o = ours.fields.get(&k);
        let t = theirs.fields.get(&k);
        let chosen: Option<&Value> = if o == t {
            o
        } else if o == b {
            t
        } else if t == b {
            o
        } else {
            conflicts.push(MergeConflict {
                path: k.clone(),
                message: format!("concurrent conflicting edits on field '{k}'"),
            });
            o
        };
        if let Some(v) = chosen {
            merged_fields.insert(k, v.clone());
        }
    }

    let merged_body = merge_body(
        base.body.as_deref(),
        ours.body.as_deref(),
        theirs.body.as_deref(),
        def,
        &mut conflicts,
    );

    let shape = if ours.shape == theirs.shape || theirs.shape == base.shape {
        ours.shape.clone()
    } else if ours.shape == base.shape {
        theirs.shape.clone()
    } else {
        conflicts.push(MergeConflict {
            path: "shape".into(),
            message: format!(
                "concurrent shape changes: '{}' vs '{}'",
                ours.shape, theirs.shape
            ),
        });
        ours.shape.clone()
    };

    let mut record = ours.clone();
    record.shape = shape;
    record.fields = merged_fields;
    record.body = merged_body;
    MergeOutcome { record, conflicts }
}

/// Dolt-inspired post-merge FK/constraint preview: checks whether applying `upserts` and
/// `deleted_keys` to `current_records` introduces any broken FKs, wrong-kind refs, or schema errors.
pub fn preview_post_merge_violations(
    registry: &DefinitionRegistry,
    current_records: &[ArtifactRecord],
    upserts: &[ArtifactRecord],
    deleted_keys: &[String],
) -> Vec<ValidationIssue> {
    let deleted: HashSet<&str> = deleted_keys.iter().map(String::as_str).collect();
    let upsert_keys: HashSet<&str> = upserts.iter().map(|r| r.key.as_str()).collect();

    let mut next_state: Vec<ArtifactRecord> = current_records
        .iter()
        .filter(|r| !deleted.contains(r.key.as_str()) && !upsert_keys.contains(r.key.as_str()))
        .cloned()
        .collect();
    next_state.extend(upserts.iter().cloned());

    check_graph(registry, &next_state).errors
}

fn merge_body(
    base: Option<&str>,
    ours: Option<&str>,
    theirs: Option<&str>,
    def: Option<&ArtifactDefinition>,
    conflicts: &mut Vec<MergeConflict>,
) -> Option<String> {
    if ours == theirs {
        return ours.map(str::to_string);
    }
    if ours == base {
        return theirs.map(str::to_string);
    }
    if theirs == base {
        return ours.map(str::to_string);
    }

    let (b_pre, b_secs) = parse_sections(base.unwrap_or(""));
    let (o_pre, o_secs) = parse_sections(ours.unwrap_or(""));
    let (t_pre, t_secs) = parse_sections(theirs.unwrap_or(""));

    let merged_pre = if o_pre == t_pre || t_pre == b_pre {
        o_pre
    } else if o_pre == b_pre {
        t_pre
    } else {
        conflicts.push(MergeConflict {
            path: "body.preamble".into(),
            message: "concurrent edits to Markdown preamble".into(),
        });
        o_pre
    };

    let mut order: Vec<String> = Vec::new();
    for (name, _) in b_secs.iter().chain(o_secs.iter()).chain(t_secs.iter()) {
        if !order.iter().any(|n| n.eq_ignore_ascii_case(name)) {
            order.push(name.clone());
        }
    }

    let find = |secs: &[(String, String)], name: &str| -> String {
        secs.iter()
            .find(|(h, _)| h.eq_ignore_ascii_case(name))
            .map(|(_, c)| c.clone())
            .unwrap_or_default()
    };

    let mut merged_secs = Vec::new();
    for name in order {
        let b = find(&b_secs, &name);
        let o = find(&o_secs, &name);
        let t = find(&t_secs, &name);
        let is_append = def
            .and_then(|d| d.body.as_ref())
            .and_then(|bs| {
                bs.sections
                    .iter()
                    .find(|s| s.name.eq_ignore_ascii_case(&name))
            })
            .is_some_and(|s| s.mode == SectionMode::Append);

        let content = if o == t || t == b {
            o
        } else if o == b {
            t
        } else if is_append {
            if let Some(merged) = try_merge_append_section(&b, &o, &t) {
                merged
            } else {
                conflicts.push(MergeConflict {
                    path: format!("body.{name}"),
                    message: format!("concurrent conflicting edits on append section '## {name}'"),
                });
                o
            }
        } else {
            conflicts.push(MergeConflict {
                path: format!("body.{name}"),
                message: format!("concurrent conflicting edits on section '## {name}'"),
            });
            o
        };
        if !content.is_empty() {
            merged_secs.push((name, content));
        }
    }

    let rendered = render_sections(&merged_pre, &merged_secs);
    if rendered.is_empty() {
        None
    } else {
        Some(rendered)
    }
}

fn extract_append_suffix<'a>(base: &str, side: &'a str) -> Option<&'a str> {
    let b = base.trim();
    let s = side.trim();
    if b.is_empty() {
        return Some(s);
    }
    let rest = s.strip_prefix(b)?;
    if rest.is_empty() || rest.starts_with('\n') {
        Some(rest.trim())
    } else {
        None
    }
}

fn try_merge_append_section(base: &str, ours: &str, theirs: &str) -> Option<String> {
    let our_suffix = extract_append_suffix(base, ours)?;
    let their_suffix = extract_append_suffix(base, theirs)?;
    let mut parts = Vec::new();
    if !base.trim().is_empty() {
        parts.push(base.trim());
    }
    if !our_suffix.is_empty() {
        parts.push(our_suffix);
    }
    if !their_suffix.is_empty() && their_suffix != our_suffix {
        parts.push(their_suffix);
    }
    Some(parts.join("\n"))
}
