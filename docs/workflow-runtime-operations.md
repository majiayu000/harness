# Workflow Runtime Operations

This guide covers manual recovery for stopped GitHub issue workflows and the
watchdog/retention sweepers used to operate the workflow runtime safely.

## Declarative Workflow Definitions

A repository can add an optional `definition` block to its `WORKFLOW.md` front
matter. The block is an atomic state-machine declaration: a repository-level
value replaces a central-base declaration wholesale instead of merging states
field by field. Every activity state must reference an entry in `activities`.

```yaml
definition:
  id: docs_review
  initial: review
  states:
    review:
      activity: review_docs
      on_success: publish
      on_failure: failed
      on_blocked: blocked
      on_signal:
        needs_approval: blocked
    blocked:
      progress: operator_gate
    publish:
      activity: publish_docs
      on_success: done
      on_failure: failed
      on_blocked: blocked
  terminal:
    done: succeeded
    failed: failed
    cancelled: cancelled
  evidence_required:
    done:
      - release_url
  recovery_targets:
    - publish
activities:
  review_docs:
    prompt: Review the documentation and emit `needs_approval` when required.
    validation:
      - cargo test -p docs-checks
  publish_docs:
    prompt: Publish the approved documentation.
    validation:
      - cargo test -p docs-checks
```

