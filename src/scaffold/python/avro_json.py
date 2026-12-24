"""Shared by the scripts that `dw scaffold` writes. You don't need to edit this file.

Needs Durable Workflow Server {{server}} or later, and Python 3.9 or later with
nothing installed.

Payloads travel as Avro JSON, which records a type for every value. So 7 and
7.0 stay an int and a float, and "a" and b"a" stay text and bytes.
"""
import http.client
import json
import math
import os
import platform
import signal
import socket
import sys
import time
import urllib.error
import urllib.request
import uuid

SERVER = os.environ.get("DURABLE_WORKFLOW_SERVER_URL") or "http://localhost:8080"
NAMESPACE = os.environ.get("DURABLE_WORKFLOW_NAMESPACE") or "default"
TOKEN = os.environ.get("DURABLE_WORKFLOW_AUTH_TOKEN") or "dev-token"


class GiveUp(Exception):
    """Raise it in an activity's handle() to fail the activity for good."""


def log(message):
    print(time.strftime("%H:%M:%S"), message, file=sys.stderr, flush=True)


def die(message):
    log(message)
    sys.exit(1)


if not SERVER.startswith(("http://", "https://")):
    die("DURABLE_WORKFLOW_SERVER_URL must start with http:// or https://.")


# --- Avro JSON ---------------------------------------------------------------

def encode(value):
    """A Python value as Avro JSON. Raises ValueError when it has no Avro type."""
    def typed(name, field, content):
        return {"value": {"durable_workflow.protocol." + name: {field: content}}}
    if value is None:
        return {"value": None}
    if isinstance(value, bool):  # before int, because True is an int
        return typed("BooleanValue", "boolean", value)
    if isinstance(value, str):
        return typed("StringValue", "string", value)
    if isinstance(value, int):
        if not -2**63 <= value < 2**63:
            raise ValueError(f"{value} doesn't fit in 64 bits")
        return typed("LongValue", "long", value)
    if isinstance(value, float):
        if not math.isfinite(value):
            raise ValueError(f"{value} can't be sent")
        return typed("DoubleValue", "double", value)
    if isinstance(value, (bytes, bytearray)):
        # Avro JSON writes one character, U+0000 to U+00FF, for each byte.
        return typed("BytesValue", "bytes", value.decode("latin-1"))
    if isinstance(value, (list, tuple)):
        return typed("ArrayValue", "items", [encode(item) for item in value])
    if isinstance(value, dict):
        if not all(isinstance(key, str) for key in value):
            raise ValueError("the keys of a dict must be text")
        return typed("MapValue", "entries", {key: encode(item) for key, item in value.items()})
    raise ValueError(f"a {type(value).__name__} can't be sent")


def decode(document):
    """The Python value of an Avro JSON document."""
    if document["value"] is None:
        return None
    (name, content), = document["value"].items()
    name = name.rsplit(".", 1)[-1]
    if name == "BooleanValue":
        return content["boolean"]
    if name == "StringValue":
        return content["string"]
    if name == "LongValue":
        return content["long"]
    if name == "DoubleValue":
        return float(content["double"])
    if name == "BytesValue":
        return content["bytes"].encode("latin-1")
    if name == "ArrayValue":
        return [decode(item) for item in content["items"]]
    if name == "MapValue":
        return {key: decode(item) for key, item in content["entries"].items()}
    raise ValueError("unknown Avro JSON type " + name)


def envelope(value):
    return {"codec": "avro-json", "value": encode(value)}


def open_envelope(payload):
    if payload is None:
        return None
    if payload.get("codec") != "avro-json":
        raise ValueError(f"expected Avro JSON, not {payload.get('codec')}")
    return decode(payload["value"])


def arguments_of(task):
    arguments = open_envelope(task.get("arguments"))
    if arguments is None:
        return []
    return arguments if isinstance(arguments, list) else [arguments]


def has_binary(value):
    """Whether a payload is binary Avro. A strict worker never gets one."""
    if isinstance(value, dict):
        return value.get("codec") == "avro" or any(map(has_binary, value.values()))
    return isinstance(value, list) and any(map(has_binary, value))


# --- Talking to the Server ---------------------------------------------------

