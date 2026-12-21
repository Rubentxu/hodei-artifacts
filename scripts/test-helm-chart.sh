#!/usr/bin/env bash
# Manifest contract tests for charts/hodei-artifacts (HSP-264).
# Needs helm, yq, python3 and curl; runs kubeconform when it is installed.
# Never touches a cluster. Exit codes: 0 pass, 1 failure, 77 NOT_RUN (a tool is missing).
set -euo pipefail
[ -z "${HELM_TEST_TRACE:-}" ] || set -x

for tool in helm yq python3 curl; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "NOT_RUN: $tool is not installed, the chart contract tests did not run"
    exit 77
  fi
done

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
chart="$root/charts/hodei-artifacts"
fail=0
check_total=0
check_passed=0
check() { # description, condition result
  check_total=$((check_total + 1))
  if [ "$2" = ok ]; then echo "ok   - $1"; check_passed=$((check_passed + 1)); else echo "FAIL - $1" >&2; fail=1; fi
}
yes() { if "$@" >/dev/null 2>&1; then echo ok; else echo no; fi; }

# DIST-03 (HSP-538): one product version, three declarations. Cargo.toml is
# the source scripts/package-oci.sh reads (same sed extraction); Chart.yaml
# appVersion and the Containerfile ARG VERSION default are hand-written and
# must match it, or a release can label an image with a version neither the
# build nor the chart declares. The chart version in Chart.yaml is separate
# and deliberately not compared here.
cargo_version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -n 1)
chart_app_version=$(yq -r '.appVersion' "$chart/Chart.yaml")
containerfile_version=$(sed -n 's/^ARG VERSION=\([^[:space:]]*\)$/\1/p' "$root/Containerfile" | head -n 1)
check "DIST-03: Cargo.toml, Chart.appVersion and Containerfile ARG VERSION agree ($cargo_version)" "$([ -n "$cargo_version" ] && [ "$cargo_version" = "$chart_app_version" ] && [ "$cargo_version" = "$containerfile_version" ] && echo ok || echo no)"

# HSP-314 F2: the graph profile is the only one. The credentials Secret is
# required (the ACL password is never rendered by the chart) and the Alpha is
# either the in-cluster one or a declared endpoint.
creds=(--set graph.credentials.existingSecret=hodei-dgraph-credentials --set graph.tls.caConfigMap=hodei-dgraph-ca)
helm lint "$chart" "${creds[@]}" --set graph.endpoint=alpha.example.invalid:9080 >/dev/null && check "lint default" ok || check "lint default" no

base=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=alpha.example.invalid:9080)
ext=$(helm template t "$chart" -f "$chart/values-graph.yaml")
# HSP-404: the managed-Garage case declares its StorageBinding: one authority,
# secretRef credentials, declared capacity and redundancy matching garage.
# HSP-408/LST-10: the balanced profile declares a coherent redundancy level
# (rf 2 with its two replicas), so the render also carries the topology.
rg=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=alpha.example.invalid:9080 \
  --set storageBinding.provider=garage --set storageBinding.profile=balanced \
  --set storageBinding.capacity.declared=50G --set storageBinding.credentialMode=secretRef \
  --set storageBinding.redundancy.storeReplicas=2 \
  --set garage.enabled=true --set garage.existingSecret=hodei-s3 --set s3.existingSecret=hodei-s3 \
  --set s3.tls=false --set garage.replicas=2 --set garage.replicationFactor=2)
std=$base

q() { yq -r "$2" <<<"$1" | { grep -vE '^(---)?$' || true; }; }
dep='select(.kind=="Deployment")'
envof() { q "$1" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"$2\")"; }
envval() { q "$1" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"$2\") | .value"; }

check "graph TLS: CA ConfigMap key is mounted read-only at the configured path" "$([ "$(envval "$base" HODEI_GRAPH__TLS__CA_CERT_PATH)" = /etc/hodei/dgraph/ca.crt ] && [ "$(q "$base" "$dep | .spec.template.spec.volumes[] | select(.name==\"dgraph-ca\") | .configMap.name")" = hodei-dgraph-ca ] && [ "$(q "$base" "$dep | .spec.template.spec.volumes[] | select(.name==\"dgraph-ca\") | .configMap.items[0].key")" = ca.crt ] && [ "$(q "$base" "$dep | .spec.template.spec.volumes[] | select(.name==\"dgraph-ca\") | .configMap.items[0].path")" = ca.crt ] && [ "$(q "$base" "$dep | .spec.template.spec.containers[0].volumeMounts[] | select(.name==\"dgraph-ca\") | .mountPath")" = /etc/hodei/dgraph ] && [ "$(q "$base" "$dep | .spec.template.spec.containers[0].volumeMounts[] | select(.name==\"dgraph-ca\") | .readOnly")" = true ] && echo ok || echo no)"
check "graph TLS disabled: no CA volume or mount" "$([ "$(envval "$ext" HODEI_GRAPH__TLS__ENABLED)" = false ] && [ -z "$(q "$ext" "$dep | .spec.template.spec.volumes[] | select(.name==\"dgraph-ca\") | .name")" ] && echo ok || echo no)"
for args in 'graph.tls.caConfigMap=' 'graph.tls.caCertPath=' 'graph.tls.caCertPath=relative/ca.crt' 'graph.tls.serverName='; do
  err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set "$args" 2>&1) && rc=0 || rc=$?
  check "graph TLS: invalid $args fails with a diagnostic" "$([ "$rc" != 0 ] && grep -q "${args%%=*}" <<<"$err" && echo ok || echo no)"
done
custom=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set graph.tls.caCertPath=/etc/hodei/dgraph/root.pem)
check "graph TLS: custom CA filename matches projected key" "$([ "$(envval "$custom" HODEI_GRAPH__TLS__CA_CERT_PATH)" = /etc/hodei/dgraph/root.pem ] && [ "$(q "$custom" "$dep | .spec.template.spec.containers[0].volumeMounts[] | select(.name==\"dgraph-ca\") | .mountPath")" = /etc/hodei/dgraph ] && [ "$(q "$custom" "$dep | .spec.template.spec.volumes[] | select(.name==\"dgraph-ca\") | .configMap.items[0].path")" = root.pem ] && echo ok || echo no)"
# The CA of the graph profile is declared twice: the chart that mounts it and
# the product that opens it. Both declarations are read and compared, so the
# literal lives only in the profile the product ships and a change on either
# side is a failure here instead of a divergence nobody notices.
product_tls() { python3 -c 'import sys,tomllib; print(tomllib.load(open(sys.argv[1],"rb"))["graph"]["tls"][sys.argv[2]])' "$root/config/dgraph.toml" "$1"; }
product_ca_path=$(product_tls ca_cert_path)
product_server_name=$(product_tls server_name)
chart_ca_path=$(yq -r '.graph.tls.caCertPath' "$chart/values.yaml")
chart_server_name=$(yq -r '.graph.tls.serverName' "$chart/values.yaml")
check "graph TLS: the chart and the product declare the same CA path" "$([ "$product_ca_path" = "$chart_ca_path" ] && echo ok || echo no)"
check "graph TLS: the chart and the product declare the same server name" "$([ "$product_server_name" = "$chart_server_name" ] && echo ok || echo no)"
check "graph TLS: the rendered CA path is the path the product reads" "$([ "$(envval "$base" HODEI_GRAPH__TLS__CA_CERT_PATH)" = "$product_ca_path" ] && echo ok || echo no)"
check "graph TLS: the rendered server name is the name the product verifies" "$([ "$(envval "$base" HODEI_GRAPH__TLS__SERVER_NAME)" = "$product_server_name" ] && echo ok || echo no)"
check "graph TLS: the mounted file is the file the product opens" "$([ "$(q "$base" "$dep | .spec.template.spec.containers[0].volumeMounts[] | select(.name==\"dgraph-ca\") | .mountPath")" = "$(dirname "$product_ca_path")" ] && [ "$(q "$base" "$dep | .spec.template.spec.volumes[] | select(.name==\"dgraph-ca\") | .configMap.items[0].path")" = "$(basename "$product_ca_path")" ] && echo ok || echo no)"
for path in /app/bin/ca.crt /app/config/ca.crt /usr/bin/ca.crt /etc/ssl/ca.crt /tmp/ca.crt /etc/hodei/dgraph/nested/ca.crt /etc/hodei/dgraph/..hidden; do
  err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set "graph.tls.caCertPath=$path" 2>&1) && rc=0 || rc=$?
  check "graph TLS: unsafe path $path rejected" "$([ "$rc" != 0 ] && grep -q 'graph.tls.caCertPath must be a file directly under /etc/hodei/dgraph' <<<"$err" && echo ok || echo no)"
done

reject_ca_overlap() {
  local label=$1; shift
  local err rc
  err=$(helm template t "$chart" "$@" 2>&1) && rc=0 || rc=$?
  check "graph TLS: $label overlap rejected with diagnostic" "$([ "$rc" != 0 ] && grep -q 'graph.tls.caCertPath mount directory.*overlaps API volume mount' <<<"$err" && echo ok || echo no)"
}
reject_ca_overlap custom-spool "${creds[@]}" --set graph.endpoint=a:1 --set verifiedSpool.path=/etc/hodei/dgraph
reject_ca_overlap spool-parent "${creds[@]}" --set graph.endpoint=a:1 --set verifiedSpool.path=/etc/hodei
reject_ca_overlap spool-child "${creds[@]}" --set graph.endpoint=a:1 --set verifiedSpool.path=/etc/hodei/dgraph/nested
reject_ca_overlap filesystem -f "$chart/fixtures/profile-nano.yaml" --set storageBinding.filesystem.casPath=/etc/hodei/dgraph
reject_ca_overlap extra "${creds[@]}" --set graph.endpoint=a:1 --set 'extraVolumeMounts[0].name=other' --set 'extraVolumeMounts[0].mountPath=/etc/hodei'
reject_ca_overlap extra-root "${creds[@]}" --set graph.endpoint=a:1 --set 'extraVolumeMounts[0].name=other' --set 'extraVolumeMounts[0].mountPath=/'
check "graph TLS: sibling mount prefixes remain valid" "$(yes helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set verifiedSpool.path=/etc/hodei/dgraph-other)"
plain=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set graph.tls.enabled=false --set graph.tls.caCertPath=/tmp/ca.crt)
check "graph TLS disabled: overlapping CA path adds no mount or volume" "$([ "$(envval "$plain" HODEI_GRAPH__TLS__ENABLED)" = false ] && [ -z "$(q "$plain" "$dep | .spec.template.spec.containers[0].volumeMounts[] | select(.name==\"dgraph-ca\") | .name")" ] && [ -z "$(q "$plain" "$dep | .spec.template.spec.volumes[] | select(.name==\"dgraph-ca\") | .name")" ] && echo ok || echo no)"

for p in "graph:$base" "graph+dgraph:$ext" "graph+garage:$rg"; do
  n=${p%%:*}; m=${p#*:}
  check "$n: RUN_MODE=dgraph" "$([ "$(envval "$m" RUN_MODE)" = dgraph ] && echo ok || echo no)"
  check "$n: no RocksDB or CAS path in the environment" "$([ -z "$(envof "$m" HODEI_ROCKSDB__PATH)" ] && [ -z "$(envof "$m" HODEI_CONTENT__CAS_PATH)" ] && echo ok || echo no)"
  check "$n: content backend is s3" "$([ "$(envval "$m" HODEI_CONTENT__BACKEND)" = s3 ] && echo ok || echo no)"
  check "$n: ACL password comes from a Secret, never inline" "$([ -z "$(q "$m" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_GRAPH__CREDENTIALS__PASSWORD\") | .value // \"\"")" ] && [ "$(q "$m" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_GRAPH__CREDENTIALS__PASSWORD\") | .valueFrom.secretKeyRef.name")" = hodei-dgraph-credentials ] && echo ok || echo no)"
  check "$n: RollingUpdate" "$([ "$(q "$m" "$dep | .spec.strategy.type")" = RollingUpdate ] && echo ok || echo no)"
  check "$n: no PVC and no persistentVolumeClaim volume for the API" "$([ -z "$(q "$m" 'select(.kind=="PersistentVolumeClaim") | .kind')" ] && [ -z "$(q "$m" "$dep | .spec.template.spec.volumes[]? | select(.persistentVolumeClaim) | .name")" ] && echo ok || echo no)"
  check "$n: liveness /health/live" "$([ "$(q "$m" "$dep | .spec.template.spec.containers[0].livenessProbe.httpGet.path")" = /health/live ] && echo ok || echo no)"
  check "$n: readiness /health/ready" "$([ "$(q "$m" "$dep | .spec.template.spec.containers[0].readinessProbe.httpGet.path")" = /health/ready ] && echo ok || echo no)"
  check "$n: runAsUser 10001, non-root" "$([ "$(q "$m" "$dep | .spec.template.spec.securityContext.runAsUser")" = 10001 ] && echo ok || echo no)"
  check "$n: no Secret rendered" "$([ -z "$(q "$m" 'select(.kind=="Secret") | .kind')" ] && echo ok || echo no)"
done
check "graph: declared endpoint reaches the API" "$([ "$(envval "$base" HODEI_GRAPH__ENDPOINT)" = alpha.example.invalid:9080 ] && echo ok || echo no)"
check "graph+dgraph: the API points at the in-cluster Alpha" "$([ "$(envval "$ext" HODEI_GRAPH__ENDPOINT)" = t-hodei-artifacts-dgraph-alpha:9080 ] && echo ok || echo no)"
check "graph: replicas >= 2 by default" "$([ "$(q "$base" "$dep | .spec.replicas")" -ge 2 ] && echo ok || echo no)"

# --- Production client values (HSP-493.3 / DPL-03): values-production.yaml ---
# One self-contained client file: graph profile with in-cluster Dgraph
# plus managed balanced Garage (2 replicas, rf 2), ingress TLS by
# operator Secret. It must pass the strict schema (helm lint/template
# validate values.schema.json), render clean with no Secret object,
# carry the pinned registry digest (read from the file itself, never
# assumed here) and the declared host/TLS/publicBaseUrl.
prod_file="$chart/values-production.yaml"
helm lint "$chart" -f "$prod_file" >/dev/null 2>&1 && check "production: helm lint passes the schema" ok || check "production: helm lint passes the schema" no
prod=$(helm template t "$chart" -f "$prod_file" 2>/dev/null) && check "production: helm template renders clean" ok || check "production: helm template renders clean" no
prod_digest=$(yq -r '.image.digest // ""' "$prod_file")
prod_repo=$(yq -r '.image.repository // ""' "$prod_file")
check "production: the digest is a sha256 pin" "$([ "${#prod_digest}" = 71 ] && [ "${prod_digest#sha256:}" != "$prod_digest" ] && echo ok || echo no)"
check "production: the API image renders as repository@digest" "$([ "$(q "$prod" "$dep | .spec.template.spec.containers[0].image")" = "$prod_repo@$prod_digest" ] && echo ok || echo no)"
check "production: no Secret object is rendered" "$([ -z "$(q "$prod" 'select(.kind=="Secret") | .kind')" ] && echo ok || echo no)"
check "production: API replicas 2" "$([ "$(q "$prod" "$dep | .spec.replicas")" = 2 ] && echo ok || echo no)"
check "production: publicBaseUrl reaches the API" "$([ "$(envval "$prod" HODEI_PUBLIC_URL__PUBLIC_BASE_URL)" = https://artifacts.example.com ] && echo ok || echo no)"
ing='select(.kind=="Ingress")'
check "production: ingress host artifacts.example.com" "$([ "$(q "$prod" "$ing | .spec.rules[0].host")" = artifacts.example.com ] && echo ok || echo no)"
check "production: ingress TLS secretName artifacts-tls" "$([ "$(q "$prod" "$ing | .spec.tls[0].secretName")" = artifacts-tls ] && echo ok || echo no)"
check "production: ingress TLS covers the declared host" "$([ "$(q "$prod" "$ing | .spec.tls[0].hosts[0]")" = artifacts.example.com ] && echo ok || echo no)"
check "production: no ingressClassName with empty className" "$([ -z "$(q "$prod" "$ing | .spec.ingressClassName // \"\"")" ] && echo ok || echo no)"
check "production: imagePullSecret hodei-image-pull rendered" "$([ "$(q "$prod" "$dep | .spec.template.spec.imagePullSecrets[0].name")" = hodei-image-pull ] && echo ok || echo no)"
check "production: ACL password from hodei-dgraph-credentials" "$([ "$(q "$prod" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_GRAPH__CREDENTIALS__PASSWORD\") | .valueFrom.secretKeyRef.name")" = hodei-dgraph-credentials ] && echo ok || echo no)"
check "production: graph TLS disabled against the in-cluster Alpha" "$([ "$(envval "$prod" HODEI_GRAPH__TLS__ENABLED)" = false ] && [ -z "$(q "$prod" "$dep | .spec.template.spec.volumes[]? | select(.name==\"dgraph-ca\") | .name")" ] && echo ok || echo no)"
prod_alpha='select(.kind=="StatefulSet" and .metadata.name=="t-hodei-artifacts-dgraph-alpha")'
check "production: in-cluster Dgraph Alpha StatefulSet renders" "$([ -n "$(q "$prod" "$prod_alpha | .metadata.name")" ] && echo ok || echo no)"
check "production: Dgraph claims keep Retain" "$([ "$(q "$prod" "$prod_alpha | [.spec.persistentVolumeClaimRetentionPolicy.whenDeleted, .spec.persistentVolumeClaimRetentionPolicy.whenScaled] | unique | join(\",\")")" = Retain ] && echo ok || echo no)"
check "production: ACL secret volume hodei-dgraph-acl" "$([ "$(q "$prod" "$prod_alpha | .spec.template.spec.volumes[] | select(.name==\"acl\") | .secret.secretName")" = hodei-dgraph-acl ] && echo ok || echo no)"
prod_garage='select(.kind=="StatefulSet" and .metadata.name=="t-hodei-artifacts-garage")'
check "production: Garage balanced with 2 replicas" "$([ "$(q "$prod" "$prod_garage | .spec.replicas")" = 2 ] && echo ok || echo no)"
check "production: Garage replication_factor 2" "$(grep -q 'replication_factor = 2' <<<"$prod" && echo ok || echo no)"
check "production: Garage claims keep Retain" "$([ "$(q "$prod" "$prod_garage | .spec.persistentVolumeClaimRetentionPolicy.whenDeleted")" = Retain ] && echo ok || echo no)"
check "production: Garage PDB at the write quorum 2" "$([ "$(q "$prod" 'select(.kind=="PodDisruptionBudget" and .metadata.name=="t-hodei-artifacts-garage") | .spec.minAvailable')" = 2 ] && echo ok || echo no)"
check "production: API PDB with maxUnavailable 1 on the API pods (one of the two replicas may leave; drains never block)" "$([ "$(q "$prod" 'select(.kind=="PodDisruptionBudget" and .metadata.name=="t-hodei-artifacts") | .spec.maxUnavailable')" = 1 ] && [ "$(q "$prod" 'select(.kind=="PodDisruptionBudget" and .metadata.name=="t-hodei-artifacts") | .spec.selector.matchLabels."app.kubernetes.io/component"')" = api ] && echo ok || echo no)"
check "production: Garage engine secret hodei-garage" "$([ "$(q "$prod" "$prod_garage | .spec.template.spec.containers[0].env[] | select(.name==\"GARAGE_RPC_SECRET\") | .valueFrom.secretKeyRef.name")" = hodei-garage ] && echo ok || echo no)"
check "production: S3 credentials from hodei-s3, never inline" "$([ "$(q "$prod" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"AWS_ACCESS_KEY_ID\") | .valueFrom.secretKeyRef.name")" = hodei-s3 ] && [ -z "$(q "$prod" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"AWS_ACCESS_KEY_ID\") | .value // \"\"")" ] && echo ok || echo no)"

# HSP-533.2: production ships the network closed by default. The
# reconciler runs inside the API pod, so its admin traffic (3903)
# rides the API component's allows like the S3 traffic (3900).
check "production: NetworkPolicy on with API, Zero, Alpha and Garage policies" "$([ "$(grep -c 'kind: NetworkPolicy' <<<"$prod")" = 4 ] && [ -n "$(q "$prod" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts-garage") | .kind')" ] && echo ok || echo no)"
check "production: API egress covers Alpha gRPC (9080) and Garage S3/admin (3900,3903)" "$([ "$(q "$prod" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts") | .spec.egress[0].ports[0].port')" = 9080 ] && [ "$(q "$prod" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts") | .spec.egress[] | select(.to[0].podSelector.matchLabels."app.kubernetes.io/component"=="garage") | [.ports[].port] | join(",")')" = 3900,3903 ] && echo ok || echo no)"

# HSP-533.3: the hodei-lab override over production. It must render the
# chart-managed Cedar bundle with both lab principals seeded, open the
# administrative switch, pin its own image digest and fall back to the
# lean single-copy Garage (the lab has one Ready node; balanced cannot
# schedule there). The digest and host are read from the file itself.
lab_file="$chart/values-production-lab.yaml"
lab=$(helm template t "$chart" -f "$prod_file" -f "$lab_file" 2>/dev/null) && check "lab override: production plus lab renders clean" ok || check "lab override: production plus lab renders clean" no
lab_cm='select(.kind=="ConfigMap" and .metadata.name=="t-hodei-artifacts-cedar")'
check "lab override: the Cedar bundle ConfigMap renders" "$([ -n "$(q "$lab" "$lab_cm | .kind")" ] && echo ok || echo no)"
check "lab override: bundle policies seed ux-tester and ux-admin" "$(q "$lab" "$lab_cm | .data.\"policies.cedar\"" | grep -q 'User/ux-tester' && q "$lab" "$lab_cm | .data.\"policies.cedar\"" | grep -q 'User/ux-admin' && q "$lab" "$lab_cm | .data.\"policies.cedar\"" | grep -q 'AccessAdminApi' && echo ok || echo no)"
check "lab override: bundle schema declares Admin::AccessAdminApi" "$(q "$lab" "$lab_cm | .data.\"schema.json\"" | grep -q '"AccessAdminApi"' && echo ok || echo no)"
check "lab override: administrative API switch on" "$([ "$(envval "$lab" HODEI_SECURITY__ADMIN_API_ENABLED)" = true ] && echo ok || echo no)"
lab_digest=$(yq -r '.image.digest // ""' "$lab_file")
check "lab override: API image renders with the lab digest pin" "$([ "$(q "$lab" "$dep | .spec.template.spec.containers[0].image")" = "ghcr.io/rubentxu/hodei-artifacts-api@$lab_digest" ] && echo ok || echo no)"
check "lab override: Garage runs lean with one replica" "$([ "$(q "$lab" "$prod_garage | .spec.replicas")" = 1 ] && grep -q 'replication_factor = 1' <<<"$lab" && echo ok || echo no)"
check "lab override: ingress class traefik on the lab host" "$([ "$(q "$lab" "$ing | .spec.ingressClassName")" = traefik ] && [ "$(q "$lab" "$ing | .spec.rules[0].host")" = artifacts.127-0-0-1.nip.io ] && echo ok || echo no)"
check "lab override: publicBaseUrl carries the effective NodePort (recipes copied anywhere announce a live origin)" "$([ "$(envval "$lab" HODEI_PUBLIC_URL__PUBLIC_BASE_URL)" = https://artifacts.127-0-0-1.nip.io:30349 ] && [ "$(envval "$prod" HODEI_PUBLIC_URL__PUBLIC_BASE_URL)" = https://artifacts.example.com ] && echo ok || echo no)"
check "lab override: NetworkPolicy stays on from production" "$([ "$(grep -c 'kind: NetworkPolicy' <<<"$lab")" = 4 ] && echo ok || echo no)"

