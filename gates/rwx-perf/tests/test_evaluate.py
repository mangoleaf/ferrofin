"""Offline tests for gates/rwx-perf/evaluate.py (python3 -m unittest discover -s gates/rwx-perf/tests)."""
import copy
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import evaluate  # noqa: E402

BUDGET = Path(__file__).resolve().parents[1] / "budget.toml"


def passing_measurements():
    return {
        "cells": {
            "publish_to_readable_p95_ms": 120.0,
            "ttff_1080p_p95_ms": 4200.0,
            "ttff_4k_hevc_p95_ms": 9000.0,
            "seek_p95_ms": 2500.0,
            "failover_gap_segment_durations": 1.5,
            "metadata_op_p95_ms": 12.0,
            "metadata_op_p99_ms": 60.0,
            "aggregate_write_mb_s": 80.0,
            "sustained_write_min_bitrate_multiple": 4.0,
        }
    }


class EvaluateTests(unittest.TestCase):
    def test_budget_loads_proposed_decision_and_fallback(self):
        doc = evaluate.load_budget(BUDGET)
        self.assertEqual(doc["decision"]["status"], "proposed")
        self.assertEqual(doc["decision"]["owner_decision"], "O-7")
        self.assertIn("local scratch", doc["decision"]["fallback"])
        # Budget numbers come from the design, not invented here.
        self.assertEqual(doc["budget"]["publish_to_readable_p95_ms"], 500)
        self.assertEqual(doc["budget"]["ttff_1080p_p95_ms"], 5000)
        self.assertEqual(doc["budget"]["ttff_4k_hevc_p95_ms"], 10000)
        self.assertEqual(doc["budget"]["seek_p95_ms"], 3000)
        self.assertEqual(doc["budget"]["failover_gap_max_segment_durations"], 2)
        self.assertEqual(doc["budget"]["aggregate_write_min_mb_s"], 60)
        self.assertEqual(doc["budget"]["metadata_op_p95_ms"], 20)
        self.assertEqual(doc["budget"]["metadata_op_p99_ms"], 100)

    def test_all_cells_passing_gives_passed_and_notes_decision_pending(self):
        report = evaluate.evaluate(evaluate.load_budget(BUDGET), passing_measurements())
        self.assertEqual(report["verdict"], "passed")
        self.assertTrue(report["decision_required"])
        self.assertTrue(all(check["status"] == "pass" for check in report["checks"]))

    def test_a_cell_above_a_max_budget_fails_and_names_it(self):
        measurements = passing_measurements()
        measurements["cells"]["ttff_4k_hevc_p95_ms"] = 10001.0
        report = evaluate.evaluate(evaluate.load_budget(BUDGET), measurements)
        self.assertEqual(report["verdict"], "failed")
        failed = [c["cell"] for c in report["checks"] if c["status"] == "fail"]
        self.assertEqual(failed, ["ttff_4k_hevc_p95_ms"])

    def test_a_min_budget_cell_below_budget_fails(self):
        measurements = passing_measurements()
        measurements["cells"]["aggregate_write_mb_s"] = 59.9
        report = evaluate.evaluate(evaluate.load_budget(BUDGET), measurements)
        self.assertEqual(report["verdict"], "failed")
        check = next(c for c in report["checks"] if c["cell"] == "aggregate_write_mb_s")
        self.assertEqual(check["op"], ">=")
        self.assertEqual(check["status"], "fail")

    def test_missing_cells_are_incomplete_not_pass(self):
        measurements = passing_measurements()
        del measurements["cells"]["seek_p95_ms"]
        report = evaluate.evaluate(evaluate.load_budget(BUDGET), measurements)
        self.assertEqual(report["verdict"], "incomplete")
        check = next(c for c in report["checks"] if c["cell"] == "seek_p95_ms")
        self.assertIsNone(check["observed"])
        self.assertEqual(check["status"], "not_measured")

    def test_null_budget_measures_without_gating(self):
        budget = evaluate.load_budget(BUDGET)
        budget["budget"]["seek_p95_ms"] = None
        measurements = passing_measurements()
        measurements["cells"]["seek_p95_ms"] = 999999.0
        report = evaluate.evaluate(budget, measurements)
        self.assertEqual(report["verdict"], "passed")
        check = next(c for c in report["checks"] if c["cell"] == "seek_p95_ms")
        self.assertIsNone(check["budget"])

    def test_build_measurements_only_emits_aggregate_write_when_segwrite_ran(self):
        meta_only = {"jobs": [{"jobname": "meta", "write": {"clat_ns": {"percentile": {"95.000000": 1_000_000}}}}]}
        built = evaluate.build_measurements([meta_only])
        self.assertNotIn("aggregate_write_mb_s", built["cells"])
        report = evaluate.evaluate(evaluate.load_budget(BUDGET), built)
        check = next(c for c in report["checks"] if c["cell"] == "aggregate_write_mb_s")
        self.assertEqual(check["status"], "not_measured")
        self.assertEqual(report["verdict"], "incomplete")

        segwrite = {
            "jobs": [
                {"jobname": "segwrite.0", "write": {"bw_bytes": 20_000_000}},
                {"jobname": "segwrite.1", "write": {"bw_bytes": 30_000_000}},
            ]
        }
        built = evaluate.build_measurements([segwrite])
        self.assertEqual(built["cells"]["aggregate_write_mb_s"], 50.0)

    def test_percentile_is_nearest_rank(self):
        values = list(range(1, 21))
        self.assertEqual(evaluate.percentile(values, 50), 10)
        self.assertEqual(evaluate.percentile(values, 95), 19)
        self.assertEqual(evaluate.percentile(values, 100), 20)
        self.assertIsNone(evaluate.percentile([], 95))

    def test_fio_summary_extracts_latency_mb_s_and_ignores_missing_jobs(self):
        raw = {
            "jobs": [
                {
                    "jobname": "segwrite",
                    "write": {
                        "io_bytes": 2_000_000_000,
                        "bw_bytes": 100_000_000,
                        "iops": 50,
                        "clat_ns": {"percentile": {"50.000000": 1_000_000, "95.000000": 5_000_000, "99.000000": 9_000_000}},
                    },
                },
                {
                    "jobname": "meta",
                    "write": {
                        "bw_bytes": 2_000_000,
                        "iops": 500,
                        "clat_ns": {"percentile": {"50.000000": 500_000, "95.000000": 12_000_000, "99.000000": 40_000_000}},
                    },
                },
            ]
        }
        summary = evaluate.summarize_fio(raw)
        self.assertIn("segwrite", summary)
        self.assertEqual(summary["segwrite"]["write_mb_s"], 100.0)
        self.assertEqual(summary["segwrite"]["write_p95_ms"], 5.0)
        self.assertEqual(summary["meta"]["write_p99_ms"], 40.0)
        self.assertNotIn("readback", summary)

    def test_cli_writes_report_md_and_json_with_exit_codes(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "m.json"
            path.write_text(json.dumps(passing_measurements()))
            self.assertEqual(evaluate.main(["--budget", str(BUDGET), "--measurements", str(path), "--out", tmp]), 0)
            report = json.loads((Path(tmp) / "report.json").read_text())
            self.assertEqual(report["verdict"], "passed")
            self.assertIn("RWX performance gate", (Path(tmp) / "report.md").read_text())

            bad = passing_measurements()
            bad["cells"]["ttff_1080p_p95_ms"] = 6000
            path.write_text(json.dumps(bad))
            self.assertEqual(evaluate.main(["--budget", str(BUDGET), "--measurements", str(path), "--out", tmp]), 1)

            incomplete = copy.deepcopy(passing_measurements())
            del incomplete["cells"]["publish_to_readable_p95_ms"]
            path.write_text(json.dumps(incomplete))
            self.assertEqual(evaluate.main(["--budget", str(BUDGET), "--measurements", str(path), "--out", tmp]), 3)


if __name__ == "__main__":
    unittest.main()
