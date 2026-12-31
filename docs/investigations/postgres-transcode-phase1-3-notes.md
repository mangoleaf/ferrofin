# Distributed transcode phases 1-3 notes (DT-01/03/15, DT-04/10, DT-02/05/09)

Decisions taken while porting design phases 1-3 of
`design/distributed-transcode:docs/investigations/postgres-transcode-design.md`
onto the Phase 5 transcode ownership foundation (migrations 0071/0072).

- **Migrations 0073, 0074 and 0075 (expand-only, both chains).**
  `0073_transcode_generations.sql` adds the PR C columns to
  `FerrofinTranscodeJobs` (hash version, output kind/encoding, container and
  extension, item/media/live ids, process id, run-start/handoff cursors, init
  path, attempt, created/updated timestamps), all with defaults or nullable, no
  backfill. `0074_transcode_instances.sql` adds `Capabilities` (JSON of
  `TranscodeCapabilities`, default `{}`), `MaxJobs` (default 1) and
  `MaxHwJobs` (default 0) to `FerrofinInstances`. `0075_transcode_hardware.sql`
  adds `Hardware` to `FerrofinTranscodeJobs` so placement counts real active
  hardware jobs from rows rather than self-report. No new indexes: the HA
  migration lint refuses `CREATE INDEX` on an existing table, and 0071's
  `Owner` and `LeaseExpiresAt` indexes serve the placement load and expiry
  queries; `State_Lease`/`UpdatedAt` remain deferred for DT-08. Schema
  compatibility level stays 1 (all three are expand).
- **Pinned output hash (DT-15).** The planner's `output_id` uses a frozen
  FNV-1a 64 hasher with fixed little-endian numeric encodings instead of
  `DefaultHasher`; `OUTPUT_HASH_VERSION = 1` is stored in
  `FerrofinTranscodeJobs.HashVersion`, with golden values pinned in
  `planner::tests::dt_15_output_hash_is_versioned_and_stable`. A row written
  under another `HashVersion` is refused as typed `Busy`; `ArgsHash` is
  diagnostic only (different legitimate plans for one output, such as event
  versus segment/seek argv, still attach to the same row).
- **Claim and generations.** `TranscodeOwnership::claim_with_placement` runs
  the live-row check, placement admission and acquire/naming in one writer
  transaction (PostgreSQL's writer pool takes the database-wide write lock, so
  racing pods and concurrent same-pod starts serialise; this is coarser than a
  per-output advisory lock and noted for scale). An existing live row attaches
  **before** any local placement admission: a full, draining or no-encoder pod
  still attaches and serves read-only (DT-05/O-14). Placement runs only when
  this pod would actually acquire a new generation, so two concurrent hardware
  starts on one pod cannot both take the last `MaxHwJobs` slot. A fresh
  acquisition or takeover gets fence `F`, `RunStartSegment = previous
  CompletedSegment + 1`, and staging `{transcode_root}/{OutputId}/gen-{F:010}`
  with playlist and init paths inside it. A terminal row can be re-acquired
  even before its release completes. Progressive jobs are the documented
  exception: they are one growing file, so their row keeps the canonical output
  path (no generation directory) and attach waits on that file.
- **Staging, single publisher and publish result (DT-02/03).** HLS ffmpeg writes
  segments and its private playlist (`.ffmpeg-{stem}.m3u8`) inside the
  generation directory. A serialized publish pass scans whole segments, fsyncs
  segments, init and directory, then commits the highest index under the fence;
  the SQL result is typed `Published | Noop | LostFence`, where `Noop` means
  the same live fence had already committed that cursor (a concurrent pass or a
  re-acquire below it) and never stops the ffmpeg. Only `LostFence` stops it.
  After the commit (and on every later pass, even with no new segment, and on
  the pass that releases an exited child) the playlist is published atomically
  by writing a temp sibling, fsyncing it, renaming it over the served playlist
  and fsyncing the directory; copy errors are logged and retried by the next
  pass. A live-playlist request on another pod polls briefly until the served
  copy matches ffmpeg's writer playlist. `set_process_id` is called immediately
  after spawn (real child pid from `TranscodeChild::process_id`, or fake script
  pid), setting `State = 'running'`; a lost fence or a DB failure at that point
  kills the new child and fails the start.
