#!/usr/bin/env bash
# The field test of docs/field-report.md, from scratch: clones each project
# of projects.tsv at its commit, adds its anabasis.toml, and records
#   extract.json            the IR, and extract.time (seconds)
#   check/<Entity>.json     anabasis check --entity <Entity> --format json
#   diag/<Entity>.json      the diagnostic: check_ir on the IR of that entity
#                           without the processes that only havoc it
#   runs.tsv                mode, entity, exit code, seconds (124 = budget hit)
# Nothing from the projects enters this repository.
#
# usage: run.sh ANABASIS CHECK_IR WORK RESULTS [BUDGET_SECONDS] [JOBS] [SLUG...]
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
anabasis=$(realpath "$1"); check_ir=$(realpath "$2")
work=$(realpath -m "$3"); results=$(realpath -m "$4")
budget=${5:-120}; jobs=${6:-4}; shift $(( $# < 6 ? $# : 6 )); only=("$@")
mkdir -p "$work" "$results"

seconds() { # since a `date +%s%N`
  awk -v a="$1" -v b="$(date +%s%N)" 'BEGIN { printf "%.2f", (b - a) / 1e9 }'
}
one() { # mode entity project out
  local mode=$1 entity=$2 project=$3 out=$4 start code
  start=$(date +%s%N)
  set +e
  if [ "$mode" = check ]; then
    timeout "$budget" "$anabasis" check "$project" --entity "$entity" --format json > "$out/check/$entity.json" 2> "$out/check/$entity.err"
  else
    timeout "$budget" "$check_ir" "$out/diag/$entity.ir.json" > "$out/diag/$entity.json" 2> "$out/diag/$entity.err"
  fi
  code=$?
  set -e
  printf '%s\t%s\t%s\t%s\n' "$mode" "$entity" "$code" "$(seconds "$start")" >> "$out/runs.tsv"
}
export -f one seconds; export anabasis check_ir budget

grep -v '^#' "$here/projects.tsv" | while IFS=$'\t' read -r slug repo commit licence dir schema datasource; do
  if [ ${#only[@]} -gt 0 ] && [[ ! " ${only[*]} " =~ " $slug " ]]; then continue; fi
  src="$work/$slug"
  if [ ! -d "$src/.git" ]; then
    git init -q "$src"
    git -C "$src" fetch -q --depth 1 "$repo" "$commit"
    git -C "$src" checkout -q FETCH_HEAD
  fi
  test "$(git -C "$src" rev-parse HEAD)" = "$commit"
  project="$src/$dir"
  if [ "$schema" != "$dir/prisma/schema.prisma" ] && [ "$schema" != "prisma/schema.prisma" -o "$dir" != "." ]; then
    mkdir -p "$project/prisma"; cp "$src/$schema" "$project/prisma/schema.prisma"
  fi
  if [ "$datasource" != "-" ]; then
    # The project's own documented alternative (billku: "For PostgreSQL,
    # change provider"); anabasis models Postgres only.
    sed -i -E "/^datasource /,/^}/ s/provider *= *\"[a-z]+\"/provider = \"$datasource\"/" "$project/prisma/schema.prisma"
  fi
  cp "$here/$slug/anabasis.toml" "$project/anabasis.toml"
  out="$results/$slug"; rm -rf "$out"; mkdir -p "$out/check" "$out/diag"
  start=$(date +%s%N)
  "$anabasis" extract "$project" > "$out/extract.json"
  seconds "$start" > "$out/extract.time"
  python3 -I "$here/diagnose.py" "$out/extract.json" "$out/diag"
  entities=$(python3 -I -c 'import json,sys; print(" ".join(e["name"] for e in json.load(open(sys.argv[1]))["entities"] if e["status"]))' "$out/extract.json")
  printf 'mode\tentity\texit\tseconds\n' > "$out/runs.tsv"
  for e in $entities; do echo "check $e"; echo "diag $e"; done |
    xargs -P "$jobs" -L 1 bash -c 'one "$0" "$1" "'"$project"'" "'"$out"'"'
  echo "$slug done"
done
