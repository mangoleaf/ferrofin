# PostgreSQL HA phase 5: lifecycle and transcode ownership notes

Recorded decisions and deviations from the design draft in
`design/ha-state-in-db:docs/investigations/postgres-ha-state-design.md`
(phase 5 at migrations 0060/0061 there; this branch is at 0071/0072 after
phases 1-4).

- **Migrations 0071 and 0072.** `0071_cluster_transcode_jobs.sql` adds
  `FerrofinTranscodeJobs` with the design's owner/lease/fence/heartbeat/handoff
  columns and three indexes in both chains; `0072_schema_compat_level.sql`
  seeds `FerrofinMeta.SchemaCompatLevel = 1` idempotently. Both are expand-only
  (pure DDL plus one idempotent seed), backfill nothing, leave the compatibility
  level unchanged, and have no PostgreSQL-only variant. The seeded row joins
  `SEEDED_ROWS` in `ferrofin-db::postgres::schema`; the export report names the
  new table.
- **Schema compatibility.** `ferrofin-db::schema_compat` owns the key,
  `MIN_SCHEMA_COMPAT = MAX_SCHEMA_COMPAT = 1`, parsing (missing/non-numeric
  reads as 0) and the range check. `/health/ready` runs the `schema` checker
  beside `database`; a level outside the binary's range or an unreadable value
  is 503. A pending expand migration does not move the level, so N-1 stays
  ready during a rolling update.
- **Instance role and presence.** The server's `FerrofinLifecycleController`
  carries `Starting -> Serving -> Draining`; readiness requires `Serving`. On
  PostgreSQL the same controller mirrors the role into a `FerrofinInstances`
  row through `ferrofin_cluster::presence::InstanceRegistry`, using the process
  `ha_leases::instance_id()` so leases, claims, transcode rows and presence name
  the same pod. Presence heartbeats every 10 s with a 30 s TTL; boot writes the
  row, `set_serving` writes `serving`, the shutdown trigger writes `draining`
  (1 s bounded best effort), and teardown deregisters (1 s bounded best effort).
  On SQLite no presence registry is attached and readiness still uses the local
  role plus the seeded schema level.
- **Drain.** `ferrofin-core::ha_drain::DrainCoordinator` performs the durable
  handoff: for every row owned by this pod it commits `State = 'handoff'` with
  `CompletedSegment` (and a fresh short lease) while still the owner, then
  releases the lease; terminal rows are only released, and rows whose fence was
  lost are left with their new owner. The server shutdown future runs steps
  2-4 before axum's drain: `SessionManager::begin_draining` refuses new logins
  (existing tokens continue), `HlsStreamManager::begin_draining` refuses new
  transcode starts while serving already-produced segments, tasks/scans/Live TV
  captures/attachments stop taking work, HLS flushes ownership, the coordinator
  hands off transcodes, and HLS kills local jobs. The whole step is bounded by
  `shutdown_timeout_secs`. On PostgreSQL WebSocket close moves after the axum
  drain (SQLite keeps the old immediate close).
- **Transcode ownership wiring.**
  `ferrofin_mediaencoding::transcoding::ownership::TranscodeOwnership` wraps
  the new repo. `TranscodeManagerImpl` claims the row before ffmpeg starts
  (output id is the planner's deterministic playlist stem; staging dir is the
  output's parent for now), refuses a start when another live owner holds it,
  heartbeats every TTL/3 from the controls loop with the highest served segment
  as `CompletedSegment`, kills a job when a heartbeat returns a lost fence, and
  finishes+releases on teardown/supersede/failed start. Every update is fenced
  on `(OwnerInstanceId, FencingToken)` and an unexpired database-clock lease;
  a successor inherits `CompletedSegment` and resumes at `+ 1`. Cross-pod
  acquire serialises through the existing PostgreSQL writer transaction lock;
  in-process `segment_locks` keep their local role.
- **Tests.** `migration_lint` checks both chains plus synthetic rule cases
  (HA-13). `cluster_transcodes` covers acquire/renew/publish/handoff/finish/
  release/takeover/reap and schema level parsing on both backends by default.
  `ha_drain` proves the cursor-commit-before-release ordering and the two-child
  SIGTERM handoff (HA-11); `ha_10_readiness_*` covers role/schema/database on
  SQLite by default and PostgreSQL when configured. `ha_lifecycle` boots two
  real `ferrofin-server` processes on one PostgreSQL through a TCP proxy for
  HA-10/HA-19 (presence role count, schema mismatch on both, outage live 200 /
  ready 503 typed failure / same PIDs / session served after recovery) and has
  an `#[ignore]`d real-ffmpeg HA-11 server test (`--include-ignored`).

## Remaining for Stage 3 (distributed transcode)

- Placement and capability detection, failover policy, and cleanup of terminal
  rows beyond `reap_expired`.
- Per-owner staging directories and atomic segment publication (DT-02/DT-03);
  today `StagingDir` records the shared output parent and ffmpeg still writes
  directly to the final paths.
- Cross-pod find/evict/start serialisation keyed on the output id (an advisory
  lock) and resuming a handed-off job from `CompletedSegment + 1` on the new
  owner; the ownership row and resume cursor exist, the runtime starts fresh
  jobs only.
