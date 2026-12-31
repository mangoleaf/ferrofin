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
- **Drain.** The local transcode runtime is quiesced and its ffmpeg processes
  are stopped first, before ownership is released: `stop_local_transcodes_for_drain`
  marks the controls loop quiesced (no heartbeat/renew after this point), kills
  and waits for every local ffmpeg, releases its live streams and keeps the
  shared files for a successor. Only then `flush_transcode_ownership` records
  the last served segment, and `ferrofin-core::ha_drain::DrainCoordinator`
  commits `State = 'handoff'` and releases the lease inside one writing
  transaction; terminal rows are only released, and rows whose fence was lost
  are left with their new owner. `finish_drain` drops the local registry
  entries without deleting files or touching the released rows. Every database
  transition is state-guarded: `publish_segment`/`renew`/`finish` only touch
  `starting`/`running`, and `handoff` only `starting`/`running`/`handoff`, so a
  racing heartbeat cannot put `running` back after handoff. The whole shutdown
  (announcement, steps 2-4, axum drain) uses one deadline anchored at the
  signal (`shutdown_timeout_secs` total); the announcement's presence and
  session broadcasts are each bounded to 1 s, transcode stop/flush/handoff runs
  before background service shutdowns, and a timeout still re-runs the local
  stop before returning. On PostgreSQL WebSocket close moves after the axum
  drain; on SQLite the same drain still refuses new logins/transcodes and
  readiness requires `Serving`, so SQLite keeps single-process behaviour but
  not the old immediate-close timing exactly.
- **Transcode ownership wiring.**
  `ferrofin_mediaencoding::transcoding::ownership::TranscodeOwnership` wraps
  the new repo. `TranscodeManagerImpl` claims the row before ffmpeg starts
  (output id is the planner's deterministic playlist stem; staging dir is the
  output's parent for now), refuses a start when another live owner holds it,
  heartbeats every TTL/3 from the controls loop with the highest served segment
  as `CompletedSegment`, kills a job when a heartbeat returns a lost fence, and
  finishes+releases on teardown/supersede/failed start. Exited children stop
  being heartbeated and release their row, and a replaced exited job releases
  its row before the same-pod restart acquires the next fence (M1). A lost
  fence kills only the registry entry still holding that exact output id and
  token, keeping shared files (M2). Another live owner is a typed
  `StartFfmpegError::Busy` -> `ServiceError::Busy` (503 + `Retry-After`) and
  does not feed the HLS restart breaker (M6). The idle reaper also calls
  `reap_expired` on PostgreSQL (m1). Every update is fenced on
  `(OwnerInstanceId, FencingToken)` and an unexpired database-clock lease;
  a successor inherits `CompletedSegment` and resumes at `+ 1`. Cross-pod
  acquire serialises through the existing PostgreSQL writer transaction lock;
  in-process `segment_locks` keep their local role. `ferrofin-mediaencoding`
  now depends directly on `ferrofin-db` for this ownership row (db is still the
  only SQL owner; the traits crate only carries the manager lifecycle hooks).
- **Readiness probes bound database waits.** The `database` and `schema`
  checkers each time a database call out after 2 s, so a PostgreSQL outage
  answers a prompt typed 503 instead of waiting out the pool acquire timeout.
- **Migration lint scope and model (HA-13).** The lint scans both chains from
  0066 (the HA series); the preceding Jellyfin-owned chain predates the
  header/expand conventions and is pinned by its own immutability tests. It
  parses statements individually: expand rejects destructive statements and
  destructive DML, non-widening type changes (only `BIGINT`, `TEXT`, `DOUBLE
  PRECISION` targets are accepted statically), `SET NOT NULL`, `NOT NULL`
  columns without defaults, unvalidated foreign keys, and any index on an
  existing table; `CONCURRENTLY` and `-- no-transaction` files are refused
  because `migration_versions` runs every migration in a transaction. A
  contract migration must carry a `-- upgrade` comment line and a numeric
  `UPDATE` of `FerrofinMeta.SchemaCompatLevel` above the level in effect before
  it.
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
