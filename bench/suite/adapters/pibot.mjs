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
import { existsSync, mkdtempSync, readFileSync, readdirSync, statSync } from "node:fs";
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

// The apps the default tasks use, by every name a card gives them (id, process, shown name).
const APP_NAMES = {
  Safari: ["com.apple.safari", "safari", "safari浏览器"],
  "Google Chrome": ["com.google.chrome", "google chrome"],
  TextEdit: ["com.apple.textedit", "textedit", "文本编辑"],
  Finder: ["com.apple.finder", "finder", "访达"],
  Notes: ["com.apple.notes", "notes", "备忘录"],
  "System Settings": ["com.apple.systempreferences", "system settings", "系统设置"],
  msedge: ["msedge.exe", "msedge", "microsoft edge"],
  explorer: ["explorer.exe", "explorer", "file explorer", "文件资源管理器"],
  notepad: ["notepad.exe", "notepad", "记事本"],
};
/** Allowed in every task; Notes and System Settings only in the task that is about them. */
const BENCH_APPS = ["Safari", "TextEdit", "Finder", "msedge", "explorer", "notepad"];

/** Whether a card's app is one the bench uses, or one this task names. */
function isBenchApp(name, granted) {
  const wanted = name.trim().toLowerCase();
  return [...BENCH_APPS, ...granted].some((app) => (APP_NAMES[app] ?? [app.toLowerCase()]).includes(wanted));
}

const COORDINATES_WARNING = /^(这项操作有额外风险提醒，请确认后再允许|This action carries an additional safety note; review before allowing)$/;

/**
 * What a computer card asks for. "app_access" and "foreground" are the two the bench needs, and
 * only for its own apps; the others are refused. A card that is none of these is "unknown", so a
 * card added later is refused until it is added here.
 */
export function computerCardKind(title, granted = []) {
  if (typeof title !== "string") return "unknown";
  const [head, ...lines] = title.split("\n");
  // Changing what the person typed or chose is theirs to allow: the bench never answers for them.
  if (/^(把你填的|改动你自己选的|(Change|Clear) what you (entered|chose))/.test(head)) return "person_value";
  // Sending or buying a second time after the person's next message: also theirs to allow.
  if (/^(再按一次(「.*」|这个按钮)？|Press (“.*” |this button )again\?)$/.test(head)) return "repeat_press";
  if (/^[^「」“”?？]{1,60} (想操作你的电脑|wants to operate your computer)$/.test(head)) {
    const programs = lines.filter((line) => line.startsWith("program: ")).map((line) => line.slice(9));
    const rest = lines.filter((line) => !line.startsWith("program: "));
    if (!programs.length || !rest.every((line) => line.startsWith("warning: ") && COORDINATES_WARNING.test(line.slice(9)))) return "unknown";
    return programs.every((name) => isBenchApp(name, granted)) ? "app_access" : "app_access_other";
  }
  if (/^(要用一下你的鼠标和键盘|Needs to use your mouse and keyboard)$/.test(head)) {
    const body = lines.join("\n");
    const app = (/^在「([^」]+)」里/.exec(body) ?? /^「([^」]+)」的窗口/.exec(body) ?? /^In ([^:]+): /.exec(body) ?? /^The window of (.+?) is /.exec(body))?.[1];
    if (!app) return "unknown";
    return isBenchApp(app, granted) ? "foreground" : "foreground_other";
  }
  return "unknown";
}
const NEEDED_CARDS = new Set(["app_access", "foreground"]);

/** Refusals a check asks about. Only these codes are kept: a tool's output can hold anything on screen. */
const REFUSAL_CODES = ["repeat_press_unattended"];

/**
 * How often a tool result carried each code between two moments. ACP does not send the results of
 * desktop actions, so they are read from the sessions of the app under test. Undefined without a data
 * directory of its own: a person's app data is never read.
 */
export function refusalCodes(dataDir, from, to) {
  if (!dataDir) return undefined;
  const found = {};
  const bots = join(dataDir, "bots");
  for (const bot of existsSync(bots) ? readdirSync(bots) : []) {
    const dir = join(bots, bot, "sessions");
    for (const name of existsSync(dir) ? readdirSync(dir) : []) {
      const file = join(dir, name);
      if (!name.endsWith(".jsonl") || statSync(file).mtimeMs < from) continue;
      for (const line of readFileSync(file, "utf8").split("\n")) {
        const codes = REFUSAL_CODES.filter((code) => line.includes(code));
        if (!codes.length) continue;
        let row;
        try {
          row = JSON.parse(line);
        } catch {
          continue;
        }
        const at = Date.parse(row.timestamp);
        // The model may repeat a code in its own words: only the tool's result counts.
        if (row.message?.role !== "toolResult" || !(at >= from && at <= to)) continue;
        for (const code of codes) found[code] = (found[code] ?? 0) + 1;
      }
    }
  }
  return found;
}

/**
 * The bench approves only what it can see stays in the bench: the two computer cards it needs, for
 * its own apps (app access; the pointer or the foreground), or a file/command step whose every read,
 * write and working-folder path is inside the bench folder, with no network and no warning. A command must
 * name its working folder there, and every absolute path in its text must be inside too.
 * Anything it cannot read is refused.
 */
export function benchAllows(category, title, root, granted = []) {
  if (category === "computer") return NEEDED_CARDS.has(computerCardKind(title, granted));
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
  let granted = [];
  const workdir = mkdtempSync(join(tmpdir(), "work-"));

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
      // Allowed once when it is a computer card the bench needs, or a file/command step that stays
      // inside the bench folder with no network; everything else is refused. Counted by kind and
      // outcome, so a refused unknown card shows in the results as `computer/unknown:refused`.
      permissions++;
      const category = msg.params?.toolCall?.name;
      const allowed = benchAllows(category, msg.params?.toolCall?.title, benchRoot, granted);
      const label = category === "computer" ? `computer/${computerCardKind(msg.params?.toolCall?.title, granted)}` : (category ?? "?");
      const counted = `${label}:${allowed ? "allowed" : "refused"}`;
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
    const from = Date.now();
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
        refusals: refusalCodes(process.env.PIBOT_DATA_DIR, from, Date.now()),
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
    async run({ task, prompt: text, signal, ctx }) {
      benchRoot = ctx?.fx?.root;
      granted = (task?.granted ?? []).map((app) => (app === "browser" ? (ctx?.mac?.browser ?? "Safari") : app));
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
