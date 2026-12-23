//! `task-queue:*` through the published SDK transport. Drain, promote and
//! resume, and the activity dispatch pause and resume, are one request each;
//! a redirect is refused and a lost response is never submitted again.

use crate::cli::Input;
use crate::client::Context;
use crate::commands::shared::{
    shown, status_cell, text, text_or, with_namespace, write_namespace_line, yes_no,
};
use crate::error::CliError;
use crate::{fields, formatter, output};
use durable_workflow::RawRequest;
use serde_json::{json, Value};

pub fn list(context: &Context, _input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let result = with_namespace(
        context.resource_request(RawRequest::get(["task-queues"]))?,
        &context.connection.namespace,
        Some("task_queues"),
    );
    if context.mode.machine_readable() {
        output::print_json_list(context.mode, &result, "task_queues");
        return Ok(0);
    }
    let namespace = text(result.get("namespace"));
    let queues = fields::items(result.get("task_queues"));
    if queues.is_empty() {
        formatter::writeln_out(&format!(
            "<comment>No task queues found in namespace {namespace}.</comment>"
        ));
        return Ok(0);
    }
    formatter::writeln_out(&format!("Namespace: {namespace}"));
    let dispatch_column = queues
        .iter()
        .any(|queue| reported_dispatch(queue).is_some());
    let rows = queues
        .iter()
        .map(|queue| {
            let mut row = vec![
                text(fields::get(queue, "name")),
                admission_cell(queue, "workflow_tasks"),
                admission_cell(queue, "activity_tasks"),
                admission_cell(queue, "query_tasks"),
            ];
            if dispatch_column {
                row.push(match reported_dispatch(queue) {
                    Some(dispatch) => output::format_status(&dispatch_state(Some(dispatch))),
                    None => "-".into(),
                });
            }
            row
        })
        .collect::<Vec<_>>();
    let mut headers = vec![
        "Task Queue",
        "Workflow Admission",
        "Activity Admission",
        "Query Admission",
    ];
    if dispatch_column {
        headers.push("Activity Dispatch");
    }
    formatter::writeln_out(&output::render_table(&headers, &rows));
    Ok(0)
}

/// The first of `keys` that is set.
fn first<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| fields::get(value, key))
}

fn admission_cell(queue: &Value, kind: &str) -> String {
    output::format_status(&formatter::display_text(&admission_status(queue, kind)))
}

fn admission_status(queue: &Value, kind: &str) -> String {
    let entry = &queue["admission"][kind];
    let status = fields::text_or(entry.get("status"), "-");
    if kind == "query_tasks" {
        return match first(entry, &["remaining_pending_capacity"]) {
            None => status,
            Some(remaining) => format!("{status} ({} left)", fields::text(Some(remaining))),
        };
    }
    let mut details = Vec::new();
    let remaining = first(
        entry,
        &[
            "server_remaining_active_lease_capacity",
            "remaining_server_capacity",
            "available_slot_count",
        ],
    );
    if let Some(remaining) = remaining {
        details.push(format!("{} leases left", fields::text(Some(remaining))));
    }
    for (key, template) in [
        (
            "server_remaining_namespace_active_lease_capacity",
            " namespace leases left",
        ),
        ("server_remaining_dispatch_capacity", "/min left"),
        (
            "server_remaining_namespace_dispatch_capacity",
            " namespace/min left",
        ),
    ] {
        if let Some(value) = first(entry, &[key]) {
            details.push(format!("{}{template}", fields::text(Some(value))));
        }
    }
    let group = fields::scalar(entry.get("server_dispatch_budget_group"));
    let group_remaining = first(entry, &["server_remaining_budget_group_dispatch_capacity"]);
    if let Some(group) = group {
        let mut detail = format!("group {group}");
        if let Some(remaining) = group_remaining {
            detail.push_str(&format!(" {}/min left", fields::text(Some(remaining))));
        }
        details.push(detail);
    } else if let Some(remaining) = group_remaining {
        details.push(format!("{} group/min left", fields::text(Some(remaining))));
    }
    if details.is_empty() {
        status
    } else {
        format!("{status} ({})", details.join(", "))
    }
}

