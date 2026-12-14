#!/usr/bin/env bash
# The fork does not publish to upstream's Homebrew tap or jcode-bin on AUR.
printf '%s\n' 'Package publication is disabled: no fork-owned Homebrew tap or AUR package is configured. Use jcode rollout for the fork.' >&2
exit 1
