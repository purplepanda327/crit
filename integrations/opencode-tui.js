// Adapted from Herdr src/integration/assets/opencode/herdr-tui-session.js
// (Apache-2.0), specifically its full-TUI lifecycle implementation.
// V2 data subscriptions and reactive router preserve attached-server selection.
import { createEffect, createRoot, on, untrack } from "solid-js";
import { Plugin } from "@opencode/plugin/tui";
import { createReporter } from "./reporter.js";

export default Plugin.define({ id: "crit.opencode.tui", setup: tui });

async function tui(api) {
  const reporter = createReporter();
  if (!reporter) return;
  let disposed = false;
  let context;
  const initial = process.env.CRIT_RESUME_ID;
  let observedSelection = false;
  let selectedBoundary = initial;

  function routeID() {
    const route = api.ui.router.current();
    if (route?.type === "session") return route.sessionID;
    // Plugin routes overlay the current chat; only Home clears it.
    return route?.type === "home" ? undefined : context?.route;
  }
  function current(ctx) {
    return !disposed && context === ctx && routeID() === ctx.route;
  }
  async function read(ctx, request) {
    const result = await request({
      signal: AbortSignal.any([ctx.controller.signal, AbortSignal.timeout(5000)]),
    });
    if (!current(ctx) || result === undefined) throw new Error("Session data unavailable");
    return result;
  }

  // Browsing a descendant retains the originally selected root. A pane attached
  // directly to a child owns only that child's subtree, never its siblings.
  function root(ctx, id) {
    const seen = new Set();
    while (typeof id === "string" && !seen.has(id) && !ctx.deleted.has(id)) {
      seen.add(id);
      if (id === ctx.boundary) return id;
      const session = ctx.sessions.get(id) ?? api.data.session.get(id);
      if (!session) return;
      if (!session.parentID) return id;
      id = session.parentID;
    }
  }
  async function resolveRoot(ctx, id) {
    const seen = new Set();
    while (typeof id === "string" && !seen.has(id) && !ctx.deleted.has(id)) {
      seen.add(id);
      if (id === ctx.boundary) return id;
      let session = ctx.sessions.get(id) ?? api.data.session.get(id);
      if (!session) {
        if (!ctx.lookups.has(id)) {
          const requested = id;
          const lookup = read(ctx, (options) => api.client.session.get({ sessionID: requested }, options));
          ctx.lookups.set(id, lookup);
          lookup.finally(() => ctx.lookups.delete(requested)).catch(() => {});
        }
        session = await ctx.lookups.get(id);
        if (ctx.deleted.has(id)) return;
        session = ctx.sessions.get(id) ?? session;
        if (session.id !== id) throw new Error("Unexpected session identity");
        ctx.sessions.set(id, session);
      }
      if (!session.parentID) return id;
      id = session.parentID;
    }
  }
  function owners(ctx) {
    return new Set([...ctx.statuses.keys(), ...[...ctx.blockers.values()].map((r) => r.sessionID)]);
  }
  function state(ctx) {
    for (const request of ctx.blockers.values()) {
      if (root(ctx, request.sessionID) === ctx.selected) {
        return ["blocked", request.title || request.message || request.action || "Waiting for user input"];
      }
    }
    if (ctx.errors.has(ctx.selected)) return ["blocked", ctx.errors.get(ctx.selected)];
    for (const id of ctx.statuses.keys()) {
      if (root(ctx, id) === ctx.selected) return ["working"];
    }
    if (ctx.hydrated && [...owners(ctx)].every((id) => root(ctx, id) !== undefined)) return ["idle"];
    return ["unknown"];
  }
  function report(ctx) {
    if (!current(ctx) || !ctx.selected) return;
    const selected = ctx.selected;
    const [value, message] = state(ctx);
    void reporter.report(value, message,
      () => current(ctx) && ctx.selected === selected && root(ctx, ctx.route) === selected, selected);
  }
  function reconcile(ctx) {
    if (!current(ctx)) return;
    report(ctx);
    if (ctx.resolving) { ctx.resolveAgain = true; return; }
    ctx.resolving = true;
    void (async () => {
      const ancestor = await resolveRoot(ctx, ctx.route);
      if (!current(ctx) || !ancestor) return;
      const selected = ancestor === ctx.boundary ? ctx.boundary : ctx.route;
      if (selected !== ctx.selected) {
        ctx.boundary = selected;
        ctx.selected = selected;
        selectedBoundary = selected;
      }
      // Identity does not depend on all descendant lifecycle lookups succeeding.
      report(ctx);
      await Promise.all([...owners(ctx)].map((id) => resolveRoot(ctx, id)));
      if (current(ctx)) report(ctx);
    })().catch(() => {}).finally(() => {
      ctx.resolving = false;
      if (ctx.resolveAgain) { ctx.resolveAgain = false; reconcile(ctx); }
    });
  }
  function clearRequests(ctx, matches) {
    for (const [key, request] of ctx.blockers) if (matches(request)) ctx.blockers.delete(key);
  }
  function terminalTool(part) {
    return part?.type === "tool" && ["completed", "error"].includes(part.state?.status);
  }
  function apply(ctx, event) {
    const data = event.data;
    if (!data) return;
    if (["session.tool.success", "session.tool.failed"].includes(event.type)) {
      clearRequests(ctx, (r) => r.sessionID === data.sessionID &&
        r.source?.messageID === data.assistantMessageID && r.source?.id === data.id);
      return;
    }
    const id = data.sessionID ?? data.form?.sessionID;
    if (typeof id !== "string" || ctx.deleted.has(id)) return;
    switch (event.type) {
      case "session.created":
        ctx.sessions.set(id, { id, parentID: data.parentID, location: data.location });
        break;
      case "session.deleted":
        ctx.deleted.add(id);
        ctx.sessions.delete(id);
        ctx.statuses.delete(id);
        ctx.errors.delete(id);
        clearRequests(ctx, (r) => r.sessionID === id);
        if (ctx.selected === id || ctx.boundary === id || (!ctx.selected && ctx.route === id)) {
          ctx.controller.abort();
          context = undefined;
          selectedBoundary = undefined;
          void reporter.report("unknown", undefined, () => !disposed && context === undefined, null);
        }
        break;
      case "session.execution.started":
        ctx.statuses.set(id, "running");
        ctx.errors.delete(id);
        break;
      case "session.execution.succeeded":
      case "session.execution.interrupted":
      case "session.idle":
        ctx.statuses.delete(id);
        break;
      case "session.status":
        if (["busy", "retry"].includes(data.status.type)) {
          ctx.statuses.set(id, "running");
          ctx.errors.delete(id);
        } else ctx.statuses.delete(id);
        break;
      case "session.execution.failed":
        ctx.errors.set(id, data.error.message || "Agent error");
        ctx.statuses.delete(id);
        break;
      case "permission.asked":
        ctx.blockers.set(`permission:${data.id}`, data);
        break;
      case "form.created":
        ctx.blockers.set(`form:${data.form.id}`, data.form);
        break;
      case "permission.replied":
        ctx.blockers.delete(`permission:${data.requestID}`);
        break;
      case "form.replied":
      case "form.cancelled":
        ctx.blockers.delete(`form:${data.id}`);
        break;
    }
  }
  async function hydrate(ctx) {
    if (!current(ctx) || ctx.loading) return;
    ctx.loading = true;
    try {
      const [statuses, permissions, forms] = await Promise.all([
        read(ctx, (options) => api.client.session.active(options)),
        read(ctx, (options) => api.client.permission.request.list({ location: api.location }, options)).then((r) => r.data),
        read(ctx, (options) => api.client.form.list({ location: api.location }, options)).then((r) => r.data),
      ]);
      if (!statuses || typeof statuses !== "object" || Array.isArray(statuses) ||
          !Object.values(statuses).every((s) => s?.type === "running") ||
          !Array.isArray(permissions) || !Array.isArray(forms)) throw new Error("Incomplete session snapshot");
      const messages = new Map();
      const blockers = new Map();
      let validated = true;
      await Promise.all([["permission", permissions], ["form", forms]].flatMap(([kind, requests]) =>
        requests.map(async (request) => {
          if (ctx.deleted.has(request.sessionID)) return;
          if (request.source?.type === "tool") {
            const { messageID, id } = request.source;
            const key = `${request.sessionID}:${messageID}`;
            if (!messages.has(key)) messages.set(key, read(ctx, (options) => api.client.session.message.get({
              sessionID: request.sessionID, messageID,
            }, options)));
            try {
              const message = await messages.get(key);
              if (terminalTool(message.content?.find((p) => p.type === "tool" && p.id === id))) return;
            } catch { validated = false; }
          }
          if (!ctx.deleted.has(request.sessionID)) blockers.set(`${kind}:${request.id}`, request);
        })));
      if (!current(ctx)) return;
      ctx.statuses = new Map(Object.entries(statuses)
        .filter(([id]) => !ctx.deleted.has(id)).map(([id]) => [id, "running"]));
      ctx.blockers = blockers;
      // Replay events received during the snapshot, so a late response cannot
      // resurrect a permission that the user has already answered.
      for (const event of ctx.events) apply(ctx, event);
      ctx.hydrated = validated;
      reconcile(ctx);
    } catch {
      // Unknown is deliberate: unavailable lifecycle evidence is not Idle.
    } finally {
      ctx.loading = false;
      if (ctx.hydrated) ctx.events = [];
    }
  }
  function syncSelection(reset = false) {
    if (disposed) return;
    const id = routeID();
    if (!reset && id === context?.route) return;
    const boundary = selectedBoundary;
    context?.controller.abort();
    context = undefined;
    if (typeof id !== "string" || !id) {
      if (observedSelection || !initial) selectedBoundary = undefined;
      // Startup can briefly be Home before --session's route is installed.
      // Once a chat was observed, Home is an authoritative new-chat selection.
      void reporter.report("unknown", undefined,
        () => !disposed && routeID() === id, observedSelection || !initial ? null : undefined);
      return;
    }
    observedSelection = true;
    void reporter.report("unknown");
    const ctx = {
      route: id, boundary, controller: new AbortController(), sessions: new Map(), lookups: new Map(),
      statuses: new Map(), blockers: new Map(), errors: new Map(), deleted: new Set(),
      events: [], hydrated: false, loading: false, resolving: false,
    };
    context = ctx;
    reconcile(ctx);
    void hydrate(ctx);
  }
  const subscriptions = [
    "session.created", "session.deleted", "session.status", "session.idle",
    "session.execution.started", "session.execution.succeeded", "session.execution.failed", "session.execution.interrupted",
    "permission.asked", "permission.replied", "form.created", "form.replied", "form.cancelled",
    "session.tool.success", "session.tool.failed",
  ].map((type) => api.data.on(type, (event) => {
    syncSelection();
    const ctx = context;
    if (!ctx && type === "session.deleted" && selectedBoundary &&
        event.data.sessionID === selectedBoundary) {
      selectedBoundary = undefined;
      observedSelection = true;
      void reporter.report("unknown", undefined, () => !disposed && !context, null);
    }
    if (!ctx) return;
    if (ctx.loading || !ctx.hydrated) {
      // Bound reconnect-time deltas; restart a snapshot rather than grow forever.
      if (ctx.events.length >= 4096) { syncSelection(true); return; }
      ctx.events.push(event);
    }
    apply(ctx, event);
    reconcile(ctx);
    if (!ctx.hydrated && !ctx.loading) void hydrate(ctx);
  }));
  for (const type of ["server.connected", "location.shutdown"]) {
    subscriptions.push(api.data.on(type, () => syncSelection(true)));
  }
  // OpenCode's plugin loader shares its own Solid runtime, so this tracks the
  // route getter without a timer or dependency installed into the user's config.
  const disposeRoute = createRoot((dispose) => {
    createEffect(on(routeID, () => untrack(() => syncSelection())));
    return dispose;
  });
  syncSelection();
  return async () => {
    disposed = true;
    context?.controller.abort();
    disposeRoute();
    for (const unsubscribe of subscriptions) unsubscribe();
    await reporter.report("unknown");
  };
}
