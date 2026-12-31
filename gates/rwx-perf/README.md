# RWX performance gate (DT-12, DT-14)

The manual/release gate for design sections 10.3/10.4 of
`postgres-transcode-design.md`: it measures the I/O profile of a real RWX share
and the latency of HLS playback across three Ferrofin servers on one
PostgreSQL, then evaluates every cell against [`budget.toml`](budget.toml).

**It is not a CI gate.** It needs a mounted `ReadWriteMany` volume, `fio`, and
for the playback cells three Ferrofin servers sharing one PostgreSQL with their
cache on that volume. The offline tests (`make test-gates-offline`) cover the
budget parser, the fio summary and the budget verdicts without a share.

## Status of the budget: proposed (owner decision O-7)

The numbers in [`budget.toml`](budget.toml) are **proposed** by the design
(section 10.3), not an accepted owner decision. The gate reports the measured
value next to every proposed limit and stamps the report with `owner_decision =
O-7` and `budget_status = proposed`; `decision_required` stays true until the
owner accepts or changes the file. If the gate fails its budget, the design's
recorded fallback is local scratch (`emptyDir`) for encoding plus a bounded
handoff ring on RWX (section 10.5), not a silent budget change. The file is the
decision record: change it there, not in the gate code.

## What it measures

| Cell | Source | Proposed budget |
|---|---|---|
| `publish_to_readable_p95_ms` | owner publish to another node reading the segment | <= 500 ms |
| `ttff_1080p_p95_ms` | first playlist request to first 1080p H.264 segment body, N = 20 | <= 5 s |
| `ttff_4k_hevc_p95_ms` | same, 4K HEVC | <= 10 s |
| `seek_p95_ms` | request for a far-ahead segment to its body | <= 3 s |
| `failover_gap_segment_durations` | owner killed at segment N to next new segment | <= 2 segment durations |
| `metadata_op_p95_ms` / `p99_ms` | fio create/rename/unlink of small files | <= 20 ms / <= 100 ms |
| `aggregate_write_mb_s` | fio 2 MiB write + fsync, 4 jobs, aggregate | >= 60 MB/s |
| `min_write_bitrate_multiple` | slowest job write throughput / its stream bitrate | >= 3x |

The fio profiles are the three commands of design section 10.2 (`segwrite`,
`meta`, `readback`) run in a private folder on the mounted share and deleted on
exit. `hls_probe.py` measures `ttff_1080p`, `ttff_4k_hevc` and `seek` across
the three server URLs (`N = RWX_REPS`, default 20). `publish_to_readable` and
the failover gap need the harness that kills the active owner; they are merged
from `FERROFIN_EXTRA_MEASUREMENTS` (a JSON object with `cells`). Until they are
measured the report verdict is `incomplete`, never `passed`.

Mount options are recorded in `mount.txt` (design section 10.6: `noatime`, short
attribute cache on NFS; the PostgreSQL data directory never belongs on the
share).

## Running it

```bash
export FERROFIN_GATES_DIR=/srv/gates          # or pass --out DIR
export FERROFIN_RWX_DIR=/mnt/rwx              # a real mounted RWX path
# three servers on one PostgreSQL, cache on the RWX share, /metrics on;
# ids.json is {"token", "user", "stream", "stream_4k"?}:
export FERROFIN_SERVER_URLS=http://pod-a:8096,http://pod-b:8096,http://pod-c:8096
export FERROFIN_HLS_IDS=/path/to/ids.json
export FERROFIN_EXTRA_MEASUREMENTS=/path/to/extra.json   # optional: publish/failover cells
gates/rwx-perf/run.sh
```

`--measurements FILE --out DIR` skips measuring and evaluates an existing
`measurements.json`; `--fio-only` runs only the fio profiles. Writes `report.md`
and `report.json` (every cell with observed value, budget and pass/fail) plus
`measurements.json`, `fio-*.json`, `hls.json`, `mount.txt`. Exit status: 0 all
cells pass, 1 a cell failed, 2 refused or a measurement failed to run, 3 a
required cell was not measured.

The fio run is on one node unless the operator runs the same command from a
second node on the same share; the cross-node publication and failover cells
come from the three-server playback run. Run the gate on the real topology for
release evidence.

## Tests

```bash
python3 -m unittest discover -s gates/rwx-perf/tests   # evaluator, budget, CLI exit codes
bats gates/rwx-perf/tests                              # preflight refusals and offline report
shellcheck -x gates/rwx-perf/run.sh
```
