#!/usr/bin/env bash
set -euo pipefail

# The fixture launches its own supervisor even when invoked inside a sync run.
unset XK_BUMP_LOCK_FD XK_BUMP_RUN_DIR
umask 077

launcher=${XK_BUMP_TEST_LAUNCHER:-$(cd "$(dirname "$0")" && pwd)/xk-upstream-agent.sh}
fixture=$(mktemp -d "${TMPDIR:-/tmp}/xk-bump-test.XXXXXX")
trap 'rm -rf -- "$fixture"' EXIT
export GIT_CONFIG_GLOBAL="$fixture/gitconfig" GIT_CONFIG_NOSYSTEM=1
export XK_FORKS_DIR="$fixture/forks" XK_BUMP_STATE_DIR="$fixture/state"
export XK_BUMP_LOG_DIR="$fixture/logs" XK_BUMP_WORKTREES="$fixture/wt"
export XK_BUMP_TIMEOUT=20
export HOME="$fixture/home" BUMP_TRACE="$fixture/calls"
export CARGO_TARGET_DIR="$fixture/regular-target" BUMP_REGULAR_TARGET="$fixture/regular-target"
export BUMP_CALLER_TMP="$fixture/caller-temp" BUMP_SESSION_TMP="$fixture/session-temp"
export TMPDIR="$BUMP_CALLER_TMP" TMP="$BUMP_CALLER_TMP" TEMP="$BUMP_CALLER_TMP" JCODE_SCRATCH_DIR="$BUMP_CALLER_TMP"
mkdir -p "$HOME/.local/bin" "$XK_FORKS_DIR" "$fixture/remotes"
mkdir -m 700 "$BUMP_CALLER_TMP"
touch "$BUMP_CALLER_TMP/poison"
: > "$BUMP_TRACE"
cat > "$HOME/.local/bin/jcode" <<'EOF'
#!/bin/bash
if [ "$1" = rollout ]; then
  if [ "${2:-}" = --status ]; then printf '{}\n'; exit 0; fi
  printf 'rollout:%s\ntarget-apply:%s\n' "$*" "$CARGO_TARGET_DIR" >> "$BUMP_TRACE"; exit 95
fi
[[ "$CARGO_TARGET_DIR" = "$BUMP_REGULAR_TARGET" ]] || exit 96
printf 'jcode:%s:%s\n' "$*" "${JCODE_OPENAI_REASONING_EFFORT:-}" >> "$BUMP_TRACE"
[[ "$TMPDIR" != "$BUMP_CALLER_TMP" && "$TMPDIR" = "$TMP" && "$TMPDIR" = "$TEMP" &&
   "$TMPDIR" = "$JCODE_SCRATCH_DIR" && -d "$TMPDIR" && ! -e "$TMPDIR/poison" ]] || exit 96
root=$(/usr/bin/getconf DARWIN_USER_TEMP_DIR 2>/dev/null || printf '/tmp\n')
[[ "$TMPDIR" = "${root%/}"/xk-bump.*/tmp ]] || exit 96
printf '%s\n' "$TMPDIR" >> "$BUMP_SESSION_TMP"
if [ "${BUMP_HANG:-}" = 1 ]; then exec sleep 60; fi
if [ "${BUMP_BOT_SYNC:-}" = 1 ]; then
  grep -q -- '- openbot: sync' <<< "$*" || exit 96
  while (($#)); do if [ "$1" = -C ]; then result=$2; break; fi; shift; done
  repo="$XK_FORKS_DIR/openbot"
  git -C "$repo" show origin/main:scripts/xk-upstream-sync.sh |
    /bin/bash "$result/bin/with-build-slot" --with-build-slot /bin/bash -s -- "$repo" "$result"
  exit $?
fi
exit 95
EOF
cat > "$HOME/.local/bin/osascript" <<'EOF'
#!/bin/bash
printf 'notification:%s\n' "$2" >> "$BUMP_TRACE"
EOF
cat > "$HOME/.local/bin/ps" <<'EOF'
#!/bin/bash
case ${BUMP_BUILD:-} in
  held) printf ' 95.0 /fixture/bin/rustc\n' ;;
  clears)
    if [ ! -e "$BUMP_TRACE.build-sampled" ]; then
      touch "$BUMP_TRACE.build-sampled"
      printf ' 95.0 /fixture/bin/rustc\n'
    fi ;;
