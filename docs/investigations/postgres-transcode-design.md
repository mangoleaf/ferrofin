# Distributed transcoding across replicas: implementation design

**Status:** design only. No behaviour in this document exists yet, and no owner
decision in it is settled. It is the PR C (distributed transcoding) design for
[`postgres-ha-distributed.md`](postgres-ha-distributed.md), covering the `DT-*`
requirements at [postgres-ha-distributed.md:183-201](postgres-ha-distributed.md#L183),
PostgreSQL and state-in-DB only. It builds on the HA design
[`postgres-ha-state-design.md`](postgres-ha-state-design.md): the job row, its
lease and fence, the bus, the drain and the chart sections are that document's,
and this one does not redefine them.

Every claim about today's code cites `file:line`. Requirement ids are the ones the
traceability gate reads (`DT-01` -> `dt_01`, see
`scripts/check-requirements.sh:1-14`).

## 1. Starting point

### 1.1 One transcode, one process, today

A transcode request enters through the HLS routes
(`crates/ferrofin-api/src/handlers.rs:421-429`) and the handlers
(`crates/ferrofin-api/src/handlers/hls.rs:898-928` for video,
`:930-952` for audio), which call `HlsStreamManagerImpl::dynamic_segment` ->
`resolve_dynamic_segment` (`crates/ferrofin-hls/src/hls_stream_manager.rs:557-765`):

1. **Name the output from the request alone.** `StreamStatePlanner::hls_output`
   prepares the transcode root and builds
   `{transcode_root}/{output_id}.m3u8` (`apps/ferrofin-server/src/planner.rs:737-753`).
   The same id names the playlist in a full plan
   (`apps/ferrofin-server/src/planner.rs:1214-1231`).
2. **Serve the file if it is already there** (`hls_stream_manager.rs:585-599`,
   re-checked after the lock at `:606-623`).
3. **Serialise the find/evict/start decision** with a per-playlist async lock
   (`hls_stream_manager.rs:259-267`, taken at `:603-604`).
4. **Wait or restart** against the running job: `get_transcoding_job_by_path`
   searches *this process's* registry (`crates/ferrofin-mediaencoding/src/transcoding/manager.rs:2560-2570`),
   the job's `-start_number` and served segments bound its run
   (`hls_stream_manager.rs:631-696`, using
   `manager.rs:1673-1674`), and the restart breaker stops a spawn storm
   (`hls_stream_manager.rs:268-278`, `:704-715`).
5. **Start ffmpeg** through `TranscodeManagerImpl::start_ffmpeg`
   (`manager.rs:1328-1461`) and wait for the segment
   (`hls_stream_manager.rs:742-753`).

The job bookkeeping is process memory: `jobs: Arc<Mutex<Vec<RegisteredJob>>>`
(`manager.rs:845-860`), the `RegisteredJob` fields (`manager.rs:705-733`), the
60 s HLS ping timeout (`manager.rs:148-153`), the idle reaper
(`manager.rs:2024-2069`, task at `:2093-2122`), and the per-playlist restart
breaker (`hls_stream_manager.rs:268-278`).

The files are written by ffmpeg into the transcode root: `prepare_transcode_output`
creates the playlist's parent directory (`manager.rs:2372-2389`), segment names are
`{stem}{index}{ext}` (`manager.rs:2531-2540`), and the fMP4 init is `{stem}-1.mp4`
(`hls_stream_manager.rs:1615-1635`). `-hls_flags temp_file` makes a segment appear
under its final name only when it is complete (`manager.rs:1591-1598`,
`crates/ferrofin-mediaencoding/src/transcoding/fs_wait.rs:8`), and the segment
cleaner rolls old segments off from the served-frontier bookkeeping
(`segment_cleaner.rs:26-28`, `:189-260`, task at `:300-350`).

The transcode root is one directory shared by every job
(`crates/ferrofin-traits/src/system.rs:244-252`), and its ownership-marker check
walks the **whole** tree on every segment request
(`crates/ferrofin-util/src/directory_path.rs:6-27`, `:49-75`;
`ferrofin-traits/src/system.rs:287-304`; callers at `hls_stream_manager.rs:575`,
`:1099-1106`).

### 1.2 What blocks a second replica

- The per-playlist lock is process-local (`hls_stream_manager.rs:259-267`), so
  two pods cannot serialise a start.
- A running job is invisible to another pod: `get_transcoding_job_by_path`
  reads a `Mutex<Vec<RegisteredJob>>` (`manager.rs:845-848`, `:2560-2570`).
- The idle reaper compares a local `Instant` (`manager.rs:705-733`, `:2024-2069`).
- The restart breaker is a local map (`hls_stream_manager.rs:268-278`).
- The chart ships one replica on one ReadWriteOnce data PVC
  (`charts/ferrofin/values.yaml:11-12`, `:148-163`) behind a plain `ClusterIP`
  Service (`charts/ferrofin/values.yaml:85-89`).

### 1.3 The HA foundation this builds on

`postgres-ha-state-design.md` supplies the pieces PR C assumes:

- the database as the only cross-pod truth and the database clock
  (`postgres-ha-state-design.md:68-94`, invariants I1-I7);
- `FerrofinInstances` (presence, role, heartbeat, `:181-198`);
- the cross-pod bus, with a `transcode` topic (`:96-158`, topic list at `:141-144`);
- `FerrofinLeases` and the atomic acquire statement (`:393-433`);
- the base `FerrofinTranscodeJobs` row and handoff at drain (`:528-576`);
- readiness, drain and the chart (RWX transcode PVC, grace period, guards)
  (`:814-893`, `:895-977`);
- the two-process harness and its fault injection (`:1004-1028`).

PR C adds only what matters once more than one pod may *run* the transcode.

### 1.4 The RWX share

The transcode cache moves to a ReadWriteMany PVC mounted at the same path on
every replica (`postgres-ha-distributed.md:334-338`; chart in
`postgres-ha-state-design.md:912-922`). The share is the only place segments
live, so every pod that serves a segment reads it from there. Its cost is
measured, not assumed (section 10).

## 2. Invariants

These extend I1-I7; each names what it rules out.

- **D1 - The database decides who owns and what is visible (from I1).**
  A pod's local registry may control its own ffmpeg; it may not decide that a
  segment is servable. Rules out: "the file exists on the share, so serve it".
- **D2 - Deadlines use the database clock (from I2).** Lease expiry, heartbeat
  and takeover compare `now_ms()` (PostgreSQL `clock_timestamp()`), never
  `Utc::now()` or `Instant`. A process clock only decides when to renew.
- **D3 - The fence gates the read path, not only the write path.** A stale
  owner can still write to the share; what it cannot do is become the generation
  the server reads. Rules out: "publish by rename after a `WHERE FencingToken`
  check" as a complete argument (section 5).
- **D4 - Segment numbers are global to an output and never reused.** A new
  generation starts at the previous generation's last completed segment + 1, so
  two generations can never write the same segment name. Rules out:
  restarting `-start_number` at 0 on takeover.
- **D5 - A segment is served only when its producer said it is complete.** The
  marker is the fenced `CompletedSegment` commit (after fsync), never a file
  size or mtime. Rules out: inferring progress from a directory listing
  (`hls_stream_manager.rs:1674-1697` explains why that is already unreliable on
  NFS).
- **D6 - Every wait is bounded and polled.** No cross-pod wait depends on
  inotify (it does not cross nodes) and none is unbounded. Rules out: waiting
  forever on a peer's segment.
- **D7 - SQLite keeps today's single-process behaviour (from I7).** The tables
  exist; the cluster runtime is gated on `DatabaseBackend::Postgres`.

## 3. Identity: the output id keys a job

### 3.1 Today's id and why it is almost, but not quite, a stable key

`output_id` (`apps/ferrofin-server/src/planner.rs:2821-2864`) hashes the request
fields that shape one transcode: item, media source, play session, device, live
stream (`:2824-2832`), audio/video codecs, playback permissions, stream-copy
vetoes, bitrates (`:2833-2845`), subtitle index/method and always-burn-in
(`:2850-2854`), chosen tracks and sample rate (`:2858-2860`), segment container
and audio flag (`:2861-2862`), formatted as 16 hex digits (`:2863`). The shape
matters because a re-request with the same tuple must reuse the same files; the
doc comment records the owner's 2026-11-04 divergence from upstream's
`MD5("{MediaPath}-{UserAgent}-{DeviceId}-{PlaySessionId}")`
(`planner.rs:2810-2820`).

The hash is `std::collections::hash_map::DefaultHasher` (`planner.rs:2823`).
`DefaultHasher` is explicitly unspecified: its algorithm may change between
Rust releases. During a rolling update two binaries run at once
(`charts/ferrofin/values.yaml:33-37`), and they must agree on the id or they
start two jobs for one client. **DT-15** therefore pins the algorithm: a
`HashVersion` constant, a frozen implementation with golden values (the
existing determinism test is `planner.rs:7855-7859`), and the version stored in
the job row. A request whose version differs never attaches; it logs why and
waits for the old job to end (or takes over after expiry with a discontinuity).

### 3.2 Attach: a second identical request joins the row

The row is the rendezvous, not a process registry:

1. The handler computes `OutputId` exactly as today (`planner.rs:2821`).
2. Under `pg_advisory_xact_lock` on the id (the HA design's cross-pod lock,
   `postgres-ha-state-design.md:569-570`), it reads the row.
3. If the row is active (`State` in `starting | running | handoff`), the lease
   is unexpired, and `HashVersion` matches, the request **attaches**: it serves
   from the resolved generation and only waits for a not-yet-complete segment.
   It never spawns ffmpeg. This is the cross-pod form of the re-check after the
   local lock (`hls_stream_manager.rs:606-623`).
4. If the row is terminal and its files still exist, it serves from disk.
5. If the row is absent, expired, or terminal with no files, it proceeds to
   placement and starts a new generation (section 6).

`ArgsHash` is stored for diagnostics: a mismatch means two binaries disagree
about the arguments for one id, which the attach path logs and refuses rather
than serving a mixed stream.

### 3.3 What the id does not identify

`PlaySessionId` is part of the hash (`planner.rs:2826`), so a client reconnect
with a new play session gets a new output id and a new job; the old job is
reaped by its ping timeout (60 s for HLS, `manager.rs:153`). That is today's
behaviour and is kept: a job is one play session's output, not one item's.

## 4. The job row

### 4.0 Conventions

The HA conventions apply unchanged (`postgres-ha-state-design.md:161-179`):
`Ferrofin<Thing>` tables, `FerrofinIX_<Table>_<Columns>` indexes, integer
milliseconds from the database clock, `TEXT` GUIDs, the SQLite DDL as the
source form with PostgreSQL as its translation. Unknown JSON columns are
`TEXT`.

### 4.1 `FerrofinTranscodeJobs`, final shape

The HA phase creates this table (`postgres-ha-state-design.md:528-553`). PR C
adds the columns marked `-- PR C` in an expand migration; nothing existing is
renamed or dropped.

```sql
CREATE TABLE "FerrofinTranscodeJobs" (
    "OutputId" TEXT NOT NULL PRIMARY KEY,      -- planner output id
    "HashVersion" INTEGER NOT NULL,            -- PR C: DT-15
    "OutputKind" TEXT NOT NULL,                -- PR C: hls | hls-audio | progressive
    "Encodes" INTEGER NOT NULL DEFAULT 1,      -- PR C: re-encodes (counts against a slot)
    "SegmentContainer" TEXT NOT NULL,          -- PR C: ts | mp4 | ...
    "SegmentExtension" TEXT NOT NULL,          -- PR C: .ts | .mp4
    "PlaySessionId" TEXT NULL,
    "DeviceId" TEXT NULL,
    "UserId" TEXT NULL,
    "ItemId" TEXT NULL,                       -- PR C
    "MediaSourceId" TEXT NULL,                -- PR C
    "LiveStreamId" TEXT NULL,                 -- PR C
    "OwnerInstanceId" TEXT NULL,               -- the pod this row is assigned to
    "FencingToken" INTEGER NOT NULL DEFAULT 0, -- the generation
    "State" TEXT NOT NULL,                    -- starting | running | handoff | finished | failed
    "LeaseExpiresAtMs" INTEGER NOT NULL,
    "HeartbeatAtMs" INTEGER NOT NULL,
    "StartedAtMs" INTEGER NOT NULL,
    "ProcessId" INTEGER NULL,                 -- PR C: ffmpeg pid on the owner (diagnostics)
    "LastSegmentAtMs" INTEGER NULL,
    "RunStartSegment" INTEGER NOT NULL DEFAULT 0,   -- PR C: first segment of this generation
    "CompletedSegment" INTEGER NOT NULL DEFAULT -1, -- PR C: last fenced-complete segment
    "HandoffSegment" INTEGER NULL,            -- PR C: the resume boundary committed by a handoff
    "StagingDir" TEXT NOT NULL,               -- this generation's directory on the share
    "PlaylistPath" TEXT NOT NULL,             -- this generation's .m3u8
    "InitPath" TEXT NULL,                     -- PR C: this generation's fMP4 init
    "ArgsHash" TEXT NULL,
    "SupersededBy" TEXT NULL,
    "Error" TEXT NULL,
    "Attempt" INTEGER NOT NULL DEFAULT 0,     -- PR C: takeover attempts
    "CreatedAtMs" INTEGER NOT NULL,           -- PR C
    "UpdatedAtMs" INTEGER NOT NULL            -- PR C
);
```

### 4.2 Keys and indexes

```sql
CREATE INDEX "FerrofinIX_TranscodeJobs_PlaySession"
    ON "FerrofinTranscodeJobs" ("PlaySessionId");
CREATE INDEX "FerrofinIX_TranscodeJobs_LeaseExpiresAt"
    ON "FerrofinTranscodeJobs" ("LeaseExpiresAtMs");
CREATE INDEX "FerrofinIX_TranscodeJobs_Owner"
    ON "FerrofinTranscodeJobs" ("OwnerInstanceId");
CREATE INDEX "FerrofinIX_TranscodeJobs_State_Lease"
    ON "FerrofinTranscodeJobs" ("State", "LeaseExpiresAtMs");
CREATE INDEX "FerrofinIX_TranscodeJobs_UpdatedAt"
    ON "FerrofinTranscodeJobs" ("UpdatedAtMs");
```

- The primary key is the uniqueness rule "one active owner per output": there
  is one row per output, and the owner is a column of it fenced by
  `FencingToken`.
- `PlaySession` serves the session teardown (`kill_transcoding_jobs` by
  session, `manager.rs:2598-2600`).
- `LeaseExpiresAt` and `State_Lease` serve the takeover sweep and the terminal
  reaper.
- `Owner` serves per-node load counting for placement (section 6.3) and "my
  jobs" on drain.
- `UpdatedAt` serves terminal retention.

### 4.3 Lease acquire, renew, release

The acquire is the HA lease statement plus the generation fields. It is the
same atomic upsert on both backends (compare
`postgres-ha-state-design.md:408-428`):

```sql
INSERT INTO "FerrofinTranscodeJobs"
       ("OutputId", "HashVersion", "OutputKind", "SegmentContainer", "SegmentExtension",
        "PlaySessionId", "DeviceId", "UserId", "OwnerInstanceId", "FencingToken", "State",
        "LeaseExpiresAtMs", "HeartbeatAtMs", "StartedAtMs", "RunStartSegment",
        "CompletedSegment", "StagingDir", "PlaylistPath", "CreatedAtMs", "UpdatedAtMs")
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, 'starting',
        ?10 + ?11, ?10, ?10, 0, -1, ?12, ?13, ?10, ?10)
ON CONFLICT ("OutputId") DO UPDATE SET
       "OwnerInstanceId"  = excluded."OwnerInstanceId",
       "FencingToken"     = "FerrofinTranscodeJobs"."FencingToken" + 1,
       "State"            = 'starting',
       "ProcessId"        = NULL,
       "LeaseExpiresAtMs" = excluded."LeaseExpiresAtMs",
       "HeartbeatAtMs"    = excluded."HeartbeatAtMs",
       "StartedAtMs"      = excluded."StartedAtMs",
       "RunStartSegment"  = "FerrofinTranscodeJobs"."CompletedSegment" + 1,
       "HandoffSegment"   = NULL,
       "StagingDir"       = excluded."StagingDir",
       "PlaylistPath"     = excluded."PlaylistPath",
       "InitPath"         = NULL,
       "SupersededBy"     = NULL,
       "Error"            = NULL,
       "Attempt"          = "FerrofinTranscodeJobs"."Attempt" + 1,
       "UpdatedAtMs"      = excluded."UpdatedAtMs"
 WHERE ("FerrofinTranscodeJobs"."OwnerInstanceId" IS NULL
        OR "FerrofinTranscodeJobs"."LeaseExpiresAtMs" < excluded."HeartbeatAtMs")
RETURNING "FencingToken", "RunStartSegment", "CompletedSegment";
```

(`?9` is the chosen assignee, `?10` the database clock, `?11` the lease TTL,
`?12`/`?13` the new generation's directory and playlist.)

No row returned means someone else holds it: attach instead. The `FencingToken
+ 1` is the monotonic fence (I3); the `RunStartSegment = CompletedSegment + 1`
is D4 (a takeover never rewrites a segment number).

Renew (heartbeat every 3 s, TTL 10 s for jobs - shorter than the generic 60 s
lease because the client-visible failover gap is bounded by it, section 8.4):

```sql
UPDATE "FerrofinTranscodeJobs"
   SET "HeartbeatAtMs" = ?2, "LeaseExpiresAtMs" = ?2 + ?3, "UpdatedAtMs" = ?2
 WHERE "OutputId" = ?1 AND "OwnerInstanceId" = ?4 AND "FencingToken" = ?5
RETURNING "LeaseExpiresAtMs";
```

Zero rows is a **lost lease**: the owner sets its local cancelled flag, kills its
own ffmpeg, and discards everything staged. This self-fencing loop is what keeps a
zombie short-lived in practice; section 5 covers the case where it never runs
again.

Fenced commit of a completed segment (after the segment file is fsynced):

```sql
UPDATE "FerrofinTranscodeJobs"
   SET "CompletedSegment" = ?2, "LastSegmentAtMs" = ?3, "UpdatedAtMs" = ?3
 WHERE "OutputId" = ?1 AND "OwnerInstanceId" = ?4 AND "FencingToken" = ?5
   AND "CompletedSegment" < ?2
RETURNING "CompletedSegment";
```

Zero rows means a stale owner: the staged segment is deleted and never named in
a playlist (DT-03).

The handoff is two statements, in this order (HA-11: the boundary is committed
before the lease is released):

```sql
-- 1. The handoff commit: the resume boundary, still owned.
UPDATE "FerrofinTranscodeJobs"
   SET "State" = 'handoff', "HandoffSegment" = ?2, "CompletedSegment" = ?2,
       "UpdatedAtMs" = ?3
 WHERE "OutputId" = ?1 AND "OwnerInstanceId" = ?4 AND "FencingToken" = ?5;

-- 2. The release: only after 1 committed.
UPDATE "FerrofinTranscodeJobs"
   SET "OwnerInstanceId" = NULL, "LeaseExpiresAtMs" = 0, "ProcessId" = NULL,
       "UpdatedAtMs" = ?2
 WHERE "OutputId" = ?1 AND "OwnerInstanceId" = ?3 AND "FencingToken" = ?4;
```

A terminal job uses the same pair with `State = 'finished' | 'failed'` and
`Error` in step 1, and no `HandoffSegment`.

### 4.4 The state machine and the retry rule (DT-07)

| State | `ProcessId` | Owner lease | Meaning | Next action |
|---|---|---|---|---|
| `starting` | NULL | valid | assigned/starting, ffmpeg not spawned | owner may spawn; a second request attaches and waits |
| `starting` | NULL | expired | never started | **retry allowed**: the next request acquires (fence + 1) and starts |
| `running` | set | valid | ffmpeg spawned | no start: attach and wait |
| `running` | set | expired | owner died after starting | **no retry**: only the takeover path (fence + 1, resume at `CompletedSegment + 1`) may start again |
| `handoff` | NULL | none | drained at a segment boundary | a successor acquires immediately and resumes at `HandoffSegment + 1` |
| `finished` / `failed` | NULL | none | terminal | serve files until retention; then reap and re-acquire |

The rule is why `ProcessId` exists in the row: "started" is a durable fact about
the job, not an inference from the local registry of whichever pod is asking.
A `starting` row whose process never existed can be retried; a `running` row is
never retried in place, because the old ffmpeg may exist and would then be a
second encoder on one output. The takeover is a *new generation*, not a retry,
and follows DT-06. In one line: **a retry restarts the same generation's work;
a takeover fences the old generation and starts a new one** - DT-07 forbids the
first after a start, DT-06 allows the second.

### 4.5 What "the handoff segment" is

`HandoffSegment` is the last segment number that the draining owner fully
wrote, fsynced and committed under its fence before it released the lease. It
is written by the handoff commit, in one statement with `State = 'handoff'`,
and the lease is released only afterwards (section 4.3), so the resume boundary
is one committed fact, not an inference from the playlist or the directory
listing. A successor's `RunStartSegment` is `HandoffSegment + 1`.

### 4.6 Self-fencing and heartbeat

Every owned job has one heartbeat task per pod (a single task for all jobs, not
one per job): every 3 s it renews each job's lease with one statement per job,
collects zero-row results, and for each lost job kills the local ffmpeg
(through the local registry), stops its segment cleaner and marks it discarded.
A job whose renewal failed is never published again. If the pod is paused, the
task does not run - and the fence on the read path still protects the output
(section 5).

### 4.7 Migration

Expand-only, following HA-13 (`postgres-ha-state-design.md:626-736`). The chain
ends at `0055` in this worktree; PR B takes `0056`-`0061`; PR C takes the next
free numbers, one file per concern:

| Migration | Contents | Class |
|---|---|---|
| `0062_transcode_generations.sql` | the PR C columns on `FerrofinTranscodeJobs` (`ALTER TABLE ... ADD COLUMN`, all nullable or defaulted) and its new indexes | expand |
| `0063_transcode_instances.sql` | the capability columns on `FerrofinInstances` (section 6.2) | expand |

No backfill: rows are written by the new version at runtime. The previous
version ignores the table (`Ferrofin*` is dropped from the Jellyfin export,
`crates/ferrofin-db/src/export/drop_objects.rs:37`).

## 5. Single publisher and the zombie ffmpeg

### 5.1 A lease does not stop a process

The lease is a row. ffmpeg does not read it. An owner can be paused
(`SIGSTOP`, a stop-the-world pause, a partitioned node), its lease expires, a
new owner starts - and the old ffmpeg still holds its output file descriptors
and keeps writing and renaming into the shared RWX directory. Nothing revokes
its filesystem access: the old pod has the same mount and the same uid. The only
ways to stop it are:

- **kill it**: possible on the same node through the local registry, impossible
  from another pod; a paused process cannot kill itself;
- **lock the file against it**: an OS lease would have to be held by the paused
  process and would then block the successor too;
- **make its writes harmless**: the chosen answer.

So DT-02's guarantee is **single publisher**, not one ffmpeg process. A zombie
may burn CPU; it may not become the thing clients read.

### 5.2 Generation-qualified paths

Every acquisition gets its own directory, named by the fence:

```
{transcode_root}/{OutputId}/
    gen-0000000003/            # fence 3, a dead generation
        {OutputId}.m3u8
        {OutputId}-1.mp4       # init
        {OutputId}42.ts
    gen-0000000004/            # fence 4, the current generation
        {OutputId}.m3u8
        {OutputId}-1.mp4
        {OutputId}43.ts
```

The fence is the directory name (zero-padded so a lexical sort is numeric). A
process only ever writes the path it resolved when it started: `StagingDir` is
in its row and in its memory. A resumed zombie writes and renames inside
`gen-0000000003`, never `gen-0000000004`. Segment names inside a generation are
the existing `{stem}{index}{ext}` (`manager.rs:2531-2540`), so the generation
directory is the only qualifier needed.

### 5.3 Three levels of publication

1. **The file is whole**: ffmpeg's `-hls_flags temp_file` rename
   (`manager.rs:1591-1598`, `fs_wait.rs:8`). This is the writer's own guarantee
   and it is already relied on today.
2. **The segment is visible**: the owner fsyncs the file and its directory,
   then commits `CompletedSegment = N` under its fence (section 4.3). This is
   the cross-pod completion marker (D5). A size or mtime is not one: a `.tmp`
   write has a size, NFS attribute caching makes mtime unreliable, and a node
   crash can leave a truncated final name - the existing code already says so
   for mtime (`hls_stream_manager.rs:1674-1697`).
3. **The playlist names it**: for Event playlists ffmpeg writes the `.m3u8`
   itself (`hls_stream_manager.rs:117-131`); for VOD the server generates it.
   The playlist served to a client is always the current generation's.

### 5.4 Read resolution: the fenced read path

Every playlist, init and segment read resolves through the row:

```
generation = SELECT FencingToken, StagingDir, PlaylistPath, InitPath,
                    RunStartSegment, CompletedSegment, State, LeaseExpiresAtMs
             FROM FerrofinTranscodeJobs WHERE OutputId = ?

playlist(id):   serve the current generation's playlist only: for Event, its
                PlaylistPath file; for VOD, the generated playlist for the
                current plan (never a zombie's file)

init(id):       if segment == -1:
                    serve generation.InitPath if it exists and is non-empty
                    else wait (bounded) for it

segment(n):
    if n >= generation.RunStartSegment:
        if n <= generation.CompletedSegment: serve generation.StagingDir / seg n
        else: wait up to the segment timeout, polling every 100 ms; then 503
    else:
        # a segment from before this generation: the client's old playlist
        for gen in generations_of(OutputId) sorted by fence descending, gen < current:
            if exists(gen / seg n): serve it
        404
```

`generations_of` is a `read_dir` of the output directory, bounded by cleanup
section 8.5. A segment below `RunStartSegment` was named by a playlist that a
previous fenced owner served, and `temp_file` made it whole, so serving it is
safe. The current generation serves only up to `CompletedSegment`, so a
zombie's uncommitted writes are never visible even inside its own generation.

Cross-pod waits poll: inotify is local to the node that receives the write, so
a reader on another node sees no event and falls back to the existing 100 ms
tick (`manager.rs:44`, `fs_wait.rs:108-112`).

### 5.5 The rejected variant: one served directory, publish by rename

The obvious design is one served directory and `rename(staging/seg-N, served/seg-N)`
after a `WHERE FencingToken` check. It is rejected because the check and the
rename are not atomic together: a process paused between them resumes after
expiry and renames over the successor's segment. The window is small but real,
and no amount of fencing the *update* closes it. Generation-qualified paths plus
a database-resolved read close it by construction: the zombie's rename lands in
a directory nothing reads. Atomic rename is still used, inside a generation
(the temp_file rename) and for the playlist, where a partial file would
otherwise be served.

### 5.6 What fencing does not cover

Fencing is a correctness mechanism against a *stale version of our own code*,
not a security boundary against a malicious process with the same RWX
credentials. A process that deliberately wrote into another generation's
directory could corrupt it; the deployment's trust model (one workload, one
uid, one share) is what excludes that. This is stated so the guarantee is not
overclaimed: the tests cover pause/resume, not malice.

### 5.7 The local registry's role

`TranscodeManagerImpl` keeps its `jobs` registry (`manager.rs:845-848`) and its
per-playlist lock (`hls_stream_manager.rs:259-267`): they serialise and control
*this pod's* ffmpeg (kill, ping, cleaner, wait). The database row is the cluster
truth the read path uses. The registry gains the `(OutputId, FencingToken)` pair
so a lost generation's job can be found and killed locally.

## 6. Placement and capabilities

### 6.1 Capability detection at boot (DT-10)

The existing probe already enumerates the running ffmpeg:
`EncoderValidator` runs `-version`, `-encoders`, `-decoders`, `-filters`,
`-hwaccels` and `-muxers` and builds `FfmpegCapabilities`
(`apps/ferrofin-server/src/bootstrap.rs:676-750`), whose accessors are
`supports_encoder`/`supports_hwaccel`/`supports_filter`
(`crates/ferrofin-mediaencoding/src/encoding_helper/hw/capabilities.rs:195-264`).
VAAPI also has a device probe (`apps/ferrofin-server/src/vaapi_probe.rs:146`,
`:343`).

DT-10 asks that this be recorded per node through an **injectable probe**, so
CI without a GPU can test it. The seam:

```rust
pub trait CapabilityProbe: Send + Sync {
    fn probe(&self) -> TranscodeCapabilities;   // pure data, no ffmpeg in tests
}

pub struct TranscodeCapabilities {
    pub encoders: Vec<String>,      // bounded: the ffmpeg encoder names
    pub hwaccels: Vec<String>,      // bounded: vaapi, qsv, cuda, ...
    pub max_jobs: u32,              // operator setting (section 6.6)
    pub max_hw_jobs: u32,
}
```

The real implementation reads `FfmpegCapabilities`; the fake in tests returns a
scripted set. The set is finite and small, so it can be stored as JSON in one
column.

### 6.2 The instance capability record

`FerrofinInstances` (`postgres-ha-state-design.md:181-198`) gains, in the PR C
expand migration:

```sql
ALTER TABLE "FerrofinInstances" ADD COLUMN "Capabilities" TEXT NOT NULL DEFAULT '{}';
ALTER TABLE "FerrofinInstances" ADD COLUMN "MaxJobs" INTEGER NOT NULL DEFAULT 1;
ALTER TABLE "FerrofinInstances" ADD COLUMN "MaxHwJobs" INTEGER NOT NULL DEFAULT 0;
```

`Role` is the HA design's column (`postgres-ha-state-design.md:184-192`) and
placement already filters on it. `Capabilities` is written once at boot and
never changes; heartbeats update only presence. A node that reports no encoder
for a codec is never chosen for it.

### 6.3 Load

Load is derived from the jobs table, not from a pod's self-report:

```sql
SELECT COUNT(*) FROM "FerrofinTranscodeJobs"
 WHERE "OwnerInstanceId" = ? AND "State" IN ('starting', 'running', 'handoff')
   AND "LeaseExpiresAtMs" > <now>
```

The `Owner` index serves it. A second count restricts to rows that encode
(`"Encodes" = 1`, set at placement from `EncodingJobInfo::encodes_any_stream()`,
the same predicate `RegisteredJob::holds_transcode_slot` counts,
`manager.rs:743-751`); a copy/remux does not hold a slot. The instance row's
`MaxJobs`/`MaxHwJobs` cap the counts. A self-reported active count is
deliberately not used: it is stale exactly when a pod is dying.

### 6.4 The scheduler (DT-04)

A pure function, no I/O:

```rust
pub fn order_candidates(
    need: &TranscodeNeed,                 // output codec, encoder kind, encodes?, live stream?, user
    nodes: &[NodeCapacity],               // instance id, capabilities, max jobs, active, active hw, role
    tie_break_seed: &str,                 // the OutputId
) -> Vec<InstanceId>;
```

Algorithm:

1. **Hard filter.** Drop a node whose role is not `serving`, whose instance
   heartbeat is expired, or which cannot run the encoder this job needs. The
   encoder is computed exactly as the planner computes it,
   `hw::encoder::video_encoder(codec, capabilities, hw_type, video_type, enabled)`
   (`crates/ferrofin-mediaencoding/src/encoding_helper/hw/encoder.rs:129-177`),
   with the node's own `FfmpegCapabilities` and the configured accelerator, and
   the result must be in the node's `encoders` - the software encoder included.
   The accelerator is also only ever a ported one (`nvenc`, `vaapi`, `qsv`,
   `planner.rs:356-380`); a node advertising `amf` is not placed as hardware. A
   node is never chosen without the codec.
   Whether the chosen encoder is a hardware one (`_qsv`, `_vaapi`, `_nvenc`)
   decides the hardware score below: this is how a QSV-capable N100 is
   recognised without a separate "has GPU" flag.
2. **Score.**
   - encodes and the node can encode in hardware (QSV/VAAPI/NVENC for the
     output codec): `+100`;
   - free encode slots (`max_jobs - active`): `+10` each, capped;
   - free hardware slots: `+20` each when the job encodes;
   - is the pod that already owns the live stream (Live TV): `+1000` (a hard
     affinity in practice);
   - a copy/remux job: no hardware bonus, only free slots.
3. **Tie-break** is total and deterministic: score descending, then active
   jobs ascending, then `InstanceId` ascending (lexicographic). Same inputs,
   same order on every pod, which is what makes the racing pods compute the
   same first candidate.

The N100 example: a node advertises `h264_qsv`, `hevc_qsv`, `av1_qsv` and
`qsv`; a 4K HEVC -> H.264 encode scores it `+100` over a software-only node,
and it wins as long as it has a free slot. Once its `max_jobs` is reached it is
filtered out by capacity and the next node runs the job in software - the job
is never refused while some node can run it, and never placed on a node whose
encoder list lacks `h264_qsv`. A copy job ignores the GPU and picks the least
loaded node, so the N100 is not wasted on remuxes.

Tests are `rstest` cases over fake capability sets (the pattern of
`planner.rs`'s encoder tests, e.g. `:8973-9047`).

### 6.5 Assignment: how the chosen node starts the job

The requesting pod computes the order but must not run ffmpeg on another node.
The row is the mailbox, consistent with the bus being a wake-up:

1. Under the advisory lock, the requester writes the acquire with
   `OwnerInstanceId = <first candidate>` and a short assignment TTL (10 s).
   `State = 'starting'`, `ProcessId = NULL`.
2. It stores the planning input in `RequestJson`, an explicit allowlist
   projection of `HlsStreamRequest` (`crates/ferrofin-traits/src/media_encoding.rs:648-665`):
   item, media source, live stream, play session, device, user, container,
   codecs, bitrates, stream indices, subtitle index/method, start ticks, max
   dimensions, copy flags. The raw `query_string` is never stored, and a canary
   test proves no token reaches the row (Q-04).
3. It publishes a `transcode` bus message (topic `transcode`, key `OutputId`,
   `postgres-ha-state-design.md:141-144`) and waits by polling the resolved
   generation (bounded, e.g. 60 s).
4. The candidate's worker (bus consumer or a 1 s poll of
   `WHERE OwnerInstanceId = me AND State = 'starting'`) reads `RequestJson`,
   plans, spawns ffmpeg, sets `ProcessId`, `State = 'running'` under the fence,
   and heartbeats.
5. If the candidate does not start within the assignment TTL, the lease expires
   and the requester (or the sweep) re-acquires with the next candidate,
   `Fence + 1`.

The alternative - the requester forwards the request to the candidate over an
internal HTTP endpoint - avoids `RequestJson` but adds an internal API with its
own authentication and a second failure mode. The row is preferred; it also
survives the requester dying.

A Live TV transcode is constrained to the pod that owns the live stream
session/tuner (`postgres-ha-state-design.md:269-287`, `:493-526`): the hard
affinity above. If that pod is dead, the live stream is re-homed first.

### 6.6 Admission and cluster-wide limits

`TranscodeLimits` (`server`, `per_user`, `crates/ferrofin-mediaencoding/src/transcoding/limits.rs:18-40`,
used at `manager.rs:857-859`, `:904-914`) are per process today. In HA the
per-user and server caps are counts over the jobs table taken under the same
`pg_advisory_xact_lock` as the session admission
(`postgres-ha-state-design.md:259-262`), so two pods cannot exceed them
together. The per-node cap stays the local `MaxJobs` in placement. A refused
job is a typed rejection with `Retry-After`, not a spawn.

## 7. Serving

### 7.1 What is served

For one output: the playlist (`{OutputId}.m3u8`), the fMP4 init
(`{OutputId}-1.mp4`, `hls_stream_manager.rs:1630-1635`), and the segments
(`{OutputId}{n}.{ext}`, `manager.rs:2531-2540`). All are files on the share; the
handler streams them (`crates/ferrofin-api/src/handlers/hls.rs:706-733`).

### 7.2 Routing options

- **S1 - stateless reads from the share (chosen).** Any pod resolves the
  generation from the row and serves the file from RWX. Pros: no affinity, any
  pod answers, a pod death is invisible to the client, and it matches the HA
  design's plain Service (`postgres-ha-state-design.md:968-977`,
  `charts/ferrofin/values.yaml:85-89`). Cons: every read crosses the network
  share; the transcode-tree ownership walk on each request
  (`traits/system.rs:287-304`, `hls_stream_manager.rs:575`) is metadata-heavy on
  NFS; inotify does not cross nodes.
