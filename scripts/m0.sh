#!/usr/bin/env bash
# M0 acceptance: portal → PipeWire DMA-BUF → Vulkan encode → valid bitstream.
# Run inside `nix develop`. Pick a screen or window in the dialog, then keep
# something moving on it (KWin only sends frames on damage).
#
#   scripts/m0.sh [h265|h264] [portal_dump args…]
set -euo pipefail
codec=${1:-h265}
shift || true
out=${OUT:-/tmp/luna-m0.$codec}
log=${LOG:-/tmp/luna-m0.log}

cargo build --release --example portal_dump
./target/release/examples/portal_dump --codec "$codec" --out "$out" "$@" 2>&1 | tee "$log"

echo
echo "== ffprobe =="
ffprobe -v error -count_frames \
  -show_entries stream=codec_name,profile,level,width,height,pix_fmt,nb_read_frames \
  -of default=nw=1 "$out"
echo "== decode check =="
ffmpeg -v error -i "$out" -f null - && echo "decodes cleanly"
n=$(ffprobe -v error -count_frames -show_entries stream=nb_read_frames -of csv=p=0 "$out")
ffmpeg -v error -y -i "$out" -vf "select=eq(n\,0)+eq(n\,$((n - 1)))" -fps_mode passthrough /tmp/luna-m0-%d.png
echo "first/last frame: /tmp/luna-m0-1.png /tmp/luna-m0-2.png"
