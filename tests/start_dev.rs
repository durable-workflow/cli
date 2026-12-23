//! The built dw starts a real native Server without any external executables.
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Project(PathBuf);
impl Project {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "dw-native-dev-{}-{now}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("empty-bin")).unwrap();
        Self(root)
    }
    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dw"));
        command
            .args(arguments)
            .current_dir(&self.0)
            .env_clear()
            .env("HOME", &self.0)
            .env("DW_CONFIG_HOME", self.0.join("config"))
            .env("PATH", self.0.join("empty-bin"))
            .stdin(Stdio::null());
        #[cfg(windows)]
        {
            // Windows' network and SQLite libraries need the OS directory,
            // independent of PATH and any developer tools.
            if let Some(root) = std::env::var_os("SystemRoot") {
                command.env("SystemRoot", root);
            }
        }
        command
    }
    fn run(&self, args: &[&str]) -> Output {
        let child = self
            .command(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait(child, Duration::from_secs(10))
    }
    fn run_with_stdin(&self, args: &[&str], stdin: &[u8]) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        wait(child, Duration::from_secs(10))
    }
    /// A token file readable by its owner only.
    fn token_file(&self, name: &str, contents: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        path
    }
    fn client(&self, server: &DevServer, command: &[&str]) -> Value {
        let mut args = command.to_vec();
        args.extend([
            "--server",
            &server.url,
            "--token=dev-token",
            "--output=json",
        ]);
        let output = self.run(&args);
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
}
impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Wait for `child`, draining its piped output meanwhile: output larger than
/// the pipe buffer, such as `server:info` on Native 3.53.0, would otherwise
/// block the child until the deadline.
fn wait(mut child: Child, duration: Duration) -> Output {
    fn drain(pipe: Option<impl Read + Send + 'static>) -> JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                pipe.read_to_end(&mut bytes).unwrap();
            }
            bytes
        })
    }
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now() + duration;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("dw exceeded test deadline");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Output {
        status,
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
    }
}
struct DevServer {
    child: Child,
    url: String,
    text: Arc<Mutex<String>>,
    reader: Option<JoinHandle<()>>,
}
impl DevServer {
    fn start(project: &Project, extra: &[&str]) -> Self {
        Self::start_with_stdin(project, extra, None)
    }
    fn start_with_stdin(project: &Project, extra: &[&str], stdin: Option<&[u8]>) -> Self {
        let mut args = vec!["server:start-dev", "--port=0"];
        args.extend(extra);
        let mut command = project.command(&args);
        if stdin.is_some() {
            command.stdin(Stdio::piped());
        }
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        if let Some(bytes) = stdin {
            // Dropping the handle closes stdin, ending the token input.
            child.stdin.take().unwrap().write_all(bytes).unwrap();
        }
        let stdout = child.stdout.take().unwrap();
        let (ready, receiver) = mpsc::channel();
        let text = Arc::new(Mutex::new(String::new()));
        let captured = text.clone();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some((_, url)) = line.split_once("listening on ") {
                    let _ = ready.send(url.to_owned());
                }
                captured.lock().unwrap().push_str(&line);
                captured.lock().unwrap().push('\n');
            }
        });
        let url = match receiver.recv_timeout(Duration::from_secs(15)) {
            Ok(url) => url,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                panic!("native startup failed: {error}: {}", text.lock().unwrap());
            }
        };
        Self {
            child,
            url,
            text,
            reader: Some(reader),
        }
    }
    fn stop(&mut self) -> i32 {
        #[cfg(unix)]
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGTERM);
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.kill();
        }
        let deadline = Instant::now() + Duration::from_secs(8);
        let code = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status.code().unwrap_or(1);
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("native shutdown exceeded deadline");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        if let Some(reader) = self.reader.take() {
            reader.join().unwrap();
        }
        code
    }
    fn get(&self, path: &str, token: Option<&str>) -> (u16, Value) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(3))
                .build()
                .unwrap();
            let mut request = client.get(format!("{}{path}", self.url));
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            let response = request.send().await.unwrap();
            let status = response.status().as_u16();
            let body = response.json().await.unwrap();
            (status, body)
        })
    }
}
impl Drop for DevServer {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

#[test]
fn starts_in_an_empty_directory_with_bundled_sqlite_and_real_cli_admission() {
    let project = Project::new();
    let mut server = DevServer::start(&project, &[]);
    assert_eq!(server.get("/api/health", None).0, 200);
    let (status, ready) = server.get("/api/ready", None);
    assert_eq!(status, 200);
    // Built with the pinned release's DW_SERVER_VERSION, the embedded Native
    // identifies as that release rather than a source build (cli#202).
    assert_eq!(ready["development"], false, "{ready}");
    assert_eq!(ready["qualification"], "release", "{ready}");
    assert_eq!(server.get("/api/cluster/info", None).0, 401);
    let cluster = project.client(&server, &["server:info"]);
    // SDKs gate Server features on this version, so it must be the pinned
    // release, never Native's 0.0.0 crate version.
    let release = env!("DW_NATIVE_SERVER_RELEASE");
    assert_ne!(release, "0.0.0");
    assert_eq!(cluster["version"], release, "{cluster}");
    assert_eq!(cluster["development"], false, "{cluster}");
    assert_eq!(cluster["capabilities"]["workflow_version_usage"], true);
    let usage = project.client(
        &server,
        &[
            "workflow:version-usage",
            "dev.example",
            "change-a",
            "--min-version=2",
        ],
    );
    assert_eq!(usage["counts"]["total"], 0, "{usage}");
    assert_eq!(usage["runs"], serde_json::json!([]), "{usage}");
    let started = project.client(
        &server,
        &[
            "workflow:start",
            "--type=dev.example",
            "--workflow-id=dev-first",
            "--input={}",
        ],
    );
    assert!(started.to_string().contains("dev-first"));
    let listed = project.client(&server, &["workflow:list"]);
    assert!(listed.to_string().contains("dev-first"));
    let described = project.client(&server, &["workflow:describe", "dev-first"]);
    assert!(described.to_string().contains("dev-first"));
    assert!(project
        .0
        .join("config/dev-server/database.sqlite")
        .is_file());
    assert!(!project.0.join("artisan").exists());
    let code = server.stop();
    #[cfg(unix)]
    assert_eq!(code, 143);
    // The ready output names the embedded Native release from Cargo.toml,
    // whose tag tests/native_server_pin.rs binds to the pinned source.
    let output = server.text.lock().unwrap().clone();
    assert!(
        output.contains(&format!(
            "\nBuilt-in native runtime: Native Server {release}.\n"
        )),
        "{output}"
    );
}

/// The scripts from `dw scaffold` register as strict Avro JSON workers and
/// send Avro JSON. The development Server accepts both without any settings.
#[test]
fn accepts_avro_json_workers_and_clients() {
    let project = Project::new();
    let server = DevServer::start(&project, &[]);
    for (types, answers, phase) in [
        (
            "--activity-type=greet",
            "--capability=avro_json_activity_arguments_v2",
            "activity",
        ),
        (
            "--workflow-type=greeting",
            "--capability=avro_json_workflow_task_responses_v2",
            "workflow",
        ),
    ] {
        let registered = project.client(
            &server,
            &[
                "worker:register",
                phase,
                types,
                answers,
                "--capability=avro_json_strict_v1",
                "--capability=activity_delivery_release_v1",
            ],
        );
        assert_eq!(
            registered["avro_json_strict"]["phase"], phase,
            "{registered}"
        );
    }
    let cluster = project.client(&server, &["server:info"]);
    for capability in [
        "avro_json_signal_input_v1",
        "avro_json_update_input_v1",
        "avro_json_message_stream_input_v1",
    ] {
        assert!(
            cluster["capabilities"].get(capability).is_some(),
            "{capability}: {cluster}"
        );
    }
    // As on the published Server image (cli#241). scripts/ci/test_scaffold.py
    // compares everything the two offer.
    assert_eq!(
        cluster["worker_protocol"]["server_capabilities"]["workflow_task_turns"]["supported"], true,
        "{cluster}"
    );
}

#[test]
fn restart_preserves_workflow_data_and_releases_the_directory_lock() {
    let project = Project::new();
    let directory = project.0.join("data with spaces");
    let args = ["--data-dir", directory.to_str().unwrap()];
    let mut first = DevServer::start(&project, &args);
    project.client(
        &first,
        &[
            "workflow:start",
            "--type=dev.example",
            "--workflow-id=keep-me",
            "--input=null",
        ],
    );
    let before = project.client(&first, &["workflow:describe", "keep-me"]);
    assert_eq!(before["workflow_id"], "keep-me");
    for name in ["run_id", "workflow_type", "status"] {
        assert!(
            before[name].as_str().is_some_and(|value| !value.is_empty()),
            "missing {name}"
        );
    }
    first.stop();
    let mut second = DevServer::start(&project, &args);
    let after = project.client(&second, &["workflow:describe", "keep-me"]);
    for name in ["workflow_id", "run_id", "workflow_type", "status"] {
        assert_eq!(before[name], after[name], "{name}");
    }
    assert!(after.to_string().contains("keep-me"));
    second.stop();
}

/// A development database written by the published CLI 2.9.0 binary (native
/// schema 14): `dw server:start-dev --data-dir X --port 0`, then
/// `dw workflow:start --type=dev.upgrade --workflow-id=before-upgrade
/// --input='{"kept":true}'` and SIGTERM. Stored zlib-compressed.
const CLI_2_9_0_DATABASE: &[u8] =
    include_bytes!("fixtures/dev-server-cli-2.9.0-schema-14.sqlite.zlib");
/// A native ownership marker at schema 99, newer than any binary knows.
const NEWER_DATABASE: &[u8] = include_bytes!("fixtures/dev-server-schema-99.sqlite.zlib");

/// Create a data directory with this dw, then replace its database contents
/// in place, keeping the private file the Server created.
fn data_directory_with(project: &Project, fixture: &[u8]) -> (PathBuf, Vec<u8>) {
    let directory = project.0.join("data");
    let mut server = DevServer::start(project, &["--data-dir", directory.to_str().unwrap()]);
    server.stop();
    let database = miniz_oxide::inflate::decompress_to_vec_zlib(fixture).unwrap();
    fs::write(directory.join("database.sqlite"), &database).unwrap();
    (directory, database)
}

#[test]
fn development_database_from_cli_2_9_0_is_upgraded_in_place_with_its_data() {
    let project = Project::new();
    let (directory, _) = data_directory_with(&project, CLI_2_9_0_DATABASE);
    let args = ["--data-dir", directory.to_str().unwrap()];
    let mut upgraded = DevServer::start(&project, &args);
    let described = project.client(&upgraded, &["workflow:describe", "before-upgrade"]);
    assert_eq!(described["run_id"], "01M7NVAVQN0FTYF4ND5GSGAADA");
    assert_eq!(described["workflow_type"], "dev.upgrade");
    assert_eq!(described["status"], "pending");
    assert_eq!(described["input"], serde_json::json!([true]));
    let cluster = project.client(&upgraded, &["server:info"]);
    assert_eq!(cluster["capabilities"]["workflow_version_usage"], true);
    project.client(
        &upgraded,
        &[
            "workflow:start",
            "--type=dev.upgrade",
            "--workflow-id=after-upgrade",
            "--input=null",
        ],
    );
    upgraded.stop();
    let text = upgraded.text.lock().unwrap().clone();
    assert_eq!(
        // Native 3.59.0's through 3.75.1's SQLite schema is 29; 3.53.0 through 3.58.0 used 28 (CLI 2.16.x embedded Native
        // 3.35.x, schema 21; CLI 2.10.0 through 2.15.0 embedded Native
        // 3.12.0, schema 15).
        text.matches("Upgraded the development database from schema 14 to 29.")
            .count(),
        1,
        "{text}"
    );
    assert!(
        text.find("Upgraded the development database").unwrap()
            < text.find("listening on").unwrap()
    );

    let mut current = DevServer::start(&project, &args);
    for id in ["before-upgrade", "after-upgrade"] {
        let described = project.client(&current, &["workflow:describe", id]);
        assert_eq!(described["workflow_id"], id);
    }
    current.stop();
    assert!(!current.text.lock().unwrap().contains("Upgraded"));
}

#[test]
fn newer_development_schema_refuses_without_changing_the_database() {
    let project = Project::new();
    let (directory, database) = data_directory_with(&project, NEWER_DATABASE);
    let output = project.run(&[
        "server:start-dev",
        "--port=0",
        "--data-dir",
        directory.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("written by a newer dw"), "{stderr}");
    assert!(
        stderr.contains("native_schema_newer_than_binary"),
        "{stderr}"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("listening on"));
    assert_eq!(
        fs::read(directory.join("database.sqlite")).unwrap(),
        database
    );
}

#[test]
fn same_data_directory_cannot_start_two_runtimes() {
    let project = Project::new();
    let mut first = DevServer::start(&project, &[]);
    let output = project.run(&["server:start-dev", "--port=0"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("already in use"));
    assert_eq!(first.get("/api/ready", None).0, 200);
    first.stop();
}

#[test]
fn busy_port_refuses_before_creating_a_database() {
    let project = Project::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = format!("--port={}", listener.local_addr().unwrap().port());
    let output = project.run(&["server:start-dev", &port]);
    assert_eq!(output.status.code(), Some(1));
    assert!(!project.0.join("config/dev-server/database.sqlite").exists());
}

#[test]
fn invalid_arguments_do_not_create_runtime_data() {
    let project = Project::new();
    for flags in [
        vec!["--port=65536"],
        vec!["--port=-1"],
        vec!["--port=8080.5"],
        vec!["--port"],
        vec!["--db=mysql"],
        vec!["--db=pgsql"],
        vec!["--db"],
        vec!["--host=0.0.0.0"],
        vec!["--host=example.test"],
        vec!["--host"],
        vec!["--token="],
        vec!["--data-dir="],
    ] {
        let mut args = vec!["server:start-dev"];
        args.extend(flags);
        let output = project.run(&args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!project.0.join("config/dev-server").exists());
    }
}

#[test]
fn custom_token_is_enforced_and_is_not_printed() {
    let project = Project::new();
    let mut server = DevServer::start(&project, &["--token=synthetic-custom-token"]);
    assert_eq!(server.get("/api/cluster/info", Some("dev-token")).0, 401);
    assert_eq!(
        server
            .get("/api/cluster/info", Some("synthetic-custom-token"))
            .0,
        200
    );
    server.stop();
    assert!(!server
        .text
        .lock()
        .unwrap()
        .contains("synthetic-custom-token"));
}

/// The running Server's arguments, as other local users see them, carry the
/// token file option but not the token.
#[cfg(target_os = "linux")]
fn assert_token_not_in_arguments(server: &DevServer, option: &str, token: &str) {
    let arguments = fs::read(format!("/proc/{}/cmdline", server.child.id())).unwrap();
    let arguments: Vec<_> = arguments
        .split(|byte| *byte == 0)
        .map(String::from_utf8_lossy)
        .collect();
    assert!(
        arguments.iter().any(|argument| argument == option),
        "{arguments:?}"
    );
    assert!(
        !arguments.iter().any(|argument| argument.contains(token)),
        "{arguments:?}"
    );
}

#[test]
fn token_file_is_enforced_and_is_not_printed() {
    let project = Project::new();
    let path = project.token_file("dev.token", b"synthetic-file-token\n");
    let flag = format!("--token-file={}", path.to_str().unwrap());
    let mut server = DevServer::start(&project, &[&flag]);
    #[cfg(target_os = "linux")]
    assert_token_not_in_arguments(&server, &flag, "synthetic-file-token");
    assert_eq!(server.get("/api/cluster/info", Some("dev-token")).0, 401);
    assert_eq!(
        server
            .get("/api/cluster/info", Some("synthetic-file-token"))
            .0,
        200
    );
    server.stop();
    let text = server.text.lock().unwrap().clone();
    assert!(!text.contains("synthetic-file-token"), "{text}");
    assert!(
        text.contains("custom bearer token read from --token-file"),
        "{text}"
    );
}

#[test]
fn token_file_dash_reads_the_token_from_stdin() {
    let project = Project::new();
    let mut server = DevServer::start_with_stdin(
        &project,
        &["--token-file=-"],
        Some(b"synthetic-stdin-token\r\n"),
    );
    #[cfg(target_os = "linux")]
    assert_token_not_in_arguments(&server, "--token-file=-", "synthetic-stdin-token");
    assert_eq!(server.get("/api/cluster/info", Some("dev-token")).0, 401);
    assert_eq!(
        server
            .get("/api/cluster/info", Some("synthetic-stdin-token"))
            .0,
        200
    );
    server.stop();
    assert!(!server
        .text
        .lock()
        .unwrap()
        .contains("synthetic-stdin-token"));
}

/// Refused token input exits 2 before any runtime data exists, and neither
/// stream repeats the secret.
fn assert_token_refused(project: &Project, output: &Output, expected: &str, secret: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stdout}{stderr}");
    assert!(stderr.contains(expected), "{stderr}");
    assert!(
        !stdout.contains(secret) && !stderr.contains(secret),
        "{stdout}{stderr}"
    );
    assert!(!project.0.join("config/dev-server").exists());
}

#[test]
fn token_and_token_file_together_are_refused() {
    let project = Project::new();
    let path = project.token_file("dev.token", b"synthetic-file-secret\n");
    let output = project.run(&[
        "server:start-dev",
        "--port=0",
        "--token=synthetic-argument-secret",
        "--token-file",
        path.to_str().unwrap(),
    ]);
    assert_token_refused(
        &project,
        &output,
        "Use either --token or --token-file, not both.",
        "synthetic-argument-secret",
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("synthetic-file-secret"));
}

#[test]
fn missing_empty_and_malformed_token_input_is_refused() {
    let project = Project::new();
    let missing = project.0.join("missing.token");
    let directory = project.0.join("token-directory");
    fs::create_dir(&directory).unwrap();
    let empty = project.token_file("empty.token", b"");
    let blank = project.token_file("blank.token", b" \n");
    let lines = project.token_file("lines.token", b"synthetic-secret-a\nsynthetic-secret-b\n");
    let padded = project.token_file("padded.token", b" synthetic-secret-a\n");
    let large = project.token_file("large.token", &[b'x'; 4097]);
    let invalid = project.token_file("invalid.token", b"synthetic-secret-a\xff");
    let bom = project.token_file("bom.token", b"\xef\xbb\xbfsynthetic-secret-a\r\n");
    let cases: [(&std::path::Path, &str); 8] = [
        (&missing, "--token-file must be a readable file"),
        (&directory, "--token-file must be a readable file"),
        (&empty, "--token-file must not be empty."),
        (&blank, "--token-file must not be empty."),
        (&lines, "alone on one line"),
        (&padded, "alone on one line"),
        (&large, "at most 4096 bytes"),
        (&bom, "byte order mark"),
    ];
    for (path, expected) in cases {
        let flag = format!("--token-file={}", path.to_str().unwrap());
        let output = project.run(&["server:start-dev", "--port=0", &flag]);
        assert_token_refused(&project, &output, expected, "synthetic-secret");
    }
    let flag = format!("--token-file={}", invalid.to_str().unwrap());
    let output = project.run(&["server:start-dev", "--port=0", &flag]);
    assert_token_refused(&project, &output, "UTF-8", "synthetic-secret");
    let output = project.run(&["server:start-dev", "--port=0", "--token-file="]);
    assert_token_refused(
        &project,
        &output,
        "--token-file must not be empty.",
        "synthetic-secret",
    );
    let mut oversized = b"synthetic-secret-".to_vec();
    oversized.resize(4097, b'x');
    let stdin_cases: [(&[u8], &str); 4] = [
        (b"", "--token-file must not be empty."),
        (b"\n", "--token-file must not be empty."),
        (
            b"synthetic-secret-a\nsynthetic-secret-b",
            "alone on one line",
        ),
        (&oversized, "at most 4096 bytes"),
    ];
    for (stdin, expected) in stdin_cases {
        let output =
            project.run_with_stdin(&["server:start-dev", "--port=0", "--token-file=-"], stdin);
        assert_token_refused(&project, &output, expected, "synthetic-secret");
    }
}

#[cfg(unix)]
#[test]
fn shared_or_unreadable_token_file_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let project = Project::new();
    for mode in [0o640, 0o604, 0o660] {
        let path = project.token_file("shared.token", b"synthetic-shared-secret\n");
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        let flag = format!("--token-file={}", path.to_str().unwrap());
        let output = project.run(&["server:start-dev", "--port=0", &flag]);
        assert_token_refused(
            &project,
            &output,
            "--token-file must be private to its owner",
            "synthetic-shared-secret",
        );
    }
    let path = project.token_file("unreadable.token", b"synthetic-unreadable-secret\n");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    // A privileged test user can still open the file; nothing to observe.
    if fs::File::open(&path).is_err() {
        let flag = format!("--token-file={}", path.to_str().unwrap());
        let output = project.run(&["server:start-dev", "--port=0", &flag]);
        assert_token_refused(
            &project,
            &output,
            "--token-file must be a readable file",
            "synthetic-unreadable-secret",
        );
    }
    let fifo = project.0.join("token.fifo");
    let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let flag = format!("--token-file={}", fifo.to_str().unwrap());
    let output = project.run(&["server:start-dev", "--port=0", &flag]);
    assert_token_refused(
        &project,
        &output,
        "--token-file must be a readable file",
        "synthetic",
    );
}

#[cfg(unix)]
#[test]
fn token_file_symlink_is_judged_by_its_target() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let project = Project::new();
    let private = project.token_file("private.token", b"synthetic-linked-token\n");
    let link = project.0.join("private.link");
    symlink(&private, &link).unwrap();
    let flag = format!("--token-file={}", link.to_str().unwrap());
    let mut server = DevServer::start(&project, &[&flag]);
    assert_eq!(
        server
            .get("/api/cluster/info", Some("synthetic-linked-token"))
            .0,
        200
    );
    server.stop();
    assert!(!server
        .text
        .lock()
        .unwrap()
        .contains("synthetic-linked-token"));
    fs::remove_dir_all(project.0.join("config/dev-server")).unwrap();

