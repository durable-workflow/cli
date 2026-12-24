#!/usr/bin/env python3
"""Run the scripts `dw scaffold` writes (cli#219).

The protocol tests answer the scripts from a small HTTP stub, to check what a
real Server can't be made to do on request. The end-to-end tests run every
template against the Server built into dw. The settings tests run a published
Server image with Docker, because the built-in one has every setting on. With
both at hand, one test also compares what the two Servers offer to workers.

  python3 scripts/ci/test_scaffold.py --dw target/debug/dw [--server-image IMAGE] [unittest options]
"""
import argparse
import contextlib
import http.server
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.request

ROOT = Path(__file__).resolve().parents[2]
VECTORS = ROOT / "tests/fixtures/avro-json/value-v2.json"
TOKEN = "dev-token"
OPTIONS = argparse.Namespace(dw=None, server_image=None)
# Short enough that a killed worker's activity comes back within the test.
LEASE_SECONDS = 15


class Bash:
    lang = "bash"
    library = "avro_json.sh"
    activity = "greet-activity-worker.sh"
    workflow = "greeting-workflow-worker.sh"
    client = "client.sh"
    handle = r"(?ms)^handle\(\) \{\n.*?^\}\n"
    signature = {"activity": "handle() {\n%s\n}\n", "workflow": "handle() {\n%s\n}\n"}

    # An activity whose argument names what it does, and a workflow whose
    # argument lists the activities. "opt" goes on the step.
    actions = '''case $(jq -r '.[0].do' <<<"$1") in
      echo) jq -c '.[0].value' <<<"$1" ;;
      text) jq -c '.[0].value | tojson' <<<"$1" ;;
      types) echo '[7,7.0,true,1,[],{},"AP8=",{"$type":"bytes","base64":"AP8="},9007199254740993,{"z":1,"a":2}]' ;;
      decline) give_up "card declined"; echo 1 ;;
      flaky) echo "no connection" >&2; [ "$(jq -r '.[0].until' <<<"$1")" -lt "$(date +%s)" ]; echo '"connected"' ;;
      invalid) echo "1 2" ;;
      large) head -c 1000000 /dev/zero | tr '\\0' x | jq -Rsc . ;;
      sleep) sleep "$(jq '.[0].seconds' <<<"$1")"; echo '"slept"' ;;
    esac'''
    invalid = "must print one JSON value"
    steps = '''jq -c '.arguments[0] as $steps | (.results | length) as $done
      | if $done < ($steps | length) then {activity: "greet", arguments: [$steps[$done]]} + ($steps[$done].opt // {})
        else {complete: .results} end' <<<"$1"'''
    relay = '''case $(jq '.results | length' <<<"$1") in
          0) echo '{"activity": "greet", "arguments": [{"do": "types"}]}' ;;
          1) jq -c '{activity: "greet", arguments: [{do: "text", value: .results[0]}]}' <<<"$1" ;;
          *) jq -c '{complete: .results[1]}' <<<"$1" ;;
        esac'''
    # The argument lists whole steps, as handle() prints them.
    any_step = '''jq -c '(.results | length) as $done | .arguments[0]
          | if $done < length then .[$done] else {complete: $r} end' --argjson r "$(jq .results <<<"$1")" <<<"$1"'''
    two_steps = '''case $(jq '.results | length' <<<"$1") in
          0) echo '{"activity": "greet", "arguments": [{"do": "echo", "value": 1}]}' ;;
          1) echo '{"signal": "go"}' ;;
          *) jq -c '{complete: .results}' <<<"$1" ;;
        esac'''
    three_steps = '''case $(jq '.results | length' <<<"$1") in
          0) echo '{"sleep_seconds": 0}' ;;
          1) echo '{"activity": "greet", "arguments": [{"do": "echo", "value": 1}]}' ;;
          2) echo '{"signal": "go"}' ;;
          *) jq -c '{complete: .results}' <<<"$1" ;;
        esac'''
    changed_message = "Step 1 of this run was activity greet, and handle() now gives sleep_seconds."
    slow = """sleep 3; echo '{"signal": "go"}'"""
    broken = "echo oops >&2; return 1"
    broken_message = "handle() failed with status 1."

    @staticmethod
    def touch(path):
        return f"touch '{path}'; echo 1"


class Python:
    lang = "python"
    library = "avro_json.py"
    activity = "greet_activity_worker.py"
    workflow = "greeting_workflow_worker.py"
    client = "client.py"
    handle = r"(?ms)^def handle\(.*?\n\n\n"
    signature = {"activity": "def handle(argument):\n%s\n\n\n", "workflow": "def handle(arguments, results):\n%s\n\n\n"}
    actions = '''    import json, time
    types = [7, 7.0, True, 1, [], {}, "AP8=", b"\\0\\xff", 9007199254740993, {"z": 1, "a": 2}]
    if argument["do"] == "echo":
        return argument["value"]
    if argument["do"] == "text":
        assert argument["value"] == types and argument["value"][6:8] == ["AP8=", b"\\0\\xff"]
        argument["value"][7] = {"$type": "bytes", "base64": "AP8="}
        return json.dumps(argument["value"], separators=(",", ":"))
    if argument["do"] == "types":
        return types
    if argument["do"] == "decline":
        from avro_json import GiveUp
        raise GiveUp("card declined")
    if argument["do"] == "flaky":
        if argument["until"] >= time.time():
            raise RuntimeError("no connection")
        return "connected"
    if argument["do"] == "invalid":
        return float("nan")
    if argument["do"] == "large":
        return "x" * 1000000
    time.sleep(argument["seconds"])
    return "slept"'''
    invalid = "nan can't be sent"
    steps = '''    steps = arguments[0]
    if len(results) == len(steps):
        return {"complete": results}
    step = steps[len(results)]
    return {"activity": "greet", "arguments": [step], **step.get("opt", {})}'''
    relay = '''    if not results:
        return {"activity": "greet", "arguments": [{"do": "types"}]}
    if len(results) == 1:
        return {"activity": "greet", "arguments": [{"do": "text", "value": results[0]}]}
    return {"complete": results[1]}'''
    any_step = "    return arguments[0][len(results)] if len(results) < len(arguments[0]) else {'complete': results}"
    two_steps = '''    steps = [{"activity": "greet", "arguments": [{"do": "echo", "value": 1}]}, {"signal": "go"}]
    return steps[len(results)] if len(results) < len(steps) else {"complete": results}'''
    three_steps = two_steps.replace("steps = [", 'steps = [{"sleep_seconds": 0}, ')
    changed_message = "step 1 of this run was activity greet, and handle() now gives sleep_seconds."
    slow = "    time.sleep(3)\n    return {'signal': 'go'}"
    broken = "    raise RuntimeError('oops')"
    broken_message = "RuntimeError: oops"

    @staticmethod
    def touch(path):
        return f"    open({str(path)!r}, 'w').close()"


