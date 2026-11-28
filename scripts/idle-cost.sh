#!/usr/bin/env bash
# Measure the CPU time, wakeups, and memory of Orrery and its agents on a printer, over a time.
#
# Usage:
#   scripts/idle-cost.sh <ssh host> [seconds]
#
# It reads /proc/<pid>/task/*/schedstat for each process at the start and the end (default 60
# seconds), and prints, per minute, the CPU time and the times the process was scheduled to
# run, with its resident memory at the end. It changes nothing on the printer.
#
# Examples:
#   scripts/idle-cost.sh pi@printer-1
#   scripts/idle-cost.sh pi@printer-1 300

set -euo pipefail

if [ $# -lt 1 ] || [ "$1" = "-h" ] || [ "$1" = "--help" ]; then
  sed -n '2,/^$/p' "$0" | sed -e '/^$/d' -e 's/^# \{0,1\}//'
  exit $(( $# < 1 ))
fi
host=$1
seconds=${2:-60}

control_dir="/tmp/orrery-ssh-$(id -u)"
mkdir -p "$control_dir"
ssh -o ControlMaster=auto -o ControlPath="$control_dir/%C" -o ControlPersist=10m "$host" \
  bash -s -- "$seconds" <<'REMOTE'
set -euo pipefail
seconds=$1
snap() {
  for p in $(pgrep -x 'orrery|orrery-[a-z]+'); do
    t=0 w=0
    for d in /proc/"$p"/task/*; do
      read -r run _ count < "$d"/schedstat || continue
      t=$((t + run)) w=$((w + count))
    done
    echo "$p $(cat /proc/"$p"/comm) $t $w $(awk '/^VmRSS/ {print $2}' /proc/"$p"/status)"
  done | sort
}
a=$(snap); sleep "$seconds"; b=$(snap)
printf '%-16s %14s %14s %10s\n' process "CPU ms/min" "wakeups/min" "RSS MB"
join <(echo "$a") <(echo "$b") | awk -v s="$seconds" '$2 == $6 {
  printf "%-16s %14.1f %14.0f %10.1f\n", $2, ($7 - $3) / 1e6 * 60 / s, ($8 - $4) * 60 / s, $9 / 1024 }'
REMOTE
