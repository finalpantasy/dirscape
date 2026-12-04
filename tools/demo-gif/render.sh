#!/usr/bin/env bash
# Renders docs/screens/demo.gif from term.html (real ds output pasted into SCENES).
# Needs Microsoft Edge (or set EDGE to Chrome) and ffmpeg. Run from Git Bash on Windows.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd -W 2>/dev/null || pwd)"
edge="${EDGE:-/c/Program Files (x86)/Microsoft/Edge/Application/msedge.exe}"
work="$(mktemp -d)"; trap 'rm -rf "$work"' EXIT
work_w="$(cygpath -m "$work" 2>/dev/null || echo "$work")"  # ffmpeg reads list.txt paths natively
url="file:///$here/term.html"
shot() { env -u __COMPAT_LAYER "$edge" --headless=new --disable-gpu --hide-scrollbars \
  --force-device-scale-factor=1 --user-data-dir="$work/profile" "$@" 2>/dev/null; }

# One duration per frame, in milliseconds.
mapfile -t dur < <(shot --dump-dom "$url?durations=1" | grep -o 'DUR [0-9][0-9,]*' | sed 's/DUR //' | tr ',' '\n')
n=${#dur[@]}; per=15
mkdir -p "$work/fr"
for ((f = 0; f < n; f += per)); do
  shot --window-size=1140,$((700 * per)) --screenshot="$work/slice.png" "$url?from=$f&to=$((f + per))"
  for ((k = 0; k < per && f + k < n; k++)); do
    ffmpeg -loglevel error -y -i "$work/slice.png" -vf "crop=1140:700:0:$((700 * k))" "$work/fr/$(printf %03d $((f + k))).png"
  done
done
: > "$work/list.txt"
for ((i = 0; i < n; i++)); do
  printf "file '%s/fr/%03d.png'\nduration %s\n" "$work_w" "$i" "$(awk "BEGIN{print ${dur[i]}/1000}")" >> "$work/list.txt"
done
printf "file '%s/fr/%03d.png'\n" "$work_w" $((n - 1)) >> "$work/list.txt"
ffmpeg -loglevel error -y -f concat -safe 0 -i "$work/list.txt" \
  -vf "scale=960:-1:flags=lanczos,split[a][b];[a]palettegen=max_colors=128:stats_mode=diff[p];[b][p]paletteuse=dither=none:diff_mode=rectangle" \
  -fps_mode vfr "$here/../../docs/screens/demo.gif"
echo "wrote docs/screens/demo.gif ($n frames)"