LANGUAGES = (Bash, Python)


def scaffold(language, directory, *arguments):
    return subprocess.run([OPTIONS.dw, "scaffold", *arguments, f"--lang={language.lang}", f"--out={directory}"],
                          capture_output=True, text=True, timeout=30)


def generate(language, directory, activity="greet", workflow="greeting", queue="demo"):
    for arguments in (["worker", "--kind=activity", f"--type={activity}", f"--queue={queue}"],
                      ["worker", "--kind=workflow", f"--type={workflow}", f"--queue={queue}"],
                      ["client", f"--type={workflow}", f"--queue={queue}"]):
        result = scaffold(language, directory, *arguments)
        if result.returncode:
            raise AssertionError(result.stderr)


def with_handle(language, kind, directory, name, body):
    """A copy of a generated worker with another handle(), as a user edits it."""
    source = (directory / getattr(language, kind)).read_text()
    edited, count = re.subn(language.handle, lambda _: language.signature[kind] % body, source)
    assert count == 1, (language, kind)
    path = directory / name
    path.write_text(edited)
    path.chmod(0o700)
    return path


def environment(url, **extra):
    return {**os.environ, "DURABLE_WORKFLOW_SERVER_URL": url, "DURABLE_WORKFLOW_AUTH_TOKEN": TOKEN, **extra}


class Script:
    """A running worker, with its log in a file."""

    def __init__(self, path, url, **extra):
        self.log_path = Path(f"{path}.{time.monotonic_ns()}.log")
        self.log_file = self.log_path.open("w")
        self.process = subprocess.Popen([str(path)], stdout=self.log_file, stderr=self.log_file,
                                        stdin=subprocess.DEVNULL, env=environment(url, **extra), start_new_session=True)

    def log(self):
        return self.log_path.read_text()

    def wait_for(self, text, timeout=30):
        until(lambda: text in self.log(), timeout, lambda: f"no {text!r} in:\n{self.log()}")

    def exit_code(self, timeout=30):
        try:
            return self.process.wait(timeout)
        except subprocess.TimeoutExpired:
            raise AssertionError(f"still running:\n{self.log()}") from None

    def close(self):
        with contextlib.suppress(ProcessLookupError):
            os.killpg(self.process.pid, signal.SIGKILL)
        self.process.wait()
        self.log_file.close()


def until(condition, timeout, explain):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = condition()
        if value:
            return value
        time.sleep(0.1)
    raise AssertionError(explain())


class Files(unittest.TestCase):
    AWKWARD = "it's $(touch pwned) `id` \\ \"\"\" {{queue}} {ü}"

    def setUp(self):
        self.directory = Path(self.enterContext(tempfile.TemporaryDirectory()))

    def test_the_scripts_are_clean(self):
        # The awkward names check the quoting too.
        awkward = {"activity": self.AWKWARD, "workflow": self.AWKWARD, "queue": self.AWKWARD}
        for language in LANGUAGES:
            for names in ({}, awkward):
                directory = self.directory / language.lang / str(len(names))
                generate(language, directory, **names)
                self.assertEqual(4, len(list(directory.iterdir())))
                for script in sorted(directory.iterdir()):
                    self.assertEqual(script.name != language.library, os.access(script, os.X_OK), script.name)
                    if language is Python:
                        commands = [[sys.executable, "-W", "error", "-m", "py_compile", script.name]]
                    else:
                        # SC2016 warns about the $ inside the awkward name itself.
                        excluded = ["--exclude=SC2016"] if names else []
                        commands = [["shellcheck", "--external-sources", *excluded, script.name],
                                    ["bash", "-n", script.name]]
                    for command in commands:
                        result = subprocess.run(command, cwd=directory, capture_output=True, text=True, timeout=60)
                        self.assertEqual((0, ""), (result.returncode, result.stdout + result.stderr))

    def test_awkward_names_reach_the_script_unchanged(self):
        for language in LANGUAGES:
            with self.subTest(language.lang):
                directory = self.directory / language.lang
                generate(language, directory, activity=self.AWKWARD)
                script = next(directory.glob("it*activity?worker.*"))
                line = next(line for line in script.read_text().splitlines() if line.startswith("TYPE"))
                command = ([sys.executable, "-c", line + "\nprint(TYPE, end='')"] if language is Python
                           else ["bash", "-c", line + '\nprintf %s "$TYPE"'])
                shown = subprocess.run(command, cwd=directory, capture_output=True, text=True, check=True)
                self.assertEqual(self.AWKWARD, shown.stdout)
                self.assertFalse((directory / "pwned").exists())

    def test_a_changed_file_is_kept(self):
        generate(Bash, self.directory)
        client = self.directory / "client.sh"
        original = client.read_text()
        client.write_text(original + "# mine\n")
        arguments = (Bash, self.directory, "client", "--type=greeting", "--queue=demo")
        refused = scaffold(*arguments)
        self.assertEqual(2, refused.returncode)
        self.assertIn("client.sh", refused.stderr)
        self.assertEqual(original + "# mine\n", client.read_text())
        self.assertEqual(0, scaffold(*arguments, "--force").returncode)
        self.assertEqual(original, client.read_text())

    def test_usage_mistakes_write_nothing(self):
        for arguments in (["worker"], ["worker", "--kind=activity"], ["worker", "--kind=other", "--type=a"], ["other"],
                          ["client", "--kind=activity"], ["worker", "--kind=activity", "--type=a\nb"],
                          ["worker", "--kind=activity", "--type="]):
            with self.subTest(arguments):
                result = scaffold(Bash, self.directory / "none", *arguments)
                self.assertEqual(2, result.returncode, result.stderr)
                self.assertFalse((self.directory / "none").exists())


def exact(text):
    """Parsed so that 7 and 7.0 differ, and member order counts."""
    def pairs(members):
        # The Avro type decides here, so {"double": 7} is 7.0.
        return ("object", [(key, float(value)) if key == "double" else (key, value) for key, value in members])
    return repr(json.loads(text, object_pairs_hook=pairs))


