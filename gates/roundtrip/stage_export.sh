#!/usr/bin/env bash
# The export stage of a round-trip route, sourced by run.sh: `ferrofin-server export-jellyfin` from the image
# under test, run as an operator runs it once the server has stopped, writes the copy Jellyfin boots on, for the
# layout the route returns to; for one that keeps the configuration apart (debian), its config/ then moves out
# to the directory Jellyfin is given for it, as the operator moves it; and its stored paths, in that layout, its
# schema, its loss report and its backups are checked before Jellyfin opens it (checks_paths.py stored, checks_db.py
# export, backups.py exported).
# On a route whose server ran on PostgreSQL the same command reads that database, and the checks the SQLite copy of
# it (stage_postgres.sh). It uses run.sh's state: kind, ran_at, config_at, returns, jellyfin_config, JELLYFIN_AT,
# SERVER_DIRS, DATABASE_ENV, RT_NETWORK, source_db, media, dst, FIXTURES, and why[] through check, mark and one_shot.
# shellcheck disable=SC2154  # run.sh sets what this reads

# export_stage: status 0 when the export wrote the copy; 1 (with the reason in why[]) when not.
export_stage() {
  local layout=() moved
  [ "$returns" = docker ] || layout=(--layout "$returns")   # the image's layout is the export's default
  # The directories at the paths the server ran on them. The output's parent is a mount of its own, since the
  # export writes <out>.partial beside the output and renames it. A library's size bounds it, as a scan's.
  one_shot export "the export" "${SERVER_DIRS[@]}" "${DATABASE_ENV[@]}" -v "$dst:/route" -- \
    export-jellyfin "${layout[@]}" --out /route/jellyfin
  if [ "${#why[@]}" = 0 ] && [ "$jellyfin_config" != "$dst/jellyfin/config" ] && ! moved=$(mv "$dst/jellyfin/config" "$jellyfin_config" 2>&1); then
    why+=("cannot move the export's config/ out for the $returns layout: $moved")
  fi
  mark Export "the export completes"
  if [ "${#why[@]}" = 0 ]; then
    # where the server ran and the copies that hold it: no exported path may lie under either, and a path the
    # source already stored without a file there is not the export's to resolve
    local copies=(--ran "$ran_at" "$dst/ferrofin")
    [ "$config_at" = - ] || copies+=(--ran "$config_at" "$dst/ferrofin-config")
    check reasons python3 "$HERE/checks_paths.py" stored --db "$dst/jellyfin/data/jellyfin.db" --out "$dst/jellyfin" \
      "${JELLYFIN_AT[@]}" --media "$FIXTURES/$media" --before "$source_db" "${copies[@]}"
    mark Export "every stored path is in the export, none under the directory Ferrofin ran at"
    check reasons python3 "$HERE/checks_db.py" export --db "$dst/jellyfin/data/jellyfin.db" \
      --source "$source_db" --report "$dst/jellyfin/$RT_LOSS_REPORT" --schema "$RT_SCHEMA"
    mark Export "its database has Jellyfin's schema, and its loss report every table of Ferrofin's that held rows"
    if [ "$kind" != scale ]; then   # its Ferrofin made none (stage_ferrofin.sh)
      check reasons python3 "$HERE/backups.py" exported --data-dir "$dst/ferrofin" --out "$dst/jellyfin"
      mark Export "the backup shaped as Jellyfin's is in it, Ferrofin's own only in its source"
    fi
  fi
  [ "${#why[@]}" = 0 ]
}
