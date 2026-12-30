#!/usr/bin/env bash
# rad carry against local radicle-node processes: a carried merge is pushed, a newer revision or a
# stopped node stops it, a merge from a node never added or removed is never pushed, a report
# from another node pauses a node until `add` lifts it, a report made with the node down is
# acted on before anything is pushed, the retries back off, a laptop that slept pushes on
# waking, and the push problems status keeps. What a live node of the user's signed on an issue
# reaches a node that fetches only the delegates, and what a paused or reported node signed
# does not, not even through heartwood's merge push, whose Merge takes every namespace's tip as
# a parent. Every change the user's nodes sign carries its node's stamp. Every node, key and
# repo is a throwaway under one temp dir, listening on 127.0.0.1 with no bootstrap seeds and
# preferred seeds only there, so nothing reaches the network. A home restored from a backup is
# not written in while a seed of the user's has newer work of the user's, also when that seed
# announces nothing. A home that lost rad carry's own files publishes no report by itself, and
# one the user asks for waits until each seed of the user's that has the repo answered, or any
# node where none is named. A copy waits for those seeds too, and nothing counts as out before
# a seed has it. A seed that blocks a repo turns a fetch away in the words rad carry counts as
# a refusal, and rad carry tells such a preferred seed from one that is down. A seed added to
# config.json counts once the node starts again, with rad carry left running, and a home
# replaced by one with a different key stops rad carry, which writes nothing there but the log
# line that says why. A config that names no seed is logged once at start and once each time
# the node starts again.
#
# Usage: tests/two_nodes.sh <rad-carry binary> <carry_sim example binary> [scratch dir]
# Needs rad, radicle-node and git-remote-rad of a Radicle release ci.yml lists, on PATH.
set -euo pipefail

CARRY=$(realpath "$1")
SIM=$(realpath "$2")
ROOT=${3:-$(mktemp -d "${TMPDIR:-/tmp}/rad-carry-two-nodes.XXXXXX")}
mkdir -p "$ROOT"
ROOT=$(realpath "$ROOT")
BASE_PORT=${BASE_PORT:-18810}
SLEEP_SECS=${SLEEP_SECS:-150}

# The run must never see the developer's own Radicle profile, agent, node or git config. HOME and RAD_HOME
# point at paths that do not exist, so a call that forgets `as` fails here instead of
# falling back to ~/.radicle.
unset SSH_AUTH_SOCK SSH_AGENT_PID RAD_SOCKET
export HOME="$ROOT/no-home" RAD_HOME="$ROOT/no-rad-home"
export RAD_PASSPHRASE=throwaway-two-nodes
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL="$ROOT/gitconfig"
export GIT_AUTHOR_NAME=two-nodes GIT_AUTHOR_EMAIL=two-nodes@localhost
export GIT_COMMITTER_NAME=two-nodes GIT_COMMITTER_EMAIL=two-nodes@localhost
printf '[user]\n\tname = two-nodes\n\temail = two-nodes@localhost\n[commit]\n\tgpgsign = false\n[init]\n\tdefaultBranch = master\n' >"$GIT_CONFIG_GLOBAL"

# The tablet is a node of the user's, added only from case H on, and also stands in for a carrier of
# alice's that carries her newer revision
NAMES=(seed laptop phone alice observer tablet)
declare -A PORT NID PID
CARRY_PID=
FAILED=0

say() { printf '%s %s\n' "$(date +%T)" "$*"; }
fail() { say "FAIL: $*"; FAILED=1; }
as() { local name=$1; shift; RAD_HOME="$ROOT/$name" "$@"; }
ms() { date +%s%3N; }

cleanup() {
    if [ -n "$CARRY_PID" ]; then
        kill -CONT "$CARRY_PID" 2>/dev/null || true
        kill "$CARRY_PID" 2>/dev/null || true
    fi
    # The node rad carry asks seeds with outlives a rad carry killed while it asks
    for pid in $(pgrep -x radicle-node || true); do
        if tr '\0' '\n' 2>/dev/null <"/proc/$pid/environ" | grep -qxF "RAD_HOME=$ROOT/laptop/carry/ask"; then
            kill "$pid" 2>/dev/null || true
        fi
    done
    for name in "${NAMES[@]}"; do
        if [ -n "${PID[$name]:-}" ]; then
            kill -CONT "${PID[$name]}" 2>/dev/null || true
            kill "${PID[$name]}" 2>/dev/null || true
        fi
    done
}
trap cleanup EXIT

# Polls `$@` every 0.2 s for up to `$1` seconds
wait_for() {
    local secs=$1; shift
    local deadline=$(( $(date +%s) + secs ))
    until "$@" >/dev/null 2>&1; do
        [ "$(date +%s)" -ge "$deadline" ] && return 1
        sleep 0.2
    done
}

start_node() {
    local name=$1
    RAD_HOME="$ROOT/$name" setsid radicle-node >"$ROOT/$name/node.log" 2>&1 </dev/null &
    PID[$name]=$!
    wait_for 20 as "$name" rad node status || { fail "$name's node did not start"; exit 1; }
}

stop_node() {
    kill "${PID[$1]}"
    wait_for 20 bash -c "! kill -0 ${PID[$1]}"
    PID[$1]=
}

check_isolation() {
    local name pid peers
    for name in "${NAMES[@]}"; do
        pid=${PID[$name]:-}
        [ -z "$pid" ] && continue
        peers=$(ss -tnpH 2>/dev/null | grep "pid=$pid," | awk '{print $5}' || true)
        if grep -v '^$' <<<"$peers" | grep -qv '^127\.0\.0\.1:'; then
            fail "$name's node has a connection off localhost: $peers"
            exit 1
        fi
    done
}

storage() { echo "$ROOT/$1/storage/${RID#rad:}"; }
# Copies a running node's repository into a directory. Its git deletes files of its own as a fetch
# ends, and cp fails on one that goes meanwhile
copy_live() {
    for _ in 1 2 3 4 5; do
        cp -a "$(storage "$1")" "$2" && return
        rm -rf "${2:?}/${RID#rad:}"
        sleep 1
    done
    fail "could not copy the repository of $1"
    exit 1
}
ref_of() { git --git-dir "$(storage "$1")" rev-parse --verify --quiet "$2" 2>/dev/null; }
patch_ref() { echo "refs/namespaces/$1/refs/cobs/xyz.radicle.patch/$2"; }
laptop_main() { ref_of laptop "refs/namespaces/${NID[laptop]}/refs/heads/master"; }
has_ref() { [ "$(ref_of "$1" "$2")" = "$3" ]; }
has_any_ref() { ref_of "$1" "$2" >/dev/null; }
log_has() { grep -qF -- "$1" "$ROOT/laptop/carry/log"; }

# Waits for main to reach the patch commit and for rad carry's own Pushed line. The line matters
# because main advances part way through the push, and stopping rad carry there would cut the push
# off before it announces.
pushed() {
    local label=$1 secs=$2
    wait_for "$secs" bash -c "[ \"\$(git --git-dir '$(storage laptop)' rev-parse refs/namespaces/${NID[laptop]}/refs/heads/master)\" = $COMMIT ]" \
        && wait_for 30 log_has "Pushed R1 of \"patch $label\" in $RID"
}
# Read whole before grepping, as `grep -q` closing the pipe early makes the writer fail
follows_phone() { local out; out=$(as laptop rad follow 2>/dev/null); grep -qF -- "${NID[phone]}" <<<"$out"; }
status_has() { local out; out=$(as laptop "$CARRY" status); grep -qF -- "$1" <<<"$out"; }

# --- Throwaway identities and nodes --------------------------------------------------------

port=$BASE_PORT
for name in "${NAMES[@]}"; do
    port=$((port + 1))
    PORT[$name]=$port
    as "$name" rad auth --alias "two-nodes-$name" >/dev/null
    NID[$name]=$(as "$name" rad self --nid)
done
for name in "${NAMES[@]}"; do
    config="$ROOT/$name/config.json"
    if [ "$name" = seed ]; then
        connect='[]' relay='"always"' policy='{"default":"allow","scope":"all"}'
    else
        connect="[\"${NID[seed]}@127.0.0.1:${PORT[seed]}\"]" relay='"never"' policy='{"default":"block"}'
    fi
    jq --arg listen "127.0.0.1:${PORT[$name]}" --argjson connect "$connect" \
        --argjson relay "$relay" --argjson policy "$policy" \
        '.preferredSeeds = [] | .node.network = "test" | .node.listen = [$listen]
         | .node.externalAddresses = [] | .node.peers = {"type": "static"}
         | .node.connect = $connect | .node.relay = $relay | .node.seedingPolicy = $policy' \
        "$config" >"$config.tmp" && mv "$config.tmp" "$config"
done
for name in "${NAMES[@]}"; do start_node "$name"; done
sleep 2
check_isolation
say "nodes up on 127.0.0.1:$((BASE_PORT + 1))-$port, isolation checked"

# --- One repo, founded by the laptop (the user), cloned by the others ----------------------

mkdir -p "$ROOT/work/laptop"
git -C "$ROOT/work/laptop" init --quiet --initial-branch master
echo base >"$ROOT/work/laptop/README"
git -C "$ROOT/work/laptop" add README
git -C "$ROOT/work/laptop" commit --quiet -m base
(cd "$ROOT/work/laptop" && as laptop rad init --name two-nodes --description test \
    --default-branch master --public --no-confirm >/dev/null)
