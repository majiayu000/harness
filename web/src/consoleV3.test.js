import { readFileSync } from "node:fs";
import { join } from "node:path";
import { runInNewContext } from "node:vm";
import { expect, it, vi } from "vitest";

const asset = name => readFileSync(join(process.cwd(), "public/console-v2", name), "utf8");
const html = asset("index.html");

function setup() {
  const context = {
    URL, URLSearchParams, location: { search: "", href: "http://localhost:9800/", port: "9800" }, innerWidth: 1440,
    setTimeout: () => 1, clearTimeout: () => {},
    navigator: { clipboard: { writeText: vi.fn().mockResolvedValue() } },
    history: { replaceState: vi.fn() },
    DCLogic: class {
      constructor() { this.props = {}; }
      setState(update) { this.state = { ...this.state, ...(typeof update === "function" ? update(this.state) : update) }; }
    },
  };
  context.window = context;
  context.parent = context;
  for (const name of ["harness-console-data.js", "harness-console-data-ext.js"]) runInNewContext(asset(name), context);
  runInNewContext(html.match(/<script type="text\/x-dc"[^>]*>([\s\S]*?)<\/script>/)[1] + "\nwindow.Component = Component;", context);
  const H = context.HC;
  Object.assign(H, { loading: false, request: vi.fn().mockResolvedValue({}), recordAction: vi.fn().mockResolvedValue(), refresh: vi.fn().mockResolvedValue(), loadDetails: vi.fn(), loadContext: vi.fn(), details: new Map(), contexts: new Map(), events: [], transcriptFailed: new Set() });
  H.projects = [{ id: "project-id", root: "/tmp/project", max: 2, trend: [], dispatch: [] }];
  const workflow = { id: "wf-a", submissionId: "sub-a", projectId: "project-id", repository: "owner/repo", repo: "owner/repo", issue: 42, n: 42, ref: "owner/repo#42", title: "Fix the issue", state: "implementing", terminal: false, agent: "codex", host: "host-a", obs: "2s", age: "1m", turn: 1, max: 4, lease: "active", dependsOn: [] };
  H.workflows = [workflow];
  return { context, H, workflow, component: new context.Component() };
}

function setupKeyboard() {
  const { context, component } = setup();
  let keydown;
  context.setInterval = () => 1;
  context.addEventListener = (name, listener) => { if (name === "keydown") keydown = listener; };
  component.componentDidMount();
  const press = (key, options = {}) => {
    const preventDefault = vi.fn();
    keydown({ key, target: { tagName: "INPUT" }, preventDefault, ...options });
    return preventDefault;
  };
  return { component, press };
}

it("leaves candidate selection to the IME before handling palette keys", () => {
  const { component, press } = setupKeyboard();
  component.renderVals().openPal();
  component.renderVals().onPal({ target: { value: "Fleet" } });
  expect(component.renderVals().palItems[0].t).toBe("Fleet");
  for (const composing of [{ isComposing: true }, { isComposing: false, keyCode: 229 }]) {
    for (const key of ["Enter", "ArrowDown", "Escape"]) expect(press(key, composing)).not.toHaveBeenCalled();
    expect(press("k", { ...composing, ctrlKey: true })).not.toHaveBeenCalled();
    expect(component.state.pal).toBe("Fleet");
    expect(component.state.palIdx).toBe(0);
  }
  expect(press("Enter")).toHaveBeenCalled();
  expect(component.state.screen).toBe("fleet");
  expect(component.state.pal).toBeNull();
});

it("leaves project picker navigation and typeahead to the native select", () => {
  const { component, press } = setupKeyboard();
  component.state.screen = "library";
  component.renderVals();
  for (const key of ["ArrowDown", "j", "2", "n"]) {
    expect(press(key, { target: { tagName: "SELECT" } })).not.toHaveBeenCalled();
  }
  expect(component.state.sel).toBeNull();
  expect(component.state.screen).toBe("library");
  expect(component.state.form).toBeNull();
  expect(press("ArrowDown", { target: { tagName: "BODY" } })).toHaveBeenCalled();
  expect(component.state.sel).toBe("wf-a");
});

