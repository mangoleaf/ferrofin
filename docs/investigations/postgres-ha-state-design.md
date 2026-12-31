# HA state in the database: implementation design

**Status:** design only. No behaviour in this document exists yet, and no owner
decision in it is settled. It is the PR B (HA) design for
[`postgres-ha-distributed.md`](postgres-ha-distributed.md), PostgreSQL only, and it
covers the `HA-*` requirements at [postgres-ha-distributed.md:159-181](postgres-ha-distributed.md#L159).

Every claim about today's code cites `file:line`. Requirement ids are the ones the
traceability gate reads (`PG-…`-style tokens, matched to test names lowercased with
`_`: `HA-01` -> `ha_01`, see `scripts/check-requirements.sh:5-13`).

## 1. Starting point

### 1.1 The deployment today

The chart ships one replica, one data PVC, and says why in one line: "Ferrofin is
single-writer (SQLite); leave at 1" (`charts/ferrofin/values.yaml:11-12`). The
default update strategy is `RollingUpdate` with `maxSurge: 1` / `maxUnavailable: 0`
(`charts/ferrofin/values.yaml:33-37`), which deliberately overlaps two versions on
one database; the chart README documents the cost and the one-node rule for SQLite
(`charts/ferrofin/README.md:85-123`, `125-155`). There is one config PVC
(`charts/ferrofin/templates/pvc.yaml:1-18`) and one `ClusterIP` Service with no
session affinity (`charts/ferrofin/values.yaml:85-89`). Probes target
`/health/live` and `/health/ready` (`charts/ferrofin/values.yaml:185-213`).

### 1.2 The state that blocks a second replica

The specification's inventory is at
[postgres-ha-distributed.md:251-265](postgres-ha-distributed.md#L251). In the code:

| State | Today, in memory | Cite |
|---|---|---|
| Sessions | `sessions: Arc<Mutex<HashMap<String, SessionInfo>>>` | `crates/ferrofin-core/src/session_manager.rs:571` |
| Live-stream consumers | `active_live_stream_sessions` | `crates/ferrofin-core/src/session_manager.rs:596` |
| Session admission | `session_limit_gate: Arc<Mutex<()>>` | `crates/ferrofin-core/src/session_manager.rs:608` |
| User-activity throttle | `user_activity` | `crates/ferrofin-core/src/session_manager.rs:612` |
| WebSocket sinks | `sinks: Mutex<HashMap<String, Vec<(SinkToken, MessageSink)>>>` | `crates/ferrofin-core/src/session_bus.rs:30-34` |
| SyncPlay groups | `Registry { groups, session_to_group, active_users, sweeping }` | `crates/ferrofin-core/src/sync_play_manager.rs:1776-1791` |
| Scheduled-task registry | `tasks`, `busy_queue`, `stored_overrides`, `stored_results` | `crates/ferrofin-core/src/scheduled_tasks.rs:354-420` |
| Scan queue | `scan_queue: Arc<Mutex<ScanQueue>>`, `requested_scans` | `crates/ferrofin-core/src/library_manager.rs:107,118`; `ScanQueue` at `530` |
| Live TV active recordings, tuners, retries | `active_recordings`, `armed_timers`, `retry_counts`, `firing`, `open_lock` | `crates/ferrofin-livetv/src/manager.rs:473-492,531-536` |
| Quick Connect | `current_requests`, `authorized_secrets` | `crates/ferrofin-core/src/quick_connect_manager.rs:119-127` |
| Transcode jobs | `jobs: Arc<Mutex<Vec<RegisteredJob>>>` | `crates/ferrofin-mediaencoding/src/transcoding/manager.rs:845-848` |
| HLS per-playlist locks / restart breaker | `segment_locks`, `restart_failures` | `crates/ferrofin-hls/src/hls_stream_manager.rs:240-278` |
| Auth cache | `entries`, `non_device`, `user_dtos`, `generation` | `crates/ferrofin-core/src/auth_cache.rs:131-141` |
| Database row cache | `rows: Arc<crate::row_cache::RowCache>` | `crates/ferrofin-db/src/database.rs:128-131` |
| Directory cache | `state: Mutex<State>` with entry/metadata maps | `crates/ferrofin-core/src/directory_cache.rs:84-105` |
| Configuration | `configuration: Arc<RwLock<Arc<ServerConfiguration>>>`, `write_lock` | `crates/ferrofin-core/src/configuration_manager.rs:232-234` |

The API state carries the same objects as `Arc<dyn Trait>` fields
(`crates/ferrofin-api/src/state.rs:120,239-242,335`), wired in the composition
root (`apps/ferrofin-server/src/state.rs:2147,2895-2930,3278-3283,3477-3486`).

### 1.3 What this branch already has

PostgreSQL is no longer just a specification on this branch: `Database` has an
optional `postgres: Option<sqlx::PgPool>` (`crates/ferrofin-db/src/database.rs:119-122`),
the backend/dialect enum exists (`crates/ferrofin-db/src/backend.rs:58-110`), and
`can_connect` already selects `SELECT 1` on either pool
(`crates/ferrofin-db/src/database.rs:1303-1313`). The server still builds only a
`sqlite:` URL (`apps/ferrofin-server/src/config.rs:1782-1784`, used at
`apps/ferrofin-server/src/bootstrap.rs:552`); the PostgreSQL URL is accepted by
`Database::connect_postgres` (`crates/ferrofin-db/src/database.rs:341-384`) and by
the copy tool (`apps/ferrofin-server/src/db_migrate_cmd.rs:24-48`). The phases in
section 10 therefore assume the PR A server-wiring item: reading a
`postgres://`/`postgresql://` URL from configuration at boot.

## 2. Invariants

Every mechanism below follows these. They are what the requirements test.

- **I1 - The database is the only cross-pod truth (HA-18).** A process-local
  cache may answer a request only while its version is current. The bus is the
  only way a pod learns that another pod changed something; a TTL is a backstop,
  never the guarantee.
- **I2 - The database clock decides every deadline (HA-15).** Lease, heartbeat
  and expiry columns are compared with `ferrofin_db::dialect::now_ms()` (PostgreSQL
  `clock_timestamp()`, SQLite `julianday('now')`), never with `Utc::now()` or
  `Instant`. A process clock only decides *when to renew* (monotonic), never
  whether a lease is valid.
- **I3 - Ownership is a row with a fencing token.** Whoever owns work owns a row;
  the token only increases; every side effect that can outlive the lease is
  conditional on the token (`WHERE FencingToken = ?`). A zero-row update is a
  lost lease and the work is discarded.
- **I4 - At-least-once delivery, idempotent handlers.** The bus can deliver twice
  (reconnect, cursor replay) and the handlers must not care.
- **I5 - Nothing waits for a peer to exit.** A boot check never refuses a rollout
  (`CONTRIBUTING.md:221-223`); a rollback is a deploy of N-1, and migrations are
  additive.
- **I6 - Every migration is expand-only in this release.** No rename, drop,
  rebuild or backfill; contract happens a release later (section 5).
- **I7 - PostgreSQL activates the cluster layer; SQLite keeps today's
  single-process behaviour.** The tables exist on both (one migration chain),
  the runtime is gated on `DatabaseBackend::Postgres`.

## 3. The cross-pod bus (HA-02)

### 3.1 The options

**A. `LISTEN`/`NOTIFY` only.** Low latency, no table, no cleanup. But:

- a notification is delivered only to sessions listening **at commit time** and is
  gone otherwise - a pod that is restarting or briefly disconnected misses it;
- it does not survive a PostgreSQL restart, and there is no history to replay;
- the payload is limited to **8000 bytes** (`pg_notify` text), so a session push
  or a SyncPlay command with a large JSON body would be truncated or refused;
- identical `(channel, payload)` notifications in one transaction are collapsed.

For cache invalidation this is a correctness bug: a missed event leaves a stale
token or library list until the TTL, which is exactly what HA-08 and HA-18
forbid.

**B. An outbox table only.** Durable, ordered, replayable, no payload limit. But
consumers must poll, so invalidation latency is the poll interval and every pod
pays a query per interval.

**C. Outbox + `NOTIFY` as a wake-up (chosen).** The table is the source of
truth; a transaction inserts the row and calls
`pg_notify('ferrofin_bus', <id>)` in the same transaction (delivered on commit).
The notification is a hint carrying only a sequence number, so:

- **the 8000-byte limit never applies**: the notification is at most 20 bytes, the
  body lives in the table; a body over `bus_max_payload_bytes` (default 256 KiB) is
  refused with a typed error and the caller must publish a "changed" hint instead;
- **`NOTIFY` non-durability stops mattering**: a lost notification only means the
  next poll (default 5 s, 100 ms in tests) delivers the row; a pod that was down
  sets its cursor to the current maximum on boot (its caches are cold anyway);
- a pod whose cursor is older than the oldest retained row **flushes every cache**
  rather than silently missing events.

### 3.2 The envelope

`FerrofinBusMessages.Payload` is JSON:

```json
{"v":1,"kind":"invalidate","cache":"auth","key":"user:6f1c...","generation":42}
{"v":1,"kind":"session","session":"1f0c...","message":{"MessageType":"Playstate", "...": "..."}}
{"v":1,"kind":"syncplay","group":"d0f1...","command":"Pause"}
```

`Topic` is the routing key (`session`, `syncplay`, `cache`, `config`, `task`,
`transcode`, `livetv`), `Key` is the address (`session id`, `group id`, cache key).
Consumers filter by topic; a session message is delivered only by the pod whose
`FerrofinSessions.OwnerInstanceId` names it.

### 3.3 Consumer protocol

1. `LISTEN ferrofin_bus` on a dedicated connection that is never returned to the
   pool (closed on shutdown, as PG-11 requires: `pg_stat_activity` is empty
   afterwards).
2. Read `Id > cursor ORDER BY Id` for the subscribed topics.
3. Apply each row, advance the in-memory cursor; persist it to
   `FerrofinBusCursors` every few seconds.
4. On notification: read now. On poll tick: read now. On reconnect: read from the
   persisted cursor, or flush all caches if it is behind retention.
5. Retention: rows are deleted once `ExpiresAtMs < now_ms()` by every pod
   (idempotent), so a dead pod never blocks cleanup.

## 4. The tables

### 4.0 Conventions

- Names: `Ferrofin<Thing>` tables, `FerrofinIX_<Table>_<Columns>` indexes - the
  collision-proof namespace the repo already uses
  (`crates/ferrofin-db/migrations/0048_external_identities.sql:1-19`).
- **Time is `INTEGER` milliseconds since the Unix epoch**, always written from
  the database clock (I2). It is not the Jellyfin text datetime, because these are
  instants compared as numbers, not calendar values shown to a client. PostgreSQL
  translates SQLite `INTEGER` to `BIGINT` (`crates/ferrofin-db/src/pg_schema.rs:106-119`),
  so the millisecond columns are 64-bit there.
- Booleans are `INTEGER 0/1` like Jellyfin's SQLite columns (PG-16 handles the
  comparison rewrite).
- JSON is `TEXT` holding the exact DTO JSON.
- Identifiers that are GUIDs are `TEXT` in Jellyfin's stored (uppercase
  hyphenated) form; session ids stay the 32 lowercase hex characters the code
  derives today (`crates/ferrofin-core/src/session_manager.rs:974-978`).