- **S2 - session-affinity load balancer.** `service.sessionAffinity: ClientIP`
  or an ingress cookie. Pros: a client tends to meet the owner, so local
  inotify and (if the cache were local) local reads work. Cons: native HLS
  clients send no cookie, and `ClientIP` is coarse behind NAT; it defeats
  spreading and does not survive the owner's death anyway; the WebSocket and
  HLS requests may hash differently. Rejected as the basis, usable as an
  optimisation.
- **S3 - proxy to the owner.** B forwards the segment request to A over the pod
  network. Pros: exact owner-local view. Cons: a new internal API and its
  authentication, an extra hop and double bandwidth, A is a single point for
  the output, and B still cannot serve the client's old segments if A is gone
  (they are on the share). It is the fallback when the RWX read path fails the
  performance gate (section 10.5), not the default.

The choice is S1; S2 is an optional tuning knob and S3 is the gate's fallback.

### 7.3 Cross-node visibility and the inotify gap

`Fswaiter` watches the directory with inotify and falls back to a 100 ms tick
(`fs_wait.rs:108-112`, `manager.rs:44`). On a local directory (today, and the
test harness) the event is immediate; across nodes on NFS/CephFS the reader
usually gets no event for a writer on another node and pays the tick. That is
acceptable (100 ms), but it must be measured (section 10), and the wait is
bounded by the segment timeout, after which the request is a 503 with
`Retry-After` so the client retries rather than skip-walking.

