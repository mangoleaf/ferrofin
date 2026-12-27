#!/usr/bin/env bash
# Functions shared by gates/adoption/run.sh and gates/adoption/smoke.sh. Sourced, never executed: nothing
# here touches docker or the network, which is what lets gates/adoption/tests/*.bats drive every
# check with canned logs, smoke outputs and throwaway SQLite files.
# shellcheck source=gates/lib.sh
. "$(dirname "${BASH_SOURCE[0]}")/../lib.sh"

# Probe answers that legitimately differ between Ferrofin and Jellyfin, or between two boots.
ADOPTION_IGNORE='/System/Info|/ScheduledTasks|/Plugins|/Devices|/Library/VirtualFolders|/System/ActivityLog|/Sessions'
# What a boot repair logs when it did something; a second boot must log none of these. "rewrote " is
# also the program-data move's ("rewrote stored paths under a previous program-data directory").
ADOPTION_REPAIR_RE='imported playlist|repaired |rewrote |recomputed |merged |backfilled |dropped dead|consolidat|reverted'
# Where Ferrofin boots a fixture Jellyfin wrote in another layout (synthetic.py LAYOUTS): a Debian
# package's directories, as scripts/migrate-jellyfin.sh copies a Jellyfin package's into them, with the
# configuration directory apart from the data directory.
# shellcheck disable=SC2034  # read by run.sh, which sources this file
ADOPTION_MOVED_DATA=/var/lib/ferrofin
# shellcheck disable=SC2034
ADOPTION_MOVED_CONFIG=/etc/ferrofin
# shellcheck disable=SC2034
ADOPTION_MOVED_CACHE=/var/cache/ferrofin

