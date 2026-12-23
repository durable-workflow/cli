//! Commands that send a workflow a message: `workflow:query`,
//! `workflow:start`, `workflow:signal` and `workflow:update`.
//!
//! Each command makes exactly one request and never resends it. When the
//! response is lost the outcome is unknown: signals and updates report the
//! command key they sent so the operator can inspect before retrying.

use crate::cli::Input;
use crate::client::Context;
use crate::commands::shared::{
    fill, status_cell, text, text_or, with_namespace, write_namespace_line,
};
use crate::commands::workflow_run::{failure_line, is_terminal};
use crate::error::{human_output_text, CliError};
use crate::payload;
use crate::{compat, fields, formatter, output};
use serde_json::{json, Map, Value};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The longest caller command key, in Unicode code points.
const REQUEST_ID_MAX_CHARACTERS: usize = 255;

/// The key this invocation chose, for its errors.
static REQUEST_ID: Mutex<Option<String>> = Mutex::new(None);

/// The command key this invocation sent or was about to send, once chosen.
pub fn command_request_id() -> Option<String> {
    REQUEST_ID.lock().ok().and_then(|id| id.clone())
}

/// The caller's `--request-id`, validated, or one
/// key generated for this invocation (`cli-<kind>-<32 hex digits>`).
fn choose_request_id(input: &Input, kind: &str) -> Result<String, CliError> {
    let id = if input.provided("request-id") {
        let explicit = optional_string(input, "request-id").ok_or_else(|| {
            CliError::Invalid("--request-id must not be empty or whitespace-only.".into())
        })?;
        let characters = explicit.chars().count();
        if characters > REQUEST_ID_MAX_CHARACTERS {
            return Err(CliError::Invalid(format!(
                "--request-id must be 1 to {REQUEST_ID_MAX_CHARACTERS} Unicode characters; got {characters} characters."
            )));
        }
        explicit.to_string()
    } else {
        let mut bytes = [0u8; 16];
        getrandom::getrandom(&mut bytes).map_err(|error| {
            CliError::Failure(format!("Unable to generate a request ID: {error}"))
        })?;
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("cli-{kind}-{hex}")
    };
    if let Ok(mut current) = REQUEST_ID.lock() {
        *current = Some(id.clone());
    }
    Ok(id)
}

/// The chosen key, else the caller's `--request-id`.
pub fn error_request_id(input: &Input) -> Option<String> {
    command_request_id().or_else(|| optional_string(input, "request-id").map(str::to_owned))
}

fn field(result: &Value, key: &str) -> String {
    text(result.get(key))
}

fn optional_line(result: &Value, label: &str, key: &str) {
    if result.get(key).is_some_and(|value| !value.is_null()) {
        formatter::writeln_out(&format!("  {label}: {}", field(result, key)));
    }
}

fn receipt_lines(result: &Value) {
    if let Some(id) = fields::scalar(result.get("request_id")) {
        formatter::writeln_out(&format!("  Request ID: {}", human_output_text(&id)));
    }
    if let Some(Value::Bool(retained)) = result.get("retained") {
        formatter::writeln_out(&format!(
            "  Retained: {}",
            if *retained {
                "yes (original receipt returned for this request id)"
            } else {
                "no"
            }
        ));
    }
    if let Some(Value::Bool(verified)) = result.get("intent_verified") {
        formatter::writeln_out(&format!(
            "  Intent Verified: {}",
            if *verified { "yes" } else { "no" }
        ));
    }
}

/// A trimmed non-empty string option.
fn optional_string<'a>(input: &'a Input, name: &str) -> Option<&'a str> {
    input
        .opt(name)
        .flatten()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// The path a workflow message targets, as segments and as text.
pub(crate) fn message_path<'a>(
    workflow_id: &'a str,
    run_id: Option<&'a str>,
    kind: &'a str,
    name: &'a str,
) -> (Vec<&'a str>, String) {
    match run_id {
        Some(run_id) => (
            vec!["workflows", workflow_id, "runs", run_id, kind, name],
            format!("/workflows/{workflow_id}/runs/{run_id}/{kind}/{name}"),
        ),
        None => (
            vec!["workflows", workflow_id, kind, name],
            format!("/workflows/{workflow_id}/{kind}/{name}"),
        ),
    }
}

/// How long a query may take.
const QUERY_TIMEOUT: Duration = Duration::from_secs(35);

pub fn query(context: &Context, input: &Input) -> Result<i32, CliError> {
    let workflow_id = input.arg("workflow-id").unwrap_or_default();
    let query_name = input.arg("query-name").unwrap_or_default();
    let arguments = payload::parse_arguments(input)?;
    let mut body = Map::new();
    if let Some(arguments) = &arguments {
        body.insert("input".into(), arguments.clone());
    }
    context.preflight()?;
    let (segments, path) = message_path(
        workflow_id,
        input.opt("run-id").flatten(),
        "query",
        query_name,
    );
    let body = Value::Object(body);
    let result = with_namespace(
        context.workflow_post(&segments, body, &path, Some(QUERY_TIMEOUT))?,
        &context.connection.namespace,
        None,
    );
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    formatter::writeln_out("<info>Query result</info>");
    write_namespace_line(&result);
    optional_line(&result, "Query", "query_name");
    if let Some(label) = result
        .get("result_envelope")
        .and_then(payload::operator_payload_label)
    {
        formatter::writeln_out(label);
    } else {
        // Pretty JSON keeps its line breaks; only console markup is escaped.
        formatter::writeln_out(&formatter::escape(&output::encode_pretty(
            result.get("result").unwrap_or(&Value::Null),
        )));
    }
    Ok(0)
}

