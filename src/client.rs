//! The connection for commands that talk to a Server, built on the published
//! durable-workflow SDK client, and the compatibility check.

use crate::cli::Input;
use crate::config::{self, Connection, ConnectionFlags, ProfileStore};
use crate::error::CliError;
use crate::output::{resolve_mode, Mode};
use crate::{build_info, compat};
use durable_workflow::{Client, Error as SdkError, RawRequest};
use serde_json::{json, Value};
use std::time::Duration;

mod workflow_response;

/// How long the compatibility check waits for cluster info.
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Context {
    pub connection: Connection,
    pub mode: Mode,
    runtime: tokio::runtime::Runtime,
}

impl Context {
    pub fn new(input: &Input) -> Result<Self, CliError> {
        let store = ProfileStore::new()?;
        let connection = config::resolve(
            &store,
            &ConnectionFlags {
                env: input.opt_str("env"),
                server: input.opt_str("server"),
                namespace: input.opt_str("namespace"),
                token: input.opt_str("token"),
                tls_verify: input.opt_str("tls-verify"),
            },
        )?;
        let profile_output = connection
            .profile
            .as_ref()
            .and_then(|profile| profile.output.clone());
        let mode = resolve_mode(input, || profile_output)?;
        Self::with_connection(connection, mode)
    }

