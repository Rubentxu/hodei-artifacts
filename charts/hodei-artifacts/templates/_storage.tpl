{{/*
StorageBinding (HSP-404 / LST-11): the declarative content-storage contract
of this chart. Exactly ONE authority keeps the bytes, and every combination
the contract cannot honour is rejected here, at render time, with the reason
in the message. There is no silent local fallback.

Templates never read storage values directly: they call
"hodei.storage.binding" and get a JSON dict with the validated and derived
facts, so every render pass runs the same validation no matter which
template is rendered first.
*/}}

{{/* The backend families the product declares (HSP-402,
hodei_hub_s3::S3BackendProfile::from_name). A name outside this set is
refused by the product at boot; the chart refuses it earlier, at render. */}}
{{- define "hodei.storage.families" -}}
aws, garage, rustfs, seaweedfs, ceph, localstack, unknown
{{- end -}}

{{- define "hodei.storage.binding" -}}
{{- $v := .Values -}}
{{- $b := $v.storageBinding -}}

{{- $provider := trim (toString $b.provider) -}}
{{- if not (has $provider (list "garage" "s3External" "filesystem")) -}}
{{- fail (printf "storageBinding.provider must be one of garage, s3External, filesystem (got %q): exactly one content authority may be declared, never a silent fallback" $provider) -}}
{{- end -}}

{{- $profile := trim (toString $b.profile) -}}
{{- if not (has $profile (list "nano" "lean" "balanced" "external")) -}}
{{- fail (printf "storageBinding.profile must be one of nano, lean, balanced, external (got %q)" $profile) -}}
{{- end -}}
{{- /* The installation profile and the authority must agree: nano is the
single-writer filesystem, lean and balanced are the managed Garage,
external is the customer's own S3. */}}
{{- $profileProvider := dict "nano" "filesystem" "lean" "garage" "balanced" "garage" "external" "s3External" -}}
{{- $wantProvider := get $profileProvider $profile -}}
{{- if ne $provider $wantProvider -}}
{{- fail (printf "storageBinding.profile %q requires storageBinding.provider %q (got %q): the installation profile and the declared authority must agree" $profile $wantProvider $provider) -}}
{{- end -}}

{{- $family := trim (toString $b.contentFamily) -}}
{{- if and $family (not (has $family (list "aws" "garage" "rustfs" "seaweedfs" "ceph" "localstack" "unknown"))) -}}
{{- fail (printf "storageBinding.contentFamily %q is not a declared backend family; use one of %s (HSP-402, [content.s3].profile) or leave it empty for the conservative path" $family (include "hodei.storage.families" .)) -}}
{{- end -}}

{{- $credentialMode := trim (toString $b.credentialMode) -}}
{{- if not (has $credentialMode (list "secretRef" "workloadIdentity")) -}}
{{- fail (printf "storageBinding.credentialMode must be secretRef or workloadIdentity (got %q)" $credentialMode) -}}
{{- end -}}

{{- $retention := $b.retention.days -}}
{{- if not (regexMatch "^[0-9]+$" (toString $retention)) -}}
{{- fail (printf "storageBinding.retention.days must be an integer >= 0 (got %q): declare the retention in whole days, or 0 for no lifecycle policy" (toString $retention)) -}}
{{- end -}}
{{- $retention = int $retention -}}

{{- $storeReplicas := $b.redundancy.storeReplicas -}}
{{- if not (regexMatch "^[0-9]+$" (toString $storeReplicas)) -}}
{{- fail (printf "storageBinding.redundancy.storeReplicas must be an integer >= 1 (got %q): declare how many independent copies the authority keeps" (toString $storeReplicas)) -}}
{{- end -}}
{{- $storeReplicas = int $storeReplicas -}}
{{- if lt $storeReplicas 1 -}}
{{- fail (printf "storageBinding.redundancy.storeReplicas must be >= 1 (got %d)" $storeReplicas) -}}
{{- end -}}
{{- $underlyingReplicated := $b.redundancy.underlyingReplicated -}}
{{- if not (or (eq (toString $underlyingReplicated) "true") (eq (toString $underlyingReplicated) "false")) -}}
{{- fail (printf "storageBinding.redundancy.underlyingReplicated must be true or false (got %q): declare whether the StorageClass beneath the PVCs replicates data" (toString $underlyingReplicated)) -}}
{{- end -}}

{{- $capacityDeclared := trim (toString $b.capacity.declared) -}}
{{- $capacityBytes := int64 0 -}}
{{- if $capacityDeclared -}}
{{- $capacityBytes = int64 (include "hodei.bytes" $capacityDeclared) -}}
{{- end -}}

{{- $endpoint := trim (toString $v.s3.endpoint) -}}
{{- $region := trim (toString $v.s3.region) -}}
{{- $bucket := trim (toString $v.s3.bucket) -}}
{{- $secretName := trim (toString $v.s3.existingSecret) -}}
{{- $caConfigMap := trim (toString $v.s3.caConfigMap) -}}
{{- $tls := $v.s3.tls -}}
{{- $existingClaim := trim (toString $b.filesystem.existingClaim) -}}
{{- $casPath := trim (toString $b.filesystem.casPath) -}}