it("handles synthetic key events without an element target", () => {
  const { component, press } = setupKeyboard();
  component.renderVals().openPal();
  press("Escape", { target: null });
  expect(component.state.pal).toBeNull();
  press("2", { target: null });
  expect(component.state.screen).toBe("fleet");
});

it("renders all v3 views from real state without fixture data or missing template fields", () => {
  const { component, H, workflow } = setup();
  H.events = [{ id: "event-1", ts: "2026-09-26T01:00:00Z", hook: "review", tool: "test", decision: "pass", reason: "Checks passed", metadata: { task_id: "sub-a" } }];
  workflow.approvals = [{ id: "approval-1", action: "cargo test" }, { id: "approval-2", action: "git push" }];
  workflow.inbox = { kind: "approval", actions: ["approve", "deny"], requestId: "approval-1", hint: "cargo test" };
  H.details.set("wf-a", { prompts: [{ turn: 1, phase: "implement", prompt: "Actual prompt" }], artifacts: [{ turn: 1, artifact_type: "diff", content: "Actual artifact" }] });
  H.contexts.set("wf-a", { manifest: { budget: { effective: 2000, used: 80 }, items: [{ id: "brief:task", class: "brief", decision: "included", tokens: 80 }] } });
  component.state.sel = "wf-a";
  const markup = html.split('<script type="text/x-dc"')[0];
  const aliases = new Set([...markup.matchAll(/as="(\w+)"/g)].map(match => match[1]));
  const names = new Set([...markup.matchAll(/\{\{\s*(\w+)/g)].map(match => match[1]));
  for (const screen of ["home", "fleet", "projects", "history", "worktrees", "events", "usage", "library", "system"]) {
    component.state.screen = screen;
    const values = component.renderVals();
    expect([...names].filter(name => !aliases.has(name) && !["true", "false"].includes(name) && !(name in values))).toEqual([]);
    expect(values.nav).toHaveLength(9);
    expect(values.approvals.map(row => row.command)).toEqual(["cargo test", "git push"]);
    expect(values.events[0].text).toBe("test · pass");
    expect(values.promptPreview).toEqual(["Actual prompt"]);
    expect(values.s.artifacts[0].content).toBe("Actual artifact");
    expect(values.ctxTotal).toBe("80 / 2000 tokens");
  }
  expect(html).not.toContain("harness-console-data-ext3.js");
  expect(html).not.toContain("harness-live.js");
  expect(html).not.toContain("localStorage");
});

it("shows the UTC hour and exact token count even for small hourly totals", () => {
  const { component, H } = setup();
  component.state.screen = "usage";
  H.X.usage.hourly = [0, 0.0001];
  H.X.usage.hourlyKeys = ["2026-12-01 16:00", "2026-12-01 17:00"];
  const values = component.renderVals();
  expect(values.hourly[1].tip).toBe("2026-12-01 17:00 UTC · 100 tokens");
});

it("keeps the current hour on the right and reports an extra leading partial hour separately", () => {
  const { component, H } = setup();
  component.state.screen = "usage";
  H.X.usage.hourly = [5, ...Array(23).fill(0), 1];
  H.X.usage.hourlyKeys = ["2026-11-30 17:00", ...Array(23).fill(""), "2026-12-01 17:00"];
  H.X.usage.hourlySource = "Claude CLI session logs · last 24h";
  const values = component.renderVals();
  expect(values.hourly).toHaveLength(24);
  expect(values.hourly[23]).toEqual({ h: "100%", tip: "2026-12-01 17:00 UTC · 1,000,000 tokens" });
  expect(values.hourlyNote).toContain("first partial hour: 2026-11-30 17:00 UTC · 5,000,000 tokens");
  H.X.usage.hourly[0] = 0;
  expect(component.renderVals().hourlyNote).toBe(H.X.usage.hourlySource);
});

it("handles refresh ticks and selection changes without a previous-state argument", () => {
  const { component, H, workflow } = setup();
  component.state.vw = 920;
  component.state.sel = workflow.id;
  expect(() => component.componentDidUpdate({})).not.toThrow();
  component.state.promptSel = 2;
  component.state.memFor = "project-id";
  for (let tick = 0; tick < 5; tick++) {
    expect(() => component.componentDidUpdate({})).not.toThrow();
  }
  expect(component.state.promptSel).toBe(2);
  expect(component.state.memFor).toBe("project-id");
  H.workflows.push({ ...workflow, id: "wf-b", submissionId: "sub-b" });
  component.state.sel = "wf-b";
  expect(() => component.componentDidUpdate()).not.toThrow();
  expect(component.state.promptSel).toBe(0);
  expect(H.loadDetails).toHaveBeenLastCalledWith(expect.objectContaining({ id: "wf-b" }));
});

it("keeps the selected History prompt when the first active workflow arrives", () => {
  const { component, H, workflow } = setup();
  H.workflows = [];
  const completed = { ...workflow, id: "old", submissionId: "old-sub", state: "done", terminal: true };
  H.history = [completed];
  H.details.set("old", { prompts: [{ prompt: "First" }, { prompt: "Second" }] });
  component.goScreen("history");
  component.renderVals().hist[0].select();
  component.componentDidUpdate();
  component.renderVals().promptRows[1].pick();
  component.componentDidUpdate();

  H.loadDetails.mockClear();
  H.workflows = [workflow];
  component.componentDidUpdate();
  component.componentDidUpdate();
  const view = component.renderVals();
  expect(view.s.id).toBe("old");
  expect(view.promptPreview).toEqual(["Second"]);
  expect(H.loadDetails).not.toHaveBeenCalledWith(workflow);
});

it("respects the narrow-screen inspector when widening or losing a row", () => {
  for (const outcome of ["keep", "close", "remove"]) {
    const { component, H, workflow } = setup();
    H.workflows.push({ ...workflow, id: "wf-b", submissionId: "sub-b" });
    component.goScreen("fleet", { vw: 920 });
    component.renderVals().fleetGroups[0].rows[1].select();
    component.componentDidUpdate();
    if (outcome === "close") {
      component.renderVals().closeSel();
      component.componentDidUpdate();
    }
    if (outcome === "remove") H.workflows = [workflow];
    component.setState({ vw: 1280 });
    component.componentDidUpdate();
    const view = component.renderVals();
    expect(view.hasSel).toBe(outcome === "keep");
    if (view.hasSel) expect(view.s.id).toBe("wf-b");
    expect(H.loadDetails).not.toHaveBeenCalledWith(workflow);
  }
});

it("still selects the first inbox workflow once if no selection was made", () => {
  const { component, H, workflow } = setup();
  component.setState({ vw: 920 });
  component.componentDidUpdate();
  expect(component.state.sel).toBeNull();
  H.workflows.push({ ...workflow, id: "wf-b", submissionId: "sub-b", inbox: { kind: "blocked", actions: [] } });
  component.setState({ vw: 1280 });
  component.componentDidUpdate();
  expect(component.state.sel).toBe("wf-b");
  H.workflows = [workflow];
  component.componentDidUpdate();
  expect(component.renderVals().hasSel).toBe(false);
});

it("confirms and records the exact approval request rather than the first request", async () => {
  const { component, H, workflow } = setup();
  workflow.approvals = [{ id: "approval-1", action: "cargo test" }, { id: "approval-2", action: "git push" }];
  workflow.inbox = { kind: "approval", actions: ["approve", "deny"], requestId: "approval-1", hint: "cargo test" };
  component.renderVals().approvals[1].approve();
  expect(H.request).not.toHaveBeenCalled();
  await component.doConfirm();
  expect(H.request).toHaveBeenCalledWith("/api/workflows/runtime/turns/sub-a/approvals/approval-2", expect.objectContaining({ body: '{"decision":"accept"}' }));
  expect(H.recordAction).toHaveBeenCalledWith("approve", expect.objectContaining({ id: "wf-a" }), "", "/api/workflows/runtime/turns/sub-a/approvals/approval-2", "accepted");
});

it("does not execute an approval removed since the confirmation opened", async () => {
  const { component, H, workflow } = setup();
  workflow.approvals = [{ id: "approval-1", action: "cargo test" }];
  workflow.inbox = { kind: "approval", actions: ["approve"], requestId: "approval-1" };
  component.renderVals().approvals[0].approve();
  workflow.approvals = [];
  await component.doConfirm();
  expect(H.request).not.toHaveBeenCalled();
  expect(component.state.modal).toBeNull();
});

it("requires a bulk reason, skips ineligible rows and preserves partial failures", async () => {
  const { component, H, workflow } = setup();
  const failed = { ...workflow, state: "failed", inbox: { kind: "failed", actions: ["retry"] } };
  H.workflows = [failed, { ...failed, id: "wf-b", submissionId: "sub-b", ref: "owner/repo#43" }, { ...failed, id: "wf-c", inbox: { kind: "failed", actions: ["cancel"] } }];
  component.state.picked = { "wf-a": true, "wf-b": true, "wf-c": true };
  component.bulk("retry");
  expect(component.state.modal.skipped).toBe(1);
  expect(component.renderVals().m.items).toHaveLength(2);
  await component.doConfirm();
  expect(H.request).not.toHaveBeenCalled();
  component.state.reason = "Runtime host recovered";
  H.request.mockResolvedValueOnce({}).mockRejectedValueOnce(new Error("not retryable"));
  await component.doConfirm();
  expect(H.request).toHaveBeenCalledTimes(2);
  expect(JSON.parse(H.request.mock.calls[0][1].body)).toEqual({ workflow_id: "wf-a", reason: "Runtime host recovered" });
  expect(H.recordAction.mock.calls.map(call => call[4])).toEqual(["accepted", "failed"]);
  expect(component.state.toast.msg).toBe("1/2 requests accepted");
  expect(component.state.toast.sub).toContain("not retryable");
});

it("does not repeat a successful mutation when action logging fails", async () => {
  const { component, H, workflow } = setup();
  component.openModal("cancel", workflow);
  H.recordAction.mockRejectedValue(new Error("event store offline"));
  await component.doConfirm();
  expect(H.request).toHaveBeenCalledTimes(1);
  expect(component.state.toast.msg).toBe("1/1 requests accepted");
  expect(component.state.toast.sub).toContain("event store offline");
});

it("moves the Fleet inspector through only the visible rows in display order", () => {
  const { component, H, workflow } = setup();
  H.workflows = [workflow, { ...workflow, id: "wf-b", submissionId: "sub-b", state: "blocked", dependsOn: ["sub-a"] }];
  component.goScreen("fleet", { fleetLimit: 1 });
  const first = component.renderVals();
  expect(first.pageLabel).toBe("1 of 2 workflows shown");
  first.selNext();
  expect(component.state.sel).toBe("wf-a");
  first.selNext();
  expect(component.state.sel).toBe("wf-a");

  first.loadMore();
  const expanded = component.renderVals();
  expanded.selPrev();
  expect(component.state.sel).toBe("wf-b"); // Blocked appears first in the state view.
  expanded.fleetViews.find(view => view.label === "Dependency tree").go();
  const tree = component.renderVals();
  tree.selPrev();
  expect(component.state.sel).toBe("wf-a"); // The parent comes first in the tree.
  tree.selNext();
  expect(component.state.sel).toBe("wf-b");
  expect(H.request).not.toHaveBeenCalled();
});

it("counts and navigates complete failure groups without offering an empty next page", () => {
  const { component, H, workflow } = setup();
  H.workflows = [
    workflow,
    { ...workflow, id: "wf-b", submissionId: "sub-b", state: "failed" },
    { ...workflow, id: "wf-c", submissionId: "sub-c", state: "blocked" },
  ];
  component.goScreen("fleet", { fleetLimit: 1 });
  component.renderVals().fleetViews.find(view => view.label === "By failure").go();
  const failures = component.renderVals();
  expect(failures.pageLabel).toBe("2 of 2 workflows shown");
  expect(failures.pageHasMore).toBe(false);
  failures.selNext();
  expect(component.state.sel).toBe("wf-b");
  failures.selNext();
  failures.selNext();
  expect(component.state.sel).toBe("wf-c");

  failures.onQuery({ target: { value: "implementing" } });
  const empty = component.renderVals();
  expect(empty.pageLabel).toBe("0 of 0 workflows shown");
  expect(empty.pageHasMore).toBe(false);
  empty.selNext();
  expect(component.state.sel).toBe("wf-c");
  expect(H.request).not.toHaveBeenCalled();
});

it("keeps dependency cycles finite and quotes cleanup paths without forcing deletion", async () => {
  const { component, H, workflow, context } = setup();
  H.workflows = [{ ...workflow, dependsOn: ["sub-b"] }, { ...workflow, id: "wf-b", submissionId: "sub-b", dependsOn: ["sub-a"] }];
  expect(component.renderVals().treeRows).toHaveLength(2);
  const command = component.cleanupCommand({ source_repo: "/tmp/a b", workspace_path: "/tmp/it's here" });
  expect(command).toBe("git -C '/tmp/a b' worktree remove '/tmp/it'\\''s here'");
  expect(command).not.toContain("--force");
  await component.copy(command, "Cleanup copied");
  expect(context.navigator.clipboard.writeText).toHaveBeenCalledWith(command);
  expect(H.request).not.toHaveBeenCalled();
});

it("counts each workflow once in the palette and keeps distinct runs of the same issue", () => {
  const { component, H, workflow } = setup();
  H.history = Array.from({ length: 11 }, (_, i) => ({
    ...workflow, id: "wf-" + i, submissionId: "sub-" + i, state: i < 5 ? "failed" : "done", terminal: true,
  }));
  H.workflows = H.history.slice(0, 5).map(w => ({ ...w, terminal: false }));
  component.state.sel = "wf-0";
  component.renderVals().openPal();
  expect(component.renderVals().palItems.some(item => item.group === "Workflow")).toBe(false);
  component.renderVals().onPal({ target: { value: " REPO#42 " } });
  const { palItems, runs } = component.renderVals();

  expect(palItems).toHaveLength(10);
  for (const item of palItems) item.run();
  expect(H.loadDetails.mock.calls.map(([w]) => w.id)).toEqual(H.history.slice(0, 10).map(w => w.id));
  expect(H.loadDetails.mock.calls[0][0].terminal).toBe(false);
  expect(component.state.sel).toBe("wf-9");
  expect(runs.map(row => row.why)).toEqual(H.history.map(w => w.title + " · " + w.id));
  expect(H.request).not.toHaveBeenCalled();
});

it("keeps unrelated history matches with no workflow ID separate", () => {
  const { component, H, workflow } = setup();
  H.workflows = [];
  H.history = ["first", "second"].map(title => ({
    ...workflow, id: undefined, submissionId: title, title, state: "done", terminal: true,
  }));
  component.renderVals().onPal({ target: { value: "repo#42" } });
  expect(component.renderVals().palItems.map(item => item.t)).toEqual([
    "owner/repo#42 · first", "owner/repo#42 · second",
  ]);
});

it("shows partial errors and empty onboarding without inventing history or usage", () => {
  const { component, H } = setup();
  H.workflows = [];
  H.projects = [];
  expect(component.renderVals().isOnboard).toBe(true);
  expect(component.renderVals().recEmptyLabel).toContain("Run a dry run");
  expect(html).toContain("{{ recEmptyLabel }}");
  expect(html).toContain("{{ inboxEmptyLabel }}");
  H.loadError = "approvals unavailable";
  expect(component.renderVals().isOnboard).toBe(false);
  expect(component.renderVals().banner.sub).toContain("approvals unavailable");
  expect(component.renderVals().inboxEmptyLabel).toBe("Inbox data unavailable.");
  expect(component.renderVals().usageStats[0].v).toBe("—");
  component.state.vw = 390;
  const mobile = component.renderVals();
  expect(mobile.isMobile).toBe(true);
  expect(mobile.isHome).toBe(false);
  expect(mobile.cols).toBe("minmax(0,1fr)");
});

it("checks the loaded command policy and fixes only the selected project", async () => {
  const { component, H, context } = setup();
  H.rpc = vi.fn()
    .mockResolvedValueOnce({ decision: "forbidden", matchedRules: [{ decision: "forbidden" }] })
    .mockResolvedValueOnce({ fixed_count: 1, residual_violations: [] });
  context.confirm = vi.fn(() => true);
  component.state.epCmd = "rm -rf .";
  await component.renderVals().checkEp();
  expect(H.rpc).toHaveBeenCalledWith("exec_policy_check", { command: "rm -rf ." });
  expect(component.renderVals().ep.d).toBe("forbidden");

  component.state.ruleProject = "/tmp/project";
  await component.renderVals().autoFix();
  expect(context.confirm).toHaveBeenCalledWith(expect.stringContaining("/tmp/project"));
  expect(H.rpc).toHaveBeenCalledWith("rule_fix", { project_root: "/tmp/project" });
  expect(H.rules.failing).toBe(0);
});

it("discards policy results for an edited command", async () => {
  const { component, H } = setup();
  let resolveCheck;
  H.rpc = vi.fn(() => new Promise(resolve => { resolveCheck = resolve; }));
  component.state.epCmd = "git status";
  const pending = component.renderVals().checkEp();
  component.renderVals().onEp({ target: { value: "rm -rf ." } });
  resolveCheck({ decision: "allow", matchedRules: [{}] });
  await pending;
  expect(component.renderVals().ep.d).toBe("Not evaluated");
});

it("runs a chosen eval manifest and refreshes saved reports", async () => {
  const { component, H, context } = setup();
  context.confirm = vi.fn(() => true);
  H.loadEvalRuns = vi.fn().mockResolvedValue();
  H.request.mockResolvedValue({ run: { report: { run_id: "console-run", metrics: { passed_cases: 1, total_cases: 2 } } } });
  component.state.evalManifest = "evals/benchmarks/core.toml";
  await component.renderVals().runEval();
  expect(H.request).toHaveBeenCalledWith("/api/eval-runs", expect.objectContaining({
    method: "POST",
    body: JSON.stringify({ project_root: "/tmp/project", manifest_path: "evals/benchmarks/core.toml", dry_run: false }),
  }));
  expect(H.loadEvalRuns).toHaveBeenCalledWith("/tmp/project");
  expect(component.state.evalRunning).toBe(false);
});

it("does not replace the selected project's eval reports when another run finishes", async () => {
  const { component, H, context } = setup();
  context.confirm = vi.fn(() => true);
  H.projects.push({ id: "other", root: "/tmp/other", trend: [], dispatch: [] });
  H.loadEvalRuns = vi.fn().mockResolvedValue();
  let finish;
  H.request.mockImplementation(() => new Promise(resolve => { finish = resolve; }));
  component.state.evalManifest = "evals/benchmarks/core.toml";
  const pending = component.renderVals().runEval();
  await component.renderVals().runEval();
  expect(H.request).toHaveBeenCalledTimes(1);
  component.renderVals().onRuleProject({ target: { value: "/tmp/other" } });
  finish({ run: { report: { run_id: "run-a", metrics: { passed_cases: 1, total_cases: 1 } } } });
  await pending;
  expect(H.loadEvalRuns).toHaveBeenCalledTimes(1);
  expect(H.loadEvalRuns).toHaveBeenCalledWith("/tmp/other");
});

it("keeps the eval selector aligned when the project list is reordered", () => {
  const { component, H } = setup();
  H.evalProject = "/tmp/project";
  H.projects.unshift({ id: "new", root: "/tmp/new", trend: [], dispatch: [] });
  expect(component.renderVals().ruleProject).toBe("/tmp/project");
});

it("does not dispatch another benchmark while an eval is active", async () => {
  const { component, H, context } = setup();
  context.confirm = vi.fn(() => true);
  component.state.evalManifest = "evals/benchmarks/core.toml";
  H.X.evals = [{ v: "run-active", status: "running", pass: 0, partial: 0, fail: 0, delta: "—" }];
  expect(component.renderVals().evalRunning).toBe(true);
  await component.renderVals().runEval();
  expect(context.confirm).not.toHaveBeenCalled();
  expect(H.request).not.toHaveBeenCalled();
  H.X.evals = [];
  H.evalServerActive = true;
  expect(component.renderVals().evalRunning).toBe(true);
  await component.renderVals().runEval();
  expect(H.request).not.toHaveBeenCalled();
  H.evalServerActive = false;
  H.evalUnresolved = true;
  expect(component.renderVals().evalButtonLabel).toBe("Cleanup required");
  await component.renderVals().runEval();
  expect(H.request).not.toHaveBeenCalled();
});