pub fn describe(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let task_queue = input.arg("task-queue").unwrap_or_default();
    let result = with_namespace(
        context.resource_request(RawRequest::get(["task-queues", task_queue]))?,
        &context.connection.namespace,
        None,
    );
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    let mut lines = vec![
        format!(
            "<info>Task Queue: {}</info>",
            text(fields::get(&result, "name"))
        ),
        format!("Namespace: {}", text(result.get("namespace"))),
        String::new(),
        "Stats:".into(),
    ];
    let stats = &result["stats"];
    let stat = |path: &str, default: &str| text_or(stats.pointer(path), default);
    for (label, path, default) in [
        ("Backlog", "/approximate_backlog_count", "0"),
        ("Backlog Age", "/approximate_backlog_age", "-"),
        ("Workflow Ready", "/workflow_tasks/ready_count", "0"),
        ("Workflow Leased", "/workflow_tasks/leased_count", "0"),
        (
            "Workflow Expired Leases",
            "/workflow_tasks/expired_lease_count",
            "0",
        ),
        ("Activity Ready", "/activity_tasks/ready_count", "0"),
        ("Activity Leased", "/activity_tasks/leased_count", "0"),
        (
            "Activity Expired Leases",
            "/activity_tasks/expired_lease_count",
            "0",
        ),
    ] {
        lines.push(format!("  {label}: {}", stat(path, default)));
    }
    lines.push(format!(
        "  Pollers: active={} stale={}",
        stat("/pollers/active_count", "0"),
        stat("/pollers/stale_count", "0"),
    ));
    lines.push(String::new());
    if let Some(dispatch) = reported_dispatch(&result) {
        lines.push(format!(
            "Activity Dispatch: {}",
            output::format_status(&dispatch_state(Some(dispatch)))
        ));
        lines.extend(
            dispatch_detail_lines(Some(dispatch))
                .into_iter()
                .map(|line| format!("  {line}")),
        );
        lines.push(String::new());
    }
    for line in lines {
        formatter::writeln_out(&line);
    }

    if let Some(admission) = fields::get(&result, "admission") {
        formatter::writeln_out("Admission:");
        let rows = [
            ("Workflow Tasks", "workflow_tasks", false),
            ("Activity Tasks", "activity_tasks", false),
            ("Query Tasks", "query_tasks", true),
        ]
        .into_iter()
        .map(|(label, kind, query)| admission_row(label, &admission[kind], query))
        .collect::<Vec<_>>();
        formatter::writeln_out(&output::render_table(
            &["Kind", "Status", "Capacity", "Dispatch", "Source"],
            &rows,
        ));
        formatter::writeln_out("");
    }

    let leases = fields::items(result.get("current_leases"));
    if !leases.is_empty() {
        let mut rows = Vec::new();
        for lease in leases {
            let expired = fields::is_true(lease.get("is_expired"));
            rows.push(vec![
                text_or(fields::get(lease, "task_id"), "-"),
                text_or(fields::get(lease, "task_type"), "-"),
                text_or(fields::get(lease, "workflow_id"), "-"),
                text_or(fields::get(lease, "lease_owner"), "-"),
                text_or(fields::get(lease, "lease_expires_at"), "-"),
                output::format_status(if expired { "EXPIRED" } else { "active" }),
            ]);
        }
        formatter::writeln_out("Current Leases:");
        formatter::writeln_out(&output::render_table(
            &[
                "Task ID",
                "Type",
                "Workflow ID",
                "Lease Owner",
                "Lease Expires",
                "State",
            ],
            &rows,
        ));
        formatter::writeln_out("");
    }

    let pollers = fields::items(result.get("pollers"));
    if pollers.is_empty() {
        formatter::writeln_out("<comment>No active pollers.</comment>");
        return Ok(0);
    }
    let rows = pollers
        .iter()
        .map(|poller| {
            vec![
                text_or(fields::get(poller, "worker_id"), "-"),
                text_or(fields::get(poller, "runtime"), "-"),
                text_or(fields::get(poller, "build_id"), "-"),
                text_or(fields::get(poller, "last_heartbeat_at"), "-"),
                status_cell(fields::get(poller, "status")),
            ]
        })
        .collect::<Vec<_>>();
    formatter::writeln_out("Pollers:");
    formatter::writeln_out(&output::render_table(
        &[
            "Worker ID",
            "Runtime",
            "Build ID",
            "Last Heartbeat",
            "Status",
        ],
        &rows,
    ));
    Ok(0)
}

