//! Which Server, namespace and token a command uses when `--env`, the
//! `DURABLE_WORKFLOW_*` variables and the default profile disagree (cli#252).

use serde_json::Value;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A Server that refuses every request and keeps its head.
struct Server {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let kept = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                kept.lock().unwrap().push(answer(stream));
            }
        });
        Self { url, requests }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

fn answer(mut stream: TcpStream) -> String {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut head = Vec::new();
    let mut byte = [0];
    while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
        head.push(byte[0]);
    }
    let _ = stream.write_all(
        b"HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
    );
    String::from_utf8_lossy(&head).to_lowercase()
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "dw-env-precedence-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn run(&self, args: &[&str], variables: &[(&str, &str)]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_dw"))
            .args(args)
            .env_clear()
            .env("DW_CONFIG_HOME", &self.0)
            .envs(variables.iter().copied())
            .output()
            .unwrap()
    }

    fn set(&self, args: &[&str]) {
        let output = self.run(&[&["env:set"], args].concat(), &[]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
    }

    /// The connection `dw doctor` resolved.
    fn connection(&self, args: &[&str], variables: &[(&str, &str)]) -> Value {
        let output = self.run(&[&["doctor", "--json"], args].concat(), variables);
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        document["connection"].clone()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_named_profile_wins_over_every_variable() {
    let (staging, other) = (Server::start(), Server::start());
    let scratch = Scratch::new();
    scratch.set(&[
        "staging",
        "--server",
        &staging.url,
        "--namespace=orders",
        "--token=staging-token",
    ]);
    let variables = [
        ("DURABLE_WORKFLOW_SERVER_URL", other.url.as_str()),
        ("DURABLE_WORKFLOW_AUTH_TOKEN", "other-token"),
        ("DURABLE_WORKFLOW_NAMESPACE", "other"),
        ("DURABLE_WORKFLOW_TLS_VERIFY", "false"),
        ("DW_ENV", "missing"),
    ];
    let output = scratch.run(
        &["workflow:terminate", "order-1", "--env=staging"],
        &variables,
    );
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert!(other.requests().is_empty(), "{:?}", other.requests());
    let requests = staging.requests();
    assert!(!requests.is_empty());
    for request in requests {
        assert!(
            request.contains("authorization: bearer staging-token"),
            "{request}"
        );
        assert!(!request.contains("other"), "{request}");
    }

    let connection = scratch.connection(&["--env=staging"], &variables);
    assert_eq!(connection["server"], staging.url.as_str());
    assert_eq!(connection["namespace"], "orders");
    assert_eq!(connection["tls"]["verify"], true);
    let effective = &connection["effective_config"];
    for field in ["server", "namespace", "tls"] {
        assert_eq!(effective[field]["source"], "profile", "{field}");
    }
    assert_eq!(effective["profile"]["source"], "flag");
}

#[test]
fn an_option_overrides_one_value_of_a_named_profile() {
    let scratch = Scratch::new();
    scratch.set(&["staging", "--server=http://127.0.0.1:1", "--token=a"]);
    let connection = scratch.connection(&["--env=staging", "--namespace=billing"], &[]);
    assert_eq!(connection["server"], "http://127.0.0.1:1");
    assert_eq!(connection["namespace"], "billing");
}

#[test]
fn a_variable_never_fills_a_gap_in_a_named_profile() {
    let (staging, other) = (Server::start(), Server::start());
    let scratch = Scratch::new();
    scratch.set(&["no-token", "--server", &staging.url]);
    scratch.set(&[
        "unset-token",
        "--server",
        &staging.url,
        "--token-env=STAGING_TOKEN",
    ]);
    scratch.set(&["no-server", "--token=a"]);
    for (profile, variable, value, expected) in [
        (
            "no-token",
            "DURABLE_WORKFLOW_AUTH_TOKEN",
            "other-token",
            "[no-token] has no token",
        ),
        (
            "unset-token",
            "DURABLE_WORKFLOW_AUTH_TOKEN",
            "other-token",
            "reads its token from STAGING_TOKEN, which is not set",
        ),
        (
            "no-token",
            "DURABLE_WORKFLOW_NAMESPACE",
            "other",
            "[no-token] has no namespace",
        ),
        (
            "no-server",
            "DURABLE_WORKFLOW_SERVER_URL",
            &other.url,
            "[no-server] has no server",
        ),
    ] {
        let output = scratch.run(&["workflow:list", "--env", profile], &[(variable, value)]);
        let text = String::from_utf8_lossy(&output.stderr).replace('\n', " ");
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(text.contains(expected), "{text}");
        assert!(text.contains(variable), "{text}");
        assert!(!text.contains("other-token"), "{text}");
    }
    assert!(staging.requests().is_empty());
    assert!(other.requests().is_empty());
}

#[test]
fn a_variable_still_wins_over_the_default_profile() {
    let scratch = Scratch::new();
    scratch.set(&["local", "--server=http://127.0.0.1:1", "--make-default"]);
    let variables = [("DURABLE_WORKFLOW_SERVER_URL", "http://127.0.0.1:2")];
    let connection = scratch.connection(&[], &variables);
    assert_eq!(connection["server"], "http://127.0.0.1:2");
    assert_eq!(
        connection["effective_config"]["server"]["source"],
        "DURABLE_WORKFLOW_SERVER_URL"
    );
}

/// Runs `workflow:list` and returns its stderr. The Server refuses it.
fn list(scratch: &Scratch, args: &[&str], variables: &[(&str, &str)]) -> String {
    let output = scratch.run(&[&["workflow:list", "--json"], args].concat(), variables);
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("was not sent"), "{stdout}");
    if !stdout.is_empty() {
        serde_json::from_str::<Value>(&stdout).unwrap();
    }
    String::from_utf8(output.stderr).unwrap()
}

/// Whether the Server got `token` in each request, or no token at all.
fn assert_token(server: &Server, token: Option<&str>) {
    let requests = server.requests();
    assert!(!requests.is_empty());
    for request in requests {
        match token {
            Some(token) => assert!(
                request.contains(&format!("authorization: bearer {token}\r\n")),
                "{request}"
            ),
            None => assert!(
                !request.contains("authorization:") && !request.contains("saved-token"),
                "{request}"
            ),
        }
    }
}

#[test]
fn a_saved_token_never_goes_to_another_server() {
    let own = Server::start();
    let scratch = Scratch::new();
    scratch.set(&[
        "local",
        "--server",
        &own.url,
        "--token=saved-token",
        "--make-default",
    ]);
    scratch.set(&[
        "from-variable",
        "--server",
        &own.url,
        "--token-env=SAVED_TOKEN",
    ]);
    scratch.set(&["no-server", "--token=saved-token"]);
    type Case<'a> = (&'a str, &'a [&'a str], &'a [(&'a str, &'a str)], bool);
    let cases: [Case; 6] = [
        ("local", &[], &[], false),
        ("local", &[], &[], true),
        ("local", &["--env=local"], &[], true),
        (
            "from-variable",
            &[],
            &[("DW_ENV", "from-variable"), ("SAVED_TOKEN", "saved-token")],
            false,
        ),
        (
            "from-variable",
            &["--env=from-variable"],
            &[("SAVED_TOKEN", "saved-token")],
            true,
        ),
        ("no-server", &["--env=no-server"], &[], true),
    ];
    for (profile, args, variables, by_option) in cases {
        let other = Server::start();
        let mut args = args.to_vec();
        let mut variables = variables.to_vec();
        if by_option {
            args.extend(["--server", &other.url]);
        } else {
            variables.push(("DURABLE_WORKFLOW_SERVER_URL", &other.url));
        }
        let text = list(&scratch, &args, &variables);
        assert_token(&other, None);
        let line = format!(
            "The token of the dw environment [{profile}] was not sent to {}",
            other.url
        );
        assert_eq!(text.matches(&line).count(), 1, "{text}");
        assert!(text.contains("pass --token"), "{text}");
        assert!(!text.contains("saved-token"), "{text}");

        let connection = scratch.connection(&args, &variables);
        assert_eq!(connection["token"]["present"], false);
        assert_eq!(connection["effective_config"]["auth"]["source"], "none");
    }
    assert!(own.requests().is_empty(), "{:?}", own.requests());
}