RID=$(cd "$ROOT/work/laptop" && as laptop rad .)
wait_for 30 test -d "$(storage seed)" || { fail "the seed never got $RID"; exit 1; }
as alice rad clone "$RID" "$ROOT/work/alice" >/dev/null
as phone rad clone "$RID" --scope all "$ROOT/work/phone" >/dev/null
as observer rad clone "$RID" "$ROOT/work/observer" >/dev/null
as tablet rad clone "$RID" --scope all "$ROOT/work/tablet" >/dev/null
say "repo $RID cloned by alice, phone and tablet (scope all) and observer (scope followed)"

# Opens a patch by alice on the user's current main, or on the commit `$2`, and waits for the
# phone to have it. Sets PATCH and COMMIT.
open_patch() {
    local label=$1 base=${2:-} main out
    main=$(laptop_main)
    wait_for 30 has_ref alice "refs/namespaces/${NID[laptop]}/refs/heads/master" "$main" \
        || { fail "alice never got the laptop's main before patch $label"; exit 1; }
    as alice git -C "$ROOT/work/alice" fetch --quiet rad
    git -C "$ROOT/work/alice" checkout --quiet -B "p-$label" "${base:-$main}"
    echo "$label" >"$ROOT/work/alice/$label"
    git -C "$ROOT/work/alice" add "$label"
    git -C "$ROOT/work/alice" commit --quiet -m "patch $label"
    COMMIT=$(git -C "$ROOT/work/alice" rev-parse HEAD)
    # Titled by its label, as a patch stacked on another's commit would take the older title
    out=$(cd "$ROOT/work/alice" && as alice git push -o patch.message="patch $label" rad "HEAD:refs/patches" 2>&1)
    PATCH=$(grep -oE 'Patch [0-9a-f]{40}' <<<"$out" | head -1 | cut -d' ' -f2)
    [ -n "$PATCH" ] || { fail "no patch id in: $out"; exit 1; }
    wait_for 30 has_any_ref phone "$(patch_ref "${NID[alice]}" "$PATCH")" \
        || { fail "the phone never got patch $label"; exit 1; }
}

# Signs a Merge of the patch's first revision with the test identity's private key, stamped by node `$2` (the
# phone by default), and publishes it in that node's namespace, as phone Grove does. Sets TIP.
carry_merge() {
    local label=$1 by=${2:-phone} scratch="$ROOT/sim/$1"
    mkdir -p "$scratch"
    copy_live "$by" "$scratch/"
    TIP=$(CARRY_SIM_STAMP_HOME="$ROOT/$by" as laptop "$SIM" sign "$RID" "$PATCH" "$PATCH" "$COMMIT" "$scratch")
    as "$by" "$SIM" publish "$RID" "$PATCH" "$TIP" "$scratch"
}

issue_ref() { echo "refs/namespaces/$1/refs/cobs/xyz.radicle.issue/$2"; }

# Opens an issue with the test identity's private key, stamped by node `$2` (the phone by
# default), and publishes it in that node's namespace, as phone Grove does. Sets ISSUE. The first
# one after a restart of the seed or the laptop can take minutes to arrive, as the node may learn
# only while it announces that its connection is gone, and it reconnects on a growing backoff.
carry_issue() {
    local label=$1 by=${2:-phone} scratch="$ROOT/sim/issue-$1"
    mkdir -p "$scratch"
    copy_live "$by" "$scratch/"
    ISSUE=$(CARRY_SIM_STAMP_HOME="$ROOT/$by" as laptop "$SIM" issue "$RID" "issue $label" "$scratch")
    as "$by" "$SIM" publish-issue "$RID" "$ISSUE" "$ISSUE" "$scratch"
}

laptop_has_merge() { has_ref laptop "$(patch_ref "${NID[${1:-phone}]}" "$PATCH")" "$TIP"; }
# The laptop's node finished the fetch that brought what the phone last published. It writes the
# refs, then the patches they touch to its cache, then the signed refs to node.db, so this last
# write says the cache is done. The node may keep node.db locked for a moment, so wait it out
laptop_fetched_phone() {
    local sigrefs
    sigrefs=$(ref_of phone "refs/namespaces/${NID[phone]}/refs/rad/sigrefs") || return 1
    [ "$(sqlite3 -cmd ".timeout 10000" "$ROOT/laptop/node/node.db" \
        "select oid from refs where repo = '$RID' and namespace = '${NID[phone]}' and ref = 'refs/rad/sigrefs'")" = "$sigrefs" ]
}
status_lacks() { ! status_has "$1"; }

# The node rad carry asks seeds with keeps its log here, as rad carry deletes that node's own
mkdir -p "$ROOT/ask-bin"
printf '#!/usr/bin/env bash\nexec %q --log-level debug "$@" >>%q 2>&1\n' \
    "$(command -v radicle-node)" "$ROOT/ask.log" >"$ROOT/ask-bin/radicle-node"
chmod +x "$ROOT/ask-bin/radicle-node"

start_carry() {
    PATH="$ROOT/ask-bin:$PATH" RAD_HOME="$ROOT/laptop" "$CARRY" run >>"$ROOT/carry.out" 2>&1 &
    CARRY_PID=$!
}

stop_carry() {
    kill "$CARRY_PID"
    wait "$CARRY_PID" 2>/dev/null || true
    CARRY_PID=
}

# --- alice's first patch, merged at the laptop manually ---------------------------------------
# It is marked as merged, and A shows that this alone does not make alice a known author

open_patch m
wait_for 30 has_any_ref laptop "$(patch_ref "${NID[alice]}" "$PATCH")" \
    || { fail "the laptop never got patch m"; exit 1; }
git -C "$ROOT/work/laptop" fetch --quiet "$(storage laptop)" \
    "refs/namespaces/${NID[alice]}/refs/heads/patches/$PATCH"
git -C "$ROOT/work/laptop" merge --quiet --ff-only FETCH_HEAD
(cd "$ROOT/work/laptop" && as laptop git push --quiet rad master)
wait_for 30 bash -c "RAD_HOME='$ROOT/laptop' rad patch show $PATCH --repo $RID 2>/dev/null | grep -qi merged" \
    || { fail "the laptop's own push did not mark patch m merged"; exit 1; }

# --- A private repo that never left the laptop, there from the first start ------------------

mkdir -p "$ROOT/work/private"
git -C "$ROOT/work/private" init -q --initial-branch master
git -C "$ROOT/work/private" commit -q --allow-empty -m private
(cd "$ROOT/work/private" && as laptop rad init --name private --description private \
    --default-branch master --private --no-confirm >/dev/null 2>&1) || fail "private: rad init failed"
PRIVATE=$(cd "$ROOT/work/private" && as laptop rad .)

# --- add ------------------------------------------------------------------------------------

as laptop "$CARRY" add "${NID[phone]}" --name phone >/dev/null
follows_phone || fail "add did not follow the phone"
jq -e '.carriers[0].followedBefore == false' "$ROOT/laptop/carry/config.json" >/dev/null \
    || fail "add did not record followedBefore false"
start_carry
# It stops every push until the user does what status says, and then A's merge must go out
wait_for 60 status_has "run \`rad unseed $PRIVATE\`" \
    || fail "private: status does not name the repo and the command: $(as laptop "$CARRY" status)"

# A's merge arrives while the scope and that repo both stop every push. Its author's day must
# not start behind them, as it could then be over with nobody shown that it ran
open_patch u
U_PATCH=$PATCH
open_patch a "$COMMIT"
wait_for 60 has_any_ref laptop "$(patch_ref "${NID[alice]}" "$PATCH")" \
    || fail "A: the laptop never got patch a"
as laptop rad seed "$RID" --scope followed >/dev/null
carry_merge a
# The service judged the merge, as status judges storage itself before that
no_day_runs() { jq -e '(.merges | length > 0) and .waitingSince == {}' "$ROOT/laptop/carry/status.json" >/dev/null; }
wait_for 60 status_has "rad seed $RID --scope all" \
    || fail "A: status does not name the scope first: $(as laptop "$CARRY" status)"
wait_for 60 jq -e '.merges | length > 0' "$ROOT/laptop/carry/status.json" >/dev/null
no_day_runs || fail "A: the day started while the merge waited on the scope"
as laptop rad seed "$RID" --scope all >/dev/null
# Judged again on its backoff, 30 s and then 60 s
wait_for 120 status_has "Not pushed until rad carry has read the reports" \
    || fail "A: status does not name the unread repository: $(as laptop "$CARRY" status)"
no_day_runs || fail "A: the day started before every report was read"
say "A: the day waits for the scope and for the reports"

as laptop rad unseed "$PRIVATE" >/dev/null || fail "private: rad unseed failed"
wait_for 180 log_has "Read the reports in every repository, so pushes can go ahead" \
    || { fail "private: pushes still wait after rad unseed"; exit 1; }
say "private: status named the repo no other node has, and rad unseed ended the wait"

# --- A: a carried merge is pushed ------------------------------------------

# U is an unrelated open patch whose head the push brings into main, which the push marks merged
wait_for 60 status_has "no record of pushing this author's code" \
    || fail "A: alice's first code does not wait: $(as laptop "$CARRY" status)"
[ "$(laptop_main)" = "$COMMIT" ] && fail "A: alice's first code was pushed with no second node and no day"
# The day passes 30 s after a restart, by the only clock the wait reads, and nothing but that
# clock wakes the merge. No later case waits for alice again
stop_carry
jq --argjson since "$(($(date +%s) - 86400 + 30))" '.waitingSince |= map_values($since)' \
    "$ROOT/laptop/carry/status.json" >"$ROOT/aged.json"