class BashValues(unittest.TestCase):
    """The jq functions against the shared Avro JSON Value vectors."""

    @classmethod
    def setUpClass(cls):
        cls.directory = Path(cls.enterClassContext(tempfile.TemporaryDirectory()))
        generate(Bash, cls.directory)

    def jq(self, program, text):
        result = subprocess.run(["bash", "-c", '. ./avro_json.sh; jq -c "$AVRO_JSON$1"', "-", program],
                                input=text, capture_output=True, text=True, cwd=self.directory, timeout=60)
        self.assertEqual("", result.stderr)
        self.assertEqual(0, result.returncode)
        return result.stdout

    def test_every_shared_vector_survives_decoding_and_encoding(self):
        vectors = json.loads(VECTORS.read_text())["valid"]
        self.assertGreater(len(vectors), 20)
        returned = self.jq("decode | encode", "\n".join(vector["avro_json"] for vector in vectors)).splitlines()
        self.assertEqual(len(vectors), len(returned))
        for vector, text in zip(vectors, returned):
            with self.subTest(vector["id"]):
                self.assertEqual(exact(vector["avro_json"]), exact(text))

    def test_similar_values_keep_their_types(self):
        values = ('[7,7.0,true,1,[],{},"AP8=",{"$type":"bytes","base64":"AP8="},9007199254740993,-0.0,null,'
                  '{"z":1,"b":2,"a":{"y":1,"x":2}}]')
        self.assertEqual(values, self.jq("encode | decode", values).strip())
        encoded = [next(iter(item["value"])).rsplit(".", 1)[-1] if item["value"] else None for item in
                   json.loads(self.jq("map(encode)", values))]
        self.assertEqual(["LongValue", "DoubleValue", "BooleanValue", "LongValue", "ArrayValue", "MapValue",
                          "StringValue", "BytesValue", "LongValue", "DoubleValue", None, "MapValue"], encoded)

    def test_double_forces_a_decimal_number(self):
        self.assertEqual("[7,7.0,2.5]\n", self.jq("[14 / 2, (14 / 2 | double), (2.5 | double)]", "null"))

    def test_bytes_of_every_length(self):
        import base64
        for length in (0, 1, 2, 3, 4, 255, 256):
            raw = bytes(range(256))[:length]
            text = base64.b64encode(raw).decode()
            value = json.loads(self.jq('{"$type": "bytes", base64: .} | encode', json.dumps(text)))
            self.assertEqual(raw.decode("latin-1"), value["value"]["durable_workflow.protocol.BytesValue"]["bytes"])
            self.assertEqual(text, json.loads(self.jq("decode | .base64", json.dumps(value))))


class PythonValues(unittest.TestCase):
    """The Python functions against the same vectors."""

    @classmethod
    def setUpClass(cls):
        directory = cls.enterClassContext(tempfile.TemporaryDirectory())
        generate(Python, Path(directory))
        specification = importlib.util.spec_from_file_location("avro_json", Path(directory) / "avro_json.py")
        cls.library = importlib.util.module_from_spec(specification)
        specification.loader.exec_module(cls.library)

    def test_every_shared_vector_survives_decoding_and_encoding(self):
        for vector in json.loads(VECTORS.read_text())["valid"]:
            with self.subTest(vector["id"]):
                value = self.library.decode(json.loads(vector["avro_json"]))
                self.assertEqual(exact(vector["avro_json"]), exact(json.dumps(self.library.encode(value))))

    def test_similar_values_keep_their_types(self):
        for value in (7, 7.0, -0.0, True, 1, [], {}, "AP8=", b"\0\xff", 2**63 - 1, -2**63, None, {"z": 1, "a": [b""]}):
            self.assertEqual(repr(value), repr(self.library.decode(self.library.encode(value))))

    def test_values_without_an_avro_type_are_refused(self):
        for value in (float("nan"), float("inf"), 2**63, {1: 2}, {"a": object()}):
            with self.subTest(repr(value)), self.assertRaises(ValueError):
                self.library.encode(value)


class Stub:
    """A Server that answers from a list and records every request."""

    INFO = {"version": "3.77.1", "worker_protocol": {"worker_runtimes": {"neutral": "other"}}}

    def __init__(self, answer):
        stub = self
        self.requests = []

        class Handler(http.server.BaseHTTPRequestHandler):
            def respond(self):
                raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                body = json.loads(raw) if raw else None
                stub.requests.append((time.monotonic(), self.path, body))
                reply = answer(self.path, body)
                if reply is None:
                    self.connection.close()  # a lost answer
                    return
                status, document = reply
                data = json.dumps(document).encode()
                self.send_response(status)
                self.send_header("Content-Length", str(len(data)))
                if status == 302:
                    self.send_header("Location", stub.url + "/elsewhere")
                self.end_headers()
                self.wfile.write(data)

            do_GET = do_POST = respond

            def log_message(self, *_):
                """Keeps each request out of the test's output."""

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_port}"

    def __enter__(self):
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        return self

    def __exit__(self, *_):
        self.server.shutdown()
        self.server.server_close()

    def bodies(self, ending):
        return [body for _, path, body in self.requests if path.endswith(ending)]


def confirmed(token, kind="activity"):
    return 201, {"registration_token": token, "avro_json_strict": {"capability": "avro_json_strict_v1", "phase": kind}}


