//! The 2.x `--input`, `--input-file` and `--input-encoding` options, and the
//! limits PHP's JSON encoder puts on the request body that carries them.

use crate::cli::Input;
use crate::error::CliError;
use crate::php_json;
use durable_workflow::PayloadEnvelope;
use serde_json::{json, Value};
use std::io::Read;

/// The deepest body nesting PHP's encoder sends.
const MAX_ENCODE_NESTING: usize = 512;

const MALFORMED_UTF8: &str = "Malformed UTF-8 characters, possibly incorrectly encoded";
const NON_FINITE: &str = "Inf and NaN cannot be JSON encoded";

/// A payload the caller supplied.
#[derive(Debug)]
pub struct Payload {
    pub value: Value,
    /// Why PHP could decode this value but not encode it into a request.
    unencodable: Option<&'static str>,
}

impl Payload {
    /// JSON `null`, for options 2.x sends as given even when null.
    pub fn null() -> Self {
        Payload {
            value: Value::Null,
            unencodable: None,
        }
    }

    fn text(bytes: Vec<u8>) -> Self {
        match String::from_utf8(bytes) {
            Ok(text) => Payload {
                value: Value::String(text),
                unencodable: None,
            },
            Err(error) => Payload {
                value: Value::String(String::from_utf8_lossy(error.as_bytes()).into_owned()),
                unencodable: Some(MALFORMED_UTF8),
            },
        }
    }
}

/// The 2.x `parseInputOption()`: the decoded payload, or `None` when no
/// input was given. The encoding is only checked when there is input.
pub fn parse(input: &Input) -> Result<Option<Payload>, CliError> {
    let Some((bytes, source)) = source(input)? else {
        return Ok(None);
    };
    let encoding = input.opt("input-encoding").flatten().unwrap_or("json");
    match encoding {
        "json" => {
            let decoded = php_json::decode(&bytes).map_err(|error| {
                CliError::Invalid(format!("{source} must be valid JSON: {}", error.message()))
            })?;
            // A JSON `null` is no input at all, as in 2.x. An infinite
            // number is held as null too, but it is input PHP cannot send.
            if decoded.value.is_null() && !decoded.non_finite {
                return Ok(None);
            }
            Ok(Some(Payload {
                value: decoded.value,
                unencodable: decoded.non_finite.then_some(NON_FINITE),
            }))
        }
        "raw" => Ok(Some(Payload::text(bytes))),
        "base64" => base64_decode(trim(&bytes))
            .map(|decoded| Some(Payload::text(decoded)))
            .ok_or_else(|| {
                CliError::Invalid(format!(
                    "{source} must be valid base64 when --input-encoding=base64."
                ))
            }),
        _ => Err(CliError::Invalid(
            "--input-encoding must be one of: json, raw, base64".into(),
        )),
    }
}

/// The 2.x `parseJsonOption()`: an option whose value is a JSON document,
/// such as `--memo`. Absent or empty means no value; so does JSON `null`.
pub fn parse_json_option(value: Option<&str>, option: &str) -> Result<Option<Payload>, CliError> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let decoded = php_json::decode(value.as_bytes()).map_err(|error| {
        CliError::Invalid(format!(
            "--{option} must be valid JSON: {}",
            error.message()
        ))
    })?;
    if decoded.value.is_null() && !decoded.non_finite {
        return Ok(None);
    }
    Ok(Some(Payload {
        value: decoded.value,
        unencodable: decoded.non_finite.then_some(NON_FINITE),
    }))
}

/// The arguments of a workflow, signal, query or update. As in the SDKs, a
/// JSON list holds the arguments and any other value is the only one. 2.x sent
/// an object as the list of its values, so its field names were lost.
pub fn parse_arguments(input: &Input) -> Result<Option<Payload>, CliError> {
    Ok(parse(input)?.map(|mut payload| {
        if !payload.value.is_array() && !is_envelope(&payload.value) {
            payload.value = Value::Array(vec![payload.value]);
        }
        payload
    }))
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

/// PHP `trim()` of bytes.
fn trim(bytes: &[u8]) -> &[u8] {
    let blank = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0 | 0x0b);
    let start = bytes
        .iter()
        .position(|byte| !blank(byte))
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|byte| !blank(byte))
        .map_or(start, |end| end + 1);
    &bytes[start..end]
}

