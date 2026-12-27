#!/usr/bin/env python3
"""Cuts into slices a gate's mutation testing and its fuzzing, as matrices for the workflow.

Usage: slices.py BASE OUTPUT [--packages A,B] [--re REGEX]

Lists the mutants of what changed in `crates/` between BASE and HEAD (`cargo mutants
--in-diff`), of the packages named only if any are, and of those only the ones whose name
matches REGEX if one is given (cargo-mutants' `--re`). Groups them by package and by the tests
that cover their files (`mutants-tests.txt`), and cuts each group into slices of about
`PER_SLICE` mutants, fewer for a package whose mutants are slow to test (`SLOW`). Writes
`mutants=<json>` and `fuzz=<json>` to OUTPUT, the file `$GITHUB_OUTPUT` names, and the diff to
`gate.diff`, which each slice makes again from the same commits.
"""

import argparse
import fnmatch
import json
import math
import pathlib
import re
import subprocess
import sys

PER_SLICE = 40
# Packages whose mutants each take minutes (each builds and runs many slow test programs), and
# how many of them a slice holds, so that a slice ends well within the job's time limit.
SLOW = {"urd-cli": 12}
# How a package's tests are built for its mutants: an optimization level, and whether the
# build is incremental. A little optimization runs tests several times faster, for a little
# more to build. The command line's tests run in seconds, but each of its test programs takes
# minutes to build: unoptimized and incremental, a mutant builds again only what it changed.
PROFILE = {"urd-cli": {"opt": "0", "incremental": "1"}}
DEFAULT_PROFILE = {"opt": "1", "incremental": "0"}
# Packages every file of which has a line in `mutants-tests.txt`: running all their tests
# for each mutant takes most of an hour, so a file left out is warned about.
EVERY_FILE_MAPPED = {"urd-cli"}
HERE = pathlib.Path(__file__).resolve().parent


def rules():
    """The lines of `mutants-tests.txt`: a glob of paths, then the cargo arguments of its tests."""
    found = []
    for line in (HERE / "mutants-tests.txt").read_text().splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        glob, _, args = line.partition(" ")
        found.append((glob, args.strip()))
    return found


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("base")
    parser.add_argument("output")
    parser.add_argument("--packages", default="", help="comma-separated; all if empty")
    parser.add_argument("--re", default="", help="only the mutants whose name matches")
    options = parser.parse_args()
    packages = [p.strip() for p in options.packages.split(",") if p.strip()]
    if packages:
        metadata = subprocess.run(
            ["cargo", "metadata", "--no-deps", "--format-version=1"],
            capture_output=True, text=True, check=True,
        ).stdout
        known = {p["name"] for p in json.loads(metadata)["packages"]}
        unknown = sorted(set(packages) - known)
        if unknown:
            sys.exit(f"no such package: {', '.join(unknown)}")

    diff = subprocess.run(
        ["git", "diff", options.base, "HEAD", "--", "crates/"],
        capture_output=True, text=True, check=True,
    ).stdout
    pathlib.Path("gate.diff").write_text(diff)
    mutants = []
    if diff.strip():
        command = ["cargo", "mutants", "--in-diff", "gate.diff", "--list", "--json"]
        command += [f"--package={p}" for p in packages]
        if options.re:
            command += ["--re", options.re]
        listed = subprocess.run(command, capture_output=True, text=True, check=True).stdout
        # Nothing at all, rather than [], when the packages named have no mutant there.
        mutants = json.loads(listed) if listed.strip() else []
    if options.re:
        # cargo-mutants 27.1 keeps its "delete field" mutants whatever `--re` says: a slice
        # tests those of its files too, but a file that has only those gets no slice.
        pattern = re.compile(options.re)
        files = {m["file"] for m in mutants if pattern.search(m["name"])}
        mutants = [m for m in mutants if m["file"] in files]

    the_rules = rules()
    # (package, the cargo arguments of its tests) -> (its files, how many mutants)
    groups = {}
    unmapped = set()
    for mutant in mutants:
        args = next((a for g, a in the_rules if fnmatch.fnmatch(mutant["file"], g)), None)
        if args is None:
            args = ""
            if mutant["package"] in EVERY_FILE_MAPPED:
                unmapped.add(mutant["file"])
        files, count = groups.get((mutant["package"], args), (set(), 0))
        files.add(mutant["file"])
        groups[(mutant["package"], args)] = (files, count + 1)
    for file in sorted(unmapped):
        print(f"::warning file={file}::no line of .github/gate/mutants-tests.txt names "
              "this file: each of its mutants builds and runs every test of its package")

    slices = []
    for (package, args), (files, count) in sorted(groups.items()):
        n = max(1, math.ceil(count / SLOW.get(package, PER_SLICE)))
        profile = PROFILE.get(package, DEFAULT_PROFILE)
        for k in range(n):
            slices.append({
                "name": f"{package} {k + 1}/{n} ({count})",
                "package": package,
                "files": " ".join(sorted(files)),
                "args": args,
                "shard": f"{k}/{n}",
                "opt": profile["opt"],
                "incremental": profile["incremental"],
            })

    targets = sorted(p.stem for p in pathlib.Path("fuzz/fuzz_targets").glob("*.rs"))
    with open(options.output, "a") as out:
        out.write(f"mutants={json.dumps(slices)}\n")
        out.write(f"fuzz={json.dumps(targets)}\n")
    print(f"{len(mutants)} mutants in {len(slices)} slices; {len(targets)} fuzz targets")
    for s in slices:
        print(f"  {s['name']}: {s['args'] or 'all the tests of the package'}")


if __name__ == "__main__":
    main()