- The DDL below is the **SQLite source form**: the chain stays the single source
  and PostgreSQL is its translation (`crates/ferrofin-db/src/pg_schema.rs:1-20`;
  design decision at `postgres-ha-distributed.md:312-317`).

### 4.1 `FerrofinInstances` - who is in the cluster

```sql
CREATE TABLE "FerrofinInstances" (
    "Id" TEXT NOT NULL PRIMARY KEY,      -- random UUID minted per process
    "PodName" TEXT NULL,                -- HOSTNAME, when set
    "Version" TEXT NOT NULL,             -- service version
    "Role" TEXT NOT NULL,                -- starting | serving | draining
    "StartedAtMs" INTEGER NOT NULL,
    "HeartbeatAtMs" INTEGER NOT NULL,
    "ExpiresAtMs" INTEGER NOT NULL
);
CREATE INDEX "FerrofinIX_Instances_ExpiresAt" ON "FerrofinInstances" ("ExpiresAtMs");
```

Heartbeat every 10 s, TTL 30 s. A row is presence, not ownership: leases decide
ownership. It lets `/Sessions` and the drain code distinguish "pod gone" from
"pod paused", and it is what the rolling-update gate observes.

### 4.2 `FerrofinSessions` - live sessions (HA-01)

```sql
CREATE TABLE "FerrofinSessions" (
    "Id" TEXT NOT NULL PRIMARY KEY,      -- md5(SessionKey), as today
    "SessionKey" TEXT NOT NULL,          -- ordinal-ignore-case key, stored in one case
    "UserId" TEXT NULL,                 -- NULL = no signed-in user (upstream Guid.Empty)
    "UserName" TEXT NULL,
    "Client" TEXT NULL,
    "DeviceId" TEXT NOT NULL,
    "DeviceName" TEXT NULL,
    "ApplicationVersion" TEXT NULL,
    "RemoteEndPoint" TEXT NULL,
    "ServerId" TEXT NULL,
    "OwnerInstanceId" TEXT NULL,         -- pod holding the live socket(s)
    "OwnerExpiresAtMs" INTEGER NOT NULL DEFAULT 0,
    "SocketCount" INTEGER NOT NULL DEFAULT 0,
    "Capabilities" TEXT NOT NULL DEFAULT '{}',
    "PlayState" TEXT NOT NULL DEFAULT '{}',
    "NowPlayingItemId" TEXT NULL,
    "NowPlayingItem" TEXT NULL,
    "NowViewingItem" TEXT NULL,
    "PlaylistItemId" TEXT NULL,
    "NowPlayingQueue" TEXT NOT NULL DEFAULT '[]',
    "TranscodingInfo" TEXT NULL,
    "AdditionalUsers" TEXT NOT NULL DEFAULT '[]',
    "UserPrimaryImageTag" TEXT NULL,
    "HasCustomDeviceName" INTEGER NOT NULL DEFAULT 0,
    "IsPlaying" INTEGER NOT NULL DEFAULT 0,
    "LastActivityAtMs" INTEGER NOT NULL,
    "LastPlaybackCheckInAtMs" INTEGER NOT NULL,
    "LastPausedAtMs" INTEGER NULL,
    "HeartbeatAtMs" INTEGER NOT NULL,
    "ExpiresAtMs" INTEGER NOT NULL,      -- activity/idle window
    "RowVersion" INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX "FerrofinIX_Sessions_SessionKey" ON "FerrofinSessions" ("SessionKey");
CREATE INDEX "FerrofinIX_Sessions_ExpiresAt" ON "FerrofinSessions" ("ExpiresAtMs");
CREATE INDEX "FerrofinIX_Sessions_OwnerExpiresAt" ON "FerrofinSessions" ("OwnerExpiresAtMs");
CREATE INDEX "FerrofinIX_Sessions_UserId" ON "FerrofinSessions" ("UserId");
CREATE INDEX "FerrofinIX_Sessions_DeviceId" ON "FerrofinSessions" ("DeviceId");
```

- The unique `SessionKey` enforces one row per `app + deviceId + userId`
  ignoring case, which is the C# dictionary's keying
  (`crates/ferrofin-core/src/session_manager.rs:568-571,966-968,1012-1015`).
- `ExpiresAtMs` is the existing idle window: any authenticated request refreshes
  it, exactly as `last_activity_date` is refreshed today
  (`crates/ferrofin-core/src/session_manager.rs:1026-1040`), with the window the
  playback loop already gets (`crates/ferrofin-core/src/session_manager.rs:864-899,910-955`;
  wired at `apps/ferrofin-server/src/state.rs:2918-2931`).
- `OwnerExpiresAtMs` is the short socket heartbeat (60 s). The owner refreshes it
  while it holds a sink (`crates/ferrofin-core/src/session_bus.rs:55-99`). When it
  passes, any pod clears the owner and the socket count; the row itself lives until
  its idle window, so a restarting client reconnects to the same session id.
- Reads filter on `ExpiresAtMs > now_ms()`, so an expired session is invisible
  immediately; a background claim deletes it and runs the same end-of-session
  cleanup `close_if_needed` runs today
  (`crates/ferrofin-core/src/session_manager.rs:864-899`).
- `MaxActiveSessions` admission uses `pg_advisory_xact_lock` per user around
  `COUNT(*)` + insert, replacing the in-process `session_limit_gate`
  (`crates/ferrofin-core/src/session_manager.rs:597-608`): the same guarantee, now
  across pods, and still no lock for unlimited users.
- Concurrent field updates (two pods touching one session) are optimistic:
  `UPDATE … SET …, RowVersion = RowVersion + 1 WHERE Id = ? AND RowVersion = ?`, retry
  on zero rows.
- `user_activity` (`crates/ferrofin-core/src/session_manager.rs:612`) stays
  process-local: it is a write throttle, not truth.

### 4.3 `FerrofinLiveStreamSessions` - who consumes a live stream

```sql
CREATE TABLE "FerrofinLiveStreamSessions" (
    "LiveStreamId" TEXT NOT NULL,
    "SessionId" TEXT NOT NULL,
    "PlaySessionId" TEXT NOT NULL,
    PRIMARY KEY ("LiveStreamId", "SessionId")
);
CREATE INDEX "FerrofinIX_LiveStreamSessions_SessionId"
    ON "FerrofinLiveStreamSessions" ("SessionId");
```

The pairing is load-bearing: a viewer is known by both ids, and a release under
either drops both, so a duplicate `PlaybackStopped` cannot tear down a tuner another
viewer still holds (`crates/ferrofin-core/src/session_manager.rs:572-596`). It moves
to rows with the same semantics: `DELETE WHERE LiveStreamId = ? AND (SessionId = ? OR
PlaySessionId = ?) RETURNING …`, and the last row closes the stream.

### 4.4 `FerrofinBusMessages` and `FerrofinBusCursors`

