# Formats

For other clients that want to support multi-device identities with `rad carry`. Any client may write these three:

- [Node stamp](#node-stamp-version-1): says which node made a COB change.
- [Report](#report-version-1): pauses a node.
- [Takeover notice](#takeover-notice-version-1): says a node plans to become your writing node, or to replace your identity.

Each is a JSON blob in the repository. Write it canonically: keys sorted, no whitespace, UTF-8. Readers accept any valid JSON, and one that meets a version it does not know never loosens anything. Node IDs are written the one way they print, `z6Mk…`.

## Node stamp, version 1

A blob named `node` at the top of a COB change's tree, beside `manifest`:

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

Each action must be a blob named by its index: 0, 1, 2 and up with no gap, at most 127, with no sign and no leading zero. A stamp doesn't count on a change numbered in any other way, because it doesn't cover the names.

The signature binds the repository, the object and the content, so a stamp copied onto a change that differs in any of them does not verify. The signature made with your Radicle CLI's private key over the change's tree covers the stamp in turn. The stamp does not cover the change's parents. Radicle 1.11.0 also signs the whole commit, parents included, so sign a change that way. One signed over its tree alone still verifies when anyone commits it again under other parents. Verification is strict Ed25519 (RFC 8032).

A stamp of a higher version makes a merge it decides wait. One that does not parse, is spelled another way than above, or does not verify counts as no stamp.

## Report, version 1

`refs/namespaces/<namespace>/refs/carry/reports/<NID>` points at a commit with no parent, signed with your Radicle CLI's private key, with exactly one SSH signature over the raw 20-byte tree oid, in `gpgsig`. Its tree is one regular blob (mode `100644`) and nothing else, `report`:

```json
{"by":"z6Mk…","id":"<32 hex digits>","node":"z6Mk…","v":1}
```

- `by`: the Node ID whose namespace has the ref.
- `id`: 16 random bytes as lowercase hex.
- `node`: the Node ID the ref name gives.
- `v`: `1`.

In another node's namespace it pauses the node it names, until `rad carry add <NID>` lifts the pause or `rad carry report <NID>` makes it final. Deleting or rewinding the ref lifts nothing. In the user's own namespace it is the final report, written by the Radicle CLI's node at the time the user reported the node. Nothing lifts it, and `rad carry` obeys it even when its own config lacks it, as after a restored backup.

A report the user answered with `rad carry add` pauses nothing again, wherever a copy of it is. So keep the `id` when you send the same report again, even from a new namespace after your node changed its own private key. To report the node again after the user lifted the pause, write a new `id`.

A report is ignored when:

- its commit or tree has any other shape, or a key other than your Radicle CLI's private key signed it.
- its `by` or `node` is a string that differs from its ref, whatever its version. Every reader checks both.
- the node that wrote it was itself reported stolen.
- it names the Radicle CLI's own node. `rad carry status` shows that as an alarm.

A body of a higher version, or one a reader cannot parse, still pauses the node. So a later version must keep `by`, `node` and `id` as they are here.

## Takeover notice, version 1

`refs/namespaces/<namespace>/refs/carry/takeover` is the same kind of commit, with one blob, `takeover`:

```json
{"act":"writer","by":"z6Mk…","id":"<32 hex digits>","v":1}
```

- `act`: `writer` (that node plans to become your writing node) or `new-key` (it plans to replace your identity with a new one).
- `by`, `id`, `v`: as in a report.

It is ignored in the user's own namespace, when its commit, tree or signature isn't as above, when its `by` is a string that differs from its namespace, whatever its version, or when a version 1 body has any other `act` or a malformed `id`. `rad carry` only shows a notice, and `rad carry status` exits 3 while one stands.