mv "$ROOT/aged.json" "$ROOT/laptop/carry/status.json"
t0=$(($(ms) + 30000))
start_carry
if wait_for 150 bash -c "[ \"\$(git --git-dir '$(storage laptop)' rev-parse refs/namespaces/${NID[laptop]}/refs/heads/master)\" = $COMMIT ]"; then
    t1=$(ms)
    say "A: pushed on the laptop $((t1 - t0)) ms after its day was over"
else
    fail "A: the carried merge was not pushed"
fi
wait_for 30 log_has "Pushed R1 of \"patch a\" in $RID from phone (node ${NID[phone]: -8})" || fail "A: no Pushed line in the log"
log_has "no Merge signed with your Radicle CLI's private key" && fail "A: the push wrote no Merge"
if wait_for 60 bash -c "RAD_HOME='$ROOT/observer' rad patch show $PATCH --repo $RID 2>/dev/null | grep -qi merged"; then
    say "A: the scope-followed observer reads merged $(( $(ms) - t0 )) ms after its day was over"
else
    fail "A: the observer's rad patch show never read merged"
fi
wait_for 30 has_ref observer refs/heads/master "$COMMIT" || fail "A: the observer's canonical main did not advance"
wait_for 30 bash -c "RAD_HOME='$ROOT/laptop' rad patch show $U_PATCH --repo $RID 2>/dev/null | grep -qi merged" \
    || fail "A: the unrelated patch whose head main now has was not marked merged"
say "A: idle rad carry resident memory $(ps -o rss= -p "$CARRY_PID" | tr -d ' ') KiB"

# --- I: an issue opened on the phone reaches a node that fetches only the delegates ---------

carry_issue i
t0=$(ms)
if wait_for 60 has_ref laptop "$(issue_ref "${NID[laptop]}" "$ISSUE")" "$ISSUE"; then
    say "I: copied into the laptop's namespace $(( $(ms) - t0 )) ms after the phone published"
else
    fail "I: the phone's issue was not copied into the laptop's namespace"
fi
wait_for 30 log_has "Copied what phone (node ${NID[phone]: -8}) signed on issue \"issue i\" in $RID into your namespace" \
    || fail "I: no Copied line in the log"
has_any_ref observer "$(issue_ref "${NID[phone]}" "$ISSUE")" \
    && fail "I: the observer fetched the phone's namespace, so the case shows nothing"
if wait_for 60 has_ref observer "$(issue_ref "${NID[laptop]}" "$ISSUE")" "$ISSUE"; then
    say "I: the scope-followed observer has the issue $(( $(ms) - t0 )) ms after the phone published"
else
    fail "I: the scope-followed observer never got the phone's issue"
fi
wait_for 30 bash -c "RAD_HOME='$ROOT/observer' rad issue show $ISSUE --repo $RID >/dev/null 2>&1" \
    || fail "I: the observer's rad issue show cannot read the phone's issue"

# As Radicle 1.10.3 and an older Grove sign, which the `radicle` crate counts only once the
# user's own namespace has it
CARRY_SIM_TREE_ONLY=1 carry_issue i-old
wait_for 60 has_ref laptop "$(issue_ref "${NID[laptop]}" "$ISSUE")" "$ISSUE" \
    || fail "I: an issue signed the way of Radicle 1.10.3 was not copied"

# --- B: a newer revision only the fetch before the push brings refuses --------

stop_carry
open_patch b
carry_merge b
wait_for 30 laptop_has_merge || { fail "B: the laptop never got the phone's merge"; exit 1; }
before_r2=$(ref_of laptop "$(patch_ref "${NID[alice]}" "$PATCH")")
echo b2 >"$ROOT/work/alice/b"
git -C "$ROOT/work/alice" commit --quiet -am "patch b, revision 2"
(cd "$ROOT/work/alice" && as alice git push --quiet -o no-sync -o patch.message="revision 2" \
    -f rad "HEAD:refs/heads/patches/$PATCH")
# R2 reaches the seed's storage by a plain git fetch, so no node announces it and the laptop's
# node hears nothing. Only rad carry's own fetch before the push can bring it to the laptop.
git --git-dir "$(storage seed)" fetch --quiet "$(storage alice)" \
    "+refs/namespaces/${NID[alice]}/*:refs/namespaces/${NID[alice]}/*"
main_b=$(laptop_main)
sleep 3
if [ "$(ref_of seed "$(patch_ref "${NID[alice]}" "$PATCH")")" = "$before_r2" ]; then
    fail "B: the seed did not get R2, so the case is not set up"
    start_carry
elif [ "$(ref_of laptop "$(patch_ref "${NID[alice]}" "$PATCH")")" != "$before_r2" ]; then
    fail "B: the laptop got R2 before rad carry ran, so the fetch before the push is not what refuses"
    start_carry
else
    start_carry
    wait_for 60 log_has "R1 of \"patch b\" in $RID from phone (node ${NID[phone]: -8}): won't be pushed (newer-revision)" \
        || fail "B: rad carry did not refuse the merge of R1 after its fetch brought R2"
    [ "$(laptop_main)" = "$main_b" ] || fail "B: main advanced to the older revision"
    say "B: the fetch before the push brought R2 and R1's merge was refused"
fi

# --- B2: a newer revision only another node's namespace has refuses ------

stop_carry
open_patch r
carry_merge r
wait_for 30 laptop_has_merge || { fail "B2: the laptop never got the phone's merge"; exit 1; }
wait_for 30 has_any_ref tablet "$(patch_ref "${NID[alice]}" "$PATCH")" \
    || { fail "B2: the tablet never got patch r"; exit 1; }
main_r=$(laptop_main)
echo r3 >"$ROOT/work/alice/r"
git -C "$ROOT/work/alice" commit --quiet -am "patch r, a newer revision"
scratch="$ROOT/sim/r-revise"
mkdir -p "$scratch"
copy_live tablet "$scratch/"
git --git-dir "$scratch/${RID#rad:}" fetch --quiet "$ROOT/work/alice" \
    "HEAD:refs/namespaces/${NID[alice]}/refs/heads/r-newer"
newer=$(as alice "$SIM" revise "$RID" "$PATCH" "$main_r" \
    "$(git -C "$ROOT/work/alice" rev-parse HEAD)" "$scratch")
# The tablet stands in for alice's own carrier: an alice-signed newer revision that lives only
# in a namespace other than alice's (a newer revision from her carrier namespace)
as tablet "$SIM" publish "$RID" "$PATCH" "$newer" "$scratch"
wait_for 60 has_ref laptop "$(patch_ref "${NID[tablet]}" "$PATCH")" "$newer" \
    || { fail "B2: the laptop never got the newer revision"; exit 1; }
start_carry
wait_for 60 log_has "R1 of \"patch r\" in $RID from phone (node ${NID[phone]: -8}): won't be pushed (newer-revision)" \
    || fail "B2: rad carry did not refuse R1's merge with a newer revision in the tablet's namespace"
[ "$(laptop_main)" = "$main_r" ] || fail "B2: main advanced to the older revision"

# --- C: scope followed waits, and the backoff pushes it once scope is all --------

as laptop rad seed "$RID" --scope followed >/dev/null
open_patch c
main_c=$(laptop_main)
# Signed as Radicle 1.10.3 and an older Grove sign
CARRY_SIM_TREE_ONLY=1 carry_merge c
wait_for 60 log_has "R1 of \"patch c\" in $RID from phone (node ${NID[phone]: -8}): The Radicle CLI's node seeds" \
    || fail "C: no scope message in the log"
[ "$(laptop_main)" = "$main_c" ] || fail "C: a merge was pushed in a scope-followed repo"
# Status is written at the end of the pass, so it can trail the log line by a moment
wait_for 10 status_has "rad seed $RID --scope all" || fail "C: status does not name rad seed"
as laptop rad seed "$RID" --scope all >/dev/null
t0=$(ms)
if pushed c 150; then
    say "C: waited in scope followed, pushed $(( $(ms) - t0 )) ms after scope all"
else
    fail "C: the merge was not pushed once the scope was all"
fi

# --- D: nothing is written while the node is stopped ------------------------

stop_carry
open_patch d
carry_merge d
wait_for 30 laptop_has_merge || { fail "D: the laptop never got the phone's merge"; exit 1; }
main_d=$(laptop_main)
stop_node laptop
start_carry
wait_for 30 bash -c "grep -c 'Not writing: the Radicle CLI' '$ROOT/laptop/carry/log' | grep -qv '^0$'" \
    || fail "D: no error line with the node stopped"
sleep 5
[ "$(laptop_main)" = "$main_d" ] || fail "D: main advanced while the node was stopped"
status_has "The Radicle CLI's node is stopped" || fail "D: status does not say the node is not running"
start_node laptop
check_isolation
# A restarted node can take minutes to reconnect, as the seed resets its connection until the
# old session times out, and heartwood retries on its own growing backoff
t0=$(ms)
if pushed d 300; then
    say "D: wrote nothing while the node was stopped, pushed $(( $(ms) - t0 )) ms after it started"
else
    fail "D: the merge was not pushed once the node ran again"
fi

# --- D2: the laptop sleeps through the merge and pushes it on waking --------------------------

