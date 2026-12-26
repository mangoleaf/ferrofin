# A PostgreSQL container for a gate, and the copy of a Ferrofin SQLite database into it with
# `ferrofin-server database copy`.
#
# Sourced from the repository root; callers set `set -euo pipefail` themselves, and set READY_TIMEOUT_S and
# HTTP_TIMEOUT_S. The caller names its containers and removes them with their volumes, on every exit. A step
# that fails returns 1 with its reason in FAIL_REASON.
# shellcheck shell=bash disable=SC2034  # FAIL_REASON is the caller's to read

POSTGRES_USER=postgres POSTGRES_DB=ferrofin POSTGRES_PASSWORD=gates   # of throwaway databases on the host's own docker network

postgres_docker() { local bound=$1; shift; timeout --kill-after=2 "$bound" docker "$@"; }

# postgres_start CONTAINER HOST_FILE DOCKER_RUN_ARGUMENT...: a new container (the arguments end with the image and,
# after it, any server options) with an empty database; its address is written to HOST_FILE.
postgres_start() {
  local name=$1 host=$2 give_up=$((SECONDS + READY_TIMEOUT_S)); shift 2
  postgres_docker "$READY_TIMEOUT_S" run -d --name "$name" -e "POSTGRES_PASSWORD=$POSTGRES_PASSWORD" "$@" >/dev/null ||
    { FAIL_REASON="docker could not start PostgreSQL"; return 1; }
  # over TCP: the image's first start answers on the socket alone while it sets the database up
  until postgres_docker "$HTTP_TIMEOUT_S" exec "$name" pg_isready -q -h 127.0.0.1 -U "$POSTGRES_USER"; do
    (( SECONDS < give_up )) || { FAIL_REASON="PostgreSQL did not accept connections within ${READY_TIMEOUT_S}s"; return 1; }
    sleep 1
  done
  postgres_docker "$READY_TIMEOUT_S" exec "$name" createdb -U "$POSTGRES_USER" "$POSTGRES_DB" >&2 || { FAIL_REASON="cannot create the database"; return 1; }
  postgres_docker "$HTTP_TIMEOUT_S" inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$name" > "$host" ||
    { FAIL_REASON="PostgreSQL has no address"; return 1; }
}

# postgres_copy HOST CONFIG LOG DOCKER_RUN_ARGUMENT...: the SQLite database of the stopped server whose data
# directory CONFIG is, into the empty database at HOST. The arguments name the container and end with the Ferrofin
# image; what the copy prints goes to LOG.
postgres_copy() {
  local host=$1 config=$2 log=$3; shift 3
  postgres_docker "$READY_TIMEOUT_S" run --user "$(id -u):$(id -g)" -v "$config:/config" \
    -e FERROFIN_DATA_DIR=/config -e "FERROFIN_DATABASE_TO_PASSWORD=$POSTGRES_PASSWORD" "$@" \
    database copy --to postgres --to-host "$host" --to-user "$POSTGRES_USER" --to-name "$POSTGRES_DB" > "$log" 2>&1 ||
    { FAIL_REASON="database copy failed: $(tail -n1 "$log")"; return 1; }
}