Harness validates the entire declaration before server dispatch starts. It
rejects undeclared or unreachable states, incomplete terminal mappings,
driverless active states, unknown activities, invalid recovery targets, and
definition-id collisions. Each instance is pinned to the declaration's SHA-256
content hash; an instance whose pinned version is unavailable blocks with
`definition_version_missing` instead of running under a changed shape. Editing
the declaration does not need a restart; see
[Editing WORKFLOW.md on a running server](workflow-declarative-definitions.md#editing-workflowmd-on-a-running-server).

Submit the registered workflow through the runtime submission endpoint.
Declarative v1 submissions do not support `depends_on`.

```bash
curl -sS -X POST http://127.0.0.1:9800/api/workflows/runtime/submissions \
  -H "Authorization: Bearer ${HARNESS_API_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{
    "definition_id": "docs_review",
    "project": "/absolute/path/to/repository",
    "prompt": "Review and publish the current documentation"
  }'
```

## Manual Recovery

Use the recovery API after an operator resolves the external condition that
left a workflow `blocked` or `failed`. Recovery is manual by default; opted-in
auto-recovery only rechecks stops classified as transient. These routes do not
change GitHub labels, comments, or issue state.

A blocked activity without an explicit `stop_reason_code` records the existing
`maintainer_input_required` reason and `terminal` classification, even when its
`error_kind` is `external_dependency`. An unchanged human approval or native
permission gate therefore does not schedule another attempt. Explicit transient
stop reasons (for example, `rate_limited`) remain eligible for auto-recovery.
Failed executions such as upstream model-capacity errors retain the existing
bounded activity retry policy; they are distinct from blocked assessments.

For a confirmed temporary service gap, the activity producer must supply the
existing optional `runtime_stop` signal, for example:

```json
{"signal_type":"runtime_stop","signal":{"stop_reason_code":"ci_backend_unavailable"}}
```

With the encoded output-schema transport, the same signal is:

```json
{"signal_type":"runtime_stop","signal":{"encoding":"harness.runtime.json_payload.v1","json":"{\"stop_reason_code\":\"ci_backend_unavailable\"}"}}
```

This is stop metadata, not a substitute for the activity's required outcome
signal. A local review must still emit exactly one review outcome; its
`LocalReviewBlocked` payload can carry `stop_reason_code` directly instead of
using a separate `runtime_stop`. Both `blocked` results and `succeeded` results
with `LocalReviewBlocked` preserve the explicit reason. Existing transient
reasons are `rate_limited`, `ci_backend_unavailable`, `merge_base_drift`,
`circuit_breaker_cooldown`, and `runtime_transcript_store_unavailable`, as defined
in `crates/harness-workflow/src/runtime/reason_class.rs`. Use only a reason
supported by observed evidence. Human approval and unchanged acceptance gates
must not be labeled transient. Runtime-enforced stop reasons take precedence;
`fatal`, `configuration`, and `unknown` error kinds remain terminal even with a
transient code. Unknown stop codes remain terminal.

Record the missing approval for the exact reviewed head, or evidence that the
external acceptance condition changed, before requesting operator unblock.
Include the evidence in the recovery request. Unblock schedules a fresh
assessment; it does not grant approval or complete acceptance. An unchanged
gate must still block the resumed assessment. Previously persisted stop records
are not rewritten by this classification change.

### Authentication

The recovery routes use the same API authentication as other non-public HTTP
routes. Configure `[server].api_token` or `HARNESS_API_TOKEN`, then send the
token as a bearer credential. Tokenless access is available only when the
server was deliberately started with `allow_unauthenticated = true` for local
development.

### Requests

Both routes accept a JSON object with a non-empty workflow id and a non-empty
operator reason. The reason is written to the workflow audit trail. Supply
`evidence` as an array of `WorkflowEvidence` objects with string `kind` and
`summary` fields; `kind` is a descriptive label, not an enum. Replace the
example summaries below with the actual head, approval reference, or observed
condition change. The API accepts omitted evidence, but omission does not
satisfy the approval/acceptance procedure above.

```bash
curl -sS -X POST http://127.0.0.1:9800/api/workflows/runtime/unblock \
  -H "Authorization: Bearer ${HARNESS_API_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{
    "workflow_id": "github-issue-workflow-id",
    "reason": "maintainer supplied the requested approval",
    "evidence": [{
      "kind": "human_approval",
      "summary": "Required reviewer approved head <full reviewed SHA> at <approval URL>; the current PR head is still that SHA."
    }]
  }'

curl -sS -X POST http://127.0.0.1:9800/api/workflows/runtime/retry \
  -H "Authorization: Bearer ${HARNESS_API_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{
    "workflow_id": "github-issue-workflow-id",
    "reason": "the transient backend outage has been repaired",
    "evidence": [{
      "kind": "backend_recovery",
      "summary": "The previously failing CI request succeeded at <UTC time>; result: <run URL>."
    }]
  }'

# Declarative workflows require an explicit declared recovery target.
curl -sS -X POST http://127.0.0.1:9800/api/workflows/runtime/unblock \
  -H "Authorization: Bearer ${HARNESS_API_TOKEN}" \
  -H "Content-Type: application/json" \
  -d '{
    "workflow_id": "declarative-workflow-id",
    "reason": "the release was approved",
    "target_state": "publish",
    "evidence": [{
      "kind": "release_approval",
      "summary": "The required approver authorized release of head <full SHA> at <approval URL>."
    }]
  }'
```

| Route | Required current state | Additional rules |
|-------|------------------------|------------------|
| `POST /api/workflows/runtime/unblock` | Built-in `blocked`, or the declaration's operator-blocking state | Built-ins reconstruct the stopped activity. Declarative workflows require `target_state` to name an active state listed in `recovery_targets`. |
| `POST /api/workflows/runtime/retry` | `failed` | Failures classified as `fatal` or `configuration` are not retryable. |

Retry supports only `github_issue_pr` workflow instances. Declarative workflows
support explicit operator unblocking but are excluded from automated recovery.
Their pinned definition version and full hash must still match the loaded
declaration, and Harness derives the target state's driver command instead of
replaying or guessing a stopped activity. `cancelled` and active workflows are
not supported by either action. A legacy
stopped instance with no structured stop metadata resumes at `implement_issue`;
partial, malformed, or unsupported stop metadata fails closed without mutating
the workflow.

To stop one native issue workflow during a separately owned repair, use
`POST /api/workflows/runtime/cancel` with its `workflow_id`. Passive GitHub
intake preserves this operator cancellation, including for workflows originally
recovered from a closing PR that has since lost its issue link. Resume that issue
through an explicit `POST /api/workflows/runtime/submissions` request. This does
not prevent recovery of a remotely closed PR when GitHub later reports it open
again: remote closure and an operator cancellation are distinct decisions.

When structured stop metadata is present, Harness replays the original command
and returns the corresponding active state:

| Stopped activity | New state |
|------------------|-----------|
| `plan_issue` | `planning` |
| `implement_issue` | `implementing` |
| `replan_issue` | `replanning` |
| `merge_pr` | `merging` |
| `run_local_review` | `local_review_gate` |
| `sweep_pr_feedback`, `inspect_pr_feedback`, or `start_child_workflow` | `awaiting_feedback` |
| `address_pr_feedback` | `addressing_feedback` |

Recovery enqueues this replay directly. The resumed active state remains
covered by GitHub intake so the next poll cannot enqueue duplicate work beside
the recovery command.

### Responses

A successful request returns HTTP `200`. The `state` value depends on the
replayed activity described above.

```json
{
  "status": "unblocked",
  "execution_path": "workflow_runtime",
  "workflow_id": "github-issue-workflow-id",
  "previous_state": "blocked",
  "state": "implementing"
}
```

Retry responses use `"status": "retried"` and
`"previous_state": "failed"`.

| HTTP status | Meaning |
|-------------|---------|
| `400 Bad Request` | The JSON syntax is malformed, or `workflow_id` or `reason` is blank. |
| `401 Unauthorized` | The bearer token is missing or invalid. |
| `404 Not Found` | The workflow id does not exist. |
| `409 Conflict` | The action does not match the current state, the failure is non-retryable, the workflow definition is unsupported, or the stopped activity cannot be reconstructed safely. |
| `415 Unsupported Media Type` | The request does not declare a JSON content type. |
| `422 Unprocessable Entity` | Required JSON fields are missing or have the wrong type. |
| `500 Internal Server Error` | Recovery failed while committing the transactional audit/state update. |
| `503 Service Unavailable` | The workflow runtime store is unavailable. |

Do not delete or edit workflow runtime rows to recover a stopped workflow.
Direct database edits are unsupported and can break the event, decision,
command, and runtime-job audit chain. Use the authenticated API so Harness can
preserve stop evidence, supersede stale work safely, record the operator reason,
and enqueue the correct follow-up command atomically.

## Watchdog And Retention Sweepers

Workflow-runtime watchdog and retention sweepers are configured in
`WORKFLOW.md` under `storage`. Retention and the watchdog ship enabled by
default (GH-1879); the retention loops run their first passes in dry-run mode,
reporting what would be deleted, before destructive pruning engages:

```yaml
storage:
  orphan_reaper_enabled: true
  orphan_reaper_interval_secs: 3600
  orphan_reaper_legacy_enabled: true
  orphan_reaper_legacy_batch: 200
  workflow_watchdog_enabled: true
  workflow_watchdog_age_minutes: 240
  workflow_watchdog_interval_secs: 300
  workflow_watchdog_batch_size: 100
  runtime_retention_enabled: true
  runtime_retention_dry_run_passes: 1
  runtime_retention_days: 30
  runtime_retention_batch_size: 1000
  runtime_retention_interval_secs: 3600
  task_retention_enabled: true
  task_retention_dry_run_passes: 1
  task_retention_days: 30
  task_retention_batch_size: 1000
  task_retention_interval_secs: 3600
```

The orphan schema reaper is enabled by default. It drops registered
path-derived schemas with dead owner paths and, in bounded batches, legacy
unregistered `h<16-hex>` schemas that cannot be matched to a live workspace
directory or known store path under the configured workspace root.

The watchdog is enabled by default and read-only: aged `blocked` and
`awaiting_feedback` workflow instances appear in `/api/operator-monitor` under
`stuck_workflows` and are logged at error level.

The same operator-monitor response always includes the bounded
`driverless_progress` diagnostic, even when the watchdog is disabled. Each row
reports its workflow, definition, state, age, and state-entry provenance without
changing workflow state or history. Enabling the watchdog also emits these rows
at error level; recovery remains an explicit operator action.

`runtime_retention_dry_run_passes` (default 1) controls how many passes after
process start report candidate terminal workflow families without deleting;
`0` disables dry-run. Retention deletes terminal workflow families older than
`runtime_retention_days` in bounded batches and relies on the Postgres
runtime-store cascade constraints to remove events, decisions, commands, jobs,
runtime events, and artifacts. Active workflow families are never pruned.

`task_retention_dry_run_passes` (default 1) is the task-retention equivalent.
Retention deletes terminal tasks older than `task_retention_days` in bounded
batches, including task-owned artifacts, prompts, and checkpoints. Active,
pending, dependency-blocked, and resumable tasks are never pruned.
