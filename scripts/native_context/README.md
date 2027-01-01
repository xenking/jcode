# Reproduce a private native-context comparison

Run from the candidate Jcode root with Python 3.11+, Git and `justrust`. The [feature guide](../../docs/NATIVE_CONTEXT.md) explains the mode and rollback contracts. All examples use a private directory outside any checkout. Keep the snapshot, ledger, provider bodies, transcripts, manifests and logs on the machine. The manifest contains original IDs and paths. Treat even linked aliases and fingerprints as private.

## Capture once

Point `WORKSPACE` at the canonical original Jcode checkout. Capture the inventory before adding measurement trees. Freeze the end instant before starting work on the feature. Use your own UTC cutoff for a new experiment.

```bash
set -eu
umask 077
export PYTHONDONTWRITEBYTECODE=1 CARGO_INCREMENTAL=0
export CARGO_PROFILE_SELFDEV_OPT_LEVEL=2 CARGO_PROFILE_SELFDEV_CODEGEN_UNITS=16
if [ "$(uname -s)" = Darwin ]; then
  export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
fi
OUT="$(mktemp -d "${TMPDIR:-/tmp}/native-context.XXXXXXXX")"
OUT="$(cd "$OUT" && pwd -P)"
WORKSPACE="$(git worktree list --porcelain | sed -n '1s/^worktree //p')"
END_UTC="$(date -u +%FT%TZ)"
BASE_SHA=f0d8550a5c49119f2d1eaaa8ec41aa15eff9d912
S="$PWD/scripts/native_context"
git -C "$WORKSPACE" worktree list --porcelain > "$OUT/worktrees"
python3 "$S/corpus.py" --home "${JCODE_HOME:-$HOME/.jcode}" --workspace "$WORKSPACE" \
  --inventory "$OUT/worktrees" --end "$END_UTC" --days 30 --out "$OUT/data"
MANIFEST="$OUT/data/manifest.json"
python3 "$S/history.py" --manifest "$MANIFEST" --out "$OUT/history.json"
python3 "$S/runner.py" --controls
```

The snapshot starts at 30 days and expands to 90 when there are fewer than 20 roots. Sessions with changed inputs, ambiguous ownership or test markers go into reason counts. The SQLite ledger is copied through a consistent snapshot and filtered. The manifest fixes related sessions in the same tree and split. Aliases are random on each new freeze. **Reuse the original manifest, compaction settings and snapshot** to repeat a result. A new capture with the same seed can select different cases. The runner checks file identities and contents. Recent manifests also pin the compaction settings file. Retain its hash separately when repeating an older version 3 manifest.

## Build the two implementations

Use a clean detached base. Build the unmodified A executable first. The control example is then staged without any product changes. It replaces `arm.rs` with a neutral adapter and copies the same pre-call intent extractor into the example. A0, B, C and D are runtime configurations of the same candidate binary. Use the same compiler, profile and features for every build. For independent build checks, repeat the candidate command with a fresh target directory per mode. Use a single verified candidate hash within the paired measurement.

```bash
git worktree add --detach "$OUT/base" "$BASE_SHA"
(cd "$OUT/base" && justrust build --locked --target-dir "$OUT/target-base" \
  --profile selfdev -p jcode --bin jcode)
BASE="$OUT/target-base/selfdev/jcode"
python3 "$S/stage_control.py" --base "$BASE_SHA" --destination "$OUT/base"
(cd "$OUT/base" && justrust build --locked --target-dir "$OUT/target-probe" \
  --profile selfdev -p jcode-app-core --example native_context_replay)
justrust build --locked --target-dir "$OUT/target-candidate" --profile selfdev \
  -p jcode --bin jcode -p jcode-app-core --example native_context_replay
BASE_PROBE="$OUT/target-probe/selfdev/examples/native_context_replay"
CANDIDATE="$OUT/target-candidate/selfdev/jcode"
PROBE="$OUT/target-candidate/selfdev/examples/native_context_replay"
shasum -a 256 "$BASE" "$BASE_PROBE" "$CANDIDATE" "$PROBE" "$MANIFEST"
```

## Replay an existing manifest

For a single paired development run, use

```bash
python3 "$S/runner.py" --manifest "$MANIFEST" --base-probe "$BASE_PROBE" \
  --probe "$PROBE" --out "$OUT/development" --split dev --arms A A0 B C D
```

Only the measurement stubs receive historical results. A finite classifier hint can be passed to the stub. Historical commands and tool programs never execute. The runner stages a fresh input home and a separate artifact destination. It ignores persisted dynamic tool lists and uses the built-in profile and stored grants. A loaded session's route and profile are held constant. Event boundaries cannot recover earlier profile changes, every provider retry, historical system prompts or exact missing checkpoints. Model families use Jcode's token estimates. The main observation unit is a saved assistant boundary, including marked omitted responses, excluding inherited replies.

