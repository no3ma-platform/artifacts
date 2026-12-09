use crate::core::key::{ShapeRef, is_valid_prefix};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

/// Immutable, versioned, storage-agnostic schema for an Artifact type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArtifactDefinition {
    pub namespace: String,
    pub name: String,
    pub version: u32,
    pub id_prefix: String,
    pub path: String,
    #[serde(default)]
    pub fields: BTreeMap<String, FieldSpec>,
    #[serde(default)]
    pub body: Option<BodySpec>,
    #[serde(default)]
    pub migration: Option<MigrationSpec>,
    #[serde(default)]
    pub guidance: Option<Guidance>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldSpec {
    #[serde(rename = "type")]
    pub field_type: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub default: Option<Value>,
    #[serde(default)]
    pub values: Vec<String>,
    #[serde(default)]
    pub description: Option<String>,
}

/// Parsed semantic type of a `FieldSpec`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedFieldType {
    String,
    Bool,
    Int,
    Float,
    Date,
    Enum(Vec<String>),
    Ref(Vec<String>),
    Blob(Vec<String>),
    List(Box<ParsedFieldType>),
    Object,
    Any,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BodySpec {
    #[serde(default)]
    pub sections: Vec<SectionSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionSpec {
    pub name: String,
    #[serde(default)]
    pub mode: SectionMode,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SectionMode {
    #[default]
    Replace,
    Append,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MigrationSpec {
    pub from: u32,
    #[serde(default)]
    pub upcast: Vec<UpcastOp>,
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpcastOp {
    Rename {
        from: String,
        to: String,
        #[serde(default)]
        wrap_list: bool,
    },
    Default {
        field: String,
        value: Value,
    },
    Drop {
        field: String,
    },
    MapEnum {
        field: String,
        map: BTreeMap<String, String>,
    },
    WrapList {
        field: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Guidance {
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub quality_guidelines: Vec<String>,
    #[serde(default)]
    pub example: Option<String>,
}

impl FieldSpec {
    pub fn parsed_type(&self) -> Result<ParsedFieldType, String> {
        parse_type_expr(&self.field_type, &self.values)
    }
}

pub fn parse_type_expr(raw: &str, enum_values: &[String]) -> Result<ParsedFieldType, String> {
    let s = raw.trim();
    if let Some(inner) = s.strip_prefix("list<").and_then(|x| x.strip_suffix('>')) {
        return Ok(ParsedFieldType::List(Box::new(parse_type_expr(
            inner,
            enum_values,
        )?)));
    }
    if let Some(inner) = s.strip_prefix("ref(").and_then(|x| x.strip_suffix(')')) {
        let targets: Vec<String> = inner
            .split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        if targets.is_empty() {
            return Err(format!("empty ref() target list in '{raw}'"));
        }
        for target in &targets {
            if !is_valid_prefix(target) {
                return Err(format!("invalid ref() target prefix '{target}' in '{raw}'"));
            }
        }
        return Ok(ParsedFieldType::Ref(targets));
    }
    if let Some(inner) = s.strip_prefix("blob(").and_then(|x| x.strip_suffix(')')) {
        let mimes: Vec<String> = inner
            .split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        return Ok(ParsedFieldType::Blob(mimes));
    }
    match s {
        "string" => Ok(ParsedFieldType::String),
        "bool" | "boolean" => Ok(ParsedFieldType::Bool),
        "int" | "integer" => Ok(ParsedFieldType::Int),
        "float" | "number" => Ok(ParsedFieldType::Float),
        "date" => Ok(ParsedFieldType::Date),
        "enum" => {
            if enum_values.is_empty() {
                return Err("enum field requires non-empty 'values'".to_string());
            }
            Ok(ParsedFieldType::Enum(enum_values.to_vec()))
        }
        "blob" => Ok(ParsedFieldType::Blob(Vec::new())),
        "object" => Ok(ParsedFieldType::Object),
        "any" => Ok(ParsedFieldType::Any),
        _ => Err(format!("unknown field type '{raw}'")),
    }
}

impl ArtifactDefinition {
    pub fn from_yaml(raw: &str) -> Result<Self, String> {
        let val: Value =
            yaml_serde::from_str(raw).map_err(|e| format!("invalid definition YAML: {e}"))?;
        let def: Self =
            serde_json::from_value(val).map_err(|e| format!("invalid definition YAML: {e}"))?;
        def.validate_self()?;
        Ok(def)
    }

    pub fn to_yaml(&self) -> Result<String, String> {
        let val = serde_json::to_value(self).map_err(|e| format!("invalid definition: {e}"))?;
        yaml_serde::to_string(&val).map_err(|e| format!("failed to encode definition YAML: {e}"))
    }

    pub fn from_json(raw: &str) -> Result<Self, String> {
        let def: Self =
            serde_json::from_str(raw).map_err(|e| format!("invalid definition JSON: {e}"))?;
        def.validate_self()?;
        Ok(def)
    }

    pub fn validate_self(&self) -> Result<(), String> {
        if self.namespace.is_empty() || self.name.is_empty() || self.version == 0 {
            return Err("definition requires non-empty namespace, name, and version >= 1".into());
        }
        ShapeRef::parse(self.shape_ref().to_string()).map_err(|_| {
            format!(
                "invalid definition namespace '{}' or name '{}'",
                self.namespace, self.name
            )
        })?;
        if !is_valid_prefix(&self.id_prefix) {
            return Err(format!("invalid id_prefix '{}'", self.id_prefix));
        }
        if self.path.is_empty()
            || self.path.starts_with('/')
            || self.path.contains('\\')
            || self.path.contains("..")
        {
            return Err(format!("invalid logical path template '{}'", self.path));
        }
        for (fname, fspec) in &self.fields {
            fspec
                .parsed_type()
                .map_err(|e| format!("field '{fname}': {e}"))?;
        }
        if let Some(m) = &self.migration
            && (m.from == 0 || m.from >= self.version)
        {
            return Err(format!(
                "migration.from ({}) must be in 1..{}",
                m.from, self.version
            ));
        }
        Ok(())
    }

    pub fn shape_ref(&self) -> ShapeRef {
        ShapeRef::qualified(&self.namespace, &self.name, self.version)
    }

    /// Compiles this immutable definition version to standard JSON Schema (Draft 2020-12)
    /// for `artifacts mcp`, Cockpit forms, API validation, and optional IDE autocomplete.
    pub fn to_json_schema(&self) -> Value {
        let mut props = Map::new();
        let mut required: Vec<Value> = Vec::new();

        props.insert(
            "shape".into(),
            json!({ "type": "string", "const": self.shape_ref().to_string() }),
        );
        props.insert(
            "id".into(),
            json!({
                "type": "string",
                "pattern": format!("^{}-[a-z0-9]{{4}}$", self.id_prefix)
            }),
        );

        for (name, spec) in &self.fields {
            let mut schema = spec
                .parsed_type()
                .map(|t| field_type_to_schema(&t))
                .unwrap_or_else(|_| json!({}));
            if let Some(obj) = schema.as_object_mut() {
                if let Some(desc) = &spec.description {
                    obj.insert("description".into(), Value::String(desc.clone()));
                }
                if let Some(def_val) = &spec.default {
                    obj.insert("default".into(), def_val.clone());
                }
            }
            props.insert(name.clone(), schema);
            if spec.required {
                required.push(Value::String(name.clone()));
            }
        }

        if let Some(body) = &self.body {
            let sec_names: Vec<&str> = body.sections.iter().map(|s| s.name.as_str()).collect();
            props.insert(
                "body".into(),
                json!({
                    "type": "string",
                    "description": format!("Markdown body (sections: {})", sec_names.join(", "))
                }),
            );
        }

        let mut root = Map::new();
        root.insert(
            "$schema".into(),
            Value::String("https://json-schema.org/draft/2020-12/schema".into()),
        );
        root.insert("title".into(), Value::String(self.shape_ref().to_string()));
        if let Some(desc) = self.guidance.as_ref().and_then(|g| g.description.as_ref()) {
            root.insert("description".into(), Value::String(desc.clone()));
        }
        root.insert("type".into(), Value::String("object".into()));
        root.insert("properties".into(), Value::Object(props));
        if !required.is_empty() {
            root.insert("required".into(), Value::Array(required));
        }
        root.insert("additionalProperties".into(), Value::Bool(false));
        Value::Object(root)
    }
}

fn field_type_to_schema(ft: &ParsedFieldType) -> Value {
    match ft {
        ParsedFieldType::String => json!({ "type": "string" }),
        ParsedFieldType::Bool => json!({ "type": "boolean" }),
        ParsedFieldType::Int => json!({ "type": "integer" }),
        ParsedFieldType::Float => json!({ "type": "number" }),
        ParsedFieldType::Date => json!({ "type": "string", "format": "date" }),
        ParsedFieldType::Enum(vals) => json!({ "type": "string", "enum": vals }),
        ParsedFieldType::Ref(prefixes) => json!({
            "type": "string",
            "pattern": format!("^(?:{})-[a-z0-9]{{4}}$", prefixes.join("|"))
        }),
        ParsedFieldType::Blob(_) => json!({
            "type": "string",
            "pattern": "^sha256:[0-9a-f]{64}$"
        }),
        ParsedFieldType::List(inner) => json!({
            "type": "array",
            "items": field_type_to_schema(inner)
        }),
        ParsedFieldType::Object => json!({ "type": "object" }),
        ParsedFieldType::Any => json!({}),
    }
}

/// Holds all immutable versions of installed `ArtifactDefinition`s.
#[derive(Debug, Clone, Default)]
pub struct DefinitionRegistry {
    defs: BTreeMap<(String, String, u32), ArtifactDefinition>,
}

impl DefinitionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, def: ArtifactDefinition) -> Result<(), String> {
        def.validate_self()?;
        let key = (def.namespace.clone(), def.name.clone(), def.version);
        if self.defs.contains_key(&key) {
            return Err(format!(
                "duplicate immutable definition {}/{}@{}",
                key.0, key.1, key.2
            ));
        }
        self.defs.insert(key, def);
        Ok(())
    }

    pub fn get(&self, ns: &str, name: &str, version: u32) -> Option<&ArtifactDefinition> {
        self.defs.get(&(ns.to_string(), name.to_string(), version))
    }

    pub fn resolve(&self, shape: &ShapeRef) -> Result<&ArtifactDefinition, String> {
        if let Some(ns) = &shape.namespace {
            return self
                .get(ns, &shape.name, shape.version)
                .ok_or_else(|| format!("unknown definition '{shape}'"));
        }
        let matches: Vec<&ArtifactDefinition> = self
            .defs
            .values()
            .filter(|d| d.name == shape.name && d.version == shape.version)
            .collect();
        match matches.as_slice() {
            [only] => Ok(*only),
            [] => Err(format!("unknown definition '{shape}'")),
            _ => Err(format!(
                "ambiguous unqualified shape '{shape}'; specify <namespace>/<name>@<ver>"
            )),
        }
    }

    pub fn latest(&self, ns: &str, name: &str) -> Option<&ArtifactDefinition> {
        self.defs
            .values()
            .filter(|d| d.namespace == ns && d.name == name)
            .max_by_key(|d| d.version)
    }

    pub fn all(&self) -> impl Iterator<Item = &ArtifactDefinition> {
        self.defs.values()
    }
}
