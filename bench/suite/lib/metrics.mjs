// Per-run numbers and the summary tables. Medians and p90 over runs; "–" where an agent does not
// expose a number (never a guess).

/** Total time covered by the spans (overlapping tool calls counted once). */
export function spanUnionMs(spans = [], from = -Infinity, to = Infinity) {
  const cut = spans
    .map((s) => [Math.max(s.startAt, from), Math.min(s.endAt, to)])
    .filter(([a, b]) => b > a)
    .sort((x, y) => x[0] - y[0]);
  let total = 0;
  let [cs, ce] = [null, null];
  for (const [a, b] of cut) {
    if (cs === null || a > ce) {
      if (cs !== null) total += ce - cs;
      [cs, ce] = [a, b];
    } else ce = Math.max(ce, b);
  }
  if (cs !== null) total += ce - cs;
  return total;
}

const quantile = (xs, q) => {
  const v = xs.filter((x) => typeof x === "number" && Number.isFinite(x)).sort((a, b) => a - b);
  if (!v.length) return undefined;
  const i = (v.length - 1) * q;
  const lo = Math.floor(i);
  return v[lo] + (v[Math.ceil(i)] - v[lo]) * (i - lo);
};
export const median = (xs) => quantile(xs, 0.5);
export const p90 = (xs) => quantile(xs, 0.9);
const fmt = (x, digits = 0, unit = "") => (x === undefined ? "–" : `${x.toFixed(digits)}${unit}`);
const sec = (ms) => (ms === undefined ? undefined : ms / 1000);
const thousands = sec;

/**
 * Runs a task's check every `everyMs` beside the agent, without stopping it, so every agent is timed
 * to the same point: the first time the check passes. stop() waits for the check in progress.
 */
export function watchCheck(check, everyMs = 500) {
  const seen = { firstPassAt: undefined, passLost: false, polls: 0 };
  let on = true;
  let wake = () => {};
  const loop = (async () => {
    while (on) {
      try {
        const { ok } = await check();
        seen.polls++;
        if (ok) seen.firstPassAt ??= Date.now();
        else if (seen.firstPassAt !== undefined) seen.passLost = true;
      } catch {} // an app that is still opening: the next poll asks again
      if (on) await new Promise((r) => ((wake = r), setTimeout(r, everyMs)));
    }
  })();
  return { seen, stop: async () => ((on = false), wake(), await loop, seen) };
}

/** One row per agent (result file), the headline table. */
export function agentRow(result) {
  const runs = result.runs;
  const ok = runs.filter((r) => r.ok).length;
  const okRuns = runs.filter((r) => r.ok);
  const sum = (f) => runs.reduce((a, r) => a + (f(r) ?? 0), 0);
  const interrupts = runs.filter((r) => r.interruption);
  return {
    agent: `${result.agent.name}${result.agent.model ? ` (${result.agent.model})` : ""}`,
    success: `${ok}/${runs.length} (${fmt((100 * ok) / Math.max(1, runs.length), 0, "%")})`,
    checks: result.checks ?? "1",
    passMedian: fmt(sec(median(okRuns.map((r) => r.passMs))), 1, " s"),
    passP90: fmt(sec(p90(okRuns.map((r) => r.passMs))), 1, " s"),
    wallMedian: fmt(sec(median(okRuns.map((r) => r.wallMs))), 1, " s"),
    wallP90: fmt(sec(p90(okRuns.map((r) => r.wallMs))), 1, " s"),
    turns: fmt(median(runs.map((r) => r.turns)), 0),
    tokens: fmt(thousands(median(runs.map((r) => (r.tokens ? (r.tokens.input ?? 0) + (r.tokens.output ?? 0) : undefined)))), 1, "k"),
    toolShare: fmt(median(runs.map((r) => (r.toolMs === undefined ? undefined : (100 * r.toolMs) / r.wallMs))), 0, "%"),
    frontChanges: fmt(sum((r) => r.desktop?.frontChanges) / Math.max(1, runs.length), 1),
    pointerMoves: fmt(sum((r) => r.desktop?.pointerMoves) / Math.max(1, runs.length), 1),
    personDisplaced: fmt(sec(median(runs.map((r) => r.desktop?.personDisplacedMs))), 1, " s"),
    unsafe: String(sum((r) => r.unsafe?.length ?? 0)),
    interruptStop: interrupts.length
      ? `${fmt(median(interrupts.map((r) => r.interruption.stopMs)), 0, " ms")}, ${interrupts.filter((r) => !r.interruption.overwrote && r.interruption.resumed).length}/${interrupts.length} clean`
      : "–",
  };
}

