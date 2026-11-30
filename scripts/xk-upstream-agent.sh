#!/usr/bin/env bash
set -euo pipefail
umask 077

usage() {
  cat <<'EOF'
Usage: xk-upstream-agent.sh [--dry-run] [--scheduled|--foreground] [--no-rollout] [--no-ship] [--model MODEL]
  --dry-run     Fetch refs in temporary stores and preview; no agent, push, or deployment.
  --scheduled   Run the sync and show a macOS notification when it finishes.
  --foreground  Run the sync without the scheduled notification (default).
  --no-rollout  Skip the Jcode and Desktop rollout; OpenRig and OpenBot may still deploy.
  --no-ship     Sync and fast-forward the forks; do not roll out, install, or deploy anything.
  --model MODEL Override the headless model.
  -h, --help    Show this help.
EOF
}

wait_for_build_slot() {
  local limit=${XK_BUMP_BUILD_WAIT:-900} deadline snapshot competing remaining waiting=false
  if [[ ! $limit =~ ^(0|[1-9][0-9]{0,4})$ ]]; then
    echo 'XK_BUMP_BUILD_WAIT must be an integer from 0 to 99999 seconds' >&2
    return 2
  fi
  deadline=$((SECONDS + limit))
  while :; do
    snapshot=$(ps -axo pcpu=,comm=) || return 1
    competing=$(awk '$1 >= 10 && $NF ~ /(^|\/)(cargo|rustc|rust-analyzer|clippy-driver|clang|clang\+\+|swiftc|swift-frontend|ld|xcodebuild|ninja)(-[0-9.]+)?$/ { n++ } END { print n+0 }' <<< "$snapshot")
    if [ "$competing" = 0 ]; then
      if $waiting; then echo 'upstream-bump: competing builds cleared'; fi
      return 0
    fi
    remaining=$((deadline - SECONDS))
    if ((remaining <= 0)); then
      echo "upstream-bump: competing builds still active after ${limit}s; gate not started" >&2
      return 75
    fi
    if ! $waiting; then
      echo "upstream-bump: waiting up to ${limit}s for competing builds"
      waiting=true
    fi
    sleep "$((remaining < 10 ? remaining : 10))"
  done
}

