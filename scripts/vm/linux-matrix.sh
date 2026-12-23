#!/usr/bin/env bash
# Runs inside the Linux VM (as root, via linuxsh.sh): the real-app matrix
# (scripts/app-matrix.mjs) on a private Xvfb display with openbox, with a session bus so the
# apps publish AT-SPI (the probe refuses to type where it cannot see the focus).
# It runs as root and starts real apps, so it runs only on a machine named as a throwaway one:
# SKYDIVE_THROWAWAY_VM must be this machine's host name. The display, the session bus and the
# browser profiles are its own, and it ends only processes it started.
# Usage: linux-matrix.sh <share url>
set -uo pipefail
name="$(hostname)"
if [[ "${SKYDIVE_THROWAWAY_VM:-}" != "$name" ]]; then
  echo "refused: set SKYDIVE_THROWAWAY_VM=$name if this is a throwaway test machine" >&2
  exit 2
fi
share="$1"
tmp="$(mktemp -d)"
bus="" xvfb="" wm="" a11y_was=""
a11y() { busctl --user "$1" org.a11y.Bus /org/a11y/bus org.a11y.Status IsEnabled "${@:2}"; }
cleanup() {
  # The accessibility switch is stored in the account's settings, whichever bus it is set on.
  # It is written a moment after the call returns, through the bus that ends next.
  [[ "$a11y_was" == "b false" ]] && a11y set-property b false && sleep 1
  for p in $wm $xvfb $bus; do kill "$p" 2>/dev/null; done
  rm -rf "$tmp"
}
trap cleanup EXIT
# prlctl exec runs with HOME=/: Firefox (a snap) then puts its profile under /snap, which is
# read-only to it, cannot lock it and only shows "Firefox is already running, but is not
# responding" (AppArmor denies the lock file). Use the account's real home.
export HOME="$(getent passwd "$(id -u)" | cut -d: -f6)"
# Snap apps (Chromium, Firefox) live in /snap/bin, which a non-login shell may not have.
export PATH="$PATH:/snap/bin"
# A session bus of our own, on an abstract socket. Snap apps (Ubuntu's Firefox) have a private
# /tmp, so a socket file there (dbus-run-session's) is out of their reach: Firefox then never
# appears on the accessibility bus and every keystroke is refused. An abstract socket is not a
# file, and AppArmor's session bus rule for snaps allows the name /tmp/dbus-*.
export XDG_RUNTIME_DIR="/run/user/$(id -u)"
mkdir -p -m 700 "$XDG_RUNTIME_DIR"
export DBUS_SESSION_BUS_ADDRESS="unix:abstract=/tmp/dbus-skydive-$$-$RANDOM"
dbus-daemon --session --address="$DBUS_SESSION_BUS_ADDRESS" --nofork --nopidfile >"$tmp/dbus.log" 2>&1 &
bus=$!
for _ in $(seq 1 50); do busctl --user list >/dev/null 2>&1 && break; sleep 0.1; done
busctl --user list >/dev/null 2>&1 || { echo "the session bus did not start" >&2; cat "$tmp/dbus.log" >&2; exit 1; }
d=/opt/skydive-test
mkdir -p "$d"; cd "$d"
fetch() { curl -sf "$share/$1" -o "$2"; }
if [[ ! -x "$d/node/bin/node" ]]; then
  fetch node-linux.tar.xz node.tar.xz && mkdir -p node && tar -xJf node.tar.xz -C node --strip-components=1 && rm node.tar.xz
fi
for f in skydive.node app-matrix.mjs matrix-targets.txt; do fetch "$f" "$f"; done
read -r -a targets < matrix-targets.txt

export GTK_A11Y=atspi NO_AT_BRIDGE=0 MOZ_ENABLE_WAYLAND=0
# A display of our own: Xvfb picks a free number and writes it to the file.
Xvfb -displayfd 3 -screen 0 1600x1000x24 -nolisten tcp 3>"$tmp/display" >"$tmp/xvfb.log" 2>&1 &
xvfb=$!
for _ in $(seq 1 50); do [[ -s "$tmp/display" ]] && break; sleep 0.1; done
[[ -s "$tmp/display" ]] || { echo "Xvfb did not start" >&2; cat "$tmp/xvfb.log" >&2; exit 1; }
DISPLAY=":$(<"$tmp/display")"
export DISPLAY
openbox >"$tmp/openbox.log" 2>&1 &
wm=$!
# Start the accessibility bus and its registry before any app, as a desktop session has them:
# Firefox that starts while the registry is still coming up fails to register and never retries
# (atk-bridge: "GetRegisteredEvents returned message with unknown signature").
a11y_was="$(a11y get-property)"
a11y set-property b true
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
# It closes the apps it started, by process group.
./node/bin/node app-matrix.mjs "$d/skydive.node" "${targets[@]}"
