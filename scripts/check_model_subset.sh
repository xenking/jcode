#!/usr/bin/env bash
set -euo pipefail

# Cargo's name filter succeeds when the test itself disappears.
grep -q '^fn model_subset_filters_shared_catalog()' crates/jcode-base/src/provider/tests/catalog_memo.rs
grep -q '^async fn model_subset_filters_template_catalog_for_drafts_and_swarm()' crates/jcode-app-core/src/server/coordination/workers/comm_session_tests.rs
justrust test -p jcode-base --lib model_subset
justrust test -p jcode-app-core --lib model_subset_filters_template_catalog_for_drafts_and_swarm
