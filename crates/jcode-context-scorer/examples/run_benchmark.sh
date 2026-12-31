#!/usr/bin/env bash
set -euo pipefail
umask 077

if [[ $# -lt 3 || $# -gt 4 ]]; then
    echo "usage: run_benchmark.sh MODEL_DIR EVIDENCE_PARENT TARGET_DIR [pairs]" >&2
    exit 2
fi

model_dir="$(cd "$1" && pwd -P)"
evidence_parent="$(cd "$2" && pwd -P)"
target_dir="$(cd "$3" && pwd -P)"
pairs="${4:-5}"
if [[ "$(uname -s)" != Darwin || ! "$pairs" =~ ^[1-9][0-9]*$ || "$pairs" -lt 5 ]]; then
    echo "the CPU/Metal benchmark requires macOS and at least five sample pairs" >&2
    exit 2
fi

repo_dir="$(cd "$(dirname "$0")/../../.." && pwd -P)"
out="$(mktemp -d "$evidence_parent/scorer-benchmark.XXXXXX")"
echo "$out"
cd "$repo_dir"

export CARGO_NET_OFFLINE=true CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=6
export CARGO_PROFILE_SELFDEV_OPT_LEVEL=2 CARGO_PROFILE_SELFDEV_CODEGEN_UNITS=16
export VECLIB_MAXIMUM_THREADS=4 RAYON_NUM_THREADS=4
export JUSTRUST_NO_TELEMETRY=1 JUSTRUST_NO_UPDATE=1
export JUSTRUST_LOCAL_REASON="${JUSTRUST_LOCAL_REASON:-isolated macOS scorer benchmark}"
export DEVELOPER_DIR="${DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}"

{
    git rev-parse HEAD
    git status --short
    sw_vers
    sysctl machdep.cpu.brand_string hw.ncpu hw.memsize
    rustc -V
    uptime
} > "$out/host.txt"
if ! justrust build -p jcode-context-scorer --locked --profile selfdev --features metal \
    --target-dir "$target_dir" --example scorer_bench > "$out/build.log" 2>&1; then
    cat "$out/build.log" >&2
    exit 1
fi
bench="$target_dir/selfdev/examples/scorer_bench"

for ((pair = 1; pair <= pairs; pair++)); do
    for device in cpu metal; do
        echo "pair $pair/$pairs $device"
        uptime >> "$out/host.txt"
        /usr/bin/time -l "$bench" "$model_dir" "$device" 1 \
            > "$out/$device-$pair.jsonl" 2> "$out/$device-$pair.time"
    done
done

python3 - "$out" "$pairs" <<'PY'
import json
import re
import sys
from pathlib import Path
from statistics import median

directory = Path(sys.argv[1])
pairs = int(sys.argv[2])
lines = ["device\tstage\titems\tquestions\tn\tmedian_ms\tmin_ms\tmax_ms\taccepted"]
memory_lines = ["device\tpair\tpeak_rss_bytes\tpeak_footprint_bytes"]

for device in ("cpu", "metal"):
    groups = {}
    for pair in range(1, pairs + 1):
        raw = (directory / f"{device}-{pair}.jsonl").read_text().splitlines()
        rows = [json.loads(line) for line in raw]
        assert len(rows) == 13 and len([row for row in rows if row["event"] == "load"]) == 1
        for row in rows:
            event = row["event"]
            assert "error" not in row, row
            if event == "load":
                groups.setdefault(("load", 0, 0), []).append((row["load_us"], True))
            elif event in ("warmup", "sample"):
                assert row["prefill_tokens"] > 0 and row["question_tokens"] > 0
                key = (event, row["items"], row["questions"])
                groups.setdefault(key, []).append((row["wall_us"], row["accepted"]))
                if event == "sample":
                    for stage in ("tokenize", "prefill", "question", "reduce"):
                        key = (stage, row["items"], row["questions"])
                        groups.setdefault(key, []).append((row[f"{stage}_us"], row["accepted"]))
        counters = (directory / f"{device}-{pair}.time").read_text()
        def value(label):
            matches = re.findall(rf"^\s*(\d+)\s+{re.escape(label)}$", counters, re.MULTILINE)
            return matches[0] if matches else "unavailable"
        memory_lines.append("\t".join(map(str, (
            device, pair, value("maximum resident set size"), value("peak memory footprint"),
        ))))

    for (stage, items, questions), values in sorted(groups.items()):
        assert len(values) == pairs, (device, stage, items, questions, values)
        millis = [value / 1000 for value, _ in values]
        accepted = sum(ok for _, ok in values)
        lines.append(f"{device}\t{stage}\t{items}\t{questions}\t{pairs}\t{median(millis):.3f}"
                     f"\t{min(millis):.3f}\t{max(millis):.3f}\t{accepted}")

(directory / "latency.tsv").write_text("\n".join(lines) + "\n")
(directory / "memory.tsv").write_text("\n".join(memory_lines) + "\n")
PY
