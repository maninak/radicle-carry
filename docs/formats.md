# Formats

`rad carry` reads and writes three small formats that live in a repository, and any client may write them. Each of those has a version, and a reader that meets a version it does not know never loosens anything. It also keeps these files of its own in `<RAD_HOME>/carry/`. `config.json` has a version too.

Writers write the JSON in a repository canonically: keys sorted, no whitespace, UTF-8. Readers accept any valid JSON. Node IDs are written the one way they print, `z6Mk…`. Times are seconds since the epoch.

## In a repository

### Node stamp, version 1

A blob named `node` at the top of a COB change's tree, beside `manifest`, says which node made the change:

```json
{"nid":"z6Mk…","sig":"z…","v":1}
```

- `nid`: the node's Node ID.
- `sig`: the node key's Ed25519 signature, 64 bytes as multibase base58btc (`z…`), over the payload below.
- `v`: `1`.

The payload is these lines, each ending in a newline:

```
radicle-node-stamp/1
<RID, rad:…>
<COB type name, e.g. xyz.radicle.patch>
<the COB's object id, or an empty line for the change that creates it>
<the manifest blob's oid>
<each action blob's oid, in the order of their numeric tree names>
```

An action's tree name is its index: 0, 1, 2 and up with no gap, at most 127, with no sign and no leading zero, and each one is a blob. A stamp doesn't count on a change numbered in any other way, because the stamp doesn't cover the names and Radicle releases differ on which of those they apply.

The signature binds the repository, the object and the content, so a stamp copied onto another change does not verify. Neither it nor the signature made with your Radicle CLI's private key covers the change's parents, so the same change committed again under other parents still verifies. The signature made with your Radicle CLI's private key over the change's tree covers the stamp in turn. Verification is strict Ed25519 (RFC 8032).

A change with no `node` entry is unstamped. A stamp of a higher version makes a merge it decides wait. A stamp that does not parse, is spelled another way than above, or does not verify counts as no stamp, and the log says why.

### Pause or final report, version 1

`refs/namespaces/<namespace>/refs/carry/hold/<NID>` points at a commit with no parent, signed with your Radicle CLI's private key the way a COB change is (one SSH signature over the raw 20-byte tree oid, in `gpgsig`). Its tree holds one blob, `hold`:

```json
{"by":"z6Mk…","id":"<32 hex digits>","node":"z6Mk…","v":1}
```

- `by`: the Node ID whose namespace has the ref.
- `id`: 16 random bytes as lowercase hex.
- `node`: the Node ID the ref name gives.
- `v`: `1`.

In another node's namespace it is a stop request: the node it names is paused until `rad carry add <NID>` lifts it or `rad carry report <NID>` makes it final. Deleting or rewinding the ref lifts nothing. In the user's own namespace it is the final report of the Radicle CLI's node, with the commit message `Report <NID>` and the commit time of the report, and `rad carry` takes that node as reported even when its own config does not, as after a restored backup. A ref whose commit has a parent, whose tree contains anything but that one regular blob (mode `100644`), or that a key other than your Radicle CLI's private key signed, is ignored and logged. A body of any version whose `by` or `node` is a string that differs from its ref is ignored and logged, so every reader checks both, not only one that knows the version. A body of a higher version, or one this reader cannot parse, pauses the node all the same. So a later version must keep `by` and `node` as strings and `id` (as 32 lowercase hex digits), since a copy of one body under another ref would otherwise pause that node too. A ref naming the Radicle CLI's own node is ignored and shown as an alarm, since a carrier cannot stop the Radicle CLI's node.

`rad carry add <NID>` answers a request by the node it names and its `id`, and an answered request pauses nothing again, whichever namespace or tree has it. So a writer that sends the same request again, even from a new namespace after its key changed, keeps its `id`, and a writer that reports the node again after the user lifted the pause writes a new `id`, since one already answered pauses nothing. A body with no `id` this reader can read is answered by its tree.

### Takeover notice, version 1

`refs/namespaces/<namespace>/refs/carry/takeover`, the same kind of commit, read the same way, with one blob, `takeover`:

```json
{"act":"writer","by":"z6Mk…","id":"<32 hex digits>","v":1}
```

