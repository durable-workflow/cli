//! `activity:list` and `activity:describe`.

use crate::cli::Input;
use crate::client::Context;
use crate::commands::schedule::{status_cell, text, text_or, with_namespace, write_namespace_line};
use crate::error::CliError;
use crate::{formatter, output, php};
use durable_workflow::RawRequest;
use serde_json::Value;

pub fn activity_list(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let mut request = RawRequest::get(["activities"]);
    if let Some(status) = input.opt("status").flatten() {
        request = request.query("status", status);
    }
    let limit = input
        .opt("limit")
        .flatten()
        .map(php::string_to_int)
        .unwrap_or(0);
    request = request.query("page_size", limit.to_string());
    if let Some(token) = input.opt("next-page-token").flatten() {
        request = request.query("next_page_token", token);
    }
    let result = with_namespace(
        context.resource_request(request)?,
        &context.connection.namespace,
        Some("activities"),
    );
    if context.mode.machine_readable() {
        output::print_json_list(context.mode, &result, "activities");
        return Ok(0);
    }
    let namespace = text(result.get("namespace"));
    let activities = result
        .get("activities")
        .filter(|value| php::non_empty_array(value));
    let Some(activities) = activities else {
        formatter::writeln_out(&format!(
            "<comment>No activities found in namespace {namespace}.</comment>"
        ));
        return Ok(0);
    };
    formatter::writeln_out(&format!("Namespace: {namespace}"));
    let rows = php::values(activities)
        .into_iter()
        .map(|activity| {
            if !php::is_array(activity) {
                return vec!["-".to_string(); 8];
            }
            let field = |name: &str| text_or(php::get(activity, name), "-");
            let status = php::get(activity, "activity_status")
                .filter(|value| !value.is_null())
                .or_else(|| php::get(activity, "status"));
            vec![
                field("activity_id"),
                field("activity_type"),
                status_cell(status.unwrap_or(&Value::Null)),
                status_cell(php::get(activity, "current_attempt_status").unwrap_or(&Value::Null)),
                field("current_attempt_id"),
                field("task_queue"),
                field("started_at"),
                field("closed_at"),
            ]
        })
        .collect::<Vec<_>>();
    formatter::writeln_out(&output::render_table(
        &[
            "Activity ID",
            "Type",
            "Status",
            "Attempt",
            "Attempt ID",
            "Task Queue",
            "Started",
            "Closed",
        ],
        &rows,
    ));
    Ok(0)
}

pub fn activity_describe(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let activity_id = input.arg("activity-id").unwrap_or_default();
    let result = with_namespace(
        context.resource_request(RawRequest::get(["activities", activity_id]))?,
        &context.connection.namespace,
        None,
    );
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    let field = |name: &str| text_or(result.get(name), "-");
    let status = result
        .get("activity_status")
        .filter(|value| !value.is_null())
        .or_else(|| result.get("status"));
    formatter::writeln_out("<info>Activity Execution</info>");
    write_namespace_line(&result);
    for line in [
        format!(
            "  Activity ID: {}",
            match result.get("activity_id").filter(|value| !value.is_null()) {
                Some(value) => text(Some(value)),
                None => formatter::display_text(activity_id),
            }
        ),
        format!(
            "  Activity Execution ID: {}",
            field("activity_execution_id")
        ),
        format!("  Type: {}", field("activity_type")),
        format!("  Class: {}", field("activity_class")),
        format!("  Status: {}", status_cell(status.unwrap_or(&Value::Null))),
        format!("  Attempt Count: {}", field("attempt_count")),
        format!(
            "  Last Failure: {}",
            super::workflow_run::last_failure(&result).unwrap_or_else(|| "-".into())
        ),
        format!("  Current Attempt ID: {}", field("current_attempt_id")),
        format!(
            "  Current Attempt Status: {}",
            status_cell(result.get("current_attempt_status").unwrap_or(&Value::Null))
        ),
        format!("  Workflow Run ID: {}", field("workflow_run_id")),
        format!("  Task Queue: {}", field("task_queue")),
        format!("  Started: {}", field("started_at")),
        format!("  Closed: {}", field("closed_at")),
        format!("  Closed Reason: {}", field("closed_reason")),
    ] {
        formatter::writeln_out(&line);
    }
    let attempts = result
        .get("attempts")
        .filter(|value| php::non_empty_array(value));
    if let Some(attempts) = attempts {
        let rows = php::values(attempts)
            .into_iter()
            .map(|attempt| {
                if !php::is_array(attempt) {
                    return vec!["-".to_string(); 6];
                }
                let field = |name: &str| text_or(php::get(attempt, name), "-");
                let id = php::get(attempt, "activity_attempt_id")
                    .filter(|value| !value.is_null())
                    .or_else(|| php::get(attempt, "id"));
                vec![
                    text_or(id, "-"),
                    field("attempt_number"),
                    field("status"),
                    field("lease_owner"),
                    field("started_at"),
                    field("closed_at"),
                ]
            })
            .collect::<Vec<_>>();
        formatter::writeln_out("");
        formatter::writeln_out("Attempts:");
        formatter::writeln_out(&output::render_table(
            &[
                "Attempt ID",
                "Number",
                "Status",
                "Lease Owner",
                "Started",
                "Closed",
            ],
            &rows,
        ));
    }
    Ok(0)
}