    let shared = project.token_file("shared.token", b"synthetic-linked-secret\n");
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o644)).unwrap();
    let link = project.0.join("shared.link");
    symlink(&shared, &link).unwrap();
    let flag = format!("--token-file={}", link.to_str().unwrap());
    let output = project.run(&["server:start-dev", "--port=0", &flag]);
    assert_token_refused(
        &project,
        &output,
        "--token-file must be private to its owner",
        "synthetic-linked-secret",
    );

    // project.run's deadline fails the test if opening the FIFO blocks.
    let fifo = project.0.join("linked.fifo");
    let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let link = project.0.join("fifo.link");
    symlink(&fifo, &link).unwrap();
    let flag = format!("--token-file={}", link.to_str().unwrap());
    let output = project.run(&["server:start-dev", "--port=0", &flag]);
    assert_token_refused(
        &project,
        &output,
        "--token-file must be a readable file",
        "synthetic",
    );
}

/// A pseudo-terminal: the terminal end, and the controller that must stay
/// open while the terminal is in use.
#[cfg(target_os = "linux")]
fn pseudo_terminal() -> (fs::File, std::os::fd::OwnedFd) {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::OpenOptionsExt;
    // SAFETY: each call gets a valid descriptor and a buffer of its stated size.
    let (controller, name) = unsafe {
        let raw = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(raw >= 0);
        let controller = OwnedFd::from_raw_fd(raw);
        assert_eq!(libc::grantpt(controller.as_raw_fd()), 0);
        assert_eq!(libc::unlockpt(controller.as_raw_fd()), 0);
        let mut name = [0 as libc::c_char; 128];
        assert_eq!(
            libc::ptsname_r(controller.as_raw_fd(), name.as_mut_ptr(), name.len()),
            0
        );
        let name = std::ffi::CStr::from_ptr(name.as_ptr())
            .to_str()
            .unwrap()
            .to_owned();
        (controller, name)
    };
    let terminal = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(name)
        .unwrap();
    (terminal, controller)
}

