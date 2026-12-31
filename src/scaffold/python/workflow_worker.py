#!/usr/bin/env python3
# Runs the workflow {{comment_type}}. Edit handle(), then start this script.
#
#   dw server:start-dev      # in another terminal, for a local Server
#   ./{{file}}
#
# Needs Durable Workflow Server {{server}} or later, and Python 3.9 or later with
# nothing installed. Set DURABLE_WORKFLOW_SERVER_URL, DURABLE_WORKFLOW_AUTH_TOKEN
# and DURABLE_WORKFLOW_NAMESPACE to connect to a Server other than the local one.
# That Server needs these settings, which are off by default:
#
#   DW_AVRO_JSON_WORKFLOW_WORKER_INPUT_ENABLED=true
#   DW_AVRO_JSON_WORKFLOW_TASK_RESPONSES_ENABLED=true
#   DW_AVRO_JSON_STRICT_WORKFLOW_WORKERS_ENABLED=true
#
# A workflow that waits for a signal gets it from an SDK or `dw workflow:signal`.
# The script from `dw scaffold client` can send one too, once the Server also has
# DW_AVRO_JSON_SIGNAL_INPUT_ENABLED=true.
#
# This worker doesn't replay workflow code as an SDK does. Each time a step ends,
# it calls handle() with the results so far, and handle() names the next step.
# That suits one step after another, such as activities with an approval between
# them. For updates, queries, parallel steps, child workflows, cleanup after a
# cancellation or versioned changes, use an SDK.
import copy
import time
import traceback

from avro_json import Worker, arguments_of, envelope, has_binary, log, open_envelope, persist, problem

TYPE = "{{type}}"
QUEUE = "{{queue}}"


def handle(arguments, results):
    """Gets the workflow's arguments and one result for each finished step,
    oldest first. Returns the next step:

      {"activity": "name", "arguments": [...]}      run an activity
      {"signal": "name", "timeout_seconds": 300}    wait for a signal
      {"sleep_seconds": 60}                         wait for a time
      {"complete": value}                           finish with this result
      {"fail": "message"}                           fail the workflow

    The result of a signal step is the list of the signal's arguments, or None
    when the time ran out. Without timeout_seconds it waits for as long as it
    takes. A signal that arrives before its step isn't lost. The result of
    sleep_seconds is None, so count the results to see which steps are done.

    An activity is tried until it succeeds or gives up. When it gives up, the
    workflow fails with its message. For work that must not happen twice, add
    "retry_policy": {"max_attempts": 1} to its step. With heartbeat_timeout, a
    worker that was killed is noticed after that many seconds, and without it
    after about five minutes.

    Decide only from the arguments and results, and finish within seconds. Leave
    the real work, such as HTTP requests, to activities. handle() runs again for
    the steps that are done, to check that they are still the same. So don't
    change the steps while a run is open: it then stops until they are back.
    """
    if not results:
        return {"activity": "greet", "arguments": arguments, "heartbeat_timeout": 10}
    return {"complete": results[0]}


# --- Nothing to edit below ---------------------------------------------------

CHANGED = ("A run keeps the steps it started with. Put the old steps back and restart this script. "
           "For new steps, wait until the open runs have finished, or use another workflow type.")
FAILED = ("ActivityFailed", "ActivityTimedOut", "ActivityCancelled")
STEPS = {"ActivityScheduled": "activity", "SignalWaitOpened": "signal", "TimerScheduled": "timer"}


def do_task(worker, task):
    path = f"/worker/workflow-tasks/{task['task_id']}"
    fence = {"lease_owner": task["lease_owner"], "workflow_task_attempt": task["workflow_task_attempt"],
             "registration_token": worker.token}
    try:
        events = history(path, fence, task)
        steps, ended = steps_of(events)
        waiting = len(steps) > len(ended)
        failed = [event for event in ended if event["event_type"] in FAILED]
        cancelled = [event for event in events if event["event_type"] == "CooperativeCancellationRequested"]
        if cancelled:
            delivered = any(event["event_type"] == "CooperativeCancellationDelivered" for event in events)
            request = cancelled[0]["payload"]["cancellation"]["request_id"]
            if not delivered and not deliver_cancellation(path, fence, task, request, steps, waiting):
                return
            step = {"cancelled": "The run was cancelled."}
        elif waiting:
            # Something else woke the workflow while its step runs.
            status, answer = persist("POST", f"{path}/fail", {**fence, "failure": {
                "type": "WorkflowTaskWaitingForHistory", "message": "Waiting for the step to finish."}})
            if status != 200:
                log(f"Not recorded: {problem(status, answer)}")
            return
        elif failed:
            payload = failed[0]["payload"]
            step = {"fail": payload.get("message") or (payload.get("exception") or {}).get("message")
                    or failed[0]["event_type"]}
        else:
            arguments, results = arguments_of(task), [result_of(event) for event in ended]
            same_steps(arguments, results, steps)
            step = next_step(arguments, results)
        command = command_for(step)
    except (Exception, SystemExit) as error:
        # The workflow keeps its place, and the Server offers the task again, so
        # a corrected script picks it up.
        traceback.print_exc()
        retry_task(path, fence, task, f"{type(error).__name__}: {error}")
        return

    status, answer = persist("POST", f"{path}/complete", {**fence, "commands": [command]})
    if status == 200:
        log(f"{task['workflow_id']}: {command['type']} "
            f"{command.get('activity_type') or command.get('signal_name') or ''}")
        if command["type"] == "open_signal_wait":
            signal_hint(worker)
    elif status in (400, 413, 422):
        retry_task(path, fence, task, f"The Server refused the step: {problem(status, answer)}")
    else:
        log(f"The step wasn't recorded: {problem(status, answer)}")