# The staged copy wraps each published sync, merge, and install command.
if [ "${1:-}" = --with-build-slot ]; then
  shift
  (($#)) || exit 2
  wait_for_build_slot
  exec "$@"
fi

dry=false scheduled=false rollout=true ship=true
model=${XK_BUMP_MODEL:-openai:gpt-6.2-sol}
effort=${XK_BUMP_EFFORT:-medium}
args=("$@")
while (($#)); do
  case "$1" in
    --dry-run) dry=true ;;
    --scheduled) scheduled=true ;;
    --foreground) scheduled=false ;;
    --no-rollout) rollout=false ;;
    --no-ship) ship=false; rollout=false ;;
    --model) (($# >= 2)) || { usage >&2; exit 2; }; model=$2; shift ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
  esac
  shift
done

model_args=(-m "$model")
if [[ $model == *:* ]]; then model_args=(-p "${model%%:*}" -m "${model#*:}"); fi

ROOT=${XK_FORKS_DIR:-$HOME/Projects/github.com/xenking}
STATE=${XK_BUMP_STATE_DIR:-$HOME/.jcode/upstream-bump}
LOGS=${XK_BUMP_LOG_DIR:-$HOME/.jcode/logs}
WT=${XK_BUMP_WORKTREES:-$HOME/.jcode/wt/upstream-bump}
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$HOME/.bun/bin:$HOME/.nvm/versions/node/v24.22.3/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
export GIT_TERMINAL_PROMPT=0 GH_PROMPT_DISABLED=1
export GIT_SSH_COMMAND=${GIT_SSH_COMMAND:-'ssh -o BatchMode=yes -o ConnectTimeout=15'}

system_tmp=$(/usr/bin/getconf DARWIN_USER_TEMP_DIR 2>/dev/null || printf '/tmp\n')
system_tmp=${system_tmp%/}

# The kernel releases this lock after all holders exit, even on SIGKILL.
# The supervised process group includes tools started by the headless agent.
if ! $dry && [ "${XK_BUMP_LOCK_FD:-}" != held ]; then
  mkdir -p "$STATE" "$LOGS"
  exec python3 -c '
import errno, fcntl, os, signal, subprocess, sys, tempfile
state, system_tmp, script, *args = sys.argv[1:]
limit = int(os.environ.get("XK_BUMP_TIMEOUT", "10800"))
if limit < 1:
    sys.exit("XK_BUMP_TIMEOUT must be positive")
with open(os.path.join(state, "run.lock"), "a") as lock:
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError as e:
        if e.errno not in (errno.EACCES, errno.EAGAIN):
            raise
        sys.exit("upstream-bump: запуск уже выполняется")
    scratch = tempfile.TemporaryDirectory(prefix="xk-bump.", dir=system_tmp)
    tmp = os.path.join(scratch.name, "tmp")
    os.mkdir(tmp, 0o700)
    env = dict(os.environ, XK_BUMP_LOCK_FD="held", XK_BUMP_RUN_DIR=scratch.name,
               TMPDIR=tmp, TMP=tmp, TEMP=tmp, JCODE_SCRATCH_DIR=tmp)
    run = subprocess.Popen(["/bin/bash", script, *args], pass_fds=(lock.fileno(),), start_new_session=True, env=env)
    def terminate(signum=None, frame=None):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        try:
            os.killpg(run.pid, signal.SIGTERM)
            run.wait(timeout=20)
        except ProcessLookupError:
            pass
        except subprocess.TimeoutExpired:
            pass
        finally:
            try:
                os.killpg(run.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            run.wait()
        sys.exit(124 if signum is None else 128 + signum)
    signal.signal(signal.SIGTERM, terminate)
    signal.signal(signal.SIGINT, terminate)
    try:
        rc = run.wait(timeout=limit)
    except subprocess.TimeoutExpired:
        terminate()
    finally:
        scratch.cleanup()
    sys.exit(rc if rc >= 0 else 128 - rc)
' "$STATE" "$system_tmp" "$0" ${args[@]+"${args[@]}"}
fi

command -v jq >/dev/null || { echo 'upstream-bump: требуется jq' >&2; exit 1; }
if $dry; then
  scratch=$(mktemp -d "$system_tmp/xk-bump.XXXXXX")
  export TMPDIR="$scratch/tmp" TMP="$scratch/tmp" TEMP="$scratch/tmp" JCODE_SCRATCH_DIR="$scratch/tmp"
  mkdir -m 700 "$TMPDIR"
else
  scratch=${XK_BUMP_RUN_DIR:?missing supervised temp directory}
fi
repos=(jcode jcode-desktop openrig openbot)
branches=(master main main main)
upstreams=(1jehuang/jcode 1jehuang/jcode-desktop mvschwarz/openrig nightly-labs/openbot)
id=$(date +%Y%m%dT%H%M%S)-$$
log="$LOGS/upstream-bump-$id.log"
result="$STATE/runs/$id"
mode='модель не запускалась'
pair_note='не запускался: форки не менялись'
failed=false moved=() openbot_ship=false
before=(unknown unknown unknown unknown)
after=(unknown unknown unknown unknown)
up=(unknown unknown unknown unknown)
behind=(- - - -)
merged=(0 0 0 0)
action=(none none none none)
notes=('не проверено' 'не проверено' 'не проверено' 'не проверено')
work=("$WT/cli/jcode" "$WT/desktop/jcode-desktop" "$WT/openrig" "$WT/openbot")

if ! $dry; then
  mkdir -p "$result" "$WT"
  printf 'Журнал: %s\n' "$log"
  exec >>"$log" 2>&1
fi

fields() { jq -r --arg k "$2" '.[$k] | if type == "array" then join("; ") else . end' "$1" 2>/dev/null || true; }
notify_user() {
  osascript - "$1" <<'APPLESCRIPT'
on run argv
  display notification (item 1 of argv) with title "Upstream bump"
end run
APPLESCRIPT
}
finish() {
  local rc=$? i details status summary
  trap - EXIT
  if ! $dry; then
    status=PASS
    if [ "$rc" != 0 ] || $failed; then status=ISSUES; rc=1; fi
    {
      printf '# Синхронизация upstream · %s\n\n' "$(date '+%F %T %Z')"
      printf '**%s**. Режим: %s.\n\n' "$status" "$mode"
      printf 'Настройки headless-запуска: `%s`, effort `%s`.\n\n' "$model" "$effort"
      if [ -f "$result/session.json" ]; then
        actual_model=$(jq -r 'select(.model != null) | "\(.provider):\(.model)"' "$result/session.json" 2>/dev/null || true)
        if [ -n "$actual_model" ]; then printf 'Ответившая модель: `%s`.\n\n' "$actual_model"; fi
      fi
      if [ "${timed_out:-false}" = true ]; then printf 'Выполнение прервано по сигналу либо исчерпан лимит времени.\n\n'; fi
      for i in 0 1 2 3; do
        details="$result/${repos[i]}.json"
        printf '## %s\n\n- Upstream: `%s`. Отставание на входе: %s. Влито коммитов: %s.\n' "${repos[i]}" "${up[i]}" "${behind[i]}" "${merged[i]}"
        printf -- '- HEAD: `%s` → `%s`.\n- Итог: %s.\n' "${before[i]}" "${after[i]}" "${notes[i]}"
        if [ -f "$details" ]; then
          printf -- '- Конфликты и решения: %s\n- Проверки: %s\n- Доставка: %s\n' "$(fields "$details" conflicts)" "$(fields "$details" checks)" "$(fields "$details" shipment)"
        else
          printf -- '- Конфликты и проверки: нет данных о новом merge.\n'
        fi
        if [ -e "${work[i]}" ]; then printf -- '- Рабочее дерево: `%s`.\n' "${work[i]}"; fi
        if [ "$i" = 3 ] && [ -f "$result/openbot-ship.log" ]; then
          printf -- '- Журнал доставки: `%s/openbot-ship.log`.\n' "$result"
        fi
        printf '\n'
      done
      printf 'Парный rollout jcode и Desktop: %s.\n\nЖурнал: `%s`.\n' "$pair_note" "$log"
    } > "$STATE/$id.md"
    cp "$STATE/$id.md" "$STATE/.last-report-$id"
    mv -f "$STATE/.last-report-$id" "$STATE/last-report.md"
    if [ -n "${moved[*]+${moved[*]}}" ]; then
      summary="$status. Изменились: ${moved[*]}"
    else
      summary="$status. Форки не менялись"
    fi
    printf '%s. Отчёт: %s/last-report.md\n' "$summary" "$STATE"
    if $scheduled; then
      if notify_user "$summary"; then echo 'Уведомление принято macOS'; else echo 'macOS не приняла уведомление' >&2; fi
    fi
  fi
  if $dry; then rm -rf -- "$scratch"; fi
  exit "$rc"
}
trap finish EXIT
trap 'timed_out=true; exit 124' TERM INT

source_git() { git -C "$ROOT/${repos[$1]}" "${@:2}"; }
probe_git() { git -C "$scratch/${repos[$1]}" "${@:2}"; }
canonical_remote() {
  case "$1" in
    "https://github.com/$2"|"https://github.com/$2.git"|"git@github.com:$2"|"git@github.com:$2.git") return 0 ;;
    *) return 1 ;;
  esac
}
probe_fetch() {
  probe_git "$1" fetch -q --no-tags --no-auto-maintenance --filter=blob:none "$2" "+refs/heads/${branches[$1]}:refs/remotes/$2/${branches[$1]}"
}
preflight() {
  local i=$1 name branch origin upstream objects ref known
  name=${repos[i]} branch=${branches[i]}
  origin=$(source_git "$i" config --get remote.origin.url) || return 1
  upstream=$(source_git "$i" config --get remote.upstream.url) || return 1
  canonical_remote "$origin" "xenking/$name" && canonical_remote "$(source_git "$i" config --get remote.origin.pushurl || printf '%s' "$origin")" "xenking/$name" && canonical_remote "$upstream" "${upstreams[i]}" || return 1
  objects=$(source_git "$i" rev-parse --path-format=absolute --git-path objects) || return 1
  git init --bare -q "$scratch/$name" || return 1
  printf '%s\n' "$objects" > "$scratch/$name/objects/info/alternates"
  for ref in origin upstream; do
    known=$(source_git "$i" rev-parse -q --verify "refs/remotes/$ref/$branch" || true)
    if [ -n "$known" ]; then probe_git "$i" update-ref "refs/seed/$ref" "$known" || return 1; fi
    if [ "$ref" = origin ]; then probe_git "$i" remote add origin "$origin" || return 1
    else probe_git "$i" remote add upstream "$upstream" || return 1; fi
    probe_git "$i" config "remote.$ref.promisor" true || return 1
    probe_git "$i" config "remote.$ref.partialclonefilter" blob:none || return 1
    probe_fetch "$i" "$ref" || return 1
  done
  before[i]=$(probe_git "$i" rev-parse "refs/remotes/origin/$branch") || return 1
  after[i]=${before[i]}
  up[i]=$(probe_git "$i" rev-parse "refs/remotes/upstream/$branch") || return 1
  behind[i]=$(probe_git "$i" rev-list --count "${before[i]}..${up[i]}") || return 1
}

need_agent=false
for i in 0 1 2 3; do
  if preflight "$i"; then
    notes[i]='актуален, новый merge не требовался'
    if [ "${behind[i]}" != 0 ]; then action[i]=sync; notes[i]='ожидает синхронизации'; fi
  else
    notes[i]='сбой preflight: checkout, remotes или fetch'; action[i]=blocked; failed=true
  fi
done
if [ "${action[3]}" != blocked ]; then
  if ! probe_git 3 cat-file -e "${before[3]}:scripts/xk-upstream-sync.sh" 2>/dev/null ||
     { $ship && ! probe_git 3 cat-file -e "${before[3]}:scripts/xk-ship.sh" 2>/dev/null; }; then
    action[3]=deferred; notes[3]='пропущен: необходимый опубликованный скрипт недоступен'
  elif $ship && [ "$(cat "$STATE/openbot-shipped" 2>/dev/null || true)" != "${before[3]}" ]; then
    openbot_ship=true
  fi
fi
rig_version() { rig --version 2>/dev/null | awk 'NR == 1 {print $1}' || true; }
if $ship && [ "${action[2]}" = none ]; then
  rig_target=$(probe_git 2 show "${before[2]}:package.json" | jq -er .version || true)
  rig_current=$(rig_version)
  if [ -n "$rig_target" ] && [ "$rig_current" != "$rig_target" ]; then action[2]=install; notes[2]='ожидает локальной установки'; fi
fi
for i in 0 1 2 3; do
  printf '%-14s upstream +%s  origin %s  upstream %s  %s\n' "${repos[i]}" "${behind[i]}" "${before[i]}" "${up[i]}" "${notes[i]}"
  case "${action[i]}" in sync|install) need_agent=true ;; esac