pub fn signal(context: &Context, input: &Input) -> Result<i32, CliError> {
    let workflow_id = input.arg("workflow-id").unwrap_or_default();
    let signal_name = input.arg("signal-name").unwrap_or_default();
    let request_id = choose_request_id(input, "signal")?;
    let mut body = Map::new();
    body.insert("request_id".into(), json!(request_id));
    let arguments = payload::parse_arguments(input)?;
    if let Some(arguments) = &arguments {
        body.insert("input".into(), arguments.clone());
    }
    let (segments, path) = message_path(
        workflow_id,
        input.opt("run-id").flatten(),
        "signal",
        signal_name,
    );
    context.preflight()?;
    let body = Value::Object(body);
    let mut result = with_namespace(
        context.workflow_post(&segments, body, &path, None)?,
        &context.connection.namespace,
        None,
    );
    fill(&mut result, "request_id", &request_id);
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    formatter::writeln_out("<info>Signal sent</info>");
    formatter::writeln_out(&format!("  Workflow ID: {}", field(&result, "workflow_id")));
    write_namespace_line(&result);
    formatter::writeln_out(&format!("  Signal: {}", field(&result, "signal_name")));
    formatter::writeln_out(&format!("  Outcome: {}", field(&result, "outcome")));
    optional_line(&result, "Command Status", "command_status");
    optional_line(&result, "Command ID", "command_id");
    receipt_lines(&result);
    Ok(0)
}

pub fn update(context: &Context, input: &Input) -> Result<i32, CliError> {
    let workflow_id = input.arg("workflow-id").unwrap_or_default();
    let update_name = input.arg("update-name").unwrap_or_default();
    let run_id = input.opt("run-id").flatten();
    let info = context.preflight()?;
    let wait_for = optional_string(input, "wait").unwrap_or("accepted");
    compat::check_value(&info, "update", "wait_for", "--wait", wait_for)?;
    let mut request = Map::new();
    request.insert("wait_for".into(), json!(wait_for));
    request.insert(
        "request_id".into(),
        json!(choose_request_id(input, "update")?),
    );
    let arguments = payload::parse_arguments(input)?;
    if let Some(arguments) = &arguments {
        request.insert("input".into(), arguments.clone());
    }
    let (segments, path) = message_path(workflow_id, run_id, "update", update_name);
    let body = Value::Object(request.clone());
    let result = with_namespace(
        context.workflow_post(&segments, body, &path, None)?,
        &context.connection.namespace,
        None,
    );
    let result = Value::Object(with_update_diagnostics(
        into_map(result),
        workflow_id,
        update_name,
        run_id.filter(|run_id| !run_id.is_empty()),
        &request,
        None,
    ));
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    formatter::writeln_out("<info>Update sent</info>");
    formatter::writeln_out(&format!("  Workflow ID: {}", field(&result, "workflow_id")));
    write_namespace_line(&result);
    formatter::writeln_out(&format!("  Update: {}", field(&result, "update_name")));
    formatter::writeln_out(&format!("  Update ID: {}", field(&result, "update_id")));
    formatter::writeln_out(&format!("  Outcome: {}", field(&result, "outcome")));
    optional_line(&result, "Command Status", "command_status");
    optional_line(&result, "Update Status", "update_status");
    optional_line(&result, "Wait For", "wait_for");
    receipt_lines(&result);
    if let Some(label) = result
        .get("result_envelope")
        .and_then(payload::operator_payload_label)
    {
        formatter::writeln_out(&format!("  Result: {label}"));
    }
    if result.get("update_status").and_then(Value::as_str) == Some("accepted")
        && result["update_id"].is_string()
    {
        let timed_out = result.get("wait_timed_out") == Some(&Value::Bool(true));
        formatter::writeln_out("");
        formatter::writeln_out(&format!(
            "The update is accepted but not finished{}. Read its outcome later without sending it again:",
            if timed_out {
                " (the completion wait ran out)"
            } else {
                ""
            }
        ));
        formatter::writeln_out(&format!(
            "  <info>dw workflow:update-outcome {} {} --wait=completed</info>",
            formatter::display_text(workflow_id),
            field(&result, "update_id")
        ));
    }
    Ok(0)
}

/// Added to `--wait-timeout` so the Server answers before the request
/// times out; the SDK default stays the floor.
const UPDATE_READ_TIMEOUT_GRACE: u64 = 10;
const UPDATE_READ_TIMEOUT_FLOOR: u64 = 60;

