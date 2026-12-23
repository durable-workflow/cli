//! `debug workflow` and `watch workflow`: read-only diagnostics. Every poll is
//! one describe or debug request.

use crate::cli::Input;
use crate::client::Context;
use crate::commands::shared::{status_cell, text_or as or};
use crate::commands::workflow_run::is_terminal;
use crate::error::{exit, CliError};
use crate::{fields, formatter, output};
use serde_json::{json, Value};
use std::time::Duration;

fn out(line: &str) {
    formatter::writeln_out(line);
}

pub fn debug(context: &Context, input: &Input) -> Result<i32, CliError> {
    if input.arg("target").unwrap_or_default() != "workflow" {
        return Err(CliError::Invalid(
            "dw debug currently supports only: workflow.".into(),
        ));
    }
    let workflow_id = input.arg("workflow-id").unwrap_or_default();
    let run_id = input.opt("run-id").flatten().filter(|id| !id.is_empty());
    context.preflight()?;
    let result = match run_id {
        Some(run_id) => context.workflow_get(
            &["workflows", workflow_id, "runs", run_id, "debug"],
            &[],
            &format!("/workflows/{workflow_id}/runs/{run_id}/debug"),
        )?,
        None => context.workflow_get(
            &["workflows", workflow_id, "debug"],
            &[],
            &format!("/workflows/{workflow_id}/debug"),
        )?,
    };
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    render_debug(context, &result);
    Ok(0)
}

fn render_debug(context: &Context, result: &Value) {
    let execution = &result["execution"];
    let stats = &result["task_queue"]["stats"];
    out("<info>Workflow Debug</info>");
    out(&format!(
        "  Connection: {} namespace={} workflow={} run={}",
        formatter::display_text(&context.connection.server),
        formatter::display_text(&context.connection.namespace),
        or(result.get("workflow_id"), "-"),
        or(result.get("run_id"), "-"),
    ));
    out(&format!(
        "  Status: {} ({})",
        status_cell(fields::get(execution, "status")),
        status_cell(result.get("diagnostic_status")),
    ));
    out(&format!(
        "  Type: {}",
        or(fields::get(execution, "workflow_type"), "-")
    ));
    out(&format!(
        "  Task Queue: {}",
        or(fields::get(execution, "task_queue"), "-")
    ));
    out(&format!(
        "  Last Event: {}",
        event_label(fields::get(execution, "last_event"))
    ));
    out(&format!(
        "  Next Scheduled: {}",
        scheduled_label(fields::get(execution, "next_scheduled_event"))
    ));
    out("");
    let findings = fields::items(result.get("findings"));
    if !findings.is_empty() {
        out("Findings:");
        for finding in findings {
            out(&format!(
                "  [{}] {}: {}",
                formatter::display_text(
                    &fields::text_or(fields::get(finding, "severity"), "info").to_ascii_uppercase()
                ),
                or(fields::get(finding, "code"), "-"),
                or(fields::get(finding, "message"), "-"),
            ));
        }
        out("");
    }
    let failure = &result["latest_workflow_task_failure"];
    if failure.is_object() && !fields::is_true(execution.get("is_terminal")) {
        out("Last Failed Workflow Task:");
        out(&format!(
            "  {}: {}",
            or(fields::get(failure, "recorded_at"), "-"),
            or(fields::get(failure, "message"), "-"),
        ));
        if fields::is_true(failure.get("replay_blocked")) {
            out(&format!(
                "  Next step: run a worker whose code fits this history, then dw workflow:repair {}",
                or(result.get("workflow_id"), "-"),
            ));
        }
        out("");
    }
    out("Task Queue:");
    out(&format!(
        "  Backlog: {}",
        or(fields::get(stats, "approximate_backlog_count"), "0")
    ));
    out(&format!(
        "  Backlog Age: {}",
        or(fields::get(stats, "approximate_backlog_age"), "-")
    ));
    let count = |path: &str| fields::int(stats.pointer(path));
    out(&format!(
        "  Workflow Tasks: ready={} leased={} expired={}",
        count("/workflow_tasks/ready_count"),
        count("/workflow_tasks/leased_count"),
        count("/workflow_tasks/expired_lease_count"),
    ));
    out(&format!(
        "  Activity Tasks: ready={} leased={} expired={}",
        count("/activity_tasks/ready_count"),
        count("/activity_tasks/leased_count"),
        count("/activity_tasks/expired_lease_count"),
    ));
    out(&format!(
        "  Pollers: active={} stale={}",
        count("/pollers/active_count"),
        count("/pollers/stale_count"),
    ));
    out("");
    cancellation_cascade(result);
    pending_workflow_tasks(result.get("pending_workflow_tasks"));
    pending_activities(
        result.get("pending_activities"),
        fields::get(execution, "next_scheduled_event"),
    );
    recent_failures(result.get("recent_failures"));
}

