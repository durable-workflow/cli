//! Connection and compatibility diagnostics, without the session preflight:
//! `doctor` must still explain a Server this CLI cannot operate against.

use crate::cli::Input;
use crate::config::ProfileStore;
use crate::error::{exit, CliError};
use crate::formatter::writeln_out;
use crate::{build_info, client, compat, fields, formatter, output};
use serde_json::{json, Value};
use std::fmt::Write as _;

pub fn run(input: &Input) -> Result<i32, CliError> {
    let context = client::Context::new(input)?;
    let config_path = ProfileStore::new()?.path_string();
    let effective = context.connection.effective_config(&config_path);
    let mut diagnostic = json!({
        "dw": {"version": build_info::version(), "commit": build_info::commit(),
            "build_date": build_info::build_date()},
        "connection": {
            "server": context.connection.server,
            "namespace": context.connection.namespace,
            "profile": {"name": effective["profile"]["name"],
                "source": effective["profile"]["source"], "config_path": config_path},
            "token": {"present": effective["auth"]["present"], "source": effective["auth"]["source"],
                "env": effective["auth"]["env"], "profile": effective["auth"]["profile"]},
            "tls": {"verify": context.connection.tls_verify, "source": effective["tls"]["source"]},
            "effective_config": effective,
        },
        "server": {"reachable": false}, "warnings": [], "recommendations": [],
    });
    let code = match context.cluster_info(None) {
        Ok(info) => {
            diagnostic["server"] = server_diagnostic(&info);
            diagnostic["warnings"] = json!(compat::problem(&info, build_info::version())
                .into_iter()
                .collect::<Vec<_>>());
            exit::SUCCESS
        }
        Err(error) => {
            diagnostic["server"]["error"] = json!(error.message());
            match error {
                CliError::Invalid(_) | CliError::Compatibility(_) => exit::FAILURE,
                _ => error.exit_code(),
            }
        }
    };
    diagnostic["recommendations"] = json!(recommendations(&diagnostic, code));
    if context.mode.machine_readable() {
        output::print_json(&diagnostic);
    } else {
        writeln_out(render(&diagnostic).trim_end_matches('\n'));
    }
    Ok(code)
}

/// Some fields of an object, or null when there is none.
fn part(value: &Value, keys: &[&str]) -> Value {
    if !value.is_object() {
        return Value::Null;
    }
    keys.iter()
        .map(|key| ((*key).to_owned(), value[*key].clone()))
        .collect()
}

fn server_diagnostic(info: &Value) -> Value {
    let mut server = part(info, &["version", "server_id", "default_namespace"]);
    server["reachable"] = json!(true);
    server["auth_composition_contract"] = part(
        &info["auth_composition_contract"],
        &[
            "schema",
            "version",
            "scope",
            "canonical_environment",
            "auth_material",
        ],
    );
    server["control_plane"] = part(&info["control_plane"], &["version", "header"]);
    if server["control_plane"].is_object() {
        server["control_plane"]["request_contract"] = part(
            &info["control_plane"]["request_contract"],
            &["schema", "version"],
        );
    }
    server["worker_protocol"] = part(
        &info["worker_protocol"],
        &["version", "server_capabilities"],
    );
    server["client_compatibility"] = info["client_compatibility"].clone();
    server["cluster_info"] = info.clone();
    server
}

fn advice(id: &str, severity: &str, message: &str, command: Option<&str>) -> Value {
    let mut value = json!({"id": id, "severity": severity, "message": message});
    if let Some(command) = command {
        value["command"] = json!(command);
    }
    value
}

fn recommendations(diagnostic: &Value, code: i32) -> Vec<Value> {
    let mut result = Vec::new();
    let connection = &diagnostic["connection"];
    let reachable = diagnostic["server"]["reachable"] == true;
    if !reachable {
        result.push(advice(
            if code == exit::NETWORK {"server.unreachable"} else {"server.error"}, "error",
            if code == exit::NETWORK {
                "Check the server URL, DNS, port, and TLS settings for the selected environment."
            } else {
                "Inspect the server error, then retry with --output=json if support needs the full diagnostic payload."
            },
            Some(&format!("dw doctor --server={} --output=json", text(&connection["server"], "http://localhost:8080"))),
        ));
    }
    if connection["token"]["present"] != true {
        result.push(advice(
            "auth.token_missing",
            "warning",
            "Set an auth token if the target server requires authenticated operator requests.",
            Some("dw env:set <name> --token-env=DURABLE_WORKFLOW_AUTH_TOKEN"),
        ));
    }
    if connection["tls"]["verify"] == false {
        result.push(advice("tls.verification_disabled", "warning",
            "Re-enable TLS verification before using this profile outside a local or disposable test server.",
            Some("dw env:set <name> --tls-verify=true")));
    }
    if diagnostic["warnings"]
        .as_array()
        .is_some_and(|warnings| !warnings.is_empty())
    {
        result.push(advice(
            "compatibility.warning",
            "warning",
            "Review protocol compatibility before running mutating workflow or worker commands.",
            Some("dw server:info --output=json"),
        ));
    }
    if result.is_empty() {
        result.push(advice("doctor.clean", "info",
            "Connection, auth discovery, TLS settings, and advertised protocol metadata look ready for CLI operations.", None));
    }
    result
}

