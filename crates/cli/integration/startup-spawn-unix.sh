#!/bin/bash

set -euo pipefail

if [[ "${TEST_PLATFORM:-}" != "macos" ]]; then
	echo "Skipping as this is specific to macOS"
	exit 0
fi

# The command could be killed if it was spawned while another thread was initialising libnotify. That
# was only seen the first time that a binary runs, so use a new copy each time.
watchexec=${WATCHEXEC_BIN:-watchexec}
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT

for i in {1..100}; do
	cp "$watchexec" "$dir/watchexec-$i"
	output=$("$dir/watchexec-$i" -1 --wrap-process=session echo started 2>&1)
	rm "$dir/watchexec-$i"
	if ! grep -qx started <<<"$output"; then
		printf 'Command did not run on attempt %d; output was: %s\n' "$i" "$output" >&2
		exit 1
	fi
done
