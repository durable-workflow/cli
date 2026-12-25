//! workflow:describe, workflow:show-run, workflow:history and
//! workflow:history-export against a loopback Server that answers each
//! request from a queue, so paging and --follow are observable.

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
            "dw-workflow-run-{}-{now}-{}",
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

struct Reply {
    status: u16,
    control_plane: bool,
    body: Value,
}

fn ok(body: Value) -> Reply {
    Reply {
        status: 200,
        control_plane: true,
        body,
    }
}

/// Cluster info is always the document of a current Server. Every other
/// request takes the next queued reply; the last one repeats.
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
                let mut bytes = Vec::new();
                let mut buffer = [0; 2048];
                while !bytes.windows(4).any(|part| part == b"\r\n\r\n") {
                    match stream.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(size) => bytes.extend_from_slice(&buffer[..size]),
                    }
                }
                let request = String::from_utf8_lossy(&bytes).into_owned();
                let (status, control_plane, body) =
                    if request.starts_with("GET /prefix/api/cluster/info ") {
                        (200, true, info.clone())
                    } else {
                        observed.lock().unwrap().push(request);
                        let mut queue = queue.lock().unwrap();
                        let reply = if queue.len() > 1 {
                            queue.pop_front().unwrap()
                        } else {
                            let last = queue.front().unwrap();
                            Reply {
                                status: last.status,
                                control_plane: last.control_plane,
                                body: last.body.clone(),
                            }
                        };
                        (reply.status, reply.control_plane, reply.body)
                    };
                let payload = serde_json::to_vec(&body).unwrap();
                let version = if control_plane {
                    "X-Durable-Workflow-Control-Plane-Version: 2\r\n"
                } else {
                    ""
                };
                let head = format!("HTTP/1.1 {status} Test\r\n{version}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", payload.len());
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
}

fn info() -> Value {
    serde_json::from_str(include_str!("../src/compat/fixtures/cluster-info.json")).unwrap()
}

fn contract(operation: &str) -> Value {
    json!({
        "schema": "durable-workflow.v2.control-plane-response",
        "version": 1,
        "operation": operation,
        "contract": {
            "schema": "durable-workflow.v2.control-plane-response.contract",
            "version": 1,
            "legacy_field_policy": "reject_non_canonical",
            "legacy_fields": {},
            "required_fields": [],
            "success_fields": []
        }
    })
}

fn run_body(status: &str) -> Value {
    json!({
        "workflow_id": "chk-42",
        "run_id": "run-7",
        "status": status,
        "control_plane": contract("describe"),
    })
}

fn json_stdout(output: &Output) -> Value {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn describe_encodes_identifiers_as_single_path_segments() {
    let scratch = Scratch::new();
    let server = Server::new(info(), vec![ok(run_body("running"))]);
    let result = json_stdout(&scratch.run(
        &server.url,
        &["workflow:describe", "a/b?c#d", "--run-id=r/1", "--json"],
    ));
    assert_eq!(result["namespace"], "orders");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0]
        .to_lowercase()
        .starts_with("get /prefix/api/workflows/a%2fb%3fc%23d/runs/r%2f1 http/1.1"));
    assert!(requests[0].contains("Bearer fixture-token"));
}

#[test]
fn human_run_descriptions_label_protected_and_unavailable_external_payloads() {
    let scratch = Scratch::new();
    let mut body = run_body("completed");
    body["input_envelope"] = json!({"codec":"avro","blob":"wwELpww/1sMRygAAAA=="});
    body["output_envelope"] =
        json!({"codec":"avro","external_payload":{"reference_id":"reference"}});
    let server = Server::new(
        info(),
        vec![ok(body.clone()), ok(body.clone()), ok(body.clone())],
    );
    for args in [
        vec!["workflow:describe", "chk-42", "--run-id=run-7"],
        vec!["workflow:show-run", "chk-42", "run-7"],
    ] {
        let output = scratch.run(&server.url, &args);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("  Input: Protected payload\n"), "{stdout}");
        assert!(
            stdout.contains("  Output: External payload unavailable\n"),
            "{stdout}"
        );
        assert!(!stdout.contains("wwELpww/1sMRygAAAA=="), "{stdout}");
    }
    let output = scratch.run(
        &server.url,
        &["workflow:show-run", "chk-42", "run-7", "--json"],
    );
    let result = json_stdout(&output);
    assert_eq!(result["input_envelope"], body["input_envelope"]);
    assert_eq!(result["output_envelope"], body["output_envelope"]);
}

