//! Read one workflow execution or run: `workflow:describe`,
//! `workflow:show-run`, `workflow:history` and `workflow:history-export`.

use crate::cli::Input;
use crate::client::Context;
use crate::commands::shared::{status_cell, text, text_or, with_namespace, yes_no};
use crate::error::CliError;
use crate::{fields, formatter, output, payload};
use serde_json::Value;
use std::time::Duration;

/// How often `--follow` polls.
const FOLLOW_POLL_INTERVAL: Duration = Duration::from_secs(2);

pub fn describe(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let workflow_id = input.arg("workflow-id").unwrap_or_default();
    let run_id = input.opt_str("run-id");
    let fetch = || match run_id {
        Some(run_id) => fetch_run(context, workflow_id, run_id),
        None => {
            let result = context.workflow_get(
                &["workflows", workflow_id],
                &[],
                &format!("/workflows/{workflow_id}"),
            )?;
            Ok(with_namespace(result, &context.connection.namespace, None))
        }
    };
    show(context, input, "Workflow Execution", "workflow", fetch)
}

pub fn show_run(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let workflow_id = input.arg("workflow-id").unwrap_or_default();
    let run_id = input.arg("run-id").unwrap_or_default();
    show(context, input, "Workflow Run", "run", || {
        fetch_run(context, workflow_id, run_id)
    })
}

fn fetch_run(context: &Context, workflow_id: &str, run_id: &str) -> Result<Value, CliError> {
    let result = context.workflow_get(
        &["workflows", workflow_id, "runs", run_id],
        &[],
        &format!("/workflows/{workflow_id}/runs/{run_id}"),
    )?;
    Ok(with_namespace(result, &context.connection.namespace, None))
}

fn show(
    context: &Context,
    input: &Input,
    title: &str,
    subject: &str,
    fetch: impl Fn() -> Result<Value, CliError>,
) -> Result<i32, CliError> {
    let mut result = fetch()?;
    if input.flag("follow") && !is_terminal(&result) {
        let mut last = result.get("status").cloned().unwrap_or(Value::Null);
        formatter::writeln_out(&format!(
            "<comment>Following {subject} (status: {})...</comment>",
            status_cell(Some(&last))
        ));
        while !is_terminal(&result) {
            std::thread::sleep(FOLLOW_POLL_INTERVAL);
            result = fetch()?;
            let current = result.get("status").cloned().unwrap_or(Value::Null);
            if current != last {
                formatter::writeln_out(&format!(
                    "  Status changed: {} -> {}",
                    status_cell(Some(&last)),
                    status_cell(Some(&current)),
                ));
                last = current;
            }
        }
        formatter::writeln_out("");
    }
    render(context, title, &result)
}

/// The Server's `is_terminal` when set, otherwise the
/// terminal status buckets and statuses.
pub(crate) fn is_terminal(result: &Value) -> bool {
    match result.get("is_terminal") {
        Some(Value::Bool(terminal)) => *terminal,
        _ => {
            let bucket = result.get("status_bucket").and_then(Value::as_str);
            let status = result.get("status").and_then(Value::as_str);
            matches!(bucket, Some("completed" | "failed"))
                || matches!(
                    status,
                    Some("completed" | "failed" | "cancelled" | "terminated" | "timed_out")
                )
        }
    }
}

/// Why the run failed, as the Server puts it.
pub(crate) fn failure_line(result: &Value) -> Option<String> {
    let error = result.get("error")?.as_str()?;
    (!error.is_empty()).then(|| format!("  Failure: {}", formatter::display_text(error)))
}

/// The error that ended the cleanup of a cancelled run.
fn cleanup_failure_line(result: &Value) -> Option<String> {
    let failure = fields::get(result, "cleanup_failure")?;
    let field = |name: &str| {
        fields::get(failure, name).map(|value| formatter::display_text(&fields::text(Some(value))))
    };
    let place = field("activity_type")
        .map(|activity| format!(" in {activity}"))
        .unwrap_or_default();
    let error: Vec<String> = ["type", "message"].into_iter().filter_map(field).collect();
    Some(format!("  Cleanup Failed{place}: {}", error.join(": ")))
}