```sql
CREATE TABLE "FerrofinBusMessages" (
    "Id" INTEGER PRIMARY KEY AUTOINCREMENT,  -- monotonic; identity on PostgreSQL
    "Topic" TEXT NOT NULL,
    "Key" TEXT NULL,
    "Payload" TEXT NOT NULL,
    "CreatedAtMs" INTEGER NOT NULL,
    "ExpiresAtMs" INTEGER NOT NULL
);
CREATE INDEX "FerrofinIX_BusMessages_Topic_Id" ON "FerrofinBusMessages" ("Topic", "Id");
CREATE INDEX "FerrofinIX_BusMessages_ExpiresAt" ON "FerrofinBusMessages" ("ExpiresAtMs");

CREATE TABLE "FerrofinBusCursors" (
    "InstanceId" TEXT NOT NULL,
    "Topic" TEXT NOT NULL,
    "LastSeenId" INTEGER NOT NULL,
    "UpdatedAtMs" INTEGER NOT NULL,
    PRIMARY KEY ("InstanceId", "Topic")
);
```

`AUTOINCREMENT` has precedent in a Ferrofin table
(`crates/ferrofin-db/migrations/0035_user_data_retention_snapshots.sql:5`) and
translates to an identity column (`crates/ferrofin-db/src/pg_schema.rs:16,339-352`).
The cursor is advisory (a restart can start at `max(Id)`); it exists so a pod that
only lost its `LISTEN` connection resumes where it was.

### 4.5 SyncPlay (HA-03)

```sql
CREATE TABLE "FerrofinSyncPlayGroups" (
    "Id" TEXT NOT NULL PRIMARY KEY,
    "Name" TEXT NULL,
    "State" TEXT NOT NULL,              -- JSON: playing state, position ticks, queue index
    "PlayQueue" TEXT NOT NULL,          -- JSON
    "CreatedAtMs" INTEGER NOT NULL,
    "UpdatedAtMs" INTEGER NOT NULL,
    "RowVersion" INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE "FerrofinSyncPlayMembers" (
    "GroupId" TEXT NOT NULL REFERENCES "FerrofinSyncPlayGroups" ("Id") ON DELETE CASCADE,
    "SessionId" TEXT NOT NULL,
    "UserId" TEXT NULL,
    "UserName" TEXT NULL,
    "JoinedAtMs" INTEGER NOT NULL,
    PRIMARY KEY ("GroupId", "SessionId")
);
CREATE UNIQUE INDEX "FerrofinIX_SyncPlayMembers_SessionId"
    ON "FerrofinSyncPlayMembers" ("SessionId");
```

The `Registry` (`crates/ferrofin-core/src/sync_play_manager.rs:1776-1791`) stops
holding group truth: the groups and members are rows, the unique `SessionId`
index is "one session, one group", and each pod keeps only its local sockets and
waiters. Every mutation is one transaction - update the group with `RowVersion`,
then insert a `syncplay` bus message - so another pod reads the new state and
delivers the command to its members. A pod death leaves members whose session
owner expires (section 4.2); the group-wait sweep runs under the
`sweep:syncplay` lease (section 4.7) so one pod times the group out.

### 4.6 Quick Connect (HA-04)

```sql
CREATE TABLE "FerrofinQuickConnectRequests" (
    "Code" TEXT NOT NULL PRIMARY KEY,    -- the 6-digit code shown to the user
    "Secret" TEXT NOT NULL,              -- given to the client
    "UserId" TEXT NULL,                 -- set on authorize
    "DeviceId" TEXT NULL,
    "DeviceName" TEXT NULL,
    "Client" TEXT NULL,
    "ApplicationVersion" TEXT NULL,
    "RemoteIp" TEXT NULL,
    "Authenticated" INTEGER NOT NULL DEFAULT 0,
    "ClaimedAtMs" INTEGER NULL,         -- one-time use
    "CreatedAtMs" INTEGER NOT NULL,
    "ExpiresAtMs" INTEGER NOT NULL
);
CREATE UNIQUE INDEX "FerrofinIX_QuickConnect_Secret" ON "FerrofinQuickConnectRequests" ("Secret");
CREATE INDEX "FerrofinIX_QuickConnect_ExpiresAt" ON "FerrofinQuickConnectRequests" ("ExpiresAtMs");
CREATE INDEX "FerrofinIX_QuickConnect_RemoteIp" ON "FerrofinQuickConnectRequests" ("RemoteIp", "CreatedAtMs");
```

Ports the two dictionaries at
`crates/ferrofin-core/src/quick_connect_manager.rs:119-127`. Pending requests
expire after 10 minutes and an authorized one after 1 minute
(`crates/ferrofin-core/src/quick_connect_manager.rs:48-49,374-381`), all against
the database clock. One-time use is a claim:

```sql
UPDATE "FerrofinQuickConnectRequests"
   SET "ClaimedAtMs" = <now_ms>
 WHERE "Secret" = ? AND "Authenticated" = 1 AND "ClaimedAtMs" IS NULL
   AND "ExpiresAtMs" > <now_ms>
RETURNING "UserId", "DeviceId", "Client", "ApplicationVersion";
```

The second caller gets no row. `UserId` is what scopes the minted token to the
user who authorized it. Expired rows are deleted on every initiate/check, as
`expire_stale` does today (`crates/ferrofin-core/src/quick_connect_manager.rs:212-216`),
and the per-IP cap counts by `RemoteIp` (`FERROFIN_QUICK_CONNECT_PENDING_PER_IP`,
`docs/CONFIG.md:248`).

### 4.7 `FerrofinLeases` - leader election and run exclusivity (HA-05)

```sql
CREATE TABLE "FerrofinLeases" (
    "Name" TEXT NOT NULL PRIMARY KEY,    -- task:<key>, sweep:sessions, sweep:syncplay, ...
    "OwnerInstanceId" TEXT NULL,
    "FencingToken" INTEGER NOT NULL DEFAULT 0,
    "AcquiredAtMs" INTEGER NULL,
    "RenewedAtMs" INTEGER NULL,
    "ExpiresAtMs" INTEGER NOT NULL DEFAULT 0,
    "Metadata" TEXT NULL
);
CREATE INDEX "FerrofinIX_Leases_ExpiresAt" ON "FerrofinLeases" ("ExpiresAtMs");
```

Acquire is one atomic statement on both backends:

```sql
INSERT INTO "FerrofinLeases"
       ("Name", "OwnerInstanceId", "FencingToken", "AcquiredAtMs", "RenewedAtMs", "ExpiresAtMs")
VALUES (?1, ?2, 1, <now>, <now>, <now> + ?3)
ON CONFLICT ("Name") DO UPDATE SET
       "OwnerInstanceId" = excluded."OwnerInstanceId",
       "FencingToken"   = "FerrofinLeases"."FencingToken" + 1,
       "AcquiredAtMs"   = excluded."AcquiredAtMs",
       "RenewedAtMs"    = excluded."RenewedAtMs",
       "ExpiresAtMs"    = excluded."ExpiresAtMs"
 WHERE "FerrofinLeases"."OwnerInstanceId" IS NULL
    OR "FerrofinLeases"."ExpiresAtMs" < excluded."RenewedAtMs"
RETURNING "FencingToken";
```

No row returned means not acquired. Renew and release are conditional on
`(OwnerInstanceId, FencingToken)`; a zero-row renew means the lease was lost and the
work must stop at the next fence check (I3). TTL is per lease (default 60 s,
renewed every 20 s).

Lease names used by this design: `task:<task key>` for scheduled tasks, `scan:worker`
if the claim queue ever needs a single worker beyond its own claim rule,
`sweep:sessions`, `sweep:syncplay`, `sweep:scans`, `sweep:transcodes`,
`sweep:instances`, `sweep:livetv`.

Today the task scheduler arms every trigger in-process and runs the task whenever
one fires (`crates/ferrofin-core/src/scheduled_tasks.rs:354-420`); in HA each pod
still arms its triggers, but a firing trigger must win `task:<key>` before the run
starts, and a trigger that loses is a no-op. On owner death the lease expires and
the next trigger on any pod runs the task; a task whose effects are not idempotent
must checkpoint (a library scan is idempotent by construction). Last-run results
stay in the shared result store under the RWX data dir
(`crates/ferrofin-core/src/scheduled_tasks.rs:370-383`), written only under the
lease.

### 4.8 `FerrofinScanRequests` - the scan queue (HA-06)

```sql
CREATE TABLE "FerrofinScanRequests" (
    "Id" INTEGER PRIMARY KEY AUTOINCREMENT,
    "RequestKey" TEXT NOT NULL,          -- coalescing key: target kind + id
    "TargetKind" TEXT NOT NULL,          -- all | library | paths | changed | items | artist
    "TargetId" TEXT NULL,
    "Priority" INTEGER NOT NULL,         -- 0 = priority lane, 1 = pending
    "Status" TEXT NOT NULL,              -- pending | running | completed | failed | cancelled
    "RequestedBy" TEXT NULL,
    "RequestedAtMs" INTEGER NOT NULL,
    "ClaimedBy" TEXT NULL,
    "ClaimedAtMs" INTEGER NULL,
    "FencingToken" INTEGER NOT NULL DEFAULT 0,
    "Attempt" INTEGER NOT NULL DEFAULT 0,
    "HeartbeatAtMs" INTEGER NULL,
    "ExpiresAtMs" INTEGER NULL,
    "FinishedAtMs" INTEGER NULL,
    "Result" TEXT NULL
);
CREATE UNIQUE INDEX "FerrofinIX_ScanRequests_Active"
    ON "FerrofinScanRequests" ("RequestKey") WHERE "Status" IN ('pending', 'running');
CREATE INDEX "FerrofinIX_ScanRequests_Queue"
    ON "FerrofinScanRequests" ("Status", "Priority", "Id");
```

