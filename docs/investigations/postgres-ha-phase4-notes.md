# PostgreSQL HA phase 4: leases and claims notes

Recorded decisions and deviations from the design draft in
`design/ha-state-in-db:docs/investigations/postgres-ha-state-design.md`
(phase 4 at migration 0059 there; this branch is at 0070 after phases 1-3).

- **Migration 0070** adds `FerrofinLeases`, `FerrofinScanRequests`,
  `FerrofinRecordingOwners` and `FerrofinTunerLeases` in both the SQLite and
  PostgreSQL chains. `FerrofinScanRequests.Payload` stores the serialized
  request (scope, options and passes) so a recovering worker can run a crashed
  row without a matching local request. Nothing is backfilled; SQLite keeps
  its single-process queues and leaves the ownership paths unattached.
- **Fenced leases.** Acquire/renew/release and the fence check run on the
  database clock (`ferrofin_now_ms()` / `clock_timestamp()`). A takeover bumps
  `FencingToken`, and a holder whose token moved updates nothing. On
  PostgreSQL `still_owned` takes the lease row lock (`FOR UPDATE`) inside the
  writing transaction, so a takeover waits for the fenced transaction to
  commit. Scheduled task runs take `task:<key>`, receive the task result while
  still holding it, and stop (fail closed) when the lease is lost. The SyncPlay
  write/sweep and Quick Connect write locks are fenced row leases (15 s TTL
  with renewal); every write commit, including pruning and session-ended
  branches, checks the fence in its transaction.
- **Fail-closed heartbeats.** Lease renewal, scan-claim heartbeat and Live TV
  ownership heartbeat track the last successful heartbeat against the TTL. An
  `Ok(false)` stops the work at once; repeated errors stop it once the TTL has
  passed without a success, so an outage longer than the lease cannot leave a
  stale owner writing beside a new one.
- **Scan queue.** The PostgreSQL worker claims any pending shared row (not only
  the local request's key) with `FOR UPDATE SKIP LOCKED`, rebuilds the request
  from `Payload` (or target defaults for old rows), heartbeats it, and finishes
  it with the outcome. A local request whose key already has an active row
  waits for that row's outcome and takes over if its claim expires. Expired
  running rows are reset to `pending` at the start of a drain and while
  waiting; finished rows are pruned after 24 h. The priority lane stays local:
  short item refreshes are not claimed. Cross-pod coalescing keys on the exact
  target and refresh options rather than the local queue's coverage/union
  rules.
- **Live TV ownership.** A capture claims its recording owner row and tuner
  lease before opening the tuner, heartbeats both, cancels itself if either is
  lost, and releases them when it ends. A pod whose claim is refused (another
  pod's recording or a busy tuner) schedules a retry while the programme is
  still on, so it takes over after the owner's expiry instead of dropping the
  timer. Expired tuner rows are cleared on takeover (a stale tuner key does not
  block a new attempt); unique conflicts are caught by the database error code,
  not message text. `cluster_livetv::expire` runs before claims and keeps an
  expired recording owner while its recording row is still `InProgress` so
  takeover keeps the fence and the file. A takeover appends to the existing
  recording path from its current length (direct recorder with append;
  encoded recorder appends its temporary segment); other instances keep the
  upstream new-file fallback. Timer/recording settlement runs in one
  transaction fenced on the recording ownership token (`FOR UPDATE` on
  PostgreSQL), so a zombie cannot clobber the new owner. `StartedAtMs` stays
  the original capture start when a recording row is taken over; `ChannelId`
  and `State` are refreshed.
- **Live TV tuner key.** `tuner_host_id:channel_id`, matching the guidance in
  the design; if the channel cannot be resolved the capture fails closed and
  retries rather than claiming without a tuner.
- **Tests.** HA-05/06/07/14/15 cover real child processes with SIGKILL (and
  SIGSTOP/SIGCONT for HA-14), expiry injection on the database clock, shared
  run markers, scan re-claim by the production worker, and Live TV takeover
  appending to the same growing recording file. Child processes are killed on
  every exit path by RAII guards. The optional libfaketime HA-15 leg runs when
  `faketime` is installed on the host.

- **Follow-up fixes.** Channel resolution for the tuner key runs only when
  cluster ownership is attached; a missing channel or lookup error falls
  through to the normal failed-capture settlement (`retry_counts`,
  `RETRY_INTERVAL_SECONDS`, cleared pre-padding, no ghost recording) instead of
  the short cluster-conflict retry. The recording-row write at capture start
  and the pre-settlement side effects run behind the ownership fence.
  `cluster_livetv::expire` currently runs before capture claims; a periodic
  idle sweep remains a Phase 5+ follow-up when an ownership row has no timer
  that fires again.
