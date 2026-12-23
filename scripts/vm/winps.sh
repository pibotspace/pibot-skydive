#!/usr/bin/env bash
# Runs a PowerShell script (file argument or stdin) in the Windows VM as the logged-in user,
# so hooks and window capture see the real desktop. The script travels over the host-only
# HTTP share (scripts/vm/share.sh): prlctl exec rejects long command lines.
# Env: SKYDIVE_WIN_VM (default "Windows 11"), SKYDIVE_SHARE_DIR, SKYDIVE_SHARE_URL,
# SKYDIVE_THROWAWAY_VM (handed to the script).
set -euo pipefail
vm="${SKYDIVE_WIN_VM:-Windows 11}"
dir="${SKYDIVE_SHARE_DIR:?run under scripts/vm/share.sh}"
url="${SKYDIVE_SHARE_URL:?run under scripts/vm/share.sh}"
throwaway="${SKYDIVE_THROWAWAY_VM:-}"
[[ "$throwaway" =~ ^[A-Za-z0-9._-]*$ ]] || { echo "SKYDIVE_THROWAWAY_VM is no host name" >&2; exit 2; }
name="_run_$$_$RANDOM.ps1"
{
  printf '$ProgressPreference="SilentlyContinue"; [Console]::OutputEncoding=[Text.Encoding]::UTF8\n'
  printf '$Share="%s"\n' "$url"
  printf '$env:SKYDIVE_THROWAWAY_VM="%s"\n' "$throwaway"
  cat "${1:-/dev/stdin}"
} > "$dir/$name"
loader="\$ProgressPreference='SilentlyContinue'; \$f=\"\$env:TEMP\\$name\"; Invoke-WebRequest -UseBasicParsing $url/$name -OutFile \$f; & \$f; \$c=\$LASTEXITCODE; Remove-Item \$f; exit \$c"
enc=$(printf '%s' "$loader" | iconv -f UTF-8 -t UTF-16LE | base64 | tr -d '\n')
set +e
prlctl exec "$vm" --current-user powershell -NoProfile -ExecutionPolicy Bypass -EncodedCommand "$enc"
rc=$?
rm -f "$dir/$name"
exit $rc
