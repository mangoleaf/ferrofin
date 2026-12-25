#!/usr/bin/env bash
# What the Ferrofin stage of a round-trip route does more when the route goes through PostgreSQL (routes.sh, its last
# field), sourced by run.sh: a PostgreSQL server of the route's own, `ferrofin-server database copy` from the image
# under test as an operator runs it, there and back, and a SQLite copy of what Ferrofin stopped with for the checks
# that read the source's rows (source_db). The SQLite file the server used before the copy stays in the data
# directory: the export must not take it for the server's database, and the gate's own requests read their
# credentials there (api.py). That the server used PostgreSQL is taken from the databases, never from the server's
# word: its connections as PostgreSQL lists them, and SQLite files that are byte for byte what they were. It uses
# run.sh's state: WORK, route, database, dst, SERVER_DIRS, DATABASE_ENV, RT_NETWORK, source_db, the settings, TAG,
# MADE, and why[] through check, mark and one_shot.
# shellcheck disable=SC2034,SC2154  # run.sh sets what this reads, and reads what this sets

# postgres_start: start the route's PostgreSQL server, and put the settings that name it in POSTGRES (for a server, as
# FERROFIN_DATABASE_*) and POSTGRES_TO (for a copy into it, as FERROFIN_DATABASE_TO_*).
postgres_start() {
  local cid=$dst/postgres.cid name address setting
  name=$(rt_name "$RUN_ID" "$route" postgres)
  MADE+=("$cid")
  if ! address=$(rt_postgres "$name" "$cid" "$READY_TIMEOUT" 2>"$dst/postgres-start.err"); then
    why+=("PostgreSQL did not start: $(head -c 300 "$dst/postgres-start.err")")   # as for the servers' start errors
    rt_docker logs "$name" > "$dst/postgres.log" 2>&1
  fi
  [ -s "$dst/postgres-start.err" ] || rm -f -- "${dst:?}/postgres-start.err"
  mark Ferrofin "a PostgreSQL server for the route"
  POSTGRES=(-e FERROFIN_DATABASE_BACKEND=postgres) POSTGRES_TO=()
  for setting in HOST="$address" USER=ferrofin NAME=ferrofin PASSWORD=ferrofin; do
    POSTGRES+=(-e "FERROFIN_DATABASE_$setting") POSTGRES_TO+=(-e "FERROFIN_DATABASE_TO_$setting")
  done
}

# on_postgres: from here on the route's server and its export use the PostgreSQL database, and no SQLite file.
on_postgres() { DATABASE_ENV=("${POSTGRES[@]}") RT_NETWORK=bridge sqlite_before=$(sqlite_files); }

# sqlite_files: the digest and path of each SQLite database in the data directory, and of each write-ahead log that
# holds something (a reader leaves an empty one).
sqlite_files() {
  find "$dst/ferrofin" -type f \( -name '*.db' -o -name '*.db-wal' -size +0 \) -exec sha256sum {} + | sort -k 2
}

# connected_to_postgres: a check, while the server runs: PostgreSQL lists its connections, by the name it gives them
# (crates/ferrofin-db/src/postgres.rs, SERVER_NAME).
connected_to_postgres() {
  local held
  held=$(rt_docker exec "$(rt_name "$RUN_ID" "$route" postgres)" psql -U ferrofin -d ferrofin -Atc \
    "SELECT count(*) FROM pg_stat_activity WHERE datname = 'ferrofin' AND application_name = 'Ferrofin'" 2>&1)
  [[ $held =~ ^[1-9][0-9]*$ ]] || why+=("PostgreSQL lists no connection of the server's (${held:0:300})")
  mark Ferrofin "PostgreSQL lists the server's connections"
}

# as_on_sqlite: a check: Ferrofin's answers equal those of the same route on SQLite, when this run had it before. The
# later checks compare Jellyfin with Ferrofin, and pass on what both have lost.
as_on_sqlite() {
  local other=$WORK/${route%%-postgres*}/oracle.txt
  [ -s "$other" ] && [ -s "$dst/oracle.txt" ] || return 0
  diff <(adoption_normalise "$other") <(adoption_normalise "$dst/oracle.txt") >/dev/null ||
    why+=("Ferrofin answers otherwise than on SQLite (diff $other $dst/oracle.txt)")
  mark Ferrofin "its answers equal the same route's on SQLite"
}

