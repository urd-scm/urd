#!/usr/bin/env python3
"""Fails if a test file of a package would never be built.

Usage: stray-tests.py [ROOT]

Every package under `ROOT/crates` (the current directory by default) must set
`autotests = false` in its manifest, so that it builds as integration tests only the targets
its `[[test]]` sections declare: most hold one, `it`, at `tests/it/main.rs`, whose modules are
the files beside it. Cargo would otherwise make a program of every file directly under
`tests/`, each linking the package's whole tree, and a new package would start doing so
without a word. For each package, this checks that:

- its manifest sets `autotests = false`;
- every `.rs` file directly under `tests/`, and every `tests/<name>/main.rs`, is the path of a
  declared `[[test]]` (cargo would have built either as a program of its own);
- in the folder of a declared `[[test]]` whose path is `tests/<name>/main.rs`, every `.rs`
  file, and every folder with a `mod.rs`, is a module that `main.rs` declares; and so on
  down, in each folder of a module (`mod.rs`, or `name.rs` beside a folder `name/`).

A file reached only by a `#[path]` attribute counts as declared by the file that names it.
"""

import pathlib
import re
import sys
import tomllib

MODULE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;", re.M)
PATH = re.compile(r'#\[path\s*=\s*"([^"]+)"\]')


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


def undeclared(root, folder):
    """The problems of `folder`, whose modules the file `root` declares, and of the folders of
    its modules below."""
    text = root.read_text(encoding="utf-8")
    modules = set(MODULE.findall(text))
    # Files a `#[path]` names: relative to the folder of the file that names them.
    named = {(root.parent / path).resolve() for path in PATH.findall(text)}
    problems = []
    if not folder.is_dir():
        return problems
    for entry in sorted(folder.iterdir()):
        if entry == root:
            continue
        if entry.is_file() and entry.suffix == ".rs":
            name, below, own = entry.stem, folder / entry.stem, entry
        elif entry.is_dir() and (entry / "mod.rs").is_file():
            name, below, own = entry.name, entry, entry / "mod.rs"
        else:
            continue
        if own.resolve() in named:
            continue
        if name not in modules:
            problems.append(f"{entry}: not declared in {root} (add `mod {name};`)")
            continue
        problems += undeclared(own, below)
    return problems


def check(package):
    """The problems of one package, as lines to print."""
    manifest = tomllib.loads((package / "Cargo.toml").read_text(encoding="utf-8"))
    if manifest.get("package", {}).get("autotests", True):
        return [
            f"{package / 'Cargo.toml'}: set `autotests = false` and declare the integration "
            f"tests as one program, `it`, at tests/it/main.rs: [[test]] name = \"it\" "
            f"path = \"tests/it/main.rs\""
        ]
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
    for main in sorted(tests.glob("*/main.rs")):
        relative = main.relative_to(package).as_posix()
        if relative not in declared:
            problems.append(
                f"{main}: not a declared test target; make its files modules of tests/it/, or "
                f"declare it as a [[test]] in {package / 'Cargo.toml'}"
            )
    for path in sorted(declared):
        parts = pathlib.PurePosixPath(path).parts
        main = package / path
        if len(parts) == 3 and parts[0] == "tests" and parts[2] == "main.rs" and main.is_file():
            problems += undeclared(main, main.parent)
    return problems


def main():
    root = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ".")
    problems = []
    for manifest in sorted(root.glob("crates/*/Cargo.toml")):
        problems += check(manifest.parent)
    for problem in problems:
        print(problem, file=sys.stderr)
    if problems:
        print(
            f"{len(problems)} problem(s): a package that lets cargo find its tests, or a test "
            f"file that no test target builds",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
