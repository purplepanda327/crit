import assert from "node:assert/strict";
import { chmod, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import os, { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { createCheckClient, CHECK_INSTRUCTIONS } from "./checks.js";

// Stateful subprocess boundary: requests persist until cancellation/release, and
// manual ownership deliberately survives automatic release. No Docker/model calls.
async function fixture(t, initial = {}, platform = "linux") {
  t.mock.method(os, "platform", () => platform);
  const directory = await mkdtemp(path.join(tmpdir(), "crit-check-hooks-"));
  const cleanup = [];
  let client;
  t.after(async () => {
    try {
      for (const dispose of cleanup) await dispose();
      await client?.finish(directory);
    } finally {
      await rm(directory, { recursive: true, force: true });
    }
  });
  const state = path.join(directory, "state.json");
  const bin = path.join(directory, "crit executable; not a shell");
  await writeFile(state, JSON.stringify({ releases: 0, ...initial }));
  await writeFile(bin, `#!${process.execPath}
const fs = require("node:fs");
const file = process.env.FIXTURE_STATE;
const read = () => JSON.parse(fs.readFileSync(file, "utf8"));
const save = value => fs.writeFileSync(file, JSON.stringify(value));
const args = process.argv.slice(2);
if (args[0] !== "check") process.exit(10);
const state = read();
if (args[1] === "acquire") {
  state.pid = process.pid;
  state.repo = args[args.indexOf("--repo") + 1];
  state.owner = [process.env.CRIT_WINDOW_PID, process.env.CRIT_SESSION, process.env.CRIT_AGENT_PID];
  if (state.wait) {
    state.queued = true; save(state);
    process.on("SIGTERM", () => { const s = read(); s.queued = false; s.cancelled = true; save(s); process.exit(0); });
    process.stderr.write("Waiting for exclusive check turn\\n");
    setInterval(() => {}, 60000);
  } else {
    state.active = true; save(state);
    process.stdout.write(JSON.stringify({ phase: "active", endpoint: "http://127.0.0.1:4321" }));
  }
} else if (args[1] === "release") {
  if (!args.includes("--automatic")) process.exit(11);
  if (state.failRelease) { process.stderr.write("temporarily unavailable"); process.exit(13); }
  state.releases++; state.active = false; state.queued = false; save(state);
  process.stdout.write(JSON.stringify(state));
} else if (args[1] === "status") {
  if (state.fail) { process.stderr.write("bad health: " + "x".repeat(80000)); process.exitCode = 2; }
  else process.stdout.write(JSON.stringify(state));
} else process.exit(12);
`);
  await chmod(bin, 0o700);
  const env = { ...process.env, CRIT_ENV: "1", CRIT_BIN: bin, CRIT_WINDOW_PID: "1234",
    CRIT_SESSION: "18446744073709551615", CRIT_AGENT_PID: String(process.pid), FIXTURE_STATE: state };
  client = createCheckClient(env);
  return { directory, env, client, cleanup, state: async () => JSON.parse(await readFile(state, "utf8")) };
}

function ready() {
  let resolve;
  const promise = new Promise((done) => { resolve = done; });
  return { promise, progress: resolve };
}

test("unused optional client never invokes the checker, even when its executable is unavailable", async (t) => {
  const f = await fixture(t);
  const client = createCheckClient({ ...f.env, CRIT_BIN: path.join(f.directory, "missing-crit") });
  await client.finish(f.directory);
  await client.execute("release", { cwd: f.directory });
  await assert.rejects(client.execute("acquire", { signal: AbortSignal.abort(new Error("not requested")) }), /not requested/);
  await client.finish(f.directory);
  assert.equal((await f.state()).releases, 0);
});

test("queued native acquisition abort kills its client and removes pending ownership", async (t) => {
  const f = await fixture(t, { wait: true, manual: true });
  const controller = new AbortController();
  const waiting = ready();
  const acquisition = f.client.execute("acquire", { cwd: f.directory, signal: controller.signal, progress: waiting.progress });
  const rejected = assert.rejects(acquisition, /cancelled by user/);
  await waiting.promise;
  const pid = (await f.state()).pid;
  controller.abort(new Error("cancelled by user"));
  await rejected;
  const state = await f.state();
  assert.equal(state.cancelled, true);
  assert.equal(state.queued, false);
  assert.equal(state.manual, true);
  assert.throws(() => process.kill(pid, 0), { code: "ESRCH" });
});

test("finish drains a queued acquisition before a subsequent turn can acquire", async (t) => {
  const f = await fixture(t, { wait: true });
  const waiting = ready();
  const acquisition = f.client.execute("acquire", { cwd: f.directory, progress: waiting.progress });
  const rejected = assert.rejects(acquisition, /Agent turn ended/);
  await waiting.promise;
  await f.client.finish(f.directory);
  await rejected;
  const state = await f.state();
  assert.equal(state.cancelled, true);
  assert.equal(state.active, false);
  assert.equal(state.queued, false);
  assert.ok(state.releases >= 1);
});

test("cancelling a second acquire preserves an already-held automatic turn", async (t) => {
  const f = await fixture(t);
  await f.client.execute("acquire", { cwd: f.directory });
  await writeFile(path.join(f.directory, "state.json"), JSON.stringify({ ...await f.state(), wait: true }));
  const waiting = ready();
  const controller = new AbortController();
  const repeated = f.client.execute("acquire", { cwd: f.directory, signal: controller.signal, progress: waiting.progress });
  const rejected = assert.rejects(repeated, /cancel repeat/);
  await waiting.promise;
  controller.abort(new Error("cancel repeat"));
  await rejected;
  assert.equal((await f.state()).active, true);
  assert.equal((await f.state()).releases, 0);
  await f.client.finish(f.directory);
  assert.equal((await f.state()).releases, 1);
});

test("exact argument boundaries and owner identity survive acquisition, manual turn survives finish", async (t) => {
  const f = await fixture(t, { manual: true });
  const repo = path.join(f.directory, "checkout with spaces; $(not-a-shell)");
  const view = JSON.parse(await f.client.execute("acquire", { cwd: repo }));
  assert.equal(view.endpoint, "http://127.0.0.1:4321");
  let state = await f.state();
  assert.equal(state.repo, repo);
  assert.deepEqual(state.owner, [f.env.CRIT_WINDOW_PID, f.env.CRIT_SESSION, String(process.pid)]);
  await f.client.finish(f.directory);
  state = await f.state();
  assert.equal(state.active, false);
  assert.equal(state.manual, true);
  assert.equal(state.releases, 1);
  await f.client.finish(f.directory);
  assert.equal((await f.state()).releases, 1, "already-released turns need no lifecycle CLI request");
});

test("already-aborted acquisition creates no queued client; errors and progress stay bounded", async (t) => {
  const f = await fixture(t, { fail: true });
  await assert.rejects(f.client.execute("acquire", { signal: AbortSignal.abort(new Error("already aborted")) }), /already aborted/);
  assert.equal((await f.state()).pid, undefined);
  const chunks = [];
  await assert.rejects(f.client.execute("status", { progress: (text) => chunks.push(text) }), (error) => error.message.length <= 32768);
  assert.ok(chunks.length > 0);
  assert.ok(chunks.every((chunk) => chunk.length <= 2048));
  assert.equal(createCheckClient({ ...f.env, CRIT_AGENT_PID: String(process.pid + 1) }), undefined);
});

async function loadHook(name) {
  let source = await readFile(new URL(name, import.meta.url), "utf8");
  const reporter = `export const createReporter = () => ({ report: async () => {} });`;
  source = source.replace('"./reporter.js"', JSON.stringify(`data:text/javascript,${encodeURIComponent(reporter)}`));
  source = source.replace('"./checks.js"', JSON.stringify(new URL("./checks.js", import.meta.url).href));
  // API-shaped registration fixture only; subprocess/ownership behavior is real.
  const sdk = `export const Plugin = { define: value => value };`;
  source = source.replace('"@opencode/plugin"', JSON.stringify(`data:text/javascript,${encodeURIComponent(sdk)}`));
  return import(`data:text/javascript,${encodeURIComponent(source)}#${Math.random()}`);
}

async function launchEnv(t, env) {
  const keys = [...new Set([...Object.keys(env), "OMPCODE"])];
  const before = Object.fromEntries(keys.map((key) => [key, process.env[key]]));
  Object.assign(process.env, env);
  delete process.env.OMPCODE;
  t.after(() => {
    for (const key of keys) {
      if (before[key] === undefined) delete process.env[key];
      else process.env[key] = before[key];
    }
  });
}

async function openCodeHost(f) {
  const directory = f.directory;
  const hooks = new Map();
  const tools = new Map();
  let next, accepted;
  const dispose = await (await loadHook("opencode.js")).default.setup({
    location: { directory },
    shell: { hook: async (name, fn) => hooks.set(`shell:${name}`, fn) },
    session: {
      get: async ({ sessionID }) => sessionID === "unknown" ? undefined
        : { id: sessionID, location: { directory }, ...(sessionID === "child" ? { parentID: "root" } : {}) },
      hook: async (name, fn) => hooks.set(name, fn),
    },
    tool: { transform: async (fn) => {
      assert.equal(fn({ add: (tool) => { tools.set(tool.name, tool); } }), undefined);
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
  });
  f.cleanup.push(dispose);
  return { hooks, tool: tools.get("crit_check"), dispose,
    async emit(type, data) {
      await new Promise((resolve) => { accepted = resolve; next({ value: { type, data }, done: false }); });
    } };
}

test("OMP continuation retains automatic turn; final/abort and shutdown drain it", async (t) => {
  const f = await fixture(t, { manual: true });
  await launchEnv(t, f.env);
  const hook = await loadHook("omp.ts");
  const handlers = new Map();
  let tool;
  hook.default({ on: (name, fn) => handlers.set(name, fn), registerTool: (value) => { tool = value; },
    zod: { object: (value) => value, enum: (value) => value } });
  const ctx = { cwd: f.directory, hasUI: true, isIdle: () => true,
    sessionManager: { getSessionId: () => "root", getSessionFile: () => undefined } };
  await handlers.get("session_start")({}, ctx);
  assert.equal((await f.state()).releases, 0);
  f.cleanup.push(() => handlers.get("session_shutdown")({}, ctx));
  const prompt = handlers.get("before_agent_start")({ systemPrompt: ["user instruction"] }, ctx);
  assert.equal(prompt.systemPrompt[0], "user instruction");
  await handlers.get("agent_start")({}, ctx);
  await handlers.get("agent_end")({ messages: [] }, ctx);
  assert.equal((await f.state()).releases, 0, "ordinary turns never contact the optional checker");
  await tool.execute("call", { action: "acquire" }, undefined, undefined, ctx);
  await handlers.get("agent_end")({ willContinue: true }, ctx);
  assert.equal((await f.state()).active, true);
  await handlers.get("agent_end")({ messages: [{ role: "assistant", stopReason: "aborted" }] }, ctx);
  assert.equal((await f.state()).active, false);
  assert.equal((await f.state()).manual, true);
  await tool.execute("call", { action: "acquire" }, undefined, undefined, ctx);
  await handlers.get("session_shutdown")({}, ctx);
  assert.equal((await f.state()).active, false);
});

test("OpenCode root idle/error, cancellation, selection switch and disposal release automatic ownership", async (t) => {
  const f = await fixture(t, { manual: true });
  await launchEnv(t, f.env);
  const host = await openCodeHost(f);
  const ctx = { sessionID: "root", signal: new AbortController().signal, progress: async () => {} };
  assert.deepEqual(host.tool.input, { type: "object",
    properties: { action: { type: "string", enum: ["acquire", "release", "status"] } },
    required: ["action"], additionalProperties: false });
  const system = { system: [] };
  await host.hooks.get("context")(system);
  await host.hooks.get("context")(system);
  assert.equal(system.system.filter((part) => part.type === "text" && part.text === CHECK_INSTRUCTIONS).length, 1);
  const acquire = async () => {
    const result = await host.tool.execute({ action: "acquire" }, ctx);
    assert.equal(JSON.parse(result.content).phase, "active");
  };
  const event = (type, data = {}) => host.emit(type, { sessionID: "root", ...data });
  await host.hooks.get("prompt")({ sessionID: "root" });
  await event("session.status", { status: { type: "idle" } });
  assert.equal((await f.state()).releases, 0, "ordinary turns never contact the optional checker");
  await acquire();
  await host.hooks.get("prompt")({ sessionID: "child" });
  await event("session.execution.succeeded", { sessionID: "child" });
  assert.equal((await f.state()).active, true, "child activity cannot release the root turn");
  await assert.rejects(host.tool.execute({ action: "acquire" }, { ...ctx, sessionID: "child" }), /root session/);
  await assert.rejects(host.tool.execute({ action: "status" }, { ...ctx, sessionID: "unknown" }), /root session/);
  await event("session.status", { status: { type: "idle" } });
  assert.equal((await f.state()).active, false);
  await acquire();
  await event("session.execution.interrupted", { reason: "user" });
  assert.equal((await f.state()).active, false);
  await acquire();
  await host.hooks.get("prompt")({ sessionID: "other" });
  assert.equal((await f.state()).active, false);
  for (const type of ["session.execution.succeeded", "session.execution.failed", "session.deleted"]) {
    await acquire();
    await event(type, type.endsWith("failed") ? { error: { type: "provider", message: "Failed" } } : {});
    assert.equal((await f.state()).active, false, `${type} releases automatic ownership`);
  }
  await acquire();
  await host.dispose();
  assert.equal((await f.state()).active, false);
  assert.equal((await f.state()).manual, true);
});

test("OpenCode abort signal interrupts a native tool queued on the CLI", async (t) => {
  const f = await fixture(t, { wait: true });
  await launchEnv(t, f.env);
  const host = await openCodeHost(f);
  const controller = new AbortController();
  const waiting = ready();
  const acquisition = host.tool.execute({ action: "acquire" }, {
    sessionID: "root", signal: controller.signal,
    progress: waiting.progress,
  });
  const rejected = assert.rejects(acquisition, /native abort/);
  await waiting.promise;
  controller.abort(new Error("native abort"));
  await rejected;
  assert.equal((await f.state()).cancelled, true);
  assert.equal((await f.state()).queued, false);
  await host.dispose();
});

test("OpenCode keeps processing lifecycle events after a transient check cleanup failure", { timeout: 5000 }, async (t) => {
  const f = await fixture(t, { failRelease: true });
  await launchEnv(t, f.env);
  const warnings = t.mock.method(console, "warn", () => {});
  const host = await openCodeHost(f);
  const tool = { sessionID: "root", progress: () => {} };
  await host.tool.execute({ action: "acquire" }, tool);
  await host.emit("session.idle", { sessionID: "root" });
  assert.equal(warnings.mock.callCount(), 1);
  assert.equal((await f.state()).active, true);
  await writeFile(path.join(f.directory, "state.json"), JSON.stringify({ ...await f.state(), failRelease: false }));
  await host.emit("session.idle", { sessionID: "root" });
  assert.equal((await f.state()).active, false);
});

test("OMP session shutdown cancels an outstanding queued native tool", async (t) => {
  const f = await fixture(t, { wait: true });
  await launchEnv(t, f.env);
  const hook = await loadHook("omp.ts");
  const handlers = new Map();
  let tool;
  hook.default({ on: (name, fn) => handlers.set(name, fn), registerTool: (value) => { tool = value; },
    zod: { object: (value) => value, enum: (value) => value } });
  const ctx = { cwd: f.directory, hasUI: true, isIdle: () => true,
    sessionManager: { getSessionId: () => "root", getSessionFile: () => undefined } };
  await handlers.get("session_start")({}, ctx);
  f.cleanup.push(() => handlers.get("session_shutdown")({}, ctx));
  const waiting = ready();
  const acquisition = tool.execute("queued", { action: "acquire" }, undefined, waiting.progress, ctx);
  const rejected = assert.rejects(acquisition, /Agent turn ended/);
  await waiting.promise;
  await handlers.get("session_shutdown")({}, ctx);
  await rejected;
  assert.equal((await f.state()).cancelled, true);
  assert.equal((await f.state()).queued, false);
});

test("OpenCode private server accepts an unclaimed TUI owner snapshot but excludes nested processes", async (t) => {
  const f = await fixture(t);
  await launchEnv(t, { ...f.env, CRIT_AGENT_PID: "" });
  const root = await openCodeHost(f);
  assert.ok(root.tool, "a private server loads before the TUI claims its PID");
  await root.tool.execute({ action: "acquire" }, {
    sessionID: "root", signal: new AbortController().signal, progress: async () => {},
  });
  assert.equal((await f.state()).owner[2], String(process.pid));
  await root.dispose();
  process.env.CRIT_AGENT_PID = String(process.pid + 1);
  const nested = await openCodeHost(f);
  assert.equal(nested.tool, undefined, "inherited ownership cannot be claimed by a nested OpenCode");
  const prompt = { system: [] };
  await nested.hooks.get("context")(prompt);
  assert.ok(!prompt.system.some((part) => part.text === CHECK_INSTRUCTIONS));
  assert.equal(nested.hooks.has("prompt"), false, "a nested process needs no session lookup");
  await nested.dispose();
});

test("Darwin agents report lifecycle without advertising the Linux check coordinator", async (t) => {
  const f = await fixture(t, {}, "darwin");
  assert.equal(f.client, undefined);
  await launchEnv(t, { ...f.env, CRIT_SANDBOX_NOTE: "Use the pane scratch directory" });
  const host = await openCodeHost(f);
  assert.equal(host.tool, undefined);
  const prompt = { system: [] };
  await host.hooks.get("context")(prompt);
  assert.deepEqual(prompt.system, [{ type: "text", text: process.env.CRIT_SANDBOX_NOTE }]);
  const handlers = new Map();
  (await loadHook("omp.ts")).default({
    on: (name, fn) => handlers.set(name, fn),
    registerTool: () => assert.fail("unexpected check tool"),
  });
  assert.ok(handlers.has("session_start"));
  assert.equal(handlers.has("before_agent_start"), false);
});