fn event_label(event: Option<&Value>) -> String {
    let Some(event) = event.filter(|value| value.is_object()) else {
        return "-".into();
    };
    format!(
        "#{} {} at {}",
        or(fields::get(event, "sequence"), "-"),
        or(fields::get(event, "event_type"), "-"),
        or(fields::get(event, "timestamp"), "-"),
    )
}

fn scheduled_label(event: Option<&Value>) -> String {
    let Some(event) = event.filter(|value| value.is_object()) else {
        return "-".into();
    };
    let at = ["available_at", "lease_expires_at", "wait_deadline_at"]
        .into_iter()
        .find_map(|key| fields::get(event, key));
    format!(
        "{} {} at {}",
        or(fields::get(event, "task_type"), "task"),
        or(fields::get(event, "task_status"), "-"),
        or(at, "-"),
    )
}

fn cells(item: &Value, keys: &[&str]) -> Vec<String> {
    keys.iter()
        .map(|key| or(fields::get(item, key), "-"))
        .collect()
}

fn pending_workflow_tasks(tasks: Option<&Value>) {
    let tasks = fields::items(tasks);
    if tasks.is_empty() {
        out("Pending Workflow Tasks: none");
        out("");
        return;
    }
    let rows = tasks
        .iter()
        .map(|task| {
            let mut row = cells(
                task,
                &["task_id", "status", "lease_owner", "lease_expires_at"],
            );
            row.push(
                if fields::is_true(task.get("lease_expired")) {
                    "expired"
                } else {
                    "-"
                }
                .into(),
            );
            row
        })
        .collect::<Vec<_>>();
    out("Pending Workflow Tasks:");
    out(&output::render_table(
        &["Task ID", "Status", "Lease Owner", "Lease Expires", "State"],
        &rows,
    ));
    out("");
}

fn pending_activities(activities: Option<&Value>, next: Option<&Value>) {
    let activities = fields::items(activities);
    if activities.is_empty() {
        out("Pending Activities: none");
        out("");
        return;
    }
    let retries = activities
        .iter()
        .filter_map(|activity| retry_line(activity, next))
        .collect::<Vec<_>>();
    let rows = activities
        .iter()
        .map(|activity| {
            let attempt = &activity["current_attempt"];
            let mut row = cells(
                activity,
                &["activity_execution_id", "activity_type", "status"],
            );
            row.extend(cells(attempt, &["lease_owner", "lease_expires_at"]));
            row
        })
        .collect::<Vec<_>>();
    out("Pending Activities:");
    out(&output::render_table(
        &[
            "Activity ID",
            "Type",
            "Status",
            "Lease Owner",
            "Lease Expires",
        ],
        &rows,
    ));
    for retry in retries {
        out(&retry);
    }
    out("");
}

/// An activity between two attempts looks idle, so say that its last attempt
/// failed and when the Server offers the next one.
fn retry_line(activity: &Value, next: Option<&Value>) -> Option<String> {
    if let Some(failure) = super::workflow_run::last_failure(activity) {
        let kind = or(fields::get(activity, "activity_type"), "-");
        return Some(format!("  {kind}: {failure}."));
    }
    let attempt = fields::get(activity, "current_attempt")?;
    if fields::get(activity, "status") != Some(&json!("pending"))
        || fields::get(attempt, "status") != Some(&json!("failed"))
    {
        return None;
    }
    let due = next
        .filter(|next| fields::get(next, "task_type") == Some(&json!("activity")))
        .and_then(|next| fields::get(next, "available_at"))
        .map(|at| format!(" at {}", or(Some(at), "-")))
        .unwrap_or_default();
    Some(format!(
        "  {} failed on attempt {} and will be tried again{due}.",
        or(fields::get(activity, "activity_type"), "-"),
        or(fields::get(attempt, "attempt_number"), "-"),
    ))
}

