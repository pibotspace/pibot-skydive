# Runs inside the Windows VM (via winps.sh): the real-app matrix (scripts/app-matrix.mjs)
# against the release module, in the logged-in user's desktop session. Exit code 1 on failure.
# It takes over the desktop and types into real apps, so it runs only on a machine named as a
# throwaway one: SKYDIVE_THROWAWAY_VM must be this machine's host name. app-matrix.mjs closes
# what it started, by process id; no other process and no saved session is touched.
$name = [Net.Dns]::GetHostName()
if ($env:SKYDIVE_THROWAWAY_VM -ne $name) {
  "refused: set SKYDIVE_THROWAWAY_VM=$name if this is a throwaway test machine"
  exit 2
}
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

& $node "$d\app-matrix.mjs" "$d\skydive.node" @targets 2>&1 | Out-String
exit $LASTEXITCODE
