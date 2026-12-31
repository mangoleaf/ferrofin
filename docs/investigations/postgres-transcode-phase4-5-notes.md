# Distributed transcode phases 4-5 notes (DT-06/07/08/13)

Decisions taken while porting design phases 4-5 of
`design/distributed-transcode:docs/investigations/postgres-transcode-design.md`
onto the approved phase 1-3 slice (migrations 0071-0075).

- **Retry state machine (DT-07).** `ferrofin_db::cluster_transcodes::retry_decision`
  is the design's section 4.4 table as one pure function: a live lease
  attaches, `starting` without `ProcessId` may be retried, a `running` row (or
  any row with a process) expired is a takeover, `handoff` resumes at
  `HandoffSegment + 1`, and terminal rows serve until retention. The runtime
  logs this classification when claiming; DT-07's no-retry-after-start rule is
  enforced by `acquire`'s fence/`ProcessId` semantics (a takeover is always a
  new generation) rather than by a separate runtime branch. `acquire` remains
  the single fenced upsert: it bumps the fence, clears `ProcessId` and
  `HandoffSegment`, keeps `RunStartSegment = CompletedSegment + 1`, and counts
  `Attempt`; a takeover is therefore always a new generation, never a rewrite
  of an existing one. `abandon` gives a row back without moving its cursor.
  The existing `reap_expired` marks expired rows failed and frees them; the
  next request still takes over at `CompletedSegment + 1`. A `handoff` row is
  not live even while the old owner's short lease is still valid, and
  `acquire` takes it immediately at `HandoffSegment + 1`. `acquire` refuses a
  `reaping` row (both the pre-check and the post-`acquire` `None` re-read),
  so terminal cleanup never races a new generation or returns a spurious
  attach.
- **Takeover on request (DT-06).** `TranscodeOwnership::current_live` judges
  liveness on the database clock. The HLS read/start path now treats a lease
  that expired, a handoff, a release or a terminal row as takeover-able: a
  far seek on a live foreign owner stays typed `Busy`, while an expired owner
  is taken over by the normal claim; a stale local attached entry is detached
  immediately on expiry or generation replacement instead of waiting out its
  timeout. The successor is planned at the effective takeover floor
  (`max(RunStartSegment, CompletedSegment + 1)` for a non-live row; a handoff
  row has `CompletedSegment == HandoffSegment`) for read-ahead requests, and
  at the requested segment for a far seek past `SEGMENT_WAIT_GAP` (the
  existing wait-or-restart rule). The fMP4 init resume offset and the event
  playlist takeover plan use that same floor, so a gen-1 handoff/expiry with
  old `RunStartSegment = 0` plans at N+1 instead of failing through `abandon`.
  When segment lengths cannot be computed (live streams with unknown runtime
  `run_time_ticks == 0`), `resume_segment` derives the floor segment's seek
  time from the configured segment length instead of returning `(0, 0)`, so
  the live playlist takeover never falls back to segment 0 or loops bumping
  fence/attempt.
  The stale-segment floor is `max(RunStartSegment, CompletedSegment + 1)`: a
  missing stale segment before or after takeover is a 404 without mutating the
  row. A takeover live playlist serves one synthetic `#EXT-X-DISCONTINUITY`
  before its first segment (never written to the file, so it is not doubled);
  its boundary is recomputed from the served row after any takeover start. A
  start whose explicit `-start_number` is below the claimed row's floor gives
  the row back through `abandon` and asks the caller to retry.
- **Cross-pod activity and idle reaping (DT-08).** Migration 0076 adds
  `FerrofinTranscodeActivity` `(OutputId, InstanceId)` with `ActiveRequests`
  and `LastActivityAtMs` on the database clock (composite primary key, no
  index needed; additive, schema compatibility stays 1). Every read served
  from the share touches the reader's activity row; the manager's controls
  loop syncs each local (owned or attached) entry's active-request count with
  its true activity age, so a stale idle job does not look freshly consumed.
  An active consumer's own sync refreshes its stamp; a dead pod's leftover
  `ActiveRequests > 0` ages out with its stamp and is ignored once older than
  the job's ping timeout (the windowed cluster query only counts active
  requests with a fresh stamp). Activity stamps never move backwards. The
  owner-side idle reaper is re-enabled on PostgreSQL: it reaps only when the
  local consumer count is zero, the windowed cluster active count is zero and
  the newest activity across all pods is past the job's ping timeout; a
  database read failure fails closed (no reap). Legacy init/segment reads
  touch activity under the resolved canonical output id, only after the file
  exists.
