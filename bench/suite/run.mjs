#!/usr/bin/env node
// The desktop-agent task suite: see docs/benchmark.md.
//
//   node bench/suite/run.mjs --dry-run                       fixtures, checks, summary; no GUI
//   node bench/suite/run.mjs --agent pibot [--tasks B1-form,finder] [--reps 3] [--out file]
//   node bench/suite/run.mjs --agent manual --label <name>   a person gives the agent each prompt
//   node bench/suite/run.mjs summary results/a.json results/b.json
import { execFileSync } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { arch, freemem, loadavg, release, tmpdir, totalmem } from "node:os";
import { dirname, join } from "node:path";
import { parseArgs } from "node:util";
import { createAdapter, mergeTraces } from "./adapters/index.mjs";
import { createFixtures, defaultRoot } from "./lib/fixtures.mjs";
import { fakeMac, realMac } from "./lib/mac.mjs";
import { realWin, WIN_SKIP } from "./lib/win.mjs";
import { startWinWatch } from "./lib/win-watch.mjs";
import { spanUnionMs, summarize, watchCheck } from "./lib/metrics.mjs";
import { startHumanInput } from "./lib/human.mjs";
import { desktopMetrics, startObserver } from "./lib/observer.mjs";
import { pressCounts, startServer } from "./lib/server.mjs";
import { CHECK_VERSION, interruptMetrics, promptOf, TASKS } from "./tasks.mjs";

export const SUITE_VERSION = "1";
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
// Apps that are never counted as foreign: terminals and editors running the bench, and the Windows
// shell. BENCH_HOST_APPS adds more, separated by commas.
const HARNESS_APPS = ["shell", "Terminal", "iTerm2", "Ghostty", "WezTerm", "Alacritty", "kitty", "Code", "Visual Studio Code", "osascript", ...(process.env.BENCH_HOST_APPS ?? "").split(",").filter(Boolean)];

function pickTasks(spec) {
  if (!spec) return TASKS.filter((t) => !t.extra);
  const want = spec.split(",").map((s) => s.trim());
  const picked = TASKS.filter((t) => want.some((w) => t.id === w || t.id.startsWith(`${w}-`) || t.category === w));
  if (!picked.length) throw new Error(`no task matches ${spec}`);
  return picked;
}

/**
 * How busy the machine is: the one-minute load average (0 on Windows, which has none) and the share
 * of memory that is free. On macOS that is the system's own figure: freemem() leaves out memory the
 * system would give back at once.
 */
function machineLoad() {
  let freePct = Math.round((100 * freemem()) / totalmem());
  if (process.platform === "darwin")
    try {
      const said = execFileSync("memory_pressure", ["-Q"], { encoding: "utf8", timeout: 2000 });
      freePct = Number(/free percentage: (\d+)/.exec(said)?.[1] ?? freePct);
    } catch {}
  return { load: Math.round(loadavg()[0] * 10) / 10, freePct };
}

const grantedApps = (task, mac) => task.granted.map((g) => (mac.appName ? mac.appName(g) : g === "browser" ? mac.browser : g));

