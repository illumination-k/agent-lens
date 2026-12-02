#!/usr/bin/env bash
# Usage: scripts/selftest.sh [profile] [format] [out-dir]
#
# Dogfooding: build agent-lens in release mode and run it over this
# repository's own sources, one `agent-lens run` per profile in
# `agent-lens.toml` (or only `profile`). Every profile has to exit 0.
set -eu

profile="${1:-}"
format="${2:-md}"
out="${3:-}"

cargo build --release --locked
bin="$(cargo metadata --format-version 1 --no-deps |
	sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')/release/agent-lens"

if [ -n "$profile" ]; then
	profiles="$profile"
else
	# The profile list comes from the config itself, so a profile added to
	# agent-lens.toml is covered without touching this script.
	profiles="$(sed -n 's/^\[profile\.\([A-Za-z0-9_-]*\)\]$/\1/p' agent-lens.toml)"
fi

if [ -n "$out" ]; then
	mkdir -p "$out"
fi
for p in $profiles; do
	echo "==> agent-lens run $p --format $format" >&2
	if [ -n "$out" ]; then
		"$bin" run "$p" --format "$format" >"$out/$p.$format"
	else
		"$bin" run "$p" --format "$format"
	fi
done