- **Fence-aware cleanup (DT-08).** `ferrofin_core::ha_transcodes::sweep_transcodes`
  runs under the `sweep:transcodes` HA lease with renewal, exposed as
  `sweep_generations` for tests/direct callers. It reads every row on the
  reader pool and drops that connection before the filesystem walk; writer
  connections are held only for short claim/rename/delete transactions. A
  lost lease (`HeldLease::lost` or `still_owned` in each claiming transaction)
  stops deletion; the lease is also re-checked through `still_owned` before
  each row/directory pass rather than relying only on the renewal task's
  in-memory flag. The sweep and `claim_inner`/`acquire` take a per-output
  advisory lock (PostgreSQL `pg_advisory_xact_lock`; SQLite's `BEGIN
  IMMEDIATE` writer serialises) covering check, state transition and rename.
  A terminal row is moved to `State = 'reaping'` **before** its tree is
  renamed to a hidden `.reaping-*` quarantine path in the same writer
  transaction, deleted outside the transaction, and the row deleted only if
  it is still the same `(fence, attempt)`; a failed removal renames the tree
  back and restores the terminal state without updating `UpdatedAtMs`, so the
  next sweep retries immediately. Orphan directories use the same per-output
  lock plus check-and-rename transaction. Hidden quarantine trees left by a
  crash are removed by the next sweep (and a `reaping` row whose original path
  is gone is finished/deleted). The live current generation is never pruned:
  early segments of a fast-encoded long VOD stay until the row is terminal,
  avoiding wall-clock deletion of segments a client still needs. Sealed old
  generations are pruned by index against the configured client window
  (`enable_segment_deletion` gates this; window segments derived from the old
  playlist's `#EXTINF` average with a 6 s fallback), and emptied sealed
  directories are removed; terminal trees reap after `max(24 h, segment
  retention)`. The server threads `options.segment_keep_seconds` and
  `enable_segment_deletion` into the sweep; the local rolling segment cleaner
  stays disabled on PostgreSQL because cross-pod served-frontier retention is
  not tracked, and the shared sweep owns sealed-generation/terminal cleanup.
  `.tmp` retention is 60 s (design names the 10 s job lease; the longer value
  is a deliberate conservative margin for slow network writes).
- **Shutdown and handoff (DT-13).** The existing drain order is preserved and
  now asserted through the successor: local ffmpeg stops before ownership is
  released, the last committed segment is flushed, `DrainCoordinator` commits
  `State = 'handoff'`, `HandoffSegment` and `CompletedSegment` while still
  owned and only then releases; the successor acquires immediately with
  fence + 1 at `HandoffSegment + 1`. The ignored real-ffmpeg rolling gate test
  now also asserts the handoff boundary and acquires the handed-off row as a
  successor. The multi-process harness drives SIGTERM through the real
  `DrainCoordinator::hand_off_transcodes` transaction and asserts the successor
  resumes at `HandoffSegment + 1`; the real server SIGTERM with ffmpeg remains
  the `#[ignore]`d `ha_lifecycle` gate test rather than part of the default
  SQLite/PG suite.
- **Tests.** SQLite and PostgreSQL regressions cover `retry_decision`, retry
  vs takeover vs handoff rows, activity aggregation/prune/windowed stale
  counts, the fence-aware sweep under its lease, lease loss, database
  unreachability, removal-failure restore, and the terminal-reap/acquire race.
  The HLS suite proves request takeover at N+1, expired and handoff event
  playlist takeover at the effective floor (including unknown-runtime live
  takeover without a fence/attempt loop), stale-segment 404 without row
  mutation, stale attached-entry detach, discontinuity insertion, resume-floor
  planning and correct legacy activity output ids. Sweep tests cover long-VOD
  current-generation retention, `enable_segment_deletion = false`, index-window
  pruning of sealed generations, quarantine crash cleanup, concurrent
  terminal/orphan reap vs acquire, and lease loss. A real multi-process
  harness (`crates/ferrofin-mediaencoding/tests/dt_failover.rs`) re-executes
  the test binary as pods against one disposable PostgreSQL and shared
  directory: SIGKILL failover (resume at N+1, contiguous unrewritten
  generations, measured ownership-layer spawn latency), SIGSTOP/SIGCONT zombie
  commit rejection, and SIGTERM handoff through `DrainCoordinator` with
  successor resume.
- **Migrations.** `0076_transcode_activity.sql` is the only new migration, in
  both chains, with pinned checksums and the regenerated PostgreSQL statement
  snapshot; the export loss report has a table note for the new table.

## Stage 3 close-out: remote placement, cluster admission and progressive isolation

- **Remote placement assignment (DT-04 / design 6.5).** Migration 0077 adds
  the nullable, additive `FerrofinTranscodeJobs.RequestJson` and
  `LastOwnerInstanceId` columns (`TEXT` / `TEXT COLLATE "C"` on PostgreSQL),
  in both chains. `TranscodeOwnership::claim_with_admission` computes the same
  deterministic `order_candidates` snapshot. When this pod cannot start (no
  encoder, no free slot, draining, or its hardware slots full) it acquires the
  row with `OwnerInstanceId = <first other candidate>`, a 10 s assignment TTL,
  `State = 'starting'`, `ProcessId = NULL`, the allowlist
  `TranscodeAssignmentRequest` JSON in `RequestJson`, and already names the
  `gen-{fence}` generation paths. A `transcode` bus message is published in
  the same transaction, but **no bus wake-up consumer is wired yet**: the
  chosen pod's worker (`process_pending_assignments_once` /
  `run_assignment_worker`) is driven solely by its 1 s poll of the durable
  mailbox. `RemoteHlsRequest` is an explicit allowlist: the raw `query_string`
  is never stored, `api_key`/opened live-stream handles are dropped, and the
  planner inputs that matter are preserved as `requested_url` (path only) and
  parsed allowlisted per-codec `stream_options` (`h264-profile`,
  `h264-level`, `aac-profile`, `hevc-rangetype`, …); the canary test proves
  token-looking query keys/values cannot enter the row. The worker renews an
  **unclaimed** assignment lease while planning/resource opening (`RequestJson
  IS NOT NULL`, `starting`, `ProcessId IS NULL`, bounded to the 60 s response
  window, via a `Weak` manager and an abort-on-drop guard so cancellation cannot
  leak a renewing task), then adopts it once through
  `cluster_transcodes::adopt_assignment` (clears `RequestJson`, renews the
  lease), reconciles the row metadata (`Hardware`, `Encodes`, `OutputKind`,
  container/extension, ids, `ArgsHash`, `HashVersion`) with the chosen pod's
  re-plan, and starts through `start_assigned_ffmpeg` under the assigned fence
  without bumping it. The requester polls both for adoption and for the first
  output up to `min(attached_wait_timeout_ms, 60 s)` (design's response bound),
  returning success only for a live, adopted, named `starting`/`running`
  generation that produced its first output. A failed, handed-off, expired or
  superseded generation is a retryable `Busy` (503) that re-claims with
  `Fence + 1`; if the response bound passes while a pending or adopted row is
  still unproductive, the requester fenced-expires it (`State = 'failed'`,
  lease 0, mailbox cleared) so the retry does not attach to the hung pod.
  Rotation skips the last owner (including one that adopted and then
  failed/released, via `LastOwnerInstanceId`), so a pod that claimed the mailbox
  and died is not chosen again; a draining pod's worker refuses the mailbox and
  the drain handoff releases it. On SQLite no ownership table is attached, so
  the mailbox path is never taken and local behaviour is unchanged.
- **Cluster-wide admission limits (design 6.6).** `cluster_transcodes::
  lock_admission` (PostgreSQL transaction advisory lock; SQLite's immediate
  writer transaction; on the current single writer pool it also sits inside
  the writer lock, and the explicit admission lock remains for when admission
  is split from the global writer) plus `active_counts` count `Encodes = 1`
  rows in `starting | running | handoff` with an unexpired lease across every
  pod, excluding the output being acquired. `claim_with_admission` checks the
  configured `TranscodeLimits` server cap and per-user cap (API keys have no
  user) in the same transaction as the acquire; a refusal is
  `ClaimOutcome::Refused(TranscodeRefused::{Server,User})`, mapped to the
  existing typed `503` with `Retry-After: 10`. Copy/remux rows hold no slot.
  Database errors propagate (fail closed), never falling back to a local
  count. Local per-node capacity remains placement's `MaxJobs`/`MaxHwJobs`.
  Tests cover concurrent multi-pod starts/caps, per-user and API-key
  cases, copies and a closed-database refusal.
- **Progressive single-file per-generation isolation (design 8.6).**
  Progressive jobs no longer write or read the canonical output: `ownership`
  names `{root}/{output_id}/gen-{fence}/<file>` like segmented jobs (no init
  file), `start_ffmpeg` redirects the planned progressive output argument into
  that directory, and `HlsStreamManager::transcode_stream` resolves the current
  row's generation path on every pod; with shared ownership a missing row
  never falls back to a stray canonical file. An expired/handed-off
  progressive owner starts a successor in a new generation directory at the
  client's `Range` offset: `transcode_stream_with_range` maps the byte offset
  to `start_time_ticks` from the planned output bitrate, else the old file's
  runtime fraction (approximate, not exact container indexing), re-plans with
  that offset (carried in the mailbox too), and the HTTP handler answers 206
  with `Content-Range`; an existing live growing file answers Range by seeking
  into the file. A Range 206 is a bounded snapshot (body stops at the declared
  end), a start past the current length is 416 with `bytes */total`, and HEAD
  with a valid Range carries the same 206 headers with no body. Stale owners
  can only write their old directory and lose the
  fence on their next heartbeat. Tests cover generation paths, cross-pod
  serving, live-file Range, continuation offsets, byte-to-time mapping and
  takeover; segment-number resume remains N/A for a single growing file.
- **HTTP harness.** `apps/ferrofin-server/tests/dt_http_harness.rs` (the
  repository's test-file convention; the design's `dt_harness/mod.rs` sketch
  maps here) starts three real `ferrofin-server` processes against one
  disposable PostgreSQL and a shared cache/transcode directory, with
  deterministic shell encoder/prober stubs (no real ffmpeg): pod A has no free
  slot, placement assigns to B/C, the chosen pod's mailbox worker starts the
  scripted encoder, any pod serves the committed segments, then the owner is
  SIGKILLed with SQL-injected lease/presence expiry and the remaining capable
  pod takes over at `CompletedSegment + 1` in a new generation. Like the
  repository PostgreSQL tests it is gated on `FERROFIN_TEST_DATABASE_URL`
  (not `FERROFIN_PG_URL`) and skips without it. Admission caps, progressive
  HTTP Range, drain/handoff and encoder-process-count assertions remain
  covered by the in-process/ownership suites and the ignored real-ffmpeg
  gates rather than this harness.
- **Migrations and notes.** `0077_transcode_assignment.sql` is the only new
  migration, in both chains (including PostgreSQL `COLLATE "C"` parity), with
  pinned checksums and the regenerated PostgreSQL statement snapshot; the
  export loss report's `FerrofinTranscodeJobs` note mentions the placement
  mailbox.

## Not in this slice

- DT-11 metrics/dashboard, DT-12/DT-14 RWX performance gates, the real
  rolling-update gate with an active HLS client, and final PR integration
  remain for the metrics/perf and PR slices. The metrics/dashboard and gate
  slices are recorded in `postgres-transcode-phase6-7-notes.md`; the live
  performance and cluster runs still remain before final PR integration.
