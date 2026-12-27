#!/usr/bin/env bats
# Who the chart's NetworkPolicy admits, read from the rendered policy. A rule with an empty `from`
# admits every source, so allowExternal=false without a selector must not render (gl-1757).
# `helm lint` cannot check that: it only logs a template's `fail`. Needs helm and yq.

POD='networkPolicy.ingress.podSelector.matchLabels.app=traefik'
NAMESPACE='networkPolicy.ingress.namespaceSelector.matchLabels.name=ingress'
CUSTOM='{"from":[{"ipBlock":{"cidr":"192.168.1.0/24"}}]}'

render() {
  helm template ferrofin "$BATS_TEST_DIRNAME/../ferrofin" "$@"
}

# The enabled policy's ingress rules as one line of JSON.
ingress() {
  render -s templates/networkpolicy.yaml --set networkPolicy.enabled=true "$@" | yq -o json -I 0 .spec.ingress
}

# admits <peer, or '' for a rule without `from`> <helm argument>...: the HTTP rule names exactly that
# peer, with the discovery port off and on, and with customRules after it.
admits() {
  local from=${1:+,\"from\":[$1]} http='{"protocol":"TCP","port":"http"}'
  shift
  [ "$(ingress "$@")" = "[{\"ports\":[$http]$from}]" ]
  [ "$(ingress "$@" --set discovery.enabled=true)" = \
    "[{\"ports\":[$http,{\"protocol\":\"UDP\",\"port\":\"discovery\"}]$from}]" ]
  [ "$(ingress "$@" --set-json "networkPolicy.ingress.customRules=[$CUSTOM]")" = "[{\"ports\":[$http]$from},$CUSTOM]" ]
}

@test "allowExternal=true admits every source" {
  admits ''
}

@test "allowExternal=false admits only what the selectors match" {
  local deny=networkPolicy.ingress.allowExternal=false
  admits '{"podSelector":{"matchLabels":{"app":"traefik"}}}' --set "$deny,$POD"
  admits '{"podSelector":{},"namespaceSelector":{"matchLabels":{"name":"ingress"}}}' --set "$deny,$NAMESPACE"
  admits '{"podSelector":{"matchLabels":{"app":"traefik"}},"namespaceSelector":{"matchLabels":{"name":"ingress"}}}' \
    --set "$deny,$POD,$NAMESPACE"
}

@test "allowExternal=false without a selector does not render, and the error names both keys" {
  local extra
  for extra in discovery.enabled=false discovery.enabled=true "networkPolicy.ingress.customRules=[$CUSTOM]"; do
    run render --set networkPolicy.enabled=true,networkPolicy.ingress.allowExternal=false --set-json "$extra"
    [ "$status" -ne 0 ]
    [[ "$output" == *networkPolicy.ingress.podSelector*networkPolicy.ingress.namespaceSelector* ]]
  done
}

@test "allowExternal=false without a selector renders when the chart writes no ingress rule" {
  run render --set networkPolicy.ingress.allowExternal=false
  [ "$status" -eq 0 ]
  [[ "$output" != *"kind: NetworkPolicy"* ]]
  run render --set networkPolicy.enabled=true,networkPolicy.ingress.allowExternal=false \
    --set-json 'networkPolicy.policyTypes=["Egress"]'
  [ "$status" -eq 0 ]
  [[ "$output" == *"kind: NetworkPolicy"* && "$output" != *"  ingress:"* ]]
}
