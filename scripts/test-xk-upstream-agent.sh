#!/usr/bin/env bash
set -euo pipefail
umask 077

launcher=$(cd "$(dirname "$0")" && pwd)/xk-upstream-agent.sh
fixture=$(mktemp -d "${TMPDIR:-/tmp}/xk-bump-test.XXXXXX")
trap 'rm -rf -- "$fixture"' EXIT
export GIT_CONFIG_GLOBAL="$fixture/gitconfig" GIT_CONFIG_NOSYSTEM=1
export XK_FORKS_DIR="$fixture/forks" XK_BUMP_STATE_DIR="$fixture/state"
export XK_BUMP_LOG_DIR="$fixture/logs" XK_BUMP_WORKTREES="$fixture/wt"
export XK_BUMP_TIMEOUT=20
export HOME="$fixture/home" BUMP_TRACE="$fixture/calls"
mkdir -p "$HOME/.local/bin" "$XK_FORKS_DIR" "$fixture/remotes"
: > "$BUMP_TRACE"
cat > "$HOME/.local/bin/jcode" <<'EOF'
#!/bin/bash
printf 'jcode:%s:%s\n' "$*" "${JCODE_OPENAI_REASONING_EFFORT:-}" >> "$BUMP_TRACE"
if [ "${BUMP_HANG:-}" = 1 ]; then exec sleep 60; fi
exit 95
EOF
cat > "$HOME/.local/bin/osascript" <<'EOF'
#!/bin/bash
printf 'notification:%s\n' "$2" >> "$BUMP_TRACE"
EOF
chmod 700 "$HOME/.local/bin/jcode" "$HOME/.local/bin/osascript"

for spec in 'jcode master 1jehuang' 'jcode-desktop main 1jehuang' 'openrig main mvschwarz' 'openbot main nightly-labs'; do
  read -r repo branch owner <<< "$spec"
  local="$XK_FORKS_DIR/$repo"
  origin="$fixture/remotes/$repo-origin.git"
  upstream="$fixture/remotes/$repo-upstream.git"
  git init -q -b "$branch" "$local"
  git -C "$local" -c user.name=Fixture -c user.email=fixture@example.invalid commit --allow-empty -qm seed
  git clone -q --bare "$local" "$origin"
  git clone -q --bare "$local" "$upstream"
  for remote in "$origin" "$upstream"; do git -C "$remote" config uploadpack.allowFilter true; done
  git config --global "url.file://$origin.insteadOf" "https://github.com/xenking/$repo.git"
  git config --global "url.file://$upstream.insteadOf" "https://github.com/$owner/$repo.git"
  git -C "$local" remote add origin "https://github.com/xenking/$repo.git"
  git -C "$local" remote add upstream "https://github.com/$owner/$repo.git"
done

/bin/bash "$launcher" --dry-run --no-rollout --no-ship > "$fixture/dry-run"
[ ! -e "$XK_BUMP_STATE_DIR" ] && [ ! -e "$XK_BUMP_LOG_DIR" ] && [ ! -s "$BUMP_TRACE" ]
for repo in jcode jcode-desktop openrig openbot; do
  grep -Eq "^$repo +upstream \+0" "$fixture/dry-run"
  [ -z "$(git -C "$XK_FORKS_DIR/$repo" for-each-ref refs/remotes)" ]
done
grep -q 'carried upstream PR #N' "$fixture/dry-run"

/bin/bash "$launcher" --scheduled --no-rollout --no-ship
report="$XK_BUMP_STATE_DIR/last-report.md"
grep -q '^\*\*PASS\*\*.*модель не запускалась' "$report"
grep -q '^notification:PASS. Форки не менялись$' "$BUMP_TRACE"
! grep -q '^jcode:' "$BUMP_TRACE"
grep -q 'openai:gpt-6.2-sol.*medium' "$report"
[ "$(grep -c '^## ' "$report")" = 4 ]

# Force one repository's fetch to fail. Others still report their own state.
git -C "$XK_FORKS_DIR/jcode" config remote.origin.url https://invalid.example/jcode.git
if /bin/bash "$launcher" --scheduled --no-rollout --no-ship; then
  echo 'invalid origin should fail only its fork' >&2; exit 1
fi
grep -q '^\*\*ISSUES\*\*.*модель не запускалась' "$report"
grep -q 'сбой preflight' "$report"
[ "$(grep -c 'актуален' "$report")" = 2 ]
! grep -q '^jcode:' "$BUMP_TRACE"

# A killed holder leaves the lock inode behind but not the lock.
python3 - "$XK_BUMP_STATE_DIR/run.lock" <<'PY' &
import fcntl, sys, time
from pathlib import Path
with open(sys.argv[1], "a") as lock:
    fcntl.flock(lock, fcntl.LOCK_EX)
    Path(sys.argv[1] + ".held").touch()
    time.sleep(30)
PY
holder=$!
trap 'kill "$holder" 2>/dev/null || true; wait "$holder" 2>/dev/null || true; rm -rf -- "$fixture"' EXIT
for ((i=0; i<50; i++)); do [ ! -f "$XK_BUMP_STATE_DIR/run.lock.held" ] || break; sleep .1; done
[ -f "$XK_BUMP_STATE_DIR/run.lock.held" ]
if /bin/bash "$launcher" --scheduled --no-rollout --no-ship > "$fixture/locked" 2>&1; then
  echo 'second run acquired active lock' >&2; exit 1
fi
grep -q 'запуск уже выполняется' "$fixture/locked"
kill -KILL "$holder"
wait "$holder" 2>/dev/null || true
trap 'rm -rf -- "$fixture"' EXIT
git -C "$XK_FORKS_DIR/jcode" config remote.origin.url https://github.com/xenking/jcode.git
/bin/bash "$launcher" --scheduled --no-rollout --no-ship
grep -q '^\*\*PASS\*\*.*модель не запускалась' "$report"
git -C "$XK_FORKS_DIR/jcode" -c user.name=Fixture -c user.email=fixture@example.invalid commit --allow-empty -qm behind
git -C "$XK_FORKS_DIR/jcode" push -q upstream HEAD:master
set +e
BUMP_HANG=1 XK_BUMP_TIMEOUT=4 /bin/bash "$launcher" --scheduled --no-rollout --no-ship
rc=$?
set -e
[ "$rc" = 124 ]
grep -q 'jcode:run.*-p openai -m gpt-6.2-sol' "$BUMP_TRACE"
grep -q 'исчерпан лимит времени' "$report"
[ "$(git -C "$XK_FORKS_DIR/jcode" rev-list --count HEAD)" = 2 ]
printf 'PASS: live Git probes, read-only preview, no-session report, fork isolation, lock recovery and wall-clock timeout\n'
