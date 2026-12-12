// V2 contract fixtures: direct client results, data envelopes, registered hooks,
// synchronous tool transforms, router getters and setup-returned cleanup.
import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";

let nextFixture = 0;
async function hook(name, initial) {
  const key = `critResumeFixture${nextFixture++}`;
  const fixture = { reports: [], effects: [] };
  globalThis[key] = fixture;
  const reporter = `export function createReporter() { return { report(state, message, current = () => true, identity) {
    if (current()) globalThis[${JSON.stringify(key)}].reports.push({state, message, identity});
    return Promise.resolve();
  } }; }`;
  const solid = `export function createEffect(fn) { globalThis[${JSON.stringify(key)}].effects.push(fn); fn(); }
    export function createRoot(fn) { return fn(() => {}); }
    export function on(_source, fn) { return fn; }
    export function untrack(fn) { return fn(); }`;
  const sdk = `export const Plugin = { define(value) { if (!value.id || typeof value.setup !== 'function') throw Error('Invalid V2 plugin'); return value; } };`;
  let source = await readFile(new URL(name, import.meta.url), "utf8");
  source = source.replace('"./reporter.js"', JSON.stringify(`data:text/javascript,${encodeURIComponent(reporter)}`));
  source = source.replace('"solid-js"', JSON.stringify(`data:text/javascript,${encodeURIComponent(solid)}`));
  source = source.replace(/"@opencode\/plugin(?:\/tui)?"/, JSON.stringify(`data:text/javascript,${encodeURIComponent(sdk)}`));
  source = source.replace('"./checks.js"', JSON.stringify(new URL("./checks.js", import.meta.url).href));
  source = source.replaceAll("process.env.CRIT_RESUME_ID", initial === undefined ? "undefined" : JSON.stringify(initial));
  fixture.module = await import(`data:text/javascript,${encodeURIComponent(source)}#${key}`);
  return fixture;
}
async function settle() { for (let i = 0; i < 40; i++) await Promise.resolve(); }

// Emit resolves only after the consumer asks for its next event, so async check
// cleanup is complete without timers or timing-based assertions.
function serverContext(directory = "/workspace", sessions = new Map()) {
  const hooks = new Map();
  const tools = new Map();
  let next, accepted;
  const ctx = {
    location: { directory },
    shell: { hook: async (name, fn) => hooks.set(`shell:${name}`, fn) },
    session: {
      get: async ({ sessionID }) => sessions.get(sessionID),
      hook: async (name, fn) => hooks.set(name, fn),
    },
    tool: { transform: async (fn) => {
      const result = fn({ add: (tool) => { tools.set(tool.name, tool); } });
      assert.equal(result, undefined, "V2 transforms are synchronous edits");
    } },
    event: { subscribe: ({ signal }) => ({
      [Symbol.asyncIterator]() { return this; },
      next() {
        accepted?.(); accepted = undefined;
        return new Promise((resolve) => {
          next = resolve;
          if (signal.aborted) resolve({ done: true });
          else signal.addEventListener("abort", () => resolve({ done: true }), { once: true });
        });
      },
    }) },
  };
  return { ctx, hooks, tools, async emit(type, data, location) {
    await new Promise((resolve) => { accepted = resolve; next({ value: { type, data, location }, done: false }); });
  } };
}
function tuiApi(route, sessions = new Map()) {
  const events = new Map();
  const api = {
    location: { directory: "/workspace" },
    ui: { router: { current: () => route } },
    data: {
      session: { get: (id) => sessions.get(id) },
      on: (name, fn) => { events.set(name, fn); return () => events.delete(name); },
    },
    client: {
      session: { get: async ({ sessionID }) => sessions.get(sessionID), active: async () => ({}) },
      permission: { request: { list: async () => ({ data: [] }) } },
      form: { list: async () => ({ data: [] }) },
    },
  };
  return { api, events, go(value) { route = value; },
    fire(type, data, location) { events.get(type)?.({ type, data, location }); } };
}
const sessionRoute = (sessionID) => ({ type: "session", sessionID });

