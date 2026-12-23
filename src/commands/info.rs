//! The text of `server:info`.

use crate::commands::shared::text_or;
use crate::fields;
use serde_json::Value;

pub fn render(info: &Value) -> String {
    let mut lines = vec!["<info>Durable Workflow Server</info>".to_owned()];
    for (label, path) in [
        ("Version", "/version"),
        ("Server ID", "/server_id"),
        ("Default Namespace", "/default_namespace"),
        ("Control Plane", "/control_plane/version"),
        ("Worker Protocol", "/worker_protocol/version"),
    ] {
        lines.push(format!("  {label}: {}", text_or(info.pointer(path), "-")));
    }
    for (title, key) in [
        ("SDK Versions", "supported_sdk_versions"),
        ("Limits", "limits"),
    ] {
        let Some(entries) = info[key].as_object().filter(|entries| !entries.is_empty()) else {
            continue;
        };
        lines.push(String::new());
        lines.push(format!("{title}:"));
        for (name, value) in entries {
            let shown = match value.as_i64() {
                Some(number) => fields::grouped(number),
                None => text_or(Some(value), "-"),
            };
            lines.push(format!(
                "  {}: {shown}",
                text_or(Some(&name.as_str().into()), "")
            ));
        }
    }
    lines.push(String::new());
    lines.push("--json shows everything, including the capabilities.".into());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shows_versions_and_limits() {
        let info = json!({
            "server_id": "srv-1", "version": "3.0.0", "default_namespace": "default",
            "supported_sdk_versions": {"python": ">=1.0"},
            "capabilities": {"signals": true},
            "limits": {"max_payload_bytes": 2097152},
        });
        assert_eq!(
            crate::formatter::format(&render(&info), false),
            "Durable Workflow Server\n  Version: 3.0.0\n  Server ID: srv-1\n  Default Namespace: default\n  Control Plane: -\n  Worker Protocol: -\n\nSDK Versions:\n  python: >=1.0\n\nLimits:\n  max_payload_bytes: 2,097,152\n\n--json shows everything, including the capabilities."
        );
    }
}
