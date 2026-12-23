//! `search-attribute:*`, `storage:test` and `namespace:set-storage-driver`
//! through the published SDK transport. Each mutation is one request; a
//! redirect is refused and a lost response is never submitted again.

use crate::cli::Input;
use crate::client::Context;
use crate::commands::namespace::with_resource_context;
use crate::commands::shared::{text, text_or, with_namespace, write_namespace_line, yes_no};
use crate::error::CliError;
use crate::{fields, formatter, output};
use durable_workflow::RawRequest;
use serde_json::{json, Map, Value};

/// The external payload storage drivers the Server stores with. Native
/// refuses every other driver (`development_external_storage_driver_unqualified`),
/// so dw refuses `s3`, `gcs` and `azure`, which 2.x accepted, before any
/// request (cli#218). `CompletionValues::EXTERNAL_STORAGE_DRIVERS`.
const STORAGE_DRIVERS: [&str; 1] = ["local"];

/// The 2.x object-storage options. The `local` driver keeps only
/// `config.uri`, so a value for any of these is refused before any request
/// (cli#218). A blank value is still left out, as in 2.x.
const OBJECT_STORAGE_OPTIONS: [&str; 6] = [
    "disk",
    "bucket",
    "prefix",
    "region",
    "endpoint",
    "auth-profile",
];

pub fn list(context: &Context, _input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let result = with_namespace(
        context.resource_request(RawRequest::get(["search-attributes"]))?,
        &context.connection.namespace,
        None,
    );
    if context.mode.machine_readable() {
        // The attribute maps are name => type, so JSONL has no item list.
        output::print_json(&result);
        return Ok(0);
    }
    let mut rows = Vec::new();
    for (key, source) in [
        ("system_attributes", "system"),
        ("custom_attributes", "custom"),
    ] {
        for (name, kind) in result[key].as_object().into_iter().flatten() {
            rows.push(vec![
                formatter::display_text(name),
                text(Some(kind)),
                source.to_string(),
            ]);
        }
    }
    let namespace = text(result.get("namespace"));
    if rows.is_empty() {
        formatter::writeln_out(&format!(
            "<comment>No search attributes found in namespace {namespace}.</comment>"
        ));
        return Ok(0);
    }
    formatter::writeln_out(&format!("Namespace: {namespace}"));
    formatter::writeln_out(&output::render_table(&["Name", "Type", "Source"], &rows));
    Ok(0)
}

pub fn create(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let body = json!({
        "name": input.arg("name").unwrap_or_default(),
        "type": input.arg("type").unwrap_or_default(),
    });
    let result = with_namespace(
        context.resource_request(RawRequest::post(["search-attributes"]).json(body))?,
        &context.connection.namespace,
        None,
    );
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    formatter::writeln_out(&format!(
        "<info>Search attribute created: {} ({})</info>",
        text(fields::get(&result, "name")),
        text(fields::get(&result, "type")),
    ));
    write_namespace_line(&result);
    Ok(0)
}

pub fn delete(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let name = input.arg("name").unwrap_or_default();
    let result = with_namespace(
        context.resource_request(RawRequest::delete(["search-attributes", name]))?,
        &context.connection.namespace,
        None,
    );
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    formatter::writeln_out(&format!(
        "<info>Search attribute deleted: {}</info>",
        formatter::display_text(name)
    ));
    write_namespace_line(&result);
    Ok(0)
}

pub fn storage_test(context: &Context, input: &Input) -> Result<i32, CliError> {
    let mut body = Map::new();
    for (option, field) in [
        ("small-bytes", "small_payload_bytes"),
        ("large-bytes", "large_payload_bytes"),
    ] {
        if let Some(bytes) = input.number(option, 1..=i64::MAX)? {
            body.insert(field.into(), json!(bytes));
        }
    }
    let driver = string_option(input, "driver");
    if let Some(driver) = &driver {
        if !STORAGE_DRIVERS.contains(&driver.as_str()) {
            return Err(driver_error());
        }
        body.insert("driver".into(), json!(driver));
    }
    context.preflight()?;
    let result = context
        .resource_request(RawRequest::post(["storage", "test"]).json(Value::Object(body)))?;
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    formatter::writeln_out(&format!(
        "<info>External storage round trip: {}</info>",
        text_or(fields::get(&result, "status"), "unknown")
    ));
    formatter::writeln_out(&format!(
        "  Driver: {}",
        text_or(
            result.get("driver"),
            driver.as_deref().unwrap_or("configured")
        )
    ));
    for (key, label) in [
        ("small_payload", "Small payload"),
        ("large_payload", "Large payload"),
    ] {
        let field = |name: &str| fields::get(&result[key], name);
        let mut details = vec![format!(
            "status={}",
            fields::text_or(field("status"), "unknown")
        )];
        for (name, prefix) in [
            ("bytes", "bytes="),
            ("sha256", "sha256="),
            ("reference_uri", "reference="),
        ] {
            if let Some(value) = field(name).filter(|value| !value.is_null()) {
                details.push(format!("{prefix}{}", fields::text(Some(value))));
            }
        }
        formatter::writeln_out(&format!(
            "  {label}: {}",
            formatter::display_text(&details.join(" "))
        ));
    }
    Ok(0)
}

