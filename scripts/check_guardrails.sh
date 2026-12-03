#!/usr/bin/env bash
# Runs the static Quality Guardrails that need no build, the same commands CI
# runs. Anything that pushes to the primary branch calls this first, so a
# formatting or budget regression is caught before it lands, not by CI after.
#
# The crate graph limit is read from the CI workflow so there is one number.
set -uo pipefail
cd "$(dirname "$0")/.."

limit=$(sed -n 's/.*crate_graph_report\.py --max-mean \([0-9.]*\).*/\1/p' .github/workflows/ci.yml | head -1)
[ -n "$limit" ] || { echo "check_guardrails: no crate graph limit in ci.yml" >&2; exit 2; }

failed=()
run() {
  if ! "$@" >/tmp/check_guardrails.$$ 2>&1; then
    failed+=("$*")
    echo "FAIL: $*" >&2
    tail -20 /tmp/check_guardrails.$$ >&2
  fi
  rm -f /tmp/check_guardrails.$$
}

run cargo fmt --all -- --check
run python3 scripts/check_module_files.py
run python3 scripts/check_code_size_budget.py
run python3 scripts/check_test_size_budget.py
run python3 scripts/check_panic_budget.py
run python3 scripts/check_swallowed_error_budget.py
run python3 scripts/check_wildcard_reexport_budget.py
run python3 scripts/check_dependency_boundaries.py
run python3 scripts/crate_graph_report.py --max-mean "$limit"
run python3 scripts/check_private_refs.py

if [ ${#failed[@]} -gt 0 ]; then
  echo "check_guardrails: ${#failed[@]} failed" >&2
  exit 1
fi
echo "check_guardrails: ok"