    pub fn with_connection(connection: Connection, mode: Mode) -> Result<Self, CliError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| {
                CliError::Failure(format!("Unable to start the async runtime: {error}"))
            })?;
        Ok(Self {
            connection,
            mode,
            runtime,
        })
    }

    pub fn runtime(&self) -> &tokio::runtime::Runtime {
        &self.runtime
    }

    pub fn sdk(&self) -> Result<Client, CliError> {
        self.sdk_with_timeout(None)
    }

    fn sdk_with_timeout(&self, timeout: Option<Duration>) -> Result<Client, CliError> {
        let connection = &self.connection;
        // Every command says on stderr that checks are off, because the
        // environment and profile forms are easy to forget.
        if !connection.tls_verify {
            warn_tls_verification_disabled(&connection.server);
        }
        if let Some(profile) = connection
            .profile
            .as_ref()
            .filter(|_| connection.token_withheld)
        {
            warn_token_withheld(&profile.name, &connection.server);
        }
        if let Some(profile) = connection
            .profile
            .as_ref()
            .filter(|_| connection.tls_setting_ignored)
        {
            let _ = TLS_SETTING_IGNORED.set(profile.name.clone());
        }
        let mut builder = Client::builder(connection.server.trim_end_matches('/'))
            .token(connection.token.clone())
            .namespace(connection.namespace.clone())
            .danger_accept_invalid_certs(!connection.tls_verify);
        if let Some(timeout) = timeout {
            builder = builder.timeout(timeout);
        }
        builder.build().map_err(map_error)
    }

    /// `GET /api/cluster/info`, unchecked.
    pub fn cluster_info(&self, timeout: Option<Duration>) -> Result<Value, CliError> {
        let client = self.sdk_with_timeout(timeout)?;
        self.runtime
            .block_on(async { client.cluster_info().await.map_err(map_error) })
    }

    /// One namespace visibility request over the SDK's configured transport.
    pub fn namespace_list(&self) -> Result<Value, CliError> {
        self.namespace_request(RawRequest::get(["namespaces"]))
    }

    pub fn namespace_describe(&self, name: &str) -> Result<Value, CliError> {
        self.namespace_request(RawRequest::get(["namespaces", name]))
    }

    pub fn namespace_create(&self, body: Value) -> Result<Value, CliError> {
        self.namespace_request(RawRequest::post(["namespaces"]).json(body))
    }

    pub fn namespace_update(&self, name: &str, body: Value) -> Result<Value, CliError> {
        self.namespace_request(RawRequest::put(["namespaces", name]).json(body))
    }

    pub fn namespace_delete(&self, name: &str) -> Result<Value, CliError> {
        self.namespace_request(RawRequest::delete(["namespaces", name]))
    }

    /// One request for a resource outside the workflow response contract,
    /// such as a schedule: one attempt, no redirect followed.
    pub fn resource_request(&self, request: RawRequest) -> Result<Value, CliError> {
        self.namespace_request(request)
    }

    /// One workflow read with the checks of a workflow response. Each
    /// segment is encoded by the SDK; `path` names the request in errors.
    pub fn workflow_get(
        &self,
        segments: &[&str],
        query: &[(String, String)],
        path: &str,
    ) -> Result<Value, CliError> {
        self.workflow_get_with_timeout(segments, query, path, None)
    }

    /// `workflow_get` whose `timeout` replaces the SDK default for this
    /// request only, for reads the Server may hold open.
    pub fn workflow_get_with_timeout(
        &self,
        segments: &[&str],
        query: &[(String, String)],
        path: &str,
        timeout: Option<Duration>,
    ) -> Result<Value, CliError> {
        let mut request = RawRequest::get(segments.iter().copied());
        for (name, value) in query {
            request = request.query(name, value);
        }
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        self.workflow_read(request, path)
    }

    /// One workflow command with a JSON body and the workflow response
    /// contract: one attempt, no redirect followed. `timeout` replaces the
    /// SDK default for this request only.
    pub fn workflow_post(
        &self,
        segments: &[&str],
        body: Value,
        path: &str,
        timeout: Option<Duration>,
    ) -> Result<Value, CliError> {
        let mut request = RawRequest::post(segments.iter().copied()).json(body);
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        self.workflow_read(request, path)
    }

    /// A history export, passed through as the Server sent it.
    pub fn workflow_history_export(
        &self,
        workflow_id: &str,
        run_id: &str,
    ) -> Result<Value, CliError> {
        self.namespace_request(RawRequest::get([
            "workflows",
            workflow_id,
            "runs",
            run_id,
            "history",
            "export",
        ]))
    }

    fn namespace_request(&self, request: RawRequest) -> Result<Value, CliError> {
        let request = request.control_plane_version(compat::CONTROL_PLANE_VERSION);
        let response = self.runtime.block_on(async {
            self.sdk()?
                .control_plane_request(request)
                .await
                .map_err(map_error)
        })?;
        if !response.is_success() {
            let body = String::from_utf8_lossy(response.body_bytes()).into_owned();
            return Err(self.http_error(response.status(), &body));
        }
        decode_body(&response)
    }

    /// One SDK request, with the checks of a workflow response.
    pub fn workflow_list(&self, query: &[(String, String)]) -> Result<Value, CliError> {
        let mut request = RawRequest::get(["workflows"]);
        for (name, value) in query {
            request = request.query(name, value);
        }
        self.workflow_read(request, "/workflows")
    }

    /// Read one workflow's runs. The SDK encodes the identifier as one segment.
    pub fn workflow_runs(&self, workflow_id: &str) -> Result<Value, CliError> {
        let result = self.workflow_read(
            RawRequest::get(["workflows", workflow_id, "runs"]),
            &format!("/workflows/{workflow_id}/runs"),
        )?;
        workflow_response::bind_runs(result, workflow_id).map_err(CliError::Failure)
    }

    fn workflow_read(&self, request: RawRequest, path: &str) -> Result<Value, CliError> {
        self.workflow_exchange(request, path).0
    }

    /// `workflow_post` that also reports the response's `Retry-After`, in
    /// whole seconds, for callers that pace themselves under pressure.
    pub fn workflow_post_observed(
        &self,
        segments: &[&str],
        body: Value,
        path: &str,
        timeout: Option<Duration>,
    ) -> (Result<Value, CliError>, Option<u64>) {
        let mut request = RawRequest::post(segments.iter().copied()).json(body);
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        self.workflow_exchange(request, path)
    }

    /// Asks a run, or the workflow's current run, to cancel. The Server
    /// answers this route without a `control_plane` object.
    pub fn request_cancellation(
        &self,
        workflow_id: &str,
        run_id: Option<&str>,
        body: Value,
        timeout: Option<Duration>,
    ) -> (Result<Value, CliError>, Option<u64>) {
        let mut segments = vec!["workflows", workflow_id];
        if let Some(run_id) = run_id {
            segments.extend(["runs", run_id]);
        }
        segments.push("request-cancellation");
        let mut request = RawRequest::post(segments).json(body);
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        self.exchange(request, |response| {
            workflow_response::cancellation(
                decode_body(response)?,
                response.control_plane_version(),
                workflow_id,
                run_id,
            )
            .map_err(CliError::Failure)
        })
    }

    fn workflow_exchange(
        &self,
        request: RawRequest,
        path: &str,
    ) -> (Result<Value, CliError>, Option<u64>) {
        self.exchange(request, |response| {
            workflow_response::normalize(
                decode_body(response)?,
                response.control_plane_version(),
                path,
            )
            .map_err(CliError::Failure)
        })
    }

    /// One request, its answer as `read` checks it, and its `Retry-After`.
    fn exchange(
        &self,
        request: RawRequest,
        read: impl Fn(&durable_workflow::RawResponse) -> Result<Value, CliError>,
    ) -> (Result<Value, CliError>, Option<u64>) {
        let request = request.control_plane_version(compat::CONTROL_PLANE_VERSION);
        let response = match self.runtime.block_on(async {
            self.sdk()?
                .control_plane_request(request)
                .await
                .map_err(map_error)
        }) {
            Ok(response) => response,
            Err(error) => return (Err(error), None),
        };
        let retry_after = response
            .header("retry-after")
            .and_then(|value| value.trim().parse::<u64>().ok());
        let status = response.status();
        let result = if status >= 400 {
            let body = String::from_utf8_lossy(response.body_bytes());
            Err(self.http_error(status, &body))
        } else {
            read(&response)
        };
        (result, retry_after)
    }

    fn http_error(&self, status: u16, body: &str) -> CliError {
        let mut error = CliError::from_http(status, body);
        if status == 403 && self.managed_namespace() {
            if let CliError::Http { message, .. } = &mut error {
                message.push_str(" This client/control-plane operation requires a client runtime credential; worker runtime credentials are limited to worker-protocol operations.");
            }
        }
        error
    }

    fn managed_namespace(&self) -> bool {
        reqwest::Url::parse(&self.connection.server)
            .ok()
            .is_some_and(|url| {
                url.path()
                    .rsplit_once("/api/runtime/v1/namespaces/")
                    .is_some_and(|(_, namespace)| !namespace.is_empty() && !namespace.contains('/'))
            })
    }

    /// The cluster info, or exit code 8 for a Server that this CLI can't
    /// operate. Commands call it before their first request.
    pub fn preflight(&self) -> Result<Value, CliError> {
        let info = self.cluster_info(Some(PREFLIGHT_TIMEOUT))?;
        compat::assert_compatible(&info, build_info::version()).map_err(CliError::Compatibility)?;
        Ok(info)
    }
}