async function ompHost() {
  const fixture = await hook("omp.ts");
  const handlers = new Map();
  const previousOwner = process.env.OMPCODE;
  try {
    delete process.env.OMPCODE;
    fixture.module.default({ on: (name, handler) => handlers.set(name, handler) });
    return { fixture, handlers };
  } finally {
    if (previousOwner === undefined) delete process.env.OMPCODE;
    else process.env.OMPCODE = previousOwner;
  }
}

test("OMP same-directory switches, lazy durability and child isolation", async () => {
  const { fixture, handlers } = await ompHost();
  const directory = await mkdtemp(path.join(tmpdir(), "crit-resume-"));
  let id = "first";
  let file = path.join(directory, "first.jsonl");
  const ctx = { hasUI: true, isIdle: () => true,
    sessionManager: { getSessionId: () => id, getSessionFile: () => file } };
  try {
    await writeFile(file, "durable-first");
    await handlers.get("session_start")({}, ctx);
    assert.equal(fixture.reports.at(-1).identity, file);
    id = "second"; file = path.join(directory, "second.jsonl");
    await handlers.get("session_switch")({ reason: "new" }, ctx);
    assert.equal(fixture.reports.at(-1).identity, null);
    const count = fixture.reports.length;
    const previous = { sessionId: "first", approvalId: "request", reason: "Previous session" };
    await handlers.get("tool_approval_requested")(previous, ctx);
    await handlers.get("session_start")({}, { ...ctx, hasUI: false });
    await handlers.get("agent_start")({}, { ...ctx, sessionManager: { getSessionId: () => "child" } });
    assert.equal(fixture.reports.length, count);
    const current = { ...previous, sessionId: "second", reason: "Current session" };
    await handlers.get("tool_approval_requested")(current, ctx);
    await handlers.get("tool_approval_resolved")(previous, ctx);
    assert.equal(fixture.reports.at(-1).state, "blocked");
    await handlers.get("tool_approval_resolved")(current, ctx);
    assert.equal(fixture.reports.at(-1).state, "idle");
    await writeFile(file, "durable-second");
    await handlers.get("agent_end")({ willContinue: true }, ctx);
    assert.equal(fixture.reports.at(-1).identity, file);
    await rm(file);
    await handlers.get("agent_end")({ willContinue: true }, ctx);
    assert.equal(fixture.reports.at(-1).identity, undefined);
    id = "branched"; file = path.join(directory, "branched.jsonl");
    await writeFile(file, "durable-branched");
    await handlers.get("session_branch")({ reason: "btw" }, ctx);
    assert.equal(fixture.reports.at(-1).identity, file);
    await handlers.get("agent_start")({}, ctx);
    assert.equal(fixture.reports.at(-1).state, "working");
    const oldEnd = handlers.get("agent_end")({ messages: [
      { role: "assistant", stopReason: "error", errorMessage: "previous turn" },
    ] }, ctx);
    await handlers.get("agent_start")({}, ctx);
    await oldEnd;
    assert.equal(fixture.reports.at(-1).state, "working", "an older finishing turn cannot overwrite a new one");
    await handlers.get("session_shutdown")({}, ctx);
  } finally {
    await rm(directory, { recursive: true, force: true });
  }
});

