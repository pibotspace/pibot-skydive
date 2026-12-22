// What the harness itself does to apps on Windows, the counterpart of mac.mjs: open the fixtures,
// close what it opened, and name the apps. Pages open in Microsoft Edge under a profile of the
// harness's own (a temporary --user-data-dir), so closing them never touches the person's
// browser; folders open in File Explorer, and only windows showing the bench root are closed.
//
// Not on Windows (WIN_SKIP): the Notes and System Settings tasks (N2, N3), the interruption task
// (I1), whose "person" must be hardware input, and the Notepad tasks (see below). The harness never
// opens, closes or reads a Notepad window.
import { execFile, spawn } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { hostname, tmpdir } from "node:os";
import { join } from "node:path";
import { promisify } from "node:util";

const run = promisify(execFile);
const ps = (script) => run("powershell.exe", ["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", script], { timeout: 30_000, windowsHide: true });
const q = (s) => `'${String(s).replaceAll("'", "''")}'`;

const EDGE = [
  join(process.env["ProgramFiles(x86)"] ?? "C:\\Program Files (x86)", "Microsoft\\Edge\\Application\\msedge.exe"),
  join(process.env.ProgramFiles ?? "C:\\Program Files", "Microsoft\\Edge\\Application\\msedge.exe"),
];

// Tasks that need macOS-only apps, or hardware input from the harness; and the Notepad tasks:
// Windows 11 Notepad opens a file as a tab in the person's own Notepad window, next to their
// documents, so the harness cannot give the agent a window of its own there.
export const WIN_SKIP = ["N2-notes-create", "N3-settings-read", "I1-interrupt-handback", "N1-textedit-edit", "X1-copy-to-form", "X2-table-to-textedit", "C2-cjk-textedit"];
// The names the tasks use for apps, and the process names Windows reports for them.
export const WIN_APPS = { TextEdit: "Notepad", Finder: "File Explorer", browser: "Microsoft Edge" };
export const WIN_PROCESSES = { TextEdit: "notepad", Finder: "explorer", browser: "msedge" };
// Words in the prompts that name macOS apps, and what they become on Windows.
export const WIN_WORDS = [
  ["文本编辑", "记事本"],
  ["TextEdit", "Notepad"],
  ["访达", "文件资源管理器"],
  ["Finder", "File Explorer"],
];

export function realWin() {
  const profile = mkdtempSync(join(tmpdir(), "bench-edge-"));
  const edge = EDGE.find((p) => existsSync(p)) ?? EDGE[0];
  return {
    live: true,
    platform: "win32",
    browser: "Microsoft Edge",
    async openUrl(url) {
      spawn(edge, [`--user-data-dir=${profile}`, "--no-first-run", "--no-default-browser-check", "--new-window", url], { detached: true, stdio: "ignore" }).unref();
    },
    async openFile(path) {
      throw new Error(`no document tasks on Windows (would open ${path} in the person's Notepad)`);
    },
    async revealInFinder(path) {
      // Open the folder through the shell (a child of a hidden process could start hidden), then
      // wait until a File Explorer window shows that folder; fail the setup if none does.
      const shown = await ps(`
        $sh = New-Object -ComObject Shell.Application; $sh.Open(${q(path)})
        $until = (Get-Date).AddSeconds(10)
        do { Start-Sleep -Milliseconds 300; $w = @($sh.Windows() | Where-Object { $_.Document -and $_.Document.Folder.Self.Path -eq ${q(path)} }) } while ($w.Count -eq 0 -and (Get-Date) -lt $until)
        $w.Count
      `).then((r) => r.stdout, () => "0");
      if (!(Number(String(shown).trim()) > 0)) throw new Error(`File Explorer did not show ${path}`);
    },
    async computerName() {
      return hostname();
    },
    async noteBodies() {
      return [];
    },
    async deleteNotes() {},
    async personInFront(app) {
      await ps(`(New-Object -ComObject WScript.Shell).AppActivate(${q(app)}) | Out-Null`).catch(() => {});
    },
    async closeAll({ root }) {
      const r = q(root);
      await ps(`
        Get-CimInstance Win32_Process -Filter "Name='msedge.exe'" | Where-Object { $_.CommandLine -like '*${profile.replaceAll("'", "''")}*' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
        (New-Object -ComObject Shell.Application).Windows() | Where-Object { $_.Document -and $_.Document.Folder.Self.Path -like (${r} + '*') } | ForEach-Object { $_.Quit() }
      `).catch(() => {});
    },
    words: WIN_WORDS,
    /** The process name Windows reports for an app a task grants. */
    appName: (granted) => WIN_PROCESSES[granted] ?? granted,
    async humanNudge() {},
    dispose() {
      // Edge can hold its profile for a moment after it exits.
      rmSync(profile, { recursive: true, force: true, maxRetries: 10, retryDelay: 500 });
    },
  };
}
