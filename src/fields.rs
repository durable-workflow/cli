//! Reads fields out of the Server's JSON.

use serde_json::Value;

/// The value of a field, unless it's missing or null.
pub fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.get(key).filter(|field| !field.is_null())
}

/// A value for display: a string as it is, anything else as JSON. Missing and
/// null are empty.
pub fn text(value: Option<&Value>) -> String {
    text_or(value, "")
}

/// `text`, with something to show when the value is missing or null.
pub fn text_or(value: Option<&Value>, default: &str) -> String {
    match value {
        None | Some(Value::Null) => default.to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(value) => value.to_string(),
    }
}

/// The trimmed text of a string, number or boolean, unless it's blank.
pub fn scalar(value: Option<&Value>) -> Option<String> {
    let value = value.filter(|value| !value.is_object() && !value.is_array());
    let text = text(value).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// The items of a list. Anything else has none.
pub fn items(value: Option<&Value>) -> &[Value] {
    value
        .and_then(Value::as_array)
        .map_or(&[], |items| items.as_slice())
}

/// The strings of a list, joined for display.
pub fn joined(value: Option<&Value>) -> String {
    let texts: Vec<String> = items(value)
        .iter()
        .filter_map(|item| scalar(Some(item)))
        .collect();
    texts.join(", ")
}

/// A whole number. Anything else counts as 0.
pub fn int(value: Option<&Value>) -> i64 {
    value.and_then(Value::as_i64).unwrap_or(0)
}

/// Whether a field is set to `true`.
pub fn is_true(value: Option<&Value>) -> bool {
    value == Some(&Value::Bool(true))
}

/// Whether a list or an object has something in it.
pub fn filled(value: &Value) -> bool {
    match value {
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
        _ => false,
    }
}

/// `1234567` as `1,234,567`.
pub fn grouped(number: i64) -> String {
    let digits = number.unsigned_abs().to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    if number < 0 {
        text.insert(0, '-');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn values_are_shown_as_text() {
        assert_eq!(text(Some(&json!("a"))), "a");
        assert_eq!(text(Some(&json!(true))), "true");
        assert_eq!(text(Some(&json!(0.25))), "0.25");
        assert_eq!(text(Some(&json!(["a", 1]))), r#"["a",1]"#);
        assert_eq!(text_or(Some(&Value::Null), "-"), "-");
        assert_eq!(scalar(Some(&json!("  x "))), Some("x".into()));
        assert_eq!(scalar(Some(&json!(" "))), None);
        assert_eq!(scalar(Some(&json!({"a": 1}))), None);
    }

    #[test]
    fn numbers_are_grouped() {
        assert_eq!(grouped(1234567), "1,234,567");
        assert_eq!(grouped(-1000), "-1,000");
        assert_eq!(grouped(999), "999");
    }
}