{{- if eq $provider "garage" -}}
{{- if not $v.garage.enabled -}}
{{- fail "storageBinding.provider=garage declares the in-cluster Garage as the content authority but garage.enabled is false: the bytes would land nowhere; declare one authority, there is no fallback" -}}
{{- end -}}
{{- if $endpoint -}}
{{- fail (printf "two content authorities: storageBinding.provider=garage installs in-cluster Garage while s3.endpoint=%q declares an external S3; declare exactly one authority" $endpoint) -}}
{{- end -}}
{{- if not $secretName -}}
{{- fail "storageBinding.provider=garage requires s3.existingSecret: the key pair the API uses against in-cluster Garage comes from an existing Secret, never rendered" -}}
{{- end -}}
{{- if ne $credentialMode "secretRef" -}}
{{- fail (printf "storageBinding.credentialMode must be secretRef under provider garage (got %q): in-cluster Garage has no workload identity" $credentialMode) -}}
{{- end -}}
{{- if and $family (ne $family "garage") -}}
{{- fail (printf "storageBinding.contentFamily must be garage under provider garage (got %q): the in-cluster store IS the garage family" $family) -}}
{{- end -}}
{{- $family = "garage" -}}
{{- if not $capacityDeclared -}}
{{- fail "storageBinding.capacity.declared is required under provider garage: declare the capacity and keep it equal to garage.capacity" -}}
{{- end -}}
{{- if ne (int64 (include "hodei.bytes" $capacityDeclared)) (int64 (include "hodei.bytes" $v.garage.capacity)) -}}
{{- fail (printf "storageBinding.capacity.declared (%s) must match garage.capacity (%s): one declared capacity for the managed store" $capacityDeclared (toString $v.garage.capacity)) -}}
{{- end -}}
{{- if ne $storeReplicas (int $v.garage.replicationFactor) -}}
{{- fail (printf "storageBinding.redundancy.storeReplicas (%d) must match garage.replicationFactor (%d): one declared redundancy for the managed store" $storeReplicas (int $v.garage.replicationFactor)) -}}
{{- end -}}
{{- /* lean IS the light topology: a single copy of every byte. Declared
redundancy belongs to the balanced profile. */}}
{{- if and (eq $profile "lean") (ne (int $v.garage.replicationFactor) 1) -}}
{{- fail (printf "storageBinding.profile=lean declares the light topology: garage.replicationFactor must be 1 (got %d); declare profile balanced for a redundant Garage" (int $v.garage.replicationFactor)) -}}
{{- end -}}
{{- $endpoint = include "hodei.s3.endpoint" . -}}
{{- $region = include "hodei.s3.region" . -}}
{{- else if eq $provider "s3External" -}}
{{- if $v.garage.enabled -}}
{{- fail "two content authorities: storageBinding.provider=s3External points the bytes at an external S3 while garage.enabled=true installs in-cluster Garage; declare exactly one authority" -}}
{{- end -}}
{{- if not $bucket -}}
{{- fail "storageBinding.provider=s3External requires s3.bucket: an external authority is named by its bucket, there is no fallback" -}}
{{- end -}}
{{- if and (eq $credentialMode "secretRef") (not $secretName) -}}
{{- fail "storageBinding.credentialMode=secretRef requires s3.existingSecret (the existing Secret with the key pair); secrets are never rendered inline" -}}
{{- end -}}
{{- if and (eq $credentialMode "workloadIdentity") $secretName -}}
{{- fail (printf "two credential authorities: storageBinding.credentialMode=workloadIdentity and s3.existingSecret=%q are both declared; declare exactly one credential source" $secretName) -}}
{{- end -}}
{{- if and (not $endpoint) $family (ne $family "aws") (ne $family "unknown") -}}
{{- fail (printf "s3.endpoint is required when storageBinding.contentFamily is %q: only family aws (or the conservative unknown) may use the SDK default endpoints" $family) -}}
{{- end -}}
{{- else if eq $provider "filesystem" -}}
{{- if $v.garage.enabled -}}
{{- fail "two content authorities: storageBinding.provider=filesystem keeps the bytes on a PVC while garage.enabled=true installs in-cluster Garage; declare exactly one authority" -}}
{{- end -}}
{{- if $bucket -}}
{{- fail (printf "two content authorities: storageBinding.provider=filesystem keeps the bytes on a PVC while s3.bucket=%q declares an S3 bucket; declare exactly one authority" $bucket) -}}
{{- end -}}
{{- if $endpoint -}}
{{- fail (printf "two content authorities: storageBinding.provider=filesystem keeps the bytes on a PVC while s3.endpoint=%q declares an external S3; declare exactly one authority" $endpoint) -}}
{{- end -}}
{{- if $secretName -}}
{{- fail (printf "two content authorities: storageBinding.provider=filesystem keeps the bytes on a PVC while s3.existingSecret=%q declares the credentials of an S3 authority; declare exactly one authority" $secretName) -}}
{{- end -}}
{{- if $caConfigMap -}}
{{- fail (printf "storageBinding.provider=filesystem declares s3.caConfigMap=%q: a CA bundle belongs to an S3 endpoint and the filesystem authority has none; remove it" $caConfigMap) -}}
{{- end -}}
{{- if and $family (ne $family "") -}}
{{- fail (printf "storageBinding.contentFamily names an S3 backend family (%q) and has no meaning under provider filesystem; leave it empty" $family) -}}
{{- end -}}
{{- if not $existingClaim -}}
{{- fail "storageBinding.provider=filesystem requires storageBinding.filesystem.existingClaim (an existing BYO PVC, RWO); the chart does not create claims" -}}
{{- end -}}
{{- if not $casPath -}}
{{- fail "storageBinding.filesystem.casPath must not be empty: it is the mount path of the declared CAS and the value the product reads as HODEI_CONTENT__CAS_PATH" -}}
{{- end -}}
{{- if not (regexMatch "^/" $casPath) -}}
{{- fail (printf "storageBinding.filesystem.casPath %q must be an absolute path: it is the mount point of the CAS inside the container" $casPath) -}}
{{- end -}}
{{- if gt (int $v.replicaCount) 1 -}}
{{- fail (printf "provider filesystem with replicaCount=%d would run %d writers against one CAS directory; the filesystem authority allows exactly one writer (set replicaCount=1)" (int $v.replicaCount) (int $v.replicaCount)) -}}
{{- end -}}
{{- end -}}

