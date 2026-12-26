#!/usr/bin/env python3
# Runs locally through `just deps` and in CI.
"""Refuse a dependency version published less than `--min-age-days` (default 7) days ago.

A version the pinned `radicle` crate was itself released with is exempt, because this program
follows each Radicle release at once.

Given `--base`, it checks only versions added since that ref, because an existing pin only
ever gets older. Without `--base`, or with `--all`, it sweeps the whole lockfile, spacing
requests a second apart for the crates.io rate limit.
"""

import argparse
import datetime as dt
import io
import json
import re
import subprocess
import sys
import tarfile
import time
import urllib.error
import urllib.request

# crates.io asks automated clients to identify themselves and say where to complain
USER_AGENT = "radicle-carry-ci (https://github.com/maninak/radicle-carry)"
PACKAGE = re.compile(r"^\[\[package\]\]$")
FIELD = re.compile(r'^(name|version|source) = "(.*)"$')


def released_with_radicle(current):
    """Return every (name, version) in the Cargo.lock the pinned `radicle` crate carries."""
    pinned = next(entry for entry in current if entry[0] == "radicle")
    name = f"radicle-{pinned[1]}"
    url = f"https://static.crates.io/crates/radicle/{name}.crate"
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(request, timeout=30) as response:
        crate = tarfile.open(fileobj=io.BytesIO(response.read()), mode="r:gz")
    lock = crate.extractfile(f"{name}/Cargo.lock").read().decode()
    return packages(lock) | {pinned}


def packages(text):
    """Return every registry-sourced (name, version) in a Cargo.lock.

    An entry with no `source` is a workspace member, and a git or path source is not on
    crates.io.
    """
    found, current = set(), {}
    for line in text.splitlines():
        if PACKAGE.match(line):
            if current.get("source", "").startswith("registry+"):
                found.add((current["name"], current["version"]))
            current = {}
            continue
        match = FIELD.match(line)
        if match:
            current[match.group(1)] = match.group(2)
    if current.get("source", "").startswith("registry+"):
        found.add((current["name"], current["version"]))
    return found


def published(name, version):
    """Return when crates.io published this exact version, and whether it is yanked."""
    url = f"https://crates.io/api/v1/crates/{name}/{version}"
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(request, timeout=30) as response:
        body = json.load(response)["version"]
    created = dt.datetime.strptime(body["created_at"][:19], "%Y-%m-%dT%H:%M:%S")
    return created.replace(tzinfo=dt.timezone.utc), bool(body.get("yanked"))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--base", help="git ref whose Cargo.lock this one is compared against")
    parser.add_argument("--all", action="store_true", help="check every entry, not just the new ones")
    parser.add_argument("--min-age-days", type=int, default=7)
    args = parser.parse_args()

    current = packages(open("Cargo.lock").read())
    if args.all or not args.base:
        subjects = current
        scope = "every entry"
    else:
        try:
            before = subprocess.run(
                ["git", "show", f"{args.base}:Cargo.lock"],
                capture_output=True, text=True, check=True,
            ).stdout
        except subprocess.CalledProcessError:
            # The base has no lockfile, so every entry is new
            before = ""
        subjects = current - packages(before)
        scope = f"what this changes against {args.base}"

    if not subjects:
        print(f"no dependency versions added ({scope})", flush=True)
        return 0

    exempt = subjects & released_with_radicle(current)
    if exempt:
        print(f"{len(exempt)} came with the pinned Radicle release, so any age will do for them")

    noun = "version" if len(subjects) == 1 else "versions"
    print(f"checking {len(subjects)} dependency {noun} ({scope})", flush=True)
    now = dt.datetime.now(dt.timezone.utc)
    status = 0
    for index, (name, version) in enumerate(sorted(subjects)):
        if index:
            time.sleep(1)
        try:
            created, yanked = published(name, version)
        except urllib.error.HTTPError as error:
            print(f"  {name} {version}: crates.io answered {error.code}", file=sys.stderr)
            status = 1
            continue
        age = (now - created).days
        if age < args.min_age_days and (name, version) not in exempt:
            print(
                f"  {name} {version} was published {age} days ago, minimum is {args.min_age_days}",
                file=sys.stderr,
            )
            status = 1
        # A yank is reported and never fatal, because it falls on a lockfile that was fine when
        # written and would turn an unrelated change red
        if yanked:
            print(f"::warning::{name} {version} has been yanked from crates.io")

    if status == 0:
        print(f"every other added dependency version is at least {args.min_age_days} days old")
    return status


if __name__ == "__main__":
    sys.exit(main())
