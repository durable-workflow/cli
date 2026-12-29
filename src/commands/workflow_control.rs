//! Workflow run control: `workflow:cancel` (one run, or a bounded batch
//! selected by a visibility query), `workflow:terminate`, `workflow:archive`,
//! `workflow:redrive` and `workflow:repair`.
//!
//! Every mutation is one request. A redirect is refused rather than
//! followed, and a mutation whose response is lost is reported as a
//! transport failure, never submitted again. Batch cancellation posts to the
//! exact run the visibility list selected, never to the workflow instance,
//! whose current run may be a successor (cli#59).

use crate::cli::Input;
use crate::client::Context;
use crate::commands::shared::{text, text_or, with_namespace, write_namespace_line};
use crate::error::CliError;
use crate::{compat, fields, formatter, output};
use durable_workflow::RawRequest;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::io::{BufRead, Write};

/// Most workflows one visibility page may return to a batch selection.
const BATCH_PAGE_SIZE: i64 = 200;

/// The exit code recorded for a target it could not address.
const COMPATIBILITY_EXIT: i64 = 8;

pub fn cancel(context: &Context, input: &Input) -> Result<i32, CliError> {
    let workflow_id = input.arg("workflow-id");
    if let Some(query) = input.opt("all-matching").flatten() {
        if workflow_id.is_some_and(|id| !id.is_empty()) {
            return Err(CliError::Invalid(
                "Pass either workflow-id or --all-matching, not both.".into(),
            ));
        }
        return batch_cancel(context, input, query);
    }
    let workflow_id = workflow_id.filter(|id| !id.is_empty()).ok_or_else(|| {
        CliError::Invalid("workflow-id is required unless --all-matching is used.".into())
    })?;
    let body = cancel_body(reason(input), cleanup_timeout(input)?);
    context.preflight()?;
    let run_id = input.opt("run-id").flatten();
    let result = with_namespace(
        context.cancel(workflow_id, run_id, body, None).0?,
        &context.connection.namespace,
        None,
    );
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    let field = |key: &str| text(result.get(key));
    let deadline = text(result.pointer("/cancellation_request/cleanup_deadline_at"));
    formatter::writeln_out(if result["outcome"] == "cancelled" {
        "<info>Workflow cancelled</info>"
    } else if result["duplicate"] == true {
        "<info>Cancellation was already requested</info>"
    } else {
        "<info>Cancellation requested</info>"
    });
    formatter::writeln_out(&format!("  Workflow ID: {}", field("workflow_id")));
    formatter::writeln_out(&format!("  Run ID: {}", field("run_id")));
    write_namespace_line(&result);
    formatter::writeln_out(&format!("  Status: {}", field("run_status")));
    // A second request can find the workflow closed.
    if matches!(
        result["run_status"].as_str(),
        Some("pending" | "running" | "waiting")
    ) {
        formatter::writeln_out(&format!("  Time to clean up: until {deadline}"));
        formatter::writeln_out("  dw workflow:terminate closes it now.");
    }
    if let Some(message) = without_cleanup(&result) {
        formatter::writeln_out(&format!("  {}", formatter::display_text(message)));
    }
    Ok(0)
}

/// Why the Server closed a cancelled workflow without its cleanup.
pub(crate) fn without_cleanup(receipt: &Value) -> Option<&str> {
    (receipt["outcome"] == "cancelled")
        .then(|| receipt["message"].as_str())
        .flatten()
}

/// `--cleanup-timeout`, in seconds.
pub(crate) fn cleanup_timeout(input: &Input) -> Result<Option<i64>, CliError> {
    input.number("cleanup-timeout", 1..=3600)
}

pub(crate) fn cancel_body(reason: Option<&str>, cleanup_timeout: Option<i64>) -> Value {
    let mut body = Map::new();
    if let Some(reason) = reason {
        body.insert("reason".into(), json!(reason));
    }
    if let Some(seconds) = cleanup_timeout {
        body.insert("cleanup_timeout_seconds".into(), json!(seconds));
    }
    Value::Object(body)
}

