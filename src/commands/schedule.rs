//! `schedule:*` through the published SDK transport.
//!
//! Every command makes one request per Server page or mutation. A redirect
//! is refused rather than followed, and a mutation whose response is lost is
//! reported as a transport failure, never submitted again.

use crate::cli::Input;
use crate::client::Context;
use crate::commands::shared::{status_cell, text, text_or, with_namespace, write_namespace_line};
use crate::error::CliError;
use crate::payload;
use crate::{fields, formatter, output};
use durable_workflow::RawRequest;
use serde_json::{json, Map, Value};

pub fn list(context: &Context, input: &Input) -> Result<i32, CliError> {
    let status = non_blank(input, "status")?;
    let workflow_type = non_blank(input, "type")?;
    let query = non_blank(input, "query")?;
    let page_size = input.number("limit", 1..=200)?;
    let next_page_token = non_blank(input, "next-page-token")?;
    context.preflight()?;
    let mut request = RawRequest::get(["schedules"]);
    for (name, value) in [
        ("status", status.map(str::to_owned)),
        ("workflow_type", workflow_type.map(str::to_owned)),
        ("query", query.map(str::to_owned)),
        ("page_size", page_size.map(|size| size.to_string())),
        ("next_page_token", next_page_token.map(str::to_owned)),
    ] {
        if let Some(value) = value {
            request = request.query(name, value);
        }
    }
    let result = with_namespace(
        context.resource_request(request)?,
        &context.connection.namespace,
        Some("schedules"),
    );
    if context.mode.machine_readable() {
        output::print_json_list(context.mode, &result, "schedules");
        return Ok(0);
    }
    let namespace = text(result.get("namespace"));
    let schedules = fields::items(result.get("schedules"));
    if schedules.is_empty() {
        formatter::writeln_out(&format!(
            "<comment>No schedules found in namespace {namespace}.</comment>"
        ));
        return Ok(0);
    }
    formatter::writeln_out(&format!("Namespace: {namespace}"));
    let rows = schedules
        .iter()
        .map(|schedule| {
            let status = match schedule.get("status") {
                Some(status) => status_cell(Some(status)),
                None if fields::is_true(schedule.get("paused")) => output::format_status("paused"),
                None => output::format_status("active"),
            };
            vec![
                text_or(fields::get(schedule, "schedule_id"), "-"),
                text_or(fields::get(schedule, "workflow_type"), "-"),
                status,
                text_or(fields::get(schedule, "next_fire"), "-"),
                text_or(fields::get(schedule, "last_fire"), "-"),
            ]
        })
        .collect::<Vec<_>>();
    formatter::writeln_out(&output::render_table(
        &[
            "Schedule ID",
            "Workflow Type",
            "Status",
            "Next Fire",
            "Last Fire",
        ],
        &rows,
    ));
    if let Some(token) = result
        .get("next_page_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
    {
        formatter::writeln_out(&format!(
            "Next page token: {}",
            formatter::display_text(token)
        ));
    }
    Ok(0)
}

pub fn describe(context: &Context, input: &Input) -> Result<i32, CliError> {
    let schedule_id = input.arg("schedule-id").unwrap_or_default();
    context.preflight()?;
    let result = with_namespace(
        context.resource_request(RawRequest::get(["schedules", schedule_id]))?,
        &context.connection.namespace,
        None,
    );
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    formatter::writeln_out(&format!(
        "<info>Schedule: {}</info>",
        formatter::display_text(schedule_id)
    ));
    write_namespace_line(&result);
    for (label, key) in [("Spec", "spec"), ("Action", "action"), ("State", "state")] {
        let encoded = output::encode(fields::get(&result, key).unwrap_or(&Value::Null));
        formatter::writeln_out(&format!("  {label}: {}", formatter::display_text(&encoded)));
    }
    formatter::writeln_out(&format!(
        "  Overlap Policy: {}",
        text_or(fields::get(&result, "overlap_policy"), "skip")
    ));
    let jitter = fields::get(&result, "jitter_seconds");
    if fields::int(jitter) > 0 {
        formatter::writeln_out(&format!("  Jitter: {}s", text(jitter)));
    }
    if let Some(max_runs) = fields::get(&result, "max_runs") {
        formatter::writeln_out(&format!(
            "  Max Runs: {} ({} remaining)",
            fields::int(Some(max_runs)),
            text_or(fields::get(&result, "remaining_actions"), "?")
        ));
    }
    let info = fields::get(&result, "info");
    let buffered = fields::items(info.and_then(|info| info.get("buffered_actions"))).len();
    if buffered > 0 {
        formatter::writeln_out(&format!("  Buffered Actions: {buffered} pending"));
    }
    let skipped = fields::int(info.and_then(|info| info.get("skipped_trigger_count")));
    if skipped > 0 {
        formatter::writeln_out(&format!(
            "  Skipped: {skipped} (last: {})",
            text_or(info.and_then(|info| info.get("last_skip_reason")), "-")
        ));
    }
    Ok(0)
}

pub fn history(context: &Context, input: &Input) -> Result<i32, CliError> {
    let schedule_id = input.arg("schedule-id").unwrap_or_default();
    let limit = input.number("limit", 1..=500)?;
    let after_sequence = input.number("after-sequence", 0..=i64::MAX)?;
    let fetch_all = input.flag("all");
    context.preflight()?;

    let mut events = Vec::new();
    let mut namespace = json!(context.connection.namespace);
    let mut cursor = after_sequence.map(|sequence| json!(sequence));
    let mut next_cursor;
    let mut has_more;
    loop {
        let mut request = RawRequest::get(["schedules", schedule_id, "history"]);
        if let Some(limit) = limit {
            request = request.query("limit", limit.to_string());
        }
        if let Some(cursor) = &cursor {
            request = request.query("after_sequence", fields::text(Some(cursor)));
        }
        let response = with_namespace(
            context.resource_request(request)?,
            &context.connection.namespace,
            Some("events"),
        );
        events.extend_from_slice(fields::items(response.get("events")));
        if let Some(value) = fields::get(&response, "namespace") {
            namespace = value.clone();
        }
        has_more = fields::is_true(response.get("has_more"));
        next_cursor = fields::get(&response, "next_cursor").cloned();
        cursor = next_cursor.clone();
        if !(fetch_all && has_more && cursor.is_some()) {
            break;
        }
    }

    let envelope = json!({
        "schedule_id": schedule_id,
        "namespace": namespace,
        "events": events,
        "has_more": if fetch_all { false } else { has_more },
        "next_cursor": if fetch_all { None } else { next_cursor.clone() },
    });
    if context.mode.machine_readable() {
        output::print_json_list(context.mode, &envelope, "events");
        return Ok(0);
    }
    let namespace = text(Some(&namespace));
    if events.is_empty() {
        formatter::writeln_out(&format!(
            "<comment>No audit events recorded for schedule {} in namespace {namespace}.</comment>",
            formatter::display_text(schedule_id)
        ));
        return Ok(0);
    }
    formatter::writeln_out(&format!("Namespace: {namespace}"));
    let mut rows = Vec::new();
    for event in &events {
        let mut refs = Vec::new();
        for (key, prefix) in [("workflow_instance_id", "wf="), ("workflow_run_id", "run=")] {
            if let Some(id) = fields::scalar(event.get(key)) {
                refs.push(format!("{prefix}{id}"));
            }
        }
        rows.push(vec![
            text_or(fields::get(event, "sequence"), "-"),
            text_or(fields::get(event, "event_type"), "-"),
            text_or(fields::get(event, "recorded_at"), "-"),
            if refs.is_empty() {
                "-".into()
            } else {
                formatter::display_text(&refs.join(" "))
            },
        ]);
    }
    formatter::writeln_out(&output::render_table(
        &["Seq", "Event", "Recorded At", "Workflow Refs"],
        &rows,
    ));
    if has_more && !fetch_all {
        formatter::writeln_out(&format!(
            "<comment>More events available. Re-run with --after-sequence={} (or --all) to continue.</comment>",
            text_or(next_cursor.as_ref(), "?")
        ));
    }
    Ok(0)
}

pub fn create(context: &Context, input: &Input) -> Result<i32, CliError> {
    let cron = input.opt("cron").flatten();
    let interval = input.opt("interval").flatten();
    if cron.is_none() && interval.is_none() {
        return Err(CliError::Invalid(
            "Either --cron or --interval is required.".into(),
        ));
    }
    let mut spec = schedule_spec(cron, interval);
    if let Some(timezone) = input.opt("timezone").flatten() {
        spec.insert("timezone".into(), json!(timezone));
    }
    let schedule_id = input.opt("schedule-id").flatten();
    let workflow_type = input.opt("workflow-type").flatten();
    let task_queue = input.opt("task-queue").flatten();
    let arguments = payload::parse_arguments(input)?;
    let body = json!({
        "schedule_id": schedule_id,
        "spec": spec,
        "action": action(
            workflow_type,
            task_queue,
            arguments.as_ref(),
            input.number("execution-timeout", 1..=i64::MAX)?,
            input.number("run-timeout", 1..=i64::MAX)?,
        ),
        "overlap_policy": input.opt("overlap-policy").flatten(),
        "jitter_seconds": input.number("jitter", 0..=3600)?,
        "max_runs": input.number("max-runs", 1..=i64::MAX)?,
        "paused": input.flag("paused"),
        "note": input.opt("note").flatten(),
    });
    context.preflight()?;
    let result = with_namespace(
        context.resource_request(RawRequest::post(["schedules"]).json(body))?,
        &context.connection.namespace,
        None,
    );
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    formatter::writeln_out(&format!(
        "<info>Schedule created: {}</info>",
        text(fields::get(&result, "schedule_id"))
    ));
    write_namespace_line(&result);
    Ok(0)
}

pub fn update(context: &Context, input: &Input) -> Result<i32, CliError> {
    let schedule_id = input.arg("schedule-id").unwrap_or_default();
    let mut body = Map::new();
    let cron = input.opt("cron").flatten();
    let interval = input.opt("interval").flatten();
    if cron.is_some() || interval.is_some() {
        body.insert("spec".into(), Value::Object(schedule_spec(cron, interval)));
    }
    let workflow_type = input.opt("workflow-type").flatten();
    let task_queue = input.opt("task-queue").flatten();
    let execution_timeout = input.number("execution-timeout", 1..=i64::MAX)?;
    let run_timeout = input.number("run-timeout", 1..=i64::MAX)?;
    let arguments = payload::parse_arguments(input)?;
    if workflow_type.is_some()
        || task_queue.is_some()
        || execution_timeout.is_some()
        || run_timeout.is_some()
        || arguments.is_some()
    {
        body.insert(
            "action".into(),
            action(
                workflow_type,
                task_queue,
                arguments.as_ref(),
                execution_timeout,
                run_timeout,
            ),
        );
    }
    if let Some(policy) = input.opt("overlap-policy").flatten() {
        body.insert("overlap_policy".into(), json!(policy));
    }
    if let Some(jitter) = input.number("jitter", 0..=3600)? {
        body.insert("jitter_seconds".into(), json!(jitter));
    }
    if let Some(max_runs) = input.number("max-runs", 1..=i64::MAX)? {
        body.insert("max_runs".into(), json!(max_runs));
    }
    if let Some(note) = input.opt("note").flatten() {
        body.insert("note".into(), json!(note));
    }
    if body.is_empty() {
        return Err(CliError::Invalid(
            "No update fields provided. Use --cron, --interval, --workflow-type, --task-queue, --input, --input-file, --execution-timeout, --run-timeout, --overlap-policy, --jitter, --max-runs, or --note."
                .into(),
        ));
    }
    context.preflight()?;
    let body = Value::Object(body);
    let result =
        context.resource_request(RawRequest::put(["schedules", schedule_id]).json(body))?;
    mutation_result(
        context,
        result,
        &format!("Schedule updated: {}", formatter::display_text(schedule_id)),
    )
}

pub fn delete(context: &Context, input: &Input) -> Result<i32, CliError> {
    let schedule_id = input.arg("schedule-id").unwrap_or_default();
    context.preflight()?;
    let result = context.resource_request(RawRequest::delete(["schedules", schedule_id]))?;
    mutation_result(
        context,
        result,
        &format!("Schedule deleted: {}", formatter::display_text(schedule_id)),
    )
}

pub fn pause(context: &Context, input: &Input) -> Result<i32, CliError> {
    state_change(context, input, "pause", "Schedule paused")
}

pub fn resume(context: &Context, input: &Input) -> Result<i32, CliError> {
    state_change(context, input, "resume", "Schedule resumed")
}

fn state_change(
    context: &Context,
    input: &Input,
    verb: &str,
    label: &str,
) -> Result<i32, CliError> {
    let schedule_id = input.arg("schedule-id").unwrap_or_default();
    let body = optional_fields(input, &[("note", "note")]);
    context.preflight()?;
    let result =
        context.resource_request(RawRequest::post(["schedules", schedule_id, verb]).json(body))?;
    mutation_result(
        context,
        result,
        &format!("{label}: {}", formatter::display_text(schedule_id)),
    )
}

pub fn trigger(context: &Context, input: &Input) -> Result<i32, CliError> {
    let schedule_id = input.arg("schedule-id").unwrap_or_default();
    let body = optional_fields(input, &[("overlap-policy", "overlap_policy")]);
    context.preflight()?;
    let result = with_namespace(
        context
            .resource_request(RawRequest::post(["schedules", schedule_id, "trigger"]).json(body))?,
        &context.connection.namespace,
        None,
    );
    let outcome = result["outcome"].as_str().unwrap_or("unknown");
    let exit_code = i32::from(!matches!(
        outcome,
        "triggered" | "buffered" | "buffer_full" | "skipped"
    ));
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(exit_code);
    }
    let id = formatter::display_text(schedule_id);
    let namespace = text(fields::get(&result, "namespace"));
    let reason = |default: &str| text_or(fields::get(&result, "reason"), default);
    formatter::writeln_out(&match outcome {
        "triggered" => format!(
            "<info>Schedule triggered:</info> {id} (namespace {namespace}) -> {}",
            text_or(fields::get(&result, "workflow_id"), "(unknown)")
        ),
        "buffered" => format!(
            "<comment>Schedule buffered:</comment> {id} (namespace {namespace}, buffer depth: {})",
            fields::int(fields::get(&result, "buffer_depth"))
        ),
        "buffer_full" => format!(
            "<comment>Buffer full:</comment> {id} (namespace {namespace}) - {}",
            reason("previous workflow still running")
        ),
        "skipped" => format!(
            "<comment>Skipped:</comment> {id} (namespace {namespace}) - {}",
            reason("schedule exhausted")
        ),
        "trigger_failed" => format!(
            "<error>Trigger failed:</error> {id} (namespace {namespace}) - {}",
            reason("unknown error")
        ),
        other => format!(
            "<info>Schedule trigger outcome:</info> {id} (namespace {namespace}, {})",
            formatter::display_text(other)
        ),
    });
    Ok(exit_code)
}

