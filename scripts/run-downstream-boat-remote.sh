#!/usr/bin/env bash
set -euo pipefail
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root"
downstream=tests/compatibility-consumers/downstream
for arg in "$@"; do
  if [[ $arg == -h || $arg == --help ]]; then
    exec python3 "$downstream/contract.py" --help
  fi
done
# Rejects unknown projects before anything is built.
cases=$(python3 "$downstream/contract.py" "$@")
mkdir results
cp source.json results/source.json
uname -a >results/host.txt
df -T / >>results/host.txt
cat /proc/sys/fs/inotify/{max_user_watches,max_user_instances,max_queued_events} >>results/host.txt
image="watchman-downstream:$(date +%s)-$$"
container=
cleanup() {
  if [[ -n "$container" ]]; then docker rm -f "$container" >/dev/null 2>&1 || true; fi
  docker image rm "$image" >/dev/null 2>&1 || true
}
trap cleanup EXIT
trap 'exit 130' INT TERM
host_arch=$(uname -m)
[[ $host_arch == x86_64 ]] || {
  echo 'This oracle requires x86_64' >&2
  exit 2
}
docker build --progress=plain -f "$downstream/Dockerfile" \
  -t "$image" . 2>&1 | tee results/build.log
docker image inspect "$image" >results/image.json
image_id=$(docker image inspect --format '{{.Id}}' "$image")
docker run --rm --network=none --entrypoint cat "$image_id" /opt/manifest.json >results/manifest.json
while read -r name project lane control; do
  container="wm-$name-$$"
  echo "Running $name"
  set +e
  timeout --kill-after=5 300 docker run --name "$container" --init --pull=never \
    --network=none --read-only --user=1000:1000 --cap-drop=ALL \
    --security-opt=no-new-privileges=true --pids-limit=256 --cpus=2 --memory=2g \
    --tmpfs /work:rw,nosuid,nodev,exec,uid=1000,gid=1000,mode=0700,size=1g \
    --tmpfs /tmp:rw,nosuid,nodev,uid=1000,gid=1000,mode=0700,size=256m \
    --env HOME=/work/home --env TMPDIR=/tmp --env XDG_RUNTIME_DIR=/work/runtime \
    "$image_id" "$project" "$lane" "$control" </dev/null >"results/$name.log" 2>&1
  code=$?
  set -e
  printf '%s\n' "$code" >"results/$name.exit"
  docker rm -f "$container" >/dev/null 2>&1 || true
  container=
done <<<"$cases"
python3 "$downstream/summarize.py" results
