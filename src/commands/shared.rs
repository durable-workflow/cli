//! What the commands share when they show an answer of the Server.

use crate::{fields, formatter, output};
use serde_json::{json, Value};

/// Names the namespace in the answer, and in each item under `items_key`,
/// where the Server left it out.
pub fn with_namespace(mut value: Value, fallback: &str, items_key: Option<&str>) -> Value {
    fill(&mut value, "namespace", fallback);
    let namespace = fields::text(value.get("namespace"));
    for item in items_key
        .and_then(|key| value.get_mut(key))
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        fill(item, "namespace", &namespace);
    }
    value
}

/// Sets a field that is missing or blank.
pub fn fill(value: &mut Value, key: &str, text: &str) {
    if let Some(object) = value.as_object_mut() {
        if fields::scalar(object.get(key)).is_none() {
            object.insert(key.to_owned(), json!(text));
        }
    }
}

/// A remote value as display text.
pub fn text(value: Option<&Value>) -> String {
    text_or(value, "")
}

/// A remote value as display text, or `default` when it's missing.
pub fn text_or(value: Option<&Value>, default: &str) -> String {
    formatter::display_text(&fields::text_or(value, default))
}

/// A remote value as display text, unless it's blank.
pub fn shown(value: Option<&Value>) -> Option<String> {
    fields::scalar(value).map(|text| formatter::display_text(&text))
}

/// A remote status in its color.
pub fn status_cell(value: Option<&Value>) -> String {
    output::format_status(&text(value))
}

pub fn yes_no(value: Option<&Value>) -> &'static str {
    if fields::is_true(value) {
        "yes"
    } else {
        "no"
    }
}

pub fn write_namespace_line(result: &Value) {
    formatter::writeln_out(&format!(
        "  Namespace: {}",
        text_or(result.get("namespace"), "-")
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_namespace_is_filled_in_where_it_is_missing() {
        let answer = json!({"runs": [{"run_id": "1"}, {"run_id": "2", "namespace": "b"}]});
        assert_eq!(
            with_namespace(answer, "a", Some("runs")),
            json!({
                "runs": [{"run_id": "1", "namespace": "a"}, {"run_id": "2", "namespace": "b"}],
                "namespace": "a",
            })
        );
    }
}