fn dash(value: Option<&Value>) -> String {
    fields::text_or(value, "-")
}

fn admission_row(label: &str, entry: &Value, query_tasks: bool) -> Vec<String> {
    let get = |key: &str| fields::get(entry, key);
    let mut capacity = Vec::new();
    let mut dispatch = Vec::new();
    let mut source = get("budget_source");
    if query_tasks {
        let (pending, limit) = (
            get("approximate_pending_count"),
            get("max_pending_per_queue"),
        );
        if pending.is_some() || limit.is_some() {
            capacity.push(format!("pending {}/{}", dash(pending), dash(limit)));
        }
        if let Some(remaining) = get("remaining_pending_capacity") {
            capacity.push(format!("remaining {}", fields::text(Some(remaining))));
        }
        if let Some(supported) = get("lock_supported") {
            capacity.push(format!("lock {}", yes_no(Some(supported))));
        }
    } else {
        let active = first(
            entry,
            &[
                "server_active_lease_count",
                "active_lease_count",
                "leased_count",
            ],
        );
        let limit = first(
            entry,
            &[
                "server_max_active_leases_per_queue",
                "server_limit",
                "configured_slot_count",
            ],
        );
        if active.is_some() || limit.is_some() {
            capacity.push(format!("active {}/{}", dash(active), dash(limit)));
        }
        if let Some(remaining) = first(entry, &["server_remaining_active_lease_capacity"])
            .or_else(|| get("remaining_server_capacity"))
            .or_else(|| get("available_slot_count"))
        {
            capacity.push(format!("remaining {}", fields::text(Some(remaining))));
        }
        let (namespace_active, namespace_limit) = (
            get("server_namespace_active_lease_count"),
            get("server_max_active_leases_per_namespace"),
        );
        if namespace_active.is_some() || namespace_limit.is_some() {
            capacity.push(format!(
                "namespace active {}/{}",
                dash(namespace_active),
                dash(namespace_limit)
            ));
        }
        if let Some(remaining) = get("server_remaining_namespace_active_lease_capacity") {
            capacity.push(format!(
                "namespace remaining {}",
                fields::text(Some(remaining))
            ));
        }
        let (count, limit) = (
            get("server_dispatch_count_this_minute"),
            get("server_max_dispatches_per_minute"),
        );
        if count.is_some() || limit.is_some() {
            dispatch.push(format!("dispatch {}/{}/min", dash(count), dash(limit)));
        }
        if let Some(remaining) = get("server_remaining_dispatch_capacity") {
            dispatch.push(format!(
                "dispatch remaining {}",
                fields::text(Some(remaining))
            ));
        }
        let (count, limit) = (
            get("server_namespace_dispatch_count_this_minute"),
            get("server_max_dispatches_per_minute_per_namespace"),
        );
        if count.is_some() || limit.is_some() {
            dispatch.push(format!(
                "namespace dispatch {}/{}/min",
                dash(count),
                dash(limit)
            ));
        }
        if let Some(remaining) = get("server_remaining_namespace_dispatch_capacity") {
            dispatch.push(format!(
                "namespace dispatch remaining {}",
                fields::text(Some(remaining))
            ));
        }
        let group = fields::scalar(get("server_dispatch_budget_group"));
        let (count, limit) = (
            get("server_budget_group_dispatch_count_this_minute"),
            get("server_max_dispatches_per_minute_per_budget_group"),
        );
        if count.is_some() || limit.is_some() {
            dispatch.push(match group {
                Some(group) => format!("group {group} {}/{}/min", dash(count), dash(limit)),
                None => format!("group {}/{}/min", dash(count), dash(limit)),
            });
        } else if let Some(group) = group {
            dispatch.push(format!("group {group}"));
        }
        if let Some(remaining) = get("server_remaining_budget_group_dispatch_capacity") {
            dispatch.push(format!("group remaining {}", fields::text(Some(remaining))));
        }
        if first(
            entry,
            &["server_max_active_leases_per_queue", "server_limit"],
        )
        .is_some()
            || get("server_max_active_leases_per_namespace").is_some()
            || get("server_max_dispatches_per_minute").is_some()
            || get("server_max_dispatches_per_minute_per_namespace").is_some()
            || get("server_max_dispatches_per_minute_per_budget_group").is_some()
        {
            source = get("server_budget_source").or(source);
        }
    }
    let joined = |parts: Vec<String>| {
        if parts.is_empty() {
            "-".to_string()
        } else {
            formatter::display_text(&parts.join("; "))
        }
    };
    vec![
        label.into(),
        status_cell(entry.get("status")),
        joined(capacity),
        joined(dispatch),
        text_or(source, "-"),
    ]
}