/// PHP `base64_decode($value, true)`: tabs, newlines, carriage returns and
/// spaces are skipped; padding is optional but must be complete when given,
/// and nothing may follow it.
fn base64_decode(text: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut accumulator, mut count, mut padding) = (0u32, 0usize, 0usize);
    for &byte in text {
        let sextet = match byte {
            b'=' => {
                padding += 1;
                continue;
            }
            b'\t' | b'\n' | b'\r' | b' ' => continue,
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        if padding > 0 {
            return None;
        }
        accumulator = (accumulator << 6) | u32::from(sextet);
        count += 1;
        if count % 4 == 0 {
            out.extend_from_slice(&accumulator.to_be_bytes()[1..]);
            accumulator = 0;
        }
    }
    match count % 4 {
        1 => return None,
        2 => out.push((accumulator >> 4) as u8),
        3 => out.extend_from_slice(&((accumulator >> 2) as u16).to_be_bytes()),
        _ => {}
    }
    if padding > 0 && (padding > 2 || (count + padding) % 4 != 0) {
        return None;
    }
    Some(out)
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
    if base64_decode(&blob.as_bytes()[..blob.len().min(16)])
        .is_some_and(|bytes| bytes.starts_with(PROTECTED_HEADER))
    {
        return Some("Protected payload");
    }
    None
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

/// A worker-protocol payload as the SDKs send it: a `{codec, blob}` envelope
/// holding the fixed Avro Value schema. The Rust SDK encodes it, so the
/// bytes match every SDK's. Native and published PHP Server refuse a plain
/// JSON workflow result, activity argument or activity result.
///
/// A value that already is a payload is sent unchanged: an object naming a
/// `codec`, such as an envelope copied from a leased task or an external
/// payload reference, which the Server reads as an envelope whatever else it
/// holds. A string that is a complete base64 Avro Value blob, the 2.x form of
/// `--complete-result`, is sent as that blob's envelope. Any other JSON value
/// is encoded.
pub fn worker_payload(value: &Value, option: &str) -> Result<Value, CliError> {
    match explicit_payload(value) {
        Some(payload) => Ok(payload),
        None => avro_envelope(value, option),
    }
}

/// Like [`worker_payload`], for an argument list: as in the SDKs, `null`
/// is no arguments and any other value that is not a list is the only one.
pub fn worker_arguments(value: &Value, option: &str) -> Result<Value, CliError> {
    if let Some(payload) = explicit_payload(value) {
        return Ok(payload);
    }
    match value {
        Value::Null => avro_envelope(&json!([]), option),
        Value::Array(_) => avro_envelope(value, option),
        other => avro_envelope(&Value::Array(vec![other.clone()]), option),
    }
}

/// A value the caller already encoded, as the envelope to send.
pub fn explicit_payload(value: &Value) -> Option<Value> {
    match value {
        Value::Object(fields) if fields.contains_key("codec") => Some(value.clone()),
        Value::String(blob) if is_avro_blob(blob) => Some(json!({"codec": "avro", "blob": blob})),
        _ => None,
    }
}

/// Whether `blob` is one complete Avro Value in single-object framing, as
/// the SDK decodes it.
fn is_avro_blob(blob: &str) -> bool {
    durable_workflow::decode_avro_value(&PayloadEnvelope {
        codec: durable_workflow::DEFAULT_CODEC.to_owned(),
        blob: blob.to_owned(),
    })
    .is_ok()
}

fn avro_envelope(value: &Value, option: &str) -> Result<Value, CliError> {
    let envelope = PayloadEnvelope::avro(value).map_err(|error| {
        CliError::Invalid(format!(
            "{option} could not be encoded as an Avro payload: {error}"
        ))
    })?;
    Ok(json!({"codec": envelope.codec, "blob": envelope.blob}))
}

/// The JSON value an Avro payload envelope holds, when the SDK can decode it.
/// A protected or external payload has none.
pub fn decoded_payload(envelope: &Value) -> Option<Value> {
    let envelope: PayloadEnvelope = serde_json::from_value(envelope.clone()).ok()?;
    durable_workflow::decode_payload::<Value>(&envelope).ok()
}

/// The workflow-task command fields that carry a payload: published PHP
/// Server's `WorkflowCommandNormalizer::PAYLOAD_ENVELOPE_FIELDS`, which
/// Native checks the same way. `true` marks an argument list.
const COMMAND_PAYLOADS: &[(&str, &str, bool)] = &[
    ("complete_workflow", "result", false),
    ("complete_update", "result", false),
    ("record_side_effect", "result", false),
    ("schedule_activity", "arguments", true),
    ("start_child_workflow", "arguments", true),
    ("continue_as_new", "arguments", true),
    ("signal_external_workflow", "arguments", true),
    ("record_local_activity", "arguments", true),
    ("record_local_activity", "result", false),
    ("start_service_operation", "request_payload", false),
    ("upsert_memo", "entries", false),
];

/// Commands whose payload the Server requires, filled in when absent: a
/// workflow that completes without a result returns null, and an activity
/// or child started without arguments gets none. `continue_as_new` without
/// arguments keeps the run's own, so it is left alone.
const REQUIRED_COMMAND_PAYLOADS: &[(&str, &str)] = &[
    ("complete_workflow", "result"),
    ("schedule_activity", "arguments"),
    ("start_child_workflow", "arguments"),
];

/// Encodes the payload fields of one workflow-task command as
/// [`worker_payload`] does. Anything that is not a command object, and every
/// other field, is sent as given.
pub fn encode_command_payloads(command: &mut Value, option: &str) -> Result<(), CliError> {
    let Some(fields) = command.as_object_mut() else {
        return Ok(());
    };
    let Some(kind) = fields
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return Ok(());
    };
    for (_, field, arguments) in COMMAND_PAYLOADS.iter().filter(|(name, ..)| *name == kind) {
        let given = fields.get(*field).filter(|value| !value.is_null());
        if given.is_none() && !REQUIRED_COMMAND_PAYLOADS.contains(&(kind.as_str(), *field)) {
            continue;
        }
        let value = given.cloned().unwrap_or(Value::Null);
        let label = format!("{option} {field}");
        let encoded = if *arguments {
            worker_arguments(&value, &label)?
        } else {
            worker_payload(&value, &label)?
        };
        fields.insert((*field).to_owned(), encoded);
    }
    Ok(())
}