# adoption_fixture_layout <fixture dir>: "<program data> <configuration>", the directories Jellyfin wrote
# the fixture in when they are not its image's /config (its synthetic-ready.json "layout"), or nothing.
# A layout without both, or one that is not absolute, is a refusal: one line on stderr, status 2.
adoption_fixture_layout() {
  local ready=$1/synthetic-ready.json layout
  [ -f "$ready" ] || return 0
  layout=$(jq -r '.layout // empty | [.data, .config]
    | if all(type == "string" and startswith("/") and (contains(" ") | not)) then join(" ") else error("bad") end' \
    "$ready" 2>/dev/null) || { echo "${1##*/}: synthetic-ready.json has an unreadable layout" >&2; return 2; }
  [ -z "$layout" ] || printf '%s\n' "$layout"
}

# adoption_fixtures_dir <who>: the fixtures' directory under the output root (gates/lib.sh), named for
# what builds the fixtures: the files the synthetic recipe hashes (synthetic.py recipe()), the oracle
# builders and the messy and scale copies, as CI keys its fixture cache (.github/workflows/adoption.yml,
# which also adds the Jellyfin image digests). A change to any of them builds into a new directory, so
# a fixture built by an older version is never picked up. A refusal is one line on stderr, and status 2.
adoption_fixtures_dir() {
  local fixtures key
  fixtures=$(gates_dir "$1" fixtures) || return 2
  key=$(set -o pipefail; cd "$(dirname "${BASH_SOURCE[0]}")" && cat synthetic.py synthetic_media.py synthetic_fixture.py \
    preservation.py user_accounts.py metadata.py smoke.sh build-fixtures.sh messy.py scale.py 2>/dev/null | sha256sum) \
    || { echo "$1: cannot read the fixture builders in gates/adoption/" >&2; return 2; }
  printf '%s/adoption-%s\n' "$fixtures" "${key:0:12}"
}

# adoption_no_daily_tasks <configuration directory>: before Ferrofin's first start on a copy, turn off its tasks
# that start at a time of day (task_triggers.json: Ferrofin's own file of changed triggers, where an empty list is
# none). A stage that ran across such a task's hour reported what the task wrote as its own change (gl-2325).
adoption_no_daily_tasks() {
  mkdir -p "$1" && cp "$(dirname "${BASH_SOURCE[0]}")/task_triggers.json" "$1/"
}

# adoption_check_daily_tasks < <answer of /ScheduledTasks>: a reason when a task of the running server starts at a
# time of day, so that one adoption_no_daily_tasks does not know is noticed at any hour, or when there is no answer.
adoption_check_daily_tasks() {
  local daily
  if ! daily=$(jq -er 'if type == "array" then map(select(any(.Triggers[]?; .Type == "DailyTrigger" or .Type == "WeeklyTrigger"))
      | .Key) | join(" ") else error("no task list") end' 2>/dev/null); then
    echo "the scheduled tasks could not be read"
  elif [ -n "$daily" ]; then
    echo "tasks start at a time of day: $daily; turn them off (gates/adoption/README.md, \"No task starts by the clock\")"
  fi
}

# adoption_normalise <smoke-file> [skip-re]: the comparable form of a smoke output — item ids
# redacted (they differ per copy), image byte counts dropped (encoders differ), ignored paths
# and the probes skip-re matches removed.
adoption_normalise() {
  sed -E 's/[0-9a-f]{32}/<id>/g; s/\(bytes=[0-9]+\)/(bytes)/' "$1" | grep -Ev "$ADOPTION_IGNORE${2:+|$2}"
}

# adoption_check_boot_log <server-log> <expected-generation>: one reason per line, nothing when
# the boot adopted the expected generation, applied every migration and logged no ERROR.
adoption_check_boot_log() {
  local log=$1 expected=$2 gen
  gen=$(grep -o '"generation":"[^"]*"' "$log" | head -1 | cut -d'"' -f4)
  [ "$gen" = "$expected" ] || echo "generation '$gen' != '$expected'"
  grep -q '"database migrations applied"' "$log" || echo "migrations did not complete"
  if grep -Eq '"level":"ERROR"' "$log"; then echo "ERROR in boot log"; fi
}

# adoption_compare_smoke <oracle> <smoke> [skip-re]: a reason when the normalised answers differ,
# leaving out the probes skip-re matches on both sides, naming the oracle's release
# (ORACLE_VERSION, which run.sh sets from --oracle).
adoption_compare_smoke() {
  local oracle=$1 smoke=$2 skip=${3:-}
  diff -q <(adoption_normalise "$oracle" "$skip") <(adoption_normalise "$smoke" "$skip") >/dev/null \
    || echo "smoke differs from Jellyfin ${ORACLE_VERSION:-12.1} (diff $oracle $smoke)"
}

# adoption_check_db <jellyfin.db>: integrity_check and foreign_key_check on the adopted file.
# IX_Peoples_NameLower is an expression index on lower("Name"); a host sqlite3 built with ICU
# lower-cases non-ASCII names differently from the SQLite inside Jellyfin and Ferrofin, so it
# reports those rows "missing from index" on a file both servers agree with. Only that index is
# exempt.
adoption_check_db() {
  local db=$1 ic fk
  # Capture sqlite3's status before filtering: a failed query must produce a
  # reason on stdout, which run.sh collects into its failure list.
  if ic=$(sqlite3 -readonly "file:$db?mode=ro" 'PRAGMA integrity_check' 2>&1); then
    ic=$(printf '%s\n' "$ic" | grep -Ev '^(ok|row [0-9]+ missing from index IX_Peoples_NameLower)$' || true)
    [ -z "$ic" ] || echo "integrity_check: $ic"
  else
    echo "integrity_check: sqlite3 failed: $ic"
  fi
  if fk=$(sqlite3 -readonly "file:$db?mode=ro" 'PRAGMA foreign_key_check' 2>&1); then
    [ -z "$fk" ] || echo "foreign_key_check: $(printf '%s\n' "$fk" | wc -l) rows"
  else
    echo "foreign_key_check: sqlite3 failed: $fk"
  fi
}

# adoption_check_messy <jellyfin.db> <fixture copy>: one reason per line for each messy shape
# (messy.py) whose end state is not what the oracle release (messy.ORACLE_RELEASE) left it, or the divergence written down for
# it. A checker that cannot run is a reason too, never a pass.
adoption_check_messy() {
  local out rc=0
  out=$(python3 "$(dirname "${BASH_SOURCE[0]}")/messy.py" check "$1" "$2" 2>&1) || rc=$?
  case $rc in
    0) ;;
    1) printf '%s\n' "$out" | sed 's/^/messy: /';;
    *) echo "messy: the checker failed: $(printf '%s' "$out" | head -n 1)";;
  esac
}