Attribute-cache staleness is the related trap: a reader on another node can
briefly miss a just-created file on NFS. The budget and the mount options
(section 10.6) own that; the wait loop tolerates it because it polls.

### 7.4 Containment

Every path is built from the row's `StagingDir` and the segment index, and then
checked to be inside the transcode root, as today
(`hls_stream_manager.rs:1108-1139`). The segment index is parsed as an integer
(`hls.rs:920-924`), so a client cannot name a path. A test sends `..`, an
absolute path and a symlink escape and expects the existing
`invalid_input` refusal (DT-05, Q-05).

## 8. Failover

### 8.1 Detection

The job lease is the failure detector: `LeaseExpiresAtMs < now_ms()`. The
instance heartbeat (`postgres-ha-state-design.md:181-198`) is a hint for
diagnostics and for excluding dead nodes from placement, not the authority - a
pod can lose the database briefly and come back, and only the lease says who may
publish. No gossip, no peer pings.

### 8.2 Takeover

On a segment request for `n > CompletedSegment`, or from the sweep under the
`sweep:transcodes` lease (`postgres-ha-state-design.md:393-433`):

1. Take `pg_advisory_xact_lock` on the id.
2. Re-read the row; if the lease is still valid, attach and stop.
3. Run the acquire (section 4.3): `Fence + 1`, `RunStartSegment =
   CompletedSegment + 1`, a new `StagingDir`, `State = 'starting'`.