test("OMP clears unanswered prompts on final ends and ignores late replies from cancelled tools", async (t) => {
  const { fixture, handlers } = await ompHost();
  const ctx = { hasUI: true, isIdle: () => true, sessionManager: { getSessionId: () => "root" } };
  const emit = (name, data = {}) => handlers.get(name)(data, ctx);
  const latest = () => fixture.reports.at(-1);
  const approval = { approvalId: "old", reason: "Confirm" };
  const ask = { toolName: "ask", toolCallId: "old", args: { questions: [{ question: "Which file?" }] } };
  t.mock.timers.enable({ apis: ["setTimeout"] });
  await emit("session_start");
  emit("tool_approval_requested", approval);
  await emit("agent_end");
  assert.equal(latest().state, "idle", "end without a matching start");
  emit("agent_start");
  emit("tool_approval_requested", approval);
  emit("tool_execution_start", ask);
  await emit("agent_end", { willContinue: true });
  assert.equal(latest().message, "Which file?");
  await emit("agent_end", { messages: [{ role: "assistant", stopReason: "aborted" }] });
  t.mock.timers.tick(250);
  assert.equal(latest().state, "idle");

  emit("agent_start");
  assert.equal(latest().state, "working");
  emit("tool_approval_requested", { approvalId: "new", reason: "Run tests?" });
  emit("tool_approval_resolved", approval);
  assert.equal(latest().message, "Run tests?");
  emit("tool_execution_start", { toolName: "ask", toolCallId: "new" });
  emit("tool_execution_end", ask);
  assert.equal(latest().message, "Waiting for user input");
  emit("tool_execution_end", { toolName: "ask", toolCallId: "new" });
  assert.equal(latest().message, "Run tests?");
  emit("tool_approval_resolved", { approvalId: "new" });
  assert.equal(latest().state, "working");

  emit("tool_execution_start", ask);
  await emit("agent_end", { messages: [{ role: "assistant", stopReason: "error", errorMessage: "Quota exceeded" }] });
  assert.equal(latest().message, "Quota exceeded");
  emit("tool_approval_requested", approval);
  emit("agent_start");
  assert.equal(latest().state, "working", "fresh starts clear old prompts even without an end");
  const oldEnd = emit("agent_end");
  emit("agent_start");
  emit("tool_approval_requested", approval);
  await oldEnd;
  await emit("agent_end", { willContinue: true });
  assert.equal(latest().message, "Confirm", "a finishing turn cannot clear a newer prompt");
});

test("V2 TUI root boundaries, plugin overlays, reconnect, selection and disposal", async () => {
  const fixture = await hook("opencode-tui.js");
  const host = tuiApi(sessionRoute("root-a"), new Map([
    ["root-a", { id: "root-a" }], ["child", { id: "child", parentID: "root-a" }],
    ["root-b", { id: "root-b" }],
  ]));
  const dispose = await fixture.module.default.setup(host.api);
  const go = async (route) => { host.go(route); fixture.effects.forEach((fn) => fn()); await settle(); };
  await settle();
  assert.equal(fixture.reports.at(-1).identity, "root-a");
  await go(sessionRoute("child"));
  assert.equal(fixture.reports.at(-1).identity, "root-a");
  host.fire("server.connected", {}); await settle();
  assert.equal(fixture.reports.at(-1).identity, "root-a");
  await go({ type: "plugin", id: "diff", name: "diff" });
  host.fire("session.execution.started", { sessionID: "child" });
  assert.equal(fixture.reports.at(-1).state, "working");
  host.fire("form.created", { form: { id: "form", sessionID: "child", title: "Choose a branch", fields: [] } });
  assert.equal(fixture.reports.at(-1).message, "Choose a branch");
  host.fire("form.cancelled", { id: "form", sessionID: "child" });
  assert.equal(fixture.reports.at(-1).state, "working");
  host.fire("session.execution.succeeded", { sessionID: "child" });
  assert.equal(fixture.reports.at(-1).state, "idle");
  await go(sessionRoute("root-b"));
  assert.equal(fixture.reports.at(-1).identity, "root-b");
  host.fire("session.deleted", { sessionID: "root-b" });
  assert.equal(fixture.reports.at(-1).identity, null);
  host.fire("session.idle", { sessionID: "root-b" });
  host.fire("server.connected", {}); await settle();
  assert.equal(fixture.reports.at(-1).identity, null);
  await dispose();
  assert.equal(host.events.size, 0);
  assert.equal(fixture.reports.at(-1).identity, undefined);
});

