// The engine for any language: a child process that speaks JSON, one message per line.
//
//   node examples/bridge.mjs <path/to/skydive.node> [overlay pid...]
//
// Request:  {"id":1,"method":"runBatch","params":[[{"type":"wait","ms":10}]]}
// Answer:   {"id":1,"result":{...}}  or  {"id":1,"error":"..."}
//
// Methods are those of the JavaScript API: version, permissions, backgroundWindows, start, stop,
// setGrantedPids, runBatch, runBackgroundBatch, runBorrowedBatch, waitForTrip, trip, reset, state
// and stats. Actions are a JSON array here, and reports arrive as objects. Requests run side by
// side: `trip` stops a batch that is still running. The engine stops when stdin closes, so it
// never outlives its host.
import { createRequire } from "node:module";
import { resolve } from "node:path";
import { createInterface } from "node:readline";

const [module, ...overlays] = process.argv.slice(2);
if (!module) {
  console.error("usage: node bridge.mjs <path/to/skydive.node> [overlay pid...]");
  process.exit(2);
}
const native = createRequire(import.meta.url)(resolve(module));
const engine = new native.InputGuardEngine(overlays.map(Number));

const batch = (run) => async (...params) => {
  const actions = params.pop();
  return JSON.parse(await run(...params, JSON.stringify(actions)));
};
const methods = {
  version: native.version,
  permissions: native.permissions,
  backgroundWindows: native.backgroundWindows,
  runBatch: batch((...p) => engine.runBatch(...p)),
  runBackgroundBatch: batch((...p) => engine.runBackgroundBatch(...p)),
  runBorrowedBatch: batch((...p) => engine.runBorrowedBatch(...p)),
};
for (const name of ["start", "stop", "setGrantedPids", "waitForTrip", "trip", "reset", "state", "stats"])
  methods[name] = (...params) => engine[name](...params);

const send = (message) => process.stdout.write(`${JSON.stringify(message)}\n`);

async function answer(line) {
  let id = null;
  try {
    const request = JSON.parse(line);
    id = request.id ?? null;
    if (!Object.hasOwn(methods, request.method)) throw new Error(`unknown method: ${request.method}`);
    send({ id, result: (await methods[request.method](...(request.params ?? []))) ?? null });
  } catch (error) {
    send({ id, error: error.message });
  }
}

const input = createInterface({ input: process.stdin });
input.on("line", (line) => {
  if (line.trim()) void answer(line);
});
input.on("close", () => {
  engine.stop();
  process.exit(0);
});
