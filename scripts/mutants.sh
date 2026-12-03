#!/usr/bin/env bash
# Usage: scripts/mutants.sh <jobs> [base]
#
# Without `base`, runs cargo-mutants over the whole workspace. With `base`,
# runs it only on the Rust lines changed vs that git ref (falling back to
# origin/<base>, then HEAD~1, when the ref does not resolve locally).
set -eu

jobs="${1:-2}"
base="${2:-}"

case "$jobs" in
'' | *[!0-9]* | 0)
	echo "--jobs must be a positive integer."
	exit 1
	;;
esac

if [ -z "$base" ]; then
	exec cargo mutants --workspace --no-shuffle --jobs "$jobs"
fi

if ! git rev-parse --verify "$base" >/dev/null 2>&1; then
	if git rev-parse --verify "origin/$base" >/dev/null 2>&1; then
		base="origin/$base"
	elif git rev-parse --verify HEAD~1 >/dev/null 2>&1; then
		base="HEAD~1"
	else
		echo "Could not resolve base ref '$base' (or origin/$base) and no HEAD~1 exists."
		exit 1
	fi
fi
mkdir -p target
git diff "$base" -- '*.rs' >target/mutants-diff.patch
if [ ! -s target/mutants-diff.patch ]; then
	echo "No Rust diff for cargo-mutants (base: $base)"
	exit 0
fi
echo "Running cargo-mutants against diff base: $base"
exec cargo mutants --workspace --no-shuffle --iterate --jobs "$jobs" --in-diff target/mutants-diff.patch