fn recent_failures(failures: Option<&Value>) {
    let failures = fields::items(failures);
    if failures.is_empty() {
        out("Recent Failures: none");
        return;
    }
    let rows = failures
        .iter()
        .map(|failure| cells(failure, &["exception_class", "message", "created_at"]))
        .collect::<Vec<_>>();
    out("Recent Failures:");
    out(&output::render_table(
        &["Exception", "Message", "Created"],
        &rows,
    ));
}

/// Recorded evidence only, never an
/// inferred callback exit or renewed deadline.
fn cancellation_cascade(diagnostics: &Value) {
    if diagnostics.get("cancellation_cascade_supported").is_none()
        && diagnostics.get("cancellation_cascade").is_none()
    {
        return;
    }
    out("Cancellation Cascade:");
    let Some(view) = diagnostics
        .get("cancellation_cascade")
        .filter(|value| value.is_object())
    else {
        out(
            if diagnostics.get("cancellation_cascade_supported") == Some(&Value::Bool(true)) {
                "  No cooperative cancellation request for this run."
            } else {
                "  Unavailable with this Server runtime."
            },
        );
        out("");
        return;
    };
    if fields::get(view, "schema").and_then(Value::as_str)
        != Some("durable-workflow.cancellation-cascade/v1")
    {
        out("  Unrecognized cascade schema. Use --output=json to inspect the response.");
        out("");
        return;
    }
    let get = |value: &Value, key: &str| fields::get(value, key).cloned().unwrap_or(Value::Null);
    let root = &view["root"];
    let requester = &root["requester"];
    line("  Root request: %s", &[get(root, "root_request_id")]);
    line(
        "  Root workflow: %s run=%s",
        &[
            get(root, "root_workflow_instance_id"),
            get(root, "root_workflow_run_id"),
        ],
    );
    line(
        "  Original request: %s deadline=%s",
        &[get(root, "requested_at"), get(root, "cleanup_deadline_at")],
    );
    let requester_name = fields::get(requester, "label")
        .or_else(|| fields::get(requester, "id"))
        .cloned()
        .unwrap_or(Value::Null);
    line(
        "  Reason: %s source=%s requester=%s",
        &[get(root, "reason"), get(root, "source"), requester_name],
    );
    line(
        "  Evidence: %s%s",
        &[
            json!(
                if fields::get(view, "inspection_complete") == Some(&Value::Bool(true)) {
                    "complete"
                } else {
                    "partial"
                }
            ),
            json!(
                if fields::get(view, "truncated") == Some(&Value::Bool(true)) {
                    " (inspection limits reached)"
                } else {
                    ""
                }
            ),
        ],
    );
    let selected = get(view, "selected_run_id");
    for run in fields::items(view.get("runs")) {
        let request = &run["request"];
        let delivery = &run["delivery"];
        let cleanup = &run["cleanup"];
        let run_id = get(run, "run_id");
        line(
            "  Run %s%s: %s workflow=%s phase=%s status=%s",
            &[
                run_id.clone(),
                json!(if run_id == selected {
                    " [selected]"
                } else {
                    ""
                }),
                get(run, "workflow_type"),
                get(run, "workflow_id"),
                get(run, "lifecycle"),
                get(run, "projected_status"),
            ],
        );
        line(
            "    Request: %s parent=%s budget=%s deadline=%s",
            &[
                get(request, "request_id"),
                get(request, "parent_request_id"),
                json!(budget(run, root)),
                get(request, "cleanup_deadline_at"),
            ],
        );
        line(
            "    Delivery: event=%s sequence=%s span=%s kind=%s",
            &[
                get(delivery, "history_event_id"),
                get(delivery, "sequence"),
                get(delivery, "sequence_span"),
                get(delivery, "call_kind"),
            ],
        );
        line(
            "    Cleanup: %s finished=%s terminal=%s event=%s",
            &[
                get(cleanup, "outcome"),
                get(cleanup, "finished_at"),
                get(run, "terminal_event_type"),
                get(run, "terminal_history_event_id"),
            ],
        );
        for stop in fields::items(run.get("activity_stops")) {
            line(
                "    Activity %s (%s, %s): callback=%s fence=%s stop=%s source=%s",
                &[
                    get(stop, "activity_execution_id"),
                    get(stop, "activity_type"),
                    get(stop, "execution_mode"),
                    get(stop, "callback_state"),
                    get(stop, "fence_history_event_id"),
                    get(stop, "stop_history_event_id"),
                    get(stop, "evidence_source"),
                ],
            );
            line(
                "      Attempt: %s acknowledged=%s after_deadline=%s",
                &[
                    get(stop, "activity_attempt_id"),
                    get(stop, "acknowledged_at"),
                    get(stop, "received_after_deadline"),
                ],
            );
        }
        for recovery in fields::items(run.get("cleanup_recovery")) {
            let attempt = &recovery["attempt"];
            line(
                "    Cleanup recovery: activity=%s event=%s at=%s",
                &[
                    get(recovery, "activity_execution_id"),
                    get(recovery, "history_event_id"),
                    get(recovery, "recorded_at"),
                ],
            );
            line(
                "      %s attempt=%s owner=%s -> %s attempt=%s owner=%s callback=%s",
                &[
                    get(attempt, "original_workflow_task_id"),
                    get(attempt, "original_workflow_task_attempt"),
                    get(attempt, "original_lease_owner"),
                    get(attempt, "workflow_task_id"),
                    get(attempt, "workflow_task_attempt"),
                    get(attempt, "lease_owner"),
                    get(attempt, "callback_stop_state"),
                ],
            );
        }
        for propagation in fields::items(run.get("child_propagation")) {
            line(
                "    Child %s: policy=%s outcome=%s rejection=%s event=%s terminal=%s",
                &[
                    get(propagation, "child_run_id"),
                    get(propagation, "policy"),
                    get(propagation, "request_outcome"),
                    get(propagation, "rejection_reason"),
                    get(propagation, "history_event_id"),
                    get(propagation, "child_terminal_history_event_id"),
                ],
            );
        }
    }
    for edge in fields::items(view.get("edges")) {
        line(
            "  Relation: %s -> %s kind=%s state=%s",
            &[
                get(edge, "parent_run_id"),
                get(edge, "child_run_id"),
                get(edge, "kind"),
                get(edge, "reference_state"),
            ],
        );
    }
    for finding in fields::items(view.get("findings")) {
        line(
            "  Finding [%s] run=%s: %s",
            &[
                get(finding, "code"),
                get(finding, "run_id"),
                get(finding, "message"),
            ],
        );
    }
    out("");
}

