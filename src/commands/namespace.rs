//! Namespace visibility through the published SDK transport.

use crate::cli::Input;
use crate::client::Context;
use crate::commands::shared::{fill, status_cell, text_or};
use crate::error::CliError;
use crate::{fields, formatter, output};
use serde_json::{json, Value};

pub fn list(context: &Context, _input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let mut result = context.namespace_list()?;
    for item in result
        .get_mut("namespaces")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        *item = with_resource_context(item.take(), "");
    }
    if context.mode.machine_readable() {
        output::print_json_list(context.mode, &result, "namespaces");
        return Ok(0);
    }
    let items = fields::items(result.get("namespaces"));
    if items.is_empty() {
        formatter::writeln_out("<comment>No namespaces found.</comment>");
        return Ok(0);
    }
    let rows = items
        .iter()
        .map(|item| {
            ["name", "description", "retention_days", "status"]
                .into_iter()
                .map(|field| cell(item, field))
                .collect()
        })
        .collect::<Vec<Vec<String>>>();
    formatter::writeln_out(&output::render_table(
        &["Namespace", "Description", "Retention (days)", "Status"],
        &rows,
    ));
    Ok(0)
}

pub fn describe(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let name = input.arg("name").unwrap_or_default();
    let result = with_resource_context(context.namespace_describe(name)?, name);
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    formatter::writeln_out(&format!(
        "<info>Namespace: {}</info>",
        cell(&result, "namespace")
    ));
    for (label, key, suffix) in [
        ("Description", "description", ""),
        ("Retention", "retention_days", " days"),
        ("Status", "status", ""),
        ("Created", "created_at", ""),
        ("Updated", "updated_at", ""),
    ] {
        formatter::writeln_out(&format!("  {label}: {}{suffix}", cell(&result, key)));
    }
    Ok(0)
}

pub fn create(context: &Context, input: &Input) -> Result<i32, CliError> {
    let retention = input.number("retention", 1..=365)?;
    context.preflight()?;
    let name = input.arg("name").unwrap_or_default();
    let body = json!({
        "name": name,
        "description": input.opt("description").flatten(),
        "retention_days": retention,
    });
    resource_result(context, input, context.namespace_create(body)?, "created")
}

pub fn update(context: &Context, input: &Input) -> Result<i32, CliError> {
    let retention = input.number("retention", 1..=365)?;
    context.preflight()?;
    let name = input.arg("name").unwrap_or_default();
    let mut fields = serde_json::Map::new();
    if let Some(description) = input.opt("description").flatten() {
        fields.insert("description".into(), json!(description));
    }
    if let Some(retention) = retention {
        fields.insert("retention_days".into(), json!(retention));
    }
    resource_result(
        context,
        input,
        context.namespace_update(name, Value::Object(fields))?,
        "updated",
    )
}

pub fn delete(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let name = input.arg("name").unwrap_or_default();
    resource_result(context, input, context.namespace_delete(name)?, "deleted")
}

fn resource_result(
    context: &Context,
    input: &Input,
    result: Value,
    action: &str,
) -> Result<i32, CliError> {
    let name = input.arg("name").unwrap_or_default();
    let result = with_resource_context(result, name);
    if context.mode.machine_readable() {
        output::print_json(&result);
    } else {
        formatter::writeln_out(&format!(
            "<info>Namespace {action}: {}</info>",
            cell(&result, "namespace")
        ));
    }
    Ok(0)
}

/// Names the namespace in both of its fields.
pub(crate) fn with_resource_context(mut value: Value, fallback: &str) -> Value {
    let name = fields::scalar(value.get("name")).unwrap_or_else(|| fallback.to_owned());
    fill(&mut value, "name", &name);
    fill(&mut value, "namespace", &name);
    value
}

fn cell(item: &Value, field: &str) -> String {
    let value = item.get(field);
    if field == "status" {
        status_cell(value)
    } else {
        text_or(value, "-")
    }
}
