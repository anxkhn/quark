#!/usr/bin/env bash
# Idle memory of a command: start it in a pseudo-terminal, wait, then sum PSS
# and RSS over its whole process tree.
#
#   docs/bench.sh <label> <seconds> <command...>
#
# Quark needs a display. On a headless machine:
#   Xvfb :97 & DISPLAY=:97 docs/bench.sh quark 8 quark --no-session
set -u
label=$1; wait_s=$2; shift 2
script -qfc "$*" /dev/null >/dev/null 2>&1 &
root=$!
sleep "$wait_s"
tree() { echo "$1"; for c in $(cat /proc/"$1"/task/*/children 2>/dev/null); do tree "$c"; done; }
pids=$(tree $root)
pss=0; rss=0; n=0
for p in $pids; do
  [ -r /proc/$p/smaps_rollup ] || continue
  a=$(awk '/^Pss:/{print $2}' /proc/$p/smaps_rollup)
  b=$(awk '/^Rss:/{print $2}' /proc/$p/smaps_rollup)
  pss=$((pss + ${a:-0})); rss=$((rss + ${b:-0})); n=$((n + 1))
done
for p in $pids; do kill -9 "$p" 2>/dev/null; done
echo "$label processes=$n pss_mb=$((pss / 1024)) rss_mb=$((rss / 1024))"
