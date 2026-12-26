# WORKFLOW.md: Declarative Definitions and Continuation Policies

> Architecture relationship (updated 2026-08-30): the examples below remain the executable
> reference for shipped definition and continuation behavior. The shipped strict `agent_contract`
> activity policy is documented in `docs/workflow-classification-minimal-path.md`; this page does
> not claim to enumerate every activity-policy field. Proposed vNext ownership, compiled-bundle, Evidence, authorization, and
> decomposition contracts are in `docs/workflow-first-autonomous-change-rfc.md`; they are not yet
> owner-approved and do not supersede this page. Runtime incompatibility and physical cutover are
> separated in `docs/workflow-vnext-cutover-rfc.md`.

This page documents the two WORKFLOW.md features that let a repository
define workflow behavior without Rust changes:

- the **`definition` block** — declare a custom workflow shape (states,
  activities, transitions, terminal mapping, evidence) interpreted by the
  runtime (GH-1609);
- the **continuation policy** — run a single prompt task as a bounded
  loop that re-invokes the agent while an external tracker subject stays
  active (GH-1607).

Both features are inert unless configured. The examples below are
validated by `crates/harness-workflow/tests/docs_examples.rs`, which
parses this file and runs the real structural validation, so they cannot
drift from the implementation.

## Declarative workflow definitions

Add a `definition` block to the YAML frontmatter of a managed repo's
`WORKFLOW.md`. The declaration is structurally validated, compiled, and
registered at server startup, and again whenever a submission finds that it
changed; instances then run on the existing durable runtime (leases, retries,
circuit breaker, audit).

<!-- doc-example:declarative-definition -->
```yaml
activities:
  implement_issue:
    prompt: default
    validation:
      - cargo check
  run_local_review:
    prompt: pr_feedback

definition:
  id: docs_review_flow
  initial: implementing
  states:
    implementing:
      activity: implement_issue
      on_success: reviewing
      on_signal:
        ImplementationBlocked: blocked
    reviewing:
      activity: run_local_review
      on_success: done
      on_failure: implementing
    blocked:
      progress: operator_gate
  terminal:
    done: succeeded
    failed: failed
    cancelled: cancelled
  evidence_required:
    done: [github_pr]
  recovery_targets:
    - implementing
```

### Schema rules

Startup fails with an actionable error — never a partially registered
definition — when a declaration violates any of these. On a running server the
same violation rejects the submission instead:

- `id` must not be empty and must not collide with a built-in definition
  (`github_issue_pr`, `prompt_task`, `quality_gate`, `pr_feedback`).
- `initial` must name a declared active state (not a terminal one).
- Every active state declares **exactly one** progress mode: an
  `activity` (which must exist in the `activities` policy map) **or**
  `progress: external_wait` / `progress: operator_gate`.
- A `blocked` active state is **required**, must declare exactly
  `progress: operator_gate`, no activity, and no outgoing routes. It is
  the runtime's safety fallback for invalid agent output; operators leave
  it through `recovery_targets`.
- `terminal` must assign **exactly one** state to each class:
  `succeeded`, `failed`, and `cancelled`.
- Every routing target (`on_success`, `on_failure`, `on_blocked`,
  `on_signal` values) must name a declared state; every declared state
  must be reachable from `initial` (`blocked` and the failed/cancelled
  terminals are implicitly reachable from any active state).
- `evidence_required` may not target `blocked` and may not repeat an
  evidence kind; `recovery_targets` must name active states other than
  `blocked`.

### Routing semantics

- On a successful activity completion, a declared `on_signal` match wins
  over `on_success`; when several mapped signal types appear on one
  result, the lexicographically smallest signal type wins and the
  decision records the tie.
- Blocked/failed activity results follow `on_blocked` / `on_failure` when
  declared, otherwise the runtime's generic blocked/retry handling.
- A completion for a `(state, activity)` pair the declaration does not
  expect lands in `blocked` — never an implicit transition.
- Transitions into terminal states emit the matching command:
  `succeeded` → `MarkDone`, `failed` → `MarkFailed`, `cancelled` →
  `MarkCancelled`.