#[test]
fn a_saved_token_goes_to_its_own_server_however_the_address_is_written() {
    let own = Server::start();
    let scratch = Scratch::new();
    scratch.set(&[
        "local",
        "--server",
        &own.url,
        "--token=saved-token",
        "--make-default",
    ]);
    let slash = format!("{}/", own.url);
    let upper = own.url.replace("http:", "HTTP:");
    for (args, variables) in [
        (vec![], vec![]),
        (vec!["--env=local"], vec![]),
        (vec!["--server", &slash], vec![]),
        (vec!["--env=local", "--server", &upper], vec![]),
        (
            vec![],
            vec![("DURABLE_WORKFLOW_SERVER_URL", slash.as_str())],
        ),
    ] {
        let text = list(&scratch, &args, &variables);
        assert!(!text.contains("was not sent"), "{text}");
    }
    assert_token(&own, Some("saved-token"));
}

#[test]
fn a_token_from_an_option_or_a_variable_goes_to_any_server() {
    let scratch = Scratch::new();
    scratch.set(&[
        "local",
        "--server=http://127.0.0.1:1",
        "--token=saved-token",
        "--make-default",
    ]);
    for (args, variables) in [
        (vec!["--token=given"], vec![]),
        (vec!["--env=local", "--token=given"], vec![]),
        (vec![], vec![("DURABLE_WORKFLOW_AUTH_TOKEN", "given")]),
    ] {
        let other = Server::start();
        let args = [args, vec!["--server", &other.url]].concat();
        let text = list(&scratch, &args, &variables);
        assert!(!text.contains("was not sent"), "{text}");
        assert_token(&other, Some("given"));
    }
}