open_patch w
kill -STOP "${PID[laptop]}" "$CARRY_PID"
carry_merge w
sleep "$SLEEP_SECS"
kill -CONT "${PID[laptop]}" "$CARRY_PID"
t0=$(ms)
if pushed w 300; then
    say "D2: after ${SLEEP_SECS} s asleep, pushed $(( $(ms) - t0 )) ms after waking"
else
    fail "D2: the merge signed during the sleep was not pushed after waking"
fi

# --- F: with the key out of reach the retries back off -------------------------------

stop_carry
open_patch k
carry_merge k
wait_for 30 laptop_has_merge || { fail "F: the laptop never got the phone's merge"; exit 1; }
main_k=$(laptop_main)
RAD_PASSPHRASE=not-the-passphrase start_carry
if wait_for 60 log_has "R1 of \"patch k\" in $RID from phone (node ${NID[phone]: -8}): waiting for your Radicle CLI's private key"; then
    fetches=$(grep -c 'Received command Fetch(' "$ROOT/laptop/node.log" || true)
    sleep 75
    fetches=$(( $(grep -c 'Received command Fetch(' "$ROOT/laptop/node.log" || true) - fetches ))
    # The backoff steps are 30 s then 60 s, so 75 s have at most two retries
    [ "$fetches" -le 2 ] || fail "F: $fetches fetches in 75 s while waiting for your Radicle CLI's private key"
    say "F: $fetches fetches in 75 s while waiting for your Radicle CLI's private key"
else
    fail "F: no key wait line with the wrong passphrase"
fi
[ "$(laptop_main)" = "$main_k" ] || fail "F: main advanced with your Radicle CLI's private key out of reach"
stop_carry
start_carry
pushed k 60 || fail "F: the merge was not pushed once your Radicle CLI's private key was reachable"

# --- G: a push that wrote no Merge stays in status across a restart -----------------------

stop_carry
open_patch g
# The node caches a fetch's patches only after writing its refs, so a delete as soon as the
# merge shows can come first and be undone. It fetches one repo at a time, so once the fetch
# that brought the merge is done, so is the one that brought alice's patch
wait_for 30 has_any_ref laptop "$(patch_ref "${NID[alice]}" "$PATCH")" \
    || { fail "G: the laptop never got patch g"; exit 1; }
carry_merge g
wait_for 30 laptop_has_merge || { fail "G: the laptop never got the phone's merge"; exit 1; }
wait_for 30 laptop_fetched_phone || { fail "G: the laptop's node never finished fetching the merge"; exit 1; }
# The push marks merged only the patches heartwood's cache lists as open
# The node may keep the cache locked for a moment, so wait it out
sqlite3 -cmd ".timeout 10000" "$ROOT/laptop/cobs/cache.db" "delete from patches where id = '$PATCH'"
start_carry
wait_for 60 log_has "R1 of \"patch g\" in $RID from phone (node ${NID[phone]: -8}): the master branch advanced to the revision's head but no Merge" \
    || fail "G: no error for a push that wrote no Merge"
stop_carry
start_carry
wait_for 30 status_has "R1 \"patch g\" from phone. The master branch advanced" \
    || fail "G: status dropped the push problem after a restart"

# --- E0: a never-added node's merge is never pushed, even once an added carrier writes on top ---

open_patch f
main_f=$(laptop_main)
carry_merge f tablet
wait_for 60 laptop_has_merge tablet || { fail "E0: the laptop never got the tablet's merge"; exit 1; }
wait_for 30 status_has "If node ${NID[tablet]} is yours, add it" \
    || fail "E0: status does not show the merge from a node that was not added"
[ "$(laptop_main)" = "$main_f" ] || fail "E0: a never-added node's merge was pushed on its own"
status_has "R1 \"patch g\"" || fail "E0: status dropped G's problem before a clean push"
wait_for 60 has_ref phone "$(patch_ref "${NID[tablet]}" "$PATCH")" "$TIP" \
    || { fail "E0: the phone never got the tablet's merge"; exit 1; }
scratch="$ROOT/sim/f-comment"
mkdir -p "$scratch"
copy_live phone "$scratch/"
TIP=$(CARRY_SIM_STAMP_HOME="$ROOT/phone" as phone "$SIM" comment "$RID" "$PATCH" "$PATCH" "$scratch")
as phone "$SIM" publish "$RID" "$PATCH" "$TIP" "$scratch"
wait_for 60 has_ref laptop "$(patch_ref "${NID[phone]}" "$PATCH")" "$TIP" \
    || fail "E0: the laptop never got the phone's comment, so the case is not set up"
sleep 10
[ "$(laptop_main)" = "$main_f" ] || fail "E0: an added carrier's comment let a never-added node's merge through"

# --- E: a removed carrier's merge is never pushed, nor once it is added again ---------------

as laptop "$CARRY" rm "${NID[phone]}" >/dev/null
follows_phone && fail "E: rm left the follow add made"
open_patch e
main_e=$(laptop_main)
carry_merge e
wait_for 60 laptop_has_merge || fail "E: the laptop never got the phone's merge, so the case is not set up"
# A removed node has no name any more, so the log names it by its Node ID
wait_for 30 log_has "R1 of \"patch e\" in $RID from node ${NID[phone]: -8}: won't be pushed (removed-carrier)" \
    || fail "E: no refusal of a removed carrier's merge"
[ "$(laptop_main)" = "$main_e" ] || fail "E: a removed carrier's merge was pushed"
out=$(as laptop "$CARRY" add "${NID[phone]}" --name phone)
grep -qF "Set aside" <<<"$out" || fail "E: add did not say it set aside what the node signed while removed: $out"
grep -qF "patch ${PATCH:0:7}" <<<"$out" || fail "E: add did not list patch e among what it set aside: $out"
jq -e --arg key "$RID/$PATCH/" --arg node "${NID[phone]}" \
    'any(.refused[]; startswith($key) and endswith($node))' "$ROOT/laptop/carry/config.json" >/dev/null \
    || fail "E: the set-aside merge is not recorded"
sleep 10
[ "$(laptop_main)" = "$main_e" ] || fail "E: adding the node again pushed what it signed while removed"

# --- H: another node's report pauses the phone before anything is pushed, and add lifts it --

# The tablet merges again at the end of H. Added now, it pushes the merge F left waiting first,
# so patch h opens on that master and the tablet's merge of it is a fast-forward.
as laptop "$CARRY" add "${NID[tablet]}" --name tablet >/dev/null
wait_for 120 log_has "Pushed R1 of \"patch f\" in $RID" \
    || { fail "H: adding the tablet did not push the merge F left waiting"; exit 1; }
wait_for 30 status_lacks "R1 \"patch g\"" || fail "H: the push of F's merge did not clear G's problem"
stop_carry
open_patch h
carry_merge h
wait_for 30 laptop_has_merge || { fail "H: the laptop never got the phone's merge"; exit 1; }
main_h=$(laptop_main)
scratch="$ROOT/sim/h-report"
mkdir -p "$scratch"
copy_live tablet "$scratch/"
# The tablet is a node of the user's, so it signs the report with the test identity's private
# key
tablet_report=$(as laptop "$SIM" report "$RID" "${NID[tablet]}" "${NID[phone]}" "$scratch")
as tablet "$SIM" publish-report "$RID" "${NID[phone]}" "$tablet_report" "$scratch"
tablet_report_ref="refs/namespaces/${NID[tablet]}/refs/carry/reports/${NID[phone]}"
wait_for 60 has_ref laptop "$tablet_report_ref" "$tablet_report" \
    || { fail "H: the laptop never got the report"; exit 1; }
# Published while rad carry was off, so its first pass must read it before it pushes
start_carry
wait_for 60 log_has "Paused phone (node ${NID[phone]: -8}): node ${NID[tablet]} asked for the pause in $RID" \
    || fail "H: the report did not pause the phone"
wait_for 30 log_has "R1 of \"patch h\" in $RID from phone (node ${NID[phone]: -8}): waiting, as node ${NID[phone]} is paused" \
    || fail "H: the paused phone's merge does not wait"
[ "$(laptop_main)" = "$main_h" ] || fail "H: a paused node's merge was pushed"
log_has "Pushed R1 of \"patch h\"" && fail "H: the merge was pushed before the report was read"
status_has "Paused phone." || fail "H: status does not show the pause"
carry_issue h
wait_for 60 has_ref laptop "$(issue_ref "${NID[phone]}" "$ISSUE")" "$ISSUE" \
    || fail "H: the laptop never got the paused phone's issue, so the case is not set up"
wait_for 30 log_has "on issue $ISSUE is not copied: node ${NID[phone]} is paused" \
    || fail "H: the copy step did not say it keeps out the paused phone's issue"
has_any_ref laptop "$(issue_ref "${NID[laptop]}" "$ISSUE")" \
    && fail "H: the paused phone's issue was copied into the laptop's namespace"
H_ISSUE=$ISSUE
# Archived while add runs and reopened after, so a Merge on a closed patch is set aside too
as laptop rad patch archive "$PATCH" --repo "$RID" --no-announce -q
out=$(as laptop "$CARRY" add "${NID[phone]}")
grep -qF "phone is no longer paused." <<<"$out" || fail "H: add did not lift the pause: $out"
jq -e --arg key "$RID/$PATCH/" --arg node "${NID[phone]}" \
    'any(.refused[]; startswith($key) and endswith($node))' "$ROOT/laptop/carry/config.json" >/dev/null \
    || fail "H: the merge signed while paused on a patch archived then is not set aside"
