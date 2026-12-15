#!/usr/bin/env sh

# docs/example-* are what the code prints now

set -eu

# shellcheck source=ci/lib.sh
. "$(dirname "$0")/lib.sh"

root=$(cd "$(dirname "$0")/.." && pwd)
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT

RUSTFLAGS="-D warnings" "$root/docs/make-examples.sh" "$dir" > /dev/null
wrong=0
for f in "$dir"/example-*; do
	name=$(basename "$f")
	if ! diff -u "$root/docs/$name" "$f"; then
		echo "docs/$name is stale. Run 'just examples' and commit the result." | complain
		wrong=1
	fi
done
exit "$wrong"
