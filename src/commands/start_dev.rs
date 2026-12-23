//! Self-contained native Server for local development.

use super::start_dev_data::Data;
use crate::cli::Input;
use crate::error::CliError;
use crate::{config, formatter};
use durable_workflow_server::runtime::{router, schema_upgrade, Runtime, RuntimeError};
use std::io::{IsTerminal, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

const DEVELOPMENT_TOKEN: &str = "dev-token";

/// The Native Server release this runtime is built from
/// (`[package.metadata.native-server]` in Cargo.toml).
const NATIVE_SERVER_RELEASE: &str = env!("DW_NATIVE_SERVER_RELEASE");
// Relative to the held data directory, which `Data::enter` made current.
const DATABASE: &str = "database.sqlite";
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// A bearer token file is one short line; refuse anything much larger.
const TOKEN_FILE_LIMIT: u64 = 4096;

/// Where the bearer token came from. Only the development token is ever
/// printed; a custom token is named by its source alone.
enum Token {
    Development,
    Argument(String),
    File(String),
}

impl Token {
    fn value(&self) -> &str {
        match self {
            Self::Development => DEVELOPMENT_TOKEN,
            Self::Argument(value) | Self::File(value) => value,
        }
    }
}

struct Settings {
    address: SocketAddr,
    directory: PathBuf,
    token: Token,
}

impl Settings {
    fn parse(input: &Input) -> Result<Self, CliError> {
        let port = input
            .opt_str("port")
            .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|value| value.parse::<u16>().ok())
            .ok_or_else(|| {
                CliError::Invalid(
                    "--port must be an integer between 0 and 65535 (0 selects an available port)."
                        .into(),
                )
            })?;
        if input.opt_str("db") != Some("sqlite") {
            return Err(CliError::Invalid("The built-in development Server uses bundled SQLite. Use --db=sqlite; no database service is needed.".into()));
        }
        let address = match input.opt_str("host") {
            Some("localhost") => IpAddr::V4(Ipv4Addr::LOCALHOST),
            Some(value) => value.parse::<IpAddr>().map_err(|_| {
                CliError::Invalid("--host must be a loopback IP address or localhost.".into())
            })?,
            None => {
                return Err(CliError::Invalid(
                    "--host requires a loopback IP address or localhost.".into(),
                ))
            }
        };
        if !address.is_loopback() {
            return Err(CliError::Invalid(
                "The development Server binds to loopback only. Use 127.0.0.1, ::1 or localhost."
                    .into(),
            ));
        }
        let token = match (
            input.opt("token").flatten(),
            input.opt("token-file").flatten(),
        ) {
            (Some(_), Some(_)) => {
                return Err(CliError::Invalid(
                    "Use either --token or --token-file, not both.".into(),
                ))
            }
            (Some(value), None) if !value.trim().is_empty() => Token::Argument(value.to_owned()),
            (Some(_), None) => return Err(CliError::Invalid("--token must not be empty.".into())),
            (None, Some(path)) => Token::File(read_token_file(path)?),
            (None, None) => Token::Development,
        };
        let directory = match input.opt("data-dir").flatten() {
            Some("") => return Err(CliError::Invalid("--data-dir must not be empty.".into())),
            Some(path) => PathBuf::from(path),
            None => config::default_path()?.with_file_name("dev-server"),
        };
        Ok(Self {
            address: SocketAddr::new(address, port),
            directory,
            token,
        })
    }
}