#[test]
fn a_description_says_when_a_cancelled_run_closes_at_the_latest() {
    let scratch = Scratch::new();
    let mut body = run_body("waiting");
    body["cancellation_request"] = json!({
        "requested_at": "2026-12-23T12:00:00.000000Z",
        "cleanup_deadline_at": "2026-12-23T12:10:00.000000Z",
    });
    let server = Server::new(info(), vec![ok(body), ok(run_body("waiting"))]);
    let asked = scratch.run(&server.url, &["workflow:describe", "chk-42"]);
    let asked = String::from_utf8(asked.stdout).unwrap();
    assert!(
        asked.contains(
            "  Cancellation: requested at 2026-12-23T12:00:00.000000Z, \
             closes at 2026-12-23T12:10:00.000000Z at the latest\n"
        ),
        "{asked}"
    );
    let open = scratch.run(&server.url, &["workflow:describe", "chk-42"]);
    let open = String::from_utf8(open.stdout).unwrap();
    assert!(!open.contains("Cancellation:"), "{open}");
}

#[test]
fn a_description_says_why_a_task_stands_still() {
    let scratch = Scratch::new();
    let mut refused = run_body("waiting");
    refused["task_attention"] = json!({
        "reason": "task_hand_out_failed",
        "message": "The Server can't hand out the workflow task. Its history breaks a rule.",
        "next_try_at": "2026-12-24T12:00:08.000000Z",
        "next_step": "Terminate the run, or cancel it.",
    });
    let mut lost = run_body("waiting");
    lost["task_attention"] = json!({"reason": "workflow_task_lease_lost", "consecutive": 4});
    let server = Server::new(info(), vec![ok(refused), ok(lost), ok(run_body("waiting"))]);
    let describe = || {
        let output = scratch.run(&server.url, &["workflow:describe", "chk-42"]);
        String::from_utf8(output.stdout).unwrap()
    };
    let shown = describe();
    assert!(
        shown.contains(
            "  Problem: The Server can't hand out the workflow task. Its history breaks a rule.\n  \
             Next Try: 2026-12-24T12:00:08.000000Z\n  What Helps: Terminate the run, or cancel it.\n"
        ),
        "{shown}"
    );
    let shown = describe();
    assert!(
        shown.contains("  Problem: Workers lost the workflow task 4 times in a row\n"),
        "{shown}"
    );
    assert!(!shown.contains("Next Try:"), "{shown}");
    assert!(!describe().contains("Problem:"));
}

#[test]
fn a_description_says_why_a_run_was_cancelled() {
    let scratch = Scratch::new();
    let mut body = run_body("cancelled");
    body["closed_reason"] = json!("cleanup_timed_out");
    body["stop_reason"] = json!("The customer changed their mind");
    let server = Server::new(info(), vec![ok(body)]);
    let closed = scratch.run(&server.url, &["workflow:describe", "chk-42"]);
    let closed = String::from_utf8(closed.stdout).unwrap();
    assert!(
        closed.contains("  Closed Reason: cleanup_timed_out\n"),
        "{closed}"
    );
    assert!(
        closed.contains("  Reason: The customer changed their mind\n"),
        "{closed}"
    );
}

#[test]
fn a_description_names_the_error_that_ended_the_cleanup() {
    let scratch = Scratch::new();
    let mut own = run_body("cancelled");
    own["closed_reason"] = json!("cleanup_failed");
    own["cleanup_failure"] = json!({"type": null, "message": "no such order"});
    let mut refund = own.clone();
    refund["cleanup_failure"] =
        json!({"type": "CardError", "message": "declined", "activity_type": "refund"});
    let server = Server::new(info(), vec![ok(own), ok(refund)]);
    for line in [
        "  Cleanup Failed: no such order\n",
        "  Cleanup Failed in refund: CardError: declined\n",
    ] {
        let closed = scratch.run(&server.url, &["workflow:describe", "chk-42"]);
        let closed = String::from_utf8(closed.stdout).unwrap();
        assert!(closed.contains(line), "{closed}");
    }
}

