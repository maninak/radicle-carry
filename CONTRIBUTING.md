# Contributing

The Radicle repository is [`rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P`](https://app.radicle.at/nodes/seed.radicle.at/rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P). Clone it with `rad clone rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P`.

Patches are welcome either way: `rad patch` against that clone, or a GitHub pull request.

**Issues live on Radicle only.** `rad issue open` in a clone of this repository. GitHub issues are turned off. If Radicle is not an option for you, the `#support` channel on the [Radicle Zulip](https://radicle.zulipchat.com) reaches the same person.

## Security

Do not open a public issue or pull request for a vulnerability. `SECURITY.md` says where to send it.

## Before you start

Open an issue for anything that changes behaviour, adds a command or touches the rule that decides what is pushed. Small fixes need no ceremony.

## Code

Match these habits:

- `thiserror` and a single `Error` enum. Never `anyhow`, because a caller that cannot tell one failure from another cannot act on either.
- No `unwrap`. `expect` carries a justification that reads as a proof: `expect("the vector parses")`, not `expect("should work")`.
- Enums over booleans and bare strings. A function taking `Scope` cannot be called with the wrong word.
- Wire formats parse tolerantly. An unknown field in the config file or in an event is ignored, not a failed read.
- Pure functions are kept apart from the ones that read the environment, so the logic is testable without a process to configure. `src/rule.rs` takes nothing from outside.
- Deterministic output. Sorted collections, no iteration order leaking into a file or a log line.
- Dependencies are added reluctantly and justified in the pull request. CI refuses a crate version or a GitHub Action younger than a week, except a version the pinned `radicle` crate was released with, and an action not pinned to a commit SHA. Run `just deps` before committing: it lists the actions that are behind and refuses any new crate version under a week old. Pin a refused one back with `cargo update -p <crate> --precise <older version>`. A security fix may be younger than a week. CI's dependency-age check fails on it, so say why in the pull request.
- **The `radicle` crate is pinned to one exact version, and `Cargo.lock` is seeded from heartwood's own lock**, so the crates under it match the ones it was tested with. Never run a blanket `cargo update`, because a newer crate under `radicle` has broken it before. Move the pin with a Radicle release, in its own commit: copy in the `Cargo.lock` the published `radicle` crate carries, set the version and its `sha256` in the integration matrix of `.github/workflows/ci.yml`, name it in SECURITY.md under Supported versions, then run `just integration` with that release's binaries on `PATH` and `just cases-drift <grove checkout>`.
- Test names are sentences about behaviour, in snake_case, with no `test_` prefix: `a_merge_by_a_grove_nobody_listed_is_refused`.
- Comments say *why*. The code already says what it does.

Every constraint states its reason. If you meet one whose reason is no longer true, say so and propose the change.

## Messages and docs

Anything a user reads, in the terminal, the README or the changelog, is written for someone who has never read the code:

- Short sentences, one idea each, separated by full stops.
- When a message points at something, say which thing. Write "the repository", "the Radicle CLI's node" or the path.
- Avoid internal words such as signed refs, canonical refs or sigrefs. Prefer the words `rad` itself shows users.
- Say whether the user must act, and how.
- Keep every message true in every branch that prints it.
- Docs state the rule and leave each refusal and message to the output.

## Commits

Conventional commits, lowercase subject in the imperative mood, under 72 characters, no body unless the diff cannot show the reason:

```
fix: refuse a merge whose revision is no longer the newest
feat: wait for a fresh fetch before judging a merge
docs: say why the unit is not enabled at install
```

## Checks

```sh
just check    # cargo fmt --check, the SECURITY.md audit map, the naming, message, shellcheck and cross-file pin checks, the README examples check, clippy, then the tests: what CI runs, in that order
```

CI also runs the formatting, clippy and tests on macOS and Windows, an MSRV check, a release binary and the Nix flake each built twice to match, a NixOS VM test of the module, a Debian package built and linted, the two-node integration suite against each Radicle release `.github/workflows/ci.yml` lists, and the advisory, action-pin and dependency-age checks. The cross-compiled release builds run only on master and on tags, not on a pull request. A pull request is ready when CI is green and the change carries a test that would have failed without it.

The integration tests start real `radicle-node` processes, so `rad`, `radicle-node` and `git-remote-rad` have to be on `PATH`, at a Radicle release `.github/workflows/ci.yml` lists.

**Every bug fix gets a test that would have caught the bug.** Prove it is not vacuous: flip what it asserts, watch it go red, put it back.

## The shared rule cases

`tests/fixtures/carrier-merge-cases.vendored` is the case list the Grove side tests its own copy of the rule against, `node-stamp-vectors.vendored` the stamps both sides read, and `report-vectors.vendored` the report both sides read and write. Each header names the Grove commit the file came from and the sha256 of the bytes after the header. Never edit them manually. Take new copies with `just vendor-cases <grove checkout>`, and run `just cases-drift <grove checkout>` on every fixture bump and every `radicle` pin bump, because the test only checks a copy against its own header. Grove's source is not public yet, so only the maintainer can run `just cases-drift`.

## The diagram

`docs/how-it-works.svg` is generated. Change its wording in `docs/make-diagram.py` and run `just diagram`. Editing the SVG manually breaks the padding the script measures. The script needs three Python packages in a venv: `python3 -m venv .venv && .venv/bin/pip install uharfbuzz fonttools brotli`, then `PATH=.venv/bin:$PATH just diagram`. The embedded font bytes depend on the installed fontTools and brotli, so a rerun can change the file without changing the picture. Commit it only with a wording change.

## Releasing

Maintainer only. In this order:

1. Run `just release <version>`.
2. Push master alone with `git push --no-follow-tags github master`, and wait for green CI on it. The release refuses a commit whose `test`, `integration`, `msrv`, `nix build` and `reproducible build` jobs have not passed, except a cancelled `test (macos-latest)`, and a failed artifact build or advisory stops it too, after the tag is already public. Push nothing else to master until CI finishes, because a new push cancels it. Run a cancelled or flaky job again with `gh run rerun <run id> --failed`. If it needs a fix, commit that on master (with its line in that version's changelog section if users can see it), move the still unpushed tag onto it with `git tag -f -a v<version> -m v<version>` and repeat this step. GitHub often has no free macOS machine and cancels a macOS job before it starts. Run it again or go on without it, decided each time by whether the changes could behave differently on macOS.
3. Check that https://github.com/maninak/radicle-carry/blob/master/docs/after-a-restore.md opens, because `rad carry` prints that link.
4. Push the tag with `git push github v<version>`, which publishes.
5. Once the release workflow is green, push master to `rad`. If it fails partway, run `gh run rerun <run id> --failed`. Never rerun all its jobs or dispatch a tag whose release is public, because that replaces published files with different bytes.

The recipe bumps `Cargo.toml` and `Cargo.lock`, turns `CHANGELOG.md`'s `## [Unreleased]` heading into the version and its date, runs `just check`, then commits and tags `v<version>`, all locally. Pushing the tag publishes: `.github/workflows/release.yml` builds every artifact, signs the checksums, refreshes the apt repository and pushes the crate. With `push.followTags` on, a push of master without `--no-follow-tags` pushes the tag too, and so publishes.

A released changelog carries no empty `## [Unreleased]` heading. The first change after a release opens one, in the same commit that adds the first entry under it.
