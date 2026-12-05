#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
justrust build -p jcode --bin jcode
target_dir=$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
exec python3 -B scripts/accept_ask_multi_client.py "$target_dir/debug/jcode"