as laptop rad patch archive "$PATCH" --repo "$RID" --undo --no-announce -q
# The service sees the config `add` wrote by its next heartbeat at the latest
wait_for 90 log_has "R1 of \"patch h\" in $RID from phone (node ${NID[phone]: -8}): won't be pushed (set-aside)" \
    || fail "H: the set-aside merge is not refused"
[ "$(laptop_main)" = "$main_h" ] || fail "H: lifting the pause pushed what it signed while paused"
# Unlike a merge, an issue the phone opened while paused is copied once the pause is lifted
wait_for 60 has_ref laptop "$(issue_ref "${NID[laptop]}" "$H_ISSUE")" "$H_ISSUE" \
    || fail "H: the issue the phone opened while paused was not copied once the pause was lifted"
jq -e '.paused == []' "$ROOT/laptop/carry/config.json" >/dev/null \
    || fail "H: the answered report paused the phone again"
# The same Merge from the phone again is the set-aside one, so it takes another node of the user's
carry_merge h-again
sleep 10
[ "$(laptop_main)" = "$main_h" ] || fail "H: the set-aside merge, made again on the same node, was pushed"
carry_merge h-tablet tablet
pushed h 120 || fail "H: merging again from another node after the lift was not pushed"

# --- R: a report made with the node down is acted on before anything is pushed --------------
# The tablet's merge waits beside the phone's, so the order of the block, the report and the
# first push after the start shows

stop_carry
open_patch s
carry_merge s
wait_for 30 laptop_has_merge || { fail "R: the laptop never got the phone's merge"; exit 1; }
S_COMMIT=$COMMIT
open_patch t
carry_merge t tablet
wait_for 30 laptop_has_merge tablet || { fail "R: the laptop never got the tablet's merge"; exit 1; }
T_PATCH=$PATCH
T_COMMIT=$COMMIT
carry_issue r
wait_for 60 has_ref laptop "$(issue_ref "${NID[phone]}" "$ISSUE")" "$ISSUE" \
    || fail "R: the laptop never got the phone's issue, so the case is not set up"
R_ISSUE=$ISSUE
# The phone, reported next, deletes a comment the tablet wrote on patch q, which the tablet
# merges after the report. heartwood's push of that merge writes a Merge whose parents are every
# namespace's tip of q, the phone's deletion among them
open_patch q "$T_COMMIT"
Q_PATCH=$PATCH
Q_COMMIT=$COMMIT
wait_for 30 has_any_ref tablet "$(patch_ref "${NID[alice]}" "$Q_PATCH")" \
    || { fail "R: the tablet never got patch q"; exit 1; }
scratch="$ROOT/sim/q-comment"
mkdir -p "$scratch"
copy_live tablet "$scratch/"
Q_COMMENT=$(CARRY_SIM_STAMP_HOME="$ROOT/tablet" as laptop "$SIM" comment "$RID" "$Q_PATCH" "$Q_PATCH" "$scratch")
as tablet "$SIM" publish "$RID" "$Q_PATCH" "$Q_COMMENT" "$scratch"
wait_for 60 has_ref phone "$(patch_ref "${NID[tablet]}" "$Q_PATCH")" "$Q_COMMENT" \
    || { fail "R: the phone never got the tablet's comment on q"; exit 1; }
scratch="$ROOT/sim/q-redact"
mkdir -p "$scratch"
copy_live phone "$scratch/"
Q_REDACT=$(CARRY_SIM_STAMP_HOME="$ROOT/phone" as laptop "$SIM" redact "$RID" "$Q_PATCH" "$Q_PATCH" "$Q_COMMENT" "$scratch")
as phone "$SIM" publish "$RID" "$Q_PATCH" "$Q_REDACT" "$scratch"
wait_for 60 has_ref laptop "$(patch_ref "${NID[phone]}" "$Q_PATCH")" "$Q_REDACT" \
    || { fail "R: the laptop never got the phone's deletion on q"; exit 1; }
PATCH=$T_PATCH
COMMIT=$T_COMMIT
stop_node laptop
config_before=$(sha256sum <"$ROOT/laptop/carry/config.json")
as laptop "$CARRY" report "${NID[phone]}" </dev/null >/dev/null 2>&1 \
    && fail "R: report ran without the node's name typed"
as laptop "$CARRY" report phone --confirm phonee >/dev/null 2>&1 \
    && fail "R: report ran with the wrong name typed"
[ "$(sha256sum <"$ROOT/laptop/carry/config.json")" = "$config_before" ] \
    || fail "R: a refused report changed the config"
# Exit 3, as the phone's namespace has changes signed as the user that the laptop's lacks
code=0
out=$(as laptop "$CARRY" report phone --confirm phone) || code=$?
[ "$code" = 3 ] || fail "R: report with the node down exited $code, not 3: $out"
grep -qF "Patch ${Q_PATCH:0:7} \"patch q\"" <<<"$out" \
    || fail "R: report does not list patch q, where the phone signed a change as the user: $out"
grep -qF "Queued to run when the Radicle CLI's node starts" <<<"$out" || fail "R: report did not queue its acts: $out"
start_node laptop
check_isolation
start_carry
pushed t 300 || fail "R: the tablet's merge was not pushed after the report"
line_of() { grep -nF -- "$1" "$ROOT/laptop/carry/log" | tail -1 | cut -d: -f1; }
blocked=$(line_of "Blocked node ${NID[phone]}")
pushing=$(line_of "Pushing R1 of \"patch t\"")
if [ -z "$blocked" ] || [ -z "$pushing" ]; then
    fail "R: missing a line: blocked '$blocked', pushing '$pushing'"
elif [ "$blocked" -gt "$pushing" ]; then
    fail "R: a push started before the queued block ran"
fi
wait_for 30 log_has "R1 of \"patch s\" in $RID from phone (node ${NID[phone]: -8}): won't be pushed (reported-carrier)" \
    || fail "R: the reported node's merge is not refused"
git --git-dir "$(storage laptop)" merge-base --is-ancestor "$S_COMMIT" \
    "refs/namespaces/${NID[laptop]}/refs/heads/master" \
    && fail "R: a reported node's merge was pushed"
report_ref="refs/namespaces/${NID[laptop]}/refs/carry/reports/${NID[phone]}"
# The service tries once a minute
wait_for 90 has_any_ref observer "$report_ref" \
    || fail "R: the final report never reached another node"
as laptop "$CARRY" add "${NID[phone]}" >/dev/null 2>&1 && fail "R: add took back a reported node"
wait_for 30 log_has "on issue $R_ISSUE is not copied: node ${NID[phone]} was reported" \
    || fail "R: the copy step did not say it keeps out the reported phone's issue"
has_any_ref laptop "$(issue_ref "${NID[laptop]}" "$R_ISSUE")" \
    && fail "R: the reported phone's issue was copied into the laptop's namespace"
PATCH=$Q_PATCH
COMMIT=$Q_COMMIT
carry_merge q tablet
wait_for 30 laptop_has_merge tablet || { fail "R: the laptop never got the tablet's merge of q"; exit 1; }
q_waits="R1 of \"patch q\" in $RID from tablet (node ${NID[tablet]: -8}): waits. Pushing it would also publish as yours, on patch ${Q_PATCH:0:7}, a change of yours from phone, which you reported (${Q_REDACT:0:7})"
q_settled() { log_has "$q_waits" || log_has "Pushed R1 of \"patch q\" in $RID"; }
wait_for 120 q_settled || fail "R: the tablet's merge of q neither waited nor was pushed"
git --git-dir "$(storage laptop)" merge-base --is-ancestor "$Q_REDACT" \
    "$(patch_ref "${NID[laptop]}" "$Q_PATCH")" 2>/dev/null \
    && fail "R: a merge push published the reported phone's deletion as the user's"
log_has "$q_waits" || fail "R: the merge of q does not wait with what pushing it would publish"
wait_for 90 status_has "a change of yours from phone, which you reported (${Q_REDACT:0:7})" \
    || fail "R: status does not show what pushing the merge of q would publish"

# --- S: a seed that blocks a repo turns the fetch away in the words rad carry counts ---------
# src/node.rs matches heartwood's reason byte for byte, and a reworded reason would make a seed
# that dropped a repo wait for good, so this checks the pinned release against the one copy
# there
REFUSED=$(sed -n 's/^pub const REFUSED: &str = "\(.*\)";$/\1/p' "$(dirname "$0")/../src/node.rs")
[ -n "$REFUSED" ] || { fail "S: no REFUSED constant in src/node.rs"; exit 1; }
mkdir -p "$ROOT/work/dropped"
git -C "$ROOT/work/dropped" init -q
git -C "$ROOT/work/dropped" commit -q --allow-empty -m dropped
(cd "$ROOT/work/dropped" && as laptop rad init --name dropped --description dropped \
    --default-branch master --public --no-confirm >/dev/null 2>&1) || fail "S: rad init failed"
DROPPED=$(cd "$ROOT/work/dropped" && as laptop rad .)
wait_for 30 test -d "$ROOT/seed/storage/${DROPPED#rad:}" || fail "S: the seed never fetched it"
as seed rad block "$DROPPED" >/dev/null
S_OUT=$(as laptop rad sync --fetch --seed "${NID[seed]}" "$DROPPED" --timeout 10sec 2>&1 || true)
grep -qF -- "${NID[seed]}: $REFUSED" <<<"$S_OUT" \
    || fail "S: the seed's refusal no longer reads as src/node.rs REFUSED: $S_OUT"