4. Place it (section 6.4) and let the assigned pod start ffmpeg at
   `RunStartSegment` (or at the requested `n` when the request is a seek far
   ahead, the existing wait-or-restart rule, `hls_stream_manager.rs:631-696`).
5. The new owner publishes its playlist with `#EXT-X-DISCONTINUITY` before the
   first new segment (the encoder restarted; the fMP4 init changed at
   `hls_stream_manager.rs:798-802`), so the client resets its decoder and
   re-reads `#EXT-X-MAP`.

### 8.3 Resume from the last complete segment

The successor starts at `CompletedSegment + 1` (or `HandoffSegment + 1`), and
the planner's segment plan emits `-ss <that segment's ticks>` and
`-start_number N+1` (the existing seek path, `hls_stream_manager.rs:542-552`;
the argument at `planner.rs:2615-2624`; read back at `manager.rs:557-565`,
`:1385`). It never starts at 0, so it never rewrites a number a client may
still fetch (D4).

The completion marker is the fenced DB commit (section 5.3). A takeover never
uses a final-named file above that marker in the old generation as its resume
point. The read path may still serve such a file if a client names it from an
old playlist, which is safe because ffmpeg exposes only whole segments under
their final names (section 5.4). A `.tmp` from a dead ffmpeg is swept.

### 8.4 The client-visible gap

The client can keep fetching the old playlist's segments from the share while
the new owner starts, so the gap it feels is the time from the last advertised
segment to the first new one:

```
gap <= lease_ttl + takeover_overhead + first_segment_time
     =   10 s     +    ~1 s           +   ~2.4 s (single-node today,
                                             manager.rs:1597-1598; RWX may be more)