class ProtocolCases:
    """What a worker does with answers a healthy, current Server never gives."""

    @classmethod
    def setUpClass(cls):
        cls.directory = Path(cls.enterClassContext(tempfile.TemporaryDirectory()))
        generate(cls.language, cls.directory)
        cls.workers = {kind: cls.directory / getattr(cls.language, kind) for kind in ("activity", "workflow")}

    def run_worker(self, stub, kind="activity"):
        worker = Script(self.workers[kind], stub.url)
        self.addCleanup(worker.close)
        return worker

    def test_an_earlier_server_gets_a_clear_message(self):
        for kind in self.workers:
            with self.subTest(kind), Stub(lambda *_: (200, {"version": "3.73.0", "worker_protocol": {}})) as stub:
                worker = self.run_worker(stub, kind)
                self.assertEqual(1, worker.exit_code())
                self.assertIn(f"needs Durable Workflow Server 3.77.1 or later. {stub.url} runs 3.73.0.", worker.log())
                self.assertEqual(["/api/cluster/info"], [path for _, path, _ in stub.requests])

    def test_no_poll_without_the_strict_confirmation(self):
        def answer(path, _):
            return (200, Stub.INFO) if path.endswith("/info") else (
                201, {"registration_token": "a" * 32, "capabilities": ["avro_json_strict_v1"]})
        with Stub(answer) as stub:
            worker = self.run_worker(stub)
            self.assertEqual(1, worker.exit_code())
            self.assertIn("didn't confirm strict Avro JSON", worker.log())
            self.assertEqual([], stub.bodies("/poll"))

    def test_registering_again_waits_longer_each_time(self):
        tokens = iter(f"{number:032x}" for number in range(100))

        def answer(path, _):
            if path.endswith("/info"):
                return 200, Stub.INFO
            if path.endswith("/register"):
                return confirmed(next(tokens))
            if path.endswith("/poll"):
                return 200, {"task": None, "poll_status": "stale_worker_registration"}
            return 200, {}
        with Stub(answer) as stub:
            worker = self.run_worker(stub)
            until(lambda: len(stub.bodies("/register")) == 4, 40, worker.log)
            times = [at for at, path, _ in stub.requests if path.endswith("/register")]
            waits = [later - earlier for earlier, later in zip(times, times[1:])]
            for wait, least in zip(waits, (1, 2, 4)):
                self.assertGreaterEqual(wait, least, waits)
            # The process keeps its ID, and each poll carries the newest token.
            self.assertEqual(1, len({body["worker_id"] for body in stub.bodies("/register")}))
            self.assertEqual([f"{number:032x}" for number in range(3)],
                             [body["registration_token"] for body in stub.bodies("/poll")][:3])

    def test_a_lost_poll_answer_is_asked_for_again(self):
        def answer(path, _):
            if path.endswith("/info"):
                return 200, Stub.INFO
            if path.endswith("/register"):
                return confirmed("a" * 32)
            if path.endswith("/poll"):
                polls = len(stub.bodies("/poll"))
                time.sleep(0.2)
                return None if polls == 1 else (200, {"task": None, "poll_status": "empty"})
            return 200, {}
        with Stub(answer) as stub:
            worker = self.run_worker(stub)
            until(lambda: len(stub.bodies("/poll")) >= 3, 30, worker.log)
            first, second, third = [body["poll_request_id"] for body in stub.bodies("/poll")][:3]
            self.assertEqual(first, second)
            self.assertNotEqual(second, third)
            self.assertEqual(1, len(stub.bodies("/register")))

    def test_binary_avro_is_given_back_unread(self):
        task = {"task_id": "t1", "activity_attempt_id": "a1", "lease_owner": "w",
                "arguments": {"codec": "avro", "blob": "wwE="}}

        def answer(path, _):
            if path.endswith("/info"):
                return 200, Stub.INFO
            if path.endswith("/register"):
                return confirmed("a" * 32)
            return 200, {"task": task} if path.endswith("/poll") else {}
        with Stub(answer) as stub:
            worker = self.run_worker(stub)
            self.assertEqual(1, worker.exit_code())
            self.assertIn("binary Avro", worker.log())
            self.assertEqual([{"activity_attempt_id": "a1", "lease_owner": "w", "registration_token": "a" * 32}],
                             stub.bodies("/t1/release"))
            self.assertEqual([], stub.bodies("/admit"))

    def test_an_activity_never_starts_without_admission(self):
        text = {"durable_workflow.protocol.StringValue": {"string": "Ada"}}
        arguments = {"value": {"durable_workflow.protocol.ArrayValue": {"items": [{"value": text}]}}}
        task = {"task_id": "t1", "activity_attempt_id": "a1", "lease_owner": "w",
                "arguments": {"codec": "avro-json", "value": arguments}}

        def answer(path, _):
            if path.endswith("/info"):
                return 200, Stub.INFO
            if path.endswith("/register"):
                return confirmed("a" * 32)
            if path.endswith("/admit"):
                return 409, {"reason": "lease_expired"}
            if path.endswith("/poll"):
                return 200, {"task": task if len(stub.bodies("/poll")) == 1 else None, "poll_status": "empty"}
            return 200, {}
        ran = self.directory / "ran"
        script = with_handle(self.language, "activity", self.directory, "never", self.language.touch(ran))
        with Stub(answer) as stub:
            worker = Script(script, stub.url)
            self.addCleanup(worker.close)
            worker.wait_for("Not started: HTTP 409 lease_expired")
            self.assertFalse(ran.exists())
            self.assertEqual([], stub.bodies("/complete") + stub.bodies("/fail"))

    def test_the_client_refuses_a_result_in_external_storage(self):
        answer = (200, {"workflow_id": "w", "status": "completed", "is_terminal": True, "output": None,
                        "output_envelope": {"codec": "avro", "external_payload": {"uri": "s3://bucket/key"}}})
        with Stub(lambda *_: answer) as stub:
            result = subprocess.run([str(self.directory / self.language.client), "result", "w"], env=environment(stub.url),
                                    capture_output=True, text=True, timeout=30)
        self.assertEqual((1, ""), (result.returncode, result.stdout))
        self.assertIn("external payload storage", result.stderr)

    def test_the_token_stays_out_of_the_process_list(self):
        seen = []

        def answer(path, _):
            if path.endswith("/info"):
                seen.append(subprocess.run(["ps", "-eo", "args"], capture_output=True, text=True).stdout)
            return 200, {"version": "3.73.0"}
        with Stub(answer) as stub:
            worker = Script(self.workers["activity"], stub.url, DURABLE_WORKFLOW_AUTH_TOKEN="secret-in-argv")
            self.addCleanup(worker.close)
            self.assertEqual(1, worker.exit_code())
        own = [line for line in seen[0].splitlines() if str(self.directory) in line or line.startswith("curl ")]
        self.assertTrue(own)
        self.assertNotIn("secret-in-argv", "".join(own))

    def test_the_token_follows_no_redirect(self):
        with Stub(lambda path, _: (302, {}) if path.endswith("/info") else (200, {})) as stub:
            worker = self.run_worker(stub)
            worker.wait_for("Registering again in 1s: HTTP 302")
            self.assertEqual({"/api/cluster/info"}, {path for _, path, _ in stub.requests})


class BashProtocol(ProtocolCases, unittest.TestCase):
    language = Bash


class PythonProtocol(ProtocolCases, unittest.TestCase):
    language = Python


