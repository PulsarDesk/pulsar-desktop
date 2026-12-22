#!/usr/bin/env bash
# Build the Pulsar .deb that goes into the Orange Pi 5B image.
#
# It must be built on arm64 Ubuntu 22.04 with the Rockchip multimedia PPA, the same userland
# the image ships: pulsar-render is built with its libavcodec backend (`--no-default-features
# --features libav`) and links that PPA's FFmpeg 6 (libavcodec60), which carries the rkmpp
# hardware decoders. The generic linux-arm64 release decodes through GStreamer (no rkmpp) and
# carries a separate rkmpp renderer variant instead (scripts/rkmpp/); this
# build links the PPA's ffmpeg directly and ships no variant. A board that installs the .deb needs
# that PPA's libavcodec60 too (the image has it; elsewhere: add the PPA, `apt install
# libavcodec60`).
#
#   INSTALL_DEPS=1 scripts/opi5-image/build-deb.sh   # fresh container/VM: install everything
#   scripts/opi5-image/build-deb.sh                  # deps already present (e.g. on the Pi)
#
# Release builds (the release workflow's opi5 job) also set:
#   PULSAR_VERSION=<x.y.z>            stamp the version semantic-release computed
#   PULSAR_UPDATER_ENDPOINT=<url>     the in-app updater's channel (the opi5 manifest, so the
#                                     board only ever updates to this rkmpp build)
#   TAURI_SIGNING_PRIVATE_KEY[_PASSWORD]  sign the .deb for the updater (.deb.sig)
#
# Output: target/release/bundle/deb/Pulsar_<version>_arm64.deb (+ .sig when signed)
set -euo pipefail

repo="$(cd "$(dirname "$0")/../.." && pwd)"

[ "$(uname -m)" = aarch64 ] || { echo "build-deb: run this on arm64" >&2; exit 1; }
. /etc/os-release
[ "${VERSION_ID:-}" = "22.04" ] || echo "build-deb: warning: expected Ubuntu 22.04, got ${VERSION_ID:-?}" >&2

if [ "${INSTALL_DEPS:-0}" = 1 ]; then
	export DEBIAN_FRONTEND=noninteractive
	sudo=""
	[ "$(id -u)" = 0 ] || sudo="sudo"
	$sudo apt-get update
	$sudo apt-get install -y --no-install-recommends software-properties-common gpg-agent \
		ca-certificates curl git unzip xz-utils file build-essential cmake pkg-config
	# rkmpp-enabled ffmpeg, MPP and RGA. Frozen since the upstream project was archived
	# (2024/2026), but still served by Launchpad and identical to what the image uses.
	$sudo add-apt-repository -y ppa:jjriek/rockchip-multimedia
	$sudo apt-get update
	# Same build deps as the release workflow's Linux job, minus the cross-distro AppImage bits.
	$sudo apt-get install -y --no-install-recommends \
		libwebkit2gtk-4.1-dev libxdo-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev \
		patchelf python3 dpkg-dev libudev-dev libxkbcommon-dev \
		ffmpeg libavcodec-dev libavformat-dev libavutil-dev libswscale-dev \
		libavdevice-dev libavfilter-dev clang libclang-dev \
		libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
		libegl1-mesa-dev libx11-dev libasound2-dev libpulse-dev \
		libxext-dev libxrandr-dev libxcursor-dev libxi-dev libxfixes-dev libxss-dev libxtst-dev \
		libgl1-mesa-dev libgles2-mesa-dev libdrm-dev libgbm-dev libwayland-dev libdbus-1-dev \
		librockchip-mpp-dev librga-dev
	command -v cargo >/dev/null || {
		curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal
	}
	command -v bun >/dev/null || [ -x "$HOME/.bun/bin/bun" ] || {
		curl -fsSL https://bun.sh/install | bash
	}
fi
export PATH="$HOME/.cargo/bin:$HOME/.bun/bin:$PATH"

# The whole point of this build: the libavcodec it links must have the rkmpp decoders.
# (Captured first: under pipefail, `ffmpeg … | grep -q` fails when grep exits on its first
# match and ffmpeg dies of SIGPIPE — which read as "no rkmpp" on a build that had it.)
decoders="$(ffmpeg -hide_banner -decoders 2>/dev/null || true)"
if ! grep -q rkmpp <<<"$decoders"; then
	echo "build-deb: this ffmpeg has no rkmpp decoders — is the rockchip-multimedia PPA installed?" >&2
	# What we have instead (a failed run says why: a missing library, a wrong binary…).
	echo "--- $(command -v ffmpeg)" >&2
	ffmpeg -hide_banner -version 2>&1 | head -3 >&2 || true
	ffmpeg -hide_banner -decoders 2>&1 | grep -i -E 'hevc|h264|error|cannot' | head -10 >&2 || true
	ldd "$(command -v ffmpeg)" 2>&1 | grep -E 'not found|avcodec|rockchip|rga' >&2 || true
	dpkg -l 'ffmpeg' 'libavcodec*' 'librockchip*' 'librga*' 2>/dev/null | grep '^ii' >&2 || true
	exit 1
fi

cd "$repo"
bun install --frozen-lockfile
if [ -n "${PULSAR_VERSION:-}" ]; then
	bun scripts/bump-version.mjs "$PULSAR_VERSION"
fi
if [ -n "${PULSAR_UPDATER_ENDPOINT:-}" ]; then
	# Build-only edit (never committed), like the release workflow's channel step.
	bun -e '
		const fs = require("fs"); const p = "src-tauri/tauri.conf.json";
		const c = JSON.parse(fs.readFileSync(p));
		c.plugins.updater.endpoints = [process.env.PULSAR_UPDATER_ENDPOINT];
		fs.writeFileSync(p, JSON.stringify(c, null, 2));
		console.log("updater endpoint ->", c.plugins.updater.endpoints[0]);
	'
fi
cargo build --release -p pulsar-render --no-default-features --features libav
# Not the GStreamer renderer by mistake: it would decode in software on the board.
# (Captured first, like the decoder list above: no SIGPIPE under pipefail.)
needed="$(readelf -d target/release/pulsar-render)"
grep -q 'NEEDED.*libavcodec' <<<"$needed" ||
	{ echo "build-deb: pulsar-render does not link libavcodec" >&2; exit 1; }
# The .deb must depend on the libraries this renderer links (libavcodec60 & co. of the PPA).
# --shlibs-only: without the GStreamer plugin packages the generic x64 .deb requires.
deps="$(mktemp --suffix=.json)"
python3 scripts/deb/runtime-dependencies.py --shlibs-only --output "$deps" target/release/pulsar-render
# The bundle ships the renderer next to the app (tauri.linux.conf.json). No ffmpeg: the app
# uses the system one (the board image installs the PPA's; the .deb recommends it) only as a
# fallback.
mkdir -p src-tauri/resources
cp target/release/pulsar-render src-tauri/resources/pulsar-render
if [ -n "${TAURI_SIGNING_PRIVATE_KEY:-}" ]; then
	bun run tauri build --bundles deb --config "$deps"
else
	# No signing key (a local build, the manual image workflow): skip the updater signature,
	# which tauri otherwise demands once the config carries a public key.
	bun run tauri build --bundles deb --config "$deps" --config '{"bundle":{"createUpdaterArtifacts":false}}'
fi
ls -l target/release/bundle/deb/*.deb