pub fn build_ids(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let task_queue = input.arg("task-queue").unwrap_or_default();
    let result = with_namespace(
        context.resource_request(RawRequest::get(["task-queues", task_queue, "build-ids"]))?,
        &context.connection.namespace,
        None,
    );
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    let shown_queue = text_or(result.get("task_queue"), task_queue);
    formatter::writeln_out(&format!("<info>Task Queue: {shown_queue}</info>"));
    formatter::writeln_out(&format!("Namespace: {}", text(result.get("namespace"))));
    if let Some(stale) = fields::get(&result, "stale_after_seconds") {
        formatter::writeln_out(&format!("Stale threshold: {}s", text(Some(stale))));
    }
    formatter::writeln_out("");
    let build_ids = fields::items(result.get("build_ids"));
    if build_ids.is_empty() {
        formatter::writeln_out("<comment>No workers have registered on this task queue.</comment>");
        return Ok(0);
    }
    let mut rows = Vec::new();
    for entry in build_ids {
        let field = |name: &str, default: &str| text_or(fields::get(entry, name), default);
        rows.push(vec![
            build_id_label(entry.get("build_id")),
            status_cell(fields::get(entry, "rollout_status")),
            field("active_worker_count", "0"),
            field("draining_worker_count", "0"),
            field("stale_worker_count", "0"),
            field("total_worker_count", "0"),
            if fields::get(entry, "new_start_selected") == Some(&Value::Bool(true)) {
                "yes".into()
            } else {
                "-".into()
            },
            field("promoted_at", "-"),
            fingerprint_conflicts(&entry["workflow_definition_fingerprint_conflicts"]),
            join_list(entry.get("runtimes")),
            join_list(entry.get("sdk_versions")),
            field("last_heartbeat_at", "-"),
            field("first_seen_at", "-"),
        ]);
    }
    formatter::writeln_out(&output::render_table(
        &[
            "Build ID",
            "Rollout",
            "Active",
            "Draining",
            "Stale",
            "Total",
            "New Starts",
            "Promoted At",
            "Definition Conflicts",
            "Runtimes",
            "SDK Versions",
            "Last Heartbeat",
            "First Seen",
        ],
        &rows,
    ));
    Ok(0)
}

fn build_id_label(value: Option<&Value>) -> String {
    match fields::scalar(value) {
        Some(id) => formatter::display_text(&id),
        None => "(unversioned)".into(),
    }
}

/// `type:count` for each workflow type with several definitions.
fn fingerprint_conflicts(conflicts: &Value) -> String {
    let shown: Vec<String> = fields::items(Some(conflicts))
        .iter()
        .map(|conflict| {
            format!(
                "{}:{}",
                text_or(conflict.get("workflow_type"), "-"),
                fields::int(conflict.get("fingerprint_count"))
            )
        })
        .collect();
    or_dash(shown.join(", "))
}

fn join_list(value: Option<&Value>) -> String {
    or_dash(formatter::display_text(&fields::joined(value)))
}

fn or_dash(text: String) -> String {
    if text.is_empty() {
        "-".into()
    } else {
        text
    }
}

pub fn drain(context: &Context, input: &Input) -> Result<i32, CliError> {
    build_id_change(
        context,
        input,
        "drain",
        "Drained",
        Some(("drained_at", "Drained at")),
        "Workers registered under this build_id will keep running their in-flight work but stop claiming new tasks. Use <info>dw task-queue:resume</info> to undo this.",
    )
}

pub fn promote(context: &Context, input: &Input) -> Result<i32, CliError> {
    build_id_change(
        context,
        input,
        "promote",
        "Promoted",
        Some(("promoted_at", "Promoted at")),
        "Fresh workflow starts now pin to this build_id. Existing runs keep their current compatibility marker and continue routing to compatible workers.",
    )
}