/// The request body PHP sends, or the refusal its JSON encoder raises while
/// sending it, reported as 2.x reports a request that never left: after the
/// compatibility preflight, as a transport failure.
pub fn request_body(body: Value, payloads: &[Option<&Payload>]) -> Result<Value, CliError> {
    let refusal = if php_json::nesting(&body) > MAX_ENCODE_NESTING {
        Some("Maximum stack depth exceeded")
    } else {
        payloads
            .iter()
            .flatten()
            .find_map(|payload| payload.unencodable)
    };
    match refusal {
        Some(reason) => Err(CliError::Network(format!(
            "Server unreachable: Invalid value for \"json\" option: {reason}"
        ))),
        None => Ok(body_shape(body)),
    }
}

/// The body in PHP's array shape, except for `input`, which goes out as the
/// caller wrote it: an empty object stays an object.
fn body_shape(body: Value) -> Value {
    let Value::Object(fields) = body else {
        return php_json::php_array_shape(body);
    };
    if fields.is_empty() {
        return php_json::php_array_shape(Value::Object(fields));
    }
    Value::Object(
        fields
            .into_iter()
            .map(|(key, value)| match key.as_str() {
                "input" => (key, value),
                "action" => (key, body_shape(value)),
                _ => (key, php_json::php_array_shape(value)),
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded(text: &str) -> Option<String> {
        base64_decode(text.as_bytes()).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    #[test]
    fn base64_follows_php_strict_decoding() {
        for (text, expected) in [
            ("YWJj", Some("abc")),
            ("YWJ", Some("ab")),
            ("YWI=", Some("ab")),
            ("YQ", Some("a")),
            ("YW Jj", Some("abc")),
            ("YW\tJj\n", Some("abc")),
            ("", Some("")),
            ("Y", None),
            ("YW=j", None),
            ("YWI==", None),
            ("YQ=", None),
            ("YQ===", None),
            ("YWJj====", None),
            ("YW\x0bJj", None),
            ("YW_j", None),
            ("YWI=YWI=", None),
        ] {
            assert_eq!(decoded(text).as_deref(), expected, "{text:?}");
        }
    }

    #[test]
    fn request_body_keeps_the_input_as_written() {
        let input = json!([{"note": {}, "0": "x"}]);
        for body in [json!({"input": input}), json!({"action": {"input": input}})] {
            assert_eq!(request_body(body.clone(), &[]).unwrap(), body);
        }
        assert_eq!(
            request_body(json!({"memo": {}}), &[]).unwrap(),
            json!({"memo": []})
        );
    }

    #[test]
    fn request_body_reports_what_php_cannot_encode() {
        let deep = (0..511).fold(Value::Array(vec![]), |inner, _| Value::Array(vec![inner]));
        let body = serde_json::json!({"action": {"input": deep}});
        let error = request_body(body, &[]).unwrap_err();
        assert_eq!(error.exit_code(), 3);
        assert_eq!(
            error.message(),
            "Server unreachable: Invalid value for \"json\" option: Maximum stack depth exceeded"
        );
        let binary = Payload::text(vec![0xff]);
        assert!(request_body(serde_json::json!({}), &[Some(&binary)])
            .unwrap_err()
            .message()
            .ends_with(MALFORMED_UTF8));
        assert_eq!(
            request_body(serde_json::json!({"a": {}}), &[None]).unwrap(),
            serde_json::json!({"a": []})
        );
    }
}
