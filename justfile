# rad-carry. `just` lists these; `just <name>` runs one.

default:
    @just --list

# The workflow runs these same `ci/` checks, and `ci/pins.sh` holds the two lists equal

# What CI runs on every push, in the order that fails fastest
check: fmt-check audit-map names messages shell pins examples-check lint test

# Every file SECURITY.md sends a reviewer to still exists
audit-map:
    ci/audit-map.sh

# No user-facing message has a run of spaces left by a dropped line continuation, and no file
# says the word `ci/messages.sh` bans for a push
messages:
    ci/messages.sh

# Draw the README's example output from the real code, in colour, into docs/
examples:
    docs/make-examples.sh

# Redraw docs/how-it-works.svg from docs/make-diagram.py, which shapes the text on the font in
# docs/fonts/. Needs the Python packages uharfbuzz, fonttools and brotli (see CONTRIBUTING.md)
diagram:
    python3 docs/make-diagram.py

# The CI check, so the workflow and this recipe run one script. It builds with the same flags as
# `test`, so it reuses that build, and a temporary directory keeps docs/ untouched.

# Fail when docs/example-* are not what the code prints now
examples-check:
    ci/examples-check.sh

# Three naming rules over the Rust tree
names:
    ci/names.sh

# Every tracked shell script through shellcheck
shell:
    ci/shell.sh

# Facts written in several files still agree
pins:
    ci/pins.sh

# Copy Grove's shared fixtures in (the carrier merge case list, the node stamp vectors and the stop
# request vectors), each with a header naming its commit and sha256, so the code here and Grove's
# run the same bytes. Vendor from a committed Grove checkout.
vendor-cases grove:
    #!/usr/bin/env sh
    set -eu
    commit=$(git -C "{{grove}}" rev-parse HEAD)
    for name in carrier-merge-cases node-stamp-vectors stop-request-vectors; do
        src=packages/core/test/fixtures/$name.json
        if [ ! -f "{{grove}}/$src" ]; then
            echo "{{grove}} has no $src" >&2
            exit 1
        fi
        if [ -n "$(git -C "{{grove}}" status --porcelain -- "$src")" ]; then
            echo "$src is untracked or changed in {{grove}}, so no commit names these bytes" >&2
            exit 1
        fi
        out=tests/fixtures/$name.vendored
        {
            echo "grove-commit: $commit"
            echo "grove-path: $src"
            echo "sha256: $(sha256sum "{{grove}}/$src" | cut -d' ' -f1)"
            echo
            cat "{{grove}}/$src"
        } >"$out.tmp"
        mv "$out.tmp" "$out"
        echo "vendored $src at $commit"
    done

# The tests only hold the vendored bytes to their own headers, so this is the one check that the
# copies here are still Grove's. Run it on every fixture bump and every radicle pin bump.

# Fail unless each of Grove's fixtures at the checkout's HEAD has the sha256 its vendored header names
cases-drift grove:
    #!/usr/bin/env sh
    set -eu
    for name in carrier-merge-cases node-stamp-vectors stop-request-vectors; do
        src=packages/core/test/fixtures/$name.json
        want=$(sed -n 's/^sha256: //p' "tests/fixtures/$name.vendored")
        if ! git -C "{{grove}}" cat-file -e "HEAD:$src" 2>/dev/null; then
            echo "{{grove}} has no $src at HEAD, so nothing committed can match" >&2
            exit 1
        fi
        have=$(git -C "{{grove}}" show "HEAD:$src" | sha256sum | cut -d' ' -f1)
        if [ "$have" != "$want" ]; then
            echo "drift: Grove's HEAD has $have for $name, the vendored header names $want. Re-vendor with 'just vendor-cases {{grove}}'." >&2
            exit 1
        fi
    done
    echo "the vendored fixtures are Grove's at $(git -C "{{grove}}" rev-parse --short HEAD)"

# Needs rad, radicle-node and git-remote-rad at the pinned release, jq, ss and sqlite3. A
# scratch dir keeps the run's nodes and logs there. About ten minutes.

# Run tests/two_nodes.sh, six local nodes on 127.0.0.1
integration scratch="":
    cargo build --locked --bin rad-carry --example carry_sim
    tests/two_nodes.sh {{quote(target_dir / "debug" / "rad-carry")}} {{quote(target_dir / "debug" / "examples" / "carry_sim")}} {{ if scratch == "" { "" } else { quote(scratch) } }}

# A blanket `cargo update` is not here, because Cargo.lock was seeded from heartwood's own lock
# so that the crates under `radicle` match the ones it was built and tested with, and a free
# bump breaks it (indexmap 2.14 does). Move one crate at a time, with
# `cargo update -p <crate> --precise <version>`. Fix a refusal below the same way, with an
# older version.

