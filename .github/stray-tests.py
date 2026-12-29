#!/usr/bin/env python3
"""Fails if a test file of a package would never be built.

Usage: stray-tests.py [ROOT]

A package whose manifest sets `autotests = false` builds as integration tests only the
targets its `[[test]]` sections declare: most hold one, `it`, at `tests/it/main.rs`, whose
modules are the files beside it. A file added anywhere else would be skipped without a
word. For each such package under `ROOT/crates` (the current directory by default), this
checks that:

- every `.rs` file directly under `tests/` is the path of a declared `[[test]]`;
- every `.rs` file directly under `tests/it/`, and every folder there with a `mod.rs`, is a
  module that `tests/it/main.rs` declares.

Packages that still let cargo find their tests (no `autotests = false`) are left alone:
there, every file directly under `tests/` is a test program already.
"""

import pathlib
import re
import sys
import tomllib


def declared_tests(package, manifest):
    """The paths, relative to the package, of the targets its `[[test]]` sections declare."""
    paths = set()
    for test in manifest.get("test", []):
        if "path" in test:
            paths.add(pathlib.PurePosixPath(test["path"]).as_posix())
            continue
        # Without a path, cargo takes tests/<name>.rs, or else tests/<name>/main.rs.
        name = test["name"]
        single = f"tests/{name}.rs"
        paths.add(single if (package / single).exists() else f"tests/{name}/main.rs")
    return paths


def declared_modules(main):
    """The names of the modules a crate root declares with `mod name;`."""
    pattern = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;", re.M)
    return set(pattern.findall(main.read_text(encoding="utf-8")))


def check(package):
    """The problems of one package, as lines to print."""
    manifest = tomllib.loads((package / "Cargo.toml").read_text(encoding="utf-8"))
    if manifest.get("package", {}).get("autotests", True):
        return []
    tests = package / "tests"
    if not tests.is_dir():
        return []
    problems = []
    declared = declared_tests(package, manifest)
    for file in sorted(tests.glob("*.rs")):
        relative = file.relative_to(package).as_posix()
        if relative not in declared:
            problems.append(
                f"{file}: not a declared test target; move it under tests/it/ and declare it "
                f"in tests/it/main.rs, or declare it as a [[test]] in {package / 'Cargo.toml'}"
            )
    it = tests / "it"
    main = it / "main.rs"
    if main.is_file():
        modules = declared_modules(main)
        candidates = [f for f in it.glob("*.rs") if f.name != "main.rs"]
        candidates += [d for d in it.iterdir() if d.is_dir() and (d / "mod.rs").is_file()]
        for candidate in sorted(candidates):
            name = candidate.stem if candidate.is_file() else candidate.name
            if name not in modules:
                problems.append(f"{candidate}: not declared in {main} (add `mod {name};`)")
    return problems


def main():
    root = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ".")
    problems = []
    for manifest in sorted(root.glob("crates/*/Cargo.toml")):
        problems += check(manifest.parent)
    for problem in problems:
        print(problem, file=sys.stderr)
    if problems:
        print(f"{len(problems)} test file(s) that no test target builds", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