fn budget(run: &Value, root: &Value) -> &'static str {
    let request = &run["request"];
    if !request.is_object() || !root.is_object() {
        return "unverified";
    }
    if fields::get(run, "same_root_budget") == Some(&Value::Bool(true)) {
        return "original root";
    }
    let root_id = |value: &Value| {
        fields::get(value, "root_request_id")
            .cloned()
            .unwrap_or(Value::Null)
    };
    if root_id(request) != root_id(root) {
        "independent root"
    } else {
        "conflict or unverified"
    }
}

/// Fills each `%s` with a value.
fn line(format: &str, values: &[Value]) {
    let mut parts = format.split("%s");
    let mut text = parts.next().unwrap_or_default().to_string();
    for (part, value) in parts.zip(values) {
        text.push_str(&scalar(Some(value)));
        text.push_str(part);
    }
    out(&text);
}

/// The fields whose changes `watch` reports.
const TRACKED_FIELDS: [&str; 9] = [
    "status",
    "status_bucket",
    "is_terminal",
    "closed_at",
    "closed_reason",
    "wait_kind",
    "wait_reason",
    "last_progress_at",
    "output",
];

pub fn watch(context: &Context, input: &Input) -> Result<i32, CliError> {
    let resource = input.arg("resource").unwrap_or_default();
    if resource != "workflow" {
        return Err(CliError::Invalid(format!(
            "Unsupported watch resource [{resource}]; supported resources: workflow."
        )));
    }
    let workflow_id = input.arg("id").unwrap_or_default();
    let run_id = input.opt("run-id").flatten();
    let interval = input.number("interval", 0..=i64::MAX)?.unwrap_or(2);
    let max_polls = input.number("max-polls", 1..=i64::MAX)?;
    context.preflight()?;
    let fetch = || match run_id {
        Some(run_id) => context.workflow_get(
            &["workflows", workflow_id, "runs", run_id],
            &[],
            &format!("/workflows/{workflow_id}/runs/{run_id}"),
        ),
        None => context.workflow_get(
            &["workflows", workflow_id],
            &[],
            &format!("/workflows/{workflow_id}"),
        ),
    };
    let mut polls: i64 = 1;
    let mut result = fetch()?;
    out(&format!(
        "<comment>Watching workflow {}{} (status: {})</comment>",
        formatter::display_text(workflow_id),
        run_id
            .map(|run_id| format!(" run {}", formatter::display_text(run_id)))
            .unwrap_or_default(),
        scalar(result.get("status")),
    ));
    loop {
        if is_terminal(&result) {
            out(&format!(
                "Terminal state reached: {}",
                scalar(result.get("status"))
            ));
            return Ok(terminal_exit_code(&result));
        }
        if max_polls.is_some_and(|max| polls >= max) {
            out(&format!(
                "<error>Watch stopped after {polls} poll{} before terminal state.</error>",
                if polls == 1 { "" } else { "s" }
            ));
            return Ok(exit::TIMEOUT);
        }
        if interval > 0 {
            std::thread::sleep(Duration::from_secs(
                u64::try_from(interval).unwrap_or(u64::MAX),
            ));
        }
        let previous = result;
        result = fetch()?;
        polls += 1;
        let changes = TRACKED_FIELDS
            .into_iter()
            .filter_map(|field| {
                let before = previous.get(field).cloned().unwrap_or(Value::Null);
                let after = result.get(field).cloned().unwrap_or(Value::Null);
                (before != after).then_some((field, before, after))
            })
            .collect::<Vec<_>>();
        if !changes.is_empty() {
            out(&format!("<info>Change #{polls}</info>"));
            for (field, before, after) in changes {
                out(&format!(
                    "  {field}: {} -> {}",
                    scalar(Some(&before)),
                    scalar(Some(&after))
                ));
            }
        }
    }
}

