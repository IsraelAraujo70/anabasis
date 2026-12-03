#!/usr/bin/env bash
# Downloads what `anabasis tla` is compared with (docs/tla-parity.md), each
# file checked against its sha256, into DIR:
#
#   DIR/tla2tools.jar                   TLC 1.7.4
#   DIR/library/tla2tools.jar           TLC 1.8.0, for what TLC 1.7.4 does not run
#   DIR/library/CommunityModules.jar    TLA+ CommunityModules 202612012002, with its dependencies
#   DIR/library/tlaps/                  the library of the TLA+ Proof System (tlapm 0678a13)
#   DIR/Examples/                       tlaplus/Examples at 984af67, with --examples
#
# The classpath of TLC with the library modules, which the suite takes as
# ANABASIS_TLC_LIBRARY and tla-parity.py as --jar and --classpath, is
# DIR/library/tla2tools.jar:DIR/library/CommunityModules.jar:DIR/library/tlaps.
#
# The CommunityModules jar is kept out of TLC 1.7.4's directory: TLC loads a
# CommunityModules.jar next to its own jar, and TLC 1.7.4 fails on this
# release (NoClassDefFoundError: tlc2/value/impl/KSubsetValue) on every spec.
#
# Needs curl, tar and sha256sum, and git for --examples. Running it again
# downloads nothing.
set -euo pipefail

dir=${1:?usage: tla-parity-refs.sh DIR [--examples]}
examples=${2:-}
mkdir -p "$dir/library"
cd "$dir"

TLAPM=0678a13845af0c866b123b5ae706bccb641a84ac
EXAMPLES=984af672f76467c5d43b699b3f0e3290c300e7a0

# fetch FILE SHA256 URL
fetch() {
  if ! echo "$2  $1" | sha256sum -c --status 2>/dev/null; then
    curl -sSfL --retry 3 -o "$1" "$3"
    if ! echo "$2  $1" | sha256sum -c; then
      read -r actual _ < <(sha256sum "$1")
      rm -f "$1"
      echo "error: sha256 mismatch for $1 (expected $2, got $actual) from $3" >&2
      if [ "$1" = "library/tla2tools.jar" ]; then
        echo "hint: tlaplus/tlaplus v1.8.0 is a rolling pre-release whose tla2tools.jar is overwritten on every push to master; update the pinned sha256 in .github/scripts/tla-parity-refs.sh and docs/tla-parity.md" >&2
      fi
      return 1
    fi
  fi
}

fetch tla2tools.jar 936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88 \
  https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar
fetch library/tla2tools.jar 0438de4208f2db96a3551faf65c3c7f7c53373938fc46b2fb17e194dd388d37d \
  https://github.com/tlaplus/tlaplus/releases/download/v1.8.0/tla2tools.jar
fetch library/CommunityModules.jar 8271a0f6aeba89b4491c597a19ddf9c08e38405455d767af622d887892f4d71d \
  https://github.com/tlaplus/CommunityModules/releases/download/202612012002/CommunityModules-deps-202612012002.jar
fetch library/tlapm.tar.gz 7aa65360f77cc7cd5c265d68fb07d3154d85dba0a32d79d71f5ec1935f586666 \
  "https://github.com/tlaplus/tlapm/archive/$TLAPM.tar.gz"

rm -rf library/tlaps
mkdir library/tlaps
tar -xzf library/tlapm.tar.gz -C library/tlaps --strip-components=2 "tlapm-$TLAPM/library"

if [ "$examples" = --examples ] && [ "$(git -C Examples rev-parse HEAD 2>/dev/null)" != "$EXAMPLES" ]; then
  rm -rf Examples
  git init -q Examples
  git -C Examples fetch -q --depth 1 https://github.com/tlaplus/Examples "$EXAMPLES"
  git -C Examples checkout -q FETCH_HEAD
fi
