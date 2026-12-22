// Tells the person's input apart from any agent's: a listen-only event tap (human-input.swift,
// compiled on first use into the system temp folder) counts, each second, the input events that
// came from hardware (no posting process) and those a program posted. A run with hardware input
// was disturbed by the person, so what changed on the desktop then is not the agent's doing.
// Needs Input Monitoring for the terminal that runs the bench; without it the runs are simply
// not marked.
import { execFileSync, spawn } from "node:child_process";
import { existsSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const SOURCE = join(import.meta.dirname, "human-input.swift");

function binary() {
  const out = join(tmpdir(), "bench-human-input");
  if (!existsSync(out) || statSync(out).mtimeMs < statSync(SOURCE).mtimeMs)
    execFileSync("swiftc", ["-O", SOURCE, "-o", out], { stdio: "ignore" });
  return out;
}

export function startHumanInput(log = () => {}) {
  const seconds = []; // { at, hardware, synthetic }: counts for the second ending at `at`
  let child;
  try {
    child = spawn(binary(), [], { stdio: ["pipe", "pipe", "ignore"] });
  } catch (error) {
    log(`human input not watched: ${error.message}`);
    return { available: false, count: () => undefined, stop() {} };
  }
  let available = true;
  let buffer = "";
  child.stdout.on("data", (chunk) => {
    buffer += chunk;
    let nl;
    while ((nl = buffer.indexOf("\n")) >= 0) {
      const line = buffer.slice(0, nl);
      buffer = buffer.slice(nl + 1);
      if (line.startsWith("error")) {
        available = false;
        log(`human input not watched: ${line}`);
        continue;
      }
      const [at, hardware, synthetic] = line.split(" ").map(Number);
      seconds.push({ at, hardware, synthetic });
    }
  });
  child.on("error", () => (available = false));
  return {
    get available() {
      return available;
    },
    /** Hardware input events in [from, to], or undefined when not watched. */
    count(from, to) {
      if (!available) return undefined;
      return seconds.filter((s) => s.at > from && s.at - 1000 < to).reduce((n, s) => n + s.hardware, 0);
    },
    stop() {
      child.stdin.end();
      child.kill();
    },
  };
}
