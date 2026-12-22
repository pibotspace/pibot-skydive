// Starts win-watch.ps1 and splits its output into the observer's samples and the person-input
// counts, with the same shapes as observer.mjs and human.mjs give on macOS.
import { spawn } from "node:child_process";
import { join } from "node:path";

export function startWinWatch(log = () => {}) {
  const samples = [];
  const seconds = [];
  const child = spawn("powershell.exe", ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", join(import.meta.dirname, "win-watch.ps1")], { stdio: ["ignore", "pipe", "pipe"], windowsHide: true });
  let buffer = "";
  child.stdout.on("data", (chunk) => {
    buffer += chunk;
    let nl;
    while ((nl = buffer.indexOf("\n")) >= 0) {
      const line = buffer.slice(0, nl).trim();
      buffer = buffer.slice(nl + 1);
      const space = line.indexOf(" ");
      const at = Number(line.slice(0, space));
      const rest = line.slice(space + 1);
      if (rest.startsWith("input ")) {
        const [, hardware, synthetic] = rest.split(" ").map(Number);
        seconds.push({ at, hardware, synthetic });
      } else {
        try {
          samples.push({ at, ...JSON.parse(rest) });
        } catch {}
      }
    }
  });
  child.stderr.on("data", (d) => log(`win-watch: ${String(d).trim()}`));
  const stop = () => child.kill();
  return {
    observer: {
      samples,
      async ready(timeoutMs = 15000) {
        const until = Date.now() + timeoutMs;
        while (!samples.length && Date.now() < until) await new Promise((r) => setTimeout(r, 100));
        if (!samples.length) throw new Error("observer produced no samples");
      },
      stop,
    },
    human: {
      available: true,
      count(from, to) {
        return seconds.filter((s) => s.at > from && s.at - 1000 < to).reduce((n, s) => n + s.hardware, 0);
      },
      stop,
    },
  };
}