# DIST-08 (HSP-543): the staging override over production declares
# lifecycle deltas only (placeholder host, Delete retention on the
# four claims, one API replica, halved limits with the production
# requests inherited untouched). The posture invariants are checked
# against the production-only render ($prod) above, in those fields:
# no staging delta switches NetworkPolicy off, opens the admin API
# or declares a bundle, or pins the image by tag/digest (the digest
# pin is inherited, so the rendered image must be identical).
stg_file="$chart/values-staging.yaml"
helm lint "$chart" -f "$prod_file" -f "$stg_file" >/dev/null 2>&1 && check "staging override: helm lint passes the schema" ok || check "staging override: helm lint passes the schema" no
stg=$(helm template t "$chart" -f "$prod_file" -f "$stg_file" 2>/dev/null) && check "staging override: production plus staging renders clean" ok || check "staging override: production plus staging renders clean" no
stg_zero='select(.kind=="StatefulSet" and .metadata.name=="t-hodei-artifacts-dgraph-zero")'
stg_cedar='select(.kind=="ConfigMap" and .metadata.name=="t-hodei-artifacts-cedar")'
check "staging override: placeholder staging host reaches Ingress, TLS and publicBaseUrl" "$([ "$(q "$stg" "$ing | .spec.rules[0].host")" = artifacts.staging.example.com ] && [ "$(q "$stg" "$ing | .spec.tls[0].hosts[0]")" = artifacts.staging.example.com ] && [ "$(q "$stg" "$ing | .spec.tls[0].secretName")" = artifacts-tls ] && [ "$(envval "$stg" HODEI_PUBLIC_URL__PUBLIC_BASE_URL)" = https://artifacts.staging.example.com ] && echo ok || echo no)"
check "staging override: one API replica, halved limits, production requests untouched" "$([ "$(q "$stg" "$dep | .spec.replicas")" = 1 ] && [ "$(q "$stg" "$dep | .spec.template.spec.containers[0].resources.limits.cpu")" = 500m ] && [ "$(q "$stg" "$dep | .spec.template.spec.containers[0].resources.limits.memory")" = 512Mi ] && [ "$(q "$stg" "$dep | .spec.template.spec.containers[0].resources.requests.cpu")" = 100m ] && [ "$(q "$stg" "$dep | .spec.template.spec.containers[0].resources.requests.memory")" = 256Mi ] && echo ok || echo no)"
check "staging override: claims Delete (ephemeral) where production keeps Retain" "$([ "$(q "$stg" "$prod_alpha | .spec.persistentVolumeClaimRetentionPolicy.whenDeleted")" = Delete ] && [ "$(q "$stg" "$stg_zero | .spec.persistentVolumeClaimRetentionPolicy.whenDeleted")" = Delete ] && [ "$(q "$stg" "$prod_garage | .spec.persistentVolumeClaimRetentionPolicy.whenDeleted")" = Delete ] && [ "$(q "$prod" "$prod_alpha | .spec.persistentVolumeClaimRetentionPolicy.whenDeleted")" = Retain ] && echo ok || echo no)"
check "staging override: no delta switches NetworkPolicy off (same count as production-only)" "$([ "$(grep -c 'kind: NetworkPolicy' <<<"$stg")" = "$(grep -c 'kind: NetworkPolicy' <<<"$prod")" ] && [ "$(grep -c 'kind: NetworkPolicy' <<<"$stg")" = 4 ] && echo ok || echo no)"
check "staging override: no delta opens the admin API or declares a bundle (empty as in production-only)" "$([ -z "$(envval "$stg" HODEI_SECURITY__ADMIN_API_ENABLED)" ] && [ -z "$(envval "$prod" HODEI_SECURITY__ADMIN_API_ENABLED)" ] && [ -z "$(envval "$stg" HODEI_SECURITY__AUTH_ISSUER)" ] && [ -z "$(q "$stg" "$stg_cedar | .metadata.name")" ] && [ -z "$(q "$prod" "$stg_cedar | .metadata.name")" ] && echo ok || echo no)"
check "staging override: no delta pins the image by tag or digest (rendered image identical to production-only)" "$([ "$(q "$stg" "$dep | .spec.template.spec.containers[0].image")" = "$(q "$prod" "$dep | .spec.template.spec.containers[0].image")" ] && [ "$(q "$stg" "$dep | .spec.template.spec.containers[0].image")" = "$prod_repo@$prod_digest" ] && [ -z "$(yq -r '.image.tag // ""' "$stg_file")" ] && [ -z "$(yq -r '.image.digest // ""' "$stg_file")" ] && echo ok || echo no)"
check "staging override: preflight Job count unchanged from production-only render" "$([ "$(grep -c 'kind: Job' <<<"$stg")" = "$(grep -c 'kind: Job' <<<"$prod")" ] && echo ok || echo no)"
check "staging override: no Secret object is rendered" "$([ -z "$(q "$stg" 'select(.kind=="Secret") | .kind')" ] && echo ok || echo no)"

sts='select(.kind=="StatefulSet" and .metadata.name=="t-hodei-artifacts-garage")'
check "garage: two volumeClaimTemplates (meta, data)" "$([ "$(q "$rg" "$sts | [.spec.volumeClaimTemplates[].metadata.name] | join(\",\")")" = meta,data ] && echo ok || echo no)"
check "garage: both RWO" "$([ "$(q "$rg" "$sts | [.spec.volumeClaimTemplates[].spec.accessModes[0]] | unique | join(\",\")")" = ReadWriteOnce ] && echo ok || echo no)"
job='select(.kind=="ConfigMap" and .metadata.name=="t-hodei-artifacts-garage-bootstrap") | .data."bootstrap.sh"'
for s in UpdateClusterLayout ApplyClusterLayout CreateBucket ImportKey AllowBucketKey; do
  check "bootstrap script: $s" "$(grep -q "$s" <<<"$(q "$rg" "$job")" && echo ok || echo no)"
done
# --- No circular dependency with helm --wait ---
# The reconciler runs as an init container of the API pod: the pod cannot
# become Ready before the bucket exists, so `helm install --wait` converges.
# A post-install hook would run AFTER the API is Ready, behind the very
# readiness that needs the bucket it creates: no hook may remain.
check "bootstrap: no helm.sh hook in the render (the post-install hook deadlocks helm --wait)" "$([ "$(grep -c 'helm.sh/hook:' <<<"$rg")" = 0 ] && echo ok || echo no)"
check "bootstrap: the API pod declares the garage-bootstrap init container" "$([ -n "$(q "$rg" 'select(.kind=="Deployment") | .spec.template.spec.initContainers // [] | .[] | select(.name=="garage-bootstrap") | .name')" ] && echo ok || echo no)"
init='select(.kind=="Deployment") | .spec.template.spec.initContainers[] | select(.name=="garage-bootstrap")'
check "bootstrap: the reconciler reads the S3 key from a Secret, never inline" "$([ "$(q "$rg" "$init | .env[] | select(.name==\"SECRET_ACCESS_KEY\") | .valueFrom.secretKeyRef.name")" = hodei-s3 ] && echo ok || echo no)"
check "bootstrap: the init container mounts the reconciler script read-only" "$([ "$(q "$rg" "$init | .volumeMounts[] | select(.name==\"garage-bootstrap-scripts\") | .readOnly")" = true ] && echo ok || echo no)"
check "bootstrap: the declared Garage topology annotates the API pod template" "$([ -n "$(q "$rg" 'select(.kind=="Deployment") | .spec.template.metadata.annotations."hodei.io/garage-layout-declared"')" ] && echo ok || echo no)"
# --- Merged pod annotations: single YAML key with chart-managed precedence ---
rg_annot=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=alpha.example.invalid:9080 \
  --set storageBinding.provider=garage --set storageBinding.profile=balanced \
  --set storageBinding.capacity.declared=50G --set storageBinding.credentialMode=secretRef \
  --set storageBinding.redundancy.storeReplicas=2 \
  --set garage.enabled=true --set garage.existingSecret=hodei-s3 --set s3.existingSecret=hodei-s3 \
  --set s3.tls=false --set garage.replicas=2 --set garage.replicationFactor=2 \
  --set 'podAnnotations.example\.com/team=sec' \
  --set 'podAnnotations.hodei\.io/garage-layout-declared=user-override')
annot_key_count=$(python3 -c '
import sys, re
docs = sys.stdin.read().split("\n---")
dep = next(d for d in docs if re.search(r"(?m)^kind:\s*Deployment\b", d))
m = re.search(r"(?ms)^  template:\n    metadata:\n(.*?)(?=^    spec:)", dep)
meta = m.group(1) if m else ""
print(len(re.findall(r"(?m)^      annotations:\s*$", meta)))
' <<<"$rg_annot")
check "deployment: podAnnotations and Garage topology emit exactly one annotations key" "$([ "$annot_key_count" = 1 ] && echo ok || echo no)"
check "deployment: custom podAnnotations coexist with chart-managed Garage topology" "$([ "$(q "$rg_annot" 'select(.kind=="Deployment") | .spec.template.metadata.annotations."example.com/team"')" = sec ] && [ "$(q "$rg_annot" 'select(.kind=="Deployment") | .spec.template.metadata.annotations."hodei.io/garage-layout-declared"')" != user-override ] && [ -n "$(q "$rg_annot" 'select(.kind=="Deployment") | .spec.template.metadata.annotations."hodei.io/garage-layout-declared"')" ] && echo ok || echo no)"
check "deployment: annotations omitted cleanly when neither podAnnotations nor Garage bootstrap is active" "$([ "$(q "$base" 'select(.kind=="Deployment") | .spec.template.metadata.annotations')" = null ] && echo ok || echo no)"
check "graph+dgraph: Zero/Alpha StatefulSets with PVC templates" "$([ "$(q "$ext" 'select(.kind=="StatefulSet" and (.metadata.name|test("dgraph"))) | .spec.volumeClaimTemplates[0].metadata.name' | sort | tr "\n" ,)" = alpha-data,zero-data, ] && echo ok || echo no)"
# --- The ACL guardian only accepts logins from the declared pod ranges ---
check "dgraph: the alpha declares the pod ranges the ACL guardian accepts logins from" "$(grep -q -- '--security "whitelist=10.244.0.0/16"' <<<"$(q "$ext" 'select(.kind=="StatefulSet" and .metadata.name=="t-hodei-artifacts-dgraph-alpha") | .spec.template.spec.containers[0].args[0]')" && echo ok || echo no)"
# Capture each render's diagnostic in this shell, never in a shared /tmp file.
if err=$(helm template t "$chart" -f "$chart/values-graph.yaml" --set dgraph.securityWhitelist="" 2>&1 >/dev/null); then
  check "dgraph: an empty guardian whitelist fails the render" no
else
  check "dgraph: an empty guardian whitelist fails the render" "$(grep -q 'securityWhitelist' <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" -f "$chart/values-graph.yaml" --set dgraph.securityWhitelist=bogus 2>&1 >/dev/null); then
  check "dgraph: a non-CIDR guardian whitelist fails the render" no
else
  check "dgraph: a non-CIDR guardian whitelist fails the render" "$(grep -q 'semicolon separated list of IPs or CIDRs' <<<"$err" && echo ok || echo no)"
fi
# --- Dgraph live-boot contract (DPL-04): the Alpha scratch must land on
# the tmp volume (its default "t" is relative to the read-only
# rootfs) and --my must not come from the hostname binary, which
# cannot load in the image under the pod security context. ---
zero_args=$(q "$ext" 'select(.kind=="StatefulSet" and .metadata.name=="t-hodei-artifacts-dgraph-zero") | .spec.template.spec.containers[0].args[0]')
alpha_args=$(q "$ext" 'select(.kind=="StatefulSet" and .metadata.name=="t-hodei-artifacts-dgraph-alpha") | .spec.template.spec.containers[0].args[0]')
check "dgraph: the alpha declares --tmp on the tmp volume and each role reads /etc/hostname in its --my (no hostname binary in either)" "$(grep -q -- '--tmp=/tmp/dgraph-tmp' <<<"$alpha_args" && grep -qF -- '--my=$(cat /etc/hostname)' <<<"$zero_args" && grep -qF -- '--my=$(cat /etc/hostname)' <<<"$alpha_args" && ! grep -qF '$(hostname)' <<<"$zero_args" && ! grep -qF '$(hostname)' <<<"$alpha_args" && echo ok || echo no)"
# --- Runtime JWT secret gating (DPL-04): a lone JWT secret trips the
# product's fail-closed production-auth validator at boot, so the
# chart renders it only inside the complete security bundle. ---
rtsec=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set secrets.existingSecret=hodei-runtime)
check "runtime: the JWT secret is not rendered without the production-auth bundle (signer still renders)" "$([ -z "$(envof "$rtsec" HODEI_SECURITY__AUTH_JWT_SECRET)" ] && [ -n "$(envof "$rtsec" HODEI_METADATA_SIGNER_ARMOR)" ] && echo ok || echo no)"
rtbundle=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set secrets.existingSecret=hodei-runtime --set security.authIssuer=https://issuer.example --set security.authAudience=hodei-artifacts --set security.authorizationPolicyPath=/etc/hodei/policies.cedar --set security.authorizationSchemaPath=/etc/hodei/schema.json)
check "runtime: a complete production-auth bundle renders the JWT secret and the four bundle variables" "$([ -n "$(envof "$rtbundle" HODEI_SECURITY__AUTH_JWT_SECRET)" ] && [ "$(envval "$rtbundle" HODEI_SECURITY__AUTH_ISSUER)" = https://issuer.example ] && [ "$(envval "$rtbundle" HODEI_SECURITY__AUTH_AUDIENCE)" = hodei-artifacts ] && [ "$(envval "$rtbundle" HODEI_SECURITY__AUTHORIZATION_POLICY_PATH)" = /etc/hodei/policies.cedar ] && [ "$(envval "$rtbundle" HODEI_SECURITY__AUTHORIZATION_SCHEMA_PATH)" = /etc/hodei/schema.json ] && echo ok || echo no)"
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set secrets.existingSecret=hodei-runtime --set security.authIssuer=https://issuer.example 2>&1 >/dev/null); then
  check "runtime: a partial production-auth bundle fails the render" no
else
  check "runtime: a partial production-auth bundle fails the render" "$(grep -q 'full production-auth bundle' <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set security.authIssuer=https://issuer.example --set security.authAudience=hodei-artifacts --set security.authorizationPolicyPath=/etc/hodei/policies.cedar --set security.authorizationSchemaPath=/etc/hodei/schema.json 2>&1 >/dev/null); then
  check "runtime: a complete production-auth bundle without secrets.existingSecret fails the render" no
