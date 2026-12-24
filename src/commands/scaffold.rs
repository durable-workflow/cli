//! `scaffold`: writes ready-to-run workers and clients for places without a
//! Durable Workflow SDK. The files are templates embedded from
//! `src/scaffold/`; scripts/ci/test_scaffold.py runs them against a Server.

use crate::cli::Input;
use crate::error::CliError;
use crate::formatter::{self, display_text};
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// The first Server that tries an activity until it succeeds (Server #2106).
/// Every generated file names it.
const MINIMUM_SERVER: &str = "3.77.1";

/// What each script needs from a Server, where these settings are off by default.
const ACTIVITY_SETTINGS: &str = "  DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED=true
  DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED=true
  DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED=true";
const WORKFLOW_SETTINGS: &str = "  DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED=true
  DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED=true
  DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED=true
  DW_AVRO_JSON_SIGNAL_INPUT_ENABLED=true  (only for signals from the script of dw scaffold client)";
const CLIENT_SETTINGS: &str = "  DW_AVRO_JSON_SIGNAL_INPUT_ENABLED=true          (for signal)
  DW_AVRO_JSON_UPDATE_INPUT_ENABLED=true          (for update)
  DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED=true  (for message)";

struct Template {
    /// The file name, or its ending when it starts with the workflow or
    /// activity type.
    file: &'static str,
    text: &'static str,
    executable: bool,
}

struct Language {
    library: Template,
    activity: Template,
    workflow: Template,
    client: Template,
    /// Between the words of a file name.
    separator: &'static str,
    /// Makes text safe between the quotes the templates put around it.
    escape: fn(&str) -> String,
}

const BASH: Language = Language {
    library: Template {
        file: "avro_json.sh",
        text: include_str!("../scaffold/bash/avro_json.sh"),
        executable: false,
    },
    activity: Template {
        file: "activity-worker.sh",
        text: include_str!("../scaffold/bash/activity_worker.sh"),
        executable: true,
    },
    workflow: Template {
        file: "workflow-worker.sh",
        text: include_str!("../scaffold/bash/workflow_worker.sh"),
        executable: true,
    },
    client: Template {
        file: "client.sh",
        text: include_str!("../scaffold/bash/client.sh"),
        executable: true,
    },
    separator: "-",
    escape: shell_escape,
};
const PYTHON: Language = Language {
    library: Template {
        file: "avro_json.py",
        text: include_str!("../scaffold/python/avro_json.py"),
        executable: false,
    },
    activity: Template {
        file: "activity_worker.py",
        text: include_str!("../scaffold/python/activity_worker.py"),
        executable: true,
    },
    workflow: Template {
        file: "workflow_worker.py",
        text: include_str!("../scaffold/python/workflow_worker.py"),
        executable: true,
    },
    client: Template {
        file: "client.py",
        text: include_str!("../scaffold/python/client.py"),
        executable: true,
    },
    separator: "_",
    escape: python_escape,
};

pub fn run(input: &Input) -> Result<i32, CliError> {
    let invalid = |message: &str| Err(CliError::Invalid(message.into()));
    let what = input.arg("what").unwrap_or_default();
    let language = match input.opt_str("lang") {
        Some("bash") => BASH,
        Some("python") => PYTHON,
        _ => return invalid("--lang must be bash or python."),
    };
    let library = language.library;
    let script = match (what, input.opt_str("kind")) {
        ("worker", Some("activity")) => language.activity,
        ("worker", Some("workflow")) => language.workflow,
        ("worker", _) => return invalid("A worker needs --kind=activity or --kind=workflow."),
        ("client", None) => language.client,
        ("client", Some(_)) => return invalid("--kind applies only to a worker."),
        _ => return invalid("Choose what to write: dw scaffold worker or dw scaffold client."),
    };
    let name = match input.opt_str("type") {
        Some(name) => name,
        None if what == "client" => "greeting",
        None => return invalid("A worker needs --type, the activity or workflow type it runs."),
    };
    let queue = input.opt_str("queue").unwrap_or("default");
    for (option, value) in [("--type", name), ("--queue", queue)] {
        if value.trim().is_empty() || value.chars().any(char::is_control) {
            return Err(CliError::Invalid(format!(
                "{option} must be a name without control characters."
            )));
        }
    }

    let directory = PathBuf::from(input.opt_str("out").unwrap_or("."));
    let script_file = match (what, slug(name, language.separator)) {
        ("client", _) => script.file.to_owned(),
        (_, slug) if slug.is_empty() => script.file.to_owned(),
        (_, slug) => format!("{slug}{}{}", language.separator, script.file),
    };
    let render = |template: &Template| {
        fill(
            // A checkout on Windows can turn the line endings into CRLF.
            &template.text.replace("\r\n", "\n"),
            &[
                ("server", MINIMUM_SERVER),
                ("file", &script_file),
                ("type", &(language.escape)(name)),
                ("queue", &(language.escape)(queue)),
                ("comment_type", &display_text(name)),
            ],
        )
    };
    let files = [
        (
            directory.join(library.file),
            render(&library),
            library.executable,
        ),
        (
            directory.join(&script_file),
            render(&script),
            script.executable,
        ),
    ];

    // Refuse before writing anything. A file that already holds the same
    // text, such as the library two workers share, isn't in the way.
    if !input.flag("force") {
        let changed: Vec<_> = files
            .iter()
            .filter(|(path, text, _)| {
                path.symlink_metadata().is_ok()
                    && std::fs::read(path).map_or(true, |found| found != text.as_bytes())
            })
            .map(|(path, ..)| shown(path))
            .collect();
        if !changed.is_empty() {
            return Err(CliError::Invalid(format!(
                "Not overwriting {}. Choose another --out, or replace it with --force.",
                changed.join(" or ")
            )));
        }
    }
    std::fs::create_dir_all(&directory).map_err(|error| failure(&directory, &error))?;
    for (path, text, executable) in &files {
        write(path, text, *executable).map_err(|error| failure(path, &error))?;
        formatter::writeln_out(&format!("Wrote {}", formatter::escape(&shown(path))));
    }
    let script = formatter::escape(&shown(&files[1].0));
    formatter::writeln_out(&match (what, input.opt_str("kind")) {
        ("client", _) => format!("Run {script} without arguments to see its commands."),
        (_, Some("workflow")) => format!(
            "Edit handle() in {script}, then run it. Its example step runs the activity greet."
        ),
        _ => format!("Edit handle() in {script}, then run it."),
    });
    formatter::writeln_out(&format!(
        "It needs Durable Workflow Server {MINIMUM_SERVER} or later. dw server:start-dev is ready for it.\n\
         On another Server, turn on:\n{}",
        match (what, input.opt_str("kind")) {
            ("client", _) => CLIENT_SETTINGS,
            (_, Some("activity")) => ACTIVITY_SETTINGS,
            _ => WORKFLOW_SETTINGS,
        }
    ));
    Ok(0)
}

