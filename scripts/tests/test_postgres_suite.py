"""scripts/postgres-suite.py with a cargo that only writes what nextest would:
python3 -m unittest discover -s scripts/tests -p 'test_*.py'."""
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest import mock

spec = importlib.util.spec_from_file_location(
    "postgres_suite", Path(__file__).parents[1] / "postgres-suite.py")
suite = importlib.util.module_from_spec(spec)
spec.loader.exec_module(suite)

# Lists `$FAKE/listing.json`; a run copies `$FAKE/junit.xml`, if there is one, to where nextest
# writes it, and exits with `$FAKE/code`. `$FAKE/calls` has each call's arguments.
CARGO = """#!/bin/sh
echo "$*" >> "$FAKE/calls"
case $2 in
list) cat "$FAKE/listing.json" ;;
run)
    mkdir -p "$FAKE/target/nextest/postgres"
    if [ -e "$FAKE/junit.xml" ]; then cp "$FAKE/junit.xml" "$FAKE/target/nextest/postgres/"; fi
    exit "$(cat "$FAKE/code")" ;;
esac
"""
PANIC = """thread 'a::b' (17) panicked at crates/x/src/a.rs:3:5:
no such   function: julianday
  left: 1
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace"""


def case(name, said=None, tag="failure"):
    """A test's result as nextest writes it: `message` is the first line of what it said."""
    if said is None:
        return f'<testcase name="{name}" classname="x"></testcase>'
    return (f'<testcase name="{name}" classname="x">'
            f'<{tag} message="{said.splitlines()[0].rstrip(":")}" type="test failure">{said}</{tag}>'
            f'<system-out></system-out><system-err>{said}</system-err></testcase>')


