#!/bin/bash
# Section 6 of the design: compares the model of a slow link (model.py) with packets that are really
# delayed (link.c): 6 links, 5 sizes, 3 requests on each connection, each 3 times.
# Needs root, /dev/net/tun and a C compiler. Takes about two minutes, as 300 KB with 400 kbit/s do.
set -euo pipefail
cd "$(dirname "$0")"
out=$(mktemp -d)
cc -O2 -o "$out/link" link.c
python3 server.py 127.0.0.1 8090 & server=$!
trap 'kill $server; rm -r "$out"' EXIT
sleep 0.5
sizes="1000 10000 30000 100000 300000"
i=0 running=()
for link in "30 20000" "100 0" "150 1600" "300 0" "300 400" "600 5000"; do
  read -r rtt down <<< "$link" # in ms and kbit/s; 0 is no limit
  i=$((i + 1))
  echo "$link" > "$out/link$i"
  "$out/link" "$rtt" "$down" 0 0 -- python3 server.py 10.9.0.2 8099 -- python3 client.py 10.9.0.2 8099 $sizes > "$out/packets$i" &
  running+=($!)
  python3 model.py 127.0.0.1 "$rtt" "$down" 8090 $sizes > "$out/model$i" &
  running+=($!)
done
for pid in "${running[@]}"; do wait "$pid"; done
python3 compare.py "$out"
