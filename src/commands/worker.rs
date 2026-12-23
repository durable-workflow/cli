//! `worker:list`, `worker:describe` and `worker:deregister`.

use crate::cli::Input;
use crate::client::Context;
use crate::commands::shared::{status_cell, text, text_or, with_namespace};
use crate::error::CliError;
use crate::{fields, formatter, output};
use durable_workflow::RawRequest;
use serde_json::Value;

pub fn list(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let mut request = RawRequest::get(["workers"]);
    for (option, name) in [("task-queue", "task_queue"), ("status", "status")] {
        if let Some(value) = input.opt(option).flatten() {
            request = request.query(name, value);
        }
    }
    let result = with_namespace(
        context.resource_request(request)?,
        &context.connection.namespace,
        Some("workers"),
    );
    if context.mode.machine_readable() {
        output::print_json_list(context.mode, &result, "workers");
        return Ok(0);
    }
    let namespace = text(result.get("namespace"));
    let workers = fields::items(result.get("workers"));
    if workers.is_empty() {
        formatter::writeln_out(&format!(
            "<comment>No workers found in namespace {namespace}.</comment>"
        ));
        return Ok(0);
    }
    formatter::writeln_out(&format!("Namespace: {namespace}"));
    let mut rows = Vec::new();
    for worker in workers {
        rows.push(vec![
            text(fields::get(worker, "worker_id")),
            text_or(fields::get(worker, "task_queue"), "-"),
            text_or(fields::get(worker, "runtime"), "-"),
            text_or(fields::get(worker, "build_id"), "-"),
            status_cell(fields::get(worker, "status")),
            slots_summary(worker),
            text_or(fields::get(worker, "last_heartbeat_at"), "-"),
        ]);
    }
    formatter::writeln_out(&output::render_table(
        &[
            "Worker ID",
            "Task Queue",
            "Runtime",
            "Build ID",
            "Status",
            "Slots (free/cap)",
            "Last Heartbeat",
        ],
        &rows,
    ));
    Ok(0)
}

/// A number of `task_slots`, or the worker's own field when it isn't there.
fn slot(worker: &Value, key: &str, fallback: Option<&str>) -> Option<i64> {
    worker["task_slots"][key]
        .as_i64()
        .or_else(|| worker.get(fallback?)?.as_i64())
}

/// The free slots and the capacity, unless both are unknown.
fn slot_labels(available: Option<i64>, capacity: Option<i64>) -> Option<(String, String)> {
    let label = |number: Option<i64>| number.map_or("-".into(), |number| number.to_string());
    let capacity = capacity.filter(|capacity| *capacity > 0);
    (available.is_some() || capacity.is_some()).then(|| (label(available), label(capacity)))
}

fn slots_summary(worker: &Value) -> String {
    let pair = |available: &str, capacity: &str, fallback: &str| {
        slot_labels(
            slot(worker, available, None),
            slot(worker, capacity, Some(fallback)),
        )
        .map(|(available, capacity)| format!("{available}/{capacity}"))
        .unwrap_or_else(|| "-".into())
    };
    let workflow = pair(
        "workflow_available",
        "workflow_capacity",
        "max_concurrent_workflow_tasks",
    );
    let activity = pair(
        "activity_available",
        "activity_capacity",
        "max_concurrent_activity_tasks",
    );
    if workflow == "-" && activity == "-" {
        "-".into()
    } else {
        format!("wf {workflow} / act {activity}")
    }
}