pub fn backfill(context: &Context, input: &Input) -> Result<i32, CliError> {
    let schedule_id = input.arg("schedule-id").unwrap_or_default();
    let body = optional_fields(
        input,
        &[
            ("start-time", "start_time"),
            ("end-time", "end_time"),
            ("overlap-policy", "overlap_policy"),
        ],
    );
    context.preflight()?;
    let result = context
        .resource_request(RawRequest::post(["schedules", schedule_id, "backfill"]).json(body))?;
    mutation_result(
        context,
        result,
        &format!(
            "Backfill started for: {}",
            formatter::display_text(schedule_id)
        ),
    )
}

fn mutation_result(context: &Context, result: Value, message: &str) -> Result<i32, CliError> {
    let result = with_namespace(result, &context.connection.namespace, None);
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    formatter::writeln_out(&format!("<info>{message}</info>"));
    write_namespace_line(&result);
    Ok(0)
}

fn schedule_spec(cron: Option<&str>, interval: Option<&str>) -> Map<String, Value> {
    let mut spec = Map::new();
    if let Some(cron) = cron {
        spec.insert("cron_expressions".into(), json!([cron]));
    }
    if let Some(interval) = interval {
        spec.insert("intervals".into(), json!([{"every": interval}]));
    }
    spec
}