pub fn set_storage_driver(context: &Context, input: &Input) -> Result<i32, CliError> {
    let name = input.arg("name").unwrap_or_default();
    let driver = input.arg("driver").unwrap_or_default().trim().to_string();
    if !STORAGE_DRIVERS.contains(&driver.as_str()) {
        return Err(driver_error());
    }
    let refused: Vec<String> = OBJECT_STORAGE_OPTIONS
        .iter()
        .filter(|option| string_option(input, option).is_some())
        .map(|option| format!("--{option}"))
        .collect();
    if !refused.is_empty() {
        return Err(object_storage_option_error(&refused));
    }
    let enabled = !input.flag("disable");
    let mut body = Map::new();
    body.insert("driver".into(), json!(driver));
    body.insert("enabled".into(), json!(enabled));
    if let Some(threshold) = input.number("threshold-bytes", 1..=i64::MAX)? {
        body.insert("threshold_bytes".into(), json!(threshold));
    }
    let mut config = Map::new();
    if let Some(uri) = string_option(input, "uri") {
        config.insert("uri".into(), json!(uri));
    }
    if !config.is_empty() {
        body.insert("config".into(), Value::Object(config.clone()));
    }
    context.preflight()?;
    let result = with_resource_context(
        context.resource_request(
            RawRequest::put(["namespaces", name, "external-storage"]).json(Value::Object(body)),
        )?,
        name,
    );
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    let policy = fields::get(&result, "external_payload_storage").unwrap_or(&result);
    for line in [
        format!(
            "<info>External storage updated for namespace: {}</info>",
            text_or(result.get("name"), name)
        ),
        format!("  Driver: {}", text_or(policy.get("driver"), &driver)),
        format!("  Enabled: {}", yes_no(policy.get("enabled"))),
    ] {
        formatter::writeln_out(&line);
    }
    if let Some(threshold) = fields::get(policy, "threshold_bytes") {
        formatter::writeln_out(&format!("  Threshold: {} bytes", text(Some(threshold))));
    }
    let keys: Vec<&str> = policy["config"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, _)| key.as_str())
        .collect();
    if !keys.is_empty() {
        formatter::writeln_out(&format!(
            "  Config keys: {}",
            formatter::display_text(&keys.join(", "))
        ));
    }
    Ok(0)
}

fn driver_error() -> CliError {
    CliError::Failure(format!(
        "driver must be one of: {}.",
        STORAGE_DRIVERS.join(", ")
    ))
}

/// `--bucket is not supported: ...` for the object-storage options given.
fn object_storage_option_error(options: &[String]) -> CliError {
    let (named, verb) = match options {
        [only] => (only.clone(), "is"),
        [rest @ .., last] => (format!("{} and {last}", rest.join(", ")), "are"),
        [] => unreachable!("only called with a refused option"),
    };
    CliError::Failure(format!(
        "{named} {verb} not supported: the local driver takes only --uri."
    ))
}

/// The trimmed value of an option, or nothing when blank.
fn string_option(input: &Input, name: &str) -> Option<String> {
    input
        .opt(name)
        .flatten()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_storage_option_errors_name_every_refused_option() {
        let message = |options: &[&str]| {
            let options: Vec<String> = options.iter().map(|option| option.to_string()).collect();
            object_storage_option_error(&options).message().to_string()
        };
        assert_eq!(
            message(&["--bucket"]),
            "--bucket is not supported: the local driver takes only --uri."
        );
        assert_eq!(
            message(&["--disk", "--bucket", "--auth-profile"]),
            "--disk, --bucket and --auth-profile are not supported: the local driver takes only --uri."
        );
        assert_eq!(driver_error().message(), "driver must be one of: local.");
    }
}