AVRO_JSON_SETTINGS = ("ACTIVITY_ARGUMENTS", "ACTIVITY_WORKER_INPUT", "STRICT_ACTIVITY_WORKERS",
                      "WORKFLOW_WORKER_INPUT", "WORKFLOW_TASK_RESPONSES", "STRICT_WORKFLOW_WORKERS",
                      "SIGNAL_INPUT", "UPDATE_INPUT", "MESSAGE_STREAM_INPUT")


def start_server(test, avro_json):
    """Runs a real Server with these Avro JSON settings until the test class ends, and returns its URL."""
    directory = Path(test.enterClassContext(tempfile.TemporaryDirectory()))
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    settings = {"DW_ACTIVITY_TASK_TIMEOUT": str(LEASE_SECONDS), "DW_CONFIG_HOME": str(directory / "config"),
                # A few events a page, so that short runs have several pages.
                "DW_HISTORY_PAGE_SIZE_DEFAULT": "3"}
    if avro_json != AVRO_JSON_SETTINGS:
        # server:start-dev has all of them on, so this needs the published Server.
        variables = {**settings, "DW_AUTH_TOKEN": TOKEN, "DW_BIND_ADDRESS": f"127.0.0.1:{port}",
                     **{f"DW_AVRO_JSON_{name}_ENABLED": "true" for name in avro_json}}
        command = ["docker", "run", "--rm", "--network=host",
                   *(f"--env={name}={value}" for name, value in variables.items()), OPTIONS.server_image]
    else:
        command = [OPTIONS.dw, "server:start-dev", f"--port={port}", f"--data-dir={directory / 'data'}"]
    log = test.enterClassContext((directory / "server.log").open("w"))
    server = subprocess.Popen(command, env={**os.environ, **settings}, stdout=log, stderr=log)
    test.addClassCleanup(server.wait)
    test.addClassCleanup(server.terminate)

    def listening():
        with contextlib.suppress(OSError), socket.create_connection(("127.0.0.1", port), 1):
            return True
        return server.poll() is not None
    until(listening, 120, lambda: "the Server didn't start")
    if server.poll() is not None:
        raise AssertionError((directory / "server.log").read_text())
    return f"http://127.0.0.1:{port}"


class Settings(unittest.TestCase):
    """Real Servers with the Avro JSON settings off, as they are by default, or partly on."""

    ACTIVITY, WORKFLOW = AVRO_JSON_SETTINGS[:3], AVRO_JSON_SETTINGS[3:6]

    @classmethod
    def setUpClass(cls):
        if not OPTIONS.server_image:
            raise unittest.SkipTest("needs --server-image")
        os.umask(0o022)
        cls.directory = Path(cls.enterClassContext(tempfile.TemporaryDirectory()))
        for language in LANGUAGES:
            generate(language, cls.directory)

    def refusals(self, url, kind):
        for language in LANGUAGES:
            worker = Script(self.directory / getattr(language, kind), url)
            self.addCleanup(worker.close)
            self.assertEqual(1, worker.exit_code(), worker.log())
            yield worker.log()

    def test_a_worker_names_exactly_the_settings_that_are_missing(self):
        # A Server doesn't start with a setting whose prerequisites are off.
        for on in ((), self.ACTIVITY[:1], self.ACTIVITY[1:2], self.ACTIVITY[:2], self.ACTIVITY,
                   self.WORKFLOW[:1], self.WORKFLOW[:2], self.WORKFLOW):
            url = start_server(type(self), on)
            for kind, needed in (("activity", self.ACTIVITY), ("workflow", self.WORKFLOW)):
                missing = [f"DW_AVRO_JSON_{name}_ENABLED=true" for name in needed if name not in on]
                if missing:
                    with self.subTest(on=on, kind=kind):
                        for log in self.refusals(url, kind):
                            self.assertIn(f"settings for {kind} workers aren't all on.", log)
                            self.assertEqual(missing, re.findall(r"DW_\S+", log))

    def test_a_client_names_exactly_the_setting_that_is_missing(self):
        sends = {"SIGNAL_INPUT": ("signal", "go", "[1]"), "UPDATE_INPUT": ("update", "set", "[1]"),
                 "MESSAGE_STREAM_INPUT": ("message", "inbox", "1")}
        for on in ((), *((name,) for name in sends)):
            url = start_server(type(self), on)
            for language in LANGUAGES:
                def run(*arguments):
                    return subprocess.run([str(self.directory / language.client), *arguments], env=environment(url),
                                          capture_output=True, text=True, timeout=60)
                self.assertEqual(0, run("start", language.lang).returncode)
                for name, (command, *arguments) in sends.items():
                    with self.subTest(on=on, language=language.lang, command=command):
                        result = run(command, language.lang, *arguments)
                        missing = [] if name in on else [f"DW_AVRO_JSON_{name}_ENABLED=true"]
                        self.assertEqual(missing, re.findall(r"DW_\S+=true", result.stderr), result.stderr)
                        # No worker declared the update, so it's refused either way.
                        self.assertEqual(name not in on or command == "update", result.returncode != 0)


    def test_a_waiting_worker_says_how_its_signal_can_arrive(self):
        url = start_server(type(self), self.WORKFLOW)
        for language in LANGUAGES:
            with self.subTest(language=language.lang):
                queue = f"signal-{language.lang}"
                directory = self.directory / queue
                generate(language, directory, queue=queue)
                worker = Script(with_handle(language, "workflow", directory, "waits", language.any_step), url)
                self.addCleanup(worker.close)

                def client(*arguments):
                    return subprocess.run([str(directory / language.client), *arguments], env=environment(url),
                                          capture_output=True, text=True, timeout=60)
                self.assertEqual(0, client("start", queue, '[[{"signal": "go"}, {"signal": "go"}]]').returncode)
                advice = "dw workflow:signal WORKFLOW_ID NAME --input='[true]'"
                worker.wait_for("DW_AVRO_JSON_SIGNAL_INPUT_ENABLED=true")
                self.assertIn(advice, worker.log())
                self.assertIn(advice, client("signal", queue, "go", "[1]").stderr)
                # The advice works on this Server, without a restart.
                for value in ("[1]", "[2]"):
                    sent = subprocess.run([OPTIONS.dw, "workflow:signal", queue, "go", f"--input={value}",
                                           f"--server={url}", f"--token={TOKEN}"],
                                          capture_output=True, text=True, timeout=60)
                    self.assertEqual(0, sent.returncode, sent.stderr + sent.stdout)
                result = client("result", queue)
                self.assertEqual([[1], [2]], json.loads(result.stdout), result.stderr)
                self.assertEqual(1, worker.log().count(advice))


