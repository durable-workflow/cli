//! The schemas, examples and fixtures other projects read from this
//! repository (docs/conformance.md) keep their published contracts.

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn read(path: &str) -> Value {
    let text = fs::read_to_string(root().join(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn names(directory: &str) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(root().join(directory))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Every `codec` or `payload_codec` property, with the object declaring it.
fn codec_fields<'a>(schema: &'a Value, path: String, found: &mut BTreeMap<String, &'a Value>) {
    let children: Vec<(String, &Value)> = match schema {
        Value::Object(map) => map
            .iter()
            .map(|(key, value)| (key.clone(), value))
            .collect(),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect(),
        _ => return,
    };
    if let Some(properties) = schema.get("properties") {
        for name in ["codec", "payload_codec"] {
            if properties.get(name).is_some() {
                found.insert(format!("{path}/{name}"), schema);
            }
        }
    }
    for (key, value) in children {
        codec_fields(value, format!("{path}/{key}"), found);
    }
}

#[test]
fn every_published_payload_codec_is_avro_and_required() {
    let files = names("schemas/output");
    let schemas: Vec<(String, Value)> = files
        .iter()
        .filter(|name| name.ends_with(".schema.json"))
        .map(|name| (name.clone(), read(&format!("schemas/output/{name}"))))
        .collect();
    let mut found = BTreeMap::new();
    for (name, schema) in &schemas {
        codec_fields(schema, name.clone(), &mut found);
    }
    let paths: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(
        paths,
        [
            "workflow-query.schema.json/properties/result_envelope/codec",
            "workflow-run.schema.json/payload_codec",
            "workflow-start.schema.json/payload_codec",
            "workflow-update.schema.json/properties/result_envelope/codec",
            "workflow-update.schema.json/properties/update_diagnostics/properties/result_envelope/codec",
        ]
    );
    for (path, owner) in found {
        let field = path.rsplit('/').next().unwrap();
        assert_eq!(
            owner["properties"][field],
            json!({"type": "string", "const": "avro"}),
            "{path}"
        );
        if field == "codec" {
            assert_eq!(owner["required"], json!(["codec", "blob"]), "{path}");
        } else {
            // Input without a codec is refused.
            assert_eq!(
                owner["dependentRequired"]["input"],
                json!(["payload_codec"]),
                "{path}"
            );
        }
    }
}

#[test]
fn the_executor_schema_and_its_examples_agree() {
    let manifest = read("schemas/config/manifest.json");
    let entry = &manifest["schemas"]["external-executor-config"];
    assert_eq!(
        entry["schema"],
        "schemas/config/external-executor.schema.json"
    );
    let schema = read("schemas/config/external-executor.schema.json");
    assert_eq!(
        schema["required"],
        json!(["schema", "version", "mappings", "carriers"])
    );
    let allowed = |path: &str| -> BTreeSet<String> {
        let values = schema.pointer(path).unwrap_or_else(|| panic!("{path}"));
        values
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect()
    };
    let carriers = allowed("/properties/carriers/additionalProperties/properties/type/enum");
    let auth = allowed("/properties/auth_refs/additionalProperties/properties/type/enum");
    let kinds = allowed("/$defs/mapping/properties/kind/enum");
    for (set, expected) in [
        (&carriers, ["process", "http", "invocable_http"].as_slice()),
        (&auth, &["signed_headers"]),
        (&kinds, &["activity", "workflow_start"]),
    ] {
        for name in expected {
            assert!(set.contains(*name), "{name}");
        }
    }
    let errors = allowed("/x-durable-workflow-validation/named_errors");
    for name in [
        "unknown_carrier",
        "unsupported_carrier_capability",
        "duplicate_mapping_name",
    ] {
        assert!(errors.contains(name), "{name}");
    }

    let listed: Vec<String> = entry["examples"]
        .as_array()
        .unwrap()
        .iter()
        .map(|path| path.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(listed.len(), names("examples/external-executor").len());
    for path in listed {
        let example = read(&path);
        assert_eq!(
            example["schema"], "durable-workflow.external-executor.config",
            "{path}"
        );
        assert_eq!(example["version"], 1, "{path}");
        for carrier in example["carriers"].as_object().unwrap().values() {
            assert!(
                carriers.contains(carrier["type"].as_str().unwrap()),
                "{path}"
            );
        }
        for reference in example["auth_refs"]
            .as_object()
            .into_iter()
            .flat_map(|refs| refs.values())
        {
            assert!(auth.contains(reference["type"].as_str().unwrap()), "{path}");
        }
        let mappings = example["mappings"].as_array().unwrap();
        assert!(!mappings.is_empty(), "{path}");
        let mut seen = BTreeSet::new();
        for mapping in mappings {
            assert!(
                seen.insert(mapping["name"].as_str().unwrap()),
                "{path}: duplicate mapping"
            );
            assert!(kinds.contains(mapping["kind"].as_str().unwrap()), "{path}");
            let carrier = mapping["carrier"].as_str().unwrap();
            assert!(
                example["carriers"].get(carrier).is_some(),
                "{path}: {carrier}"
            );
        }
    }
}

#[test]
fn external_task_fixtures_are_the_ones_the_compatibility_checks_use() {
    for (published, embedded) in [
        (
            "activity-task.v1.json",
            "external-task-input-activity-task.v1.json",
        ),
        (
            "workflow-task.v1.json",
            "external-task-input-workflow-task.v1.json",
        ),
    ] {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/compat/fixtures");
        assert_eq!(
            fs::read(
                root()
                    .join("tests/fixtures/external-task-input")
                    .join(published)
            )
            .unwrap(),
            fs::read(directory.join(embedded)).unwrap(),
            "{published}"
        );
    }
}

#[test]
fn failure_fixtures_use_the_published_classifications() {
    let fixture = read("tests/fixtures/external-task/failure-classification-fixture.json");
    assert_eq!(
        fixture["schema"],
        "durable-workflow.polyglot.external-task-failure-fixture"
    );
    assert_eq!(fixture["version"], 1);
    let schema = read("schemas/output/activity-task-result.schema.json");
    let published = &schema["properties"]["failure"]["properties"];
    let mut cases = BTreeMap::new();
    for case in fixture["cases"].as_array().unwrap() {
        let failure = &case["failure"];
        for field in ["kind", "timeout_type"] {
            let allowed = published[field]["enum"].as_array().unwrap();
            let value = failure.get(field).unwrap_or(&Value::Null);
            assert!(allowed.contains(value), "{}: {field}", case["name"]);
        }
        assert_ne!(
            failure["retryable"], failure["non_retryable"],
            "{}",
            case["name"]
        );
        cases.insert(case["name"].as_str().unwrap(), failure);
    }
    assert_eq!(cases["retryable_timeout"]["kind"], "timeout");
    assert_eq!(cases["retryable_timeout"]["timeout_type"], "start_to_close");
    assert_eq!(cases["malformed_handler_output"]["malformed_output"], true);
    assert_eq!(cases["permanent_validation_error"]["non_retryable"], true);
}