def next_step(arguments, results):
    # handle() may change what it gets.
    return handle(copy.deepcopy(arguments), copy.deepcopy(results))


def same_steps(arguments, results, steps):
    """Stops a run that started with other steps. Going on would give a result to
    the wrong step, and could do work twice."""
    for number, event in enumerate(steps):
        payload = event["payload"]
        was = {"ActivityScheduled": f"activity {payload.get('activity_type')}",
               "SignalWaitOpened": f"signal {payload.get('signal_name')}"}.get(event["event_type"], "sleep_seconds")
        command = command_for(next_step(arguments, results[:number]))
        now = {"schedule_activity": f"activity {command.get('activity_type')}",
               "open_signal_wait": f"signal {command.get('signal_name')}", "start_timer": "sleep_seconds",
               "complete_workflow": "complete", "fail_workflow": "fail"}[command["type"]]
        if was != now:
            raise ValueError(f"step {number + 1} of this run was {was}, and handle() now gives {now}. {CHANGED}")


def signal_hint(worker):
    """Says once how a signal can arrive when the Server refuses it from the client script."""
    if worker.takes_signals:
        return
    worker.takes_signals = True
    log("Send the signal with an SDK or: dw workflow:signal WORKFLOW_ID NAME --input='[true]'")
    log("The script from dw scaffold client can't. For that, start the Server with "
        "DW_AVRO_JSON_SIGNAL_INPUT_ENABLED=true.")


def steps_of(events):
    """The events that started each step, and those that ended them."""
    def step_id(event):
        # A signal, or the timeout of its wait, carries the ID of the wait. Other steps have a number.
        return event["payload"].get("signal_wait_id") or event["payload"].get("sequence")

    steps = [event for event in events if event["event_type"] in STEPS
             and event["payload"].get("timer_kind") != "signal_timeout"]
    ends = {}
    for event in events:
        if event["event_type"] in ("ActivityCompleted", *FAILED, "SignalReceived", "TimerFired"):
            # Only the first event that ends a step counts.
            ends.setdefault(step_id(event), event)
    return steps, [ends[step_id(step)] for step in steps if step_id(step) in ends]


def result_of(event):
    if event["event_type"] == "SignalReceived":
        return arguments_of(event["payload"])
    return open_envelope(event["payload"].get("result"))


def deliver_cancellation(path, fence, task, request, steps, waiting):
    """Someone asked for the run to end. The Server closes it as cancelled once
    the request has a place in the workflow and the workflow has ended."""
    last = steps[-1]["payload"]["sequence"] if steps else 0
    # The step that waits, or else the next one.
    place = ({"sequence": last, "call_kind": STEPS[steps[-1]["event_type"]]} if waiting else
             {"sequence": last + 1, "call_kind": "timer"})
    status, answer = persist("POST", f"{path}/deliver-cancellation", {**fence, "request_id": request, **place})
    if status == 200 and answer.get("delivered"):
        return True
    # An activity can ask to be waited for. The Server then took the task back.
    if not answer.get("claim_released"):
        retry_task(path, fence, task, f"The cancellation wasn't delivered: {problem(status, answer)}")
    return False


def command_for(step):
    step = dict(step or {})
    if "activity" in step:
        return {"type": "schedule_activity", "activity_type": step.pop("activity"),
                "arguments": envelope(step.pop("arguments", [])), **step}
    if "signal" in step:
        return {"type": "open_signal_wait", "signal_name": step.pop("signal"), **step}
    if "sleep_seconds" in step:
        return {"type": "start_timer", "delay_seconds": step["sleep_seconds"]}
    if "complete" in step:
        return {"type": "complete_workflow", "result": envelope(step["complete"])}
    if "fail" in step:
        return {"type": "fail_workflow", "message": step["fail"]}
    if "cancelled" in step:
        # The mark says that nothing went wrong while the run ended.
        return {"type": "fail_workflow", "message": step["cancelled"], "failure": {"interruption": "cancellation"}}
    raise ValueError("handle() must return one step: activity, signal, sleep_seconds, complete or fail")


def history(path, fence, task):
    """The workflow's events, from every page."""
    events, page = [], task
    while True:
        if has_binary(page["history_events"]):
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