# rad carry's own fetch tells a preferred seed that turned it away over a session that stayed up
# from one that is down, as only the first stops counting once it has lasted. This checks the
# reason through the node's control socket and that a steady session counts, not that a broken
# session check would refuse to, nor the 10 minutes, which the unit tests in src/node.rs check
stop_carry
config="$ROOT/laptop/config.json"
jq --arg seed "${NID[seed]}@127.0.0.1:${PORT[seed]}" '.preferredSeeds = [$seed]' "$config" \
    >"$config.tmp" && mv "$config.tmp" "$config"
start_carry
turned_away() {
    grep -F -- "$DROPPED: couldn't read its reports" "$ROOT/laptop/carry/log" \
        | grep -qF -- "your preferred seed was not read (${NID[seed]}: it turned the fetch away"
}
wait_for 60 turned_away \
    || fail "S: rad carry did not tell the preferred seed that turned the fetch away from one that is down"

# --- V: a restored home is not written in while a seed of the user's says it is behind --------

stop_carry
# While the seed turns S's repo away, rad carry copies nothing anywhere, so nothing would be due here
as seed rad unblock "$DROPPED" >/dev/null || fail "V: rad unblock failed"
sigrefs_of() { ref_of "$1" "refs/namespaces/${NID[laptop]}/refs/rad/sigrefs"; }
# Whether the seed has what the laptop signed last. A `rad` command run the moment the node is up
# can go by without announcing, so this asks again
seed_took() {
    [ "$(sigrefs_of seed)" = "$1" ] && return
    as laptop rad sync --announce "$RID" --timeout 10sec >/dev/null 2>&1
    return 1
}
# Signed before the lost work, as a seed's later fetch would replace what it announces of that
carry_issue v tablet
wait_for 60 has_ref laptop "$(issue_ref "${NID[tablet]}" "$ISSUE")" "$ISSUE" \
    || { fail "V: the laptop never got the tablet's issue, so nothing is due"; exit 1; }
stop_node laptop
cp -a "$ROOT/laptop" "$ROOT/laptop-backup"
start_node laptop
as laptop rad issue open --repo "$RID" --title "after the backup" --description lost >/dev/null 2>&1 \
    || fail "V: rad issue open failed"
V_NEW=$(sigrefs_of laptop)
# After a restart heartwood can refuse the laptop until the old session times out, and the laptop
# dials again ever later, over 2 minutes in all, so the first wait after each is long
wait_for 240 seed_took "$V_NEW" \
    || { fail "V: the seed never got the work the backup lacks"; exit 1; }
# heartwood signed S's repo again at this start, as it was signed once with no parent, and will do
# so in the backup too. A seed that took the backup's would refuse this home's in W
RID=$DROPPED wait_for 240 has_ref seed "refs/namespaces/${NID[laptop]}/refs/rad/sigrefs" \
    "$(RID=$DROPPED sigrefs_of laptop)" || { fail "V: the seed never got S's repo as signed last"; exit 1; }
stop_node laptop
mv "$ROOT/laptop" "$ROOT/laptop-lost"
mv "$ROOT/laptop-backup" "$ROOT/laptop"
# As `rad backup` leaves it
rm -f "$ROOT/laptop/node/node.db"* "$ROOT/laptop/node/control.sock"
start_node laptop
seed_names_new() {
    [ "$(sqlite3 -cmd ".timeout 10000" "$ROOT/laptop/node/node.db" \
        "select head from 'repo-sync-status' where repo = '$RID' and node = '${NID[seed]}'")" = "$V_NEW" ]
}
wait_for 240 seed_names_new \
    || { fail "V: the seed never announced the lost work, so the case shows nothing"; exit 1; }
V_BEHIND=$(sigrefs_of laptop)
# A seed that is a carrier too can be the only one that has the newer work
as laptop "$CARRY" add "${NID[seed]}" --name seed >/dev/null || fail "V: add of the seed failed"
start_carry
wait_for 120 log_has "seed ${NID[seed]} has newer work of yours than this computer" \
    || fail "V: rad carry did not say that the seed has newer work"
wait_for 30 status_has "has newer work of yours than this computer" \
    || fail "V: status does not say why nothing is copied"
[ "$(sigrefs_of laptop)" = "$V_BEHIND" ] || fail "V: rad carry signed over the backup, which split the history"

# Nor when the seed announces nothing of the repo, so only its signed refs tell
stop_carry
stop_node laptop
stop_node seed
rm -f "$ROOT/laptop/node/node.db"* "$ROOT/laptop/node/control.sock" "$ROOT/laptop/carry/log"
sqlite3 "$ROOT/seed/node/node.db" "delete from announcements where type = 'refs'"
start_node seed
start_node laptop
start_carry
v_told() {
    log_has "seed ${NID[seed]} has newer work of yours than this computer" \
        || [ "$(sigrefs_of laptop)" != "$V_BEHIND" ]
}
wait_for 240 v_told || fail "V: rad carry did not say that the quiet seed has newer work"
[ "$(sigrefs_of laptop)" = "$V_BEHIND" ] \
    || fail "V: rad carry signed over the backup, which split the history, as the seed announced nothing"
[ -z "$(sqlite3 -cmd ".timeout 10000" "$ROOT/laptop/node/node.db" \
    "select head from 'repo-sync-status' where repo = '$RID' and node = '${NID[seed]}'")" ] \
    || fail "V: the seed announced the repository, so the case shows nothing"

# Nor once the user signed on the backup, so that each side has work the other lacks
stop_carry
as laptop rad issue open --repo "$RID" --title "on the backup" --description split >/dev/null 2>&1 \
    || fail "V: rad issue open on the backup failed"
V_BEHIND=$(sigrefs_of laptop)
rm -f "$ROOT/laptop/carry/log"
start_carry
wait_for 240 v_told || fail "V: rad carry did not say that the seed has other work"
[ "$(sigrefs_of laptop)" = "$V_BEHIND" ] || fail "V: rad carry signed on a split home"

# --- W: a report on a restored home without rad carry's own files -----------------------------
# The phone was reported before S's repo was made, so only that repo lacks the report

stop_carry
stop_node laptop
rm -rf "$ROOT/laptop"
mv "$ROOT/laptop-lost" "$ROOT/laptop"
rm -rf "$ROOT/laptop/carry"
# Started anew, the seed has no old session that would turn the laptop away
stop_node seed
start_node seed
# As a disk snapshot leaves it, node.db included, which names the seed's head of that day
cp -a "$ROOT/laptop" "$ROOT/laptop-backup"
rm -f "$ROOT/laptop-backup/node/control.sock"
start_node laptop
as laptop rad issue open --repo "$DROPPED" --title "after the backup" --description lost >/dev/null 2>&1 \
    || fail "W: rad issue open failed"
MAIN=$RID
RID=$DROPPED
W_NEW=$(sigrefs_of laptop)
wait_for 240 seed_took "$W_NEW" \
    || { fail "W: the seed never got the work the backup lacks"; exit 1; }
stop_node laptop
stop_node seed
mv "$ROOT/laptop" "$ROOT/laptop-current"
cp -a "$ROOT/laptop-backup" "$ROOT/laptop"
W_BEHIND=$(sigrefs_of laptop)
[ "$W_BEHIND" != "$W_NEW" ] || { fail "W: the backup is not behind, so the case shows nothing"; exit 1; }
# With the seed down, neither a config that names no seed, nor another connected node, nor the
# seed being a carrier too lets the report out
observer_up() { as laptop rad node status 2>/dev/null | grep -F "127.0.0.1:${PORT[observer]}" | grep -q ✓; }
for setup in unnamed other added; do
    rm -rf "$ROOT/laptop"
    cp -a "$ROOT/laptop-backup" "$ROOT/laptop"
    expected="an answer from ${NID[seed]}"
    case $setup in
    unnamed) change='.node.connect = [] | .preferredSeeds = []' expected="config names no seed" ;;
    other) change=".node.connect += [\"${NID[observer]}@127.0.0.1:${PORT[observer]}\"]" ;;
    added) change=. ;;
    esac
    jq "$change" "$ROOT/laptop-backup/config.json" >"$ROOT/laptop/config.json"
    start_node laptop
    wait_for 20 test -S "$ROOT/laptop/node/control.sock" || fail "W: the laptop's node did not start"
    if [ "$setup" = other ]; then
        wait_for 120 observer_up || fail "W: the laptop never reached the observer"
    elif [ "$setup" = added ]; then
        as laptop "$CARRY" add "${NID[seed]}" --name seed >/dev/null || fail "W: add of the seed failed"
    fi
    out=$(as laptop "$CARRY" report "${NID[phone]}" --confirm "node ${NID[phone]: -8}" || true)
    [ "$(sigrefs_of laptop)" = "$W_BEHIND" ] || fail "W: a report split the history with the seed down ($setup)"
    grep -qF "$expected" <<<"$out" || fail "W: report does not say what it waits for ($setup): $out"
    stop_node laptop
done
rm -rf "$ROOT/laptop"
mv "$ROOT/laptop-backup" "$ROOT/laptop"
start_node laptop
start_carry
wait_for 60 log_has "Blocked node ${NID[phone]}" \
    || fail "W: the reported phone was not blocked again after the restore"
