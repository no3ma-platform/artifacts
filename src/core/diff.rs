use crate::core::definition::ArtifactDefinition;
use crate::core::record::{ArtifactRecord, parse_sections};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldChange {
    pub field: String,
    pub before: Option<Value>,
    pub after: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionChange {
    pub section: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordDiff {
    pub key: String,
    pub shape_change: Option<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preamble_change: Option<(String, String)>,
    pub fields: Vec<FieldChange>,
    pub sections: Vec<SectionChange>,
}

impl RecordDiff {
    pub fn is_empty(&self) -> bool {
        self.shape_change.is_none()
            && self.preamble_change.is_none()
            && self.fields.is_empty()
            && self.sections.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefinitionDiff {
    pub from: String,
    pub to: String,
    pub added_fields: Vec<String>,
    pub removed_fields: Vec<String>,
    pub changed_fields: Vec<String>,
    pub added_sections: Vec<String>,
    pub removed_sections: Vec<String>,
    pub migration_notes: Option<String>,
}

pub fn diff_records(before: &ArtifactRecord, after: &ArtifactRecord) -> RecordDiff {
    let shape_change = if before.shape != after.shape {
        Some((before.shape.to_string(), after.shape.to_string()))
    } else {
        None
    };

    let mut all_fields = BTreeSet::new();
    for k in before.fields.keys().chain(after.fields.keys()) {
        all_fields.insert(k.clone());
    }
    let mut fields = Vec::new();
    for k in all_fields {
        let b = before.fields.get(&k);
        let a = after.fields.get(&k);
        if b != a {
            fields.push(FieldChange {
                field: k,
                before: b.cloned(),
                after: a.cloned(),
            });
        }
    }

    let (b_pre, b_secs) = parse_sections(before.body.as_deref().unwrap_or(""));
    let (a_pre, a_secs) = parse_sections(after.body.as_deref().unwrap_or(""));
    let preamble_change = if b_pre != a_pre {
        Some((b_pre, a_pre))
    } else {
        None
    };
    let mut sec_names = BTreeSet::new();
    for (n, _) in b_secs.iter().chain(a_secs.iter()) {
        sec_names.insert(n.clone());
    }
    let mut sections = Vec::new();
    for name in sec_names {
        let b = b_secs
            .iter()
            .find(|(h, _)| h == &name)
            .map(|(_, c)| c.clone());
        let a = a_secs
            .iter()
            .find(|(h, _)| h == &name)
            .map(|(_, c)| c.clone());
        if b != a {
            sections.push(SectionChange {
                section: name,
                before: b,
                after: a,
            });
        }
    }

    RecordDiff {
        key: after.key.to_string(),
        shape_change,
        preamble_change,
        fields,
        sections,
    }
}

pub fn diff_definitions(before: &ArtifactDefinition, after: &ArtifactDefinition) -> DefinitionDiff {
    let mut added_fields = Vec::new();
    let mut removed_fields = Vec::new();
    let mut changed_fields = Vec::new();

    for (k, spec) in &after.fields {
        match before.fields.get(k) {
            None => added_fields.push(k.clone()),
            Some(prev) if prev != spec => changed_fields.push(k.clone()),
            _ => {}
        }
    }
    for k in before.fields.keys() {
        if !after.fields.contains_key(k) {
            removed_fields.push(k.clone());
        }
    }

    let b_secs: BTreeSet<&str> = before
        .body
        .as_ref()
        .map(|b| b.sections.iter().map(|s| s.name.as_str()).collect())
        .unwrap_or_default();
    let a_secs: BTreeSet<&str> = after
        .body
        .as_ref()
        .map(|b| b.sections.iter().map(|s| s.name.as_str()).collect())
        .unwrap_or_default();

    let added_sections = a_secs
        .difference(&b_secs)
        .map(|s| (*s).to_string())
        .collect();
    let removed_sections = b_secs
        .difference(&a_secs)
        .map(|s| (*s).to_string())
        .collect();

    DefinitionDiff {
        from: before.shape_ref().to_string(),
        to: after.shape_ref().to_string(),
        added_fields,
        removed_fields,
        changed_fields,
        added_sections,
        removed_sections,
        migration_notes: after.migration.as_ref().and_then(|m| m.notes.clone()),
    }
}