/// Once per process, before the first request to an https Server with
/// verification off. Only the origin is named: base paths can carry
/// namespace identities or credentials. Shown with --json and -q too.
fn warn_tls_verification_disabled(server: &str) {
    static WARNED: std::sync::Once = std::sync::Once::new();
    let Ok(url) = reqwest::Url::parse(server) else {
        return;
    };
    if url.scheme() != "https" {
        return;
    }
    WARNED.call_once(|| {
        crate::formatter::writeln_err_quiet(&format!(
            "<comment>Warning: TLS certificate verification is disabled for {}. Anyone on the network path can read or change this traffic, including the auth token. Use --tls-verify=true with a trusted certificate.</comment>",
            crate::formatter::display_text(&url.origin().ascii_serialization())
        ));
    });
}

/// The profile whose `tls_verify: false` doesn't count for the Server in use.
static TLS_SETTING_IGNORED: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Why the certificate was refused, if that is what stopped the request.
fn certificate_error(error: &reqwest::Error) -> Option<String> {
    let mut cause = std::error::Error::source(error);
    let mut found = None;
    while let Some(error) = cause {
        let text = error.to_string();
        if text.contains("certificate") {
            found = Some(text);
        }
        cause = error.source();
    }
    found
}

fn unreachable_message(error: &reqwest::Error) -> String {
    let mut message = format!("Server unreachable: {error}");
    if let Some(reason) = certificate_error(error) {
        message += &format!(": {reason}.");
        if let Some(profile) = TLS_SETTING_IGNORED.get() {
            message += &format!(
                " The dw environment [{profile}] turns certificate checks off, but only for its own Server. To turn them off here too, pass --tls-verify=false."
            );
        }
    }
    message
}

/// Once per process, before the first request. A saved token goes only to the
/// Server it was saved for.
fn warn_token_withheld(profile: &str, server: &str) {
    static WARNED: std::sync::Once = std::sync::Once::new();
    let server = reqwest::Url::parse(server)
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_else(|_| "this address".into());
    WARNED.call_once(|| {
        crate::formatter::writeln_err_quiet(&format!(
            "<comment>The token of the dw environment [{}] was not sent to {}, because it was saved for another Server. If this Server needs a token, pass --token.</comment>",
            crate::formatter::display_text(profile),
            crate::formatter::display_text(&server)
        ));
    });
}

/// The JSON object of a successful response. No body counts as an empty one.
fn decode_body(response: &durable_workflow::RawResponse) -> Result<Value, CliError> {
    let bytes = response.body_bytes();
    if bytes.trim_ascii().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(bytes)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| CliError::Failure("Server error: the response isn't a JSON object.".into()))
}

/// Maps SDK failures onto the CLI's exit categories.
pub fn map_error(error: SdkError) -> CliError {
    match error {
        SdkError::Transport(error) if error.is_timeout() => CliError::Timeout(format!("Request timed out: {error}")),
        SdkError::Transport(error) => CliError::Network(unreachable_message(&error)),
        SdkError::Http { status, body } => CliError::from_http(status.as_u16(), &body),
        SdkError::InvalidBaseUrl => CliError::Invalid(
            "Invalid server URL: pass the Server or Cloud runtime base URL without the /api suffix.".into(),
        ),
        SdkError::InvalidRawRequest(message) => CliError::Invalid(message),
        other => CliError::Failure(other.to_string()),
    }
}