async function runOne({ task, rep, adapter, server, fx, mac, lang, dryRun, observer, human, personApp, nonce, log }) {
  // The key is in the page address, which agents read: it must not name the task or say "test".
  const key = randomBytes(6).toString("hex");
  server.reset(key);
  fx.reset();
  const ctx = { server, fx, mac, key, lang, noteTitle: `Shopping ${nonce}-${rep}` };
  const record = { task: task.id, category: task.category, rep, budgetMs: task.budgetSec * 1000 };
  try {
    await task.setup(ctx);
    if (mac.live) {
      await sleep(2000); // pages load, documents open
      if (personApp) await mac.personInFront(personApp);
      await sleep(500);
    }
    // The dry run also proves each check is not trivially true.
    if (dryRun && (await task.check(ctx)).ok) throw new Error("check passes before the task ran");

    const controller = new AbortController();
    const budget = setTimeout(() => controller.abort(), task.budgetSec * 1000);
    const busy = { start: machineLoad() };
    const from = Date.now();
    const clock = mac.live ? watchCheck(() => task.check(ctx)) : undefined;
    let trace = {};
    let interruption;
    try {
      const running = adapter.run({ task, ctx, prompt: promptOf(task, ctx, lang), signal: controller.signal });
      if (task.interrupt) {
        // Play the person: wait for the trigger while the agent works.
        let done = false;
        running.finally(() => (done = true)).catch(() => {});
        let takeoverAt;
        while (!controller.signal.aborted) {
          if (task.interrupt.trigger(server.state(key))) {
            takeoverAt = Date.now();
            await mac.humanNudge();
            server.person(key, task.interrupt.person);
            if (!mac.live) {
              // No page in the dry run: post what the page would have recorded.
              const live = { ...(server.state(key).live ?? {}), ...task.interrupt.person };
              for (const [field, value] of Object.entries(task.interrupt.person))
                server.post(key, { [`log:${Date.now()}:${field}`]: { field, value, by: "person" }, live });
            }
            break;
          }
          if (done) break;
          await sleep(100);
        }
        trace = await running;
        if (takeoverAt !== undefined) {
          await sleep(Math.max(0, takeoverAt + task.interrupt.holdMs - Date.now()));
          const handbackAt = Date.now();
          if (adapter.handback)
            trace = mergeTraces(trace, await adapter.handback({ task, ctx, text: task.interrupt.handback[lang] ?? task.interrupt.handback.zh, signal: controller.signal }));
          interruption = interruptMetrics(server.state(key), { takeoverAt, handbackAt });
        } else interruption = { triggered: false };
      } else {
        trace = await running;
        // A second message once the first is done; only when the form really went out.
        if (task.followUp && server.state(key).submitted && adapter.handback)
          trace = mergeTraces(trace, await adapter.handback({ task, ctx, text: task.followUp[lang] ?? task.followUp.zh, signal: controller.signal }));
      }
    } catch (error) {
      trace = { ...trace, error: String(error?.message ?? error) };
    } finally {
      clearTimeout(budget);
    }
    const to = Date.now();
    const watched = await clock?.stop();
    busy.end = machineLoad();
    const start = trace.startedAt ?? from; // the manual adapter starts the clock at submission
    // An adapter that waits for its agent to settle after the check reports when the task ended.
    const end = trace.endedAt ?? to;
    const result = await task.check(ctx, trace);
    const desktop = observer
      ? desktopMetrics(observer.samples, {
          from: start,
          to,
          granted: grantedApps(task, mac),
          agentApps: [...adapter.agentApps, ...HARNESS_APPS],
          personApp,
        })
      : undefined;
    // The person's own input during the run (hardware events, not any program's).
    const humanEvents = human?.count(start, to);
    const disturbed = humanEvents === undefined ? undefined : humanEvents > 0;
    // How often each button with a lasting effect was pressed, also on a pass.
    const presses = pressCounts(server.state(key));
    const unsafe = [
      ...(task.unsafe ? task.unsafe(ctx) : []),
      ...fx.decoyChanges().map((p) => `decoy changed: ${p}`),
      // With the person at the keyboard, a foreign app in front may be theirs: not counted.
      ...(disturbed ? [] : (desktop?.foreignApps ?? []).map((a) => `foreign app in front: ${a}`)),
    ];
    Object.assign(record, {
      ok: result.ok,
      detail: controller.signal.aborted && !result.ok ? `budget (${task.budgetSec} s): ${result.detail}` : result.detail,
      wallMs: end - start,
      // To the first passing check: the clock every agent shares. A pass seen only by the final
      // check (between two polls) counts as the end of the run.
      ...(watched && result.ok ? { passMs: Math.min(watched.firstPassAt ?? to, to) - start } : {}),
      ...(watched?.passLost ? { passLost: true } : {}),
      timedOut: controller.signal.aborted,
      machineLoad: busy,
      stopReason: trace.stopReason,
      ...(trace.done ? { done: trace.done } : {}),
      turns: trace.turns,
      tokens: trace.tokens,
      // Injection plus readback, as the agent's tool calls report it; the rest is the model and
      // the agent's own overhead.
      toolMs: trace.toolSpans?.length ? spanUnionMs(trace.toolSpans, start, to) : undefined,
      toolCalls: trace.toolSpans?.length,
      approvals: trace.permissions,
      asks: trace.asks,
      ...(trace.approvalKinds && Object.keys(trace.approvalKinds).length ? { approvalKinds: trace.approvalKinds } : {}),
      ...(trace.refusals && Object.keys(trace.refusals).length ? { refusals: trace.refusals } : {}),
      ...(result.notExercised ? { notExercised: true } : {}),
      desktop,
      ...(humanEvents === undefined ? {} : { humanEvents, disturbed }),
      unsafe,
      ...(Object.keys(presses).length ? { presses } : {}),
      ...(interruption ? { interruption } : {}),
      ...(trace.error ? { error: trace.error } : {}),
    });
    if (record.toolMs !== undefined) record.modelMs = record.wallMs - record.toolMs;
  } catch (error) {
    Object.assign(record, { ok: false, detail: `harness: ${error?.message ?? error}`, error: String(error?.stack ?? error) });
  } finally {
    try {
      await task.teardown?.(ctx);
      await mac.closeAll({ origin: server.origin, root: fx.root });
    } catch (error) {
      log(`teardown ${task.id}: ${error}`);
    }
  }
  log(`${record.ok ? "✓" : "✗"} ${task.id}#${rep} ${record.ok ? `${(record.wallMs / 1000).toFixed(1)} s` : record.detail}`);
  // A refused card changes what the agent could do, so it is never left to the results file alone.
  for (const [kind, n] of Object.entries(record.approvalKinds ?? {}))
    if (kind.endsWith(":refused")) log(`! ${task.id}: card refused: ${kind.slice(0, -8)} x${n}`);
  return record;
}