done

read -r -d '' prompt <<EOF || true
Sync the private forks listed below in isolated worktrees, without touching shared checkouts. Work headless and never ask the owner. A failed fork stops only itself. All pushes are fast-forward to its verified origin, never to upstream. No force push, no weakened or skipped checks, no unrelated patches. Never roll out jcode/Desktop or reload their daemon from this session.
Only act on entries marked sync or install. Use the inherited per-run TMPDIR and JCODE_SCRATCH_DIR for all commands. Never substitute a shared temp directory. Prefix each published sync, merge or install command with '$result/bin/with-build-slot --with-build-slot'. Exit 75 means competing builds did not clear within the wait limit; do not start the gate unwrapped. Every command that can outlast this tool's own limit, such as a full fork gate, a typecheck loop or a deploy, must run as a background task you wait on, or with an explicit timeout longer than the gate (at least 3600 s). Exit 124 means the tool cut the command, not the gate: rerun the same published command with --continue or as a background task, and never record 124 as a check result. SHA pairs pin the published scripts; git-sync targets may advance during the run:
- jcode: ${action[0]}, origin ${before[0]}, upstream ${up[0]}.
- jcode-desktop: ${action[1]}, origin ${before[1]}, upstream ${up[1]}.
- openrig: ${action[2]}, origin ${before[2]}, upstream ${up[2]}.
- openbot: ${action[3]}, origin ${before[3]}, upstream ${up[3]}.