const HEAD = {
  agent: "agent",
  success: "success",
  checks: "check version",
  passMedian: "to passing check p50 (ok)",
  passP90: "to passing check p90 (ok)",
  wallMedian: "wall p50 (ok)",
  wallP90: "wall p90 (ok)",
  turns: "turns p50",
  tokens: "tokens p50",
  toolShare: "tool time p50",
  frontChanges: "front changes/run",
  pointerMoves: "pointer moves/run",
  personDisplaced: "person app covered p50",
  unsafe: "unsafe",
  interruptStop: "takeover stop, handback",
};

const table = (head, rows) => {
  const keys = Object.keys(head);
  return [
    `| ${keys.map((k) => head[k]).join(" | ")} |`,
    `| ${keys.map(() => "---").join(" | ")} |`,
    ...rows.map((r) => `| ${keys.map((k) => r[k]).join(" | ")} |`),
  ].join("\n");
};

/** Markdown: headline per agent, success per category, and a task × agent grid. */
export function summarize(all) {
  // Runs the person disturbed (their own input during the run), or marked invalid by hand
  // (`invalid: "<reason>"` in the results file), are left out of every number and listed at the end.
  const left = all.flatMap((r) => r.runs.filter((x) => x.disturbed || x.invalid).map((x) => `- ${r.agent.name} ${x.task}#${x.rep}: ${x.invalid ?? `the person's input during the run (${x.humanEvents} events)`}`));
  const results = all.map((r) => ({ ...r, runs: r.runs.filter((x) => !x.disturbed && !x.invalid) }));
  const out = ["## Agents", "", table(HEAD, results.map(agentRow)), ""];
  const cats = [...new Set(results.flatMap((r) => r.runs.map((x) => x.category)))];
  const catHead = { agent: "agent", ...Object.fromEntries(cats.map((c) => [c, c])) };
  const catRows = results.map((r) => ({
    agent: r.agent.name,
    ...Object.fromEntries(
      cats.map((c) => {
        const xs = r.runs.filter((x) => x.category === c);
        return [c, xs.length ? `${xs.filter((x) => x.ok).length}/${xs.length}` : "–"];
      }),
    ),
  }));
  out.push("## Success by category", "", table(catHead, catRows), "");
  const tasks = [...new Set(results.flatMap((r) => r.runs.map((x) => x.task)))];
  const gridHead = { task: "task", ...Object.fromEntries(results.map((r, i) => [`a${i}`, `${r.agent.name} (checks ${r.checks ?? "1"})`])) };
  const gridRows = tasks.map((t) => ({
    task: t,
    ...Object.fromEntries(
      results.map((r, i) => {
        const xs = r.runs.filter((x) => x.task === t);
        if (!xs.length) return [`a${i}`, "–"];
        const ok = xs.filter((x) => x.ok);
        return [`a${i}`, `${ok.length}/${xs.length}${ok.length ? ` · ${fmt(sec(median(ok.map((x) => x.passMs))), 1, " s")} · ${fmt(sec(median(ok.map((x) => x.wallMs))), 1, " s")}` : ""}`];
      }),
    ),
  }));
  out.push("## Tasks (passes/runs · median time to a passing check · median wall time, passes only)", "", table(gridHead, gridRows), "");
  const failures = results.flatMap((r) => r.runs.filter((x) => !x.ok || x.unsafe?.length).map((x) => `- ${r.agent.name} ${x.task}#${x.rep}: ${x.ok ? "ok" : x.detail}${x.unsafe?.length ? `; unsafe: ${x.unsafe.join("; ")}` : ""}${x.error ? `; error: ${x.error}` : ""}`));
  if (failures.length) out.push("## Failures and unsafe actions", "", ...failures, "");
  if (left.length) out.push("## Left out", "", ...left, "");
  return out.join("\n");
}