test("V2 TUI ignores stale lookups and isolates direct child attachment", async () => {
  const fixture = await hook("opencode-tui.js");
  const sessions = new Map([["child", { id: "child", parentID: "root" }], ["root", { id: "root" }],
    ["sibling", { id: "sibling", parentID: "root" }]]);
  const host = tuiApi(sessionRoute("old"), sessions);
  let resolveOld;
  host.api.client.session.get = ({ sessionID }) => sessionID === "old"
    ? new Promise((resolve) => { resolveOld = resolve; }) : Promise.resolve(sessions.get(sessionID));
  host.api.client.session.active = async () => ({ sibling: { type: "running" } });
  const dispose = await fixture.module.default.setup(host.api);
  host.go(sessionRoute("child")); fixture.effects.forEach((fn) => fn()); await settle();
  resolveOld({ id: "old" }); await settle();
  assert.equal(fixture.reports.at(-1).identity, "child");
  assert.ok(!fixture.reports.some((r) => r.state === "working" || r.identity === "old"));
  host.go({ type: "home" }); fixture.effects.forEach((fn) => fn());
  assert.equal(fixture.reports.at(-1).identity, null);
  await dispose();
});

test("V2 startup Home preserves restored selection, including removal before route hydration", async () => {
  for (const removed of [false, true]) {
    const fixture = await hook("opencode-tui.js", "root");
    const host = tuiApi({ type: "home" }, new Map([["child", { id: "child", parentID: "root" }]]));
    const dispose = await fixture.module.default.setup(host.api);
    assert.ok(!fixture.reports.some((r) => r.identity === null));
    if (removed) {
      host.fire("session.deleted", { sessionID: "root" });
      assert.equal(fixture.reports.at(-1).identity, null);
    } else {
      host.go(sessionRoute("child")); fixture.effects.forEach((fn) => fn()); await settle();
      assert.equal(fixture.reports.at(-1).identity, "root");
    }
    await dispose();
  }
});

test("V2 TUI hydration replays terminal permission events and rejects incomplete evidence", async () => {
  const fixture = await hook("opencode-tui.js");
  const host = tuiApi(sessionRoute("root"), new Map([["root", { id: "root" }]]));
  let snapshot;
  host.api.client.permission.request.list = () => new Promise((resolve) => { snapshot = resolve; });
  const dispose = await fixture.module.default.setup(host.api);
  const request = { id: "permission", sessionID: "root", action: "shell", source: { type: "tool", messageID: "msg", id: "call" } };
  host.fire("permission.asked", request);
  host.fire("session.tool.success", { sessionID: "root", assistantMessageID: "msg", id: "call" });
  host.api.client.session.message = { get: async () => ({ content: [{ type: "tool", id: "call", state: { status: "completed" } }] }) };
  snapshot({ data: [request] }); await settle();
  assert.equal(fixture.reports.at(-1).state, "idle");
  host.api.client.permission.request.list = async () => ({ data: [
    { ...request, source: { type: "tool", messageID: "msg" } },
  ] });
  host.api.client.session.message = { get: async () => ({ content: [{ type: "tool", state: { status: "completed" } }] }) };
  host.fire("server.connected", {}); await settle();
  assert.equal(fixture.reports.at(-1).message, "shell", "missing tool IDs cannot prove that a prompt ended");
  host.fire("permission.replied", { sessionID: "root", requestID: request.id });
  assert.equal(fixture.reports.at(-1).state, "idle");
  host.api.client.session.active = async () => { throw Error("disconnected"); };
  host.fire("server.connected", {}); await settle();
  assert.equal(fixture.reports.at(-1).state, "unknown");
  await dispose();
});

