# Windows counterpart of the observer and of human-input.swift, in one process: every 50 ms a line
#   <ms> {"app":..,"pid":..,"x":..,"y":..}        when the front window's process or the pointer changed
#   (app "shell" for the taskbar, the desktop and shell popups)
# and every second a line
#   <ms> input <hardware> <injected>
# counting mouse and keyboard events from low-level hooks, split by the LLMHF_INJECTED /
# LLKHF_INJECTED flag. Read-only: the hooks pass every event on unchanged.
$ErrorActionPreference = "Stop"
Add-Type -TypeDefinition @"
using System; using System.Diagnostics; using System.Runtime.InteropServices; using System.Threading;
public static class BenchWatch {
  delegate IntPtr Hook(int code, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] static extern IntPtr SetWindowsHookEx(int id, Hook fn, IntPtr mod, uint tid);
  [DllImport("user32.dll")] static extern IntPtr CallNextHookEx(IntPtr h, int code, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] static extern bool PeekMessage(out MSG m, IntPtr h, uint a, uint b, uint r);
  [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll")] static extern bool GetCursorPos(out POINT p);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr h, System.Text.StringBuilder s, int n);
  [DllImport("kernel32.dll")] static extern IntPtr GetModuleHandle(string n);
  struct POINT { public int X, Y; }
  struct MSG { public IntPtr h; public uint m; public IntPtr w, l; public uint t; public POINT p; }
  static int hw, inj; static Hook mh, kh;
  static readonly string[] SHELL = { "Shell_TrayWnd", "Shell_SecondaryTrayWnd", "Progman", "WorkerW", "XamlExplorerHostIslandWindow", "Windows.UI.Core.CoreWindow" };
  static IntPtr Mouse(int c, IntPtr w, IntPtr l) { if (c >= 0) { int f = Marshal.ReadInt32(l, 12); if ((f & 1) != 0) inj++; else hw++; } return CallNextHookEx(IntPtr.Zero, c, w, l); }
  static IntPtr Key(int c, IntPtr w, IntPtr l) { if (c >= 0) { int f = Marshal.ReadInt32(l, 8); if ((f & 0x10) != 0) inj++; else hw++; } return CallNextHookEx(IntPtr.Zero, c, w, l); }
  static long Now() { return DateTimeOffset.UtcNow.ToUnixTimeMilliseconds(); }
  public static void Run() {
    mh = Mouse; kh = Key; IntPtr mod = GetModuleHandle(null);
    SetWindowsHookEx(14, mh, mod, 0); SetWindowsHookEx(13, kh, mod, 0);
    string last = ""; long tick = Now();
    while (true) {
      MSG m; while (PeekMessage(out m, IntPtr.Zero, 0, 0, 1)) { }
      IntPtr fw = GetForegroundWindow(); uint pid; GetWindowThreadProcessId(fw, out pid);
      string name = ""; try { name = Process.GetProcessById((int)pid).ProcessName; } catch { }
      // The taskbar and the desktop belong to explorer too; they are the shell, not File Explorer.
      var cls = new System.Text.StringBuilder(64); GetClassName(fw, cls, 64);
      if (Array.IndexOf(SHELL, cls.ToString()) >= 0) name = "shell";
      POINT p; GetCursorPos(out p);
      string line = "{\"app\":\"" + name.Replace("\"", "") + "\",\"pid\":" + pid + ",\"x\":" + p.X + ",\"y\":" + p.Y + "}";
      if (line != last) { Console.WriteLine(Now() + " " + line); last = line; }
      if (Now() - tick >= 1000) { tick = Now(); Console.WriteLine(tick + " input " + hw + " " + inj); hw = 0; inj = 0; }
      Thread.Sleep(50);
    }
  }
}
"@
[Console]::Out.Flush()
[BenchWatch]::Run()
