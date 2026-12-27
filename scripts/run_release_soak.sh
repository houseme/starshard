#!/usr/bin/env bash
# Usage: run_release_soak.sh <release binary> <new output directory> <6h|24h|seconds> <pause ms>
# Start one process per output directory. ps reports RSS in KiB on macOS/Linux.
set -euo pipefail
umask 077
[[ $# == 4 && -x "$1" && "$4" =~ ^[0-9]+$ ]] || exit 2
case "$3" in
  6h) seconds=21600 ;;
  24h) seconds=86400 ;;
  *) [[ "$3" =~ ^[1-9][0-9]*$ ]] || exit 2; seconds=$3 ;;
esac
interval=60
if ((seconds < 60)); then interval=2; fi
for tool in jq shasum ps awk; do command -v "$tool" >/dev/null; done
exe="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
mkdir "$2"
cd "$2"
date -u +%FT%TZ >started-utc.txt
shasum -a 256 "$exe" | awk '{print $1}' >binary.sha256
ulimit -c 0
"$exe" "$seconds" "$interval" "$4" >progress.jsonl 2>stderr.log &
child=$!
echo "$child" >pid
trap 'kill -TERM "$child" 2>/dev/null || true' HUP INT TERM
(
    while kill -0 "$child" 2>/dev/null; do
        ps -p "$child" -o rss= -o %cpu= | awk -v t="$(date -u +%s)" 'NF==2 {print t,$1,$2}' || break
        sleep "$interval"
    done
) >resources.tsv &
sampler=$!
rc=0
wait "$child" || rc=$?
trap - HUP INT TERM
date -u +%FT%TZ >ended-utc.txt
echo "$rc" >exit-code.txt
wait "$sampler" || true
((rc == 0)) || exit "$rc"
test "$(shasum -a 256 "$exe" | awk '{print $1}')" = "$(cat binary.sha256)"
jq -se --argjson seconds "$seconds" '
  .[0].event=="start" and .[0].duration_s==$seconds and
  (.[1:-1] | length > 0 and all(.[];
    .event=="progress" and .rounds>0 and .callbacks_per_map==.rounds*512 and
    .worker_joins_per_map==.rounds*2 and .scan_entries==.rounds*32 and
    .hot_key==.rounds and .cache_evictions==.scan_entries-31 and
    .point_rounds==(.rounds/64|ceil) and .point_writes==.point_rounds*512 and
    .sync.capacity_slots>=512 and .async.capacity_slots>=512)) and
  (. as $r | all(range(2;length-1); . as $i |
      $r[$i].elapsed_ms>$r[$i-1].elapsed_ms and $r[$i].rounds>$r[$i-1].rounds)) and
  .[-1].rounds==.[-2].rounds and .[-1].point_writes==.[-2].point_writes and
  (.[-1] | .event=="complete" and .elapsed_ms>=$seconds*1000 and
    .point_rounds==(.rounds/64|ceil) and .point_writes==.point_rounds*512 and
    .callbacks==.rounds*1024 and .worker_joins==.rounds*4 and
    .cancellations==.rounds*2 and .tracked_entries_after_clear==0 and
    .worker_leases_remaining==0)
' progress.jsonl >checks.txt
# Require coverage of both ends of a long run. Report rather than hide
# process memory changes. An RSS delta alone does not establish a leak.
awk -v duration="$seconds" -v interval="$interval" '
  NR==1 {first=$2; start=$1}
  {if ($2>peak) peak=$2; last=$2; stop=$1
   if (NR>=6 && NR<=15) base+=$2
   recent[NR%10]=$2}

  END {
    if (!NR || stop-start < duration-2*interval || NR < duration/interval*0.9) exit 1
    print "samples",NR,"first_kib",first,"last_kib",last,"peak_kib",peak
    if (NR>=25) {
      for (i in recent) total+=recent[i]
      print "warm_mean_kib",base/10,"final_mean_kib",total/10,"change_kib",(total-base)/10
    }
  }' resources.tsv >memory.txt
jq -s '.[-1]' progress.jsonl >complete.json
shasum -a 256 progress.jsonl resources.tsv complete.json stderr.log memory.txt checks.txt binary.sha256 >SHA256SUMS
echo validated >validated