status_has "rad carry report ${NID[phone]}" || fail "W: status does not say that a repository lacks the report"
code=0
out=$(as laptop "$CARRY" report "${NID[phone]}") || code=$?
[ "$code" = 3 ] || fail "W: report with every seed down exited $code, not 3: $out"
grep -qF "Publish the report in $DROPPED" <<<"$out" || fail "W: the report is not kept queued: $out"
start_node seed
wait_for 240 log_has "seed ${NID[seed]} has newer work of yours than this computer" \
    || fail "W: the queued report did not wait once the seed was connected"
[ "$(sigrefs_of laptop)" = "$W_BEHIND" ] || fail "W: rad carry signed over the backup, which split the history"

# A restored copy that lacks nothing publishes the report, though its seed, quiet for longer than
# the day a node without node.db asks for, never says so
stop_carry
stop_node laptop
stop_node seed
rm -rf "$ROOT/laptop"
mv "$ROOT/laptop-current" "$ROOT/laptop"
rm -f "$ROOT/laptop/node/node.db"* "$ROOT/laptop/node/control.sock"
sqlite3 "$ROOT/seed/node/node.db" "delete from announcements where type = 'refs'"
start_node seed
start_node laptop
start_carry
wait_for 60 log_has "Blocked node ${NID[phone]}" \
    || fail "W: the reported phone was not blocked again on the current copy"
wait_for 60 bash -c "RAD_HOME='$ROOT/laptop' rad node status 2>/dev/null | grep -q ✓" \
    || fail "W: the laptop never reached the seed"
[ -z "$(sqlite3 -cmd ".timeout 10000" "$ROOT/laptop/node/node.db" \
    "select head from 'repo-sync-status' where repo = '$RID' and node = '${NID[seed]}'")" ] \
    || fail "W: the seed announced the repository, so the case shows nothing"
as laptop "$CARRY" report "${NID[phone]}" >/dev/null || true
wait_for 240 has_any_ref seed "$report_ref" \
    || fail "W: the report never went out from a restored copy that lacks nothing"

# --- X: a copy waits for a seed that is down, and nothing is out before a seed has it ----------
# The observer has both repos, so only the wait for the seed can delay the copy

stop_carry
stop_node laptop
as observer rad seed "$DROPPED" >/dev/null 2>&1 || fail "X: the observer could not seed S's repo"
# `rad seed` drops the observer's connections, and heartwood waits longer after each failed try
wait_for 240 test -d "$(storage observer)" || fail "X: the observer never got S's repo"
RID=$MAIN
config="$ROOT/laptop/config.json"
jq --arg seed "${NID[seed]}@127.0.0.1:${PORT[seed]}" \
    --arg observer "${NID[observer]}@127.0.0.1:${PORT[observer]}" \
    '.preferredSeeds = [] | .node.connect = [$seed, $observer]' "$config" \
    >"$config.tmp" && mv "$config.tmp" "$config"
start_node laptop
seed_up() { as laptop rad node status 2>/dev/null | grep -F "127.0.0.1:${PORT[seed]}" | grep -q ✓; }
wait_for 240 seed_up || { fail "X: the laptop never reached the seed"; exit 1; }
wait_for 240 observer_up || { fail "X: the laptop never reached the observer"; exit 1; }
as laptop "$CARRY" add "${NID[tablet]}" --name tablet >/dev/null || fail "X: add of the tablet failed"
as laptop "$CARRY" add "${NID[observer]}" --name observer >/dev/null || fail "X: add of the observer failed"
carry_issue x tablet
wait_for 240 has_ref laptop "$(issue_ref "${NID[tablet]}" "$ISSUE")" "$ISSUE" \
    || { fail "X: the laptop never got the tablet's issue, so nothing is due"; exit 1; }
stop_node seed
start_carry
wait_for 120 log_has "waiting for an answer from ${NID[seed]}" \
    || fail "X: the copy did not wait for the seed that is down"
has_any_ref laptop "$(issue_ref "${NID[laptop]}" "$ISSUE")" \
    && fail "X: rad carry copied while a seed that is down could have newer work"
# The observer asks to pause the tablet, and only the seed that is down has that. It is signed
# in a copy of the observer's home, whose node is off, and reaches the seed's storage by a
# plain git fetch, so no node announces it. The fetch the copy waits for is what brings it
mkdir -p "$ROOT/sim/x-report" "$ROOT/observer-offline"
copy_live tablet "$ROOT/sim/x-report/"
cp -a "$ROOT/observer/." "$ROOT/observer-offline/"
rm -f "$ROOT/observer-offline/node/control.sock"
observer_report=$(as laptop "$SIM" report "$RID" "${NID[observer]}" "${NID[tablet]}" "$ROOT/sim/x-report")
as observer-offline "$SIM" publish-report "$RID" "${NID[tablet]}" "$observer_report" "$ROOT/sim/x-report" >/dev/null 2>&1 || true
git --git-dir "$(storage seed)" fetch --quiet "$(storage observer-offline)" \
    "+refs/namespaces/${NID[observer]}/*:refs/namespaces/${NID[observer]}/*"
observer_report_ref="refs/namespaces/${NID[observer]}/refs/carry/reports/${NID[tablet]}"
has_ref seed "$observer_report_ref" "$observer_report" || { fail "X: the seed does not have the report"; exit 1; }
has_any_ref laptop "$observer_report_ref" && fail "X: the laptop has the report early, so the case shows nothing"
start_node seed
wait_for 300 log_has "Paused tablet (node ${NID[tablet]: -8}): node ${NID[observer]} asked for the pause in $RID" \
    || fail "X: the report the seed had did not pause the tablet"
sleep 5
has_any_ref laptop "$(issue_ref "${NID[laptop]}" "$ISSUE")" \
    && fail "X: rad carry copied what the tablet signed though its own fetch brought the report"
# They can serve the repo and take nothing
chmod -R a-w "$(storage seed)" "$(storage observer)"
as laptop "$CARRY" add "${NID[tablet]}" >/dev/null || fail "X: add did not lift the tablet's pause"
wait_for 300 has_ref laptop "$(issue_ref "${NID[laptop]}" "$ISSUE")" "$ISSUE" \
    || fail "X: the copy never went ahead once the seed was back"
UNTAKEN="none of your seeds is known to have it"
wait_for 60 status_has "$UNTAKEN yet" || fail "X: status does not say that no seed has the copy"
code=0
as laptop "$CARRY" status >/dev/null || code=$?
[ "$code" = 3 ] || fail "X: status exited $code, not 3, with a copy no seed has"
code=0
out=$(as laptop "$CARRY" report "${NID[tablet]}" --confirm tablet) || code=$?
[ "$code" = 3 ] || fail "X: report exited $code, not 3, with a report no seed has"
grep -qF "$UNTAKEN from there yet" <<<"$out" || fail "X: report counts one no seed has as out: $out"
code=0
out=$(as laptop "$CARRY" report "${NID[tablet]}") || code=$?
[ "$code" = 3 ] || fail "X: a second report exited $code, not 3, with a report no seed has"
grep -qF "$UNTAKEN from there yet" <<<"$out" || fail "X: a second report does not say it is not out: $out"
chmod -R u+w "$(storage seed)" "$(storage observer)"
as laptop rad sync --announce "$RID" --timeout 30sec >/dev/null 2>&1 || true
wait_for 120 status_lacks "$UNTAKEN" || fail "X: status still says that no seed has what one took"

# --- Y: a repo the user is no delegate of, on a seed that keeps it with scope followed ---------
# Such a seed takes none of the user's refs until it follows the user, and a fetch from it says
# nothing of the user's refs when they differ

stop_carry
mkdir -p "$ROOT/work/other"
git -C "$ROOT/work/other" init -q --initial-branch master
git -C "$ROOT/work/other" commit -q --allow-empty -m other
(cd "$ROOT/work/other" && as alice rad init --name other --description other \
    --default-branch master --public --no-confirm >/dev/null 2>&1) || fail "Y: rad init failed"
RID=$(cd "$ROOT/work/other" && as alice rad .)
wait_for 240 test -d "$(storage seed)" || { fail "Y: the seed never got the repo"; exit 1; }
as seed rad seed "$RID" --scope followed >/dev/null 2>&1 || fail "Y: rad seed on the seed failed"
wait_for 240 seed_up || { fail "Y: the laptop never reached the seed"; exit 1; }
as laptop rad clone "$RID" --scope all "$ROOT/work/other-laptop" >/dev/null 2>&1 || fail "Y: the laptop's clone failed"
as observer rad clone "$RID" "$ROOT/work/other-observer" >/dev/null 2>&1 || fail "Y: the observer's clone failed"
# What another computer signs with the same private key
cp -a "$ROOT/laptop" "$ROOT/laptop-other"
rm -f "$ROOT/laptop-other/node/control.sock"
y_issue() {
    carry_issue "$1" observer
    wait_for 240 has_ref laptop "$(issue_ref "${NID[observer]}" "$ISSUE")" "$ISSUE" \
        || { fail "Y: the laptop never got the observer's issue $1, so nothing is due"; exit 1; }
}
y_issue y1
start_carry
wait_for 300 has_ref laptop "$(issue_ref "${NID[laptop]}" "$ISSUE")" "$ISSUE" \
    || fail "Y: the copy never went ahead"
wait_for 60 status_has "$UNTAKEN yet" || fail "Y: status does not say that none of the seeds has the copy"
status_has "rad follow ${NID[laptop]}" || fail "Y: status does not say how a seed takes it"
has_any_ref seed "refs/namespaces/${NID[laptop]}/refs/rad/sigrefs" \
    && fail "Y: the seed took the copy, so the case shows nothing"
