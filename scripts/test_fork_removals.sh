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
clean_media='changelog/discord/restored image.png'
kept_preview='assets/previews/kept.gif'

conflicting_media_path() {
  case "$1" in
    jcode) echo 'assets/readme/modified.gif' ;;
    desktop) echo 'assets/changelog/0.4.0/1-applets.png' ;;
  esac
}

make_fork() {
  local name=$1 source=$2 branch=$3 evidence=$4 readme_rev=$5 readme_header=$6
  local repo=${name#jcode-} base ref="origin/$branch" result status=0 conflicting_media media_commit
  local checkout="$forks/$name" origin="$origins/$name.git" upstream="$tmp/upstream-$name.git"
  conflicting_media=$(conflicting_media_path "$repo")
  [ "$name" != jcode ] || ref=HEAD
  base=$(git -C "$source" rev-parse "$ref")
  git clone -q --shared --bare "$source" "$origin"
  git --git-dir="$origin" update-ref "refs/heads/$branch" "$base"
  git --git-dir="$origin" symbolic-ref HEAD "refs/heads/$branch"
  git clone -q --shared "$origin" "$checkout"
  git -C "$checkout" config user.name 'Fork removal fixture'
  git -C "$checkout" config user.email 'fixture@example.invalid'
  git -C "$checkout" config commit.gpgsign false
  git -C "$checkout" config core.hooksPath /dev/null
  if [ "$repo" = desktop ]; then
    result=$(python3 "$here/check_fork_removals.py" desktop "$checkout" 90892e1a 2>&1) || status=$?
    [ "$status" -eq 1 ]
    [[ "$result" == *'fork-cargo-sources: Cargo.lock still names https://github.com/1jehuang/gpui'* ]]
    status=0
  fi
  git -C "$checkout" switch -q -c incoming
  if [ "$repo" = desktop ]; then
    # Historical Desktop refs can still name upstream Cargo sources. These
    # fixture branches never build; remove that unrelated blocker for the merge tests.
    python3 - "$checkout" <<'PY'
from pathlib import Path
import subprocess
import sys

root = Path(sys.argv[1])
files = subprocess.check_output(["git", "-C", root, "ls-files", "-z"]).decode().split("\0")
for path in (root / name for name in files if Path(name).name in {"Cargo.toml", "Cargo.lock"}):
    old = path.read_bytes()
    new = old.replace(b"github.com/1jehuang/", b"github.com/fixture/")
    if old != new:
        path.write_bytes(new)
PY
    git -C "$checkout" add -u
    git -C "$checkout" commit -qm 'Fixture separates Desktop Cargo sources from upstream' --allow-empty
    base=$(git -C "$checkout" rev-parse HEAD)
    git -C "$checkout" branch -f "$branch" "$base"
  fi
  git -C "$checkout" show "$readme_rev:README.md" > "$checkout/README.md"
  git -C "$checkout" add -- README.md
  git -C "$checkout" commit -qm 'Fixture restores the upstream README'
  result=$(python3 "$here/check_fork_removals.py" "$repo" "$checkout" HEAD 2>&1) || status=$?
  printf '%s\n' "$result"
  [ "$status" -eq 1 ]
  [[ "$result" == *"fork-readme: README.md must start with $readme_header"* ]]
  [[ "$result" != *'retired path returned:'* ]]

  git -C "$checkout" switch -q --detach "$base"
  mkdir -p "$checkout/${clean_media%/*}" "$checkout/${conflicting_media%/*}" "$checkout/${kept_preview%/*}"
  printf '%s\n' 'new changelog image' > "$checkout/$clean_media"
  printf '%s\n' 'new upstream image' > "$checkout/$conflicting_media"
  printf '%s\n' 'kept preview' > "$checkout/$kept_preview"
  git -C "$checkout" add -- "$clean_media" "$conflicting_media" "$kept_preview"
  git -C "$checkout" commit -qm 'Fixture adds images'
  status=0
  result=$(python3 "$here/check_fork_removals.py" "$repo" "$checkout" HEAD 2>&1) || status=$?
  printf '%s\n' "$result"
  [ "$status" -eq 1 ]
  [[ "$result" != *'fork-readme:'* ]]
  [[ "$result" == *"retired path returned: $clean_media"* ]]
  [[ "$result" == *"retired path returned: $conflicting_media"* ]]
  [[ "$result" != *"retired path returned: $kept_preview"* ]]
  media_commit=$(git -C "$checkout" rev-parse HEAD)
  git -C "$checkout" switch -q incoming
  git -C "$checkout" cherry-pick "$media_commit" >/dev/null
  git -C "$checkout" show "$evidence^:$removed" > "$checkout/$removed"
  git -C "$checkout" add -- "$removed"
  git -C "$checkout" commit -qm 'Fixture upstream reintroduces a retired workflow'
  git clone -q --shared --bare "$checkout" "$upstream"
  git --git-dir="$upstream" update-ref "refs/heads/$branch" "$(git -C "$checkout" rev-parse HEAD)"
  git -C "$checkout" remote add upstream "$upstream"

  git -C "$checkout" switch -q "$branch"
  if [ "$name" = jcode ]; then
    cp "$here/check_fork_removals.py" "$checkout/scripts/check_fork_removals.py"
    cp "$here/keep_fork_cargo_sources.py" "$checkout/scripts/keep_fork_cargo_sources.py"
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
    git -C "$checkout" add scripts/check_fork_removals.py scripts/keep_fork_cargo_sources.py scripts/check_fork_ledger.py scripts/xk-fork-checks.py docs/FORK_LEDGER.md .github/workflows/ci.yml
  fi
  git -C "$checkout" commit -qm 'Fixture fork advances independently' --allow-empty
  git -C "$checkout" push -q origin "HEAD:$branch"
}

expect_rejected() {
  local repo=$1 name=$2 branch=$3 before after output code conflicting_media
  local syncdir="$tmp/sync-$repo"
  conflicting_media=$(conflicting_media_path "$repo")
  before=$(git --git-dir="$origins/$name.git" rev-parse "refs/heads/$branch")
  code=0
  output=$(XK_FORKS_DIR="$forks" XK_SYNC_DIR="$syncdir" "$here/xk-upstream-sync.sh" \
    --repo "$repo" --skip-checks --no-push 2>&1) || code=$?
  printf '%s\n' "$output"
  [ "$code" -eq 4 ]
  [[ "$output" == *"retired path returned: $removed"* ]]
  [ "$(git -C "$syncdir/$name" rev-list --parents -n 1 HEAD | awk '{ print NF }')" -eq 3 ]
  git -C "$syncdir/$name" cat-file -e "HEAD:$removed"
  [[ "$output" != *'CONFLICT ('* ]]
  [[ "$output" == *'kept fork README.md'* ]]
  [[ "$output" == *"kept fork deletion of $conflicting_media"* ]]
  [[ "$output" == *"kept fork deletion of $clean_media"* ]]
  git -C "$syncdir/$name" diff --exit-code HEAD^1 HEAD -- README.md
  [ -z "$(git -C "$syncdir/$name" ls-tree -r HEAD -- "$clean_media" "$conflicting_media")" ]
  git -C "$syncdir/$name" cat-file -e "HEAD:$kept_preview"
  after=$(git --git-dir="$origins/$name.git" rev-parse "refs/heads/$branch")
  [ "$before" = "$after" ]

  git -C "$syncdir/$name" rm -q -- "$removed"
  git -C "$syncdir/$name" commit -qm 'Fixture resolves the returned workflow'
  XK_FORKS_DIR="$forks" XK_SYNC_DIR="$syncdir" "$here/xk-upstream-sync.sh" \
    --repo "$repo" --continue --skip-checks --no-push
}

expect_conflicting_readme_preserved() {
  local repo=$1 name=$2 branch=$3 readme_header=$4 output conflicting_media
  local source="$forks/$name" syncdir="$tmp/sync-$repo"
  conflicting_media=$(conflicting_media_path "$repo")
  printf '%s\n' "$readme_header" '' 'New fork text' > "$syncdir/$name/README.md"
  git -C "$syncdir/$name" add -- README.md
  git -C "$syncdir/$name" commit -qm 'Fixture fork updates README'
  git -C "$source" switch -q incoming
  printf '%s\n' '# upstream changed the README again' > "$source/README.md"
  printf '%s\n' 'modified upstream image' > "$source/$conflicting_media"
  git -C "$source" add -- README.md "$conflicting_media"
  git -C "$source" commit -qm 'Fixture upstream updates README and media'
  git -C "$source" push -q "$tmp/upstream-$name.git" "HEAD:$branch"
  git -C "$source" switch -q "$branch"

  output=$(XK_FORKS_DIR="$forks" XK_SYNC_DIR="$syncdir" "$here/xk-upstream-sync.sh" \
    --repo "$repo" --continue --skip-checks --no-push 2>&1)
  printf '%s\n' "$output"
  [[ "$output" == *'CONFLICT (content): Merge conflict in README.md'* ]]
  [[ "$output" == *"CONFLICT (modify/delete): $conflicting_media"* ]]
  [[ "$output" == *'kept fork README.md'* ]]
  [[ "$output" == *"kept fork deletion of $conflicting_media"* ]]
  git -C "$syncdir/$name" diff --exit-code HEAD^1 HEAD -- README.md
  [ -z "$(git -C "$syncdir/$name" ls-tree -r HEAD -- "$conflicting_media")" ]
}

expect_late_origin_rejected() {
  local output code=0
  # The fixture below drives the race through mock justrust. The global cargo
  # and repository lints do not affect this test's merge or removal guard.
  printf '#!/bin/sh\nexit 0\n' > "$tmp/sync-jcode/jcode/scripts/check_guardrails.sh"
  git -C "$tmp/sync-jcode/jcode" add scripts/check_guardrails.sh
  git -C "$tmp/sync-jcode/jcode" commit -qm 'Fixture isolates sync race from workspace lints'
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

expect_cargo_pin_bump_rejected() {
  local source="$forks/jcode" syncdir="$tmp/sync-jcode" output code=0
  local pin=0123456789abcdef0123456789abcdef01234567
  local manifest=crates/jcode-app-core/Cargo.toml
  git -C "$source" switch -q incoming
  python3 - "$source/$manifest" "$pin" <<'PY'
from pathlib import Path
import re
import sys

path = Path(sys.argv[1])
pattern = r'(?m)^(agentgrep\s*=\s*\{[^\n]*\brev\s*=\s*")[0-9a-f]{40}'
new, count = re.subn(pattern, lambda m: m[1] + sys.argv[2], path.read_text())
assert count == 1
path.write_text(new)
PY
  git -C "$source" commit -qm 'Fixture upstream bumps the agentgrep revision' -- "$manifest"
  git -C "$source" push -q "$tmp/upstream-jcode.git" HEAD:master
  git -C "$source" switch -q master

  output=$(XK_FORKS_DIR="$forks" XK_SYNC_DIR="$syncdir" "$here/xk-upstream-sync.sh" \
    --repo jcode --continue --skip-checks --no-push 2>&1) || code=$?
  printf '%s\n' "$output"
  [ "$code" -eq 4 ]
  [[ "$output" == *"upstream changed agentgrep to rev=$pin"* ]]
  ! git -C "$syncdir/jcode" rev-parse -q --verify MERGE_HEAD >/dev/null
}

cli_header='# jcode (xenking fork)'
desktop_header='# Jcode Desktop (xenking fork)'
make_fork jcode "$jcode" master c7614da09 91853dbd2 "$cli_header"
make_fork jcode-desktop "$desktop" main c256d495 acedac71^ "$desktop_header"
expect_rejected jcode jcode master
expect_conflicting_readme_preserved jcode jcode master "$cli_header"
expect_rejected desktop jcode-desktop main
expect_conflicting_readme_preserved desktop jcode-desktop main "$desktop_header"
ledger="$tmp/sync-jcode/jcode/docs/FORK_LEDGER.md"
local_only=$(git -C "$tmp/sync-jcode/jcode" rev-parse HEAD)
python3 - "$ledger" "$local_only" <<'PY'
from pathlib import Path
import sys
path = Path(sys.argv[1])
path.write_text(path.read_text().replace('CLI fixture | `c7614da09`', f'CLI fixture | `{sys.argv[2]}`'))
PY
git -C "$tmp/sync-jcode/jcode" add docs/FORK_LEDGER.md
git -C "$tmp/sync-jcode/jcode" commit -qm 'Fixture ledger cites an orphaned commit'
code=0
output=$(XK_FORKS_DIR="$forks" XK_SYNC_DIR="$tmp/sync-jcode" "$here/xk-upstream-sync.sh" \
  --repo jcode --continue --skip-checks --no-push 2>&1) || code=$?
printf '%s\n' "$output"
[ "$code" -eq 4 ]
[[ "$output" == *"$local_only (CLI fixture) is not an ancestor of origin/master"* ]]
git -C "$tmp/sync-jcode/jcode" revert --no-edit HEAD >/dev/null
expect_late_origin_rejected
expect_cargo_pin_bump_rejected
printf '%s\n' 'Fork removals fixtures: restored README rejected, upstream changes resolved, late origin regression and Cargo pin bump rejected.'