/// `workflow:update-outcome`: one read of an update's receipt by its id. It
/// admits nothing, and nothing here ever submits the update.
pub fn update_outcome(context: &Context, input: &Input) -> Result<i32, CliError> {
    let workflow_id = input.arg("workflow-id").unwrap_or_default();
    let update_id = input.arg("update-id").unwrap_or_default();
    let info = context.preflight()?;
    let wait_for = optional_string(input, "wait").unwrap_or("accepted");
    compat::check_value(&info, "update", "wait_for", "--wait", wait_for)?;
    if !matches!(wait_for, "accepted" | "completed") {
        return Err(CliError::Invalid(format!(
            "--wait must be accepted or completed; got [{wait_for}]."
        )));
    }
    let wait_timeout = input.number("wait-timeout", 1..=i64::MAX)?;
    if wait_timeout.is_some() && wait_for != "completed" {
        return Err(CliError::Invalid(
            "--wait-timeout applies only with --wait=completed.".into(),
        ));
    }
    let mut query = vec![("wait_for".to_string(), wait_for.to_string())];
    if let Some(seconds) = wait_timeout {
        query.push(("wait_timeout_seconds".into(), seconds.to_string()));
    }
    let timeout = wait_timeout.map(|seconds| {
        Duration::from_secs(
            seconds
                .unsigned_abs()
                .saturating_add(UPDATE_READ_TIMEOUT_GRACE)
                .max(UPDATE_READ_TIMEOUT_FLOOR),
        )
    });
    let path = format!("/workflows/{workflow_id}/updates/{update_id}");
    let namespace = &context.connection.namespace;
    let result = context
        .workflow_get_with_timeout(
            &["workflows", workflow_id, "updates", update_id],
            &query,
            &path,
            timeout,
        )
        .map_err(|error| update_outcome_error(error, workflow_id, update_id, namespace))?;
    // Bind the receipt to the update asked for before printing any of it.
    let reported = |key: &str| result.get(key).and_then(Value::as_str);
    if reported("update_id") != Some(update_id)
        || reported("workflow_id").is_some_and(|reported| reported != workflow_id)
    {
        return Err(CliError::Failure(format!(
            "Server error: update read response for [{path}] does not match the requested update."
        )));
    }
    let result = with_namespace(result, namespace, None);
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    let status = fields::scalar(result.get("update_status"));
    formatter::writeln_out(&match status.as_deref() {
        Some("completed") => "<info>Update completed</info>".to_string(),
        Some("accepted") => "<comment>Update accepted, not finished yet</comment>".to_string(),
        Some(other) => format!("Update {}", formatter::display_text(other)),
        None => "Update receipt".to_string(),
    });
    formatter::writeln_out(&format!("  Workflow ID: {}", field(&result, "workflow_id")));
    write_namespace_line(&result);
    optional_line(&result, "Update", "update_name");
    formatter::writeln_out(&format!("  Update ID: {}", field(&result, "update_id")));
    optional_line(&result, "Run ID", "run_id");
    optional_line(&result, "Update Status", "update_status");
    optional_line(&result, "Command ID", "command_id");
    optional_line(&result, "Accepted At", "accepted_at");
    optional_line(&result, "Applied At", "applied_at");
    optional_line(&result, "Closed At", "closed_at");
    match status.as_deref() {
        Some("completed") => {
            let envelope = result.get("result_envelope").unwrap_or(&Value::Null);
            if let Some(label) = payload::operator_payload_label(envelope) {
                formatter::writeln_out(&format!("  Result: {label}"));
            } else {
                formatter::writeln_out("  Result Envelope:");
                for line in output::encode_pretty(envelope).lines() {
                    formatter::writeln_out(&format!("    {}", formatter::escape(line)));
                }
            }
        }
        Some("accepted") => {
            formatter::writeln_out("");
            if result.get("wait_timed_out") == Some(&Value::Bool(true)) {
                let waited = fields::scalar(result.get("wait_timeout_seconds"))
                    .map(|seconds| format!(" after {} seconds", formatter::display_text(&seconds)))
                    .unwrap_or_default();
                formatter::writeln_out(&format!(
                    "The completion wait ended{waited} before the update finished."
                ));
            }
            formatter::writeln_out(
                "The update is still pending: it has no result yet, which is not a null result.",
            );
            formatter::writeln_out(&format!(
                "To wait for its outcome: <info>dw workflow:update-outcome {} {} --wait=completed</info>",
                formatter::display_text(workflow_id),
                field(&result, "update_id")
            ));
        }
        _ => {}
    }
    Ok(0)
}

/// The Server's answer for an update that did not complete, said plainly.
/// The status, exit code and body stay the Server's, so the JSON error
/// envelope keeps every receipt field.
fn update_outcome_error(
    error: CliError,
    workflow_id: &str,
    update_id: &str,
    namespace: &str,
) -> CliError {
    let CliError::Http {
        status,
        message,
        body,
    } = error
    else {
        return error;
    };
    let text = |key: &str| body.as_ref().and_then(|body| fields::scalar(body.get(key)));
    let update_status = text("update_status");
    let message = if status == 404 && text("reason").as_deref() == Some("update_not_found") {
        format!(
            "Update [{update_id}] is not retained for workflow [{workflow_id}] in namespace [{namespace}]. This does not prove the update was never admitted: a retained update is pruned with its run. Check the workflow ID, update ID and namespace."
        )
    } else if update_status.as_deref() == Some("failed") {
        format!(
            "Update [{update_id}] failed: {}",
            text("failure_message").unwrap_or_else(|| "the Server sent no failure message.".into())
        )
    } else if update_status.as_deref() == Some("rejected")
        || text("command_status").as_deref() == Some("rejected")
    {
        format!(
            "Update [{update_id}] was rejected: {}",
            text("rejection_reason")
                .or_else(|| text("reason"))
                .or_else(|| text("message"))
                .unwrap_or_else(|| "the Server sent no reason.".into())
        )
    } else {
        message
    };
    CliError::Http {
        status,
        message,
        body,
    }
}

