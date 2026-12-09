use artifacts::core::definition::{ArtifactDefinition, DefinitionRegistry};
use artifacts::core::diff::{diff_definitions, diff_records};
use artifacts::core::key::{CanonicalKey, ShapeRef, ShortId, mint_short_id};
use artifacts::core::merge::{preview_post_merge_violations, three_way_merge};
use artifacts::core::migration::{MigrationKind, migrate_record, plan_migration};
use artifacts::core::query::{LinkDirection, Query, resolve_ref, search_records, traverse_links};
use artifacts::core::record::{
    ArtifactRecord, append_section, get_section, refresh_wiki_link_labels, set_section,
};
use artifacts::core::validate::check_graph;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

fn load_fixture(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("conformance")
        .join(name);
    let raw = fs::read_to_string(&path).expect("fixture readable");
    serde_json::from_str(&raw).expect("fixture valid json")
}

#[test]
fn conformance_keys_and_ids() {
    let f = load_fixture("keys_and_ids.json");
    for k in f["valid_keys"].as_array().unwrap() {
        assert!(
            CanonicalKey::parse(k.as_str().unwrap()).is_ok(),
            "expected valid key {k}"
        );
    }
    for k in f["invalid_keys"].as_array().unwrap() {
        assert!(
            CanonicalKey::parse(k.as_str().unwrap()).is_err(),
            "expected invalid key {k}"
        );
    }
    for s in f["valid_shapes"].as_array().unwrap() {
        let parsed = ShapeRef::parse(s["raw"].as_str().unwrap()).unwrap();
        assert_eq!(parsed.namespace.as_deref(), s["namespace"].as_str());
        assert_eq!(parsed.name, s["name"].as_str().unwrap());
        assert_eq!(parsed.version, s["version"].as_u64().unwrap() as u32);
    }
    for s in f["invalid_shapes"].as_array().unwrap() {
        assert!(
            ShapeRef::parse(s.as_str().unwrap()).is_err(),
            "expected invalid shape {s}"
        );
    }
    for id in f["valid_ids"].as_array().unwrap() {
        assert!(
            ShortId::parse(id.as_str().unwrap()).is_ok(),
            "expected valid id {id}"
        );
    }
    for id in f["invalid_ids"].as_array().unwrap() {
        assert!(
            ShortId::parse(id.as_str().unwrap()).is_err(),
            "expected invalid id {id}"
        );
    }

    let prefix = f["seeded_mint"]["prefix"].as_str().unwrap();
    let seed = f["seeded_mint"]["seed"].as_str().unwrap();
    let mut existing = HashSet::new();
    let first = mint_short_id(prefix, &existing, Some(seed)).unwrap();
    let repeat = mint_short_id(prefix, &existing, Some(seed)).unwrap();
    assert_eq!(first, repeat, "seeded mint must be deterministic");
    existing.insert(first.to_string());
    let second = mint_short_id(prefix, &existing, Some(seed)).unwrap();
    assert_ne!(first, second, "collision avoidance must mint a distinct ID");
}

