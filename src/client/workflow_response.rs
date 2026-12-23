//! What the CLI checks in a workflow response, and the fields it adds.

use crate::{compat, fields};
use serde_json::{Map, Value};

/// Checks the control-plane version and lifts the fields of the
/// `control_plane` object into the response.
pub fn normalize(mut body: Value, version: Option<&str>, path: &str) -> Result<Value, String> {
    let expected = compat::CONTROL_PLANE_VERSION;
    check_version(version, path)?;
    let contract = body
        .get("control_plane")
        .and_then(Value::as_object)
        .cloned();
    let (Some(contract), Some(body_fields)) = (contract, body.as_object_mut()) else {
        return Err(format!(
            "Server error: the response for [{path}] has no control_plane object."
        ));
    };
    for (name, field) in [
        ("control_plane_schema", "schema"),
        ("control_plane_schema_version", "version"),
        ("control_plane_operation", "operation"),
    ] {
        fill(body_fields, name, contract.get(field));
    }
    for (name, value) in &contract {
        if !matches!(name.as_str(), "schema" | "version" | "contract") {
            fill(body_fields, name, Some(value));
        }
    }
    if let Some(field) = contract.get("operation_name_field").and_then(Value::as_str) {
        fill(body_fields, field, contract.get("operation_name"));
    }
    fill(
        body_fields,
        "control_plane_version",
        Some(&Value::from(expected)),
    );
    Ok(body)
}

fn check_version(version: Option<&str>, path: &str) -> Result<(), String> {
    let expected = compat::CONTROL_PLANE_VERSION;
    if version == Some(expected) {
        return Ok(());
    }
    Err(format!(
        "Server error: the response for [{path}] has control-plane version [{}], not [{expected}].",
        version.unwrap_or("missing")
    ))
}

/// Checks that an accepted cancellation request belongs to the workflow and
/// run it was sent for, and adds the `outcome` that every command prints.
pub fn cancellation(
    mut body: Value,
    version: Option<&str>,
    workflow_id: &str,
    run_id: Option<&str>,
) -> Result<Value, String> {
    let path = format!("/workflows/{workflow_id}/request-cancellation");
    check_version(version, &path)?;
    if body["accepted"] != true
        || body["workflow_id"] != workflow_id
        || run_id.is_some_and(|run_id| body["run_id"] != run_id)
        || !body["cancellation_request"]["cleanup_deadline_at"].is_string()
    {
        return Err(format!(
            "Server error: the response for [{path}] isn't an accepted cancellation of that workflow."
        ));
    }
    body["outcome"] = Value::from("cancellation_requested");
    Ok(body)
}

fn fill(body: &mut Map<String, Value>, name: &str, value: Option<&Value>) {
    if let Some(value) = value {
        let field = body.entry(name).or_insert(Value::Null);
        if field.is_null() {
            *field = value.clone();
        }
    }
}

/// Checks that a run list belongs to the workflow it was asked for.
pub fn bind_runs(body: Value, workflow_id: &str) -> Result<Value, String> {
    let same = |value: &Value| value["workflow_id"] == workflow_id;
    let other_run = fields::items(body.get("runs"))
        .iter()
        .any(|run| run.get("workflow_id").is_some() && !same(run));
    if !body["runs"].is_array() || !same(&body) || other_run {
        return Err(format!(
            "Server error: the response for [/workflows/{workflow_id}/runs] isn't the run list of that workflow."
        ));
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn control_plane_fields_are_lifted_into_the_response() {
        let answer = json!({
            "workflow_id": "w",
            "run_id": null,
            "control_plane": {
                "schema": "s", "version": 1, "operation": "signal", "contract": {},
                "workflow_id": "other", "run_id": "r",
                "operation_name_field": "signal_name", "operation_name": "go",
            },
        });
        let body = normalize(answer, Some("2"), "/x").unwrap();
        assert_eq!(body["workflow_id"], "w");
        assert_eq!(body["run_id"], "r");
        assert_eq!(body["signal_name"], "go");
        assert_eq!(body["control_plane_operation"], "signal");
        assert_eq!(body["control_plane_version"], "2");
        assert!(body.get("contract").is_none());
    }

    #[test]
    fn a_response_of_another_protocol_is_refused() {
        assert!(normalize(json!({"control_plane": {}}), Some("3"), "/x").is_err());
        assert!(normalize(json!({"control_plane": {}}), None, "/x").is_err());
        assert!(normalize(json!({}), Some("2"), "/x").is_err());
    }

    #[test]
    fn runs_of_another_workflow_are_refused() {
        assert!(bind_runs(json!({"workflow_id": "w", "runs": [{"run_id": "1"}]}), "w").is_ok());
        assert!(bind_runs(json!({"workflow_id": "v", "runs": []}), "w").is_err());
        assert!(bind_runs(json!({"workflow_id": "w"}), "w").is_err());
        assert!(bind_runs(
            json!({"workflow_id": "w", "runs": [{"workflow_id": "v"}]}),
            "w"
        )
        .is_err());
    }
}