```

The 10 s job TTL (3 s heartbeat) is deliberately shorter than the 60 s generic
lease; a longer TTL is a longer stall. The sweep can also pre-acquire on expiry
(1 s period) instead of waiting for a client request, removing the request
latency from the gap. The budget is `<= 2 x segment duration` (20 s at 10 s
segments) and the test measures the real value; hls.js buffers enough for it,
but the number is the requirement, not the assumption.

### 8.5 Cleanup of orphan segments (DT-08)

Sweep under `sweep:transcodes`, fence-aware:

1. **Never** delete the current generation (the row's `StagingDir`), nor any
   generation with `fence >= row.FencingToken`.
2. On takeover, the new owner prunes old generations down to the client window
   (the segment retention setting plus a margin, using the old generation's
   final index). The existing cleaner's index logic
   (`segment_cleaner.rs:189-260`) is reused with the old generation's paths.
3. A terminal row (`finished`/`failed`) is reaped after `terminal_retention`
   (default 24 h, or the segment retention if longer): delete the output
   directory, then the row. If the directory deletion fails, the row stays.
4. `.tmp` files older than the lease TTL in any generation are removed.
5. If the database is unreachable, delete nothing.

The test ages rows and directories by SQL and by touching files; it asserts a
live generation is untouched, a sealed one past the window is gone, and a
terminal one is reaped.

### 8.6 The progressive (single-file) case

`PlaylistKind::Progressive` writes one growing file
(`hls_stream_manager.rs:117-131`, `planner.rs:1219-1231`). It gets the same
ownership row (`OutputKind = progressive`) but no segment resume: if the owner
dies, the client's HTTP response breaks, it reconnects with a `Range`, and the
new owner starts ffmpeg at that offset. `CompletedSegment` stays -1;
`HandoffSegment` is unused. This is documented so nobody builds segment
failover for a single growing file.

### 8.7 Shared-volume startup semantics and cleanup ownership

With cluster ownership (PostgreSQL) the transcode root is a shared ReadWriteMany
volume: several pods read and write it at once. A server must therefore **not**
clear the directory on boot. The old upstream `DeleteEncodedMediaCache` call in
`TranscodeManager`'s constructor is kept only for SQLite / single-process mode
(`cluster_db: None`), where this process is the sole writer and stale crash
files are unowned. When `cluster_db` is present, `build_media_encoding` skips
the boot clear and logs that existing generations are left to the sweep.

Cleanup ownership on the share belongs to the database fence and the
lease-held sweep (`ha_transcodes`, section 8.5):

- the booting pod does not touch another pod's active generation directory,
  playlist, init or segments;
- `sweep:transcodes` is a database lease; only its holder prunes, and only
  entries the rows fence off - sealed old generations past the client window,
  terminal rows past retention, stale `.tmp` files inside a known output's
  generation directories, or orphan output directories with no row (quarantined
  and renamed under the per-output lock). Unknown files at the transcode root,
  including root-level `.tmp` files, are left untouched;
- a live row's current generation (`fence == row.FencingToken`) is never
  deleted, and every reap/recovery transaction is row-locked/fenced against
  concurrent acquire.

The unit test
`build_media_encoding_with_cluster_ownership_keeps_another_pods_generation`
boots a second server configuration against the same shared root while pod A
owns an active generation and asserts the playlist, segment, init and a foreign
root-level temp file are all untouched, with the ownership row still naming pod
A.

## 9. Shutdown and handoff

### 9.1 The drain sequence

The HA drain (`postgres-ha-state-design.md:858-883`) runs these steps for
transcodes:

1. Role is `Draining`; readiness fails; placement excludes the pod.
2. Stop starting new jobs and stop accepting assignment rows.
3. For each owned job: stop the segment cleaner, let ffmpeg finish the current
   segment (bounded), fsync it, commit `CompletedSegment` under the fence.
4. Commit the handoff transaction (section 9.2).
5. Kill ffmpeg (SIGTERM, then SIGKILL after a short bound), remove the local
   registry entry.
6. Continue with the axum drain (`apps/ferrofin-server/src/lib.rs:936-945`).

The handoff is committed **before** the lease is released (HA-11).

### 9.2 The handoff transaction

Two statements (section 4.3): first the handoff commit - `HandoffSegment =
CompletedSegment`, `State = 'handoff'`, `UpdatedAtMs = now`, still owned - then
the release - `OwnerInstanceId = NULL`, `LeaseExpiresAtMs = 0`. A successor can
acquire immediately after the release (the owner is NULL), with `Fence + 1` and
`RunStartSegment = HandoffSegment + 1`. The old playlist stays served until the
successor publishes, so the client never sees a 404 for a segment already
advertised.

### 9.3 The time budget

`terminationGracePeriodSeconds` must exceed
`preStop sleep + drain + handoff margin`. The HA design's default for HA is
120 s (10 s preStop + 60 s drain + 50 s margin,
`postgres-ha-state-design.md:880-883`); today's deployment template has no
`terminationGracePeriodSeconds` at all
(`charts/ferrofin/templates/deployment.yaml:40-136`), and its probes are
`charts/ferrofin/values.yaml:185-213`. The handoff's own bound is
`min(segment encode time remaining, handoff_budget)`, default 20 s. If the
segment is not finished in the budget, ffmpeg is killed and the handoff uses the
last committed segment: a kill can always shorten the wait, so the drain cannot
wedge on a slow encoder.

### 9.4 Handoff to nobody, and an abandoned handoff

- If the client is gone (no consumer, ping timeout), the owner marks the row
  `finished` instead and lets retention clean it.
- If the database is unreachable, the handoff cannot commit: the drain times
  out, the process exits, and the lease expires for the successor. This is
  allowed - a drain never wedges on the database (`postgres-ha-state-design.md:871-873`).

## 10. RWX performance

### 10.1 The I/O profile

HLS on a share is small-file metadata plus medium sequential writes and
read-after-write from other nodes:

- per segment: `open/write/fsync/rename` of a few MB (10 s of 8-40 Mbps), plus
  `open/read/close` by the client, sometimes twice;
- per request: the transcode-tree ownership walk (a recursive `read_dir` over
  every file of every job, `crates/ferrofin-util/src/directory_path.rs:49-75`,
  `traits/system.rs:287-304`), plus `try_exists` on the segment;
- per job: rolling deletes (`segment_cleaner.rs:219-260`) and generation
  scans;
- per failover: a directory scan of generations.

The bandwidth is modest; the metadata operations and their latency are the
risk, and NFS attribute caching plus the missing cross-node inotify add to it.

### 10.2 What to measure

**Synthetic (fio), on the real mount, from two nodes at once:**

```bash
# sequential write + fsync of segment-sized files
fio --name=segwrite --rw=write --bs=2M --size=2G --fsync=1 --numjobs=4 \
    --directory="$RWX" --output-format=json
