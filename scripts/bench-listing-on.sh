#!/usr/bin/env bash
# Run the listing benchmark (`just bench-listing`) on a printer, where the times are real.
#
# Usage:
#   scripts/bench-listing-on.sh <ssh host> [files] [target]
#
# It builds the benchmark for the target (aarch64-unknown-linux-musl by default), copies it to
# /tmp on the printer, runs it at low priority over a temporary folder of empty files (750 by
# default), and removes it. It uses a core for a few seconds, so don't run it while printing.
# It doesn't touch Orrery or its files.
#
# Examples:
#   scripts/bench-listing-on.sh pi@printer-1
#   scripts/bench-listing-on.sh pi@printer-1 2000 armv7-unknown-linux-musleabihf

set -euo pipefail

if [ $# -lt 1 ] || [ "$1" = "-h" ] || [ "$1" = "--help" ]; then
  sed -n '2,/^$/p' "$0" | sed -e '/^$/d' -e 's/^# \{0,1\}//'
  exit $(( $# < 1 ))
fi
host=$1
files=${2:-750}
target=${3:-aarch64-unknown-linux-musl}

bin=$(cargo test --release --target "$target" -p orrery --lib --no-run --message-format=json \
  | python3 -c '
import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m.get("executable") and m["profile"]["test"]:
        print(m["executable"])')

control_dir="/tmp/orrery-ssh-$(id -u)"
mkdir -p "$control_dir"
ssh_opts=(-o ControlMaster=auto -o ControlPath="$control_dir/%C" -o ControlPersist=10m)
remote=/tmp/orrery-bench-listing
scp -q "${ssh_opts[@]}" "$bin" "$host:$remote"
# $remote and $files are this machine's values, so they expand here, before ssh sends the command.
# shellcheck disable=SC2029
ssh "${ssh_opts[@]}" "$host" \
  "trap 'rm -f $remote' EXIT; ORRERY_BENCH_FILES=$files nice -n 10 $remote listing_benchmark --ignored --nocapture --quiet | grep 'extended listing'"