/// Close the current run, or `--run-id`'s run, at once.
pub fn terminate(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let workflow_id = input.arg("workflow-id").unwrap_or_default();
    let (segments, path) = match input.opt("run-id").flatten() {
        Some(run_id) => (
            vec!["workflows", workflow_id, "runs", run_id, "terminate"],
            format!("/workflows/{workflow_id}/runs/{run_id}/terminate"),
        ),
        None => (
            vec!["workflows", workflow_id, "terminate"],
            format!("/workflows/{workflow_id}/terminate"),
        ),
    };
    let result = post(context, &segments, reason_body(input), &path)?;
    command_result(context, "Workflow terminated", &result)
}

pub fn archive(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let workflow_id = input.arg("workflow-id").unwrap_or_default();
    let result = post(
        context,
        &["workflows", workflow_id, "archive"],
        reason_body(input),
        &format!("/workflows/{workflow_id}/archive"),
    )?;
    command_result(context, "Archive requested", &result)
}

pub fn repair(context: &Context, input: &Input) -> Result<i32, CliError> {
    let workflow_id = input.arg("workflow-id").filter(|id| !id.is_empty());
    let all_blocked = input.flag("all-blocked");
    let wake = input.flag("wake");
    if all_blocked {
        if workflow_id.is_some() {
            return Err(CliError::Invalid(
                "Pass either workflow-id or --all-blocked, not both.".into(),
            ));
        }
        if input.opt("run-id").flatten().is_some() {
            return Err(CliError::Invalid(
                "--run-id cannot be used with --all-blocked.".into(),
            ));
        }
        return bulk_repair(context, input, wake);
    }
    let workflow_id = workflow_id.ok_or_else(|| {
        CliError::Invalid("workflow-id is required unless --all-blocked is used.".into())
    })?;
    if input.flag("dry-run")
        || input.opt("type").flatten().is_some()
        || input.opt("queue").flatten().is_some()
        || input.opt("blocked-after").flatten().is_some()
        || input.opt("blocked-before").flatten().is_some()
        || input.opt("limit").flatten().is_some()
    {
        return Err(CliError::Invalid(
            "Bulk repair filters (--type, --queue, --blocked-after, --blocked-before, --dry-run, --limit) require --all-blocked.".into(),
        ));
    }
    context.preflight()?;
    let (segments, path) = match input.opt("run-id").flatten() {
        Some(run_id) => (
            vec!["workflows", workflow_id, "runs", run_id, "repair"],
            format!("/workflows/{workflow_id}/runs/{run_id}/repair"),
        ),
        None => (
            vec!["workflows", workflow_id, "repair"],
            format!("/workflows/{workflow_id}/repair"),
        ),
    };
    let body = if wake {
        json!({"wake": true})
    } else {
        json!({})
    };
    let result = post(context, &segments, body, &path)?;
    command_result(context, "Repair requested", &result)
}