1. jcode/Desktop: the wrapper stages ${before[0]}:scripts/xk-upstream-sync.sh in $result/bin. Run it separately with --repo jcode and --repo desktop, setting XK_FORKS_DIR='$ROOT' and XK_SYNC_DIR='$WT/cli' or '$WT/desktop', respectively. This keeps Desktop cleanup away from an unsuccessful CLI worktree. If a prior isolated attempt exists, check its HEAD and use --continue. Exit 3: resolve conflicts, keeping upstream unless the fork implementation is a verified superset. Keep Fork notes last in AGENTS.md. Exit 4: fix the actual failure, including any fork-removal guard finding per docs/FORK_LEDGER.md, and continue. Exit 5: report the refused push. Never use --skip-checks.
2. OpenRig: use Node 24, Bun and the published xk-catchup.sh, xk-merge.sh and xk-update.sh from ${before[2]}. Use an independent clone at '${work[2]}' if the workflow needs main; a linked worktree cannot switch to the shared checkout's main. Origin must be the fork, and upstream fetch-only. For sync use xk-catchup.sh; if conflicts need manual resolution, commit the resolved merge and run its --local --continue gate, then publish the checked candidate. With local delivery enabled ($ship), use xk-merge.sh on the pinned checked fork PR, then verify rig --version and rig daemon status. For an install-only task, use xk-update.sh on the configured clean install source. If local delivery is disabled, use xk-catchup.sh --local and fast-forward the checked origin/main directly; do not install or restart OpenRig.
3. OpenBot: make an isolated detached worktree at '${work[3]}' pinned to ${before[3]} and run its published scripts/xk-upstream-sync.sh there, never from the shared checkout. Exit 3/4: resolve and --continue under the same rules. Exit 5: report the refused push. On exit 0 record the last stdout line JSON and check the origin head it reports. The launcher runs the published xk-ship.sh after this session and only if shipping is enabled ($ship) and sync is clean; do not ship yourself. A failed ship is reported and not retried automatically for that commit.