{{- /* The rollout strategy of the API Deployment (HSP-407). The filesystem
authority allows exactly one writer: a rolling update surges a second pod
onto the same CAS claim while the old one still writes it, so under the
filesystem provider the strategy is Recreate (the old pod ends before the
new one starts) and an explicit incompatible declaration fails the render.
Empty (the default) lets the authority decide; the S3 authorities keep the
overlapping rollout. */}}
{{- $declaredStrategy := trim (toString (default "" $v.deployment.strategy)) -}}
{{- if $declaredStrategy -}}
{{- if not (has $declaredStrategy (list "Recreate" "RollingUpdate")) -}}
{{- fail (printf "deployment.strategy must be Recreate or RollingUpdate (got %q): it names how the API Deployment rolls out, there is no third option" $declaredStrategy) -}}
{{- end -}}
{{- if and (eq $provider "filesystem") (ne $declaredStrategy "Recreate") -}}
{{- fail (printf "deployment.strategy %q under the filesystem authority would run two writers: a rolling update surges a second pod onto the same CAS claim while the old one still writes it; the single writer requires Recreate" $declaredStrategy) -}}
{{- end -}}
{{- end -}}
{{- $strategy := $declaredStrategy -}}
{{- if not $strategy -}}
{{- if eq $provider "filesystem" -}}
{{- $strategy = "Recreate" -}}
{{- else -}}
{{- $strategy = "RollingUpdate" -}}
{{- end -}}
{{- end -}}

{{- /* Double replication is a declared-data warning, never a topology
change: Garage keeping N copies on a StorageClass that also replicates
multiplies the writes without multiplying the real durability. */}}
{{- $doubleReplicationRisk := false -}}
{{- if and (eq $provider "garage") (gt (int $v.garage.replicationFactor) 1) (eq (toString $underlyingReplicated) "true") -}}
{{- $doubleReplicationRisk = true -}}
{{- end -}}

{{- $backend := "s3" -}}
{{- if eq $provider "filesystem" -}}
{{- $backend = "filesystem" -}}
{{- end -}}

{{- /* The projection declares exactly the validated authority: every field
of a foreign authority is zeroed, so a leftover in the values (a claim or a
CAS path under an external S3, credentials or an endpoint under the
filesystem) is never projected as a second authority. The s3 fields under
provider filesystem cannot even reach this point: they failed above. */}}
{{- if eq $provider "filesystem" -}}
{{- $endpoint = "" -}}
{{- $region = "" -}}
{{- $bucket = "" -}}
{{- $secretName = "" -}}
{{- $caConfigMap = "" -}}
{{- $credentialMode = "" -}}
{{- $tls = false -}}
{{- else -}}
{{- $existingClaim = "" -}}
{{- $casPath = "" -}}
{{- end -}}

{{- $authorityKind := dict "garage" "inClusterGarage" "s3External" "externalS3" "filesystem" "filesystemPvc" -}}
{{- $out := dict
  "provider" $provider
  "profile" $profile
  "family" $family
  "backend" $backend
  "authorityKind" (get $authorityKind $provider)
  "endpoint" $endpoint
  "region" $region
  "bucket" $bucket
  "tls" $tls
  "credentialMode" $credentialMode
  "secretName" $secretName
  "caConfigMap" $caConfigMap
  "capacityDeclared" $capacityDeclared
  "capacityBytes" $capacityBytes
  "retentionDays" $retention
  "storeReplicas" $storeReplicas
  "underlyingReplicated" (eq (toString $underlyingReplicated) "true")
  "doubleReplicationRisk" $doubleReplicationRisk
  "existingClaim" $existingClaim
  "casPath" $casPath
  "strategy" $strategy
-}}
{{- $out | toJson -}}
{{- end -}}