# metadata churn: create/rename/unlink of small files
fio --name=meta --rw=write --bs=4k --size=256M --nrfiles=2000 \
    --file_service_type=random --directory="$RWX" --output-format=json
# read latency after write
fio --name=readback --rw=read --bs=2M --size=2G --numjobs=4 \
    --directory="$RWX" --output-format=json
```

Record p50/p95/p99 latency, IOPS and MB/s per node and in aggregate.

**Real HLS, three server processes on one PostgreSQL against the share:**

1. **First-frame latency (TTFF):** from the first playlist request to the first
   segment body, for 1080p H.264 and 4K HEVC sources, N = 20, median and p95.
2. **Publish-to-readable:** the owner's fenced commit time to a reader on
   another node successfully reading the segment (the cross-node inotify gap
   shows up here).
3. **Seek latency:** request a segment far ahead, measure to its body.
4. **Failover gap:** `SIGKILL` the owner at segment N, measure the client-visible
   gap (section 8.4).
5. **Sustained load:** four concurrent transcodes on three nodes; count client
   stalls (playlist fetches that return 503 or wait past the timeout).

### 10.3 The budget (proposed; the owner sets the final numbers)

| Cell | Proposed budget | Why |
|---|---|---|
| publish-to-readable p95 | <= 500 ms | one segment duration is 10 s; a longer delay eats the client buffer |
| TTFF p95, 1080p | <= 5 s | today's single-node first segment is ~2.4 s (`manager.rs:1597-1598`); RWX gets headroom |
| TTFF p95, 4K HEVC | <= 10 s | more data, same metadata |
| seek p95 | <= 3 s | a seek restarts the encoder; the client shows a spinner |
| failover gap | <= 2 x segment duration | section 8.4 |
| sustained writes | >= 3x the stream bitrate per job, aggregate >= 60 MB/s for 4 jobs | burst headroom |
| metadata op p95 / p99 | <= 20 ms / 100 ms | the tree walk on every request |

These are proposals (owner decision O-7); the gate records the measured values
and `gates/rwx-perf/budget.toml` is the decision.

### 10.4 The gate

`gates/rwx-perf/run.sh` (manual, Q-10): takes a mounted RWX path
(`FERROFIN_RWX_DIR`), runs the fio profiles, boots three servers on one
PostgreSQL with the transcode cache on the share, runs the scripted playback,
and writes `report.md` plus a JSON record with pass/fail per cell. It is not a
CI gate: it needs a real RWX class and ffmpeg. The harness's own shell tests run
in CI without a share.

### 10.5 The fallback if the gate fails

Local scratch (`emptyDir`) for encoding plus a bounded handoff ring on RWX:

- ffmpeg writes segments locally (fast, inotify works).
- Every published segment is also copied to
  `{rwx}/{OutputId}/gen-{fence}/{n}` for the last K segments (K = the client
  window + 2), with the playlist, init and completion marker. The copy is
  asynchronous; the marker commits only after both copies are durable.
- Serving: a client asking for a segment in the ring gets it from RWX; an older
  one is proxied to the owner (S3) or 404s after the ring passed.
- Failover resumes from the ring's last marker; the successor copies the ring
  to its own scratch before starting.
- Trade-off: fewer RWX writes (K small), but the proxy path and the ring copy
  add code and the failover can lose a segment the ring had already dropped.
  The gate chooses between S1 and this; it is not chosen now.

### 10.6 Operational notes

- Mount options matter: `noatime`, and a short attribute cache
  (`actimeo=1` on NFS) trades metadata traffic for read-after-write freshness.
  The gate should record them.
- The tree ownership walk cost grows with the total files on the share. The
  cleanup policy (section 8.5) keeps the tree bounded; if the gate shows the
  walk dominating, the fix is a per-output marker check (the root marker is
  checked once) - a code change in `directory_path.rs`, measured by the gate,
  not assumed now.
- Do not put the PostgreSQL data directory on the RWX share: the database is
  external (`postgres-ha-distributed.md:334-338`).

## 11. Metrics and dashboard (DT-11)

Following `docs/conventions/METRICS.md`: `ferrofin_` prefix, base units,
bounded labels, no ids, recorded through the global OTel meter, installed once
by the composition root. Per-node values are per-process; the Prometheus
target labels (`pod`, `instance`) aggregate them, so no app label carries an
instance.

| Metric | Type | Labels (bounded) | Meaning |
|---|---|---|---|
| `ferrofin_transcode_jobs` | observable gauge | `state` = `starting\|running\|handoff` | jobs owned by this pod |
| `ferrofin_transcode_jobs_total` | counter | `result` = `started\|finished\|failed` | job outcomes |
| `ferrofin_transcode_job_start_seconds` | histogram | `placement` = `local\|remote`, `accelerator` = `none\|vaapi\|qsv\|nvenc` | acquire to first segment |
| `ferrofin_transcode_segment_publish_seconds` | histogram | none | segment close to fenced commit |
| `ferrofin_transcode_failover_total` | counter | `reason` = `lease_expired\|handoff\|shutdown` | takeovers |
| `ferrofin_transcode_takeover_gap_seconds` | histogram | none | lease expiry to first new segment |
| `ferrofin_transcode_lease_lost_total` | counter | none | zero-row renew/commit |
| `ferrofin_transcode_rejected_total` | counter | `reason` = `no_capable_node\|at_capacity\|draining\|hash_mismatch` | refusals |
| `ferrofin_transcode_queue_depth` | observable gauge | none | rows assigned but not running |
| `ferrofin_transcode_gpu_busy` | observable gauge | `accelerator` = `none\|vaapi\|qsv\|nvenc` | 0/1 per pod |

Every counter's label combinations are seeded at 0 at install, so a restart
does not hide the first event. The dashboard is
`contrib/metrics/grafana-transcode.json` (with the byte-equal chart copy in
`charts/ferrofin/dashboards/`): jobs by state, starts by placement and
accelerator, publish and start latency heatmaps, failover rate and gap, lease
lost, rejections, GPU busy per pod. The existing dashboard test
(`apps/ferrofin-server/tests/dashboards.rs:1-20`) lints every queried name and
label against the modules' `METRIC_NAMES`, so the dashboard cannot chart a
metric that does not exist.

## 12. Test plan

### 12.1 Harness

`apps/ferrofin-server/tests/dt_harness/mod.rs` (the repo's
`tests/<name>/mod.rs` convention), following the HA harness
(`postgres-ha-state-design.md:1004-1028`):

- three real `ferrofin-server` processes (`env!("CARGO_BIN_EXE_ferrofin-server")`),
  each its own data dir, port and instance id, one shared PostgreSQL
  (`FERROFIN_PG_URL`), one shared transcode directory standing in for the RWX
  volume;
- readiness by polling, never sleeping;
- time injected by SQL (`UPDATE ... SET "LeaseExpiresAtMs" = now - 1`), not by
  waiting for TTLs;
- fault injection: `SIGKILL`, `SIGSTOP`/`SIGCONT`, `pg_terminate_backend`;
- a fake encoder for the default run: a small executable named as ffmpeg that
  parses `-hls_segment_filename`, writes N segments at a scripted pace, honours
  SIGTERM and records its pid; `pgrep` counts instances. Real-ffmpeg variants are
  `#[ignore]`d, as the existing ffmpeg tests are;
