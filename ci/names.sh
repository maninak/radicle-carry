#!/usr/bin/env sh

# Three naming rules over the Rust tree, each proved able to fail before it runs

set -eu

# shellcheck source=ci/lib.sh
. "$(dirname "$0")/lib.sh"

found=0
rules=0

# Built once, so no rule can read nothing and pass while the count at the bottom says it ran.
# TODO: while src/ holds only a stub this passes on whatever is there. It starts to mean
# something once the files of the planned layout land.
sources=$(rust_sources "no name was checked")

control=$(mktemp -d)
trap 'rm -rf "$control"' EXIT

# Runs one rule over each line it must catch, then over the tree. A pattern that stopped
# matching reports a clean tree in the same words as a clean tree. Each control line is run
# alone, because one line proves only the one alternative of the regex it exercises.
enforce() {
	rule=$1
	bad=$2
	complaint=$3
	printf '%s\n' "$bad" | while IFS= read -r line; do
		[ -n "$line" ] || continue
		printf '%s\n' "$line" > "$control/control.rs"
		if [ -z "$("$rule" "$control/control.rs")" ]; then
			echo "$rule no longer catches a line it was written for, so what it reports about" \
				"this tree means nothing: $line" | complain
			echo x > "$control/failed"
		fi
	done
	if [ -e "$control/failed" ]; then
		rm -f "$control/failed"
		found=1
	fi
	hits=$("$rule" "$sources")
	if [ -n "$hits" ]; then
		printf '%s\n' "$hits" | sed "s|\$|: $complaint|" | complain
		found=1
	fi
	rules=$((rules + 1))
}

# A local named after how the value arrived, not what it holds. The four binding forms are
# `let`, a tuple, `if let`/`while let` and `for`. A closure parameter `|val|` cannot be told
# from a bitwise or without parsing.
placeholders='out|err|res|ret|val|tmp|data|thing|item|result'
rule_named_for_nothing() {
	# shellcheck disable=SC2086 # the file list is split on purpose, here and in every rule,
	# and `rust_sources` refuses a tracked path with whitespace in it
	grep -En "let ((mut )?\(?(mut )?($placeholders)( |:|=|,|\)|;)\
|\([^)]*, (mut )?($placeholders)[,)])\
|(if|while) let [A-Za-z_:]*\(+(mut )?($placeholders)[,)]\
|for (mut )?($placeholders) in " $1 || [ $? -eq 1 ]
}
enforce rule_named_for_nothing \
	'    let out = run();
    let (out, err) = pair();
    let mut tmp;
    if let Some(data) = read() {
    while let Some(item) = next() {
    for val in list {
    let res: Thing = one();
    let ret = two();
    let thing = three();
    let result = four();' \
	'a local named after how it arrived, not what it holds'

# A bool that does not read as a claim, so a call site cannot be checked by eye. `src/main.rs`
# is exempt, because the command line is declared there and each flag's field is a long flag
# scripts use.
claims='(is|are|has|have|was|were|can|should|must|will|does|did|uses|holds|needs|keeps|stops|starts|retires|assumes)'
visibility='(pub(\([^)]*\))? )?'
rule_bool_without_a_claim() {
	# shellcheck disable=SC2086 # split on purpose, see rule one
	grep -En "^[[:space:]]+${visibility}[a-z_]+: bool,$" $1 |
		grep -v '^src/main.rs:' |
		grep -vE ":[[:space:]]+${visibility}([a-z_]+_)?${claims}_" |
		grep -vE ":[[:space:]]+${visibility}[a-z_]*ed: bool,$" || [ $? -eq 1 ]
}
enforce rule_bool_without_a_claim \
	'    pub delegate: bool,
    quiet: bool,
    pub(crate) node: bool,' \
	'a bool has to read as a claim (is_, has_, was_, uses_, ...)'

# A function that reads the environment under a pure-sounding name, which no test can cover
# without setting a variable for the whole process. A constructor (`Self` in the return
# position) and a `#[test]` are exempt. The signature is collected across wrapped lines.
rule_env_reader_sounding_pure() {
	# shellcheck disable=SC2086
	for file in $1; do
		awk -v file="$file" '
			/^[[:space:]]*#\[test\]$/ { under_test = 1 }
			{
				if ($0 ~ /^[[:space:]]*(pub(\([^)]*\))? )?(const |unsafe |async )*fn [a-z_]+/) {
					match($0, /fn [a-z_]+/)
					name = substr($0, RSTART + 3, RLENGTH - 3)
					signature = $0
					is_test = under_test
					under_test = 0
					collecting = (index($0, "{") == 0 && index($0, ";") == 0)
				} else if (collecting) {
					signature = signature " " $0
					if (index($0, "{") || index($0, ";")) collecting = 0
				}
				if ($0 ~ /env::var/) {
					if (name == "") next
					if (is_test) next
					if (signature ~ /->[^{]*Self/) next
					if (name ~ /_from_env$/) next
					if (name ~ /^(read|probe|ask|require)_/) next
					printf "%s:%d: fn %s reads the environment\n", file, NR, name
				}
			}
		' "$file"
	done
}
enforce rule_env_reader_sounding_pure \
	'fn carry_dir() -> PathBuf { std::env::var("RAD_HOME").unwrap_or_default().into() }' \
	'so its name has to say so (read_, probe_, ask_, require_, _from_env)'

# A rule that never ran reports nothing, so the count of rules run is checked too
if [ "$rules" -ne 3 ]; then
	echo "the name check ran $rules of its 3 rules, so it checked less than it claims" | complain
	found=1
fi
exit "$found"