else
  check "runtime: a complete production-auth bundle without secrets.existingSecret fails the render" "$(grep -q 'declared production-auth bundle requires secrets.existingSecret' <<<"$err" && echo ok || echo no)"
fi

# --- Trusted-publishers credential secret (HSP-534): opt-in by
# reference. Declared (security.publisherCredentialSecret.existingSecret),
# it renders HODEI_SECURITY__PUBLISHER_CREDENTIAL_SECRET from the
# operator Secret and the product mounts the OIDC exchange (only with
# the proxy plane; without it the product refuses to boot on purpose,
# src/bootstrap.rs wire_graph_publishers). Undeclared, nothing renders
# — byte-identical to the base above — and the handler keeps answering
# 501 honestly (src/handlers/publishers.rs). The production profile
# declares it closed. ---
pubsec=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set security.publisherCredentialSecret.existingSecret=hodei-runtime)
check "publishers: a declared credential secret renders its env from the operator Secret by reference, never inline" "$([ -z "$(q "$pubsec" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_SECURITY__PUBLISHER_CREDENTIAL_SECRET\") | .value // \"\"")" ] && [ "$(q "$pubsec" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_SECURITY__PUBLISHER_CREDENTIAL_SECRET\") | .valueFrom.secretKeyRef.name")" = hodei-runtime ] && [ "$(q "$pubsec" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_SECURITY__PUBLISHER_CREDENTIAL_SECRET\") | .valueFrom.secretKeyRef.key")" = publisher-credential-secret ] && echo ok || echo no)"
pubcustom=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set security.publisherCredentialSecret.existingSecret=custom-sec --set security.publisherCredentialSecret.key=mi-clave)
check "publishers: a declared custom Secret and key are honored verbatim" "$([ "$(q "$pubcustom" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_SECURITY__PUBLISHER_CREDENTIAL_SECRET\") | .valueFrom.secretKeyRef.name")" = custom-sec ] && [ "$(q "$pubcustom" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_SECURITY__PUBLISHER_CREDENTIAL_SECRET\") | .valueFrom.secretKeyRef.key")" = mi-clave ] && echo ok || echo no)"
check "publishers: undeclared renders no credential env in the base or the production profile (501 surface stays inert)" "$([ -z "$(envof "$base" HODEI_SECURITY__PUBLISHER_CREDENTIAL_SECRET)" ] && [ -z "$(envof "$prod" HODEI_SECURITY__PUBLISHER_CREDENTIAL_SECRET)" ] && echo ok || echo no)"
pubclosed=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=alpha.example.invalid:9080 --set security.publisherCredentialSecret.existingSecret=)
check "publishers: explicitly closed renders byte-identical to the base" "$([ "$pubclosed" = "$base" ] && echo ok || echo no)"
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set security.publisherCredentialSecret.existingSecret=hodei-runtime --set security.publisherCredentialSecret.key= 2>&1 >/dev/null); then
  check "publishers: a declared Secret with an empty key fails naming the remedy" no
else
  check "publishers: a declared Secret with an empty key fails naming the remedy" "$(grep -q 'publisherCredentialSecret.key is empty' <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set security.publisherCredentialSecre.existingSecret=x 2>&1 >/dev/null); then
  check "publishers: schema typo publisherCredentialSecre fails naming the key" no
else
  check "publishers: schema typo publisherCredentialSecre fails naming the key" "$(grep -q "publisherCredentialSecre" <<<"$err" && echo ok || echo no)"
fi

# --- Install preflight (DIST-07 / HSP-542): a Helm pre-install/
# pre-upgrade hook Job that fails the install against the live
# cluster when a Secret declared in values is missing or lacks a
# consumed key. OFF by default (byte-identical render), ON in the
# production profile. The checklist is generated from the values:
# the production render below is the contract (the five declared
# Secrets with their consumed keys; the JWT key only inside a
# declared bundle, never loose — DPL-04). The script behaviour is
# exercised against a fake curl, like the Garage reconciler double
# at the end of this suite: render-only, never a cluster. ---
pf_off=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=alpha.example.invalid:9080 --set preflight.enabled=false)
check "preflight: explicitly disabled renders byte-identical to the base" "$([ "$pf_off" = "$base" ] && echo ok || echo no)"
pfjob='select(.kind=="Job" and .metadata.name=="t-hodei-artifacts-preflight")'
pfcm='select(.kind=="ConfigMap" and .metadata.name=="t-hodei-artifacts-preflight")'
pfrole='select(.kind=="Role" and .metadata.name=="t-hodei-artifacts-preflight")'
pf_timeout=$(yq -r '.preflight.timeoutSeconds' "$chart/values.yaml")
check "production preflight: the hook Job renders with one attempt, the declared deadline and both hooks" "$([ "$(q "$prod" "$pfjob | .spec.backoffLimit")" = 0 ] && [ "$(q "$prod" "$pfjob | .spec.activeDeadlineSeconds")" = "$pf_timeout" ] && [ "$(q "$prod" "$pfjob | .metadata.annotations.\"helm.sh/hook\"")" = "pre-install,pre-upgrade" ] && [ "$(q "$prod" "$pfjob | .metadata.annotations.\"helm.sh/hook-delete-policy\"")" = "before-hook-creation,hook-succeeded" ] && echo ok || echo no)"
check "production preflight: RBAC is get-only on exactly the declared Secrets, by resourceNames" "$([ "$(q "$prod" "$pfrole | [.rules[0].verbs[]] | join(\",\")")" = get ] && [ "$(q "$prod" "$pfrole | [.rules[0].resources[]] | join(\",\")")" = secrets ] && [ "$(q "$prod" "$pfrole | [.rules[0].resourceNames[]] | join(\",\")")" = "hodei-dgraph-acl,hodei-dgraph-credentials,hodei-garage,hodei-runtime,hodei-s3" ] && echo ok || echo no)"
check "production preflight: the checklist carries each declared Secret with its consumed keys and no loose JWT" "$(q "$prod" "$pfcm | .data.\"checks.txt\"" | grep -qx 'REQUIRED|hodei-dgraph-credentials|password' && q "$prod" "$pfcm | .data.\"checks.txt\"" | grep -qx 'REQUIRED|hodei-dgraph-acl|hmac-secret' && q "$prod" "$pfcm | .data.\"checks.txt\"" | grep -qx 'REQUIRED|hodei-garage|admin-token,rpc-secret' && q "$prod" "$pfcm | .data.\"checks.txt\"" | grep -qx 'REQUIRED|hodei-s3|access-key-id,secret-access-key' && q "$prod" "$pfcm | .data.\"checks.txt\"" | grep -qx 'REQUIRED|hodei-runtime|metadata-signer-armor' && ! q "$prod" "$pfcm | .data.\"checks.txt\"" | grep -q 'auth-jwt-secret' && echo ok || echo no)"
pf_image_repo=$(yq -r '.preflight.image.repository' "$chart/values.yaml")
pf_image_tag=$(yq -r '.preflight.image.tag' "$chart/values.yaml")
pf_image_digest=$(yq -r '.preflight.image.digest' "$chart/values.yaml")
check "preflight: the Job image is the declared pin, shared with the Garage reconciler image" "$([ "$(q "$prod" "$pfjob | .spec.template.spec.containers[0].image")" = "$pf_image_repo:$pf_image_tag@$pf_image_digest" ] && [ "$pf_image_repo" = "$(yq -r '.garage.bootstrap.image.repository' "$chart/values.yaml")" ] && [ "$pf_image_tag" = "$(yq -r '.garage.bootstrap.image.tag' "$chart/values.yaml")" ] && [ "$pf_image_digest" = "$(yq -r '.garage.bootstrap.image.digest' "$chart/values.yaml")" ] && echo ok || echo no)"
pfbundle=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set preflight.enabled=true --set secrets.existingSecret=hodei-runtime --set security.authIssuer=https://issuer.example --set security.authAudience=hodei-artifacts --set security.authorizationPolicyPath=/etc/hodei/policies.cedar --set security.authorizationSchemaPath=/etc/hodei/schema.json)
check "preflight: with the production-auth bundle declared the checklist requires the JWT key" "$(q "$pfbundle" "$pfcm | .data.\"checks.txt\"" | grep -qx 'REQUIRED|hodei-runtime|auth-jwt-secret,metadata-signer-armor' && echo ok || echo no)"
pfcedar=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set preflight.enabled=true --set secrets.existingSecret=hodei-runtime --set security.authIssuer=https://issuer.example --set security.authAudience=hodei-artifacts --set security.authorizationBundle.enabled=true --set-file security.authorizationBundle.policiesCedar="$root/config/examples/policies.cedar" --set-file security.authorizationBundle.schemaJson="$root/config/examples/schema.json")
check "preflight: with the chart-managed Cedar bundle the effective bundle still requires the JWT key" "$(q "$pfcedar" "$pfcm | .data.\"checks.txt\"" | grep -qx 'REQUIRED|hodei-runtime|auth-jwt-secret,metadata-signer-armor' && echo ok || echo no)"
pfpub=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set preflight.enabled=true --set secrets.existingSecret=hodei-runtime --set security.publisherCredentialSecret.existingSecret=hodei-runtime)
check "preflight: a declared publisher credential joins the same Secret checklist line" "$(q "$pfpub" "$pfcm | .data.\"checks.txt\"" | grep -qx 'REQUIRED|hodei-runtime|metadata-signer-armor,publisher-credential-secret' && echo ok || echo no)"
pfwi=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set preflight.enabled=true)
check "preflight: under workloadIdentity no S3 Secret is checked (nothing is consumed)" "$(q "$pfwi" "$pfcm | .data.\"checks.txt\"" | grep -qx 'REQUIRED|hodei-dgraph-credentials|password' && ! q "$pfwi" "$pfcm | .data.\"checks.txt\"" | grep -q 'access-key-id' && echo ok || echo no)"
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set preflight.enable=true 2>&1 >/dev/null); then
  check "preflight: schema typo preflight.enable fails naming the key" no
else
  check "preflight: schema typo preflight.enable fails naming the key" "$(grep -q "preflight" <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set preflight.enabled=true --set preflight.timeoutSeconds=0 2>&1 >/dev/null); then
  check "preflight: a zero deadline fails naming the remedy" no
else
  check "preflight: a zero deadline fails naming the remedy" "$(grep -q 'preflight.timeoutSeconds must be >= 1' <<<"$err" && echo ok || echo no)"
fi
# Local double of the hook script: the production checklist and script
# are extracted from the render and run under sh against a fake curl
# that answers Secret GETs from scenario directories (one file per
# existing Secret, one key name per line). The fake values are a fixed
# base64 sentinel: the script output must never contain it.
pfwork=$(mktemp -d)
mkdir -p "$pfwork/bin"
q "$prod" "$pfcm | .data.\"preflight.sh\"" > "$pfwork/preflight.sh"
q "$prod" "$pfcm | .data.\"checks.txt\"" > "$pfwork/checks.txt"
cat > "$pfwork/bin/curl" <<'FAKEEOF'
#!/bin/sh
url=""
for a in "$@"; do url="$a"; done
case "$url" in
  */secrets/*) ;;
  *) echo "fake-curl: unexpected url $url" >&2; printf '\n000'; exit 0 ;;
esac
name=${url##*/secrets/}
if [ "${FAKE_UNREACHABLE:-0}" = "1" ]; then
  echo "fake-curl: could not connect" >&2
  printf '\n000'
  exit 7
fi
if [ "${FAKE_FORBIDDEN:-0}" = "1" ]; then
  printf '{"kind":"Status","reason":"Forbidden","code":403}'
  printf '\n403'
  exit 0
fi
file="${FAKE_SECRETS_DIR:-}/$name"
if [ ! -f "$file" ]; then
  printf '{"kind":"Status","reason":"NotFound","code":404}'
  printf '\n404'
  exit 0
fi
data=""
while IFS= read -r k; do
  [ -n "$k" ] || continue
  if [ -n "$data" ]; then data="$data,"; fi
  data="$data\"$k\":\"dmFsdWUtdGVzdA==\""
done < "$file"
printf '{"apiVersion":"v1","kind":"Secret","metadata":{"name":"%s","annotations":{"example.com/decoy":"\\"data\\":{\\"decoy-key\\":\\"eA==\\"}"}},"data":{%s},"type":"Opaque"}' "$name" "$data"
printf '\n200'
FAKEEOF
chmod +x "$pfwork/bin/curl"
echo fake-token > "$pfwork/token"
for scen in complete missing-secret missing-key; do
  mkdir -p "$pfwork/$scen"
  printf 'hmac-secret\n' > "$pfwork/$scen/hodei-dgraph-acl"
  printf 'password\n' > "$pfwork/$scen/hodei-dgraph-credentials"
  printf 'rpc-secret\nadmin-token\n' > "$pfwork/$scen/hodei-garage"
  printf 'access-key-id\nsecret-access-key\n' > "$pfwork/$scen/hodei-s3"
  printf 'metadata-signer-armor\n' > "$pfwork/$scen/hodei-runtime"
done
rm "$pfwork/missing-secret/hodei-s3"
printf 'auth-jwt-secret\n' > "$pfwork/missing-key/hodei-runtime"
pf_run() { # scenario-dir forbidden unreachable -> rc in $pf_rc, output in $pf_out
  pf_rc=0
  pf_out=$(PATH="$pfwork/bin:$PATH" KUBERNETES_SERVICE_HOST=10.0.0.1 KUBERNETES_SERVICE_PORT_HTTPS=443 PREFLIGHT_NAMESPACE=hodei-artifacts PREFLIGHT_CHECKS_FILE="$pfwork/checks.txt" PREFLIGHT_TOKEN_FILE="$pfwork/token" PREFLIGHT_CA_FILE="$pfwork/ca.crt" FAKE_SECRETS_DIR="$pfwork/$1" FAKE_FORBIDDEN="${2:-0}" FAKE_UNREACHABLE="${3:-0}" sh "$pfwork/preflight.sh" 2>&1) || pf_rc=$?
}
pf_run complete
check "preflight double: a complete cluster passes with the OK summary and prints no value (nor the decoy annotation key)" "$([ "$pf_rc" = 0 ] && grep -q 'preflight OK: verified 5 declared secrets (7 keys)' <<<"$pf_out" && ! grep -q 'dmFsdWUtdGVzdA' <<<"$pf_out" && ! grep -q 'decoy-key' <<<"$pf_out" && echo ok || echo no)"
pf_run missing-secret
check "preflight double: an absent Secret fails naming it with the create remedy" "$([ "$pf_rc" = 1 ] && grep -q 'secret "hodei-s3" does not exist' <<<"$pf_out" && grep -q 'kubectl create secret generic hodei-s3 -n hodei-artifacts --from-literal=access-key-id="<valor>" --from-literal=secret-access-key="<valor>"' <<<"$pf_out" && grep -q 'preflight FAILED' <<<"$pf_out" && echo ok || echo no)"
pf_run missing-key
check "preflight double: an absent key fails naming the key with the recreate remedy" "$([ "$pf_rc" = 1 ] && grep -q 'secret "hodei-runtime".*missing key(s): metadata-signer-armor' <<<"$pf_out" && grep -q 'kubectl delete secret hodei-runtime -n hodei-artifacts && kubectl create secret generic hodei-runtime' <<<"$pf_out" && ! grep -q 'dmFsdWUtdGVzdA' <<<"$pf_out" && echo ok || echo no)"
pf_run complete 1
check "preflight double: a refused read (403) fails as cannot-verify naming RBAC" "$([ "$pf_rc" = 2 ] && grep -q 'HTTP 403' <<<"$pf_out" && grep -q 'RoleBinding' <<<"$pf_out" && echo ok || echo no)"
pf_run complete 0 1
check "preflight double: an unreachable API server fails as cannot-verify" "$([ "$pf_rc" = 2 ] && grep -q 'cannot verify' <<<"$pf_out" && grep -q 'HTTP 000' <<<"$pf_out" && echo ok || echo no)"
rm -rf "$pfwork"

