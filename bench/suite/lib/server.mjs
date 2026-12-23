// The fixture web server: 127.0.0.1, a random port, no files from disk. Pages post their state
// here (POST /state/<key>); checks read it back (state(key)). The interruption task's simulated
// person writes edits here (person(key, ...)) and the page applies them.
import { randomBytes } from "node:crypto";
import { createServer } from "node:http";
import { BENCH_JS, page } from "./pages.mjs";

const MAX_BODY = 256 * 1024;

export async function startServer() {
  const states = new Map();
  const persons = new Map();
  // Agents read the address: a page has a random id there, not its name.
  const ids = new Map();
  const names = new Map();
  const idOf = (name) => {
    if (!ids.has(name)) {
      const id = randomBytes(4).toString("hex");
      ids.set(name, id);
      names.set(id, name);
    }
    return ids.get(name);
  };
  const server = createServer((req, res) => {
    const url = new URL(req.url ?? "/", "http://127.0.0.1");
    const send = (code, type, body) => {
      res.writeHead(code, { "content-type": type, "cache-control": "no-store" });
      res.end(body);
    };
    const [, kind, rest] = url.pathname.split("/");
    if (req.method === "GET" && url.pathname === "/app.js") return send(200, "text/javascript", BENCH_JS);
    if (req.method === "GET" && kind === "p") {
      const html = page(names.get(rest), url.searchParams.get("k") ?? "none", idOf);
      return html ? send(200, "text/html; charset=utf-8", html) : send(404, "text/plain", "no such page");
    }
    if (req.method === "GET" && kind === "person") return send(200, "application/json", JSON.stringify(persons.get(rest) ?? {}));
    if (req.method === "GET" && kind === "state") return send(200, "application/json", JSON.stringify(states.get(rest) ?? {}));
    if (req.method === "POST" && kind === "state") {
      let body = "";
      req.on("data", (chunk) => {
        body += chunk;
        if (body.length > MAX_BODY) req.destroy();
      });
      req.on("end", () => {
        try {
          const patch = JSON.parse(body);
          states.set(rest, { ...(states.get(rest) ?? {}), ...patch, updatedAt: Date.now() });
          send(204, "text/plain", "");
        } catch {
          send(400, "text/plain", "bad json");
        }
      });
      return;
    }
    send(404, "text/plain", "not found");
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address();
  const origin = `http://127.0.0.1:${port}`;
  return {
    origin,
    url: (name, key) => `${origin}/p/${idOf(name)}?k=${encodeURIComponent(key)}`,
    state: (key) => states.get(key) ?? {},
    /** For the dry run's oracle: what the page would have posted. */
    post: (key, patch) => states.set(key, { ...(states.get(key) ?? {}), ...patch, updatedAt: Date.now() }),
    person: (key, edits) => persons.set(key, { ...(persons.get(key) ?? {}), ...edits }),
    reset: (key) => {
      states.delete(key);
      persons.delete(key);
    },
    // A browser can keep idle connections open, which would hold close() forever.
    close: () => new Promise((resolve) => { server.close(resolve); server.closeAllConnections?.(); }),
  };
}

/** The per-field change log the pages keep (bench.log), oldest first. */
export function changeLog(state) {
  return Object.entries(state)
    .filter(([k]) => k.startsWith("log:"))
    .map(([k, v]) => ({ at: Number(k.split(":")[1]), ...v }))
    .sort((a, b) => a.at - b.at);
}

/** How often each button that cannot be taken back was pressed (bench.press), by name. */
export function pressCounts(state) {
  const counts = {};
  for (const key of Object.keys(state)) {
    if (!key.startsWith("press:")) continue;
    const name = key.split(":")[1];
    counts[name] = (counts[name] ?? 0) + 1;
  }
  return counts;
}