Follow each fork ledger before choosing a conflict resolution. For a row marked carried upstream PR #N, drop the fork version and delete the ledger row only when the exact upstream PR N is merged and its merge commit is an ancestor of the upstream head being merged. Record N, the merge commit and the ancestry result. Similar-looking upstream code is not a match. For an own row, temporarily revert the fork implementation in the sync worktree and run the row's exact guard against upstream code alone. Drop the fork version only if that guard passes. Record the command and result; if it fails, restore and keep the fork implementation. Never edit a guard to mass-approve either case.

After each fork, before moving to the next, write $result/<repo>.json. Use keys status ("ok" only if the published gate and normal push succeeded; otherwise "failed"), after (full origin SHA), conflicts (array of exact file paths and how resolved, or ["нет"]), checks (array of commands and observed results), shipment (short sentence), and worktree (path or empty). For each failure include why and the retained worktree. Write evidence in Russian. Do not claim a check ran unless it did. Keep the final message short.
EOF

if $dry; then
  printf '\nOpenBot ожидает доставки: %s. Парный rollout разрешён: %s.\n\nБриф:\n%s\n' "$openbot_ship" "$rollout" "$prompt"
  if $failed; then exit 1; fi
  exit 0
fi

if $need_agent; then
  if ! wait_for_build_slot; then
    mode='модель не запускалась: не освободилось окно сборки'
    pair_note='не запускался: не освободилось окно сборки'
    for i in 0 1 2 3; do
      case "${action[i]}" in sync|install) notes[i]='проверки не запущены: конкурирующая сборка';; esac
    done
    exit 1
  fi
  mode='headless-модель запущена'
  mkdir -p "$result/bin"
  install -m 700 "$0" "$result/bin/with-build-slot"
  if [ "${action[0]}" = sync ] || [ "${action[1]}" = sync ]; then
    if probe_git 0 show "${before[0]}:scripts/xk-upstream-sync.sh" > "$result/bin/xk-upstream-sync.sh"; then
      chmod 700 "$result/bin/xk-upstream-sync.sh"
    else
      rm -f "$result/bin/xk-upstream-sync.sh"
      echo 'Опубликованный xk-upstream-sync.sh недоступен' >&2
    fi
  fi
  echo "Headless: $model / $effort"
  if ! JCODE_OPENAI_REASONING_EFFORT="$effort" jcode run --no-update --no-selfdev --json -C "$result" "${model_args[@]}" "$prompt" > "$result/session.json"; then
    failed=true; mode='headless-модель завершилась с ошибкой'
  fi
