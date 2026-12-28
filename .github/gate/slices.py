#!/usr/bin/env python3
"""Cuts into slices a gate's mutation testing and its fuzzing, as matrices for the workflow.

Usage: slices.py BASE OUTPUT [--packages A,B] [--re REGEX]

Lists the mutants of what changed in `crates/` between BASE and HEAD (`cargo mutants
--in-diff`), of the packages named only if any are, and of those only the ones whose name
matches REGEX if one is given (cargo-mutants' `--re`). Groups them by package and by the tests
that cover their files (`mutants-tests.txt`), and cuts each group into slices of at most
`PER_SLICE` mutants, fewer where `TIMES` says that many would take more than `BUDGET`. Writes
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
# The seconds a slice plans for, of the job's 300 minutes: room for a slower runner, and for
# mutants that run into the test timeout (600 s).
BUDGET = 3 * 3600
# Packages whose mutants take minutes, timed on a runner: the seconds a slice takes before its
# first mutant (the dependencies, built when the cache holds none, then its tests), then for
# each mutant, seconds for each test program it builds (the library's unit tests count as one)
# and seconds besides. The command line, unoptimized, took 42 s a mutant for one program,
# 65 s for two, 76 to 123 s for nine or ten, 171 s for fifteen, and 1.5 to 4 min to start.
#
# The FUSE crate and the node, at optimization level 1, from the durations of each mutant's
# build and tests in `outcomes.json`, over one run's 411 and 1028 mutants. FUSE: 3 s to
# build its six programs (2.3 to 4.3), 0.2 s of tests, 20 to 50 s to start; unoptimized on a
# laptop, its builds took half as long, its tests a little longer. 5% of its mutants stop a
# session from answering, which its tests give up on within 90 s: 5 s a mutant besides. The
# node, with two programs: 68 s to build and 6 s of tests with the mount's tests, 82 s and
# 4 s with the node's; with three, 118 s and 10 s; 1.5 to 3.5 min to start. Unoptimized on a
# laptop, its builds took a fifth to a half as long, its tests as long with the mount's and
# four to eight times as long with the node's: 15 s a program and 15 s besides.
TIMES = {"urd-cli": (300, 30, 10), "urd-fuse": (60, 5, 1), "urd-node": (300, 15, 15)}
# The optimization level a package's tests are built with for its mutants: 1 by default, as a
# little optimization runs tests several times faster for a little more to build. The command
# line's tests run in seconds, but optimized, its test programs take many minutes to build: as
# measured on a runner, a mutant of it built in 11 to 53 minutes, and unoptimized in 30 s to 3.
# The node's and the FUSE crate's mutants spent over 90% of their time building (above).
OPT_LEVEL = {"urd-cli": "0", "urd-fuse": "0", "urd-node": "0"}
# Packages every file of which has a line in `mutants-tests.txt`, as each of their mutants
# would otherwise build and run some 40 test programs: a file left out is warned about.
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


def programs(args, targets):
    """How many test programs `cargo test` builds with `args`, out of `targets`, all if none."""
    named = [a for a in args.split() if a == "--lib" or a.startswith("--test=")]
    return len(named) if named else targets


def estimate(package, args, targets, count):
    """The seconds a slice of `count` mutants of `package` testing with `args` takes, if known."""
    if package not in TIMES:
        return None
    start, each, per_program = TIMES[package]
    return start + count * (each + per_program * programs(args, targets))


def per_slice(package, args, targets):
    """How many mutants of `package` testing with `args` a slice holds."""
    if package not in TIMES:
        return PER_SLICE
    one = estimate(package, args, targets, 1) - estimate(package, args, targets, 0)
    return max(1, min(PER_SLICE, (BUDGET - TIMES[package][0]) // one))


def label(package, files):
    """A short name of a group's files, for the name of its slices."""
    first = sorted(files)[0].removeprefix(f"crates/{package}/").removeprefix("src/")
    return first if len(files) == 1 else f"{first} +{len(files) - 1}"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("base")
    parser.add_argument("output")
    parser.add_argument("--packages", default="", help="comma-separated; all if empty")
    parser.add_argument("--re", default="", help="only the mutants whose name matches")
    options = parser.parse_args()
    packages = [p.strip() for p in options.packages.split(",") if p.strip()]
    metadata = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version=1"],
        capture_output=True, text=True, check=True,
    ).stdout
    # How many targets of each package `cargo test` builds and runs.
    test_targets = {
        p["name"]: sum(1 for t in p["targets"] if {"lib", "bin", "test"} & set(t["kind"]))
        for p in json.loads(metadata)["packages"]
    }
    unknown = sorted(set(packages) - set(test_targets))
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
    estimates = []
    for (package, args), (files, count) in sorted(groups.items()):
        n = math.ceil(count / per_slice(package, args, test_targets[package]))
        seconds = estimate(package, args, test_targets[package], math.ceil(count / n))
        for k in range(n):
            estimates.append(f" ~{seconds // 60} min" if seconds else "")
            slices.append({
                "name": f"{package} {label(package, files)} {k + 1}/{n} ({count})",
                "package": package,
                "files": " ".join(sorted(files)),
                "args": args,
                "shard": f"{k}/{n}",
                "opt": OPT_LEVEL.get(package, "1"),
            })

    targets = sorted(p.stem for p in pathlib.Path("fuzz/fuzz_targets").glob("*.rs"))
    with open(options.output, "a") as out:
        out.write(f"mutants={json.dumps(slices)}\n")
        out.write(f"fuzz={json.dumps(targets)}\n")
    print(f"{len(mutants)} mutants in {len(slices)} slices; {len(targets)} fuzz targets")
    for s, estimated in zip(slices, estimates):
        print(f"  {s['name']}{estimated}: {s['args'] or 'all the tests of the package'}")


if __name__ == "__main__":
    main()