fn bulk_repair(context: &Context, input: &Input, wake: bool) -> Result<i32, CliError> {
    let mut body = Map::new();
    if let Some(workflow_type) = input
        .opt("type")
        .flatten()
        .filter(|value| !value.is_empty())
    {
        body.insert("workflow_type".into(), json!(workflow_type));
    }
    if let Some(queue) = input
        .opt("queue")
        .flatten()
        .filter(|value| !value.is_empty())
    {
        body.insert("task_queue".into(), json!(queue));
    }
    if let Some(after) = input
        .opt("blocked-after")
        .flatten()
        .filter(|value| !value.is_empty())
    {
        body.insert("blocked_after".into(), json!(after));
    }
    if let Some(before) = input
        .opt("blocked-before")
        .flatten()
        .filter(|value| !value.is_empty())
    {
        body.insert("blocked_before".into(), json!(before));
    }
    if wake {
        if body.contains_key("blocked_after") || body.contains_key("blocked_before") {
            return Err(CliError::Invalid(
                "--wake cannot be combined with --blocked-after or --blocked-before.".into(),
            ));
        }
        body.insert("wake".into(), json!(true));
    }
    if input.flag("dry-run") {
        body.insert("dry_run".into(), json!(true));
    }
    if let Some(limit) = input.number("limit", 1..=500)? {
        body.insert("limit".into(), json!(limit));
    }
    context.preflight()?;
    let result = with_namespace(
        context.resource_request(
            RawRequest::post(["workflows", "repair"]).json(Value::Object(body)),
        )?,
        &context.connection.namespace,
        None,
    );
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    let dry_run = result["dry_run"] == true;
    formatter::writeln_out(if dry_run {
        "<info>Bulk repair dry run</info>"
    } else {
        "<info>Bulk repair completed</info>"
    });
    write_namespace_line(&result);
    formatter::writeln_out(&format!("  Matched: {}", result["matched"]));
    if !dry_run {
        formatter::writeln_out(&format!("  Processed: {}", result["processed"]));
        formatter::writeln_out(&format!("  Repaired: {}", result["repaired"]));
        formatter::writeln_out(&format!("  Not needed: {}", result["not_needed"]));
        formatter::writeln_out(&format!("  Refused: {}", result["refused"]));
    }
    formatter::writeln_out(&format!("  Remaining: {}", result["remaining"]));
    if let Some(runs) = result["runs"].as_array() {
        for run in runs {
            let workflow_id = text_or(run.get("workflow_id"), "-");
            let outcome = text_or(run.get("outcome"), "-");
            let reason = run.get("reason").and_then(Value::as_str);
            match reason {
                Some(reason) => {
                    formatter::writeln_out(&format!("  - {workflow_id}: {outcome} ({reason})"))
                }
                None => formatter::writeln_out(&format!("  - {workflow_id}: {outcome}")),
            }
        }
    }
    Ok(0)
}

pub fn redrive(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let workflow_id = input.arg("workflow-id").unwrap_or_default();
    let run_id = input.arg("run-id").unwrap_or_default();
    let body = match input.opt("request-id").flatten() {
        Some(request_id) if !request_id.is_empty() => json!({"request_id": request_id}),
        _ => json!({}),
    };
    let result = post(
        context,
        &["workflows", workflow_id, "runs", run_id, "redrive"],
        body,
        &format!("/workflows/{workflow_id}/runs/{run_id}/redrive"),
    )?;
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    let or = |key: &str, default: &str| text_or(result.get(key), default);
    formatter::writeln_out("<info>Redrive requested</info>");
    formatter::writeln_out(&format!(
        "  Workflow ID: {}",
        or("workflow_id", workflow_id)
    ));
    write_namespace_line(&result);
    formatter::writeln_out(&format!(
        "  Source Run ID: {}",
        or("continued_from_run_id", run_id)
    ));
    formatter::writeln_out(&format!("  New Run ID: {}", or("run_id", "-")));
    formatter::writeln_out(&format!(
        "  Resume Step: {}",
        or("resume_step_sequence", "-")
    ));
    Ok(0)
}

fn post(context: &Context, segments: &[&str], body: Value, path: &str) -> Result<Value, CliError> {
    Ok(with_namespace(
        context.workflow_post(segments, body, path, None)?,
        &context.connection.namespace,
        None,
    ))
}

fn reason(input: &Input) -> Option<&str> {
    input.opt("reason").flatten()
}

fn reason_body(input: &Input) -> Value {
    cancel_body(reason(input), None)
}

/// The receipt terminate, archive and repair print.
fn command_result(context: &Context, title: &str, result: &Value) -> Result<i32, CliError> {
    if context.mode.machine_readable() {
        output::print_json(result);
        return Ok(0);
    }
    let field = |key: &str| text(result.get(key));
    formatter::writeln_out(&format!("<info>{title}</info>"));
    formatter::writeln_out(&format!("  Workflow ID: {}", field("workflow_id")));
    write_namespace_line(result);
    formatter::writeln_out(&format!("  Outcome: {}", field("outcome")));
    for (label, key) in [
        ("Command Status", "command_status"),
        ("Command ID", "command_id"),
    ] {
        if result.get(key).is_some_and(|value| !value.is_null()) {
            formatter::writeln_out(&format!("  {label}: {}", field(key)));
        }
    }
    Ok(0)
}