#[cfg(target_os = "linux")]
#[test]
fn token_file_dash_refuses_a_terminal_without_waiting() {
    let project = Project::new();
    let (terminal, _controller) = pseudo_terminal();
    let child = project
        .command(&["server:start-dev", "--port=0", "--token-file=-"])
        .stdin(Stdio::from(terminal))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // wait's deadline fails the test if dw waits for terminal input.
    let output = wait(child, Duration::from_secs(10));
    assert_token_refused(
        &project,
        &output,
        "--token-file=- reads piped input, not a terminal.",
        "synthetic",
    );
}

#[cfg(unix)]
fn private_directory(path: &std::path::Path) {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(path)
        .unwrap();
}

#[cfg(unix)]
#[test]
fn shared_or_linked_data_directory_refuses_without_changing_its_target() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    for linked in [false, true] {
        let project = Project::new();
        let target = project.0.join("target");
        private_directory(&target);
        let selected = if linked {
            let selected = project.0.join("linked");
            symlink(&target, &selected).unwrap();
            selected
        } else {
            fs::set_permissions(&target, fs::Permissions::from_mode(0o777)).unwrap();
            target.clone()
        };
        let output = project.run(&[
            "server:start-dev",
            "--port=0",
            "--data-dir",
            selected.to_str().unwrap(),
        ]);
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
        assert!(!String::from_utf8_lossy(&output.stdout).contains("listening on"));
    }
}

