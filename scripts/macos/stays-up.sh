#!/usr/bin/env bash
# stays-up.sh <pulsar binary>: starts the app and fails when it is gone within 30 s.
set -e
log=$(mktemp)
PULSAR_NO_ELEVATE=1 "$1" > "$log" 2>&1 &
pid=$!
sleep 30
if ! kill -0 $pid 2>/dev/null; then echo "APP EXITED"; tail -80 "$log"; exit 1; fi
echo "app alive after 30 s"
kill $pid || true
tail -60 "$log"
