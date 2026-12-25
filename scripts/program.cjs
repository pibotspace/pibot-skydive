// The skydive program behind the interface of skydive.node, so that the same checks run on both:
//   SKYDIVE_PROGRAM=target/release/skydive node scripts/napi-smoke.mjs "$PWD/scripts/program.cjs"
// For tests only. The module answers many calls at once and throws at once; this blocks until the
// program has done the same.
const { spawn } = require("node:child_process");
const {
  MessageChannel, Worker, isMainThread, receiveMessageOnPort, workerData,
} = require("node:worker_threads");

if (!isMainThread) {
  // Owns the program; every line it writes goes to the main thread, which may be blocked.
  const { port, flag, program, args } = workerData;
  const child = spawn(program, args, { stdio: ["pipe", "pipe", "inherit"], windowsHide: true });
  const tell = (message) => {
    port.postMessage(message);
    Atomics.add(flag, 0, 1);
    Atomics.notify(flag, 0);
  };
  require("node:readline").createInterface({ input: child.stdout }).on("line", (line) => tell(JSON.parse(line)));
  child.on("error", (error) => tell({ gone: error.message }));
  child.on("exit", (code) => tell({ gone: `the program ended (${code})` }));
  port.on("message", (request) => child.stdin.write(`${JSON.stringify(request)}\n`));
  return;
}

const program = process.env.SKYDIVE_PROGRAM;
if (!program) throw new Error("set SKYDIVE_PROGRAM to the path of the skydive program");

class Program {
  constructor(args = []) {
    this.flag = new Int32Array(new SharedArrayBuffer(4));
    const { port1, port2 } = new MessageChannel();
    this.port = port1;
    this.waiting = new Map();
    this.frames = new Map();
    this.id = 0;
    new Worker(__filename, {
      workerData: { port: port2, flag: this.flag, program, args: args.map(String) },
      transferList: [port2],
    }).unref();
    port1.on("message", (message) => this.take(message));
    port1.unref();
  }

  take(message) {
    if (message.gone) throw new Error(message.gone);
    if (message.event === "frame") {
      const { event, session, ...frame } = message;
      frame.regions = frame.regions.map((r) => ({ ...r, data: Buffer.from(r.data, "base64") }));
      return setImmediate(() => this.frames.get(session)?.(frame));
    }
    const settle = this.waiting.get(message.id);
    this.waiting.delete(message.id);
    settle(message);
  }

  send(method, params, settle) {
    this.waiting.set(++this.id, settle);
    this.port.postMessage({ id: this.id, method, params });
  }

  /** The answer, waited for. */
  now(method, ...params) {
    let answer;
    this.send(method, params, (message) => (answer = message));
    while (!answer) {
      const seen = Atomics.load(this.flag, 0);
      const next = receiveMessageOnPort(this.port);
      if (next) this.take(next.message);
      else Atomics.wait(this.flag, 0, seen);
    }
    if ("error" in answer) throw new Error(answer.error);
    return answer.result;
  }

  /** A promise of the answer. What is refused at once throws, as in the module: the program
   * answers it before the next request. */
  later(method, ...params) {
    let refused;
    this.port.ref();
    const promise = new Promise((resolve, reject) => {
      this.send(method, params, (message) => {
        if (!this.waiting.size && !this.frames.size) this.port.unref();
        if ("error" in message) reject((refused = new Error(message.error)));
        else resolve(message.result);
      });
    });
    this.now("version");
    if (!refused) return promise;
    promise.catch(() => {});
    throw refused;
  }
}

const shared = new Program();
const text = async (report) => JSON.stringify(await report);
const picture = async (image) => {
  const { data, ...rest } = await image;
  return { ...rest, data: Buffer.from(data, "base64") };
};

class InputGuardEngine {
  constructor(overlayPids) {
    this.program = new Program(overlayPids ?? []);
  }
  runBatch(actions) {
    return text(this.program.later("runBatch", json(actions)));
  }
  runBackgroundBatch(pid, window, actions, meant) {
    return text(this.program.later("runBackgroundBatch", pid, window, json(actions), json(meant ?? "null")));
  }
  runBorrowedBatch(pid, window, actions) {
    return text(this.program.later("runBorrowedBatch", pid, window, json(actions)));
  }
  runBatchInWindow(window, actions, paceMs) {
    return text(this.program.later("runBatchInWindow", window, json(actions), paceMs));
  }
  waitForTrip(timeoutMs) {
    return this.program.later("waitForTrip", timeoutMs);
  }
}
for (const name of ["start", "stop", "setGrantedPids", "beginOwnInput", "endOwnInput", "trip", "reset", "state", "stats"]) {
  InputGuardEngine.prototype[name] = function (...params) {
    return this.program.now(name, ...params) ?? undefined;
  };
}

/** Text that is not JSON goes on as it is; the program refuses it as the module does. */
function json(source) {
  try {
    return JSON.parse(source);
  } catch {
    return source;
  }
}

class Capture {
  static start(options, onFrame) {
    const capture = new Capture();
    capture.session = shared.now("startCapture", options, Boolean(onFrame)).session;
    if (onFrame) {
      shared.frames.set(capture.session, onFrame);
      shared.port.ref();
    }
    return capture;
  }
  get info() {
    return shared.now("captureInfo", this.session);
  }
  get running() {
    return this.info.running;
  }
  get displayId() {
    return this.info.displayId;
  }
  get displayBounds() {
    return this.info.displayBounds;
  }
  get missingPids() {
    return this.info.missingPids;
  }
  update(pids, excludeWindows) {
    return shared.now("updateCapture", this.session, pids, excludeWindows);
  }
  snapshot(timeoutMs) {
    return picture(shared.later("snapshot", this.session, timeoutMs));
  }
  snapshotImage(options) {
    return picture(shared.later("snapshotImage", this.session, options));
  }
  stop() {
    shared.now("stopCapture", this.session);
    shared.frames.delete(this.session);
    if (!shared.waiting.size && !shared.frames.size) shared.port.unref();
  }
}

module.exports = {
  InputGuardEngine,
  [process.platform === "darwin" ? "CaptureSession" : "WindowCapture"]: Capture,
};
for (const name of ["version", "permissions", "requestInputMonitoring", "requestPostEvents", "backgroundWindows", "screenCapturePermission", "requestScreenCapture", "displayAt"]) {
  module.exports[name] = (...params) => shared.now(name, ...params);
}
for (const name of ["secureFrames", "soundOutput", "setSoundOutput"]) {
  module.exports[name] = (...params) => shared.later(name, ...params);
}
