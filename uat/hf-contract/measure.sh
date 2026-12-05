#!/usr/bin/env bash
# The measured contract, one clean run per scenario, each with its own label.
# Every run starts from a fresh transcript and a fresh client cache.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
WORK="${HF_CONTRACT_WORK:-$PWD/../../../target/hf-contract}"
HF=/var/mnt/DiscoAgentic/tools/hf-toolchain/bin/hf
PY=/var/mnt/DiscoAgentic/tools/hf-toolchain/bin/python
LOG="$WORK/transcript.jsonl"
mkdir -p "$WORK"
COMMIT=$(python3 -c 'import hashlib; print(hashlib.sha256(b"echo-commit").hexdigest())')

# The two models of the measurement: a small one, and one with a 32 MiB file.
mkdir -p "$WORK/model-a" "$WORK/model-big"
printf '{\n  "model_type": "bert"\n}\n' > "$WORK/model-a/config.json"
cp "$WORK/model-a/config.json" "$WORK/model-big/config.json"
if [ ! -s "$WORK/model-a/model.safetensors" ]; then
  head -c 300000 /dev/urandom > "$WORK/model-a/model.safetensors"
fi
if [ ! -s "$WORK/model-big/model.safetensors" ]; then
  head -c 33554432 /dev/urandom > "$WORK/model-big/model.safetensors"
fi

: > "$LOG"

run() { # run <label> <transfer> <upload-mode> <xet-env unset|1> <fail> ; steps on stdin
  local label="$1" transfer="$2" mode="$3" xet="$4" fail="$5"
  local port
  port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')
  ECHO_PORT="$port" ECHO_LOG="$LOG" ECHO_PREFIX="/hf/hf-hosted" ECHO_TRANSFER="$transfer" \
    ECHO_UPLOAD_MODE="$mode" ECHO_LABEL="$label" ECHO_FAIL="$fail" \
    "$PY" "$HERE/echo_hub.py" > "$WORK/echo-$label.out" 2> "$WORK/echo-$label.err" &
  local pid=$!
  for _ in $(seq 100); do
    python3 -c "import socket; socket.create_connection(('127.0.0.1',$port),0.2).close()" 2>/dev/null && break
    sleep 0.1
  done
  export HF_HUB_DISABLE_TELEMETRY=1 HF_HUB_DISABLE_PROGRESS_BARS=1
  export HF_ENDPOINT="http://127.0.0.1:$port/hf/hf-hosted"
  export HF_TOKEN="echo-token-not-a-real-credential"
  if [ "$xet" = "unset" ]; then unset HF_HUB_DISABLE_XET; else export HF_HUB_DISABLE_XET="$xet"; fi
  while IFS= read -r line; do
    [ -z "$line" ] && continue
    IFS='|' read -r step cache clean args <<< "$line"
    args=$(eval "echo $args")
    rm -rf "$WORK/hf-home-$label-$cache" "$WORK/home-$label-$cache"
    HF_HOME="$WORK/hf-home-$label-$cache" HOME="$WORK/home-$label-$cache" \
      "$HF" $args > "$WORK/out-$label-$step.txt" 2>&1
    echo "[$label/$step] exit=$? :: hf $args"
  done
  kill $pid 2>/dev/null; wait $pid 2>/dev/null
}

# 1. The creation of the repository.
run c1-create basic lfs unset "" <<EOF
create|up|1|repo create hodei/echo-model
EOF

# 2. Publication of a small model and its reading by commit.
run c2-lfs basic lfs unset "" <<EOF
upload|up|1|upload hodei/echo-model "$WORK/model-a" --commit-message publicacion-lfs
download|dl|1|download hodei/echo-model --revision $COMMIT
EOF

# 3. A file of 32 MiB: one part, one PUT, one GET.
run c3-big basic lfs unset "" <<EOF
upload|up|1|upload hodei/echo-big "$WORK/model-big" --commit-message publicacion-fichero-grande
download|dl|1|download hodei/echo-big --revision $COMMIT
EOF

# 4. The regular mode: the content travels inside the commit.
run c4-regular basic regular unset "" <<EOF
upload|up|1|upload hodei/echo-model "$WORK/model-a" --commit-message publicacion-regular
download|dl|1|download hodei/echo-model --revision $COMMIT
EOF

# 5. Xet disabled in the client: the transfers it offers change.
run c5-noxet basic lfs 1 "" <<EOF
upload|up|1|upload hodei/echo-model "$WORK/model-a" --commit-message publicacion-sin-xet
EOF

# 6. The server chooses xet: what the client asks for then.
run c6-xet xet lfs unset "" <<EOF
upload|up|1|upload hodei/echo-model "$WORK/model-a" --commit-message publicacion-xet-elegido
EOF

echo
echo "=== resumen ==="
python3 "$HERE/summary.py" "$LOG"
