# Runs inside the Windows VM (via winps.sh): every Rust test binary with the live tests, then
# the Node smoke tests against the release module. Exit code 1 when anything fails.
# The windows it types into are its own: it closes no process it did not start, and it touches
# no other app's windows, documents or saved session.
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
using System; using System.Runtime.InteropServices;
public static class SkydiveWin {
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr c);
}
"@
# A text window of another process, filled by one RichEdit control (what Notepad's editor is
# made of). It writes its window handle to a file once it shows, and closes by itself after ten
# minutes should this script be stopped before it does that.
$helper = "$d\text-window.ps1"; $handleFile = "$d\text-window.txt"
Remove-Item $handleFile -ErrorAction SilentlyContinue
Set-Content -Path $helper -Encoding ASCII -Value @'
param([string]$HandleFile)
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$form = New-Object System.Windows.Forms.Form
$form.Text = "skydive text"
$form.StartPosition = "CenterScreen"
$form.ClientSize = New-Object System.Drawing.Size(640, 400)
$form.TopMost = $true
$box = New-Object System.Windows.Forms.RichTextBox
$box.Dock = "Fill"
$form.Controls.Add($box)
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 600000
$timer.Add_Tick({ $form.Close() })
$timer.Start()
$form.Add_Shown({ $form.Activate(); [void]$box.Focus(); [IO.File]::WriteAllText($HandleFile, $form.Handle.ToInt64().ToString()) })
[void]$form.ShowDialog()
'@
# -NoNewWindow: started hidden instead, the process would open its first window hidden too.
$window = Start-Process powershell -NoNewWindow -PassThru `
  -ArgumentList "-NoProfile -ExecutionPolicy Bypass -File `"$helper`" `"$handleFile`""
try {
  $hwnd = [IntPtr]::Zero
  for ($i = 0; $i -lt 75 -and -not $window.HasExited; $i++) {
    Start-Sleep -Milliseconds 200
    $said = Get-Content $handleFile -ErrorAction SilentlyContinue
    if ($said) { $hwnd = [IntPtr][int64]$said; break }
  }
  if ($hwnd -eq [IntPtr]::Zero) { "the text window never showed"; $failed++ } else {
    Start-Sleep -Milliseconds 500
    # Physical pixels, like the injector (-4: per-monitor DPI aware v2). The middle of the
    # window is its text area; the smoke test clicks it, which also brings the window forward.
    [void][SkydiveWin]::SetThreadDpiAwarenessContext([IntPtr](-4))
    $r = New-Object SkydiveWin+RECT; [void][SkydiveWin]::GetWindowRect($hwnd, [ref]$r)
    $cx = [int](($r.Left + $r.Right) / 2); $cy = [int](($r.Top + $r.Bottom) / 2)
    "== window-capture-smoke"
    & $node "$d\window-capture-smoke.mjs" "$d\skydive.node" $hwnd.ToInt64() $window.Id $cx $cy 2>&1 | Out-String
    if ($LASTEXITCODE -ne 0) { $failed++ }
    try { Invoke-WebRequest -UseBasicParsing "$Share/bench.mjs" -OutFile "$d\bench.mjs"; $bench = $true } catch { $bench = $false }
    if ($bench) {
      "== bench"
      & $node "$d\bench.mjs" "$d\skydive.node" $window.Id $cx $cy $hwnd.ToInt64() 2>&1 | Out-String
      if ($LASTEXITCODE -ne 0) { $failed++ }
      Remove-Item "$d\bench.mjs"
    }
  }
} finally {
  # Only the process started above.
  if (-not $window.HasExited) { $window | Stop-Process -Force }
  Remove-Item $helper, $handleFile -ErrorAction SilentlyContinue
}
"failures: $failed"
exit [int]($failed -ne 0)
