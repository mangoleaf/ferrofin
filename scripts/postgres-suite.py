#!/usr/bin/env python3
"""Run the tests on PostgreSQL and compare the result with the two lists in ci/.

    FERROFIN_TEST_DATABASE_URL=postgres://… scripts/postgres-suite.py [--write] <what to run>
    scripts/postgres-suite.py --locked --workspace --partition hash:1/3      (a third of all tests)
    scripts/postgres-suite.py -p ferrofin-core next_up                       (some of one crate)
    scripts/postgres-suite.py --fill --locked --workspace                    (writes the first list)

<what to run> goes to both `cargo nextest list` and `cargo nextest run`: only arguments both take.

Both lists hold one test per line, `<binary id> <test name>  # <reason>`, sorted:

- ci/postgres-known-failures.txt: tests that fail on PostgreSQL for now. A test that fails and is
  not listed fails the run, and so does a listed test that passes or is gone, so the list only gets
  shorter. --write takes the tests off that passed in this run or are gone; it never adds one.
  --fill lists every failure of a whole run, and refuses a list that has an entry.
- ci/postgres-sqlite-only.txt: tests of SQLite itself, whose result here says nothing and is not
  read. `*` stands for any text.

Every test nextest selects must have a result: a run that crashed or stopped early fails. Exit 1
with what is wrong, or 2 when the run cannot be judged.
"""
from fnmatch import fnmatchcase
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parents[1]
KNOWN_FAILURES = Path("ci/postgres-known-failures.txt")
SQLITE_ONLY = Path("ci/postgres-sqlite-only.txt")
# nextest writes it below the workspace, wherever the target directory is.
JUNIT = Path("target/nextest/postgres/junit.xml")
WHOLE = {"--workspace", "--locked"}
# The tests written for PostgreSQL alone: a whole run with fewer has lost some, to a rename for example.
NEED_A_SERVER = 140  # 2026-12 has 173


def read_list(path):
    """{(binary id, test name): reason}. Exits on a line that is not an entry with a reason."""
    entries = []
    for number, line in enumerate(path.read_text().splitlines(), 1):
        if not line or line.startswith("#"):
            continue
        entry, _, reason = line.partition("  # ")
        test = tuple(entry.split())
        if len(test) != 2 or not reason.strip():
            sys.exit(f"{path}:{number}: not `<binary id> <test name>  # <reason>`: {line}")
        entries.append((test, reason.strip()))
    tests = [test for test, _ in entries]
    if tests != sorted(set(tests)):
        sys.exit(f"{path}: not sorted, or a test twice")
    return dict(entries)


def matches(test, entry):
    return fnmatchcase(test[0], entry[0]) and fnmatchcase(test[1], entry[1])


def is_sqlite_only(test, sqlite_only):
    return any(matches(test, entry) for entry in sqlite_only)


def parse_listing(listing):
    """(every test, the ones the arguments select) of `cargo nextest list`'s JSON."""
    every, selected = set(), set()
    for binary, suite in listing["rust-suites"].items():
        for name, case in suite["testcases"].items():
            every.add((binary, name))
            if case["filter-match"]["status"] == "matches":
                selected.add((binary, name))
    return every, selected


def parse_results(junit):
    """{(binary id, test name): None when it passed, else what it said}, from nextest's JUnit XML."""
    results = {}
    for suite in ET.fromstring(junit).iter("testsuite"):
        for case in suite.iter("testcase"):
            # `message` is the first line alone; for a panic that is only where it happened.
            said = [(part.text or "").strip() or part.get("message") or "failed"
                    for part in case if part.tag in ("failure", "error")]
            results[suite.get("name"), case.get("name")] = said[0] if said else None
    return results


def needs_a_server(test):
    """Whether it is in a test binary named `postgres*` or in a module named `postgres`, as
    coverage-gate.sh has it too."""
    binary, name = test
    return "::postgres" in binary or re.search(r"(^|::)postgres::", name) is not None


def reason(said):
    """The first line of what a failed test said; for a panic, where it was and its first line."""
    panic = re.match(r"thread '.*' (?:\(\d+\) )?panicked at (.*\n.*)", said)
    return " ".join((panic[1] if panic else said.partition("\n")[0]).split())


def gone(entries, every, whole):
    """The entries that name no test. `whole` says that `every` is the whole workspace; part of it
    says nothing about an entry for a binary it did not build."""
    binaries = {binary for binary, _ in every}
    return {entry for entry in entries
            if (whole or any(fnmatchcase(binary, entry[0]) for binary in binaries))
            and not any(matches(test, entry) for test in every)}