pub fn resume(context: &Context, input: &Input) -> Result<i32, CliError> {
    build_id_change(
        context,
        input,
        "resume",
        "Resumed",
        None,
        "The cohort is marked active again. Workers that were flagged as draining have been flipped back to active and will resume claiming new tasks.",
    )
}

/// One drain, promote or resume request for a build_id cohort.
fn build_id_change(
    context: &Context,
    input: &Input,
    action: &str,
    done: &str,
    timestamp: Option<(&str, &str)>,
    closing: &str,
) -> Result<i32, CliError> {
    let task_queue = input.arg("task-queue").unwrap_or_default();
    let build_id = match target_build_id(input) {
        Ok(build_id) => build_id,
        Err(message) => return Ok(crate::command_usage_error(&input.command, message)),
    };
    context.preflight()?;
    let result = with_namespace(
        context.resource_request(
            RawRequest::post(["task-queues", task_queue, "build-ids", action])
                .json(json!({ "build_id": build_id })),
        )?,
        &context.connection.namespace,
        None,
    );
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    let sent = build_id.map(|id| json!(id));
    let shown_build = build_id_label(fields::get(&result, "build_id").or(sent.as_ref()));
    let shown_queue = text_or(result.get("task_queue"), task_queue);
    formatter::writeln_out(&format!(
        "<info>{done} build_id {} on task queue {shown_queue}.</info>",
        shown_build
    ));
    write_namespace_line(&result);
    if let Some((key, label)) = timestamp {
        if let Some(at) = fields::get(&result, key) {
            formatter::writeln_out(&format!("{label}: {}", text(Some(at))));
        }
    }
    formatter::writeln_out("");
    formatter::writeln_out(closing);
    Ok(0)
}

/// A build_id, or `None` for the unversioned cohort.
fn target_build_id(input: &Input) -> Result<Option<&str>, &'static str> {
    let unversioned = input.flag("unversioned");
    let build_id = input.opt("build-id").flatten().filter(|id| !id.is_empty());
    match (unversioned, build_id) {
        (true, Some(_)) => Err("--unversioned cannot be combined with --build-id. Choose one."),
        (true, None) => Ok(None),
        (false, Some(id)) => Ok(Some(id)),
        (false, None) => Err("One of --build-id <value> or --unversioned is required."),
    }
}

/// `task-queue:activity-dispatch`: one read of the queue's pause state.
pub fn activity_dispatch(context: &Context, input: &Input) -> Result<i32, CliError> {
    activity_dispatch_request(context, input, None)
}

/// `task-queue:pause-activities`: one pause request, never resent.
pub fn pause_activities(context: &Context, input: &Input) -> Result<i32, CliError> {
    activity_dispatch_request(context, input, Some("pause"))
}

/// `task-queue:resume-activities`: one resume request, never resent.
pub fn resume_activities(context: &Context, input: &Input) -> Result<i32, CliError> {
    activity_dispatch_request(context, input, Some("resume"))
}

