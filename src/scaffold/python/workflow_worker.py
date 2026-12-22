#!/usr/bin/env python3
# Runs the workflow {{comment_type}}. Edit handle(), then start this script.
#
#   dw server:start-dev      # in another terminal, for a local Server
#   ./{{file}}
#
# Needs Durable Workflow Server {{server}} or later, and Python 3.9 or later with
# nothing installed. Set DURABLE_WORKFLOW_SERVER_URL, DURABLE_WORKFLOW_AUTH_TOKEN
# and DURABLE_WORKFLOW_NAMESPACE to connect to a Server other than the local one.
# That Server needs its Avro JSON settings on. This script names any it misses.
#
# This worker doesn't replay workflow code as an SDK does. Each time an activity
# finishes, it calls handle() with the results so far, and handle() names the
# next step. That suits a fixed series of activities. For signals, timers,
# parallel steps, child workflows or versioned changes, use an SDK.
import time
import traceback

from avro_json import Worker, arguments_of, envelope, has_binary, log, open_envelope, persist, problem

TYPE = "{{type}}"
QUEUE = "{{queue}}"


def handle(arguments, results):
    """Gets the workflow's arguments and the results of its finished activities,
    oldest first. Returns the next step:

      {"activity": "name", "arguments": [...]}   run an activity
      {"complete": value}                        finish with this result
      {"fail": "message"}                        fail the workflow

    An activity gets ONE attempt unless its step allows more, for example with
      "retry_policy": {"max_attempts": 3, "backoff_seconds": [1, 10]}
    Don't allow more for work that must not happen twice, such as a payment.
    When an activity fails for good, the workflow fails with its message.

    Decide only from the arguments and results, and finish within seconds. Leave
    the real work, such as HTTP requests, to activities. handle() can run again
    for the same step.
    """
    if not results:
        return {"activity": "greet", "arguments": arguments}
    return {"complete": results[0]}


# --- Nothing to edit below ---------------------------------------------------

FAILED = ("ActivityFailed", "ActivityTimedOut", "ActivityCancelled")


def do_task(worker, task):
    path = f"/worker/workflow-tasks/{task['task_id']}"
    fence = {"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"],
             "registration_token": worker.token}
    try:
        events = history(path, fence, task)
        results = [open_envelope(event["payload"].get("result"))
                   for event in events if event["event_type"] == "ActivityCompleted"]
        failed = [event for event in events if event["event_type"] in FAILED]
        scheduled = [event for event in events if event["event_type"] == "ActivityScheduled"]
        if len(scheduled) > len(results) + len(failed):
            # Something else woke the workflow while its activity runs, such as a signal.
            status, answer = persist("POST", f"{path}/fail", {**fence, "failure": {
                "type": "WorkflowTaskWaitingForHistory", "message": "Waiting for the activity to finish."}})
            if status != 200:
                log(f"Not recorded: {problem(status, answer)}")
            return
        if failed:
            payload = failed[0]["payload"]
            step = {"fail": payload.get("message") or (payload.get("exception") or {}).get("message")
                    or failed[0]["event_type"]}
        else:
            step = handle(arguments_of(task), results)
        command = command_for(step)
    except (Exception, SystemExit) as error:
        # The workflow keeps its place, and the Server offers the task again, so
        # a corrected script picks it up.
        traceback.print_exc()
        retry_task(path, fence, task, f"{type(error).__name__}: {error}")
        return

    status, answer = persist("POST", f"{path}/complete", {**fence, "commands": [command]})
    if status == 200:
        log(f"{task['workflow_id']}: {command['type']} {command.get('activity_type', '')}")
    elif status in (400, 413, 422):
        retry_task(path, fence, task, f"The Server refused the step: {problem(status, answer)}")
    else:
        log(f"The step wasn't recorded: {problem(status, answer)}")


def command_for(step):
    step = dict(step or {})
    if "activity" in step:
        return {"type": "schedule_activity", "activity_type": step.pop("activity"),
                "arguments": envelope(step.pop("arguments", [])), **step}
    if "complete" in step:
        return {"type": "complete_workflow", "result": envelope(step["complete"])}
    if "fail" in step:
        return {"type": "fail_workflow", "message": step["fail"]}
    raise ValueError("handle() must return an activity, complete or fail step")


def history(path, fence, task):
    """The workflow's events, from every page."""
    events, page = [], task
    while True:
        if has_binary(page):
            raise ValueError("the Server sent binary Avro")
        events += page["history_events"]
        cursor = page.get("next_history_page_token")
        if not cursor:
            return events
        status, page = persist("POST", f"{path}/history", {**fence, "next_history_page_token": cursor})
        if status != 200:
            raise ValueError(f"can't read the workflow's history: {problem(status, page)}")


def retry_task(path, fence, task, message):
    log(f"{task['workflow_id']}: {message}")
    persist("POST", f"{path}/fail", {**fence, "failure": {"message": message[-2000:]}})
    time.sleep(5)


if __name__ == "__main__":
    Worker("workflow", TYPE, QUEUE).run(do_task)
