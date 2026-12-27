#!/usr/bin/env python3
"""Names the mutants that slices of a gate listed but never tested, as a slice cut off by the
job's time limit leaves them, so that a gate tests them alone.

Usage: untested.py [--re] DIR...

Each DIR is the `mutants.out` of a slice, as the artifact `mutants-<n>` of the run holds it
(`gh run download RUN -n mutants-<n> -D DIR`): its `mutants.json` lists the mutants of the
slice, and its `outcomes.json` those tested before it stopped. Prints the others, one name a
line; with `--re`, a regular expression that matches them alone, for the gate's input
`mutants`, with the run's `base` and the package as `packages`.
"""

import argparse
import json
import pathlib
import re
import sys


def untested(folder):
    listed = [m["name"] for m in json.loads((folder / "mutants.json").read_text())]
    outcomes = folder / "outcomes.json"
    tested = set()
    if outcomes.exists():
        for outcome in json.loads(outcomes.read_text())["outcomes"]:
            scenario = outcome["scenario"]
            if isinstance(scenario, dict) and "Mutant" in scenario:
                tested.add(scenario["Mutant"]["name"])
    return [name for name in listed if name not in tested]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--re", action="store_true", help="print a regular expression")
    parser.add_argument("dirs", nargs="+", type=pathlib.Path)
    options = parser.parse_args()
    names = [name for folder in options.dirs for name in untested(folder)]
    if not names:
        print("every mutant listed was tested", file=sys.stderr)
        return
    if options.re:
        # Escaped as both Python's and cargo-mutants' (Rust's) regular expressions read it.
        print("^(" + "|".join(re.escape(name) for name in names) + ")$")
    else:
        print("\n".join(names))


if __name__ == "__main__":
    main()