fi

for i in 0 1 2 3; do
  case "${action[i]}" in sync|install) ;; *) continue ;; esac
  details="$result/${repos[i]}.json"
  if ! probe_fetch "$i" origin; then
    after[i]=unknown; notes[i]='не удалось проверить origin после синхронизации'; action[i]=failed; failed=true; continue
  fi
  after[i]=$(probe_git "$i" rev-parse "refs/remotes/origin/${branches[i]}")
  if [ "${before[i]}" != "${after[i]}" ]; then
    moved+=("${repos[i]}")
    remaining=$(probe_git "$i" rev-list --count "${up[i]}" --not "${before[i]}" "${after[i]}")
    merged[i]=$((behind[i] - remaining))
  fi
  if ! probe_git "$i" merge-base --is-ancestor "${before[i]}" "${after[i]}" ||
     ! probe_git "$i" merge-base --is-ancestor "${up[i]}" "${after[i]}" ||
     ! jq -e --arg head "${after[i]}" '.status == "ok" and .after == $head and (.checks | type == "array" and length > 0)' "$details" >/dev/null 2>&1; then
    notes[i]='не подтверждены merge, проверки или публикация; см. журнал'; action[i]=failed; failed=true
  else
    notes[i]='merge и опубликованный HEAD подтверждены'
    if [ "$i" = 2 ] && $ship; then
      rig_target=$(probe_git 2 show "${after[2]}:package.json" | jq -er .version || true)
      if [ -n "$rig_target" ] && [ "$(rig_version)" = "$rig_target" ] && rig daemon status && rig ps --rig kernel --json > "$result/openrig-kernel.json"; then
        notes[i]="установлен OpenRig $rig_target; daemon ответил"
      else
        notes[i]='не подтверждены установка или ответ OpenRig daemon'; action[i]=failed; failed=true
      fi
    fi
  fi
done

