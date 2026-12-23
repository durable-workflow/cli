//! The `--input`, `--input-file` and `--input-encoding` options.

use crate::cli::Input;
use crate::error::CliError;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde_json::Value;
use std::io::Read;

/// The payload the caller gave. A JSON `null` counts as none.
pub fn parse(input: &Input) -> Result<Option<Value>, CliError> {
    let Some((bytes, source)) = source(input)? else {
        return Ok(None);
    };
    match input.opt("input-encoding").flatten().unwrap_or("json") {
        "json" => json(&bytes, source),
        "raw" => text(bytes, source).map(Some),
        "base64" => {
            let decoded = BASE64.decode(bytes.trim_ascii()).map_err(|error| {
                CliError::Invalid(format!("{source} must be valid base64: {error}"))
            })?;
            text(decoded, source).map(Some)
        }
        _ => Err(CliError::Invalid(
            "--input-encoding must be one of: json, raw, base64".into(),
        )),
    }
}

/// An option whose value is a JSON document, such as `--memo`.
pub fn parse_json_option(value: Option<&str>, option: &str) -> Result<Option<Value>, CliError> {
    match value.filter(|value| !value.is_empty()) {
        Some(value) => json(value.as_bytes(), &format!("--{option}")),
        None => Ok(None),
    }
}

/// The arguments of a workflow, signal, query or update. As in the SDKs, a
/// JSON list holds the arguments and any other value is the only one.
pub fn parse_arguments(input: &Input) -> Result<Option<Value>, CliError> {
    Ok(parse(input)?.map(|value| {
        if value.is_array() || is_envelope(&value) {
            value
        } else {
            Value::Array(vec![value])
        }
    }))
}

fn json(bytes: &[u8], source: &str) -> Result<Option<Value>, CliError> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|error| CliError::Invalid(format!("{source} must be valid JSON: {error}")))?;
    Ok((!value.is_null()).then_some(value))
}

fn text(bytes: Vec<u8>, source: &str) -> Result<Value, CliError> {
    String::from_utf8(bytes)
        .map(Value::String)
        .map_err(|_| CliError::Invalid(format!("{source} must be UTF-8 text.")))
}

/// Whether the caller wrote a complete payload envelope, which goes out as is.
fn is_envelope(value: &Value) -> bool {
    value["codec"].is_string()
        && (value["blob"].is_string() || value["external_payload"].is_object())
}

fn source(input: &Input) -> Result<Option<(Vec<u8>, &'static str)>, CliError> {
    let inline = input
        .opt("input")
        .flatten()
        .filter(|value| !value.is_empty());
    let file = input
        .opt("input-file")
        .flatten()
        .filter(|value| !value.is_empty());
    match (inline, file) {
        (Some(_), Some(_)) => Err(CliError::Invalid(
            "Use either --input or --input-file, not both.".into(),
        )),
        (_, Some(path)) => Ok(Some((read_file(path)?, "--input-file"))),
        (Some(inline), None) => Ok(Some((inline.as_bytes().to_vec(), "--input"))),
        (None, None) => Ok(None),
    }
}

fn read_file(path: &str) -> Result<Vec<u8>, CliError> {
    let mut contents = Vec::new();
    if path == "-" {
        return std::io::stdin()
            .read_to_end(&mut contents)
            .map(|_| contents)
            .map_err(|_| CliError::Invalid("--input-file could not read from stdin.".into()));
    }
    let unreadable = || CliError::Invalid(format!("--input-file must be a readable file: {path}"));
    if !std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return Err(unreadable());
    }
    let mut file = std::fs::File::open(path).map_err(|_| unreadable())?;
    file.read_to_end(&mut contents)
        .map_err(|_| CliError::Invalid(format!("--input-file could not be read: {path}")))?;
    Ok(contents)
}

/// Operator preview for the public ProtectedValue Avro header and opaque
/// external envelopes. Reading the label needs no payload key or network I/O.
pub fn operator_payload_label(value: &Value) -> Option<&'static str> {
    const PROTECTED_HEADER: &[u8] = b"\xC3\x01\x0B\xA7\x0C\x3F\xD6\xC3\x11\xCA";

    if value.as_object().is_some_and(|fields| fields.len() == 2)
        && value["$type"] == "protected"
        && value["version"].as_u64().is_some_and(|version| version > 0)
    {
        return Some("Protected payload");
    }
    if value["codec"] == "avro" && value["external_payload"].is_object() {
        return Some("External payload unavailable");
    }
    let blob = if value["codec"] == "avro" {
        value["blob"].as_str()
    } else {
        value.as_str()
    }?;
    let head = blob.get(..16)?;
    BASE64
        .decode(head)
        .is_ok_and(|bytes| bytes.starts_with(PROTECTED_HEADER))
        .then_some("Protected payload")
}

/// Replace only structured payload envelopes in human-readable history.
pub fn project_operator_payloads(value: &mut Value) {
    if let Some(label) = value
        .as_object()
        .and_then(|_| operator_payload_label(value))
    {
        *value = Value::String(label.to_owned());
        return;
    }
    match value {
        Value::Object(fields) => fields.values_mut().for_each(project_operator_payloads),
        Value::Array(items) => items.iter_mut().for_each(project_operator_payloads),
        _ => {}
    }
}
