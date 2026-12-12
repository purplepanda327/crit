// Adapted from Herdr src/integration/assets/opencode/herdr-tui-session.js
// (Apache-2.0), specifically its full-TUI lifecycle implementation.
// V2 data subscriptions and reactive router preserve attached-server selection.
import { createEffect, createRoot, on, untrack } from "solid-js";
import { Plugin } from "@opencode/plugin/tui";
import { createReporter } from "./reporter.js";

export default Plugin.define({ id: "crit.opencode.tui", setup: tui });

function validID(value) {
  return typeof value === "string" && value.trim().length > 0;
}

async function tui(api) {
  const reporter = createReporter();
  if (!reporter) return;
  let disposed = false;
  let context;
  const initial = process.env.CRIT_RESUME_ID;
  let observedSelection = false;
  let selectedBoundary = initial;
  let deletedRoute;

  function routeID() {
    const route = api.ui.router.current();
    if (route?.type === "session") return route.sessionID;
    // Plugin routes overlay the current chat; only Home clears it.
    return route?.type === "home" ? undefined : context?.route;
  }
  function sameLocation(a, b) {
    return a?.directory === b?.directory && a?.workspaceID === b?.workspaceID;
  }
  function current(ctx) {
    return !disposed && context === ctx && routeID() === ctx.route && sameLocation(ctx.location, api.location);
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
    const ids = new Set(ctx.statuses.keys());
    for (const request of ctx.blockers.values()) {
      if (request.sessionID !== "global") ids.add(request.sessionID);
    }
    return ids;
  }
  function state(ctx) {
    let unknownOwner = false;
    for (const request of ctx.blockers.values()) {
      const owner = request.sessionID === "global" ? ctx.selected : root(ctx, request.sessionID);
      if (owner === ctx.selected) {
        return ["blocked", request.title || request.message || request.action || "Waiting for user input"];
      }
      if (!owner) unknownOwner = true;
    }
    if (ctx.errors.has(ctx.selected)) return ["blocked", ctx.errors.get(ctx.selected)];
    for (const id of ctx.statuses.keys()) {
      const owner = root(ctx, id);
      if (owner === ctx.selected) return ["working"];
      if (!owner) unknownOwner = true;
    }
    if (ctx.hydrated && !unknownOwner) return ["idle"];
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
    function select(ancestor) {
      const selected = ancestor === ctx.boundary ? ctx.boundary : ctx.route;
      ctx.boundary = selected;
      ctx.selected = selected;
      selectedBoundary = selected;
    }
    const known = root(ctx, ctx.route);
    if (known) select(known);
    report(ctx);
    const unresolved = [...owners(ctx)].filter((id) => !root(ctx, id));
    if (known && !unresolved.length) return;
    if (ctx.resolving) { ctx.resolveAgain = true; return; }
    ctx.resolving = true;
    void (async () => {
      if (!known) {
        const ancestor = await resolveRoot(ctx, ctx.route);
        if (!current(ctx) || !ancestor) return;
        select(ancestor);
        // Identity does not depend on every descendant lookup succeeding.
        report(ctx);
      }
      if (unresolved.length) {
        await Promise.all(unresolved.map((id) => resolveRoot(ctx, id)));
        if (current(ctx)) report(ctx);
      }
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
    const data = event?.data;
    if (!data || typeof event.type !== "string") return;
    const form = event.type.startsWith("form.") ? data.form : undefined;
    const id = data.sessionID ?? form?.sessionID;
    if (form?.sessionID != null && form.sessionID !== id) return;
    if (!validID(id) || ctx.deleted.has(id)) return;
    // Location-wide forms have no session ancestry. Only the current
    // location's snapshot or an explicitly matching event can supply them.
    if (id === "global" && (!event.type.startsWith("form.") ||
        !event.location?.directory || !sameLocation(event.location, ctx.location))) return;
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
          deletedRoute = ctx.route;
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
        clearRequests(ctx, (r) => r.sessionID === id);
        ctx.statuses.delete(id);
        break;
      case "session.idle":
        ctx.statuses.delete(id);
        break;
      case "session.status":
        if (["busy", "retry"].includes(data.status?.type)) {
          ctx.statuses.set(id, "running");
          ctx.errors.delete(id);
        } else if (data.status?.type === "idle") ctx.statuses.delete(id);
        break;
      case "session.execution.failed":
        clearRequests(ctx, (r) => r.sessionID === id);
        ctx.errors.set(id, data.error?.message || "Agent error");
        ctx.statuses.delete(id);
        break;
      case "permission.asked":
        if (!validID(data.id)) return;
        ctx.blockers.set(`${id}:permission:${data.id}`, data);
        break;
      case "form.created":
        if (!validID(form?.id)) return;
        ctx.blockers.set(`${id}:form:${form.id}`, { ...form, sessionID: id });
        break;
      case "permission.replied":
        if (!validID(data.requestID)) return;
        ctx.blockers.delete(`${id}:permission:${data.requestID}`);
        break;
      case "form.replied":
      case "form.cancelled":
        if (!validID(data.id)) return;
        ctx.blockers.delete(`${id}:form:${data.id}`);
        break;
      case "session.tool.success":
      case "session.tool.failed":
        if (!validID(data.assistantMessageID) || !validID(data.id)) return;
        clearRequests(ctx, (r) => r.sessionID === id && r.source?.type === "tool" &&
          r.source.messageID === data.assistantMessageID && r.source.id === data.id);
        break;
    }
  }
  async function hydrate(ctx) {
    if (!current(ctx) || ctx.loading) return;
    ctx.loading = true;
    // Only deltas received after this snapshot starts can supersede it.
    ctx.events = [];
    try {
      const [statuses, permissions, formList] = await Promise.all([
        read(ctx, (options) => api.client.session.active(options)),
        read(ctx, (options) => api.client.permission.request.list({ location: ctx.location }, options)).then((r) => r.data),
        read(ctx, (options) => api.client.form.list({ location: ctx.location }, options)),
      ]);
      const { data: forms, location } = formList;
      if (location && (location.directory !== ctx.location?.directory ||
          (location.workspaceID != null && location.workspaceID !== ctx.location?.workspaceID))) {
        throw new Error("Unexpected form location");
      }
      if (!statuses || typeof statuses !== "object" || Array.isArray(statuses) ||
          !Object.values(statuses).every((s) => s?.type === "running") ||
          !Array.isArray(permissions) || !Array.isArray(forms)) throw new Error("Incomplete session snapshot");
      const messages = new Map();
      const blockers = new Map();
      let validated = true;
      await Promise.all([["permission", permissions], ["form", forms]].flatMap(([kind, requests]) =>
        requests.map(async (request) => {
          if (!validID(request?.sessionID) || !validID(request.id)) { validated = false; return; }
          if (ctx.deleted.has(request.sessionID)) return;
          if (request.sessionID === "global") {
            if (kind === "form" && ctx.location?.directory) blockers.set(`global:form:${request.id}`, request);
            return;
          }
          if (request.source?.type === "tool" && validID(request.source.messageID) && validID(request.source.id)) {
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
          if (!ctx.deleted.has(request.sessionID)) blockers.set(`${request.sessionID}:${kind}:${request.id}`, request);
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
    // The router and session cache can lag the deletion event until navigation.
    if (deletedRoute && id === deletedRoute) return;
    deletedRoute = undefined;
    if (!reset && id === context?.route && (!context || sameLocation(context.location, api.location))) return;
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
      route: id, location: api.location, boundary, controller: new AbortController(), sessions: new Map(), lookups: new Map(),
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
        event?.data?.sessionID === selectedBoundary) {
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
  subscriptions.push(api.data.on("server.connected", () => syncSelection(true)));
  subscriptions.push(api.data.on("location.shutdown", (event) => {
    if (!event?.location || sameLocation(event.location, api.location)) syncSelection(true);
  }));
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
