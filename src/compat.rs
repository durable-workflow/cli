//! Whether this `dw` can operate a Server, from the Server's cluster info.

use crate::error::CliError;
use crate::fields;
use semver::{Prerelease, Version, VersionReq};
use serde_json::{json, Value};

/// The control-plane version this CLI sends.
pub const CONTROL_PLANE_VERSION: &str = "2";
pub const NEXT_STEP: &str =
    "Upgrade dw, pin dw to a supported release, or connect to a compatible server.";

const REQUEST_CONTRACT_SCHEMA: &str = "durable-workflow.v2.control-plane-request.contract";
const REQUEST_CONTRACT_VERSION: i64 = 1;

/// A Server this `dw` can't operate: exit code 8, with the diagnostic under
/// `compatibility` in the JSON error.
#[derive(Debug, Clone, PartialEq)]
pub struct CompatibilityFailure {
    pub message: String,
    pub diagnostic: Value,
}

/// Why this `dw` can't operate the Server, if it can't.
pub fn problem(info: &Value, cli_version: &str) -> Option<String> {
    let control_plane = &info["control_plane"];
    let version = fields::text_or(control_plane.get("version"), "missing");
    if version != CONTROL_PLANE_VERSION {
        return Some(format!(
            "the Server's control_plane.version is [{version}], not {CONTROL_PLANE_VERSION}."
        ));
    }
    if let Some(window) = supported_versions(info) {
        if !includes(&window, cli_version) {
            return Some(format!("the Server supports dw {window}."));
        }
    }
    let contract = &control_plane["request_contract"];
    if contract["schema"] != REQUEST_CONTRACT_SCHEMA
        || contract["version"] != REQUEST_CONTRACT_VERSION
    {
        return Some(format!(
            "the Server's control_plane.request_contract is [{} v{}], not {REQUEST_CONTRACT_SCHEMA} v{REQUEST_CONTRACT_VERSION}.",
            fields::text_or(contract.get("schema"), "missing"),
            fields::text_or(contract.get("version"), "missing"),
        ));
    }
    None
}

/// Refuses a Server that this `dw` can't operate.
pub fn assert_compatible(info: &Value, cli_version: &str) -> Result<(), CompatibilityFailure> {
    let Some(detail) = problem(info, cli_version) else {
        return Ok(());
    };
    let server_version = fields::text_or(info.get("version"), "unknown");
    Err(CompatibilityFailure {
        message: format!("dw {cli_version} can't be used with Server {server_version}: {detail}"),
        diagnostic: json!({
            "cli_version": cli_version,
            "server_version": server_version,
            "server_supported_cli_versions": supported_versions(info),
            "control_plane": {
                "client_version": CONTROL_PLANE_VERSION,
                "server_version": info["control_plane"]["version"],
            },
            "next_step": NEXT_STEP,
            "detail": detail,
        }),
    })
}

fn supported_versions(info: &Value) -> Option<String> {
    fields::scalar(info.pointer("/client_compatibility/clients/cli/supported_versions"))
}

/// A development build counts as the release it leads to.
fn includes(window: &str, version: &str) -> bool {
    let (Ok(window), Ok(mut version)) = (VersionReq::parse(window), Version::parse(version)) else {
        return false;
    };
    version.pre = Prerelease::EMPTY;
    window.matches(&version)
}

/// Refuses an option value that the Server's published request contract
/// doesn't list, and names the right one for a known alias.
pub fn check_value(
    info: &Value,
    operation: &str,
    field: &str,
    option: &str,
    value: &str,
) -> Result<(), CliError> {
    let definition =
        &info["control_plane"]["request_contract"]["operations"][operation]["fields"][field];
    if let Some(replacement) = definition["rejected_aliases"][value].as_str() {
        return Err(CliError::Invalid(format!(
            "{option} doesn't accept [{value}]; use [{replacement}]."
        )));
    }
    let accepted = fields::items(definition.get("canonical_values"));
    if accepted.is_empty() || accepted.iter().any(|accepted| accepted == value) {
        return Ok(());
    }
    Err(CliError::Invalid(format!(
        "{option} must be one of [{}]; got [{value}].",
        fields::joined(definition.get("canonical_values"))
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> Value {
        serde_json::from_str(include_str!("compat/fixtures/cluster-info.json")).unwrap()
    }

    #[test]
    fn the_current_server_accepts_this_dw_and_refuses_another_major() {
        let info = server();
        assert_eq!(assert_compatible(&info, "2.5.0"), Ok(()));
        assert_eq!(assert_compatible(&info, "2.5.0-dev"), Ok(()));
        let failure = assert_compatible(&info, "9.0.0").unwrap_err();
        assert_eq!(
            failure.message,
            "dw 9.0.0 can't be used with Server 3.75.1: the Server supports dw >=2.0.0,<3.0.0."
        );
        assert_eq!(
            failure.diagnostic["server_supported_cli_versions"],
            ">=2.0.0,<3.0.0"
        );
    }

    #[test]
    fn another_protocol_is_refused() {
        assert_eq!(
            problem(&json!({"version": "3.0.0"}), "2.5.0").unwrap(),
            "the Server's control_plane.version is [missing], not 2."
        );
        let mut info = server();
        info["control_plane"]["request_contract"]["version"] = json!(2);
        assert!(problem(&info, "2.5.0").unwrap().contains(
            "request_contract is [durable-workflow.v2.control-plane-request.contract v2]"
        ));
    }

    #[test]
    fn a_server_without_a_version_window_is_accepted() {
        let mut info = server();
        info["client_compatibility"] = Value::Null;
        assert_eq!(problem(&info, "9.0.0"), None);
    }

    #[test]
    fn option_values_follow_the_request_contract() {
        let info = json!({"control_plane": {"request_contract": {"operations": {"start": {"fields": {
            "duplicate_policy": {
                "canonical_values": ["fail", "use-existing"],
                "rejected_aliases": {"use_existing": "use-existing"},
            },
        }}}}}});
        let check = |field: &str, value: &str| {
            check_value(&info, "start", field, "--duplicate-policy", value)
                .map_err(|error| error.message().to_owned())
        };
        assert_eq!(check("duplicate_policy", "fail"), Ok(()));
        assert_eq!(check("other", "anything"), Ok(()));
        assert_eq!(
            check("duplicate_policy", "use_existing"),
            Err("--duplicate-policy doesn't accept [use_existing]; use [use-existing].".into())
        );
        assert_eq!(
            check("duplicate_policy", "newest"),
            Err("--duplicate-policy must be one of [fail, use-existing]; got [newest].".into())
        );
    }
}