/// One workflow the batch selected, pinned to the run the list reported.
pub(crate) struct Target {
    pub(crate) workflow_id: String,
    pub(crate) run_id: Option<String>,
}

/// The visibility filters a batch selection takes: `--type`, `--status`
/// (checked against the Server's canonical values) and `--limit`.
pub(crate) struct Filters<'a> {
    pub(crate) workflow_type: Option<&'a str>,
    pub(crate) status: Option<&'a str>,
    pub(crate) limit: i64,
}

pub(crate) fn filters<'a>(input: &'a Input, info: &Value) -> Result<Filters<'a>, CliError> {
    let status = input
        .opt("status")
        .flatten()
        .filter(|value| !value.is_empty());
    if let Some(status) = status {
        compat::check_value(info, "list", "status", "--status", status)?;
    }
    let workflow_type = input
        .opt("type")
        .flatten()
        .filter(|value| !value.is_empty());
    let limit = input
        .number("limit", 1..=i64::MAX)?
        .ok_or_else(|| CliError::Invalid("--limit needs a number.".into()))?;
    Ok(Filters {
        workflow_type,
        status,
        limit,
    })
}

fn batch_cancel(context: &Context, input: &Input, query: &str) -> Result<i32, CliError> {
    let query = query.trim();
    if query.is_empty() {
        return Err(CliError::Invalid(
            "--all-matching must be a non-empty visibility query.".into(),
        ));
    }
    if input.opt("run-id").flatten().is_some() {
        return Err(CliError::Invalid(
            "--run-id cannot be combined with --all-matching.".into(),
        ));
    }
    let json_mode = context.mode.machine_readable();
    let skip_confirmation = input.flag("yes");
    if json_mode && !skip_confirmation {
        return Err(CliError::Invalid(
            "--yes is required when using --all-matching with --json.".into(),
        ));
    }
    let body = cancel_body(reason(input), cleanup_timeout(input)?);
    let info = context.preflight()?;
    let namespace = context.connection.namespace.clone();
    let Filters {
        workflow_type,
        status,
        limit,
    } = filters(input, &info)?;
    let targets = select(
        context,
        query,
        workflow_type,
        status,
        limit,
        "No workflows were cancelled.",
    )?;
    let summary_base = |targets: &[Target], results: Vec<Value>, failures: Vec<Value>| {
        let mut summary = Map::new();
        summary.insert("query".into(), json!(query));
        summary.insert("workflow_type".into(), json!(workflow_type));
        summary.insert("status".into(), json!(status));
        summary.insert("matched".into(), json!(targets.len()));
        summary.insert("cancelled".into(), json!(results.len()));
        summary.insert("failed".into(), json!(failures.len()));
        summary.insert(
            "workflow_ids".into(),
            Value::Array(
                targets
                    .iter()
                    .map(|target| json!(target.workflow_id))
                    .collect(),
            ),
        );
        summary.insert(
            "targets".into(),
            Value::Array(
                targets
                    .iter()
                    .map(|target| {
                        json!({
                            "workflow_id": target.workflow_id,
                            "run_id": target.run_id,
                            "namespace": namespace,
                        })
                    })
                    .collect(),
            ),
        );
        summary.insert("results".into(), Value::Array(results));
        summary.insert("failures".into(), Value::Array(failures));
        summary.insert("namespace".into(), json!(namespace));
        Value::Object(summary)
    };

    if targets.is_empty() {
        if json_mode {
            print_batch_json(&summary_base(&targets, Vec::new(), Vec::new()));
            return Ok(0);
        }
        formatter::writeln_out(&format!(
            "<comment>No workflows matched in namespace {}.</comment>",
            formatter::display_text(&namespace)
        ));
        return Ok(0);
    }

    if !skip_confirmation && !confirm(input, &cancel_question(targets.len(), query)) {
        formatter::writeln_out("<comment>Batch cancellation aborted.</comment>");
        return Ok(0);
    }

    let mut results = Vec::new();
    let mut failures = Vec::new();
    for target in &targets {
        let failure =
            |run_id: Option<&str>, reason: Option<&str>, message: &str, exit_code: i64| {
                json!({
                    "workflow_id": target.workflow_id,
                    "run_id": run_id,
                    "namespace": namespace,
                    "reason": reason,
                    "message": message,
                    "exit_code": exit_code,
                })
            };
        // Cancel only the selected run. The instance endpoint would cancel
        // whichever run is current at dispatch time.
        let Some(run_id) = target.run_id.as_deref() else {
            failures.push(failure(
                None,
                Some("run_id_unavailable"),
                "The workflow list did not report a run ID, so this workflow was not cancelled.",
                COMPATIBILITY_EXIT,
            ));
            continue;
        };
        let (outcome, _) = context.cancel(&target.workflow_id, Some(run_id), body.clone(), None);
        match outcome {
            Ok(result) => results.push(with_namespace(result, &namespace, None)),
            // A malformed success response stops the batch.
            Err(error @ CliError::Failure(_)) => return Err(error),
            Err(error) => {
                let reason = match &error {
                    CliError::Http { body, .. } => body
                        .as_ref()
                        .and_then(|body| body.get("reason"))
                        .and_then(Value::as_str)
                        .filter(|reason| !reason.is_empty())
                        .map(str::to_owned),
                    _ => None,
                };
                failures.push(failure(
                    Some(run_id),
                    reason.as_deref(),
                    error.message(),
                    i64::from(error.exit_code()),
                ));
            }
        }
    }

    let exit = if failures.is_empty() { 0 } else { 1 };
    let cancelled = results.len();
    let closed: Vec<String> = results
        .iter()
        .filter_map(|result| {
            let text = |key: &str| text(result.get(key));
            let message = formatter::display_text(without_cleanup(result)?);
            Some(format!(
                "<comment>  {} (run {}): {message}</comment>",
                text("workflow_id"),
                text("run_id")
            ))
        })
        .collect();
    let failed = failures.len();
    if json_mode {
        print_batch_json(&summary_base(&targets, results, failures));
        return Ok(exit);
    }
    formatter::writeln_out(&format!(
        "<info>Requested cancellation of {cancelled} workflow{}.</info>",
        if cancelled == 1 { "" } else { "s" }
    ));
    formatter::writeln_out(&format!(
        "  Namespace: {}",
        if namespace.trim().is_empty() {
            "-".to_string()
        } else {
            formatter::display_text(&namespace)
        }
    ));
    formatter::writeln_out(&format!("  Matched: {}", targets.len()));
    formatter::writeln_out(&format!("  Failed: {failed}"));
    for target in &targets {
        formatter::writeln_out(&format!(
            "  - {} (run {})",
            formatter::display_text(&target.workflow_id),
            formatter::display_text(target.run_id.as_deref().unwrap_or("unknown"))
        ));
    }
    for line in &closed {
        formatter::writeln_out(line);
    }
    for failure in &failures {
        let text = |key: &str| formatter::display_text(&fields::text(failure.get(key)));
        let run_id = failure
            .get("run_id")
            .and_then(Value::as_str)
            .map(formatter::display_text)
            .unwrap_or_else(|| "unknown".into());
        let reason = failure
            .get("reason")
            .and_then(Value::as_str)
            .map(|reason| format!(" [{}]", formatter::display_text(reason)))
            .unwrap_or_default();
        formatter::writeln_out(&format!(
            "<error>  {} (run {run_id}): {}{reason}</error>",
            text("workflow_id"),
            text("message"),
        ));
    }
    Ok(exit)
}

