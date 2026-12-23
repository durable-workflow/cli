//! Read-only workflow visibility through the published SDK transport.

use crate::cli::Input;
use crate::client::Context;
use crate::commands::shared::{status_cell, text, text_or, with_namespace};
use crate::error::CliError;
use crate::{compat, fields, formatter, output};
use serde_json::Value;

pub fn list(context: &Context, input: &Input) -> Result<i32, CliError> {
    let info = context.preflight()?;
    if let Some(status) = input.opt("status").flatten() {
        compat::check_value(&info, "list", "status", "--status", status)?;
    }
    let mut query = Vec::new();
    for (option, name) in [
        ("type", "workflow_type"),
        ("status", "status"),
        ("query", "query"),
    ] {
        if let Some(value) = input.opt(option).flatten() {
            query.push((name.to_string(), value.to_string()));
        }
    }
    if let Some(limit) = input.number("limit", 1..=i64::MAX)? {
        query.push(("page_size".into(), limit.to_string()));
    }
    let result = with_namespace(
        context.workflow_list(&query)?,
        &context.connection.namespace,
        Some("workflows"),
    );
    if context.mode.machine_readable() {
        output::print_json_list(context.mode, &result, "workflows");
        return Ok(0);
    }
    let namespace = text(result.get("namespace"));
    let workflows = fields::items(result.get("workflows"));
    if workflows.is_empty() {
        formatter::writeln_out(&format!(
            "<comment>No workflows found in namespace {namespace}.</comment>"
        ));
        return Ok(0);
    }
    formatter::writeln_out(&format!("Namespace: {namespace}"));
    let rows = workflows
        .iter()
        .map(|workflow| {
            [
                "workflow_id",
                "workflow_type",
                "business_key",
                "status",
                "started_at",
                "closed_at",
            ]
            .into_iter()
            .map(|name| cell(workflow, name))
            .collect()
        })
        .collect::<Vec<Vec<String>>>();
    formatter::writeln_out(&output::render_table(
        &[
            "Workflow ID",
            "Type",
            "Business Key",
            "Status",
            "Started",
            "Closed",
        ],
        &rows,
    ));
    Ok(0)
}

pub fn list_runs(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let workflow_id = input.arg("workflow-id").unwrap_or_default();
    let result = with_namespace(
        context.workflow_runs(workflow_id)?,
        &context.connection.namespace,
        Some("runs"),
    );
    if context.mode.machine_readable() {
        output::print_json_list(context.mode, &result, "runs");
        return Ok(0);
    }
    let namespace = text(result.get("namespace"));
    let runs = fields::items(result.get("runs"));
    if runs.is_empty() {
        formatter::writeln_out("<comment>No runs found.</comment>");
        formatter::writeln_out(&format!("Namespace: {namespace}"));
        return Ok(0);
    }
    formatter::writeln_out(&format!(
        "<info>Workflow: {}</info>",
        formatter::display_text(workflow_id),
    ));
    formatter::writeln_out(&format!("Namespace: {namespace}"));
    formatter::writeln_out(&format!(
        "Run Count: {}",
        text_or(result.get("run_count"), &runs.len().to_string())
    ));
    formatter::writeln_out("");
    let rows = runs
        .iter()
        .map(|run| {
            [
                "run_id",
                "run_number",
                "workflow_type",
                "status",
                "task_queue",
                "started_at",
                "closed_at",
            ]
            .into_iter()
            .map(|name| cell(run, name))
            .collect()
        })
        .collect::<Vec<Vec<String>>>();
    formatter::writeln_out(&output::render_table(
        &[
            "Run ID",
            "#",
            "Type",
            "Status",
            "Task Queue",
            "Started",
            "Closed",
        ],
        &rows,
    ));
    Ok(0)
}

fn cell(item: &Value, name: &str) -> String {
    let value = item.get(name);
    if name == "status" {
        status_cell(value)
    } else {
        text_or(value, "-")
    }
}
