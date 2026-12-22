// napi 冒烟测试：在 Node 中加载 skydive-napi，检查 JS 接口（不会真实注入任何键鼠事件）。
// 用法：node scripts/napi-smoke.mjs <path-to-skydive.node>
import { createRequire } from "node:module";
import assert from "node:assert/strict";

const require = createRequire(import.meta.url);
const mod = require(process.argv[2]);
const { version, permissions, requestInputMonitoring, requestPostEvents, InputGuardEngine } = mod;

const step = (name) => console.log(`  ✓ ${name}`);

assert.equal(version(), "0.1.0");
step("version()");

const perms = permissions();
assert.equal(typeof perms.inputMonitoring, "boolean");
assert.equal(typeof perms.postEvents, "boolean");
step(`permissions() = ${JSON.stringify(perms)}`);
// 只检查导出，不调用：在旧系统上调用会弹出系统授权对话框。
assert.equal(typeof requestInputMonitoring, "function");
assert.equal(typeof requestPostEvents, "function");
step("requestInputMonitoring / requestPostEvents exported");

const engine = new InputGuardEngine([]);
assert.equal(engine.state(), "armed");
assert.equal(engine.stats().listening, false);
step("new InputGuardEngine(): armed, not listening");

assert.throws(() => engine.runBatch("not json"), /protocol error: invalid action batch/);
assert.throws(() => engine.trip("bored"), /unknown trip reason: bored/);
step("invalid input is rejected synchronously");

if (["darwin", "win32", "linux"].includes(process.platform)) {
  assert.throws(() => engine.runBatch("[]"), /listener not running/);
  step("runBatch before start() is refused (no injection without a guard)");
}

assert.equal(await engine.waitForTrip(20), null);
assert.equal(engine.trip("voice"), true);
assert.equal(engine.trip("host_stop"), false);
assert.equal(engine.state(), "voice");
const t0 = performance.now();
assert.equal(await engine.waitForTrip(5000), "voice");
assert.ok(performance.now() - t0 < 500);
assert.equal(engine.reset(), true);
assert.equal(engine.state(), "armed");
step("trip / waitForTrip / reset");

if (["darwin", "win32", "linux"].includes(process.platform) && perms.inputMonitoring) {
  // 监听开启后，真人键鼠输入会触发熔断（这正是要保护的行为），所以这一段约 1 秒内请勿操作键鼠。
  console.log("  (listener on: keep hands off keyboard and mouse for ~1 s)");
  engine.start();
  assert.equal(engine.stats().listening, true);
  step("start() with Input Monitoring");

  const empty = JSON.parse(await engine.runBatch("[]"));
  assert.deepEqual(empty, { executed: 0, total: 0, outcome: "completed" });
  const wait = JSON.parse(await engine.runBatch('[{"type":"wait","ms":10}]'));
  assert.deepEqual(wait, { executed: 1, total: 1, outcome: "completed" });
  step("runBatch resolves with report JSON");

  // 策略默认拒绝一切：动作在注入前就被拒绝，不会发出任何事件。
  engine.setGrantedPids([]);
  const denied = JSON.parse(await engine.runBatch('[{"type":"move","x":5,"y":5}]'));
  assert.equal(denied.outcome, "failed");
  assert.equal(denied.index, 0);
  assert.match(denied.error, /^policy denied: /);
  step(`default-deny policy: ${denied.error}`);

  const first = engine.runBatch('[{"type":"wait","ms":200}]');
  assert.throws(() => engine.runBatch("[]"), /a batch is already running/);
  assert.equal(JSON.parse(await first).outcome, "completed");
  step("only one batch at a time");

  const slow = engine.runBatch('[{"type":"wait","ms":10000}]');
  setTimeout(() => engine.trip("voice"), 50);
  const t1 = performance.now();
  const interrupted = JSON.parse(await slow);
  assert.deepEqual(interrupted, { executed: 0, total: 1, outcome: "tripped", reason: "voice" });
  assert.ok(performance.now() - t1 < 1000);
  engine.reset();
  step("trip interrupts a running batch from JS");

  engine.stop();
  assert.notEqual(engine.state(), "armed");
  assert.equal(engine.stats().listening, false);
  step("stop() trips the fuse");
} else {
  console.log("  - Input Monitoring not granted: listener checks skipped");
}

console.log("napi smoke test passed");