esac
EOF
chmod 700 "$HOME/.local/bin/jcode" "$HOME/.local/bin/osascript" "$HOME/.local/bin/ps"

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
grep -q 'Exit 124 means the tool cut the command, not the gate' "$fixture/dry-run"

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

# OpenBot sync does not depend on the deploy script. Later publish a deploy
# sentinel and make sure --no-ship skips it and a pending paired rollout.
bot="$XK_FORKS_DIR/openbot"
mkdir -p "$bot/scripts"
cat > "$bot/scripts/xk-upstream-sync.sh" <<'EOF'
#!/bin/bash
set -euo pipefail
[[ "$TMPDIR" = "$JCODE_SCRATCH_DIR" && ! -e "$TMPDIR/poison" ]]
[[ "$CARGO_TARGET_DIR" = "$BUMP_REGULAR_TARGET" ]]
printf 'openbot-sync\n' >> "$BUMP_TRACE"
git -C "$1" fetch -q upstream main
head=$(git -C "$1" rev-parse FETCH_HEAD)
git -C "$1" push -q origin "$head:main"
jq -n --arg head "$head" '{status:"ok", after:$head, checks:["fixture sync"]}' > "$2/openbot.json"
EOF
git -C "$bot" -c user.name=Fixture -c user.email=fixture@example.invalid add scripts
git -C "$bot" -c user.name=Fixture -c user.email=fixture@example.invalid commit -qm 'publish sync only'
git -C "$bot" push -q origin HEAD:main
git -C "$bot" fetch -q origin main
git -C "$bot" -c user.name=Fixture -c user.email=fixture@example.invalid commit --allow-empty -qm 'upstream moves'
git -C "$bot" push -q upstream HEAD:main
/bin/bash "$launcher" --dry-run --no-ship > "$fixture/bot-preview"
grep -q -- '- openbot: sync' "$fixture/bot-preview"
cat > "$bot/scripts/xk-ship.sh" <<'EOF'
#!/bin/bash
printf 'openbot-ship\n' >> "$BUMP_TRACE"
exit 97
EOF
git -C "$bot" add scripts/xk-ship.sh
git -C "$bot" -c user.name=Fixture -c user.email=fixture@example.invalid commit -qm 'publish deploy sentinel'
git -C "$bot" push -q origin HEAD:main
git -C "$bot" fetch -q origin main
git -C "$bot" -c user.name=Fixture -c user.email=fixture@example.invalid commit --allow-empty -qm 'upstream moves again'
git -C "$bot" push -q upstream HEAD:main
pair="$XK_BUMP_STATE_DIR/pending-pair"
printf '%s %s\n' "$(git -C "$XK_FORKS_DIR/jcode" rev-parse HEAD)" "$(git -C "$XK_FORKS_DIR/jcode-desktop" rev-parse HEAD)" > "$pair"
if BUMP_BUILD=held XK_BUMP_BUILD_WAIT=0 /bin/bash "$launcher" --foreground --no-ship; then
  echo 'busy launcher started the agent instead of returning at its deadline' >&2; exit 1
fi
grep -q 'проверки не запущены: конкурирующая сборка' "$report"
! grep -q '^jcode:' "$BUMP_TRACE"
if BUMP_BUILD=held XK_BUMP_BUILD_WAIT=0 PATH="$HOME/.local/bin:$PATH" /bin/bash "$launcher" --with-build-slot touch "$fixture/gate-started"; then
  echo 'busy wrapper ran the gate' >&2; exit 1
else
  [ "$?" = 75 ]