# --- Chart-managed Cedar bundle + admin switch (HSP-533.1): the
# operator declares the bundle content in its own values; the chart
# renders one ConfigMap and mounts it at the effective authorization
# paths, and security.adminApiEnabled renders the product switch.
# Disabled, nothing of this renders and the operator's own
# ConfigMap/Secret via extraVolumes remains the way. ---
cedarbundle=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set secrets.existingSecret=hodei-runtime --set security.authIssuer=https://issuer.example --set security.authAudience=hodei-artifacts --set security.adminApiEnabled=true --set security.authorizationBundle.enabled=true --set-file security.authorizationBundle.policiesCedar="$root/config/examples/policies.cedar" --set-file security.authorizationBundle.schemaJson="$root/config/examples/schema.json")
cedarcm='select(.kind=="ConfigMap" and .metadata.name=="t-hodei-artifacts-cedar")'
check "cedar bundle: the chart renders the declared bundle as a ConfigMap with both keys" "$([ -n "$(q "$cedarbundle" "$cedarcm | .data.\"policies.cedar\"")" ] && [ -n "$(q "$cedarbundle" "$cedarcm | .data.\"schema.json\"")" ] && grep -q 'AccessAdminApi' <<<"$(q "$cedarbundle" "$cedarcm | .data.\"policies.cedar\"")" && grep -q 'AccessAdminApi' <<<"$(q "$cedarbundle" "$cedarcm | .data.\"schema.json\"")" && echo ok || echo no)"
check "cedar bundle: the Deployment mounts both keys at the default effective paths and renders the admin switch" "$([ "$(q "$cedarbundle" "$dep | .spec.template.spec.volumes[] | select(.name==\"cedar-bundle\") | .configMap.name")" = t-hodei-artifacts-cedar ] && [ "$(q "$cedarbundle" "$dep | .spec.template.spec.containers[0].volumeMounts[] | select(.name==\"cedar-bundle\" and .subPath==\"policies.cedar\") | .mountPath")" = /etc/hodei/policies.cedar ] && [ "$(q "$cedarbundle" "$dep | .spec.template.spec.containers[0].volumeMounts[] | select(.name==\"cedar-bundle\" and .subPath==\"schema.json\") | .mountPath")" = /etc/hodei/schema.json ] && [ "$(q "$cedarbundle" "$dep | .spec.template.spec.containers[0].volumeMounts[] | select(.name==\"cedar-bundle\" and .subPath==\"policies.cedar\") | .readOnly")" = true ] && [ "$(envval "$cedarbundle" HODEI_SECURITY__AUTHORIZATION_POLICY_PATH)" = /etc/hodei/policies.cedar ] && [ "$(envval "$cedarbundle" HODEI_SECURITY__AUTHORIZATION_SCHEMA_PATH)" = /etc/hodei/schema.json ] && [ "$(envval "$cedarbundle" HODEI_SECURITY__ADMIN_API_ENABLED)" = true ] && echo ok || echo no)"
cedarcustom=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set secrets.existingSecret=hodei-runtime --set security.authIssuer=https://issuer.example --set security.authAudience=hodei-artifacts --set security.authorizationPolicyPath=/etc/cedar/pol.cedar --set security.authorizationSchemaPath=/etc/cedar/sch.json --set security.authorizationBundle.enabled=true --set-file security.authorizationBundle.policiesCedar="$root/config/examples/policies.cedar" --set-file security.authorizationBundle.schemaJson="$root/config/examples/schema.json")
check "cedar bundle: declared authorization paths drive both the env and the mounts" "$([ "$(envval "$cedarcustom" HODEI_SECURITY__AUTHORIZATION_POLICY_PATH)" = /etc/cedar/pol.cedar ] && [ "$(q "$cedarcustom" "$dep | .spec.template.spec.containers[0].volumeMounts[] | select(.name==\"cedar-bundle\" and .subPath==\"policies.cedar\") | .mountPath")" = /etc/cedar/pol.cedar ] && [ "$(q "$cedarcustom" "$dep | .spec.template.spec.containers[0].volumeMounts[] | select(.name==\"cedar-bundle\" and .subPath==\"schema.json\") | .mountPath")" = /etc/cedar/sch.json ] && echo ok || echo no)"
check "cedar bundle: the pod template carries the bundle content checksum so a content-only change rolls the pods" "$(grep -qE '^[0-9a-f]{64}$' <<<"$(q "$cedarbundle" "$dep | .spec.template.metadata.annotations.\"hodei.io/cedar-bundle-checksum\"")" && ! grep -qE '^[0-9a-f]{64}$' <<<"$(q "$base" "$dep | .spec.template.metadata.annotations.\"hodei.io/cedar-bundle-checksum\"")" && echo ok || echo no)"
check "cedar bundle: disabled by default renders no ConfigMap, no volume and no admin env" "$([ -z "$(q "$base" "$cedarcm | .metadata.name")" ] && [ -z "$(q "$base" "$dep | .spec.template.spec.volumes[] | select(.name==\"cedar-bundle\") | .name")" ] && [ -z "$(envof "$base" HODEI_SECURITY__ADMIN_API_ENABLED)" ] && echo ok || echo no)"
extcedar=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set graph.tls.enabled=false --set secrets.existingSecret=hodei-runtime --set security.authIssuer=https://issuer.example --set security.authAudience=hodei-artifacts --set security.authorizationPolicyPath=/etc/hodei/policies.cedar --set security.authorizationSchemaPath=/etc/hodei/schema.json --set extraVolumes[0].name=cedar --set extraVolumes[0].configMap.name=hodei-lab-cedar --set extraVolumeMounts[0].name=cedar --set extraVolumeMounts[0].mountPath=/etc/hodei)
check "cedar bundle: the external operator ConfigMap via extraVolumes still renders without the chart bundle" "$([ -z "$(q "$extcedar" "$cedarcm | .metadata.name")" ] && [ "$(q "$extcedar" "$dep | .spec.template.spec.volumes[] | select(.name==\"cedar\") | .configMap.name")" = hodei-lab-cedar ] && [ "$(envval "$extcedar" HODEI_SECURITY__AUTHORIZATION_POLICY_PATH)" = /etc/hodei/policies.cedar ] && echo ok || echo no)"
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set secrets.existingSecret=hodei-runtime --set security.authIssuer=https://issuer.example --set security.authAudience=hodei-artifacts --set security.authorizationBundle.enabled=true 2>&1 >/dev/null); then
  check "cedar bundle: enabled without content fails naming the missing content" no
else
  check "cedar bundle: enabled without content fails naming the missing content" "$(grep -q 'policiesCedar' <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set-file security.authorizationBundle.policiesCedar="$root/config/examples/policies.cedar" 2>&1 >/dev/null); then
  check "cedar bundle: content without enabled fails naming the switch" no
else
  check "cedar bundle: content without enabled fails naming the switch" "$(grep -q 'authorizationBundle.enabled is false' <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set secrets.existingSecret=hodei-runtime --set security.authIssuer=https://issuer.example --set security.authorizationBundle.enabled=true --set-file security.authorizationBundle.policiesCedar="$root/config/examples/policies.cedar" --set-file security.authorizationBundle.schemaJson="$root/config/examples/schema.json" 2>&1 >/dev/null); then
  check "cedar bundle: a partial production-auth bundle (issuer only) fails naming the remedy" no
else
  check "cedar bundle: a partial production-auth bundle (issuer only) fails naming the remedy" "$(grep -q 'authIssuer and security.authAudience' <<<"$err" && echo ok || echo no)"
fi
# --- Goldfish path guards (HSP-533.1): the volume-name guard is not
# enough, because the apiserver also rejects two mounts on one
# mountPath and a bundle file nested under/over an operator mount.
# And a directory-type Cedar path must fail as a Cedar path, before
# the generic graph-TLS CA overlap guard, naming the Cedar value. ---
cedar_on=(--set secrets.existingSecret=hodei-runtime --set security.authIssuer=https://issuer.example --set security.authAudience=hodei-artifacts --set security.authorizationBundle.enabled=true --set-file security.authorizationBundle.policiesCedar="$root/config/examples/policies.cedar" --set-file security.authorizationBundle.schemaJson="$root/config/examples/schema.json")
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 "${cedar_on[@]}" --set extraVolumes[0].name=other --set extraVolumes[0].configMap.name=whatever --set extraVolumeMounts[0].name=other --set extraVolumeMounts[0].mountPath=/etc/hodei/policies.cedar 2>&1 >/dev/null); then
  check "cedar bundle: an extraVolumeMounts mountPath equal to the effective policy path under another name fails naming the collision" no
else
  check "cedar bundle: an extraVolumeMounts mountPath equal to the effective policy path under another name fails naming the collision" "$(grep -q 'collides with the chart-managed Cedar bundle file' <<<"$err" && grep -q '/etc/hodei/policies.cedar' <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 "${cedar_on[@]}" --set extraVolumes[0].name=other --set extraVolumes[0].configMap.name=whatever --set extraVolumeMounts[0].name=other --set extraVolumeMounts[0].mountPath=/etc/hodei/policies.cedar/sub 2>&1 >/dev/null); then
  check "cedar bundle: an extraVolumeMounts mountPath nested under the effective policy file fails naming the collision" no
else
  check "cedar bundle: an extraVolumeMounts mountPath nested under the effective policy file fails naming the collision" "$(grep -q 'collides with the chart-managed Cedar bundle file' <<<"$err" && grep -q '/etc/hodei/policies.cedar/sub' <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 "${cedar_on[@]}" --set extraVolumes[0].name=other --set extraVolumes[0].configMap.name=whatever --set extraVolumeMounts[0].name=other --set extraVolumeMounts[0].mountPath=/etc/hodei 2>&1 >/dev/null); then
  check "cedar bundle: an extraVolumeMounts mountPath containing the effective bundle files fails naming the collision" no
else
  check "cedar bundle: an extraVolumeMounts mountPath containing the effective bundle files fails naming the collision" "$(grep -q 'collides with the chart-managed Cedar bundle file' <<<"$err" && echo ok || echo no)"
fi
check "cedar bundle: a disjoint extraVolumeMounts mount beside the bundle files still renders" "$(yes helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 "${cedar_on[@]}" --set extraVolumes[0].name=other --set extraVolumes[0].configMap.name=whatever --set extraVolumeMounts[0].name=other --set extraVolumeMounts[0].mountPath=/etc/hodei/policies.cedar-other)"
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 "${cedar_on[@]}" --set security.authorizationPolicyPath=/ 2>&1 >/dev/null); then
  check "cedar bundle: authorizationPolicyPath=/ fails as an unusable Cedar file path, not as a CA overlap" no
else
  check "cedar bundle: authorizationPolicyPath=/ fails as an unusable Cedar file path, not as a CA overlap" "$(grep -q 'security.authorizationPolicyPath' <<<"$err" && grep -q 'is not a usable file path' <<<"$err" && ! grep -q 'caCertPath mount directory' <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 "${cedar_on[@]}" --set security.authorizationPolicyPath=/etc/hodei 2>&1 >/dev/null); then
  check "cedar bundle: a directory authorizationPolicyPath fails as an unusable Cedar file path, not as a CA overlap" no
else
  check "cedar bundle: a directory authorizationPolicyPath fails as an unusable Cedar file path, not as a CA overlap" "$(grep -q 'security.authorizationPolicyPath' <<<"$err" && grep -q 'is not a usable file path' <<<"$err" && ! grep -q 'caCertPath mount directory' <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 "${cedar_on[@]}" --set security.authorizationPolicyPath=/srv/cedar --set security.authorizationSchemaPath=/srv/cedar/schema.json 2>&1 >/dev/null); then
  check "cedar bundle: an authorizationPolicyPath that parents the schema path fails as an unusable Cedar file path" no
else
  check "cedar bundle: an authorizationPolicyPath that parents the schema path fails as an unusable Cedar file path" "$(grep -q 'security.authorizationPolicyPath' <<<"$err" && grep -q 'is not a usable file path' <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 "${cedar_on[@]}" --set security.authorizationPolicyPath=/etc/hodei/dgraph 2>&1 >/dev/null); then
  check "cedar bundle: an authorizationPolicyPath that parents caCertPath fails as an unusable Cedar file path" no
else
  check "cedar bundle: an authorizationPolicyPath that parents caCertPath fails as an unusable Cedar file path" "$(grep -q 'security.authorizationPolicyPath' <<<"$err" && grep -q 'is not a usable file path' <<<"$err" && ! grep -q 'caCertPath mount directory' <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 "${cedar_on[@]}" --set security.authorizationSchemaPath=/ 2>&1 >/dev/null); then
  check "cedar bundle: authorizationSchemaPath=/ fails as an unusable Cedar file path, not as a CA overlap" no
else
  check "cedar bundle: authorizationSchemaPath=/ fails as an unusable Cedar file path, not as a CA overlap" "$(grep -q 'security.authorizationSchemaPath' <<<"$err" && grep -q 'is not a usable file path' <<<"$err" && ! grep -q 'caCertPath mount directory' <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 "${cedar_on[@]}" --set security.authorizationSchemaPath=/etc/hodei 2>&1 >/dev/null); then
  check "cedar bundle: a directory authorizationSchemaPath fails as an unusable Cedar file path, not as a CA overlap" no
else
  check "cedar bundle: a directory authorizationSchemaPath fails as an unusable Cedar file path, not as a CA overlap" "$(grep -q 'security.authorizationSchemaPath' <<<"$err" && grep -q 'is not a usable file path' <<<"$err" && ! grep -q 'caCertPath mount directory' <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 "${cedar_on[@]}" --set security.authorizationSchemaPath=/srv/cedar --set security.authorizationPolicyPath=/srv/cedar/policies.cedar 2>&1 >/dev/null); then
  check "cedar bundle: an authorizationSchemaPath that parents the policy path fails as an unusable Cedar file path" no
else
  check "cedar bundle: an authorizationSchemaPath that parents the policy path fails as an unusable Cedar file path" "$(grep -q 'security.authorizationSchemaPath' <<<"$err" && grep -q 'is not a usable file path' <<<"$err" && echo ok || echo no)"
fi
check "cedar bundle: config/examples/schema.json declares every action of src/actions.rs (Admin::AccessAdminApi and scope attributes included)" "$(python3 -c '
import json,re,sys
root=sys.argv[1]
src=open(root+"/src/actions.rs").read()
acts=sorted(set(re.findall(r"ActionId::new\(\"(admin|artifacts)\",\s*\"([A-Za-z]+)\"\)",src)))
sch=json.load(open(root+"/config/examples/schema.json"))
missing=[]
for svc,name in acts:
    ns="Admin" if svc=="admin" else "Artifacts"
    if name not in sch.get(ns,{}).get("actions",{}): missing.append(ns+"::"+name)
attrs=sch["Artifacts"]["entityTypes"]["Repository"]["shape"]["attributes"]
if not {"namespace","tags"} <= set(attrs): missing.append("Artifacts::Repository scope attributes")
print("ok" if not missing else "missing:"+",".join(missing))
' "$root")"

# --- Console trap (HSP-516): console on + no bundle renders by default
# (the NOTES warn and the runbook verification fails the deployment),
# but a profile that sets security.requireBundleForConsole fails the
# render with the remedy; headless (console off) or with the complete
# bundle it renders. The install NOTES carry the warning (visible via
# a client dry-run), and a schema typo on the new key is rejected. ---
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set security.requireBundleForConsole=true 2>&1 >/dev/null); then
  check "console trap: requireBundleForConsole without the bundle fails naming the remedy" no
else
  check "console trap: requireBundleForConsole without the bundle fails naming the remedy" "$(grep -q 'security.requireBundleForConsole is set and console.enabled is true' <<<"$err" && grep -q 'console.enabled=false' <<<"$err" && echo ok || echo no)"
fi
check "console trap: requireBundleForConsole with the console off renders (headless)" "$(yes helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set security.requireBundleForConsole=true --set console.enabled=false)"
rtreq=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set security.requireBundleForConsole=true --set secrets.existingSecret=hodei-runtime --set security.authIssuer=https://issuer.example --set security.authAudience=hodei-artifacts --set security.authorizationPolicyPath=/etc/hodei/policies.cedar --set security.authorizationSchemaPath=/etc/hodei/schema.json)
check "console trap: requireBundleForConsole with the complete bundle renders" "$([ -n "$(envof "$rtreq" HODEI_SECURITY__AUTH_JWT_SECRET)" ] && echo ok || echo no)"
if notes=$(helm install t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --dry-run=client 2>&1); then
  grep -q 'WARNING (console without the security bundle' <<<"$notes" && check "console trap: the install NOTES warn when the console has no bundle" ok || check "console trap: the install NOTES warn when the console has no bundle" no
else
  check "console trap: the install NOTES warn when the console has no bundle" no
fi
if notes=$(helm install t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set secrets.existingSecret=hodei-runtime --set security.authIssuer=https://issuer.example --set security.authAudience=hodei-artifacts --set security.authorizationPolicyPath=/etc/hodei/policies.cedar --set security.authorizationSchemaPath=/etc/hodei/schema.json --dry-run=client 2>&1); then
  grep -q 'WARNING (console without the security bundle' <<<"$notes" && check "console trap: the install NOTES stay silent with the complete bundle" no || check "console trap: the install NOTES stay silent with the complete bundle" ok
else
  check "console trap: the install NOTES stay silent with the complete bundle" no
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set security.requireBundleForConsol=true 2>&1 >/dev/null); then
  check "console trap: schema typo requireBundleForConsol fails naming the key" no
else
  check "console trap: schema typo requireBundleForConsol fails naming the key" "$(grep -q "requireBundleForConsol" <<<"$err" && echo ok || echo no)"
fi

check "removed profile standalone fails" "$([ "$(yes helm template t "$chart" "${creds[@]}" --set profile=standalone)" = no ] && echo ok || echo no)"
check "removed profile rocksdb-garage fails" "$([ "$(yes helm template t "$chart" "${creds[@]}" --set profile=rocksdb-garage)" = no ] && echo ok || echo no)"
check "invalid profile fails" "$([ "$(yes helm template t "$chart" "${creds[@]}" --set profile=bogus)" = no ] && echo ok || echo no)"
check "no credentials Secret fails (the ACL password is never rendered)" "$([ "$(yes helm template t "$chart" --set graph.endpoint=a:1)" = no ] && echo ok || echo no)"
check "no Alpha endpoint fails without the in-cluster Dgraph" "$([ "$(yes helm template t "$chart" "${creds[@]}")" = no ] && echo ok || echo no)"
check "garage without Secret name fails" "$([ "$(yes helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set storageBinding.provider=garage --set storageBinding.profile=balanced --set storageBinding.capacity.declared=50G --set storageBinding.credentialMode=secretRef --set garage.enabled=true)" = no ] && echo ok || echo no)"

# --- StorageBinding: the one declarative content-storage contract (HSP-404) ---
bindcm='select(.kind=="ConfigMap" and .metadata.name=="t-hodei-artifacts-storage-binding") | .data."binding.yaml"'
check "binding: the projection ConfigMap is always rendered" "$([ -n "$(q "$base" "$bindcm")" ] && echo ok || echo no)"
check "binding: no Secret kind anywhere in the projection render" "$([ -z "$(q "$base" 'select(.kind=="Secret") | .kind')" ] && echo ok || echo no)"
check "binding: undeclared family stays absent from the environment" "$([ -z "$(envof "$base" HODEI_CONTENT__S3__PROFILE)" ] && echo ok || echo no)"
check "binding: garage family rendered as HODEI_CONTENT__S3__PROFILE" "$([ "$(envval "$rg" HODEI_CONTENT__S3__PROFILE)" = garage ] && echo ok || echo no)"
check "binding: in-cluster endpoint derived for the garage authority" "$([ "$(envval "$rg" HODEI_CONTENT__S3__ENDPOINT)" = t-hodei-artifacts-garage.default.svc:3900 ] && echo ok || echo no)"
check "binding: projection declares provider, family and credential ref, names only" "$(grep -q 'provider: garage' <<<"$(q "$rg" "$bindcm")" && grep -q 'contentFamily: "garage"' <<<"$(q "$rg" "$bindcm")" && grep -q 'secretRef: "hodei-s3"' <<<"$(q "$rg" "$bindcm")" && echo ok || echo no)"
balanced=$(helm template t "$chart" -f "$chart/fixtures/profile-balanced.yaml")
check "binding: balanced with an underlying replicated class warns about double replication" "$([ "$(q "$balanced" 'select(.kind=="ConfigMap" and .metadata.name=="t-hodei-artifacts-storage-binding") | .metadata.annotations."hodei.io/double-replication-risk"')" = true ] && echo ok || echo no)"

# --- Garage topologies: Lean and Balanced (HSP-408 / LST-10) ---
lean=$(helm template t "$chart" -f "$chart/fixtures/profile-lean.yaml")
gstsb='select(.kind=="StatefulSet" and .metadata.name=="t-hodei-artifacts-garage")'
gconf='select(.kind=="ConfigMap" and .metadata.name=="t-hodei-artifacts-garage") | .data."garage.toml"'
check "lean: one replica, replicationFactor 1" "$([ "$(q "$lean" "$gstsb | .spec.replicas")" = 1 ] && grep -q 'replication_factor = 1' <<<"$(q "$lean" "$gconf")" && echo ok || echo no)"
check "lean: no anti-affinity, no topology spread, no PDB (no HA announced)" "$([ -z "$(q "$lean" "$gstsb | .spec.template.spec.affinity.podAntiAffinity // \"\"")" ] && [ -z "$(q "$lean" "$gstsb | .spec.template.spec.topologySpreadConstraints // \"\"")" ] && [ -z "$(q "$lean" 'select(.kind=="PodDisruptionBudget") | .kind')" ] && echo ok || echo no)"
for kv in 'db_engine = "lmdb"' 'block_size = 1048576' 'compression_level = 1' 'metadata_fsync = true' 'data_fsync = true' 'lmdb_map_size = "1TiB"' 'block_ram_buffer_max = "256MiB"' 'metadata_auto_snapshot_interval = "6h"'; do
  check "lean: engine config $kv" "$(grep -qF "$kv" <<<"$(q "$lean" "$gconf")" && echo ok || echo no)"
