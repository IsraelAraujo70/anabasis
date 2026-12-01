#!/usr/bin/env bash
# The long run of docs/field-report.md: after run.sh, checks one entity per
# project (the one with the smallest slice) with a longer budget, with the
# default 2 concurrent runs per process and with 1, to see whether more time
# or a smaller bound gives a verdict.
#
# usage: long.sh ANABASIS WORK RESULTS [BUDGET_SECONDS]
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
anabasis=$(realpath "$1"); work=$(realpath "$2"); results=$(realpath -m "$3"); budget=${4:-900}
mkdir -p "$results"
printf 'project\tentity\tinstances\texit\tseconds\n' > "$results/long.tsv"
picks="podkrepi:.:Withdrawal billku:.:Attendance vieterp-tpm:apps/TPM-api-nestjs:UserSession amplication:packages/amplication-server:Subscription"
run() { # slug dir entity instances
  local slug=$1 dir=$2 entity=$3 n=$4 copy="$work/long-$1-$4" start code
  rm -rf "$copy"; cp -r "$work/$slug" "$copy"
  printf '\n[check]\ninstances = %s\n' "$n" >> "$copy/$dir/anabasis.toml"
  start=$(date +%s%N)
  set +e
  timeout "$budget" "$anabasis" check "$copy/$dir" --entity "$entity" --format json > "$results/$slug-$entity-$n.json" 2>&1
  code=$?
  set -e
  printf '%s\t%s\t%s\t%s\t%s\n' "$slug" "$entity" "$n" "$code" \
    "$(awk -v a="$start" -v b="$(date +%s%N)" 'BEGIN { printf "%.1f", (b - a) / 1e9 }')" >> "$results/long.tsv"
}
export -f run; export anabasis work results budget
for p in $picks; do IFS=: read -r slug dir entity <<< "$p"; echo "$slug $dir $entity 2"; echo "$slug $dir $entity 1"; done |
  xargs -P 4 -L 1 bash -c 'run "$0" "$1" "$2" "$3"'
cat "$results/long.tsv"