fi
[ ! -e "$fixture/gate-started" ]
BUMP_BUILD=clears XK_BUMP_BUILD_WAIT=1 PATH="$HOME/.local/bin:$PATH" /bin/bash "$launcher" --with-build-slot touch "$fixture/gate-started"
[ -e "$BUMP_TRACE.build-sampled" ] && [ -e "$fixture/gate-started" ]
BUMP_BOT_SYNC=1 /bin/bash "$launcher" --foreground --no-ship
grep -q '^openbot-sync$' "$BUMP_TRACE"
! grep -Eq '^(rollout|openbot-ship)$' "$BUMP_TRACE"
[ ! -e "$XK_BUMP_STATE_DIR/openbot-ship-attempt" ] && [ -f "$pair" ]
[ "$(git -C "$bot" ls-remote origin refs/heads/main | cut -f1)" = "$(git -C "$bot" rev-parse HEAD)" ]
grep -q 'отключён флагом --no-ship' "$report"
while IFS= read -r tmp; do [ ! -e "$tmp" ]; done < "$BUMP_SESSION_TMP"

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
[ "$(sort -u "$BUMP_SESSION_TMP" | wc -l | tr -d ' ')" = 2 ]
while IFS= read -r tmp; do [ ! -e "$tmp" ]; done < "$BUMP_SESSION_TMP"
[ -f "$BUMP_CALLER_TMP/poison" ]
/bin/bash "$launcher" --help > "$fixture/help"
grep -q 'Sync and fast-forward the forks' "$fixture/help"

# The published smoke is selected from the pinned CLI commit, not the checkout.
cli_repo="$XK_FORKS_DIR/jcode" desktop_repo="$XK_FORKS_DIR/jcode-desktop"
mkdir -p "$cli_repo/scripts"
cat > "$cli_repo/scripts/accept-smoke.py" <<'PY'
import os, subprocess, sys
args = sys.argv[1:]
with open(os.environ['BUMP_TRACE'], 'a') as trace:
    trace.write('smoke:' + ' '.join(args) + '\n')
    trace.write('target-smoke:' + os.environ['CARGO_TARGET_DIR'] + '\n')
assert args == ['--jcode-repo', os.environ['XK_FORKS_DIR'] + '/jcode',
                '--desktop-repo', os.environ['XK_FORKS_DIR'] + '/jcode-desktop',
                '--jcode-sha', os.environ['EXPECT_CLI'], '--desktop-sha', os.environ['EXPECT_DESKTOP']]
if os.environ.get('BUMP_SMOKE_MOVE'):
    subprocess.check_call(['git', '-C', os.environ['XK_FORKS_DIR'] + '/jcode', 'push', '-q',
                           'origin', os.environ['BUMP_SMOKE_MOVE'] + ':master'])
sys.exit(int(os.environ.get('BUMP_SMOKE_FAIL', '0')))
PY
git -C "$cli_repo" add scripts/accept-smoke.py
git -C "$cli_repo" -c user.name=Fixture -c user.email=fixture@example.invalid commit -qm 'publish smoke'
git -C "$cli_repo" push -q origin HEAD:master
export EXPECT_CLI=$(git -C "$cli_repo" rev-parse HEAD)
export EXPECT_DESKTOP=$(git -C "$desktop_repo" rev-parse HEAD)
printf 'raise SystemExit(99)\n' > "$cli_repo/scripts/accept-smoke.py"
printf '%s\n' "$(git -C "$bot" rev-parse origin/main)" > "$XK_BUMP_STATE_DIR/openbot-shipped"
printf '%s %s\n' "$EXPECT_CLI" "$EXPECT_DESKTOP" > "$pair"
: > "$BUMP_TRACE"
if BUMP_BUILD=held XK_BUMP_BUILD_WAIT=0 /bin/bash "$launcher" --foreground; then exit 1; fi
! grep -Eq '^(smoke:|rollout:)' "$BUMP_TRACE"
[ -f "$pair" ]
if BUMP_SMOKE_FAIL=1 /bin/bash "$launcher" --foreground; then exit 1; fi
grep -q '^smoke:' "$BUMP_TRACE"
expected_target="$HOME/.jcode/shared-build/pairs/$EXPECT_CLI/$EXPECT_DESKTOP/target"
grep -Fx "target-smoke:$expected_target" "$BUMP_TRACE"
! grep -q '^rollout:' "$BUMP_TRACE"
[ -f "$pair" ]
: > "$BUMP_TRACE"
if /bin/bash "$launcher" --foreground; then exit 1; fi
[ "$(grep -E '^(smoke:|rollout:)' "$BUMP_TRACE" | cut -d: -f1 | tr '\n' ' ')" = 'smoke rollout ' ]
grep -Fx "target-smoke:$expected_target" "$BUMP_TRACE"
grep -Fx "target-apply:$expected_target" "$BUMP_TRACE"
[ -f "$pair" ]

