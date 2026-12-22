#!/usr/bin/env bash
# Pick the GStreamer plugins + tools the AppImage carries and write the Tauri config overlay
# that bundles them. Runs on the Ubuntu 22.04 build machine, after build-gst-libav.sh.
#
#   scripts/gst/stage-appimage.sh <libav dir> <plugin dir to create> <overlay.json to write>
#
# <libav dir> = build-gst-libav.sh's output. Point GSTREAMER_PLUGINS_DIR at <plugin dir>:
# linuxdeploy-plugin-gstreamer copies EVERY file in it, hence a curated directory, and
# linuxdeploy adds the libraries they link (and those libraries' copyright files).
#
# The bundled GStreamer is 1.20 and a distribution's newer plugins cannot load into it, so
# whatever is missing here does not exist for the AppImage.
set -euo pipefail

libav="$(cd "${1:?libav dir}" && pwd)"
mkdir -p "${2:?plugin dir}"
dst="$(cd "$2" && pwd)"
conf="${3:?overlay.json}"
ma="$(uname -m)-linux-gnu"
src="/usr/lib/$ma/gstreamer-1.0"

plugins=(
	# Plumbing (pulsar-core pipeline/gst.rs, pulsar-render, gst-launch).
	coreelements app videoconvert videotestsrc rtp udp
	# Hosting: Wayland (pipewiresrc runs on the SYSTEM libpipewire: linuxdeploy's excludelist
	# keeps it out, its soname is ABI-stable) and X11 (videorate for PULSAR_DAMAGE=1).
	pipewire ximagesrc videoscale videorate x264
	# Hardware: VA-API encode + decode of the 1.20 era, and the newer `va` decoders. Both
	# need the HOST's libva (main.rs::appimage_host_libs).
	vaapi va
	# Software decoders. H.264 and HEVC (10-bit and 4:4:4 too) come from libgstpulsarlibav.so
	# below; aom is AV1; openh264 and de265 are the second choice when libav gives up.
	videoparsersbad aom openh264 de265
	# Screenshots and replay stills (video_still/linux.rs) read MP4.
	isomp4
)
# SoC boards with a mainline kernel (stateless and stateful V4L2 decoders).
[ "$(uname -m)" != aarch64 ] || plugins+=(v4l2codecs video4linux2)

for p in "${plugins[@]}"; do
	cp "$src/libgst$p.so" "$dst/"
done
# Dlopens the NVIDIA driver. Not packaged on every architecture; an x86_64 AppImage without it
# would decode on the CPU on every NVIDIA client, so there it has to exist.
if [ -f "$src/libgstnvcodec.so" ] || [ "$(uname -m)" = x86_64 ]; then
	cp "$src/libgstnvcodec.so" "$dst/"
	plugins+=(nvcodec)
else
	echo "no nvcodec plugin on $ma"
fi
cp "$libav/libgstpulsarlibav.so" "$dst/"

# Third-party notices. linuxdeploy adds the copyright file of every library it resolves
# itself, but not of the files copied by hand (plugins, tools, libjack).
declare -A files
owner() { # <path>: the Debian package it belongs to (jammy's dpkg knows /lib/… or /usr/lib/…)
	{ dpkg -S "$1" 2>/dev/null || dpkg -S "$(readlink -f "$1")" 2>/dev/null || dpkg -S "${1#/usr}"; } | head -1 | cut -d: -f1
}
notice() { # <path of a bundled file>
	local pkg
	pkg="$(owner "$1")"
	[ -n "$pkg" ] && [ -f "/usr/share/doc/$pkg/copyright" ] ||
		{ echo "stage-appimage: no copyright file for $1 (package '${pkg:-?}')" >&2; exit 1; }
	files["/usr/share/doc/$pkg/copyright"]="$(readlink -f "/usr/share/doc/$pkg/copyright")"
}
for p in "${plugins[@]}"; do notice "$src/libgst$p.so"; done

tools=(gst-launch-1.0 gst-inspect-1.0)
for t in "${tools[@]}"; do
	files["/usr/bin/$t"]="/usr/bin/$t"
	notice "/usr/bin/$t"
done
# libjack is on linuxdeploy's excludelist, yet a bundled library that links it would keep the
# app from starting on a host without JACK. Pulsar never talks to JACK, so ship it.
jack="$(readlink -f "/usr/lib/$ma/libjack.so.0")"
files["/usr/lib/libjack.so.0"]="$jack"
notice "$jack"
files["/usr/share/doc/pulsar/gst-libav"]="$libav/libav-licenses"
# The full texts the copyright files refer to.
for l in Apache-2.0 GPL-2 GPL-3 LGPL-2 LGPL-2.1 LGPL-3; do
	files["/usr/share/common-licenses/$l"]="$(readlink -f "/usr/share/common-licenses/$l")"
done

for f in "${!files[@]}"; do printf '%s\t%s\n' "$f" "${files[$f]}"; done | sort |
	python3 -c '
import json, sys
files = dict(line.rstrip("\n").split("\t") for line in sys.stdin)
json.dump({"bundle": {"linux": {"appimage": {"bundleMediaFramework": True, "files": files}}}}, sys.stdout, indent=1)
' >"$conf"
cat "$conf"
ls -l "$dst"
