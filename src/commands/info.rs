//! `server:info` human output, ported line for line from the 2.x CLI. Each
//! renderer appends lines; `render` returns the whole page.

use crate::compat::RequestContract;
use crate::php::{
    entries, is_array, is_list, non_empty_array, number_format, optional_bool, or, string_list,
    string_value, ucfirst, Key,
};
use serde_json::Value;

type Lines = Vec<String>;

fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.get(key).filter(|item| !item.is_null())
}

fn text_or_unknown(value: Option<&Value>) -> String {
    string_value(value).unwrap_or_else(|| "unknown".into())
}

/// `is_array($x[$key] ?? null) ? $x[$key] : []`.
fn array_field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    get(value, key).filter(|item| is_array(item))
}

pub fn render(info: &Value, request_contract: Option<&RequestContract>) -> String {
    let mut out = vec![
        "<info>Durable Workflow Server</info>".to_string(),
        format!("  Server ID: {}", or(get(info, "server_id"), "unknown")),
        format!("  Version: {}", or(get(info, "version"), "unknown")),
        format!(
            "  Default Namespace: {}",
            or(get(info, "default_namespace"), "default")
        ),
        String::new(),
        "Capabilities:".to_string(),
    ];
    if let Some(capabilities) = get(info, "capabilities") {
        for (key, value) in entries(capabilities) {
            render_capability(&mut out, &key_text(&key), value, 2);
        }
    }
    render_limits(&mut out, get(info, "limits"));
    render_client_compatibility(&mut out, get(info, "client_compatibility"));
    render_control_plane(&mut out, get(info, "control_plane"), request_contract);
    render_worker_protocol(&mut out, get(info, "worker_protocol"));
    out.join("\n")
}

fn key_text(key: &Key) -> String {
    key.text()
}

fn is_plain_scalar(value: &Value) -> bool {
    !is_array(value)
}

fn render_capability(out: &mut Lines, name: &str, value: &Value, indent: usize) {
    let pad = " ".repeat(indent);
    if is_array(value) {
        if !non_empty_array(value) {
            out.push(format!("{pad}{name}: <comment>none</comment>"));
            return;
        }
        if is_list(value) && entries(value).iter().all(|(_, item)| is_plain_scalar(item)) {
            let items: Vec<String> = entries(value)
                .into_iter()
                .map(|(_, item)| match item {
                    Value::Bool(flag) => if *flag { "yes" } else { "no" }.to_string(),
                    other => crate::php::to_string(Some(other)),
                })
                .collect();
            out.push(format!("{pad}{name}: <info>{}</info>", items.join(", ")));
            return;
        }
        out.push(format!("{pad}{name}:"));
        for (key, child) in entries(value) {
            render_capability(out, &key_text(&key), child, indent + 2);
        }
        return;
    }
    match value {
        Value::Bool(flag) => out.push(format!(
            "{pad}{name}: {}",
            if *flag {
                "<info>yes</info>"
            } else {
                "<comment>no</comment>"
            }
        )),
        other => out.push(format!(
            "{pad}{name}: <info>{}</info>",
            crate::php::to_string(Some(other))
        )),
    }
}

fn format_bytes(bytes: i64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.0} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn render_limits(out: &mut Lines, limits: Option<&Value>) {
    let Some(limits) = limits.filter(|limits| non_empty_array(limits)) else {
        return;
    };
    out.push(String::new());
    out.push("Limits:".into());
    for (key, value) in entries(limits) {
        let name = key_text(&key);
        let label = ucfirst(&name).replace('_', " ");
        let is_int = crate::php::is_int(Some(value));
        let number = crate::php::int_cast(Some(value));
        if is_int && number >= 1024 && name.contains("bytes") {
            out.push(format!(
                "  {label}: {} ({})",
                number_format(number),
                format_bytes(number)
            ));
        } else {
            out.push(format!("  {label}: {}", number_format(number)));
        }
    }
}

fn render_client_compatibility(out: &mut Lines, compatibility: Option<&Value>) {
    let Some(compatibility) = compatibility.filter(|value| non_empty_array(value)) else {
        return;
    };
    out.push(String::new());
    out.push("Client Compatibility:".into());
    out.push(format!(
        "  Authority: {}",
        or(get(compatibility, "authority"), "unknown")
    ));
    out.push(format!(
        "  Top-level Version Role: {}",
        or(get(compatibility, "top_level_version_role"), "unknown")
    ));
    if let Some(fail_closed) = compatibility.get("fail_closed") {
        out.push(format!(
            "  Fail Closed: {}",
            if fail_closed == &Value::Bool(true) {
                "yes"
            } else {
                "no"
            }
        ));
    }
}

fn manifest_line(label: &str, manifest: &Value, suffix: Option<String>) -> String {
    let mut line = format!(
        "  {label}: {} v{}",
        text_or_unknown(get(manifest, "schema")),
        text_or_unknown(get(manifest, "version"))
    );
    if let Some(suffix) = suffix.filter(|suffix| !suffix.is_empty()) {
        line.push_str(&format!(" ({suffix})"));
    }
    line
}

