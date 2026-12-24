#!/usr/bin/env bash
# Compares `anabasis check` with TLC on every check of a manifest:
#
#   scripts/tlc-diff.sh --manifest path/to/checks.yaml [--out result.jsonl]
#
# Needs Java 11 or later (JAVA=/path/to/java when it is not on the PATH). TLC is
# downloaded once to TLC_JAR, and the comparison refuses a jar with another
# SHA-256 than the pinned one. The options are in crates/anabasis/examples/tlc_diff.rs.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
jar="${TLC_JAR:-${XDG_CACHE_HOME:-$HOME/.cache}/anabasis/tla2tools-1.7.4.jar}"
if [ ! -f "$jar" ]; then
  mkdir -p "$(dirname "$jar")"
  curl -sSfL -o "$jar.part" https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar
  mv "$jar.part" "$jar"
fi
exec cargo run --quiet --locked --manifest-path "$root/Cargo.toml" -p anabasis --example tlc_diff -- \
  --tlc-jar "$jar" --java "${JAVA:-java}" "$@"