fn activity_dispatch_request(
    context: &Context,
    input: &Input,
    action: Option<&str>,
) -> Result<i32, CliError> {
    let task_queue = input.arg("task-queue").unwrap_or_default();
    // The Server validates the reason (at most 1000 characters, else 422);
    // an empty one is no reason.
    let reason = match action {
        Some("pause") => input.opt_str("reason"),
        _ => None,
    };
    context.preflight()?;
    let request = match action {
        None => RawRequest::get(["task-queues", task_queue, "activity-dispatch"]),
        Some(action) => {
            let body = match reason {
                Some(reason) => json!({ "reason": reason }),
                None => json!({}),
            };
            RawRequest::post(["task-queues", task_queue, "activity-dispatch", action]).json(body)
        }
    };
    let result = with_namespace(
        context.resource_request(request)?,
        &context.connection.namespace,
        None,
    );
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    let shown_queue = text_or(result.get("task_queue"), task_queue);
    let dispatch = fields::get(&result, "activity_dispatch");
    let outcome = fields::get(&result, "outcome").and_then(Value::as_str);
    let state = dispatch_state(dispatch);
    let headline = match (action, outcome) {
        (None, _) => format!("<info>Task Queue: {shown_queue}</info>"),
        (_, Some("paused")) => {
            format!("<info>Paused activity dispatch on task queue {shown_queue}.</info>")
        }
        (_, Some("already_paused")) => format!(
            "<comment>Activity dispatch on task queue {shown_queue} was already paused; nothing changed.</comment>"
        ),
        (_, Some("resumed")) => {
            format!("<info>Resumed activity dispatch on task queue {shown_queue}.</info>")
        }
        (_, Some("not_paused")) => format!(
            "<comment>Activity dispatch on task queue {shown_queue} was not paused; nothing changed.</comment>"
        ),
        _ => format!("Activity dispatch on task queue {shown_queue} is {state}."),
    };
    formatter::writeln_out(&headline);
    write_namespace_line(&result);
    formatter::writeln_out(&format!(
        "  Activity Dispatch: {}",
        output::format_status(&state)
    ));
    for line in dispatch_detail_lines(dispatch) {
        formatter::writeln_out(&format!("  {line}"));
    }
    let mut closing = Vec::new();
    if outcome == Some("already_paused") && reason.is_some() {
        closing.push(
            "The original pause and its reason are kept; the --reason given here was not recorded."
                .to_string(),
        );
    }
    if action.is_some() && state == "paused" {
        closing.push("No activity task on this queue is leased until the pause is lifted. Ready tasks keep their attempt count, activity deadlines keep running, and workflow tasks, signals, queries and updates are delivered as before. Use <info>dw task-queue:resume-activities</info> to resume.".to_string());
    } else if outcome == Some("resumed") {
        closing.push("Ready activity tasks on this queue can be leased again. An activity whose deadline passed during the pause stays timed out.".to_string());
    }
    if !closing.is_empty() {
        formatter::writeln_out("");
        for line in closing {
            formatter::writeln_out(&line);
        }
    }
    Ok(0)
}

/// `paused` or `active`: the Server's `state`, else its `paused` flag.
fn dispatch_state(dispatch: Option<&Value>) -> String {
    match dispatch.and_then(|value| fields::get(value, "state")) {
        Some(Value::String(state)) if !state.is_empty() => formatter::display_text(state),
        _ => match dispatch.and_then(|value| fields::get(value, "paused")) {
            Some(Value::Bool(true)) => "paused".into(),
            Some(Value::Bool(false)) => "active".into(),
            _ => "-".into(),
        },
    }
}

/// The last pause and, once it ended, its resume, one `Label: value` line
/// each. A queue that was never paused has none.
fn dispatch_detail_lines(dispatch: Option<&Value>) -> Vec<String> {
    let paused = dispatch_state(dispatch) == "paused";
    let field = |key: &str| shown(dispatch?.get(key));
    let principal = |key: &str| {
        dispatch
            .and_then(|value| fields::get(value, key))
            .and_then(principal_label)
    };
    // A new pause replaces the last cycle, so a paused queue has no resume.
    let labels = if paused {
        vec![
            ("Reason", field("reason")),
            ("Paused at", field("paused_at")),
            ("Paused by", principal("paused_by")),
        ]
    } else {
        vec![
            ("Last pause reason", field("reason")),
            ("Last paused at", field("paused_at")),
            ("Last paused by", principal("paused_by")),
            ("Resumed at", field("resumed_at")),
            ("Resumed by", principal("resumed_by")),
        ]
    };
    labels
        .into_iter()
        .filter_map(|(label, value)| value.map(|value| format!("{label}: {value}")))
        .collect()
}

/// A recorded principal (`type`, `id`, optional `label`) as display text:
/// `Operator (auth:token role:operator)`, or `auth:token role:operator`
/// without a label.
fn principal_label(principal: &Value) -> Option<String> {
    let part = |key: &str| shown(principal.get(key));
    let identity = [part("type"), part("id")]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    match (part("label"), identity.is_empty()) {
        (Some(label), false) => Some(format!("{label} ({identity})")),
        (Some(label), true) => Some(label),
        (None, false) => Some(identity),
        (None, true) => None,
    }
}

/// The queue's `activity_dispatch` object when the Server reports one.
fn reported_dispatch(queue: &Value) -> Option<&Value> {
    fields::get(queue, "activity_dispatch").filter(|value| value.is_object())
}