### Editing WORKFLOW.md on a running server

No restart is needed. Each submission that names a `definition_id` reads the
project's `WORKFLOW.md` (with the central base and any `workflow.file`) from
the project directory on the server. If the `definition` block changed, or an
activity it uses that has an `agent_contract`, the new version is registered
and that submission is the first to use it. A definition that was not there at startup
is registered the same way.

- **Running workflows keep their steps.** Each instance pins the definition
  content at creation: `definition_version` (truncated content hash) plus the
  full hash in instance data. Every submitted version is stored in the
  database and registered again at startup, so an instance created before an
  edit finishes on the version it started with, across restarts too.
  Submitting the same `external_id` again returns the existing instance.
- **An invalid edit rejects new submissions.** The API answers `400` with the
  reason and the registered definition stays as it was. New work does not fall
  back to the previous version, because that is no longer what the file says.
  The next submission after the file is fixed succeeds.
- **One id means one definition.** An edit is rejected while another project
  declares the same `definition.id` with different content, as it is at
  startup. Edit both files, or let both projects select one `workflow.file`.
- **Other activity prompts and validation commands are not pinned.** Every job
  reads them from the current file, including later steps of a running workflow.
  The prompt of an activity with an `agent_contract` is pinned.
  Before you rename or remove an activity, keep its old `activities` entry
  until the workflows that use it have finished; otherwise their next job fails
  with `missing from WORKFLOW.md at dispatch`.

An instance whose pinned version cannot be found, for example because its
database row is missing, transitions to `blocked` with
`definition_version_missing`. It is never reinterpreted under another shape.

### Merge semantics

The `definition` block does **not** deep-merge. A repo-level `definition`
replaces the central base's declaration wholesale; state machines are
never merged field-by-field.

### Share a workflow between projects

A project can select a Markdown workflow file instead of embedding its
`definition` and activity prompts:

```yaml
workflow:
  file: /srv/harness/workflows/review.md
source:
  repo: owner/project
activities:
  inspect_repository:
    validation: [cargo check]
```

The selected file contains `definition`, `activities`, and a Markdown
instruction body. See [`config/workflows/review.md`](../config/workflows/review.md)
for a read-only example. Relative file paths resolve from the project root.
Two projects may reference the same file and override their own validation
commands, repository, and agent settings. Another project can select a
different file. Activity prompts and agent contracts belong in the selected
file; project activity overrides supply validation commands only.

The selected body precedes the effective project instruction body. Selection
replaces inherited activity policy; matching validation overrides still apply.
Do not combine `workflow.file` with an inline `definition`, including one
inherited from the central base. Missing or malformed files fail explicitly.

Identical compiled definitions are registered once. Different state machines or
agent contracts with the same definition ID fail startup, or reject the
submission on a running server; use separate IDs for distinct flows. Ordinary activity prompts remain project-loaded
at execution time, as with inline definitions, and are not included in the
existing definition hash. Keep selected files unchanged during an active run
when reproducibility matters.

Submit through `POST /api/workflows/runtime/submissions` with the project's
path, `definition_id` matching the selected definition, and a task `prompt`.
Selecting a file alone does not redirect ordinary issue/PR/prompt submissions.
Existing explicit intake bindings remain available. Adding or changing a
selection applies to the project's next submission.

This adds configuration reuse to the existing interpreter. It does not add
new result storage, change built-in repair transitions, or automatically merge
PRs. Projects without `workflow.file` retain their existing loading behavior.

### Intake bindings (optional)

By default a declarative definition only gets instances when the
submission API is called. An optional `intake` block routes matching
incoming issues to the definition automatically, closing the "give a
WORKFLOW.md and work arrives by itself" loop:

```yaml
definition:
  id: docs_review_flow
  # ... states / terminal as above ...
  intake:
    source: github          # any registered, enabled intake source name
    filter:
      labels: [docs-review]  # required, non-empty — the issue must carry ALL
      exclude_labels: [wip]  # the issue must carry NONE
    max_active_instances: 8  # anti-runaway cap on concurrent instances
```