#[cfg(unix)]
#[test]
fn linked_shared_and_special_state_refuses_before_sqlite_can_write() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{symlink, PermissionsExt};
    for name in [
        "server.lock",
        "database.sqlite",
        "database.sqlite-wal",
        "database.sqlite-shm",
    ] {
        for kind in ["symlink", "hardlink", "directory", "fifo", "shared"] {
            let project = Project::new();
            let data = project.0.join("data");
            private_directory(&data);
            let target = project.0.join("outside.sqlite");
            fs::write(&target, b"").unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
            let entry = data.join(name);
            match kind {
                "symlink" => symlink(&target, &entry).unwrap(),
                "hardlink" => fs::hard_link(&target, &entry).unwrap(),
                "directory" => private_directory(&entry),
                "fifo" => {
                    let path = std::ffi::CString::new(entry.as_os_str().as_bytes()).unwrap();
                    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
                }
                "shared" => {
                    fs::write(&entry, b"").unwrap();
                    fs::set_permissions(&entry, fs::Permissions::from_mode(0o666)).unwrap();
                }
                _ => unreachable!(),
            }
            let output = project.run(&[
                "server:start-dev",
                "--port=0",
                "--data-dir",
                data.to_str().unwrap(),
            ]);
            assert_eq!(
                output.status.code(),
                Some(1),
                "{name}/{kind}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                fs::read(&target).unwrap().is_empty(),
                "outside DB changed for {name}/{kind}"
            );
            assert!(!String::from_utf8_lossy(&output.stdout).contains("listening on"));
        }
    }
}

