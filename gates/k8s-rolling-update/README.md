# Kubernetes rolling-update gate (HA-12)

The nightly/manual gate for HA-12: a rolling update and an owner-pod deletion
must not cut an active HLS playback. It runs against a real Kubernetes cluster
(kind with an RWX provisioner is the reference setup): two Ferrofin replicas on
one PostgreSQL, config/transcode/media PVCs that are genuinely `ReadWriteMany`,
a segment-polling client, `kubectl rollout restart`, then deletion of the pod
that owns the running transcode row, and a strict check that the client saw
every segment number contiguously, with no gap and no duplicate.

**It is not a CI gate** (needs a cluster, an RWX StorageClass, an image and a
real media file). The offline tests cover the playlist parser, the progression
invariants and the script's refusals.

## Prerequisites (manual/nightly)

- `kubectl` pointing at a cluster; `python3`, `curl`.
- A `StorageClass` that really provides `ReadWriteMany` (NFS, CephFS, ...),
  named by `FERROFIN_RWX_STORAGE_CLASS`. kind's default `local-path` is
  `ReadWriteOnce` and will not work; provision an NFS server + NFS subdir
  provisioner (or equivalent) and point the class at it.
- `FERROFIN_IMAGE`: a Ferrofin image built from this commit with ffmpeg.
- `FERROFIN_MEDIA_FILE`: a local H.264/AAC video at least 30 seconds long (the
  gate copies it into the shared media PVC).
- `FERROFIN_ADMIN_PASSWORD` and optionally `FERROFIN_ADMIN_USER` (default
  `rolling-admin`), and `FERROFIN_PG_IMAGE` (default `postgres:17-alpine`) /
  `FERROFIN_PREP_IMAGE` (default `alpine:3.20`, must contain `tar` for
  `kubectl cp`).

The gate creates a fresh namespace (`rolling-<run id>`), deploys PostgreSQL,
the RWX PVCs and the two-replica Deployment (RollingUpdate `maxUnavailable: 0`,
`maxSurge: 1`, probes on `/health/live` and `/health/ready`, 120 s termination
grace), and deletes that namespace on exit unless `KEEP_NAMESPACE=1`. It never
touches the chart in this branch (the HA chart work lives on
`feat/ha-helm-autoscaling`).

## What it runs

1. Bootstraps one admin, a movie library over the mounted `/media/movies`, a
   scan and one movie item.
2. Starts `hls_client.py` (PlaybackInfo -> master -> variant playlist) which
   polls the variant playlist and fetches every new segment into JSONL. A
   repeated tail in a reloaded playlist is ignored; only new segment numbers
   are fetched and validated.
3. Waits for at least two segments, runs `kubectl rollout restart` and waits
   for the rollout to finish.
4. Finds the running transcode's owner in `FerrofinTranscodeJobs` via psql on
   the PostgreSQL pod, deletes that pod, and waits for three more segments.
5. Stops the client and writes `report.md` / `report.json` from the summary:
   `verdict: passed` only when at least one segment was observed and the
   fetched indices are strictly contiguous (`n, n+1, ...`). A duplicate means
   two publishers, a gap means a lost segment (design section 7.6).

## Running it

```bash
export FERROFIN_IMAGE=ferrofin:<commit>
export FERROFIN_RWX_STORAGE_CLASS=nfs-rwx
export FERROFIN_MEDIA_FILE=/srv/media/sample-1080p.mp4
export FERROFIN_ADMIN_PASSWORD=...      # in the environment, never in a report
gates/k8s-rolling-update/run.sh [--out DIR]
```

`--out` defaults to `$FERROFIN_GATES_DIR/runs/k8s-rolling-update/rolling-<id>`.
Settings: `ROLLING_CLIENT_SECONDS` (240), `ROLLING_TIMEOUT_S` (300),
`ROLLING_LOCAL_PORT` (18096), `KEEP_NAMESPACE=1`.

Exit status: 0 contiguous playback across both disruptions, 1 an invariant
failed or the client observed too few segments, 2 refused before creating
anything.

## Tests

```bash
python3 -m unittest discover -s gates/k8s-rolling-update/tests  # playlist/invariant parser
bats gates/k8s-rolling-update/tests                             # preflight refusals
shellcheck -x gates/k8s-rolling-update/run.sh
```