- **Source-agnostic.** The binding consumes only normalized issue fields
  (source name, labels), never a source-specific structure. `source`
  names any registered, enabled intake source (`github`, `feishu`);
  adding a new source (e.g. Linear) later needs no schema change here.
- **Startup validation (fail-closed).** `filter.labels` must be
  non-empty with no empty or duplicate labels, `max_active_instances`
  must be `>= 1`, and `source` must name an enabled intake source.
  Otherwise startup fails with an actionable error.
- **Edits apply on the next poll.** The binding is read from
  `WORKFLOW.md` on every poll tick, so changing labels or the cap needs
  no restart. A parse error, a flow that cannot compile, or conflicting
  declarations of the same ID pause all new issues for that project,
  including issues that do not match the edited labels. The server logs
  the error and retries on a later poll. Projects sharing a definition
  ID must change their `intake` blocks together.
  If a previously configured binding disappears, the first poll with
  issues waits in case a save is in progress. The next poll with issues
  uses the default path if the binding is still absent. This protection
  also applies to a binding present at startup.
- **Exclusive routing.** A matched issue is routed to the declarative
  definition and never also dispatched to `github_issue_pr`. Unmatched
  issues are unaffected. An edited label does not move work: an issue
  that `github_issue_pr` has already taken stays there, also after it
  finished, failed, or was cancelled, and an issue with a running
  declarative workflow is not given to `github_issue_pr`. To run such an
  issue through the definition, submit it with `definition_id`.
- **Dedupe and cap (never silent).** A live (nonterminal) instance with
  the same external id suppresses re-dispatch; at `max_active_instances`
  the issue is skipped and retried on a later tick. Every routed,
  suppressed, and skipped outcome is recorded as an `intake_routing`
  audit event. Issues held back because the file cannot be used are
  reported in the server log instead.

## Prompt-task continuation policies

A prompt task submission may carry an optional `continuation` object.
Without one, prompt tasks stay single-shot. With one, the runtime
re-enqueues the implement activity — with attempt context — while the
agent reports the external subject as still active.

<!-- doc-example:continuation-policy -->
```json
{
  "prompt": "Work the tracker ticket per the status map in this repo's WORKFLOW.md.",
  "continuation": {
    "max_attempts": 10,
    "attempt_delay_secs": 300,
    "active_states": ["Todo", "In Progress", "Rework"],
    "no_progress_limit": 3
  }
}
```

- `max_attempts` (≥ 1, server-capped) bounds the loop.
- `attempt_delay_secs` delays dispatch of the next attempt.
- `active_states` is the exact, case-sensitive set of external states
  that mean "keep going".
- `no_progress_limit` (default 3) bounds attempts that report the same
  external state with no new artifacts and no new validation records.

### The agent's signal contract

The harness process never contacts the tracker; the agent is the probe.
Each implement attempt must end with **exactly one** `external_state`
signal on its activity result, whose payload is a JSON object with a
non-empty string `state` field:

<!-- doc-example:external-state-signal -->
```json
{
  "signal_type": "external_state",
  "signal": {
    "state": "In Progress",
    "subject": "TEAM-123"
  }
}
```

The reported `state` is compared against `active_states`:

- state in `active_states`, attempts remaining → the workflow re-enters
  `implementing` and the next attempt is enqueued in the same
  transaction, with `attempt`, `previous_external_state`, and the
  previous attempt summary injected into the prompt packet as
  `continuation_context`.
- state not in `active_states` → the task completes as `done` through
  the normal evidence path.

### Blocked outcomes (never silent)

The loop terminates in `blocked` — with an auditable reason — when:

- the signal is missing, duplicated, a non-object payload, or lacks a
  string `state` (malformed contract);
- the attempt budget is exhausted while the subject is still active;
- `no_progress_limit` consecutive attempts report the same state with no
  new artifacts and no new validation records.

A continuation can never silently complete: malformed signals and
exhaustion both stop in `blocked`, and operator cancellation between
attempts ends the loop without enqueueing further work.