# Pending pairs advance only if each old commit is an ancestor of the verified heads.
old_cli=$(git -C "$cli_repo" rev-parse HEAD^)
printf '%s %s\n' "$old_cli" "$EXPECT_DESKTOP" > "$pair"
: > "$BUMP_TRACE"
if /bin/bash "$launcher" --foreground; then exit 1; fi
[ "$(cat "$pair")" = "$EXPECT_CLI $EXPECT_DESKTOP" ]

grep -q '^smoke:' "$BUMP_TRACE"
unrelated=$(git -C "$cli_repo" -c user.name=Fixture -c user.email=fixture@example.invalid commit-tree "$(git -C "$cli_repo" rev-parse HEAD^{tree})" -m unrelated)
printf '%s %s\n' "$unrelated" "$EXPECT_DESKTOP" > "$pair"
: > "$BUMP_TRACE"
if /bin/bash "$launcher" --foreground; then exit 1; fi
[ "$(cat "$pair")" = "$unrelated $EXPECT_DESKTOP" ]
! grep -Eq '^(smoke:|rollout:)' "$BUMP_TRACE"

# Origin movement during smoke invalidates the reviewed pair.
next=$(git -C "$cli_repo" -c user.name=Fixture -c user.email=fixture@example.invalid commit-tree "$(git -C "$cli_repo" rev-parse HEAD^{tree})" -p "$EXPECT_CLI" -m next)
printf '%s %s\n' "$EXPECT_CLI" "$EXPECT_DESKTOP" > "$pair"
: > "$BUMP_TRACE"
if BUMP_SMOKE_MOVE="$next" /bin/bash "$launcher" --foreground; then exit 1; fi
grep -q '^smoke:' "$BUMP_TRACE"
! grep -q '^rollout:' "$BUMP_TRACE"
[ "$(cat "$pair")" = "$EXPECT_CLI $EXPECT_DESKTOP" ]
# Retrying the advanced CLI and then an advanced Desktop uses distinct targets.
export EXPECT_CLI=$next
printf '%s %s\n' "$EXPECT_CLI" "$EXPECT_DESKTOP" > "$pair"
: > "$BUMP_TRACE"
if /bin/bash "$launcher" --foreground; then exit 1; fi
cli_target="$HOME/.jcode/shared-build/pairs/$EXPECT_CLI/$EXPECT_DESKTOP/target"
[ "$cli_target" != "$expected_target" ]
grep -Fx "target-smoke:$cli_target" "$BUMP_TRACE"
grep -Fx "target-apply:$cli_target" "$BUMP_TRACE"
[ "$(cat "$pair")" = "$EXPECT_CLI $EXPECT_DESKTOP" ]
git -C "$desktop_repo" -c user.name=Fixture -c user.email=fixture@example.invalid commit --allow-empty -qm next
git -C "$desktop_repo" push -q origin HEAD:main
export EXPECT_DESKTOP=$(git -C "$desktop_repo" rev-parse HEAD)
: > "$BUMP_TRACE"
if /bin/bash "$launcher" --foreground; then exit 1; fi
desktop_target="$HOME/.jcode/shared-build/pairs/$EXPECT_CLI/$EXPECT_DESKTOP/target"
[ "$desktop_target" != "$cli_target" ]
grep -Fx "target-smoke:$desktop_target" "$BUMP_TRACE"
grep -Fx "target-apply:$desktop_target" "$BUMP_TRACE"
[ "$(cat "$pair")" = "$EXPECT_CLI $EXPECT_DESKTOP" ]
printf 'PASS: four-fork preflight, private per-run TMPDIR and cleanup, no-ship pushes without deployment, bounded build admission, lock recovery and wall-clock timeout\n'