- **Read path (DT-05).** Every read resolves the row through
  `TranscodeOwnership::current`; the local job is not a fast path, so a paused
  former owner sees a successor's generation. With ownership configured, a
  missing row never falls back to a stray canonical file. Segments
  `n >= RunStartSegment` are served only when `n <= CompletedSegment`;
  `n < RunStartSegment` scans older `gen-*` directories newest-first on the
  blocking pool. Playlist and init resolve from the current generation row
  (including its stored `InitPath`). Attached waits poll the committed marker
  every 100 ms with a bounded timeout. Traversal checks reject `..`, absolute
  names and symlinks whose canonical target leaves the transcode root.
- **Restart safety and cross-pod activity.** `kill_for_restart` on an attached
  entry only detaches the local entry and never lists or deletes the remote
  owner's generation files; an attached seek is refused with typed `Busy` until
  a takeover protocol exists, including the first seek request arriving on a
  pod with no local attached entry yet; a foreign seek beyond the wait gap is
  refused immediately instead of waiting out a timeout. Consumer activity and the served frontier are not
  yet shared across pods, so on PostgreSQL the owner-side idle reaper and
  rolling segment cleaner are disabled (DT-08 will replace them with DB-driven,
  fence-aware cleanup). This also prevents a lonely owner from deleting
  segments a client is streaming through another pod.
- **Progressive jobs.** `/Videos/{id}/stream` keeps its canonical output path
  under the ownership row; a second pod attaches to the canonical file rather
  than waiting for a nonexistent generation path. Fenced read/generation
  behavior on takeover for the single growing file remains part of the
  handoff/failover slice.
- **Capabilities and placement (DT-04/10).** `ferrofin-traits` carries
  `TranscodeCapabilities`, `CapabilityProbe`, `NodeCapacity`, `TranscodeNeed`;
  `FfmpegCapabilityProbe` is the real projection and tests inject scripted
  probes. `order_candidates` is the pure deterministic scheduler (ported
  accelerators only, hardware scores, free-slot scores, Live TV affinity,
  score/load/id tie-break). `InstanceRegistry::with_capabilities` writes the
  probe JSON and caps once at boot; the server records `max_jobs =
  config.max_transcodes` when set, else `max(1, cores / 2)`; `max_hw_jobs = 0`
  means no separate hardware cap (operator setting for a distinct hardware cap
  is still open, O-9). `check_local_placement` fails closed: it refuses when
  this pod has no live serving presence row, when the DB snapshot fails, when
  the node has no capacity/encoder, and when a hardware job arrives at a node
  whose real `active_hw_jobs` already meets `max_hw_jobs`. Capabilities `{}`
  fall back to the row's `MaxJobs`/`MaxHwJobs`; missing encoder lists still
  fail an encode. The `TranscodeNeed` projection carries the real output codec,
  source `video_type`, planner `enable_hardware_encoding` and held live-stream
  affinity. Remote assignment (`RequestJson` mailbox worker, design 6.5) is
  not in this slice; the local pod executes after admission, and hardware
  arguments are not rewritten by placement.
- **Not yet proven / test scope.** DT-02/05/09 are exercised with real SQLite
  and disposable PostgreSQL 17 and in-process fake-encoder managers (two
  `TranscodeManagerImpl` instances over one database and share). There is no
  three-process SIGSTOP/SIGKILL harness yet and no real-ffmpeg distributed
  run; the design's 3-process harness remains for the failover slice. Dedicated
  regressions cover concurrent/duplicate publish (`Noop` without killing),
  different-plan attach, released-generation `-start_number` injection, stale
  local-owner read resolution, progressive attach, same-manager duplicate
  reuse, bounded attached waits, attached seek/file safety and typed Busy for
  attached init/foreign seek, shared-ownership reaper/cleaner suppression,
  capability fallback/zero-capacity/hardware-load admission, attach on a
  full/draining/no-encoder pod, concurrent hardware-start admission, atomic
  playlist re-publication on later writer updates and after exit, legacy init
  readiness, and the pure deep tie-break/hardware-cap scheduler cases.

## Remaining for the next slices

- DT-06/07/08: takeover on request/sweep, resume timing/discontinuity, retry
  state machine, DB-backed cross-pod activity/refcounts, fence-aware cleanup
  and old generation pruning/terminal reaping.
- DT-13: full SIGTERM handoff with successor resume and rolling gate.
- Remote placement assignment (design 6.5), cluster-wide admission limits
  (6.6), DT-11 metrics, DT-12/14 RWX performance gate.
- True three-process fake-encoder harness and real-ffmpeg distributed runs.
