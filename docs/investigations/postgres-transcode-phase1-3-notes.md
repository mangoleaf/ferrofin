# Distributed transcode phases 1-3 notes (DT-01/03/15, DT-04/10, DT-02/05/09)

Decisions taken while porting design phases 1-3 of
`design/distributed-transcode:docs/investigations/postgres-transcode-design.md`
onto the Phase 5 transcode ownership foundation (migrations 0071/0072).

- **Migrations 0073 and 0074 (expand-only, both chains).**
  `0073_transcode_generations.sql` adds the PR C columns to
  `FerrofinTranscodeJobs` (hash version, output kind/encoding, container and
  extension, item/media/live ids, process id, run-start/handoff cursors, init
  path, attempt, created/updated timestamps), all with defaults or nullable, no
  backfill. `0074_transcode_instances.sql` adds `Capabilities` (JSON of
  `TranscodeCapabilities`, default `{}`), `MaxJobs` (default 1) and
  `MaxHwJobs` (default 0) to `FerrofinInstances`. **No new indexes**: the HA
  migration lint refuses `CREATE INDEX` on an existing table, and 0071's
  `Owner` and `LeaseExpiresAt` indexes already serve the placement load and
  expiry queries; the design's `State_Lease`/`UpdatedAt` indexes are deferred.
  Schema compatibility level stays 1 (both are expand).
- **Pinned output hash (DT-15).** The planner's `output_id` now uses a frozen
  FNV-1a 64 hasher with fixed little-endian numeric encodings instead of
  `DefaultHasher` (whose algorithm is unspecified). `OUTPUT_HASH_VERSION = 1`
  is stored in `FerrofinTranscodeJobs.HashVersion`; golden values are pinned in
  `planner::tests::dt_15_output_hash_is_versioned_and_stable`. The rendered ids
  change once (new version), so existing cache directories simply miss once.
  An attach to a row with another `HashVersion` or a different `ArgsHash` is
  refused as a typed `Busy` (no second encoder, no mixed stream).
- **Claim and generations.** `TranscodeOwnership::claim` runs the acquire and
  generation naming in one writing transaction (PostgreSQL's database-wide
  writer lock serialises racing pods). A fresh acquisition or takeover returns
  `Acquired` with fence `F`, `RunStartSegment = previous CompletedSegment + 1`
  and staging directory `{transcode_root}/{OutputId}/gen-{F:010}` (playlist and
  init paths inside it, stored in the row under the fence). A live row owned by
  another pod (or this pod) returns `Attached` with the current generation; the
  manager registers an attached entry and never spawns ffmpeg. Older generation
  directories are not pruned here, so a client can still fetch a segment named
  by an earlier generation's playlist (cleanup is DT-08, next slice).
- **Staging and single publisher (DT-02/03).** HLS ffmpeg arguments are
  redirected into the generation staging directory (`-hls_segment_filename`
  and the playlist argument; `-hls_fmp4_init_filename` and `-hls_base_url` are
  relative to the playlist and follow unchanged). A publish pass scans whole
  segments (`temp_file` final names), fsyncs files and directory, commits the
  highest index with the fenced `CompletedSegment < n` update, and records it
  locally. A zero-row commit is a lost fence: the local ffmpeg is stopped and
  the files stay in the dead generation. `publish_segments_now` commits
  immediately around a start/serve so requests do not wait for the 500 ms
  controls tick. Process id is recorded through a fenced update.
- **Fenced read path (DT-05).** Readers resolve the current generation from the
  row (`TranscodeOwnership::current`, local owner fast path included). Segment
  `n >= RunStartSegment` is served only when `n <= CompletedSegment` from the
  generation's staging directory; `n < RunStartSegment` scans older
  `gen-*` directories newest-first (an old playlist's committed segment).
  Playlists and init resolve to the current generation; attached waits poll the
  committed marker every 100 ms (bounded, D6). SQLite keeps the planned-path
  single-process behaviour. Traversal checks now also canonicalise an existing
  path and refuse symlinks escaping the transcode root; `..` and absolute names
  remain `InvalidInput`.
- **Capabilities and placement (DT-04/10).** `ferrofin-traits` gains
  `TranscodeCapabilities`, `CapabilityProbe`, `NodeCapacity`, `TranscodeNeed`;
  `FfmpegCapabilities` exposes its encoder/hwaccel name lists;
  `FfmpegCapabilityProbe` is the real projection and test fakes inject scripted
  sets. `order_candidates` is the pure deterministic scheduler: hard filter
  on role/presence/codec/capacity,
  hardware preference for ported accelerators only, free-slot/hw-slot scores,
  Live TV affinity, tie-break by score then least loaded then instance id.
  `InstanceRegistry::with_capabilities` writes the JSON and caps once at boot
  (heartbeats leave them), and the server composition root records the probed
  ffmpeg set with `max_jobs = max(1, cores / 2)`, `max_hw_jobs = 0`.
  `TranscodeOwnership::check_local_placement` consults live instances and the
  active encode-slot load (`Encodes = 1`) before taking a row: a node that no
  longer fits is refused with Busy. Remote assignment (`RequestJson` + wake-up
  worker, design section 6.5) is not in this slice; the local pod executes and
  logs when placement prefers another node.
- **Tests.** `cluster_transcodes` covers DT-03 fenced commit/process/release and
  monotonic cursor on SQLite and PostgreSQL; `ownership::tests` covers
  generation naming, attach, hash/args refusal and takeover cursor;
  `manager` tests cover DT-02/DT-09 simultaneous starts (one encoder, one row,
  one generation), DT-03 stale-owner rejected publish not visible to the read
  path, DT-04 placement refusal on missing codec, DT-15 hash mismatch;
  `hls` covers DT-05 any-pod playlist/init/segment reads and symlink traversal
  refusal; `planner` pins golden hashes; `cluster` covers capabilities
  recorded once and maintained across heartbeats; `ha_lifecycle` checks both
  serving pods record capabilities at boot.

## Remaining for the next slices

- DT-06/07/08: takeover on request/sweep, resume at `CompletedSegment + 1`
  with discontinuity, retry state machine, fence-aware cleanup and old
  generation pruning (bounded window) plus terminal reaping.
- DT-13: full SIGTERM handoff/drain integration (existing Phase 5 ordering
  preserved; needs successor resume of a handoff generation and rolling gate).
- Remote placement/assignment (design 6.5): request projection, mailbox worker,
  cross-pod start; currently the local pod executes after placement admission.
- DT-11 metrics, DT-12/14 RWX performance gate and budget.
- Cluster-wide admission limits (design 6.6) stay local for now.
