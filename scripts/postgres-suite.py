#!/usr/bin/env python3
"""Run the tests on PostgreSQL: any that fails fails the run, but for those of SQLite itself.

    FERROFIN_TEST_DATABASE_URL=postgres://… scripts/postgres-suite.py <what to run>
    scripts/postgres-suite.py --locked --workspace --partition hash:1/3      (a third of all tests)
    scripts/postgres-suite.py -p ferrofin-core next_up                       (some of one crate)

<what to run> goes to both `cargo nextest list` and `cargo nextest run`: only arguments both take.

ci/postgres-sqlite-only.txt lists the tests of SQLite itself, whose result here says nothing and is
not read: one per line, `<binary id> <test name>  # <reason>`, sorted. `*` stands for any text.

Every test nextest selects must have a result: a run that crashed or stopped early fails. Exit 1
with what is wrong, or 2 when the run cannot be judged. target/nextest/postgres/ keeps nextest's
results (junit.xml) and what this script says about them (verdict.txt).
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
SQLITE_ONLY = Path("ci/postgres-sqlite-only.txt")
# nextest writes it below the workspace, wherever the target directory is.
JUNIT = Path("target/nextest/postgres/junit.xml")
VERDICT = JUNIT.with_name("verdict.txt")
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


def compare(every, selected, results, sqlite_only, whole):
    """What is wrong with the run: (test, problem) pairs, sorted."""
    problems = [(test, "no result: the run stopped early") for test in selected - results.keys()]
    problems += [(entry, f"no such test: take it off {SQLITE_ONLY}")
                 for entry in gone(sqlite_only, every, whole)]
    problems += [(test, f"fails on PostgreSQL: {reason(said)}") for test, said in results.items()
                 if said is not None and not is_sqlite_only(test, sqlite_only)]
    return sorted(problems)


def conclude(root, status, *said):
    """Print what came of nextest's run, and keep it: a CI log that is cut off loses its end."""
    text = "\n".join(said) + "\n"
    print(text, end="")
    (root / VERDICT).parent.mkdir(parents=True, exist_ok=True)
    (root / VERDICT).write_text(text)
    return status


def main(arguments, root=ROOT):
    if not os.environ.get("FERROFIN_TEST_DATABASE_URL"):
        print("FERROFIN_TEST_DATABASE_URL is not set: the tests would run on SQLite")
        return 2
    sqlite_only = read_list(root / SQLITE_ONLY)
    # A partition selects some of the tests and builds all of them.
    built = re.sub(r"--partition[ =]\S+", "", " ".join(arguments)).split()
    whole = "--workspace" in built and set(built) <= {"--workspace", "--locked"}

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
    for earlier in (junit, root / VERDICT):  # an earlier run's result is not this run's
        earlier.unlink(missing_ok=True)
    code = subprocess.run(["cargo", "nextest", "run", *arguments], cwd=root).returncode
    if not junit.exists():
        return conclude(root, 2, f"cargo nextest run broke off ({code}): it wrote no {junit}")
    try:
        results = parse_results(junit.read_bytes())
    except ET.ParseError as error:
        return conclude(root, 2, f"cargo nextest run broke off ({code}): {junit}: {error}")
    failed = sum(said is not None for said in results.values())
    # nextest exits with 100 when a test failed and 0 when none did.
    if code != (100 if failed else 0):
        return conclude(root, 2, f"cargo nextest run exited with {code}, and its results hold "
                                 f"{failed} failure(s)")

    problems = compare(every, selected, results, sqlite_only, whole)
    said = [f"{binary} {name}\n    {problem}" for (binary, name), problem in problems]
    if any(problem.startswith("fails") for _, problem in problems):
        said.append(f"\nFix a test that fails (nextest's output and {JUNIT.name} have all it said). "
                    f"Only a test of SQLite itself goes on {SQLITE_ONLY}, with the reason.")
    not_read = sum(is_sqlite_only(test, sqlite_only) for test in results)
    said.append(f"\n{len(selected)} tests, {len(results)} results ({not_read} on the SQLite-only list, "
                f"not read), {sum(map(needs_a_server, results))} need a server, {failed} failed: "
                f"{len(problems)} problem(s)")
    return conclude(root, 1 if problems else 0, *said)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