This is the queue at `crates/ferrofin-core/src/library_manager.rs:107-118,530` in
rows. Coalescing is the partial unique index (both backends support partial
indexes; the golden pins the predicate, PG-03). A PostgreSQL worker claims:

```sql
UPDATE "FerrofinScanRequests"
   SET "Status" = 'running', "ClaimedBy" = ?1, "ClaimedAtMs" = <now>,
       "FencingToken" = "FencingToken" + 1, "Attempt" = "Attempt" + 1,
       "HeartbeatAtMs" = <now>, "ExpiresAtMs" = <now> + ?2
 WHERE "Id" = (SELECT "Id" FROM "FerrofinScanRequests"
                WHERE "Status" = 'pending'
                ORDER BY "Priority", "Id" LIMIT 1
                FOR UPDATE SKIP LOCKED)
RETURNING *;
```

`FOR UPDATE SKIP LOCKED` is PostgreSQL-only and lives only in the gated path
(SQLite keeps the in-process queue). A running row whose `ExpiresAtMs` passed is
reset to `pending` by a sweep (attempt and fence preserved), so a crash mid-scan
is re-claimed; the scan itself is idempotent.

### 4.9 Live TV recording and tuner ownership (HA-07)

```sql
CREATE TABLE "FerrofinRecordingOwners" (
    "RecordingId" TEXT NOT NULL PRIMARY KEY,
    "OwnerInstanceId" TEXT NOT NULL,
    "FencingToken" INTEGER NOT NULL DEFAULT 0,
    "ChannelId" TEXT NULL,
    "State" TEXT NOT NULL,              -- starting | recording | stopping
    "StartedAtMs" INTEGER NOT NULL,
    "HeartbeatAtMs" INTEGER NOT NULL,
    "ExpiresAtMs" INTEGER NOT NULL
);
CREATE INDEX "FerrofinIX_RecordingOwners_ExpiresAt" ON "FerrofinRecordingOwners" ("ExpiresAtMs");

CREATE TABLE "FerrofinTunerLeases" (
    "TunerKey" TEXT NOT NULL PRIMARY KEY,  -- tuner host id + channel/lineup key
    "RecordingId" TEXT NOT NULL,
    "OwnerInstanceId" TEXT NOT NULL,
    "FencingToken" INTEGER NOT NULL DEFAULT 0,
    "ExpiresAtMs" INTEGER NOT NULL
);
CREATE UNIQUE INDEX "FerrofinIX_TunerLeases_Recording" ON "FerrofinTunerLeases" ("RecordingId");
CREATE INDEX "FerrofinIX_TunerLeases_ExpiresAt" ON "FerrofinTunerLeases" ("ExpiresAtMs");
```

Replaces `active_recordings`, `armed_timers` and the tuner bookkeeping at
`crates/ferrofin-livetv/src/manager.rs:473-492,531-536`. Two pods' timers both
fire; the primary keys are the race: one insert wins per recording and per tuner.
The loser re-reads and either attaches to the running recording or queues. Owner
death (expiry) lets another pod take over with `FencingToken + 1` and append to
the recording file from the current position. DVR timers and recordings are
already database-backed (`postgres-ha-distributed.md:262`); these tables only add
ownership.

### 4.10 `FerrofinTranscodeJobs` - owner, lease, fence, heartbeat (HA-11, DT-01)

```sql
CREATE TABLE "FerrofinTranscodeJobs" (
    "OutputId" TEXT NOT NULL PRIMARY KEY,   -- deterministic planner output id
    "PlaySessionId" TEXT NULL,
    "DeviceId" TEXT NULL,
    "UserId" TEXT NULL,
    "OwnerInstanceId" TEXT NULL,
    "FencingToken" INTEGER NOT NULL DEFAULT 0,
    "State" TEXT NOT NULL,                 -- starting | running | handoff | finished | failed
    "LeaseExpiresAtMs" INTEGER NOT NULL,
    "HeartbeatAtMs" INTEGER NOT NULL,
    "StartedAtMs" INTEGER NOT NULL,
    "LastSegmentAtMs" INTEGER NULL,
    "CompletedSegment" INTEGER NOT NULL DEFAULT -1,
    "StagingDir" TEXT NOT NULL,
    "PlaylistPath" TEXT NOT NULL,
    "ArgsHash" TEXT NULL,
    "SupersededBy" TEXT NULL,
    "Error" TEXT NULL
);
CREATE INDEX "FerrofinIX_TranscodeJobs_PlaySession" ON "FerrofinTranscodeJobs" ("PlaySessionId");
CREATE INDEX "FerrofinIX_TranscodeJobs_LeaseExpiresAt" ON "FerrofinTranscodeJobs" ("LeaseExpiresAtMs");
CREATE INDEX "FerrofinIX_TranscodeJobs_Owner" ON "FerrofinTranscodeJobs" ("OwnerInstanceId");
```

The registry at `crates/ferrofin-mediaencoding/src/transcoding/manager.rs:705-731,845-848`
and the per-playlist lock at `crates/ferrofin-hls/src/hls_stream_manager.rs:240-278,459`
keep their local role (serialising requests inside one pod) and gain a database layer:

- Job identity is `OutputId`, the deterministic planner hash
  (`postgres-ha-distributed.md:79-83`); a second identical request attaches to the
  existing row.
- Acquire/renew/release use the same atomic statements as leases (section 4.7),
  keyed by `OutputId`.
- Every publish (playlist update, completed-segment marker) is fenced:
  `UPDATE … SET "CompletedSegment" = ? WHERE "OutputId" = ? AND "FencingToken" = ?`
  - zero rows means a stale owner, and its staged segment is discarded.
- Segments go to a per-owner `StagingDir` and are published atomically; only the
  fence holder publishes (DT-02/DT-03, `postgres-ha-distributed.md:339-342,187-189`).
- Cross-pod "find/evict/start" serialisation is `pg_advisory_xact_lock` on the
  output id (the in-process `segment_locks` cannot see another pod).
- The idle reaper (`ping_timeout_ms`, `RegisteredJob.last_activity`,
  `crates/ferrofin-mediaencoding/src/transcoding/manager.rs:705-731`) moves to
  lease expiry: no heartbeat, no job.
- On drain, the owner stops at a segment boundary, writes the completion marker,
  sets `State = 'handoff'`, records `CompletedSegment`, and only then releases the
  lease. A new owner resumes at `CompletedSegment + 1` (DT-06).

The rest of distributed transcoding - placement, capability detection, failover
policy, cleanup - is PR C; this table and its invariants are the part HA needs for
HA-11.

### 4.11 `FerrofinConfigVersions` - per-key write serialisation (HA-09)

```sql
CREATE TABLE "FerrofinConfigVersions" (
    "Key" TEXT NOT NULL PRIMARY KEY,
    "Version" INTEGER NOT NULL DEFAULT 0,
    "UpdatedAtMs" INTEGER NOT NULL,
    "UpdatedBy" TEXT NULL
);
```

A configuration write is:

1. `INSERT … ON CONFLICT ("Key") DO NOTHING`, then
   `SELECT "Version" FROM "FerrofinConfigVersions" WHERE "Key" = ? FOR UPDATE` - this
   row lock is the cross-pod critical section, released at transaction end, and
   different keys are different rows, so they never block each other;
2. validate and write the document (the existing atomic write,
   `apps/ferrofin-server/src/state.rs:2147`,
   `crates/ferrofin-api/src/handlers/config.rs:466-500`);
3. `UPDATE … SET "Version" = "Version" + 1, "UpdatedAtMs" = <now>, "UpdatedBy" = ?`;
4. insert the `config` bus message in the same transaction.

A `pg_advisory_xact_lock` keyed by the config key is the equivalent alternative
(crash-safe by connection loss); the row lock is chosen because it also carries the
version every pod reads. On SQLite the existing process-wide
`configuration_write_lock` (`crates/ferrofin-api/src/state.rs:120`) is unchanged.

### 4.12 Summary

| Table | Purpose | Requirement | Rows written by | Cleanup |
|---|---|---|---|---|
| `FerrofinInstances` | pod presence | HA-10, HA-12 | each pod, heartbeat | sweep after expiry |
| `FerrofinSessions` | live sessions | HA-01 | any request, owner heartbeat | idle sweep |
| `FerrofinLiveStreamSessions` | live-stream consumers | HA-01 | playback reports | last release deletes |
| `FerrofinBusMessages`/`Cursors` | cross-pod bus | HA-02, HA-08 | publishers | expiry sweep |
| `FerrofinSyncPlayGroups`/`Members` | groups | HA-03 | group operations | group timeout |
| `FerrofinQuickConnectRequests` | Quick Connect | HA-04 | initiate/authorize | expiry on use |
| `FerrofinLeases` | leader/run leases | HA-05, HA-14, HA-15 | lease holder | reused after expiry |
| `FerrofinScanRequests` | scan queue | HA-06 | scan callers/worker | 24 h retention |
| `FerrofinRecordingOwners`/`TunerLeases` | Live TV ownership | HA-07 | recording worker | released on stop |
| `FerrofinTranscodeJobs` | transcode ownership | HA-11, DT-01 | transcode owner | terminal rows expire |
| `FerrofinConfigVersions` | config serialisation | HA-09 | config writers | none (one row per key) |

