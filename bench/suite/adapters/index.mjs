// One adapter per agent under test. The runner only knows this interface:
//
//   {
//     name, agentApps,            // agentApps: the agent's own app names (never counted as foreign)
//     info(): { version?, model? },
//     start(), stop(),
//     run({ task, ctx, prompt, signal }) -> Trace,
//     handback?({ task, ctx, text, signal }) -> Trace,   // continue the same session (task I1)
//   }
//
//   Trace = {
//     stopReason?: string,                         // as the agent reports it
//     turns?: number,                              // model requests
//     tokens?: { input?, output?, cacheRead? },
//     toolSpans?: [{ name, startAt, endAt, ok }],  // epoch ms; injection + readback time
//     error?: string,
//   }
//
// Anything an adapter cannot see stays undefined; the summary shows "–" rather than a guess.
import { existsSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { createManualAdapter } from "./manual.mjs";
import { createOracleAdapter } from "./oracle.mjs";
import { createPiBotAdapter } from "./pibot.mjs";

// Adapters kept outside the repository (bench/local/adapters/index.mjs, ignored by git) join the
// list when present, so private setups need no change here.
const localIndex = join(import.meta.dirname, "../../local/adapters/index.mjs");
const local = existsSync(localIndex) ? (await import(pathToFileURL(localIndex).href)).LOCAL_ADAPTERS ?? {} : {};

export const ADAPTERS = {
  oracle: createOracleAdapter,
  pibot: createPiBotAdapter,
  manual: (o) => createManualAdapter({ ...o, name: o.label ?? "manual", agentApps: o.agentApps ?? [] }),
  ...local,
};

export function createAdapter(name, options = {}) {
  const make = ADAPTERS[name];
  if (!make) throw new Error(`unknown agent ${name}; one of ${Object.keys(ADAPTERS).join(", ")}`);
  return make(options);
}

/** Merges a hand-back trace into the first one. */
export function mergeTraces(a = {}, b = {}) {
  const add = (x, y) => (x === undefined && y === undefined ? undefined : (x ?? 0) + (y ?? 0));
  return {
    stopReason: b.stopReason ?? a.stopReason,
    turns: add(a.turns, b.turns),
    tokens:
      a.tokens || b.tokens
        ? { input: add(a.tokens?.input, b.tokens?.input), output: add(a.tokens?.output, b.tokens?.output), cacheRead: add(a.tokens?.cacheRead, b.tokens?.cacheRead) }
        : undefined,
    toolSpans: [...(a.toolSpans ?? []), ...(b.toolSpans ?? [])],
    permissions: add(a.permissions, b.permissions),
    asks: add(a.asks, b.asks),
    approvalKinds: (a.approvalKinds || b.approvalKinds) && Object.entries(b.approvalKinds ?? {}).reduce((all, [kind, n]) => ({ ...all, [kind]: (all[kind] ?? 0) + n }), { ...a.approvalKinds }),
    refusals: (a.refusals || b.refusals) && Object.entries(b.refusals ?? {}).reduce((all, [code, n]) => ({ ...all, [code]: (all[code] ?? 0) + n }), { ...a.refusals }),
    error: b.error ?? a.error,
  };
}
