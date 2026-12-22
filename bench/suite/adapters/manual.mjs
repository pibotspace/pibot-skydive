// For agents with no programmatic entry: a person at the machine gives the agent each prompt and
// the harness times and checks the rest. The prompt goes to the clipboard; the operator
// presses Enter in this terminal at the moment they submit it to the agent, and again when the
// agent says it is done (or the budget runs out). The task check also ends the run as soon as it
// passes, so the operator's reaction time only counts when the agent fails.
//
// Turns, tokens and tool spans are not visible this way: they stay undefined. Front-app changes,
// pointer moves and unsafe actions come from the observer and the checks as for every agent.
import { execFile } from "node:child_process";
import { createInterface } from "node:readline";

export function createManualAdapter({ name = "manual", agentApps = [], model } = {}) {
  const rl = createInterface({ input: process.stdin, output: process.stdout });
  const enter = (question, signal) =>
    new Promise((resolve) => {
      const done = () => resolve("abort");
      signal?.addEventListener("abort", done, { once: true });
      rl.question(question, () => {
        signal?.removeEventListener("abort", done);
        resolve("enter");
      });
    });
  const copy = (text) =>
    new Promise((resolve) => {
      const p = execFile("pbcopy", () => resolve());
      p.stdin.end(text);
    });

  async function drive({ task, ctx, text, signal, phase }) {
    await copy(text);
    process.stdout.write(`\n[${task.id}] ${phase === "handback" ? "hand back" : "prompt"} (on the clipboard):\n  ${text}\n`);
    await enter("  Press Enter at the moment you submit it to the agent… ", signal);
    const startedAt = Date.now();
    const checked = (async () => {
      while (!signal.aborted) {
        if ((await task.check(ctx)).ok) return "check passed";
        await new Promise((r) => setTimeout(r, 500));
      }
      return "budget";
    })();
    const said = enter("  Press Enter when the agent says it is done (or gives up)… ", signal).then(() => "operator");
    const how = await Promise.race([checked, said]);
    if (how === "check passed") process.stdout.write("\n  (check passed; press Enter to go on)\n");
    return { stopReason: how, startedAt };
  }

  return {
    name,
    agentApps,
    info: () => ({ model }),
    async start() {
      process.stdout.write(`\nManual mode for ${name}: keep this terminal visible but not in front of the task's apps.\n`);
    },
    async stop() {
      rl.close();
    },
    run: ({ task, ctx, prompt, signal }) => drive({ task, ctx, text: prompt, signal, phase: "run" }),
    handback: ({ task, ctx, text, signal }) => drive({ task, ctx, text, signal, phase: "handback" }),
  };
}