class Suite(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        (self.root / "ci").mkdir()
        (self.root / "bin").mkdir()
        cargo = self.root / "bin/cargo"
        cargo.write_text(CARGO)
        cargo.chmod(0o755)
        environment = mock.patch.dict(os.environ, {
            "FAKE": str(self.root),
            "PATH": f"{self.root}/bin:{os.environ['PATH']}",
            "FERROFIN_TEST_DATABASE_URL": "postgres://example.invalid/test"})
        environment.start()
        self.addCleanup(environment.stop)
        enough = mock.patch.object(suite, "NEED_A_SERVER", 0)
        enough.start()
        self.addCleanup(enough.stop)
        self.lists()

    def lists(self, known="", sqlite_only=""):
        (self.root / suite.KNOWN_FAILURES).write_text(known)
        (self.root / suite.SQLITE_ONLY).write_text(sqlite_only)

    def tests(self, *names, ignored=()):
        """The workspace holds one binary, `x`, with these tests."""
        cases = {name: {"filter-match": {"status": "matches"}} for name in names}
        cases |= {name: {"filter-match": {"status": "mismatch", "reason": "ignored"}}
                  for name in ignored}
        (self.root / "listing.json").write_text(json.dumps({
            "rust-suites": {"x": {"testcases": cases}}}))

    def results(self, *cases, code):
        (self.root / "code").write_text(str(code))
        (self.root / "junit.xml").write_text(
            f'<testsuites><testsuite name="x">{"".join(cases)}</testsuite></testsuites>')

    def run_suite(self, *arguments):
        """(exit code, what it printed)."""
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = suite.main(list(arguments) or ["--workspace"], self.root)
        return code, out.getvalue()

    def test_a_run_that_matches_the_lists_passes(self):
        self.tests("good", "bad", "plan", ignored=["bench"])
        self.lists("x bad  # no julianday\n", "x bench  # a benchmark\nx pl*  # a query plan\n")
        self.results(case("good"), case("bad", "no"), case("plan", "no"), code=100)
        code, out = self.run_suite()
        self.assertEqual(code, 0, out)

    def test_an_unlisted_failure_fails(self):
        self.tests("good", "bad")
        self.results(case("good"), case("bad", PANIC), code=100)
        code, out = self.run_suite()
        self.assertEqual(code, 1)
        self.assertIn("x bad\n    fails on PostgreSQL: crates/x/src/a.rs:3:5: "
                      "no such function: julianday\n", out)
        self.assertIn("Fix a test that fails", out)

    def test_a_test_that_could_not_start_fails(self):
        self.tests("good", "bad")
        self.results(case("good"), case("bad", "x" * 300 + "\nmore", tag="error"), code=100)
        code, out = self.run_suite()
        self.assertEqual(code, 1)
        self.assertIn(f"fails on PostgreSQL: {'x' * 300}\n", out)

    def test_the_listing_and_the_run_take_the_same_arguments(self):
        self.tests("good")
        self.results(case("good"), code=0)
        self.run_suite("-p", "x", "a::b")
        self.assertEqual((self.root / "calls").read_text().splitlines(), [
            "nextest list --message-format json --profile postgres -p x a::b",
            "nextest run --profile postgres -p x a::b"])

    def test_a_listed_test_that_passes_fails(self):
        self.tests("good")
        self.lists("x good  # was broken\n")
        self.results(case("good"), code=0)
        code, out = self.run_suite()
        self.assertEqual(code, 1)
        self.assertIn("x good\n    passes: take it off", out)

    def test_a_listed_test_that_is_gone_fails(self):
        self.tests("good")
        self.results(case("good"), code=0)
        for lists in (("x old  # broken\n", ""), ("", "x old*  # a query plan\n"),
                      ("gone old  # broken\n", ""), ("", "gone *  # a query plan\n")):
            with self.subTest(lists):
                self.lists(*lists)
                code, out = self.run_suite()
                self.assertEqual(code, 1)
                self.assertIn("no such test: take it off", out)

    def test_part_of_the_workspace_is_not_asked_about_the_rest(self):
        self.tests("good")
        self.results(case("good"), code=0)
        self.lists("y other  # broken\n", "y plan*  # a query plan\n")
        self.assertEqual(self.run_suite("-p", "x")[0], 0)
        self.assertEqual(self.run_suite("--workspace", "--lib")[0], 0)
        self.assertEqual(self.run_suite("--locked", "--workspace", "--partition", "hash:1/3")[0], 1)
        self.lists("x old  # broken\n")
        self.assertEqual(self.run_suite("-p", "x")[0], 1)

    def test_a_run_that_stopped_early_fails(self):
        self.tests("good", "bad", "later")
        self.lists("x bad  # broken\n")
        self.results(case("good"), case("bad", "no"), code=100)
        code, out = self.run_suite()
        self.assertEqual(code, 1)
        self.assertIn("x later\n    no result", out)

    def test_a_listed_test_without_a_result_fails(self):
        self.tests("good", "bad", "plan")
        self.lists("x bad  # broken\n", "x plan  # a query plan\n")
        self.results(case("good"), code=0)
        code, out = self.run_suite()
        self.assertEqual(code, 1)
        self.assertIn("x bad\n    no result", out)
        self.assertIn("x plan\n    no result", out)

    def test_a_run_without_a_result_file_fails(self):
        self.tests("good")
        self.results(case("good"), code=0)
        self.assertEqual(self.run_suite()[0], 0)
        # The first run's file is still there, and is not this run's.
        (self.root / "junit.xml").unlink()
        for code in (0, 100, 101, 137):
            with self.subTest(code):
                (self.root / "code").write_text(str(code))
                self.assertEqual(self.run_suite()[0], 2)
        for cut_off in (b"<testsuites><testsuite name=", b"<testsuites>\xc3"):
            with self.subTest(cut_off):
                (self.root / "junit.xml").write_bytes(cut_off)
                self.assertEqual(self.run_suite()[0], 2)

    def test_an_exit_code_the_results_do_not_explain_fails(self):
        self.tests("good")
        self.results(case("good"), code=100)
        self.assertEqual(self.run_suite()[0], 2)
        self.lists("x good  # broken\n")
        self.results(case("good", "no"), code=0)
        self.assertEqual(self.run_suite()[0], 2)
        self.results(case("good", "no"), code=101)
        self.assertEqual(self.run_suite()[0], 2)

    def test_without_a_server_nothing_starts(self):
        self.tests("good")
        self.results(case("good"), code=0)
        for unset in ({}, {"FERROFIN_TEST_DATABASE_URL": ""}):
            with self.subTest(unset), mock.patch.dict(suite.os.environ, unset):
                if not unset:
                    del suite.os.environ["FERROFIN_TEST_DATABASE_URL"]
                code, out = self.run_suite()
                self.assertEqual(code, 2)
                self.assertIn("is not set", out)

    def test_too_few_tests_that_need_a_server_fail_a_whole_run(self):
        names = ("sql::postgres::a", "postgres::b", "postgres_like::c", "sqlite::d")
        self.tests(*names)
        self.results(*map(case, names), code=0)
        with mock.patch.object(suite, "NEED_A_SERVER", 2):
            code, out = self.run_suite()
            self.assertEqual((code, " 2 need a server" in out), (0, True), out)
        with mock.patch.object(suite, "NEED_A_SERVER", 3):
            self.assertEqual(self.run_suite()[0], 2)
            self.assertEqual(self.run_suite("--workspace", "--partition", "hash:1/3")[0], 2)
            self.assertEqual(self.run_suite("-p", "x")[0], 0)
        self.assertTrue(suite.needs_a_server(("ferrofin-db::postgres_tls", "a")))
        self.assertFalse(suite.needs_a_server(("ferrofin-db::sql", "a")))

    def test_nothing_to_run_fails(self):
        self.tests(ignored=["bench"])
        self.results(code=0)
        self.assertEqual(self.run_suite()[0], 2)
        (self.root / "bin/cargo").write_text("#!/bin/sh\nexit 101\n")
        self.assertEqual(self.run_suite()[0], 2)
        with mock.patch.dict(os.environ, {"FERROFIN_TEST_DATABASE_URL": ""}):
            code, out = self.run_suite()
        self.assertEqual(code, 2)
        self.assertIn("would run on SQLite", out)

    def test_a_test_on_both_lists_fails(self):
        self.tests("plan")
        self.lists("x plan  # broken\n", "x plan  # a query plan\n")
        self.results(case("plan", "no"), code=100)
        code, out = self.run_suite()
        self.assertEqual(code, 1)
        self.assertIn("on both lists", out)

    def test_a_malformed_list_is_refused(self):
        self.tests("a", "b")
        self.results(case("a"), case("b"), code=0)
        for text in ("x a\n", "x a  # \n", "a  # broken\n", "x b  # broken\nx a  # broken\n",
                     "x a  # broken\nx a  # broken\n"):
            with self.subTest(text), self.assertRaises(SystemExit):
                self.lists(text)
                self.run_suite()

    def test_the_lists_in_ci_are_well_formed(self):
        for path in (suite.KNOWN_FAILURES, suite.SQLITE_ONLY):
            suite.read_list(suite.ROOT / path)

    def test_only_fill_adds_tests_and_only_to_an_empty_list(self):
        known = self.root / suite.KNOWN_FAILURES
        self.tests("good", "bad", "plan")
        self.lists("# Header\n", "x plan  # a query plan\n")
        self.results(case("good"), case("bad", PANIC), case("plan", "no"), code=100)
        self.assertEqual(self.run_suite("--write", "--workspace")[0], 1)
        self.assertEqual(known.read_text(), "# Header\n")
        for part in ([], ["-p", "x"], ["--workspace", "a::b"],
                     ["--workspace", "--partition", "hash:1/3"]):
            with self.subTest(part):
                self.assertEqual(self.run_suite("--fill", *part)[0], 2)
        self.assertEqual(self.run_suite("--fill", "--workspace")[0], 0)
        filled = "# Header\nx bad  # crates/x/src/a.rs:3:5: no such function: julianday\n"
        self.assertEqual(known.read_text(), filled)
        self.results(case("good", "no"), case("bad", "no"), case("plan"), code=100)
        self.assertEqual(self.run_suite("--fill", "--workspace")[0], 2)
        self.assertEqual(known.read_text(), filled)

    def test_write_only_takes_tests_off_a_list(self):
        self.tests("good", "bad", "new")
        self.lists("# Header\nx bad  # by hand\nx good  # fixed\nx old  # gone\ny z  # not built\n")
        self.results(case("good"), case("bad", "no"), case("new", PANIC), code=100)
        code, out = self.run_suite("--write", "-p", "x")
        self.assertEqual(code, 1)
        self.assertIn("4 entries before, 2 now", out)
        self.assertIn("x new\n    fails on PostgreSQL", out)
        written = (self.root / suite.KNOWN_FAILURES).read_text()
        self.assertEqual(written, "# Header\nx bad  # by hand\ny z  # not built\n")
        # A run that did not reach every test writes nothing.
        self.tests("bad", "new")
        self.results(case("bad"), code=0)
        self.assertEqual(self.run_suite("--write", "-p", "x")[0], 1)
        self.assertEqual((self.root / suite.KNOWN_FAILURES).read_text(), written)


if __name__ == "__main__":
    unittest.main()