# no_sqlite_written: a check, once the server on PostgreSQL has stopped: no SQLite file appeared or changed.
no_sqlite_written() {
  local changed
  changed=$(diff <(printf '%s\n' "$sqlite_before") <(sqlite_files) | grep '^[<>] .' | awk '{print $3}' | sort -u)
  [ -z "$changed" ] || why+=("the server on PostgreSQL wrote a SQLite file: ${changed//$'\n'/, }")
  mark Ferrofin "no SQLite file written while it ran on PostgreSQL"
}

# copy_database <role> <what> <docker run arguments…> -- <backend>: `database copy --to <backend>`, a check named <what>.
copy_database() {
  local options=("${@:3:$#-4}")
  RT_NETWORK=bridge one_shot "$1" "the copy" "${options[@]}" -- database copy --to "${!#}"
  mark Ferrofin "$2"
}

# to_postgres: the stopped server's SQLite file, copied to PostgreSQL. The file stays where it is.
to_postgres() {
  copy_database to-postgres "its database copied to PostgreSQL" "${SERVER_DIRS[@]}" "${POSTGRES_TO[@]}" -- postgres
  on_postgres
}

# from_postgres <directory>: the stopped server's PostgreSQL database, copied to <directory>/ferrofin.db, which the
# copy reads back and compares with its source.
from_postgres() {
  mkdir -p "$1" || why+=("cannot create $1")
  copy_database "to-${1##*/}" "its PostgreSQL database copied to a SQLite file, for the checks" "${POSTGRES[@]}" \
    -e FERROFIN_DATA_DIR=/copy -v "$1:/copy" -- sqlite
}

# native_on_postgres: a native route's first server, seeded, stops, and starts again beside a SQLite copy of its
# database, where the gate reads its credentials: an install that never ran on SQLite has no such file, so
# without_sqlite takes it away before the export.
native_on_postgres() {
  connected_to_postgres
  ferrofin_boot_log ferrofin-seeded-boot.log ''
  ferrofin_stop ferrofin-seeded.log
  [ "${#why[@]}" = 0 ] || return 0
  no_sqlite_written
  from_postgres "$dst/seeded"
  [ "${#why[@]}" = 0 ] || return 0
  cp "$dst/seeded/ferrofin.db" "$dst/ferrofin/data/jellyfin.db" || { why+=("cannot copy the seeded database"); return 0; }
  sqlite_before=$(sqlite_files)
  ferrofin_start ferrofin-again
}

# without_sqlite: a check: the data directory of a native route holds no SQLite database when it is exported.
without_sqlite() {
  rm -f -- "${dst:?}"/ferrofin/data/jellyfin.db "${dst:?}"/ferrofin/data/jellyfin.db-{wal,shm}
  local left; left=$(sqlite_files)
  [ -z "$left" ] || why+=("the data directory holds a SQLite database: $left")
  mark Ferrofin "no SQLite database in its data directory"
}

# after_postgres: what the export and the checks read once the server on PostgreSQL has stopped.
after_postgres() {
  no_sqlite_written
  if [ "$database" = steps ]; then back_to_sqlite; return; fi
  from_postgres "$dst/stopped"
  source_db=$dst/stopped/ferrofin.db
}

# back_to_sqlite: the way back in steps, as docs/EXPORT.md gives them: the old SQLite file moved away, the database
# copied into the data directory, and one start on it.
back_to_sqlite() {
  local file
  mkdir -p "$dst/before"
  for file in "$dst"/ferrofin/data/jellyfin.db*; do mv "$file" "$dst/before/" || why+=("cannot move $file away"); done
  copy_database to-sqlite "its PostgreSQL database copied back to SQLite" "${SERVER_DIRS[@]}" "${POSTGRES[@]}" -- sqlite
  DATABASE_ENV=() RT_NETWORK=none
  [ "${#why[@]}" = 0 ] || return 0
  ferrofin_start ferrofin-again
  # after the start, which an operator's has not: where the checks look, as on the native route
  ln -s ../ferrofin.db "$dst/ferrofin/data/jellyfin.db" || why+=("cannot link data/jellyfin.db to its ferrofin.db")
  [ "${#why[@]}" != 0 ] || ferrofin_settle
  [ "${#why[@]}" != 0 ] || ferrofin_boot_log ferrofin-again-boot.log ''
  ferrofin_stop ferrofin-again.log
}