After freezing the candidate, run the full paired dataset and a separate warmup and five rotated timings. Avoid other benchmarks during timing. Existing complete receipts are checked before reuse. Change the output directory for a new replicate or a changed build.

```bash
python3 "$S/runner.py" --manifest "$MANIFEST" --base-probe "$BASE_PROBE" \
  --probe "$PROBE" --out "$OUT/final" --split all
python3 "$S/runner.py" --manifest "$MANIFEST" --base-probe "$BASE_PROBE" \
  --probe "$PROBE" --out "$OUT/timing" --split timing --warmup --repeat 5
```

## Exercise the daemon and rollback

The verifier needs tmux and a loopback interface. It launches a private fake provider, daemon, TUI and headless worker, validates receipts, then removes the runtime. A0 additionally resumes an A session. Run the following for one warmup and five measured cycles.

```bash
python3 "$S/cycles.py" --base-binary "$BASE" --binary "$CANDIDATE" --out "$OUT/daemon"
WIRE="$OUT/daemon/cycle-5"
python3 "$S/wire.py" --runs "$WIRE" --out "$OUT/wire"
python3 .jcode/skills/verify-jcode/scripts/native_context_rollback.py \
  --binary "$CANDIDATE" --rollback-evidence "$WIRE/D" --evidence "$OUT/rollback"
python3 "$S/compare.py" --runs "$OUT/final" --timing "$OUT/timing" \
  --wire "$WIRE" --out "$OUT/comparison"
```

Keep all failed slots. An interrupted run can resume unstarted slots in the same directory if the input hashes still match. The driver never replaces a started slot. Inspect each `cleanup.json`. The complete aggregate requires all slots to pass. The comparison output directory must be empty. See [verify-jcode](../../.jcode/skills/verify-jcode/SKILL.md) for additional CLI, TUI and native compaction checks.

## Optional behavioral trials

Prepare blinded diagnostic continuations from distinct development trees. Only the error code, numeric location and approximate size inform a synthetic fixture. The original instructions, code and transcripts stay private. Check the cases first. A dry run uses a loopback provider. It checks the actual grants and restart path. Its responses do not count as inference quality.

```bash
python3 "$S/cases.py" --manifest "$MANIFEST" --out "$OUT/cases.json"
python3 "$S/live.py" --base-binary "$BASE" --binary "$CANDIDATE" \
  --cases "$OUT/cases.json" --out "$OUT/trials"
```

The dry run above does not consume quota. The commands below use a reviewed macOS binary, an active subscription and a read-only login in a disposable sandbox. Only the commands containing `--subscription` can invoke a live model. Capture the printed plan ID independently. Resume in the **same directory** with the same build, protocol and ID. An interrupted claim stays in the denominator. An incomplete campaign, duplicate or changed receipt, unverified model or wrong route blocks a final pass.

### Short diagnostics

The Responses route owns compaction. It can test the answer and retrieval but cannot prove text folding. Protocol 2 schedules two repetitions of three synthetic diagnostics for all five modes, with a five-response ceiling. Keep historical results from different protocols separate.

```bash
short=(python3 "$S/short_campaign.py" --out "$OUT/trials" --base-binary "$BASE" \
       --binary "$CANDIDATE" --cases "$OUT/cases.json")
SHORT_ID=$("${short[@]}" --prepare)
"${short[@]}" --resume "$SHORT_ID" --subscription --max-attempts 1
# Review route, quota and actual model before the remaining slots.
"${short[@]}" --resume "$SHORT_ID" --subscription --max-attempts 29
python3 "$S/short_campaign.py" --out "$OUT/trials" --report "$SHORT_ID" --final
python3 "$S/compare.py" --campaign "$OUT/trials/campaign" --run-id "$SHORT_ID" \
  --final --out "$OUT/short-comparison"
```

### Long stage trials

Use a separate private directory for a two-response status pilot. Keep `--pilot` for both issuance and invocation of that pilot. Each issue first verifies the loopback tools, permissions and C/D restarts. Protocol 5 assigns four synthetic trials. The loopback preflight includes text and a tool in the same assistant row. It must match the exact stamped control prefix before the live trials are issued. Each has four separate client invocations with limits of 5, 1, 3 and 1 model responses (protocol 5), 1,800 output tokens per response and a 160-second limit per invocation. A one-second test TTL creates a deliberate cold transition. Report that separately from any natural cache behavior. The autonomous question never suggests a fold. The prompted question explicitly requests one when offered. C uses the same questions and has no stage action.

