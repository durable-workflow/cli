//! search-attribute:*, storage:test, namespace:set-storage-driver,
//! task-queue:* and worker:* against a loopback Server that answers each
//! request from a queue, so request counts, paths and bodies are observable.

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
            "dw-queues-workers-{}-{now}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn run(&self, url: &str, args: &[&str]) -> Output {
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

#[test]
fn names_are_single_encoded_path_segments() {
    let scratch = Scratch::new();
    for (args, line) in [
        (
            vec!["task-queue:describe", "a/b?c#d"],
            "GET /prefix/api/task-queues/a%2Fb%3Fc%23d HTTP/1.1",
        ),
        (
            vec!["task-queue:build-ids", "a/b"],
            "GET /prefix/api/task-queues/a%2Fb/build-ids HTTP/1.1",
        ),
        (
            vec!["task-queue:drain", "a/b", "--build-id=x/y"],
            "POST /prefix/api/task-queues/a%2Fb/build-ids/drain HTTP/1.1",
        ),
        (
            vec!["worker:describe", "w/1"],
            "GET /prefix/api/workers/w%2F1 HTTP/1.1",
        ),
        (
            vec!["worker:deregister", "w?1"],
            "DELETE /prefix/api/workers/w%3F1 HTTP/1.1",
        ),
        (
            vec!["search-attribute:delete", "Order/Status"],
            "DELETE /prefix/api/search-attributes/Order%2FStatus HTTP/1.1",
        ),
        (
            vec!["namespace:set-storage-driver", "bill/ing", "local"],
            "PUT /prefix/api/namespaces/bill%2Fing/external-storage HTTP/1.1",
        ),
    ] {
        let server = Server::new(info(), vec![ok(json!({"name": "x"}))]);
        let mut args = args.clone();
        args.push("--json");
        json_stdout(&scratch.run(&server.url, &args));
        let lines = server.request_lines();
        assert_eq!(lines.len(), 1, "{args:?}");
        assert_eq!(lines[0], line, "{args:?}");
        assert!(server.requests()[0].contains("Bearer fixture-token"));
    }
}

