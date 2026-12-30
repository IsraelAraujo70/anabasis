#!/usr/bin/env bash
# Builds out/anabasis-v6.2.0.mp4.
#   ./make.sh                         the picture; makes fonts and the bust when they are missing
#   FILM_SOUND=score.wav ./make.sh     with the music, which is not in this repository
# Needs: Node 24, ffmpeg. For the bust also Blender and a Mac with Metal.
set -euo pipefail
cd "$(dirname "$0")"
export FILM_WORK="${FILM_WORK:-$HOME/.cache/anabasis-film}"
BLOODSHOT_REV=5b28ce14210e65c7bba7212a167f2e22a6170eff
mkdir -p "$FILM_WORK"/{fonts,bust,plate} out

fonts=https://raw.githubusercontent.com/google/fonts/main/ofl
[ -f "$FILM_WORK/fonts/Cormorant.ttf" ] || curl -sSfL -o "$FILM_WORK/fonts/Cormorant.ttf" "$fonts/cormorantgaramond/CormorantGaramond%5Bwght%5D.ttf"
[ -f "$FILM_WORK/fonts/JetBrainsMono.ttf" ] || curl -sSfL -o "$FILM_WORK/fonts/JetBrainsMono.ttf" "$fonts/jetbrainsmono/JetBrainsMono%5Bwght%5D.ttf"

if [ ! -f "$FILM_WORK/plate/frames/0360.png" ]; then
  if [ ! -f "$FILM_WORK/plate/bust.mp4" ]; then
    # The scan is in the public domain; bust/README.md says where it is from.
    [ -f "$FILM_WORK/bust/herakles.stl" ] || { echo "put the scan in $FILM_WORK/bust/herakles.stl (see bust/README.md)" >&2; exit 1; }
    studio="$FILM_WORK/bloodshot"
    [ -d "$studio" ] || git clone https://github.com/anomalyco/bloodshot.git "$studio"
    git -C "$studio" checkout --quiet "$BLOODSHOT_REV"
    mkdir -p "$studio/target" "$studio/src/examples/studies"
    blender -b --factory-startup -P bust/prepare.py -- "$FILM_WORK/bust/herakles.stl" "$studio/target"
    cp bust/anabasis_bust.blood "$studio/src/examples/studies/"
    (cd "$studio" && ./scripts/bloodshot setup --no-oidn && BLOODSHOT_SPP=24 ./scripts/bloodshot render anabasis_bust "$FILM_WORK/plate/bust.mp4")
  fi
  mkdir -p "$FILM_WORK/plate/frames"
  ffmpeg -v error -y -i "$FILM_WORK/plate/bust.mp4" "$FILM_WORK/plate/frames/%04d.png"
fi

[ -d node_modules ] || npm ci --ignore-scripts
node film/render.mjs
film=out/anabasis-v6.2.0.mp4
if [ -n "${FILM_SOUND:-}" ]; then
  ffmpeg -v error -y -i out/picture.mp4 -i "$FILM_SOUND" -map 0:v -map 1:a -c:v copy -af loudnorm=I=-14:TP=-2:LRA=9 -ar 48000 \
    -c:a aac -b:a 256k -movflags +faststart -shortest "$film"
else
  ffmpeg -v error -y -i out/picture.mp4 -c copy -movflags +faststart "$film"
fi
echo "$PWD/$film"
