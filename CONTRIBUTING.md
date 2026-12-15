# Contributing

The Radicle repository is [`rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P`](https://app.radicle.at/nodes/seed.radicle.at/rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P). Clone it with `rad clone rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P`.

Patches are welcome either way: `rad patch` against that clone, or a GitHub pull request.

**Issues live on Radicle only.** `rad issue open` in a clone of this repository; GitHub issues are turned off, because a bug report about Radicle tooling should not be the one thing about this project that only one company can serve. If Radicle is not an option for you, the `#support` channel on the [Radicle Zulip](https://radicle.zulipchat.com) reaches the same person.

No release is out yet.

## Before you start

Open an issue for anything that changes behaviour, adds a command or touches the rule that decides what is pushed. Small fixes need no ceremony.

## The bar

```sh
just check    # cargo fmt --check, the SECURITY.md audit map, the naming, message, shellcheck and cross-file pin checks, the README examples check, clippy, then the tests: what CI runs, in that order
```

CI runs those on Linux, the shell checks among them out of `ci/` so that the recipe and the workflow cannot drift apart, and the formatting, clippy and test steps also on macOS, plus an MSRV check, a two-pass reproducibility check, `nix build --rebuild`, a Debian package built and linted, the two-node integration suite against the pinned Radicle release, and the advisory, action-pin and dependency-age checks. There is no Windows or non-unix build, because the program is unix-only. Builds of the cross-compiled release targets run on every push to master and on a tag, not on a pull request. A pull request is ready when CI is green and the change carries a test that would have failed without it.

The integration tests start real `radicle-node` processes, so `rad`, `radicle-node` and `git-remote-rad` have to be on `PATH`, at the Radicle release the `radicle` crate is pinned to.

`docs/how-it-works.svg` is generated, so change its wording in `docs/make-diagram.py` and run `just diagram`, because a hand edit breaks the equal padding the script measures. It needs three Python packages, installed into a venv and never system-wide: `python3 -m venv .venv && .venv/bin/pip install uharfbuzz fonttools brotli`, then `PATH=.venv/bin:$PATH just diagram`. `docs/fonts/recursive-latin.woff2` is Recursive 1.085, the latin subset Grove serves (sha256 `cdbacda826490eb577843163f4a384ada27bbf14c27365844f0a38c3931d0734`), under the SIL OFL 1.1 in `docs/recursive-OFL.txt`. The script and the font are left out of the release archives and the crate. The script is not part of `just check`, because the embedded font bytes depend on the installed fontTools and brotli versions, so only the picture is stable and not the file.

**Every bug fix gets a test that would have caught the bug.** Prove it is not vacuous: flip what it asserts, watch it go red, put it back.

## Code

The code follows a consistent set of habits. Match them rather than your own:

- `thiserror` and a single `Error` enum. Never `anyhow`, because a caller that cannot tell one failure from another cannot act on either.
- No `unwrap`. `expect` carries a justification that reads as a proof: `expect("the vector parses")`, not `expect("should work")`.
- Enums over booleans and bare strings. A function taking `Scope` cannot be called with the wrong word.
- Wire formats parse tolerantly. An unknown field in the config file or in an event is ignored, not a failed read.
- Pure functions are separated from the ones that read the environment, so the logic is testable without a process to configure. The rule in `src/rule.rs` is the clearest case, and takes nothing from outside.
- Deterministic output. Sorted collections, no iteration order leaking into a file or a log line.
- Dependencies are added reluctantly and justified in the pull request, and nothing is adopted in its first week. `.github/check-lockfile-age.py` fails CI on a crate version younger than that, and `.github/check-action-pins.sh` does the same for a GitHub Action, which must also be pinned to a commit SHA rather than a tag anybody can move. `just deps` lists the actions that are behind, then refuses any crate under a week old. Pin a refused one back with `cargo update -p <crate> --precise <older version>` and rerun `./.github/check-lockfile-age.py --base HEAD`. A security fix skips the week. The weekly `advisories` job in CI flags the advisory.
- **The `radicle` crate is pinned to one exact version, and `Cargo.lock` is seeded from heartwood's own lock**, so that the crates under it match the ones it was built and tested with. Never run a blanket `cargo update`, because a newer `indexmap` already breaks `radicle` 0.25.1. The lock departs from heartwood's in two crates, `serde_json` 1.0.157 and `libz-sys` 1.1.33, which carry advisory fixes, so a copy of a release's lock must keep both. Move the pin with a Radicle release, in its own commit, and copy that release's lock in. Set `RADICLE_VERSION` and `RADICLE_SHA256` in `.github/workflows/ci.yml` to that release, and README's install line with them, which `ci/pins.sh` holds together. Then run `just integration` with that release's `rad`, `radicle-node` and `git-remote-rad` on PATH, because only it drives the real binaries, and `just cases-drift <grove checkout>`, because Grove's case list moves with the same protocol.
- Test names are sentences about behaviour, in snake_case, with no `test_` prefix: `a_merge_by_a_grove_nobody_listed_is_refused`.
- Comments say *why*. What the code does is already written down, in the code.

Every constraint states its reason. If you meet one whose reason no longer holds, say so and propose the change, because a rule nobody may question is a rule nobody can fix.

## The shared rule cases

`tests/fixtures/carrier-merge-cases.vendored` is the case list the Grove side tests its own copy of the rule against, `node-stamp-vectors.vendored` the stamps both sides read, and `stop-request-vectors.vendored` the stop refs and the final report both sides read and write. Each is vendored: its header names the Grove commit it came from and the sha256 of the bytes after the header. Never edit it by hand. Take new copies from Grove with `just vendor-cases <grove checkout>`, and the headers with them. The test only holds the copy to its own header, so run `just cases-drift <grove checkout>` on every case list bump and every radicle pin bump. It fails when a copy is not the file Grove has committed. Grove's source is not public yet, so only the maintainer can run `just cases-drift`, and until then the vendored file is the list the rule here is held to.

## Messages and docs

Anything a user reads, in the terminal, the README or the changelog, is written for someone who has never read the code:

- Short sentences, one idea each, separated by full stops.
- When a message points at something, say which thing specifically. Write "the repository", "your node" or the path.
- Avoid internal words such as signed refs, canonical refs or sigrefs. Prefer the words `rad` itself shows users.
- Say whether the user must act, and how.
- Keep every message true in every branch that prints it.
- Docs do not copy the code's cases (each refusal, each message). They state the rule and leave the details to the output.

## Commits

Conventional commits, lowercase subject in the imperative mood, under 72 characters, no body unless the reason is genuinely not derivable from the diff:

```
fix: refuse a merge whose revision is no longer the newest
feat: wait for a fresh fetch before judging a merge
docs: say why the unit is not enabled at install
```

## Releasing

Maintainer only, and not before the first publication. `just release <version>` bumps `Cargo.toml` and `Cargo.lock`, renames `CHANGELOG.md`'s `## [Unreleased]` heading to the version and its date, runs `just check`, then commits and tags `v<version>`, all locally. Pushing the tag is the publish, and with `push.followTags` on so is the next push of master: `.github/workflows/release.yml` builds every artifact, signs the checksums, refreshes the apt repository and pushes the crate. None of that has run yet, and `publish = false` in `Cargo.toml` stops the crate until it is removed.

A released changelog carries no empty `## [Unreleased]` heading. The first change after a release opens one, in the same commit that adds the first entry under it.

## Security

Do not open a public issue or pull request for a vulnerability. `SECURITY.md` says where to send it.