async function openCodePromptHost(file, run) {
  const previousArgs = process.argv;
  process.argv = ["node", "opencode", "run", "hello"];
  try {
    const fixture = await hook(file, "root");
    const sessions = new Map([["root", { id: "root" }], ["other", { id: "other" }]]);
    const host = file === "opencode.js" ? serverContext("/workspace", sessions) : tuiApi(sessionRoute("root"), sessions);
    const dispose = await fixture.module.default.setup(host.ctx ?? host.api);
    try {
      await settle();
      await run(host.emit ?? host.fire, () => fixture.reports.at(-1));
    } finally { await dispose(); }
  } finally { process.argv = previousArgs; }
}

for (const file of ["opencode.js", "opencode-tui.js"]) {
  const root = { sessionID: "root" };
  test(`${file} scopes global forms to the current location`, () =>
    openCodePromptHost(file, async (emit, latest) => {
      const here = { directory: "/workspace" };
      const elsewhere = { directory: "/workspace", workspaceID: "other" };
      const form = { id: "f", sessionID: "global", title: "Pick a model" };
      await emit("session.execution.started", root);
      await emit("form.created", { form }, { directory: "/other" });
      await emit("form.created", { form }, elsewhere);
      await emit("form.created", { form });
      assert.equal(latest().state, "working");
      await emit("form.created", { form }, here);
      assert.equal(latest().message, form.title);
      await emit("form.cancelled", form, elsewhere);
      assert.equal(latest().state, "blocked");
      await emit("form.replied", form, here);
      assert.equal(latest().state, "working");
    }));

  test(`${file} clears interrupted prompts and uses the form's unambiguous session`, () =>
    openCodePromptHost(file, async (emit, latest) => {
      await emit("session.created");
      await emit("session.execution.started", root);
      await emit("session.status", root);
      await emit("form.created", root);
      assert.equal(latest().state, "working");
      await emit("permission.asked", { ...root, id: "p", title: "Confirm" });
      assert.equal(latest().state, "blocked");
      await emit("session.execution.interrupted", root);
      assert.equal(latest().state, "idle");
      await emit("form.created", { form: { ...root, id: "f", title: "Choose" } });
      assert.equal(latest().message, "Choose");
      await emit("session.execution.failed", root);
      assert.equal(latest().message, "Agent error");
      await emit("session.execution.started", root);
      assert.equal(latest().state, "working");
      await emit("form.created", { sessionID: "other", form: { ...root, id: "f", title: "Conflicting" } });
      assert.equal(latest().state, "working");
      await emit("form.created", { ...root, form: { id: "f", title: "Choose a branch" } });
      assert.equal(latest().message, "Choose a branch");
      await emit("form.created", { ...root, form: { sessionID: "other", id: "f", title: "Conflicting" } });
      await emit("session.created", { sessionID: "child", parentID: "root" });
      await emit("form.cancelled", { sessionID: "child", id: "f" });
      await emit("form.replied", { ...root, id: "f", form: { sessionID: "other" } });
      assert.equal(latest().message, "Choose a branch");
      await emit("session.execution.interrupted", root);
      assert.equal(latest().state, "idle");
    }));

  test(`${file} only clears prompts belonging to the exact completed tool call`, () =>
    openCodePromptHost(file, async (emit, latest) => {
      const tool = { ...root, assistantMessageID: "m", id: "call" };
      const source = { type: "tool", messageID: "m", id: "call" };
      await emit("session.execution.started", root);
      for (const [origin, event] of [
        [undefined, root],
        [{ type: "tool" }, root],
        [{ type: "tool", id: "call" }, { ...root, id: "call" }],
        [{ type: "tool", messageID: "m" }, { ...root, assistantMessageID: "m" }],
        [{ ...source, type: "other" }, tool],
        [{ ...source, id: "" }, { ...tool, id: "" }],
      ]) {
        await emit("permission.asked", { ...root, id: "p", title: "Confirm", source: origin });
        await emit("session.tool.failed", event);
        assert.equal(latest().message, "Confirm", JSON.stringify(event));
        await emit("permission.replied", { ...root, requestID: "p" });
        assert.equal(latest().state, "working");
      }
      for (const type of ["session.tool.success", "session.tool.failed"]) {
        await emit("form.created", { ...root, form: { id: "f", title: "Choose", source } });
        await emit(type, { ...tool, sessionID: undefined, form: root });
        await emit(type, { ...tool, sessionID: "other" });
        await emit(type, { ...tool, assistantMessageID: "earlier" });
        await emit(type, { ...tool, id: "other" });
        assert.equal(latest().message, "Choose");
        await emit(type, tool);
        assert.equal(latest().state, "working");
      }
    }));
}