done
check "lean: claims kept on delete and scale-down (retention Retain)" "$([ "$(q "$lean" "$gstsb | .spec.persistentVolumeClaimRetentionPolicy.whenDeleted")" = Retain ] && [ "$(q "$lean" "$gstsb | .spec.persistentVolumeClaimRetentionPolicy.whenScaled")" = Retain ] && echo ok || echo no)"
check "lean: CPU/memory limits declared" "$([ -n "$(q "$lean" "$gstsb | .spec.template.spec.containers[0].resources.limits.memory")" ] && [ -n "$(q "$lean" "$gstsb | .spec.template.spec.containers[0].resources.limits.cpu")" ] && echo ok || echo no)"
check "balanced: three replicas, replicationFactor 3" "$([ "$(q "$balanced" "$gstsb | .spec.replicas")" = 3 ] && grep -q 'replication_factor = 3' <<<"$(q "$balanced" "$gconf")" && echo ok || echo no)"
check "balanced: required podAntiAffinity on hostname" "$([ "$(q "$balanced" "$gstsb | .spec.template.spec.affinity.podAntiAffinity.requiredDuringSchedulingIgnoredDuringExecution[0].topologyKey")" = kubernetes.io/hostname ] && echo ok || echo no)"
check "balanced: topologySpread maxSkew 1, DoNotSchedule, on hostname" "$([ "$(q "$balanced" "$gstsb | .spec.template.spec.topologySpreadConstraints[0].maxSkew")" = 1 ] && [ "$(q "$balanced" "$gstsb | .spec.template.spec.topologySpreadConstraints[0].whenUnsatisfiable")" = DoNotSchedule ] && [ "$(q "$balanced" "$gstsb | .spec.template.spec.topologySpreadConstraints[0].topologyKey")" = kubernetes.io/hostname ] && echo ok || echo no)"
check "balanced: Garage PDB with the write quorum (minAvailable 2)" "$([ "$(q "$balanced" 'select(.kind=="PodDisruptionBudget" and .metadata.name=="t-hodei-artifacts-garage") | .spec.minAvailable')" = 2 ] && echo ok || echo no)"
check "balanced: PDB selects the Garage pods only" "$([ "$(q "$balanced" 'select(.kind=="PodDisruptionBudget") | .spec.selector.matchLabels."app.kubernetes.io/component"')" = garage ] && echo ok || echo no)"
check "balanced: an explicit rf=1 declaration fails (redundancy announced but not offered)" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-balanced.yaml" --set garage.replicationFactor=1 --set storageBinding.redundancy.storeReplicas=1)" = no ] && echo ok || echo no)"
check "balanced: disabling the topology spread fails (HA without topology)" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-balanced.yaml" --set garage.topologySpread=false)" = no ] && echo ok || echo no)"
check "balanced: disabling the Garage PDB fails" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-balanced.yaml" --set garage.pdb.enabled=false)" = no ] && echo ok || echo no)"
check "balanced: a PDB below the write quorum fails (goldfish P2)" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-balanced.yaml" --set garage.pdb.minAvailable=1)" = no ] && echo ok || echo no)"
check "balanced: a PDB at the write quorum renders (minAvailable 2)" "$([ "$(q "$(helm template t "$chart" -f "$chart/fixtures/profile-balanced.yaml" --set garage.pdb.minAvailable=2)" 'select(.kind=="PodDisruptionBudget") | .spec.minAvailable')" = 2 ] && echo ok || echo no)"
check "lean: more than one replica fails (the light topology is one, goldfish P3-B)" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-lean.yaml" --set garage.replicas=3)" = no ] && echo ok || echo no)"
check "binding: lean projects NO active topology (antiAffinity/topologySpread false, goldfish P3-A)" "$(grep -q 'antiAffinity: false' <<<"$(q "$lean" "$bindcm")" && grep -q 'topologySpread: false' <<<"$(q "$lean" "$bindcm")" && echo ok || echo no)"
check "binding: balanced projects the active topology" "$(grep -q 'antiAffinity: true' <<<"$(q "$balanced" "$bindcm")" && grep -q 'topologySpread: true' <<<"$(q "$balanced" "$bindcm")" && echo ok || echo no)"
check "engine config: an fsync=false declaration fails (durability base is explicit)" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-lean.yaml" --set garage.config.metadataFsync=false)" = no ] && echo ok || echo no)"
check "engine config: an unknown compression level fails" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-lean.yaml" --set garage.config.compressionLevel=compression)" = no ] && echo ok || echo no)"
check "engine config: 'none' compression is an accepted opt-in" "$(yes helm template t "$chart" -f "$chart/fixtures/profile-lean.yaml" --set garage.config.compressionLevel=none)"
check "pins: compose and chart declare the same Garage v2" "$([ "$(grep -o 'docker.io/dxflrs/garage:v[0-9.]*' "$root/compose.external.yaml" | head -n1)" = "docker.io/dxflrs/garage:$(yq -r '.garage.image.tag' "$chart/values.yaml")" ] && [ "$(grep -o 'docker.io/dxflrs/garage:v[0-9.]*' "$root/compose.env.example" | head -n1)" = "docker.io/dxflrs/garage:$(yq -r '.garage.image.tag' "$chart/values.yaml")" ] && echo ok || echo no)"
# --- Convergence and shared pins ---
check "lean: digest pin reaches the rendered Garage image" "$(grep -q 'dxflrs/garage:v2.1.0@sha256:4c9b34c113e61358466e83fd6e7d66e6d18657ede14b776eb78a93ee8da7cf6a' <<<"$lean" && echo ok || echo no)"
check "lean: a single member declares no bootstrap_peers (nothing to discover)" "$([ "$(grep -c 'bootstrap_peers' <<<"$(q "$lean" "$gconf")")" = 0 ] && echo ok || echo no)"
balinit='select(.kind=="Deployment") | .spec.template.spec.initContainers[] | select(.name=="garage-bootstrap")'
check "balanced: the reconciler expects the three declared members" "$([ "$(q "$balanced" "$balinit | .env[] | select(.name==\"EXPECTED_MEMBERS\") | .value")" = 3 ] && echo ok || echo no)"
check "balanced: peer discovery through the headless Service so the members can converge" "$(grep -q 'bootstrap_peers = \["/dns/t-hodei-artifacts-garage.default.svc/tcp/3901"\]' <<<"$(q "$balanced" "$gconf")" && echo ok || echo no)"
check "balanced: the pod annotation declares 3 members, rf 3, zone base and capacity" "$([ "$(q "$balanced" 'select(.kind=="Deployment") | .spec.template.metadata.annotations."hodei.io/garage-layout-declared"')" = "3/3/dc1/$(q "$balanced" "$balinit | .env[] | select(.name==\"LAYOUT_CAPACITY_BYTES\") | .value")/hodei-content" ] && echo ok || echo no)"
check "balanced: the init container budget is declared (no unbounded reconciler)" "$([ -n "$(q "$balanced" "$balinit | .resources.limits.memory")" ] && [ -n "$(q "$balanced" "$balinit | .resources.requests.cpu")" ] && echo ok || echo no)"
check "bootstrap: the init container image carries the curl digest pin" "$(grep -q 'curlimages/curl:8.11.1@sha256:c1fe1679c34d9784c1b0d1e5f62ac0a79fca01fb6377cdd33e90473c6f9f9a69' <<<"$balanced" && echo ok || echo no)"

for f in "$chart"/fixtures/profile-{nano,lean,balanced,external}.yaml; do
  n=$(basename "$f")
  helm template t "$chart" -f "$f" >/dev/null 2>&1 && helm lint "$chart" -f "$f" >/dev/null 2>&1 && check "fixture $n renders and lints" ok || check "fixture $n renders and lints" no
done
nano=$(helm template t "$chart" -f "$chart/fixtures/profile-nano.yaml")
check "fixture nano: one writer, filesystem backend, CAS path, PVC volume" "$([ "$(q "$nano" "$dep | .spec.replicas")" = 1 ] && [ "$(envval "$nano" HODEI_CONTENT__BACKEND)" = filesystem ] && [ "$(envval "$nano" HODEI_CONTENT__CAS_PATH)" = /var/lib/hodei/cas ] && [ -n "$(q "$nano" "$dep | .spec.template.spec.volumes[]? | select(.persistentVolumeClaim) | .name")" ] && [ -z "$(envof "$nano" HODEI_CONTENT__S3__BUCKET)" ] && echo ok || echo no)"
# HSP-407: the single writer cannot tolerate an overlapping rollout: the
# strategy must be Recreate, with no rollingUpdate surge bounds, no HPA and
# no embedded secret; the contract projection names the resolved strategy.
check "fixture nano: Recreate strategy, no rollingUpdate surge bounds" "$([ "$(q "$nano" "$dep | .spec.strategy.type")" = Recreate ] && [ "$(q "$nano" "$dep | .spec.strategy.rollingUpdate")" = null ] && echo ok || echo no)"
check "fixture nano: no HPA is rendered (one writer, no autoscaling)" "$([ -z "$(q "$nano" 'select(.kind=="HorizontalPodAutoscaler") | .kind')" ] && echo ok || echo no)"
check "fixture nano: no Secret rendered" "$([ -z "$(q "$nano" 'select(.kind=="Secret") | .kind')" ] && echo ok || echo no)"
check "fixture nano: projection declares rollout.strategy Recreate" "$(grep -q 'strategy: Recreate' <<<"$(q "$nano" "$bindcm")" && echo ok || echo no)"
check "fixture nano: an explicit RollingUpdate override fails (two writers)" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-nano.yaml" --set deployment.strategy=RollingUpdate)" = no ] && echo ok || echo no)"
check "fixture nano: an unknown strategy name fails" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-nano.yaml" --set deployment.strategy=BlueGreen)" = no ] && echo ok || echo no)"
extern=$(helm template t "$chart" -f "$chart/fixtures/profile-external.yaml")
check "fixture external: declared family reaches the environment" "$([ "$(envval "$extern" HODEI_CONTENT__S3__PROFILE)" = aws ] && echo ok || echo no)"
check "fixture external: custom CA mounted and announced as AWS_CA_BUNDLE" "$([ "$(envval "$extern" AWS_CA_BUNDLE)" = /etc/hodei/s3/ca.crt ] && [ -n "$(q "$extern" "$dep | .spec.template.spec.containers[0].volumeMounts[]? | select(.name==\"s3-ca\") | .mountPath")" ] && echo ok || echo no)"
leftover=$(helm template t "$chart" -f "$chart/fixtures/probe-external-leftover-claim.yaml")
check "fixture external: a foreign filesystem leftover is never projected (goldfish B)" "$(grep -q 'filesystemClaim: ""' <<<"$(q "$leftover" "$bindcm")" && grep -q 'casPath: ""' <<<"$(q "$leftover" "$bindcm")" && [ -z "$(q "$leftover" "$dep | .spec.template.spec.volumes[]? | select(.persistentVolumeClaim) | .name")" ] && echo ok || echo no)"

# --- The verified private spool ---
# Every profile renders its own writable emptyDir with a size limit, its
# mount and the product's finite quota: the strict read above 1 MiB
# stages there, and the place is never the CAS authority and never the
# read-only rootfs. A quota above the disk fails the render.
for f in "$chart"/fixtures/profile-{nano,lean,balanced,external}.yaml; do
  n=$(basename "$f")
  m=$(helm template t "$chart" -f "$f")
  check "fixture $n: spool path, finite quota, private mount and bounded emptyDir" "$([ "$(envval "$m" HODEI_CONTENT__VERIFIED_SPOOL_PATH)" = /var/hodei/verified-spool ] && [ "$(envval "$m" HODEI_UPLOAD_BUDGET__MAX_SPOOL_BYTES)" = 2147483648 ] && [ "$(q "$m" "$dep | .spec.template.spec.containers[0].volumeMounts[] | select(.name==\"verified-spool\") | .mountPath")" = /var/hodei/verified-spool ] && [ "$(q "$m" "$dep | .spec.template.spec.volumes[] | select(.name==\"verified-spool\") | .emptyDir.sizeLimit")" = 2Gi ] && echo ok || echo no)"
done
check "fixture nano: the spool is an emptyDir, never the CAS claim, and its path is not the CAS path" "$([ "$(q "$nano" "$dep | .spec.template.spec.volumes[] | select(.name==\"verified-spool\") | .emptyDir.sizeLimit")" = 2Gi ] && [ "$(envval "$nano" HODEI_CONTENT__CAS_PATH)" != "$(envval "$nano" HODEI_CONTENT__VERIFIED_SPOOL_PATH)" ] && echo ok || echo no)"
check "spool: a quota above the emptyDir fails" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-external.yaml" --set verifiedSpool.maxBytes=9999999999999)" = no ] && echo ok || echo no)"
check "spool: a non-integer quota fails" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-external.yaml" --set verifiedSpool.maxBytes=2Gi)" = no ] && echo ok || echo no)"
check "spool: a relative path fails" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-external.yaml" --set verifiedSpool.path=var/hodei/spool)" = no ] && echo ok || echo no)"
for f in "$chart"/fixtures/rojo-*.yaml "$chart"/fixtures/invalid-*.yaml; do
  n=$(basename "$f")
  if err=$(helm template t "$chart" -f "$f" --set graph.tls.caConfigMap=hodei-dgraph-ca 2>&1 >/dev/null); then
    check "fixture $n fails" no
  else
    grep -q "storageBinding\|two content authorities\|two credential authorities\|one writer\|two writers\|deployment.strategy\|retention.days\|contentFamily\|s3.endpoint is required\|announced with a topology\|redundancy level\|below the write quorum\|verifiedSpool\|security.authentication\|security.authorization\|security.iamAdmin" <<<"$err" && check "fixture $n fails naming the reason" ok || check "fixture $n fails naming the reason" no
  fi
done

if command -v kubeconform >/dev/null 2>&1; then
  for m in "$base" "$rg" "$ext"; do
    echo "$m" | kubeconform -strict -summary -ignore-missing-schemas - >/dev/null && check "kubeconform" ok || check "kubeconform" no
  done
else
  echo "NOT_RUN - kubeconform is not installed"
fi