/// The scheduled workflow action, without the fields the caller left out.
fn action(
    workflow_type: Option<&str>,
    task_queue: Option<&str>,
    arguments: Option<&Value>,
    execution_timeout: Option<i64>,
    run_timeout: Option<i64>,
) -> Value {
    let mut action = Map::new();
    if let Some(workflow_type) = workflow_type {
        action.insert("workflow_type".into(), json!(workflow_type));
    }
    if let Some(task_queue) = task_queue {
        action.insert("task_queue".into(), json!(task_queue));
    }
    if let Some(arguments) = arguments {
        action.insert("input".into(), arguments.clone());
    }
    if let Some(seconds) = execution_timeout {
        action.insert("execution_timeout_seconds".into(), json!(seconds));
    }
    if let Some(seconds) = run_timeout {
        action.insert("run_timeout_seconds".into(), json!(seconds));
    }
    Value::Object(action)
}

/// The options that were given a value.
fn optional_fields(input: &Input, fields: &[(&str, &str)]) -> Value {
    Value::Object(
        fields
            .iter()
            .filter_map(|(option, field)| {
                input
                    .opt(option)
                    .flatten()
                    .map(|value| ((*field).to_string(), json!(value)))
            })
            .collect(),
    )
}

/// An option that must not be blank when it is given.
fn non_blank<'a>(input: &'a Input, name: &str) -> Result<Option<&'a str>, CliError> {
    match input.opt(name).flatten() {
        Some(value) if value.trim().is_empty() => {
            Err(CliError::Invalid(format!("--{name} must not be blank.")))
        }
        value => Ok(value),
    }
}