#[test]
fn a_description_says_that_a_cancellation_came_too_late() {
    let scratch = Scratch::new();
    let mut twice = run_body("completed");
    twice["cancellation_too_late"] =
        json!({"requested_at": "2026-12-25T08:20:11.123456Z", "reason": "Ordered twice"});
    let mut silent = twice.clone();
    silent["cancellation_too_late"]["reason"] = json!(null);
    let server = Server::new(info(), vec![ok(twice), ok(silent)]);
    for reason in [" (Ordered twice)", ""] {
        let closed = scratch.run(&server.url, &["workflow:describe", "chk-42"]);
        let closed = String::from_utf8(closed.stdout).unwrap();
        let line = format!(
            "  Cancellation Too Late: requested at 2026-12-25T08:20:11.123456Z{reason}, but the workflow had already ended by itself\n"
        );
        assert!(closed.contains(&line), "{closed}");
    }
}

#[test]
fn describe_with_an_empty_run_id_reads_the_current_run() {
    let scratch = Scratch::new();
    let server = Server::new(info(), vec![ok(run_body("running"))]);
    json_stdout(&scratch.run(
        &server.url,
        &["workflow:describe", "chk-42", "--run-id=", "--json"],
    ));
    assert_eq!(
        server.request_lines(),
        ["GET /prefix/api/workflows/chk-42 HTTP/1.1"]
    );
}

