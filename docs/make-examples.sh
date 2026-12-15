#!/usr/bin/env bash
# Draws the README's example output as a terminal shows it, in colour. A test in src/run.rs
# prints each example with the real colour codes, so the pictures are what rad carry prints.
# Writes example-status and example-log, each as .txt (no colour) and .svg, into docs/, or into
# the directory given as the one argument (`just examples-check` uses a temporary one).
set -euo pipefail
# Bytes, not characters, so mawk and gawk draw the same picture in any locale
export LC_ALL=C
here=$(cd "$(dirname "$0")" && pwd)
out=${1:-$here}
mkdir -p "$out"

raw=$(mktemp)
trap 'rm -f "$raw"' EXIT
# stdout only, which carries the examples. Cargo's own messages go to stderr.
(cd "$here/.." && cargo test --locked --bins print_the_readme_examples_in_colour -- --ignored --nocapture) >"$raw"

esc=$(printf '\033')
names=$(sed -n 's/^=== \([a-z]*\)$/\1/p' "$raw" | grep -vx end)
if [ -z "$names" ]; then
  echo "the test printed no example, so there is nothing to draw" >&2
  exit 1
fi
for name in $names; do
  # The coloured lines between this example's marker and the next marker
  awk -v name="$name" '
    /^=== / { on = ($0 == "=== " name); next }
    on { print }
  ' "$raw" >"$out/example-$name.ansi"
  # Where a wrapped line goes on, so it sits under the text it belongs to
  case "$name" in status) indent=17 ;; *) indent=23 ;; esac
  sed "s/${esc}\[[0-9;]*m//g" "$out/example-$name.ansi" >"$out/example-$name.txt"
  awk -v wrap=100 -v indent="$indent" -f "$here/ansi-to-svg.awk" "$out/example-$name.ansi" >"$out/example-$name.svg"
  rm "$out/example-$name.ansi"
  echo "wrote $out/example-$name.svg"
done