/// The cancellation of a run that had ended by itself before its workflow got it.
fn late_cancellation_line(result: &Value) -> Option<String> {
    let late = fields::get(result, "cancellation_too_late")?;
    let field = |name: &str| {
        fields::get(late, name).map(|value| formatter::display_text(&fields::text(Some(value))))
    };
    let at = field("requested_at")?;
    let reason = field("reason")
        .map(|reason| format!(" ({reason})"))
        .unwrap_or_default();
    Some(format!(
        "  Cancellation Too Late: requested at {at}{reason}, but the workflow had already ended by itself"
    ))
}

/// Why the last attempt of an open activity failed, and when the Server
/// offers the next one.
pub(crate) fn last_failure(activity: &Value) -> Option<String> {
    let failure = activity
        .get("last_failure")
        .filter(|failure| failure.is_object())?;
    let field = |name: &str| {
        failure
            .get(name)
            .filter(|value| !value.is_null() && *value != "")
            .map(|value| formatter::display_text(&fields::text(Some(value))))
    };
    let message = field("message")
        .or_else(|| field("type"))
        .unwrap_or_else(|| "no message".into());
    let next = field("next_attempt_at")
        .map(|at| format!(" (next attempt at {at})"))
        .unwrap_or_default();
    Some(format!(
        "attempt {} failed: {message}{next}",
        field("attempt").unwrap_or_else(|| "-".into())
    ))
}

/// An open run that was asked to cancel, and when it closes at the latest.
fn cancellation_line(result: &Value) -> Option<String> {
    let request = fields::get(result, "cancellation_request")?;
    Some(format!(
        "  Cancellation: requested at {}, closes at {} at the latest",
        text(request.get("requested_at")),
        text(request.get("cleanup_deadline_at"))
    ))
}

/// What keeps an open run's task from being worked on, when the Server tries
/// again, and what helps.
fn attention_lines(result: &Value) -> Vec<String> {
    let Some(attention) = fields::get(result, "task_attention") else {
        return Vec::new();
    };
    let field = |name: &str| fields::get(attention, name).map(|value| text(Some(value)));
    let problem = field("message").or_else(|| {
        let losses = field("consecutive")?;
        Some(format!(
            "Workers lost the workflow task {losses} times in a row"
        ))
    });
    [
        ("Problem", problem),
        ("Next Try", field("next_try_at")),
        ("What Helps", field("next_step")),
    ]
    .into_iter()
    .filter_map(|(label, value)| Some(format!("  {label}: {}", value?)))
    .collect()
}