/// The 2.x `fieldSummary()`: `label=value` for present scalar fields.
fn field_summary(source: Option<&Value>, fields: &[&str]) -> Vec<String> {
    let Some(source) = source else {
        return vec![];
    };
    fields
        .iter()
        .filter_map(|field| match source.get(*field)? {
            Value::Bool(flag) => Some(format!("{field}={}", if *flag { "yes" } else { "no" })),
            value => string_value(Some(value)).map(|text| format!("{field}={text}")),
        })
        .collect()
}

/// The 2.x `formatScalarMap()`.
fn scalar_map(value: Option<&Value>) -> Option<String> {
    let value = value.filter(|value| non_empty_array(value))?;
    let items: Vec<String> = if is_list(value) {
        string_list(Some(value))
    } else {
        entries(value)
            .into_iter()
            .filter_map(|(key, entry)| {
                let Key::Str(name) = key else {
                    return None;
                };
                match entry {
                    Value::Bool(flag) => {
                        Some(format!("{name}={}", if *flag { "yes" } else { "no" }))
                    }
                    other => string_value(Some(other)).map(|text| format!("{name}={text}")),
                }
            })
            .collect()
    };
    (!items.is_empty()).then(|| items.join(", "))
}

fn push_list(out: &mut Lines, label: &str, items: &[String]) {
    if !items.is_empty() {
        out.push(format!("  {label}: {}", items.join(", ")));
    }
}

fn push_value(out: &mut Lines, label: &str, value: Option<String>) {
    if let Some(value) = value {
        out.push(format!("  {label}: {value}"));
    }
}

fn render_control_plane(
    out: &mut Lines,
    control_plane: Option<&Value>,
    request_contract: Option<&RequestContract>,
) {
    let Some(control_plane) = control_plane.filter(|value| non_empty_array(value)) else {
        return;
    };
    out.push(String::new());
    out.push("Control Plane:".into());
    out.push(format!(
        "  Version: {}",
        or(get(control_plane, "version"), "unknown")
    ));
    match request_contract {
        Some(contract) => render_request_contract(out, contract),
        None if control_plane.get("request_contract").is_some() => {
            out.push("  Request Contract: incompatible".into());
        }
        None => {}
    }
}

/// Renders a request contract that already passed validation.
fn render_request_contract(out: &mut Lines, contract: &RequestContract) {
    out.push(format!(
        "  Request Contract: {} v{}",
        contract.schema(),
        contract.version()
    ));
    for (key, definition) in entries(contract.operations()) {
        let Key::Str(operation) = key else {
            continue;
        };
        if !is_array(definition) {
            continue;
        }
        if let Some(fields) = get(definition, "fields").filter(|value| is_array(value)) {
            render_operation_fields(out, operation, fields);
        }
    }
}

fn render_operation_fields(out: &mut Lines, operation: &str, fields: &Value) {
    for (key, definition) in entries(fields) {
        let Key::Str(field) = key else {
            continue;
        };
        if !is_array(definition) {
            continue;
        }
        if let Some(values) =
            get(definition, "canonical_values").filter(|value| non_empty_array(value))
        {
            let joined: Vec<String> = entries(values)
                .into_iter()
                .map(|(_, item)| crate::php::to_string(Some(item)))
                .collect();
            out.push(format!(
                "  {} {field}: {}",
                ucfirst(operation),
                joined.join(", ")
            ));
        }
        if let Some(aliases) =
            get(definition, "rejected_aliases").filter(|value| non_empty_array(value))
        {
            let pairs: Vec<String> = entries(aliases)
                .into_iter()
                .filter_map(|(alias, canonical)| match (alias, canonical) {
                    (Key::Str(alias), Value::String(canonical)) => {
                        Some(format!("{alias} -> {canonical}"))
                    }
                    _ => None,
                })
                .collect();
            if !pairs.is_empty() {
                out.push(format!(
                    "  {} rejected {field} aliases: {}",
                    ucfirst(operation),
                    pairs.join(", ")
                ));
            }
        }
    }
}

fn render_worker_protocol(out: &mut Lines, protocol: Option<&Value>) {
    let Some(protocol) = protocol.filter(|value| non_empty_array(value)) else {
        return;
    };
    out.push(String::new());
    out.push("Worker Protocol:".into());
    out.push(format!(
        "  Version: {}",
        text_or_unknown(get(protocol, "version"))
    ));
    if let Some(capabilities) = get(protocol, "server_capabilities").filter(|value| is_array(value))
    {
        render_server_capabilities(out, capabilities);
    }
}

const CAPABILITY_FLAGS: &[(&str, &str)] = &[
    ("poll_status", "Poll Status"),
    ("query_tasks", "Query Tasks"),
    ("activity_retry_policy", "Activity Retry Policy"),
    ("activity_timeouts", "Activity Timeouts"),
    ("child_workflow_retry_policy", "Child Workflow Retry Policy"),
    ("child_workflow_timeouts", "Child Workflow Timeouts"),
    ("parent_close_policy", "Parent Close Policy"),
    ("non_retryable_failures", "Non-retryable Failures"),
];