/// `task-queue:retirement`: one read of the live dependencies that block
/// retiring one build (`--build-id`, `--unversioned`) or the whole queue.
pub fn retirement(context: &Context, input: &Input) -> Result<i32, CliError> {
    retirement_request(context, input, false)
}

/// `task-queue:retire`: one guarded retire request, never resent. A 409
/// refusal changed nothing and is reported with its blockers.
pub fn retire(context: &Context, input: &Input) -> Result<i32, CliError> {
    retirement_request(context, input, true)
}

/// The cohort a retirement command names: `None` for the whole queue,
/// `Some(None)` for the unversioned cohort, `Some(Some(id))` for a build.
fn retirement_target(input: &Input) -> Result<Option<Option<&str>>, &'static str> {
    let unversioned = input.flag("unversioned");
    let build_id = input.opt("build-id").flatten().filter(|id| !id.is_empty());
    match (unversioned, build_id) {
        (true, Some(_)) => Err("--unversioned cannot be combined with --build-id. Choose one."),
        (true, None) => Ok(Some(None)),
        // The deployment name is `task_queue@build_id`, with `unversioned`
        // naming the unversioned cohort: such a build id would address
        // another cohort than the one given.
        (false, Some(id)) if id.contains('@') => {
            Err("A build_id containing \"@\" cannot be addressed by the deployment retirement route.")
        }
        (false, Some("unversioned")) => Err(
            "The build_id \"unversioned\" names the unversioned cohort on this route. Pass --unversioned to target it.",
        ),
        (false, Some(id)) => Ok(Some(Some(id))),
        (false, None) => Ok(None),
    }
}

fn retirement_request(context: &Context, input: &Input, retire: bool) -> Result<i32, CliError> {
    let task_queue = input.arg("task-queue").unwrap_or_default();
    let target = match retirement_target(input) {
        Ok(target) => target,
        Err(message) => return Ok(crate::command_usage_error(&input.command, message)),
    };
    let expected_revision = if retire {
        input.opt_str("expected-revision")
    } else {
        None
    };
    context.preflight()?;
    let action = if retire { "retire" } else { "retirement" };
    let namespace = context.connection.namespace.as_str();
    let segments: Vec<String> = match target {
        // `{namespace}/{task_queue}@{build_id}`; each part is one encoded
        // path segment, so a queue name cannot select another route.
        Some(build) => vec![
            "deployments".into(),
            namespace.into(),
            format!("{task_queue}@{}", build.unwrap_or("unversioned")),
            action.into(),
        ],
        None => vec!["task-queues".into(), task_queue.into(), action.into()],
    };
    let request = if retire {
        let body = match expected_revision {
            Some(revision) => json!({ "expected_inventory_revision": revision }),
            None => json!({}),
        };
        RawRequest::post(segments).json(body)
    } else {
        RawRequest::get(segments)
    };
    let result = with_namespace(
        context.resource_request(request)?,
        &context.connection.namespace,
        None,
    );
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    let shown_queue = text_or(result.get("task_queue"), task_queue);
    let subject = match target {
        Some(build) => format!(
            "build_id {} on task queue {shown_queue}",
            build_id_label(build.map(|id| json!(id)).as_ref())
        ),
        None => format!("task queue {shown_queue}"),
    };
    if retire {
        formatter::writeln_out(&format!("<info>Retired {subject}.</info>"));
    } else {
        formatter::writeln_out(&format!("<info>Retirement inventory for {subject}</info>"));
    }
    write_namespace_line(&result);
    for line in retirement_lines(&result, !retire) {
        formatter::writeln_out(&line);
    }
    let mut closing: Vec<String> = shown(result.get("message")).into_iter().collect();
    if !retire {
        if let Some(resolution) = shown(result.get("expected_resolution")) {
            closing.push(format!("Next: {resolution}"));
        } else if fields::get(&result, "retirable") == Some(&Value::Bool(true)) {
            let target_flag = match target {
                Some(Some(id)) => format!(" --build-id={}", formatter::display_text(id)),
                Some(None) => " --unversioned".into(),
                None => String::new(),
            };
            let revision = shown(result["observation"].get("inventory_revision"))
                .map(|revision| format!(" --expected-revision={revision}"))
                .unwrap_or_default();
            closing.push(format!(
                "Retire it with <info>dw task-queue:retire {}{target_flag}{revision}</info>; the Server repeats this check atomically and refuses if anything changed.",
                formatter::display_text(task_queue)
            ));
        }
    }
    if !closing.is_empty() {
        formatter::writeln_out("");
        for line in closing {
            formatter::writeln_out(&line);
        }
    }
    Ok(0)
}

