// What the harness itself does to apps on macOS: open the fixtures, read back app state for checks,
// close what it opened, and play the person in the interruption task. Each call is narrow: it only
// closes tabs of the fixture server and documents and folders under the bench root, never "the front
// window". A browser window is closed only when the bench opened it and nothing else is in it.
//
// The dry run swaps all of this for fakeMac(), so nothing here runs without a live run.
import { execFile } from "node:child_process";
import { promisify } from "node:util";

const run = promisify(execFile);
const osa = async (script, lang = "AppleScript") =>
  (await run("osascript", ["-l", lang, "-e", script], { timeout: 20_000 })).stdout.trim();
const q = (s) => `"${String(s).replaceAll("\\", "\\\\").replaceAll('"', '\\"')}"`;

/**
 * Closes the tabs of `browser` whose address starts with `base`. The last tab of a window takes the
 * window with it: that is done only for the windows in `opened` (ids); in any other window the page
 * is replaced by an empty one.
 */
export const closeTabsScript = (browser, base, opened) => `
tell application "System Events" to set isRunning to exists process ${q(browser)}
if isRunning then
  tell application ${q(browser)}
    repeat with oneWindow in (get id of every window)
      set wid to contents of oneWindow
      try
        repeat with i from (count of tabs of window id wid) to 1 by -1
          try
            if (URL of tab i of window id wid) starts with ${q(base)} then
              if (count of tabs of window id wid) > 1 then
                close tab i of window id wid
              else if {${[...opened].map(Number).join(", ")}} contains wid then
                close window id wid
              else
                set URL of tab i of window id wid to "about:blank"
              end if
            end if
          end try
        end repeat
      end try
    end repeat
  end tell
end if`;

/** Closes the Finder windows showing the folder `root` or one inside it, whatever opened them. */
export const closeFoldersScript = (root) => `
tell application "System Events" to set isRunning to exists process "Finder"
if isRunning then
  tell application "Finder"
    repeat with oneWindow in (get id of every Finder window)
      try
        set wid to contents of oneWindow
        if (POSIX path of (target of Finder window id wid as alias)) starts with ${q(`${root}/`)} then close Finder window id wid
      end try
    end repeat
  end tell
end if`;

export function realMac({ browser = "Safari" } = {}) {
  const opened = new Set(); // Finder windows
  const openedPages = new Set(); // browser windows
  const browserWindows = async () =>
    (await osa(`tell application "System Events" to set isRunning to exists process ${q(browser)}
if isRunning then tell application ${q(browser)} to get id of every window`).catch(() => "")).split(/,\s*/).filter(Boolean);
  return {
    live: true,
    browser,
    async openUrl(url) {
      // The page may open as a tab in a window the person has: only a window that is new
      // afterwards and shows the page is the bench's own.
      const before = new Set(await browserWindows());
      await run("open", ["-a", browser, url]);
      const tab = browser === "Safari" ? "current tab" : "active tab";
      for (let i = 0; i < 20; i++) {
        const showing = (await osa(`tell application ${q(browser)} to get id of every window whose URL of ${tab} is ${q(url)}`).catch(() => "")).split(/,\s*/).filter(Boolean);
        for (const id of showing) if (!before.has(id)) openedPages.add(id);
        if (showing.length) break;
        await new Promise((r) => setTimeout(r, 150));
      }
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
        closeTabsScript(browser, `${origin}/`, openedPages),
        `tell application "System Events" to if exists process "TextEdit" then tell application "TextEdit" to close (every document whose path starts with ${q(`${root}/`)}) saving no`,
        closeFoldersScript(root),
      ];
      for (const s of scripts) await osa(s).catch(() => {});
      // The bench's own Finder windows, one by one (one that is already gone must not stop the rest).
      for (const id of opened) await osa(`tell application "Finder" to if exists Finder window id ${Number(id)} then close Finder window id ${Number(id)}`).catch(() => {});
      opened.clear();
      openedPages.clear();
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