pub fn describe(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let worker_id = input.arg("worker-id").unwrap_or_default();
    let result = with_namespace(
        context.resource_request(RawRequest::get(["workers", worker_id]))?,
        &context.connection.namespace,
        None,
    );
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    let field = |name: &str| text_or(fields::get(&result, name), "-");
    let mut lines = vec![
        format!(
            "<info>Worker: {}</info>",
            text(fields::get(&result, "worker_id"))
        ),
        format!("  Namespace: {}", field("namespace")),
        format!("  Task Queue: {}", field("task_queue")),
        format!("  Runtime: {}", field("runtime")),
        format!("  SDK Version: {}", field("sdk_version")),
        format!("  Build ID: {}", field("build_id")),
        format!("  Status: {}", status_cell(fields::get(&result, "status"))),
        format!(
            "  Max Concurrent Workflow Tasks: {}",
            field("max_concurrent_workflow_tasks")
        ),
        format!(
            "  Max Concurrent Activity Tasks: {}",
            field("max_concurrent_activity_tasks")
        ),
        format!(
            "  Max Concurrent Worker Sessions: {}",
            field("max_concurrent_worker_sessions")
        ),
    ];
    if result["task_slots"].is_object() {
        lines.push("  Task Slots (available / capacity):".into());
        for (label, available, capacity, fallback) in [
            (
                "Workflow",
                "workflow_available",
                "workflow_capacity",
                "max_concurrent_workflow_tasks",
            ),
            (
                "Activity",
                "activity_available",
                "activity_capacity",
                "max_concurrent_activity_tasks",
            ),
            (
                "Sessions",
                "session_available",
                "session_capacity",
                "max_concurrent_worker_sessions",
            ),
        ] {
            let line = slot_labels(
                slot(&result, available, None),
                slot(&result, capacity, Some(fallback)),
            )
            .map(|(available, capacity)| format!("{available} / {capacity}"))
            .unwrap_or_else(|| "-".into());
            lines.push(format!("    {label}: {line}"));
        }
    }
    if let Some(metrics) =
        fields::get(&result, "process_metrics").filter(|value| fields::filled(value))
    {
        lines.push("  Process Metrics:".into());
        let metric = |name: &str| fields::get(metrics, name);
        if let Some(cpu) = metric("cpu_percent") {
            lines.push(format!("    CPU: {}%", rounded(cpu)));
        }
        if let Some(memory) = metric("memory_bytes") {
            lines.push(format!(
                "    Memory: {}",
                human_bytes(fields::int(Some(memory)))
            ));
        }
        if let Some(uptime) = metric("process_uptime_seconds") {
            lines.push(format!(
                "    Uptime: {}",
                human_duration(fields::int(Some(uptime)))
            ));
        }
        if let Some(pid) = metric("process_id") {
            lines.push(format!("    PID: {}", fields::int(Some(pid))));
        }
        if let Some(host) = metric("host") {
            lines.push(format!("    Host: {}", text(Some(host))));
        }
    }
    let interval = result["heartbeat_interval_seconds"]
        .as_i64()
        .map_or("-".into(), |seconds| format!("{seconds}s"));
    lines.push(format!("  Heartbeat Interval: {interval}"));
    lines.push(format!("  Last Heartbeat: {}", field("last_heartbeat_at")));
    lines.push(format!("  Registered: {}", field("registered_at")));
    lines.push(format!("  Updated: {}", field("updated_at")));
    for (key, label) in [
        ("supported_workflow_types", "Workflow Types"),
        ("supported_activity_types", "Activity Types"),
    ] {
        let types = fields::items(result.get(key));
        if !types.is_empty() {
            lines.push(format!("  {label}:"));
        }
        for kind in types {
            lines.push(format!("    - {}", text(Some(kind))));
        }
    }
    for line in lines {
        formatter::writeln_out(&line);
    }
    Ok(0)
}

/// A number with at most two decimals.
fn rounded(value: &Value) -> String {
    value.as_f64().map_or("-".into(), |number| {
        ((number * 100.0).round() / 100.0).to_string()
    })
}

fn human_bytes(bytes: i64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", value / KIB)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MiB", value / (KIB * KIB))
    } else {
        format!("{:.2} GiB", value / (KIB * KIB * KIB))
    }
}

fn human_duration(seconds: i64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m{:02}s", seconds / 60, seconds % 60)
    } else if seconds < 86400 {
        format!("{}h{:02}m", seconds / 3600, (seconds % 3600) / 60)
    } else {
        format!("{}d{:02}h", seconds / 86400, (seconds % 86400) / 3600)
    }
}

pub fn deregister(context: &Context, input: &Input) -> Result<i32, CliError> {
    context.preflight()?;
    let worker_id = input.arg("worker-id").unwrap_or_default();
    let result = context.resource_request(RawRequest::delete(["workers", worker_id]))?;
    if context.mode.machine_readable() {
        output::print_json(&result);
        return Ok(0);
    }
    let shown = match fields::get(&result, "worker_id") {
        Some(value) => text(Some(value)),
        None => formatter::display_text(worker_id),
    };
    formatter::writeln_out(&format!(
        "<info>Worker {shown}: {}</info>",
        text_or(fields::get(&result, "outcome"), "unknown")
    ));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_bytes_and_durations_are_readable() {
        assert_eq!(rounded(&json!(12.5)), "12.5");
        assert_eq!(rounded(&json!(3.0)), "3");
        assert_eq!(rounded(&json!(0.001)), "0");
        assert_eq!(rounded(&json!(7)), "7");
        assert_eq!(rounded(&json!("7")), "-");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.00 GiB");
        assert_eq!(human_duration(59), "59s");
        assert_eq!(human_duration(61), "1m01s");
        assert_eq!(human_duration(3661), "1h01m");
        assert_eq!(human_duration(90061), "1d01h");
    }
}
