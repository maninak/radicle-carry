#!/usr/bin/env sh

# No user-facing message carries a run of spaces where a line continuation should be, and
# no file anywhere says the word the check at the end names (see there for what is read)

set -eu

# shellcheck source=ci/lib.sh
. "$(dirname "$0")/lib.sh"

# `cargo fmt` leaves the inside of a literal alone, so a hand-joined message reaches the user
# with a hole in it. A literal continued with its `\` dropped spans lines and slips past this.
# The run is three spaces, because a fake `rad` output in the tests aligns columns with two.
gap='"[^"]*[[:alnum:],.:;)!?%'"'"'"-]   +[[:alnum:]]'
# A pattern that has stopped matching reports a clean tree, so it is tried on a bad line first
if ! printf '%s\n' 'x("a node running: the run                      that took it")' \
	| grep -Eq "$gap"; then
	echo "the message check no longer catches a gap it was written for" | complain
	exit 1
fi
# The files are listed explicitly, because a `--include` that stops matching reads nothing and
# reports a clean tree
sources=$(rust_sources "no message was checked")
# `|| [ $? -eq 1 ]` accepts grep's "no match" and fails on its 2 for "could not read that
# file", which a half-applied patch causes. Never `|| true`, which passes both.
# shellcheck disable=SC2086 # the file list is split on purpose, and `rust_sources` refuses a
# tracked path with whitespace in it
gaps=$(grep -En "$gap" $sources || [ $? -eq 1 ])
if [ -n "$gaps" ]; then
	echo "$gaps" | sed 's/$/: a run of spaces in a message, so a line continuation was dropped/' | complain
	exit 1
fi


# The word for a push that rhymes with hand (written l-a-n-d here, so this file passes its own
# check) never appears in the repo, in prose, strings, comments or identifiers, because it reads
# as machine-written. Say push, or name the branch. Every file git tracks or would track is read
# whole, and CLAUDE.md too when it is there, because a global gitignore keeps it untracked.
#
# A whole word in any case, or one part of an identifier: `x_l-a-n-d`, `L-a-n-dedWithout`,
# `MAX_L-A-N-D`, `isL-a-n-ded`, with a `re` or `un` before it too. A part ends at a non-letter
# or an upper-case letter, so a word that only starts or ends with the letters, as in island or
# landscape, is not one.
word='((^|[^[:alpha:]])([Rr][Ee]|[Uu][Nn])?[Ll]|[[:lower:][:digit:]]L)[Aa][Nn][Dd]([Ss]|[Ee][Dd]|[Ii][Nn][Gg]|[Ii][Nn][Gg][Ss])?($|[^[:lower:]])'
# The one exception is Grove's vendored case list, which names a verdict with the word and is
# held byte for byte to Grove's copy, so it is not read, and the one line of src/rule.rs that
# maps that verdict. Both go when Grove renames the verdict in its own sweep.
vendored=tests/fixtures/carrier-merge-cases.vendored
allowed='^src/rule\.rs:[0-9]+:[[:space:]]*Verdict::Push => expect\("[l]and", None, None\),$'
# The lines of the files given, relative to `root`, that carry the word, as `file:line:text`.
# `LC_ALL=C` so the letter classes mean the same on every machine. `-I` skips a binary file.
word_hits() {
	root=$1
	shift
	# A failed `cd` exits 2, because its 1 would read as "no match"
	found=$(
		cd "$root" || exit 2
		LC_ALL=C grep -nHIE "$word" -- "$@" || [ $? -eq 1 ]
	)
	printf '%s\n' "$found" | grep -vE "$allowed" || [ $? -eq 1 ]
}
control_dir=$(mktemp -d)
trap 'rm -rf "$control_dir"' EXIT
# Each control is one line, put to the reader at `path`. `must` says whether the reader has to
# catch it or let it through. The word is built at run time, so this file never spells it.
control() {
	must=$1 path=$2 planted=$3
	mkdir -p "$control_dir/$(dirname "$path")"
	printf '%s\n' "$planted" > "$control_dir/$path"
	caught=$(word_hits "$control_dir" "$path")
	rm -f "$control_dir/$path"
	if [ "$must" = catch ] && [ -z "$caught" ]; then
		echo "the word check no longer catches a line it was written for: $planted" | complain
		exit 1
	fi
	if [ "$must" = allow ] && [ -n "$caught" ]; then
		echo "the word check flags a line it must allow: $planted" | complain
		exit 1
	fi
}
w=l$(printf and)
W=L${w#l}
U=$(printf '%s' "$w" | tr '[:lower:]' '[:upper:]')
for planted in "It ${w}s once a carrier writes." "${W}ed at the start of a line." "a ${W}ing" \
	"the merge ${w}ed" "two ${w}ings" "x(\"${w}\", None)" "mod ${w};" "use crate::${w}::{self, Push};" \
	"fn signed_${w}ing() {}" "enum ${W}ing {" "Push::${W}edWithoutMerge" "const MAX_${U}_TRIES: u8 = 1;" \
	"let is${W}ed = true;" "    // a ${w}ed merge" "    /// It ${w}s once." "# ${w}s here" "${w}ed() {" \
	"Verdict::${W} => expect(\"${w}\", None, None)," "it was re${w}ed" "un${w}ed"; do
	control catch README.md "$planted"
done
# The exception holds only in src/rule.rs, and only for that exact line
control catch src/run.rs "            Verdict::Push => expect(\"${w}\", None, None),"
control catch src/rule.rs "            Verdict::Push => expect(\"${w}\", None, None), // ${w}s"
for allowed_line in 'let islanded = 1;' 'the landscape' 'Highlands' 'a landmark' 'an Island' \
	'and, hand, bland'; do
	control allow README.md "$allowed_line"
done
control allow src/rule.rs "            Verdict::Push => expect(\"${w}\", None, None),"
files=$(git -c core.quotePath=false ls-files -co --exclude-standard | grep -vxF "$vendored" ||
	[ $? -eq 1 ])
if [ -z "$files" ]; then
	echo "the word check listed no files, so it checked nothing" | complain
	exit 1
fi
# A file name counts too, as the module that started this was named with the word
# The paths on stdin that carry the word
name_hits() { LC_ALL=C grep -E "$word" || [ $? -eq 1 ]; }
named=$(printf '%s\n' "$files" | name_hits)
if [ -z "$(printf '%s\n' "docs/${w}ing.txt" | name_hits)" ]; then
	echo "the word check no longer catches a file name it was written for: docs/${w}ing.txt" | complain
	exit 1
fi
if [ -f CLAUDE.md ] && ! printf '%s\n' "$files" | grep -qxF CLAUDE.md; then
	files="$files
CLAUDE.md"
fi
# Split on newlines alone, as a path may hold a space
old_ifs=$IFS
IFS='
'
# shellcheck disable=SC2086 # split on purpose, on newlines only
hits=$(word_hits . $files)
IFS=$old_ifs
# Both lists are reported before failing, so one run shows every fix
if [ -n "$named" ]; then
	echo "$named" | sed "s/\$/: a file named with \"$w\", name it for what it holds/" | complain
fi
if [ -n "$hits" ]; then
	echo "$hits" | sed "s/\$/: never write \"$w\" or a form of it, say push or name the branch/" | complain
fi
if [ -n "$named" ] || [ -n "$hits" ]; then
	exit 1
fi