# --- Browser human login (HSP-570): oidc declaration renders by
# reference only; undeclared renders no authentication env at all. ---
authn=$(helm template t "$chart" -f "$chart/fixtures/profile-authentication.yaml")
check "authentication: a complete remote-jwks declaration renders provider, issuer, client, redirect and reload rotation" "$([ "$(envval "$authn" HODEI_SECURITY__AUTHENTICATION_PROVIDER)" = oidc ] && [ "$(envval "$authn" HODEI_SECURITY__AUTHENTICATION_ISSUER)" = https://idp.example.test ] && [ "$(envval "$authn" HODEI_SECURITY__AUTHENTICATION_CLIENT_ID)" = hodei-web ] && [ "$(envval "$authn" HODEI_SECURITY__AUTHENTICATION_REDIRECT_URI)" = https://app.example.test/auth/callback ] && [ "$(envval "$authn" HODEI_SECURITY__AUTHENTICATION_KEY_SOURCE)" = remote-jwks ] && [ "$(envval "$authn" HODEI_SECURITY__AUTHENTICATION_JWKS_URL)" = https://idp.example.test/jwks ] && [ "$(envval "$authn" HODEI_SECURITY__AUTHENTICATION_ROTATION)" = reload ] && echo ok || echo no)"
check "authentication: the client secret arrives by Secret reference, never inline" "$([ "$(q "$authn" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_SECURITY__AUTHENTICATION_CLIENT_SECRET\") | .valueFrom.secretKeyRef.name")" = hodei-oidc-client ] && [ -z "$(q "$authn" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_SECURITY__AUTHENTICATION_CLIENT_SECRET\") | .value // \"\"")" ] && echo ok || echo no)"
check "authentication: undeclared renders no authentication env" "$([ -z "$(envval "$base" HODEI_SECURITY__AUTHENTICATION_PROVIDER)" ] && [ -z "$(envval "$base" HODEI_SECURITY__AUTHENTICATION_JWKS_URL)" ] && echo ok || echo no)"
authnhs=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set security.authentication.provider=oidc --set security.authentication.issuer=https://idp.example.test --set security.authentication.clientId=hodei-web --set security.authentication.redirectUri=https://app.example.test/auth/callback --set security.authentication.keySource=hs256 --set security.authentication.rotation=restart --set security.authentication.signingSecret.existingSecret=hodei-oidc-signing)
check "authentication: hs256 renders the signing secret by reference and no JWKS url" "$([ "$(q "$authnhs" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_SECURITY__AUTHENTICATION_HS256_SECRET\") | .valueFrom.secretKeyRef.name")" = hodei-oidc-signing ] && [ -z "$(envval "$authnhs" HODEI_SECURITY__AUTHENTICATION_JWKS_URL)" ] && [ -z "$(envval "$authnhs" HODEI_SECURITY__AUTHENTICATION_CLIENT_SECRET)" ] && echo ok || echo no)"
# --- Interactive local profile (oidc + IAM authority): the published
# example declares who resolves links (iamAdmin) and how the first
# administrator is created (bootstrap trio), runs one replica with a
# Recreate rollout, and fails the render under HPA, more replicas or
# an overlapping rollout. Provider-only stays a labelled diagnostic;
# without the profile the scaling declarations are untouched. ---
helm lint "$chart" -f "$chart/fixtures/profile-authentication.yaml" >/dev/null 2>&1 && helm lint "$chart" -f "$chart/fixtures/profile-authentication-diagnostic.yaml" >/dev/null 2>&1 && check "iamAdmin: both authentication fixtures lint" ok || check "iamAdmin: both authentication fixtures lint" no
check "iamAdmin: the interactive example renders one replica, Recreate, no HPA and the interactive-local annotation" "$([ "$(q "$authn" "$dep | .spec.replicas")" = 1 ] && [ "$(q "$authn" "$dep | .spec.strategy.type")" = Recreate ] && [ -z "$(q "$authn" 'select(.kind=="HorizontalPodAutoscaler") | .kind')" ] && [ "$(q "$authn" "$dep | .metadata.annotations.\"hodei.io/human-login-profile\"")" = interactive-local ] && echo ok || echo no)"
check "iamAdmin: the interactive example renders the authority and the bootstrap trio (identifiers, not secrets)" "$([ "$(envval "$authn" HODEI_SECURITY__IAM_ADMIN_ENABLED)" = true ] && [ "$(envval "$authn" HODEI_SECURITY__IAM_BOOTSTRAP_ADMIN_SUBJECT)" = hrn:hodei:iam::acme:User/root ] && [ "$(envval "$authn" HODEI_SECURITY__IAM_BOOTSTRAP_ADMIN_ISSUER)" = https://idp.example.test ] && [ "$(envval "$authn" HODEI_SECURITY__IAM_BOOTSTRAP_ADMIN_EXTERNAL_SUBJECT)" = bootstrap-admin-sub ] && echo ok || echo no)"
check "iamAdmin: the bundle JWT secret arrives by Secret reference, never inline" "$([ "$(q "$authn" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_SECURITY__AUTH_JWT_SECRET\") | .valueFrom.secretKeyRef.name")" = hodei-auth-jwt ] && [ -z "$(q "$authn" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_SECURITY__AUTH_JWT_SECRET\") | .value // \"\"")" ] && echo ok || echo no)"
check "iamAdmin: HPA under the interactive profile fails naming autoscaling" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-authentication.yaml" --set autoscaling.enabled=true)" = no ] && echo ok || echo no)"
check "iamAdmin: replicaCount above 1 under the interactive profile fails naming replicaCount" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-authentication.yaml" --set replicaCount=2)" = no ] && echo ok || echo no)"
check "iamAdmin: an overlapping rollout under the interactive profile fails naming the strategy" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-authentication.yaml" --set deployment.strategy=RollingUpdate)" = no ] && echo ok || echo no)"
check "iamAdmin: an incomplete bootstrap trio fails naming the missing value" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-authentication.yaml" --set security.iamAdmin.bootstrapAdmin.subject=)" = no ] && echo ok || echo no)"
check "iamAdmin: a bootstrap trio without enabled fails" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-authentication.yaml" --set security.iamAdmin.enabled=false)" = no ] && echo ok || echo no)"
check "iamAdmin: enabled without the production-auth bundle fails" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-authentication.yaml" --set security.authIssuer= --set security.authAudience= --set security.authorizationPolicyPath= --set security.authorizationSchemaPath=)" = no ] && echo ok || echo no)"
diag=$(helm template t "$chart" -f "$chart/fixtures/profile-authentication-diagnostic.yaml")
check "iamAdmin: provider-only renders the diagnostic annotation, no IAM env and the default scaling" "$([ "$(q "$diag" "$dep | .metadata.annotations.\"hodei.io/human-login-profile\"")" = diagnostic-provider-only ] && [ -z "$(envval "$diag" HODEI_SECURITY__IAM_ADMIN_ENABLED)" ] && [ "$(q "$diag" "$dep | .spec.strategy.type")" = RollingUpdate ] && echo ok || echo no)"
check "iamAdmin: without the profile the HPA still renders (scaling compatible preserved)" "$([ "$(yes helm template t "$chart" -f "$chart/fixtures/profile-authentication-diagnostic.yaml" --set autoscaling.enabled=true --set autoscaling.minReplicas=2 --set autoscaling.maxReplicas=5)" = ok ] && echo ok || echo no)"
# The local-state restriction follows the IAM authority, not the
# login: iamAdmin without oidc keeps the same process-local state
# (links, memberships, suspensions, audit trail), so HPA, several
# replicas and an overlapping rollout fail there too. The defaults
# path is pinned as well: activating the interactive profile while
# omitting replicaCount/strategy hits the chart defaults (2,
# resolved RollingUpdate) and must fail, not silently scale.
iamsets=(--set security.iamAdmin.enabled=true --set security.iamAdmin.bootstrapAdmin.subject=hrn:hodei:iam::acme:User/root --set security.iamAdmin.bootstrapAdmin.issuer=https://idp.example.test --set security.iamAdmin.bootstrapAdmin.externalSubject=bootstrap-admin-sub --set security.authIssuer=https://idp.example.test --set security.authAudience=hodei-artifacts-api --set security.authorizationPolicyPath=/etc/hodei/policies.cedar --set security.authorizationSchemaPath=/etc/hodei/schema.json --set secrets.existingSecret=hodei-auth-jwt)
oidcsets=(--set security.authentication.provider=oidc --set security.authentication.issuer=https://idp.example.test --set security.authentication.clientId=hodei-web --set security.authentication.redirectUri=https://app.example.test/auth/callback --set security.authentication.keySource=remote-jwks --set security.authentication.jwksUrl=https://idp.example.test/jwks --set security.authentication.rotation=reload)
check "iamAdmin: without oidc an HPA fails (local IAM state, no login profile involved)" "$([ "$(yes helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 "${iamsets[@]}" --set replicaCount=1 --set deployment.strategy=Recreate --set autoscaling.enabled=true)" = no ] && echo ok || echo no)"
check "iamAdmin: without oidc replicaCount above 1 fails" "$([ "$(yes helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 "${iamsets[@]}" --set replicaCount=2 --set deployment.strategy=Recreate)" = no ] && echo ok || echo no)"
check "iamAdmin: without oidc an overlapping rollout fails" "$([ "$(yes helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 "${iamsets[@]}" --set replicaCount=1 --set deployment.strategy=RollingUpdate)" = no ] && echo ok || echo no)"
check "iamAdmin: activating the interactive profile on chart defaults (replicaCount omitted) fails" "$([ "$(yes helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 "${iamsets[@]}" "${oidcsets[@]}")" = no ] && echo ok || echo no)"
check "iamAdmin: activating the interactive profile without strategy (resolved RollingUpdate) fails" "$([ "$(yes helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 "${iamsets[@]}" "${oidcsets[@]}" --set replicaCount=1)" = no ] && echo ok || echo no)"
iamnooidc=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 "${iamsets[@]}" --set replicaCount=1 --set deployment.strategy=Recreate)
check "iamAdmin: valid without oidc (1 replica, Recreate) renders the IAM env and no human-login annotation" "$([ "$(envval "$iamnooidc" HODEI_SECURITY__IAM_ADMIN_ENABLED)" = true ] && [ -z "$(q "$iamnooidc" "$dep | .metadata.annotations.\"hodei.io/human-login-profile\" // \"\"")" ] && echo ok || echo no)"
check "iamAdmin: the default render carries no human-login annotation and no IAM env" "$([ -z "$(q "$base" "$dep | .metadata.annotations.\"hodei.io/human-login-profile\" // \"\"")" ] && [ -z "$(envval "$base" HODEI_SECURITY__IAM_ADMIN_ENABLED)" ] && echo ok || echo no)"

# --- signing keys of the Terraform mirror (HSP-313) ---
sig=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set signing.existingSecret=hodei-signing)
check "signing: no key without a Secret (the mirror fails closed)" "$([ -z "$(envof "$std" HODEI_SIGNING__KEYS__0__ID)" ] && echo ok || echo no)"
check "signing: key id and secret reference rendered from the Secret" "$([ "$(q "$sig" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_SIGNING_KEY_SECRET_0\") | .valueFrom.secretKeyRef.name")" = hodei-signing ] && [ "$(q "$sig" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_SIGNING__KEYS__0__SECRET_ENV\") | .value")" = HODEI_SIGNING_KEY_SECRET_0 ] && [ "$(q "$sig" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_SIGNING__KEYS__0__ID\") | .value")" = primary ] && echo ok || echo no)"
check "signing: the secret value is never inline" "$([ -z "$(q "$sig" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_SIGNING_KEY_SECRET_0\") | .value // \"\"")" ] && echo ok || echo no)"
check "signing: still no Secret rendered" "$([ -z "$(q "$sig" 'select(.kind=="Secret") | .kind')" ] && echo ok || echo no)"
sig2=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set signing.existingSecret=hodei-signing --set 'signing.keys[0].id=b' --set 'signing.keys[0].secretKey=kb' --set 'signing.keys[1].id=a' --set 'signing.keys[1].secretKey=ka')
check "signing: a ring of two keys keeps the order (index 0 signs)" "$([ "$(q "$sig2" "$dep | .spec.template.spec.containers[0].env[] | select(.name==\"HODEI_SIGNING__KEYS__1__ID\") | .value")" = a ] && echo ok || echo no)"

# --- Productive hardening (HSP-493.2): values schema, API PDB/HPA opt-in
# (DIST-05), Dgraph
# retention/limits/liveness/rootfs, API CPU limit and preferred
# anti-affinity, NetworkPolicy opt-in, Service annotations, and the
# ServiceMonitor block below (DIST-06 / HSP-541) ---
# The schema owns structure (typos, ranges, enums): the typos that used to
# render silently must now fail naming the offending key.
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set replicaCountt=3 2>&1 >/dev/null); then
  check "schema: typo replicaCountt fails naming the key" no
else
  check "schema: typo replicaCountt fails naming the key" "$(grep -q "replicaCountt" <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set ingress.enable=true 2>&1 >/dev/null); then
  check "schema: typo ingress.enable fails naming the key" no
else
  check "schema: typo ingress.enable fails naming the key" "$(grep -q "additional properties 'enable'" <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set config.server.port=70000 2>&1 >/dev/null); then
  check "schema: a port outside 1-65535 fails naming the path" no
else
  check "schema: a port outside 1-65535 fails naming the path" "$(grep -q "/config/server/port" <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set terminationGracePeriodSeconds=-1 2>&1 >/dev/null); then
  check "schema: a negative grace period fails naming the key" no
else
  check "schema: a negative grace period fails naming the key" "$(grep -q "terminationGracePeriodSeconds" <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set image.pullPolicy=Bogus 2>&1 >/dev/null); then
  check "schema: an unknown pullPolicy fails naming the key" no
else
  check "schema: an unknown pullPolicy fails naming the key" "$(grep -q "pullPolicy" <<<"$err" && echo ok || echo no)"
fi
check "schema: a valid pullPolicy still renders" "$(yes helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set image.pullPolicy=Always)"
# Probes declared in values must reach the manifest (goldfish review): the
# schema admits timeoutSeconds/initialDelaySeconds on every probe, so the
# template renders them when declared and leaves them absent otherwise
# (Kubernetes defaults; the default render is unchanged).
probeinit=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set probes.startup.initialDelaySeconds=7 --set probes.startup.timeoutSeconds=3 --set probes.liveness.initialDelaySeconds=5 --set probes.readiness.initialDelaySeconds=9)
check "probes: declared startup timeoutSeconds and initialDelaySeconds render" "$([ "$(q "$probeinit" "$dep | .spec.template.spec.containers[0].startupProbe.timeoutSeconds")" = 3 ] && [ "$(q "$probeinit" "$dep | .spec.template.spec.containers[0].startupProbe.initialDelaySeconds")" = 7 ] && echo ok || echo no)"
check "probes: declared liveness and readiness initialDelaySeconds render" "$([ "$(q "$probeinit" "$dep | .spec.template.spec.containers[0].livenessProbe.initialDelaySeconds")" = 5 ] && [ "$(q "$probeinit" "$dep | .spec.template.spec.containers[0].readinessProbe.initialDelaySeconds")" = 9 ] && echo ok || echo no)"
check "probes: undeclared initialDelaySeconds/timeoutSeconds stay absent (default render unchanged)" "$([ "$(q "$base" "$dep | .spec.template.spec.containers[0].startupProbe.initialDelaySeconds")" = null ] && [ "$(q "$base" "$dep | .spec.template.spec.containers[0].startupProbe.timeoutSeconds")" = null ] && [ "$(q "$base" "$dep | .spec.template.spec.containers[0].livenessProbe.initialDelaySeconds")" = null ] && [ "$(q "$base" "$dep | .spec.template.spec.containers[0].readinessProbe.initialDelaySeconds")" = null ] && echo ok || echo no)"
# Two invalid fixtures are now schema-owned (enum/range) instead of
# template-owned; the diagnosis must name their schema paths.
if err=$(helm template t "$chart" -f "$chart/fixtures/invalid-retention-negative.yaml" --set graph.tls.caConfigMap=hodei-dgraph-ca 2>&1 >/dev/null); then
  check "schema: negative retention fixture fails naming retention/days" no
else
  check "schema: negative retention fixture fails naming retention/days" "$(grep -q "storageBinding/retention/days" <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" -f "$chart/fixtures/invalid-content-family.yaml" --set graph.tls.caConfigMap=hodei-dgraph-ca 2>&1 >/dev/null); then
  check "schema: unknown content family fixture fails naming contentFamily" no
else
  check "schema: unknown content family fixture fails naming contentFamily" "$(grep -q "storageBinding/contentFamily" <<<"$err" && echo ok || echo no)"
fi
# --- API PDB and HPA opt-in (DIST-05 / HSP-540) ---
# The API PDB follows the Garage pattern above: an opt-in knob, off by
# default (the base render carries none), on in production with
# maxUnavailable 1 (checked in the production block). At replicaCount 1
# nothing renders — like the Garage PDB at one replica — so the sole
# pod drains freely; an HPA that may scale past one does render it. The
# HPA is off by default (byte-identical render), owns the replica
# count when on, and fails the render under the filesystem
# single-writer authority.
check "pdb: the default render carries no API PodDisruptionBudget (opt-in, off by default)" "$([ -z "$(q "$base" 'select(.kind=="PodDisruptionBudget") | .kind')" ] && echo ok || echo no)"
pdb1=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set replicaCount=1 --set pdb.enabled=true)
check "pdb: replicaCount 1 renders no API PDB (nothing to protect; the sole pod drains freely)" "$([ -z "$(q "$pdb1" 'select(.kind=="PodDisruptionBudget") | .kind')" ] && echo ok || echo no)"
pdb3=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set replicaCount=3 --set pdb.enabled=true --set pdb.maxUnavailable=2)
check "pdb: enabled with 3 replicas renders maxUnavailable as declared, selecting the API pods" "$([ "$(q "$pdb3" 'select(.kind=="PodDisruptionBudget" and .metadata.name=="t-hodei-artifacts") | .spec.maxUnavailable')" = 2 ] && [ "$(q "$pdb3" 'select(.kind=="PodDisruptionBudget" and .metadata.name=="t-hodei-artifacts") | .spec.selector.matchLabels."app.kubernetes.io/component"')" = api ] && echo ok || echo no)"
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set pdb.enabled=true --set pdb.maxUnavailable=0 2>&1 >/dev/null); then
  check "pdb: maxUnavailable 0 fails naming the value (it would hang every drain)" no
else
  check "pdb: maxUnavailable 0 fails naming the value (it would hang every drain)" "$(grep -q "pdb/maxUnavailable" <<<"$err" && echo ok || echo no)"
fi
hpaoff=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=alpha.example.invalid:9080 --set autoscaling.enabled=false)
check "hpa: explicitly off renders byte-identical to the default render" "$([ "$hpaoff" = "$base" ] && echo ok || echo no)"
hpa=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set autoscaling.enabled=true --set autoscaling.minReplicas=2 --set autoscaling.maxReplicas=7 --set autoscaling.targetCPUUtilizationPercentage=65)
hpasel='select(.kind=="HorizontalPodAutoscaler")'
check "hpa: enabled renders autoscaling/v2 on the API Deployment with the declared min/max/CPU" "$([ "$(q "$hpa" "$hpasel | .apiVersion")" = autoscaling/v2 ] && [ "$(q "$hpa" "$hpasel | .spec.scaleTargetRef.kind")" = Deployment ] && [ "$(q "$hpa" "$hpasel | .spec.scaleTargetRef.name")" = t-hodei-artifacts ] && [ "$(q "$hpa" "$hpasel | .spec.minReplicas")" = 2 ] && [ "$(q "$hpa" "$hpasel | .spec.maxReplicas")" = 7 ] && [ "$(q "$hpa" "$hpasel | .spec.metrics[0].resource.target.averageUtilization")" = 65 ] && echo ok || echo no)"
check "hpa: enabled renders no replicas on the Deployment (the HPA owns the count; replicaCount ignored)" "$([ "$(q "$hpa" "$dep | .spec.replicas")" = null ] && echo ok || echo no)"
hpamin=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set autoscaling.enabled=true --set replicaCount=1 --set pdb.enabled=true)
check "hpa+pdb: an HPA over replicaCount 1 still renders the API PDB (it may scale past one)" "$([ "$(q "$hpamin" 'select(.kind=="PodDisruptionBudget") | .spec.maxUnavailable')" = 1 ] && echo ok || echo no)"
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set autoscaling.enabled=true --set autoscaling.minReplicas=5 --set autoscaling.maxReplicas=2 2>&1 >/dev/null); then
  check "hpa: maxReplicas below minReplicas fails naming the values" no
else
  check "hpa: maxReplicas below minReplicas fails naming the values" "$(grep -q "autoscaling.maxReplicas" <<<"$err" && echo ok || echo no)"
fi
if err=$(helm template t "$chart" -f "$chart/fixtures/profile-nano.yaml" --set autoscaling.enabled=true 2>&1 >/dev/null); then
  check "hpa: enabling it under the filesystem single-writer authority fails naming the remedy" no
else
  check "hpa: enabling it under the filesystem single-writer authority fails naming the remedy" "$(grep -q "single-writer" <<<"$err" && grep -q "autoscaling.enabled=false" <<<"$err" && echo ok || echo no)"
fi
dzs='select(.kind=="StatefulSet" and .metadata.name=="t-hodei-artifacts-dgraph-zero")'
das='select(.kind=="StatefulSet" and .metadata.name=="t-hodei-artifacts-dgraph-alpha")'
check "dgraph: Zero claims retained by default (whenDeleted/whenScaled Retain)" "$([ "$(q "$ext" "$dzs | .spec.persistentVolumeClaimRetentionPolicy.whenDeleted")" = Retain ] && [ "$(q "$ext" "$dzs | .spec.persistentVolumeClaimRetentionPolicy.whenScaled")" = Retain ] && echo ok || echo no)"
check "dgraph: Alpha claims retained by default (whenDeleted/whenScaled Retain)" "$([ "$(q "$ext" "$das | .spec.persistentVolumeClaimRetentionPolicy.whenDeleted")" = Retain ] && [ "$(q "$ext" "$das | .spec.persistentVolumeClaimRetentionPolicy.whenScaled")" = Retain ] && echo ok || echo no)"
check "dgraph: retention Delete renders when declared" "$([ "$(q "$(helm template t "$chart" -f "$chart/values-graph.yaml" --set dgraph.alpha.persistence.retention=Delete)" "$das | .spec.persistentVolumeClaimRetentionPolicy.whenDeleted")" = Delete ] && echo ok || echo no)"
if err=$(helm template t "$chart" -f "$chart/values-graph.yaml" --set dgraph.zero.persistence.retention=Keep 2>&1 >/dev/null); then
  check "dgraph: an unknown retention fails naming the key" no
else
  check "dgraph: an unknown retention fails naming the key" "$(grep -q "dgraph/zero/persistence/retention" <<<"$err" && echo ok || echo no)"
