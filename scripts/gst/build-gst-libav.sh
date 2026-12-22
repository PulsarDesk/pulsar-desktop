#!/usr/bin/env bash
# Build one file, libgstpulsarlibav.so: GStreamer's libav plugin with ONLY FFmpeg's native H.264 and
# HEVC decoders, linked statically. Every Linux bundle ships it (stage-appimage.sh for the
# AppImage, scripts/deb/runtime-dependencies.py for the .deb / .rpm).
#
# Why: the other free HEVC decoder (libde265) does 8-bit 4:2:0 only and is too slow for
# 1080p60, and stock Fedora / openSUSE package no HEVC decoder at all. The distributions' own
# libav plugin needs their whole FFmpeg (about 175 MB in 152 libraries on Ubuntu 22.04).
#
#   scripts/gst/build-gst-libav.sh <output dir>
#   INSTALL_DEPS=1 …                             # CI / fresh machine: apt build deps first
#
# - No other FFmpeg part is in it: no encoder, no other decoder, no network, no libswscale.
#   Its symbols are hidden, so it cannot clash with an FFmpeg already in the process.
# - The plugin is called `pulsarlibav`, not `libav`: GStreamer keeps one plugin per file name, and
#   Fedora's own libgstlibav.so (built without H.264 / HEVC) would hide ours.
# - Built against the build machine's GStreamer (1.20 on Ubuntu 22.04). GStreamer loads a
#   plugin built for an OLDER minor version, so the file works on every newer distribution.
# - Licences: FFmpeg without --enable-gpl and gst-libav are LGPL-2.1-or-later. The texts and the
#   source addresses are written next to the plugin (libav-licenses/), for the bundles.
#
# Env: GST_LIBAV_WORK=<dir> (sources + build, default target/gst-libav).
set -euo pipefail

repo="$(cd "$(dirname "$0")/../.." && pwd)"
out="${1:?usage: build-gst-libav.sh <output dir>}"
mkdir -p "$out"
out="$(cd "$out" && pwd)"
work="${GST_LIBAV_WORK:-$repo/target/gst-libav}"
prefix="$work/prefix"

# Pinned sources. FFmpeg 6.1 is the newest branch gst-libav 1.20 builds with; bump the patch
# release when FFmpeg fixes an H.264 / HEVC security bug.
FFMPEG_URL=https://ffmpeg.org/releases/ffmpeg-6.1.7.tar.xz
FFMPEG_SHA256=bda602e66efa78163a8c6d3280b984f75e680d6fe4d521761fa8d72c816e2e08
GST_LIBAV_URL=https://gstreamer.freedesktop.org/src/gst-libav/gst-libav-1.20.7.tar.xz
GST_LIBAV_SHA256=65e776e366f7f3549a9a829418817f464dcc5dc9845220c64a886683d8841b56

if [ "${INSTALL_DEPS:-0}" = 1 ]; then
	sudo=""
	[ "$(id -u)" = 0 ] || sudo="sudo"
	$sudo apt-get install -y --no-install-recommends build-essential pkg-config meson \
		ninja-build nasm curl ca-certificates xz-utils \
		libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev
fi

fetch() { # <url> <sha256> <dir>
	local tar="$work/${1##*/}"
	[ -f "$tar" ] || curl -fsSL --retry 5 --retry-all-errors -o "$tar" "$1"
	echo "$2  $tar" | sha256sum -c - >/dev/null || { rm -f "$tar"; echo "build-gst-libav: bad checksum: $1" >&2; exit 1; }
	rm -rf "$3"
	mkdir -p "$3"
	tar -xf "$tar" -C "$3" --strip-components=1
}

mkdir -p "$work"
rm -rf "$prefix"
fetch "$FFMPEG_URL" "$FFMPEG_SHA256" "$work/ffmpeg"
fetch "$GST_LIBAV_URL" "$GST_LIBAV_SHA256" "$work/gst-libav"

# Slice threads by default instead of slice + frame threads. gst-libav 1.20 holds the stream
# lock while it drains, and FFmpeg 6's frame threads need that lock for their buffers: about
# one HEVC file in ten hung at its end (2026-12-22). Frame threads also add a frame of delay
# each, so the renderer never wanted them.
dec="$work/gst-libav/ext/libav/gstavviddec.c"
sed -i 's/^#define DEFAULT_THREAD_TYPE  *0$/#define DEFAULT_THREAD_TYPE FF_THREAD_SLICE/' "$dec"
grep -q '^#define DEFAULT_THREAD_TYPE FF_THREAD_SLICE$' "$dec" ||
	{ echo "build-gst-libav: the thread type patch no longer applies" >&2; exit 1; }

