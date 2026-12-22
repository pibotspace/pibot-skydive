// Pi Bot through ACP (Agent Client Protocol: JSON-RPC 2.0, one JSON object per line on stdio).
// `pibot acp` without --data attaches to the running desktop app, so the run uses the desktop's
// real computer host: Cua, the macOS driver, and skydive as its input guard (whatever build of
// input-guard.node that app loads). One ACP session per task; the hand-back continues it.
//
// Needs (see docs/benchmark.md): a Pi Bot desktop dev build from the same checkout as the CLI
// (attach refuses any other build), signed in to a model, with computer use allowed for the
// granted apps beforehand, so no consent dialog waits on the screen during a run.
//
//   PIBOT_REPO=/path/to/PiBot (a checkout with apps/cli), or --pibot-repo
import { spawn } from "node:child_process";
import { existsSync, mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve, sep } from "node:path";

const APPROVAL_KINDS = new Set(["allow_once", "allow_always", "reject_once", "reject_always"]);
const FILE_CATEGORIES = new Set(["read_file", "write_file", "list_dir"]);
const COMMAND_CATEGORIES = new Set(["command", "run_command"]);

/** Whether `path` is the bench folder or inside it (case-insensitive on Windows). */
function insideRoot(path, root) {
  const norm = (p) => {
    const full = resolve(p);
    return process.platform === "win32" ? full.toLowerCase() : full;
  };
  const r = norm(root);
  const p = norm(path);
  return p === r || p.startsWith(r.endsWith(sep) ? r : r + sep);
}

