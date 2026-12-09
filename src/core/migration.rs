use crate::core::definition::{ArtifactDefinition, DefinitionRegistry, UpcastOp};
use crate::core::record::ArtifactRecord;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationKind {
    UpToDate,
    Deterministic,
    Semantic,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationPlan {
    pub from_version: u32,
    pub latest_version: u32,
    pub kind: MigrationKind,
    pub hops: Vec<u32>,
    pub notes: Vec<String>,
}

/// Result of projecting an older record onto the latest definition version at read time.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedRecord {
    pub record: ArtifactRecord,
    pub plan: MigrationPlan,
}

/// Computes the version jump chain from `record.shape` to the latest registered version.
pub fn plan_migration(
    registry: &DefinitionRegistry,
    record: &ArtifactRecord,
) -> Result<MigrationPlan, String> {
    let current = registry.resolve(&record.shape)?;
    let latest = registry
        .latest(&current.namespace, &current.name)
        .ok_or_else(|| {
            format!(
                "no latest definition for {}/{}",
                current.namespace, current.name
            )
        })?;

    if current.version == latest.version {
        return Ok(MigrationPlan {
            from_version: current.version,
            latest_version: latest.version,
            kind: MigrationKind::UpToDate,
            hops: Vec::new(),
            notes: Vec::new(),
        });
    }

    let chain = collect_chain(registry, current, latest)?;
    let mut hops = Vec::new();
    let mut notes = Vec::new();
    for step in &chain {
        hops.push(step.version);
        if let Some(m) = &step.migration
            && let Some(n) = &m.notes
            && !n.trim().is_empty()
        {
            notes.push(format!("v{} -> v{}: {}", m.from, step.version, n.trim()));
        }
    }

    let kind = if notes.is_empty() {
        MigrationKind::Deterministic
    } else {
        MigrationKind::Semantic
    };

    Ok(MigrationPlan {
        from_version: current.version,
        latest_version: latest.version,
        kind,
        hops,
        notes,
    })
}

/// Projects `record` onto the latest definition in memory by applying deterministic `upcast`
/// steps along the version chain. Never mutates storage; leaves `rev` untouched.
pub fn project_to_latest(
    registry: &DefinitionRegistry,
    record: &ArtifactRecord,
) -> Result<ProjectedRecord, String> {
    let current = registry.resolve(&record.shape)?;
    let latest = registry
        .latest(&current.namespace, &current.name)
        .ok_or_else(|| {
            format!(
                "no latest definition for {}/{}",
                current.namespace, current.name
            )
        })?;
    let plan = plan_migration(registry, record)?;

    if current.version == latest.version {
        return Ok(ProjectedRecord {
            record: record.clone(),
            plan,
        });
    }

    let chain = collect_chain(registry, current, latest)?;
    let mut fields = record.fields.clone();
    for step in &chain {
        if let Some(m) = &step.migration {
            for op in &m.upcast {
                apply_op(&mut fields, op);
            }
        }
    }

    let mut projected = record.clone();
    projected.shape = latest.shape_ref();
    projected.fields = fields;
    Ok(ProjectedRecord {
        record: projected,
        plan,
    })
}

/// Migrates a record to the latest definition version. Refuses records requiring semantic
/// agent guidance unless `allow_semantic` is true.
pub fn migrate_record(
    registry: &DefinitionRegistry,
    record: &ArtifactRecord,
    allow_semantic: bool,
) -> Result<ProjectedRecord, String> {
    let projected = project_to_latest(registry, record)?;
    if projected.plan.kind == MigrationKind::Semantic && !allow_semantic {
        return Err(format!(
            "record '{}' ({}) requires semantic migration: {}",
            record.key,
            record.shape,
            projected.plan.notes.join(" | ")
        ));
    }
    Ok(projected)
}

fn collect_chain<'a>(
    registry: &'a DefinitionRegistry,
    current: &'a ArtifactDefinition,
    latest: &'a ArtifactDefinition,
) -> Result<Vec<&'a ArtifactDefinition>, String> {
    let mut chain = Vec::new();
    let mut cursor = current.version;
    while cursor < latest.version {
        // Prefer an explicit migration hop whose `migration.from == cursor`, else next version `cursor + 1`.
        let next = registry
            .all()
            .filter(|d| {
                d.namespace == current.namespace
                    && d.name == current.name
                    && d.version > cursor
                    && d.version <= latest.version
            })
            .find(|d| d.migration.as_ref().is_some_and(|m| m.from == cursor))
            .or_else(|| {
                registry
                    .get(&current.namespace, &current.name, cursor + 1)
                    .filter(|d| d.migration.as_ref().is_none_or(|m| m.from == cursor))
            })
            .ok_or_else(|| {
                format!(
                    "broken migration chain for {}/{} from v{} to v{}",
                    current.namespace, current.name, cursor, latest.version
                )
            })?;
        cursor = next.version;
        chain.push(next);
    }
    Ok(chain)
}

pub fn apply_op(fields: &mut Map<String, Value>, op: &UpcastOp) {
    match op {
        UpcastOp::Rename {
            from,
            to,
            wrap_list,
        } => {
            if let Some(val) = fields.shift_remove(from) {
                let next_val = if *wrap_list && !val.is_array() && !val.is_null() {
                    Value::Array(vec![val])
                } else {
                    val
                };
                fields.entry(to.clone()).or_insert(next_val);
            }
        }
        UpcastOp::Default { field, value } => {
            if matches!(fields.get(field), None | Some(Value::Null)) {
                fields.insert(field.clone(), value.clone());
            }
        }
        UpcastOp::Drop { field } => {
            fields.shift_remove(field);
        }
        UpcastOp::MapEnum { field, map } => {
            if let Some(Value::String(cur)) = fields.get(field)
                && let Some(mapped) = map.get(cur)
            {
                fields.insert(field.clone(), Value::String(mapped.clone()));
            }
        }
        UpcastOp::WrapList { field } => {
            if let Some(val) = fields.get(field).cloned()
                && !val.is_array()
                && !val.is_null()
            {
                fields.insert(field.clone(), Value::Array(vec![val]));
            }
        }
    }
}
