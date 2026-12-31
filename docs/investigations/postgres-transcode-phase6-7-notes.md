# Distributed transcode phases 6-7 notes (DT-11, DT-12, DT-14 and HA-12 gate)

Decisions and evidence for the remaining Stage 3 items of
`design/distributed-transcode:docs/investigations/postgres-transcode-design.md`
(sections 10 and 11) and the real rolling-update gate (HA-12) on top of the
approved phases 1-5.

## Requirement traceability

`DT-11`, `DT-12`, `DT-14` and `HA-12` are now covered as follows. The gates are
mapped explicitly (Q-10), not forced into nextest:

- **DT-11 `proof`** - `dt_11_transcode_metrics_render` in
  `crates/ferrofin-mediaencoding/src/transcoding/metrics.rs`, plus the
  dashboard lint in `apps/ferrofin-server/tests/dashboards.rs`.
- **DT-12 `gate`** - `gates/rwx-perf/` (manual/release). The budget numbers are
  recorded as proposed (owner decision O-7) in `gates/rwx-perf/budget.toml`;
  the design's fallback is in that file's `[decision]` table.
- **DT-14 `gate`** - `gates/rwx-perf/` (manual/release), same budget file.
- **HA-12 `gate`** - `gates/k8s-rolling-update/` (nightly/manual): kind or any
  cluster with a real RWX StorageClass, two replicas, PostgreSQL, active HLS
  client, `rollout restart` and owner-pod deletion.
- `DT-13` remains the `#[ignore]`d real-ffmpeg nextest proof from phase 4-5.

## DT-11: per-node transcode metrics and dashboard

- New module `ferrofin_mediaencoding::transcoding::metrics` (OTel API only;
  the `prometheus` crate stays in `ferrofin-metrics`), installed by
  `metrics_wiring::install_subsystem_instruments` next to the scan and provider
  instruments, so it is a no-op until metrics are enabled.
- The ten design metrics are implemented with their bounded labels:
  `ferrofin_transcode_jobs{state}` (observable gauge),
  `ferrofin_transcode_jobs_total{result}`,
  `ferrofin_transcode_job_start_seconds{placement,accelerator}`,
  `ferrofin_transcode_segment_publish_seconds`,
  `ferrofin_transcode_failover_total{reason}`,
  `ferrofin_transcode_takeover_gap_seconds`,
  `ferrofin_transcode_lease_lost_total`,
  `ferrofin_transcode_rejected_total{reason}`,
  `ferrofin_transcode_queue_depth` and
  `ferrofin_transcode_gpu_busy{accelerator}`. No label carries an output id,
  item, pod id or instance; the target labels aggregate per-node values.
- Counters seed every bounded label combination at zero at install. Observable
  callbacks read atomics only: job states and GPU activity are updated by the
  mediaencoding manager/ownership runtime, and the queue depth is refreshed by
  the server's existing background sampler from a new
  `cluster_transcodes::queue_depth` query (assigned starting rows with no
  process and an unexpired lease).
- Recording points: acquire/adopt and start/teardown in the transcode manager
  (placement local vs remote assignment, effective encoder accelerator);
  segment publish in the fenced publish pass; takeover reasons and lease age in
  `TranscodeOwnership::claim_inner`; lost fences on zero-row renew/commit,
  process-id record; rejections for placement no-candidate, admission caps,
  draining and hash mismatch. Takeover baselines are carried as an absolute
  database timestamp (`takeover_since_ms`) in the remote-assignment mailbox and
  converted back to age on adoption, so the main remote-assigned failover path
  records the gap too; handoff/release baselines use the handoff commit/release
  row times, and terminal failed rows are retries (no stale-expiry gap).
  `jobs_total{result}` maps non-zero/unknown child exit and lost-fence teardown
  to `failed`, and clean exit/stop to `finished`. All counters, including
  `lease_lost_total`, are seeded at zero.
- Dashboard: `contrib/metrics/grafana-transcode.json` (byte-equal copy in
  `charts/ferrofin/dashboards/grafana-transcode.json` because the existing chart
  dashboard test requires it; no chart template/values changes). The existing
  lint in `apps/ferrofin-server/tests/dashboards.rs` now includes the module's
  `METRIC_NAMES` and the `state`/`placement`/`accelerator`/`reason` labels.
- Tests run: `cargo test -p ferrofin-mediaencoding --lib transcoding::metrics`
  (4 passed, including exit-code classification and lease-lost seeding),
  `transcoding::ownership` (10 passed, including remote-assigned takeover
  baseline and takeover classification), `ferrofin-db --test
  cluster_transcodes` (including the new queue-depth test) and
  `ferrofin-server --test dashboards` (3 passed). The render test uses an
  isolated OTel SDK exporter and checks the exact name set and bounded label
  values; it does not boot a full server `/metrics` scrape (covered by the
  existing metrics/prometheus tests for the shared pipeline).

