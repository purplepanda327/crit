// Adapted from Herdr's Apache-2.0 OpenCode lifecycle integration.
// Full TUI panes (including attached servers) report selection from the TUI part.
import { Plugin } from "@opencode/plugin";
import { createReporter } from "./reporter.js";
import { createCheckClient, CHECK_INSTRUCTIONS, CHECK_DESCRIPTION } from "./checks.js";

function validID(value) {
  return typeof value === "string" && value.trim().length > 0;
}

function ownsLocalLifecycle() {
  const args = process.argv.slice(2);
  const separator = args.indexOf("--");
  if (separator !== -1) args.splice(separator);
  if (args.some((arg) => arg === "--attach" || arg.startsWith("--attach="))) return false;
  while (args[0] === "--print-logs" || args[0] === "--log-level" || args[0]?.startsWith("--log-level=")) {
    args.splice(0, args[0] === "--log-level" ? 2 : 1);
  }
  return args[0] === "run" || (!['serve', 'web', 'attach'].includes(args[0]) && args.includes("--mini"));
}

let claimed = false;
export default Plugin.define({
  id: "crit.opencode.server",
  async setup(ctx) {
    const directory = ctx.location.directory;
    let checkSession;
    // A TUI server snapshots the environment before the UI claims ownership.
    // Only that unclaimed root or this process may create a check client; a
    // nested OpenCode inherits a different nonempty PID and stays excluded.
    const checks = !process.env.CRIT_AGENT_PID || process.env.CRIT_AGENT_PID === String(process.pid)
      ? createCheckClient({ ...process.env, CRIT_AGENT_PID: String(process.pid) }) : undefined;
    let checkDirectory = directory;
    let disposed = false;
    const controller = new AbortController();
    // The TUI server may have inherited an unclaimed owner. Shell children must
    // inherit this process's PID even when this plugin cannot claim the pane.
    await ctx.shell.hook("create.before", (event) => {
      if (process.env.CRIT_ENV === "1") event.env.CRIT_AGENT_PID = String(process.pid);
    });
    const system = (event) => {
      const notes = [checks && CHECK_INSTRUCTIONS,
        process.env.CRIT_SANDBOX_NOTE];
      for (const note of notes) {
        if (note && !event.system.some((part) => part.type === "text" && part.text === note)) {
          event.system.push({ type: "text", text: note });
        }
      }
    };
    for (const kind of ["context", "compaction", "generate", "title"]) await ctx.session.hook(kind, system);

    async function selectCheckSession(sessionID, session, finish) {
      if (checkSession && checkSession !== sessionID && await finish(checkDirectory) === false) return;
      checkSession = sessionID;
      checkDirectory = session.location?.directory || directory;
    }
    if (checks) {
      await ctx.tool.transform((editor) => editor.add({
        name: "crit_check",
        description: CHECK_DESCRIPTION,
        input: { type: "object", properties: { action: { type: "string", enum: ["acquire", "release", "status"] } },
          required: ["action"], additionalProperties: false },
        async execute({ action }, tool) {
          const session = await ctx.session.get({ sessionID: tool.sessionID });
          if (!session || session.parentID) throw new Error("crit_check belongs to the pane's root session");
          await selectCheckSession(tool.sessionID, session, checks.finish);
          return { content: await checks.execute(action, {
            cwd: checkDirectory, signal: tool.signal,
            progress: (text) => tool.progress({ title: "Crit check", progress: text }),
          }) };
        },
      }));
    }
    const reporter = !claimed && ownsLocalLifecycle() ? createReporter() : undefined;
    if (!reporter && !checks) return () => {};
    if (reporter) claimed = true;
    let selected = process.env.CRIT_RESUME_ID || undefined;
    let state = "unknown";
    let error;
    const parents = new Map();
    const blockers = new Map();
    function switchSession() {
      epoch += 1;
      running.clear();
      for (const [key, request] of blockers) if (request.sessionID !== "global") blockers.delete(key);
    }
    const running = new Set();
    let epoch = 0;
    function root(id) {
      const seen = new Set();
      while (typeof id === "string" && !seen.has(id)) {
        if (id === selected) return id;
        seen.add(id);
        id = parents.get(id);
      }
    }
    function publish() {
      if (!reporter) return;
      const generation = epoch;
      const request = selected && [...blockers.values()].find((request) =>
        request.sessionID === "global" || root(request.sessionID) === selected);
      const working = selected && [...running].some((id) => root(id) === selected);
      return reporter.report(request ? "blocked" : error ? "blocked" : working ? "working" : state,
        request ? request.title || request.message || request.action || "Waiting for user input" : error,
        () => !disposed && generation === epoch, selected ?? null);
    }
    await publish();
    await ctx.session.hook("prompt", async ({ sessionID }) => {
      const session = await ctx.session.get({ sessionID });
      if (!session) return;
      if (session.parentID) { if (reporter) parents.set(sessionID, session.parentID); return; }
      if (checks) await selectCheckSession(sessionID, session, checks.finishLifecycle);
      if (!reporter) return;
      if (selected !== sessionID) switchSession();
      selected = sessionID;
      state = "working";
      error = undefined;
      await publish();
    });
    async function event(event) {
      if (typeof event?.type !== "string") return;
      const data = event.data ?? {};
      const form = event.type.startsWith("form.") ? data.form : undefined;
      const id = data.sessionID ?? form?.sessionID;
      if (form?.sessionID != null && form.sessionID !== id) return;
      const finished = ["session.execution.succeeded", "session.execution.failed",
        "session.execution.interrupted"].includes(event.type);
      const here = event.location?.directory === directory &&
        event.location?.workspaceID === ctx.location.workspaceID;
      if (checks && ((event.type === "location.shutdown" && here) ||
          (checkSession && id === checkSession && (finished || event.type === "session.deleted" ||
            event.type === "session.idle" || (event.type === "session.status" && data.status?.type === "idle"))))) {
        await checks.finishLifecycle(checkDirectory);
      }
      if (!reporter) return;
      if (event.type === "location.shutdown" && here) {
        blockers.clear();
        running.clear();
        state = "unknown";
        error = undefined;
        await publish();
        return;
      }
      if (!validID(id)) return;
      if (id === "global" && (!event.type.startsWith("form.") || !here)) return;
      if (event.type === "session.created") {
        if (data.parentID) parents.set(id, data.parentID);
        else if (!event.location || here) {
          switchSession();
          selected = id;
          state = "idle"; error = undefined;
          await publish();
        }
        return;
      }
      if (id !== "global" && (!selected || root(id) !== selected)) return;
      // Interrupted tools can end without a final permission or form reply.
      if (finished || event.type === "session.deleted") {
        for (const [key, request] of blockers) if (request.sessionID === id) blockers.delete(key);
      }
      switch (event.type) {
        case "permission.asked":
          if (!validID(data.id)) return;
          blockers.set(`${id}:permission:${data.id}`, data);
          break;
        case "form.created":
          if (!validID(form?.id)) return;
          blockers.set(`${id}:form:${form.id}`, { ...form, sessionID: id });
          break;
        case "permission.replied":
          if (!validID(data.requestID)) return;
          blockers.delete(`${id}:permission:${data.requestID}`);
          break;
        case "form.replied":
        case "form.cancelled":
          if (!validID(data.id)) return;
          blockers.delete(`${id}:form:${data.id}`);
          break;
        case "session.tool.success":
        case "session.tool.failed":
          if (!validID(data.assistantMessageID) || !validID(data.id)) return;
          for (const [key, request] of blockers) {
            if (request.sessionID === id && request.source?.type === "tool" &&
                request.source.messageID === data.assistantMessageID && request.source.id === data.id) blockers.delete(key);
          }
          break;
        case "session.execution.started": running.add(id); if (id === selected) { error = undefined; state = "working"; } break;
        case "session.status":
          if (["busy", "retry"].includes(data.status?.type)) {
            running.add(id);
            if (id === selected) { error = undefined; state = "working"; }
          } else if (data.status?.type === "idle") {
            running.delete(id);
            if (id === selected && !error) state = "idle";
          }
          break;
        case "session.execution.failed":
          if (id === selected) { error = data.error?.message || "Agent error"; state = "blocked"; }
          running.delete(id);
          break;
        case "session.execution.succeeded":
        case "session.execution.interrupted":
        case "session.idle":
          running.delete(id);
          if (id === selected && !error) state = "idle";
          break;
        case "session.deleted":
          parents.delete(id); running.delete(id);
          if (id === selected) { epoch += 1; selected = undefined; state = "unknown"; error = undefined; }
          break;
        default: return;
      }
      await publish();
    }
    const events = (async () => {
      for await (const value of ctx.event.subscribe({ signal: controller.signal })) await event(value);
    })().catch(async (cause) => {
      if (controller.signal.aborted) return;
      console.error("Crit OpenCode event stream failed", cause);
      await checks?.finishLifecycle(checkDirectory);
      state = "unknown"; running.clear(); blockers.clear(); error = undefined;
      await publish();
    });
    return async () => {
      disposed = true;
      controller.abort();
      await events;
      await checks?.finishLifecycle(checkDirectory);
      if (reporter) { claimed = false; await reporter.report("unknown"); }
    };
  },
});