class DevelopmentServer(unittest.TestCase):
    """What works on server:start-dev must work on the published Server of the same version."""

    # Local scripts from dw scaffold need these. A worker sees no difference
    # unless it asks for Avro JSON, which no SDK does by itself.
    ON_PURPOSE = {
        "capabilities": {"avro_json_activity_worker_input_v1", "avro_json_workflow_worker_input_v1",
                         "avro_json_signal_input_v1", "avro_json_update_input_v1", "avro_json_message_stream_input_v1"},
        "server_capabilities": {"avro_json_activity_arguments_v1", "avro_json_activity_arguments_v2",
                                "avro_json_workflow_task_responses_v1", "avro_json_workflow_task_responses_v2"},
    }

    def setUp(self):
        if not OPTIONS.server_image:
            self.skipTest("needs --server-image")
        self.maxDiff = None

    def cluster_info(self, avro_json):
        request = urllib.request.Request(start_server(type(self), avro_json) + "/api/cluster/info",
                                         headers={"Authorization": f"Bearer {TOKEN}"})
        with urllib.request.urlopen(request, timeout=30) as response:
            info = json.load(response)
        # These two differ on every Server, or follow from the capabilities.
        del info["server_id"], info["worker_protocol"]["answer_capabilities_digest"]
        return info

    def test_it_offers_the_same_as_the_published_server(self):
        development, published = self.cluster_info(AVRO_JSON_SETTINGS), self.cluster_info(())
        protocol = development["worker_protocol"]
        for name, members in (("capabilities", development["capabilities"]),
                              ("server_capabilities", protocol["server_capabilities"]),
                              ("server_capabilities", protocol["answer_capabilities"])):
            for capability in self.ON_PURPOSE[name]:
                self.assertIn(capability, members)
                del members[capability]
        self.assertEqual(published, development)