/** Absolute paths written in a line of text (POSIX `/…` or Windows `X:\…`). */
function absolutePaths(text) {
  return text.match(/(?:[A-Za-z]:[\\/]|(?<![\w.~-])\/)[^\s"'`,;|&<>()]*/g) ?? [];
}

/**
 * The bench approves only what it can see stays in the bench: a computer card (app access,
 * pointer, foreground for the task's apps), or a file/command step whose every read, write and
 * working-folder path is inside the bench folder, with no network and no warning. A command must
 * name its working folder there, and every absolute path in its text must be inside too.
 * Anything it cannot read is refused.
 */
function benchAllows(category, title, root) {
  if (category === "computer") return true;
  const file = FILE_CATEGORIES.has(category);
  const command = COMMAND_CATEGORIES.has(category);
  if ((!file && !command) || !root || typeof title !== "string") return false;
  const facts = title
    .split("\n")
    .slice(1)
    .map((line) => {
      const at = line.indexOf(": ");
      return at < 0 ? { kind: "", value: line } : { kind: line.slice(0, at), value: line.slice(at + 2) };
    });
  let pathSeen = false;
  let cwdInside = false;
  for (const { kind, value } of facts) {
    if (kind === "network") {
      if (!/^(none|无)$/i.test(value.trim())) return false;
    } else if (kind === "read" || kind === "write" || kind === "cwd") {
      const paths = absolutePaths(value);
      if (paths.length === 0 || !paths.every((p) => insideRoot(p, root))) return false;
      pathSeen = true;
      if (kind === "cwd") cwdInside = true;
    } else if (kind === "program") {
      if (!absolutePaths(value).every((p) => insideRoot(p, root))) return false;
    } else {
      return false; // a warning, or a line the bench does not understand
    }
  }
  if (command) {
    // Home, parent, variable and substitution references can leave the folder without an
    // absolute path; such a command is refused.
    if (/~|\.\.|\$|`|%[A-Za-z_]+%/.test(title)) return false;
    return cwdInside && absolutePaths(title.split("\n")[0]).every((p) => insideRoot(p, root));
  }
  return pathSeen;
}

export function createPiBotAdapter({ repo = process.env.PIBOT_REPO, log = () => {} } = {}) {
  if (!repo) throw new Error("set PIBOT_REPO (or --pibot-repo) to a Pi Bot checkout");
  const root = resolve(repo);
  let child;
  let nextId = 1;
  const pending = new Map();
  let onUpdate = () => {};
  let agentInfo = {};
  let permissions = 0;
  let asks = 0;
  let approvalKinds = {};
  let benchRoot;
  const workdir = mkdtempSync(join(tmpdir(), "bench-agent-"));

  const send = (msg) => child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", ...msg })}\n`);
  const request = (method, params) =>
    new Promise((resolve, reject) => {
      const id = nextId++;
      pending.set(id, { resolve, reject });
      send({ id, method, params });
    });

  function onMessage(msg) {
    if (msg.id !== undefined && (msg.result !== undefined || msg.error !== undefined) && pending.has(msg.id)) {
      const p = pending.get(msg.id);
      pending.delete(msg.id);
      return msg.error ? p.reject(new Error(`${msg.error.code}: ${msg.error.message}`)) : p.resolve(msg.result);
    }
    if (msg.method === "session/update") return onUpdate(msg.params?.update ?? {}, Date.now());
    if (msg.method === "session/request_permission") {
      const options = msg.params?.options ?? [];
      const approval = options.length > 0 && options.every((o) => APPROVAL_KINDS.has(o.kind));
      if (!approval) {
        // A question for the person (a choice card), not an approval: nobody is there to answer,
        // so it is cancelled and counted. Picking an option here would answer for the person.
        asks++;
        return send({ id: msg.id, result: { outcome: { outcome: "cancelled" } } });
      }
      // A tool approval inside the brain (taking the pointer, a shell command, a file write).
      // Allowed once when it is a computer card, or a file/command step that stays inside the
      // bench folder with no network; everything else is refused. Counted by category and outcome.
      permissions++;
      const category = msg.params?.toolCall?.name;
      const allowed = benchAllows(category, msg.params?.toolCall?.title, benchRoot);
      const counted = `${category ?? "?"}:${allowed ? "allowed" : "refused"}`;
      approvalKinds[counted] = (approvalKinds[counted] ?? 0) + 1;
      // The card's shape for the log: each fact's kind, and whether its paths are inside the bench
      // folder; no path or command text.
      const shape = String(msg.params?.toolCall?.title ?? "").split("\n").slice(1).map((line) => {
        const at = line.indexOf(": ");
        if (at < 0) return "(line without a kind)";
        const paths = absolutePaths(line.slice(at + 2));
        return `${line.slice(0, at)}=${paths.length === 0 ? "no absolute path" : paths.every((x) => insideRoot(x, benchRoot)) ? "inside" : "outside"}`;
      });
      log(`approval ${counted}: ${shape.join(", ") || "(no facts)"}`);
      const kind = allowed ? "allow_once" : "reject_once";
      const option = options.find((o) => o.kind === kind);
      return send({ id: msg.id, result: { outcome: option ? { outcome: "selected", optionId: option.optionId } : { outcome: "cancelled" } } });
    }
    if (msg.id !== undefined && msg.method) send({ id: msg.id, error: { code: -32601, message: "not supported by the bench client" } });
  }

  let session;
  async function prompt(text, signal) {
    const spans = new Map();
    onUpdate = (u, at) => {
      if (u.sessionUpdate === "tool_call") spans.set(u.toolCallId, { name: u.title ?? u.kind ?? "tool", startAt: at });
      if (u.sessionUpdate === "tool_call_update" && (u.status === "completed" || u.status === "failed")) {
        const s = spans.get(u.toolCallId) ?? { name: u.title ?? "tool", startAt: at };
        spans.set(u.toolCallId, { ...s, endAt: at, ok: u.status === "completed" });
      }
    };
    const before = permissions;
    const asksBefore = asks;
    approvalKinds = {};
    const abort = () => send({ method: "session/cancel", params: { sessionId: session } });
    signal.addEventListener("abort", abort, { once: true });
    try {
      const result = await request("session/prompt", { sessionId: session, prompt: [{ type: "text", text }] });
      const usage = result?._meta?.["pibot/usage"];
      return {
        stopReason: result?.stopReason,
        turns: usage?.requests,
        tokens: usage ? { input: usage.input, output: usage.output, cacheRead: usage.cacheRead } : undefined,
        toolSpans: [...spans.values()].map((s) => ({ ...s, endAt: s.endAt ?? Date.now(), ok: s.ok ?? false })),
        permissions: permissions - before,
        asks: asks - asksBefore,
        approvalKinds,
      };
    } finally {
      signal.removeEventListener("abort", abort);
    }
  }

  return {
    name: "pibot",
    agentApps: ["Pi Bot", "Electron"],
    info: () => agentInfo,
    async start() {
      const cli = join(root, "apps/cli/bin/pibot.mjs");
      if (!existsSync(cli)) throw new Error(`no Pi Bot CLI at ${cli}; set PIBOT_REPO`);
      child = spawn(process.execPath, [cli, "acp"], { cwd: root, stdio: ["pipe", "pipe", "pipe"] });
      let buffer = "";
      child.stdout.on("data", (chunk) => {
        buffer += chunk;
        let nl;
        while ((nl = buffer.indexOf("\n")) >= 0) {
          const line = buffer.slice(0, nl).trim();
          buffer = buffer.slice(nl + 1);
          if (line) {
            try {
              onMessage(JSON.parse(line));
            } catch (error) {
              log(`pibot: bad line ${line.slice(0, 120)} (${error})`);
            }
          }
        }
      });
      child.stderr.on("data", (d) => log(`pibot: ${String(d).trimEnd()}`));
      child.on("exit", (code) => {
        for (const p of pending.values()) p.reject(new Error(`pibot acp exited (${code})`));
        pending.clear();
      });
      const init = await request("initialize", { protocolVersion: 1, clientCapabilities: { fs: { readTextFile: false, writeTextFile: false }, terminal: false } });
      agentInfo = { version: init?.agentInfo?.version, model: undefined };
    },
    async run({ prompt: text, signal, ctx }) {
      benchRoot = ctx?.fx?.root;
      // A fresh session per task: no carried-over context between tasks.
      // An empty working folder: the task is on the desktop, and nothing in a folder should
      // tempt the agent to look for it there.
      const created = await request("session/new", { cwd: workdir, mcpServers: [] });
      session = created.sessionId;
      // The session's model is not reported over ACP yet: name it with --model.
      return prompt(text, signal);
    },
    async handback({ text, signal }) {
      return prompt(text, signal);
    },
    async stop() {
      child?.stdin.end();
      child?.kill();
    },
  };
}
