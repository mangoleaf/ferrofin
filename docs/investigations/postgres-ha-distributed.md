# PostgreSQL parity, HA and distributed transcoding

Proposed work for the 1.6.0 line, from a contributor. This is a **specification
only**: no behaviour is claimed to exist yet, and none of it is an owner decision.
Work is on `spec/postgres-ha-distributed`, based on `release/v1.6.0` (`618251d1f`).

The goal is three changes in order:

1. PostgreSQL as an equal backend next to SQLite, with a proven
   `sqlite -> postgres -> sqlite` round trip that still leaves a file Jellyfin
   reads.
2. Durable runtime state in the database (PostgreSQL only), so several replicas
   can run and a Kubernetes rolling update does not cut playback.
3. Distributed transcoding across the replicas, still PostgreSQL-only and with
   the transcode cache on a `ReadWriteMany` PVC.

## Contribution shape

The three stages live independently and are three pull requests upstream,
against `release/v1.6.0`:

- **PR A**: PostgreSQL parity and the round trip (`PG-*`, `RT-*`).
- **PR B**: HA in the database, `PostgreSQL` only (`HA-*`).
- **PR C**: distributed transcoding, `PostgreSQL` and state-in-DB only
  (`DT-*`).

On the contributor's fork each stage may be split further (`pr1`, `pr2`, …)
for review; upstream, each stage is one pull request, so a stage never waits
for the next one. The quality requirements (`Q-*`) apply to every PR.

