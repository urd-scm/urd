#!/usr/bin/env python3
"""Cuts into slices a gate's mutation testing and its fuzzing, as matrices for the workflow.

Usage: slices.py BASE OUTPUT

Lists the mutants of what changed in `crates/` between BASE and HEAD (`cargo mutants
--in-diff`), groups them by package and by the tests that cover their files
(`mutants-tests.txt`), and cuts each group into slices of about `PER_SLICE` mutants, fewer
for a package whose mutants are slow to test (`SLOW`). Writes
`mutants=<json>` and `fuzz=<json>` to OUTPUT, the file `$GITHUB_OUTPUT` names, and the diff to
`gate.diff`, which each slice makes again from the same commits.
"""

import fnmatch
import json
import math
import pathlib
import subprocess
import sys

PER_SLICE = 40
# Packages whose mutants each take minutes (each builds and runs many slow test programs), and
# how many of them a slice holds, so that a slice ends well within the job's time limit.
SLOW = {"urd-cli": 12}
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
    base, output = sys.argv[1], sys.argv[2]
    diff = subprocess.run(
        ["git", "diff", base, "HEAD", "--", "crates/"],
        capture_output=True, text=True, check=True,
    ).stdout
    pathlib.Path("gate.diff").write_text(diff)
    mutants = []
    if diff.strip():
        listed = subprocess.run(
            ["cargo", "mutants", "--in-diff", "gate.diff", "--list", "--json"],
            capture_output=True, text=True, check=True,
        ).stdout
        mutants = json.loads(listed)

    the_rules = rules()
    # (package, the cargo arguments of its tests) -> (its files, how many mutants)
    groups = {}
    for mutant in mutants:
        args = next((a for g, a in the_rules if fnmatch.fnmatch(mutant["file"], g)), "")
        files, count = groups.get((mutant["package"], args), (set(), 0))
        files.add(mutant["file"])
        groups[(mutant["package"], args)] = (files, count + 1)

    slices = []
    for (package, args), (files, count) in sorted(groups.items()):
        n = max(1, math.ceil(count / SLOW.get(package, PER_SLICE)))
        for k in range(n):
            slices.append({
                "name": f"{package} {k + 1}/{n} ({count})",
                "package": package,
                "files": " ".join(sorted(files)),
                "args": args,
                "shard": f"{k}/{n}",
            })

    targets = sorted(p.stem for p in pathlib.Path("fuzz/fuzz_targets").glob("*.rs"))
    with open(output, "a") as out:
        out.write(f"mutants={json.dumps(slices)}\n")
        out.write(f"fuzz={json.dumps(targets)}\n")
    print(f"{len(mutants)} mutants in {len(slices)} slices; {len(targets)} fuzz targets")
    for s in slices:
        print(f"  {s['name']}: {s['args'] or 'all the tests of the package'}")


if __name__ == "__main__":
    main()
