#!/usr/bin/env bash
# Supervise the shared jcode daemon with a launchd KeepAlive agent.
#
#   jcode-daemon-launchd.sh install     write the agent and (re)load it
#   jcode-daemon-launchd.sh uninstall   unload the agent and remove its plist
#   jcode-daemon-launchd.sh status      show the agent, the daemon and any owner stop
#
# The agent runs `jcode serve` with JCODE_SERVE_SUPERVISED=1 on the shared
# socket. launchd restarts it whenever it exits, and the supervised start
# decides what each start does: serve when the socket is free, wait while another daemon (Desktop, a CLI
# client) owns the socket, and wait after an owner stop (`jcode server stop`)
# until a client starts a daemon again. So KeepAlive never undoes a stop and
# never fights a daemon someone else started.
#
# Environment (all optional):
#   JCODE_DAEMON_BIN      binary launchd runs (default: the shared-server channel)
#   JCODE_DAEMON_LABEL    launchd label (default: com.xenking.jcode-daemon)
#   JCODE_DAEMON_LAUNCHCTL launchctl to call (default: launchctl)
set -euo pipefail
umask 077

label="${JCODE_DAEMON_LABEL:-com.xenking.jcode-daemon}"
launchctl_bin="${JCODE_DAEMON_LAUNCHCTL:-launchctl}"
domain="gui/$(id -u)"
agents_dir="$HOME/Library/LaunchAgents"
plist="$agents_dir/$label.plist"
service="$domain/$label"
log="$HOME/.jcode/logs/daemon-launchd.log"
shared_server="$HOME/.jcode/builds/shared-server/jcode"

resolve_binary() {
  if [ -n "${JCODE_DAEMON_BIN:-}" ]; then printf '%s\n' "$JCODE_DAEMON_BIN"; return; fi
  # The channel link is repointed by `jcode rollout`, so a restart picks up the
  # rolled-out build without reinstalling the agent.
  if [ -x "$shared_server" ]; then printf '%s\n' "$shared_server"; return; fi
  if [ -x "$HOME/.local/bin/jcode" ]; then printf '%s\n' "$HOME/.local/bin/jcode"; return; fi
  echo "jcode-daemon-launchd: no jcode binary found; set JCODE_DAEMON_BIN" >&2
  exit 1
}

loaded() { "$launchctl_bin" print "$service" >/dev/null 2>&1; }

render_plist() {
  python3 - "$1" "$label" "$2" "$HOME" "$log" "${JCODE_HOME:-}" "$(printenv SSH_AUTH_SOCK || true)" <<'PY'
from pathlib import Path
import plistlib
import sys

path, label, binary, home, log, jcode_home, ssh_socket = sys.argv[1:]
env = {
    "HOME": home,
    "JCODE_SERVE_SUPERVISED": "1",
    "PATH": ":".join([
        f"{home}/.local/bin",
        f"{home}/.cargo/bin",
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/usr/bin",
        "/bin",
        "/usr/sbin",
        "/sbin",
    ]),
}
if jcode_home:
    env["JCODE_HOME"] = jcode_home
if ssh_socket:
    env["SSH_AUTH_SOCK"] = ssh_socket
Path(path).write_bytes(plistlib.dumps({
    "Label": label,
    "ProgramArguments": [binary, "serve"],
    "EnvironmentVariables": env,
    "WorkingDirectory": home,
    # Always restart. The process itself holds back after an owner stop.
    "KeepAlive": True,
    "RunAtLoad": True,
    # A restart storm cannot starve the host, and a replaced daemon gets this
    # long to release the socket before the next attempt.
    "ThrottleInterval": 10,
    # Background tool processes outlive the daemon, as they do when it is
    # started by a client.
    "AbandonProcessGroup": True,
    # The SIGTERM handler records running turns and drains session saves.
    "ExitTimeOut": 30,
    "StandardOutPath": log,
    "StandardErrorPath": log,
}))
PY
}

case "${1:-}" in
  install)
    binary=$(resolve_binary)
    mkdir -p "$agents_dir" "$(dirname "$log")"
    render_plist "$plist.new" "$binary"
    if command -v plutil >/dev/null 2>&1; then plutil -lint "$plist.new" >/dev/null; fi
    if loaded && [ -f "$plist" ] && cmp -s "$plist" "$plist.new"; then
      rm -f "$plist.new"
      echo "$label is already installed and loaded; nothing to change."
      exit 0
    fi
    # Reloading stops the daemon this agent runs. That is an external SIGTERM,
    # so its turns are recorded and the restarted daemon resumes them.
    if loaded; then "$launchctl_bin" bootout "$service"; fi
    mv -f "$plist.new" "$plist"
    "$launchctl_bin" enable "$service"
    "$launchctl_bin" bootstrap "$domain" "$plist"
    "$launchctl_bin" print "$service"
    ;;
  uninstall)
    if loaded; then "$launchctl_bin" bootout "$service"; fi
    rm -f "$plist" "$plist.new"
    echo "$label removed."
    ;;
  status)
    if loaded; then
      "$launchctl_bin" print "$service" | grep -E '^\s*(state|pid|program|last exit code|runs) ' || true
      echo "agent: loaded ($plist)"
    elif [ -f "$plist" ]; then
      echo "agent: installed but not loaded ($plist)"
    else
      echo "agent: not installed"
    fi
    stop_record="$HOME/.jcode/owner-stop.json"
    if [ -n "${JCODE_HOME:-}" ]; then stop_record="$JCODE_HOME/owner-stop.json"; fi
    if [ -f "$stop_record" ]; then
      echo "owner stop: recorded, the agent waits until a client starts the daemon"
    else
      echo "owner stop: none"
    fi
    ;;
  *)
    echo 'Usage: jcode-daemon-launchd.sh install|uninstall|status' >&2
    exit 2
    ;;
esac