Prior art was read for ideas only, not code: [grpc-ffmpeg](https://github.com/CrystalNET-org/grpc-ffmpeg)
and its [Jellyfin plugin](https://github.com/CrystalNET-org/Jellyfin.Plugin.GrpcFfmpeg)
(GPL-3.0), [scaleplex](https://github.com/Varashi/scaleplex) (GPL-3.0) and
[Jellyfin-Distributed-HEVC-Transcoding-Plugin](https://github.com/harichselvamc/Jellyfin-Distributed-HEVC-Transcoding-Plugin)
(MIT).

## Finding

Ferrofin is single-writer by construction. The database handle wraps SQLite:
many reader connections, exactly one writer, WAL, a background checkpoint
(`crates/ferrofin-db/src/database.rs`). The Helm chart says it in one line:
"Ferrofin is single-writer (SQLite); leave at 1" (`charts/ferrofin/values.yaml`),
and its README forbids two nodes on one database file. Everything that would
need to be shared for a second replica, sessions, WebSocket sinks, SyncPlay
groups, transcode jobs, the scan queue, scheduled-task runs and Live TV capture,
lives in process memory today.

At the same time the 1.6.0 line already proves the Jellyfin round trip **on
SQLite**: `ferrofin-server export-jellyfin` copies a stopped data directory with
a database snapshot (`crates/ferrofin-db/src/export/`), and `gates/roundtrip/`
boots a real Jellyfin 12.4 on what Ferrofin leaves. What is missing is the
middle of the chain, PostgreSQL, and the multi-replica behaviour.

## Baseline evidence

Read at `release/v1.6.0` unless stated.

- **Backend.** The only enabled sqlx driver is `sqlite` (workspace
  `Cargo.toml`); `sqlx-postgres` is in `Cargo.lock` but nothing builds it
  (`docs/SUPPLY_CHAIN.md`). The server builds only `sqlite://` URLs
  (`apps/ferrofin-server/src/config.rs`), and `Database::connect` also accepts
  `sqlite:` and `sqlite::memory:` (`crates/ferrofin-db/src/database.rs`).
- **Schema.** `crates/ferrofin-db/migrations/` runs from `0001` to `0055` at
  `release/v1.6.0`, and its Jellyfin tables are pinned to a real Jellyfin 12.2
  database by `crates/ferrofin-db/tests/schema_conformance.rs`. Adoption of an
  existing Jellyfin database is one-way and snapshots the original to
  `jellyfin.db.pre-ferrofin` (`crates/ferrofin-db/src/database.rs`,
  `gates/adoption/README.md`).
- **Existing branch.** `pr1/sqlite-backend-isolation` (on the fork, PR #1506) is
  one commit: a naming seam, `DatabaseBackend`/`DbDialect` with only the SQLite
  variant (`crates/ferrofin-db/src/backend.rs`). `pr2` and `pr3` do not exist on
  any remote.
- **HA.** One replica by default; one PVC at `/data`; a plain `ClusterIP`
  Service with no session affinity (`charts/ferrofin/`). Sessions, sinks, jobs,
  locks, groups and caches are `Arc<Mutex<...>>` fields in the process
  (`crates/ferrofin-core/src/session_manager.rs`, `session_bus.rs`,
  `sync_play_manager.rs`; `crates/ferrofin-mediaencoding/src/transcoding/manager.rs`;
  `crates/ferrofin-hls/src/hls_stream_manager.rs`).
- **Transcoding.** The output identity is deterministic, a `DefaultHasher` hash
  of the request fields including the play session (`apps/ferrofin-server/src/planner.rs`,
  `output_id`), and segments are written by ffmpeg into the transcode root,
  which is the configurable cache directory. Job lookup is in memory by
  `PlaySessionId`.
- **SQLite-specific SQL.** `docs/investigations/postgres-ha-sql-inventory.csv`
  records 572 real SQL sites (577 construct occurrences): 340 need a dialect
  variant, 150 have a PostgreSQL native equivalent and 82 are portable. The
  worst files are `0050_datetime_text_ef_form.sql`, `item_persistence_service.rs`,
  `adoption_repairs.rs`, `database.rs` and `intro_skipper_repository.rs`.

## Required rule

Three words are used strictly:

- **Parity**: the same behaviour from either backend, proven by the same tests.
- **Conformance**: the SQLite artifact still matches the Jellyfin baseline,
  proven by the existing pins and the adoption gate. PostgreSQL has no Jellyfin
  baseline: Jellyfin never opens it. Conformance is a property of the SQLite file
  at the ends of the chain, never of the PostgreSQL database in the middle.
- **Proof**: an executable check that **fails on the base commit and passes
  after the change**, or that passes a mutation check. A test that can pass
  before the work proves nothing, and a requirement is met only when such a
  proof exists and passes.

The round trip is a chain of **copies**, never in-place conversion, so the
one-way adoption wording stays true:

```
jellyfin.db --adopt--> ferrofin sqlite A --copy--> postgres --copy--> ferrofin sqlite B --export--> jellyfin
```

`A` and `B` must be the same database, and Jellyfin must boot on the export of
`B`.

Every requirement has an id. A traceability gate expands each id to a nextest
filter and fails if the filter matches no test; a second gate (`Q-09`) checks
that the matched test is discriminating.

### Backend parity (PR2)

| ID | Requirement | Proof |
|---|---|---|
| PG-01 | Every accepted URL form is enumerated (`sqlite://`, `sqlite:`, `sqlite::memory:`, `postgres://`, `postgresql://`); the default stays SQLite; `mysql://` is a typed error. | config unit tests, including the error string, + a PG boot test in the backend matrix |
| PG-02 | Every database test that is not on the documented SQLite-only allowlist passes on both backends, each test in its own PostgreSQL schema/database. A gate fails if a non-allowlisted test is skipped. | backend-matrix CI job with a PostgreSQL service |
| PG-03 | The PostgreSQL schema is derived from the SQLite chain by a version-pinned translator and pinned by a golden file; `pg_schema_conformance` compares tables, columns, nullability, defaults, keys, foreign keys (with their `ON DELETE` action), uniques, indexes including partial predicates, check constraints (the golden pins the expressions; PostgreSQL's count is compared) and identity columns, for Jellyfin-owned and `Ferrofin*` tables. | `crates/ferrofin-db/tests/pg_schema_conformance.rs` |
| PG-04 | Every SQLite-only construct is classified, and each class has its own table-driven test with a construct-to-test map: `INSERT OR IGNORE` keeps ignoring *all* constraint violations (not only unique/exclusion), `INSERT OR REPLACE` keeps its delete-and-insert semantics (triggers, cascades), `GLOB` is translated with regex metacharacters escaped, and the table-rebuild `PRAGMA foreign_keys=OFF` maps to deferred constraints. | `scripts/sql-dialect-inventory.py` + per-construct semantic tests |
| PG-05 | PostgreSQL starts from the translated baseline (exactly one recorded baseline version), a restart is a no-op, and future migrations apply as translated deltas recorded in `_sqlx_migrations`. | PG boot test |
| PG-06 | PostgreSQL integrity checks replace the SQLite ones (`foreign_key_check`, constraint validation) and run at boot; an injected violation makes boot refuse. | PG boot test (amcheck availability pinned) |
| PG-07 | Snapshot and backup work on PostgreSQL: `pg_dump` runs with matching client/server versions inside the container, restores into a second database, Ferrofin boots on it and per-table digests match. | restore test |
| PG-08 | Every application transaction either takes the advisory lock mapped from `BEGIN IMMEDIATE` or runs serializable; a static check asserts the mapping at every site, an injected deadlock proves the retry, and N-writer invariant tests end consistent. | transaction audit test + deadlock-injection test + concurrency tests |
| PG-09 | `rowid` is handled as both ordering and identity: `ORDER BY rowid` becomes an explicit order column, `WHERE rowid =` and `min/max(rowid)` are rewritten to the primary key or preserve an explicit id, and the round-trip digest includes those values. | dialect tests + round-trip order digests |
| PG-10 | `NOCASE` comparisons keep SQLite's ASCII-only semantics with one named expression (for example `lower(x COLLATE "C")` or an ASCII `translate`), proven on a Turkish-locale database so the result cannot depend on the database locale. | collation tests (ASCII, accents, `É`, `İ`, `ß`) |
| PG-11 | The PostgreSQL pool has no single-writer pool, the WAL checkpoint task is disabled there, and shutdown closes every pool, asserted from `pg_stat_activity` with no session left, LISTEN included. | PG boot/shutdown test |
| PG-12 | The SQLite path is unchanged: `schema_conformance` (nextest) and `gates/adoption` (shell) both still pass. | existing gates |
| PG-13 | PostgreSQL performance is within a budget the owner sets, on named gated cells, measured by a PostgreSQL profile in `gates/bench`. | release-only bench |
| PG-14 | `LIKE` keeps SQLite's ASCII case-insensitivity on every query that uses it. | LIKE tests (`%a%` vs `A`, accents) |
| PG-15 | `ORDER BY` results match: text sorting by code point (BINARY), and NULLs first for `ASC`, last for `DESC`, for every list, pagination and next-up query. | ordering tests with NULLs and accented text |
| PG-16 | The remaining SQLite functions have tested equivalents: `julianday`, `instr`, `printf`, `group_concat`, a negative `LIMIT`, and `= 1`/`= 0` comparisons against boolean columns. | one test per construct |
| PG-17 | Sequence and identity state is restored after copy and after restore (`setval`), including `sqlite_sequence` high-water marks above `max(id)`. | copy/restore test |
| PG-18 | A PostgreSQL outage or restart mid-request yields a typed error, never a panic; the pool recovers and readiness returns without restarting the server. | PG restart injection test |
| PG-19 | Hot queries keep pinned plans on PostgreSQL (`EXPLAIN (FORMAT JSON)`) wherever SQLite pins one. | plan-pin tests |

### Round trip (PR2)

| ID | Requirement | Proof |
|---|---|---|
| RT-01 | `sqlite -> postgres` copies every table (enumerated: Jellyfin-owned, `Ferrofin*`, `_sqlx_migrations`, sequence state); row counts and canonical per-table content digests match the source. | copy test on adoption fixtures |
| RT-02 | `postgres -> sqlite` produces a file that passes `schema_conformance`, including the `Ferrofin*` tables. | copy test |
| RT-03 | The produced file passes `PRAGMA integrity_check` and `foreign_key_check`. | copy test |
| RT-04 | Jellyfin 12.4 boots on the final export. The `--via-postgres` route is a new gate mode, and "boots" is the existing gate's boot checks. | `gates/roundtrip --via-postgres` (to build) |
| RT-05 | Every supported adoption generation (10.11.8 to 12.4.0) round trips, one route per generation, nightly with a timeout. | roundtrip matrix (nightly) |
| RT-06 | Values are preserved in a defined domain: `sqlite_sequence`, GUID case, datetime text, every byte value in a BLOB, `NULL` versus `''`, unicode, presentation keys, and dynamically typed values. Values PostgreSQL cannot hold (NUL or invalid UTF-8 in TEXT) fail loudly, naming table and column; the property domain and that failure are both specified. | edge-value fixtures + property tests |
| RT-07 | The round trip is idempotent and each result is compared to the source, not only to the previous run. | property test |
| RT-08 | A crash at any named checkpoint leaves a resumable state with no success marker, and resuming equals a clean run. | fault-injection test (abort points by env var) |
| RT-09 | The tool refuses a non-empty or incompatible target, and a target with matching counts but a wrong digest. | negative tests |
| RT-10 | A defined corruption (invalid UTF-8, wrong type, dangling blob) makes the tool fail with a typed error naming table and row. | negative test |
| RT-11 | The copy refuses to run while a server holds the source, reusing the export's shm-lock refusal, tested with a real server process. | lock test |
| RT-12 | `export-jellyfin` from a PostgreSQL-backed server produces the same file as the export from the SQLite copy B. | export comparison test |

### HA (PR3)

| ID | Requirement | Proof |
|---|---|---|
| HA-01 | Live sessions are rows in the database and survive a pod restart; a stale session expires by heartbeat, tested without sleeping (a heartbeat written in the past, then a sweep). | restart test |
| HA-02 | A written design covers the cross-pod bus (LISTEN/NOTIFY or an outbox table), including the 8000-byte NOTIFY limit and non-durability. | design record + two-process test with an oversized payload and a dropped connection |
| HA-03 | SyncPlay group state crosses pods, including a pod death with a group active. | two-process test |
| HA-04 | Quick Connect crosses pods: one-time use, expiry on the database clock, per-user scoping. | two-process test |
| HA-05 | Scheduled tasks run once per cluster: A holds the lease while B tries (no sleep), then A dies and B runs after expiry. | two-process test |
| HA-06 | The scan queue is in the database and a scan is claimed once, including a crash mid-scan and re-claim. | two-process test |
| HA-07 | A Live TV recording has exactly one owner, including a tuner conflict and owner-death failover. | two-process test |
| HA-08 | Cache invalidation crosses pods for auth, directory and row caches: an invalidation event (clock injected, not slept) makes the old token fail on every pod. | two-process test |
| HA-09 | Configuration writes are serialised across pods for the same key, different keys do not block, and a write is readable on the other pod. | concurrent-write test |
| HA-10 | Readiness reflects database reachability, schema *compatibility* with this binary (not up-to-dateness) and role; liveness stays process-only; a dead database means live but unready. | health tests |
| HA-11 | `SIGTERM` drains: no new sessions, in-flight requests finish, and a transcode is finished or handed off *before* its lease is released (consistent with DT-13). | shutdown test with an active request and transcode |
| HA-12 | A rolling update does not cut an active HLS playback: the test polls the playlist (no sleeps), forces the kill at segment N, and asserts a monotonic sequence with no gap or duplicate across the roll. | `gates/k8s-rolling-update` (to build, kind + single-node RWX provisioner, nightly) |
| HA-13 | Migrations are expand/contract: the pinned N-1 release image and the N binary run together on one database, and a lint refuses a non-expand/contract migration. | two-version test + migration lint |
| HA-14 | `kill -9` at a named point (for example after acquiring a lease) loses no durable state and resumes with no split brain. | fault-injection test |
| HA-15 | Lease expiry uses the database clock: with a fake `Clock` (or `libfaketime`) on one process at +1 h, expiry is unchanged. | clock-skew test |
| HA-16 | The chart allows `replicas > 1` only with PostgreSQL and ships a PodDisruptionBudget, anti-affinity, `maxUnavailable`, and RWX data and transcode PVCs. | `helm template` golden files (+ helm-unittest if adopted) |
| HA-17 | Two processes never write one SQLite file: a process-held exclusive lock makes the second refuse, aligned with the chart's documented two-pod overlap during a SQLite rolling update (or the owner changes that policy). | lock refusal test |
| HA-18 | Cache invalidation and the bus design are the only sources of cross-pod truth; no process-local cache answers a request after its invalidation. | covered by HA-02 and HA-08 |
| HA-19 | A PostgreSQL outage is survived: pods stay live, become unready, and recover without restart. | PG outage test |

### Distributed transcoding (PR4)

| ID | Requirement | Proof |
|---|---|---|
| DT-01 | Transcode jobs are database rows with owner, lease, heartbeat and fencing token, with a unique active owner per output and monotonic fences. | schema test + unit tests |
| DT-02 | A given output has exactly one *publisher*: segments are written to a per-owner staging directory and published atomically, so a partial segment is never served. Two races are tested: simultaneous start (two processes, one ffmpeg by `pgrep`) and lease expiry (A paused after spawning ffmpeg, B takes over: one visible playlist, no corrupt segment). If only single-publisher is achievable, the requirement is named that, not "one ffmpeg". | two-process race + lease-expiry race |
| DT-03 | The fence is checked at every publish/commit, and a stale owner's commit is rejected. | fencing test |
| DT-04 | Placement is capacity-aware (load, codec support, per-node limit), deterministic with a tie-break, and never chooses a node without the codec. | scheduler unit tests with fake capabilities |
| DT-05 | Any pod serves playlist, init and segments from the RWX share (a local directory in tests), with a traversal refusal. | three-process test |
| DT-06 | Owner death resumes from the last *complete* segment (a completion marker, not a size) at N+1 with `-start_number`, and the client keeps playing: monotonic playlist, no duplicate or missing segment, bounded measured gap. | failover test |
| DT-07 | The retry rule is a state machine: started + owner death means no second start; not started means retry is allowed. | unit test |
| DT-08 | Cleanup is fence-aware: it never deletes a live owner's segments, and removes orphan segments and expired jobs. | cleanup test |
| DT-09 | A second identical request attaches to the existing job through the output id (byte-identical URL, one ffmpeg, same playlist), and that id is stable across Rust versions. | two-process test + hash pin |
| DT-10 | Boot-time capability detection (QSV, codecs) is recorded per node through an injectable probe (CI has no GPU). | capability test with a fake probe |
| DT-11 | Per-node metrics (jobs, queued, rejected, GPU busy) are asserted on `/metrics`, and the dashboard JSON is linted to reference them. | metrics test + dashboard lint |
| DT-12 | First-frame latency stays inside its budget on the three-node cluster; a release/manual gate, median of N. | latency gate (manual) |
| DT-13 | Shutdown hands a job off or finishes it within `terminationGracePeriodSeconds`, proven under SIGTERM with an active job. | shutdown test |
| DT-14 | The RWX share sustains the segment write/read throughput and seek latency the budget sets. | `gates/rwx-perf` (manual) |
| DT-15 | The output hash algorithm is pinned and version-tagged, so two binaries agree during a rolling update. | hash stability test |

### Quality, security, process

| ID | Requirement | Proof |
|---|---|---|
| Q-01 | `fmt`, `clippy -D warnings`, `deny`, `vet` (new PostgreSQL deps included), `machete`, `check-workspace-deps` pass. | CI |
| Q-02 | Line coverage stays at or above 80% for each touched crate, and new crates are added to the coverage shards. | coverage gate per crate |
| Q-03 | No new `unsafe`: a pinned baseline (existing sites such as the flock in `export/refusal.rs`) or a `cargo-geiger` diff. | baseline/diff gate |
| Q-04 | No secret reaches configuration files, logs or spans; a canary secret is pushed through the log and trace pipeline and must never appear. | canary test |
| Q-05 | Shared-path access is confined; a traversal attempt is refused, including the RWX transcode paths. | path tests |
| Q-06 | Every requirement id resolves to at least one existing nextest test. | `scripts/check-requirements.sh` |
| Q-07 | `CONFIG`, `UPGRADING`, `INSTALL`, the chart README, `FEATURES` and the parity rows are updated. | review |
| Q-08 | A final validation record with evidence is added under `docs/investigations/`. | review |
| Q-09 | Every proof is discriminating: it fails on the base commit, or a mutation check kills it. Existence alone is not a proof. | red-before-green or mutation run |
| Q-10 | Gates that are shell or manual (adoption, round trip, bench, k8s, RWX) are mapped explicitly in the requirements file, not forced into nextest. | `gates/requirements/postgres-ha.toml` |

## Call-site inventory

### SQLite-only SQL, by construct

| Construct | Real SQL lines | Representative files |
|---|---:|---|
| `GLOB` | 116 | `0050_datetime_text_ef_form.sql`, `export_jellyfin.rs` |
| `json_each` | 69 | `intro_skipper_repository.rs`, `adoption_repairs.rs`, `item_count_service.rs` |
| `rowid` | 68 | `adoption_repairs.rs`, `item_persistence_service.rs`, `item_repository.rs` |
| `BEGIN IMMEDIATE` | 67 | `database.rs`, repositories |
| `sqlite_master` | 60 | `database.rs`, `export_jellyfin.rs` |
| `PRAGMA` | 50 | `database.rs`, `item_persistence_service.rs` |
| `ON CONFLICT` | 34 | `item_persistence_service.rs`, `ferrofin-livetv/src/manager.rs` |
| `INSERT OR IGNORE` | 31 | `item_persistence_service.rs`, `people_repository.rs` |
| `strftime(` | 23 | `0007_jellyfin_10118_parity.sql` |
| `COLLATE NOCASE` | 17 | `people_repository.rs`, `0022_peoples_nocase_cover.sql` |
| `json_extract` | 11 | `item_persistence_service.rs` |
| `RETURNING` | 10 | repositories |
| `INSERT OR REPLACE` | 7 | `item_persistence_service.rs` |
| `sqlite_stat1` / `sqlite_sequence` | 5 / 4 | `database.rs` |
| `WITHOUT ROWID` | 2 | `0049_plugin_offered_items.sql` |
| `ferrofin_random()` / `VACUUM INTO` | 2 / 1 | `sqlite_random.rs`, `database.rs` |

The CSV also holds the sites of constructs the first draft missed and that
`PG-14` to `PG-16` now cover: `LIKE` case folding, `ORDER BY` collation and NULL
ordering, `julianday`, `instr`, `printf`, `group_concat`, `LIMIT -1` and boolean
`0`/`1` comparisons. `ATTACH`, `REGEXP`, SQL `datetime(` and
`last_insert_rowid` have no real SQL use.

Counting rule: the CSV counts real SQL lines inside string literals (comments,
Rust identifiers and prose excluded). Raw grep counts are larger because they
count every mention.

### In-memory state that blocks a second replica

| State | Today | Where |
|---|---|---|
| Live sessions | memory | `session_manager.rs` |
| WebSocket sinks | memory | `session_bus.rs` |
| SyncPlay groups | memory | `sync_play_manager.rs` |
| Transcode jobs and locks | memory | `transcoding/manager.rs`, `hls_stream_manager.rs` |
| Segments, playlists, init | disk | transcode root (the cache directory) |
| Scheduled-task runs | memory + JSON files | `scheduled_tasks.rs` |
| Scan queue and progress | memory | `library_manager.rs` |
| Live TV active recordings, tuners | memory | `ferrofin-livetv` |
| Quick Connect | memory | `quick_connect_manager.rs` |
| Auth, directory and row caches | memory | `auth_cache.rs`, `directory_cache.rs`, `database.rs` |

## Design decisions

These are proposals for the owner to accept or reject, not settled choices.

- **Backend as an enum, not `sqlx::Any`.** `DbPool { Sqlite(SqlitePool), Postgres(PgPool) }`
  keeps the types honest; `Any` loses type information. This extends `pr1`.
- **The provider seam follows Jellyfin's, without its DI machinery.** Upstream
  has `IJellyfinDatabaseProvider` with one implementation,
  `SqliteDatabaseProvider`, and keeps everything SQLite-specific inside the
  provider project (`PragmaConnectionInterceptor`, `Migrations`,
  `ValueConverters`, `DoNotUseReturningClauseConvention`); application code
  names `JellyfinDbContext`, never a provider type. Ferrofin keeps that split:
  `ferrofin-db` is the provider, `DatabaseBackend`/`DbDialect` is the seam, and
  application code will name a neutral `DbConnection`/`DbTransaction`, never
  `SqliteConnection`. An enum over two variants, not a trait hierarchy:
  Ferrofin prefers plain values and free functions, and the set is closed (no
  runtime plugin loading).
- **EF translates LINQ; Ferrofin translates SQL.** Because there is no ORM, the
  query translation EF did for free is explicit: one SQLite-spelled statement
  per site plus [`ferrofin_db::dialect`] fragments, with every ported site
  tested on both backends.
- **Entity hydration from a `DbRow` is the next enabler.** `latest_tv_show_items`
  ends in `select_item_rows`, which reads `BaseItemEntity` (74 columns) through
  `query_as`. A shared hydration (a `FromDbRow`-style helper, with the datetime
  text read by `datetime_from_db`) unlocks that and most remaining repositories;
  without it, each port would re-derive the same 74-column mapping.

- **`ferrofin_lower_invariant` needs a PostgreSQL definition.** SQLite
  registers it as a .NET-invariant case fold; PostgreSQL's `lower()` follows the
  database locale, so an exact port needs a mapping table or an owner-accepted
  divergence (the Turkish dotted I is the documented difference). Until then,
  `append_name_predicates` is converted at the text level and verified on
  SQLite only.

- **One query builder, two sinks.** `append_predicates` and the rest of
  `translate_query.rs` build through `QueryBuilder<Sqlite>` today. Rather than
  duplicating them in `Sql`, the next step is a small `QuerySink` trait
  (`push`, `push_bind`) implemented by both `QueryBuilder<Sqlite>` and `Sql`, so
  every existing caller is unchanged and the new neutral callers share the same
  predicate code. This is the central refactor the remaining `latest_tv` and
  repository ports depend on.

- **Typed binds.** A neutral bind of NULL must carry the target PostgreSQL
  type: PostgreSQL fixes a parameter's type at parse time, so `None::<i64>`
  bound to a text column is an error. The executor carries the type with the
  value (the copy tool already does this with `NULL::type`).
- **The PostgreSQL schema is derived, not hand-written.** A translator reads the
  final SQLite schema and emits PostgreSQL DDL; a golden test pins the output
  and the translator version. One source of truth, so a new Jellyfin migration
  cannot silently drift. SQLite stays pinned to Jellyfin; PostgreSQL is pinned
  to the translation.
- **Types: native where lossless, text where the bytes matter.** Integers,
  reals and booleans are native, but every `= 1`/`= 0` comparison is rewritten
  and tested (`PG-16`). GUIDs and datetimes stay `TEXT`, because Jellyfin's file
  stores uppercase hyphenated GUIDs and a fixed datetime text format, and the
  round trip must reproduce them exactly (`NULL` versus `''` included).
- **Collation.** `NOCASE` queries use one named ASCII-only expression, proven
  locale-independent (`PG-10`). `LIKE` and `ORDER BY` need their own rules
  (`PG-14`, `PG-15`).
- **Ordering and identity.** Where `rowid` is used as order or identity,
  PostgreSQL carries an explicit column, and the export inserts in that order,
  so SQLite rebuilds the same implicit rowids (`PG-09`).
- **Migrations.** The SQLite chain stays the source and PostgreSQL starts at
  the translated baseline (`PG-05`); future migrations get translated deltas
  and follow expand/contract for rolling updates.
- **Copy tool.** An offline `ferrofin-server db-migrate --from --to`, table by
  table, one transaction per table with a checkpoint and a success marker,
  values through the `store.rs` conversions, digests compared before success.
- **Storage.** The transcode cache is a `ReadWriteMany` PVC mounted at the same
  path on every replica, as requested. In HA mode `/data` is RWX too (config,
  metadata, cache); the database is an external PostgreSQL and never a file on
  that share. This is a measured trade-off: RWX is slower for small segment
  writes, hence `DT-14`.
- **Job ownership.** A lease row with a fencing token, heartbeats in the
  database, per-owner staging with atomic publication, and a rule that the
  owner is the only publisher for an output. No retry after a command started
  (a lesson from grpc-ffmpeg).
- **Direct RWX writes, no relay.** The owner writes segments where every pod
  reads them (a lesson from scaleplex). The relay sidecar exists there only
  because Plex calls back on loopback; Ferrofin's coordination is in the
  database.
- **Leader election.** PostgreSQL advisory locks (or a lease table) for
  scheduled tasks, scans and Live TV, rather than a separate orchestrator
  service.
- **Time.** Leases compare against the database clock, never the node clock,
  and tests inject the clock rather than sleep.

## Implementation order

Each phase ends with its requirements green.

### PR2, PostgreSQL parity and the round trip

1. Specification and owner agreement (this document and issue #1512).
2. `pr1`'s seam plus a PostgreSQL pool, configuration, the per-test database
   helper, the SQLite-only allowlist and the CI service container
   (`PG-01`, `PG-02`, `PG-11`).
3. Schema translation and the conformance pin (`PG-03`, `PG-05`).
4. SQL dialect inventory and ports, file by file, worst first
   (`PG-04`, `PG-08` to `PG-10`, `PG-14` to `PG-17`, `PG-19`).
5. Integrity checks, snapshots, backups and outage handling
   (`PG-06`, `PG-07`, `PG-18`).
6. The copy tool and its negative and crash tests (`RT-01` to `RT-03`,
   `RT-06` to `RT-11`).
7. The round trip through PostgreSQL, the adoption matrix and export from
   PostgreSQL (`RT-04`, `RT-05`, `RT-12`).
8. Documentation and the parity rows (`Q-07`).

### PR3, HA in the database

1. Cross-process locks and invalidation (`HA-08`, `HA-09`).
2. The bus design, sessions, SyncPlay and Quick Connect
   (`HA-02` to `HA-04`, `HA-18`).
3. Leader election and the claim queue (`HA-05` to `HA-07`).
4. Draining, readiness, rolling updates and database outages
   (`HA-01`, `HA-10`, `HA-11`, `HA-13` to `HA-15`, `HA-19`).
5. The chart: replicas, PDB, anti-affinity, RWX PVCs, the SQLite lock
   (`HA-16`, `HA-17`).

### PR4, distributed transcoding

1. Job, lease, fencing and hash-stability tables (`DT-01`, `DT-03`, `DT-15`).
2. Placement and capability (`DT-04`, `DT-10`).
3. Serving and atomic publication from the RWX share (`DT-02`, `DT-05`, `DT-09`).
4. Failover, cleanup and shutdown (`DT-06` to `DT-08`, `DT-13`).
5. Metrics, latency and the RWX performance gate (`DT-11`, `DT-12`, `DT-14`).

## Validation

Existing gates that must stay green: `fmt`, `clippy`, `nextest`, `deny`,
`machete`, `check-workspace-deps`, `vet`, per-crate coverage, `contract_superset`,
`schema_conformance`, `gates/adoption`, `gates/roundtrip` and, before a release,
`gates/bench`.

New gates (`to build` means it does not exist yet and is part of the work):

| Gate | What it proves | Where it runs |
|---|---|---|
| Backend matrix | the whole suite on SQLite and PostgreSQL | CI, PostgreSQL service |
| `pg_schema_conformance` | the PostgreSQL schema equals the pinned translation | CI |
| SQL dialect inventory | no unclassified SQLite-only construct | CI |
| Requirement traceability + discrimination | every id has a test, and the test is discriminating | CI |
| HA two-process suite | sessions, bus, groups, locks, leader election | CI, one PostgreSQL |
| Distributed transcode suite | fencing, placement, failover, cleanup | CI, three processes |
| Rolling update (to build) | playback survives a Deployment roll (`gates/k8s-rolling-update`) | CI or nightly, kind/k3d |
| Fault injection | crash, partition, clock skew, disk full | CI, bounded |
| Round trip through PostgreSQL (to build) | Jellyfin boots on the final export | nightly |
| Soak | no file, fd, segment or lease leak over hours | manual |
| RWX performance (to build) | segment throughput and seek latency | manual |
| Bench v3 in PostgreSQL mode (to build) | parity of latency | release only |

An exit criterion for each PR: all its requirement ids green, no regression in
the existing gates, and a validation record committed under
`docs/investigations/`.

## Risks and open questions

- **Owner acceptance.** This changes the deployment model the chart documents.
  The owner is away until 2026-12-11 and has not seen this.
- **Schema derivation.** Pinning PostgreSQL to a translation of the Jellyfin
  schema is a new idea here; the owner may prefer a hand-written PostgreSQL
  schema.
- **Scope of "1:1".** This spec reads it as behavioural parity plus a proven
  round trip, not a byte-identical PostgreSQL schema.
- **RWX performance.** Small HLS segment writes on NFS/CephFS can be slow. The
  gate decides, not an assumption.
- **`rowid`, `LIKE`, `ORDER BY` and collation** are the deepest semantic gaps and
  may force PostgreSQL-specific columns. One concrete case decides a
  migration: `sync_playlist_meta` reads `FerrofinPlaylistShares` with
  `ORDER BY rowid` and serialises that order into the playlist's `Data`
  (`Shares`). PostgreSQL has no rowid, so either `FerrofinPlaylistShares`
  gains an explicit order column (a Ferrofin-owned table, so a migration is
  allowed) or both backends order by a stable key such as `UserId`, which
  changes SQLite's current order. `ctid` is not an option (unstable after
  updates and vacuum).
- **Owner decisions needed**: the performance budget (`PG-13`), the PostgreSQL
  schema source (`PG-03`), the SQLite multi-pod policy (`HA-17`), and whether
  the HA and distributed work target 1.6.0 or the next line.
- **Effort.** This is a large, multi-PR effort; it is staged, not deferred, and
  nothing here is marked out of scope.