# List stale actions, then refuse any crate in the lockfile under a week old
deps:
    -./.github/outdated-action-pins.sh
    ./.github/check-lockfile-age.py --base HEAD

# Fail on any advisory the lockfile has that `.cargo/audit.toml` does not explain, which CI's
# `advisories` job and the release workflow run too
audit:
    cargo audit

fmt:
    cargo fmt

fmt-check:
    cargo fmt --check

# `--locked` and `-D warnings` match CI, so a widened Cargo.toml requirement or a warning fails
# here too. RUSTFLAGS splits on whitespace, which is safe here because neither word is a path.

# Clippy over every target, as CI runs it
lint:
    RUSTFLAGS="-D warnings" cargo clippy --all-targets --locked

test:
    RUSTFLAGS="-D warnings" cargo test --locked

# `cargo build` writes here, and CARGO_TARGET_DIR moves it, so the recipe asks for the same place
target_dir := env("CARGO_TARGET_DIR", "target")
bin := target_dir / "release" / "rad-carry"

# Generate the man page, shell completions and the Debian changelog
generated: build
    mkdir -p packaging/generated
    {{quote(bin)}} man > packaging/generated/rad-carry.1
    {{quote(bin)}} completions bash > packaging/generated/rad-carry.bash
    {{quote(bin)}} completions zsh > packaging/generated/_rad-carry
    {{quote(bin)}} completions fish > packaging/generated/rad-carry.fish
    printf 'radicle-carry (%s-1) stable; urgency=medium\n\n  * Upstream release %s. The changelog for it is CHANGELOG.md at https://github.com/maninak/radicle-carry.\n\n -- Konstantinos Maninakis <info@radicle.tools>  %s\n' "$(just version)" "$(just version)" "$(just rfc-date)" > packaging/generated/changelog.Debian

# The version in Cargo.toml, which names every artifact
version:
    @grep -m1 '^version' Cargo.toml | cut -d'"' -f2

# Reading the clock would make two builds of one commit produce two different .deb files

# The timestamp every generated artifact uses: SOURCE_DATE_EPOCH, else the commit's time
epoch:
    @echo "${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct 2>/dev/null || echo 0)}"

# UTC keeps the builder's timezone out of the package. GNU and BSD `date` spell "this epoch
# second" differently, and macOS builds run this too.

# The epoch as an RFC 2822 date in UTC, the format a Debian changelog requires
rfc-date:
    @TZ=UTC date -R -d "@$(just epoch)" 2>/dev/null || TZ=UTC date -R -r "$(just epoch)"

# Build twice from scratch and prove the two binaries are the same file
repro:
    #!/usr/bin/env bash
    set -euo pipefail
    first=$(mktemp -d) && second=$(mktemp -d)
    CARGO_TARGET_DIR=$first just build-repro
    CARGO_TARGET_DIR=$second just build-repro
    a=$(sha256sum "$first/release/rad-carry" | cut -d" " -f1)
    b=$(sha256sum "$second/release/rad-carry" | cut -d" " -f1)
    rm -rf "$first" "$second"
    echo "first  $a"
    echo "second $b"
    [ "$a" = "$b" ] && echo "reproducible" || { echo "NOT reproducible" >&2; exit 1; }

# Both builds run from one copy of the tracked tree, the second with its own CARGO_HOME. On a
# toolchain without the target, as on a fresh CI runner, cross installs the target for the first
# and adds rust-src for the second. Elsewhere both builds see the same toolchain, so each binary
# is also searched for std's source under /rust and for the checkout's path, which fails on any
# machine. Needs cross 0.2.5 and docker, as a release build does.

# Build the x86_64 musl release binary through cross twice from one clean checkout path, the
# second with its own cargo home, and prove the two are the same file. No CI job runs it yet.
repro-musl:
    #!/usr/bin/env bash
    set -euo pipefail
    target=x86_64-unknown-linux-musl
    # The copy has no history to take the epoch from
    SOURCE_DATE_EPOCH="$(just epoch)"
    export SOURCE_DATE_EPOCH
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    mkdir -p "$work/rad-carry" "$work/cargo"
    git ls-files -z | tar --null -T - -cf - | tar -xf - -C "$work/rad-carry"
    leaks() {
        if grep -qaF -e /rust/lib/rustlib/src -e "$work" "$1"; then
            echo "$1 names std's source under /rust or the checkout's path" >&2
            exit 1
        fi
    }
    (cd "$work/rad-carry" && just build-cross "$target")
    cp "$work/rad-carry/target/$target/release/rad-carry" "$work/first"
    leaks "$work/first"
    rm -rf "$work/rad-carry/target"
    (cd "$work/rad-carry" && CARGO_HOME="$work/cargo" just build-cross "$target")
    leaks "$work/rad-carry/target/$target/release/rad-carry"
    a=$(sha256sum "$work/first" | cut -d" " -f1)
    b=$(sha256sum "$work/rad-carry/target/$target/release/rad-carry" | cut -d" " -f1)
    echo "first  $a"
    echo "second $b"
    [ "$a" = "$b" ] && echo "reproducible" || { echo "NOT reproducible" >&2; exit 1; }

