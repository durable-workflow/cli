//! Every CLI-owned request fixture in tests/fixtures/control-plane, sent by
//! the built `dw`. The fixtures are public conformance sources
//! (docs/conformance.md), so the CLI must send exactly the method, path, query
//! and body they declare.

use serde_json::{json, Map, Value};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::thread;

const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../tests/fixtures/control-plane"
);

/// The JSON a worker-protocol command sends is also carried as an Avro
/// envelope (cli#194). These fields hold it; the fixtures predate it.
const AVRO_FIELDS: [(&str, &str); 3] = [
    ("activity-complete", "/result"),
    ("query-task-complete", "/result_envelope"),
    ("workflow-task-complete", "/commands/0/arguments"),
];

struct Request {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    body: Value,
}

fn read_request(stream: &mut TcpStream) -> Request {
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    let end = loop {
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            break end + 4;
        }
        let size = stream.read(&mut buffer).unwrap();
        assert!(size > 0, "request ended inside its headers");
        bytes.extend_from_slice(&buffer[..size]);
    };
    let head = String::from_utf8(bytes[..end].to_vec()).unwrap();
    let length = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, length)| length.trim().parse::<usize>().unwrap());
    while bytes.len() < end + length {
        let size = stream.read(&mut buffer).unwrap();
        assert!(size > 0, "request ended inside its body");
        bytes.extend_from_slice(&buffer[..size]);
    }
    let mut line = head.lines().next().unwrap().split(' ');
    let method = line.next().unwrap().to_owned();
    let url = reqwest::Url::parse(&format!("http://fixture{}", line.next().unwrap())).unwrap();
    Request {
        method,
        path: url.path().to_owned(),
        query: url.query_pairs().into_owned().collect(),
        body: match length {
            0 => Value::Null,
            _ => serde_json::from_slice(&bytes[end..]).unwrap(),
        },
    }
}

/// Answer cluster discovery and one command request, then return the latter.
fn serve(listener: &TcpListener, response: &Value, requests: &mpsc::Sender<Request>) {
    let info = include_str!("../src/compat/fixtures/cluster-info-php-2.11.8.json");
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        let request = read_request(&mut stream);
        let payload = if request.path == "/api/cluster/info" {
            info.to_owned()
        } else {
            response.to_string()
        };
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
             X-Durable-Workflow-Control-Plane-Version: 2\r\n\
             X-Durable-Workflow-Protocol-Version: 1.20\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(payload.as_bytes()).unwrap();
        if request.path != "/api/cluster/info" && requests.send(request).is_err() {
            return;
        }
    }
}