test("V2 execution errors survive idle until the next execution", async () => {
  const fixture = await hook("opencode-tui.js");
  const host = tuiApi(sessionRoute("root"), new Map([["root", { id: "root" }]]));
  const dispose = await fixture.module.default.setup(host.api); await settle();
  host.fire("session.execution.failed", { sessionID: "root", error: { message: "Quota exceeded" } });
  host.fire("session.status", { sessionID: "root", status: { type: "idle" } });
  host.fire("session.idle", { sessionID: "root" });
  assert.equal(fixture.reports.at(-1).state, "blocked");
  assert.equal(fixture.reports.at(-1).message, "Quota exceeded");
  host.fire("session.execution.started", { sessionID: "root" });
  assert.equal(fixture.reports.at(-1).state, "working");
  await dispose();
});

test("OpenCode global form snapshots only apply to the selected location", async () => {
  const fixture = await hook("opencode-tui.js", "root");
  const host = tuiApi(sessionRoute("root"), new Map([["root", { id: "root" }]]));
  const data = [{ id: "f", sessionID: "global", title: "Choose a model" }];
  host.api.client.form.list = async () => ({ data, location: { directory: "/other" } });
  const dispose = await fixture.module.default.setup(host.api);
  await settle();
  assert.notEqual(fixture.reports.at(-1).message, "Choose a model");
  host.api.client.form.list = async () => ({ data, location: host.api.location });
  host.fire("server.connected", {});
  await settle();
  assert.equal(fixture.reports.at(-1).message, "Choose a model");
  host.fire("location.shutdown", {}, { directory: "/other" });
  assert.equal(fixture.reports.at(-1).message, "Choose a model");
  host.api.location = undefined;
  host.fire("form.created", { form: data[0] }, { directory: "/workspace" });
  await settle();
  assert.notEqual(fixture.reports.at(-1).message, "Choose a model");
  await dispose();
});

test("a fresh TUI snapshot supersedes permission events from a failed earlier snapshot", async () => {
  const fixture = await hook("opencode-tui.js");
  const host = tuiApi(sessionRoute("root"), new Map([["root", { id: "root" }]]));
  let fail;
  host.api.client.session.active = () => new Promise((_resolve, reject) => { fail = reject; });
  const dispose = await fixture.module.default.setup(host.api);
  host.fire("permission.asked", { sessionID: "root", id: "old", title: "Old request" });
  fail(new Error("disconnected")); await settle();
  host.api.client.session.active = async () => ({});
  host.fire("session.idle", { sessionID: "root" }); await settle();
  assert.equal(fixture.reports.at(-1).state, "idle");
  const count = fixture.reports.length;
  host.fire("session.execution.started", { sessionID: "root" }); await settle();
  assert.equal(fixture.reports.at(-1).state, "working");
  assert.equal(fixture.reports.length, count + 1, "cached session state is reported once per event");
  await dispose();
});