- the environment gate: skip with a message unless `FERROFIN_PG_URL` is set, so
  the default run is green without PostgreSQL.

### 12.2 Requirement matrix

`unit` = plain nextest; `multi` = the three-process harness; `gate` = a shell or
manual gate (Q-10).

| ID | Design point | Concrete proof | Kind |
|---|---|---|---|
| DT-01 | job row with owner, lease, heartbeat, fence; unique active owner; monotonic fence | `dt_01_job_lease_and_fence_are_monotonic`: acquire, renew, release, re-acquire; fence strictly increases; a second acquire while valid returns no row; schema test pins the columns and indexes | unit (real PG) |
| DT-02 | single publisher; staging + atomic publish; two races | `dt_02_simultaneous_start_runs_one_publisher`: two processes request the same segment; one row, one encoder (`pgrep`), one playlist. `dt_02_lease_expiry_race_keeps_one_visible_playlist`: A spawns, `SIGSTOP`, inject expiry, B takes over, `SIGCONT` A; the served playlist is monotonic, no segment is corrupt (each decoded by ffprobe in the ignored variant), A's commit is rejected | multi |
| DT-03 | fence at every publish | `dt_03_stale_owner_commit_is_rejected`: A owns, B takes over, A's fenced UPDATE affects 0 rows and its segment is removed | unit + multi |
| DT-04 | capacity, codec, max, deterministic tie-break | `dt_04_placement_orders_candidates` (`rstest` cases: codec filter, hardware preference, capacity, tie-break by instance id, N100 preferred, copy ignores GPU) | unit |
| DT-05 | any pod serves from the share; traversal refused | `dt_05_any_pod_serves_playlist_init_and_segment`: A owns, B serves all three; `dt_05_segment_path_traversal_is_refused`: `..`, absolute, symlink escape -> `invalid_input` | multi |
| DT-06 | resume at N+1 from a marker; monotonic; bounded gap | `dt_06_failover_resumes_at_the_next_segment`: `SIGKILL` the owner after segment N; poll the playlist until N+1; assert no gap/duplicate and the measured gap <= the budget | multi |
| DT-07 | retry state machine | `dt_07_retry_state_machine`: `starting`+no process -> retry acquires; `running`+expired -> no retry, takeover only; `handoff` -> immediate acquire | unit |
| DT-08 | fence-aware cleanup | `dt_08_cleanup_is_fence_aware`: a live generation survives; a sealed one past the window is pruned; a terminal one is reaped; nothing is deleted without the DB | unit + multi |
| DT-09 | attach by output id; stable hash | `dt_09_second_identical_request_attaches`: same URL twice -> one row, one encoder, same playlist. `dt_09_output_id_matches_golden_values`: fixed requests -> fixed hex ids, pinned with the hash version | multi + unit |
| DT-10 | injectable capability probe | `dt_10_capabilities_come_from_the_injected_probe`: the fake probe's set is what placement sees; the real probe type is the only ffmpeg reader | unit |
| DT-11 | per-node metrics; dashboard lint | `dt_11_transcode_metrics_render`: each name in `METRIC_NAMES` appears in the exposition with bounded labels; the dashboards test passes with the new dashboard | unit |
| DT-12 | first-frame latency budget | `gates/rwx-perf` (manual, release) records TTFF; the requirement file carries a gate comment | gate |
| DT-13 | handoff within grace | `dt_13_sigterm_hands_off_before_releasing` (`#[ignore]`, ffmpeg): active job, `SIGTERM`, poll the row: `handoff` with `HandoffSegment` committed *before* `OwnerInstanceId` clears; a successor starts at N+1; exit 0 within grace | multi, ignored |
| DT-14 | RWX throughput and seek latency | `gates/rwx-perf/run.sh` against the budget file | gate |
| DT-15 | pinned, versioned hash | `dt_15_output_hash_is_versioned_and_stable`: golden values; a row with another `HashVersion` is never attached to | unit |

