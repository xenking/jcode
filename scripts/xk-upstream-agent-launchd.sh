#!/usr/bin/env bash
set -euo pipefail
umask 077

label=com.xenking.upstream-bump
domain="gui/$(id -u)"
plist="$HOME/Library/LaunchAgents/$label.plist"
launcher="$HOME/.jcode/bin/xk-upstream-bump"
service="$domain/$label"

case "${1:-}" in
  install)
    src=$(cd "$(dirname "$0")" && pwd)/xk-upstream-agent.sh
    mkdir -p "$(dirname "$launcher")" "$(dirname "$plist")" "$HOME/.jcode/logs"
    install -m 700 "$src" "$launcher.new"
    mv -f "$launcher.new" "$launcher"
    ssh_socket="${XK_BUMP_SSH_AUTH_SOCK:-$HOME/.config/herdr/herdr.sock.agent}"
    if [ ! -S "$ssh_socket" ]; then ssh_socket=$(launchctl getenv SSH_AUTH_SOCK || true); fi
    python3 - "$plist.new" "$label" "$launcher" "$HOME" "$ssh_socket" <<'PY'
from pathlib import Path
import plistlib
import sys
path, label, launcher, home, ssh_socket = sys.argv[1:]
env = {
    "HOME": home,
    "XK_BUMP_MODEL": "openai:gpt-6.2-sol",
    "XK_BUMP_EFFORT": "medium",
    "PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
}
if ssh_socket:
    env["SSH_AUTH_SOCK"] = ssh_socket
log = f"{home}/.jcode/logs/upstream-bump-launchd.log"
Path(path).write_bytes(plistlib.dumps({
    "Label": label,
    "ProgramArguments": ["/bin/bash", launcher, "--scheduled"],
    "EnvironmentVariables": env,
    "WorkingDirectory": home,
    "StartCalendarInterval": {"Hour": 5, "Minute": 10},
    "RunAtLoad": False,
    "ProcessType": "Background",
    "StandardOutPath": log,
    "StandardErrorPath": log,
    "ExitTimeOut": 30,
}))
PY
    plutil -lint "$plist.new"
    if launchctl print "$service" >/dev/null 2>&1; then launchctl bootout "$service"; fi
    mv -f "$plist.new" "$plist"
    launchctl enable "$service"
    launchctl bootstrap "$domain" "$plist"
    launchctl print "$service"
    ;;
  uninstall)
    if launchctl print "$service" >/dev/null 2>&1; then launchctl bootout "$service"; fi
    rm -f "$plist" "$launcher"
    ;;
  *) echo 'Usage: xk-upstream-agent-launchd.sh install|uninstall' >&2; exit 2 ;;
esac