#[test]
fn empty_and_dot_names_are_refused_before_any_request() {
    let scratch = Scratch::new();
    for args in [
        vec!["task-queue:describe", ".."],
        vec!["task-queue:build-ids", "."],
        vec!["task-queue:promote", "", "--build-id=b"],
        vec!["worker:describe", ".."],
        vec!["worker:deregister", "."],
        vec!["search-attribute:delete", ".."],
        vec!["namespace:set-storage-driver", "..", "local"],
    ] {
        let server = Server::new(info(), vec![ok(json!({}))]);
        let mut args = args.clone();
        args.push("--json");
        let output = scratch.run(&server.url, &args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(server.requests().is_empty(), "{args:?}");
    }
}

#[test]
fn a_lost_mutation_response_is_never_resent() {
    let scratch = Scratch::new();
    for args in [
        vec!["search-attribute:create", "OrderStatus", "keyword"],
        vec!["search-attribute:delete", "OrderStatus"],
        vec!["storage:test"],
        vec!["namespace:set-storage-driver", "billing", "local"],
        vec!["task-queue:drain", "orders", "--build-id=b"],
        vec!["task-queue:promote", "orders", "--unversioned"],
        vec!["task-queue:resume", "orders", "--build-id=b"],
        vec!["worker:register", "w-1"],
        vec!["worker:deregister", "w-1"],
    ] {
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
        vec!["task-queue:list"],
        vec!["task-queue:drain", "orders", "--build-id=b"],
        vec!["worker:register"],
    ] {
        let server = Server::new(
            info(),
            vec![Reply {
                status: 302,
                headers: vec![("Location", "/elsewhere")],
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
fn invalid_options_are_refused_before_any_request() {
    let scratch = Scratch::new();
    for (args, code) in [
        // 2.x raises these as console usage errors: exit 1.
        (vec!["task-queue:drain", "orders"], 1),
        (
            vec![
                "task-queue:resume",
                "orders",
                "--unversioned",
                "--build-id=b",
            ],
            1,
        ),
        (vec!["storage:test", "--small-bytes=0"], 1),
        (vec!["storage:test", "--driver=ftp"], 1),
        (vec!["namespace:set-storage-driver", "billing", "ftp"], 1),
        (
            vec![
                "namespace:set-storage-driver",
                "billing",
                "local",
                "--threshold-bytes=1.5",
            ],
            1,
        ),
        // Native stores external payloads only with the local driver
        // (cli#218); these fail like the 2.x driver check: exit 1.
        (vec!["storage:test", "--driver=s3"], 1),
        (vec!["storage:test", "--driver=gcs"], 1),
        (vec!["storage:test", "--driver=azure"], 1),
        (vec!["namespace:set-storage-driver", "billing", "s3"], 1),
        (vec!["namespace:set-storage-driver", "billing", "gcs"], 1),
        (vec!["namespace:set-storage-driver", "billing", "azure"], 1),
        (
            vec![
                "namespace:set-storage-driver",
                "billing",
                "local",
                "--bucket=dw",
            ],
            1,
        ),
        (
            vec![
                "namespace:set-storage-driver",
                "billing",
                "local",
                "--uri=file:///p",
                "--auth-profile=prod",
            ],
            1,
        ),
        (vec!["worker:register", "--max-activity-tasks=0"], 2),
    ] {
        let server = Server::new(info(), vec![ok(json!({}))]);
        let mut args = args.clone();
        args.push("--json");
        let output = scratch.run(&server.url, &args);
        assert_eq!(output.status.code(), Some(code), "{args:?}: {output:?}");
        assert!(server.requests().is_empty(), "{args:?}");
    }
}

#[test]
fn object_storage_drivers_and_options_are_refused_with_the_local_driver_named() {
    let scratch = Scratch::new();
    for (args, message) in [
        (
            vec!["storage:test", "--driver=s3"],
            "driver must be one of: local.",
        ),
        (
            vec!["namespace:set-storage-driver", "billing", "gcs"],
            "driver must be one of: local.",
        ),
        (
            vec![
                "namespace:set-storage-driver",
                "billing",
                "local",
                "--bucket=dw",
            ],
            "--bucket is not supported: the local driver takes only --uri.",
        ),
        (
            vec![
                "namespace:set-storage-driver",
                "billing",
                "local",
                "--auth-profile=prod",
                "--disk=d",
                "--endpoint=https://s3.example",
            ],
            "--disk, --endpoint and --auth-profile are not supported: the local driver takes only --uri.",
        ),
    ] {
        let server = Server::new(info(), vec![ok(json!({}))]);
        let output = scratch.run(&server.url, &args);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(message), "{args:?}: {stderr}");
        assert!(server.requests().is_empty(), "{args:?}");
    }
}

#[test]
fn mutation_bodies_match_2x() {
    let scratch = Scratch::new();
    let server = Server::new(info(), vec![ok(json!({}))]);
    json_stdout(&scratch.run(
        &server.url,
        &["task-queue:drain", "orders", "--unversioned", "--json"],
    ));
    assert_eq!(server.body(0), json!({"build_id": null}));

    let server = Server::new(info(), vec![ok(json!({}))]);
    json_stdout(&scratch.run(
        &server.url,
        &[
            "storage:test",
            "--driver= local ",
            "--small-bytes=7",
            "--large-bytes=9000",
            "--json",
        ],
    ));
    assert_eq!(
        server.body(0),
        json!({"small_payload_bytes": 7, "large_payload_bytes": 9000, "driver": "local"})
    );

    let server = Server::new(info(), vec![ok(json!({}))]);
    json_stdout(&scratch.run(
        &server.url,
        &[
            "namespace:set-storage-driver",
            "billing",
            " local ",
            "--threshold-bytes=4096",
            "--uri= file:///var/lib/dw ",
            // A blank object-storage option is left out, as in 2.x.
            "--region=",
            "--bucket",
            "--disable",
            "--json",
        ],
    ));
    assert_eq!(
        serde_json::to_string(&server.body(0)).unwrap(),
        r#"{"driver":"local","enabled":false,"threshold_bytes":4096,"config":{"uri":"file:///var/lib/dw"}}"#
    );
}

#[test]
fn worker_register_sends_the_2x_body_and_checks_the_worker_protocol() {
    let scratch = Scratch::new();
    let registered = Reply {
        status: 200,
        headers: vec![("X-Durable-Workflow-Protocol-Version", "1.20")],
        body: Some(json!({"registered": true, "worker_id": "w-1", "protocol_version": "1.20"})),
    };
    let server = Server::new(info(), vec![registered.clone()]);
    let result = json_stdout(&scratch.run(
        &server.url,
        &[
            "worker:register",
            "0",
            "--runtime= ",
            "--workflow-type= a ",
            "--workflow-type=",
            "--activity-type=b",
            "--max-workflow-tasks=3",
            "--json",
        ],
    ));
    assert_eq!(result["worker_id"], "w-1");
    assert_eq!(
        server.request_lines(),
        ["POST /prefix/api/worker/register HTTP/1.1"]
    );
    let body = server.body(0);
    assert_eq!(
        body.as_object().unwrap().keys().collect::<Vec<_>>(),
        [
            "task_queue",
            "runtime",
            "sdk_version",
            "capability_manifest",
            "supported_workflow_types",
            "supported_activity_types",
            "max_concurrent_workflow_tasks",
        ]
    );
    assert_eq!(body["task_queue"], "default");
    assert_eq!(body["runtime"], "external");
    assert_eq!(body["sdk_version"], "dw-cli");
    assert_eq!(body["supported_workflow_types"], json!(["a"]));
    assert_eq!(
        body["capability_manifest"]["sticky_execution"]["reason"],
        "external_diagnostic_worker_uses_complete_durable_history_replay"
    );

    for (headers, body, message) in [
        (
            vec![],
            json!({"registered": true, "protocol_version": "1.20"}),
            "invalid worker-protocol response version for [/worker/register]; expected same-major server minor compatible with [1.0], got [missing].",
        ),
        (
            vec![("X-Durable-Workflow-Protocol-Version", "1.20")],
            json!({"registered": true, "protocol_version": "1.2"}),
            "invalid worker-protocol response body for [/worker/register]",
        ),
        (
            vec![("X-Durable-Workflow-Protocol-Version", "1.20")],
            json!({"registered": 1, "protocol_version": "1.20"}),
            "Worker registration was not confirmed by the server",
        ),
    ] {
        let server = Server::new(
            info(),
            vec![Reply {
                status: 200,
                headers,
                body: Some(body),
            }],
        );
        let output = scratch.run(&server.url, &["worker:register", "w"]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(message), "{stderr}");
        assert_eq!(server.requests().len(), 1);
    }
}

#[test]
fn worker_commands_refuse_a_server_without_the_worker_protocol() {
    let scratch = Scratch::new();
    let mut info = info();
    info.as_object_mut().unwrap().remove("worker_protocol");
    let server = Server::new(info, vec![ok(json!({"workers": []}))]);
    for args in [
        vec!["worker:list"],
        vec!["worker:describe", "w-1"],
        vec!["worker:register"],
        vec!["worker:deregister", "w-1"],
    ] {
        let output = scratch.run(&server.url, &args);
        assert_eq!(output.status.code(), Some(8), "{args:?}: {output:?}");
    }
    assert!(server.requests().is_empty());
}

#[test]
fn worker_list_sends_only_the_given_filters() {
    let scratch = Scratch::new();
    let server = Server::new(info(), vec![ok(json!({"workers": []}))]);
    json_stdout(&scratch.run(
        &server.url,
        &["worker:list", "--task-queue=orders", "--status", "--json"],
    ));
    assert_eq!(
        server.request_lines(),
        ["GET /prefix/api/workers?task_queue=orders HTTP/1.1"]
    );
}

#[test]
fn server_text_in_human_output_is_not_console_markup() {
    let scratch = Scratch::new();
    let server = Server::new(
        info(),
        vec![ok(json!({
            "task_queues": [{"name": "<error>FORGED</error>\u{1b}[2J"}]
        }))],
    );
    let output = scratch.run(&server.url, &["task-queue:list"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("<error>FORGED</error>\\u{001b}[2J"),
        "{stdout}"
    );

    let server = Server::new(
        info(),
        vec![Reply {
            status: 404,
            headers: Vec::new(),
            body: Some(json!({"message": "<error>FORGED</error>"})),
        }],
    );
    let output = scratch.run(&server.url, &["worker:describe", "w-1"]);
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("<error>FORGED</error>"), "{stderr}");
}

/// Cluster info of a Server that advertises the activity dispatch pause
/// (native Server, Server #577).
fn pause_info() -> Value {
    let mut info = info();
    info["capabilities"] = json!({"task_queue_activity_dispatch_pause": true});
    info
}

fn paused_dispatch() -> Value {
    json!({
        "state": "paused",
        "paused": true,
        "reason": "payments vendor outage",
        "paused_at": "2026-11-12T10:00:00.123456Z",
        "paused_by": {"type": "auth:token", "id": "role:operator", "label": "Operator"},
        "resumed_at": null,
        "resumed_by": null
    })
}

fn resumed_dispatch() -> Value {
    json!({
        "state": "active",
        "paused": false,
        "reason": "payments vendor outage",
        "paused_at": "2026-11-12T10:00:00.123456Z",
        "paused_by": {"type": "auth:token", "id": "role:operator", "label": "Operator"},
        "resumed_at": "2026-11-12T11:00:00.000000Z",
        "resumed_by": {"type": "auth:token", "id": "role:admin"}
    })
}

fn dispatch_answer(outcome: Option<&str>, dispatch: Value) -> Value {
    let mut body = json!({
        "namespace": "orders",
        "task_queue": "orders",
        "activity_dispatch": dispatch
    });
    if let Some(outcome) = outcome {
        body["outcome"] = json!(outcome);
    }
    body
}

fn stdout_text(output: &Output) -> String {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn pause_activities_sends_one_pause_with_the_reason_and_reports_it() {
    let scratch = Scratch::new();
    let server = Server::new(
        pause_info(),
        vec![ok(dispatch_answer(Some("paused"), paused_dispatch()))],
    );
    let stdout = stdout_text(&scratch.run(
        &server.url,
        &[
            "task-queue:pause-activities",
            "orders",
            "--reason=payments vendor outage",
        ],
    ));
    assert_eq!(
        server.request_lines(),
        ["POST /prefix/api/task-queues/orders/activity-dispatch/pause HTTP/1.1"]
    );
    assert_eq!(server.body(0), json!({"reason": "payments vendor outage"}));
    for expected in [
        "Paused activity dispatch on task queue orders.",
        "  Namespace: orders",
        "  Activity Dispatch: paused",
        "  Reason: payments vendor outage",
        "  Paused at: 2026-11-12T10:00:00.123456Z",
        "  Paused by: Operator (auth:token role:operator)",
        "dw task-queue:resume-activities",
    ] {
        assert!(stdout.contains(expected), "{expected}: {stdout}");
    }
    assert!(!stdout.contains("Resumed"), "{stdout}");
}

#[test]
fn pause_activities_without_a_reason_sends_an_empty_body_and_json_is_the_server_payload() {
    let scratch = Scratch::new();
    let mut dispatch = paused_dispatch();
    dispatch["reason"] = Value::Null;
    let answer = dispatch_answer(Some("paused"), dispatch);
    let server = Server::new(pause_info(), vec![ok(answer.clone())]);
    let output = scratch.run(
        &server.url,
        &[
            "task-queue:pause-activities",
            "orders",
            "--reason=",
            "--json",
        ],
    );
    assert_eq!(json_stdout(&output), answer);
    assert_eq!(server.body(0), json!({}));
}

#[test]
fn an_already_paused_queue_reports_the_original_pause() {
    let scratch = Scratch::new();
    let server = Server::new(
        pause_info(),
        vec![ok(dispatch_answer(
            Some("already_paused"),
            paused_dispatch(),
        ))],
    );
    let stdout = stdout_text(&scratch.run(
        &server.url,
        &["task-queue:pause-activities", "orders", "--reason=again"],
    ));
    assert_eq!(server.requests().len(), 1);
    for expected in [
        "Activity dispatch on task queue orders was already paused; nothing changed.",
        "  Reason: payments vendor outage",
        "  Paused by: Operator (auth:token role:operator)",
        "the --reason given here was not recorded",
    ] {
        assert!(stdout.contains(expected), "{expected}: {stdout}");
    }
}

#[test]
fn resume_activities_sends_one_resume_and_reports_the_last_pause() {
    let scratch = Scratch::new();
    let server = Server::new(
        pause_info(),
        vec![ok(dispatch_answer(Some("resumed"), resumed_dispatch()))],
    );
    let stdout =
        stdout_text(&scratch.run(&server.url, &["task-queue:resume-activities", "orders"]));
    assert_eq!(
        server.request_lines(),
        ["POST /prefix/api/task-queues/orders/activity-dispatch/resume HTTP/1.1"]
    );
    assert_eq!(server.body(0), json!({}));
    for expected in [
        "Resumed activity dispatch on task queue orders.",
        "  Activity Dispatch: active",
        "  Last pause reason: payments vendor outage",
        "  Resumed at: 2026-11-12T11:00:00.000000Z",
        "  Resumed by: auth:token role:admin",
        "can be leased again",
    ] {
        assert!(stdout.contains(expected), "{expected}: {stdout}");
    }
}

#[test]
fn resuming_a_queue_that_is_not_paused_changes_nothing() {
    let scratch = Scratch::new();
    let never_paused = json!({
        "state": "active", "paused": false, "reason": null, "paused_at": null,
        "paused_by": null, "resumed_at": null, "resumed_by": null
    });
    let answer = dispatch_answer(Some("not_paused"), never_paused);
    let server = Server::new(pause_info(), vec![ok(answer.clone())]);
    let stdout =
        stdout_text(&scratch.run(&server.url, &["task-queue:resume-activities", "orders"]));
    assert!(
        stdout.contains("Activity dispatch on task queue orders was not paused; nothing changed."),
        "{stdout}"
    );
    assert!(!stdout.contains("Last pause"), "{stdout}");

    let server = Server::new(pause_info(), vec![ok(answer.clone())]);
    let output = scratch.run(
        &server.url,
        &["task-queue:resume-activities", "orders", "--json"],
    );
    assert_eq!(json_stdout(&output), answer);
}

#[test]
fn activity_dispatch_reads_the_state_once() {
    let scratch = Scratch::new();
    let answer = dispatch_answer(None, paused_dispatch());
    let server = Server::new(pause_info(), vec![ok(answer.clone())]);
    let stdout = stdout_text(&scratch.run(&server.url, &["task-queue:activity-dispatch", "a/b"]));
    assert_eq!(
        server.request_lines(),
        ["GET /prefix/api/task-queues/a%2Fb/activity-dispatch HTTP/1.1"]
    );
    assert!(stdout.contains("Task Queue: orders"), "{stdout}");
    assert!(stdout.contains("  Activity Dispatch: paused"), "{stdout}");
    assert!(
        stdout.contains("  Reason: payments vendor outage"),
        "{stdout}"
    );

    let server = Server::new(pause_info(), vec![ok(answer.clone())]);
    let output = scratch.run(
        &server.url,
        &["task-queue:activity-dispatch", "orders", "--output=json"],
    );
    assert_eq!(json_stdout(&output), answer);
}

#[test]
fn a_server_without_the_pause_capability_is_refused_before_any_request() {
    let scratch = Scratch::new();
    let mut not_advertised = info();
    not_advertised["capabilities"] = json!({"task_queue_activity_dispatch_pause": false});
    for info in [info(), not_advertised] {
        for args in [
            vec!["task-queue:pause-activities", "orders", "--reason=r"],
            vec!["task-queue:resume-activities", "orders"],
            vec!["task-queue:activity-dispatch", "orders"],
        ] {
            let server = Server::new(info.clone(), vec![ok(json!({}))]);
            let output = scratch.run(&server.url, &args);
            assert_eq!(output.status.code(), Some(8), "{args:?}: {output:?}");
            assert!(server.requests().is_empty(), "{args:?}");
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(
                stderr
                    .contains("does not advertise capabilities.task_queue_activity_dispatch_pause"),
                "{stderr}"
            );
            assert!(stderr.contains("dw task-queue:drain"), "{stderr}");

            let server = Server::new(info.clone(), vec![ok(json!({}))]);
            let mut json_args = args.clone();
            json_args.push("--json");
            let output = scratch.run(&server.url, &json_args);
            assert_eq!(output.status.code(), Some(8), "{args:?}: {output:?}");
            assert!(server.requests().is_empty(), "{args:?}");
            let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(envelope["exit_code"], json!(8), "{envelope}");
            assert_eq!(
                envelope["compatibility"]["detail"],
                json!("server did not advertise capabilities.task_queue_activity_dispatch_pause."),
                "{envelope}"
            );
        }
    }
}

#[test]
fn a_rejected_reason_is_reported_as_the_servers_validation_error() {
    let scratch = Scratch::new();
    let server = Server::new(
        pause_info(),
        vec![Reply {
            status: 422,
            headers: Vec::new(),
            body: Some(json!({
                "message": "The reason field must not be greater than 1000 characters.",
                "errors": {"reason": ["The reason field must not be greater than 1000 characters."]}
            })),
        }],
    );
    let long = format!("--reason={}", "x".repeat(1001));
    let output = scratch.run(
        &server.url,
        &["task-queue:pause-activities", "orders", &long],
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(server.requests().len(), 1);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("The reason field must not be greater than 1000 characters."),
        "{stderr}"
    );
}

#[test]
fn a_lost_pause_or_resume_response_is_never_resent() {
    let scratch = Scratch::new();
    for args in [
        vec!["task-queue:pause-activities", "orders"],
        vec!["task-queue:resume-activities", "orders"],
    ] {
        let server = Server::new(pause_info(), vec![lost()]);
        let mut args = args.clone();
        args.push("--json");
        let output = scratch.run(&server.url, &args);
        assert_eq!(output.status.code(), Some(3), "{args:?}: {output:?}");
        assert_eq!(server.requests().len(), 1, "{args:?}");
    }
}

#[test]
fn describe_shows_activity_dispatch_only_when_the_server_reports_it() {
    let scratch = Scratch::new();
    let server = Server::new(
        info(),
        vec![ok(json!({
            "name": "orders",
            "activity_dispatch": paused_dispatch()
        }))],
    );
    let stdout = stdout_text(&scratch.run(&server.url, &["task-queue:describe", "orders"]));
    for expected in [
        "Activity Dispatch: paused\n",
        "  Reason: payments vendor outage\n",
        "  Paused by: Operator (auth:token role:operator)\n",
    ] {
        assert!(stdout.contains(expected), "{expected}: {stdout}");
    }

    let server = Server::new(
        info(),
        vec![ok(
            json!({"name": "orders", "activity_dispatch": resumed_dispatch()}),
        )],
    );
    let stdout = stdout_text(&scratch.run(&server.url, &["task-queue:describe", "orders"]));
    assert!(stdout.contains("Activity Dispatch: active\n"), "{stdout}");
    assert!(
        stdout.contains("  Resumed at: 2026-11-12T11:00:00.000000Z\n"),
        "{stdout}"
    );

    let server = Server::new(info(), vec![ok(json!({"name": "orders"}))]);
    let stdout = stdout_text(&scratch.run(&server.url, &["task-queue:describe", "orders"]));
    assert!(!stdout.contains("Activity Dispatch"), "{stdout}");
}

#[test]
fn list_adds_the_activity_dispatch_column_only_when_the_server_reports_it() {
    let scratch = Scratch::new();
    let server = Server::new(
        info(),
        vec![ok(json!({
            "task_queues": [
                {"name": "orders", "activity_dispatch": paused_dispatch()},
                {"name": "billing", "activity_dispatch": resumed_dispatch()},
                {"name": "legacy"}
            ]
        }))],
    );
    let stdout = stdout_text(&scratch.run(&server.url, &["task-queue:list"]));
    assert!(stdout.contains("Activity Dispatch"), "{stdout}");
    let cells = |name: &str| {
        stdout
            .lines()
            .find(|line| line.contains(&format!(" {name} ")))
            .unwrap_or_default()
            .split('|')
            .map(str::trim)
            .filter(|cell| !cell.is_empty())
            .collect::<Vec<_>>()
    };
    assert_eq!(cells("orders").last(), Some(&"paused"), "{stdout}");
    assert_eq!(cells("billing").last(), Some(&"active"), "{stdout}");
    assert_eq!(cells("legacy").last(), Some(&"-"), "{stdout}");

    let server = Server::new(
        info(),
        vec![ok(json!({"task_queues": [{"name": "orders"}]}))],
    );
    let stdout = stdout_text(&scratch.run(&server.url, &["task-queue:list"]));
    assert!(!stdout.contains("Activity Dispatch"), "{stdout}");
}

/// Cluster info of a Server that advertises guarded retirement (native
/// Server 3.14.0, Server #519).
fn retirement_info() -> Value {
    let mut info = info();
    info["capabilities"] = json!({"worker_build_retirement": true});
    info
}

fn blocked_inventory() -> Value {
    json!({
        "namespace": "orders",
        "task_queue": "orders",
        "build_id": "build-1",
        "scope": "build",
        "retirable": false,
        "observation": {
            "status": "complete",
            "observed_at": "2026-11-25T10:00:00.000000Z",
            "sample_limit": 20,
            "inventory_revision": "sha256:blocked",
            "atomic_with_action": false
        },
        "counts": {"open_runs": 3, "ready_tasks": 0, "delayed_tasks": 1, "unattributed_runs": 0},
        "blockers": [
            {
                "kind": "open_runs", "count": 3, "waiting_runs": 1, "continued_runs": 0, "child_runs": 0,
                "sample": [{"workflow_id": "order-1", "run_id": "run-1", "workflow_type": "Order", "status": "waiting"}],
                "sample_truncated": true,
                "recovery": "Keep a worker for this cohort running until these runs close."
            },
            {
                "kind": "delayed_tasks", "count": 1, "activity_retries": 1, "timers": 0,
                "sample": [{"task_id": "task-1", "run_id": "run-1"}],
                "sample_truncated": false,
                "recovery": "Keep a compatible worker available until these delayed retries come due."
            }
        ],
        "build_ids": ["build-1"],
        "deployment": null,
        "reason": "live_dependencies",
        "message": "At least one live dependency still needs this build.",
        "expected_resolution": "Let the blocking work finish, or cancel or terminate it, then inspect again."
    })
}

fn clear_inventory(scope: &str) -> Value {
    json!({
        "namespace": "orders",
        "task_queue": "orders",
        "build_id": null,
        "scope": scope,
        "retirable": true,
        "observation": {
            "status": "complete",
            "observed_at": "2026-11-25T10:00:00.000000Z",
            "sample_limit": 20,
            "inventory_revision": "sha256:clear",
            "atomic_with_action": false
        },
        "counts": {"open_runs": 0, "schedules": 0},
        "blockers": [],
        "build_ids": [null, "build-1"],
        "reason": null,
        "message": "No live dependency was observed. The guarded retire action repeats this check atomically before it records retirement.",
        "expected_resolution": null
    })
}

#[test]
fn retirement_reads_one_build_inventory_and_reports_its_blockers() {
    let scratch = Scratch::new();
    let server = Server::new(retirement_info(), vec![ok(blocked_inventory())]);
    let stdout = stdout_text(&scratch.run(
        &server.url,
        &["task-queue:retirement", "orders", "--build-id=build-1"],
    ));
    assert_eq!(
        server.request_lines(),
        ["GET /prefix/api/deployments/orders/orders%40build-1/retirement HTTP/1.1"]
    );
    for expected in [
        "Retirement inventory for build_id build-1 on task queue orders",
        "  Namespace: orders",
        "  Retirable: no",
        "  Reason: live_dependencies",
        "  Inventory: complete",
        "  Inventory revision: sha256:blocked",
        "  Build IDs: build-1",
        "open_runs",
        "Blockers:",
        "  open_runs: 3 (waiting_runs 1, continued_runs 0, child_runs 0)",
        "    Recovery: Keep a worker for this cohort running until these runs close.",
        "    - workflow_id=order-1, run_id=run-1, workflow_type=Order, status=waiting",
        "    (showing 1 of 3)",
        "  delayed_tasks: 1 (activity_retries 1, timers 0)",
        "Next: Let the blocking work finish, or cancel or terminate it, then inspect again.",
    ] {
        assert!(stdout.contains(expected), "{expected}: {stdout}");
    }
    assert!(!stdout.contains("dw task-queue:retire "), "{stdout}");

    let server = Server::new(retirement_info(), vec![ok(blocked_inventory())]);
    let output = scratch.run(
        &server.url,
        &[
            "task-queue:retirement",
            "orders",
            "--build-id=build-1",
            "--json",
        ],
    );
    assert_eq!(json_stdout(&output), blocked_inventory());
}

#[test]
fn retirement_of_a_queue_or_the_unversioned_cohort_uses_its_own_route() {
    let scratch = Scratch::new();
    let server = Server::new(retirement_info(), vec![ok(clear_inventory("task_queue"))]);
    let stdout = stdout_text(&scratch.run(&server.url, &["task-queue:retirement", "a/b"]));
    assert_eq!(
        server.request_lines(),
        ["GET /prefix/api/task-queues/a%2Fb/retirement HTTP/1.1"]
    );
    for expected in [
        "Retirement inventory for task queue orders",
        "  Retirable: yes",
        "  Build IDs: (unversioned), build-1",
        "dw task-queue:retire a/b --expected-revision=sha256:clear",
    ] {
        assert!(stdout.contains(expected), "{expected}: {stdout}");
    }
    assert!(!stdout.contains("Blockers:"), "{stdout}");

    let server = Server::new(retirement_info(), vec![ok(clear_inventory("build"))]);
    let stdout = stdout_text(&scratch.run(
        &server.url,
        &["task-queue:retirement", "a/b", "--unversioned"],
    ));
    assert_eq!(
        server.request_lines(),
        ["GET /prefix/api/deployments/orders/a%2Fb%40unversioned/retirement HTTP/1.1"]
    );
    assert!(
        stdout.contains("dw task-queue:retire a/b --unversioned --expected-revision=sha256:clear"),
        "{stdout}"
    );
}

#[test]
fn retire_sends_one_guarded_request_bound_to_the_inspected_revision() {
    let scratch = Scratch::new();
    let mut retired = clear_inventory("build");
    retired["build_id"] = json!("build-1");
    retired["build_ids"] = json!(["build-1"]);
    retired["outcome"] = json!("retired");
    retired["command_status"] = json!("accepted");
    retired["changed"] = json!(true);
    retired["retired_at"] = json!("2026-11-25T10:05:00.000000Z");
    retired["retired_by"] =
        json!({"type": "auth:token", "id": "role:operator", "label": "Operator"});
    retired["message"] = json!("Retired: no live dependency was observed in the transition that recorded retirement. Its workers are marked draining and claim nothing.");
    retired["observation"]["atomic_with_action"] = json!(true);
    let server = Server::new(retirement_info(), vec![ok(retired.clone())]);
    let stdout = stdout_text(&scratch.run(
        &server.url,
        &[
            "task-queue:retire",
            "orders",
            "--build-id=build-1",
            "--expected-revision=sha256:clear",
        ],
    ));
    assert_eq!(
        server.request_lines(),
        ["POST /prefix/api/deployments/orders/orders%40build-1/retire HTTP/1.1"]
    );
    assert_eq!(
        server.body(0),
        json!({"expected_inventory_revision": "sha256:clear"})
    );
    for expected in [
        "Retired build_id build-1 on task queue orders.",
        "  Namespace: orders",
        "  Retired at: 2026-11-25T10:05:00.000000Z",
        "  Retired by: Operator (auth:token role:operator)",
        "  Inventory revision: sha256:clear",
        "Its workers are marked draining and claim nothing.",
    ] {
        assert!(stdout.contains(expected), "{expected}: {stdout}");
    }
    assert!(!stdout.contains("Retirable:"), "{stdout}");

    let server = Server::new(retirement_info(), vec![ok(retired.clone())]);
    let output = scratch.run(&server.url, &["task-queue:retire", "orders", "--json"]);
    assert_eq!(json_stdout(&output), retired);
    assert_eq!(
        server.request_lines(),
        ["POST /prefix/api/task-queues/orders/retire HTTP/1.1"]
    );
    assert_eq!(server.body(0), json!({}));
}

#[test]
fn a_refused_retire_changes_nothing_and_reports_the_blockers() {
    let scratch = Scratch::new();
    let mut refused = blocked_inventory();
    refused["rejection_reason"] = json!("live_dependencies");
    refused["outcome"] = json!("rejected_live_dependencies");
    refused["command_status"] = json!("rejected");
    refused["changed"] = json!(false);
    let reply = Reply {
        status: 409,
        headers: Vec::new(),
        body: Some(refused.clone()),
    };
    let server = Server::new(retirement_info(), vec![reply.clone()]);
    let output = scratch.run(
        &server.url,
        &["task-queue:retire", "orders", "--build-id=build-1"],
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(server.requests().len(), 1);
    let stderr = String::from_utf8(output.stderr).unwrap();
    for expected in [
        "At least one live dependency still needs this build.",
        "Reason: live_dependencies",
        "  open_runs: 3 (waiting_runs 1, continued_runs 0, child_runs 0)",
        "    Recovery: Keep a worker for this cohort running until these runs close.",
        "    - workflow_id=order-1, run_id=run-1, workflow_type=Order, status=waiting",
        "  - Let the blocking work finish, or cancel or terminate it, then inspect again.",
    ] {
        assert!(stderr.contains(expected), "{expected}: {stderr}");
    }
    assert!(!stderr.contains("Retirable:"), "{stderr}");

    let server = Server::new(retirement_info(), vec![reply]);
    let output = scratch.run(
        &server.url,
        &[
            "task-queue:retire",
            "orders",
            "--build-id=build-1",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(server.requests().len(), 1);
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["exit_code"], json!(2), "{envelope}");
    assert_eq!(envelope["status_code"], json!(409), "{envelope}");
    assert_eq!(envelope["reason"], json!("live_dependencies"), "{envelope}");
    assert_eq!(
        envelope["outcome"],
        json!("rejected_live_dependencies"),
        "{envelope}"
    );
    assert_eq!(envelope["server_response"], refused, "{envelope}");
    assert_eq!(
        envelope["recommendations"][0]["id"],
        json!("retirement.refused"),
        "{envelope}"
    );
}

#[test]
fn a_server_without_retirement_is_refused_before_any_request() {
    let scratch = Scratch::new();
    let mut not_advertised = info();
    not_advertised["capabilities"] = json!({"worker_build_retirement": false});
    for info in [info(), not_advertised] {
        for args in [
            vec!["task-queue:retirement", "orders", "--build-id=build-1"],
            vec!["task-queue:retire", "orders"],
        ] {
            let server = Server::new(info.clone(), vec![ok(json!({}))]);
            let output = scratch.run(&server.url, &args);
            assert_eq!(output.status.code(), Some(8), "{args:?}: {output:?}");
            assert!(server.requests().is_empty(), "{args:?}");
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(
                stderr.contains("does not advertise capabilities.worker_build_retirement"),
                "{stderr}"
            );
        }
    }
}

#[test]
fn retirement_targets_are_checked_before_any_request() {
    let scratch = Scratch::new();
    for (args, message) in [
        (
            vec![
                "task-queue:retire",
                "orders",
                "--build-id=b",
                "--unversioned",
            ],
            "--unversioned cannot be combined with --build-id",
        ),
        (
            vec!["task-queue:retirement", "orders", "--build-id=a@b"],
            "containing \"@\"",
        ),
        (
            vec!["task-queue:retire", "orders", "--build-id=unversioned"],
            "names the unversioned cohort",
        ),
    ] {
        let server = Server::new(retirement_info(), vec![ok(json!({}))]);
        let output = scratch.run(&server.url, &args);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {output:?}");
        assert!(server.requests().is_empty(), "{args:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(message), "{message}: {stderr}");
    }
}

#[test]
fn a_lost_retire_response_is_never_resent() {
    let scratch = Scratch::new();
    let server = Server::new(retirement_info(), vec![lost()]);
    let output = scratch.run(
        &server.url,
        &[
            "task-queue:retire",
            "orders",
            "--build-id=build-1",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn worker_register_declares_capabilities_and_prints_the_registration_token() {
    let scratch = Scratch::new();
    let registered = Reply {
        status: 200,
        headers: vec![("X-Durable-Workflow-Protocol-Version", "1.20")],
        body: Some(json!({
            "registered": true,
            "worker_id": "w-1",
            "registration_token": "0123456789abcdef0123456789abcdef",
            "protocol_version": "1.20"
        })),
    };
    let server = Server::new(info(), vec![registered]);
    let output = scratch.run(
        &server.url,
        &[
            "worker:register",
            "w-1",
            "--task-queue=orders",
            "--capability=query_tasks",
            "--capability= ",
            "--capability= lease_registration_token ",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Worker registered\n  Worker ID: w-1\n  Task Queue: orders\n  Runtime: external\n  Build ID: (unversioned)\n  Registration Token: 0123456789abcdef0123456789abcdef\nPass it to the task commands with --registration-token or $DURABLE_WORKFLOW_WORKER_REGISTRATION_TOKEN. Registering again replaces it.\n"
    );
    let body = server.body(0);
    assert_eq!(
        body["capabilities"],
        json!(["query_tasks", "lease_registration_token"])
    );
    assert_eq!(
        body.as_object().unwrap().keys().next_back().unwrap(),
        "capabilities"
    );

    // No token in the response, as from a Server before Native 3.50.0: the
    // 2.x lines only. No --capability: no capabilities field.
    let server = Server::new(
        info(),
        vec![Reply {
            status: 200,
            headers: vec![("X-Durable-Workflow-Protocol-Version", "1.20")],
            body: Some(json!({"registered": true, "worker_id": "w-1", "protocol_version": "1.20"})),
        }],
    );
    let output = scratch.run(&server.url, &["worker:register", "w-1"]);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Worker registered\n  Worker ID: w-1\n  Task Queue: default\n  Runtime: external\n  Build ID: (unversioned)\n"
    );
    assert!(server.body(0).get("capabilities").is_none());
}
