#!/usr/bin/env bats
# What `ferrofin.database` puts in the pod (gl-654): nothing on SQLite, where Ferrofin refuses to
# start with a PostgreSQL setting, and the settings with the password as a mounted file on
# PostgreSQL. Needs helm and yq.

POSTGRES='{"backend":"postgres","host":"db.example","user":"media","name":"library"}'

render() {
  helm template ferrofin "$BATS_TEST_DIRNAME/../ferrofin" "$@"
}

# pod <yq expression> <helm argument>...: a part of the pod's spec as one line of JSON.
pod() {
  local expression=$1
  shift
  render -s templates/deployment.yaml "$@" | yq -o json -I 0 ".spec.template.spec | $expression"
}

@test "the default values render no database setting, with and without the block" {
  local rendered
  rendered=$(render)
  [[ "$rendered" == *"kind: Deployment"* && "$rendered" != *FERROFIN_DATABASE* && "$rendered" != *database-* ]]
  # An upgrade with --reuse-values from a chart that did not have the block.
  [ "$(render --set ferrofin.database=null)" = "$rendered" ]
}

@test "PostgreSQL values render the settings, and the Secret's key as the password file" {
  local values=(--set-json "ferrofin.database=$POSTGRES" --set ferrofin.database.port=5433
    --set "ferrofin.database.passwordSecret.name=db-login,ferrofin.database.passwordSecret.key=pw")
  [ "$(pod '.containers[0].env | map(.name + "=" + .value) | .[]' "${values[@]}")" = '"FERROFIN_DATABASE_BACKEND=postgres"
"FERROFIN_DATABASE_HOST=db.example"
"FERROFIN_DATABASE_PORT=5433"
"FERROFIN_DATABASE_USER=media"
"FERROFIN_DATABASE_NAME=library"
"FERROFIN_DATABASE_PASSWORD_FILE=/etc/ferrofin/database/password"' ]
  [ "$(pod '.containers[0].volumeMounts[1]' "${values[@]}")" = \
    '{"name":"database-password","mountPath":"/etc/ferrofin/database","readOnly":true}' ]
  [ "$(pod '.volumes[1]' "${values[@]}")" = \
    '{"name":"database-password","secret":{"secretName":"db-login","items":[{"key":"pw","path":"password"}]}}' ]
}

@test "the certificate authority comes from a ConfigMap or a Secret, and not from both" {
  local source
  for source in configMap:name secret:secretName; do
    local values=(--set-json "ferrofin.database=$POSTGRES" --set ferrofin.database.sslMode=verify-full
      --set "ferrofin.database.sslRootCert.${source%:*}=db-ca")
    [ "$(pod '.containers[0].env[5:] | map(.name + "=" + .value) | .[]' "${values[@]}")" = '"FERROFIN_DATABASE_SSL_MODE=verify-full"
"FERROFIN_DATABASE_SSL_ROOT_CERT=/etc/ferrofin/database-ca/ca.crt"' ]
    [ "$(pod '[.containers[0].volumeMounts[].mountPath]' "${values[@]}")" = '["/data","/etc/ferrofin/database-ca"]' ]
    [ "$(pod '.volumes[1:] | .[]' "${values[@]}")" = \
      "{\"name\":\"database-ca\",\"${source%:*}\":{\"${source#*:}\":\"db-ca\",\"items\":[{\"key\":\"ca.crt\",\"path\":\"ca.crt\"}]}}" ]
  done
  run render --set-json "ferrofin.database=$POSTGRES" \
    --set ferrofin.database.sslRootCert.configMap=a,ferrofin.database.sslRootCert.secret=b
  [ "$status" -ne 0 ]
  [[ "$output" == *"set configMap or secret, not both"* ]]
}

@test "the chart's own entries stand before the operator's env, mounts and volumes" {
  local values=(--set-json "ferrofin.database=$POSTGRES" --set ferrofin.database.passwordSecret.name=db-login
    --set ferrofin.database.sslRootCert.configMap=db-ca --set-json 'ferrofin.env=[{"name":"TZ","value":"UTC"}]'
    --set-json 'volumes=[{"name":"media","emptyDir":{}}]' --set-json 'volumeMounts=[{"name":"media","mountPath":"/media"}]')
  [ "$(pod '.containers[0].env[-1].name' "${values[@]}")" = '"TZ"' ]
  [ "$(pod '[.containers[0].volumeMounts[].name]' "${values[@]}")" = '["config","database-password","database-ca","media"]' ]
  [ "$(pod '[.volumes[].name]' "${values[@]}")" = '["config","database-password","database-ca","media"]' ]
}

@test "the Secret's key is password when the values name none" {
  [ "$(pod '.volumes[1].secret.items[0].key' --set-json "ferrofin.database=$POSTGRES" \
    --set ferrofin.database.passwordSecret.name=db-login)" = '"password"' ]
}

@test "the port is set when the values name none, so that no Service's variable takes its place" {
  [ "$(pod '.containers[0].env[] | select(.name == "FERROFIN_DATABASE_PORT") | .value' \
    --set-json "ferrofin.database=$POSTGRES")" = '"5432"' ]
}

@test "a PostgreSQL key on SQLite does not render, and the error says what to do" {
  local key
  for key in host user name passwordSecret.name sslMode sslRootCert.configMap sslRootCert.secret; do
    run render --set "ferrofin.database.$key=x"
    [ "$status" -ne 0 ]
    [[ "$output" == *"set backend: postgres, or remove them"* ]]
  done
}

@test "a missing host, user or name and an unknown backend do not render, and the error names the key" {
  local key
  for key in host user name; do
    run render --set-json "ferrofin.database=$POSTGRES" --set "ferrofin.database.$key="
    [ "$status" -ne 0 ]
    [[ "$output" == *"ferrofin.database.$key is required"* ]]
  done
  run render --set ferrofin.database.backend=postgresql
  [ "$status" -ne 0 ]
  [[ "$output" == *"ferrofin.database.backend must be sqlite or postgres"* ]]
}