/// The batch summary: pretty JSON through the console
/// writer, so it is silenced by `-q` like other output.
fn print_batch_json(summary: &Value) {
    formatter::writeln_out(&formatter::escape(&output::encode_pretty(summary)));
}

/// At most `limit` workflows, each pinned to the
/// run its first listing reported. Visibility pages are not a snapshot, so a
/// workflow seen again keeps its first run. A page that adds nothing new, or
/// a repeated page token, stops selection before anything is cancelled.
pub(crate) fn select(
    context: &Context,
    query: &str,
    workflow_type: Option<&str>,
    status: Option<&str>,
    limit: i64,
    nothing_done: &str,
) -> Result<Vec<Target>, CliError> {
    let mut targets: Vec<Target> = Vec::new();
    let mut seen_workflows = HashSet::new();
    let mut seen_tokens = HashSet::new();
    let mut next_page_token: Option<String> = None;
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    loop {
        let matched_before = targets.len();
        let remaining = limit - targets.len();
        let page_size = BATCH_PAGE_SIZE.min(i64::try_from(remaining).unwrap_or(i64::MAX));
        let mut parameters = vec![("query".to_string(), query.to_string())];
        if let Some(workflow_type) = workflow_type {
            parameters.push(("workflow_type".into(), workflow_type.into()));
        }
        if let Some(status) = status {
            parameters.push(("status".into(), status.into()));
        }
        parameters.push(("page_size".into(), page_size.to_string()));
        if let Some(token) = &next_page_token {
            parameters.push(("next_page_token".into(), token.clone()));
        }
        let page = context.workflow_get(&["workflows"], &parameters, "/workflows")?;
        for workflow in fields::items(page.get("workflows")) {
            let Some(workflow_id) = fields::get(workflow, "workflow_id").and_then(Value::as_str)
            else {
                continue;
            };
            if !seen_workflows.insert(workflow_id.to_string()) {
                continue;
            }
            let run_id = fields::get(workflow, "run_id")
                .and_then(Value::as_str)
                .filter(|run_id| !run_id.is_empty())
                .map(str::to_owned);
            targets.push(Target {
                workflow_id: workflow_id.to_string(),
                run_id,
            });
            if targets.len() >= limit {
                break;
            }
        }
        next_page_token = page
            .get("next_page_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_owned);
        let Some(token) = next_page_token.clone().filter(|_| targets.len() < limit) else {
            break;
        };
        if seen_tokens.contains(&token) {
            return Err(CliError::Failure(
                format!("Stopped selecting workflows: the server returned the same page token twice. {nothing_done}"),
            ));
        }
        if targets.len() == matched_before {
            return Err(CliError::Failure(
                format!("Stopped selecting workflows: a page added no new workflows but the server reported more pages. {nothing_done}"),
            ));
        }
        seen_tokens.insert(token);
    }
    Ok(targets)
}

/// A confirmation: the question on stderr and one answer line from
/// stdin, also when stdin is a pipe. `-n`, `-q` or end of input mean no.
fn cancel_question(count: usize, query: &str) -> String {
    format!(
        "Ask {count} workflow{} matching [{}] to cancel? [y/N] ",
        if count == 1 { "" } else { "s" },
        formatter::escape(query)
    )
}

/// Ask `question` (console markup, already escaped) as asked for batch
/// confirmation: on stderr, with one answer line read from stdin.
pub(crate) fn confirm(input: &Input, question: &str) -> bool {
    if input.flag("no-interaction") || formatter::verbosity() != formatter::Verbosity::Normal {
        return false;
    }
    formatter::emit(
        formatter::Stream::Stderr,
        &formatter::format(question, formatter::decorated(formatter::Stream::Stderr)),
    );
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    if std::io::stdin().lock().read_line(&mut answer).unwrap_or(0) == 0 {
        return false;
    }
    answer
        .trim()
        .chars()
        .next()
        .is_some_and(|first| first.eq_ignore_ascii_case(&'y'))
}
