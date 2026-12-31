#!/usr/bin/env python3
"""Evaluate RWX performance measurements against gates/rwx-perf/budget.toml.

Stdlib only (Python 3.11+ for tomllib). The gate's run.sh writes one
measurements.json in this gate's own format (see README.md) and calls this to
produce report.json and report.md with a pass/fail cell each. Offline tests drive
the same functions with recorded/synthetic fio and HLS JSON.

    evaluate.py --budget budget.toml --measurements measurements.json --out DIR
    evaluate.py --fio-summary fio.json

Exit: 0 every gated cell passed, 1 a gated cell failed, 2 invalid input,
3 a required cell is missing/not measured (incomplete).
"""

from __future__ import annotations

import argparse
import json
import math
import os
import sys
import tomllib


REQUIRED_HLS = (
    "publish_to_readable_p95_ms",
    "ttff_1080p_p95_ms",
    "ttff_4k_hevc_p95_ms",
    "seek_p95_ms",
    "failover_gap_segment_durations",
)
REQUIRED_FIO = (
    "metadata_op_p95_ms",
    "metadata_op_p99_ms",
    "aggregate_write_mb_s",
)


def load_budget(path):
    """Read and validate budget.toml; raise ValueError naming a bad field."""
    with open(path, "rb") as handle:
        doc = tomllib.load(handle)
    if not isinstance(doc.get("decision"), dict) or not isinstance(doc.get("budget"), dict):
        raise ValueError("budget.toml needs [decision] and [budget] tables")
    budget = doc["budget"]
    for key, value in budget.items():
        if value is not None and (isinstance(value, bool) or not isinstance(value, (int, float)) or value <= 0):
            raise ValueError(f"budget {key} must be null or a positive number, not {value!r}")
    return doc


def percentile(values, p):
    """Nearest-rank percentile (p in 0..100) of a non-empty list; None if empty."""
    numbers = sorted(float(v) for v in values if v is not None and math.isfinite(float(v)))
    if not numbers:
        return None
    if p <= 0:
        return numbers[0]
    if p >= 100:
        return numbers[-1]
    rank = math.ceil(p / 100.0 * len(numbers))
    return numbers[max(0, min(len(numbers) - 1, rank - 1))]


def _percentile_from_clat(clat, key):
    if not isinstance(clat, dict):
        return None
    values = clat.get("percentile")
    if isinstance(values, dict) and key in values:
        try:
            return float(values[key])
        except (TypeError, ValueError):
            return None
    # fio also emits a few fixed bins; fall back to clat_max/clat_mean if no
    # percentile map is present (older fio JSON).
    for fallback in ("clat_max", "clat_mean"):
        if fallback in clat:
            try:
                return float(clat[fallback])
            except (TypeError, ValueError):
                return None
    return None


def summarize_fio(doc):
    """Summarize one or more parsed fio JSON documents.

    Returns latencies in milliseconds and throughput in MB/s, keyed by job name
    ('segwrite', 'meta', 'readback'). Missing jobs are simply absent so callers
    can report cells as not measured rather than inventing zeroes.
    """
    docs = doc if isinstance(doc, list) else [doc]
    jobs = []
    for each in docs:
        if isinstance(each, dict):
            jobs.extend(each.get("jobs", []) or [])
    out = {}
    for job in jobs:
        name = str(job.get("jobname", "fio"))
        entry = {}
        for direction in ("read", "write"):
            data = job.get(direction)
            if not isinstance(data, dict):
                continue
            clat = data.get("clat_ns") or {}
            entry[f"{direction}_iops"] = data.get("iops")
            bw = data.get("bw_bytes")
            if bw is not None:
                entry[f"{direction}_mb_s"] = float(bw) / 1_000_000.0
            for pct in ("50", "95", "99"):
                nanos = _percentile_from_clat(clat, f"{pct}.000000")
                if nanos is not None:
                    entry[f"{direction}_p{pct}_ms"] = nanos / 1_000_000.0
            lat = data.get("lat_ns")
            if isinstance(lat, dict) and "percentile" in lat:
                nanos = _percentile_from_clat(lat, "95.000000")
                if nanos is not None:
                    entry[f"{direction}_total_p95_ms"] = nanos / 1_000_000.0
        # Some fio versions report fsync latency separately.
        if isinstance(job.get("sync"), dict):
            lat = job["sync"].get("lat_ns")
            nanos = _percentile_from_clat(lat, "95.000000") if isinstance(lat, dict) else None
            if nanos is not None:
                entry["sync_p95_ms"] = nanos / 1_000_000.0
        if entry:
            out[name] = entry
    return out


