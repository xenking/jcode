#!/usr/bin/env bash
# Run the real sync entry point against local-only Git remotes.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
jcode=$(dirname "$here")
desktop=${1:-$(dirname "$jcode")/jcode-desktop}
tmp=$(mktemp -d "${JCODE_SCRATCH_DIR:-${TMPDIR:-/tmp}}/fork-removals.XXXXXXXX")
trap 'rm -rf "$tmp"' EXIT
export GIT_ALLOW_PROTOCOL=file

forks="$tmp/forks"
origins="$tmp/github.com/xenking"
mkdir -p "$forks" "$origins"
removed=.github/workflows/discord-release.yml

make_fork() {
  local name=$1 source=$2 branch=$3 evidence=$4
  local checkout="$forks/$name" origin="$origins/$name.git" upstream="$tmp/upstream-$name.git"
  local base
  base=$(git -C "$source" rev-parse "origin/$branch")
  git clone -q --shared --bare "$source" "$origin"
  git --git-dir="$origin" update-ref "refs/heads/$branch" "$base"
  git --git-dir="$origin" symbolic-ref HEAD "refs/heads/$branch"
  git clone -q --shared "$origin" "$checkout"
  git -C "$checkout" config user.name 'Fork removal fixture'
  git -C "$checkout" config user.email 'fixture@example.invalid'
  git -C "$checkout" config commit.gpgsign false
  git -C "$checkout" config core.hooksPath /dev/null
  git -C "$checkout" switch -q -c incoming
  git -C "$checkout" show "$evidence^:$removed" > "$checkout/$removed"
  git -C "$checkout" add -- "$removed"
  git -C "$checkout" commit -qm 'Fixture upstream reintroduces a retired workflow'
  git clone -q --shared --bare "$checkout" "$upstream"
  git --git-dir="$upstream" update-ref "refs/heads/$branch" "$(git -C "$checkout" rev-parse HEAD)"
  git -C "$checkout" remote add upstream "$upstream"

  git -C "$checkout" switch -q "$branch"
  # The production sync script takes its guard from the published CLI fork.
  if [ "$name" = jcode ]; then
    cp "$here/check_fork_removals.py" "$checkout/scripts/check_fork_removals.py"
    cp "$here/check_fork_ledger.py" "$checkout/scripts/check_fork_ledger.py"
    cp "$here/xk-fork-checks.py" "$checkout/scripts/xk-fork-checks.py"
    cp "$jcode/.github/workflows/ci.yml" "$checkout/.github/workflows/ci.yml"
    cat > "$checkout/docs/FORK_LEDGER.md" <<'LEDGER'
| ID | Change | Kind | Paths | Guard | Commits |
| --- | --- | --- | --- | --- | --- |
| fixture | Check before push | own | scripts | `justrust test -p jcode --lib wait_for_reloading_server_returns_true_for_confirmed_generation` | `c7614da09` |

| Repository | Change | Commits | Main locations | Check | Status |
| --- | --- | --- | --- | --- | --- |
| jcode | CLI fixture | `c7614da09` | scripts | test | origin |
| jcode-desktop | Desktop fixture | `c256d495` | scripts | test | origin |
LEDGER
    git -C "$checkout" add scripts/check_fork_removals.py scripts/check_fork_ledger.py scripts/xk-fork-checks.py docs/FORK_LEDGER.md .github/workflows/ci.yml
  fi
  git -C "$checkout" commit -qm 'Fixture fork advances independently' --allow-empty
  git -C "$checkout" push -q origin "HEAD:$branch"
}

expect_rejected() {
  local repo=$1 name=$2 branch=$3 before after output code
  local syncdir="$tmp/sync-$repo"
  before=$(git --git-dir="$origins/$name.git" rev-parse "refs/heads/$branch")
  code=0
  output=$(XK_FORKS_DIR="$forks" XK_SYNC_DIR="$syncdir" "$here/xk-upstream-sync.sh" \
    --repo "$repo" --skip-checks --no-push 2>&1) || code=$?
  printf '%s\n' "$output"
  [ "$code" -eq 4 ]
  [[ "$output" == *"retired path returned: $removed"* ]]
  [ "$(git -C "$syncdir/$name" rev-list --parents -n 1 HEAD | awk '{ print NF }')" -eq 3 ]
  git -C "$syncdir/$name" cat-file -e "HEAD:$removed"
  after=$(git --git-dir="$origins/$name.git" rev-parse "refs/heads/$branch")
  [ "$before" = "$after" ]

  git -C "$syncdir/$name" rm -q -- "$removed"
  git -C "$syncdir/$name" commit -qm 'Fixture resolves the returned workflow'
  XK_FORKS_DIR="$forks" XK_SYNC_DIR="$syncdir" "$here/xk-upstream-sync.sh" \
    --repo "$repo" --continue --skip-checks --no-push
}