def compare(every, selected, results, known, sqlite_only, whole):
    """What is wrong with the run: (test, problem) pairs, sorted."""
    problems = [(test, "no result: the run stopped early") for test in selected - results.keys()]
    for listed, path in ((known, KNOWN_FAILURES), (sqlite_only, SQLITE_ONLY)):
        problems += [(entry, f"no such test: take it off {path}")
                     for entry in gone(listed, every, whole)]
    problems += [(test, "on both lists") for test in known if is_sqlite_only(test, sqlite_only)]
    for test, said in results.items():
        if is_sqlite_only(test, sqlite_only):
            continue
        if said is None and test in known:
            problems.append((test, f"passes: take it off {KNOWN_FAILURES}"))
        elif said is not None and test not in known:
            problems.append((test, f"fails on PostgreSQL: {reason(said)}"))
    return sorted(problems)


def write_known_failures(path, known):
    """Writes `known` to `path`, below its comment lines."""
    header = [line for line in path.read_text().splitlines() if line.startswith("#")]
    entries = [f"{binary} {name}  # {why}" for (binary, name), why in sorted(known.items())]
    path.write_text("\n".join(header + entries) + "\n")


def main(argv, root=ROOT):
    write, fill = "--write" in argv, "--fill" in argv
    arguments = [a for a in argv if a not in ("--write", "--fill")]
    if not os.environ.get("FERROFIN_TEST_DATABASE_URL"):
        print("FERROFIN_TEST_DATABASE_URL is not set: the tests would run on SQLite")
        return 2
    known, sqlite_only = read_list(root / KNOWN_FAILURES), read_list(root / SQLITE_ONLY)
    if fill and (known or "--workspace" not in arguments or set(arguments) - WHOLE):
        print("--fill needs an empty list and the result of every test: --workspace, no filter")
        return 2
    # A partition selects some of the tests and builds all of them.
    built = re.sub(r"--partition[ =]\S+", "", " ".join(arguments)).split()
    whole = "--workspace" in built and set(built) <= WHOLE

    arguments = ["--profile", "postgres", *arguments]
    listing = subprocess.run(
        ["cargo", "nextest", "list", "--message-format", "json", *arguments],
        cwd=root, stdout=subprocess.PIPE)
    if listing.returncode != 0:
        print(f"cargo nextest list failed ({listing.returncode})")
        return 2
    listing = json.loads(listing.stdout)
    every, selected = parse_listing(listing)
    if not selected:
        print("no test was selected")
        return 2
    on_server = sum(map(needs_a_server, every))
    if whole and on_server < NEED_A_SERVER:
        print(f"only {on_server} tests need a server, fewer than {NEED_A_SERVER}: was a test "
              f"binary or a module named postgres renamed?")
        return 2

    junit = root / JUNIT
    junit.unlink(missing_ok=True)  # an earlier run's result is not this run's
    code = subprocess.run(["cargo", "nextest", "run", *arguments], cwd=root).returncode
    if not junit.exists():
        print(f"cargo nextest run broke off ({code}): it wrote no {junit}")
        return 2
    try:
        results = parse_results(junit.read_bytes())
    except ET.ParseError as error:
        print(f"cargo nextest run broke off ({code}): {junit}: {error}")
        return 2
    failed = sum(said is not None for said in results.values())
    # nextest exits with 100 when a test failed and 0 when none did.
    if code != (100 if failed else 0):
        print(f"cargo nextest run exited with {code}, and its results hold {failed} failure(s)")
        return 2

    counted = {test: said for test, said in results.items()
               if not is_sqlite_only(test, sqlite_only)}
    if (write or fill) and selected <= results.keys():
        before = len(known)
        if fill:
            known = {test: reason(said) for test, said in counted.items() if said is not None}
        else:
            passed = {test for test, said in counted.items() if said is None}
            off = passed | gone(known, every, whole)
            known = {test: why for test, why in known.items() if test not in off}
        write_known_failures(root / KNOWN_FAILURES, known)
        print(f"{KNOWN_FAILURES}: {before} entries before, {len(known)} now")
    problems = compare(every, selected, results, known, sqlite_only, whole)
    for (binary, name), problem in problems:
        print(f"{binary} {name}\n    {problem}")
    if any(problem.startswith("fails") for _, problem in problems):
        print(f"\nFix a test that fails (nextest's output above has all it said). Only a test of "
              f"SQLite itself goes on {SQLITE_ONLY}, with the reason.")
    print(f"\n{len(selected)} tests, {len(results)} results ({len(results) - len(counted)} on the "
          f"SQLite-only list, not read), {sum(map(needs_a_server, results))} need a server, {failed} "
          f"failed, {len(known)} known failures listed: {len(problems)} problem(s)")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
