//! Output modes and rendering.

use crate::cli::Input;
use crate::error::CliError;
use serde_json::Value;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Table,
    Json,
    Jsonl,
}

impl Mode {
    pub fn machine_readable(self) -> bool {
        self != Mode::Table
    }
}

fn parse_mode(value: &str) -> Option<Mode> {
    match value {
        "table" => Some(Mode::Table),
        "json" => Some(Mode::Json),
        "jsonl" => Some(Mode::Jsonl),
        _ => None,
    }
}

/// Resolves `--json`, then an explicit `--output`, then the selected
/// profile's default, then table. Unknown values are refused so scripts
/// never continue on a silently ignored mode.
pub fn resolve_mode(
    input: &Input,
    profile_output: impl FnOnce() -> Option<String>,
) -> Result<Mode, CliError> {
    if input.flag("json") {
        return Ok(Mode::Json);
    }
    let invalid = || CliError::Invalid("--output must be one of: table, json, jsonl".into());
    if input.provided("output") {
        return match input.opt_str("output") {
            None => Ok(Mode::Table),
            Some(value) => parse_mode(value).ok_or_else(invalid),
        };
    }
    if let Some(value) = profile_output() {
        return parse_mode(&value).ok_or_else(invalid);
    }
    match input.opt_str("output") {
        None => Ok(Mode::Table),
        Some(value) => parse_mode(value).ok_or_else(invalid),
    }
}

pub fn encode(value: &Value) -> String {
    value.to_string()
}

pub fn encode_pretty(value: &Value) -> String {
    format!("{value:#}")
}

/// JSON goes out unformatted, and not at all when quiet.
pub fn print_json(value: &Value) {
    if crate::formatter::verbosity() == crate::formatter::Verbosity::Normal {
        crate::formatter::emit(crate::formatter::Stream::Stdout, &(encode(value) + "\n"));
    }
}

/// A list envelope: one item per line for jsonl, the whole envelope otherwise
/// so counts and cursors survive.
pub fn print_json_list(mode: Mode, envelope: &Value, items_key: &str) {
    if mode == Mode::Jsonl {
        for item in crate::fields::items(envelope.get(items_key)) {
            print_json(item);
        }
        return;
    }
    print_json(envelope);
}

/// A status in the color of its meaning.
pub fn format_status(status: &str) -> String {
    if status.is_empty() {
        return "-".into();
    }
    let token = status
        .split(|c: char| c.is_whitespace() || c == '(' || c == ':')
        .next()
        .unwrap_or(status)
        .to_lowercase();
    let normalized: String = token
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_");
    let tag = match normalized.as_str() {
        "active" | "accepted" | "accepting" | "completed" | "healthy" | "ok" | "ready"
        | "success" | "succeeded" => "info",
        "backoff" | "degraded" | "draining" | "expired" | "full" | "no_slots" | "paused"
        | "pending" | "running" | "saturated" | "stale" | "throttled" | "unavailable"
        | "warning" => "comment",
        "cancelled" | "canceled" | "error" | "failed" | "failure" | "no_active_workers"
        | "timed_out" | "timeout" | "terminated" => "error",
        _ => return status.to_owned(),
    };
    format!("<{tag}>{status}</{tag}>")
}

fn width(text: &str) -> usize {
    text.chars().count()
}

/// Symfony Console's default table style.
/// Visible width of styled cell text.
fn visible_width(text: &str) -> usize {
    width(&crate::formatter::format(text, false))
}

/// Symfony Console's default table style. Headers are `<info>`; cells keep
/// their styles.
pub fn render_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let columns = headers.len();
    let mut widths: Vec<usize> = headers.iter().map(|header| width(header)).collect();
    for row in rows {
        for (index, cell) in row.iter().enumerate().take(columns) {
            widths[index] = widths[index].max(visible_width(cell));
        }
    }
    let border = format!(
        "+{}+",
        widths
            .iter()
            .map(|w| "-".repeat(w + 2))
            .collect::<Vec<_>>()
            .join("+")
    );
    // Symfony pads each cell inside the row format (" %s "); a header's
    // style wraps the padded text, a body cell's own styles wrap its value.
    let pad = |index: usize, cell: &str| {
        format!(
            " {}{} ",
            cell,
            " ".repeat(widths[index] - visible_width(cell))
        )
    };
    let header: Vec<String> = headers
        .iter()
        .enumerate()
        .map(|(index, header)| format!("<info>{}</info>", pad(index, header)))
        .collect();
    let mut lines = vec![
        border.clone(),
        format!("|{}|", header.join("|")),
        border.clone(),
    ];
    for row in rows {
        let cells: Vec<String> = (0..columns)
            .map(|index| pad(index, row.get(index).map(String::as_str).unwrap_or("")))
            .collect();
        lines.push(format!("|{}|", cells.join("|")));
    }
    lines.push(border);
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsed_floats_reencode_exactly() {
        for raw in [
            "[1.4820142857142857]",
            "[124435.71428571429]",
            "[0.7071067811865476]",
        ] {
            let value: Value = serde_json::from_str(raw).unwrap();
            assert_eq!(encode(&value), raw);
        }
    }

    #[test]
    fn table_columns_fit_their_cells() {
        let table = crate::formatter::format(
            &render_table(&["Field", "Value"], &[vec!["name".into(), "dev".into()]]),
            false,
        );
        assert_eq!(table, "+-------+-------+\n| Field | Value |\n+-------+-------+\n| name  | dev   |\n+-------+-------+");
    }
}