/// `workflow-task-complete` is `workflow-task:complete`, and
/// `task-queue-build-id-drain` is `task-queue:drain`.
fn command_name(fixture: &str) -> String {
    let fixture = fixture.replace("-build-id-", "-");
    let catalog: Value = serde_json::from_str(include_str!("../src/catalog.json")).unwrap();
    catalog["commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|command| command["name"].as_str())
        .find(|name| name.replace(':', "-") == fixture)
        .unwrap_or_else(|| panic!("no command for fixture {fixture}"))
        .to_owned()
}

fn arguments(argv: &Map<String, Value>) -> Vec<String> {
    let mut arguments = Vec::new();
    for (name, value) in argv {
        let values = value.as_array().cloned().unwrap_or(vec![value.clone()]);
        for value in values {
            arguments.push(match (name.starts_with("--"), &value) {
                (true, Value::Bool(true)) => name.clone(),
                (true, value) => format!("{name}={}", value.as_str().unwrap()),
                (false, value) => value.as_str().unwrap().to_owned(),
            });
        }
    }
    arguments
}

/// The fixture's response, with the envelope a current Server puts around
/// workflow and worker-protocol responses.
fn response(fixture: &Value) -> Value {
    let mut response = match &fixture["response_body"] {
        Value::Null => {
            json!({"workflow_id": "wf-polyglot-231", "run_id": "run-1", "outcome": "accepted"})
        }
        body => body.clone(),
    };
    let operation = fixture["operation"].as_str().unwrap();
    if fixture["request"]["path"]
        .as_str()
        .unwrap()
        .starts_with("/worker/")
    {
        response["protocol_version"] = json!("1.20");
    } else if let Some(operation) = operation.strip_prefix("workflow.") {
        response["control_plane"] = json!({
            "schema": "durable-workflow.v2.control-plane-response",
            "version": 1,
            "operation": operation,
            "workflow_id": response["workflow_id"],
            "run_id": response["run_id"],
            "update_id": "update-1",
            "contract": {
                "schema": "durable-workflow.v2.control-plane-response.contract",
                "version": 1,
                "legacy_field_policy": "reject_non_canonical",
                "legacy_fields": {},
                "required_fields": [],
                "success_fields": [],
            },
        });
    }
    response
}

fn declared_query(fixture: &Value) -> Vec<(String, String)> {
    let declared = [
        &fixture["cli"]["expected_query"],
        &fixture["request"]["query"],
    ];
    let Some(query) = declared.iter().find_map(|query| query.as_object()) else {
        return Vec::new();
    };
    query
        .iter()
        .map(|(name, value)| {
            let value = match value {
                Value::String(text) => text.clone(),
                Value::Bool(flag) => u8::from(*flag).to_string(),
                value => value.to_string(),
            };
            (name.clone(), value)
        })
        .collect()
}

fn declared_body(fixture: &Value) -> Value {
    let expected = &fixture["cli"]["expected_body"];
    let body = if expected.is_null() {
        &fixture["request"]["body"]
    } else {
        expected
    };
    body.clone()
}

/// PHP encodes an empty body as `[]`; the fixtures write `{}` or nothing.
fn without_empty(body: Value) -> Value {
    match &body {
        Value::Array(items) if items.is_empty() => Value::Null,
        Value::Object(fields) if fields.is_empty() => Value::Null,
        _ => body,
    }
}

fn remove_avro(fixture: &str, sent: &mut Value, declared: &mut Value) {
    let Some((_, pointer)) = AVRO_FIELDS.iter().find(|(name, _)| *name == fixture) else {
        return;
    };
    let envelope = sent.pointer(pointer).unwrap();
    assert_eq!(envelope["codec"], "avro", "{fixture}");
    assert!(!envelope["blob"].as_str().unwrap().is_empty(), "{fixture}");
    let (parent, field) = pointer.rsplit_once('/').unwrap();
    for body in [sent, declared] {
        let parent = body.pointer_mut(parent).unwrap().as_object_mut().unwrap();
        parent.shift_remove(field);
    }
}

fn check(path: &Path, config: &Path) {
    let file = path.file_name().unwrap().to_str().unwrap();
    let name = file.strip_suffix("-parity.json").unwrap();
    let fixture: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(
        fixture["schema"], "durable-workflow.polyglot.control-plane-request-fixture",
        "{name}"
    );
    assert_eq!(fixture["version"], 1, "{name}");
    assert!(
        fixture["semantic_body"].is_object() || fixture["semantic_body"].is_array(),
        "{name}"
    );
    assert!(fixture["sdk_python"].is_object(), "{name}");

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (sender, receiver) = mpsc::channel();
    let reply = response(&fixture);
    thread::spawn(move || serve(&listener, &reply, &sender));

    let output = Command::new(env!("CARGO_BIN_EXE_dw"))
        .arg(command_name(name))
        .args(arguments(fixture["cli"]["argv"].as_object().unwrap()))
        .arg(format!("--server={url}"))
        .env_clear()
        .env("DW_CONFIG_HOME", config)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{name}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let request = receiver
        .try_recv()
        .unwrap_or_else(|_| panic!("{name} sent no request"));
    assert!(
        receiver.try_recv().is_err(),
        "{name} sent more than one request"
    );
    assert_eq!(request.method, fixture["request"]["method"], "{name}");
    let path = format!("/api{}", fixture["request"]["path"].as_str().unwrap());
    assert_eq!(request.path, path, "{name}");
    assert_eq!(request.query, declared_query(&fixture), "{name}");
    let (mut sent, mut declared) = (request.body, declared_body(&fixture));
    remove_avro(name, &mut sent, &mut declared);
    assert_eq!(without_empty(sent), without_empty(declared), "{name}");
}

#[test]
fn every_control_plane_fixture_matches_what_dw_sends() {
    let config = std::env::temp_dir().join(format!("dw-fixtures-{}", std::process::id()));
    fs::create_dir_all(&config).unwrap();
    let mut paths: Vec<PathBuf> = fs::read_dir(FIXTURES)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    paths.sort();
    assert_eq!(paths.len(), 60);
    for path in &paths {
        check(path, &config);
    }
    fs::remove_dir_all(&config).unwrap();
}