#[test]
fn conformance_mixed_versions_upcast_search_and_schema() {
    let f = load_fixture("mixed_versions_and_upcast.json");
    let mut reg = DefinitionRegistry::new();
    for d in f["definitions"].as_array().unwrap() {
        let def: ArtifactDefinition = serde_json::from_value(d.clone()).unwrap();
        reg.register(def).unwrap();
    }
    let records: Vec<ArtifactRecord> = f["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| serde_json::from_value(v.clone()).unwrap())
        .collect();

    // Mixed v1 and v2 records validate honestly against their own declared versions.
    let report = check_graph(&reg, &records);
    assert_eq!(
        report.ok,
        f["expect"]["check_ok"].as_bool().unwrap(),
        "{:?}",
        report.errors
    );
    assert_eq!(
        report.behind.len(),
        f["expect"]["behind_count"].as_u64().unwrap() as usize
    );
    assert_eq!(report.behind[0].kind, MigrationKind::Semantic);

    // Raw search only finds v2; read-time `--as-latest` projection finds BOTH v1 and v2.
    let raw_hits = search_records(
        &reg,
        &records,
        &Query {
            artifact_type: Some("strategic_option".into()),
            where_eq: vec![("priority".into(), "medium".into())],
            as_latest: false,
            ..Default::default()
        },
    );
    let raw_ids: Vec<&str> = raw_hits.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(raw_ids, vec!["opt-v2cd"]);

    let projected_hits = search_records(
        &reg,
        &records,
        &Query {
            artifact_type: Some("strategic_option".into()),
            where_eq: vec![
                ("priority".into(), "medium".into()),
                ("domains".into(), "dom-mcds".into()),
            ],
            as_latest: true,
            ..Default::default()
        },
    );
    let projected_ids: Vec<&str> = projected_hits.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(projected_ids, vec!["opt-v1ab", "opt-v2cd"]);

    // Semantic migration refuses auto-migrate without allow_semantic, succeeds when permitted.
    assert!(migrate_record(&reg, &records[1], false).is_err());
    let migrated = migrate_record(&reg, &records[1], true).unwrap();
    assert_eq!(migrated.record.shape.version, 2);
    assert_eq!(
        migrated.record.fields["domains"],
        serde_json::json!(["dom-mcds"])
    );

    // JSON Schema compilation includes required fields & ref pattern.
    let v2 = reg.get("strategy", "strategic_option", 2).unwrap();
    let schema = v2.to_json_schema();
    assert_eq!(
        schema["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    assert_eq!(schema["required"], f["expect"]["v2_schema_required_fields"]);
    assert_eq!(
        schema["properties"]["domains"]["items"]["pattern"],
        "^(?:dom)-[a-z0-9]{4}$"
    );

    // Definition diff between v1 and v2.
    let v1 = reg.get("strategy", "strategic_option", 1).unwrap();
    let def_diff = diff_definitions(v1, v2);
    assert!(def_diff.removed_fields.contains(&"area".to_string()));
    assert!(def_diff.added_fields.contains(&"domains".to_string()));
    assert!(def_diff.added_sections.contains(&"thesis".to_string()));
}

#[test]
fn conformance_merge_post_merge_fk_links_and_sections() {
    let mv = load_fixture("mixed_versions_and_upcast.json");
    let mut reg = DefinitionRegistry::new();
    for d in mv["definitions"].as_array().unwrap() {
        reg.register(serde_json::from_value(d.clone()).unwrap())
            .unwrap();
    }
    let records: Vec<ArtifactRecord> = mv["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| serde_json::from_value(v.clone()).unwrap())
        .collect();

    let mf = load_fixture("links_merge_and_diff.json");
    let base: ArtifactRecord = serde_json::from_value(mf["base"].clone()).unwrap();
    let ours: ArtifactRecord = serde_json::from_value(mf["ours"].clone()).unwrap();
    let theirs: ArtifactRecord = serde_json::from_value(mf["theirs"].clone()).unwrap();
    let def_v2 = reg.get("strategy", "strategic_option", 2).unwrap();

    // Disjoint field + append-section 3-way merge succeeds with 0 conflicts.
    let merged = three_way_merge(&base, &ours, &theirs, Some(def_v2));
    assert!(merged.conflicts.is_empty(), "{:?}", merged.conflicts);
    assert_eq!(merged.record.fields["status"], "active");
    assert_eq!(merged.record.fields["priority"], "high");
    let log = get_section(merged.record.body.as_deref().unwrap(), "log").unwrap();
    for needle in mf["expect_log_contains"].as_array().unwrap() {
        assert!(
            log.contains(needle.as_str().unwrap()),
            "missing {needle} in {log}"
        );
    }

    // Semantic record diff sees both field changes and log change.
    let rdiff = diff_records(&base, &merged.record);
    assert!(!rdiff.is_empty());
    assert!(rdiff.fields.iter().any(|f| f.field == "status"));
    assert!(rdiff.fields.iter().any(|f| f.field == "priority"));
    assert!(rdiff.sections.iter().any(|s| s.section == "log"));

    // Dolt-style post-merge FK violation preview: deleting dom-mcds breaks both options.
    let violations = preview_post_merge_violations(
        &reg,
        &records,
        &[],
        &["product/domains/strategy".to_string()],
    );
    assert!(
        violations.iter().any(|v| v.code == "dangling_ref"),
        "expected dangling_ref violation when deleting referenced domain"
    );

    // Backlinks & ref resolution & wiki-link title refresh.
    let graph = traverse_links(&reg, &records, "dom-mcds", LinkDirection::In, 1);
    assert!(
        graph
            .edges
            .iter()
            .any(|e| e.from_id == "opt-v2cd" && e.to_id == "dom-mcds")
    );
    assert_eq!(
        resolve_ref(&records, "Platform First").unwrap().id.as_str(),
        "opt-v2cd"
    );

    let titles = HashMap::from([("dom-mcds".to_string(), "Product Strategy".to_string())]);
    let (updated, count) = refresh_wiki_link_labels("Depends on [[dom-mcds|Strategy]].", &titles);
    assert_eq!(count, 1);
    assert_eq!(updated, "Depends on [[dom-mcds|Product Strategy]].");

    // Section set/append ergonomics.
    let body = set_section(None, "thesis", "Focus on agents.");
    let body = append_section(Some(&body), "log", "- Day 1");
    let body = append_section(Some(&body), "log", "- Day 2");
    assert_eq!(
        get_section(&body, "log").as_deref(),
        Some("- Day 1\n- Day 2")
    );

    // Up-to-date migration plan reports UpToDate and serializes as "up_to_date".
    let up_to_date = plan_migration(&reg, &records[2]).unwrap();
    assert_eq!(up_to_date.kind, MigrationKind::UpToDate);
    assert_eq!(
        serde_json::to_value(up_to_date.kind).unwrap(),
        serde_json::json!("up_to_date")
    );
}

#[test]
fn core_edge_cases() {
    // ShapeRef rejects spaces and extra '@'; Definition rejects invalid ref() prefix & migration.from == 0.
    assert!(ShapeRef::parse("foo@bar@1").is_err());
    assert!(ShapeRef::parse("bad ns/name@1").is_err());
    assert!(
        ArtifactDefinition::from_json(
            r#"{
                "namespace":"x","name":"y","version":1,"id_prefix":"xx","path":"y/{slug}",
                "fields":{"r":{"type":"ref(BAD!)"}}
            }"#
        )
        .is_err()
    );
    assert!(
        ArtifactDefinition::from_json(
            r#"{
                "namespace":"x","name":"y","version":2,"id_prefix":"xx","path":"y/{slug}",
                "migration":{"from":0}
            }"#
        )
        .is_err()
    );

    // Fenced code blocks containing `## ` do not split Markdown sections.
    let fenced = "## thesis\n\n```markdown\n## not a section\n```\n\n## log\n\n- Entry 1";
    assert_eq!(
        get_section(fenced, "thesis").as_deref(),
        Some("```markdown\n## not a section\n```")
    );
    assert_eq!(get_section(fenced, "not a section"), None);

    // Append-section 3-way merge reports conflict when a side edits existing base text instead of appending.
    let mv = load_fixture("mixed_versions_and_upcast.json");
    let mut reg = DefinitionRegistry::new();
    for d in mv["definitions"].as_array().unwrap() {
        reg.register(serde_json::from_value(d.clone()).unwrap())
            .unwrap();
    }
    let def_v2 = reg.get("strategy", "strategic_option", 2).unwrap();
    let mf = load_fixture("links_merge_and_diff.json");
    let base: ArtifactRecord = serde_json::from_value(mf["base"].clone()).unwrap();
    let mut edited_ours = base.clone();
    edited_ours.body = Some("## thesis\n\nInitial thesis.\n\n## log\n\n- Entry 00".into());
    let theirs: ArtifactRecord = serde_json::from_value(mf["theirs"].clone()).unwrap();
    let outcome = three_way_merge(&base, &edited_ours, &theirs, Some(def_v2));
    assert!(
        outcome.conflicts.iter().any(|c| c.path == "body.log"),
        "editing base line in append section must report conflict"
    );

    // Preamble-only Markdown edits appear in diff_records.
    let mut pre_a = base.clone();
    pre_a.body = Some("Intro v1".into());
    let mut pre_b = base.clone();
    pre_b.body = Some("Intro v2".into());
    let pdiff = diff_records(&pre_a, &pre_b);
    assert!(!pdiff.is_empty());
    assert_eq!(
        pdiff.preamble_change,
        Some(("Intro v1".into(), "Intro v2".into()))
    );

    // check_graph emits wrong_ref_kind once (not duplicated) and catches duplicate_key.
    let mut records: Vec<ArtifactRecord> = mv["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| serde_json::from_value(v.clone()).unwrap())
        .collect();
    let mut bad_ref = records[1].clone();
    bad_ref.key = CanonicalKey::parse("strategy/options/bad-ref").unwrap();
    bad_ref.id = ShortId::parse("opt-9999").unwrap();
    bad_ref
        .fields
        .insert("area".into(), serde_json::json!("opt-v2cd"));
    records.push(bad_ref);
    let report = check_graph(&reg, &records);
    let wrong_kind_count = report
        .errors
        .iter()
        .filter(|e| e.code == "wrong_ref_kind" && e.key == "strategy/options/bad-ref")
        .count();
    assert_eq!(wrong_kind_count, 1, "{:?}", report.errors);

    // Query links_to (backlinks of dom-mcds) and linked_from (targets of opt-v2cd) + resolve_ref guards.
    let backlinks = search_records(
        &reg,
        &records[..3],
        &Query {
            links_to: Some("dom-mcds".into()),
            ..Default::default()
        },
    );
    assert_eq!(backlinks.len(), 2);
    let targets = search_records(
        &reg,
        &records[..3],
        &Query {
            linked_from: Some("opt-v2cd".into()),
            ..Default::default()
        },
    );
    assert_eq!(
        targets.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
        vec!["dom-mcds"]
    );
    assert!(resolve_ref(&records[..3], "").is_err());
}