fn render(context: &Context, title: &str, result: &Value) -> Result<i32, CliError> {
    if context.mode.machine_readable() {
        output::print_json(result);
        return Ok(0);
    }
    let field = |name: &str| text_or(result.get(name), "-");
    let timeout = |name: &str| match fields::get(result, name) {
        Some(seconds) => format!("{}s", text(Some(seconds))),
        None => "-".into(),
    };
    let mut lines = vec![
        format!("<info>{title}</info>"),
        format!("  Workflow ID: {}", field("workflow_id")),
        format!("  Run ID: {}", field("run_id")),
        format!("  Type: {}", field("workflow_type")),
        format!("  Namespace: {}", field("namespace")),
        format!("  Business Key: {}", field("business_key")),
        format!("  Status: {}", status_cell(result.get("status"))),
        format!(
            "  Status Bucket: {}",
            status_cell(result.get("status_bucket"))
        ),
        format!("  Run Number: {}", field("run_number")),
        format!("  Run Count: {}", field("run_count")),
        format!("  Current Run: {}", yes_no(result.get("is_current_run"))),
        format!("  Task Queue: {}", field("task_queue")),
        format!("  Compatibility: {}", field("compatibility")),
        format!("  Payload Codec: {}", field("payload_codec")),
        format!(
            "  Execution Timeout: {}",
            timeout("execution_timeout_seconds")
        ),
        format!("  Run Timeout: {}", timeout("run_timeout_seconds")),
        format!("  Execution Deadline: {}", field("execution_deadline_at")),
        format!("  Run Deadline: {}", field("run_deadline_at")),
        format!("  Started: {}", field("started_at")),
        format!("  Closed: {}", field("closed_at")),
        format!("  Last Progress: {}", field("last_progress_at")),
        format!("  Closed Reason: {}", field("closed_reason")),
        format!("  Wait Kind: {}", field("wait_kind")),
        format!("  Wait Reason: {}", field("wait_reason")),
    ];
    if let Some(reason) = result.get("stop_reason").and_then(Value::as_str) {
        lines.push(format!("  Reason: {}", formatter::display_text(reason)));
    }
    lines.extend(cleanup_failure_line(result));
    lines.extend(late_cancellation_line(result));
    lines.extend(cancellation_line(result));
    lines.extend(attention_lines(result));
    lines.extend(failure_line(result));
    for activity in fields::items(result.get("retrying_activities")) {
        if let Some(failure) = last_failure(activity) {
            let kind = text_or(activity.get("activity_type"), "-");
            lines.push(format!("  Retrying: {kind}, {failure}"));
        }
    }
    for (label, key) in [
        ("Input", "input"),
        ("Output", "output"),
        ("Memo", "memo"),
        ("Search Attributes", "search_attributes"),
    ] {
        let protected = match key {
            "input" => result.get("input_envelope"),
            "output" => result.get("output_envelope"),
            _ => None,
        }
        .and_then(payload::operator_payload_label);
        if let Some(preview) = protected {
            lines.push(format!("  {label}: {preview}"));
        } else if let Some(value) = result.get(key).filter(|value| !value.is_null()) {
            lines.push(format!(
                "  {label}: {}",
                formatter::display_text(&output::encode(value))
            ));
        }
    }
    if let Some(actions) = result.get("actions").and_then(Value::as_object) {
        let enabled = actions
            .iter()
            .filter(|(_, enabled)| **enabled == Value::Bool(true))
            .map(|(name, _)| formatter::display_text(name))
            .collect::<Vec<_>>();
        lines.push(format!(
            "  Actions: {}",
            if enabled.is_empty() {
                "-".to_string()
            } else {
                enabled.join(", ")
            }
        ));
    }
    for line in lines {
        formatter::writeln_out(&line);
    }
    Ok(0)
}