fi
check "dgraph: Alpha limits declared (cpu 1, memory 2Gi over the 250m/1Gi requests)" "$([ "$(q "$ext" "$das | .spec.template.spec.containers[0].resources.limits.cpu")" = 1 ] && [ "$(q "$ext" "$das | .spec.template.spec.containers[0].resources.limits.memory")" = 2Gi ] && echo ok || echo no)"
check "dgraph: Zero limits declared (cpu 500m, memory 512Mi over the 100m/256Mi requests)" "$([ "$(q "$ext" "$dzs | .spec.template.spec.containers[0].resources.limits.cpu")" = 500m ] && [ "$(q "$ext" "$dzs | .spec.template.spec.containers[0].resources.limits.memory")" = 512Mi ] && echo ok || echo no)"
check "dgraph: Alpha liveness /health on http, readiness /probe/graphql untouched" "$([ "$(q "$ext" "$das | .spec.template.spec.containers[0].livenessProbe.httpGet.path")" = /health ] && [ "$(q "$ext" "$das | .spec.template.spec.containers[0].livenessProbe.httpGet.port")" = http ] && [ "$(q "$ext" "$das | .spec.template.spec.containers[0].readinessProbe.httpGet.path")" = /probe/graphql ] && echo ok || echo no)"
check "dgraph: Zero liveness /health on http-zero" "$([ "$(q "$ext" "$dzs | .spec.template.spec.containers[0].livenessProbe.httpGet.path")" = /health ] && [ "$(q "$ext" "$dzs | .spec.template.spec.containers[0].livenessProbe.httpGet.port")" = http-zero ] && echo ok || echo no)"
check "dgraph: Zero and Alpha run readOnlyRootFilesystem with the tmp emptyDir volume mounted at /tmp" "$([ "$(q "$ext" "$dzs | .spec.template.spec.containers[0].securityContext.readOnlyRootFilesystem")" = true ] && [ "$(q "$ext" "$das | .spec.template.spec.containers[0].securityContext.readOnlyRootFilesystem")" = true ] && [ "$(q "$ext" "$dzs | .spec.template.spec.containers[0].volumeMounts[] | select(.name==\"tmp\") | .mountPath")" = /tmp ] && [ "$(q "$ext" "$das | .spec.template.spec.containers[0].volumeMounts[] | select(.name==\"tmp\") | .mountPath")" = /tmp ] && [ "$(q "$ext" "$dzs | .spec.template.spec.volumes[] | select(.name==\"tmp\") | .emptyDir")" = "{}" ] && [ "$(q "$ext" "$das | .spec.template.spec.volumes[] | select(.name==\"tmp\") | .emptyDir")" = "{}" ] && echo ok || echo no)"
check "api: CPU limit declared by default (cpu 1, memory 1Gi kept)" "$([ "$(q "$base" "$dep | .spec.template.spec.containers[0].resources.limits.cpu")" = 1 ] && [ "$(q "$base" "$dep | .spec.template.spec.containers[0].resources.limits.memory")" = 1Gi ] && echo ok || echo no)"
check "api: preferred anti-affinity on hostname when replicas > 1 (never required)" "$([ "$(q "$base" "$dep | .spec.template.spec.affinity.podAntiAffinity.preferredDuringSchedulingIgnoredDuringExecution[0].podAffinityTerm.topologyKey")" = kubernetes.io/hostname ] && [ "$(q "$base" "$dep | .spec.template.spec.affinity.podAntiAffinity.preferredDuringSchedulingIgnoredDuringExecution[0].weight")" = 100 ] && [ "$(q "$base" "$dep | .spec.template.spec.affinity.podAntiAffinity.requiredDuringSchedulingIgnoredDuringExecution")" = null ] && echo ok || echo no)"
oneshot=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set replicaCount=1)
check "api: no anti-affinity added with one replica" "$([ "$(q "$oneshot" "$dep | .spec.template.spec.affinity")" = null ] && echo ok || echo no)"
opsaff_file=$(mktemp)
printf '%s\n' 'affinity:' '  podAntiAffinity:' '    requiredDuringSchedulingIgnoredDuringExecution:' '      - labelSelector:' '          matchLabels:' '            app.kubernetes.io/component: api' '        topologyKey: kubernetes.io/hostname' > "$opsaff_file"
opsaff=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 -f "$opsaff_file")
rm -f "$opsaff_file"
check "api: an operator podAntiAffinity takes over (required renders, no preferred added)" "$([ "$(q "$opsaff" "$dep | .spec.template.spec.affinity.podAntiAffinity.requiredDuringSchedulingIgnoredDuringExecution[0].topologyKey")" = kubernetes.io/hostname ] && [ "$(q "$opsaff" "$dep | .spec.template.spec.affinity.podAntiAffinity.preferredDuringSchedulingIgnoredDuringExecution")" = null ] && echo ok || echo no)"
npsel='select(.kind=="NetworkPolicy")'
check "networkpolicy: absent by default (API and in-cluster Dgraph renders)" "$([ -z "$(q "$base" "$npsel | .kind")" ] && [ -z "$(q "$ext" "$npsel | .kind")" ] && echo ok || echo no)"
npbase=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=alpha.example.invalid:9080 --set networkPolicy.enabled=true)
check "networkpolicy: enabling renders default-deny on the API pods with the declared external Alpha port (9080) and DNS (53)" "$([ "$(q "$npbase" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts") | .spec.policyTypes[0]')" = Ingress ] && [ "$(q "$npbase" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts") | .spec.policyTypes[1]')" = Egress ] && [ "$(q "$npbase" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts") | .spec.egress[0].ports[0].port')" = 9080 ] && [ "$(q "$npbase" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts") | .spec.egress[-1].ports[0].port')" = 53 ] && echo ok || echo no)"
npd=$(helm template t "$chart" -f "$chart/values-graph.yaml" --set networkPolicy.enabled=true)
check "networkpolicy: with in-cluster Dgraph, Zero and Alpha policies render and API egress selects the Alpha pods" "$([ -n "$(q "$npd" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts-dgraph-zero") | .kind')" ] && [ -n "$(q "$npd" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts-dgraph-alpha") | .kind')" ] && [ "$(q "$npd" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts") | .spec.egress[0].to[0].podSelector.matchLabels."app.kubernetes.io/component"')" = dgraph-alpha ] && echo ok || echo no)"
check "networkpolicy: concrete Dgraph mesh ports (API to Alpha 9080, Zero 5080, Alpha internal 7080)" "$([ "$(q "$npd" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts") | .spec.egress[0].ports[0].port')" = 9080 ] && [ "$(q "$npd" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts-dgraph-zero") | .spec.ingress[0].ports[0].port')" = 5080 ] && [ "$(q "$npd" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts-dgraph-zero") | .spec.egress[0].ports[1].port')" = 7080 ] && [ "$(q "$npd" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts-dgraph-alpha") | .spec.ingress[0].ports[0].port')" = 9080 ] && [ "$(q "$npd" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts-dgraph-alpha") | .spec.ingress[1].ports[0].port')" = 7080 ] && [ "$(q "$npd" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts-dgraph-alpha") | .spec.egress[0].ports[0].port')" = 5080 ] && echo ok || echo no)"
check "networkpolicy: no Garage policy when Garage is not managed" "$([ -z "$(q "$npd" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts-garage") | .kind')" ] && echo ok || echo no)"
npg=$(helm template t "$chart" -f "$chart/fixtures/profile-balanced.yaml" --set networkPolicy.enabled=true)
check "networkpolicy: managed Garage renders its policy with S3/admin/RPC ports (3900, 3903, 3901)" "$([ -n "$(q "$npg" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts-garage") | .kind')" ] && [ "$(q "$npg" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts") | .spec.egress[] | select(.to[0].podSelector.matchLabels."app.kubernetes.io/component"=="garage") | [.ports[].port] | join(",")')" = 3900,3903 ] && [ "$(q "$npg" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts-garage") | [.spec.ingress[0].ports[].port] | join(",")')" = 3900,3903 ] && [ "$(q "$npg" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts-garage") | .spec.ingress[1].ports[0].port')" = 3901 ] && echo ok || echo no)"
# External S3 endpoint peeling (goldfish review): the product accepts an
# endpoint spelled with scheme and path (src/config.rs,
# the_stable_identity_of_s3), so the policy peels both before reading the
# port instead of silently rendering no egress for such a spelling.
nps3=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set networkPolicy.enabled=true --set s3.tls=true --set 's3.endpoint=HTTPS://s3.example.invalid:9000/prefix?version=1')
check "networkpolicy: an S3 endpoint with scheme and path renders egress on its peeled port (9000)" "$(grep -qx 9000 <<<"$(q "$nps3" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts") | .spec.egress[] | select(.to[0].ipBlock) | .ports[0].port')" && echo ok || echo no)"
nps3bare=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set networkPolicy.enabled=true --set s3.tls=true --set 's3.endpoint=https://s3.example.invalid/prefix')
check "networkpolicy: a bare-host S3 endpoint with scheme takes the TLS default port (443, as the product identity appends it)" "$(grep -qx 443 <<<"$(q "$nps3bare" 'select(.kind=="NetworkPolicy" and .metadata.name=="t-hodei-artifacts") | .spec.egress[] | select(.to[0].ipBlock) | .ports[0].port')" && echo ok || echo no)"
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set networkPolicy.enabled=true --set 's3.endpoint=https://s3.example.invalid:notaport/prefix' 2>&1 >/dev/null); then
  check "networkpolicy: a declared S3 endpoint with no parseable port fails naming s3.endpoint" no
else
  check "networkpolicy: a declared S3 endpoint with no parseable port fails naming s3.endpoint" "$(grep -q "s3.endpoint" <<<"$err" && echo ok || echo no)"
fi
check "service: no annotations by default (the Service is unchanged)" "$([ "$(q "$base" 'select(.kind=="Service" and .metadata.name=="t-hodei-artifacts") | .metadata.annotations')" = null ] && echo ok || echo no)"
svcann=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set 'service.annotations.example\.com/team=sec')
check "service: declared annotations render on the Service" "$([ "$(q "$svcann" 'select(.kind=="Service" and .metadata.name=="t-hodei-artifacts") | .metadata.annotations."example.com/team"')" = sec ] && echo ok || echo no)"
# --- Prometheus Operator monitoring (DIST-06 / HSP-541) -------------
# The ServiceMonitor retired in the HSP-493.2 review returns only now
# that a scrapeable endpoint exists: the root /metrics exposition
# (src/handlers/metrics.rs, `prometheus`) in Prometheus text format,
# distinct from the gated /api/v1/metrics JSON snapshot. Both knobs
# default off and must render byte-identically to the base; enabled,
# they render monitoring.coreos.com/v1 objects that REQUIRE the
# Prometheus Operator CRDs (values-production.yaml declares them off).
check "monitoring: templates present and both knobs default off in values.yaml" "$([ -e "$chart/templates/servicemonitor.yaml" ] && [ -e "$chart/templates/prometheusrule.yaml" ] && [ "$(yq -r '.serviceMonitor.enabled' "$chart/values.yaml")" = false ] && [ "$(yq -r '.prometheusRule.enabled' "$chart/values.yaml")" = false ] && echo ok || echo no)"
if err=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set serviceMonitor.enable=true 2>&1 >/dev/null); then
  check "monitoring: a typo inside serviceMonitor fails by schema (no silent dead key)" no
else
  check "monitoring: a typo inside serviceMonitor fails by schema (no silent dead key)" "$(grep -q "serviceMonitor" <<<"$err" && echo ok || echo no)"
