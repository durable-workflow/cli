//! activity:*, workflow-task:* and query-task:* against a loopback Server
//! that answers each request from a queue, so request counts, paths and
//! bodies are observable.

use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "dw-activity-tasks-{}-{now}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn run(&self, url: &str, args: &[&str]) -> Output {
        self.run_with_env(url, args, &[])
    }

    fn run_with_env(&self, url: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_dw"))
            .args(args)
            .args([
                "--server",
                url,
                "--namespace=orders",
                "--token=fixture-token",
            ])
            .env_clear()
            .env("DW_CONFIG_HOME", &self.0)
            .env("HOME", &self.0)
            .envs(env.iter().copied())
            .output()
            .unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A queued answer. `body: None` closes the connection without a response,
/// as a Server that crashed after receiving the request would.
#[derive(Clone)]
struct Reply {
    status: u16,
    headers: Vec<(&'static str, &'static str)>,
    body: Option<Value>,
}

fn ok(body: Value) -> Reply {
    Reply {
        status: 200,
        headers: Vec::new(),
        body: Some(body),
    }
}

fn lost() -> Reply {
    Reply {
        status: 200,
        headers: Vec::new(),
        body: None,
    }
}

/// Cluster info is the given document. Every other request takes the next
/// queued reply; the last one repeats.
struct Server {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn new(info: Value, replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/prefix", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&requests);
        let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let request = read_request(&mut stream);
                let reply = if request.starts_with("GET /prefix/api/cluster/info ") {
                    ok(info.clone())
                } else {
                    observed.lock().unwrap().push(request);
                    let mut queue = queue.lock().unwrap();
                    if queue.len() > 1 {
                        queue.pop_front().unwrap()
                    } else {
                        queue.front().cloned().unwrap_or_else(|| ok(json!({})))
                    }
                };
                let Some(body) = reply.body else {
                    // Drop the connection: the request was received, the
                    // response is lost.
                    continue;
                };
                let payload = serde_json::to_vec(&body).unwrap();
                let mut head = format!("HTTP/1.1 {} Test\r\n", reply.status);
                for (name, value) in &reply.headers {
                    head.push_str(&format!("{name}: {value}\r\n"));
                }
                head.push_str(&format!(
                    "Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                ));
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&payload);
            }
        });
        Self { url, requests }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    fn request_lines(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|request| request.lines().next().unwrap_or_default().to_owned())
            .collect()
    }

    fn body(&self, index: usize) -> Value {
        let request = &self.requests()[index];
        let body = request.split("\r\n\r\n").nth(1).unwrap_or_default();
        serde_json::from_str(body).unwrap()
    }
}

/// The request head, plus its body when Content-Length announces one.
fn read_request(stream: &mut std::net::TcpStream) -> String {
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if bytes.len() >= end + 4 + length {
                break;
            }
        }
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(size) => bytes.extend_from_slice(&buffer[..size]),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn info() -> Value {
    serde_json::from_str(include_str!(
        "../src/compat/fixtures/cluster-info-php-2.11.8.json"
    ))
    .unwrap()
}