# cross 0.2.5 mounts this checkout at /project, target/ at /target, the cargo home at /cargo and
# the host toolchain at /rust. A path dependency outside the workspace, a Cross.toml volume or a
# run from outside the checkout makes it mount the checkout at its own path instead, which the
# first remap covers for rustc. Cross.toml passes the variables on.

# A release build for a cross target, as the release ships it
build-cross target:
    #!/usr/bin/env bash
    set -euo pipefail
    export SOURCE_DATE_EPOCH="$(just epoch)" LIBZ_SYS_STATIC=1
    # cross adds the toolchain's `rust-src` component on any run after the one that installed
    # the target, and with it installed rustc names std's source by its real path under /rust,
    # so the second remap puts back the /rustc/<hash> path a toolchain without it writes
    hash="$(rustc -vV | sed -n 's/^commit-hash: //p')"
    [ -n "$hash" ] || { echo "rustc -vV printed no commit-hash" >&2; exit 1; }
    # CARGO_ENCODED_RUSTFLAGS, because the checkout's path may contain a space
    export CARGO_ENCODED_RUSTFLAGS="$(printf -- '--remap-path-prefix=%s=/build\x1f--remap-path-prefix=/rust/lib/rustlib/src/rust=/rustc/%s' "$PWD" "$hash")"
    cross build --release --locked --target "{{target}}"

# A release build with every source of build-machine noise removed
build-repro:
    #!/usr/bin/env bash
    set -euo pipefail
    export SOURCE_DATE_EPOCH="$(just epoch)"
    # CARGO_ENCODED_RUSTFLAGS, because RUSTFLAGS splits on whitespace and a checkout path with
    # a space in it would break the flags. The third prefix puts the std source back at the
    # path rustc writes when the `rust-src` component is not installed, because with it
    # installed the binary names the builder's rustup directory instead.
    sysroot="$(rustc --print sysroot)"
    hash="$(rustc -vV | sed -n 's/^commit-hash: //p')"
    [ -n "$hash" ] || { echo "rustc -vV printed no commit-hash" >&2; exit 1; }
    export CARGO_ENCODED_RUSTFLAGS="$(printf -- '--remap-path-prefix=%s=/build\x1f--remap-path-prefix=%s=/cargo\x1f--remap-path-prefix=%s/lib/rustlib/src/rust=/rustc/%s' "$PWD" "${CARGO_HOME:-$HOME/.cargo}" "$sysroot" "$hash")"
    # libz-sys links the host's zlib whenever one is installed and builds its own copy
    # otherwise, so without this the bytes depend on what the builder has installed
    export LIBZ_SYS_STATIC=1
    cargo build --release --locked

build:
    cargo build --release

# Build a .deb of the working tree
deb: generated
    cargo deb --no-build

# Build an .rpm of the working tree
rpm: generated
    cargo generate-rpm

# Run lintian over the package this repository builds natively
lint-deb: deb
    just lint-deb-at {{quote(target_dir / "debian")}}

# The suppressed tags, in order. This package is not uploaded to Debian. A musl build is
# static by design, and lintian grades that an error on a foreign architecture. A static-pie
# binary is an ET_DYN ELF, which lintian reads as a shared library with no dependencies.