#[test]
fn empty_and_dot_identifiers_are_refused_before_any_workflow_request() {
    let scratch = Scratch::new();
    for args in [
        vec!["workflow:describe", ".."],
        vec!["workflow:show-run", "chk-42", "."],
        vec!["workflow:history", "", "run-7"],
        vec!["workflow:history-export", "chk-42", ".."],
    ] {
        let server = Server::new(info(), vec![ok(run_body("running"))]);
        let mut args = args.clone();
        args.push("--output=json");
        let output = scratch.run(&server.url, &args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(server.requests().is_empty(), "{args:?}");
    }
}

#[test]
fn follow_polls_until_the_run_is_terminal() {
    let scratch = Scratch::new();
    let server = Server::new(
        info(),
        vec![ok(run_body("running")), ok(run_body("completed"))],
    );
    let output = scratch.run(
        &server.url,
        &["workflow:show-run", "chk-42", "run-7", "--follow"],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.starts_with("Following run (status: running)...\n  Status changed: running -> completed\n\nWorkflow Run\n"), "{stdout}");
    assert_eq!(server.requests().len(), 2);
}

#[test]
fn compatibility_refusal_sends_no_workflow_request() {
    let scratch = Scratch::new();
    let mut incompatible = info();
    incompatible["control_plane"]["version"] = json!("99");
    let server = Server::new(incompatible, vec![ok(run_body("running"))]);
    for args in [
        vec!["workflow:describe", "chk-42"],
        vec!["workflow:show-run", "chk-42", "run-7"],
        vec!["workflow:history", "chk-42", "run-7"],
        vec!["workflow:history-export", "chk-42", "run-7"],
    ] {
        assert_eq!(scratch.run(&server.url, &args).status.code(), Some(8));
    }
    assert!(server.requests().is_empty());
}

#[test]
fn redirects_are_refused_without_following() {
    let scratch = Scratch::new();
    let server = Server::new(
        info(),
        vec![Reply {
            status: 302,
            control_plane: true,
            body: json!({"message": "moved"}),
        }],
    );
    let output = scratch.run(&server.url, &["workflow:describe", "chk-42", "--json"]);
    assert_ne!(output.status.code(), Some(0));
    assert_eq!(server.requests().len(), 1);
}

fn history_page(events: Value, token: Option<&str>) -> Reply {
    ok(json!({
        "workflow_id": "chk-42",
        "run_id": "run-7",
        "events": events,
        "next_page_token": token,
        "control_plane": contract("history"),
    }))
}

#[test]
fn history_follows_every_page_and_returns_one_envelope() {
    let scratch = Scratch::new();
    let server = Server::new(
        info(),
        vec![
            history_page(json!([{"sequence": 1}, {"sequence": 2}]), Some("page/2")),
            history_page(json!([{"sequence": 3, "namespace": "other"}]), None),
        ],
    );
    let result = json_stdout(&scratch.run(
        &server.url,
        &[
            "workflow:history",
            "chk-42",
            "run-7",
            "--page-size=2",
            "--json",
        ],
    ));
    assert_eq!(
        result["events"],
        json!([
            {"sequence": 1, "namespace": "orders"},
            {"sequence": 2, "namespace": "orders"},
            {"sequence": 3, "namespace": "other"},
        ])
    );
    assert!(result.get("next_page_token").is_none());
    assert_eq!(result["namespace"], "orders");
    assert_eq!(
        server.request_lines(),
        [
            "GET /prefix/api/workflows/chk-42/runs/run-7/history?wait_new_event=0&page_size=2 HTTP/1.1",
            "GET /prefix/api/workflows/chk-42/runs/run-7/history?wait_new_event=0&page_size=2&next_page_token=page%2F2 HTTP/1.1",
        ]
    );
}

#[test]
fn human_history_labels_protected_envelopes_and_preserves_machine_payloads() {
    let scratch = Scratch::new();
    let blob = "wwELpww/1sMRygAAAA==";
    let payload = json!({
        "activity": {"result": {"codec": "avro", "blob": blob}},
        "attempt_number": 1,
    });
    let events = json!([{"sequence":7,"event_type":"ActivityCompleted","payload":payload}]);
    let server = Server::new(
        info(),
        vec![
            history_page(events.clone(), None),
            history_page(events, None),
        ],
    );
    let output = scratch.run(&server.url, &["workflow:history", "chk-42", "run-7"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Protected payload"), "{stdout}");
    assert!(stdout.contains("ActivityCompleted"), "{stdout}");
    assert!(!stdout.contains(blob), "{stdout}");
    let result = json_stdout(&scratch.run(
        &server.url,
        &["workflow:history", "chk-42", "run-7", "--json"],
    ));
    assert_eq!(result["events"][0]["payload"], payload);
}

#[test]
fn history_without_a_run_id_reads_the_current_run() {
    let scratch = Scratch::new();
    let events = json!([{"sequence": 1, "event_type": "WorkflowStarted", "payload": {}}]);
    let server = Server::new(
        info(),
        vec![ok(run_body("running")), history_page(events, None)],
    );
    let output = scratch.run(&server.url, &["workflow:history", "chk-42"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("WorkflowStarted"));
    let requests = server.requests.lock().unwrap();
    assert!(
        requests
            .iter()
            .any(|request| request.contains("/workflows/chk-42/runs/run-7/history")),
        "{requests:?}"
    );
}

#[test]
fn history_jsonl_streams_each_event_and_follow_asks_for_new_events() {
    let scratch = Scratch::new();
    let server = Server::new(
        info(),
        vec![
            history_page(json!([{"sequence": 1}]), Some("next")),
            history_page(json!([{"sequence": 2}]), None),
        ],
    );
    let output = scratch.run(
        &server.url,
        &[
            "workflow:history",
            "chk-42",
            "run-7",
            "--follow",
            "--output=jsonl",
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "{\"sequence\":1,\"namespace\":\"orders\"}\n{\"sequence\":2,\"namespace\":\"orders\"}\n"
    );
    assert!(server.request_lines()[0].contains("?wait_new_event=1 "));
}

#[test]
fn history_export_writes_the_bundle_to_a_file_and_confirms_on_stderr() {
    let scratch = Scratch::new();
    let bundle = json!({"schema": "durable-workflow.v2.history-export", "history_events": [], "payloads": {}});
    let server = Server::new(
        info(),
        vec![Reply {
            status: 200,
            control_plane: false,
            body: bundle,
        }],
    );
    let file = scratch.0.join("bundle.json");
    let output = scratch.run(
        &server.url,
        &[
            "workflow:history-export",
            "chk-42",
            "run-7",
            "-o",
            file.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("Exported namespace orders to {}\n", file.display())
    );
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "{\n  \"schema\": \"durable-workflow.v2.history-export\",\n  \"history_events\": [],\n  \"payloads\": {},\n  \"namespace\": \"orders\"\n}\n"
    );
    assert_eq!(
        server.request_lines(),
        ["GET /prefix/api/workflows/chk-42/runs/run-7/history/export HTTP/1.1"]
    );
}

#[test]
fn server_error_text_is_not_console_markup() {
    let scratch = Scratch::new();
    let server = Server::new(
        info(),
        vec![Reply {
            status: 404,
            control_plane: true,
            body: json!({"message": "<error>FORGED</error>\u{1b}[2J"}),
        }],
    );
    let output = scratch.run(&server.url, &["workflow:describe", "chk-42"]);
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("<error>FORGED</error>\\u{001b}[2J"),
        "{stderr}"
    );
}
