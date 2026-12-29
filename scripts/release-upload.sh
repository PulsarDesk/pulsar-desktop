#!/usr/bin/env bash
# release-upload.sh <tag> <file>...: attach files to a GitHub release, one at a time, each tried up
# to 5 times. GitHub's upload server times out now and then (v0.51.0: HTTP 408 after 7 of 11 files),
# and a failed publish job can't be rerun: its tag exists by then, so the upload steps are skipped.
set -euo pipefail
tag=$1
shift
for f in "$@"; do
	for try in 1 2 3 4 5; do
		if gh release upload "$tag" "$f" --clobber; then
			continue 2
		fi
		echo "upload of $f failed (try $try of 5)" >&2
		[ "$try" = 5 ] || sleep "${RETRY_WAIT:-$((try * 10))}"
	done
	exit 1
done
