#!/usr/bin/env bash
# check-dmg.sh <Pulsar_*.dmg>: on a Mac, installs the app of a release .dmg as a user would and
# starts it.
set -e
hdiutil verify "$1"
dir=$(mktemp -d)
hdiutil attach -nobrowse -readonly -mountpoint "$dir/mnt" "$1"
ls -la "$dir/mnt"
[ "$(readlink "$dir/mnt/Applications")" = /Applications ]
cp -R "$dir/mnt/Pulsar.app" "$dir/"
hdiutil detach "$dir/mnt"
app="$dir/Pulsar.app"
plutil -lint "$app/Contents/Info.plist"
for f in "$app/Contents/MacOS/pulsar" "$app/Contents/Resources/resources/pulsar-render"; do
	file "$f"
	otool -l "$f" | grep -A4 LC_BUILD_VERSION || true
	# Apple silicon starts nothing unsigned. A copy outside the app: inside it, codesign wants the
	# whole app signed, which no release is.
	if [ "$(lipo -archs "$f")" = arm64 ]; then
		cp "$f" "$dir/alone"
		codesign --verify --verbose "$dir/alone"
	fi
done
"$app/Contents/MacOS/pulsar" --selftest
bash "$(dirname "$0")/stays-up.sh" "$app/Contents/MacOS/pulsar"