pub fn history(context: &Context, input: &Input) -> Result<i32, CliError> {
    let page_size = input.number("page-size", 1..=i64::MAX)?;
    context.preflight()?;
    let workflow_id = input.arg("workflow-id").unwrap_or_default();
    let current;
    let run_id = match input.arg("run-id") {
        Some(run_id) => run_id,
        None => {
            let run = context.workflow_get(
                &["workflows", workflow_id],
                &[],
                &format!("/workflows/{workflow_id}"),
            )?;
            current = fields::text(run.get("run_id"));
            &current
        }
    };
    let mut query = vec![(
        "wait_new_event".to_string(),
        if input.flag("follow") { "1" } else { "0" }.to_string(),
    )];
    if let Some(page_size) = page_size {
        query.push(("page_size".into(), page_size.to_string()));
    }
    let streaming = context.mode == output::Mode::Jsonl;
    let path = format!("/workflows/{workflow_id}/runs/{run_id}/history");
    let mut events: Vec<Value> = Vec::new();
    let mut result;
    loop {
        result = with_namespace(
            context.workflow_get(
                &["workflows", workflow_id, "runs", run_id, "history"],
                &query,
                &path,
            )?,
            &context.connection.namespace,
            Some("events"),
        );
        let page = fields::items(result.get("events"));
        if streaming {
            page.iter().for_each(output::print_json);
        } else {
            events.extend_from_slice(page);
        }
        match result.get("next_page_token") {
            None | Some(Value::Null) => break,
            Some(token) => {
                query.retain(|(name, _)| name != "next_page_token");
                query.push(("next_page_token".into(), fields::text(Some(token))));
            }
        }
    }
    if streaming {
        return Ok(0);
    }
    if context.mode.machine_readable() {
        result["events"] = Value::Array(events);
        if let Some(envelope) = result.as_object_mut() {
            envelope.remove("next_page_token");
        }
        output::print_json(&result);
        return Ok(0);
    }
    let namespace = text(result.get("namespace"));
    if events.is_empty() {
        formatter::writeln_out(&format!(
            "<comment>No history events in namespace {namespace}.</comment>"
        ));
        return Ok(0);
    }
    formatter::writeln_out(&format!("Namespace: {namespace}"));
    for event in &mut events {
        if let Some(details) = event.get_mut("payload") {
            payload::project_operator_payloads(details);
        }
    }
    // A row's JSON can have thousands of characters. A pipe gets all of it.
    let room = formatter::terminal_columns().map(|columns| columns.saturating_sub(90).max(40));
    let mut cut = false;
    let rows = events
        .iter()
        .map(|event| {
            let field = |name: &str| text_or(event.get(name), "-");
            let details = output::encode(fields::get(event, "payload").unwrap_or(&Value::Null));
            let shown = room.map_or_else(|| details.clone(), |room| shorten(&details, room));
            cut |= shown != details;
            vec![
                field("sequence"),
                field("event_type"),
                field("timestamp"),
                formatter::display_text(&principal(fields::get(event, "principal"))),
                formatter::display_text(&shown),
            ]
        })
        .collect::<Vec<_>>();
    formatter::writeln_out(&output::render_table(
        &["#", "Event Type", "Time", "Principal", "Details"],
        &rows,
    ));
    if cut {
        formatter::writeln_out("Details are shortened. Show them with --output=json.");
    }
    Ok(0)
}

fn shorten(text: &str, room: usize) -> String {
    if text.chars().count() <= room {
        return text.to_string();
    }
    text.chars().take(room - 1).chain(['…']).collect()
}

/// Who caused an event.
fn principal(value: Option<&Value>) -> String {
    let field = |name: &str| fields::scalar(value?.get(name));
    let (id, kind, label) = (field("id"), field("type"), field("label"));
    if id.is_none() && kind.is_none() && label.is_none() {
        return "-".into();
    }
    let identity = label.or(id).unwrap_or_else(|| "-".into());
    match kind {
        Some(kind) => format!("{identity} ({kind})"),
        None => identity,
    }
}

pub fn history_export(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let workflow_id = input.arg("workflow-id").unwrap_or_default();
    let run_id = input.arg("run-id").unwrap_or_default();
    let result = with_namespace(
        context.workflow_history_export(workflow_id, run_id)?,
        &context.connection.namespace,
        None,
    );
    let Some(file) = input.opt("output-file").flatten() else {
        // Stdout is the bundle only, compact, whatever the output mode.
        output::print_json(&result);
        return Ok(0);
    };
    std::fs::write(file, output::encode_pretty(&result) + "\n").map_err(|error| {
        CliError::Failure(format!(
            "Unable to write the history export to {file}: {error}"
        ))
    })?;
    formatter::writeln_err(&format!(
        "<info>Exported namespace {} to {}</info>",
        formatter::display_text(&fields::text(result.get("namespace"))),
        formatter::display_text(file),
    ));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn long_details_are_shortened_by_characters() {
        assert_eq!(shorten("äbcde", 5), "äbcde");
        assert_eq!(shorten("äbcdef", 5), "äbcd…");
    }

    #[test]
    fn a_failed_run_says_why() {
        assert_eq!(
            failure_line(&json!({"error": "card declined"})).as_deref(),
            Some("  Failure: card declined")
        );
        for run in [json!({}), json!({"error": null}), json!({"error": ""})] {
            assert_eq!(failure_line(&run), None);
        }
    }
}