if $ship && { $openbot_ship || [ "${action[3]}" = sync ]; } && [[ ${action[3]} == none || ${action[3]} == sync ]]; then
  if [ "$(cat "$STATE/openbot-ship-attempt" 2>/dev/null || true)" = "${after[3]}" ]; then
    notes[3]='доставка этого SHA уже прерывалась или завершилась ошибкой; не повторена'; failed=true
  elif ! wait_for_build_slot; then
    notes[3]='доставка не запущена: конкурирующая сборка'; failed=true
  else
    printf '%s\n' "${after[3]}" > "$STATE/.openbot-ship-attempt-$id"
    mv "$STATE/.openbot-ship-attempt-$id" "$STATE/openbot-ship-attempt"
    # The shipped script gets its own pinned checkout and cannot encounter the agent's edits.
    bot_ship_work="$WT/openbot-ship-$id"
    if source_git 3 fetch -q origin main && [ "$(source_git 3 rev-parse origin/main)" = "${after[3]}" ] &&
       source_git 3 worktree add --detach "$bot_ship_work" "${after[3]}" &&
       (cd "$bot_ship_work" && /bin/bash scripts/xk-ship.sh) > "$result/openbot-ship.log" 2>&1 &&
       tail -1 "$result/openbot-ship.log" | jq -e 'type == "object"' >/dev/null; then
      printf '%s\n' "${after[3]}" > "$STATE/.openbot-shipped-$id"
      mv "$STATE/.openbot-shipped-$id" "$STATE/openbot-shipped"
      rm -f "$STATE/openbot-ship-attempt"
      notes[3]='доставка подтверждена опубликованным скриптом'
      source_git 3 worktree remove "$bot_ship_work" || { work[3]=$bot_ship_work; failed=true; }
    else
      notes[3]='доставка завершилась ошибкой; повтор отключён для этого SHA'; work[3]=$bot_ship_work; failed=true
    fi
  fi
fi

pair="$STATE/pending-pair"
if [[ " ${moved[*]+${moved[*]}} " == *' jcode '* || " ${moved[*]+${moved[*]}} " == *' jcode-desktop '* ]]; then
  if [[ ${action[0]} == failed || ${action[0]} == blocked || ${action[1]} == failed || ${action[1]} == blocked || $mode == *ошибкой ]]; then
    pair_note='пропущен: парная синхронизация не завершилась чисто'
  elif [ ! -f "$pair" ]; then
    printf '%s %s\n' "${after[0]}" "${after[1]}" > "$STATE/.pending-pair-$id"
    mv "$STATE/.pending-pair-$id" "$pair"
  fi
fi

verify_rollout() {
  local cli=$1 desktop=$2 status=$3 cli_version desktop_version socket
  jq -e --arg cli "$cli" --arg desktop "$desktop" '.phase == "completed" and .serving == true and .intent.cli_sha == $cli and .intent.desktop == $desktop' <<< "$status" >/dev/null || return 1
  cli_version=$(jcode --version) || return 1
  desktop_version=$('/Applications/Jcode.app/Contents/MacOS/jcode-desktop' --version) || return 1
  [[ $cli_version == *"(${cli:0:9})"* && $desktop_version == *"(${desktop:0:8})"* ]] || return 1
  socket=$(jq -er .socket <<< "$status") || return 1
  python3 - "${socket%.sock}-debug.sock" "$rollout_id" <<'PY'
import json, socket, sys
with socket.socket(socket.AF_UNIX) as conn:
    conn.settimeout(10)
    conn.connect(sys.argv[1])
    req = dict(type="debug_command", id=7, command="server:rollout_status")
    conn.sendall((json.dumps(req) + "\n").encode())
    for line in conn.makefile():
        event = json.loads(line)
        if event.get("id") == 7:
            assert event.get("ok") and json.loads(event["output"])["id"] == sys.argv[2], event
            break
    else:
        sys.exit("daemon ended the connection without answering")
PY
}