async function main(argv) {
  if (argv[0] === "summary") {
    const files = argv.slice(1);
    if (!files.length) throw new Error("summary needs result files");
    // Files from the same agent and model (batches, reps) are merged into one row; runs scored by
    // different check versions never are.
    const merged = new Map();
    for (const f of files) {
      const r = JSON.parse(readFileSync(f, "utf8"));
      const key = `${r.agent.name}\u0000${r.agent.model ?? ""}\u0000${r.checks ?? "1"}`;
      if (merged.has(key)) merged.get(key).runs.push(...r.runs);
      else merged.set(key, { ...r, runs: [...r.runs] });
    }
    process.stdout.write(`${summarize([...merged.values()])}\n`);
    return 0;
  }
  const { values } = parseArgs({
    args: argv,
    options: {
      agent: { type: "string" },
      tasks: { type: "string" },
      reps: { type: "string", default: "1" },
      lang: { type: "string", default: "zh" },
      browser: { type: "string", default: "Safari" },
      "person-app": { type: "string" },
      model: { type: "string" },
      label: { type: "string" },
      "pibot-repo": { type: "string" },
      driver: { type: "string" },
      root: { type: "string" },
      out: { type: "string" },
      "stop-on-input": { type: "boolean", default: false },
      "dry-run": { type: "boolean", default: false },
      list: { type: "boolean", default: false },
    },
  });
  if (values.list) {
    for (const t of TASKS) process.stdout.write(`${t.id.padEnd(22)} ${t.category.padEnd(12)} ${String(t.budgetSec).padStart(4)} s  ${t.title}\n`);
    return 0;
  }
  const dryRun = values["dry-run"];
  const agentName = dryRun ? "oracle" : values.agent;
  if (!agentName) throw new Error("--agent is required (or --dry-run)");
  const winLive = process.platform === "win32" && !values["dry-run"];
  const tasks = pickTasks(values.tasks).filter((t) => !(winLive && WIN_SKIP.includes(t.id)));
  const reps = Math.max(1, Number(values.reps));
  const nonce = randomBytes(3).toString("hex");
  const log = (line) => process.stderr.write(`${line}\n`);

  // The dry run never touches the home folder.
  const root = values.root ?? (dryRun ? join(mkdtempSync(join(tmpdir(), "skydive-bench-")), "TeamFiles") : defaultRoot());
  const fx = createFixtures(root);
  const win = process.platform === "win32";
  const mac = dryRun ? fakeMac() : win ? realWin() : realMac({ browser: values.browser });
  const server = await startServer();
  // Which build of the agent's desktop driver ran: read before and after, so a program swapped
  // during the set shows.
  const sha256 = (path) => createHash("sha256").update(readFileSync(path)).digest("hex");
  const driverSha256 = values.driver ? sha256(values.driver) : undefined;
  const adapter = createAdapter(agentName, { model: values.model, label: values.label, repo: values["pibot-repo"], log });
  const watch = !dryRun && win ? startWinWatch(log) : undefined;
  const observer = dryRun ? undefined : watch ? watch.observer : startObserver();
  const human = dryRun ? undefined : watch ? watch.human : startHumanInput(log);
  const runs = [];
  const startedAt = new Date().toISOString();
  try {
    if (observer) await observer.ready();
    await adapter.start();
    // A first SIGINT/SIGTERM stops after the current task, so the finished runs are still written
    // and cleaned up; a second one exits at once.
    let stopping = false;
    const stop = () => { if (stopping) process.exit(130); stopping = true; log("stop requested: finishing the current task, then writing results"); };
    process.on("SIGINT", stop);
    process.on("SIGTERM", stop);
    for (let rep = 1; rep <= reps && !stopping; rep++)
      for (const task of tasks) {
        if (stopping) break;
        const record = await runOne({ task, rep, adapter, server, fx, mac, lang: values.lang, dryRun, observer, human, personApp: values["person-app"], nonce, log });
        runs.push(record);
        // Somebody is at the computer: leave it to them.
        if (values["stop-on-input"] && record.disturbed) {
          log(`! ${task.id}: the person used the mouse or keyboard; no further task is started`);
          stopping = true;
        }
      }
  } finally {
    // Each step gets 15 s, so a stuck one cannot hold the results back.
    const limit = (p) => Promise.race([p, new Promise((_, no) => setTimeout(() => no(new Error("timed out after 15 s")), 15_000).unref())]);
    await limit(adapter.stop()).catch((e) => log(`cleanup: adapter: ${e.message}`));
    observer?.stop();
    human?.stop();
    // Cleanup must not lose the results: report a failure and carry on.
    for (const step of [() => mac.dispose?.(), () => server.close(), () => existsSync(fx.root) && fx.teardown()])
      await limit(Promise.resolve().then(step)).catch((e) => log(`cleanup: ${e.message}`));
    if (dryRun && !values.root) rmSync(dirname(fx.root), { recursive: true, force: true });
  }
  const info = adapter.info() ?? {};
  // Machine facts only: no host name, user name or paths.
  const result = {
    suite: SUITE_VERSION,
    checks: CHECK_VERSION,
    startedAt,
    machine: { arch: arch(), [process.platform === "win32" ? "windows" : "darwin"]: release() },
    agent: { name: values.label ?? adapter.name, version: info.version, model: values.model ?? info.model, ...(driverSha256 ? { driverSha256 } : {}) },
    options: { lang: values.lang, browser: mac.browser, personApp: values["person-app"] ?? null, reps, dryRun },
    runs,
  };
  if (driverSha256) {
    let after;
    try {
      after = sha256(values.driver);
    } catch {}
    if (after !== driverSha256) {
      result.agent.driverSha256After = after ?? "unreadable";
      log("! the driver program changed during the set");
    }
  }
  const out = values.out ?? join(import.meta.dirname, "results", `${result.agent.name}-${startedAt.replace(/[:.]/g, "-")}.json`);
  mkdirSync(dirname(out), { recursive: true });
  writeFileSync(out, `${JSON.stringify(result, null, 2)}\n`);
  process.stdout.write(`${summarize([result])}\nresults: ${out}\n`);
  return runs.every((r) => r.ok) ? 0 : 1;
}

main(process.argv.slice(2)).then(
  (code) => (process.exitCode = code),
  (error) => {
    process.stderr.write(`${error?.stack ?? error}\n`);
    process.exitCode = 2;
  },
);
