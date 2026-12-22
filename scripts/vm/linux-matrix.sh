#!/usr/bin/env bash
# Runs inside the Linux VM (as root, via linuxsh.sh): the real-app matrix
# (scripts/app-matrix.mjs) on a private Xvfb display with openbox, with a session bus so the
# apps publish AT-SPI (the probe refuses to type where it cannot see the focus).
# Usage: linux-matrix.sh <share url>
set -uo pipefail
share="$1"
# prlctl exec runs with HOME=/: Firefox (a snap) then puts its profile under /snap, which is
# read-only to it, cannot lock it and only shows "Firefox is already running, but is not
# responding" (AppArmor denies the lock file). Use the account's real home.
export HOME="$(getent passwd "$(id -u)" | cut -d: -f6)"
# Snap apps (Chromium, Firefox) live in /snap/bin, which a non-login shell may not have.
export PATH="$PATH:/snap/bin"
# The session bus lives where a desktop session keeps it, $XDG_RUNTIME_DIR/bus. Snap apps
# (Ubuntu's Firefox) have a private /tmp, so a dbus-run-session bus under /tmp is out of their
# reach: Firefox then never appears on the accessibility bus and every keystroke is refused.
export XDG_RUNTIME_DIR="/run/user/$(id -u)"
mkdir -p -m 700 "$XDG_RUNTIME_DIR"
export DBUS_SESSION_BUS_ADDRESS="unix:path=$XDG_RUNTIME_DIR/bus"
bus=""
if ! busctl --user list >/dev/null 2>&1; then
  rm -f "$XDG_RUNTIME_DIR/bus"
  dbus-daemon --session --address="$DBUS_SESSION_BUS_ADDRESS" --nofork --nopidfile >/tmp/dbus.log 2>&1 &
  bus=$!
  for _ in $(seq 1 50); do busctl --user list >/dev/null 2>&1 && break; sleep 0.1; done
fi
d=/opt/skydive-test
mkdir -p "$d"; cd "$d"
fetch() { curl -sf "$share/$1" -o "$2"; }
if [[ ! -x "$d/node/bin/node" ]]; then
  fetch node-linux.tar.xz node.tar.xz && mkdir -p node && tar -xJf node.tar.xz -C node --strip-components=1 && rm node.tar.xz
fi
for f in skydive.node app-matrix.mjs matrix-targets.txt; do fetch "$f" "$f"; done
read -r -a targets < matrix-targets.txt

export DISPLAY=:99 GTK_A11Y=atspi NO_AT_BRIDGE=0 MOZ_ENABLE_WAYLAND=0
pkill -f "Xvfb :99" 2>/dev/null; sleep 0.3
Xvfb :99 -screen 0 1600x1000x24 -nolisten tcp >/tmp/xvfb.log 2>&1 &
xvfb=$!
for _ in $(seq 1 50); do xdpyinfo >/dev/null 2>&1 && break; sleep 0.1; done
openbox >/tmp/openbox.log 2>&1 &
wm=$!
# Start the accessibility bus and its registry before any app, as a desktop session has them:
# Firefox that starts while the registry is still coming up fails to register and never retries
# (atk-bridge: "GetRegisteredEvents returned message with unknown signature").
busctl --user set-property org.a11y.Bus /org/a11y/bus org.a11y.Status IsEnabled b true
python3 -c 'import gi; gi.require_version("Atspi", "2.0"); from gi.repository import Atspi; Atspi.get_desktop(0).get_child_count()'
sleep 1

# A fresh Firefox profile per run, inside the snap's own home (a snap cannot use a profile
# elsewhere): no restored session from the last run's kill, no first-run or "updated" pages.
export SKYDIVE_FIREFOX_PROFILE="$HOME/snap/firefox/common/skydive-matrix"
# The same for Chromium (also a snap on Ubuntu): a fresh profile inside its own home.
export SKYDIVE_CHROMIUM_PROFILE="$HOME/snap/chromium/common/skydive-matrix"
rm -rf "$SKYDIVE_CHROMIUM_PROFILE"; mkdir -p "$SKYDIVE_CHROMIUM_PROFILE"
rm -rf "$SKYDIVE_FIREFOX_PROFILE"; mkdir -p "$SKYDIVE_FIREFOX_PROFILE"
cat > "$SKYDIVE_FIREFOX_PROFILE/user.js" <<'PREFS'
user_pref("browser.aboutwelcome.enabled", false);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("startup.homepage_welcome_url", "");
user_pref("startup.homepage_override_url", "");
user_pref("browser.sessionstore.resume_from_crash", false);
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("app.update.auto", false);
PREFS
./node/bin/node app-matrix.mjs "$d/skydive.node" "${targets[@]}"
rc=$?
pkill -f firefox 2>/dev/null; pkill -f chromium 2>/dev/null; pkill -f gnome-text-editor 2>/dev/null; pkill -f gedit 2>/dev/null
kill $wm $xvfb 2>/dev/null
[[ -n "$bus" ]] && kill "$bus" 2>/dev/null
exit $rc
