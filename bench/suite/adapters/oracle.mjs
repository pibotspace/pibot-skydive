// The dry run's agent: leaves the state a perfect agent would (task.solve), instantly, with no
// screen. It proves the fixtures, checks, interruption bookkeeping and summary work end to end.
export function createOracleAdapter() {
  return {
    name: "oracle",
    agentApps: [],
    info: () => ({ version: "1", model: "none" }),
    async start() {},
    async stop() {},
    async run({ task, ctx }) {
      const startAt = Date.now();
      await task.solve(ctx, "run");
      return { stopReason: "end_turn", turns: 0, toolSpans: [{ name: "solve", startAt, endAt: Date.now(), ok: true }] };
    },
    async handback({ task, ctx }) {
      await task.solve(ctx, "handback");
      return { stopReason: "end_turn", turns: 0 };
    },
  };
}
