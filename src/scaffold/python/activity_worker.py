#!/usr/bin/env python3
# Runs the activity {{comment_type}}. Edit handle(), then start this script.
#
#   dw server:start-dev      # in another terminal, for a local Server
#   ./{{file}}
#
# Needs Durable Workflow Server {{server}} or later, and Python 3.9 or later with
# nothing installed. Set DURABLE_WORKFLOW_SERVER_URL, DURABLE_WORKFLOW_AUTH_TOKEN
# and DURABLE_WORKFLOW_NAMESPACE to connect to a Server other than the local one.
# That Server needs these settings, which are off by default:
#
#   DW_AVRO_JSON_ACTIVITY_ARGUMENTS_ENABLED=true
#   DW_AVRO_JSON_ACTIVITY_WORKER_INPUT_ENABLED=true
#   DW_AVRO_JSON_STRICT_ACTIVITY_WORKERS_ENABLED=true
#
# Retries: the workflow that starts the activity decides them, not this worker.
# Without a retry policy an activity gets ONE attempt. If this worker is killed
# halfway, the activity fails unless its workflow allowed another attempt.
# With more than one attempt, handle() can run twice, so make it safe to repeat.
#
# Start more copies to run more activities at once. Each copy runs one.
import threading
import traceback

from avro_json import Worker, arguments_of, call, die, envelope, has_binary, log, persist, problem

TYPE = "{{type}}"
QUEUE = "{{queue}}"


def handle(name):
    """Gets the activity's arguments and returns its result: None, a bool, int,
    float, str or bytes, or a list or dict of them. An exception fails the
    activity, and its text becomes the message."""
    return f"Hello, {name}!"


# --- Nothing to edit below ---------------------------------------------------

def do_task(worker, task):
    path = f"/worker/activity-tasks/{task['task_id']}"
    fence = {"activity_attempt_id": task["activity_attempt_id"], "lease_owner": task["lease_owner"],
             "registration_token": worker.token}
    try:
        if has_binary(task):
            raise ValueError("the Server sent binary Avro")
        arguments = arguments_of(task)
    except (ValueError, LookupError) as error:
        persist("POST", f"{path}/release", fence)
        die(f"Can't read the arguments: {error}. The task is back in its queue.")

    # The attempt counts from here on. Never run handle() without this answer.
    status, admitted = persist("POST", f"{path}/admit", fence)
    if status != 200:
        log(f"Not started: {problem(status, admitted)}")
        return
    log(f"Started {admitted['activity_attempt_id']}, attempt {admitted['attempt_number']}.")

    done = threading.Event()
    beats = bool((admitted.get("deadlines") or {}).get("heartbeat"))
    threading.Thread(target=keep_lease, args=(worker, path, fence, beats, done), daemon=True).start()
    try:
        result = envelope(handle(*arguments))
    except (Exception, SystemExit) as error:
        traceback.print_exc()
        fail(path, fence, str(error) or type(error).__name__, type(error).__name__)
        return
    finally:
        done.set()
    status, answer = persist("POST", f"{path}/complete", {**fence, "result": result})
    if status == 200:
        log("Completed.")
    elif status in (400, 413, 422):
        fail(path, fence, f"The Server refused the result: {problem(status, answer)}", "ResultRefused")
    else:
        log(f"The result wasn't recorded: {problem(status, answer)}")


def fail(path, fence, message, kind):
    log(f"Failed: {message}")
    status, answer = persist("POST", f"{path}/fail", {**fence, "failure": {"message": message[-2000:], "type": kind}})
    if status != 200:
        log(f"The failure wasn't recorded: {problem(status, answer)}")


def keep_lease(worker, path, fence, beats, done):
    """Keeps this worker's claim on the activity while handle() runs. A killed
    worker stops claiming it, so the Server can give it to another one."""
    while not done.wait(5):
        worker.heartbeat()
        status, answer = call("POST", f"{path}/renew-lease", fence)
        # Heartbeats go into the workflow's history, so send them only when the
        # workflow set a heartbeat timeout.
        if beats:
            status, answer = call("POST", f"{path}/heartbeat", fence)
        if status != 200 and not done.is_set():
            log(f"The activity's lease wasn't renewed: {problem(status, answer)}")


if __name__ == "__main__":
    Worker("activity", TYPE, QUEUE).run(do_task)
