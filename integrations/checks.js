// Opt-in launch-scoped client. Unused lifecycle hooks never contact the checker;
// the coordinator owns FIFO, liveness and automatic/manual ownership checks.
import { spawn } from "node:child_process";
import os from "node:os";
import { isAbsolute } from "node:path";

export const CHECK_INSTRUCTIONS = `Shared checking is optional. Run normal project commands, including Docker/Compose commands, directly unless the user or project explicitly requires shared coordination; they do not depend on Crit's checker being available. When shared checking is requested, acquire crit_check (action acquire); it waits FIFO and returns the owner's service endpoints. Use those endpoints, and run coordinated host check processes with "$CRIT_BIN" check exec -- PROGRAM ARGS. Release an acquired turn in finally, including failures/aborts. Manual/UI-pinned turns are not released by agent lifecycle cleanup.`;
export const CHECK_DESCRIPTION = "Opt into the project's exclusive shared checking environment (FIFO, cancellable), release this agent's automatic turn, or inspect status and service endpoints. Normal project commands do not require this tool. Actions: acquire, release, status.";
const LIMIT = 32 * 1024;

export function createCheckClient(env = process.env) {
  if (os.platform() !== "linux" || env.CRIT_ENV !== "1" || !isAbsolute(env.CRIT_BIN || "") || !env.CRIT_WINDOW_PID || !env.CRIT_SESSION ||
      env.CRIT_AGENT_PID !== String(process.pid)) return;
  // Snapshot launch identity; unrelated nested harnesses cannot retarget this client.
  const ownerEnv = { ...env };
  const pending = new Set();
  let finishing;
  let needsRelease = false;
  let acquired = false;
  // Acquisition may race cancellation, so cleanup remains necessary until an
  // automatic release succeeds. Ordinary turns never set this obligation.

  function run(action, { cwd, signal, progress } = {}) {
    if (signal?.aborted) return Promise.reject(signal.reason ?? new Error("Check cancelled"));
    const args = ["check", action];
    if (action === "release") args.push("--automatic");
    if (cwd) args.push("--repo", cwd);
    return new Promise((resolve, reject) => {
      let output = "";
      let errors = "";
      let killTimer;
      const child = spawn(ownerEnv.CRIT_BIN, args, { env: ownerEnv, stdio: ["ignore", "pipe", "pipe"] });
      const abort = () => {
        child.kill("SIGTERM");
        killTimer = setTimeout(() => child.kill("SIGKILL"), 1000);
        killTimer.unref?.();
      };
      signal?.addEventListener("abort", abort, { once: true });
      if (signal?.aborted) abort();
      child.stdout.setEncoding("utf8").on("data", (text) => { output = (output + text).slice(-LIMIT); });
      child.stderr.setEncoding("utf8").on("data", (text) => {
        errors = (errors + text).slice(-LIMIT);
        progress?.(text.slice(-2048));
      });
      const clean = () => { clearTimeout(killTimer); signal?.removeEventListener("abort", abort); };
      child.on("error", (error) => { clean(); reject(error); });
      child.on("close", (code, killed) => {
        clean();
        if (signal?.aborted) reject(signal.reason ?? new Error("Check cancelled"));
        else if (code !== 0) reject(new Error(errors.trim() || `crit check ${action} exited ${code ?? killed}`));
        else resolve(output.trim() || errors.trim() || `Check ${action} complete`);
      });
    });
  }

  async function execute(action, options = {}) {
    if (!["acquire", "release", "status"].includes(action)) throw new Error("Unknown crit_check action");
    if (action === "release") return finish(options.cwd);
    if (finishing) await finishing;
    if (action !== "acquire") return run(action, options);
    if (options.signal?.aborted) throw options.signal.reason ?? new Error("Check cancelled");
    const controller = new AbortController();
    const abort = () => controller.abort(options.signal.reason);
    options.signal?.addEventListener("abort", abort, { once: true });
    if (options.signal?.aborted) abort();
    const entry = { controller, done: run(action, { ...options, signal: controller.signal }) };
    pending.add(entry);
    needsRelease = true;
    try {
      const result = await entry.done;
      acquired = true;
      return result;
    } catch (error) {
      pending.delete(entry);
      // The coordinator grants ownership to the pane, so releasing for a
      // failed duplicate would also revoke another tool call's held turn.
      if (!pending.size && !acquired && !finishing) await finish(options.cwd);
      throw error;
    } finally {
      pending.delete(entry);
      options.signal?.removeEventListener("abort", abort);
    }
  }

  async function release(cwd) {
    if (!needsRelease) return "No automatic check turn to release";
    const result = await run("release", { cwd });
    needsRelease = false;
    acquired = false;
    return result;
  }

  function finish(cwd) {
    if (finishing) return finishing;
    if (!needsRelease) return Promise.resolve("No automatic check turn to release");
    for (const entry of pending) entry.controller.abort(new Error("Agent turn ended"));
    finishing = (async () => {
      await Promise.allSettled([...pending].map((entry) => entry.done));
      return release(cwd);
    })().finally(() => { finishing = undefined; });
    return finishing;
  }
  // Lifecycle notifications must still reach Crit when optional check cleanup
  // fails. Keep the obligation for the next notification or explicit release.
  async function finishLifecycle(cwd) {
    try {
      await finish(cwd);
      return true;
    } catch (error) {
      console.warn("Crit check cleanup failed:", error.message);
      return false;
    }
  }
  return { execute, finish, finishLifecycle };
}