def _jobs(fio_documents):
    docs = fio_documents if isinstance(fio_documents, list) else [fio_documents]
    out = []
    for doc in docs:
        if isinstance(doc, dict):
            out.extend(doc.get("jobs", []) or [])
    return out


def build_measurements(fio_documents, hls=None, extra=None):
    """Build the gate's measurements.json from raw fio docs, hls_probe output and extra cells."""
    docs = fio_documents if isinstance(fio_documents, list) else [fio_documents]
    jobs = _jobs(docs)
    cells = {}
    meta_p95 = []
    meta_p99 = []
    aggregate_bw = 0.0
    min_good_bw = None
    segwrite_seen = False
    for job in jobs:
        name = str(job.get("jobname", "fio"))
        write = job.get("write") or {}
        clat = write.get("clat_ns") or {}
        if name.startswith("meta"):
            for pct, bucket in (("95.000000", meta_p95), ("99.000000", meta_p99)):
                nanos = _percentile_from_clat(clat, pct)
                if nanos is not None:
                    bucket.append(nanos / 1_000_000.0)
        if name.startswith("segwrite"):
            segwrite_seen = True
            bw = write.get("bw_bytes")
            if bw is not None:
                mb_s = float(bw) / 1_000_000.0
                aggregate_bw += mb_s
                min_good_bw = mb_s if min_good_bw is None else min(min_good_bw, mb_s)
    if meta_p95:
        cells["metadata_op_p95_ms"] = max(meta_p95)
    if meta_p99:
        cells["metadata_op_p99_ms"] = max(meta_p99)
    if segwrite_seen:
        cells["aggregate_write_mb_s"] = aggregate_bw
    if hls and isinstance(hls.get("hls"), dict):
        for key, value in hls["hls"].items():
            if value is not None and key in REQUIRED_HLS:
                cells[key] = value
        # The probe writes median/n/errors too; keep them in `hls` for the report.
    if isinstance(extra, dict):
        extra_cells = extra.get("cells") or extra
        for key, value in extra_cells.items():
            if isinstance(value, (int, float)) and not isinstance(value, bool):
                cells[key] = value
    # Optional stream bitrate ratio for the sustained write cell.
    stream_mb_s = None
    if isinstance(extra, dict):
        stream_mb_s = (extra.get("stream_bitrate_mb_s") or {})
        if isinstance(stream_mb_s, dict):
            stream_mb_s = stream_mb_s.get("1080p")
    if stream_mb_s and min_good_bw is not None and float(stream_mb_s) > 0:
        cells["sustained_write_min_bitrate_multiple"] = min_good_bw / float(stream_mb_s)
    measurements = {"cells": cells, "fio": summarize_fio(docs)}
    if hls:
        measurements["hls"] = hls
    if isinstance(extra, dict) and isinstance(extra.get("ratios"), dict):
        measurements["ratios"] = extra["ratios"]
    return measurements


def measurements_from_summary(summary):
    """Flatten fio summary + HLS values into the gate's cell map."""
    cells = {}
    meta = summary.get("meta") or {}
    if "metadata_op_p95_ms" in meta:
        cells["metadata_op_p95_ms"] = meta["metadata_op_p95_ms"]
    if "metadata_op_p99_ms" in meta:
        cells["metadata_op_p99_ms"] = meta["metadata_op_p99_ms"]
    if "aggregate_write_mb_s" in summary:
        cells["aggregate_write_mb_s"] = summary["aggregate_write_mb_s"]
    hls = summary.get("hls") or {}
    for key in REQUIRED_HLS:
        if key in hls:
            cells[key] = hls[key]
    return cells