as seed rad follow "${NID[laptop]}" >/dev/null 2>&1 || fail "Y: rad follow on the seed failed"
as laptop rad sync --announce "$RID" --timeout 30sec >/dev/null 2>&1 || true
wait_for 120 status_lacks "$UNTAKEN" || fail "Y: status still says that no seed has it once the seed follows the user"

# The other computer signs too, and only the seed has that. Refs the other history does not sign
# are pruned, as heartwood takes no namespace that has one
stop_carry
as laptop-other rad issue open --repo "$RID" --title "from the other computer" --description split \
    --no-announce >/dev/null 2>&1 || fail "Y: rad issue open on the other computer failed"
git --git-dir "$(storage seed)" fetch --quiet --prune "$(storage laptop-other)" \
    "+refs/namespaces/${NID[laptop]}/*:refs/namespaces/${NID[laptop]}/*"
[ "$(sigrefs_of seed)" != "$(sigrefs_of laptop)" ] || { fail "Y: the seed has no other history"; exit 1; }
y_issue y2
Y_OWN=$(sigrefs_of laptop)
rm -f "$ROOT/laptop/carry/log"
start_carry
y_told() {
    log_has "seed ${NID[seed]} has newer work of yours than this computer" || [ "$(sigrefs_of laptop)" != "$Y_OWN" ]
}
wait_for 240 y_told || fail "Y: rad carry did not say that the seed has other work"
[ "$(sigrefs_of laptop)" = "$Y_OWN" ] || fail "Y: rad carry signed over what only the seed has"

# --- Z: a seed whose every fetch fails delays the copy and is named with the reason ---------
# The seed gets another history of the delegate alice, which heartwood refuses to fetch

stop_carry
git --git-dir "$(storage seed)" fetch --quiet --prune "$(storage laptop)" \
    "+refs/namespaces/${NID[laptop]}/*:refs/namespaces/${NID[laptop]}/*"
stop_node alice
cp -a "$ROOT/alice" "$ROOT/alice-other"
rm -f "$ROOT/alice-other/node/control.sock"
as alice rad issue open --repo "$RID" --title here --description split --no-announce >/dev/null 2>&1 \
    || fail "Z: rad issue open failed"
as alice-other rad issue open --repo "$RID" --title there --description split --no-announce >/dev/null 2>&1 \
    || fail "Z: rad issue open on the other computer failed"
git --git-dir "$(storage laptop)" fetch --quiet --prune "$(storage alice)" \
    "+refs/namespaces/${NID[alice]}/*:refs/namespaces/${NID[alice]}/*"
git --git-dir "$(storage seed)" fetch --quiet --prune "$(storage alice-other)" \
    "+refs/namespaces/${NID[alice]}/*:refs/namespaces/${NID[alice]}/*"
rm -f "$ROOT/laptop/carry/log"
start_carry
wait_for 240 log_has "a fetch from ${NID[seed]} failed (" \
    || fail "Z: rad carry did not say that a fetch from the seed failed"
log_has "$RID: not copying yet, waiting for an answer from ${NID[seed]}" \
    && fail "Z: rad carry waits for an answer the seed gave"
wait_for 60 status_has "so nothing is written here until one works" || fail "Z: status does not say why the copy waits"
[ "$(sigrefs_of laptop)" = "$Y_OWN" ] || fail "Z: rad carry wrote though the seed could not be read"

# --- J: a seed added to config.json counts once the node starts again, with rad carry left running ---

stop_carry
RID=$MAIN
# X signed as the observer in a copy of its home, and the laptop takes only what builds on that
git --git-dir "$(storage observer)" fetch --quiet --prune "$(storage seed)" \
    "+refs/namespaces/${NID[observer]}/*:refs/namespaces/${NID[observer]}/*"
stop_node seed
stop_node laptop
cp "$ROOT/laptop/config.json" "$ROOT/both-seeds.json"
jq --arg observer "${NID[observer]}@127.0.0.1:${PORT[observer]}" '.node.connect = [$observer]' \
    "$ROOT/both-seeds.json" >"$ROOT/laptop/config.json"
rm -f "$ROOT/laptop/carry/log"
start_node laptop
start_carry
wait_for 60 log_has "Reading the reports in every repository" || fail "J: rad carry never reached the node"
stop_node laptop
cp "$ROOT/both-seeds.json" "$ROOT/laptop/config.json"
start_node laptop
wait_for 240 observer_up || { fail "J: the laptop never reached the observer"; exit 1; }
carry_issue j observer
wait_for 240 has_ref laptop "$(issue_ref "${NID[observer]}" "$ISSUE")" "$ISSUE" \
    || { fail "J: the laptop never got the observer's issue, so nothing is due"; exit 1; }
j_told() {
    log_has "$RID: not copying yet, waiting for an answer from ${NID[seed]}" \
        || has_any_ref laptop "$(issue_ref "${NID[laptop]}" "$ISSUE")"
}
wait_for 240 j_told || fail "J: rad carry did not say that it waits for the seed"
has_any_ref laptop "$(issue_ref "${NID[laptop]}" "$ISSUE")" && fail "J: rad carry copied without asking the seed added to config.json"

# --- K: a home replaced by one with a different key, with rad carry left running ----------------
# The storage stays, with the reports of the user the home had before. Frozen until the home is
# replaced, rad carry learns that its node stopped only with the new home in place

has_any_ref laptop "$report_ref" || { fail "K: the storage has no report, so the case shows nothing"; exit 1; }
kill -STOP "$CARRY_PID"
stop_node laptop
mv "$ROOT/laptop" "$ROOT/laptop-before"
cp -a "$ROOT/laptop-before" "$ROOT/laptop"
rm -rf "$ROOT/laptop/keys" "$ROOT/laptop/carry/log"
cp -a "$ROOT/alice/keys" "$ROOT/laptop/keys"
jq '.carriers = [] | .paused = [] | .reported = [] | .pending = []' "$ROOT/laptop-before/carry/config.json" \
    >"$ROOT/laptop/carry/config.json"
echo '{"marker": "the status of the new home"}' >"$ROOT/laptop/carry/status.json"
cp "$ROOT/laptop/carry/config.json" "$ROOT/k-config.json"
cp "$ROOT/laptop/carry/status.json" "$ROOT/k-status.json"
kill -CONT "$CARRY_PID"
if wait_for 120 bash -c "! kill -0 $CARRY_PID"; then
    code=0
    wait "$CARRY_PID" || code=$?
    CARRY_PID=
    [ "$code" = 1 ] || fail "K: rad carry exited $code, not 1, in a home with a different key"
    log_has "Stopped: your Radicle home is not the one rad carry started with" || fail "K: the log does not say why rad carry stopped"
else
    fail "K: rad carry runs on in a home with a different key"
fi
cmp "$ROOT/k-config.json" "$ROOT/laptop/carry/config.json" \
    || fail "K: rad carry wrote in the new home's carry/config.json"
cmp "$ROOT/k-status.json" "$ROOT/laptop/carry/status.json" \
    || fail "K: rad carry wrote in the new home's carry/status.json"

# --- N: a config that names no seed, said once per time it is read -------------------------------

if [ -n "$CARRY_PID" ]; then stop_carry; fi
rm -rf "$ROOT/laptop"
mv "$ROOT/laptop-before" "$ROOT/laptop"
rm -f "$ROOT/laptop/node/control.sock" "$ROOT/laptop/carry/log"
config="$ROOT/laptop/config.json"
jq '.preferredSeeds = [] | .node.connect = []' "$config" >"$config.tmp" && mv "$config.tmp" "$config"
unnamed_said() { [ "$(grep -cF "Your config names no seed" "$ROOT/laptop/carry/log")" = "$1" ]; }
swept() { [ "$(grep -cF "Reading the reports in every repository" "$ROOT/laptop/carry/log")" -ge "$1" ]; }
start_carry
wait_for 30 unnamed_said 1 || fail "N: the log does not say at start that no seed is named"
start_node laptop
wait_for 60 swept 1 || fail "N: rad carry never reached the node"
unnamed_said 1 || fail "N: the first subscribe said again what the start said"
stop_node laptop
start_node laptop
wait_for 60 unnamed_said 2 || fail "N: the log does not say it anew once the node started again"

# --- How far back the node rad carry asks seeds with wants announcements ---------------------------

# Heartwood goes 3 minutes before the last one, which rad carry dates 3 minutes ahead, and a whole
# day where there is none
asked=0
while read -r at _ _ _ _ _ _ _ since; do
    asked=$((asked + 1))
    back=$(($(date -d "$at" +%s) - ${since%%[!0-9]*} / 1000))
    if [ "$back" -lt 0 ] || [ "$back" -gt 60 ]; then
        fail "a node rad carry asks seeds with wanted announcements from $back s back"
    fi
done < <(grep -F "Subscribing to messages since timestamp" "$ROOT/ask.log")
[ "$asked" -gt 0 ] || fail "no node rad carry asks seeds with said how far back it wants announcements"

check_isolation
if [ -n "$CARRY_PID" ]; then stop_carry; fi
if [ "$FAILED" -ne 0 ]; then
    say "two_nodes: FAILED (scratch kept at $ROOT)"
    exit 1
fi
say "two_nodes: all passed (scratch at $ROOT)"
