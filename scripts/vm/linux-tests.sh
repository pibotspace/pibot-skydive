#!/usr/bin/env bash
# Runs inside the Linux VM (as root, via prlctl exec): starts a private Xvfb display with
# openbox, then every Rust test binary (live tests included) and the Node smoke tests.
# Usage: linux-tests.sh <share url>
set -uo pipefail
# A D-Bus session of our own: AT-SPI (the accessibility bus) starts in it on demand, so the
# probe's password-field check can be tested.
if [[ -z "${SKYDIVE_IN_DBUS:-}" ]]; then
  SKYDIVE_IN_DBUS=1 exec dbus-run-session -- bash "$0" "$@"
fi
share="$1"
d=/opt/skydive-test
rm -rf "$d/bin"; mkdir -p "$d/bin"
cd "$d"
fetch() { curl -sf "$share/$1" -o "$2"; }

if [[ ! -x "$d/node/bin/node" ]]; then
  fetch node-linux.tar.xz node.tar.xz && mkdir -p node && tar -xJf node.tar.xz -C node --strip-components=1 && rm node.tar.xz
fi
for n in $(curl -sf "$share/bin/" | grep -o 'href="[^"]*"' | cut -d'"' -f2); do
  fetch "bin/$n" "bin/$n"; chmod +x "bin/$n"
done
for f in skydive.node napi-smoke.mjs window-capture-smoke.mjs gtk-focus.py; do fetch "$f" "$f"; done
export SKYDIVE_GTK_HELPER="$d/gtk-focus.py"
only="${2:-}"   # "core": Rust tests only

# A display of our own, so nothing depends on (or disturbs) the VM's desktop session.
export DISPLAY=:99
pkill -f "Xvfb :99" 2>/dev/null; sleep 0.3
Xvfb :99 -screen 0 1280x800x24 -nolisten tcp >/tmp/xvfb.log 2>&1 &
xvfb=$!
for _ in $(seq 1 50); do xdpyinfo >/dev/null 2>&1 && break; sleep 0.1; done
openbox >/tmp/openbox.log 2>&1 &
wm=$!
sleep 1

failed=0
for t in bin/*; do
  out=$(timeout 120 "$t" --include-ignored --test-threads=1 2>&1); rc=$?
  echo "$(basename "$t") : $(echo "$out" | grep '^test result' | tr '\n' ' ')"
  if [[ $rc -ne 0 ]]; then failed=$((failed+1)); echo "$out" | tail -30; fi
done

if [[ "$only" != core ]]; then
  echo "== napi-smoke"
  ./node/bin/node napi-smoke.mjs "$d/skydive.node" || failed=$((failed+1))

  echo "== window-capture-smoke"
  # A text window of another process that publishes AT-SPI (the probe refuses to type into
  # apps whose focus it cannot see), in front with its text view focused.
  python3 gtk-focus.py text &
  helper=$!
  win=""
  for _ in $(seq 1 50); do win=$(xdotool search --onlyvisible --name "^skydive text$" 2>/dev/null | head -1); [[ -n "$win" ]] && break; sleep 0.1; done
  sleep 1
  ./node/bin/node window-capture-smoke.mjs "$d/skydive.node" "$win" "$helper" || failed=$((failed+1))
  if curl -sf -o bench.mjs "$share/bench.mjs" 2>/dev/null; then
    echo "== bench"
    eval "$(xdotool getwindowgeometry --shell "$win")"
    ./node/bin/node bench.mjs "$d/skydive.node" "$helper" $((X + WIDTH / 2)) $((Y + HEIGHT / 2)) "$win" || failed=$((failed+1))
    rm -f bench.mjs
  fi
  kill $helper 2>/dev/null
fi

kill $wm $xvfb 2>/dev/null
echo "failures: $failed"
exit $((failed != 0))