# adoption_check_tables <jellyfin.db> <baseline.json> [log]: one line when a row of a table
# table_digests.py covers is gone or changed since the baseline (the count and the first
# difference; every difference goes to [log] when given); a checker that cannot run is a reason too.
adoption_check_tables() {
  local out rc=0
  out=$(python3 "$(dirname "${BASH_SOURCE[0]}")/table_digests.py" check "$1" "$2" 2>&1) || rc=$?
  [ "$rc" = 0 ] && return 0
  [ -z "${3:-}" ] || printf '%s\n' "$out" > "$3"
  printf 'tables: %s difference(s), first: %s%s\n' "$(printf '%s\n' "$out" | wc -l)" "$(printf '%s\n' "$out" | head -n 1)" \
    "${3:+; all in $3}"
}

# adoption_check_scale <jellyfin.db> <baseline.json>: one reason per line for each table that lost rows
# of a cloned item since the baseline (scale.py counts). A checker that cannot run is a reason too.
adoption_check_scale() {
  local out rc=0
  out=$(python3 "$(dirname "${BASH_SOURCE[0]}")/scale.py" check "$1" "$2" 2>&1) || rc=$?
  case $rc in
    0) ;;
    1) printf '%s\n' "$out" | sed 's/^/scale: /';;
    *) echo "scale: the checker failed: $(printf '%s' "$out" | head -n 1)";;
  esac
}

# adoption_second_boot_repairs <log-since-restart>: the first repair line a second boot logged,
# or nothing. Ignore a repair only when all its numeric counters are zero;
# alternate-version repairs can promote items even when "repaired" is zero.
# A repair with no counters is conservatively reported.
adoption_second_boot_repairs() {
  jq -Rr --arg re "$ADOPTION_REPAIR_RE" '
    fromjson?
    | select((.fields.message // "") | test($re))
    | [.fields[] | select(type == "number")] as $counts
    | select(($counts | length) == 0 or any($counts[]; . != 0))
    | tojson
  ' "$1" | head -1 | cut -c1-120
}

# adoption_smoke_credentials <jellyfin.db> [username]: "username token deviceid userid" for the
# probes — the named account, else the administrator with the most recently active "Jellyfin
# Web" session (the same account on every copy of one library). Fails when no such session
# exists, since half the probes need one.
adoption_smoke_credentials() {
  local db=$1 want=${2:-} where row
  # PermissionKind.IsAdministrator = 0
  if [ -n "$want" ]; then where="u.Username = '$want'"; else where="EXISTS (SELECT 1 FROM Permissions p WHERE p.UserId = u.Id AND p.Kind = 0 AND p.Value = 1)"; fi
  row=$(sqlite3 -readonly "file:$db?mode=ro" "SELECT u.Username, d.AccessToken, d.DeviceId, lower(replace(u.Id,'-','')) FROM Devices d JOIN Users u ON u.Id = d.UserId WHERE $where AND d.AppName = 'Jellyfin Web' ORDER BY d.DateLastActivity DESC LIMIT 1")
  [ -n "$row" ] || { echo "no Jellyfin Web session for ${want:-an administrator} in $db" >&2; return 1; }
  tr '|' ' ' <<<"$row"
}