### 4.13 Lease heartbeats survive the database-wide writer lock

`BEGIN_WRITE` takes the database-wide advisory lock `7378429400337246574` for
the whole transaction, and the writer pool has one connection. A long writer
transaction (a scan batch, an admin write, a migration that holds its own lock)
must therefore never be on the path of a lease or transcode-ownership deadline:
a 10 s transcode TTL renewed every 3 s would otherwise expire after one long
scan and every owner would self-fence.

The HA coordination hot paths run in `READ COMMITTED` row-locked transactions
on a dedicated PostgreSQL coordination pool (`PostgresPools::coord`, the writer
pool unchanged on SQLite), entered through
`Database::begin_coordination_write()`:

- lease acquire, renew, release and the `still_owned` fence checks on
  coordination transactions (`ha_leases`, `cluster_leases`, `ha_transcodes`,
  `ha_drain`). SyncPlay and Quick Connect still run `still_owned` inside their
  writer-pool row-locked `begin_row_write()` transactions; those take the lease
  row lock and wait on a renewal only at that row, not on the database-wide
  writer lock;
- scan/recording/tuner claims and heartbeats (`ha_claims`,
  `cluster_scan_requests`, `cluster_livetv`);
- transcode acquire/heartbeat/fenced segment publish/assignment
  renew/adoption/finish/release (`ownership.rs`, `cluster_transcodes`);
- drain handoff: each owned row is locked with `SELECT ... FOR UPDATE`
  (`by_id_for_update`) and the per-output advisory lock, the handoff cursor is
  read under that lock, then `handoff` and `release` commit together in one
  short transaction (`ha_drain`);
- fenced sweep claim/rename/restore/prune transactions (`ha_transcodes`);
- pod presence and bus cursor/prune sweeps (`ferrofin-cluster`).

Concurrency control is the row lock, the per-output/admission advisory lock and
the monotonic fence predicates (`OwnerInstanceId`, `FencingToken`, unexpired
`LeaseExpiresAtMs`), never the global writer lock. On PostgreSQL a conflicting
heartbeat or takeover waits on the row and re-evaluates its `WHERE` at
`READ COMMITTED`; a stale owner matches zero rows and self-fences. All deadlines
still compare against the database clock (`now_ms`), so pod clock skew does not
change expiry.

**Long scans and migrations.**

- A scan pass does not wrap the walk in one write transaction: scanned items
  are persisted one bounded statement per item (`save_scanned_items` /
  `upsert_item`), with a short transaction only for a playlist row's metadata,
  and boot repair/partition passes commit fixed `REPAIR_PARTITION` (10,000
  row) slices. The writer lock is held for short statements, not the scan.
  Even when a batch or admin operation does hold it, lease/ownership heartbeats
  are on the coordination pool and keep renewing.
- This coordination-pool change adds no migration and no schema. PostgreSQL
  migrations run on their own connection under sqlx's migrator lock, each in
  its own short transaction with a 3 s `lock_timeout` and a bounded
  retry/pause loop. Existing expand migrations in this branch are additive:
  `0073`/`0075`/`0077` add columns to `FerrofinTranscodeJobs` and `0074` adds
  columns to `FerrofinInstances`; `FerrofinLeases` is not altered. `ADD COLUMN`
  with defaults is metadata-only on PostgreSQL 17, but each statement takes a
  brief `ACCESS EXCLUSIVE` lock on its table. A pending `ALTER` on
  `FerrofinTranscodeJobs` can therefore briefly queue that table's heartbeats
  behind the lock attempt (bounded by the 3 s lock timeout and retry loop), but
  migrations do not rewrite or backfill lease/transcode rows, do not hold a
  long transaction, and are not on the database-wide writer lock path. The
  previous version remains compatible (schema compatibility level unchanged,
  section 5.3).
- If the database is truly unreachable or a row lock is held past the TTL, the
  existing fail-closed deadline applies: the renewal task marks the lease lost
  and the work stops (`ha_leases::HeartbeatDeadline`, `OwnedTranscode` lost-fence
  handling). A heartbeat is never allowed to extend a lease it can no longer
  prove it holds.

The PostgreSQL regression test
`ha_leases::tests::postgres::postgres_heartbeats_survive_the_database_wide_writer_lock_past_ttl`
holds the global writer advisory lock on one connection past a short TTL, shows
the old `writer().begin_write()` path blocks past that TTL and later renews too
late (fence lost), and proves the lease renewal and transcode fenced publish
keep owning their rows through the coordination pool. The shared-volume
startup behaviour is documented in `postgres-transcode-design.md` section 8.7.

## 5. Migrations and expand/contract (HA-13)

### 5.1 The rule today

`CONTRIBUTING.md:200-229` is the rule: during the chart's default rolling update
the previous version still writes the same database while the new one migrates
it, so a migration must be additive, the new code must read the old shape, and a
boot check may never wedge a rollout by waiting for the old pod. The SQLite chain
is the single source (`crates/ferrofin-db/migrations/0001_initial.sql` through
`0055_pending_child_metadata.sql` in this worktree).

### 5.2 How the HA migrations are shaped

All HA migrations are **expand**:

- pure `CREATE TABLE` / `CREATE INDEX` (plus one idempotent seed of a
  `FerrofinMeta` key, section 5.3);
- no backfill: the rows start empty and are populated by the new version at
  runtime;
- the previous version never reads or writes them; the `Ferrofin*` namespace is
  already invisible to Jellyfin (the export drops `Ferrofin*` objects,
  `crates/ferrofin-db/src/export/drop_objects.rs:37`);
- no compatibility-level bump;
- rollback is "deploy N-1": it ignores the tables. No down migration is written
  (the chain has none).

There is deliberately no contract in this release. A later release may drop a
column or table only after two releases without a reader.

The tables go into the **shared** chain rather than a PostgreSQL-only track, so
the chain stays the one schema source
(`postgres-ha-distributed.md:312-317`), the PostgreSQL schema stays a translation
of it, and the `sqlite -> postgres -> sqlite` copy stays total (RT-01/RT-02 copy
`Ferrofin*` tables). On SQLite the tables exist and stay empty: the cluster layer
is gated on the backend (I7). The alternative - PostgreSQL-only migrations - was
rejected because it splits the schema source and forces the copy tool to special
case a table set that only one backend has.

### 5.3 The schema compatibility level

