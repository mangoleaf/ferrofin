# Distributed transcode phases 4-5 notes (DT-06/07/08/13)

Decisions taken while porting design phases 4-5 of
`design/distributed-transcode:docs/investigations/postgres-transcode-design.md`
onto the approved phase 1-3 slice (migrations 0071-0075).

- **Retry state machine (DT-07).** `ferrofin_db::cluster_transcodes::retry_decision`
  is the design's section 4.4 table as one pure function: a live lease
  attaches, `starting` without `ProcessId` may be retried, a `running` row (or
  any row with a process) expired is a takeover, `handoff` resumes at
  `HandoffSegment + 1`, and terminal rows serve until retention. `acquire`
  remains the single fenced upsert: it bumps the fence, clears `ProcessId` and
  `HandoffSegment`, keeps `RunStartSegment = CompletedSegment + 1`, and counts
  `Attempt`; a takeover is therefore always a new generation, never a rewrite
  of an existing one. `abandon` gives a row back without moving its cursor.
  The existing `reap_expired` marks expired rows failed and frees them; the
  next request still takes over at `CompletedSegment + 1`.
- **Takeover on request (DT-06).** `TranscodeOwnership::current_live` judges
  liveness on the database clock. The HLS read/start path now treats a lease
  that expired, a handoff, a release or a terminal row as takeover-able: a
  far seek on a live foreign owner stays typed `Busy`, while an expired owner
  is taken over by the normal claim; a stale local attached entry is detached
  instead of waiting out its timeout. The successor is planned at
  `RunStartSegment` (`CompletedSegment + 1`) for read-ahead requests, and at
  the requested segment for a far seek past `SEGMENT_WAIT_GAP` (the existing
  wait-or-restart rule). The fMP4 init resume offset is clamped to the
  generation's floor, an event playlist takeover re-plans at the run start,
  and a missing segment below the floor is a 404, never a restart over
  published numbers. A takeover live playlist serves one synthetic
  `#EXT-X-DISCONTINUITY` before its first segment (never written to the file,
  so it is not doubled). A start whose explicit `-start_number` is below the
  claimed row's floor gives the row back through `abandon` and asks the caller
  to retry.
- **Cross-pod activity and idle reaping (DT-08).** Migration 0076 adds
  `FerrofinTranscodeActivity` `(OutputId, InstanceId)` with `ActiveRequests`
  and `LastActivityAtMs` on the database clock (composite primary key, no
  index needed; additive, schema compatibility stays 1). Every read served
  from the share touches the reader's activity row; the manager's controls
  loop syncs each local (owned or attached) entry's active-request count with
  its true activity age, so a stale idle job does not look freshly consumed.
  The owner-side idle reaper is re-enabled on PostgreSQL: it reaps only when
  the local consumer count is zero, the cluster active count is zero and the
  newest activity across all pods is past the job's ping timeout; a database
  read failure fails closed (no reap).
- **Fence-aware cleanup (DT-08).** `ferrofin_core::ha_transcodes::sweep_transcodes`
  runs under the `sweep:transcodes` HA lease with renewal, exposed as
  `sweep_generations` for tests/direct callers. It reads every row first, so a
  database failure deletes nothing. A live row's current generation and every
  directory at or above its fence are never deleted; sealed older generations
  are pruned only after a 10 minute client-window margin; a terminal row past
  retention (default 24 h) loses its output tree, then its row and activity
  rows; stale `.tmp` files older than 60 s are removed; orphan output
  directories age out on retention. The server spawns a 60 s sweep loop when
  running on PostgreSQL. The local rolling segment cleaner stays disabled on
  PostgreSQL because cross-pod served-frontier retention is not tracked; the
  shared sweep owns generation cleanup instead.
- **Shutdown and handoff (DT-13).** The existing drain order is preserved and
  now asserted through the successor: local ffmpeg stops before ownership is
  released, the last committed segment is flushed, `DrainCoordinator` commits
  `State = 'handoff'`, `HandoffSegment` and `CompletedSegment` while still
  owned and only then releases; the successor acquires immediately with
  fence + 1 at `HandoffSegment + 1`. The ignored real-ffmpeg rolling gate test
  now also asserts the handoff boundary and acquires the handed-off row as a
  successor, and the multi-process harness drives SIGTERM through the same
  commit-before-release order.
- **Tests.** SQLite and PostgreSQL regressions cover `retry_decision`, retry
  vs takeover vs handoff rows, activity aggregation/prune, and the fence-aware
  sweep under its lease. The HLS suite proves request takeover at N+1, the
  404 floor, discontinuity insertion and resume-floor planning. A real
  multi-process harness (`crates/ferrofin-mediaencoding/tests/dt_failover.rs`)
  re-executes the test binary as pods against one disposable PostgreSQL and
  shared directory: SIGKILL failover (resume at N+1, contiguous unrewritten
  generations, bounded gap), SIGSTOP/SIGCONT zombie commit rejection, and
  SIGTERM handoff with commit-before-release and successor resume.
- **Migrations.** `0076_transcode_activity.sql` is the only new migration, in
  both chains, with pinned checksums and the regenerated PostgreSQL statement
  snapshot; the export loss report has a table note for the new table.

## Not in this slice

- Remote placement assignment (design 6.5: `RequestJson` mailbox worker, bus
  wake-up) and cluster-wide admission limits over the jobs table (6.6) remain
  unimplemented. The local placement check still gates acquisition; a
  request arriving on a non-optimal pod runs there, and the takeover sweep
  does not pre-acquire a new generation on another pod.
- Progressive single-file jobs keep the phase 3 canonical output path; their
  row still takes over with a new fence and the stale owner is killed by its
  lost lease, but a zombie process writing the same canonical file is not
  isolated by a generation directory (design 8.6 documents no segment resume;
  per-generation progressive paths remain open).
- DT-11 metrics/dashboard and DT-12/14 RWX performance gates, the real
  rolling-update gate with an active HLS client, and the three-server HTTP
  harness remain for the metrics/perf and PR integration slices.