- `act`: `writer` (that node plans to become your writing node) or `new-key` (it plans to replace your identity with a new one).
- `by`, `id`, `v`: as above.

A body of any version whose `by` is a string that differs from its namespace, or a v1 body whose `act` this reader does not know, is ignored and logged. `rad carry` only shows it, and `rad carry status` exits 3 while one stands.

## In `<RAD_HOME>/carry/`

### `config.json`, version 2

Written by `add`, `rm` and `report`, and by `run` when it pauses a node or runs a queued act. Pretty-printed, with fields a later version wrote kept on a rewrite. A version 1 file reads as version 2 with no pause, report or queued act. A higher version is refused.

```json
{
  "version": 2,
  "carriers": [{"nid": "z6Mk…", "name": "phone", "added": 0, "followedBefore": false}],
  "removed": ["z6Mk…"],
  "held": [{"nid": "z6Mk…", "name": "phone", "by": "z6Mk…", "id": "<32 hex digits>", "seen": 0, "unread": true}],
  "reported": [{"nid": "z6Mk…", "name": "phone", "at": 0, "id": "<32 hex digits>", "published": ["rad:…"]}],
  "answered": [{"nid": "z6Mk…", "id": "<32 hex digits>"}],
  "pending": [{"act": "block", "nid": "z6Mk…"}, {"act": "publish", "nid": "z6Mk…", "rid": "rad:…"}],
  "refused": ["rad:…/<patch>/<revision>/<commit>/z6Mk…"]
}
```

- `removed`: nodes `rm` removed. Their Merges are refused.
- `held`: paused nodes. `id` is the request's `id`, or its tree's oid when its body carries no `id` this build reads, and `unread` is present when its body was of a version this build cannot read.
- `reported`: nodes reported stolen, which is final. `published` lists the repos the final report is written in on this computer. `status` and `report` read from the node's database whether a seed has it.
- `answered`: the requests `add` answered, by the node paused and the request's `id` (or tree oid) as in `held`. A request naming an answered node and `id` pauses nothing again.
- `pending`: acts `rm` or `report` could not run with the node down: `block`, `unfollow`, or `publish` (with no `rid`, every repo where the user is a delegate). `run` tries them before it pushes anything, and keeps one that fails queued for the next pass. Pushes do not wait on it, because the standing alone already refuses what that node signed.
- `refused`: the Merges set aside when `add` took a node back from a pause or a removal, never pushed. They are every Merge that node had stamped of a commit your default branch did not have, whatever the state of its patch, as far as this node and the seeds it reached had them when `add` ran. A Merge that arrives after the `add` is judged as usual. Each is `<RID>/<patch>/<revision>/<commit>/<node>`, what the Merge asks, `<node>` being a NID, `none` or `newer`, so a copy of it under another change id is set aside too, and only a Merge from another node pushes that revision. An entry of any other shape fails the read.

### `status.json`

Written by `run` after each pass and read by `status`. camelCase. Besides the merges and problems it shows:

- `problems` also lists each change the copy step holds back as it redacts or edits your work its node did not make, or repeats a change of yours, each issue or patch it holds back as your changes to it have diverged, as a reported node signed changes to it as you that your namespace lacks, or as a merge `rad carry` will not push keeps the rest of the patch out (only that merge's own row says so if the delegates merged the patch at another commit), with the message `A change held back from your namespace`, which `status` shows as waiting and marks `!`. One whose only extra changes in your namespace are unstamped merges of yours of commits your default branch has, as `rad carry`'s push writes, is a merged patch, so it gets a log line and no problem. A repository the copy step could not copy into has the message `A copy into your namespace failed`, with the last error, and one whose copies wait for a seed to answer has `Not copied yet`, which `status` shows as waiting and marks `!`. Each read of the repository rebuilds them, so `run` drops them from the file at start. A repository where what `rad carry` last pushed or copied is not known to be on one of your seeds, or on any other node where none of your seeds has the repository, has the message `Not known to be on your seeds yet`, which `status` shows as waiting and marks `!`. `run` keeps it across a restart and drops it once a seed announces that work. A change a merge push published as yours that no live node of yours chose, or one after which `rad carry` could not tell what it published, has the message `A push published a change no live node of yours chose`. No later push clears it, and it stays, marked `✗`, until `cleared` lists it.
- `waitingSince`: when each merge began to wait for a second node, by `<RID>/<patch>/<revision>/<commit>/<node>`. It may go ahead a day after this. An entry is added once nothing else on this computer holds the merge back, and goes once the merge is on your default branch or is refused, or the repository is no longer seeded or gone from storage.
- `waitingAgainSince`: the same keys, each with a list of the times its wait began again because this computer's clock read earlier than every time it had. The day counts from the newest of these and `waitingSince` that the clock is past. Left out when there are none.
- `knownAuthors`: `["<RID>/<your NID>/<author's NID>"]`, the authors whose code `run` pushed after it waited for a second node or its day. Later merges of their code in that repository don't wait for that. Without this list, each author waits once more.
- `sweep`: `{"state":"reading"}`, `{"state":"unread","rids":["rad:…"]}` or `{"state":"done"}`. An unread state may also have `seeds`, the preferred seeds not read by repository, as `{"rad:…":["z6Mk…"]}`, and `unpublished`, the ones of `rids` that no other node is known to have, as `["rad:…"]`, each left out when there are none. Nothing is pushed until it is `done`. It goes back to `reading` whenever `rad carry`'s subscription to the node's events ends, as when the node stops or restarts, or when the first carrier is added after a sweep that ran with none, and reaches `done` only by a sweep that started while subscribed. Separately, every push reads every repository's stop refs from storage under the lock right before it writes, so a request the node has stops it whatever the events said. A watched repository counts as read once it was fetched, from at least one seed and from each of your preferred seeds the node knows seeds it, except one that has turned away every fetch of it for 10 minutes, and its stop refs read, or, with no seed keeping it and no carrier added, when storage has no namespace but yours, as for one `rad init` made and never published. Every other repository counts once its stop refs are read.
- `alarms`: `[{"rid","by"}]`, stop refs that named the Radicle CLI's own node.
- `notices`: `[{"rid","by","act"}]`, takeover notices read.
- `stalled`: present only while the sweep cannot read though the node answers (`status` ignores it once the node is stopped), saying why, for example that the node's events cannot be subscribed to.

### `cleared`

Written by `rad carry status --clear` under `lock`, and only read by `run` and `status`: a JSON array of the `problems` entries with the message `A push published a change no live node of yours chose` that the user cleared, each as `status.json` spells it. `status` hides an entry that matches one in full, and `run` drops it from its problems. Each `--clear` writes every such problem `status.json` lists, so an entry `run` already dropped goes from the file. An absent or unreadable file clears nothing.

### `lock`

An advisory file lock (`flock`). `run` holds it from the last read of standing before a push until the push is done, and `add`, `rm` and `report` hold it while they change standing, and `status --clear` while it writes `cleared`, so a stop typed at a given moment is seen by every push that starts after it. While a push holds it the file names that push, so a command that waited prints what finished first.

### `ask` and `ask.lock`

The home of the short-lived node that asks your seeds which signed refs of yours they have, and the advisory file lock (`flock`) held while it exists. What is in `ask` while nobody holds the lock was left by a killed run, and the next one stops its node and deletes it.

## Exit code 3

`rad carry status` exits 3 when anything in it is marked `!` or `✗`: a paused or reported node, a stop ref that named the Radicle CLI's own node, a takeover notice, a refused merge, a push that went wrong, until a later push in that repository is clean, a push that also published as yours a change no live node of yours chose, or after which rad carry could not tell what it published, until `rad carry status --clear`, a merge that waits as its push would publish a change no live node of yours chose or one this node cannot read, a change the copy step holds back, a copy that failed or waits for a seed to answer, a push, copy or report not known to be out yet, or a sweep that could not read a repository or cannot read yet though the node answers. `rad carry report` exits 3 when revisions the node pushed aren't merged, when its namespace has changes signed as you that your namespace lacks, or when a repository could not be read to list either, when the report is not known to be out from a repository it is written in, when an act stays queued though the node runs, or is still queued when the node was already reported, unless all that waits is the report in a repository no other node is known to have, and the report reached another repository, when you are a delegate of no repository, so the report reached nobody, and when a private repository's identity still lets the node read it or the repositories cannot be read to tell.