fn terminal_exit_code(result: &Value) -> i32 {
    let completed = |key: &str| result.get(key).and_then(Value::as_str) == Some("completed");
    if completed("status_bucket") || completed("status") {
        exit::SUCCESS
    } else {
        exit::FAILURE
    }
}

/// A value on one line, `-` when there is none.
fn scalar(value: Option<&Value>) -> String {
    or(value.filter(|value| **value != ""), "-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_activity_between_attempts_shows_its_retry() {
        let mut activity = json!({
            "activity_type": "orders.charge",
            "status": "pending",
            "current_attempt": {"attempt_number": 2, "status": "failed"},
        });
        let next = json!({"task_type": "activity", "available_at": "2026-12-22T20:29:53Z"});
        assert_eq!(
            retry_line(&activity, Some(&next)).unwrap(),
            "  orders.charge failed on attempt 2 and will be tried again at 2026-12-22T20:29:53Z."
        );
        assert_eq!(
            retry_line(&activity, Some(&json!({"task_type": "timer"}))).unwrap(),
            "  orders.charge failed on attempt 2 and will be tried again."
        );
        activity["current_attempt"]["status"] = json!("running");
        assert_eq!(retry_line(&activity, None), None);
        activity["last_failure"] = json!({"attempt": 50, "message": "card service is down", "next_attempt_at": "2026-12-22T20:31:33Z"});
        assert_eq!(
            retry_line(&activity, None).unwrap(),
            "  orders.charge: attempt 50 failed: card service is down (next attempt at 2026-12-22T20:31:33Z)."
        );
    }
}