fn shown(path: &Path) -> String {
    display_text(&path.to_string_lossy())
}

fn failure(path: &Path, error: &std::io::Error) -> CliError {
    CliError::Failure(format!("Cannot write {}: {error}", shown(path)))
}

fn write(path: &Path, text: &str, executable: bool) -> std::io::Result<()> {
    let mut file = std::fs::File::create(path)?;
    file.write_all(text.as_bytes())?;
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = file.metadata()?.permissions().mode();
        // Executable for whoever may read it, as the umask left it.
        file.set_permissions(std::fs::Permissions::from_mode(
            mode | ((mode & 0o444) >> 2),
        ))?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    Ok(())
}

/// The type as the start of a file name: `Orders\ChargeCard` is
/// `orders-chargecard`.
fn slug(name: &str, separator: &str) -> String {
    name.split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(separator)
        .to_ascii_lowercase()
}

/// For single quotes, which end only at the next single quote.
fn shell_escape(text: &str) -> String {
    text.replace('\'', r"'\''")
}

/// For double quotes. The text has no control characters.
fn python_escape(text: &str) -> String {
    text.replace('\\', r"\\").replace('"', r#"\""#)
}

/// Replaces each `{{name}}` in one pass, so a value is never read as a
/// placeholder.
fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut text = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        let (before, tail) = rest.split_at(start);
        text.push_str(before);
        let placeholder = tail[2..].split_once("}}").and_then(|(name, after)| {
            let (_, value) = values.iter().find(|(known, _)| *known == name)?;
            Some((value, after))
        });
        if let Some((value, after)) = placeholder {
            text.push_str(value);
            rest = after;
        } else {
            text.push_str("{{");
            rest = &tail[2..];
        }
    }
    text.push_str(rest);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_quoted_and_never_expanded_again() {
        let values = [
            ("type", shell_escape("it's {{queue}} $(id)")),
            ("queue", "q".into()),
        ];
        let values: Vec<_> = values
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        assert_eq!(
            fill("T='{{type}}' Q={{queue}} {{other}} {{", &values),
            r"T='it'\''s {{queue}} $(id)' Q=q {{other}} {{"
        );
    }

    #[test]
    fn a_type_becomes_a_plain_file_name() {
        assert_eq!(slug(r"Orders\ChargeCard", "_"), "orders_chargecard");
        assert_eq!(slug("../../etc/passwd", "-"), "etc-passwd");
        assert_eq!(slug("注文", "-"), "");
    }

    #[test]
    fn templates_have_no_unknown_placeholders() {
        let templates = [BASH, PYTHON].map(|language| {
            [
                language.library,
                language.activity,
                language.workflow,
                language.client,
            ]
        });
        for template in templates.as_flattened() {
            for piece in template.text.split("{{").skip(1) {
                let name = piece.split("}}").next().unwrap();
                assert!(
                    ["server", "file", "type", "queue", "comment_type"].contains(&name),
                    "{}: {name}",
                    template.file
                );
            }
        }
    }
}
