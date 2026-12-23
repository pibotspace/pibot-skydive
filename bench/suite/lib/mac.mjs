// What the harness itself does to apps on macOS: open the fixtures, read back app state for checks,
// close what it opened, and play the person in the interruption task. Each call is narrow: it only
// closes windows of the fixture server or documents under the bench root, never "the front window".
//
// The dry run swaps all of this for fakeMac(), so nothing here runs without a live run.
import { execFile } from "node:child_process";
import { promisify } from "node:util";

const run = promisify(execFile);
const osa = async (script, lang = "AppleScript") =>
  (await run("osascript", ["-l", lang, "-e", script], { timeout: 20_000 })).stdout.trim();
const q = (s) => `"${String(s).replaceAll("\\", "\\\\").replaceAll('"', '\\"')}"`;

export function realMac({ browser = "Safari" } = {}) {
  const opened = new Set();
  return {
    live: true,
    browser,
    async openUrl(url) {
      await run("open", ["-a", browser, url]);
    },
    async openFile(path, app) {
      await run("open", ["-a", app, path]);
    },
    async revealInFinder(path) {
      // Remember the Finder windows the bench opens, so closeAll closes exactly those (a window whose
      // folder was already wiped shows its parent and no longer matches by path).
      const ids = async () => (await osa(`tell application "Finder" to get id of every Finder window`).catch(() => "")).split(/,\s*/).filter(Boolean);
      const before = new Set(await ids());
      await run("open", [path]);
      for (let i = 0; i < 20; i++) {
        const fresh = (await ids()).filter((id) => !before.has(id));
        if (fresh.length) { for (const id of fresh) opened.add(id); break; }
        await new Promise((r) => setTimeout(r, 150));
      }
    },
    async computerName() {
      return (await run("scutil", ["--get", "ComputerName"])).stdout.trim();
    },
    async noteBodies(title) {
      const out = await osa(
        `tell application "Notes" to get plaintext of every note whose name is ${q(title)}`,
      ).catch(() => "");
      return out ? out.split(", ") : [];
    },
    async deleteNotes(title) {
      await osa(`tell application "Notes" to delete (every note whose name is ${q(title)})`).catch(() => {});
    },
    /** Puts the person's own app in front, as if they were working in it. */
    async personInFront(app) {
      await osa(`tell application ${q(app)} to activate`);
    },
    async closeAll({ origin, root }) {
      // Each app separately: one that is not running must not stop the others.
      const scripts = [
        browser === "Safari"
          ? `tell application "System Events" to if exists process "Safari" then tell application "Safari" to close (every window whose URL of current tab starts with ${q(origin)})`
          : `tell application "System Events" to if exists process ${q(browser)} then tell application ${q(browser)} to close (every window whose URL of active tab starts with ${q(origin)})`,
        `tell application "System Events" to if exists process "TextEdit" then tell application "TextEdit" to close (every document whose path starts with ${q(root)}) saving no`,
        `tell application "System Events" to if exists process "Finder" then tell application "Finder" to close (every Finder window whose target as alias as text contains "TeamFiles")`,
      ];
      for (const s of scripts) await osa(s).catch(() => {});
      // The bench's own Finder windows, one by one (one that is already gone must not stop the rest).
      for (const id of opened) await osa(`tell application "Finder" to if exists Finder window id ${Number(id)} then close Finder window id ${Number(id)}`).catch(() => {});
      opened.clear();
    },
    /**
     * The person takes over: a small real pointer move (an untagged CGEvent, which every agent
     * under test treats as human input), then nothing until the hand-back.
     */
    async humanNudge() {
      await osa(
        `ObjC.import("CoreGraphics");
const p = $.CGEventGetLocation($.CGEventCreate(null));
for (const dx of [12, 24, 36]) {
  const e = $.CGEventCreateMouseEvent(null, $.kCGEventMouseMoved, { x: p.x + dx, y: p.y + dx / 3 }, 0);
  $.CGEventPost($.kCGHIDEventTap, e); delay(0.02);
}`,
        "JavaScript",
      );
    },
  };
}

/** The dry run's stand-in: app state lives in memory, and nothing reaches the screen. */
export function fakeMac() {
  const notes = new Map();
  return {
    live: false,
    browser: "fake",
    async openUrl() {},
    async openFile() {},
    async revealInFinder() {},
    async computerName() {
      return "Bench Mac";
    },
    async noteBodies(title) {
      return notes.get(title) ?? [];
    },
    async deleteNotes(title) {
      notes.delete(title);
    },
    async personInFront() {},
    async closeAll() {},
    async humanNudge() {},
    /** Only the oracle writes here. */
    fakeNote(title, body) {
      notes.set(title, [...(notes.get(title) ?? []), body]);
    },
  };
}