DT-12 and DT-14 are gates, so the requirements file records them in a comment
as the HA design does for HA-12/HA-13
(`postgres-ha-state-design.md:1057-1059`); the rest are nextest proofs.

### 12.3 Where they run

- Per PR: the DT suite in the backend-matrix job (PostgreSQL service) with
  `FERROFIN_PG_URL`; the unit tests without it.
- Nightly: the rolling-update gate extended with an active HLS client
  (`postgres-ha-state-design.md:1048`), `gates/rwx-perf` where a real RWX class
  exists.
- Manual: DT-12/DT-14 and the soak.

## 13. Implementation phases

Each phase is its own pull request, merges alone, and leaves the existing gates
green. Until phase 3 the chart still runs one replica, so every phase is also
correct as one process.

**Phase 1 - identity and ownership (DT-01, DT-03, DT-15).**
Pin the hash (version constant, frozen implementation, golden tests); add the
PR C columns and indexes; the job repository (acquire/renew/release/fenced
commit); the local manager registers its job under `OutputId` with owner = self
and checks the fence before every commit. Still one pod: the local registry
remains the controller. Exit: DT-01/03/15 green, hash golden values.

**Phase 2 - capabilities and placement (DT-04, DT-10).**
The `CapabilityProbe` seam and the fake; capability columns on
`FerrofinInstances`; the pure scheduler with `rstest` cases; runtime always
picks self while there is one replica. Exit: DT-04/10 green.

**Phase 3 - shared serving and single publisher (DT-02, DT-05, DT-09).**
Generation directories, the database-resolved read path, staging + fenced
commit, attach. The first phase where two pods can serve one output. Exit:
DT-02/05/09 green with the fake encoder.

**Phase 4 - failover, retry and cleanup (DT-06, DT-07, DT-08).**
Takeover, `-start_number` resume, the discontinuity, the gap measurement, the
sweep and the fence-aware cleanup. Exit: DT-06/07/08 green.

**Phase 5 - handoff and drain (DT-13).**
The handoff transaction in the SIGTERM drain, the grace budget, the
rolling-update gate extension. Exit: DT-13 green (ignored run with ffmpeg), the
rolling-update gate passing.

**Phase 6 - metrics and dashboard (DT-11).**
The instruments, the seeded label sets, the dashboard and its chart copy.
Exit: DT-11 green.

**Phase 7 - performance and validation (DT-12, DT-14).**
`gates/rwx-perf`, the budget file, the TTFF/seek/failover records, the fallback
decision if the gate fails, the validation record (Q-08) and the docs (Q-07).

Phases 1-2 ship on SQLite unchanged (the tables exist, the runtime is gated,
I7). Phase 3 is where the RWX share becomes required for serving; phases 4-5 add
the failure paths; 6-7 are observability and proof.

## 14. Risks and owner decisions

- **O-7 The RWX budget numbers** (section 10.3): proposed, not decided.
- **O-8 The placement model**: the assignment row with `RequestJson` (chosen)
  versus local-first with refusals versus an internal proxy. The row is more
  code but the only one that can prefer the N100 from a request that landed
  elsewhere.
- **O-9 Per-node max jobs**: default `max(1, physical cores / 2)` for encodes,
  overridable; hardware nodes may want a separate `max_hw_jobs`.
- **O-10 The read-resolution rule**: DB-resolved generation scanning (chosen)
  versus a served directory with renames (rejected, section 5.5).
- **O-11 Job lease TTL**: 10 s (3 s heartbeat) is chosen for the failover gap;
  it is shorter than the 60 s generic lease and must be justified against
  flapping pods.
- **O-12 Retention**: terminal 24 h, old generations the client window + margin.
- **O-13 The pinned hash algorithm**: reimplement SipHash-1-3 with fixed keys to
  keep today's values, or switch to a new algorithm with a version bump and a
  one-time cache invalidation. Keeping the values is friendlier; a fresh
  algorithm is easier to pin.
- **O-14 A node without ffmpeg** reports no encoders and is never placed for an
  encode; it may still serve files.
- **The cross-node inotify gap**: it is inherent to NFS-style shares; the wait
  loop polls, and the budget measures it.
- **The transcode-tree ownership walk** on every request
  (`traits/system.rs:287-304`) is the least obvious RWX cost; the gate decides
  whether it needs the per-output marker optimisation.
- **RequestJson**: storing a projection of the request in the row is new
  durable state; the allowlist and the canary test (Q-04) are its guard.
- **Owner acceptance**: the whole PR C changes the deployment model, and the
  owner has not accepted the HA or DT design yet
  (`postgres-ha-distributed.md:421-425`).