/// Read `--token-file`: a private regular file owned by the user running dw,
/// or piped stdin for `-`. One trailing line ending is removed; the rest must
/// be a single non-blank line. Errors name the path but never the contents.
fn read_token_file(path: &str) -> Result<String, CliError> {
    let invalid = CliError::Invalid;
    if path.is_empty() {
        return Err(invalid("--token-file must not be empty.".into()));
    }
    let shown = formatter::display_text(path);
    let mut contents = Vec::new();
    if path == "-" {
        // A terminal would wait silently for end of input and echo the token.
        if std::io::stdin().is_terminal() {
            return Err(invalid(
                "--token-file=- reads piped input, not a terminal. Pipe the token or use a private file."
                    .into(),
            ));
        }
        std::io::stdin()
            .take(TOKEN_FILE_LIMIT + 1)
            .read_to_end(&mut contents)
            .map_err(|_| invalid("--token-file could not read from stdin.".into()))?;
    } else {
        let unreadable = || invalid(format!("--token-file must be a readable file: {shown}"));
        // An early refusal that avoids opening FIFOs and devices at all. The
        // checks that count are made on the opened file below.
        if !std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
            return Err(unreadable());
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        // A FIFO swapped in after the check cannot block the open.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(
            &mut options,
            libc::O_NONBLOCK | libc::O_NOCTTY,
        );
        let file = options.open(path).map_err(|_| unreadable())?;
        let metadata = file.metadata().map_err(|_| unreadable())?;
        if !metadata.is_file() {
            return Err(unreadable());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // SAFETY: geteuid has no preconditions and cannot fail.
            let user = unsafe { libc::geteuid() };
            if let Some(problem) = private_file_problem(metadata.mode(), metadata.uid(), user) {
                return Err(invalid(format!("--token-file {problem}: {shown}")));
            }
        }
        file.take(TOKEN_FILE_LIMIT + 1)
            .read_to_end(&mut contents)
            .map_err(|_| invalid(format!("--token-file could not be read: {shown}")))?;
    }
    if contents.len() as u64 > TOKEN_FILE_LIMIT {
        return Err(invalid(format!(
            "--token-file must hold at most {TOKEN_FILE_LIMIT} bytes."
        )));
    }
    let line = contents
        .strip_suffix(b"\r\n")
        .or_else(|| contents.strip_suffix(b"\n"))
        .unwrap_or(&contents);
    let token = std::str::from_utf8(line)
        .map_err(|_| invalid("--token-file must contain UTF-8 text.".into()))?;
    if token.starts_with('\u{feff}') {
        return Err(invalid(
            "--token-file starts with a UTF-8 byte order mark. Save it as UTF-8 without a BOM."
                .into(),
        ));
    }
    if token.trim().is_empty() {
        return Err(invalid("--token-file must not be empty.".into()));
    }
    if token.trim() != token || token.chars().any(char::is_control) {
        return Err(invalid(
            "--token-file must hold the token alone on one line, without surrounding spaces."
                .into(),
        ));
    }
    Ok(token.to_owned())
}

/// Why a token file with this mode and owner is not private to the user
/// running dw, as OpenSSH requires of private keys.
#[cfg(unix)]
fn private_file_problem(mode: u32, owner: u32, user: u32) -> Option<&'static str> {
    if owner != user {
        Some("must be owned by the user running dw")
    } else if mode & 0o077 != 0 {
        Some("must be private to its owner (for example chmod 600)")
    } else {
        None
    }
}

fn data_error(error: std::io::Error) -> CliError {
    CliError::Failure(format!("Cannot use development data safely: {error}"))
}

pub fn run(input: &Input) -> Result<i32, CliError> {
    let mut settings = Settings::parse(input)?;
    let data = Data::open(&settings.directory).map_err(data_error)?;
    settings.directory = data.path().to_owned();
    // Keep SQLite and native's relative payload storage inside the selected
    // data directory. A relative DB filename also works with Windows drives.
    data.enter().map_err(data_error)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| {
            CliError::Failure(format!("Cannot start the development runtime: {error}"))
        })?;
    runtime.block_on(serve(settings, data))
}

async fn stopped() -> i32 {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => 130,
            _ = terminate.recv() => 143,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        130
    }
}

/// Open the development database. Native startup never upgrades a schema,
/// but this Server holds its own data directory exclusively, so an earlier
/// native schema found there is upgraded in place with the Server's own
/// SQLite upgrade before the runtime opens it. A newer schema still refuses.
async fn open(data: &Data, token: &str) -> Result<Runtime, CliError> {
    match Runtime::open(DATABASE, token.to_owned()).await {
        Err(RuntimeError::Refused {
            reason: "native_schema_upgrade_required",
            ..
        }) => {}
        result => return result.map_err(open_error),
    }
    data.verify().map_err(data_error)?;
    let report = schema_upgrade::upgrade_sqlite(DATABASE)
        .await
        .map_err(|error| {
            CliError::Failure(format!("Cannot upgrade the development database: {error}"))
        })?;
    data.verify().map_err(data_error)?;
    if report["status"] == "upgraded" {
        formatter::writeln_out(&format!(
            "Upgraded the development database from schema {} to {}.",
            report["from_schema_version"], report["schema_version"]
        ));
    }
    Runtime::open(DATABASE, token.to_owned())
        .await
        .map_err(open_error)
}

fn open_error(error: RuntimeError) -> CliError {
    match error {
        RuntimeError::Refused {
            reason: reason @ "native_schema_newer_than_binary",
            ..
        } => CliError::Failure(format!(
            "Cannot open development database: it was written by a newer dw ({reason}). \
             Start it with that newer dw, or move the data directory aside or choose another --data-dir to start fresh."
        )),
        error => CliError::Failure(format!("Cannot open development database: {error}")),
    }
}