fn render_server_capabilities(out: &mut Lines, caps: &Value) {
    push_list(
        out,
        "Workflow Task Commands",
        &string_list(get(caps, "supported_workflow_task_commands")),
    );
    if let Some(value) = caps.get("workflow_task_poll_request_idempotency") {
        out.push(format!(
            "  Workflow Task Poll Idempotency: {}",
            optional_bool(Some(value))
        ));
    }
    for (field, label) in CAPABILITY_FLAGS {
        if let Some(value) = caps.get(*field) {
            out.push(format!("  {label}: {}", optional_bool(Some(value))));
        }
    }
    if caps.get("response_compression").is_some() {
        let compression = string_list(get(caps, "response_compression"));
        out.push(format!(
            "  Response Compression: {}",
            if compression.is_empty() {
                "disabled".into()
            } else {
                compression.join(", ")
            }
        ));
    }
    render_local_activities(out, get(caps, "local_activities"));
    render_worker_sessions(
        out,
        get(caps, "worker_sessions"),
        string_list(get(caps, "worker_session_verbs")),
    );
}

fn render_local_activities(out: &mut Lines, local: Option<&Value>) {
    let Some(local) = local.filter(|value| is_array(value)) else {
        return;
    };
    let suffix = local
        .get("supported")
        .map(|supported| format!("supported={}", optional_bool(Some(supported))));
    out.push(manifest_line("Local Activities", local, suffix));
    let execution = field_summary(
        array_field(local, "execution"),
        &["mode", "same_process", "ordinary_activity_task_created"],
    );
    push_list(out, "Local Activity Execution", &execution);
    let routing_source = array_field(local, "routing");
    let mut routing = field_summary(routing_source, &["admission", "queue_bypassed"]);
    let rejected = string_list(routing_source.and_then(|routing| get(routing, "rejected_options")));
    if !rejected.is_empty() {
        routing.push(format!("rejected_options={}", rejected.join(", ")));
    }
    push_list(out, "Local Activity Routing", &routing);
}

const SESSION_FIELDS: &[&str] = &[
    "feature",
    "contract_version",
    "supported",
    "minimum_protocol_version",
    "command_field",
    "activity_options_field",
    "ownership",
    "unavailable_reason",
];

fn render_worker_sessions(out: &mut Lines, sessions: Option<&Value>, mut verbs: Vec<String>) {
    let sessions = sessions.filter(|value| is_array(value));
    if sessions.is_none() && verbs.is_empty() {
        return;
    }
    if verbs.is_empty() {
        if let Some(sessions) = sessions {
            verbs = string_list(get(sessions, "verbs"));
        }
    }
    push_list(out, "Worker Session Verbs", &verbs);
    let Some(sessions) = sessions else {
        return;
    };
    push_list(
        out,
        "Worker Sessions",
        &field_summary(Some(sessions), SESSION_FIELDS),
    );
    push_value(
        out,
        "Worker Session Lifecycle",
        scalar_map(get(sessions, "lifecycle")),
    );
    push_value(
        out,
        "Worker Session Admission",
        scalar_map(get(sessions, "admission")),
    );
    push_value(
        out,
        "Worker Session Limits",
        scalar_map(get(sessions, "limits")),
    );
    push_value(
        out,
        "Worker Session Default Max Concurrent Activities",
        string_value(get(sessions, "default_max_concurrent_activities")),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn renders_header_capabilities_and_limits() {
        let info = json!({
            "server_id": "srv-1",
            "version": "2.11.8",
            "capabilities": {"workflow_tasks": true, "codecs": ["avro"], "empty": [], "nested": {"a": 1}},
            "limits": {"max_payload_bytes": 2097152, "max_history_events": 50000},
        });
        let text = crate::formatter::format(&render(&info, None), false);
        assert!(text.starts_with("Durable Workflow Server\n  Server ID: srv-1\n  Version: 2.11.8\n  Default Namespace: default\n\nCapabilities:\n"));
        assert!(text.contains(
            "  workflow_tasks: yes\n  codecs: avro\n  empty: none\n  nested:\n    a: 1\n"
        ));
        assert!(text.contains(
            "Limits:\n  Max payload bytes: 2,097,152 (2 MB)\n  Max history events: 50,000"
        ));
    }

    #[test]
    fn renders_request_contract_operations() {
        let info = json!({"control_plane": {"version": "2", "request_contract": {
            "schema": "durable-workflow.v2.control-plane-request.contract",
            "version": 1,
            "operations": {"list": {"fields": {"status": {"canonical_values": ["running", "completed"], "rejected_aliases": {"open": "running"}}}}},
        }}});
        let contract = RequestContract::from_cluster_info(&info).expect("valid contract");
        let text = render(&info, Some(&contract));
        assert!(text.contains("  Request Contract: durable-workflow.v2.control-plane-request.contract v1\n  List status: running, completed\n  List rejected status aliases: open -> running"));
        let text = render(
            &json!({"control_plane": {"version": "2", "request_contract": {}}}),
            None,
        );
        assert!(text.ends_with("  Request Contract: incompatible"));
    }
}