fn into_map(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// What a failed `workflow:update` was sending, read from the command line.
#[derive(Debug)]
pub struct UpdateErrorRequest {
    workflow_id: Option<String>,
    update_name: Option<String>,
    run_id: Option<String>,
    wait_for: Option<String>,
    request_id: Option<String>,
    input: Option<Value>,
}

impl UpdateErrorRequest {
    pub fn from_input(input: &Input) -> Self {
        let argument = |name: &str| {
            input
                .arg(name)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let option = |name: &str| optional_string(input, name).map(str::to_owned);
        // --input-file isn't read again, so stdin stays untouched.
        let input_value = if option("input-file").is_some() {
            None
        } else {
            payload::parse_arguments(input).ok().flatten()
        };
        UpdateErrorRequest {
            workflow_id: argument("workflow-id"),
            update_name: argument("update-name"),
            run_id: option("run-id"),
            wait_for: option("wait"),
            request_id: error_request_id(input),
            input: input_value,
        }
    }
}

/// The error envelope with the
/// update request and its diagnostics.
pub fn update_error_diagnostics(
    envelope: Map<String, Value>,
    error: &CliError,
    request: &UpdateErrorRequest,
) -> Map<String, Value> {
    let workflow_id = request
        .workflow_id
        .clone()
        .or_else(|| fields::scalar(envelope.get("workflow_id")))
        .unwrap_or_default();
    let update_name = request
        .update_name
        .clone()
        .or_else(|| fields::scalar(envelope.get("update_name")))
        .unwrap_or_default();
    if workflow_id.is_empty() || update_name.is_empty() {
        return envelope;
    }
    let run_id = request
        .run_id
        .clone()
        .or_else(|| fields::scalar(envelope.get("run_id")));
    let mut sent = Map::new();
    sent.insert(
        "wait_for".into(),
        json!(request
            .wait_for
            .clone()
            .or_else(|| fields::scalar(envelope.get("wait_for")))
            .unwrap_or_else(|| "accepted".into())),
    );
    if let Some(request_id) = request
        .request_id
        .clone()
        .or_else(|| fields::scalar(envelope.get("request_id")))
    {
        sent.insert("request_id".into(), json!(request_id));
    }
    if let Some(input) = &request.input {
        sent.insert("input".into(), input.clone());
    }
    let mut details = Map::new();
    match error {
        CliError::Http { status, body, .. } => {
            details.insert("status_code".into(), json!(status));
            details.insert(
                "message".into(),
                body.as_ref()
                    .and_then(|body| body.get("message"))
                    .filter(|message| !message.is_null())
                    .cloned()
                    .unwrap_or_else(|| json!(error.message())),
            );
            details.insert(
                "reason".into(),
                body.as_ref()
                    .and_then(|body| body.get("reason"))
                    .and_then(Value::as_str)
                    .filter(|reason| !reason.is_empty())
                    .map(|reason| json!(reason))
                    .unwrap_or(Value::Null),
            );
        }
        other => {
            details.insert("message".into(), json!(other.message()));
        }
    }
    with_update_diagnostics(
        envelope,
        &workflow_id,
        &update_name,
        run_id.as_deref(),
        &sent,
        Some(&details),
    )
}

/// A field that is set and not null.
fn present<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    map.get(key).filter(|value| !value.is_null())
}

fn default_to(map: &mut Map<String, Value>, key: &str, value: Value) {
    if present(map, key).is_none() {
        map.insert(key.into(), value);
    }
}

fn with_update_diagnostics(
    mut payload: Map<String, Value>,
    workflow_id: &str,
    update_name: &str,
    run_id: Option<&str>,
    request: &Map<String, Value>,
    error: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    default_to(&mut payload, "workflow_id", json!(workflow_id));
    default_to(&mut payload, "update_name", json!(update_name));
    if let Some(run_id) = run_id {
        default_to(&mut payload, "run_id", json!(run_id));
    }
    for key in ["request_id", "wait_for"] {
        if !payload.contains_key(key) {
            if let Some(value) = present(request, key) {
                payload.insert(key.into(), value.clone());
            }
        }
    }

    let mut envelope = Map::new();
    envelope.insert("workflow_id".into(), json!(workflow_id));
    if let Some(run_id) = run_id {
        envelope.insert("run_id".into(), json!(run_id));
    }
    envelope.insert("update_name".into(), json!(update_name));
    for key in ["request_id", "wait_for"] {
        if let Some(value) = present(request, key).or_else(|| present(&payload, key)) {
            envelope.insert(key.into(), value.clone());
        }
    }
    if let Some(input) = present(request, "input") {
        envelope.insert("input".into(), input.clone());
    }
    // The CLI's request, then any request fields the Server sent.
    if let Some(Value::Object(existing)) = payload.get("request") {
        envelope.extend(existing.clone());
    }
    payload.insert("request".into(), Value::Object(envelope));

    let state = diagnostic_state(&payload, error);
    if let Some(state) = &state {
        if state == "refused" {
            payload.insert("update_state".into(), json!(state));
            payload.insert("state".into(), json!(state));
        } else {
            default_to(&mut payload, "update_state", json!(state));
            default_to(&mut payload, "state", json!(state));
        }
    }
    if fields::scalar(payload.get("outcome")).is_none() {
        let outcome = match state.as_deref() {
            Some("accepted") => Some("update_accepted"),
            Some("completed") => Some("update_completed"),
            Some("failed") => Some("update_failed"),
            Some("refused") => Some("update_refused"),
            _ => error.map(|_| "update_refused"),
        };
        if let Some(outcome) = outcome {
            payload.insert("outcome".into(), json!(outcome));
        }
    }
    if let Some(error) = error {
        if !payload.contains_key("outcome") {
            payload.insert("outcome".into(), json!("update_refused"));
        }
        let mut details = Map::new();
        for (key, value) in [
            ("status_code", present(error, "status_code")),
            (
                "message",
                present(&payload, "message").or_else(|| present(error, "message")),
            ),
            (
                "reason",
                present(&payload, "reason").or_else(|| present(error, "reason")),
            ),
            ("outcome", present(&payload, "outcome")),
            ("validation_errors", present(&payload, "validation_errors")),
            ("failure_id", present(&payload, "failure_id")),
            ("failure_message", present(&payload, "failure_message")),
        ] {
            if let Some(value) = value {
                details.insert(key.into(), value.clone());
            }
        }
        default_to(&mut payload, "error_details", Value::Object(details));
    }
    let references: Map<String, Value> = [
        "workflow_sequence",
        "command_sequence",
        "accepted_at",
        "applied_at",
        "rejected_at",
        "closed_at",
    ]
    .into_iter()
    .filter_map(|key| {
        payload
            .get(key)
            .map(|value| (key.to_string(), value.clone()))
    })
    .collect();
    if !references.is_empty() && !payload.contains_key("history_references") {
        payload.insert("history_references".into(), Value::Object(references));
    }
    for key in [
        "update_id",
        "request_id",
        "reason",
        "rejection_reason",
        "rejection_category",
        "result",
        "result_envelope",
        "error_details",
        "history_references",
    ] {
        default_to(&mut payload, key, Value::Null);
    }
    if !payload.contains_key("payload") {
        if let Some(input) = payload
            .get("request")
            .and_then(|request| request.get("input"))
            .cloned()
        {
            payload.insert("payload".into(), input);
        }
    }
    if present(&payload, "update_diagnostics").is_none() {
        let diagnostics = diagnostic_envelope(&payload);
        payload.insert("update_diagnostics".into(), Value::Object(diagnostics));
    }
    if present(&payload, "cli_fields").is_none() {
        let fields = cli_fields(&payload);
        payload.insert("cli_fields".into(), fields);
    }
    payload
}

fn diagnostic_state(
    payload: &Map<String, Value>,
    error: Option<&Map<String, Value>>,
) -> Option<String> {
    let normalized =
        |value: Option<&Value>| fields::scalar(value).map(|text| text.to_ascii_lowercase());
    let command_status = normalized(payload.get("command_status")).map(|status| {
        if matches!(status.as_str(), "rejected" | "refused") {
            "refused".to_string()
        } else {
            status
        }
    });
    if command_status.as_deref() == Some("refused") {
        return command_status;
    }
    let outcome = normalized(payload.get("outcome")).and_then(|outcome| {
        if outcome.starts_with("rejected") || outcome.contains("refused") {
            Some("refused")
        } else if outcome.contains("failed") {
            Some("failed")
        } else if outcome.contains("completed") {
            Some("completed")
        } else if outcome.contains("accepted") {
            Some("accepted")
        } else {
            None
        }
    });
    if outcome == Some("refused") {
        return Some("refused".into());
    }
    for key in ["update_status", "update_state", "state"] {
        if let Some(state) = normalized(payload.get(key)) {
            return Some(state);
        }
    }
    command_status
        .or_else(|| outcome.map(str::to_owned))
        .or_else(|| error.map(|_| "refused".to_string()))
}

fn diagnostic_envelope(payload: &Map<String, Value>) -> Map<String, Value> {
    let mut diagnostics = Map::new();
    for key in [
        "state",
        "update_state",
        "namespace",
        "workflow_id",
        "run_id",
        "requested_run_id",
        "resolved_run_id",
        "update_name",
        "update_id",
        "request_id",
        "retained",
        "intent_verified",
        "outcome",
        "reason",
        "rejection_reason",
        "rejection_category",
        "command_status",
        "command_source",
        "command_id",
        "command_sequence",
        "update_status",
        "workflow_sequence",
        "wait_for",
        "wait_timed_out",
        "wait_timeout_seconds",
        "failure_id",
        "failure_message",
        "principal",
        "request",
        "payload",
        "history_references",
        "result_envelope",
    ] {
        if let Some(value) = payload.get(key) {
            diagnostics.insert(key.into(), value.clone());
        }
    }
    if let Some(result) = payload.get("result") {
        diagnostics.insert("result".into(), result.clone());
    }
    if let Some(input) = payload
        .get("request")
        .and_then(|request| fields::get(request, "input"))
    {
        diagnostics.insert("payload".into(), input.clone());
    }
    if let Some(details) = payload.get("error_details") {
        diagnostics.insert("error".into(), details.clone());
    }
    diagnostics
}

fn cli_fields(payload: &Map<String, Value>) -> Value {
    let present_fields: Vec<String> = [
        "workflow_id",
        "run_id",
        "requested_run_id",
        "resolved_run_id",
        "update_name",
        "update_id",
        "request_id",
        "retained",
        "intent_verified",
        "state",
        "update_state",
        "outcome",
        "reason",
        "rejection_reason",
        "rejection_category",
        "command_status",
        "command_id",
        "workflow_command_id",
        "command_sequence",
        "update_status",
        "workflow_sequence",
        "wait_for",
        "wait_timed_out",
        "wait_timeout_seconds",
        "payload",
        "result",
        "result_envelope",
        "error_details",
        "failure_id",
        "failure_message",
        "principal",
        "history_references",
        "update_diagnostics",
    ]
    .into_iter()
    .filter(|key| payload.contains_key(*key))
    .map(|key| format!("workflow:update.{key}"))
    .collect();
    let either = |first: &str, second: &str| {
        present(payload, first)
            .or_else(|| present(payload, second))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let one = |key: &str| present(payload, key).cloned().unwrap_or(Value::Null);
    json!({
        "surface": "workflow:update --json",
        "fields_present": present_fields,
        "state": either("state", "update_state"),
        "request_id": one("request_id"),
        "update_id": one("update_id"),
        "outcome": one("outcome"),
        "reason": either("reason", "rejection_reason"),
        "payload": one("payload"),
        "result": one("result"),
        "error": one("error_details"),
        "history_references": one("history_references"),
    })
}

/// How often `--wait` polls, and how often JSON callers get a diagnostic.
const WAIT_POLL_INTERVAL: Duration = Duration::from_secs(2);
const WAIT_DIAGNOSTIC_INTERVAL: Duration = Duration::from_secs(30);

/// How long a run may wait before the text output looks for a missing worker.
const WAIT_WORKER_GRACE: Duration = Duration::from_secs(4);

pub fn start(context: &Context, input: &Input) -> Result<i32, CliError> {
    let info = context.preflight()?;
    let duplicate_policy = optional_string(input, "duplicate-policy");
    if let Some(policy) = duplicate_policy {
        compat::check_value(
            &info,
            "start",
            "duplicate_policy",
            "--duplicate-policy",
            policy,
        )?;
    }
    let int_option = |name: &str, max: i64| -> Result<Option<Value>, CliError> {
        let min = i64::from(max == i64::MAX);
        Ok(input.number(name, min..=max)?.map(|number| json!(number)))
    };
    let text_option = |name: &str| input.opt(name).flatten().map(|value| json!(value));
    let arguments = payload::parse_arguments(input)?;
    let memo = payload::parse_json_option(input.opt("memo").flatten(), "memo")?;
    let mut body = Map::new();
    for (key, value) in [
        ("workflow_type", text_option("type")),
        ("workflow_id", text_option("workflow-id")),
        ("business_key", text_option("business-key")),
        ("task_queue", text_option("task-queue")),
        (
            "duplicate_policy",
            duplicate_policy.map(|policy| json!(policy)),
        ),
        ("input", arguments.clone()),
        ("memo", memo.clone()),
        (
            "execution_timeout_seconds",
            int_option("execution-timeout", i64::MAX)?,
        ),
        ("run_timeout_seconds", int_option("run-timeout", i64::MAX)?),
        ("priority", int_option("priority", 9)?),
        (
            "fairness_key",
            optional_string(input, "fairness-key").map(|key| json!(key)),
        ),
        ("fairness_weight", int_option("fairness-weight", i64::MAX)?),
    ] {
        if let Some(value) = value {
            body.insert(key.into(), value);
        }
    }
    let attributes = input.opt_all("search-attr");
    if !attributes.is_empty() {
        let mut map = Map::new();
        for attribute in attributes {
            let (key, value) = match attribute.split_once('=') {
                Some((key, value)) => (key, json!(value)),
                None => (attribute, Value::Null),
            };
            map.insert(key.into(), value);
        }
        body.insert("search_attributes".into(), Value::Object(map));
    }
    let body = Value::Object(body);
    let result = with_namespace(
        context.workflow_post(&["workflows"], body, "/workflows", None)?,
        &context.connection.namespace,
        None,
    );
    let json_mode = context.mode.machine_readable();
    if input.flag("wait") {
        return wait_for_terminal(context, &result, json_mode);
    }
    if json_mode {
        output::print_json(&result);
        return Ok(0);
    }
    start_banner(&result);
    Ok(0)
}

fn start_banner(result: &Value) {
    formatter::writeln_out("<info>Workflow started</info>");
    formatter::writeln_out(&format!("  Workflow ID: {}", field(result, "workflow_id")));
    write_namespace_line(result);
    formatter::writeln_out(&format!("  Run ID: {}", field(result, "run_id")));
    optional_line(result, "Business Key", "business_key");
    optional_line(result, "Payload Codec", "payload_codec");
    formatter::writeln_out(&format!(
        "  Outcome: {}",
        status_cell(result.get("outcome"))
    ));
}

/// Polls the execution until it is terminal. Exit 0
/// only when it completed.
fn wait_for_terminal(context: &Context, started: &Value, json_mode: bool) -> Result<i32, CliError> {
    if !json_mode {
        start_banner(started);
        formatter::writeln_out("");
        formatter::writeln_out("<comment>Waiting for workflow to complete...</comment>");
    }
    let namespace = fields::text(started.get("namespace"));
    let workflow_id = fields::text(started.get("workflow_id"));
    let path = format!("/workflows/{workflow_id}");
    let mut last_diagnostic: Option<Instant> = None;
    let mut next_worker_check = Some(Instant::now() + WAIT_WORKER_GRACE);
    let describe = loop {
        let describe = context.workflow_get(&["workflows", &workflow_id], &[], &path)?;
        if is_terminal(&describe) {
            break describe;
        }
        if json_mode {
            if last_diagnostic.is_none_or(|at| at.elapsed() >= WAIT_DIAGNOSTIC_INTERVAL) {
                wait_diagnostic(context, &workflow_id, &describe);
                last_diagnostic = Some(Instant::now());
            }
        } else {
            formatter::write_out(".");
            if next_worker_check.is_some_and(|at| Instant::now() >= at) {
                next_worker_check = if no_worker_polls(context, &workflow_id) {
                    formatter::writeln_out("");
                    formatter::writeln_out(&no_worker_line(&describe));
                    None
                } else {
                    Some(Instant::now() + WAIT_DIAGNOSTIC_INTERVAL)
                };
            }
        }
        std::thread::sleep(WAIT_POLL_INTERVAL);
    };
    let describe = with_namespace(describe, &namespace, None);
    let exit = if describe.get("status_bucket").and_then(Value::as_str) == Some("completed") {
        0
    } else {
        1
    };
    if json_mode {
        if formatter::verbosity() == formatter::Verbosity::Normal {
            formatter::emit(
                formatter::Stream::Stdout,
                &(output::encode_pretty(&describe) + "\n"),
            );
        }
        return Ok(exit);
    }
    formatter::writeln_out("");
    formatter::writeln_out("<info>Workflow reached terminal state</info>");
    write_namespace_line(&describe);
    formatter::writeln_out(&format!(
        "  Status: {}",
        status_cell(describe.get("status"))
    ));
    formatter::writeln_out(&format!(
        "  Closed Reason: {}",
        text_or(describe.get("closed_reason"), "-")
    ));
    formatter::writeln_out(&format!(
        "  Closed At: {}",
        text_or(describe.get("closed_at"), "-")
    ));
    if let Some(line) = failure_line(&describe) {
        formatter::writeln_out(&line);
    }
    if let Some(value) = describe.get("output").filter(|value| !value.is_null()) {
        formatter::writeln_out(&format!(
            "  Output: {}",
            formatter::display_text(&output::encode(value))
        ));
    }
    Ok(exit)
}

/// Whether the Server finds no worker for the run. An error counts as no:
/// the wait itself goes on and reports what matters.
fn no_worker_polls(context: &Context, workflow_id: &str) -> bool {
    let path = format!("/workflows/{workflow_id}/debug");
    context
        .workflow_get(&["workflows", workflow_id, "debug"], &[], &path)
        .ok()
        .and_then(|debug| debug.get("findings").and_then(Value::as_array).cloned())
        .is_some_and(|findings| {
            findings.iter().any(|finding| {
                finding.get("code").and_then(Value::as_str) == Some("no_active_pollers")
            })
        })
}

fn no_worker_line(describe: &Value) -> String {
    format!(
        "<comment>No worker takes tasks from the queue \"{}\". Start your worker, or check that it uses this queue. The workflow is kept until then.</comment>",
        field(describe, "task_queue")
    )
}

/// One JSON line on stderr describing why the
/// workflow is still waiting.
fn wait_diagnostic(context: &Context, workflow_id: &str, describe: &Value) {
    let path = format!("/workflows/{workflow_id}/debug");
    let (debug, debug_error) =
        match context.workflow_get(&["workflows", workflow_id, "debug"], &[], &path) {
            Ok(debug) => (Some(debug), None),
            Err(error) => (None, Some(error.message().to_string())),
        };
    let diagnostic = build_wait_diagnostic(workflow_id, describe, debug.as_ref(), debug_error);
    if formatter::verbosity() == formatter::Verbosity::Normal {
        formatter::emit(
            formatter::Stream::Stderr,
            &(output::encode(&diagnostic) + "\n"),
        );
    }
}

/// Leaves out nulls and empty lists.
fn compact(values: Vec<(&str, Option<Value>)>) -> Value {
    Value::Object(
        values
            .into_iter()
            .filter_map(|(key, value)| Some((key.to_string(), value?)))
            .filter(|(_, value)| ![json!(null), json!([]), json!({})].contains(value))
            .collect(),
    )
}

fn lookup(value: Option<&Value>, key: &str) -> Option<Value> {
    value
        .and_then(|value| fields::get(value, key))
        .filter(|value| !value.is_null())
        .cloned()
}

/// At most `limit` items of a list.
fn diagnostic_list(items: Option<&Value>, limit: usize, mapper: impl Fn(&Value) -> Value) -> Value {
    fields::items(items)
        .iter()
        .take(limit)
        .map(mapper)
        .collect()
}

fn pick(item: &Value, keys: &[&'static str]) -> Value {
    compact(
        keys.iter()
            .map(|key| (*key, lookup(Some(item), key)))
            .collect(),
    )
}

fn build_wait_diagnostic(
    workflow_id: &str,
    describe: &Value,
    debug: Option<&Value>,
    debug_error: Option<String>,
) -> Value {
    let execution = debug.and_then(|debug| fields::get(debug, "execution"));
    let first = |sources: &[(Option<&Value>, &str)]| {
        sources
            .iter()
            .find_map(|(source, key)| lookup(*source, key))
    };
    let findings = diagnostic_list(lookup(debug, "findings").as_ref(), 5, |finding| {
        pick(
            finding,
            &[
                "severity",
                "code",
                "message",
                "task_id",
                "task_queue",
                "workflow_type",
                "workflow_type_match",
                "activity_type",
                "activity_execution_id",
                "active_worker_count",
                "active_worker_limit",
                "active_workers_truncated",
                "active_workers",
            ],
        )
    });
    let tasks = diagnostic_list(
        lookup(debug, "pending_workflow_tasks").as_ref(),
        5,
        |task| {
            pick(
                task,
                &[
                    "task_id",
                    "task_type",
                    "status",
                    "transport_state",
                    "summary",
                    "queue",
                    "lease_owner",
                    "lease_expired",
                    "compatibility_supported",
                    "compatibility_reason",
                ],
            )
        },
    );
    let activities = diagnostic_list(
        lookup(debug, "pending_activities").as_ref(),
        5,
        |activity| {
            let attempt = fields::get(activity, "current_attempt").map(|attempt| {
                pick(
                    attempt,
                    &[
                        "activity_attempt_id",
                        "attempt_number",
                        "status",
                        "lease_owner",
                        "lease_expires_at",
                        "lease_expired",
                    ],
                )
            });
            let mut fields: Vec<(&str, Option<Value>)> = [
                "activity_execution_id",
                "activity_type",
                "status",
                "queue",
                "attempt_count",
            ]
            .into_iter()
            .map(|key| (key, lookup(Some(activity), key)))
            .collect();
            fields.push(("current_attempt", attempt));
            compact(fields)
        },
    );
    let queues = lookup(debug, "activity_task_queues").map(|queues| {
        Value::Object(
            into_map(queues)
                .iter()
                .map(|(name, queue)| {
                    let stats = queue.pointer("/stats/pollers");
                    let pollers = diagnostic_list(fields::get(queue, "pollers"), 5, |poller| {
                        pick(
                            poller,
                            &[
                                "worker_id",
                                "runtime",
                                "sdk_version",
                                "build_id",
                                "status",
                                "is_stale",
                                "supported_activity_types",
                            ],
                        )
                    });
                    (
                        name.clone(),
                        compact(vec![
                            ("active_pollers", lookup(stats, "active_count")),
                            ("stale_pollers", lookup(stats, "stale_count")),
                            ("pollers", Some(pollers)),
                        ]),
                    )
                })
                .collect(),
        )
    });
    let failures = diagnostic_list(lookup(debug, "recent_failures").as_ref(), 3, |failure| {
        pick(
            failure,
            &[
                "failure_id",
                "source_kind",
                "source_id",
                "failure_category",
                "exception_class",
                "message",
            ],
        )
    });
    let describe = Some(describe);
    compact(vec![
        ("event", Some(json!("workflow_wait_diagnostic"))),
        ("workflow_id", Some(json!(workflow_id))),
        ("run_id", first(&[(debug, "run_id"), (describe, "run_id")])),
        (
            "status",
            first(&[(execution, "status"), (describe, "status")]),
        ),
        (
            "status_bucket",
            first(&[(describe, "status_bucket"), (execution, "status_bucket")]),
        ),
        (
            "wait_kind",
            first(&[(describe, "wait_kind"), (execution, "wait_kind")]),
        ),
        (
            "wait_reason",
            first(&[(describe, "wait_reason"), (execution, "wait_reason")]),
        ),
        ("diagnostic_status", lookup(debug, "diagnostic_status")),
        ("findings", Some(findings)),
        ("pending_workflow_tasks", Some(tasks)),
        ("pending_activities", Some(activities)),
        ("activity_task_queues", queues),
        ("recent_failures", Some(failures)),
        ("diagnostic_error", debug_error.map(|error| json!(error))),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_diagnostics_describe_an_accepted_update() {
        let payload = into_map(json!({
            "workflow_id": "chk-42",
            "update_name": "approve",
            "update_id": "upd-1",
            "outcome": "update_accepted",
            "command_status": "accepted",
            "workflow_sequence": 7,
            "namespace": "default",
        }));
        let request =
            into_map(json!({"wait_for": "accepted", "request_id": "req-1", "input": [1]}));
        let result = Value::Object(with_update_diagnostics(
            payload, "chk-42", "approve", None, &request, None,
        ));
        assert_eq!(result["state"], "accepted");
        assert_eq!(result["update_state"], "accepted");
        assert_eq!(result["request_id"], "req-1");
        assert_eq!(result["payload"], json!([1]));
        assert_eq!(
            result["request"],
            json!({"workflow_id": "chk-42", "update_name": "approve", "request_id": "req-1", "wait_for": "accepted", "input": [1]})
        );
        assert_eq!(
            result["history_references"],
            json!({"workflow_sequence": 7})
        );
        assert_eq!(result["cli_fields"]["state"], "accepted");
        assert!(result["cli_fields"]["fields_present"]
            .as_array()
            .unwrap()
            .contains(&json!("workflow:update.update_diagnostics")));
        assert_eq!(result["update_diagnostics"]["payload"], json!([1]));
    }

    #[test]
    fn wait_diagnostic_is_compact_and_bounded() {
        let debug = json!({
            "run_id": "run-1",
            "execution": {"status": "waiting"},
            "findings": [{"code": "no_workers", "extra": 1}, {}, {}, {}, {}, {}],
            "activity_task_queues": {"default": {"stats": {"pollers": {"active_count": 0}}, "pollers": []}},
            "recent_failures": [{"failure_id": "f1"}, {"failure_id": "f2"}, {"failure_id": "f3"}, {"failure_id": "f4"}],
        });
        let describe = json!({"status": "running", "status_bucket": "running"});
        let diagnostic = build_wait_diagnostic("chk-42", &describe, Some(&debug), None);
        assert_eq!(diagnostic["status"], "waiting");
        assert_eq!(diagnostic["status_bucket"], "running");
        assert_eq!(diagnostic["findings"].as_array().unwrap().len(), 5);
        assert_eq!(diagnostic["findings"][0], json!({"code": "no_workers"}));
        assert_eq!(
            diagnostic["activity_task_queues"],
            json!({"default": {"active_pollers": 0}})
        );
        assert_eq!(diagnostic["recent_failures"].as_array().unwrap().len(), 3);
        assert!(diagnostic.get("pending_activities").is_none());
        let unreachable =
            build_wait_diagnostic("chk-42", &describe, None, Some("Server unreachable".into()));
        assert_eq!(unreachable["diagnostic_error"], "Server unreachable");
        assert_eq!(unreachable["status"], "running");
    }
}