```bash
stage=(python3 "$S/stages.py" --binary "$CANDIDATE")
"${stage[@]}" --out "$OUT/stage-pilot" --pilot
"${stage[@]}" --out "$OUT/stage-pilot" --pilot --run-id "$PILOT_ID" --subscription
"${stage[@]}" --out "$OUT/stages"
"${stage[@]}" --out "$OUT/stages" --run-id "$STAGE_ID" --subscription --max-attempts 1
"${stage[@]}" --out "$OUT/stages" --run-id "$STAGE_ID" --subscription
python3 "$S/compare.py" --campaign "$OUT/stages" --run-id "$STAGE_ID" \
  --out "$OUT/stage-comparison" --final
```

Omit `--final` on reporting commands for partial coverage. A completed campaign can include genuine task failures. Inspect the terminal outcomes and exclusions separately. The long trial observes a real offer, matching evidence, deferred receipt, stable warm prefix, actual body after the cold transition, exact authorized restore and another restart. A same-state request without the projection supplies **only** control byte counts. A correct answer or a forced offline fold alone cannot establish application. Keep both usage and endpoint latency, even for failed attempts.

The runner selects the direct Haiku 5.5 route with explicit effort `none` and `JCODE_ANTHROPIC_EXPLICIT_THINKING_OFF=1` only inside the disposable process. [Haiku 5.5 defaults to adaptive thinking](https://platform.claude.com/docs/en/build-with-claude/thinking/reference/configuration) if the field is omitted. The observer checks the actual outgoing opt-out. Normal requests retain their previous defaults. Signed history remains protected. The observer is inert outside the isolated test home with its one-use setup. It records lengths, marker counts, aggregate tool actions and fingerprints in private files. Keep those files off Git. Do not use this entry point on user transcripts.

## Read the measurements

- `rows.jsonl` is per session. `prefix.jsonl` fingerprints logical history at each saved boundary. The control hashes the ordered pre-dispatch inputs, including the available metadata, before checking tool success. `compare.py` requires A/A0 history equality, paired boundary keys, input identity and source counts. It reports all rows, the union of uncertain prefixes across arms, the compatible complement and the stricter subset without inferred tool envelopes. Compatibility still assumes a fixed route and profile.
- Archived tool outputs can lack interruption flags, images and structured copies. Reconstructed eligibility is a scenario. `tool_eligible` counts candidate results of at least 1,024 bytes. Actual digest thresholds are family-dependent. Missing originals stay missing. The wire verifier proves eligibility separately with synthetic originals known before execution.
- The scripted replay proposes a fixed, prefix-local fold every eighth eligible boundary, up to eight calls per session. It also tests a stale range. The next boundary models a cold rebuild. Count `forced_calls`, `folds` and `projected_requests` separately. Historical costs never include synthetic calls.
- `cold_estimated_bytes` includes replay history, the calibration schema on each authorized request and each simulated fold-generation request. `warm_delta_estimated_bytes` uses the longest matching logical prefix and pays the schema once per session. `warm_plus_cold_fold_bytes` adds the full extra requests and their schemas. These scenarios omit unrelated prompt components, generated output and status calls. They cannot measure actual provider cache hits, incremental network traffic, subscription quota or money.
- Direct HTTP body bytes come from the loopback capture. The schema increment is measured by compact reserialization with and without the new tool. Compare the first tool receipt in matching journeys. Whole-journey sums have different work, including intentional restores and the legacy resume.
- Timing p95 uses nearest rank. Five samples therefore report their maximum. Timings separate load, projection, instrumentation and dispatch. Dispatch samples include the in-memory stub and any artifact write. Digest samples include selection and persistence. Process CPU and peak RSS are from `wait4`. The 95% bootstrap intervals resample paired task trees with seed 30122026 and 2,000 resamples. Repeated calls, workers and repeated timing cycles are not independent tasks. Missing telemetry stays unknown.

Run `python3 -m unittest discover -s scripts/native_context` and `justrust test -p jcode-app-core --example native_context_replay` to validate the controls and synthetic fixtures.

## Run or resume the v9 relevance comparison

Use the captured manifest and the staged v9 control probe above. A v8 probe
cannot supply pre-dispatch goal fingerprints. Build the optional candidate in
a fresh directory. Follow the [local checkpoint procedure](../../docs/NATIVE_CONTEXT_RELEVANCE.md)
and set `MODEL` to its absolute path. The following example uses Metal.
For CPU use `context-scorer` and `--scorer-device cpu`.

```bash
justrust build --locked --target-dir "$OUT/target-neural" --profile selfdev \
  --features context-metal -p jcode --bin jcode -p jcode-app-core --example native_context_replay
NEURAL="$OUT/target-neural/selfdev/jcode"
NEURAL_PROBE="$OUT/target-neural/selfdev/examples/native_context_replay"
MATRIX="$OUT/matrix-v9"
python3 "$S/matrix.py" --plan --manifest "$MANIFEST" --out "$MATRIX" \
  --base-probe "$BASE_PROBE" --probe "$NEURAL_PROBE" --scorer-dir "$MODEL" --scorer-device metal
python3 "$S/matrix.py" --run --out "$MATRIX"
python3 "$S/matrix.py" --report --out "$MATRIX" --final
python3 "$S/quality.py" --manifest "$MANIFEST" --matrix "$MATRIX" --out "$OUT/quality-v9"
```

The single `--run` command also resumes an interrupted plan. It verifies
completed runs and keeps incomplete evidence. A campaign lock prevents
overlapping writers. There are 28 assignments per cycle. The default plan
covers all trees once, then a timing panel with a warmup and five measured
rotations. Use `--run --split all` or `--run --split timing` to separate
batches. Reserve the machine for timing. The manifest, probe paths and hashes,
method files, scorer inputs and slot order belong to the plan. Start in a
fresh directory after changing them. Withhold `--final` for a progress report.

The first four arms are A, A0, B and B-S. Under C vary ranking (off, L, Q or H)
and S independently. Under D also vary K. Compare A and A0 once more without
the optional scorer dependency.

```bash
python3 "$S/matrix.py" --plan --split all --off-control --manifest "$MANIFEST" \
  --out "$OUT/plain-v9" --base-probe "$BASE_PROBE" --probe "$PROBE"
python3 "$S/matrix.py" --run --out "$OUT/plain-v9"
python3 "$S/matrix.py" --report --out "$OUT/plain-v9" --final
```

Keep `plan.json`, its seal, `matrix.json`, `coverage.csv`, `paired_results.csv`,
`tree_results.csv`, `exclusions.csv` and `quality.json` together. The analyzer
verifies its primary slots. It uses later references only as weak evaluation
labels. Missing originals, missing intent and incompletely mapped rows remain
unknown. A historical repeated command may have been planned before any result
was visible. Fixed replay cannot establish a causal increase in repetitions,
an accepted task or a new S/K invocation. Assess those separately.

## Exercise ranking, semantic search and cold resume

Use the same verified binaries. These tests send synthetic material to loopback
providers only. Allow one heavy scorer workload at a time. The wire lab
checks search goals at positions 1, 50, 97, 100 and a missing identifier,
including worker, restart, restoration and foreign-session controls.
The Metal example below enables genuine local weights. Wire lab v2 requires
the exact file header, line coordinate and entire fixture row. It checks
the fixture count and all original rows after retrieval. See
`missed_positions` in `wirelab.json` for quality losses even when a neural
or hybrid run passed the wire checks. The missing goal is a synthetic
negative control. An omission on a general search page cannot establish
that an identifier is absent in the workspace.

```bash
python3 "$S/wirelab.py" --base-binary "$BASE" --binary "$NEURAL" \
  --out "$OUT/wirelab" --scorer "$MODEL"
python3 "$S/witness_grep.py" --binary "$NEURAL" --out "$OUT/late-97" \
  --ranking hybrid --goal 97 --misleading-intent --scorer "$MODEL" --require-trace
python3 "$S/witness_semantic.py" --binary "$NEURAL" --out "$OUT/semantic" --scorer "$MODEL"
python3 "$S/resumelab.py" --binary "$NEURAL" --out "$OUT/resume" \
  --scorer-dir "$MODEL" --device metal --cold-repeats 5
```

Use `--only cold --cold-arm D-H-S-K` with a new directory for another K arm.
Report exact lookup alongside semantic recall, MRR, missing-source outcomes and
citation checks. A passing integrity check can coexist with zero retrieval
recall. A scripted restore does not measure whether a model would choose it.
The cold tests deliberately expire the persisted cache clock of a disposable
clone. They check two distinct answers, warm and disabled controls, timeout,
topic change, protected rows, restart stability and unchanged canonical history.
Report this induced boundary separately from naturally observed misses.

For parity, timing and resource accounting follow the
[scorer guide](../../crates/jcode-context-scorer/README.md). To exercise
concurrent admission, cancellation and isolated warm answers on synthetic
inputs, run

```bash
export JCODE_CONTEXT_SCORER_DIR="$MODEL" JCODE_CONTEXT_SCORER_DEVICE=metal
export JCODE_CONTEXT_SCORER_TIMEOUT_MS=60000
justrust test --locked -p jcode-app-core --features context-metal --lib \
  context_selection_stress_native -- --ignored --nocapture --test-threads=1
```
