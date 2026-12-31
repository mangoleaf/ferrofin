# PostgreSQL HA phase 4: leases and claims notes

Recorded deviations from the design draft in
`design/ha-state-in-db:docs/investigations/postgres-ha-state-design.md`
(phase 4 at migration 0059 there; this branch is at 0070 after phases 1-3).

- **Migration 0070** adds `FerrofinLeases`, `FerrofinScanRequests`,
  `FerrofinRecordingOwners` and `FerrofinTunerLeases` in both the SQLite and
  PostgreSQL chains. Nothing is backfilled; SQLite keeps its single-process
  queues and leaves the ownership paths unattached.
- **Fenced leases.** Acquire/renew/release and the fence check run on the
  database clock (`ferrofin_now_ms()` / `clock_timestamp()`). A takeover bumps
  `FencingToken`, and a holder whose token moved updates nothing. Scheduled
  task runs take `task:<key>`; the SyncPlay write/sweep and Quick Connect write
  locks are row leases checked inside the writing transaction instead of the
  phase-3 transaction-scoped advisory locks.
- **Scan queue.** The PostgreSQL worker enqueues the request it is about to
  run, coalesces on a key that includes the refresh options, claims that row by
  id (`FOR UPDATE SKIP LOCKED`), heartbeats it, and finishes it with the
  outcome. Expired running rows are reset to `pending` at the start of a
  drain; attempt and fence survive the reset. The priority lane (short item
  refreshes served inside a run) is not claimed.
- **Live TV ownership.** A capture claims its recording owner row and tuner
  lease before opening the tuner, heartbeats both, cancels itself if either is
  lost, and releases them when it ends. A pod that loses the initial claim
  leaves the timer to its owner. The ownership seam is
  `ferrofin_traits::stubs::RecordingOwnership`, implemented by `ClaimWorker`
  and attached only on PostgreSQL.
- **Live TV tuner key.** `tuner_host_id:channel_id`, matching the guidance in
  the design; a tuner conflict refuses a second capture rather than attaching
  to the first.