class NoRedirect(urllib.request.HTTPRedirectHandler):
    """A redirect would send the token to another address."""

    def redirect_request(self, *_):
        return None


OPENER = urllib.request.build_opener(NoRedirect)


def call(method, path, body=None):
    """Returns the status and the answer. Status 0 means no complete answer arrived."""
    request = urllib.request.Request(
        SERVER.rstrip("/") + "/api" + path, method=method,
        data=None if body is None else json.dumps(body, allow_nan=False).encode(),
        headers={"Authorization": f"Bearer {TOKEN}", "X-Namespace": NAMESPACE, "Content-Type": "application/json",
                 "X-Durable-Workflow-Protocol-Version": "1.20", "X-Durable-Workflow-Control-Plane-Version": "2"})
    try:
        try:
            response = OPENER.open(request, timeout=60)
        except urllib.error.HTTPError as error:
            response = error
        with response:
            status, data = response.status, response.read()
    except (OSError, http.client.HTTPException):
        return 0, {}
    try:
        answer = json.loads(data)
    except ValueError:
        answer = None
    return status, answer if isinstance(answer, dict) else {}


def unavailable(status):
    """Whether it's worth sending the same request again."""
    return status in (0, 429) or status >= 500


def persist(method, path, body=None):
    """call(), repeated for about a minute while the Server is unavailable. The
    body never changes, so the Server recognises a repeat."""
    for wait in (1, 2, 4, 8, 16, 32, None):
        status, answer = call(method, path, body)
        if wait is None or not unavailable(status):
            return status, answer
        log(f"{method} {path}: {problem(status, answer)}. Trying again in {wait}s.")
        time.sleep(wait)


def problem(status, answer):
    """The Server's reason for refusing a call."""
    if status == 0:
        return f"no answer from {SERVER}"
    reasons = [answer.get("reason"), answer.get("detail"), answer.get("message") or answer.get("error")]
    reasons = list(dict.fromkeys(reason for reason in reasons if isinstance(reason, str)))
    return f"HTTP {status} " + ": ".join(reasons)


# --- Workers -----------------------------------------------------------------

def strict_refusal(kind, info, status, answer):
    """Why the Server refused strict Avro JSON, from its answer to the registration."""
    if answer.get("detail") in ("strict_switch_off", "workflow_phase_reserved"):
        # The Server lists the settings that are on, except the strict one.
        inputs = info.get("capabilities") or {}
        answers = (info.get("worker_protocol") or {}).get("server_capabilities") or {}
        settings = {
            "activity": {"ACTIVITY_ARGUMENTS": "avro_json_activity_arguments_v2" in answers,
                         "ACTIVITY_WORKER_INPUT": "avro_json_activity_worker_input_v1" in inputs,
                         "STRICT_ACTIVITY_WORKERS": False},
            "workflow": {"WORKFLOW_WORKER_INPUT": "avro_json_workflow_worker_input_v1" in inputs,
                         "WORKFLOW_TASK_RESPONSES": "avro_json_workflow_task_responses_v2" in answers,
                         "STRICT_WORKFLOW_WORKERS": False}}[kind]
        missing = " ".join(f"DW_AVRO_JSON_{name}_ENABLED=true" for name, on in settings.items() if not on)
        return f"The Server's Avro JSON settings for {kind} workers aren't all on. Restart the Server with: {missing}"
    return f"The Server doesn't offer strict Avro JSON to this worker: {problem(status, answer)}"


