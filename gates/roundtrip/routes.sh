#!/usr/bin/env bash
# The round trip's routes, sourced by run.sh. A route is one record, everything that makes it differ from the
# others in its own fields:
#   1. its name, the fixture's without "jellyfin-", then -to-<layout> when it returns to another layout than
#      Jellyfin's image's (8.), so a fixture can have a route for each
#   2. the fixture directory: one gates/adoption/build-fixtures.sh builds
#   3. the generation Ferrofin adopts it as (the boot log's, as in gates/adoption/run.sh's FIXTURE_TABLE)
#   4. the build log, as <it>.server.log under the fixtures, of that Jellyfin release's own first start on the
#      route's source: the code migrations it ran, less those the source's history records and those the export
#      records as applied (checks_boot.py), are the ones Jellyfin must run on the export (none on the native
#      route). It is the log of the fixture of that release built from the source where there is one, the first
#      start build-fixtures.sh gives the source
#      (oracle/first-start-12.4/<fixture>; gates/adoption/synthetic.py FIRST_STARTS), or, for a source that
#      release wrote itself, that source's own build log. A messy or scale copy has its source's.
#   5. the data directory Ferrofin runs at, and the export reads it at
#   6. its configuration directory, when it is not the data directory's config/ ("-"): a fixture Jellyfin
#      wrote in another layout (synthetic-ready.json's "layout") has its config/ moved there, as a package
#      migration does (gates/adoption/lib.sh ADOPTION_MOVED_*)
#   7. its kind, as the adoption gate's report names it: path (an upgrade path or a fresh install, on the
#      fixtures' media/), messy (messy.py's copies, on media-messy/), scale (scale.py's copy, on
#      media-scale/: adopted, exported and started on with no scan or usage stage, stage_ferrofin.sh says why;
#      its time and size are recorded, not gated) or native (a database Ferrofin created itself, on media/: no
#      fixture and no generation ("-"), its source built by Ferrofin's first start (stage_ferrofin.sh), and the
#      first start of the fresh install whose history its export records, on which Jellyfin runs nothing; its
#      route also runs the version-drift guard, stage_drift.sh)
#   8. the layout Jellyfin returns to: docker, its image's (/config, with the cache at /cache), or debian, the
#      Debian package's four directories (lib.sh RT_DEBIAN_*), for which the export is run with --layout debian,
#      its config/ moved out to a directory of its own, as an operator moves it (stage_export.sh), and each
#      directory mounted and named in its JELLYFIN_*_DIR variable (run.sh)
#   9. how it goes through PostgreSQL, when it does (its name then ends in -postgres or -postgres-steps); a route
#      without this field stays on SQLite. direct: once Ferrofin has adopted and scanned the copy on SQLite, its
#      database is copied to a PostgreSQL server of the route's own (`database copy --to postgres`), everything
#      after that runs there, and the export reads it from there, with the SQLite file it no longer uses still in
#      the data directory; the native route's Ferrofin starts on PostgreSQL at once. steps: the same, but the
#      database is copied back (`database copy --to sqlite`) and started on once before the export, which reads the
#      SQLite file (stage_postgres.sh)
# Every route returns to the same Jellyfin release (rt_jellyfin_image): a route whose Ferrofin runs elsewhere than
# Jellyfin is one whose stored paths the export must rewrite.
# shellcheck disable=SC2034  # read by run.sh
ROUNDTRIP_ROUTES=(
  "10.11.8|jellyfin-10.11.8|10.11.8|jellyfin-12.4-from-10|/data|-|path|docker"
  "10.11.9|jellyfin-10.11.9|10.11.8|oracle/first-start-12.4/jellyfin-10.11.9|/data|-|path|docker"
  "10.11.10|jellyfin-10.11.10|10.11.11|oracle/first-start-12.4/jellyfin-10.11.10|/data|-|path|docker"
  "10.11.11|jellyfin-10.11.11|10.11.11|oracle/first-start-12.4/jellyfin-10.11.11|/data|-|path|docker"
  "12.0|jellyfin-12.0|12.0.0|oracle/first-start-12.4/jellyfin-12.0|/data|-|path|docker"
  "12.1-from-10|jellyfin-12.1-from-10|12.1.0|oracle/first-start-12.4/jellyfin-12.1-from-10|/data|-|path|docker"
  "12.1-from-12|jellyfin-12.1-from-12|12.1.0|oracle/first-start-12.4/jellyfin-12.1-from-12|/data|-|path|docker"
  "12.2-from-10|jellyfin-12.2-from-10|12.2.0|oracle/first-start-12.4/jellyfin-12.2-from-10|/data|-|path|docker"
  "12.2-from-12|jellyfin-12.2-from-12|12.2.0|oracle/first-start-12.4/jellyfin-12.2-from-12|/data|-|path|docker"
  "12.2-from-121|jellyfin-12.2-from-121|12.2.0|oracle/first-start-12.4/jellyfin-12.2-from-121|/data|-|path|docker"
  "12.2-fresh|jellyfin-12.2-fresh|12.2.0|oracle/first-start-12.4/jellyfin-12.2-fresh|/data|-|path|docker"
  "12.3-from-122|jellyfin-12.3-from-122|12.2.0|jellyfin-12.4-from-123|/data|-|path|docker"
  "12.3-from-10|jellyfin-12.3-from-10|12.2.0|oracle/first-start-12.4/jellyfin-12.3-from-10|/data|-|path|docker"
  "12.3-fresh|jellyfin-12.3-fresh|12.2.0|oracle/first-start-12.4/jellyfin-12.3-fresh|/data|-|path|docker"
  "12.4-from-123|jellyfin-12.4-from-123|12.2.0|jellyfin-12.4-from-123|/config|-|path|docker"
  "12.4-from-10|jellyfin-12.4-from-10|12.2.0|jellyfin-12.4-from-10|/data|-|path|docker"
  "12.4-fresh|jellyfin-12.4-fresh|12.2.0|jellyfin-12.4-fresh|/data|-|path|docker"
  "12.4-debian|jellyfin-12.4-debian|12.2.0|jellyfin-12.4-debian|/var/lib/ferrofin|/etc/ferrofin|path|docker"
  "native|-|-|jellyfin-12.4-fresh|/data|-|native|docker"
  "10.11.11-messy|jellyfin-10.11.11-messy|10.11.11|oracle/first-start-12.4/jellyfin-10.11.11|/data|-|messy|docker"
  "12.4-messy|jellyfin-12.4-messy|12.2.0|jellyfin-12.4-from-123|/data|-|messy|docker"
  "10.11.11-scale|jellyfin-10.11.11-scale|10.11.11|oracle/first-start-12.4/jellyfin-10.11.11|/data|-|scale|docker"
  "10.11.11-postgres|jellyfin-10.11.11|10.11.11|oracle/first-start-12.4/jellyfin-10.11.11|/data|-|path|docker|direct"
  "10.11.11-postgres-steps|jellyfin-10.11.11|10.11.11|oracle/first-start-12.4/jellyfin-10.11.11|/data|-|path|docker|steps"
  "native-postgres|-|-|jellyfin-12.4-fresh|/data|-|native|docker|direct"
)