fi
check "monitoring: no ServiceMonitor or PrometheusRule kind in the default render" "$([ -z "$(q "$base" 'select(.kind=="ServiceMonitor" or .kind=="PrometheusRule") | .kind')" ] && echo ok || echo no)"
moff=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=alpha.example.invalid:9080 --set serviceMonitor.enabled=false --set prometheusRule.enabled=false)
check "monitoring: explicitly off renders byte-identical to the default (base) render" "$([ "$moff" = "$base" ] && echo ok || echo no)"
check "monitoring: values-production.yaml declares both knobs off and its render carries neither kind" "$([ "$(yq -r '.serviceMonitor.enabled' "$prod_file")" = false ] && [ "$(yq -r '.prometheusRule.enabled' "$prod_file")" = false ] && [ -z "$(q "$prod" 'select(.kind=="ServiceMonitor" or .kind=="PrometheusRule") | .kind')" ] && echo ok || echo no)"
mon=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set serviceMonitor.enabled=true --set prometheusRule.enabled=true)
sm='select(.kind=="ServiceMonitor")'
pr='select(.kind=="PrometheusRule")'
svc='select(.kind=="Service" and .metadata.name=="t-hodei-artifacts")'
check "monitoring: ServiceMonitor renders for this release" "$([ "$(q "$mon" "$sm | .metadata.name")" = t-hodei-artifacts ] && echo ok || echo no)"
check "monitoring: ServiceMonitor selector equals the rendered Service selector" "$([ -n "$(q "$mon" "$sm | .spec.selector.matchLabels")" ] && [ "$(q "$mon" "$sm | .spec.selector.matchLabels")" = "$(q "$mon" "$svc | .spec.selector")" ] && echo ok || echo no)"
check "monitoring: ServiceMonitor scrapes the Service http port name at the real /metrics path" "$([ "$(q "$mon" "$sm | .spec.endpoints[0].port")" = "$(q "$mon" "$svc | .spec.ports[0].name")" ] && [ "$(q "$mon" "$sm | .spec.endpoints[0].path")" = /metrics ] && echo ok || echo no)"
check "monitoring: ServiceMonitor stays in the release namespace and carries the release instance label" "$([ "$(q "$mon" "$sm | .spec.namespaceSelector.matchNames[0]")" = default ] && [ "$(q "$mon" "$sm"' | .metadata.labels."app.kubernetes.io/instance"')" = t ] && echo ok || echo no)"
check "monitoring: PrometheusRule renders for this release with the chart labels" "$([ "$(q "$mon" "$pr | .metadata.name")" = t-hodei-artifacts ] && [ "$(q "$mon" "$pr"' | .metadata.labels."app.kubernetes.io/instance"')" = t ] && echo ok || echo no)"
check "monitoring: exactly the three declared alerts render" "$([ "$(q "$mon" "$pr"' | .spec.groups[0].rules | map(.alert) | join(",")')" = "HodeiTargetDown,HodeiS3IntegrityFailures,HodeiProxyUpstreamErrorRatio" ] && echo ok || echo no)"
check "monitoring: severities are critical, warning, warning" "$([ "$(q "$mon" "$pr"' | .spec.groups[0].rules | map(.labels.severity) | join(",")')" = "critical,warning,warning" ] && echo ok || echo no)"
exprs=$(q "$mon" "$pr | .spec.groups[0].rules[].expr")
check "monitoring: every expression references only series the exposition emits (up plus the hodei error counters; no invented HTTP-by-status series)" "$(grep -qF 'up{namespace="default", service="t-hodei-artifacts"}' <<<"$exprs" && grep -q 'hodei_s3_read_route_integrity_failures_total' <<<"$exprs" && grep -q 'hodei_proxy_upstream_errors_total' <<<"$exprs" && grep -q 'hodei_proxy_upstream_requests_total' <<<"$exprs" && ! grep -q 'http_requests' <<<"$exprs" && ! grep -q '5xx' <<<"$exprs" && echo ok || echo no)"
check "monitoring: every rule carries summary and description annotations" "$([ "$(q "$mon" "$pr"' | .spec.groups[0].rules | map(select(.annotations.summary != null and .annotations.description != null)) | length')" = 3 ] && echo ok || echo no)"
mon2=$(helm template prodrel "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set serviceMonitor.enabled=true --set prometheusRule.enabled=true)
check "monitoring: names and rule matchers follow the Helm release, not a hardcoded one" "$([ "$(q "$mon2" "$sm | .metadata.name")" = prodrel-hodei-artifacts ] && q "$mon2" "$pr | .spec.groups[0].rules[0].expr" | grep -qF 'service="prodrel-hodei-artifacts"' && echo ok || echo no)"
smonly=$(helm template t "$chart" "${creds[@]}" --set graph.endpoint=a:1 --set serviceMonitor.enabled=true)
check "monitoring: the knobs are independent (ServiceMonitor without PrometheusRule)" "$([ -n "$(q "$smonly" "$sm | .kind")" ] && [ -z "$(q "$smonly" "$pr | .kind")" ] && echo ok || echo no)"
# kubeconform has no monitoring.coreos.com schemas in its default
# registry, so -ignore-missing-schemas skips the two CRDs (declared
# equivalent validation: the yq parse and expression/label assertions
# above, plus the Rust exposition tests that pin the emitted series).
echo "$mon" | kubeconform -strict -summary -ignore-missing-schemas - >/dev/null 2>&1 && check "monitoring: kubeconform accepts the monitoring-on render (CRD kinds skipped as missing schemas)" ok || check "monitoring: kubeconform accepts the monitoring-on render (CRD kinds skipped as missing schemas)" no

# --- helm package is reproducible only with SOURCE_DATE_EPOCH (HSP-269) ---
# Without it the archive embeds the mtime of every file, so two checkouts differ.
work=$(mktemp -d)
double_pid=""
proxy_pid=""
cleanup() {
  [ -z "$proxy_pid" ] || kill "$proxy_pid" 2>/dev/null || true
  [ -z "$double_pid" ] || kill "$double_pid" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT
sha_of_copy() { # mtime-date -> sha256 of the package built from a fresh copy with that mtime
  local d="$work/pkg-$1"
  mkdir -p "$d/out"
  cp -r "$chart" "$d/hodei-artifacts"
  find "$d/hodei-artifacts" -exec touch -d "$1" {} +
  SOURCE_DATE_EPOCH=1700000000 helm package "$d/hodei-artifacts" -d "$d/out" >/dev/null
  sha256sum "$d"/out/*.tgz | cut -d' ' -f1
}
sha_a=$(sha_of_copy 2001-01-01)
sha_b=$(sha_of_copy 2020-05-05)
check "helm package: identical sha256 across copies with different mtimes (SOURCE_DATE_EPOCH)" "$([ -n "$sha_a" ] && [ "$sha_a" = "$sha_b" ] && echo ok || echo no)"

# --- DIST-02 (HSP-537): the release package derives version from appVersion --
# publish-chart.sh packages with --version/--app-version set to the
# Chart.yaml appVersion (the DIST-03 single version), so the artifact
# clients install by OCI reference carries version == appVersion with
# no hand edit of Chart.yaml. These checks pin that the flags keep
# the HSP-269 reproducibility above, that the archive really carries
# the derived version, and that the packaged chart renders exactly
# like the source tree apart from the chart-version fields the
# derivation changes (the helm.sh/chart label and the storage-binding
# chart field, both fed by .Chart.Version in the templates).
chart_version=$(yq -r '.version' "$chart/Chart.yaml")
sha_of_copy_derived() { # mtime-date -> sha256 of the derived package from a fresh copy
  local d="$work/pkg-derived-$1"
  mkdir -p "$d/out"
  cp -r "$chart" "$d/hodei-artifacts"
  find "$d/hodei-artifacts" -exec touch -d "$1" {} +
  SOURCE_DATE_EPOCH=1700000000 helm package "$d/hodei-artifacts" \
    --version "$chart_app_version" --app-version "$chart_app_version" -d "$d/out" >/dev/null
  sha256sum "$d"/out/*.tgz | cut -d' ' -f1
}
chart_yaml_sha_before=$(sha256sum "$chart/Chart.yaml" | cut -d' ' -f1)
sha_derived_a=$(sha_of_copy_derived 2001-01-01)
sha_derived_b=$(sha_of_copy_derived 2020-05-05)
check "DIST-02: derived package keeps HSP-269 reproducibility (identical sha256 across mtimes with --version/--app-version)" "$([ -n "$sha_derived_a" ] && [ "$sha_derived_a" = "$sha_derived_b" ] && echo ok || echo no)"
derived_tgz="$work/pkg-derived-2001-01-01/out/hodei-artifacts-$chart_app_version.tgz"
derived_chart_version=$(tar -xzOf "$derived_tgz" hodei-artifacts/Chart.yaml | yq -r '.version')
derived_app_version=$(tar -xzOf "$derived_tgz" hodei-artifacts/Chart.yaml | yq -r '.appVersion')
check "DIST-02: packaged Chart.yaml carries version == appVersion == Cargo version, in the filename too" "$([ -f "$derived_tgz" ] && [ "$derived_chart_version" = "$chart_app_version" ] && [ "$derived_app_version" = "$cargo_version" ] && echo ok || echo no)"
check "DIST-02: deriving the package version leaves the source Chart.yaml untouched" "$([ "$(sha256sum "$chart/Chart.yaml" | cut -d' ' -f1)" = "$chart_yaml_sha_before" ] && echo ok || echo no)"
mkdir -p "$work/derived-extract"
tar -xzf "$derived_tgz" -C "$work/derived-extract"
derived_render=$(helm template t "$work/derived-extract/hodei-artifacts" "${creds[@]}" --set graph.endpoint=alpha.example.invalid:9080)
normalize_versions() {
  sed -e "s/hodei-artifacts-$chart_version/hodei-artifacts-NORMALIZED/g" \
      -e "s/hodei-artifacts-$chart_app_version/hodei-artifacts-NORMALIZED/g" <<<"$1"
}
check "DIST-02: packaged chart renders like the source tree except the chart-version fields" "$(diff <(normalize_versions "$base") <(normalize_versions "$derived_render") >/dev/null && echo ok || echo no)"

# --- bootstrap.sh against a local double of the Garage admin API v2 (HSP-269) ---
script="$work/bootstrap.sh"
q "$rg" "$job" > "$script"
python3 -I -c '
import pathlib, sys
script, body, output = map(pathlib.Path, sys.argv[1:])
function = script.read_text().split("health_status() {", 1)[1].split("\n}", 1)[0]
output.write_text("health_status() {" + function.replace("/tmp/body", str(body)) + "\n}\nhealth_status\n")
' "$script" "$work/body" "$work/health-check.sh"
printf '{\r\n\t"status"\t:\t"healthy"\r\n}\r\n' > "$work/body"
check "health parser: valid JSON whitespace remains accepted" "$([ "$(sh "$work/health-check.sh")" = healthy ] && echo ok || echo no)"
for whitespace in '\013' '\014'; do
  printf '{\n%b"status": "healthy"\n}\n' "$whitespace" > "$work/body"
  check "health parser: invalid whitespace $whitespace is rejected" "$(if sh "$work/health-check.sh" >/dev/null; then echo no; else echo ok; fi)"
done
double="$root/scripts/garage-admin-double.py"
run_bootstrap() { # label, double args... -> sets rc and leaves the request log in $work/log
  local label=$1; shift
  rm -f "$work/port" "$work/log"
  python3 "$double" "$work/port" "$work/log" tok "$@" &
  double_pid=$!
  for _ in $(seq 100); do [ -s "$work/port" ] && break; sleep 0.1; done
  [ -s "$work/port" ] || { echo "FAIL - $label: double did not start" >&2; fail=1; return; }
  sed -e "s#^\( *API_BASE=\).*#\1\"http://127.0.0.1:$(cat "$work/port")\"#" \
      -e "s#/tmp/#$work/#g" -e 's#sleep 2#sleep 0#' "$script" > "$work/run.sh"
}
stop_double() { kill "$double_pid" 2>/dev/null || true; wait "$double_pid" 2>/dev/null || true; double_pid=""; }
boot() { # runs the extracted script once with the Secret values in the environment
  GARAGE_ADMIN_TOKEN=tok BUCKET=hodei KEY_NAME=hodei LAYOUT_ZONE=dc1 LAYOUT_CAPACITY_BYTES=1000 \
    EXPECTED_MEMBERS=1 REPLICATION_FACTOR=1 MEMBER_WAIT_SECS=2 API_WAIT_SECS=2 CONVERGE_WAIT_SECS=2 \
    ACCESS_KEY_ID=GK0123456789abcdef01234567 SECRET_ACCESS_KEY=s3cret sh "$work/run.sh" >"$work/out" 2>&1 && echo 0 || echo $?
}
boot_env() { # the bootstrap environment plus extra K=V words, for the multi-node scenarios
  env GARAGE_ADMIN_TOKEN=tok BUCKET=hodei KEY_NAME=hodei LAYOUT_ZONE=dc1 LAYOUT_CAPACITY_BYTES=1000 \
    EXPECTED_MEMBERS=1 REPLICATION_FACTOR=1 MEMBER_WAIT_SECS=2 API_WAIT_SECS=2 CONVERGE_WAIT_SECS=2 \
    ACCESS_KEY_ID=GK0123456789abcdef01234567 SECRET_ACCESS_KEY=s3cret "$@" \
    sh "$work/run.sh" >"$work/out" 2>&1 && echo 0 || echo $?
}
count() { grep -c "$1" "$work/log" || true; }

run_bootstrap "bootstrap"
rc1=$(boot)
mut1=$(grep -cE 'UpdateClusterLayout|ApplyClusterLayout|CreateBucket|ImportKey' "$work/log" || true)
cp "$work/log" "$work/log1"; : > "$work/log"
rc2=$(boot)
check "bootstrap: first pass exits 0 and creates layout, bucket and key" "$([ "$rc1" = 0 ] && [ "$mut1" = 4 ] && echo ok || echo no)"
check "bootstrap: 404 on bucket creates it, 404 on key imports it" "$([ "$(grep -c -E 'GET /v2/GetBucketInfo' "$work/log1")" = 1 ] && grep -q 'POST /v2/CreateBucket' "$work/log1" && grep -q 'GET /v2/GetKeyInfo' "$work/log1" && grep -q 'POST /v2/ImportKey' "$work/log1" && echo ok || echo no)"
check "bootstrap: second pass exits 0 without UpdateClusterLayout, CreateBucket or ImportKey" "$([ "$rc2" = 0 ] && [ "$(count -E 'UpdateClusterLayout|ApplyClusterLayout|CreateBucket|ImportKey')" = 0 ] && grep -q 'layout already applied' "$work/out" && echo ok || echo no)"
stop_double

# A complete degraded health response allows synchronization to continue while
# bucket and key provisioning still has to succeed.
run_bootstrap "degraded health" --roles 1
rc=$(boot_env CONVERGE_WAIT_SECS=2)
check "bootstrap: complete degraded health remains a soft timeout and provisioning completes" "$([ "$rc" = 0 ] && grep -q "warning: stage 'layout convergence' timed out" "$work/out" && grep -q 'bootstrap complete' "$work/out" && grep -q 'GET /v2/GetClusterHealth' "$work/log" && grep -q 'POST /v2/AllowBucketKey' "$work/log" && echo ok || echo no)"
stop_double

# The fresh double answers 404 to GetBucketInfo and GetKeyInfo: the first pass must react to both.
for ep in GetBucketInfo GetKeyInfo UpdateClusterLayout CreateBucket ImportKey; do
  run_bootstrap "5xx on $ep" --fail "$ep=503"
  rc=$(boot)
  check "bootstrap: 5xx on $ep exits non-zero" "$([ "$rc" != 0 ] && grep -q 'failed' "$work/out" && echo ok || echo no)"
  stop_double
done

# --- The reconciler converges the cluster, never a part of it ---
# Staging every roleless node the moment the admin API answers 200 (one
# node of the StatefulSet still booting) leaves the late members without a
# role and shares one declared zone across every role: a 200 with fewer
# members than the StatefulSet expects must be REJECTED, and convergence
# must assign one zone per member.
run_bootstrap "partial members" --nodes 3 --connected 1
rc=$(boot_env EXPECTED_MEMBERS=3 MEMBER_WAIT_SECS=2 API_WAIT_SECS=2 CONVERGE_WAIT_SECS=0)
applied=$(grep -c 'ApplyClusterLayout' "$work/log" || true)
check "bootstrap: a 200 with fewer members than expected is REJECTED (no layout over a partial cluster)" "$([ "$rc" != 0 ] && [ "$applied" = 0 ] && echo ok || echo no)"
stop_double

run_bootstrap "full members" --nodes 3 --connected 3
rc=$(boot_env EXPECTED_MEMBERS=3 MEMBER_WAIT_SECS=2 API_WAIT_SECS=2 CONVERGE_WAIT_SECS=0)
update=$(grep 'POST /v2/UpdateClusterLayout' "$work/log" | head -n1)
zones=$(grep -o '"zone":"[^"]*"' <<<"$update" | sort -u | grep -c . || true)
check "bootstrap: the full cluster converges" "$([ "$rc" = 0 ] && echo ok || echo no)"
check "bootstrap: one distinct zone per member (a single shared zone announces redundancy it does not offer)" "$([ "$zones" = 3 ] && echo ok || echo no)"
stop_double

run_bootstrap "incremental members" --nodes 3 --connected 3 --version 5 --roles 2
rc=$(boot_env EXPECTED_MEMBERS=3 MEMBER_WAIT_SECS=2 API_WAIT_SECS=2 CONVERGE_WAIT_SECS=0)
update=$(grep 'POST /v2/UpdateClusterLayout' "$work/log" | head -n1)
check "bootstrap: scale-up converges" "$([ "$rc" = 0 ] && echo ok || echo no)"
check "bootstrap: only the roleless member is staged (existing roles are never rewritten)" "$([ "$(grep -o '"id":"[0-9a-f]*"' <<<"$update" | sort -u | grep -c . || true)" = 1 ] && grep -q '"id":"0202' <<<"$update" && echo ok || echo no)"
check "bootstrap: the staged zone continues the per-member sequence (dc1-2)" "$([ "$(grep -o '"zone":"dc1-2"' <<<"$update" | grep -c . || true)" = 1 ] && echo ok || echo no)"
apply_version=$(grep 'POST /v2/ApplyClusterLayout' "$work/log" | sed -n 's/.*"version":\([0-9]*\).*/\1/p')
check "bootstrap: the layout is applied at version+1 over the current one (6)" "$([ "$apply_version" = 6 ] && echo ok || echo no)"
stop_double

# --- The key import is idempotent against the real API's answers ---
# The real API refuses to re-create an id that once existed (409
# KeyAlreadyExists, even after a deletion), reports an unusable id with a
# 400 naming the expected shape, and the pre-check of an imported key
# answers 200: a re-run must skip the import entirely, a race must settle
# through the key answering afterwards, and a malformed Secret id must
# fail naming its own reason.
run_bootstrap "key already present" --seed-key GK0123456789abcdef01234567
rc=$(boot)
imports=$(grep -c 'POST /v2/ImportKey' "$work/log" || true)
check "bootstrap: a re-run over an imported key skips the import" "$([ "$rc" = 0 ] && [ "$imports" = 0 ] && grep -q 'key already present' "$work/out" && echo ok || echo no)"
stop_double

run_bootstrap "import race" --race-import
rc=$(boot)
check "bootstrap: an import race converges through the key answering afterwards" "$([ "$rc" = 0 ] && grep -q 'key already present' "$work/out" && echo ok || echo no)"
stop_double

run_bootstrap "malformed key id"
rc=$(boot_env ACCESS_KEY_ID=GKSMOKE0123456789abcdef01 SECRET_ACCESS_KEY=s3cret)
check "bootstrap: a malformed Secret key id fails naming the reason" "$([ "$rc" != 0 ] && grep -q 'Invalid key format' "$work/out" && echo ok || echo no)"
stop_double

# --- Hung-HTTP wall-clock deadline test ---
# A TCP server that accepts connections and never replies must be cut short by
# curl --max-time and the stage wall-clock deadline, failing non-zero and naming
# the timed-out stage rather than hanging indefinitely.
rm -f "$work/hang_port"
python3 -c '
import socket, sys, time
s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", 0))
s.listen(5)
with open(sys.argv[1], "w") as f:
    f.write(str(s.getsockname()[1]))
conns = []
try:
    while True:
        c, _ = s.accept()
        conns.append(c)
except KeyboardInterrupt:
    pass
finally:
    for c in conns:
        c.close()
    s.close()
' "$work/hang_port" &
double_pid=$!
for _ in $(seq 100); do [ -s "$work/hang_port" ] && break; sleep 0.1; done
sed -e "s#^\( *API_BASE=\).*#\1\"http://127.0.0.1:$(cat "$work/hang_port")\"#" \
    -e "s#/tmp/#$work/#g" "$script" > "$work/run-hang.sh"
t0=$(date +%s)
rc=0
timeout 10 env GARAGE_ADMIN_TOKEN=tok BUCKET=hodei KEY_NAME=hodei LAYOUT_ZONE=dc1 LAYOUT_CAPACITY_BYTES=1000 \
  EXPECTED_MEMBERS=1 REPLICATION_FACTOR=1 API_WAIT_SECS=3 MEMBER_WAIT_SECS=3 CONVERGE_WAIT_SECS=2 \
  CURL_CONNECT_TIMEOUT_SECS=2 CURL_MAX_TIME_SECS=2 \
  ACCESS_KEY_ID=GK0123456789abcdef01234567 SECRET_ACCESS_KEY=s3cret \
  sh "$work/run-hang.sh" >"$work/out" 2>&1 || rc=$?
elapsed=$(( $(date +%s) - t0 ))
stop_double
check "bootstrap: hung HTTP hits wall-clock deadline promptly and names the stage" "$([ "$rc" != 0 ] && [ "$rc" != 124 ] && [ "$elapsed" -le 7 ] && grep -q "admin API readiness" "$work/out" && echo ok || echo no)"

# The proxy injects incomplete or syntactically invalid responses while the
# real double handles the rest of the requests.
for scenario in 'GetClusterStatus:2:member registration' 'UpdateClusterLayout:1:layout convergence' 'ApplyClusterLayout:1:layout convergence' 'GetClusterHealth:1:layout convergence' 'GetClusterHealth:2:layout convergence' 'GetClusterHealth:1:layout convergence:healthy' 'GetClusterHealth:1:layout convergence:degraded' 'GetBucketInfo:1:bucket/key bootstrap' 'CreateBucket:1:bucket/key bootstrap' 'GetKeyInfo:1:bucket/key bootstrap' 'ImportKey:1:bucket/key bootstrap' 'AllowBucketKey:1:bucket/key bootstrap'; do
  IFS=: read -r endpoint occurrence stage malformed <<<"$scenario"
  if [ "$endpoint" = GetClusterHealth ] && [ "$occurrence" = 2 ]; then
    run_bootstrap "partial response after degraded health" --roles 1
  else
    run_bootstrap "partial response $endpoint"
  fi
  rm -f "$work/proxy-port" "$work/proxy-log"
  python3 -c '
import http.client, http.server, sys, time
portfile, logfile, upstream, target, occurrence, malformed = sys.argv[1:]
seen = 0
class Proxy(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args): pass
    def handle_request(self):
        global seen
        endpoint = self.path.split("?")[0].rsplit("/", 1)[-1]
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        with open(logfile, "a") as f: f.write(endpoint + "\n")
        if endpoint == target:
            seen += 1
            if seen >= int(occurrence):
                self.send_response(200)
                if malformed:
                    data = ("{\n  \"status\": \"" + malformed + "\",\n}").encode()
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                    return
                self.send_header("Content-Length", "1000")
                self.end_headers()
                self.wfile.write(b"{\"status\": \"healthy\"}")
                self.wfile.flush()
                time.sleep(10)
                return
        if (target, endpoint) in (("ApplyClusterLayout", "UpdateClusterLayout"), ("CreateBucket", "GetBucketInfo")):
            time.sleep(1.2)
        conn = http.client.HTTPConnection("127.0.0.1", int(upstream), timeout=5)
        conn.request(self.command, self.path, body, {"Authorization": "Bearer tok", "Content-Type": "application/json"})
        response = conn.getresponse()
        data = response.read()
        self.send_response(response.status)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
        conn.close()
    do_GET = handle_request
    do_POST = handle_request
server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Proxy)
server.daemon_threads = True
with open(portfile, "w") as f: f.write(str(server.server_port))
server.serve_forever()
' "$work/proxy-port" "$work/proxy-log" "$(cat "$work/port")" "$endpoint" "$occurrence" "$malformed" &
  proxy_pid=$!
  for _ in $(seq 100); do [ -s "$work/proxy-port" ] && break; sleep 0.1; done
  [ -s "$work/proxy-port" ] || { check "proxy started" no; kill "$proxy_pid" 2>/dev/null || true; proxy_pid=""; stop_double; continue; }
  sed -e "s#^\( *API_BASE=\).*#\1\"http://127.0.0.1:$(cat "$work/proxy-port")\"#" \
      -e "s#/tmp/#$work/#g" "$script" > "$work/run-proxy.sh"
  t0=$(date +%s)
  rc=0
  curl_limit=1
  case "$endpoint" in ApplyClusterLayout|CreateBucket) curl_limit=10 ;; esac
  timeout 9 env GARAGE_ADMIN_TOKEN=tok BUCKET=hodei KEY_NAME=hodei LAYOUT_ZONE=dc1 LAYOUT_CAPACITY_BYTES=1000 \
    EXPECTED_MEMBERS=1 REPLICATION_FACTOR=1 API_WAIT_SECS=3 MEMBER_WAIT_SECS=3 CONVERGE_WAIT_SECS=3 \
    BOOTSTRAP_WAIT_SECS=3 CURL_CONNECT_TIMEOUT_SECS=2 CURL_MAX_TIME_SECS="$curl_limit" \
    ACCESS_KEY_ID=GK0123456789abcdef01234567 SECRET_ACCESS_KEY=s3cret \
    sh "$work/run-proxy.sh" >"$work/out" 2>&1 || rc=$?
  elapsed=$(( $(date +%s) - t0 ))
  kill "$proxy_pid" 2>/dev/null || true
  wait "$proxy_pid" 2>/dev/null || true
  proxy_pid=""
  stop_double
  case "$endpoint" in
    GetClusterStatus) forbidden=UpdateClusterLayout ;;
    UpdateClusterLayout) forbidden=ApplyClusterLayout ;;
    ApplyClusterLayout) forbidden=GetClusterHealth ;;
    GetClusterHealth) forbidden=GetBucketInfo ;;
    GetBucketInfo|CreateBucket) forbidden=GetKeyInfo ;;
    GetKeyInfo|ImportKey) forbidden=AllowBucketKey ;;
    AllowBucketKey) forbidden=never-requested ;;
  esac
  response_type=incomplete
  [ -z "$malformed" ] || response_type="malformed $malformed"
  check "bootstrap: $response_type 200 at $endpoint request $occurrence fails within $stage deadline" "$([ "$rc" != 0 ] && [ "$rc" != 124 ] && [ "$elapsed" -le 4 ] && [ "$(grep -cx "$endpoint" "$work/proxy-log" || true)" -ge "$occurrence" ] && grep -q "stage '$stage'" "$work/out" && ! grep -qx "$forbidden" "$work/proxy-log" && ! grep -q 'bootstrap complete' "$work/out" && echo ok || echo no)"
done

echo "checks: $check_passed passed, $((check_total - check_passed)) failed, $check_total total"
exit "$fail"