async fn serve(settings: Settings, mut data: Data) -> Result<i32, CliError> {
    let shutdown = stopped();
    tokio::pin!(shutdown);
    // Reserve the address before opening/migrating the database. A busy port
    // must not launch a second maintenance loop over the same data.
    let listener = tokio::net::TcpListener::bind(settings.address)
        .await
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AddrInUse {
                CliError::Failure(format!(
                    "Port {} is already in use, perhaps by a Server that you started earlier. \
                     Stop that program, or choose another port with --port.",
                    settings.address.port()
                ))
            } else {
                CliError::Failure(format!(
                    "Cannot bind development Server at {}: {error}",
                    settings.address
                ))
            }
        })?;
    let address = listener
        .local_addr()
        .map_err(|error| CliError::Failure(error.to_string()))?;
    data.prepare_database().map_err(data_error)?;
    let runtime = tokio::select! {
        result = open(&data, settings.token.value()) => result?,
        code = &mut shutdown => return Ok(code),
    };
    if let Err(error) = data.verify() {
        runtime.close().await;
        return Err(data_error(error));
    }
    // Workers must see the capabilities of the published Server image, or a
    // worker that works here can fail there. scripts/ci/test_scaffold.py
    // compares the two. The one difference on purpose is Avro JSON, for local
    // scripts from `dw scaffold`: SDKs use it only when the application asks.
    let runtime = runtime
        .with_workflow_turn_replay()
        .with_avro_json_activity_poll(true)
        .with_avro_json_activity_worker_input(true)
        .with_avro_json_strict_activity_workers(true)
        .with_avro_json_workflow_worker_input(true)
        .with_avro_json_workflow_task_responses(true)
        .with_avro_json_strict_workflow_workers(true)
        .with_avro_json_signal_input(true)
        .with_avro_json_update_input(true)
        .with_avro_json_message_stream_input(true);
    runtime.set_maintenance_repair(true);
    formatter::writeln_out(&format!(
        "<info>Durable Workflow development Server listening on http://{address}</info>"
    ));
    formatter::writeln_out(&format!(
        "Data: {}",
        formatter::display_text(&settings.directory.to_string_lossy())
    ));
    formatter::writeln_out(&format!(
        "Built-in native runtime: Native Server {NATIVE_SERVER_RELEASE}."
    ));
    if settings.token.value() == DEVELOPMENT_TOKEN {
        formatter::writeln_out("Development token: dev-token");
        formatter::writeln_out(&format!("Connect in another terminal: dw env:set local --server=http://{address} --token=dev-token --make-default"));
    } else if let Token::File(_) = settings.token {
        formatter::writeln_out("Authentication: the custom bearer token read from --token-file.");
    } else {
        formatter::writeln_out("Authentication: the custom bearer token supplied with --token.");
    }
    formatter::writeln_out("Waterline, the web page that shows workflows, isn't built in. It comes with the Server image: https://durable-workflow.com/docs/quickstart/");
    formatter::writeln_out("Press Ctrl+C to stop. Workflow data is kept for the next start. To start empty, delete the data directory after stopping.");

    let (stop, finished) = tokio::sync::oneshot::channel::<()>();
    let service = router(runtime.clone()).into_make_service_with_connect_info::<SocketAddr>();
    let http = axum::serve(listener, service).with_graceful_shutdown(async {
        let _ = finished.await;
    });
    let http = std::future::IntoFuture::into_future(http);
    tokio::pin!(http);
    let outcome = tokio::select! {
        result = &mut http => result.map(|()| 0).map_err(|error| CliError::Failure(format!("Development HTTP Server failed: {error}"))),
        code = &mut shutdown => {
            let _ = stop.send(());
            let _ = tokio::time::timeout(SHUTDOWN_GRACE, &mut http).await;
            Ok(code)
        }
    };
    runtime.close().await;
    data.verify().map_err(data_error)?;
    outcome
}

#[cfg(all(test, unix))]
mod tests {
    use super::private_file_problem;

    #[test]
    fn token_file_must_be_owned_by_the_user_and_private() {
        assert_eq!(private_file_problem(0o100600, 1000, 1000), None);
        assert_eq!(private_file_problem(0o100400, 0, 0), None);
        for (mode, owner, user) in [(0o100600, 0, 1000), (0o100600, 1000, 0)] {
            assert_eq!(
                private_file_problem(mode, owner, user),
                Some("must be owned by the user running dw")
            );
        }
        for mode in [0o100640, 0o100604, 0o100660, 0o100700 | 0o001] {
            assert_eq!(
                private_file_problem(mode, 1000, 1000),
                Some("must be private to its owner (for example chmod 600)")
            );
        }
    }
}