#[cfg(unix)]
#[test]
fn relative_payload_state_cannot_hide_a_link() {
    use std::os::unix::fs::symlink;
    let project = Project::new();
    let data = project.0.join("data");
    private_directory(&data.join("storage/app"));
    let outside = project.0.join("outside");
    private_directory(&outside);
    symlink(&outside, data.join("storage/app/external-payloads")).unwrap();
    let output = project.run(&[
        "server:start-dev",
        "--port=0",
        "--data-dir",
        data.to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(!data.join("database.sqlite").exists());
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn sigint_closes_http_and_allows_immediate_restart() {
    let project = Project::new();
    let mut server = DevServer::start(&project, &[]);
    unsafe {
        libc::kill(server.child.id() as i32, libc::SIGINT);
    }
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(status) = server.child.try_wait().unwrap() {
            assert_eq!(status.code(), Some(130));
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut restarted = DevServer::start(&project, &[]);
    assert_eq!(restarted.get("/api/ready", None).0, 200);
    restarted.stop();
}

#[test]
fn actual_sdk_worker_completes_a_workflow_after_a_durable_timer() {
    use durable_workflow::{Client, Worker, WorkflowResultOptions};
    let project = Project::new();
    let mut server = DevServer::start(&project, &[]);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let client = Client::builder(server.url.clone())
            .token(Some("dev-token".into()))
            .build()
            .unwrap();
        let mut worker = Worker::new(client.clone(), "cli-dev-test")
            .worker_id("cli-dev-worker")
            .poll_timeout(Duration::ZERO);
        worker.register_typed_workflow("cli.dev.timer", |ctx, value: i64| async move {
            ctx.sleep(Duration::from_secs(1)).await?;
            Ok(value + 1)
        });
        worker.register().await.unwrap();
        let handle = client
            .start_workflow("cli.dev.timer", "cli-dev-test", "sdk-timer", 41)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                worker.run_once().await.unwrap();
                if handle.describe().await.unwrap().is_terminal() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("embedded runtime did not fire its timer and complete the workflow");
        let result: i64 = handle
            .result_typed(WorkflowResultOptions {
                poll_interval: Duration::from_millis(20),
                timeout: Duration::from_secs(2),
            })
            .await
            .unwrap();
        assert_eq!(result, 42);
        worker.run_until(async {}).await.unwrap();
    });
    let description = project.client(&server, &["workflow:describe", "sdk-timer"]);
    assert_eq!(description["status"], "completed");
    let history = project.client(
        &server,
        &[
            "workflow:history",
            "sdk-timer",
            description["run_id"].as_str().unwrap(),
        ],
    );
    assert!(history.to_string().contains("TimerFired"));
    server.stop();
}

/// Native 3.50.0 and later refuse a lease request without the lease owner's
/// current registration token. A worker driven only by dw commands leases
/// and finishes a workflow task, an activity task and a query task once it
/// passes the token that worker:register returned.
#[test]
fn cli_worker_commands_finish_tasks_with_the_registration_token() {
    const TOKEN_ENV: &str = "DURABLE_WORKFLOW_WORKER_REGISTRATION_TOKEN";
    let project = Project::new();
    let mut server = DevServer::start(&project, &[]);
    let connection = |args: &[&str]| {
        let mut args = args.to_vec();
        args.extend([
            "--server",
            server.url.as_str(),
            "--token=dev-token",
            "--output=json",
        ]);
        args.into_iter().map(str::to_owned).collect::<Vec<_>>()
    };
    let run = |args: &[&str], token: Option<&str>| -> Output {
        let args = connection(args);
        let mut command = project.command(&args.iter().map(String::as_str).collect::<Vec<_>>());
        if let Some(token) = token {
            command.env(TOKEN_ENV, token);
        }
        let child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait(child, Duration::from_secs(40))
    };
    let ok = |args: &[&str], token: Option<&str>| -> Value {
        let output = run(args, token);
        assert!(
            output.status.success(),
            "{args:?}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let refused = |args: &[&str]| {
        let output = run(args, None);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        let error: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            error["reason"], "lease_credential_mismatch",
            "{args:?}: {error}"
        );
        assert_eq!(
            error["recommendations"][0]["id"],
            "worker.registration_token"
        );
    };

    let registered = ok(
        &[
            "worker:register",
            "cli-worker",
            "--task-queue=cli-tasks",
            "--workflow-type=cli.flow",
            "--activity-type=cli.act",
            "--capability=query_tasks",
        ],
        None,
    );
    assert_eq!(
        registered["server_capabilities"]["lease_registration_token"]["required_for_every_worker"],
        true,
        "{registered}"
    );
    let registration_token = registered["registration_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let token = Some(registration_token.as_str());
    ok(
        &[
            "workflow:start",
            "--type=cli.flow",
            "--workflow-id=cli-tasks",
            "--task-queue=cli-tasks",
            "--input=\"hi\"",
        ],
        None,
    );

    // Workflow task: schedule one activity with the workflow's own Avro input.
    let polled = ok(
        &["workflow-task:poll", "cli-worker", "--task-queue=cli-tasks"],
        token,
    );
    let task = &polled["task"];
    let task_id = task["task_id"].as_str().unwrap();
    let arguments = task["arguments"].to_string();
    let schedule = format!(
        "--command={{\"type\":\"schedule_activity\",\"activity_type\":\"cli.act\",\"arguments\":{arguments},\"queue\":\"cli-tasks\"}}"
    );
    let complete = [
        "workflow-task:complete",
        task_id,
        "1",
        "--lease-owner=cli-worker",
        schedule.as_str(),
    ];
    refused(&complete);
    let history = [
        "workflow-task:history",
        task_id,
        "page-1",
        "--attempt=1",
        "--lease-owner=cli-worker",
    ];
    refused(&history);
    let page = ok(&history, token);
    assert_eq!(page["task_id"], task_id, "{page}");
    let option = format!("--registration-token={registration_token}");
    let mut with_option = complete.to_vec();
    with_option.push(&option);
    let completed = ok(&with_option, None);
    assert_eq!(completed["outcome"], "completed", "{completed}");

    // Activity task.
    let polled = ok(
        &["activity-task:poll", "cli-worker", "--task-queue=cli-tasks"],
        token,
    );
    let attempt = &polled["task"];
    assert_eq!(attempt["activity_type"], "cli.act", "{polled}");
    let input = format!("--input={arguments}");
    let complete = [
        "activity:complete",
        attempt["task_id"].as_str().unwrap(),
        attempt["activity_attempt_id"].as_str().unwrap(),
        "--lease-owner=cli-worker",
        input.as_str(),
    ];
    refused(&complete);
    let completed = ok(&complete, token);
    assert_eq!(completed["recorded"], true, "{completed}");

    // The next workflow task sees the result and waits for a signal.
    let polled = ok(
        &["workflow-task:poll", "cli-worker", "--task-queue=cli-tasks"],
        token,
    );
    let task = &polled["task"];
    assert!(
        task["history_events"]
            .to_string()
            .contains("ActivityCompleted"),
        "{polled}"
    );
    let signal_wait = [
        "workflow-task:complete",
        task["task_id"].as_str().unwrap(),
        "1",
        "--lease-owner=cli-worker",
        "--command={\"type\":\"open_signal_wait\",\"signal_name\":\"go\"}",
    ];
    assert_eq!(ok(&signal_wait, token)["outcome"], "completed");

    // Query task: workflow:query waits while the worker answers it.
    let query_args = connection(&["workflow:query", "cli-tasks", "status"]);
    let query = project
        .command(&query_args.iter().map(String::as_str).collect::<Vec<_>>())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let leased = loop {
        let polled = ok(
            &["query-task:poll", "cli-worker", "--task-queue=cli-tasks"],
            token,
        );
        if polled["task"].is_object() {
            break polled["task"].clone();
        }
        assert!(Instant::now() < deadline, "no query task: {polled}");
        std::thread::sleep(Duration::from_millis(100));
    };
    let attempt = leased["query_task_attempt"].to_string();
    let complete = [
        "query-task:complete",
        leased["query_task_id"].as_str().unwrap(),
        attempt.as_str(),
        "--lease-owner=cli-worker",
        "--result=\"waiting for go\"",
    ];
    refused(&complete);
    assert_eq!(ok(&complete, token)["outcome"], "completed");
    let answered = wait(query, Duration::from_secs(40));
    assert!(answered.status.success(), "{answered:?}");
    let answered: Value = serde_json::from_slice(&answered.stdout).unwrap();
    assert_eq!(answered["result"], "waiting for go", "{answered}");

    // Signal, then complete the workflow with an Avro result.
    ok(&["workflow:signal", "cli-tasks", "go"], None);
    let polled = ok(
        &["workflow-task:poll", "cli-worker", "--task-queue=cli-tasks"],
        token,
    );
    let result = format!("--command={{\"type\":\"complete_workflow\",\"result\":{arguments}}}");
    let finish = [
        "workflow-task:complete",
        polled["task"]["task_id"].as_str().unwrap(),
        "1",
        "--lease-owner=cli-worker",
        result.as_str(),
    ];
    assert_eq!(ok(&finish, token)["run_status"], "completed");
    let description = ok(&["workflow:describe", "cli-tasks"], None);
    assert_eq!(description["status"], "completed", "{description}");
    server.stop();
}

/// One `dw` example from a bash block of docs/cli-reference.md.
#[derive(Clone, Debug)]
struct Example {
    args: Vec<String>,
    /// `export NAME=$(dw ... | jq -r .FIELD)`: the variable and the field.
    export: Option<(String, String)>,
    /// A trailing `&`.
    background: bool,
}

/// Shell words, for the quoting the reference's examples use.
fn shell_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut characters = line.chars();
    while let Some(character) = characters.next() {
        match character {
            ' ' | '\t' => {
                if let Some(word) = word.take() {
                    words.push(word);
                }
            }
            '\'' => {
                let word = word.get_or_insert_with(String::new);
                for character in characters.by_ref() {
                    if character == '\'' {
                        break;
                    }
                    word.push(character);
                }
            }
            '"' => {
                let word = word.get_or_insert_with(String::new);
                while let Some(character) = characters.next() {
                    match character {
                        '"' => break,
                        '\\' => word.extend(characters.next()),
                        '$' | '`' => panic!("unexpected expansion in {line}"),
                        other => word.push(other),
                    }
                }
            }
            '$' | '`' | '|' | ';' | '<' | '>' => panic!("unexpected shell syntax in {line}"),
            other => word.get_or_insert_with(String::new).push(other),
        }
    }
    words.extend(word);
    words
}

/// The `dw` examples of the first bash block under `heading`.
fn reference_examples(heading: &str) -> Vec<Example> {
    let reference = include_str!("../docs/cli-reference.md");
    let section = reference
        .split_once(&format!("\n{heading}\n"))
        .unwrap_or_else(|| panic!("{heading} is not in the CLI reference"))
        .1;
    let block = section
        .split_once("```bash\n")
        .unwrap()
        .1
        .split_once("\n```")
        .unwrap()
        .0;
    let mut lines = Vec::new();
    let mut pending = String::new();
    for line in block.lines() {
        if let Some(start) = line.strip_suffix('\\') {
            pending.push_str(start);
            continue;
        }
        pending.push_str(line);
        lines.push(std::mem::take(&mut pending));
    }
    let mut examples = Vec::new();
    for line in lines {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(export) = line.strip_prefix("export ") {
            let (name, command) = export.split_once("=$(").unwrap();
            let (command, jq) = command
                .strip_suffix(')')
                .unwrap()
                .split_once(" | ")
                .unwrap();
            let field = jq.strip_prefix("jq -r .").unwrap();
            examples.push(Example {
                args: shell_words(command.strip_prefix("dw ").unwrap()),
                export: Some((name.to_owned(), field.to_owned())),
                background: false,
            });
            continue;
        }
        let (line, background) = match line.strip_suffix(" &") {
            Some(line) => (line, true),
            None => (line, false),
        };
        examples.push(Example {
            args: shell_words(line.strip_prefix("dw ").expect("a dw command")),
            export: None,
            background,
        });
    }
    examples
}

/// Every worker-protocol and activity example in docs/cli-reference.md runs
/// verbatim, with only the placeholders replaced by what the polls return,
/// against the embedded Server, as one session. JSON results, arguments,
/// details and query results are sent as Avro payloads, and a background
/// `worker:heartbeat --interval=10` keeps the worker fresh across a pause
/// longer than the Server's 30 second stale window, while a worker without
/// heartbeats goes stale.
#[test]
fn cli_reference_worker_examples_run_verbatim_against_the_embedded_server() {
    let project = Project::new();
    let mut server = DevServer::start(&project, &[]);
    let mut examples = reference_examples("### Worker Protocol Diagnostics");
    examples.extend(reference_examples("### Activities"));
    assert!(examples.len() >= 18, "{examples:?}");
    let used = std::cell::RefCell::new(vec![false; examples.len()]);
    let token = std::cell::RefCell::new(None::<String>);

    let command = |args: &[String]| {
        let mut command = project.command(&args.iter().map(String::as_str).collect::<Vec<_>>());
        if let Some(token) = token.borrow().as_deref() {
            command.env("DURABLE_WORKFLOW_WORKER_REGISTRATION_TOKEN", token);
        }
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        command
    };
    let succeed = |args: &[String]| -> String {
        let output = wait(command(args).spawn().unwrap(), Duration::from_secs(40));
        assert!(
            output.status.success(),
            "{args:?}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let dw = |args: &[&str]| -> Value {
        let mut args = args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        args.push("--json".into());
        serde_json::from_str(&succeed(&args)).unwrap()
    };
    // The example for `name` whose text contains `marker`, or with no
    // options but --lease-owner for "bare", with placeholders replaced; it
    // counts as run.
    let example = |name: &str, marker: &str, values: &[(&str, &str)]| -> Example {
        let index = examples
            .iter()
            .position(|example| {
                example.args[0] == name
                    && if marker == "bare" {
                        example.args.len() == 4 && example.args[3].starts_with("--lease-owner=")
                    } else {
                        example.args.join(" ").contains(marker)
                    }
            })
            .unwrap_or_else(|| panic!("no {name} example with {marker}"));
        used.borrow_mut()[index] = true;
        let mut example = examples[index].clone();
        for arg in &mut example.args {
            for word in [
                "QUERY_TASK_ID",
                "TASK_ID",
                "ATTEMPT_ID",
                "PAGE_TOKEN",
                "ATTEMPT",
            ] {
                if let Some((_, value)) = values.iter().find(|(name, _)| *name == word) {
                    *arg = arg.replace(word, value);
                }
            }
            assert!(
                !arg.contains("TASK_ID") && !arg.contains("ATTEMPT"),
                "{arg}"
            );
        }
        example
    };
    let run = |name: &str, marker: &str, values: &[(&str, &str)]| -> String {
        succeed(&example(name, marker, values).args)
    };
    let run_json = |name: &str, marker: &str, values: &[(&str, &str)]| -> Value {
        serde_json::from_str(&run(name, marker, values)).unwrap()
    };
    // A long-poll example, repeated until it leases a task.
    let lease = |name: &str| -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let polled = run_json(name, "", &[]);
            if polled["task"].is_object() {
                return polled["task"].clone();
            }
            assert!(Instant::now() < deadline, "{name}: no task: {polled}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let workflow_task = |task: &Value| -> (String, String) {
        (
            task["task_id"].as_str().unwrap().to_owned(),
            task["workflow_task_attempt"].to_string(),
        )
    };
    let schedule = |task: &Value| {
        let (task_id, attempt) = workflow_task(task);
        let completed = serde_json::from_str::<Value>(&run(
            "workflow-task:complete",
            "schedule_activity",
            &[("TASK_ID", &task_id), ("ATTEMPT", &attempt)],
        ));
        // Human output: the example has no --json.
        assert!(completed.is_err());
        lease("activity-task:poll")
    };
    let attempt_values = |attempt: &Value| {
        (
            attempt["task_id"].as_str().unwrap().to_owned(),
            attempt["activity_attempt_id"].as_str().unwrap().to_owned(),
        )
    };
    let history = |task: &Value| task["history_events"].to_string();

    succeed(&[
        "env:set".into(),
        "local".into(),
        format!("--server={}", server.url),
        "--token=dev-token".into(),
        "--make-default".into(),
    ]);
    fs::write(project.0.join("result.json"), "{\"receipt\":\"r-1\"}").unwrap();

    // Register, then register again and keep the new token, as `export` does.
    assert!(run("worker:register", "--task-queue", &[]).contains("Registration Token: "));
    let export = example("worker:register", "--json", &[]);
    let (variable, field) = export.export.clone().unwrap();
    assert_eq!(variable, "DURABLE_WORKFLOW_WORKER_REGISTRATION_TOKEN");
    let registered: Value = serde_json::from_str(&succeed(&export.args)).unwrap();
    *token.borrow_mut() = Some(registered[field.as_str()].as_str().unwrap().to_owned());
    // A second worker on the queue that never sends a heartbeat.
    dw(&[
        "worker:register",
        "idle-worker",
        "--task-queue=orders",
        "--workflow-type=orders.Checkout",
    ]);

    let once = run("worker:heartbeat", "cli-worker", &[]);
    assert!(once.contains("Stale After: 30s"), "{once}");
    let background = example("worker:heartbeat", "--interval", &[]);
    assert!(background.background);
    let mut heartbeat = command(&background.args).spawn().unwrap();

    dw(&[
        "workflow:start",
        "--type=orders.Checkout",
        "--workflow-id=cli-reference",
        "--task-queue=orders",
        "--input=[\"order-42\"]",
    ]);
    // Past the stale window, only the worker that sends heartbeats is offered
    // the workflow task.
    std::thread::sleep(Duration::from_secs(35));
    let idle = dw(&["workflow-task:poll", "idle-worker", "--task-queue=orders"]);
    assert_eq!(idle["poll_status"], "stale_worker_registration", "{idle}");
    let task = lease("workflow-task:poll");
    let (task_id, attempt) = workflow_task(&task);
    let page_token = task["next_history_page_token"]
        .as_str()
        .unwrap_or("page-1")
        .to_owned();
    let page = run_json(
        "workflow-task:history",
        "",
        &[
            ("TASK_ID", &task_id),
            ("PAGE_TOKEN", &page_token),
            ("ATTEMPT", &attempt),
        ],
    );
    assert_eq!(page["task_id"], task_id.as_str(), "{page}");
    run(
        "workflow-task:fail",
        "",
        &[("TASK_ID", &task_id), ("ATTEMPT", &attempt)],
    );

    // The retried task schedules an activity with JSON arguments, which the
    // activity receives as the Avro list ["order-42"].
    let attempt = schedule(&lease("workflow-task:poll"));
    assert_eq!(
        attempt["arguments"]["blob"], "wwHioz3/VYAiNwwCChBvcmRlci00MgA=",
        "{attempt}"
    );
    let (task_id, attempt_id) = attempt_values(&attempt);
    run(
        "activity:complete",
        "--input=",
        &[("TASK_ID", &task_id), ("ATTEMPT_ID", &attempt_id)],
    );
    let task = lease("workflow-task:poll");
    assert!(history(&task).contains("ActivityCompleted"), "{task}");
    let (task_id, attempt_id) = attempt_values(&schedule(&task));
    run(
        "activity:complete",
        "--input-file=result.json",
        &[("TASK_ID", &task_id), ("ATTEMPT_ID", &attempt_id)],
    );
    // A failure with details, and a non-retryable one. Without a retry
    // policy an activity has one attempt, so each fails the activity.
    let task = lease("workflow-task:poll");
    assert!(history(&task).contains("ActivityCompleted"), "{task}");
    let (task_id, attempt_id) = attempt_values(&schedule(&task));
    run(
        "activity:fail",
        "--details",
        &[("TASK_ID", &task_id), ("ATTEMPT_ID", &attempt_id)],
    );
    let task = lease("workflow-task:poll");
    assert!(history(&task).contains("ActivityFailed"), "{task}");
    let (task_id, attempt_id) = attempt_values(&schedule(&task));
    run(
        "activity:fail",
        "--non-retryable",
        &[("TASK_ID", &task_id), ("ATTEMPT_ID", &attempt_id)],
    );
    let task = lease("workflow-task:poll");
    assert!(history(&task).contains("ActivityFailed"), "{task}");

    // Wait for a signal, and answer one query and refuse another meanwhile.
    let (task_id, attempt) = workflow_task(&task);
    dw(&[
        "workflow-task:complete",
        &task_id,
        &attempt,
        "--lease-owner=cli-worker",
        "--command={\"type\":\"open_signal_wait\",\"signal_name\":\"approve\"}",
    ]);
    let query = |answer: &dyn Fn(&str, &str)| -> Output {
        let query = command(&[
            "workflow:query".into(),
            "cli-reference".into(),
            "status".into(),
            "--json".into(),
        ])
        .spawn()
        .unwrap();
        let task = lease("query-task:poll");
        answer(
            task["query_task_id"].as_str().unwrap(),
            &task["query_task_attempt"].to_string(),
        );
        wait(query, Duration::from_secs(40))
    };
    let answered = query(&|task_id, attempt| {
        run(
            "query-task:complete",
            "",
            &[("QUERY_TASK_ID", task_id), ("ATTEMPT", attempt)],
        );
    });
    assert!(answered.status.success(), "{answered:?}");
    let answered: Value = serde_json::from_slice(&answered.stdout).unwrap();
    assert_eq!(answered["result"], json!({"ready": true}), "{answered}");
    let refused = query(&|task_id, attempt| {
        run(
            "query-task:fail",
            "",
            &[("QUERY_TASK_ID", task_id), ("ATTEMPT", attempt)],
        );
    });
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stdout).contains("unknown query"),
        "{refused:?}"
    );

    // Signal with JSON input, which the Server encodes, then complete the
    // workflow with a JSON result.
    dw(&[
        "workflow:signal",
        "cli-reference",
        "approve",
        "--input={\"approved\":true}",
    ]);
    let (task_id, attempt) = workflow_task(&lease("workflow-task:poll"));
    run(
        "workflow-task:complete",
        "--complete-result",
        &[("TASK_ID", &task_id), ("ATTEMPT", &attempt)],
    );
    let description = dw(&["workflow:describe", "cli-reference"]);
    assert_eq!(description["status"], "completed", "{description}");
    assert_eq!(description["output"], json!({"total": 42}), "{description}");

    // A workflow task completed without a result returns null.
    dw(&[
        "workflow:start",
        "--type=orders.Checkout",
        "--workflow-id=cli-reference-null",
        "--task-queue=orders",
    ]);
    let (task_id, attempt) = workflow_task(&lease("workflow-task:poll"));
    run(
        "workflow-task:complete",
        "bare",
        &[("TASK_ID", &task_id), ("ATTEMPT", &attempt)],
    );
    let description = dw(&["workflow:describe", "cli-reference-null"]);
    assert_eq!(description["status"], "completed", "{description}");
    assert_eq!(description["output"], Value::Null, "{description}");

    // The background heartbeat kept running without a refusal.
    assert!(
        heartbeat.try_wait().unwrap().is_none(),
        "the heartbeat stopped"
    );
    let _ = heartbeat.kill();
    let stopped = heartbeat.wait_with_output().unwrap();
    assert!(String::from_utf8_lossy(&stopped.stdout).contains("Sending a heartbeat every 10s"));
    let unused = examples
        .iter()
        .zip(used.borrow().iter())
        .filter(|(_, used)| !**used)
        .map(|(example, _)| example.args.join(" "))
        .collect::<Vec<_>>();
    assert!(unused.is_empty(), "examples not run: {unused:?}");
    server.stop();
}