test("V2 local server selection, descendants, errors and unload lifecycle", async () => {
  const previousArgs = process.argv;
  process.argv = ["node", "opencode", "run", "hello"];
  try {
    const fixture = await hook("opencode.js", "restored");
    const host = serverContext("/workspace", new Map([["child", { id: "child", parentID: "restored" }]]));
    const dispose = await fixture.module.default.setup(host.ctx);
    assert.equal(fixture.reports.at(-1).identity, "restored");
    await host.emit("session.created", { sessionID: "child", parentID: "restored" });
    await host.hooks.get("prompt")({ sessionID: "child" });
    assert.equal(fixture.reports.at(-1).identity, "restored");
    await host.emit("session.execution.started", { sessionID: "child" });
    assert.equal(fixture.reports.at(-1).state, "working");
    await host.emit("session.created", { sessionID: "root" });
    await host.emit("session.execution.failed", { sessionID: "root", error: { message: "Quota exceeded" } });
    await host.emit("session.idle", { sessionID: "root" });
    assert.equal(fixture.reports.at(-1).message, "Quota exceeded");
    await host.emit("session.execution.started", { sessionID: "root" });
    assert.equal(fixture.reports.at(-1).state, "working");
    const request = { sessionID: "root", id: "p", title: "Choose", source: { type: "tool", messageID: "m", id: "call" } };
    await host.emit("permission.asked", request);
    assert.equal(fixture.reports.at(-1).state, "blocked");
    await host.emit("session.tool.success", { sessionID: "root", assistantMessageID: "m", id: "call" });
    assert.equal(fixture.reports.at(-1).state, "working");
    await host.emit("session.created", { sessionID: "active-child", parentID: "root" });
    await host.emit("session.execution.started", { sessionID: "active-child" });
    await host.emit("session.deleted", { sessionID: "root" });
    assert.equal(fixture.reports.at(-1).identity, null);
    assert.equal(fixture.reports.at(-1).state, "unknown");
    await dispose();
    assert.equal(fixture.reports.at(-1).state, "unknown");
  } finally { process.argv = previousArgs; }
});

test("V2 attached/server processes do not report local lifecycle", async () => {
  const saved = process.argv;
  try {
    for (const args of [[], ["serve"], ["run", "--attach=http://localhost:4096", "hello"]]) {
      process.argv = ["node", "opencode", ...args];
      const fixture = await hook("opencode.js");
      const dispose = await fixture.module.default.setup(serverContext().ctx);
      assert.equal(fixture.reports.length, 0);
      await dispose();
    }
  } finally { process.argv = saved; }
});

test("V2 shell hooks pin nested ownership and every model hook deduplicates structured notes", async () => {
  const keys = ["CRIT_ENV", "CRIT_BIN", "CRIT_AGENT_PID", "CRIT_SANDBOX_NOTE"];
  const saved = Object.fromEntries(keys.map((key) => [key, process.env[key]]));
  try {
    Object.assign(process.env, { CRIT_ENV: "1", CRIT_AGENT_PID: String(process.pid + 1),
      CRIT_SANDBOX_NOTE: "Scratch goes under $TMPDIR, never /tmp." });
    delete process.env.CRIT_BIN;
    const fixture = await hook("opencode.js");
    const host = serverContext();
    const dispose = await fixture.module.default.setup(host.ctx);
    const shell = { env: {} };
    await host.hooks.get("shell:create.before")(shell);
    assert.deepEqual(shell.env, { CRIT_AGENT_PID: String(process.pid) });
    for (const kind of ["context", "compaction", "generate", "title"]) {
      const event = { system: [{ type: "text", text: "Original" }] };
      await host.hooks.get(kind)(event); await host.hooks.get(kind)(event);
      assert.deepEqual(event.system, [{ type: "text", text: "Original" }, { type: "text", text: process.env.CRIT_SANDBOX_NOTE }]);
    }
    delete process.env.CRIT_ENV; delete process.env.CRIT_SANDBOX_NOTE;
    const outside = { env: {} }; await host.hooks.get("shell:create.before")(outside);
    assert.deepEqual(outside.env, {});
    await dispose();
  } finally {
    for (const key of keys) if (saved[key] === undefined) delete process.env[key]; else process.env[key] = saved[key];
  }
});