def evaluate(budget_doc, measurements):
    """Compare measured cells to the budget; return the structured report dict."""
    budget = budget_doc.get("budget", {})
    cells = measurements_from_summary(measurements)
    # run.sh's measurements file may already flatten cells under `cells`.
    for key, value in (measurements.get("cells") or {}).items():
        cells.setdefault(key, value)

    checks = []
    def add(name, value, limit, mode, description):
        ok = None
        if value is not None and limit is not None:
            if mode == "max":
                ok = float(value) <= float(limit)
            elif mode == "min":
                ok = float(value) >= float(limit)
        checks.append({
            "cell": name,
            "observed": None if value is None else float(value),
            "budget": None if limit is None else float(limit),
            "op": "<=" if mode == "max" else ">=",
            "description": description,
            "status": (
                "not_measured"
                if value is None
                else ("measured" if limit is None else ("pass" if ok else "fail"))
            ),
        })

    hls_descriptions = {
        "publish_to_readable_p95_ms": "owner publish to another node reading the segment, p95",
        "ttff_1080p_p95_ms": "first playlist request to first 1080p H.264 segment body, p95",
        "ttff_4k_hevc_p95_ms": "first playlist request to first 4K HEVC segment body, p95",
        "seek_p95_ms": "far-ahead segment request to its body, p95",
        "failover_gap_segment_durations": "owner kill to next new segment, in segment durations",
    }
    for key in REQUIRED_HLS:
        budget_key = (
            "failover_gap_max_segment_durations"
            if key == "failover_gap_segment_durations"
            else key
        )
        add(key, cells.get(key), budget.get(budget_key), "max", hls_descriptions[key])
    add(
        "metadata_op_p95_ms",
        cells.get("metadata_op_p95_ms"),
        budget.get("metadata_op_p95_ms"),
        "max",
        "metadata create/rename/unlink p95",
    )
    add(
        "metadata_op_p99_ms",
        cells.get("metadata_op_p99_ms"),
        budget.get("metadata_op_p99_ms"),
        "max",
        "metadata create/rename/unlink p99",
    )
    add(
        "aggregate_write_mb_s",
        cells.get("aggregate_write_mb_s"),
        budget.get("aggregate_write_min_mb_s"),
        "min",
        "aggregate write throughput for 4 jobs, MB/s",
    )
    # Sustained write ratio: each fio segwrite/readback write rate vs its own
    # stream bitrate if measurements supply a `stream_bitrate_mb_s` or ratios.
    ratio = cells.get("sustained_write_min_bitrate_multiple")
    if ratio is None and isinstance(measurements.get("ratios"), dict):
        ratio = measurements["ratios"].get("min_write_bitrate_multiple")
    add(
        "min_write_bitrate_multiple",
        ratio,
        budget.get("sustained_write_min_bitrate_multiple"),
        "min",
        "slowest job write throughput / its stream bitrate",
    )

    failed = [c for c in checks if c["status"] == "fail"]
    missing = [c for c in checks if c["status"] == "not_measured"]
    verdict = "failed" if failed else ("incomplete" if missing else "passed")
    return {
        "schema": 1,
        "gate": "rwx-perf",
        "verdict": verdict,
        "budget_status": (budget_doc.get("decision") or {}).get("status"),
        "owner_decision": (budget_doc.get("decision") or {}).get("owner_decision"),
        "fallback": (budget_doc.get("decision") or {}).get("fallback"),
        "checks": checks,
        "fio": measurements.get("fio") or summary_fio(measurements),
        "hls": measurements.get("hls") or {},
        "decision_required": (budget_doc.get("decision") or {}).get("status") != "accepted",
    }