## DT-12/DT-14: RWX performance gate

- `gates/rwx-perf/` adds `budget.toml` (all numbers from design section 10.3,
  marked proposed/O-7 with the section 10.5 fallback), `evaluate.py`
  (budget/comparison/report, stdlib + `tomllib`), `hls_probe.py` (TTFF and seek
  against one or more server URLs, same PlaybackInfo flow as gates/bench/ttfs),
  `run.sh` (fio profiles of section 10.2 on the real mount, optional HLS probe,
  optional `FERROFIN_EXTRA_MEASUREMENTS` for cells measured by an external
  harness, then evaluate) and README.
- The gate reports `incomplete` (exit 3) for any required cell not measured;
  it never treats a missing cell as pass. `publish_to_readable` and failover gap
  have no built-in three-server chaos harness in this branch and must come from
  `FERROFIN_EXTRA_MEASUREMENTS` or be added to the manual run; this is stated in
  the README and report.
- Tests run: `python3 -m unittest discover -s gates/rwx-perf/tests` (12
  passed, including the aggregate-write run/no-run edge cases and hls_probe
  host/seek handling), `bats gates/rwx-perf/tests` (5 passed), `shellcheck -x
  gates/rwx-perf/run.sh`. The live gate was NOT run in this session (no RWX
  mount, fio, PostgreSQL or ffmpeg run attempted).

## HA-12: Kubernetes rolling-update gate

- `gates/k8s-rolling-update/` adds `run.sh` + `lib.sh` (namespace-scoped
  PostgreSQL, RWX config/transcode/media PVCs, two-replica RollingUpdate
  deployment, media copy, bootstrap, `hls_client.py`, rollout restart,
  `FerrofinTranscodeJobs JOIN FerrofinInstances.PodName` lookup and deletion of
  the resolved owner pod with no arbitrary-pod fallback, report),
  `invariants.py` (playlist parsing and strict contiguous progression/no
  duplicate checks, JSONL log validation), `hls_client.py`, `bootstrap.py` and
  README with the kind + RWX provisioner prerequisites. It refuses an existing
  namespace, creates and deletes only its own namespace, and keeps passwords
  and the bootstrap token in a private 0700 temp directory (Secret created from
  0600 files; nothing secret in `OUT`).
- It is documented as manual/nightly, not CI: it needs a cluster, a real RWX
  StorageClass, an image with ffmpeg and a media file.
- Tests run: `python3 -m unittest discover -s gates/k8s-rolling-update/tests`
  (10 passed), `bats gates/k8s-rolling-update/tests` (12 passed, including
  namespace safety, secret handling and owner-resolution fail-closed cases),
  `shellcheck -x gates/k8s-rolling-update/run.sh
  gates/k8s-rolling-update/lib.sh`. The live Kubernetes run was NOT executed in
  this session (no cluster/RWX storage in this environment).

## Not done here / final PR integration

- No Helm chart template, values or README changes; only the required byte-equal
  dashboard copy under `charts/ferrofin/dashboards/` was added beside the
  `contrib/metrics` source, matching the existing dashboard test contract.
- No live RWX performance or Kubernetes rolling-update evidence was recorded; the
  gates and their offline tests are ready, and the manual/nightly runs still
  need to be scheduled and recorded against the owner-accepted budget (O-7).
- The requirement traceability files/scripts from the design branch are not in
  this worktree; when they are integrated, mark DT-11 `proof`, DT-12/DT-14
  `gate` and HA-12 `gate` as listed above.

## Review fix: shared-volume startup and cleanup ownership

`build_media_encoding` no longer clears the transcode directory on boot when
cluster ownership is attached (`cluster_db: Some`). On the shared PostgreSQL /
RWX deployment the root may hold another pod's live generation, playlist, init
and segments; boot leaves them untouched. The upstream
`DeleteEncodedMediaCache` clear stays only for SQLite / single-process mode
(`cluster_db: None`).

Cleanup ownership on the shared root is the DB fence plus the lease-held
sweep (`ha_transcodes`): `sweep:transcodes` prunes only sealed old generations
past the client window, terminal rows past retention, stale `.tmp` files inside
a known output's generation directories and orphan output trees without a row;
a live row's current generation is never deleted, and reap/recovery
transactions are row-locked/fenced. Unknown files at the root, including
root-level `.tmp` entries, are not swept. Test:
`build_media_encoding_with_cluster_ownership_keeps_another_pods_generation`
boots a second server configuration against the same root while pod A owns an
active generation and asserts its playlist/segments/init and a foreign root
temp file stay intact.
