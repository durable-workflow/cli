# The commands that act as a worker, in the order tests/start_dev.rs runs them as one session.
# TASK_ID, ATTEMPT, PAGE_TOKEN and QUERY_TASK_ID stand for what the polls return.

# Register a diagnostic worker identity. --capability=query_tasks lets the
# Server route workflow queries to it.
dw worker:register cli-worker --task-queue=orders --workflow-type=orders.Checkout \
  --activity-type=orders.charge --capability=query_tasks

# Register again and keep the new registration token for the task commands
export DURABLE_WORKFLOW_WORKER_REGISTRATION_TOKEN=$(dw worker:register cli-worker \
  --task-queue=orders --workflow-type=orders.Checkout --activity-type=orders.charge \
  --capability=query_tasks --json | jq -r .registration_token)

# Report the worker alive once, or keep it alive in the background while you
# work; stop the background heartbeat with kill %1 when you are done
dw worker:heartbeat cli-worker
dw worker:heartbeat cli-worker --interval=10 &

# Poll and lease one workflow task
dw workflow-task:poll cli-worker --task-queue=orders --json

# Fetch the next history page for a leased workflow task
dw workflow-task:history TASK_ID PAGE_TOKEN --lease-owner=cli-worker --attempt=ATTEMPT --json

# Report a worker-side failure on a leased workflow-task attempt (workflow tasks are replayed, not retried against application logic)
dw workflow-task:fail TASK_ID ATTEMPT --lease-owner=cli-worker --message="replay mismatch"

# Complete the leased workflow task, here by scheduling an activity
dw workflow-task:complete TASK_ID ATTEMPT --lease-owner=cli-worker \
  --command='{"type":"schedule_activity","activity_type":"orders.charge","arguments":["order-42"],"queue":"orders"}'

# Poll an activity task, then finish its attempt with activity:complete or activity:fail
dw activity-task:poll cli-worker --task-queue=orders --json

# Poll and answer a routed query task
dw query-task:poll cli-worker --task-queue=orders --json
dw query-task:complete QUERY_TASK_ID ATTEMPT --lease-owner=cli-worker --result='{"ready":true}'
dw query-task:fail QUERY_TASK_ID ATTEMPT --lease-owner=cli-worker --message="unknown query"

# Complete the workflow with its result, or without one to return null
dw workflow-task:complete TASK_ID ATTEMPT --lease-owner=cli-worker --complete-result='{"total":42}'
dw workflow-task:complete TASK_ID ATTEMPT --lease-owner=cli-worker

# Complete an activity externally with a JSON result
dw activity:complete TASK_ID ATTEMPT_ID --lease-owner=cli-worker --input='{"charged":true}'
dw activity:complete TASK_ID ATTEMPT_ID --lease-owner=cli-worker --input-file=result.json

# Fail an activity externally, with structured details
dw activity:fail TASK_ID ATTEMPT_ID --lease-owner=cli-worker --message="External service unavailable" --non-retryable
dw activity:fail TASK_ID ATTEMPT_ID --lease-owner=cli-worker --message="Card declined" --details='{"code":"card_declined"}'
