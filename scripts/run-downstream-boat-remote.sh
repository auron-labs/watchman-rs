#!/usr/bin/env bash
set -euo pipefail
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$root"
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
docker build --progress=plain -f tests/compatibility-consumers/downstream/Dockerfile \
  -t "$image" . 2>&1 | tee results/build.log
docker image inspect "$image" >results/image.json
image_id=$(docker image inspect --format '{{.Id}}' "$image")
docker run --rm --network=none --entrypoint cat "$image_id" /opt/manifest.json >results/manifest.json
if [[ $# -eq 0 ]]; then set -- git jest django metro mercurial unison watchman-make buck2; fi
for project in "$@"; do
  case "$project" in git | jest | django | metro | mercurial | unison | watchman-make | buck2) ;; *)
    echo "Unknown project: $project" >&2
    exit 2
    ;;
  esac
  lanes=(original rust)
  # Metro requires suffix-set, absent from the existing 4.9 parity oracle.
  if [[ "$project" == metro ]]; then lanes=(original_modern rust); fi
  for lane in "${lanes[@]}"; do
    for control in positive negative; do
      name="$project-$lane-$control"
      container="wm-$name-$$"
      echo "Running $name"
      set +e
      timeout --kill-after=5 300 docker run --name "$container" --init --pull=never \
        --network=none --read-only --user=1000:1000 --cap-drop=ALL \
        --security-opt=no-new-privileges=true --pids-limit=256 --cpus=2 --memory=2g \
        --tmpfs /work:rw,nosuid,nodev,exec,uid=1000,gid=1000,mode=0700,size=1g \
        --tmpfs /tmp:rw,nosuid,nodev,uid=1000,gid=1000,mode=0700,size=256m \
        --env HOME=/work/home --env TMPDIR=/tmp --env XDG_RUNTIME_DIR=/work/runtime \
        "$image_id" "$project" "$lane" "$control" >"results/$name.log" 2>&1
      code=$?
      set -e
      printf '%s\n' "$code" >"results/$name.exit"
      docker rm -f "$container" >/dev/null 2>&1 || true
      container=
    done
  done
done
python3 - <<'PY'
import base64, importlib.util, io, json, re, zipfile
from pathlib import Path
spec = importlib.util.spec_from_file_location('suite', 'tests/compatibility-consumers/downstream/run.py')
suite = importlib.util.module_from_spec(spec)
spec.loader.exec_module(suite)
rows = []
for exit_file in sorted(Path('results').glob('*.exit')):
    project, lane, control = suite.parse_result_name(exit_file.stem)
    directory = Path('results') / exit_file.stem
    for line in exit_file.with_suffix('.log').read_text().splitlines():
        if not line.startswith('WM_ARTIFACTS '):
            continue
        directory.mkdir(exist_ok=True)
        with zipfile.ZipFile(io.BytesIO(base64.b64decode(line[13:], validate=True))) as archive:
            for member in archive.infolist():
                if not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9._-]*', member.filename) or member.file_size > 64 * 1024 * 1024:
                    raise ValueError('Invalid artifact entry')
                (directory / member.filename).write_bytes(archive.read(member))
    result = Path('results') / exit_file.stem / 'result.json'
    row = json.loads(result.read_text()) if result.exists() else {
        'project': project, 'lane': lane, 'control': control,
        'status': 'setup failure', 'error': 'No result (timeout, crash, or container startup failure)'}
    row['exit_code'] = int(exit_file.read_text())
    if row['exit_code'] != 0 and row['status'] == 'pass':
        row['status'] = 'setup failure'
    if row['control'] == 'positive' and row['status'] == 'pass':
        if list(row.get('scenarios', {})) != suite.SCENARIOS[row['project']]:
            row.update(status='setup failure', error='Missing or unordered application parity scenarios')
    rows.append(row)
parity = []
for row in rows:
    if row['lane'] == 'rust' and row['control'] == 'positive':
        baseline = next(r for r in rows if r['project'] == row['project']
                        and r['lane'].startswith('original') and r['control'] == 'positive')
        if baseline['status'] != 'pass' and row['status'] == 'compatibility failure':
            row['status'] = 'baseline failure'
            row['baseline_error'] = baseline.get('error', baseline['status'])
        comparison = {'project': row['project'], 'baseline': baseline['lane'], 'status': 'pass'}
        if baseline['status'] != 'pass' or row['status'] != 'pass':
            failed = baseline if baseline['status'] != 'pass' else row
            comparison.update(status='baseline failure' if failed is baseline else row['status'],
                              error=failed.get('error'), first_failed_scenario=failed.get('first_failed_scenario'))
        else:
            for count, scenario in enumerate(suite.SCENARIOS[row['project']], 1):
                comparison['scenarios_compared'] = count
                if row['scenarios'][scenario] != baseline['scenarios'][scenario]:
                    comparison.update(status='compatibility failure', first_divergent_scenario=scenario,
                                      original=baseline['scenarios'][scenario], rust=row['scenarios'][scenario])
                    row.update(status='compatibility failure', error=f'Application output differs at {scenario}')
                    break
        parity.append(comparison)
report = {'results': rows, 'parity': parity}
Path('results/summary.json').write_text(json.dumps(report, indent=2) + '\n')
print(json.dumps(report, indent=2))
raise SystemExit(int(any(row['status'] != 'pass' for row in rows) or
                     any(row['status'] != 'pass' for row in parity)))
PY
