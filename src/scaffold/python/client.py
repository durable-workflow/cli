#!/usr/bin/env python3
"""Starts a workflow, sends to it, and reads its result.

  ./{{file}} start   <workflow-id> '["Ada"]'
  ./{{file}} result  <workflow-id>
  ./{{file}} signal  <workflow-id> <name> '[true]'
  ./{{file}} update  <workflow-id> <name> '[5]'
  ./{{file}} message <workflow-id> <stream> '{"text": "hi"}'

start, signal and update take a JSON array of arguments. message takes one value.
Your own code can also import this file and call the functions below. They take
and return Python values, including bytes.

Needs Durable Workflow Server {{server}} or later, and Python 3.9 or later with
nothing installed. Set DURABLE_WORKFLOW_SERVER_URL, DURABLE_WORKFLOW_AUTH_TOKEN
and DURABLE_WORKFLOW_NAMESPACE to connect to a Server other than the local one.
start and result work on any such Server. The other commands each need a setting,
which is off by default:

  signal    DW_AVRO_JSON_SIGNAL_INPUT_ENABLED=true
  update    DW_AVRO_JSON_UPDATE_INPUT_ENABLED=true
  message   DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED=true
"""
import base64
import json
import os
import sys
import time
import uuid
from urllib.parse import quote

from avro_json import call, envelope, log, persist, problem, unavailable

TYPE = "{{type}}"
QUEUE = "{{queue}}"


class Refused(Exception):
    pass


def start(workflow_id, arguments):
    """Starts the workflow. The arguments travel as plain JSON, so they can't hold
    bytes, and an empty dict reaches the workflow as an empty list."""
    status, answer = persist("POST", "/workflows", {
        "workflow_id": workflow_id, "workflow_type": TYPE, "task_queue": QUEUE, "input": list(arguments)})
    return accepted(status, answer, "the same workflow ID")


def result(workflow_id):
    """Waits for the workflow to close and returns its result. The Server shows
    the keys of a map sorted here, whatever order the workflow wrote them in."""
    waited = 0
    while True:
        status, answer = persist("GET", f"/workflows/{quote(workflow_id, safe='')}")
        if status != 200:
            raise Refused(problem(status, answer))
        if answer.get("is_terminal"):
            break
        waited += 1
        if waited == 5:
            log("The workflow is still open. Do its workers run? "
                f"This says what it waits for: dw debug workflow {workflow_id}")
        time.sleep(1)
    if answer["status"] != "completed":
        reason = (answer.get("failure") or {}).get("message") or answer.get("closed_reason")
        raise Refused(f"{workflow_id} {answer['status']}: {reason}")
    # A large result can live in external storage, as binary Avro.
    if "blob" not in (answer.get("output_envelope") or {"blob": None}):
        raise Refused("The result is in external payload storage. Read it with an SDK.")
    return from_display(answer.get("output"))


# The Server applies a signal, update or message only once for each request ID.
# To repeat one safely, pass the same ID.

def signal(workflow_id, name, arguments, request_id=None):
    return send(workflow_id, f"signal/{quote(name, safe='')}", "request_id", request_id, list(arguments),
                "avro_json_signal_input_v1", "DW_AVRO_JSON_SIGNAL_INPUT_ENABLED",
                " Or send this signal with: dw workflow:signal WORKFLOW_ID NAME --input='[true]'")


def update(workflow_id, name, arguments, request_id=None):
    return send(workflow_id, f"update/{quote(name, safe='')}", "request_id", request_id, list(arguments),
                "avro_json_update_input_v1", "DW_AVRO_JSON_UPDATE_INPUT_ENABLED")


def message(workflow_id, stream, value, message_id=None):
    return send(workflow_id, f"message-streams/{quote(stream, safe='')}/messages", "message_id", message_id, value,
                "avro_json_message_stream_input_v1", "DW_AVRO_JSON_MESSAGE_STREAM_INPUT_ENABLED")


def send(workflow_id, path, id_field, request_id, value, capability, setting, instead=""):
    request_id = request_id or uuid.uuid4().hex
    status, answer = persist("POST", f"/workflows/{quote(workflow_id, safe='')}/{path}",
                             {id_field: request_id, "input": envelope(value)})
    if 400 <= status < 500:
        found, info = call("GET", "/cluster/info")
        if found == 200 and capability not in (info.get("capabilities") or {}):
            raise Refused(f"{problem(status, answer)}. The Server doesn't accept Avro JSON here. "
                          f"Start it with {setting}=true.{instead}")
    return accepted(status, answer, f"REQUEST_ID={request_id}")


def accepted(status, answer, how):
    if unavailable(status):
        raise Refused(f"{problem(status, answer)}. It may have arrived. To repeat it safely, use {how}.")
    if status >= 300:
        raise Refused(problem(status, answer))
    return answer


def from_display(value):
    """The Server shows bytes, and maps that JSON can't tell from a list, as
    {"$type": ...}. This turns them back into Python values."""
    if isinstance(value, list):
        return [from_display(item) for item in value]
    if not isinstance(value, dict):
        return value
    if value.get("$type") == "bytes" and "base64" in value:
        return base64.b64decode(value["base64"])
    if value.get("$type") == "map" and "entries" in value:
        return {entry["key"]: from_display(entry["value"]) for entry in value["entries"]}
    return {key: from_display(item) for key, item in value.items()}


def main(arguments):
    command, workflow_id, name, text = (arguments + [None] * 4)[:4]
    request_id = os.environ.get("REQUEST_ID")
    shape = (command, len(arguments))
    if shape in (("start", 2), ("start", 3)):
        answer = start(workflow_id, read(name))
        print(f"Started {answer['workflow_id']}, run {answer['run_id']}.")
    elif shape == ("result", 2):
        print(json.dumps(result(workflow_id), indent=2, ensure_ascii=False, default=to_display))
    elif shape in (("signal", 3), ("signal", 4)):
        print(f"Signal {signal(workflow_id, name, read(text), request_id)['outcome']}.")
    elif shape in (("update", 3), ("update", 4)):
        answer = update(workflow_id, name, read(text), request_id)
        print(f"Update {answer['update_id']} {answer['update_status']}.")
    elif shape == ("message", 4):
        print(f"Message {message(workflow_id, name, from_display(json.loads(text)), request_id)['position']}.")
    else:
        raise ValueError("\n".join(line.strip() for line in __doc__.splitlines() if line.startswith("  ./")))


def read(text):
    """A JSON array of arguments. Bytes are {"$type": "bytes", "base64": "AP8="}."""
    arguments = from_display(json.loads(text or "[]"))
    if not isinstance(arguments, list):
        raise ValueError("the arguments must be a JSON array")
    return arguments


def to_display(value):
    return {"$type": "bytes", "base64": base64.b64encode(value).decode()}


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except Refused as error:
        sys.exit(str(error))
    except (ValueError, TypeError) as error:
        print(error, file=sys.stderr)
        sys.exit(2)