expect_late_origin_rejected() {
  local output code=0
  mkdir -p "$tmp/bin"
  cat > "$tmp/bin/justrust" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\t%s\n' "$(pwd -P)" "${CARGO_TARGET_DIR:-}" >> "$TARGET_LOG"
if [ ! -e "$RACE_TIP" ]; then
  git -C "$RACE_CHECKOUT" show "c7614da09^:$RACE_PATH" > "$RACE_CHECKOUT/$RACE_PATH"
  git -C "$RACE_CHECKOUT" add -- "$RACE_PATH"
  git -C "$RACE_CHECKOUT" commit -qm 'Fixture concurrent origin advance returns a workflow'
  git -C "$RACE_CHECKOUT" push -q origin HEAD:master
  git -C "$RACE_CHECKOUT" rev-parse HEAD > "$RACE_TIP"
fi
printf '%s\n' 'test result: ok. 1 passed; 0 failed'
EOF
  chmod +x "$tmp/bin/justrust"
  output=$(env -u CARGO_TARGET_DIR PATH="$tmp/bin:$PATH" RACE_CHECKOUT="$forks/jcode" RACE_PATH="$removed" RACE_TIP="$tmp/race-tip" \
    JCODE_HOME="$tmp/jcode-home" TARGET_LOG="$tmp/targets" \
    XK_FORKS_DIR="$forks" XK_SYNC_DIR="$tmp/sync-jcode" "$here/xk-upstream-sync.sh" \
    --repo jcode --continue 2>&1) || code=$?
  printf '%s\n' "$output"
  [ "$code" -eq 4 ]
  [[ "$output" == *"retired path returned: $removed"* ]]
  [ "$(git -C "$tmp/sync-jcode/jcode" rev-parse HEAD^2)" = "$(< "$tmp/race-tip")" ]
  [ "$(git --git-dir="$origins/jcode.git" rev-parse refs/heads/master)" = "$(< "$tmp/race-tip")" ]
  # Checks build into a target named by the real checkout path, never a shared one.
  python3 - "$tmp/targets" "$tmp/jcode-home" "$tmp/sync-jcode/jcode" <<'PY'
import hashlib, os, sys
from pathlib import Path
log, home, checkout = sys.argv[1:]
checkout = Path(checkout).resolve(strict=True)
expected = Path(home) / "shared-build/checkouts" / hashlib.sha256(os.fsencode(checkout)).hexdigest() / "target"
rows = [line.split("\t") for line in Path(log).read_text().splitlines()]
assert rows and all(row == [str(checkout), str(expected)] for row in rows), rows
PY
}

make_fork jcode "$jcode" master c7614da09
make_fork jcode-desktop "$desktop" main c256d495
expect_rejected jcode jcode master
expect_rejected desktop jcode-desktop main
ledger="$tmp/sync-jcode/jcode/docs/FORK_LEDGER.md"
python3 - "$ledger" <<'PY'
from pathlib import Path
import sys
path = Path(sys.argv[1])
path.write_text(path.read_text().replace('CLI fixture | `c7614da09`', 'CLI fixture | `8252d68f5`'))
PY
git -C "$tmp/sync-jcode/jcode" add docs/FORK_LEDGER.md
git -C "$tmp/sync-jcode/jcode" commit -qm 'Fixture ledger cites an orphaned commit'
code=0
output=$(XK_FORKS_DIR="$forks" XK_SYNC_DIR="$tmp/sync-jcode" "$here/xk-upstream-sync.sh" \
  --repo jcode --continue --skip-checks --no-push 2>&1) || code=$?
printf '%s\n' "$output"
[ "$code" -eq 4 ]
[[ "$output" == *'8252d68f5 (CLI fixture) is not an ancestor of origin/master'* ]]
git -C "$tmp/sync-jcode/jcode" revert --no-edit HEAD >/dev/null
expect_late_origin_rejected
printf '%s\n' 'Fork removals fixtures: clean upstream and late origin merges rejected, corrected commits passed.'
