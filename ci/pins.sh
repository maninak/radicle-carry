#!/usr/bin/env sh

# Facts one file owns and others repeat, checked against each other

set -eu

# shellcheck source=ci/lib.sh
. "$(dirname "$0")/lib.sh"

wrong=0
pins=0

# Whatever `grep` found, or an empty string. A missing file fails, because `|| true` would map
# "no such file" to a clean tree.
found() {
	pattern=$1
	file=$2
	if [ ! -f "$file" ]; then
		echo "$file is not there, so nothing about it was checked" | complain
		exit 1
	fi
	grep -oE "$pattern" "$file" || [ $? -eq 1 ]
}

# The `radicle` crate is pinned to one exact release, because this program drives the node's
# own code paths and a compatible-looking bump can change what a push does. A requirement
# loosened to `0.25` or `^0.25` would let `cargo update` bump it unseen, and the bump is a
# release's decision.
pins=$((pins + 1))
radicle=$(found '^radicle = .*' Cargo.toml)
if [ -z "$radicle" ]; then
	echo "Cargo.toml no longer spells the radicle dependency the way this check reads it" | complain
	exit 1
fi
if ! echo "$radicle" | grep -Eq '^radicle = "=[0-9]+\.[0-9]+\.[0-9]+"$'; then
	echo "Cargo.toml requires radicle as [$radicle], which is not one exact version like" \
		"\"=0.25.1\". The pin moves with a Radicle release, in its own commit." | complain
	wrong=1
fi

# The sentence describing `just check`, which README and CONTRIBUTING each carry.
pins=$((pins + 1))
recipe=$(found 'just check +# [^|]*' README.md)
if [ -z "$recipe" ]; then
	echo "README.md no longer shows the 'just check' line this check reads" | complain
	exit 1
fi
# Both are read out the same way, because a search for one sentence inside the other passes
# when a clause is added only to its end
if [ "$(found 'just check +# [^|]*' CONTRIBUTING.md)" != "$recipe" ]; then
	echo "README.md and CONTRIBUTING.md describe 'just check' differently, so one of them is" \
		"telling a contributor the run covers something other than what it covers" | complain
	wrong=1
fi

# The checks, in the order the `check` recipe and the workflow's test job each run them. A check
# only one side runs is broken on whichever side nobody ran.
pins=$((pins + 1))
recipe_gates=$(grep -m1 '^check:' justfile | tr ' ' '\n' | sed 's/:$//' |
	while read -r name; do
		if [ -f "ci/$name.sh" ]; then echo "$name"; fi
	done)
workflow_gates=$(found '^ *run: ci/[a-z-]+\.sh$' .github/workflows/ci.yml |
	sed 's|.*run: ci/||; s|\.sh$||')
if [ -z "$recipe_gates" ] || [ -z "$workflow_gates" ]; then
	echo "neither the justfile nor the workflow names a check this can read, so which checks" \
		"each side runs went unchecked" | complain
	exit 1
fi
if [ "$recipe_gates" != "$workflow_gates" ]; then
	echo "'just check' runs [$(echo "$recipe_gates" | tr '\n' ' ')] and the workflow runs" \
		"[$(echo "$workflow_gates" | tr '\n' ' ')]. A check only one side runs is broken" \
		"on whichever side nobody ran." | complain
	wrong=1
fi

# The Radicle releases the integration job installs, which README's install section names for
# the user, because a user who installs a version README names must get one CI tested
pins=$((pins + 1))
ci_radicle=$(found '^ *- radicle: [0-9.]+$' .github/workflows/ci.yml | sed 's/.*: //')
readme_radicle=$(found 'at Radicle [0-9]+\.[0-9]+\.[0-9]+( or [0-9]+\.[0-9]+\.[0-9]+)*' README.md |
	sed 's/at Radicle //; s/ or /\n/g')
if [ -z "$ci_radicle" ] || [ -z "$readme_radicle" ]; then
	echo "the workflow's 'radicle: <version>' or README's 'at Radicle <version>' is no longer where" \
		"this check reads it" | complain
	exit 1
fi
if [ "$ci_radicle" != "$readme_radicle" ]; then
	echo "CI tests Radicle [$(echo "$ci_radicle" | tr '\n' ' ')] and README names" \
		"[$(echo "$readme_radicle" | tr '\n' ' ')]" | complain
	wrong=1
fi

# A pin that stopped running reports nothing, so the count of pins run is checked too
if [ "$pins" -ne 4 ]; then
	echo "$pins pins ran, not the 4 this check has. One was lost rather than deleted." | complain
	wrong=1
fi
exit "$wrong"