/// The inventory of a retirement inspection, retire receipt or 409
/// refusal, as indented `Label: value` lines, then each blocker with its
/// count, details, recovery and sample. `verdict` adds whether it is
/// retirable and why not, which a receipt and a refusal already state.
pub(crate) fn retirement_lines(result: &Value, verdict: bool) -> Vec<String> {
    let mut lines = Vec::new();
    if verdict {
        let retirable = match fields::get(result, "retirable") {
            Some(Value::Bool(true)) => "yes",
            Some(Value::Bool(false)) => "no",
            _ => "-",
        };
        lines.push(format!("  Retirable: {retirable}"));
        if let Some(reason) = shown(result.get("reason")) {
            lines.push(format!("  Reason: {reason}"));
        }
    }
    if let Some(at) = shown(result.get("retired_at")) {
        lines.push(format!("  Retired at: {at}"));
    }
    if let Some(by) = fields::get(result, "retired_by").and_then(principal_label) {
        lines.push(format!("  Retired by: {by}"));
    }
    for (label, key) in [
        ("Inventory", "status"),
        ("Inventory revision", "inventory_revision"),
        ("Observed at", "observed_at"),
    ] {
        if let Some(value) = shown(result["observation"].get(key)) {
            lines.push(format!("  {label}: {value}"));
        }
    }
    let build_ids: Vec<String> = fields::items(result.get("build_ids"))
        .iter()
        .map(|id| build_id_label(Some(id)))
        .collect();
    if !build_ids.is_empty() {
        lines.push(format!("  Build IDs: {}", build_ids.join(", ")));
    }
    let blockers = fields::items(result.get("blockers"));
    if let Some(counts) = fields::get(result, "counts").filter(|value| value.is_object()) {
        let rows = counts
            .as_object()
            .into_iter()
            .flatten()
            .map(|(kind, count)| vec![formatter::display_text(kind), text_or(Some(count), "-")])
            .collect::<Vec<_>>();
        if !rows.is_empty() {
            lines.push(String::new());
            lines.push(output::render_table(&["Dependency", "Count"], &rows));
        }
    }
    if !blockers.is_empty() {
        lines.push(String::new());
        lines.push("Blockers:".into());
    }
    for blocker in blockers {
        let kind = text_or(fields::get(blocker, "kind"), "-");
        let count = text_or(fields::get(blocker, "count"), "-");
        let details = blocker
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(key, value)| {
                !matches!(
                    key.as_str(),
                    "kind" | "count" | "sample" | "sample_truncated" | "recovery"
                ) && fields::scalar(Some(value)).is_some()
            })
            .map(|(key, value)| format!("{} {}", formatter::display_text(key), text(Some(value))))
            .collect::<Vec<_>>();
        if details.is_empty() {
            lines.push(format!("  {kind}: {count}"));
        } else {
            lines.push(format!("  {kind}: {count} ({})", details.join(", ")));
        }
        if let Some(recovery) = shown(blocker.get("recovery")) {
            lines.push(format!("    Recovery: {recovery}"));
        }
        let samples = fields::items(blocker.get("sample"));
        for sample in samples {
            lines.push(format!("    - {}", sample_label(sample)));
        }
        if fields::is_true(blocker.get("sample_truncated")) {
            lines.push(format!("    (showing {} of {count})", samples.len()));
        }
    }
    lines
}

/// One sample identity as `key=value` pairs, in the Server's order.
pub(crate) fn sample_label(sample: &Value) -> String {
    match sample.as_object() {
        Some(fields) => fields
            .iter()
            .filter(|(_, value)| fields::scalar(Some(value)).is_some())
            .map(|(key, value)| format!("{}={}", formatter::display_text(key), text(Some(value))))
            .collect::<Vec<_>>()
            .join(", "),
        None => text(Some(sample)),
    }
}