fn text(value: &Value, fallback: &str) -> String {
    fields::text_or(Some(value), fallback)
}

/// Only trusted render templates may create terminal formatting or layout.
/// Keep remote/control text visible as data without changing machine JSON.
fn display(value: &Value, fallback: &str) -> String {
    formatter::display_text(&text(value, fallback))
}

fn line(out: &mut String, label: &str, value: &Value) {
    writeln!(out, "  {label}: {}", display(value, "unknown")).expect("write to string");
}

fn render(diagnostic: &Value) -> String {
    let mut out = String::from("<info>dw doctor</info>\n");
    let dw = &diagnostic["dw"];
    for (label, key) in [
        ("CLI Version", "version"),
        ("Commit", "commit"),
        ("Built", "build_date"),
    ] {
        line(&mut out, label, &dw[key]);
    }
    out.push_str("\nConnection:\n");
    let connection = &diagnostic["connection"];
    line(&mut out, "Server", &connection["server"]);
    line(&mut out, "Namespace", &connection["namespace"]);
    let profile = &connection["profile"];
    let name = if profile["name"].is_null() {
        "none".into()
    } else {
        format!(
            "{} ({})",
            text(&profile["name"], "unknown"),
            text(&profile["source"], "unknown")
        )
    };
    line(&mut out, "Profile", &json!(name));
    writeln!(
        out,
        "  Token: {} via {}",
        if connection["token"]["present"] == true {
            "present"
        } else {
            "not set"
        },
        display(&connection["token"]["source"], "none")
    )
    .expect("write to string");
    writeln!(
        out,
        "  TLS Verify: {}",
        if connection["tls"]["verify"] == false {
            "no"
        } else {
            "yes"
        }
    )
    .expect("write to string");
    out.push_str("\nServer:\n");
    render_server(&mut out, &diagnostic["server"]);
    if let Some(warnings) = diagnostic["warnings"]
        .as_array()
        .filter(|warnings| !warnings.is_empty())
    {
        out.push_str("\nWarnings:\n");
        for warning in warnings {
            writeln!(out, "  {}", display(warning, "")).expect("write to string");
        }
    }
    if let Some(recommendations) = diagnostic["recommendations"]
        .as_array()
        .filter(|items| !items.is_empty())
    {
        out.push_str("\nNext steps:\n");
        for recommendation in recommendations {
            writeln!(out, "  - {}", display(&recommendation["message"], ""))
                .expect("write to string");
            if let Some(command) = recommendation.get("command") {
                writeln!(out, "    Try: {}", display(command, "")).expect("write to string");
            }
        }
    }
    out
}

fn render_server(out: &mut String, server: &Value) {
    if server["reachable"] != true {
        out.push_str("  Reachable: no\n");
        line(out, "Error", &server["error"]);
        return;
    }
    out.push_str("  Reachable: yes\n");
    for (label, key) in [
        ("Server ID", "server_id"),
        ("Version", "version"),
        ("Default Namespace", "default_namespace"),
    ] {
        line(out, label, &server[key]);
    }
    if !server["control_plane"].is_null() {
        line(out, "Control Plane", &server["control_plane"]["version"]);
    }
    let worker = &server["worker_protocol"];
    if !worker.is_null() {
        line(out, "Worker Protocol", &worker["version"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_connection_fields_cannot_create_markup_or_layout() {
        let value = "<error>untrusted</error>\nForged:\u{1b}]0;title\u{7}\u{9b}31m";
        let diagnostic = json!({
            "dw": {},
            "connection": {"server": value, "namespace": value,
                "profile": {"name": value, "source": value},
                "token": {"source": value}},
            "server": {"reachable": false, "error": value},
            "warnings": [value],
            "recommendations": [{"message": value, "command": value}]
        });
        let human = formatter::format(&render(&diagnostic), false);
        assert!(human.contains("<error>untrusted</error>\\nForged:"));
        assert!(!human.contains("\nForged:"));
        assert!(!human.chars().any(|c| c.is_control() && c != '\n'));
        assert_eq!(diagnostic["connection"]["namespace"], value);
    }

    #[test]
    fn failed_connection_keeps_action_order_and_exit_category() {
        let diagnostic = json!({"connection": {"server": "http://127.0.0.1:9", "token": {"present": false}, "tls": {"verify": false}},
            "server": {"reachable": false}, "warnings": []});
        let advice = recommendations(&diagnostic, exit::NETWORK);
        assert_eq!(
            advice
                .iter()
                .map(|item| item["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![
                "server.unreachable",
                "auth.token_missing",
                "tls.verification_disabled"
            ]
        );
        assert_eq!(
            recommendations(&diagnostic, exit::AUTH)[0]["id"],
            "server.error"
        );
    }
}