# Run lintian over a package built anywhere, which is how the release checks a cross-built one
lint-deb-at dir:
    lintian --suppress-tags initial-upload-closes-no-bugs \
        --suppress-tags statically-linked-binary \
        --suppress-tags shared-library-lacks-prerequisites \
        {{quote(dir)}}/*.deb

# The same layout the `binaries` job archives, so a local tarball and a release one agree.

# Build the release tarball for one target, as CI does
dist target=`rustc -vV | sed -n 's|host: ||p'`: generated
    cargo build --release --target {{target}}
    rm -rf dist/rad-carry-{{target}}
    mkdir -p dist/rad-carry-{{target}}
    cp {{quote(target_dir / target / "release" / "rad-carry")}} dist/rad-carry-{{target}}/
    cp README.md SECURITY.md CHANGELOG.md LICENSE-MIT LICENSE-APACHE dist/rad-carry-{{target}}/
    cp -R docs dist/rad-carry-{{target}}/docs
    cp -R packaging/generated dist/rad-carry-{{target}}/generated
    rm dist/rad-carry-{{target}}/generated/changelog.Debian
    tar -czf dist/rad-carry-{{target}}.tar.gz -C dist rad-carry-{{target}}
    rm -rf dist/rad-carry-{{target}}
    cd dist && { command -v sha256sum >/dev/null && sha256sum rad-carry-{{target}}.tar.gz || shasum -a 256 rad-carry-{{target}}.tar.gz; } >> sha256sums.txt

# Install into ~/.local/bin with completions and the man page
install-local: generated
    mkdir -p ~/.local/bin ~/.local/share/man/man1 ~/.local/share/bash-completion/completions ~/.local/share/zsh/site-functions ~/.local/share/fish/vendor_completions.d
    install -m755 {{quote(bin)}} ~/.local/bin/rad-carry
    install -m644 packaging/generated/rad-carry.1 ~/.local/share/man/man1/rad-carry.1
    install -m644 packaging/generated/rad-carry.bash ~/.local/share/bash-completion/completions/rad-carry
    install -m644 packaging/generated/_rad-carry ~/.local/share/zsh/site-functions/_rad-carry
    install -m644 packaging/generated/rad-carry.fish ~/.local/share/fish/vendor_completions.d/rad-carry.fish
    # No backticks in this message, because they run as a command, and the natural one here
    # would run `rad carry` against the caller's own node
    @echo "installed; 'rad carry' works once ~/.local/bin is on PATH"
    @echo "zsh: add ~/.local/share/zsh/site-functions to fpath before compinit (fpath=(~/.local/share/zsh/site-functions \$fpath))"

clean:
    cargo clean
    rm -rf packaging/generated dist

# Pushing the tag starts the publish, and crates.io cannot take one back, so this stops
# before the push. With `push.followTags` on, the next push of master carries the tag too, so
# that push is the publish.

# Bump the version, stamp the changelog and tag the release locally
release version:
    #!/usr/bin/env bash
    set -euo pipefail
    v="{{version}}"
    printf '%s' "$v" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$' \
        || { echo "not a release version: $v, expected MAJOR.MINOR.PATCH[-prerelease]" >&2; exit 1; }
    # The README marks what waits for a release with `TODO before publish`. grep exits 1 only
    # when it read the file and found none of them
    rc=0; grep -nE 'TODO before publish' README.md || rc=$?
    [ "$rc" -eq 1 ] \
        || { echo "README.md still has the placeholders above, or could not be read. Fill them in before a release." >&2; exit 1; }
    # The release workflow's crates.io dry run fails on it, after the tag is already public
    ! grep -q '^publish = false' Cargo.toml \
        || { echo "Cargo.toml has publish = false, so the crate job would refuse" >&2; exit 1; }
    [ "$(git branch --show-current)" = master ] \
        || { echo "releases are cut from master" >&2; exit 1; }
    git diff --quiet && git diff --cached --quiet \
        || { echo "uncommitted changes; the release commit carries only the bump" >&2; exit 1; }
    ! git rev-parse -q --verify "refs/tags/v$v" > /dev/null \
        || { echo "v$v already exists as a tag" >&2; exit 1; }
    # An empty [Unreleased] would make the release page quote a blank section
    awk '/^## \[Unreleased\]/ { p = 1; next } p && /^## / { exit } p && NF { hit = 1 }
         END { exit !hit }' CHANGELOG.md \
        || { echo "CHANGELOG.md has no '## [Unreleased]' section with anything in it. Write" \
                  "what changed there first: a release renames that heading and leaves none" \
                  "behind, so the next change is what opens the next one." >&2; exit 1; }

    # A failure past this point puts the three files back, so the next run passes its own
    # clean-tree check
    trap 'git checkout -- Cargo.toml Cargo.lock CHANGELOG.md' ERR

    # `sed -i` spells its backup suffix differently on GNU and BSD
    awk -v v="$v" '!done && /^version = / { print "version = \"" v "\""; done = 1; next } { print }' \
        Cargo.toml > Cargo.toml.next && mv Cargo.toml.next Cargo.toml
    # --offline, so a release bump pulls in no dependency update
    cargo update --workspace --offline
    # [Unreleased] becomes the released heading, and the next change adds it back.
    # release.yml greps for the `## [<version>]` shape.
    awk -v v="$v" -v day="$(date -u +%F)" \
        '!done && /^## \[Unreleased\]/ { print "## [" v "] - " day; done = 1; next } { print }' \
        CHANGELOG.md > CHANGELOG.md.next && mv CHANGELOG.md.next CHANGELOG.md
    just check
    just audit
    # The commit takes these three, so a later failure must not put them back
    trap - ERR
    git add Cargo.toml Cargo.lock CHANGELOG.md
    git commit -m "chore: release $v"
    git tag -a "v$v" -m "v$v"
    echo
    echo "v$v is committed and tagged, and nothing has left this machine. Read it with"
    echo "'git show v$v'. Pushing the tag publishes it: crates.io, apt and the GitHub release."
