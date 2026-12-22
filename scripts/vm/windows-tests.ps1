# Runs inside the Windows VM (via winps.sh): every Rust test binary with the live tests, then
# the Node smoke tests against the release module. Exit code 1 when anything fails.
$d = "$env:USERPROFILE\skydive-test"
$bin = "$d\bin"
New-Item -ItemType Directory -Force $d | Out-Null
if (Test-Path $bin) { Remove-Item -Recurse -Force $bin }
New-Item -ItemType Directory -Force $bin | Out-Null
$failed = 0

$arch = (Invoke-WebRequest -UseBasicParsing "$Share/node-arch.txt").Content.Trim()
$node = "$d\node-$arch\node.exe"
if (-not (Test-Path $node)) {
  # Portable Node in the user folder; nothing is installed system-wide.
  Invoke-WebRequest -UseBasicParsing "$Share/node-win.zip" -OutFile "$d\node.zip"
  Expand-Archive -Force "$d\node.zip" "$d\nodex"
  Move-Item (Get-ChildItem "$d\nodex" | Select -First 1).FullName "$d\node-$arch"
  Remove-Item -Recurse "$d\nodex", "$d\node.zip"
}

$names = (Invoke-WebRequest -UseBasicParsing "$Share/bin/").Links.href | ? { $_ -like "*.exe" }
foreach ($n in $names) { Invoke-WebRequest -UseBasicParsing "$Share/bin/$n" -OutFile "$bin\$n" }
foreach ($n in $names) {
  $p = Start-Process -FilePath "$bin\$n" -ArgumentList "--include-ignored --test-threads=1" -PassThru -NoNewWindow `
    -RedirectStandardOutput "$bin\$n.out" -RedirectStandardError "$bin\$n.err"
  # Without touching Handle first, ExitCode stays empty for redirected processes.
  $null = $p.Handle
  if (-not $p.WaitForExit(120000)) { $p | Stop-Process -Force; "$n : TIMEOUT"; $failed++; continue }
  $sum = (Get-Content "$bin\$n.out" | ? { $_ -match "^test result" }) -join " "
  "$n : $sum"
  if ($p.ExitCode -ne 0) { $failed++; Get-Content "$bin\$n.out" -Tail 30; Get-Content "$bin\$n.err" -Tail 30 }
}

foreach ($f in "skydive.node", "napi-smoke.mjs", "window-capture-smoke.mjs") {
  Invoke-WebRequest -UseBasicParsing "$Share/$f" -OutFile "$d\$f"
}
"== napi-smoke"
& $node "$d\napi-smoke.mjs" "$d\skydive.node" 2>&1 | Out-String
if ($LASTEXITCODE -ne 0) { $failed++ }

Add-Type @"
using System; using System.Runtime.InteropServices; using System.Text;
public static class SkydiveFg {
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr h, StringBuilder s, int n);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr c);
}
"@
# Notepad restores the tabs and windows of a killed instance as extra windows that take the keys
# meant for ours: start from none.
Get-Process notepad -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 500
$np = "$env:LOCALAPPDATA\Packages\Microsoft.WindowsNotepad_8wekyb3d8bbwe\LocalState"
foreach ($s in "TabState", "WindowState") { Remove-Item -Recurse -Force "$np\$s" -ErrorAction SilentlyContinue }
# A file of our own: Notepad restores unsaved tabs of a killed instance; opening a file makes
# its new tab the active one.
$file = "$env:TEMP\skydive-smoke.txt"; Set-Content -Path $file -Value "" -NoNewline
Start-Process notepad.exe -ArgumentList "`"$file`""
$hwnd = [IntPtr]::Zero
for ($i = 0; $i -lt 75; $i++) {
  Start-Sleep -Milliseconds 200
  $h = [SkydiveFg]::GetForegroundWindow(); $sb = New-Object Text.StringBuilder 128; [void][SkydiveFg]::GetClassName($h, $sb, 128)
  if ($sb.ToString() -eq "Notepad") { $hwnd = $h; break }
}
if ($hwnd -eq [IntPtr]::Zero) { "Notepad never came to the front"; $failed++ } else {
  $owner = 0; [void][SkydiveFg]::GetWindowThreadProcessId($hwnd, [ref]$owner)
  Start-Sleep -Milliseconds 2000
  # Physical pixels, like the injector (-4: per-monitor DPI aware v2). The middle of the
  # window is Notepad's editor; the smoke test clicks it so the editor has keyboard focus.
  [void][SkydiveFg]::SetThreadDpiAwarenessContext([IntPtr](-4))
  $r = New-Object SkydiveFg+RECT; [void][SkydiveFg]::GetWindowRect($hwnd, [ref]$r)
  $cx = [int](($r.Left + $r.Right) / 2); $cy = [int](($r.Top + $r.Bottom) / 2)
  "== window-capture-smoke"
  & $node "$d\window-capture-smoke.mjs" "$d\skydive.node" $hwnd.ToInt64() $owner $cx $cy 2>&1 | Out-String
  if ($LASTEXITCODE -ne 0) { $failed++ }
  try { Invoke-WebRequest -UseBasicParsing "$Share/bench.mjs" -OutFile "$d\bench.mjs"; $bench = $true } catch { $bench = $false }
  if ($bench) {
    "== bench"
    & $node "$d\bench.mjs" "$d\skydive.node" $owner $cx $cy $hwnd.ToInt64() 2>&1 | Out-String
    if ($LASTEXITCODE -ne 0) { $failed++ }
    Remove-Item "$d\bench.mjs"
  }
}
Get-Process notepad -ErrorAction SilentlyContinue | Stop-Process -Force
"failures: $failed"
exit [int]($failed -ne 0)