fn json_stdout(output: &Output) -> Value {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn json_error(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap()
}

const PROTOCOL: (&str, &str) = ("X-Durable-Workflow-Protocol-Version", "1.20");

/// The Avro payload envelope the SDKs send for `value`.
fn avro(value: Value) -> Value {
    let envelope = durable_workflow::PayloadEnvelope::avro(&value).unwrap();
    json!({"codec": envelope.codec, "blob": envelope.blob})
}

/// The JSON value an Avro payload envelope holds.
fn decoded(envelope: &Value) -> Value {
    durable_workflow::decode_payload(&serde_json::from_value(envelope.clone()).unwrap()).unwrap()
}

/// `["order-42"]` as Native Server 3.53.0 itself encodes a workflow's
/// arguments, so dw's payloads are checked against the Server's codec too.
const ORDER_42_ARGUMENTS: &str = "wwHioz3/VYAiNwwCChBvcmRlci00MgA=";

/// A successful worker-protocol answer.
fn worker(mut body: Value) -> Reply {
    body["protocol_version"] = json!("1.20");
    Reply {
        status: 200,
        headers: vec![PROTOCOL],
        body: Some(body),
    }
}

/// Each worker-protocol mutation, the request line it must send and the
/// exact body, in 2.x's field order. Payloads are the Avro envelopes the
/// SDKs send.
fn mutations() -> Vec<(Vec<&'static str>, &'static str, Value)> {
    vec![
        (
            vec!["activity:complete", "act/1", "att-1", "--input={\"ok\":{}}"],
            "POST /prefix/api/worker/activity-tasks/act%2F1/complete HTTP/1.1",
            json!({"activity_attempt_id": "att-1", "lease_owner": "cli", "result": avro(json!({"ok": {}}))}),
        ),
        (
            vec![
                "activity:fail",
                "act-1",
                "att-1",
                "-m",
                "boom",
                "--failure-kind=timeout",
                "--retryable",
                "--timeout-type=heartbeat",
                "--cancelled",
                "--malformed-output",
                "--lease-owner=w-9",
            ],
            "POST /prefix/api/worker/activity-tasks/act-1/fail HTTP/1.1",
            json!({
                "activity_attempt_id": "att-1",
                "lease_owner": "w-9",
                "failure": {
                    "message": "boom",
                    "type": null,
                    "non_retryable": false,
                    "kind": "timeout",
                    "retryable": true,
                    "timeout_type": "heartbeat",
                    "cancelled": true,
                    "malformed_output": true
                }
            }),
        ),
        (
            vec![
                "workflow-task:complete",
                "wt?1",
                "02",
                "--complete-result=null",
            ],
            "POST /prefix/api/worker/workflow-tasks/wt%3F1/complete HTTP/1.1",
            json!({
                "lease_owner": "cli",
                "workflow_task_attempt": 2,
                "commands": [{"type": "complete_workflow", "result": avro(Value::Null)}]
            }),
        ),
        (
            vec![
                "workflow-task:complete",
                "wt-1",
                "1",
                "--command={\"type\":\"fail_workflow\",\"details\":{}}",
                "--command=[1]",
            ],
            "POST /prefix/api/worker/workflow-tasks/wt-1/complete HTTP/1.1",
            json!({
                "lease_owner": "cli",
                "workflow_task_attempt": 1,
                "commands": [{"type": "fail_workflow", "details": []}, [1]]
            }),
        ),
        (
            vec![
                "workflow-task:fail",
                "wt-1",
                "1",
                "--message=boom",
                "--type=",
                "--stack-trace=trace",
            ],
            "POST /prefix/api/worker/workflow-tasks/wt-1/fail HTTP/1.1",
            json!({
                "lease_owner": "cli",
                "workflow_task_attempt": 1,
                "failure": {"message": "boom", "stack_trace": "trace"}
            }),
        ),
        (
            vec!["workflow-task:history", "wt-1", "page/2", "--attempt=3"],
            "POST /prefix/api/worker/workflow-tasks/wt-1/history HTTP/1.1",
            json!({
                "next_history_page_token": "page/2",
                "lease_owner": "cli",
                "workflow_task_attempt": 3
            }),
        ),
        (
            vec!["query-task:complete", "qt-1", "1", "--result= {\"a\":1} "],
            "POST /prefix/api/worker/query-tasks/qt-1/complete HTTP/1.1",
            json!({
                "lease_owner": "cli",
                "query_task_attempt": 1,
                "result": {"a": 1},
                "result_envelope": avro(json!({"a": 1}))
            }),
        ),
        (
            vec![
                "query-task:fail",
                "qt-1",
                "1",
                "-m",
                "unknown",
                "-t",
                "QueryError",
            ],
            "POST /prefix/api/worker/query-tasks/qt-1/fail HTTP/1.1",
            json!({
                "lease_owner": "cli",
                "query_task_attempt": 1,
                "failure": {"message": "unknown", "reason": "query_rejected", "type": "QueryError"}
            }),
        ),
    ]
}

#[test]
fn worker_mutations_send_one_request_with_the_expected_body() {
    let scratch = Scratch::new();
    for (args, line, body) in mutations() {
        let server = Server::new(info(), vec![worker(json!({"outcome": "ok"}))]);
        let mut args = args.clone();
        args.push("--json");
        json_stdout(&scratch.run(&server.url, &args));
        assert_eq!(server.request_lines(), [line], "{args:?}");
        assert_eq!(server.body(0), body, "{args:?}");
        let wire = server.requests()[0]
            .split("\r\n\r\n")
            .nth(1)
            .unwrap()
            .to_owned();
        assert_eq!(wire, serde_json::to_string(&body).unwrap(), "{args:?}");
        let head = server.requests()[0].to_lowercase();
        assert!(
            head.contains("x-durable-workflow-protocol-version: 1.0"),
            "{args:?}"
        );
        assert!(head.contains("bearer fixture-token"), "{args:?}");
    }
}

#[test]
fn polls_send_one_request_with_the_2x_body() {
    let scratch = Scratch::new();
    for (args, line, body) in [
        (
            vec![
                "workflow-task:poll",
                "w-1",
                "--task-queue=orders",
                "--build-id=",
                "--history-page-size=25",
                "--poll-request-id=p-1",
            ],
            "POST /prefix/api/worker/workflow-tasks/poll HTTP/1.1",
            json!({
                "worker_id": "w-1",
                "task_queue": "orders",
                "poll_request_id": "p-1",
                "history_page_size": 25
            }),
        ),
        (
            vec!["query-task:poll", "w-1"],
            "POST /prefix/api/worker/query-tasks/poll HTTP/1.1",
            json!({"worker_id": "w-1", "task_queue": "default"}),
        ),
    ] {
        let server = Server::new(info(), vec![worker(json!({"task": null}))]);
        let mut args = args.clone();
        args.push("--json");
        json_stdout(&scratch.run(&server.url, &args));
        assert_eq!(server.request_lines(), [line], "{args:?}");
        assert_eq!(server.body(0), body, "{args:?}");
    }
}

#[test]
fn activity_reads_use_the_control_plane_and_encode_the_id() {
    let scratch = Scratch::new();
    let server = Server::new(info(), vec![ok(json!({"activity_id": "a/1"}))]);
    let result = json_stdout(&scratch.run(&server.url, &["activity:describe", "a/1?x", "--json"]));
    assert_eq!(result["namespace"], "orders");
    assert_eq!(
        server.request_lines(),
        ["GET /prefix/api/activities/a%2F1%3Fx HTTP/1.1"]
    );
    let server = Server::new(info(), vec![ok(json!({"activities": []}))]);
    json_stdout(&scratch.run(
        &server.url,
        &[
            "activity:list",
            "--status=failed",
            "--next-page-token=t/2",
            "--json",
        ],
    ));
    assert_eq!(
        server.request_lines(),
        ["GET /prefix/api/activities?status=failed&page_size=50&next_page_token=t%2F2 HTTP/1.1"]
    );
}

#[test]
fn empty_and_dot_ids_are_refused_before_any_request() {
    let scratch = Scratch::new();
    for args in [
        vec!["activity:describe", ".."],
        vec!["activity:complete", ".", "att-1"],
        vec!["activity:fail", "", "att-1", "-m", "x"],
        vec!["workflow-task:complete", "..", "1"],
        vec!["workflow-task:fail", ".", "1", "-m", "x"],
        vec!["workflow-task:history", "..", "page", "--attempt=1"],
        vec!["query-task:complete", ".", "1", "--result=1"],
        vec!["query-task:fail", "..", "1", "-m", "x"],
    ] {
        let server = Server::new(info(), vec![worker(json!({}))]);
        let mut args = args.clone();
        args.push("--json");
        let output = scratch.run(&server.url, &args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(server.requests().is_empty(), "{args:?}");
    }
}

#[test]
fn invalid_options_are_refused_before_any_request() {
    let scratch = Scratch::new();
    for (args, message) in [
        (
            vec!["activity:fail", "a", "b", "--retryable", "--non-retryable"],
            "--retryable and --non-retryable cannot both be set.",
        ),
        (
            vec!["activity:complete", "a", "b", "--input=[1,]"],
            "--input must be valid JSON: Syntax error",
        ),
        (
            vec!["workflow-task:poll", "w", "--history-page-size=-1"],
            "--history-page-size must be a positive integer.",
        ),
        (
            vec!["workflow-task:complete", "t", "0"],
            "attempt must be a positive integer.",
        ),
        (
            vec!["workflow-task:complete", "t", "1", "--command=1"],
            "--command must decode to a JSON object.",
        ),
        (
            vec![
                "workflow-task:complete",
                "t",
                "1",
                "--command={}",
                "--complete-result=1",
            ],
            "Use either --command or --complete-result, not both.",
        ),
        (
            vec!["workflow-task:fail", "t", "1", "-m", " "],
            "--message is required.",
        ),
        (
            vec!["workflow-task:history", "t", "p"],
            "--attempt must be a positive integer.",
        ),
        (
            vec!["query-task:complete", "t", "1"],
            "--result is required.",
        ),
        (
            vec!["query-task:fail", "t", "1x"],
            "attempt must be a positive integer.",
        ),
    ] {
        let server = Server::new(info(), vec![worker(json!({}))]);
        let mut args = args.clone();
        args.push("--json");
        let output = scratch.run(&server.url, &args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert_eq!(json_error(&output)["error"], message, "{args:?}");
        assert!(server.requests().is_empty(), "{args:?}");
    }
}

#[test]
fn a_lost_mutation_response_is_never_resent() {
    let scratch = Scratch::new();
    for (args, _, _) in mutations() {
        let server = Server::new(info(), vec![lost()]);
        let mut args = args.clone();
        args.push("--json");
        let output = scratch.run(&server.url, &args);
        assert_eq!(output.status.code(), Some(3), "{args:?}: {output:?}");
        assert_eq!(server.requests().len(), 1, "{args:?}");
    }
}

#[test]
fn redirects_are_refused_without_following() {
    let scratch = Scratch::new();
    for args in [
        vec!["activity:list"],
        vec!["activity:complete", "a", "b"],
        vec!["workflow-task:poll", "w"],
    ] {
        let server = Server::new(
            info(),
            vec![Reply {
                status: 302,
                headers: vec![("Location", "/elsewhere"), PROTOCOL],
                body: Some(json!({"message": "moved"})),
            }],
        );
        let mut args = args.clone();
        args.push("--json");
        let output = scratch.run(&server.url, &args);
        assert_ne!(output.status.code(), Some(0), "{args:?}");
        assert_eq!(server.requests().len(), 1, "{args:?}");
    }
}

#[test]
fn worker_responses_must_echo_a_compatible_protocol_version() {
    let scratch = Scratch::new();
    let server = Server::new(info(), vec![ok(json!({"task_id": "a"}))]);
    let output = scratch.run(&server.url, &["activity:complete", "a", "b", "--json"]);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        json_error(&output)["error"],
        "Server error: invalid worker-protocol response version for [/worker/activity-tasks/a/complete]; expected same-major server minor compatible with [1.0], got [missing]."
    );
}

#[test]
fn worker_commands_refuse_a_server_without_the_worker_protocol() {
    let scratch = Scratch::new();
    let mut without = info();
    without.as_object_mut().unwrap().remove("worker_protocol");
    let server = Server::new(without, vec![worker(json!({}))]);
    for args in [
        vec!["activity:complete", "a", "b"],
        vec!["workflow-task:poll", "w"],
        vec!["query-task:poll", "w"],
    ] {
        let mut args = args.clone();
        args.push("--json");
        assert_eq!(
            scratch.run(&server.url, &args).status.code(),
            Some(8),
            "{args:?}"
        );
    }
    assert!(server.requests().is_empty());
    // Activity reads use only the control plane.
    json_stdout(&scratch.run(&server.url, &["activity:list", "--json"]));
}

#[test]
fn server_text_in_human_output_is_not_console_markup() {
    let scratch = Scratch::new();
    let server = Server::new(
        info(),
        vec![worker(
            json!({"task": {"task_id": "<error>X</error>\u{1b}[2J"}}),
        )],
    );
    let output = scratch.run(&server.url, &["workflow-task:poll", "w"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("Task ID: <error>X</error>\\u{001b}[2J"),
        "{stdout}"
    );
    let server = Server::new(
        info(),
        vec![Reply {
            status: 409,
            headers: vec![PROTOCOL],
            body: Some(json!({"message": "<error>FORGED</error>"})),
        }],
    );
    let output = scratch.run(&server.url, &["query-task:fail", "q", "1", "-m", "x"]);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("<error>FORGED</error>"), "{stderr}");
    assert!(stderr.contains("Namespace: orders"), "{stderr}");
}

const REGISTRATION_TOKEN: &str = "0123456789abcdef0123456789abcdef";
const TOKEN_ENV: &str = "DURABLE_WORKFLOW_WORKER_REGISTRATION_TOKEN";

/// The worker-protocol requests that may carry the worker registration
/// token: every lease mutation, plus the workflow and activity polls.
fn token_requests() -> Vec<(Vec<&'static str>, &'static str, Value)> {
    let mut requests = mutations();
    requests.push((
        vec!["workflow-task:poll", "w-1", "--task-queue=orders"],
        "POST /prefix/api/worker/workflow-tasks/poll HTTP/1.1",
        json!({"worker_id": "w-1", "task_queue": "orders"}),
    ));
    requests.push((
        vec!["activity-task:poll", "w-1"],
        "POST /prefix/api/worker/activity-tasks/poll HTTP/1.1",
        json!({"worker_id": "w-1", "task_queue": "default"}),
    ));
    requests
}

#[test]
fn the_registration_token_is_sent_from_the_option_or_the_environment() {
    let scratch = Scratch::new();
    for (args, line, body) in token_requests() {
        let mut expected = body.clone();
        expected["registration_token"] = json!(REGISTRATION_TOKEN);
        // The option, the environment, and the option over the environment.
        let option = format!("--registration-token={REGISTRATION_TOKEN}");
        let other = "ffffffffffffffffffffffffffffffff";
        for (extra, env) in [
            (Some(option.as_str()), vec![]),
            (None, vec![(TOKEN_ENV, REGISTRATION_TOKEN)]),
            (Some(option.as_str()), vec![(TOKEN_ENV, other)]),
        ] {
            let server = Server::new(info(), vec![worker(json!({"outcome": "ok", "task": null}))]);
            let mut args = args.clone();
            args.extend(extra);
            args.push("--json");
            json_stdout(&scratch.run_with_env(&server.url, &args, &env));
            assert_eq!(server.request_lines(), [line], "{args:?}");
            assert_eq!(server.body(0), expected, "{args:?} {env:?}");
        }
        // Without either, the body is the 2.x body: older Servers see no change.
        let server = Server::new(info(), vec![worker(json!({"outcome": "ok", "task": null}))]);
        let mut args = args.clone();
        args.push("--json");
        json_stdout(&scratch.run_with_env(&server.url, &args, &[(TOKEN_ENV, "")]));
        assert_eq!(server.body(0), body, "{args:?}");
    }
}

#[test]
fn query_task_poll_does_not_send_the_registration_token() {
    let scratch = Scratch::new();
    let server = Server::new(info(), vec![worker(json!({"task": null}))]);
    json_stdout(&scratch.run_with_env(
        &server.url,
        &["query-task:poll", "w-1", "--json"],
        &[(TOKEN_ENV, REGISTRATION_TOKEN)],
    ));
    assert_eq!(
        server.body(0),
        json!({"worker_id": "w-1", "task_queue": "default"})
    );
}

#[test]
fn a_malformed_registration_token_is_refused_before_any_request() {
    let scratch = Scratch::new();
    for (args, env, message) in [
        (
            vec!["workflow-task:complete", "t", "1", "--registration-token=ABC"],
            vec![],
            "--registration-token must be the 32-character lowercase hexadecimal registration_token that dw worker:register returned.",
        ),
        (
            vec!["activity:complete", "a", "b", "--registration-token=0123456789ABCDEF0123456789ABCDEF"],
            vec![],
            "--registration-token must be the 32-character lowercase hexadecimal registration_token that dw worker:register returned.",
        ),
        (
            vec!["query-task:fail", "q", "1", "-m", "x"],
            vec![(TOKEN_ENV, "dev-token")],
            "$DURABLE_WORKFLOW_WORKER_REGISTRATION_TOKEN must be the 32-character lowercase hexadecimal registration_token that dw worker:register returned.",
        ),
    ] {
        let server = Server::new(info(), vec![worker(json!({}))]);
        let mut args = args.clone();
        args.push("--json");
        let output = scratch.run_with_env(&server.url, &args, &env);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert_eq!(json_error(&output)["error"], message, "{args:?}");
        assert!(server.requests().is_empty(), "{args:?}");
    }
    // Surrounding whitespace is trimmed, as when it is pasted.
    let server = Server::new(info(), vec![worker(json!({"outcome": "ok"}))]);
    json_stdout(&scratch.run_with_env(
        &server.url,
        &["workflow-task:fail", "t", "1", "-m", "x", "--json"],
        &[(TOKEN_ENV, &format!(" {REGISTRATION_TOKEN}\n"))],
    ));
    assert_eq!(server.body(0)["registration_token"], REGISTRATION_TOKEN);
}

#[test]
fn a_lease_credential_mismatch_names_the_registration_token() {
    let scratch = Scratch::new();
    let refusal = Reply {
        status: 409,
        headers: vec![PROTOCOL],
        body: Some(json!({
            "reason": "lease_credential_mismatch",
            "message": "lease_credential_mismatch",
            "protocol_version": "1.20"
        })),
    };
    let server = Server::new(info(), vec![refusal.clone()]);
    let output = scratch.run(&server.url, &["workflow-task:complete", "t", "1", "--json"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let error = json_error(&output);
    assert_eq!(error["reason"], "lease_credential_mismatch");
    assert_eq!(
        error["recommendations"][0]["id"],
        "worker.registration_token"
    );
    assert_eq!(
        error["recommendations"][0]["command"],
        "dw workflow-task:complete --help"
    );
    let server = Server::new(info(), vec![refusal]);
    let output = scratch.run(&server.url, &["activity:complete", "a", "b"]);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("Pass the registration_token that dw worker:register returned with --registration-token or $DURABLE_WORKFLOW_WORKER_REGISTRATION_TOKEN."),
        "{stderr}"
    );
}

#[test]
fn activity_task_poll_prints_the_leased_attempt() {
    let scratch = Scratch::new();
    let server = Server::new(
        info(),
        vec![worker(json!({
            "poll_status": "leased",
            "task": {
                "task_id": "at-1",
                "activity_attempt_id": "att-1",
                "activity_type": "email.send",
                "attempt_number": 2,
                "lease_owner": "w-1",
                "lease_expires_at": "2026-12-12T00:00:00Z"
            }
        }))],
    );
    let output = scratch.run(
        &server.url,
        &[
            "activity-task:poll",
            "w-1",
            "--task-queue=mail",
            "--build-id=b-1",
            "--poll-request-id=p-1",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Activity task leased\n  Task ID: at-1\n  Attempt ID: att-1\n  Activity Type: email.send\n  Attempt: 2\n  Lease Owner: w-1\n  Lease Expires: 2026-12-12T00:00:00Z\n"
    );
    assert_eq!(
        server.body(0),
        json!({"worker_id": "w-1", "task_queue": "mail", "build_id": "b-1", "poll_request_id": "p-1"})
    );
    let server = Server::new(
        info(),
        vec![worker(json!({"task": null, "poll_status": "empty"}))],
    );
    let output = scratch.run(&server.url, &["activity-task:poll", "w-1"]);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "No activity task available.\n"
    );
    // It speaks the worker protocol, so it needs a Server that offers it.
    let mut without = info();
    without.as_object_mut().unwrap().remove("worker_protocol");
    let server = Server::new(without, vec![worker(json!({}))]);
    let output = scratch.run(&server.url, &["activity-task:poll", "w-1", "--json"]);
    assert_eq!(output.status.code(), Some(8), "{output:?}");
    assert!(server.requests().is_empty());
}

/// The body one command sends to a Server that accepts it.
fn sent(scratch: &Scratch, args: &[&str]) -> Value {
    let server = Server::new(info(), vec![worker(json!({"outcome": "completed"}))]);
    let mut args = args.to_vec();
    args.push("--json");
    json_stdout(&scratch.run(&server.url, &args));
    assert_eq!(server.requests().len(), 1, "{args:?}");
    server.body(0)
}

#[test]
fn workflow_results_and_command_payloads_are_sent_as_avro_envelopes() {
    let scratch = Scratch::new();
    let complete = |extra: &[&str]| {
        let mut args = vec!["workflow-task:complete", "wt-1", "1"];
        args.extend(extra);
        sent(&scratch, &args)["commands"].clone()
    };
    // A JSON result, and no result at all, which the workflow returns as null.
    let commands = complete(&["--complete-result={\"total\":42,\"items\":[1.5,\"a\",true,null]}"]);
    assert_eq!(
        commands,
        json!([{"type": "complete_workflow", "result": avro(json!({"total": 42, "items": [1.5, "a", true, null]}))}])
    );
    assert_eq!(
        decoded(&commands[0]["result"]),
        json!({"items": [1.5, "a", true, null], "total": 42})
    );
    assert_eq!(
        complete(&[]),
        json!([{"type": "complete_workflow", "result": avro(Value::Null)}])
    );
    assert_eq!(
        complete(&["--complete-result=\"done\""])[0]["result"],
        avro(json!("done"))
    );
    // An explicit envelope is sent unchanged, even one the Server will judge;
    // a base64 Avro blob string, the 2.x form, is sent as its envelope.
    assert_eq!(
        complete(&["--complete-result={\"codec\":\"avro\",\"blob\":\"AA==\"}"])[0]["result"],
        json!({"codec": "avro", "blob": "AA=="})
    );
    assert_eq!(
        complete(&[&format!("--complete-result=\"{ORDER_42_ARGUMENTS}\"")])[0]["result"],
        json!({"codec": "avro", "blob": ORDER_42_ARGUMENTS})
    );

    // Command payload fields; argument lists match Native's own encoding.
    let schedule = complete(&[
        "--command={\"type\":\"schedule_activity\",\"activity_type\":\"a\",\"arguments\":[\"order-42\"],\"queue\":\"q\"}",
        "--command={\"type\":\"schedule_activity\",\"activity_type\":\"a\",\"arguments\":\"order-42\"}",
        "--command={\"type\":\"schedule_activity\",\"activity_type\":\"a\"}",
    ]);
    assert_eq!(
        schedule[0],
        json!({"type": "schedule_activity", "activity_type": "a", "arguments": {"codec": "avro", "blob": ORDER_42_ARGUMENTS}, "queue": "q"})
    );
    assert_eq!(schedule[1]["arguments"]["blob"], ORDER_42_ARGUMENTS);
    assert_eq!(schedule[2]["arguments"], avro(json!([])));

    let commands = complete(&[
        "--command={\"type\":\"complete_update\",\"update_id\":\"u-1\",\"result\":{\"ok\":true}}",
        "--command={\"type\":\"record_side_effect\",\"result\":7}",
        "--command={\"type\":\"start_child_workflow\",\"workflow_type\":\"c\",\"arguments\":{\"codec\":\"avro\",\"blob\":\"AA==\"}}",
        "--command={\"type\":\"start_child_workflow\",\"workflow_type\":\"c\"}",
        "--command={\"type\":\"continue_as_new\"}",
        "--command={\"type\":\"continue_as_new\",\"arguments\":{\"n\":2}}",
        "--command={\"type\":\"upsert_memo\",\"entries\":{\"stage\":\"paid\"}}",
        "--command={\"type\":\"signal_external_workflow\",\"workflow_id\":\"o\",\"signal_name\":\"s\",\"arguments\":[1]}",
        "--command={\"type\":\"start_service_operation\",\"request_payload\":{\"q\":1}}",
        "--command={\"type\":\"complete_update\",\"update_id\":\"u-2\"}",
        "--command={\"type\":\"fail_workflow\",\"message\":\"boom\"}",
        "--command={\"type\":\"start_timer\",\"delay_seconds\":5}",
    ]);
    assert_eq!(
        commands,
        json!([
            {"type": "complete_update", "update_id": "u-1", "result": avro(json!({"ok": true}))},
            {"type": "record_side_effect", "result": avro(json!(7))},
            {"type": "start_child_workflow", "workflow_type": "c", "arguments": {"codec": "avro", "blob": "AA=="}},
            {"type": "start_child_workflow", "workflow_type": "c", "arguments": avro(json!([]))},
            {"type": "continue_as_new"},
            {"type": "continue_as_new", "arguments": avro(json!([{"n": 2}]))},
            {"type": "upsert_memo", "entries": avro(json!({"stage": "paid"}))},
            {"type": "signal_external_workflow", "workflow_id": "o", "signal_name": "s", "arguments": avro(json!([1]))},
            {"type": "start_service_operation", "request_payload": avro(json!({"q": 1}))},
            {"type": "complete_update", "update_id": "u-2"},
            {"type": "fail_workflow", "message": "boom"},
            {"type": "start_timer", "delay_seconds": 5}
        ])
    );
}

#[test]
fn activity_results_details_and_query_results_are_sent_as_avro_envelopes() {
    let scratch = Scratch::new();
    // An activity result from JSON, a file, raw text, and none (null).
    let result = |extra: &[&str]| {
        let mut args = vec!["activity:complete", "a", "b"];
        args.extend(extra);
        sent(&scratch, &args)["result"].clone()
    };
    assert_eq!(
        result(&["--input={\"charged\":true}"]),
        avro(json!({"charged": true}))
    );
    let file = scratch.0.join("result.json");
    fs::write(&file, "[\"receipt\", 3]").unwrap();
    assert_eq!(
        result(&[&format!("--input-file={}", file.display())]),
        avro(json!(["receipt", 3]))
    );
    assert_eq!(
        result(&["--input=plain text", "--input-encoding=raw"]),
        avro(json!("plain text"))
    );
    assert_eq!(result(&[]), avro(Value::Null));
    let explicit = json!({"codec": "avro", "external_payload": {"uri": "s3://b/k"}});
    assert_eq!(result(&[&format!("--input={explicit}")]), explicit);

    // Failure details.
    let body = sent(
        &scratch,
        &[
            "activity:fail",
            "a",
            "b",
            "-m",
            "declined",
            "--details={\"code\":\"card_declined\"}",
        ],
    );
    assert_eq!(
        body["failure"]["details"],
        avro(json!({"code": "card_declined"}))
    );
    let body = sent(
        &scratch,
        &[
            "activity:fail",
            "a",
            "b",
            "-m",
            "x",
            &format!("--details=\"{ORDER_42_ARGUMENTS}\""),
        ],
    );
    assert_eq!(
        body["failure"]["details"],
        json!({"codec": "avro", "blob": ORDER_42_ARGUMENTS})
    );
    let body = sent(
        &scratch,
        &["activity:fail", "a", "b", "-m", "x", "--details=null"],
    );
    assert!(body["failure"].get("details").is_none(), "{body}");

    // A query result is sent as JSON with its envelope. For an explicit
    // envelope the result is the value it holds, or null when unreadable.
    let body = sent(
        &scratch,
        &["query-task:complete", "q", "1", "--result=[1,2]"],
    );
    assert_eq!(body["result"], json!([1, 2]));
    assert_eq!(body["result_envelope"], avro(json!([1, 2])));
    let envelope = json!({"codec": "avro", "blob": ORDER_42_ARGUMENTS});
    let body = sent(
        &scratch,
        &[
            "query-task:complete",
            "q",
            "1",
            &format!("--result={envelope}"),
        ],
    );
    assert_eq!(body["result"], json!(["order-42"]));
    assert_eq!(body["result_envelope"], envelope);
    let body = sent(
        &scratch,
        &[
            "query-task:complete",
            "q",
            "1",
            "--result={\"codec\":\"avro\",\"blob\":\"AA==\"}",
        ],
    );
    assert_eq!(body["result"], Value::Null);
    assert_eq!(
        body["result_envelope"],
        json!({"codec": "avro", "blob": "AA=="})
    );
}

#[test]
fn worker_heartbeat_reports_the_worker_alive() {
    let scratch = Scratch::new();
    let acknowledged = json!({
        "worker_id": "w-1",
        "acknowledged": true,
        "heartbeat_interval_seconds": 10,
        "stale_after_seconds": 30
    });
    let server = Server::new(info(), vec![worker(acknowledged.clone())]);
    let output = scratch.run_with_env(
        &server.url,
        &["worker:heartbeat", "w-1"],
        &[(TOKEN_ENV, REGISTRATION_TOKEN)],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Worker heartbeat acknowledged\n  Worker ID: w-1\n  Stale After: 30s\n  Server Heartbeat Interval: 10s\n"
    );
    assert_eq!(
        server.request_lines(),
        ["POST /prefix/api/worker/heartbeat HTTP/1.1"]
    );
    // The host is the worker's process identity.
    let mut body = server.body(0);
    let host = body
        .as_object_mut()
        .unwrap()
        .remove("process_metrics")
        .unwrap();
    assert!(
        host["host"].as_str().is_some_and(|host| !host.is_empty()),
        "{host}"
    );
    assert_eq!(
        body,
        json!({"worker_id": "w-1", "registration_token": REGISTRATION_TOKEN})
    );
    let head = server.requests()[0].to_lowercase();
    assert!(
        head.contains("x-durable-workflow-protocol-version: 1.0"),
        "{head}"
    );

    // --interval repeats until a heartbeat is refused, reporting the cadence;
    // JSON prints every acknowledgement on its own line.
    let refusal = Reply {
        status: 409,
        headers: vec![PROTOCOL],
        body: Some(json!({
            "reason": "lease_credential_mismatch",
            "message": "lease_credential_mismatch",
            "protocol_version": "1.20"
        })),
    };
    let server = Server::new(
        info(),
        vec![
            worker(acknowledged.clone()),
            worker(acknowledged.clone()),
            refusal.clone(),
        ],
    );
    let option = format!("--registration-token={REGISTRATION_TOKEN}");
    let output = scratch.run(
        &server.url,
        &["worker:heartbeat", "w-1", "--interval=1", &option, "--json"],
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let lines = String::from_utf8(output.stdout).unwrap();
    let lines = lines.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 3, "{lines:?}");
    for line in &lines[..2] {
        assert_eq!(
            serde_json::from_str::<Value>(line).unwrap()["acknowledged"],
            true
        );
    }
    let error: Value = serde_json::from_str(lines[2]).unwrap();
    assert_eq!(error["reason"], "lease_credential_mismatch");
    assert_eq!(
        error["recommendations"][0]["id"],
        "worker.registration_token"
    );
    assert_eq!(server.requests().len(), 3);
    for index in 0..3 {
        assert_eq!(
            server.body(index),
            json!({
                "worker_id": "w-1",
                "heartbeat_interval_seconds": 1,
                "process_metrics": {"host": host["host"]},
                "registration_token": REGISTRATION_TOKEN
            })
        );
    }

    // Human output shows the first acknowledgement only, and warns about an
    // interval that is not shorter than the stale window.
    let mut short = acknowledged;
    short["stale_after_seconds"] = json!(1);
    let server = Server::new(info(), vec![worker(short.clone()), worker(short), refusal]);
    let output = scratch.run(&server.url, &["worker:heartbeat", "w-1", "--interval=1"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        stdout.matches("Worker heartbeat acknowledged").count(),
        1,
        "{stdout}"
    );
    assert!(
        stdout.contains("Sending a heartbeat every 1s until interrupted."),
        "{stdout}"
    );
    assert!(
        stdout.contains("not shorter than the 1s stale window"),
        "{stdout}"
    );
    assert_eq!(server.requests().len(), 3);
}

#[test]
fn worker_heartbeat_refuses_an_invalid_interval_before_any_request() {
    let scratch = Scratch::new();
    for (interval, message) in [
        ("--interval=0", "--interval must be a positive integer."),
        ("--interval=1.5", "--interval must be a positive integer."),
        (
            "--interval=3601",
            "--interval must be at most 3600 seconds.",
        ),
    ] {
        let server = Server::new(info(), vec![worker(json!({}))]);
        let output = scratch.run(
            &server.url,
            &["worker:heartbeat", "w-1", interval, "--json"],
        );
        assert_eq!(output.status.code(), Some(2), "{interval}: {output:?}");
        assert_eq!(json_error(&output)["error"], message, "{interval}");
        assert!(server.requests().is_empty(), "{interval}");
    }
    let server = Server::new(info(), vec![worker(json!({}))]);
    let output = scratch.run(
        &server.url,
        &[
            "worker:heartbeat",
            "w-1",
            "--registration-token=nope",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(server.requests().is_empty());
}
