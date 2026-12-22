# Runs inside the Windows VM (via winps.sh): the real-app matrix (scripts/app-matrix.mjs)
# against the release module, in the logged-in user's desktop session. Exit code 1 on failure.
$d = "$env:USERPROFILE\skydive-test"
New-Item -ItemType Directory -Force $d | Out-Null

$arch = (Invoke-WebRequest -UseBasicParsing "$Share/node-arch.txt").Content.Trim()
$node = "$d\node-$arch\node.exe"
if (-not (Test-Path $node)) {
  # Portable Node in the user folder; nothing is installed system-wide.
  Invoke-WebRequest -UseBasicParsing "$Share/node-win.zip" -OutFile "$d\node.zip"
  Expand-Archive -Force "$d\node.zip" "$d\nodex"
  Move-Item (Get-ChildItem "$d\nodex" | Select -First 1).FullName "$d\node-$arch"
  Remove-Item -Recurse "$d\nodex", "$d\node.zip"
}
foreach ($f in "skydive.node", "app-matrix.mjs", "matrix-targets.txt") {
  Invoke-WebRequest -UseBasicParsing "$Share/$f" -OutFile "$d\$f"
}
$targets = (Get-Content "$d\matrix-targets.txt" -Raw).Trim() -split "\s+"

# Notepad restores the tabs of a killed instance as extra windows that take our keys: start
# from none. Edge windows left from an earlier run would be granted too: close them.
foreach ($p in "notepad", "msedge") { Get-Process $p -ErrorAction SilentlyContinue | Stop-Process -Force }
Start-Sleep -Milliseconds 800
$np = "$env:LOCALAPPDATA\Packages\Microsoft.WindowsNotepad_8wekyb3d8bbwe\LocalState"
foreach ($s in "TabState", "WindowState") { Remove-Item -Recurse -Force "$np\$s" -ErrorAction SilentlyContinue }

& $node "$d\app-matrix.mjs" "$d\skydive.node" @targets 2>&1 | Out-String
$rc = $LASTEXITCODE
foreach ($p in "notepad", "msedge") { Get-Process $p -ErrorAction SilentlyContinue | Stop-Process -Force }
exit $rc