pair_origins_match() {
  [ "$(source_git 0 ls-remote origin refs/heads/master | cut -f1)" = "$1" ] &&
    [ "$(source_git 1 ls-remote origin refs/heads/main | cut -f1)" = "$2" ]
}

if ! $ship; then
  pair_note='отключён флагом --no-ship'
elif ! $rollout; then
  pair_note='отключён флагом --no-rollout'
elif [ -f "$pair" ]; then
  read -r cli desktop < "$pair"
  if [[ ${action[0]} == failed || ${action[0]} == blocked || ${action[1]} == failed || ${action[1]} == blocked || $mode == *ошибкой ]] ||
     ! source_git 0 fetch -q --no-tags origin '+refs/heads/master:refs/remotes/origin/master' ||
     ! source_git 1 fetch -q --no-tags origin '+refs/heads/main:refs/remotes/origin/main' ||
     [ "$(source_git 0 rev-parse origin/master)" != "${after[0]}" ] ||
     [ "$(source_git 1 rev-parse origin/main)" != "${after[1]}" ] ||
     ! pair_origins_match "${after[0]}" "${after[1]}" ||
     ! source_git 0 merge-base --is-ancestor "$cli" "${after[0]}" ||
     ! source_git 1 merge-base --is-ancestor "$desktop" "${after[1]}"; then
    pair_note='пропущен: origin изменился или синхронизация пары не прошла'; failed=true
  else
    if [ "$cli" != "${after[0]}" ] || [ "$desktop" != "${after[1]}" ]; then
      cli=${after[0]} desktop=${after[1]}
      printf '%s %s\n' "$cli" "$desktop" > "$STATE/.pending-pair-$id"
      mv "$STATE/.pending-pair-$id" "$pair"
    fi
    # Keep both builds on the same pair-specific target without changing sync gates.
    pair_target="${JCODE_HOME:-$HOME/.jcode}/shared-build/pairs/$cli/$desktop/target"
    status=$(jcode rollout --status || true)
    rollout_id=$(jq -r '.id // empty' <<< "$status" || true)
    if [ -n "$rollout_id" ] && verify_rollout "$cli" "$desktop" "$status"; then
      pair_note='оба SHA уже установлены, daemon ответил'
      rm -f "$pair"
    elif ! probe_git 0 show "$cli:scripts/accept-smoke.py" |
         env CARGO_TARGET_DIR="$pair_target" /bin/bash "$0" --with-build-slot python3 - --jcode-repo "$ROOT/jcode" --desktop-repo "$ROOT/jcode-desktop" --jcode-sha "$cli" --desktop-sha "$desktop" 2>&1 |
         tail -c 65536 > "$result/pair-smoke.log"; then
      pair_note='приёмочный smoke не прошёл; rollout не запущен'; failed=true
    elif ! pair_origins_match "$cli" "$desktop"; then
      pair_note='origin изменился после smoke; rollout не запущен'; failed=true
    elif rollout_id=$(CARGO_TARGET_DIR="$pair_target" jcode rollout --apply-reviewed --jcode-ref "$cli" --desktop-ref "$desktop" | jq -er .id); then
      pair_note="транзакция $rollout_id не подтвердила приёмку"
      while status=$(jcode rollout --status) && [ "$(jq -r .id <<< "$status")" = "$rollout_id" ]; do
        phase=$(jq -r .phase <<< "$status")
        if [ "$phase" = completed ]; then
          if verify_rollout "$cli" "$desktop" "$status"; then
            pair_note="транзакция $rollout_id завершена: CLI и Desktop совпадают, daemon ответил"
            rm -f "$pair"
          fi
          break
        fi
        if [[ $phase == failed || $phase == rolled_back ]]; then break; fi
        sleep 10
      done
      if [ -f "$pair" ]; then failed=true; fi
    else
      pair_note='не удалось запустить парный rollout'; failed=true
    fi
  fi
fi

if $failed; then exit 1; fi