def summary_fio(measurements):
    """Return a summary for a measurements dict without an explicit `fio` field."""
    if isinstance(measurements.get("fio_raw"), (dict, list)):
        return summarize_fio(measurements["fio_raw"])
    return {}


def render_markdown(report):
    lines = [
        "# RWX performance gate",
        "",
        f"- verdict: **{report['verdict']}**",
        f"- budget decision: {report.get('owner_decision')} ({report.get('budget_status')})",
        f"- fallback if failed: {report.get('fallback')}",
        "",
        "| cell | observed | budget | status |",
        "|---|---:|---:|---|",
    ]
    for check in report["checks"]:
        observed = check["observed"]
        limit = check["budget"]
        obs = "-" if observed is None else f"{observed:.2f}"
        lim = "-" if limit is None else f"{check['op']} {limit:.2f}"
        lines.append(f"| {check['cell']} | {obs} | {lim} | {check['status']} |")
    lines.append("")
    lines.append(
        "This gate is manual (design section 10.4): it needs a real RWX mount, "
        "fio, three Ferrofin servers on one PostgreSQL and ffmpeg. It does not "
        "run in CI."
    )
    return "\n".join(lines) + "\n"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--budget", default=os.path.join(os.path.dirname(__file__), "budget.toml"))
    parser.add_argument("--measurements")
    parser.add_argument("--out")
    parser.add_argument("--fio-summary")
    parser.add_argument("--compose", help="write measurements.json from --fio-dir/--hls/--extra and exit")
    parser.add_argument("--fio-dir")
    parser.add_argument("--hls")
    parser.add_argument("--extra")
    args = parser.parse_args(argv)
    try:
        budget = load_budget(args.budget)
        if args.fio_summary:
            with open(args.fio_summary, encoding="utf-8") as handle:
                raw = json.load(handle)
            report = {
                "schema": 1,
                "gate": "rwx-perf",
                "verdict": "measured",
                "fio": summarize_fio(raw),
            }
            json.dump(report, sys.stdout, indent=2)
            sys.stdout.write("\n")
            return 0
        if args.compose:
            fio_docs = []
            if args.fio_dir:
                for name in sorted(os.listdir(args.fio_dir)):
                    if name.endswith(".json"):
                        with open(os.path.join(args.fio_dir, name), encoding="utf-8") as handle:
                            fio_docs.append(json.load(handle))
            hls = None
            if args.hls and os.path.exists(args.hls):
                with open(args.hls, encoding="utf-8") as handle:
                    hls = json.load(handle)
            extra = None
            if args.extra and os.path.exists(args.extra):
                with open(args.extra, encoding="utf-8") as handle:
                    extra = json.load(handle)
            built = build_measurements(fio_docs, hls, extra)
            with open(args.compose + ".tmp", "w", encoding="utf-8") as handle:
                json.dump(built, handle, indent=2)
                handle.write("\n")
            os.replace(args.compose + ".tmp", args.compose)
            return 0
        if not args.measurements:
            parser.error("--measurements is required unless --fio-summary or --compose is given")
        if not args.out:
            parser.error("--out is required with --measurements")
        with open(args.measurements, encoding="utf-8") as handle:
            measurements = json.load(handle)
        report = evaluate(budget, measurements)
    except (OSError, ValueError, tomllib.TOMLDecodeError) as error:
        print(f"rwx-perf: {error}", file=sys.stderr)
        return 2
    os.makedirs(args.out, exist_ok=True)
    with open(os.path.join(args.out, "report.json"), "w", encoding="utf-8") as handle:
        json.dump(report, handle, indent=2)
        handle.write("\n")
    with open(os.path.join(args.out, "report.md"), "w", encoding="utf-8") as handle:
        handle.write(render_markdown(report))
    print(f"rwx-perf: {report['verdict']} ({args.out}/report.md)")
    if report["verdict"] == "passed":
        return 0
    if report["verdict"] == "incomplete":
        return 3
    return 1


if __name__ == "__main__":
    sys.exit(main())
