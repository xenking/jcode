#!/usr/bin/env bash
set -euo pipefail

python3 scripts/check_no_hosted_jcode.py --test
justrust test -p jcode --test self_hosted_subscription