Readiness must know that this binary can serve the schema, not that the schema is
up to date (HA-10's wording). An "all embedded migrations applied" check is
wrong: an expand migration is safe for N-1 by definition, but would flip N-1
unready during every rolling update, which is the opposite of expand/contract.

The mechanism: `FerrofinMeta` (`crates/ferrofin-db/migrations/0009_hermit_additive_objects.sql:189`,
renamed at `crates/ferrofin-db/migrations/0014_ferrofin_rename.sql:33`, a key/value table)
holds `SchemaCompatLevel`, an integer. Each binary compiles
`MIN_SCHEMA_COMPAT` and `MAX_SCHEMA_COMPAT`. Expand migrations do not touch the
level; a contract migration sets it to the next level in the same file. Readiness
requires `MIN <= level <= MAX` (missing reads as 0). So N's expand migrations
leave N-1 ready; N+1's contract makes N unready, which is allowed because N+1 is
then the only rollout target. The migration that seeds it is idempotent:

```sql
INSERT INTO "FerrofinMeta" ("Key", "Value") VALUES ('SchemaCompatLevel', '1')
ON CONFLICT ("Key") DO NOTHING;
```

### 5.4 The lint

A nextest test (`ha_13_migrations_are_expand_contract`) walks
`crates/ferrofin-db/migrations/*.sql` and fails on:

1. a file without a `-- expand:` or `-- contract:` header line;
2. `DROP TABLE`, `DROP COLUMN`, `RENAME`, a table rebuild (`CREATE new; copy;
   drop; rename`), `ALTER COLUMN … TYPE` that is not a widening, `SET NOT NULL`
   without a default on an existing table, `ADD COLUMN … NOT NULL` without a
   default, `VACUUM`, or `ATTACH` in an expand migration;
3. `CREATE INDEX` without `CONCURRENTLY` on a table that already has rows (an
   allowlist names the small Jellyfin tables), and `CONCURRENTLY` outside a
   `-- no-transaction` file with a reason;
4. `ADD CONSTRAINT … FOREIGN KEY` without `NOT VALID` (and a later `VALIDATE`);
5. a `-- contract:` file that does not set `SchemaCompatLevel` to a higher value
   and add an upgrade note.

The lint is a static check of the SQL text, so it runs on both backends and needs
no database.

### 5.5 The two-version test

`gates/two-version/run.sh` (to build) runs the pinned N-1 release image and the N
binary against one disposable PostgreSQL database, with the N-1 image first:

1. N-1 boots, serves a session and a library read;
2. N boots, applies its expand migrations;
3. N-1's `/health/ready` stays 200 (the compatibility check must not flip it);
4. both serve reads and writes; N's HA tables are written only by N;
5. N-1 is stopped; N stays ready;
6. N is restarted onto the same database: no repair, ready.

It needs the N-1 image, so it is a pre-release/nightly gate, not a per-PR one
(Q-10). The nextest lint (5.4) is the per-PR proof of HA-13.

### 5.6 Per-migration shape

Numbers are the next free ones at implementation time (the chain ends at
`0055` in this worktree); names are stable.

| Migration | Contents | Class | Old version sees | Compat bump |
|---|---|---|---|---|
| `0056_cluster_bus.sql` | `FerrofinInstances`, `FerrofinBusMessages`, `FerrofinBusCursors`, `FerrofinConfigVersions` | expand | nothing (ignores) | none |
| `0057_cluster_sessions.sql` | `FerrofinSessions`, `FerrofinLiveStreamSessions` | expand | nothing | none |
| `0058_cluster_syncplay_quickconnect.sql` | SyncPlay groups/members, Quick Connect requests | expand | nothing | none |
| `0059_cluster_leases.sql` | `FerrofinLeases`, `FerrofinScanRequests`, recording/tuner owners | expand | nothing | none |
| `0060_cluster_transcode_jobs.sql` | `FerrofinTranscodeJobs` | expand | nothing | none |
| `0061_schema_compat_level.sql` | seed `FerrofinMeta.SchemaCompatLevel = 1` | expand (idempotent DML) | nothing | none |

Each needs its `Ferrofin*` entry in the export report's `TABLE_NOTES`
(`crates/ferrofin-db/src/export/report.rs:10-95`) or the export test that checks
every table has a note fails (`crates/ferrofin-db/src/export/report.rs:245-263`).

## 6. Caches and invalidation (HA-08, HA-18)

### 6.1 The model

`AuthCache` already has the right shape and is the model for the rest: a
`generation: AtomicU64` bumped **before** the maps are cleared, and a `put`
carrying a generation captured before its database read (so a revocation cannot
be undone by an in-flight read) - `crates/ferrofin-core/src/auth_cache.rs:131-184`.
Generalise it:

- every cache entry stores the version it was read at;
- a lookup returns a hit only if the entry's version equals the cache's current
  version (a bump turns every entry into a miss);
- an invalidation event from the bus bumps the version and, where an API exists,
  clears the map.

Then "no process-local cache answers a request after its invalidation" is a
property of the lookup, not of the timing of the clear.

A pod learns of another's change in this order: `NOTIFY` wake-up -> outbox read
-> bump/clear -> poll every 5 s as the fallback -> full flush if its cursor is
behind retention -> TTL as the last backstop. Each step is observable, which is
what makes the tests deterministic (poll until the effect, never sleep).

### 6.2 The caches

| Cache | Cite | Invalidation key | Consumer action |
|---|---|---|---|
| Auth token/user/device | `crates/ferrofin-core/src/auth_cache.rs:131-141` | `auth` + `user:<id>` / `token:<hash>` / `all` | `clear`/`invalidate_user`/`invalidate_token` (`:346,370,396`) |
| Row: user policy/preferences | `crates/ferrofin-db/src/database.rs:556-591` | `rows` + `user:<id>` | `invalidate_user_policy` (`:584`) |
| Row: library set | `crates/ferrofin-db/src/database.rs:595-616` | `rows` + `libraries` | `invalidate_libraries` (`:608`) |
| Row: tuner hosts exist | `crates/ferrofin-db/src/database.rs:658-670` | `rows` + `tuners` | `invalidate_live_tv_tuner_hosts` (`:669-670`) |
| Directory listing/metadata | `crates/ferrofin-core/src/directory_cache.rs:84-105` | `directory` + path | `invalidate(path)` (`:218`) |
| Configuration snapshot | `crates/ferrofin-core/src/configuration_manager.rs:232-234,760-772` | `config` + key | forget the file stamp, re-read, swap the `Arc` |
| DTO visibility | derives from the row cache | covered by `rows` | none of its own |
| Live TV tuner flag | `crates/ferrofin-db/src/database.rs:658-670` | covered by `rows` + `tuners` | as above |

The publishers are the committed write paths: the `Database` invalidation methods
above get an invalidation sink (the same seam pattern as `set_change_notifier`,
wired at `apps/ferrofin-server/src/state.rs:2936-2941`), and the auth/config
writers publish after commit. Publishing before commit is a bug (a rollback would
evict a cache for nothing - harmless - but a commit after a crash would be missed);
the bus insert is in the same transaction where possible.

### 6.3 Configuration writes (HA-09)

Today `save_named_configuration` takes the process-wide
`configuration_write_lock` (`crates/ferrofin-api/src/handlers/config.rs:466-500`,
the lock created at `apps/ferrofin-server/src/state.rs:2147`) and writes the
document under `{data}/config/` (`crates/ferrofin-core/src/configuration_manager.rs:207-234,349-356`),
which is on the data PVC and therefore shared once it is RWX. Two pods writing at
once can lose one write, and the other pod's `RwLock<Arc<ServerConfiguration>>`
never learns of it.

The design: the per-key row lock of section 4.11 wraps the whole
read-validate-write-publish sequence; after commit the writer inserts a `config`
bus message, and every pod (including the writer) reloads its snapshot on the
event. Different keys take different rows, so they do not block. The lock is
released by the database on crash, never left held.

### 6.4 What stays process-local, and why

- WebSocket sinks (`crates/ferrofin-core/src/session_bus.rs:30-34`): they are
  the sockets of this process; the bus delivers messages, it cannot deliver a
  socket.
- The `SessionEvent` broadcast (`crates/ferrofin-core/src/session_manager.rs:632`):
  raised locally by local changes and by the bus consumer, so subscribers on this
  pod see both.
- `user_activity` (`crates/ferrofin-core/src/session_manager.rs:612`): a write
  throttle; a stale entry only causes one extra `Users` update.
- Per-playlist locks (`crates/ferrofin-hls/src/hls_stream_manager.rs:240-278`): they
  serialise local requests; the cross-pod serialisation is the database lock
  (section 4.10).
- The task-progress broadcasts (`crates/ferrofin-core/src/scheduled_tasks.rs:354-420`):
  UI progress; the lease is the truth about who runs.

## 7. Lifecycle: readiness, liveness, drain (HA-10, HA-11, HA-12, HA-19)

### 7.1 Today

`/health/live` is process-only 200, `/health/ready` runs the injected checkers,
and the only checker in the server is the database's `SELECT 1`
(`crates/ferrofin-health/src/router.rs:24-46`,
`apps/ferrofin-server/src/state.rs:3430-3442`,
`crates/ferrofin-db/src/database.rs:1303-1313`,
`crates/ferrofin-api/src/state.rs:239-242`). `SIGTERM` is handled
(`apps/ferrofin-server/src/lib.rs:176-240`): the shutdown future marks the host
shutting down, pushes `ServerShuttingDown`/`ServerRestarting` to sessions and
closes every WebSocket (`apps/ferrofin-server/src/lib.rs:242-276`), then axum
drains for `shutdown_timeout_secs`, default 30 (`apps/ferrofin-server/src/config.rs:719-730`,
`apps/ferrofin-server/src/lib.rs:936-945`).

### 7.2 Instance role

A per-process state machine: `Starting -> Serving -> Draining`. It is written to
`FerrofinInstances.Role` (section 4.1) and held locally for the readiness check.
`mark_shutting_down` (`apps/ferrofin-server/src/lib.rs:262`) flips it to
`Draining`.

### 7.3 Readiness

`/health/ready` runs three checkers:

1. `database` - the existing `can_connect` (`SELECT 1`).
2. `schema` - `SchemaCompatLevel` is within `[MIN_SCHEMA_COMPAT, MAX_SCHEMA_COMPAT]`
   (section 5.3), read from `FerrofinMeta`. A missing or unreadable value is a
   failure; a *pending* expand migration is not.
3. `role` - the local role is `Serving` (not `Starting`, not `Draining`).

A dead database is live but unready, and recovery needs no restart: the pool
reconnects and the next probe passes (HA-19, PG-18). During a PostgreSQL outage
every pod is unready, so the Service has no endpoints - correct, because no
request can be answered without the database; already-open streams keep running.

### 7.4 Liveness

Unchanged: `/health/live` never runs a checker
(`crates/ferrofin-health/src/router.rs:24-46`). A database outage must not
restart pods.

### 7.5 Drain on `SIGTERM`

The HA drain extends the existing shutdown (`apps/ferrofin-server/src/lib.rs:190-276`):

| Step | Action | Bound |
|---|---|---|
| 1 | role = `Draining`; readiness fails; write the instance row (best effort) | immediate |
| 2 | refuse new sessions (an unseen session key gets 503 + `Retry-After`); existing sessions continue | immediate |
| 3 | stop starting new tasks, scans, recordings, transcodes | immediate |
| 4 | finish or hand off owned work (transcode: segment boundary, completion marker, `State = 'handoff'`, `CompletedSegment`, **then** release the lease; scan: finish the current item batch or release) | `shutdown_timeout` |
| 5 | axum drains in-flight requests (`apps/ferrofin-server/src/lib.rs:936-945`) | `shutdown_timeout` |
| 6 | announce and close sockets, flush logs/traces | process exit |

The lease is released only after the handoff row is committed (HA-11). If the
database is gone, steps 4/5 time out, the work is abandoned to lease expiry, and
the drain still exits - a drain never wedges on a peer or on the database.

The WebSocket close moves from step 1 to step 6 in HA mode: today it happens
immediately after the announcement (`apps/ferrofin-server/src/lib.rs:242-276`),
which would cut SyncPlay and remote control for the whole drain. Clients still
get the announcement at the start so they can show "server unavailable".

Timing: `preStop.sleepSeconds` (chart) covers endpoint propagation before
`SIGTERM`; then the drain. `terminationGracePeriodSeconds` must exceed
`preStop + shutdown_timeout + handoff margin`; the chart default for HA is 120 s
(10 s preStop + 60 s drain + 50 s margin), against today's implicit 30 s.

### 7.6 Rolling update (HA-12)

With `maxUnavailable: 0`, the new pod is ready before the old one is deleted
(`charts/ferrofin/values.yaml:33-37`). The client's HLS requests go to any pod;
segments are on the RWX share and the job owner is in the database, so a segment
request that lands on another pod can be answered from the share (or handed to
the owner). The old pod's drain hands its transcode off (step 4). The gate asserts
monotonic segment numbers with no gap or duplicate across the roll; a duplicate
would mean two publishers, a gap would mean a lost segment.

## 8. Helm chart (HA-16, HA-17)

### 8.1 Values

```yaml
replicaCount: 1

database:
  # sqlite (default) or postgres. replicaCount > 1 requires postgres.
  backend: sqlite
  # Existing Secret holding the PostgreSQL URL (recommended: it carries a password).
  existingSecret: ""
  secretKey: FERROFIN_DATABASE_URL
  # Inline URL rendered into a chart-managed Secret. Testing only: it ends up in
  # the release values. Prefer existingSecret.
  url: ""

persistence:
  config:
    accessMode: ReadWriteOnce   # must be ReadWriteMany when replicaCount > 1
  transcode:
    enabled: false
    mountPath: /transcode
    existingClaim: ""
    size: 20Gi
    accessMode: ReadWriteMany
    storageClass: ""

podDisruptionBudget:
  enabled: false               # rendered automatically when replicaCount > 1
  minAvailable: 1
  maxUnavailable: ""

topologySpreadConstraints: []
terminationGracePeriodSeconds: 30
preStop:
  sleepSeconds: 0              # 10 in HA examples
```

`database.backend` is the chart's explicit declaration, not a guess parsed out of
`ferrofin.config`, so the guard can trust it. The URL goes into a Secret, never
the ConfigMap (`charts/ferrofin/templates/configmap.yaml` renders non-secret
config only).

### 8.2 Guards

A `ferrofin.validate` helper called at the top of `deployment.yaml` makes
`helm template`/`install` fail with a message when:

- `replicaCount > 1` and `database.backend != postgres`
  (the SQLite single-writer rule, `charts/ferrofin/values.yaml:11-12`);
- `replicaCount > 1` and `persistence.config.accessMode != ReadWriteMany`;
- `replicaCount > 1` and `persistence.transcode.enabled` is false or its access
  mode is not `ReadWriteMany`;
- `replicaCount > 1` and `hostNetwork` is true (one node's ports, `charts/ferrofin/values.yaml:71-73`);
- `hostNetwork` is true and `strategy.type != Recreate` (already documented,
  now enforced);
- the SQLite exclusive-lock option is on and `strategy.type != Recreate`
  (section 8.4);
- `persistence.transcode.enabled` and `ferrofin.config.FERROFIN_CACHE_DIR` is set
  outside the transcode mount.

### 8.3 Templates

- `templates/deployment.yaml`: add `terminationGracePeriodSeconds`, a `preStop`
  hook (`sleep`), the transcode volume mount, and `FERROFIN_CACHE_DIR` when the
  transcode volume is enabled. `replicas` stays `.Values.replicaCount`
  (`charts/ferrofin/templates/deployment.yaml:8`).
- `templates/pdb.yaml` (new): `policy/v1` `PodDisruptionBudget` with
  `minAvailable: 1` when `replicaCount > 1` (or explicitly enabled).
- Anti-affinity: when `replicaCount > 1` and `affinity` is empty, render a
  preferred `podAntiAffinity` on `kubernetes.io/hostname` with the chart's
  selector labels; `topologySpreadConstraints` is passed through for clusters
  that want `DoNotSchedule`. Preferred (not required) so a two-replica release
  still schedules on a single-node kind cluster - the rolling-update gate needs
  that.
- `templates/pvc.yaml`: a second block for the transcode PVC (same pattern as the
  config one, `charts/ferrofin/templates/pvc.yaml:1-18`).
- Probes: readiness `failureThreshold: 2`, `periodSeconds: 5` in HA (the current
  6 x 10 s = 60 s to remove a draining pod is too slow); liveness unchanged.
- Service unchanged (`ClusterIP`, no affinity): state is in the database, and a
  client that reconnects to another pod finds the same session by its
  deterministic key.

### 8.4 SQLite multi-process policy (HA-17, owner decision)

Today the chart's rolling update intentionally overlaps two SQLite writers and
documents it (`charts/ferrofin/README.md:85-123`). HA-17 asks for a process-held
exclusive lock so a second process refuses. Both cannot be true at once: with
`maxUnavailable: 0`, a new pod that needs the lock the old pod holds would wait
forever.

Recommended policy (owner decision O-1):

- `Database::connect` takes an exclusive `flock` on `{database_path}.lock` for
  the handle's lifetime, using `std::fs::File::try_lock` (stable, no `unsafe`,
  no new dependency). A second process gets a typed error naming the holder
  ("database is already open by another Ferrofin process") and exits non-zero.
- The chart then defaults SQLite to `strategy.type: Recreate`, and the guard
  enforces it. Playback stops for the boot, as the README already describes for
  `Recreate` (`charts/ferrofin/README.md:112-118`).
- `FERROFIN_ALLOW_MULTI_PROCESS_SQLITE=1` keeps the old overlap for one release,
  with a warning, so the policy can be reversed without a code change.
- `replicaCount > 1` stays refused for SQLite either way.

The alternative is to keep the documented overlap and mark HA-17's lock part
not-done; the design recommends the lock because two writers on one SQLite file
is the failure the whole HA stage exists to remove.

## 9. Test plan

### 9.1 Harness

- **Two-process suite**: `apps/ferrofin-server/tests/ha_harness/mod.rs` (the
  repo's `tests/<name>/mod.rs` convention), used by `tests/ha_*.rs` binaries.
  Each test gets a disposable PostgreSQL database (created from a migrated
  template, PG-02's per-test database rule) and starts two real
  `ferrofin-server` processes (`env!("CARGO_BIN_EXE_ferrofin-server")`), each with
  its own data dir, port and instance id, one shared cache dir standing in for
  the RWX volume, and the same `FERROFIN_DATABASE_URL`. Readiness is awaited by
  polling, never by sleeping.
- **SQL injection of time**: `UPDATE … SET "ExpiresAtMs" = now_ms() - 1` instead
  of waiting for a TTL. Lease TTLs are also configurable for tests.
- **Fault injection**: `SIGKILL`, `SIGSTOP`/`SIGCONT`, `pg_terminate_backend`
  (one backend: the listener, or all of a database), and a small TCP proxy in the
  harness between the server and PostgreSQL that can refuse or reset connections
  (for HA-19, without stopping the shared CI database).
- **Clock skew**: `libfaketime` on one process when available (HA-15); the
  SQL-level tests prove the same property without it.
- **Environment gate**: tests return early with a message unless
  `FERROFIN_PG_URL` is set (the WASM guest test pattern), so the default run is
  green without PostgreSQL.
- **Media/ffmpeg** tests for HA-11 are `#[ignore]`d like the existing ffmpeg
  tests and run with `--include-ignored`.

### 9.2 Requirement matrix

`two-process` = the harness above; `unit` = a plain nextest test; `gate` = a shell
gate (Q-10).

| ID | Design point | Concrete proof | Kind |
|---|---|---|---|
| HA-01 | Sessions are rows, survive a pod restart, expire by heartbeat | `ha_01_sessions_survive_a_pod_restart`: log in on A, `SIGKILL` A, start A', B still lists the session; then set `ExpiresAtMs` in the past and poll `GET /Sessions` (invisible at once) and the sweep (row gone; sweep interval 50 ms in tests); reconnect reuses the same `Id` | two-process |
| HA-02 | Bus: outbox + NOTIFY, 8000-byte limit, non-durability | `ha_02_bus_survives_a_dropped_listener_and_an_oversized_payload` (in `ferrofin-cluster`): two consumers on one PG, terminate the listener backend, publish, both receive via poll; a 64 KiB payload arrives intact; a payload over the cap is a typed error; `pg_notify` payload is the id only | unit (real PG) |
| HA-03 | SyncPlay groups cross pods, pod death | `ha_03_syncplay_group_crosses_pods_and_survives_pod_death`: members on A and B receive a command sent on A; `SIGKILL` B, the group is still readable on A, B's member is removed after expiry injection, the wait sweep times an empty group out | two-process |
| HA-04 | Quick Connect crosses pods, one-time, DB-clock expiry, per user | `ha_04_quick_connect_crosses_pods`: initiate on A, authorize on B, first claim on A succeeds, second fails; set `ExpiresAtMs` past -> fails; the token is the authorizing user's | two-process |
| HA-05 | A task runs once per cluster; failover | `ha_05_scheduled_task_runs_once_per_cluster`: trigger on both pods, exactly one run marker on the shared dir and one lease row; `SIGKILL` the holder, inject expiry, trigger on B -> one more run, fence + 1 | two-process |
| HA-06 | Scan queue in the DB, claimed once, crash re-claim | `ha_06_scan_is_claimed_once_and_reclaimed_after_a_crash`: two queued scans -> one running row (partial unique index); `SIGKILL` the owner, inject expiry, B claims (`Attempt = 2`, fence + 1) and finishes | two-process |
| HA-07 | One recording owner, tuner conflict, failover | `ha_07_recording_owner_is_exclusive_and_fails_over`: both pods start the same timer -> one owner row; a second tuner use is refused; `SIGKILL` the owner, inject expiry, B takes over and the file keeps growing | two-process |
| HA-08 | Auth/directory/row invalidation crosses pods | `ha_08_invalidation_makes_a_cached_token_fail_on_every_pod`: log in on A, warm B's auth cache, revoke on A, old token is 401 on B within the bus round trip (before the 30 s TTL); add a library on A, B sees it; touch a directory, B's listing is fresh | two-process |
| HA-09 | Config writes serialise per key, not across keys, and are readable | `ha_09_config_writes_serialise_per_key_and_not_across_keys`: hold the key-K lock from an external connection; writes to A and B for K block; a write for K2 completes; release, both K writes complete in order, version 2, B reads the final document | two-process |
| HA-10 | Readiness: DB, schema compat, role; liveness process-only | `ha_10_readiness_reflects_database_schema_and_role`: DB checker fails -> ready 503, live 200; `SchemaCompatLevel = MAX+1` -> 503; role draining -> 503; restore -> 200 (same PID) | unit + two-process |
| HA-11 | SIGTERM drain, transcode finished/handed off before lease release | `ha_11_sigterm_hands_off_a_transcode_before_releasing_its_lease` (`#[ignore]`, ffmpeg): active HLS play on A, `SIGTERM`, poll the job row: `handoff` with a completed segment is committed before `OwnerInstanceId` clears; a slow in-flight request completes; exit 0 | two-process, ignored |
| HA-12 | Rolling update does not cut HLS playback | `gates/k8s-rolling-update/run.sh`: kind + PostgreSQL + RWX provisioner, 2 replicas, a segment-polling client, `rollout restart`, delete the owner at segment N, assert monotonic no gap/duplicate | gate (nightly) |
| HA-13 | Expand/contract, two versions, lint | `ha_13_migrations_are_expand_contract` (section 5.4) + `gates/two-version/run.sh` (section 5.5) | unit + gate |
| HA-14 | `kill -9` after a lease acquire loses nothing, no split brain | `ha_14_kill_9_after_lease_acquire_keeps_no_split_brain`: observe A's lease row, `SIGKILL`, no partial durable write; `SIGSTOP` variant: inject expiry, B acquires (fence + 1), `SIGCONT` A, A's next fenced write updates 0 rows and is discarded | two-process |
| HA-15 | Lease expiry uses the database clock | `ha_15_lease_expiry_uses_the_database_clock`: past-expiry row is acquirable, future is not (SQL-level); with `libfaketime +1h` on A, A still cannot take B's unexpired lease and, after expiry injection, can | two-process (+ libfaketime when present) |
| HA-16 | Chart: replicas only with PG, PDB, anti-affinity, `maxUnavailable`, RWX data/transcode | `ha_16_chart_requires_postgres_for_multiple_replicas`: `helm template` with `replicaCount=2, backend=sqlite` fails; with `postgres` renders a PDB, preferred anti-affinity, two RWX PVCs, `maxUnavailable: 0`, `preStop`, grace (early return without `helm`) | unit (helm) |
| HA-17 | Two processes never write one SQLite file | `ha_17_second_process_on_one_sqlite_file_is_refused`: A serves on a file, B exits non-zero naming the holder; the chart refuses `replicaCount=2` on SQLite | two-process |
| HA-18 | Only the bus/invalidation is cross-pod truth | `ha_18_a_cache_entry_is_a_miss_after_its_version_bumps`: a cached value read at generation g is a miss after the bump; covered end to end by HA-02/HA-08 | unit |
| HA-19 | PostgreSQL outage survived | `ha_19_postgres_outage_is_survived`: through the proxy, drop it -> live 200, ready 503, typed errors (no panic, same PID); restore -> ready 200, no restart, sessions still served | two-process |

The `ha_12` and `ha_13` shell gates are the Q-10 exception: the requirement file's
comment records that their proof is a gate, not a nextest test. HA-13 still has
the nextest lint, so it can be marked `proof` once that lands.

### 9.3 Where the tests run

- Per PR: the backend-matrix job (PostgreSQL service) runs the HA suite with
  `FERROFIN_PG_URL`; the chart render test needs `helm` and skips otherwise.
- Nightly: `gates/k8s-rolling-update` (HA-12) and `gates/two-version` (HA-13).
- Manual: RWX performance stays PR C's (`DT-14`).

## 10. Implementation phases

Each phase is its own pull request, merges alone, and leaves the existing gates
green. The chart keeps `replicaCount` at 1 until phase 6, so every phase is also
correct as a single instance. Phases follow PR3's order
(`postgres-ha-distributed.md:374-383`).

**Phase 0 - prerequisite (PR A).** The server reads a PostgreSQL URL from
configuration at boot (`apps/ferrofin-server/src/bootstrap.rs:552`,
`apps/ferrofin-server/src/config.rs:1782-1784`), and PG-18's outage handling
exists. Not part of PR B, but every phase below runs on it.

**Phase 1 - cluster foundation (HA-02, HA-08, HA-09, HA-18).**
New crate `ferrofin-cluster` (depends on `ferrofin-db`, `ferrofin-traits`,
`ferrofin-common`; traits in `ferrofin-traits` keep the API seam). `now_ms()`
dialect fragment; `FerrofinInstances`; the bus (publish/consume, LISTEN + poll,
cursor, retention); cache versions and the invalidation sink on `Database`,
`AuthCache`, `DirectoryCache`, the configuration manager; per-key config write
lock. Migration `0056`.
Exit: HA-02/08/09/18 green, single-node SQLite unchanged.

**Phase 2 - sessions (HA-01).**
`FerrofinSessions` and `FerrofinLiveStreamSessions`; the session manager reads
and writes rows instead of `sessions`; socket ownership and heartbeats; the
admission advisory lock; the claim sweeps. Migration `0057`.
Exit: HA-01 green, every existing session test on both backends.

**Phase 3 - SyncPlay and Quick Connect (HA-03, HA-04).**
Groups/members and Quick Connect rows; the local registries keep only sockets
and waiters; sweeps under leases. Migration `0058`.
Exit: HA-03/04 green.

**Phase 4 - leases and claims (HA-05, HA-06, HA-07, HA-14, HA-15).**
`FerrofinLeases`, `FerrofinScanRequests`, recording/tuner owners; scheduled tasks
take a lease per run, the scan worker claims rows, Live TV claims recordings and
tuners. Migration `0059`.
Exit: HA-05/06/07/14/15 green.

**Phase 5 - lifecycle and transcode ownership (HA-10, HA-11, HA-13, HA-19).**
Readiness checkers (database, schema, role), instance role, the drain sequence,
`FerrofinTranscodeJobs` with handoff at shutdown, the schema compatibility level,
the migration lint. Migrations `0060`, `0061`.
Exit: HA-10/11/13/19 green; the rolling-update path is runnable.

**Phase 6 - chart and end-to-end (HA-12, HA-16, HA-17).**
Values, guards, PDB, anti-affinity, RWX data/transcode PVCs, probes, `preStop`,
grace period, the SQLite lock and the `Recreate` default, `gates/k8s-rolling-update`,
`gates/two-version`.
Exit: HA-12/16/17 green, chart defaults unchanged for single-replica SQLite.

## 11. Risks and owner decisions

- **O-1 SQLite multi-process policy (HA-17).** Exclusive lock + `Recreate`
  (recommended) versus the documented overlap. It changes what an upgrade costs
  SQLite users.
- **O-2 Shared migration chain for HA tables** (recommended) versus a
  PostgreSQL-only track. Shared keeps one schema source and the round trip
  total.
- **O-3 Schema compatibility via `FerrofinMeta.SchemaCompatLevel`** versus a
  dedicated table or no check.
- **O-4 Readiness during a database outage** is 503 on every pod (HA-10) - the
  Service then has no endpoints. Confirmed by the requirement, worth stating.
- **O-5 Where the transcode ownership table lands**: it is needed for HA-11 in
  PR B, while placement/failover is PR C.
- **O-6 The database URL Secret**: an existing Secret (recommended) versus a
  chart-rendered one.
- **Session lifetime after a pod death.** The owner heartbeat (60 s) clears
  sockets; the session row lives for the idle window. If the owner wants dead
  pods' sessions gone sooner, the idle window for unowned sessions should be
  shorter.
- **LISTEN connection cost.** One dedicated connection per pod, outside the
  pool; it counts against `max_connections` with the pool size times replicas.
- **Session row contention.** One row per session with optimistic retries; a
  hot client updating progress every few seconds is fine, a shared account with
  many devices could retry often. Measure before splitting the row.
- **Two-process test flakiness.** No sleeps: every wait polls with a timeout;
  each test owns a database; the suite is gated on `FERROFIN_PG_URL`.
- **libfaketime** may be absent in CI; the SQL-level clock tests are the proof,
  the skewed-process test is the confirmation.
- **RWX performance** is PR C's measured risk (`DT-14`,
  `postgres-ha-distributed.md:430-432`).
