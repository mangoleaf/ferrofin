# Ferrofin Helm chart

Official chart for the [Ferrofin](https://github.com/mangoleaf/ferrofin) media server — a Rust implementation of the Jellyfin server API.

The value contract mirrors the common subset of the upstream
[jellyfin-helm](https://github.com/jellyfin/jellyfin-helm) chart, so moving a Jellyfin
release to Ferrofin is near-zero churn. Two intentional differences:

- the app config block is `ferrofin:` (not `jellyfin:`), with no `enableDLNA` (Ferrofin has no DLNA);
- config mounts at `/data` (Ferrofin's data dir), not `/config`.

Stop Jellyfin before Ferrofin first boots on its database: adopting a database Jellyfin is
still using is not safe, and Jellyfin is not guaranteed to open the adopted database again (going
back is an export: [Export to Jellyfin](../../docs/EXPORT.md)).

## Install

The chart is published as an OCI artifact next to the image:

```bash
helm install ferrofin oci://ghcr.io/mangoleaf/ferrofin/charts/ferrofin \
  --version <chart-version> -n ferrofin --create-namespace -f my-values.yaml
```

The chart version equals the Ferrofin release it ships (`v1.2.3` → chart `1.2.3`). The
image is public on GHCR, so no pull secret is needed; if you mirror it into a private
registry, set `image.repository` and `imagePullSecrets` in your values.

## Key values

| Key | Default | Purpose |
|---|---|---|
| `image.repository` / `image.tag` | see `values.yaml` / chart appVersion | Server image |
| `imagePullSecrets` | `[]` | Secrets for the private registry |
| `discovery.enabled` | `false` | Declare UDP 7359 and create a separate discovery Service; allow it through the chart NetworkPolicy |
| `discovery.service.type` / `.annotations` | `ClusterIP` / `{}` | UDP Service type and provider annotations |
| `hostNetwork` | `false` | Share node networking for LAN broadcasts; requires `strategy.type: Recreate` |
| `service.port` | `8096` | Port Ferrofin listens on (also the container port) |
| `persistence.config.enabled` | `true` | Persist the data dir; `false` → emptyDir |
| `persistence.config.mountPath` | `/data` | Where the data dir mounts |
| `persistence.config.existingClaim` | `""` | Use an existing PVC instead of a chart-created one |
| `persistence.config.accessMode` | `ReadWriteOnce` | Access mode of the chart-created PVC; must be `ReadWriteMany` when multiple replicas can run (see [High availability](#high-availability)) |
| `volumes` / `volumeMounts` | `[]` | Extra media/host volumes |
| `ferrofin.env` / `ferrofin.envFrom` / `ferrofin.args` | `[]` | Config via `FERROFIN_*` env or CLI flags |
| `livenessProbe` / `readinessProbe` | `/health/live` / `/health/ready` | Ferrofin's health endpoints |
| `strategy` | `Recreate` | SQLite runs one process, so the old pod stops first. With PostgreSQL and several replicas use `RollingUpdate` with `maxUnavailable: 0` (see [Upgrades and the database](#upgrades-and-the-database) and [High availability](#high-availability)) |
| `persistence.transcode` | disabled | Shared `ReadWriteMany` transcode cache PVC (mounted at `/transcode`, sets `FERROFIN_CACHE_DIR` unless config/env sets it); required for multiple replicas |
| `highAvailability.enabled` | `false` | Gate for the HA templates/guards; default off because the HA runtime is not in this release (see [High availability](#high-availability)) |
| `podDisruptionBudget` | `minAvailable: 1`, disabled | Rendered automatically when multiple replicas can run; `maxUnavailable` overrides `minAvailable` when set; on a single replica `minAvailable: 1` is refused |
| `preStop.sleepSeconds` | `10` | Sleep before SIGTERM so endpoints stop routing to the pod; `0` renders no hook; the HA drain runtime is not in this release |
| `terminationGracePeriodSeconds` | `120` | Grace period; must be greater than `preStop.sleepSeconds` (HA drain/handoff budget reserved for the HA build) |
| `autoscaling.enabled` | `false` | Opt-in `autoscaling/v2` HorizontalPodAutoscaler; requires `highAvailability.enabled: true` on an HA-capable PostgreSQL build (see [Autoscaling](#autoscaling)) |
| `autoscaling.minReplicas` / `maxReplicas` | `1` / `3` | HPA bounds; `maxReplicas > 1` obeys the multiple-replica guards |
| `autoscaling.targetCPUUtilizationPercentage` / `targetMemoryUtilizationPercentage` | `70` / `null` | Utilization targets (percent of `resources.requests`), `null` omits the metric |
| `autoscaling.customMetrics` | `[]` | Extra `autoscaling/v2` Metric entries (Pods / Object / External metrics) |
| `autoscaling.behavior` | `{}` | HPA `behavior` (scale up/down stabilization windows and policies) |
| `ferrofin.database` | `backend: sqlite` | The database Ferrofin runs on (see [PostgreSQL](#postgresql)) |
| `ingress.enabled` | `false` | Standard `Ingress` (most clusters expose Ferrofin this way) |
| `httpRoute.enabled` | `false` | Gateway API `HTTPRoute` (alternative to ingress) |
| `networkPolicy.enabled` | `false` | Pod isolation (needs a policy-enforcing CNI) |
| `serviceAccount.create` | `true` | Dedicated service account |
| `metrics.enabled` / `metrics.serviceMonitor.enabled` | `false` | Scrape Ferrofin's Prometheus `/metrics` endpoint via a `ServiceMonitor` (enable metrics in the app too: `FERROFIN_ENABLE_METRICS=true`) |
| `dashboards.enabled` | `false` | Ship the Grafana dashboards as a ConfigMap for a Grafana dashboard sidecar |
| `dashboards.label` / `dashboards.labelValue` | `grafana_dashboard` / `"1"` | The label the sidecar selects dashboard ConfigMaps by |
| `dashboards.folderAnnotation` / `dashboards.folder` | `grafana_folder` / `Ferrofin` | The annotation the sidecar reads the Grafana folder from, and the folder (`""` = no annotation) |
| `dashboards.namespace` | `""` (release namespace) | Where the ConfigMap goes, for a sidecar that watches one namespace |

To expose Ferrofin on most clusters, enable ingress:

```yaml
ingress:
  enabled: true
  className: nginx
  hosts:
    - host: ferrofin.example.com
      paths: [{ path: /, pathType: Prefix }]
  tls:
    - secretName: ferrofin-tls
      hosts: [ferrofin.example.com]
```

A fresh database's `admin` account has no password until the `/web` setup wizard sets one,
so finish the wizard before you enable ingress. For a release named `ferrofin`, reach it with
`kubectl -n ferrofin port-forward svc/ferrofin 8096` and open `http://localhost:8096/web`.
Finish it before you enable an `httpRoute` too. Alternatively, seed the password from a Secret
with a `FERROFIN_ADMIN_PASSWORD` key, through `ferrofin.envFrom`.

Health probes target Ferrofin's real endpoints: `GET /health/live` is process-only, and
`GET /health/ready` checks that the database answers. Jellyfin's own `/health` (plain-text
`Healthy`, or `Unhealthy` with a 503) runs the same check, so healthchecks written for
Jellyfin keep working. Like Jellyfin's, it obeys `EnableRemoteAccess` and the remote IP filter,
so a check from an address those refuse gets a 503. The two probes above are not filtered.

## PostgreSQL

Ferrofin's database is a SQLite file in the data volume. It can also run on a PostgreSQL server of
your own, version 17 or later; the chart does not install one.
[Running on PostgreSQL](../../docs/POSTGRESQL.md) says when that is worth it, how to create the
database and how to back it up. An install that has been set up does not start on an empty database:
[copy its database over](../../docs/POSTGRESQL.md#move-an-install-over) before you set these values.

```sh
kubectl create namespace ferrofin   # unless it exists
kubectl create secret generic ferrofin-database -n ferrofin --from-file=password=./password
```

```yaml
ferrofin:
  database:
    backend: postgres
    host: postgres.example.com
    user: ferrofin
    name: ferrofin
    passwordSecret:
      name: ferrofin-database
```

| Key under `ferrofin.database` | Default | Purpose |
|---|---|---|
| `backend` | `sqlite` | `sqlite` or `postgres`. With `sqlite`, leave the keys below as they are |
| `host`, `user`, `name` | `""` | The PostgreSQL server, the user and the database; `postgres` needs all three |
| `port` | `5432` | The PostgreSQL server's port |
| `passwordSecret.name` / `.key` | `""` / `password` | An existing Secret with the user's password |
| `sslMode` | `""` (Ferrofin's `prefer`) | `disable`, `prefer`, `require`, `verify-ca` or `verify-full` |
| `sslRootCert.configMap` or `.secret` / `.key` | `""` / `ca.crt` | An existing ConfigMap or Secret with a certificate authority to trust; `disable` and `prefer` do not use it |

- **The password is in no manifest.** The chart mounts the Secret's key as the file
  `/etc/ferrofin/database/password` and points `FERROFIN_DATABASE_PASSWORD_FILE` at it. Ferrofin
  reads the file when it starts, so restart the pod after you change the Secret
  (`kubectl rollout restart deployment/<name>`). A Secret that holds
  `FERROFIN_DATABASE_PASSWORD` works too, through `ferrofin.envFrom`; leave `passwordSecret.name`
  empty then.
- **Set each setting once**: here, or as a `FERROFIN_DATABASE_*` variable in `ferrofin.env`.
- **TLS is not checked by default.** `prefer` encrypts when the server offers it, and does not check
  whose server it is. Across a network you do not trust, set `sslMode: verify-full`, with
  `sslRootCert` unless a public authority signed the server's certificate
  ([TLS](../../docs/POSTGRESQL.md#tls)).
- **The data volume stays.** Artwork, settings, playlists and backups are in it on PostgreSQL too.
- **Restricted egress.** With `networkPolicy.egress.allowAllEgress: false`, a PostgreSQL server in
  another namespace or outside the cluster needs a rule of its own in
  `networkPolicy.egress.customRules` or `networkPolicy.egress.restrictedEgress.allowedCIDRs`:
  `allowInCluster` covers the release's own namespace only.
- **`backend: sqlite` is not the way back on its own.** An install that has run on PostgreSQL does not
  start on SQLite, whose file holds nothing done since the move
  ([Go back to SQLite](../../docs/POSTGRESQL.md#go-back-to-sqlite)).
- **One pod in this release.** Leave `replicaCount` at 1. PostgreSQL alone does not make Ferrofin
  highly available: it keeps state in memory that a second running server would not see. The
  multi-replica HA runtime is not part of this Ferrofin release. The chart carries the HA guards
  and manifests for an HA-capable build behind `highAvailability.enabled: false`; see
  [High availability](#high-availability).

## Upgrades and the database

The default `strategy.type` is `Recreate`: the old pod stops before the new one starts, and
playback stops for the whole boot. The chart refuses `RollingUpdate` on SQLite with a named error,
because SQLite is single-process and two pods must never open one database file at once. Only one
version ever touches the database, so there is no overlap window and a migration cannot race an
older binary. A process-wide exclusive SQLite lock belongs to the HA runtime and is not part of
this release.

A single-replica PostgreSQL install also uses `Recreate` by default. On an HA-capable build that
opts in with `highAvailability.enabled: true` and several replicas, use `RollingUpdate` with
`maxUnavailable: 0` (a plain integer 0; see [High availability](#high-availability)): the new pod
starts, adopts and migrates the database and passes `/health/ready` before the old pod is torn
down. The chart reserves `preStop.sleepSeconds` and `terminationGracePeriodSeconds` for the HA
runtime's drain sequence, which is not part of this release. The versions overlap during the new
pod's boot, with these points to keep in mind:

- **Make a dump first.** Ferrofin takes no copy of a PostgreSQL database before it migrates it, and
  the old version does not start on the migrated one. The dump is what `helm rollback` needs
  ([Backups](../../docs/POSTGRESQL.md#backups)).
- **The two versions' writes take turns.** A write of one waits for the other's, and fails only
  after 30 seconds, with a `500` for the client. The old version can still answer with errors once a
  migration has changed a table it reads.
- **A migration waits for the old version's locks, and not for long.** It tries 10 times, for up to
  3 seconds at a time, in which the old version's queries on the same table wait too. In the pauses
  between the tries they go on. After the last try the new pod exits with an error that says so, and
  Kubernetes starts it again.
- **A heavy migration can stop the old pod first.** On an HA-capable PostgreSQL build add
  `--set strategy.type=Recreate` to that one `helm upgrade` (with `--reuse-values` it stays set for
  later upgrades too). [`docs/UPGRADING.md`](../../docs/UPGRADING.md#kubernetes-stop-the-old-pod-first-for-heavy-migrations)
  says when to do that.

### Storage

With SQLite the chart keeps one pod at a time and refuses `RollingUpdate`, so the volume access
mode does not matter for upgrade safety. Do not patch the Deployment to bypass the `Recreate`
guard: SQLite's WAL mode keeps a shared-memory index (the `-shm` file) that two processes on
different nodes cannot share, and that can corrupt the database. With the HA PostgreSQL path, both
the data volume (`persistence.config`) and the transcode cache (`persistence.transcode`) must be
`ReadWriteMany` so every pod can mount them. The chart checks the chart-created PVCs' access mode;
an `existingClaim` is trusted to be RWX and cannot be inspected by the chart.

## High availability

> **Not available in this Ferrofin release.** Ferrofin v1.7.0 does not include the multi-replica
> HA runtime. The chart carries the guards and templates from the HA design ahead of that runtime
> port, gated behind `highAvailability.enabled: false`. Do not enable the gate on a build without
> the HA runtime: two replicas sharing only PostgreSQL tables still keep sessions, SyncPlay
> groups, scan queues, Live TV ownership, scheduled tasks, WebSocket sinks, transcode ownership
> and caches in process memory, so state is lost silently. PostgreSQL alone does not make
> Ferrofin highly available today.

With that warning in mind, the HA render is gated behind `highAvailability.enabled: true` (only
for an HA-capable build). Without the gate, `replicaCount > 1` or `autoscaling.enabled` fails with
a named error. With the gate, multiple replicas can render only when all of these hold:

- `ferrofin.database.backend: postgres` (SQLite is refused: single-process database file);
- `strategy.type: RollingUpdate` with `rollingUpdate.maxUnavailable: 0` as a plain integer 0
  (percentages, floats and strings are refused);
- `persistence.config.enabled: true` and a `ReadWriteMany` data volume (an `existingClaim` is
  trusted to be RWX);
- `persistence.transcode.enabled: true` with a `ReadWriteMany` transcode volume (an
  `existingClaim` is trusted to be RWX);
- `hostNetwork: false` (one node's ports cannot be shared by two pods).

The same guards apply when `autoscaling.enabled` is true and `autoscaling.maxReplicas > 1`.
`replicaCount` itself may stay at 1 for an HPA-managed release; the chart omits
`Deployment.spec.replicas` when the HPA owns it.

```yaml
highAvailability:
  enabled: true          # HA-capable builds only; not supported by v1.7.0 runtime
replicaCount: 2
ferrofin:
  database:
    backend: postgres
    host: postgres.example.com
    user: ferrofin
    name: ferrofin
    passwordSecret:
      name: ferrofin-database
persistence:
  config:
    accessMode: ReadWriteMany
  transcode:
    enabled: true
    size: 20Gi
strategy:
  type: RollingUpdate
  rollingUpdate:
    maxSurge: 1
    maxUnavailable: 0
podDisruptionBudget:
  enabled: true          # rendered automatically when multiple replicas can run
preStop:
  sleepSeconds: 10
terminationGracePeriodSeconds: 120
```

With the HA settings the chart renders a `PodDisruptionBudget` (`minAvailable: 1` by default), a
preferred pod anti-affinity on `kubernetes.io/hostname` when `affinity` is empty, the transcode
PVC and mount, `FERROFIN_CACHE_DIR` pointing at the transcode mount (unless `ferrofin.config` or
`ferrofin.env` already sets `FERROFIN_CACHE_DIR` inside that mount; the user value is kept), the
preStop sleep and the grace period. On a single replica, `podDisruptionBudget.enabled` with
`minAvailable: 1` is refused because it would block node drains; set `maxUnavailable` or leave it
disabled. Readiness (`/health/ready`) fails after 2 failed probes 5 s apart. These are chart
templates and guards for the HA build; the runtime drain/handoff and exclusive SQLite lock are not
part of this release.

`charts/ferrofin/tests/render.sh` checks every guard and the HA/HPA renders.

## Autoscaling

Autoscaling is opt-in and off by default. Like the HA render it requires
`highAvailability.enabled: true` on an HA-capable build (the chart fails with a named error when
`autoscaling.enabled` is true on SQLite or with the gate off). Set CPU and/or memory utilization
targets or add custom metric entries:

```yaml
highAvailability:
  enabled: true          # HA-capable builds only
autoscaling:
  enabled: true
  minReplicas: 2
  maxReplicas: 4
  targetCPUUtilizationPercentage: 70
  targetMemoryUtilizationPercentage: 80
  customMetrics:
    - type: Pods
      pods:
        metric:
          name: ferrofin_active_transcodes
        target:
          type: AverageValue
          averageValue: "2"
  behavior:
    scaleDown:
      stabilizationWindowSeconds: 300
resources:
  requests:
    cpu: 500m
    memory: 512Mi
```

CPU and memory utilization targets require the matching `resources.requests.cpu` and
`resources.requests.memory`; the chart refuses a utilization target without its request because
the HPA cannot compute it. Resource metrics need `metrics-server`; `Pods`, `Object` and `External`
custom metrics need an adapter (for example Prometheus Adapter). The chart renders an
`autoscaling/v2` `HorizontalPodAutoscaler` targeting the Deployment. When it is enabled the HPA
owns the replica count (`replicaCount` is ignored and `Deployment.spec.replicas` is omitted).

For transcoding and session load, prefer **KEDA or a custom metric** over CPU utilization: CPU is
a poor proxy for active transcodes or playback sessions, and a Prometheus Adapter `Pods`/`External`
metric or a KEDA `ScaledObject` scales on the real load. KEDA creates and manages its own HPA, so
leave `autoscaling.enabled: false` and point the `ScaledObject` at the Deployment when KEDA owns
scaling; the HA gate, PostgreSQL database, RWX volumes and rolling-update strategy are still
required.

## Grafana dashboards

With `dashboards.enabled`, the chart renders one ConfigMap holding Ferrofin's three
Grafana dashboards — **Golden Signals** (`ferrofin-golden-signals`), **Deep Dive**
(`ferrofin-deep-dive`) and **Library Scans** (`ferrofin-library-scans`) — for the Grafana
dashboard sidecar that the `grafana` and `kube-prometheus-stack` charts ship
(`sidecar.dashboards.enabled: true`). The sidecar loads every ConfigMap carrying its
label and files it in the folder named by its folder annotation; the defaults match
the sidecar's usual `grafana_dashboard: "1"` label and `grafana_folder` annotation:

```yaml
metrics:
  enabled: true
  serviceMonitor:
    enabled: true
dashboards:
  enabled: true
  folder: Ferrofin
ferrofin:
  config:
    FERROFIN_ENABLE_METRICS: "true"
```

The dashboards pick their Prometheus through a `datasource` variable, so they need no
datasource uid, and every query is scoped to a `job` variable (Golden Signals and Deep
Dive default to the job `ferrofin`, which the ServiceMonitor produces for a release
named `ferrofin`). What each panel shows, and what healthy looks like, is in
[`contrib/metrics/README.md`](../../contrib/metrics/README.md). Server-side metric
settings are ordinary environment variables, e.g. the library-scan histogram buckets:

```yaml
ferrofin:
  config:
    FERROFIN_METRICS_SCAN_DURATION_BUCKETS: "0.01,0.1,1,10,60,300,1800,7200"
```

The JSON files under `dashboards/` are **copies** of `contrib/metrics/grafana-*.json`:
Helm reads only files inside the chart, and tools that render the chart straight from
git (Argo CD, for one) reject a symlink that points outside it. After editing a dashboard in `contrib/metrics/`, copy it
over (`cp contrib/metrics/grafana-*.json charts/ferrofin/dashboards/`); the
`dashboards` test in `apps/ferrofin-server` fails while the copies differ.

## LAN server discovery

Ferrofin answers Jellyfin discovery requests on UDP 7359. `discovery.enabled`
controls chart exposure only; the persisted network setting `AutoDiscovery` controls
whether the application listens and takes effect after restart. The chart creates a
separate UDP Service so HTTP LoadBalancers need not support mixed protocols.
ClusterIP, NodePort, LoadBalancer, ingress and HTTPRoute do not themselves carry LAN
broadcasts to a pod.

For a node attached to the clients' LAN, opt into host networking:

```yaml
hostNetwork: true
strategy:
  type: Recreate
discovery:
  enabled: true
ferrofin:
  config:
    FERROFIN_PUBLISHED_URL: "http://192.168.1.10:8096"
```

Replace the example address with the selected node's reachable LAN address, and use
`nodeSelector` or affinity to keep the pod on that node. The chart sets
`dnsPolicy: ClusterFirstWithHostNet`. Keep one replica and leave TCP 8096 and UDP
7359 free on the node; `Recreate` prevents an upgrade's two pods from competing for
those ports. Node firewall rules must permit the traffic. With host networking,
NetworkPolicy enforcement depends on the CNI; apply host firewall policy as needed.
For ordinary pod networking, the discovery NetworkPolicy rule follows the same
source selectors as HTTP; restrictive selectors may exclude external LAN clients.

A LAN-attached pod network is another option if the CNI delivers broadcasts and
clients can route to the advertised HTTP address. See [deployment and verification
instructions](../../docs/SERVER_DISCOVERY.md). Test from a separate LAN client;
unicast access to a Service IP alone does not establish broadcast discovery.
