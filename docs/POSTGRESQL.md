# Running on PostgreSQL

Ferrofin keeps its database in a SQLite file in the data directory. That needs no setup and is the
right choice for most installs. From version 1.7.0 it can use a PostgreSQL server instead.

This page has the steps. Every setting and option is described in
[CONFIG.md](CONFIG.md#database).

## Should you use it?

Use PostgreSQL when you already run a PostgreSQL server and want Ferrofin's data there, with the
backups, the replication and the monitoring you have for it. It can also help when the data directory
is on storage that several machines mount, such as NFS or CephFS: two servers on different machines
must never open one SQLite file, not even for the length of an upgrade.

Stay on SQLite otherwise. It is one part less to run, and one less that can fail. It is also faster
on one machine: in our tests, the first scan of a library with 10,752 items took 53 seconds with
SQLite and 71 to 96 seconds with PostgreSQL 17. A scan that found nothing new took 1 second with
SQLite and 2 to 4 seconds with PostgreSQL.

What PostgreSQL does not change:

- **One running Ferrofin per database.** It is not high availability: Ferrofin keeps some of its
  state in memory, and a second server on the same database would not see it. Nothing stops you
  from starting one, so take care not to. (The short overlap of two versions during a Kubernetes
  rolling update is fine.)
- **The data directory stays.** Artwork, settings, playlists, trickplay images and backups are
  files in it, with either database.
- **The clients stay the same.** They use the same API, with either database.

One thing differs: PostgreSQL cannot index a very long text, so Ferrofin does not store it there.
The limit is about 2,600 bytes for a tag or a provider ID. It is about half of that for the name of
an item, person, genre or studio, because each is stored twice, once for sorting.

- **A scan** leaves out that one text and keeps the rest of the item. A title or an album gets the
  name of its file or folder instead. The log has one warning per scan, "texts too long for
  PostgreSQL were left out", with the number of items and the first of them.
- **An `.nfo` file** that Ferrofin writes for such an item afterwards does not have the text either,
  even if it was read from that file.
- **An app** that sends such a text gets an error.

## What it needs

- **PostgreSQL 17 or later.**
- **A database of its own**, empty, with the encoding `UTF8`.
- **A user that owns that database.** Ferrofin creates and changes its tables itself.
- **The extension `pg_trgm`, for a quicker search.** It is part of PostgreSQL; some Linux
  distributions have it in a package of its own, `postgresql-contrib`. Ferrofin creates it, and the
  index that a search reads, in the background when it starts. A search finds the same without them,
  but reads every title. When Ferrofin cannot create one of them, the log has a line that says
  "search works without its index" and names the statement. If that is `CREATE EXTENSION`, install
  the package if it is missing, run `CREATE EXTENSION pg_trgm;` in Ferrofin's database as a
  superuser, and start Ferrofin again. In a database with a Turkish or Azerbaijani locale `pg_trgm`
  may take `I` and `i` for two letters, and the index would miss titles: Ferrofin then makes none,
  removes one that a dump brought, and says so in the log.
- **Enough connections.** Ferrofin opens up to `FERROFIN_DB_POOL` connections to read (one per CPU
  core by default), one to write, up to four for per-key configuration writes, and up to eight on
  its coordination pool (lease, claim, transcode-ownership and presence heartbeats and their
  fenced writes). Each server therefore holds up to `FERROFIN_DB_POOL + 13` pooled connections. A
  backup and the "Optimize database" task open one more each while they run. A library scan does
  so for a moment when it has added many items, and a start until the index of the search is there.
  During a Kubernetes rolling update there are two servers, so budget `2 * (FERROFIN_DB_POOL + 13)`
  connections plus those ephemeral ones. PostgreSQL allows 100 connections in all by default
  (`max_connections`), so a high-core host may need to raise `max_connections` or lower
  `FERROFIN_DB_POOL`.
- **No `PGHOST`, `PGPASSWORD` or other variables of PostgreSQL's own clients** where Ferrofin runs
  ([the list](CONFIG.md#database)). It does not start with them.
- **A short way to the PostgreSQL server.** Every query crosses the network between the two, and a
  library scan makes about 40 round trips for each new item. If a round trip takes one millisecond,
  that is about 40 seconds more for 1,000 new items (calculated, not measured). The same machine or
  the same local network is best.
- **A server that is up before Ferrofin starts.** Ferrofin tries once and then exits with an error,
  so have it started again until PostgreSQL answers. The Debian package's unit and Kubernetes do
  that; for Docker, run the container with `--restart unless-stopped`.

## Set it up

Install Ferrofin as usual ([Debian package or tarball](INSTALL.md), [Docker](../README.md#quickstart),
[Helm](../charts/ferrofin/README.md)). For a new server, do steps 1 and 2 before its first start.

### 1. Create the user and the database

As a PostgreSQL administrator, for example with `sudo -u postgres psql` on the database server:

```sql
CREATE ROLE ferrofin LOGIN;
\password ferrofin
CREATE DATABASE ferrofin OWNER ferrofin ENCODING 'UTF8' TEMPLATE template0;
```

`\password` asks for the password, so it is in no history and no log. When Ferrofin runs on another
machine, the PostgreSQL server also has to listen on an address Ferrofin can reach
(`listen_addresses`), and its `pg_hba.conf` has to let this user in from there.

**Do not start Ferrofin on the new database yet if you have an install to keep.** Go to
[Move an install over](#move-an-install-over).

### 2. Tell Ferrofin about it

Keep the password in a file that only Ferrofin can read. No flag takes it, because every user of
the machine can read a command line. When the PostgreSQL server is across a network you do not trust,
read [TLS](#tls) first.

**Debian package or tarball.** Create the file, and put the password in it:

```sh
sudo install -m 640 -o root -g ferrofin /dev/null /etc/ferrofin/database-password
sudoedit /etc/ferrofin/database-password
```

Then add this at the **end** of `/etc/ferrofin/config.toml`. A key below the `[database]` line
belongs to that section, so every other key has to stay above it:

```toml
[database]
backend = "postgres"
host = "db.example"
user = "ferrofin"
name = "ferrofin"
password_file = "/etc/ferrofin/database-password"
```

When PostgreSQL runs on the same machine, `host` can also be the directory of its Unix socket,
`/var/run/postgresql`.

Start the server: `sudo systemctl enable --now ferrofin` after a new installation,
`sudo systemctl restart ferrofin` when it already runs.

**Docker.** Put the settings in a file, `ferrofin.env`:

```
FERROFIN_DATABASE_BACKEND=postgres
FERROFIN_DATABASE_HOST=db.example
FERROFIN_DATABASE_USER=ferrofin
FERROFIN_DATABASE_NAME=ferrofin
FERROFIN_DATABASE_PASSWORD_FILE=/run/secrets/database-password
```

The image runs as uid 1000, so the password file has to belong to that user. Create it, and put the
password in it:

```sh
sudo install -D -m 600 -o 1000 -g 1000 /dev/null /srv/ferrofin/database-password
sudoedit /srv/ferrofin/database-password
```

Add both files to your usual command:

```sh
docker run -d --name ferrofin --restart unless-stopped \
  -p 127.0.0.1:8096:8096 \
  -v ferrofin-data:/data \
  -v /srv/media:/media:ro \
  --env-file ferrofin.env \
  -v /srv/ferrofin/database-password:/run/secrets/database-password:ro \
  ghcr.io/mangoleaf/ferrofin:vX.Y.Z
```

Inside a container `localhost` is the container itself, so name the database server's address. When
PostgreSQL runs in a container too, put both on one Docker network and name that container. Then add
`--network <name>` to every `docker run` on this page.

**Helm.** Set `ferrofin.database` in the values. The password comes from a Secret you create; see
[the chart's README](../charts/ferrofin/README.md#postgresql).

### 3. Check it

The log says `connected to PostgreSQL`, with the server's version and whether the connection uses
TLS. A new database is then a new server, whose administrator `admin` has no password. Open `/web` and
finish the setup wizard, which sets one, before others can reach the server
([First start](../README.md#first-start-the-passwordless-admin)).

## Move an install over

`ferrofin-server database copy` copies the whole database from the SQLite file to PostgreSQL. It
never changes the file, so you can go back to it. Before it keeps the copy, it reads every table
back and compares it.

**Coming from Jellyfin?** Let Ferrofin adopt Jellyfin's database first, on SQLite
([Migrate an existing Jellyfin installation](INSTALL.md#migrate-an-existing-jellyfin-installation)).
Move it to PostgreSQL afterwards.

Plan for the server to be stopped during the copy.

1. **Start the release you will copy with once, on SQLite.** Let it finish starting, then stop it.
   The command refuses a database that another build of Ferrofin last started on, because that
   start is what brings the rows up to date. After an upgrade, start the new release once before
   you copy.

2. **Create the user and the database** ([above](#1-create-the-user-and-the-database)). Do not
   start Ferrofin on them: the copy needs an empty database.

3. **Copy.** First create the password file (on Kubernetes, the
   [Secret](../charts/ferrofin/README.md#postgresql)), as in
   [step 2 above](#2-tell-ferrofin-about-it). Leave the other settings for later. Then, with the
   package or the tarball:

   ```sh
   sudo systemctl stop ferrofin
   sudo -u ferrofin ferrofin-server --config /etc/ferrofin/config.toml \
     database copy --to postgres --to-host db.example --to-user ferrofin --to-name ferrofin \
     --to-password-file /etc/ferrofin/database-password
   ```

   With Docker, use the image that last ran, and mount the data directory as the server's container
   does:

   ```sh
   docker stop ferrofin
   docker run --rm \
     -v ferrofin-data:/data \
     -v /srv/ferrofin/database-password:/run/secrets/database-password:ro \
     ghcr.io/mangoleaf/ferrofin:vX.Y.Z \
     database copy --to postgres --to-host db.example --to-user ferrofin --to-name ferrofin \
     --to-password-file /run/secrets/database-password
   ```

   On Kubernetes, [run it as a Job](#on-kubernetes).

   If the command stops with an error, PostgreSQL keeps nothing and the SQLite file is as it was.
   The error says what to do. (When the connection breaks in the very last step, the copy can be
   complete all the same, and the error says so. Run the command again: if it then says that the
   database is not empty, the first copy was complete.)
   [CONFIG.md](CONFIG.md#copying-the-database-to-postgresql-and-back) describes every case.

4. **Set the rest** of [step 2 above](#2-tell-ferrofin-about-it): the `[database]` section, the env
   file or the chart's values. Start the server. A Docker container keeps the settings it was created
   with, so remove it (`docker rm ferrofin`; the data is in the volume) and create it again with the
   new ones.

5. **Check** that you can sign in, and that your libraries and watch history are there.

The SQLite file stays in the data directory (`/var/lib/ferrofin`, or `/data` in the image), and
nothing uses it any more. It is `ferrofin.db` there. For a database that came from Jellyfin it is
`data/jellyfin.db`, or `jellyfin.db` if it was not in `data`. Keep it until you are sure of the move.

### On Kubernetes

Stop the server: set `replicaCount: 0` in your values, run `helm upgrade`, and wait until the pod is
gone. Then run the command in a Job that mounts the server's data volume. Use the image that last
ran, the server's namespace, and the volume claim the server uses (`kubectl get pvc` lists them):

```yaml
apiVersion: batch/v1
kind: Job
metadata:
  name: ferrofin-database-copy
spec:
  backoffLimit: 0
  template:
    spec:
      restartPolicy: Never
      securityContext:
        fsGroup: 1000
      containers:
        - name: copy
          image: ghcr.io/mangoleaf/ferrofin:vX.Y.Z
          args:
            - database
            - copy
            - --to=postgres
            - --to-host=postgres.example.com
            - --to-user=ferrofin
            - --to-name=ferrofin
            - --to-password-file=/etc/ferrofin/database/password
          volumeMounts:
            - name: data
              mountPath: /data
            - name: password
              mountPath: /etc/ferrofin/database
              readOnly: true
      volumes:
        - name: data
          persistentVolumeClaim:
            claimName: ferrofin-config
        - name: password
          secret:
            secretName: ferrofin-database
```

```sh
kubectl apply -n ferrofin -f ferrofin-database-copy.yaml
kubectl logs -n ferrofin --follow job/ferrofin-database-copy
```

The log ends with what the command did. Kubernetes keeps a finished Job. Delete it before you run
another one, also after an error:

```sh
kubectl delete -n ferrofin job/ferrofin-database-copy
```

Then set `ferrofin.database` and `replicaCount: 1` in your values and run `helm upgrade`, which starts
the server again.

## Go back to SQLite

A server that has run on PostgreSQL leaves the file `ferrofin-on-postgresql` in its data directory.
While that file is there, Ferrofin does not start on SQLite. Otherwise lost settings could put you
back on the old database without a word. So it is not enough to remove the PostgreSQL settings. There
are two ways back.

**With everything that was done on PostgreSQL.** Copy the other way:

1. After an upgrade, start the new release once first, as for the move. Then stop the server, and
   leave the PostgreSQL settings in place.

2. Move the old file out of the data directory, because the command never replaces a database. If the
   database came from Jellyfin, name `data/jellyfin.db*` or `jellyfin.db*` instead of `ferrofin.db*`.

3. Run the copy.

With the package or the tarball, these are all the commands:

```sh
sudo systemctl stop ferrofin
sudo install -d -m 700 /var/lib/ferrofin-old-sqlite
sudo sh -c 'mv /var/lib/ferrofin/ferrofin.db* /var/lib/ferrofin-old-sqlite/'
sudo -u ferrofin ferrofin-server --config /etc/ferrofin/config.toml database copy --to sqlite
```

With Docker:

```sh
docker stop ferrofin
sudo install -d -m 700 -o 1000 -g 1000 /srv/ferrofin-old-sqlite
docker run --rm \
  -v ferrofin-data:/data \
  -v /srv/ferrofin-old-sqlite:/old \
  --entrypoint sh \
  ghcr.io/mangoleaf/ferrofin:vX.Y.Z -c 'mv /data/ferrofin.db* /old/'
docker run --rm \
  -v ferrofin-data:/data \
  --env-file ferrofin.env \
  -v /srv/ferrofin/database-password:/run/secrets/database-password:ro \
  ghcr.io/mangoleaf/ferrofin:vX.Y.Z database copy --to sqlite
```

On Kubernetes, do the same with two runs of [the Job above](#on-kubernetes). For the move, give the
container `command: ["sh", "-c", "mv /data/ferrofin.db* /old/"]` in place of `args`, and mount a volume
at `/old` that stays when the Job is gone, such as another claim (not an `emptyDir`). For the copy,
use the arguments `database`, `copy` and `--to=sqlite`, and the server's settings as variables, as
[below](#when-the-database-is-lost).

When the copy is complete, the command removes `ferrofin-on-postgresql`. Then remove the PostgreSQL
settings and start the server. (Create a Docker container again without them. For the chart, take
`ferrofin.database` out of your values.)

**With the old file as it is,** without anything done since the move. Stop the server, remove the
PostgreSQL settings, delete the file `ferrofin-on-postgresql`, and start the server.

With the package or the tarball, this deletes the file:

```sh
sudo rm /var/lib/ferrofin/ferrofin-on-postgresql
```

With Docker:

```sh
docker run --rm -v ferrofin-data:/data --entrypoint rm \
  ghcr.io/mangoleaf/ferrofin:vX.Y.Z /data/ferrofin-on-postgresql
```

On Kubernetes, run [the Job above](#on-kubernetes) with
`command: ["rm", "/data/ferrofin-on-postgresql"]` in place of `args`.

## Go back to Jellyfin

`export-jellyfin` makes a new data directory for Jellyfin 12.4's docker image from an install on
PostgreSQL too, in one command and without a copy to SQLite first. It only reads PostgreSQL and
Ferrofin's data directory. [Export to Jellyfin](EXPORT.md) says what to do before and after, how much
room it needs and what is left behind, so read that first.

Before every release this way back is tested with small, invented libraries on PostgreSQL 17. It is
not tested with a real library, a database that an earlier Ferrofin release wrote, another version of
PostgreSQL or Jellyfin, or TLS to the PostgreSQL server.
[The whole list](EXPORT.md#what-is-tested-and-what-is-not) is there too.

Stop the server, and give the command the server's own settings. With the package or the tarball:

```sh
sudo systemctl stop ferrofin
sudo install -d -o ferrofin -g ferrofin /srv/jellyfin-export
sudo -u ferrofin ferrofin-server --config /etc/ferrofin/config.toml \
  export-jellyfin --out /srv/jellyfin-export/jellyfin
```

With Docker:

```sh
docker stop ferrofin
sudo install -d -o 1000 -g 1000 /srv/jellyfin-export
docker run --rm \
  -v ferrofin-data:/data \
  -v /srv/media:/media:ro \
  -v /srv/jellyfin-export:/export \
  --env-file ferrofin.env \
  -v /srv/ferrofin/database-password:/run/secrets/database-password:ro \
  ghcr.io/mangoleaf/ferrofin:vX.Y.Z export-jellyfin --out /export/jellyfin
```

On Kubernetes, use [the Job above](#on-kubernetes) with the arguments `export-jellyfin`, `--out` and
`/export/jellyfin`, a volume for the output at `/export` that stays when the Job is gone, your media
where the server has them, and the server's settings as variables, as
[below](#when-the-database-is-lost).

You can also go step by step: [go back to SQLite](#go-back-to-sqlite) with everything that was done on
PostgreSQL, start Ferrofin on it once, stop it, and
[export from there](EXPORT.md#export).

## Backups

Two kinds, and you want both:

| | What it holds | How |
|---|---|---|
| **Ferrofin's own backup** | the database, and the settings and other files you tick | **Dashboard → Backups**, by hand |
| **A PostgreSQL dump** | the database only | `pg_dump`, which you can run on a schedule |

Ferrofin does not make backups on a schedule. With either kind, back up the data directory too: it
holds the artwork and Ferrofin's own backups. For one of its own, Ferrofin needs free space in the
data directory: twice what the database takes on the PostgreSQL server, and at least 5 GiB.

`pg_dump` can run while the server runs. Its version has to be the PostgreSQL server's or later. It
asks for the password; for a schedule, put it in a
[`.pgpass` file](https://www.postgresql.org/docs/current/libpq-pgpass.html):

```sh
pg_dump --host db.example --username ferrofin --format custom --file ferrofin.dump ferrofin
```

**Before you upgrade Ferrofin, make a dump.** Ferrofin makes no copy of a PostgreSQL database before
an upgrade changes it. An older Ferrofin does not start on a database that a newer one has upgraded,
so the dump is your way back.

### Restore a dump

Stop the server. Restore into a new, empty database, not over the old one:

```sh
createdb --host db.example --username postgres --owner ferrofin --encoding UTF8 --template template0 ferrofin_restored
pg_restore --host db.example --username ferrofin --dbname ferrofin_restored ferrofin.dump
vacuumdb --host db.example --username ferrofin --analyze-only --schema public ferrofin_restored
```

The last command has PostgreSQL collect the statistics it needs to answer quickly; a dump does not
bring them all. Then set `name = "ferrofin_restored"` and start the server.

A dump of a database with the index of the search also holds the extension
[`pg_trgm`](#what-it-needs). When the user may not create it, or the server does not have it,
`pg_restore` reports errors about it and the index `FerrofinIX_BaseItems_Search_Trigram`, and
restores everything else. The server starts without the index. To have it too, install the
extension's package if it is missing, and run `CREATE EXTENSION pg_trgm;` in the new database as a
superuser before `pg_restore`, which then reports one error, about the extension's comment, which
changes nothing.

### Restore a backup from the dashboard

**Dashboard → Backups** restores a backup as it does on SQLite. What a restore replaces and how much
room it needs is in [CONFIG.md](CONFIG.md#backups-on-postgresql).

PostgreSQL does not take a backup made before version 1.7.0. Restore such a backup on a Ferrofin that
runs on SQLite in a data directory of its own, start this release there once, and
[move that install over](#move-an-install-over).

### When the database is lost

Create an empty database again with the `CREATE DATABASE` command
[above](#1-create-the-user-and-the-database), and the user too if it is gone. The server does not
start on it, because a server that has been set up must not come up empty. Fill it from a dump, with
the `pg_restore` and `vacuumdb` commands [above](#restore-a-dump) and this database's name, or from
one of Ferrofin's own backups, made with version 1.7.0 or later. Stop the server for that:

```sh
sudo systemctl stop ferrofin
sudo -u ferrofin ferrofin-server --config /etc/ferrofin/config.toml database restore \
  /var/lib/ferrofin/data/backups/ferrofin-backup-20260101-000000.zip
sudo systemctl start ferrofin
```

With Docker:

```sh
docker stop ferrofin
docker run --rm \
  -v ferrofin-data:/data \
  --env-file ferrofin.env \
  -v /srv/ferrofin/database-password:/run/secrets/database-password:ro \
  ghcr.io/mangoleaf/ferrofin:vX.Y.Z \
  database restore /data/data/backups/ferrofin-backup-20260101-000000.zip
docker start ferrofin
```

On Kubernetes, use [the Job above](#on-kubernetes) with these arguments, and the server's settings as
variables of its container:

```yaml
          args:
            - database
            - restore
            - /data/data/backups/ferrofin-backup-20260101-000000.zip
          env:
            - name: FERROFIN_DATABASE_BACKEND
              value: postgres
            - name: FERROFIN_DATABASE_HOST
              value: postgres.example.com
            - name: FERROFIN_DATABASE_USER
              value: ferrofin
            - name: FERROFIN_DATABASE_NAME
              value: ferrofin
            - name: FERROFIN_DATABASE_PASSWORD_FILE
              value: /etc/ferrofin/database/password
```

This restores the database alone. When the settings and other files are lost too, start the server
afterwards and restore the same backup from the dashboard.

## What Ferrofin sets for its connections

Ferrofin sets these for its own connections and leaves your server's configuration alone:

- **`synchronous_commit = off`.** Ferrofin does not wait until each change is on the disk. If the
  PostgreSQL server crashes or loses power, the last moments of changes can be lost, such as a
  playback position. The database is not damaged by it. A crash of Ferrofin alone loses nothing
  that was saved.
- **`jit = off`.** PostgreSQL would otherwise spend longer preparing some of Ferrofin's queries than
  running them.
- **`lock_timeout`.** A write gives up after waiting 30 seconds for a lock.

Its connections are named `Ferrofin` in `pg_stat_activity` (`application_name`), and
`Ferrofin database copy` during a copy or `database restore`.

## TLS

By default (`ssl_mode = "prefer"`) the connection is encrypted when the PostgreSQL server offers it,
and nobody checks whose server it is. Over a network you do not trust, use `verify-full`. It
encrypts, and checks that the certificate comes from an authority you trust and names the host:

```toml
[database]
# ... the settings from above, and:
ssl_mode = "verify-full"
ssl_root_cert = "/etc/ferrofin/postgres-ca.crt"
```

`ssl_root_cert` is the certificate authority's file, in PEM form. You do not need it when the
operating system already trusts that authority. `host` has to be a name in the server's certificate.

With Docker, set `FERROFIN_DATABASE_SSL_MODE` and `FERROFIN_DATABASE_SSL_ROOT_CERT`, and mount the
file as you mount the password. The chart has
[`sslMode` and `sslRootCert`](../charts/ferrofin/README.md#postgresql).
`database copy --to postgres` takes `--to-ssl-mode` and `--to-ssl-root-cert` beside its other options.

## PgBouncer

Ferrofin keeps its connections open and reuses them, so it does not need PgBouncer. Connect it to
PostgreSQL directly if you can. If you cannot, change three things:

1. In `pgbouncer.ini`, let Ferrofin's connections in. PgBouncer refuses them otherwise, and Ferrofin
   stops with `SQLSTATE 08P01`:

   ```ini
   ignore_startup_parameters = extra_float_digits, options
   ```

2. PgBouncer then drops [the settings](#what-ferrofin-sets-for-its-connections) Ferrofin asks for.
   Set them for the user instead:

   ```sql
   ALTER ROLE ferrofin SET jit = off;
   ALTER ROLE ferrofin SET synchronous_commit = off;
   ALTER ROLE ferrofin SET lock_timeout = '30s';
   ```

3. Use `pool_mode = session`. When Ferrofin starts and when it copies a database, it holds locks for
   longer than one transaction, and the other pool modes may hand its connection to another client
   in between.

An upgrade then waits up to 30 seconds per try for a lock, not 3, and an old version that still
runs waits as long.

This was tried with PgBouncer 1.26 and a small library only.

## When PostgreSQL goes away

Ferrofin keeps running when PostgreSQL stops, and goes on by itself when it is back. Until then
requests fail and `/health/ready` answers 503. `/health/live` keeps answering 200, so Kubernetes takes
the pod out of service and does not restart it. A request in the moment of the restart can fail once.

A Ferrofin that starts while PostgreSQL is away exits with an error instead, and has to be started
again ([above](#what-it-needs)).

## When Ferrofin does not start

The reason is in the last lines it prints, after `Error:` or `Caused by:`. Read them with
`journalctl -u ferrofin`, `docker logs ferrofin` or `kubectl logs`. A message names each setting by its
key in `config.toml` and its variable, such as `database.host (FERROFIN_DATABASE_HOST)`. For a pod
that Kubernetes keeps restarting, `kubectl logs --previous` shows the last failed start.

### The settings do not fit together

| The message | What to do |
|---|---|
| ``invalid database.backend (FERROFIN_DATABASE_BACKEND): expected `sqlite` or `postgres` `` | Correct the value. It is `postgres`, not `postgresql`. |
| `invalid database.port (FERROFIN_DATABASE_PORT): expected a port number from 1 to 65535` | Correct the value. For most mistakes in a flag or in `config.toml` the message is another one, which names the setting too. |
| `invalid database.ssl_mode (FERROFIN_DATABASE_SSL_MODE): expected one of disable, prefer, require, verify-ca, verify-full` | Correct the value. |
| ``PostgreSQL settings set while database.backend (FERROFIN_DATABASE_BACKEND) is `sqlite`: …`` | To use PostgreSQL, set the backend to `postgres`. To stay on SQLite, remove the settings the message lists. |
| ``PostgreSQL settings missing while database.backend (FERROFIN_DATABASE_BACKEND) is `postgres`: …`` | Set the ones the message lists: host, user and name are all needed. |
| `database.password (FERROFIN_DATABASE_PASSWORD) and database.password_file (FERROFIN_DATABASE_PASSWORD_FILE) are both set: set only one` | Remove one of the two. |
| `cannot read database.password_file (FERROFIN_DATABASE_PASSWORD_FILE)` | The file does not exist, or the user Ferrofin runs as may not read it. If Docker mounted a file that did not exist, it made a directory of that name: remove it and create the file. |
| `database.password_file (FERROFIN_DATABASE_PASSWORD_FILE) is empty` | Put the password in the file. |
| `` `database` must be a table, `[database]`, with its settings below it `` | `config.toml` has a line `database = …`. Write a `[database]` section instead. |
| ``… set in the environment, which would change the connection behind the `[database]` settings: unset it, and use those settings`` | Variables of PostgreSQL's own clients, such as `PGHOST` or `PGPASSWORD`, are set where Ferrofin runs. Remove the ones the message names. |

### It cannot connect

These start with `cannot use the PostgreSQL database:`.

| The message | What to do |
|---|---|
| `no PostgreSQL server answered at database.host (FERROFIN_DATABASE_HOST) and database.port (FERROFIN_DATABASE_PORT): …` | Check that PostgreSQL runs, that host and port are right, and that no firewall is in between. The end of the message says how it failed. |
| `the server refused the password: check …` | The user or the password is wrong. PostgreSQL gives the same answer for a user that does not exist. |
| ``the server refused the login: it has no such user, or its `pg_hba.conf` does not allow this user, database, address or TLS mode; check …`` | Add a line for this user, database and address to `pg_hba.conf`, and reload PostgreSQL. If the line starts with `hostssl`, the connection needs TLS. |
| `the server has no such database: check database.name (FERROFIN_DATABASE_NAME)` | Create the database, or correct the name. |
| `database.user (FERROFIN_DATABASE_USER) may not connect to the database in database.name (FERROFIN_DATABASE_NAME)` | `GRANT CONNECT ON DATABASE … TO …`, or make the user its owner. |
| ``the server has no connection left: raise its `max_connections`, or lower `db_pool` (FERROFIN_DB_POOL)`` | As it says. Each server holds up to `db_pool` read connections plus 13 fixed pooled connections (one writer, four configuration, eight coordination); two servers during a rolling update need `2 * (db_pool + 13)` plus ephemeral ones. A limit on the user (`CONNECTION LIMIT`) gives the same message. |
| `the server at database.host (FERROFIN_DATABASE_HOST) is starting up or shutting down` | Start Ferrofin again in a moment. |
| `the server refused the connection with SQLSTATE …; its log says why` | Read PostgreSQL's log. `08P01` comes from [PgBouncer](#pgbouncer). |
| `the TLS connection failed: …` | `server does not support TLS`: turn TLS on in PostgreSQL, or use `prefer`. `UnknownIssuer`: name the authority that signed the server's certificate in `ssl_root_cert`. `certificate not valid for name`: set `host` to a name in the certificate. |
| `cannot read database.ssl_root_cert (FERROFIN_DATABASE_SSL_ROOT_CERT): …` | The file does not exist, or Ferrofin may not read it. |
| `database.ssl_root_cert (FERROFIN_DATABASE_SSL_ROOT_CERT) holds no PEM certificate` | The file has another format, or is not a certificate. |

### It cannot use the database

| The message | What to do |
|---|---|
| `the server at database.host (FERROFIN_DATABASE_HOST) runs PostgreSQL …; Ferrofin needs 17 or later` | Upgrade the PostgreSQL server, or use another one. |
| ``the database's encoding is …, not UTF8: name one created with `ENCODING 'UTF8'` in …`` | Create the database again as [above](#1-create-the-user-and-the-database). |
| ``the database has no schema on the search path of database.user (FERROFIN_DATABASE_USER): create one, or set the user's `search_path` `` | `CREATE SCHEMA public AUTHORIZATION ferrofin;` in that database. |
| ``database.user (FERROFIN_DATABASE_USER) may not create tables in the schema `…`: …`` | `ALTER DATABASE ferrofin OWNER TO ferrofin;` |
| `it holds … table(s) that Ferrofin did not create, … among them: name an empty database in …` | Another program uses this database. Create one for Ferrofin alone. |
| `… waited for a lock 10 times, 3s each, and another session still holds it. …` | Another session uses the database: a `database copy` that is still running, another Ferrofin, or a `psql` session with an open transaction. The message has a query that lists them. End it, then start Ferrofin again. |
| `migration … was previously applied but is missing in the resolved migrations` | A newer Ferrofin has upgraded this database. Start that version, or go back with the [dump](#restore-a-dump) you made before the upgrade. |
| ``This server has been set up before (…), but the PostgreSQL database `…` on `…` holds no user. …`` | The data directory belongs to a server that was in use, and this database is empty. Correct the database's name, [copy the SQLite database](#move-an-install-over) to it, or [restore a backup](#when-the-database-is-lost). |

### It would use the old SQLite database

| The message | What to do |
|---|---|
| `this data directory's server last ran on a PostgreSQL database (… says so), and without that database's settings Ferrofin would use the SQLite database … instead, which holds nothing done since. …` | The PostgreSQL settings are missing, or the backend is `sqlite`. Set them again. If you want to leave PostgreSQL, see [Go back to SQLite](#go-back-to-sqlite). `database copy --to postgres` and `export-jellyfin` stop with the same message. |

### A restore you started from the dashboard failed

When nothing was replaced, the server starts as before, and **Dashboard → Activity** says why the
restore failed. When it stopped in the middle, that start ends with `the scheduled backup restore failed
part-way and the data directory may be partly restored: …`. The next start goes ahead. Restore the
same backup again then, to complete it.

`database copy` and `database restore` have messages of their own. Each says what to do, and
[CONFIG.md](CONFIG.md#copying-the-database-to-postgresql-and-back) has the rules behind them.