class Worker:
    def __init__(self, kind, type_name, queue):
        self.kind, self.type_name, self.queue = kind, type_name, queue
        # One ID per process. Two processes that share an ID take each other's work.
        self.id = f"{socket.gethostname()}-{os.getpid()}-{uuid.uuid4().hex}"
        self.token = self.poll_id = None
        self.busy = self.stopping = False

    def run(self, do_task):
        """Serves tasks until the script is stopped."""
        signal.signal(signal.SIGINT, self.stop)
        signal.signal(signal.SIGTERM, self.stop)
        wait = 1
        try:
            while True:
                reason, since = self.register(), time.monotonic()
                while not reason:
                    task, reason = self.poll()
                    if task:
                        self.busy = True
                        do_task(self, task)
                        self.busy = False
                    if self.stopping:
                        return
                # Only a registration that lasted makes the next wait short again.
                if self.token and time.monotonic() - since > 600:
                    wait = 1
                log(f"Registering again in {wait}s: {reason}")
                time.sleep(wait)
                wait = min(wait * 2, 60)
        finally:
            log("Stopping.")
            if self.token:
                call("POST", f"/worker/registrations/{self.id}/deregister", {"registration_token": self.token})

    def stop(self, *_):
        # A task in progress is finished and reported before the worker stops.
        self.stopping = True
        if not self.busy:
            sys.exit(0)

    def register(self):
        """Returns None, or why the worker has to try again later."""
        status, info = call("GET", "/cluster/info")
        if status in (401, 403):
            die(f"The Server refused DURABLE_WORKFLOW_AUTH_TOKEN: {problem(status, info)}")
        if status != 200:
            return problem(status, info)
        runtimes = (info.get("worker_protocol") or {}).get("worker_runtimes") or {}
        if runtimes.get("neutral") != "other":
            die(f"This worker needs Durable Workflow Server {{server}} or later. "
                f"{SERVER} runs {info.get('version') or 'an earlier version'}.")

        # The strict flag asks the Server never to send binary Avro.
        capabilities = {"activity": ["avro_json_activity_arguments_v2", "activity_delivery_release_v1"],
                        "workflow": ["avro_json_workflow_task_responses_v2", "cooperative_cancellation"]}[self.kind]
        unsupported = {"supported": False, "minimum_protocol_version": "1.18"}
        status, answer = call("POST", "/worker/register", {
            "worker_id": self.id, "task_queue": self.queue,
            "runtime": "other", "runtime_detail": f"python {platform.python_version()}, no SDK",
            "process_metrics": {"host": socket.gethostname(), "process_id": os.getpid()},
            "supported_activity_types": [self.type_name] if self.kind == "activity" else [],
            "supported_workflow_types": [self.type_name] if self.kind == "workflow" else [],
            "capabilities": ["avro_json_strict_v1", *capabilities],
            "capability_manifest": {"local_activities": unsupported, "worker_sessions": unsupported,
                                    "sticky_execution": unsupported}})
        if status == 409 and answer.get("reason") == "avro_json_strict_unavailable":
            die(strict_refusal(self.kind, info, status, answer))
        if unavailable(status):
            return problem(status, answer)
        if status != 201:
            die(f"The Server refused this worker: {problem(status, answer)}")

        # Poll only with this confirmation. Without it, binary Avro could arrive.
        strict = answer.get("avro_json_strict") or {}
        if (strict.get("capability"), strict.get("phase")) != ("avro_json_strict_v1", self.kind):
            die("The Server didn't confirm strict Avro JSON, so this worker won't poll.")
        self.token = answer["registration_token"]
        self.takes_signals = "avro_json_signal_input_v1" in (info.get("capabilities") or {})
        log(f"Registered {self.id} for {self.kind} {self.type_name} on queue {self.queue}.")

    def poll(self):
        """Returns a task or None, and why the worker has to register again, if it has to."""
        status, answer = self.heartbeat()
        if status != 200 and not unavailable(status):
            return None, problem(status, answer)
        # A repeated poll keeps its ID, and gets the task that a lost answer carried.
        self.poll_id = self.poll_id or uuid.uuid4().hex
        # Eight seconds, so that a stopped container leaves in time.
        status, answer = call("POST", f"/worker/{self.kind}-tasks/poll", {
            "worker_id": self.id, "task_queue": self.queue, "registration_token": self.token,
            "poll_request_id": self.poll_id, "timeout_seconds": 8})
        if unavailable(status):
            log(f"No poll answer: {problem(status, answer)}")
            time.sleep(5)
            return None, None
        self.poll_id = None
        if status != 200 or answer.get("poll_status") == "stale_worker_registration":
            return None, "stale registration" if status == 200 else problem(status, answer)
        return answer.get("task"), None

    def heartbeat(self):
        return call("POST", "/worker/heartbeat", {"worker_id": self.id, "registration_token": self.token})