class EndToEndCases:
    """Every template against a real Server."""

    @classmethod
    def setUpClass(cls):
        os.umask(0o022)
        cls.directory = Path(cls.enterClassContext(tempfile.TemporaryDirectory()))
        generate(cls.language, cls.directory)
        cls.url = start_server(cls, AVRO_JSON_SETTINGS)

    @classmethod
    def api(cls, method, path, body=None, worker=False):
        headers = {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"}
        headers |= {"X-Durable-Workflow-Protocol-Version": "1.20"} if worker else {
            "X-Durable-Workflow-Control-Plane-Version": "2"}
        request = urllib.request.Request(cls.url + "/api" + path, method=method, headers=headers,
                                         data=None if body is None else json.dumps(body).encode())
        with urllib.request.urlopen(request, timeout=30) as response:
            return json.load(response)

    def worker(self, name, **extra):
        worker = Script(self.directory / name, self.url, **extra)
        self.addCleanup(worker.close)
        worker.wait_for("Registered ")
        return worker

    def edited(self, kind, name, body):
        with_handle(self.language, kind, self.directory, name, body)
        return self.worker(name)

    def client(self, *arguments, code=0, **extra):
        result = subprocess.run([str(self.directory / self.language.client), *arguments], env=environment(self.url, **extra),
                                capture_output=True, text=True, timeout=120)
        self.assertEqual(code, result.returncode, result.stderr + "\n" + result.stdout)
        return result

    def events(self, workflow):
        run = self.api("GET", f"/workflows/{workflow}")["run_id"]
        return self.api("GET", f"/workflows/{workflow}/runs/{run}/history?page_size=200")["events"]

    def kinds(self, workflow):
        return [event["event_type"] for event in self.events(workflow)]

    def test_the_templates_work_as_generated(self):
        self.worker(self.language.activity)
        self.worker(self.language.workflow)
        self.client("start", "hello", '["Ada"]')
        self.assertEqual('"Hello, Ada!"\n', self.client("result", "hello").stdout)
        workers = self.api("GET", "/workers")["workers"]
        self.assertEqual({"other"}, {worker["runtime"] for worker in workers})
        self.assertEqual(len(workers), len({worker["worker_id"] for worker in workers}))
        self.assertIn("instance_already_started", self.client("start", "hello", "[]", code=1).stderr)

    def start_edited(self):
        return (self.edited("activity", "actions", self.language.actions),
                self.edited("workflow", "steps", self.language.steps))

    def test_values_keep_their_types_and_order_between_steps(self):
        self.edited("activity", "actions", self.language.actions)
        self.edited("workflow", "relay", self.language.relay)
        self.client("start", "types")
        self.assertEqual('[7,7.0,true,1,[],{},"AP8=",{"$type":"bytes","base64":"AP8="},9007199254740993,{"z":1,"a":2}]',
                         json.loads(self.client("result", "types").stdout))

    def start_steps(self, workflow, *steps):
        self.client("start", workflow, json.dumps([steps]))

    def wait_for_event(self, workflow, kind, count=1):
        until(lambda: self.kinds(workflow).count(kind) == count, 60, lambda: str(self.kinds(workflow)))

    def test_signal_and_time_steps(self):
        self.edited("activity", "actions", self.language.actions)
        killed = self.edited("workflow", "any_step", self.language.any_step)
        self.start_steps("waits", {"activity": "greet", "arguments": [{"do": "sleep", "seconds": 3}]},
                         {"signal": "go"}, {"signal": "go", "timeout_seconds": 60}, {"sleep_seconds": 1},
                         {"signal": "go", "timeout_seconds": 1}, {"signal": "later", "timeout_seconds": 600},
                         {"signal": "bare"})
        # Before their steps, in this order, and one that no step waits for.
        self.wait_for_event("waits", "ActivityScheduled")
        for name, arguments in (("go", "[true]"), ("other", "[0]"), ("go", '[2.0, {"z": 1, "a": 2}]')):
            self.client("signal", "waits", name, arguments)
        self.wait_for_event("waits", "SignalWaitOpened", 4)
        # A new worker continues the same wait.
        os.killpg(killed.process.pid, signal.SIGKILL)
        self.worker("any_step")
        self.client("signal", "waits", "other", "[0]")
        self.client("signal", "waits", "later", '["now"]')
        self.wait_for_event("waits", "SignalWaitOpened", 5)
        self.client("signal", "waits", "bare")
        self.assertEqual(["slept", [True], [2.0, {"z": 1, "a": 2}], None, None, ["now"], []],
                         json.loads(self.client("result", "waits").stdout))
        # The pause and the wait that ran out. The other waits got their signal first.
        self.assertEqual(2, self.kinds("waits").count("TimerFired"))

    def test_an_invalid_step_keeps_the_run_open(self):
        worker = self.edited("workflow", "any_step", self.language.any_step)
        for workflow, step, message in (
                ("refused", {"signal": "go", "timeout_seconds": -1}, "The Server refused the step: HTTP 422"),
                ("unknown", {"wait": 1}, "one step: activity, signal, sleep_seconds, complete or fail")):
            with self.subTest(workflow):
                self.start_steps(workflow, {"sleep_seconds": 0}, step)
                worker.wait_for(message)
                # The run stays open for a corrected script, or until somebody cancels it.
                self.cancel(workflow)
                self.assert_cancelled(workflow)

    def cancel(self, workflow):
        run = self.api("GET", f"/workflows/{workflow}")["run_id"]
        self.api("POST", f"/workflows/{workflow}/runs/{run}/cancel", {"cleanup_timeout_seconds": 300})

    def assert_cancelled(self, workflow):
        self.assertIn(f"{workflow} cancelled", self.client("result", workflow, code=1).stderr)
        closed = self.events(workflow)[-1]
        self.assertEqual(("WorkflowCancelled", "completed"),
                         (closed["event_type"], closed["payload"]["cancellation_cleanup"]["outcome"]))

    def test_a_cancellation_request_ends_the_run_at_every_step(self):
        self.edited("activity", "actions", self.language.actions)
        self.edited("workflow", "any_step", self.language.any_step)
        sleep = {"activity": "greet", "arguments": [{"do": "sleep", "seconds": 4}]}
        for workflow, event, step in (
                ("at-signal", "SignalWaitOpened", {"signal": "go"}),
                ("at-timeout", "SignalWaitOpened", {"signal": "go", "timeout_seconds": 600}),
                ("at-time", "TimerScheduled", {"sleep_seconds": 600}),
                ("at-activity", "ActivityStarted", sleep)):
            with self.subTest(workflow):
                self.start_steps(workflow, {"sleep_seconds": 0}, step)
                self.wait_for_event(workflow, event, 2 if event == "TimerScheduled" else 1)
                self.cancel(workflow)
                self.assert_cancelled(workflow)

    def test_a_cancellation_before_a_worker_and_between_steps(self):
        # No worker has the first run, so it closes at once.
        self.start_steps("before", {"signal": "go"})
        self.cancel("before")
        self.assertIn("before cancelled", self.client("result", "before", code=1).stderr)
        # The second one is cancelled while handle() chooses the step after the signal.
        worker = self.edited("workflow", "slow", self.language.slow)
        self.start_steps("during")
        self.wait_for_event("during", "SignalWaitOpened")
        self.client("signal", "during", "go")
        time.sleep(1)
        self.cancel("during")
        self.assert_cancelled("during")
        self.assertIn("The step wasn't recorded", worker.log())

    def test_long_runs_and_large_results(self):
        self.start_edited()
        steps = [{"do": "echo", "value": number} for number in range(6)] + [{"do": "large"}]
        self.client("start", "long", json.dumps([steps]))
        result = json.loads(self.client("result", "long").stdout)
        self.assertEqual([*range(6), "x" * 1000000], result)

    def test_failures_carry_their_message(self):
        self.start_edited()
        for number, (do, message) in enumerate((("decline", "card declined"), ("invalid", self.language.invalid))):
            once = {"opt": {"retry_policy": {"max_attempts": 1}}} if do == "invalid" else {}
            self.client("start", f"fails-{number}", json.dumps([[{"do": do, **once}]]))
            self.assertIn(message, self.client("result", f"fails-{number}", code=1).stderr)
            self.assertEqual(1, self.kinds(f"fails-{number}").count("ActivityStarted"))

    def test_an_activity_is_tried_until_it_succeeds(self):
        self.start_edited()
        self.client("start", "flaky", json.dumps([[{"do": "flaky", "until": int(time.time()) + 8}]]))
        self.assertEqual(["connected"], json.loads(self.client("result", "flaky").stdout))
        self.assertGreater(self.kinds("flaky").count("ActivityStarted"), 1)

    def test_a_corrected_workflow_script_continues(self):
        broken = self.edited("workflow", "broken", self.language.broken)
        self.client("start", "corrected", "[[]]")
        broken.wait_for(self.language.broken_message)
        broken.close()
        self.edited("workflow", "steps", self.language.steps)
        self.assertEqual("[]", self.client("result", "corrected").stdout.strip())

    def test_changed_steps_stop_an_open_run(self):
        self.edited("activity", "actions", self.language.actions)
        old = self.edited("workflow", "old", self.language.two_steps)
        self.client("start", "changed")
        self.wait_for_event("changed", "SignalWaitOpened")
        old.close()
        # The new file has another step before the two that the run knows.
        new = self.edited("workflow", "new", self.language.three_steps)
        self.client("signal", "changed", "go", "[true]")
        new.wait_for(self.language.changed_message)
        new.wait_for("Put the old steps back and restart this script.")
        self.assertEqual(1, self.kinds("changed").count("ActivityScheduled"))
        new.close()
        self.worker("old")
        self.assertEqual([1, [True]], json.loads(self.client("result", "changed").stdout))
        self.assertEqual(1, self.kinds("changed").count("ActivityScheduled"))

    def test_a_worker_killed_mid_activity(self):
        killed, _ = self.start_edited()
        self.client("start", "retried", json.dumps([[{"do": "sleep", "seconds": 5,
                                                      "opt": {"retry_policy": {"max_attempts": 2}}}]]))
        killed.wait_for("attempt 1.")
        # Not reaped here, as in a container whose first process never does. The
        # dead worker's claim must still lapse.
        os.kill(killed.process.pid, signal.SIGKILL)
        self.worker("actions")
        self.assertEqual(["slept"], json.loads(self.client("result", "retried").stdout))
        self.assertEqual(2, self.kinds("retried").count("ActivityStarted"))

    def test_the_generated_workflow_survives_a_killed_worker(self):
        killed = self.edited("activity", "actions", self.language.actions)
        self.worker(self.language.workflow)
        self.client("start", "survives", '[{"do": "sleep", "seconds": 5}]')
        killed.wait_for("attempt 1.")
        os.kill(killed.process.pid, signal.SIGKILL)
        self.worker("actions")
        self.assertEqual("slept", json.loads(self.client("result", "survives").stdout))
        self.assertEqual(2, self.kinds("survives").count("ActivityStarted"))

    def test_a_worker_killed_mid_activity_that_must_not_run_twice(self):
        killed, _ = self.start_edited()
        self.client("start", "once", json.dumps([[{"do": "sleep", "seconds": 5,
                                                   "opt": {"retry_policy": {"max_attempts": 1}}}]]))
        killed.wait_for("attempt 1.")
        os.kill(killed.process.pid, signal.SIGKILL)
        self.worker("actions")
        self.client("result", "once", code=1)
        self.assertEqual(1, self.kinds("once").count("ActivityStarted"))

    def test_an_activity_can_outlast_its_lease(self):
        activity, _ = self.start_edited()
        self.client("start", "outlasts", json.dumps([[{"do": "sleep", "seconds": LEASE_SECONDS + 10}]]))
        self.assertEqual(["slept"], json.loads(self.client("result", "outlasts").stdout))
        self.assertEqual(1, self.kinds("outlasts").count("ActivityStarted"))
        self.assertNotIn("ActivityHeartbeatRecorded", self.kinds("outlasts"))
        self.assertEqual(1, activity.log().count("Registered "), activity.log())

    def test_a_heartbeat_timeout_is_kept(self):
        self.start_edited()
        self.client("start", "beats", json.dumps([[{"do": "sleep", "seconds": 14, "opt": {"heartbeat_timeout": 10}}]]))
        self.assertEqual(["slept"], json.loads(self.client("result", "beats").stdout))
        self.assertIn("ActivityHeartbeatRecorded", self.kinds("beats"))

    def test_a_stopped_worker_finishes_its_activity(self):
        for name, stop in (("term", lambda pid: os.kill(pid, signal.SIGTERM)),
                           # Ctrl+C reaches the whole process group.
                           ("interrupt", lambda pid: os.killpg(pid, signal.SIGINT))):
            with self.subTest(name):
                activity, workflow = self.start_edited()
                self.client("start", name, json.dumps([[{"do": "sleep", "seconds": 4}]]))
                activity.wait_for("attempt 1.")
                stop(activity.process.pid)
                self.assertEqual(0, activity.exit_code())
                self.assertIn("Completed.", activity.log())
                self.assertEqual(["slept"], json.loads(self.client("result", name).stdout))
                self.assertNotIn(re.search(r"Registered (\S+)", activity.log())[1],
                                 [worker["worker_id"] for worker in self.api("GET", "/workers")["workers"]])
                workflow.close()

    def test_the_client_sends_avro_json(self):
        # A type of its own, whose worker declares an update and takes no task.
        self.api("POST", "/worker/register", worker=True, body={
            "worker_id": "declares", "task_queue": "client", "runtime": "other",
            "supported_workflow_types": ["orders"], "supported_activity_types": [], "capabilities": ["workflow_updates"],
            "workflow_command_contracts": {"orders": {
                "signals": ["go"], "updates": ["set"], "update_validators": [],
                "update_contracts": [{"name": "set", "parameters": [{"name": "limit", "type": "int"}]}]}},
            "capability_manifest": {name: {"supported": False, "minimum_protocol_version": "1.18"}
                                    for name in ("local_activities", "worker_sessions", "sticky_execution")}})
        generate(self.language, self.directory / "orders", workflow="orders", queue="client")
        client = self.directory / "orders" / self.language.client

        def run(*arguments, code=0, **extra):
            result = subprocess.run([str(client), *arguments], env=environment(self.url, **extra),
                                    capture_output=True, text=True, timeout=60)
            self.assertEqual(code, result.returncode, result.stderr)
            return result.stdout + result.stderr
        workflow = "order:1"
        run("start", workflow, "[]")
        self.assertIn("Signal", run("signal", workflow, "go", '[7.0, {"z": 1, "a": 2}]', REQUEST_ID="s1"))
        run("signal", workflow, "go", '[7.0, {"z": 1, "a": 2}]', REQUEST_ID="s1")
        update = run("update", workflow, "set", "[5]", REQUEST_ID="u1")
        self.assertEqual(update, run("update", workflow, "set", "[5]", REQUEST_ID="u1"))
        self.assertIn("Message 1.", run("message", workflow, "inbox", '{"text": "hi"}', REQUEST_ID="m1"))
        self.assertIn("Message 1.", run("message", workflow, "inbox", '{"text": "hi"}', REQUEST_ID="m1"))
        self.assertIn("message_identity_conflict",
                      run("message", workflow, "inbox", '{"text": "other"}', REQUEST_ID="m1", code=1))
        kinds = self.kinds(workflow)
        self.assertEqual(2, kinds.count("SignalReceived"), kinds)  # one signal and one stream message
        self.assertEqual(1, kinds.count("UpdateAccepted"), kinds)
        for arguments, message in ((("start", "x", "{}"), "must be a JSON array"),
                                   (("start", "x", '[{"$type":"bytes","base64":""}]'), "bytes"),
                                   (("signal", workflow, "go", "{}"), "must be a JSON array")):
            self.assertIn(message, run(*arguments, code=2))
        self.assertIn(f"./{self.language.client} start", run(code=2))


class BashEndToEnd(EndToEndCases, unittest.TestCase):
    language = Bash


class PythonEndToEnd(EndToEndCases, unittest.TestCase):
    language = Python

    def test_a_bash_workflow_uses_a_python_activity(self):
        generate(Bash, self.directory)
        self.edited("activity", "actions", Python.actions)
        with_handle(Bash, "workflow", self.directory, "relay", Bash.relay)
        self.worker("relay")
        self.client("start", "mixed")
        # The Python activity checks the values that came back through bash.
        self.assertIn('"AP8=",{"$type":"bytes","base64":"AP8="},9007199254740993,{"z":1,"a":2}]',
                      json.loads(self.client("result", "mixed").stdout))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--dw", required=True, type=Path)
    parser.add_argument("--server-image")
    options, rest = parser.parse_known_args()
    OPTIONS.dw = str(options.dw.resolve(strict=True))
    OPTIONS.server_image = options.server_image
    for tool in ("bash", "curl", "jq", "python3", "shellcheck"):
        if not shutil.which(tool):
            sys.exit(f"{tool} is required")
    unittest.main(argv=[sys.argv[0], *rest])


if __name__ == "__main__":
    main()
