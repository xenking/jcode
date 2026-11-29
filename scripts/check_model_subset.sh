#!/usr/bin/env bash
set -euo pipefail

# Cargo's name filter succeeds when the test itself disappears.
grep -q '^fn model_subset_filters_shared_catalog()' crates/jcode-base/src/provider/tests/catalog_memo.rs
justrust test -p jcode-base --lib model_subset