(
	cd "$work/ffmpeg"
	# avformat + avfilter stay as empty shells: gst-libav links them. nasm is required on x86
	# (configure fails without it): the C fallback is far too slow.
	./configure --prefix="$prefix" --libdir="$prefix/lib" \
		--enable-static --disable-shared --enable-pic \
		--disable-everything --enable-decoder=h264,hevc \
		--disable-autodetect --enable-pthreads \
		--disable-programs --disable-doc --disable-debug --disable-network \
		--disable-avdevice --disable-swscale --disable-swresample --disable-postproc
	make -j "$(nproc)"
	make install
) >"$work/ffmpeg.log" 2>&1 || { tail -40 "$work/ffmpeg.log" >&2; exit 1; }

# configure drops what it cannot build without failing.
for want in 'config_components.h:CONFIG_H264_DECODER' 'config_components.h:CONFIG_HEVC_DECODER' \
	'config.h:HAVE_PTHREADS' $([ "$(uname -m)" != x86_64 ] || echo config.h:HAVE_X86ASM); do
	grep -q "^#define ${want#*:} 1" "$work/ffmpeg/${want%%:*}" ||
		{ echo "build-gst-libav: FFmpeg was configured without ${want#*:}" >&2; exit 1; }
done

# The name of the plugin and of its file must match.
sed -i "s/library('gstlibav'/library('gstpulsarlibav'/" "$work/gst-libav/ext/libav/meson.build"
sed -i '/^GST_PLUGIN_DEFINE/,/)/s/^\( *\)libav,$/\1pulsarlibav,/' "$work/gst-libav/ext/libav/gstav.c"

# Decoders only: a second GstFFMpegDeinterlace type in the process is a GLib error.
sed -i '/^ *gst_ffmpegdeinterlace_register *(plugin);$/d' "$work/gst-libav/ext/libav/gstav.c"

# -Bsymbolic: FFmpeg's x86 assembly does not link into a shared object without it.
PKG_CONFIG_PATH="$prefix/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}" \
	LDFLAGS="-Wl,-Bsymbolic -Wl,--exclude-libs,ALL -Wl,--gc-sections" \
	meson setup "$work/gst-libav/build" "$work/gst-libav" --buildtype=release \
	-Dtests=disabled -Ddoc=disabled >"$work/gst-libav.log" 2>&1 &&
	ninja -C "$work/gst-libav/build" >>"$work/gst-libav.log" 2>&1 ||
	{ tail -40 "$work/gst-libav.log" >&2; exit 1; }

plugin="$work/libgstpulsarlibav.so"
cp "$work/gst-libav/build/ext/libav/libgstpulsarlibav.so" "$plugin"
strip --strip-unneeded "$plugin"

if readelf -d "$plugin" | grep -E 'NEEDED.*lib(av|sw|postproc)'; then
	echo "build-gst-libav: the plugin still needs a shared FFmpeg (above)" >&2
	exit 1
fi
if ldd "$plugin" | grep 'not found'; then
	echo "build-gst-libav: unresolved libraries (above)" >&2
	exit 1
fi

nm -D --defined-only "$plugin" | grep -q ' gst_plugin_pulsarlibav_get_desc$' ||
	{ echo "build-gst-libav: the plugin was not renamed" >&2; exit 1; }

lic="$out/libav-licenses"
mkdir -p "$lic"
cp "$work/ffmpeg/COPYING.LGPLv2.1" "$lic/LGPL-2.1.txt"
cat >"$lic/README.txt" <<EOF
libgstpulsarlibav.so contains:
- FFmpeg (only its H.264 and HEVC decoders, unmodified), LGPL-2.1-or-later, https://ffmpeg.org
  Source: $FFMPEG_URL
  SHA-256: $FFMPEG_SHA256
- GStreamer libav plugin, LGPL-2.1-or-later, https://gstreamer.freedesktop.org
  Changes: the plugin is called pulsarlibav, it has no deinterlacer, and its decoders use
  slice threads by default (DEFAULT_THREAD_TYPE in gstavviddec.c)
  Source: $GST_LIBAV_URL
  SHA-256: $GST_LIBAV_SHA256
Built by scripts/gst/build-gst-libav.sh of https://github.com/PulsarDesk/pulsar-desktop
Licence text: LGPL-2.1.txt
EOF
install -m 644 "$plugin" "$out/libgstpulsarlibav.so"
ls -l "$out/libgstpulsarlibav.so"
